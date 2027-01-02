//! # Sōzu's configuration
//!
//! This module is responsible for parsing the `config.toml` provided by the flag `--config`
//! when starting Sōzu.
//!
//! Here is the workflow for generating a working config:
//!
//! ```text
//!     config.toml   ->   FileConfig    ->  ConfigBuilder   ->  Config
//! ```
//!
//! `config.toml` is parsed to `FileConfig`, a structure that itself contains a lot of substructures
//! whose names start with `File-` and end with `-Config`, like `FileHttpFrontendConfig` for instance.
//!
//! The instance of `FileConfig` is then passed to a `ConfigBuilder` that populates a final `Config`
//! with listeners and clusters.
//!
//! To illustrate:
//!
//! ```no_run
//! use sozu_command_lib::config::{FileConfig, ConfigBuilder};
//!
//! let file_config = FileConfig::load_from_path("../config.toml")
//!     .expect("Could not load config.toml");
//!
//! let config = ConfigBuilder::new(file_config, "../assets/config.toml")
//!     .into_config()
//!     .expect("Could not build config");
//! ```
//!
//! Note that the path to `config.toml` is used twice: the first time, to parse the file,
//! the second time, to keep the path in the config for later use.
//!
//! However, there is a simpler way that combines all this:
//!
//! ```no_run
//! use sozu_command_lib::config::Config;
//!
//! let config = Config::load_from_path("../assets/config.toml")
//!     .expect("Could not build config from the path");
//! ```
//!
//! ## How values are chosen
//!
//! Values are chosen in this order of priority:
//!
//! 1. values defined in a section of the TOML file, for instance, timeouts for a specific listener
//! 2. values defined globally in the TOML file, like timeouts or buffer size
//! 3. if a variable has not been set in the TOML file, it will be set to a default defined here
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt,
    fs::{File, OpenOptions, metadata},
    io::{ErrorKind, Read},
    net::{SocketAddr, ToSocketAddrs},
    ops::Range,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use crate::{
    ObjectKind,
    certificate::{keep_certificates, split_certificate_chain_and_tell},
    listener_key::{InterfaceError, ListenerKey, validate_listener_interface},
    logging::{AccessLogFormat, LogSpecParseError, read_logging_spec},
    proto::command::{
        ActivateListener, AddBackend, AddCertificate, BackendTlsConfig, BackendTlsVerification,
        CertificateAndKey, ClientAuthMode, Cluster, CustomHttpAnswers, ForwardedHeaders, Header,
        HeaderMatchKind, HeaderPosition, HeaderPredicate, HealthCheckAlpn, HealthCheckConfig,
        HealthCheckHeader, HealthCheckHeaderValue, HealthCheckMethod, HealthCheckMode, HstsConfig,
        HttpListenerConfig, HttpStatusRange, HttpsListenerConfig, ListenerType,
        LoadBalancingAlgorithms, LoadBalancingParams, LoadMetric, MetricDetail,
        MetricsConfiguration, ObserveMode, OnError, PathRule, ProtobufAccessLogFormat,
        ProxyProtocolConfig, RedirectPolicy, RedirectScheme, Request, RequestHttpFrontend,
        RequestTcpFrontend, RequestUdpFrontend, RulePosition, ServerConfig, ServerMetricsConfig,
        ShardMode, SocketAddress, TcpListenerConfig, TlsVersion, UdpAffinityKey, UdpClusterConfig,
        UdpHealthConfig, UdpHealthMode, UdpListenerConfig, WeightedCluster, WorkerRequest,
        request::RequestType,
    },
    trusted_sources::{TrustedSourceError, TrustedSources},
};

thread_local! {
    /// The warnings of the load that runs on this thread, when its caller
    /// asked for them: see [`Config::load_from_path_with_warnings`].
    static KEPT_WARNINGS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Hides the `warn!` of the crate in the rest of this file, so that every
/// warning written here goes through [`keep_warning`] first: the file says
/// which logger to start, so it is read before any logger can print them.
macro_rules! warn {
    ($($message:tt)+) => {
        if !keep_warning(format_args!($($message)+)) {
            $crate::warn!($($message)+);
        }
    };
}

/// Put `message` aside for the caller of the load, or return `false` when
/// nobody asked for it: it then goes to the logger.
fn keep_warning(message: fmt::Arguments) -> bool {
    if KEPT_WARNINGS.with_borrow(Option::is_none) {
        return false;
    }
    let message = message.to_string();
    KEPT_WARNINGS.with_borrow_mut(|kept| kept.get_or_insert_default().push(message));
    true
}

/// Run `load` and return the warnings it gave, instead of logging them.
fn collect_warnings<T>(load: impl FnOnce() -> T) -> (T, Vec<String>) {
    let before = KEPT_WARNINGS.replace(Some(Vec::new()));
    let loaded = load();
    let kept = KEPT_WARNINGS.replace(before);
    debug_assert!(
        kept.is_some(),
        "the warnings of a load stay kept until it ends"
    );
    (loaded, kept.unwrap_or_default())
}

/// The certificates of the `certificate` file at `path`, without the key that it may hold.
fn only_certificates(path: &str, mut certificate: String) -> String {
    let ignored = keep_certificates(&mut certificate, &mut Vec::new());
    if !ignored.is_empty() {
        warn!("certificate {}: {}", path, ignored);
    }
    certificate
}

/// Warn of a key of the file that does nothing, which `message` names. The file
/// loads, as it did before the warning: only a major version may refuse one that
/// loaded, and the next one is to (`RELEASE.md`), so the warning says it.
fn warn_before_refusal(message: fmt::Arguments) {
    warn!(
        "{}. The next major version of Sōzu will refuse such a file",
        message
    );
}

/// Warn, in one line, of the `keys` of `place` that are set and do nothing
/// there, for that `reason`.
fn warn_of_idle_keys(place: fmt::Arguments, keys: &[(&str, bool)], reason: &str) {
    let idle: Vec<&str> = keys
        .iter()
        .filter(|(_, is_set)| *is_set)
        .map(|(key, _)| *key)
        .collect();
    let verb = match idle.len() {
        0 => return,
        1 => "has",
        _ => "have",
    };
    warn_before_refusal(format_args!(
        "{}: {} {} no effect, {}",
        place,
        idle.join(", "),
        verb,
        reason
    ));
}

/// Authoritative list of default cipher suites for all rustls-based TLS providers.
///
/// These use rustls naming conventions and are supported by all three crypto providers
/// (ring, aws-lc-rs, rustls-openssl). The list is written in the order ANSSI recommends
/// (AES-256 before AES-128, ECDSA before RSA, TLS 1.3 before TLS 1.2), but a listener
/// does not read it as a preference: Sōzu never sets rustls's
/// `ServerConfig::ignore_client_order`, so the listener takes the first suite of the
/// client's list that this one holds and that fits the negotiated version and the
/// certificate's key type.
///
/// See the [documentation](https://docs.rs/rustls/latest/rustls/static.ALL_CIPHER_SUITES.html)
pub const DEFAULT_CIPHER_LIST: [&str; 9] = [
    // TLS 1.3 cipher suites
    "TLS13_AES_256_GCM_SHA384",
    "TLS13_AES_128_GCM_SHA256",
    "TLS13_CHACHA20_POLY1305_SHA256",
    // TLS 1.2 cipher suites
    "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
    "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
    "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
    "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
    "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
    "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
];

pub const DEFAULT_SIGNATURE_ALGORITHMS: [&str; 9] = [
    "ECDSA+SHA256",
    "ECDSA+SHA384",
    "ECDSA+SHA512",
    "RSA+SHA256",
    "RSA+SHA384",
    "RSA+SHA512",
    "RSA-PSS+SHA256",
    "RSA-PSS+SHA384",
    "RSA-PSS+SHA512",
];

/// Key exchange groups an HTTPS listener accepts when `groups_list` is unset. This is a
/// set, not a preference: rustls negotiates the common group it ranks highest
/// (post-quantum hybrids, then P-384, then X25519 and P-256), the client's order
/// breaking ties only.
/// The list is the same for every crypto provider: it travels by name to the workers
/// and into saved states, and `sozu-lib` skips the names the compiled provider lacks.
/// `SecP256r1MLKEM768` is left out: it carries the same ML-KEM 768 as
/// `X25519MLKEM768`, so it makes the default no stronger. A listener whose clients
/// need it can list it.
pub const DEFAULT_GROUPS_LIST: [&str; 5] = [
    "X25519MLKEM768",
    "SecP384r1MLKEM1024",
    "x25519",
    "P-256",
    "P-384",
];

/// Default ALPN protocols advertised by HTTPS listeners.
/// Both HTTP/2 and HTTP/1.1 are enabled, allowing clients to negotiate either.
pub const DEFAULT_ALPN_PROTOCOLS: [&str; 2] = ["h2", "http/1.1"];

/// maximum time of inactivity for a frontend socket (60 seconds)
pub const DEFAULT_FRONT_TIMEOUT: u32 = 60;

/// permission bits given to the unix command socket when `command_socket_mode`
/// is absent: owner read/write only, the mode Sōzu has always used
pub const DEFAULT_COMMAND_SOCKET_MODE: u32 = 0o600;

/// every permission bit `command_socket_mode` may set. setuid, setgid and the
/// sticky bit mean nothing on a socket and are refused.
pub const MAX_COMMAND_SOCKET_MODE: u32 = 0o777;

/// permission bits given to the events socket when `events_socket_mode` is
/// absent: owner read/write only, as for the command socket.
pub const DEFAULT_EVENTS_SOCKET_MODE: u32 = 0o600;

/// events published to one reader before the oldest are dropped. Sized with
/// workers in mind rather than events: `NO_AVAILABLE_BACKENDS` and
/// `CLUSTER_RECOVERED` are worker-local transitions, so a flapping cluster
/// emits them once per worker, and a cluster losing N backends emits N
/// `BACKEND_DOWN` plus N `HEALTH_CHECK_UNHEALTHY` per worker. At 16 workers
/// this buys roughly 32 flaps of headroom for a reader that has stalled.
pub const DEFAULT_EVENTS_SOCKET_QUEUE_SIZE: usize = 1024;

/// readers admitted on the events socket at once. Each one costs a `Channel`,
/// whose back buffer can grow to `max_command_buffer_size`, plus its queue —
/// see the startup warning in `ConfigBuilder::into_config`.
pub const DEFAULT_EVENTS_SOCKET_MAX_READERS: usize = 8;

/// upper bound on `events_socket_queue_size`.
pub const MAX_EVENTS_SOCKET_QUEUE_SIZE: usize = 1_000_000;

/// upper bound on `events_socket_max_readers`.
pub const MAX_EVENTS_SOCKET_MAX_READERS: usize = 256;

/// `events_socket_max_readers * (max_command_buffer_size + queue budget)`
/// above which the configuration is accepted but warned about.
pub const EVENTS_SOCKET_MEMORY_WARN_BYTES: u64 = 256 * 1024 * 1024;

/// maximum time of inactivity for a backend socket (30 seconds)
pub const DEFAULT_BACK_TIMEOUT: u32 = 30;

/// maximum time to connect to a backend server (3 seconds)
pub const DEFAULT_CONNECT_TIMEOUT: u32 = 3;

/// maximum time allowed to receive enough bytes of the TLS ClientHello to
/// read the SNI extension on a TCP listener (5 seconds). Only relevant when
/// at least one SNI-scoped `TcpFrontendConfig` targets the listener. Must
/// match the proto default on `TcpListenerConfig.sni_preread_timeout`.
pub const DEFAULT_SNI_PREREAD_TIMEOUT: u32 = 5;

/// maximum number of bytes buffered while prereading the TLS ClientHello
/// looking for the SNI extension on a TCP listener (16 KB — matches the
/// H2 frame ceiling used elsewhere in this file). Only relevant when at
/// least one SNI-scoped `TcpFrontendConfig` targets the listener; clamped by
/// the global `buffer_size` (see `ConfigError::SniPrereadMaxBytesExceedsBufferSize`).
/// Must match the proto default on
/// `TcpListenerConfig.sni_preread_max_bytes`.
pub const DEFAULT_SNI_PREREAD_MAX_BYTES: u32 = 16384;

/// minimum allowed `sni_preread_max_bytes` on a TCP listener targeted by an
/// SNI frontend (5 bytes — a full TLS record header: 1-byte `ContentType` +
/// 2-byte `ProtocolVersion` + 2-byte length, RFC 8446 §5.1). `0` (and every
/// value below this floor) makes the preread shell issue reads that can
/// never accumulate enough bytes to parse even the outer record framing,
/// spinning until the event-loop iteration guard (`MAX_LOOP_ITERATIONS`)
/// trips instead of ever reaching a routing decision. See
/// `ConfigError::SniPrereadMaxBytesTooSmall`.
pub const MIN_SNI_PREREAD_MAX_BYTES: u32 = 5;

/// how long a soft stop leaves an idle HTTP/1.1 connection open when its
/// listener does not set `drain_timeout_seconds` (5 seconds)
pub const DEFAULT_IDLE_DRAIN_TIMEOUT: u32 = 5;

/// maximum time to receive the head of an HTTP/1.1 request (10 seconds)
pub const DEFAULT_REQUEST_TIMEOUT: u32 = 10;

/// client/upstream flow idle timeout for a UDP listener (30 seconds)
pub const DEFAULT_UDP_FRONT_TIMEOUT: u32 = 30;

/// upstream flow idle timeout for a UDP listener (30 seconds)
pub const DEFAULT_UDP_BACK_TIMEOUT: u32 = 30;

/// maximum received datagram size for a UDP listener, in bytes (1500 = a
/// typical Ethernet MTU). Capped at the effective `buffer_size` at runtime.
pub const DEFAULT_UDP_MAX_RX_DATAGRAM_SIZE: u32 = 1500;

/// maximum number of concurrent UDP flows per listener. `0` selects the
/// runtime auto policy (~70% of the soft `RLIMIT_NOFILE`).
pub const DEFAULT_UDP_MAX_FLOWS: u32 = 0;

/// maximum time to wait for a worker to respond, until it is deemed NotAnswering (10 seconds)
pub const DEFAULT_WORKER_TIMEOUT: u32 = 10;

/// how long the command line waits for the next message of the main process, in
/// milliseconds (30 seconds). The main process says nothing for up to one
/// `worker_timeout` when a worker does not answer an order, and up to two when it
/// then has to abort the change of a protected health check, or to confirm that a
/// worker is gone. The command line waits longer, so that it gets the answer that
/// names the failure.
pub const DEFAULT_CTL_COMMAND_TIMEOUT: u64 = 30_000;

/// a name applied to sticky sessions ("SOZUBALANCEID")
pub const DEFAULT_STICKY_NAME: &str = "SOZUBALANCEID";

/// Interval between checking for zombie sessions, (30 minutes)
pub const DEFAULT_ZOMBIE_CHECK_INTERVAL: u32 = 1_800;

/// timeout to accept connection events in the accept queue (60 seconds)
pub const DEFAULT_ACCEPT_QUEUE_TIMEOUT: u32 = 60;

/// Default `Strict-Transport-Security: max-age` value (1 year, 31_536_000
/// seconds) substituted at config-load when an `hsts` table (a listener's
/// or a frontend's) sets `enabled = true` but omits `max_age`. Matches the
/// HSTS preload list minimum (<https://hstspreload.org/>) and the Caddy /
/// Nginx community recommendation. Operators can override with any `u32`;
/// `max_age = 0` is the RFC 6797 §11.4 kill switch and is allowed silently.
pub const DEFAULT_HSTS_MAX_AGE: u32 = 31_536_000;

/// whether to evict least-recently-active sessions when the accept queue is
/// saturated (false). Defaults to false because during a DDoS the existing
/// connections are more likely to be legitimate clients than the queued ones;
/// evicting them would serve the attacker. Enable when overload is dominated
/// by normal traffic spikes rather than attacks.
pub const DEFAULT_EVICT_ON_QUEUE_FULL: bool = false;

/// number of workers, i.e. Sōzu processes that scale horizontally (2)
pub const DEFAULT_WORKER_COUNT: u16 = 2;

/// wether a worker is automatically restarted when it crashes (true)
pub const DEFAULT_WORKER_AUTOMATIC_RESTART: bool = true;

/// wether to save the state automatically (false)
pub const DEFAULT_AUTOMATIC_STATE_SAVE: bool = false;

/// minimum number of buffers (1)
pub const DEFAULT_MIN_BUFFERS: u64 = 1;

/// maximum number of buffers (1 000)
pub const DEFAULT_MAX_BUFFERS: u64 = 1_000;

/// The pool buffers that a frontend session holds before it can serve
/// anything, and so the lowest `max_buffers` with which a worker serves anyone
/// over HTTP, HTTPS or TCP. `BUFFERS_PER_SESSION`
/// (`crates/proto/src/admission/sessions.rs`) tells which buffers they are, and
/// when a session takes them.
pub const BUFFERS_PER_SESSION: u64 = 2;

/// size of the buffers, in bytes (16 KB)
pub const DEFAULT_BUFFER_SIZE: u64 = 16_393;

/// minimum buffer size required when any HTTPS listener advertises H2 ALPN.
///
/// RFC 9113 §6.5.2 caps `SETTINGS_MAX_FRAME_SIZE` at 16 384 bytes by default;
/// the on-wire H2 frame header is a fixed 9 bytes (§4.1), so the kawa storage
/// must be able to hold 16 384 + 9 = 16 393 bytes before forwarding. A smaller
/// `buffer_size` causes the H2 mux to deadlock on full-size frames (no panic,
/// no obvious log) until the session timeout fires. Validated at config-load
/// time in `ConfigBuilder::into_config` so a typo in TOML is rejected at boot,
/// not discovered under traffic.
pub const H2_MIN_BUFFER_SIZE: u64 = 16_393;

/// maximum number of simultaneous connections (10 000)
pub const DEFAULT_MAX_CONNECTIONS: usize = 10_000;

/// size of the buffer for the channels, in bytes. Must be bigger than the size of the data received. (1 MB)
pub const DEFAULT_COMMAND_BUFFER_SIZE: u64 = 1_000_000;

/// maximum size of the buffer for the channels, in bytes. (2 MB)
pub const DEFAULT_MAX_COMMAND_BUFFER_SIZE: u64 = 2_000_000;

/// wether to avoid register cluster metrics in the local drain
pub const DEFAULT_DISABLE_CLUSTER_METRICS: bool = false;

pub const MAX_LOOP_ITERATIONS: usize = 100000;

/// Number of TLS 1.3 tickets to send to a client when establishing a connection.
/// The tickets allow the client to resume a session. This protects the client
/// agains session tracking. Increases the number of getrandom syscalls,
/// with little influence on performance. Defaults to 4.
pub const DEFAULT_SEND_TLS_13_TICKETS: u64 = 4;

/// for both logs and access logs
pub const DEFAULT_LOG_TARGET: &str = "stdout";

/// Default per-(cluster, source-IP) connection limit. `0` means unlimited.
/// Counts are kept per `(cluster_id, source_ip)` so two clusters never
/// share a counter even from the same IP. Per-cluster overrides on the
/// `Cluster` message take precedence.
pub const DEFAULT_MAX_CONNECTIONS_PER_IP: u64 = 0;

/// Default `Retry-After` header value (seconds) on HTTP 429 responses
/// emitted when a per-(cluster, source-IP) connection limit is hit. `0`
/// omits the header — `Retry-After: 0` invites an immediate retry that
/// defeats the limit. TCP rejections do not emit this value (no HTTP
/// envelope), but the field is accepted for symmetry.
pub const DEFAULT_RETRY_AFTER: u32 = 60;

/// Default per-(cluster, source-SUBNET) connection limit. `0` means
/// unlimited, which disables the subnet limiter entirely and leaves the
/// pre-existing per-IP behaviour strictly unchanged. This is a SECOND,
/// independent counter beside [`DEFAULT_MAX_CONNECTIONS_PER_IP`], not a
/// replacement: the per-IP cap serves the API-gateway case, the
/// per-subnet cap the denial-of-service case where an attacker holding a
/// routed prefix takes a fresh address per connection
/// (sozu-proxy/sozu#1270). Both gates are consulted and both must admit.
pub const DEFAULT_MAX_CONNECTIONS_PER_SUBNET: u64 = 0;

/// Weight of a backend that sets none, in the configuration file and on the
/// command line.
pub const DEFAULT_BACKEND_WEIGHT: u8 = 100;

/// Default backend connection attempt budget of a request: how many backend
/// connections it may try, the first included, before it is answered `503`
/// (HTTP) or closed (TCP). Every failed connection counts — refused, timed
/// out on `connect_timeout`, or reporting a socket error. Replaces the
/// hard-coded `CONN_RETRIES = 3` of `sozu-lib`; the default rose to 5 with
/// sozu-proxy/sozu#1800, so a request survives more dead backends in a row.
pub const DEFAULT_MAX_CONNECTION_ATTEMPTS: u32 = 5;

/// Inclusive upper bound of `max_connection_attempts`, global or per
/// cluster: the attempt counters are `u8`.
pub const MAX_CONNECTION_ATTEMPTS_UPPER_BOUND: u32 = u8::MAX as u32;

/// Validate a `max_connection_attempts` value, global or per cluster: at least
/// one attempt, at most [`MAX_CONNECTION_ATTEMPTS_UPPER_BOUND`]. Called at
/// config load, on every `AddCluster` and on `SetMaxConnectionAttempts`.
pub fn validate_max_connection_attempts(attempts: u32) -> Result<(), &'static str> {
    if (1..=MAX_CONNECTION_ATTEMPTS_UPPER_BOUND).contains(&attempts) {
        Ok(())
    } else {
        Err("max_connection_attempts must lie in 1..=255")
    }
}

/// Default `error_limit` of a cluster: the counted failures that take one of
/// its backends down. The hard-coded `max_tries` of every release before
/// passive failure detection became configurable (sozu-proxy/sozu#1985).
pub const DEFAULT_ERROR_LIMIT: u32 = 6;

/// Inclusive upper bound of a cluster's `error_limit`. A limit this high
/// already tolerates a thousand consecutive failures before acting, which is
/// as close to "never" as passive detection needs to get; anything above it
/// is far more likely a typo than an intent.
pub const MAX_ERROR_LIMIT: u32 = 1000;

/// Why a cluster that sets `on_error = mark_down` is refused without a
/// health check: nothing else would ever bring its backends back.
pub const MARK_DOWN_REQUIRES_HEALTH_CHECK: &str = "on_error = mark_down requires a health_check on the cluster: \
     only a passing active check brings a marked-down backend back";

/// Why `observe = layer7` is refused on a `protocol = "tcp"` cluster: the TCP
/// proxy reads no HTTP response, so there is no status to observe.
pub const LAYER7_ON_TCP_CLUSTER: &str = "observe = layer7 applies to HTTP clusters only: \
     the TCP proxy reads no HTTP response, use layer4";

/// Validate a cluster's passive failure detection (sozu-proxy/sozu#1985):
/// `error_limit` in `1..=`[`MAX_ERROR_LIMIT`], `on_error` and `observe` known
/// values of [`OnError`] and [`ObserveMode`], and `on_error = mark_down` only
/// beside a health check (`has_health_check`). Called at config load, on every
/// `AddCluster` by the main state and by each worker, and by the CLI.
pub fn validate_passive_detection(
    error_limit: Option<u32>,
    on_error: Option<i32>,
    observe: Option<i32>,
    has_health_check: bool,
) -> Result<(), &'static str> {
    if error_limit.is_some_and(|limit| !(1..=MAX_ERROR_LIMIT).contains(&limit)) {
        return Err("error_limit must lie in 1..=1000");
    }
    let on_error = match on_error.map(OnError::try_from).transpose() {
        Ok(on_error) => on_error,
        Err(_) => return Err("on_error must be BACKOFF or MARK_DOWN"),
    };
    if observe.is_some_and(|observe| ObserveMode::try_from(observe).is_err()) {
        return Err("observe must be CONNECT, LAYER4 or LAYER7");
    }
    if on_error == Some(OnError::MarkDown) && !has_health_check {
        return Err(MARK_DOWN_REQUIRES_HEALTH_CHECK);
    }
    Ok(())
}

/// Why `generate_requests` refuses a cluster whose health-check header values live in
/// files: the main process reads and applies them, with `SetProtectedHealthCheck`.
pub const HEALTH_CHECK_VALUE_FILE_UNSUPPORTED: &str = "a generic order cannot carry health check header value_file references: the main process reads the files and applies the values itself";

/// Why a health check `port` and a backend with a `unix_path` never meet in
/// one cluster: `port` names a TCP port on a backend IP, which a UNIX socket
/// does not have, so the probe endpoint would be ambiguous.
pub const HEALTH_CHECK_PORT_UNIX_REFUSED: &str = "health_check.port targets a backend IP address and cannot be combined with a unix_path backend; unset the probe port or the unix_path";

/// Why a health check that verifies the IP address of its backends and a
/// backend with a `unix_path` never meet in one cluster: a UNIX socket has no
/// address for a certificate to name.
pub const HEALTH_CHECK_TLS_IP_UNIX_REFUSED: &str = "health_check.tls without a server name verifies the backend IP address, which a unix_path backend does not have; set the server name (sni), or unset the unix_path";

/// Why an `EQUALS_PATH` frontend may not hold a `?` in its `path`: the kind
/// compares its value with the request path up to its first `?`
/// (`PathRule::is_matchable_equals_path`, `crates/command/src/response.rs`).
pub const EQUALS_PATH_HOLDS_A_QUERY: &str = "path_type EQUALS_PATH compares the path without its \
     query string, so a path holding `?` can never match; remove the query from the path, or use \
     EQUALS to compare the path together with its query";

/// Why a TCP cluster may not read `load_metric = "REQUESTS"` (#1983): a TCP
/// session counts no request, so every backend's request count stays `0`,
/// `LEAST_LOADED` sends every connection to the first backend and
/// `POWER_OF_TWO` draws at random. The configuration loader refuses the pair,
/// and so does the main process for an order an operator sends; a worker
/// that receives one anyway compares connections instead
/// (`BackendMap::backend_from_cluster_id`, `crates/proto/src/backends.rs`).
pub const TCP_CLUSTER_REQUESTS_METRIC: &str = "a TCP session counts no request: \
    load_metric = \"REQUESTS\" applies to HTTP clusters only; use \"CONNECTIONS\" \
    (or \"CONNECTION_TIME\") on a TCP cluster";

/// Why a TCP cluster may not read `load_metric = "REQUEST_LATENCY"` (#676): no request goes
/// through it, so nothing is ever timed. Refused at the same places as
/// [`TCP_CLUSTER_REQUESTS_METRIC`], and read as `CONNECTIONS` by a worker that gets it.
pub const TCP_CLUSTER_REQUEST_LATENCY_METRIC: &str = "a TCP session sends no request to time: \
    load_metric = \"REQUEST_LATENCY\" applies to HTTP clusters only; use \"CONNECTIONS\" \
    (or \"CONNECTION_TIME\") on a TCP cluster";

/// Why a TCP cluster may not read `metric`, if it may not: a session has no request.
pub fn tcp_load_metric_refusal(metric: LoadMetric) -> Option<&'static str> {
    match metric {
        LoadMetric::Connections | LoadMetric::ConnectionTime => None,
        LoadMetric::Requests => Some(TCP_CLUSTER_REQUESTS_METRIC),
        LoadMetric::RequestLatency => Some(TCP_CLUSTER_REQUEST_LATENCY_METRIC),
    }
}

/// Parse a backend's `unix_path` into the socket address sozu dials: an
/// absolute filesystem path, or `@name` for a Linux abstract-namespace
/// socket. Called at config load, on every `AddBackend` the main process
/// accepts and on every `AddBackend` a worker applies, so all three refuse
/// the same values.
pub fn parse_backend_unix_path(
    unix_path: &str,
) -> Result<std::os::unix::net::SocketAddr, &'static str> {
    const TOO_LONG: &str = "unix_path does not fit a sockaddr_un (107 bytes at most)";
    if unix_path.as_bytes().contains(&0) {
        return Err("unix_path must not contain a NUL byte");
    }
    let address = if let Some(name) = unix_path.strip_prefix('@') {
        if name.is_empty() {
            return Err("an abstract unix_path needs a name after '@'");
        }
        parse_abstract_unix_name(name.as_bytes())
            .map_err(|unsupported| unsupported.unwrap_or(TOO_LONG))?
    } else if unix_path.starts_with('/') {
        std::os::unix::net::SocketAddr::from_pathname(unix_path).map_err(|_| TOO_LONG)?
    } else {
        return Err("unix_path must be an absolute path or an @abstract name");
    };
    // POST: a pathname parses to a pathname address and `@name` to an
    // abstract one, never the unnamed address that dials nothing.
    debug_assert!(
        !address.is_unnamed(),
        "a parsed unix_path never yields an unnamed address"
    );
    debug_assert_eq!(
        address.as_pathname().is_some(),
        !unix_path.starts_with('@'),
        "only a path without '@' parses to a pathname address"
    );
    Ok(address)
}

/// `Err(None)` when `name` is too long, `Err(Some(reason))` when the platform
/// has no abstract namespace.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn parse_abstract_unix_name(
    name: &[u8],
) -> Result<std::os::unix::net::SocketAddr, Option<&'static str>> {
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    #[cfg(target_os = "linux")]
    use std::os::linux::net::SocketAddrExt;
    std::os::unix::net::SocketAddr::from_abstract_name(name).map_err(|_| None)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn parse_abstract_unix_name(
    _name: &[u8],
) -> Result<std::os::unix::net::SocketAddr, Option<&'static str>> {
    Err(Some("an @abstract unix_path needs Linux"))
}

/// Default IPv4 prefix length (bits) used to derive the subnet key. 32
/// masks nothing, so enabling only `max_connections_per_subnet` yields a
/// per-address counter rather than a surprising aggregation. `/24` is the
/// recommended starting point; see `doc/configure.md`.
pub const DEFAULT_SUBNET_IPV4_PREFIX: u32 = 32;

/// Default IPv6 prefix length (bits) used to derive the subnet key. 128
/// masks nothing. `/56` is the recommended starting point; see
/// `doc/configure.md`.
pub const DEFAULT_SUBNET_IPV6_PREFIX: u32 = 128;

/// Inclusive upper bound for [`DEFAULT_SUBNET_IPV4_PREFIX`] and the
/// `subnet_ipv4_prefix` config key. A value above this is a config error,
/// never silently clamped.
pub const MAX_SUBNET_IPV4_PREFIX: u32 = 32;

/// Inclusive upper bound for [`DEFAULT_SUBNET_IPV6_PREFIX`] and the
/// `subnet_ipv6_prefix` config key. A value above this is a config error,
/// never silently clamped.
pub const MAX_SUBNET_IPV6_PREFIX: u32 = 128;

#[derive(Debug)]
pub enum IncompatibilityKind {
    PublicAddress,
    ProxyProtocol,
}

#[derive(Debug)]
pub enum MissingKind {
    Field(String),
    Protocol,
    SavedState,
    /// One of the `events_socket_*` tuning keys was set while `events_socket`
    /// itself is absent, which silently disables the whole feature. A typo in
    /// the path would otherwise be accepted without a word while the operator
    /// watches their tuning take effect on nothing.
    EventsSocket(&'static str),
}

#[derive(thiserror::Error, Debug)]
pub enum ConfigError {
    #[error("env path not found: {0}")]
    Env(String),
    #[error("Could not open file {path_to_open}: {io_error}")]
    FileOpen {
        path_to_open: String,
        io_error: std::io::Error,
    },
    #[error("Could not read file {path_to_read}: {io_error}")]
    FileRead {
        path_to_read: String,
        io_error: std::io::Error,
    },
    #[error(
        "the field {kind:?} of {object:?} with id or address {id} is incompatible with the rest of the options"
    )]
    Incompatible {
        kind: IncompatibilityKind,
        object: ObjectKind,
        id: String,
    },
    #[error("Invalid '{0}' field for a TCP frontend")]
    InvalidFrontendConfig(String),
    #[error("invalid path {0:?}")]
    InvalidPath(PathBuf),
    #[error("listening address {0:?} is already used in the configuration")]
    ListenerAddressAlreadyInUse(SocketAddr),
    #[error("listener {0} is already declared in the configuration")]
    ListenerAlreadyDeclared(ListenerKey),
    #[error(
        "listeners sharing the address {0} on different interfaces must all use the same protocol"
    )]
    ListenerProtocolMismatchOnAddress(SocketAddr),
    #[error("listener {address}: {error}")]
    ListenerInterface {
        address: SocketAddr,
        error: InterfaceError,
    },
    #[error(
        "drain_timeout_seconds is not supported on UDP listener {0}: a soft stop closes its flows at once"
    )]
    DrainTimeoutOnUdp(String),
    #[error("listener {address}: proxy_protocol_trusted_sources: {error}")]
    ProxyProtocolTrustedSources {
        address: SocketAddr,
        error: TrustedSourceError,
    },
    #[error(
        "listener {0}: proxy_protocol_trusted_sources is set without expect_proxy = true, so no PROXY protocol header is read there and the list would restrict nothing"
    )]
    ProxyProtocolTrustedSourcesWithoutExpectProxy(SocketAddr),
    #[error(
        "proxy_protocol_trusted_sources is not supported on UDP listener {0}: it reads no PROXY protocol header"
    )]
    ProxyProtocolTrustedSourcesOnUdp(String),
    #[error("missing {0:?}")]
    Missing(MissingKind),
    #[error("could not get parent directory for file {0}")]
    NoFileParent(String),
    #[error("Could not use the `saved_state` file: {0}")]
    SaveStatePath(String),
    #[error("Can not determine path to sozu socket: {0}")]
    SocketPathError(String),
    #[error("toml decoding error: {0}")]
    DeserializeToml(String),
    #[error("Can not set this frontend on a {0:?} listener")]
    WrongFrontendProtocol(ListenerProtocol),
    /// A frontend on an HTTPS listener has no certificate, neither its own nor
    /// the one of the listener.
    #[error(
        "the frontend {hostname} on the HTTPS listener {address} has no certificate: set \
         `certificate` and `key` on the frontend, or on the listener, to files that can be read"
    )]
    MissingCertificate {
        address: SocketAddr,
        hostname: String,
    },
    #[error("Can not build a {expected:?} listener from a {found:?} config")]
    WrongListenerProtocol {
        expected: ListenerProtocol,
        found: Option<ListenerProtocol>,
    },
    #[error("Invalid ALPN protocol '{0}'. Valid values: \"h2\", \"http/1.1\"")]
    InvalidAlpnProtocol(String),
    /// A cluster's `affinity_header` / `affinity_cookie` breaks
    /// [`validate_affinity_key`], or is set on a TCP cluster.
    #[error("cluster {cluster_id}: {reason}")]
    InvalidAffinityKey {
        cluster_id: String,
        reason: &'static str,
    },
    /// A TCP cluster reads `load_metric = "REQUESTS"` or `"REQUEST_LATENCY"`, which no TCP
    /// session counts ([`tcp_load_metric_refusal`]).
    #[error("cluster {cluster_id}: {reason}")]
    InvalidLoadMetric {
        cluster_id: String,
        reason: &'static str,
    },
    /// A cluster's shuffle-sharding knobs break [`validate_shuffle_sharding`].
    #[error("cluster {cluster_id}: {reason}")]
    InvalidShuffleSharding {
        cluster_id: String,
        reason: &'static str,
    },
    /// A cluster's `error_limit`, `on_error` or `observe` breaks
    /// [`validate_passive_detection`], or `observe = layer7` sits on a TCP
    /// cluster.
    #[error("cluster {cluster_id}: {reason}")]
    InvalidPassiveDetection {
        cluster_id: String,
        reason: &'static str,
    },
    /// A `max_connection_attempts`, global (`cluster_id` is `None`) or of a
    /// cluster, breaks [`validate_max_connection_attempts`].
    #[error("max_connection_attempts = {value}{}: {reason}", cluster_id.as_deref().map(|id| format!(" in cluster {id}")).unwrap_or_default())]
    InvalidMaxConnectionAttempts {
        cluster_id: Option<String>,
        value: u32,
        reason: &'static str,
    },
    /// A backend's `unix_path` breaks [`parse_backend_unix_path`], shares its
    /// identity `address` with another backend of the cluster, or sits in a
    /// UDP cluster.
    #[error("cluster {cluster_id}, backend {address}: {reason}")]
    InvalidBackendUnixPath {
        cluster_id: String,
        address: SocketAddr,
        reason: &'static str,
    },
    /// A cluster's `health_check` block has an unparsable `accepted_statuses`
    /// entry or breaks [`validate_health_check_config`].
    #[error("cluster {cluster_id}: {reason}")]
    InvalidHealthCheck {
        cluster_id: String,
        reason: &'static str,
    },
    /// `subnet_ipv4_prefix` / `subnet_ipv6_prefix` is outside the bit
    /// width of its address family. Rejected rather than clamped: a
    /// silently narrowed mask would enforce a different policy than the
    /// one written in the file, and the operator would have no way to
    /// tell from the config which one is in force.
    #[error(
        "{key} = {value} is out of range: a {family} prefix length must be between 0 and \
         {maximum} bits inclusive."
    )]
    InvalidSubnetPrefix {
        key: &'static str,
        family: &'static str,
        value: u32,
        maximum: u32,
    },
    /// `command_socket_mode` is not an octal permission string within
    /// [`MAX_COMMAND_SOCKET_MODE`]. See [`parse_command_socket_mode`].
    #[error("command_socket_mode = {value:?} is invalid: {reason}")]
    InvalidCommandSocketMode { value: String, reason: &'static str },
    /// `events_socket_mode` is not an octal permission string this socket
    /// accepts. See [`parse_events_socket_mode`], which is stricter than
    /// [`parse_command_socket_mode`].
    #[error("events_socket_mode = {value:?} is invalid: {reason}")]
    InvalidEventsSocketMode { value: String, reason: &'static str },
    /// An `events_socket_*` bound is outside its accepted range.
    #[error("{key} = {value} is invalid: expected {expected}")]
    InvalidEventsSocketBound {
        key: &'static str,
        value: usize,
        expected: &'static str,
    },
    /// `disable_http11 = true` and `alpn_protocols` containing `"http/1.1"`
    /// are mutually exclusive: the proxy advertises `http/1.1` to peers,
    /// then refuses every connection that negotiates
    /// it. The combination is a self-DoS at handshake time. Either drop
    /// `http/1.1` from `alpn_protocols` or unset `disable_http11`.
    #[error(
        "disable_http11 = true is incompatible with alpn_protocols containing \"http/1.1\" \
         on listener {address}. The proxy would advertise http/1.1 then refuse every \
         connection that negotiates it. Drop \"http/1.1\" from alpn_protocols or unset \
         disable_http11."
    )]
    DisableHttp11WithHttp11Alpn { address: String },
    /// `buffer_size` is below the H2 minimum (16 393 bytes) but at least one
    /// HTTPS listener advertises `h2` in its ALPN list. The H2 mux requires
    /// 16 384-byte frame payload + 9-byte header to fit in a single kawa
    /// buffer; smaller values deadlock streams that carry full-size frames.
    /// Either raise `buffer_size` to ≥ 16 393 or remove `h2` from the
    /// affected listeners' `alpn_protocols`.
    #[error(
        "buffer_size = {buffer_size} is below the H2 minimum of {minimum} but \
         {listeners} listener(s) serve HTTP/2 (an HTTPS listener advertising H2 \
         ALPN, or an HTTP listener with h2c_prior_knowledge). The H2 mux deadlocks \
         on full-size frames with smaller buffers. Raise buffer_size to >= {minimum}, \
         or remove \"h2\" from those HTTPS listeners' alpn_protocols and turn \
         h2c_prior_knowledge off on those HTTP listeners."
    )]
    BufferSizeTooSmallForH2 {
        buffer_size: u64,
        minimum: u64,
        listeners: usize,
    },
    /// `max_buffers` or `max_connections` leaves a worker no room for a single
    /// session, so it would close every connection, or panic at startup
    /// without a buffer to allocate. `ConfigBuilder::into_config` tells which
    /// listeners that holds for.
    #[error(
        "{key} = {value} is too low: {reason}. Set it to {minimum} or more, or remove it to take \
         the default"
    )]
    NoRoomForASession {
        key: &'static str,
        value: u64,
        minimum: u64,
        reason: &'static str,
    },
    /// `command_buffer_size` is greater than `max_command_buffer_size`. The command
    /// channel (`crates/command/src/channel.rs`) allocates its initial buffer at
    /// `command_buffer_size` and must never let it exceed `max_command_buffer_size` —
    /// every growth/shrink path on that channel reasons against that ceiling. Rejected
    /// at load rather than silently clamped, so the operator sees which of the two
    /// keys to fix instead of the mistake being rewritten out from under them
    /// (sozu-proxy/sozu#1416).
    #[error(
        "command_buffer_size = {command_buffer_size} exceeds max_command_buffer_size = \
         {max_command_buffer_size}: lower command_buffer_size to <= {max_command_buffer_size} \
         or raise max_command_buffer_size to >= {command_buffer_size}"
    )]
    CommandBufferSizeExceedsMax {
        command_buffer_size: u64,
        max_command_buffer_size: u64,
    },
    /// An H2 listener knob was set below the minimum the runtime can honour.
    /// Every flood-detection threshold needs `>= 1`: `check_flood`
    /// (`crates/proto/src/protocol/mux/h2_flood_detector.rs`) compares
    /// `count > threshold`, so `0` does not disable the check, it makes the
    /// first event the counter sees a violation. `h2_stream_shrink_ratio`
    /// needs `>= 2` for the same reason its runtime `.max(2)` exists.
    ///
    /// What that costs depends on which counter the key guards, and the error
    /// text says so rather than promising the worst case for all of them:
    ///
    /// - `h2_max_header_list_size` and `h2_max_header_fields` are *also* the
    ///   HPACK decode budget `kawa::h2::headers::decode_head`
    ///   (`crates/kawa/src/protocol/h2/headers.rs`) enforces. At `0` the first header field
    ///   of every block already exceeds it (name + value + the 32-octet RFC
    ///   9113 §6.5.2 overhead), so every request on the listener is refused
    ///   with `ENHANCE_YOUR_CALM`. Immediate and universal. The frame it
    ///   arrives in depends on the request: a header block that fits one
    ///   HEADERS frame is refused per stream (`pkawa.rs`'s
    ///   `Err((EnhanceYourCalm, false))` → `reset_stream`), while one that
    ///   spans CONTINUATION frames takes the whole connection down —
    ///   `record_continuation_frame` lifts `accumulated_header_size` above the
    ///   zero threshold and `check_flood_or_return!`
    ///   (`crates/proto/src/protocol/mux/h2.rs`) escalates to
    ///   `GOAWAY(ENHANCE_YOUR_CALM)`.
    ///   `h2_max_header_table_size` is NOT in this class: `0` only zeroes the
    ///   HPACK encoder's dynamic table.
    /// - The per-window and lifetime frame counters only move when a client
    ///   sends the frame they count. `h2_max_rst_stream_per_window = 0` is
    ///   harmless to a connection that never sends RST_STREAM — `0 > 0` is
    ///   false — and fatal to the first one that does.
    /// - `h2_max_concurrent_streams` and `h2_stream_shrink_ratio` are not
    ///   flood counters at all: `H2ConnectionConfig::new`
    ///   (`crates/proto/src/protocol/mux/h2.rs`) promotes an out-of-range value to the
    ///   floor behind a `warn!`, which is the silent rewrite this error
    ///   exists to replace.
    ///
    /// Rejected at config load rather than silently clamped, so the operator
    /// sees which key to fix instead of the mistake being rewritten out from
    /// under them. `UpdateHttp(s)Listener` already refuses the same values via
    /// `validate_h2_flood_knobs_http`/`_https` (`crates/command/src/state.rs`); this
    /// is the matching gate on the path of the config file and of `sozu listener
    /// <protocol> add` (sozu-proxy/sozu#1418).
    #[error(
        "listener {address}: {key} = {value} is below the minimum of {minimum} the runtime can \
         honour. Below the minimum the value does not relax the limit, it breaks it: the H2 flood \
         detector compares count > threshold, so 0 is already exceeded the first time the counter \
         it guards leaves zero. How far that reaches depends on the key — \
         h2_max_header_list_size and h2_max_header_fields are also the HPACK decode budget, so 0 \
         refuses every request on this listener with ENHANCE_YOUR_CALM (as a stream reset, or as \
         a connection GOAWAY once a header block spans CONTINUATION frames), while a per-window \
         or lifetime frame counter only trips once a client sends the frame it counts, and \
         h2_max_concurrent_streams / h2_stream_shrink_ratio are instead promoted to their floor \
         behind a warning. Raise {key} to >= {minimum}, or remove it to keep the default."
    )]
    H2ThresholdBelowMinimum {
        address: String,
        key: &'static str,
        value: u64,
        minimum: u64,
    },
    /// `h2_stream_read_grace_seconds` is longer than the deadline it comes after.
    #[error(
        "listener {address} sets h2_stream_read_grace_seconds = {value}, but it is at most \
         {maximum} here: h2_stream_idle_timeout_seconds, or 30 when that is unset. It is the time \
         to read what a client sent before that deadline, and a longer one would keep the streams \
         of a silent client for more than twice the deadline. Lower it, or raise \
         h2_stream_idle_timeout_seconds."
    )]
    H2StreamReadGraceTooLong {
        address: String,
        value: u32,
        maximum: u32,
    },
    /// `redirect = "<value>"` on a frontend used a value the parser doesn't
    /// recognise. [`parse_redirect_policy`] holds the accepted values.
    #[error(
        "invalid redirect policy '{0}'. Valid values: \"forward\", \"permanent\", \"found\", \"see_other\", \"temporary_redirect\", \"permanent_redirect\", \"unauthorized\", \"silent_close\", \"answer\""
    )]
    InvalidRedirectPolicy(String),
    /// A frontend's `redirect = "answer"` and `answer_status` do not agree
    /// (sozu-proxy/sozu#1962): the policy without a status, a status without
    /// the policy, or a status outside [`FRONTEND_ANSWER_STATUSES`]. The
    /// reason is the one [`validate_answer_policy`] gives.
    #[error("invalid answer policy on {frontend}: {reason}")]
    InvalidAnswerPolicy {
        frontend: String,
        reason: &'static str,
    },
    /// The `weighted_clusters` of a frontend do not make a frontend
    /// (sozu-proxy/sozu#2009). The reason is the one
    /// [`validate_weighted_clusters`] gives, or that the frontend is not where the
    /// file declares such a one ([`FileConfig::frontends`]).
    #[error("invalid weighted_clusters on {frontend}: {reason}")]
    InvalidWeightedClusters {
        frontend: String,
        reason: &'static str,
    },
    /// A frontend shares its requests with a cluster that the file does not
    /// declare, or declares for another protocol: the share of this cluster
    /// would answer 503 (sozu-proxy/sozu#2009).
    #[error(
        "{frontend} names '{cluster_id}' in weighted_clusters, and the file declares no HTTP \
         cluster of that name"
    )]
    UnknownWeightedCluster {
        frontend: String,
        cluster_id: String,
    },
    /// A frontend's `path` cannot be the value of its `path_type`: an
    /// `EQUALS_PATH` value that holds a `?` ([`EQUALS_PATH_HOLDS_A_QUERY`]).
    #[error("invalid path on {frontend}: {reason}")]
    InvalidPathRule {
        frontend: String,
        reason: &'static str,
    },
    /// `redirect_scheme = "<value>"` on a frontend used a value the parser
    /// doesn't recognise. Accepted values are `use-same`, `use-http`,
    /// `use-https` (case-insensitive).
    #[error(
        "invalid redirect scheme '{0}'. Valid values: \"use-same\", \"use-http\", \"use-https\""
    )]
    InvalidRedirectScheme(String),
    /// A `[[clusters.<id>.frontends.headers]]` entry carried an unknown
    /// `position` value. Accepted values are `request`, `response`, `both`
    /// (case-insensitive).
    #[error(
        "invalid header position '{position}' at headers[{index}]. Valid values: \"request\", \"response\", \"both\""
    )]
    InvalidHeaderPosition { index: usize, position: String },
    /// A `[[clusters.<id>.frontends.headers]]` entry contains a forbidden
    /// byte (NUL, CR, LF, or another C0 control) in its key or value.
    /// Accepting these would produce HTTP request/response splitting on
    /// the wire (CWE-113) — the worker's H2 emission path filters them
    /// at runtime, but the H1 path serialises raw, so we reject at
    /// config-load time as a defense in depth.
    #[error(
        "invalid header bytes in {field} at headers[{index}]: control characters \
         (NUL / CR / LF / other C0) are forbidden in header keys and values"
    )]
    InvalidHeaderBytes { index: usize, field: &'static str },
    /// A `header_predicates` entry on a frontend is not a usable routing
    /// condition (sozu-proxy/sozu#1253); `reason` names what is wrong. The
    /// regex grammar of a `regex` predicate is checked later, by the
    /// router, exactly as a `path_type = "regex"` path is.
    #[error("invalid header predicate at header_predicates[{index}]: {reason}")]
    InvalidHeaderPredicate { index: usize, reason: &'static str },
    /// An `hsts` table, a listener's (`hsts = { … }` or `[listeners.hsts]`)
    /// or a frontend's (`[clusters.<id>.frontends.hsts]`), populated
    /// `max_age`, `include_subdomains`, or `preload` but did not set
    /// `enabled`. The TOML representation requires `enabled` to be present
    /// whenever the block is — that single field disambiguates "preserve
    /// current" / "explicit disable" / "enable" on hot-reconfig partial
    /// updates.
    #[error("invalid HSTS config at {0}: `enabled` is required when an [hsts] block is present")]
    HstsEnabledRequired(String),
    /// An `hsts` table on an HTTP-only listener or frontend. RFC 6797
    /// §7.2 forbids emitting `Strict-Transport-Security` over plaintext
    /// HTTP; sozu rejects the configuration at load time so the
    /// non-conformant policy never ships to a worker.
    #[error(
        "invalid HSTS config at {0}: HSTS is only valid on HTTPS listeners and frontends \
         (RFC 6797 §7.2 forbids the header over plaintext HTTP)"
    )]
    HstsOnPlainHttp(String),
    /// The file has a root-level `hsts` key, of any TOML type, which Sōzu
    /// never reads. A bare `[hsts]` header written under a `[[listeners]]`
    /// entry opens one: a TOML table header ends the listener's own keys, so
    /// the HSTS policy and every listener key written after it
    /// (`client_auth`, `tls_versions`, …) belong to a root table that no
    /// listener reads. `found` names the type and the keys, never a value,
    /// and its advice depends on how the value was written.
    #[error(
        "invalid configuration file '{path}': it has a root-level `hsts` key, {found}, which \
         Sōzu does not read. {}",
        .found.advice()
    )]
    RootHstsTable { path: String, found: RootHsts },
    /// A client-certificate-authentication (mTLS) field was set on a non-HTTPS
    /// listener. Client auth is a TLS-termination control; HTTP/TCP/UDP
    /// listeners discard it, so sozu rejects it at load time rather than
    /// silently starting an unauthenticated listener.
    #[error(
        "invalid client auth config at {0}: client_auth / client_ca_certificates / \
         client_ca_crls are only valid on HTTPS listeners"
    )]
    ClientAuthOnNonHttps(String),
    /// An HTTPS listener names client CA or CRL files but no `client_auth`
    /// mode. The mode defaults to `none`, which ignores those files, so the
    /// listener would start without the client authentication they suggest.
    #[error(
        "invalid client auth config at {0}: client_ca_certificates / client_ca_crls are set \
         but client_auth is not; set client_auth to \"optional\" or \"required\", or to \
         \"none\" to keep them unused"
    )]
    ClientAuthModeMissing(String),
    /// A TCP frontend's `hostname` (mapped to the wire `sni` field) is
    /// neither an exact hostname nor a single leading `*.` wildcard label
    /// (sozu-proxy/sozu#1279). Rejects `*.*.example.com`, an embedded `*`
    /// anywhere but the leading label, an empty label, and any `/` — never
    /// valid in a hostname, and a leftmost `/.../` label would otherwise be
    /// inserted into the `pattern_trie` route table as a REGEX segment.
    #[error(
        "invalid SNI pattern '{sni}' for a TCP frontend: expected an exact hostname or a \
         single leading \"*.\" wildcard label (e.g. \"example.com\" or \"*.example.com\"); \
         '/' and non-leading '*' are rejected"
    )]
    InvalidSniPattern { sni: String },
    /// A TCP frontend's SNI pattern contains non-ASCII characters. On-wire
    /// SNI is always an ASCII A-label (RFC 6066 §3 / IDNA), so a Unicode
    /// U-label in the config would load fine but never match any
    /// ClientHello — a silent routing failure. Rejected loudly until IDNA
    /// normalization is supported at config-load; the operator must write
    /// the punycode A-label form instead.
    #[error(
        "non-ASCII SNI pattern '{sni}' for a TCP frontend: on-wire SNI is always an ASCII \
         A-label (RFC 6066), so this pattern would never match a ClientHello. Write the \
         punycode A-label form instead (e.g. \"xn--mnchen-3ya.example\" for \
         \"münchen.example\")"
    )]
    NonAsciiSniPattern { sni: String },
    /// A TCP frontend set `alpn` but left `hostname` (mapped to the wire
    /// `sni` field) unset. An ALPN matcher only ever gets consulted from
    /// within the SNI-scoped preread route table; a frontend with no `sni`
    /// installs the worker's raw no-SNI catch-all path instead
    /// (`TcpListener::cluster_id`), which never looks at `alpn` at all --
    /// the configured protocol list would silently never be enforced.
    /// Reject at config-load rather than mis-routing every connection
    /// through unconditionally.
    #[error(
        "TCP frontend {address} sets alpn but no hostname (sni): alpn only matches within an \
         SNI-scoped preread, so a frontend without hostname would silently ignore its alpn list. \
         Set hostname or drop alpn."
    )]
    AlpnWithoutSni { address: SocketAddr },
    /// Two TCP frontends on the same `(address, sni)` advertise an
    /// overlapping ALPN protocol. Routing on a listener must be
    /// deterministic: if both frontends could match the same ClientHello,
    /// which cluster receives the connection would depend on iteration
    /// order rather than configuration.
    #[error(
        "TCP frontends on {address} with sni {sni:?} both match ALPN protocol '{protocol}': \
         ALPN matchers for the same (address, sni) must not overlap"
    )]
    TcpFrontendAlpnOverlap {
        address: SocketAddr,
        sni: Option<String>,
        protocol: String,
    },
    /// More than one TCP frontend on the same `(address, sni)` left `alpn`
    /// empty. An empty `alpn` is the catch-all match for that `sni`; two
    /// catch-alls on the same `(address, sni)` are as ambiguous as two
    /// frontends sharing an explicit protocol.
    #[error(
        "more than one TCP frontend on {address} with sni {sni:?} leaves alpn empty (the \
         catch-all match): at most one frontend per (address, sni) may omit alpn"
    )]
    TcpFrontendMultipleAlpnCatchAll {
        address: SocketAddr,
        sni: Option<String>,
    },
    /// A TCP listener address is targeted by both a no-SNI frontend and at
    /// least one SNI-scoped frontend. An SNI-enabled listener prereads the
    /// ClientHello before choosing a backend; a raw-TCP fallback frontend
    /// with no SNI to match against would be unreachable for any client
    /// that doesn't send SNI, and ambiguous for any that does, so the two
    /// shapes cannot share a listener.
    #[error(
        "TCP listener {address} is targeted by both a no-SNI frontend and at least one \
         SNI-scoped frontend: an SNI-enabled listener must not also have a raw-TCP fallback \
         frontend on the same address"
    )]
    TcpListenerMixesSniAndNoSni { address: SocketAddr },
    /// `sni_preread_timeout` on a TCP listener exceeds that listener's
    /// `front_timeout`. The preread phase is bounded by the frontend's own
    /// inactivity timeout, so a preread budget longer than the timeout that
    /// would kill the connection anyway can never fully elapse — it is
    /// either a config mistake or silently dead configuration.
    #[error(
        "sni_preread_timeout = {sni_preread_timeout}s on TCP listener {address} exceeds its \
         front_timeout = {front_timeout}s: the preread phase cannot outlive the frontend \
         inactivity timeout that would already have closed the connection"
    )]
    SniPrereadTimeoutExceedsFrontTimeout {
        address: SocketAddr,
        sni_preread_timeout: u32,
        front_timeout: u32,
    },
    /// `sni_preread_max_bytes` on a TCP listener targeted by at least one
    /// SNI frontend exceeds the global `buffer_size`. The preread buffer is
    /// carved out of the same per-session buffer the proxy uses for
    /// relaying, so a preread ceiling above `buffer_size` can never be
    /// reached in practice and signals a misconfiguration.
    #[error(
        "sni_preread_max_bytes = {sni_preread_max_bytes} on TCP listener {address} exceeds \
         buffer_size = {buffer_size}: raise buffer_size to >= {sni_preread_max_bytes} or lower \
         sni_preread_max_bytes"
    )]
    SniPrereadMaxBytesExceedsBufferSize {
        address: SocketAddr,
        sni_preread_max_bytes: u32,
        buffer_size: u64,
    },
    /// `sni_preread_max_bytes` on a TCP listener targeted by at least one
    /// SNI frontend is below [`MIN_SNI_PREREAD_MAX_BYTES`]. `0` in
    /// particular makes the preread shell issue zero-length reads that can
    /// never make progress -- the session spins until the event-loop
    /// iteration guard (`MAX_LOOP_ITERATIONS`) trips instead of ever
    /// completing a preread decision. The floor is a full TLS record
    /// header (1-byte `ContentType` + 2-byte `ProtocolVersion` + 2-byte
    /// length, RFC 8446 §5.1): below that, the shell cannot even learn how
    /// many more bytes to wait for.
    #[error(
        "sni_preread_max_bytes = {sni_preread_max_bytes} on TCP listener {address} is below the \
         minimum of {minimum} bytes (a full TLS record header): the preread shell could never \
         read enough bytes to make progress. Raise sni_preread_max_bytes to >= {minimum}"
    )]
    SniPrereadMaxBytesTooSmall {
        address: SocketAddr,
        sni_preread_max_bytes: u32,
        minimum: u32,
    },
    /// A backend `address` of the configuration file is neither a socket
    /// address nor a `host:port` that resolves to at least one address
    /// (sozu-proxy/sozu#347). Names are resolved once, when the file is
    /// loaded at startup or by `sozu reload`.
    #[error(
        "cluster {cluster_id}: cannot resolve backend address {address:?}: {reason}. \
         Expected an IP:port socket address or a resolvable host:port"
    )]
    BackendAddressResolution {
        cluster_id: String,
        address: String,
        reason: String,
    },
}

/// Config-facing mutual-TLS (client certificate authentication) mode, parsed
/// from the `client_auth` key of an HTTPS listener's TOML section. Serializes as
/// lowercase (`"none"` / `"optional"` / `"required"`) so operators write the
/// documented values rather than the protobuf enum's `SCREAMING_SNAKE_CASE`.
/// Maps to the wire [`ClientAuthMode`] in [`ListenerBuilder::to_tls`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuthConfig {
    #[default]
    None,
    Optional,
    Required,
}

impl From<ClientAuthConfig> for ClientAuthMode {
    fn from(value: ClientAuthConfig) -> Self {
        match value {
            ClientAuthConfig::None => ClientAuthMode::ClientAuthNone,
            ClientAuthConfig::Optional => ClientAuthMode::ClientAuthOptional,
            ClientAuthConfig::Required => ClientAuthMode::ClientAuthRequired,
        }
    }
}

/// `on_error` of a cluster in the configuration file, spelled `"backoff"` or
/// `"mark_down"`. Maps to the wire [`OnError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOnError {
    Backoff,
    MarkDown,
}

impl From<FileOnError> for OnError {
    fn from(value: FileOnError) -> Self {
        match value {
            FileOnError::Backoff => OnError::Backoff,
            FileOnError::MarkDown => OnError::MarkDown,
        }
    }
}

/// `observe` of a cluster in the configuration file, spelled `"connect"`,
/// `"layer4"` or `"layer7"`. Maps to the wire [`ObserveMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileObserve {
    Connect,
    Layer4,
    Layer7,
}

impl From<FileObserve> for ObserveMode {
    fn from(value: FileObserve) -> Self {
        match value {
            FileObserve::Connect => ObserveMode::Connect,
            FileObserve::Layer4 => ObserveMode::Layer4,
            FileObserve::Layer7 => ObserveMode::Layer7,
        }
    }
}

/// An HTTP, HTTPS or TCP listener as parsed from the `Listeners` section in the toml
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenerBuilder {
    pub address: SocketAddr,
    /// Network interface the listening socket is bound to with
    /// `SO_BINDTODEVICE` (e.g. `"wg0"`), for an address that is not known
    /// ahead. Linux only: refused at config load on any other platform. Part
    /// of the listener identity, so two listeners may share an `address` on
    /// different interfaces.
    pub interface: Option<String>,
    pub protocol: Option<ListenerProtocol>,
    pub public_address: Option<SocketAddr>,
    pub answer_301: Option<String>,
    pub answer_400: Option<String>,
    pub answer_401: Option<String>,
    pub answer_404: Option<String>,
    pub answer_408: Option<String>,
    pub answer_413: Option<String>,
    /// RFC 9110 §15.5.20 — returned when the request's `:authority` / `Host`
    /// host does not match the TLS SNI negotiated for this connection.
    pub answer_421: Option<String>,
    pub answer_502: Option<String>,
    pub answer_503: Option<String>,
    pub answer_504: Option<String>,
    pub answer_507: Option<String>,
    /// RFC 6585 §4 — emitted when a request would have reached a backend
    /// but the per-(cluster, source-IP) connection limit is full. Honoured
    /// like the other deprecated `answer_NNN` fields: copies into the
    /// listener-level `answers` map at the matching status.
    pub answer_429: Option<String>,
    /// TLS 1.2 and TLS 1.3 when it is absent or empty.
    pub tls_versions: Option<Vec<TlsVersion>>,
    /// The suites of every TLS version, by their rustls name:
    /// [`DEFAULT_CIPHER_LIST`] when it is absent or empty.
    pub cipher_list: Option<Vec<String>>,
    /// Has no effect, and [`ListenerBuilder::to_tls`] says so when it is set.
    /// It listed the TLS 1.3 suites when Sōzu used OpenSSL, which takes them
    /// apart from the others.
    pub cipher_suites: Option<Vec<String>>,
    pub groups_list: Option<Vec<String>>,
    pub expect_proxy: Option<bool>,
    #[serde(default = "default_sticky_name")]
    pub sticky_name: String,
    pub certificate: Option<String>,
    pub certificate_chain: Option<String>,
    pub key: Option<String>,
    /// maximum time of inactivity for a frontend socket
    pub front_timeout: Option<u32>,
    /// maximum time of inactivity for a backend socket
    pub back_timeout: Option<u32>,
    /// maximum time to connect to a backend server
    pub connect_timeout: Option<u32>,
    /// maximum time to receive the head of an HTTP/1.1 request, in seconds
    pub request_timeout: Option<u32>,
    /// A [Config] to pull defaults from
    pub config: Option<Config>,
    /// Number of TLS 1.3 tickets to send to a client when establishing a connection.
    /// The ticket allow the client to resume a session. This protects the client
    /// agains session tracking. Defaults to 4.
    pub send_tls13_tickets: Option<u64>,
    /// ALPN protocols to advertise during TLS handshake, in order of preference.
    /// Valid values: "h2", "http/1.1". Defaults to ["h2", "http/1.1"].
    pub alpn_protocols: Option<Vec<String>>,
    /// H2 flood detection: max RST_STREAM frames per second window (CVE-2023-44487, CVE-2019-9514)
    pub h2_max_rst_stream_per_window: Option<u32>,
    /// H2 flood detection: max PING frames per second window (CVE-2019-9512)
    pub h2_max_ping_per_window: Option<u32>,
    /// H2 flood detection: max SETTINGS frames per second window (CVE-2019-9515)
    pub h2_max_settings_per_window: Option<u32>,
    /// H2 flood detection: max empty DATA frames per second window (CVE-2019-9518)
    pub h2_max_empty_data_per_window: Option<u32>,
    /// H2 flood detection: max unsolicited connection-level (stream 0)
    /// WINDOW_UPDATE frames per sliding window — each DATA frame the proxy
    /// sends entitles the peer to two that are not counted. Caps non-zero
    /// stream-0 WINDOW_UPDATE floods that would otherwise stay under the
    /// generic glitch counter. Default: 2000.
    pub h2_max_window_update_stream0_per_window: Option<u32>,
    /// Name of the correlation header Sozu injects into every request and
    /// response. Default: `Sozu-Id`. Operators can rebrand (e.g. `X-Edge-Id`)
    /// without touching code.
    pub sozu_id_header: Option<String>,
    /// H2 flood detection: max CONTINUATION frames per header block (CVE-2024-27316)
    pub h2_max_continuation_frames: Option<u32>,
    /// H2 flood detection: max accumulated protocol anomalies before
    /// ENHANCE_YOUR_CALM. Default: 2000.
    pub h2_max_glitch_count: Option<u32>,
    /// H2 connection-level receive window size in bytes (RFC 9113 §6.9.2). Default: 16777216 (16 MiB).
    pub h2_initial_connection_window: Option<u32>,
    /// Maximum concurrent H2 streams (SETTINGS_MAX_CONCURRENT_STREAMS). Default: 100.
    pub h2_max_concurrent_streams: Option<u32>,
    /// Shrink threshold ratio for recycled stream slots. Default: 2.
    pub h2_stream_shrink_ratio: Option<u32>,
    /// H2 flood detection: floor of the connection-lifetime cap on RST_STREAM
    /// frames received (CVE-2023-44487); trips once the count exceeds this
    /// value and the resets received after a response started or on a closed
    /// stream exceed the streams a backend answered. Default: 200000.
    pub h2_max_rst_stream_lifetime: Option<u64>,
    /// H2 flood detection: floor of the cap on "abusive" (pre-response-start)
    /// RST_STREAM frames (Rapid Reset signature, CVE-2023-44487); trips once
    /// the count exceeds this value and more than half of the
    /// backend-routed streams were reset before their response.
    /// Default: 1000.
    pub h2_max_rst_stream_abusive_lifetime: Option<u64>,
    /// H2 flood detection: floor of the cap on **server-emitted** RST_STREAM
    /// frames the peer provoked (CVE-2025-8671 "MadeYouReset"); trips once the
    /// count exceeds this value and more than half of the
    /// backend-routed streams were reset before their response. Resets
    /// Sōzu decides on its own and `NoError` resets are not counted.
    /// Default: 10000.
    pub h2_max_rst_stream_emitted_lifetime: Option<u64>,
    /// H2 flood detection: maximum accumulated HPACK-decoded header list
    /// size per request. Sōzu announces it to the peer
    /// (SETTINGS_MAX_HEADER_LIST_SIZE, RFC 9113 §6.5.2) and enforces it. The
    /// head of a request must also fit in `buffer_size`.
    /// Default: 65536.
    pub h2_max_header_list_size: Option<u32>,
    /// Maximum HPACK dynamic table size (SETTINGS_HEADER_TABLE_SIZE) accepted
    /// from the peer. Caps the value the peer advertises in SETTINGS frames to
    /// prevent unbounded HPACK encoder memory growth. Default: 65536.
    pub h2_max_header_table_size: Option<u32>,
    /// Maximum number of materialized header fields per request — HPACK fields
    /// plus expanded cookie crumbs (RFC 9113 §8.2.3). Bounds the HPACK
    /// indexed-reference header bomb. Default: 128.
    pub h2_max_header_fields: Option<u32>,
    /// H2 flood detection: share, in percent, of the pre-response RST_STREAM
    /// cap's floor (`h2_max_rst_stream_abusive_lifetime`) at which a
    /// connection refuses new client streams with `REFUSED_STREAM`
    /// (retryable, RFC 9113 §8.7) and keeps serving its open streams. `0`
    /// disables it; `100` or more never engages it before the cap.
    /// Default: 50.
    pub h2_stream_refusal_percent: Option<u32>,
    /// Per-stream idle timeout, in seconds. An open H2 stream that makes no
    /// forward progress for this duration is cancelled (RST_STREAM / CANCEL)
    /// to defend against slow-multiplex Slowloris. Unset, it inherits
    /// `back_timeout`, floored at 30, and a silent stream has the time to
    /// connect to the backends on top (46.5 with the default timeouts); an
    /// explicit value wins, `0` meaning 1.
    pub h2_stream_idle_timeout_seconds: Option<u32>,
    /// How long an H2 stream past `h2_stream_idle_timeout_seconds` may stay until
    /// what its peer already sent is read, in seconds: a worker that was held up may
    /// have it unread. `0` judges the stream at once. At most
    /// `h2_stream_idle_timeout_seconds`, or 30 when that one is unset. Default: 1.
    pub h2_stream_read_grace_seconds: Option<u32>,
    /// Maximum wall-clock seconds to wait for in-flight H2 streams after
    /// `GOAWAY(NO_ERROR)` has been sent during soft-stop. Once the deadline
    /// elapses the connection is forcibly closed with a final GOAWAY. Set to
    /// `0` to wait for streams to finish (no forced close). Default: 5.
    pub h2_graceful_shutdown_deadline_seconds: Option<u32>,
    /// How long, in seconds, a soft stop lets a TCP session (on a TCP
    /// listener) or an upgraded WebSocket session (on an HTTP or HTTPS
    /// listener) keep forwarding, counted from the soft stop. The session
    /// closes when either peer closes it or when this deadline elapses.
    /// Unset or `0`: such a session closes on the first pass of the soft
    /// stop, as it always has. Not supported on UDP listeners.
    pub drain_timeout_seconds: Option<u32>,
    /// The peers allowed to send this listener a PROXY protocol header: IP
    /// addresses and networks in CIDR notation (`192.0.2.7`, `10.0.0.0/8`,
    /// `fd00::/8`). Requires `expect_proxy = true`. A connection from any
    /// other peer is closed when it is accepted. Unset or empty: any peer
    /// may send the header, so the listener must be reachable by the trusted
    /// load balancer only. See [`crate::trusted_sources`]. Not supported on
    /// UDP listeners.
    pub proxy_protocol_trusted_sources: Option<Vec<String>>,
    /// When true, the `:authority` / `Host` of every HTTP request served on
    /// this listener must be a name the certificate of its TLS connection
    /// covers, wildcards included, or the SNI itself when no certificate
    /// covers the SNI (CWE-346 / CWE-444). Applies to HTTPS listeners only.
    /// Default: true.
    pub strict_sni_binding: Option<bool>,
    /// When true, this HTTPS listener only accepts HTTP/2 connections;
    /// clients that do not negotiate `h2` via TLS ALPN (including those
    /// that omit ALPN entirely) are dropped at handshake instead of
    /// silently downgrading to HTTP/1.1. Default: false.
    pub disable_http11: Option<bool>,
    /// When true, any client-supplied `X-Real-IP` header is stripped from
    /// requests before forwarding (anti-spoofing). Independently combinable
    /// with `send_x_real_ip`. Default: false.
    pub elide_x_real_ip: Option<bool>,
    /// When true, a proxy-generated `X-Real-IP` header carrying the
    /// connection peer IP (post-PROXY-v2 unwrap, i.e. the original client
    /// IP) is appended to every forwarded request. Independently combinable
    /// with `elide_x_real_ip`. Default: false.
    pub send_x_real_ip: Option<bool>,
    /// When true, this HTTP listener serves cleartext HTTP/2 (h2c) to a
    /// client whose first bytes are the HTTP/2 connection preface (RFC 9113
    /// §3.3, prior knowledge); every other connection stays HTTP/1.x. Applies
    /// to HTTP listeners only. Default: false.
    pub h2c_prior_knowledge: Option<bool>,
    /// Which forwarding header family this listener adds to every forwarded
    /// request (see [`ForwardedHeadersMode`]). Independent of
    /// `elide_x_real_ip` and `send_x_real_ip`. Default: `both`.
    pub forwarded_headers: Option<ForwardedHeadersMode>,
    /// When true, the forwarding headers a client sends are removed instead
    /// of trusted: `X-Forwarded-Proto`, `X-Forwarded-Port`,
    /// `X-Forwarded-Host`, `X-Real-IP`, the correlation header
    /// (`sozu_id_header`), and their spellings with `_` for `-`, as well as
    /// `X-Forwarded-For` spelled that way. Sōzu then adds its own values;
    /// the `X-Forwarded-For` and `Forwarded` chains are still extended. For
    /// a listener clients reach directly. HTTP and HTTPS listeners only.
    /// Default: false.
    pub elide_client_forwarding_headers: Option<bool>,
    /// Per-status HTTP answer templates at listener scope — the **global
    /// default** that fires whenever no cluster-level override matches.
    /// Map key is the HTTP status code (e.g. `"503"`). A `file://<path>`
    /// value names a file, read when the configuration loads; any other
    /// value is the template itself, see [`resolve_answer_source`]. Loaded
    /// into [`HttpListenerConfig::answers`] / [`HttpsListenerConfig::answers`]
    /// at build time via [`load_answers`].
    ///
    /// Cluster-level [`FileClusterConfig::answers`] entries override the
    /// matching status here for requests routed to that cluster.
    ///
    /// The deprecated per-status `answer_NNN` fields are still honoured
    /// for backwards compatibility but are equivalent to a one-line entry
    /// in this map; new configs should prefer `[listeners.answers]`.
    pub answers: Option<BTreeMap<String, String>>,
    /// Listener-default HSTS (RFC 6797) policy. When set, every HTTPS
    /// frontend on this listener that does not declare its own
    /// `[clusters.<id>.frontends.hsts]` table inherits this value. Per RFC
    /// 6797 §7.2 HSTS is rejected on HTTP listeners at config-load time;
    /// this field is only meaningful for HTTPS listeners. Defaults to
    /// `None` (no HSTS). In TOML it is
    /// `hsts = { … }` among the listener's keys or `[listeners.hsts]` after
    /// the last one; a bare `[hsts]` header is a root table instead.
    pub hsts: Option<FileHstsConfig>,
    /// UDP listener only: maximum received datagram size, in bytes. Capped
    /// at the effective `buffer_size` at config-load (clamp + warn when
    /// larger). Defaults to [`DEFAULT_UDP_MAX_RX_DATAGRAM_SIZE`].
    pub max_rx_datagram_size: Option<u32>,
    /// UDP listener only: maximum number of concurrent flows. `0` (the
    /// default) selects the runtime auto policy (~70% soft RLIMIT_NOFILE);
    /// a warning is emitted at config-load when an explicit value exceeds
    /// that bound.
    pub max_flows: Option<u32>,
    /// TCP listener only: time allowed to receive enough bytes of the TLS
    /// ClientHello to read the SNI extension, in seconds. Only meaningful
    /// when at least one SNI-scoped frontend targets this listener.
    /// Defaults to [`DEFAULT_SNI_PREREAD_TIMEOUT`].
    pub sni_preread_timeout: Option<u32>,
    /// TCP listener only: maximum number of bytes buffered while prereading
    /// the TLS ClientHello looking for the SNI extension. Only meaningful
    /// when at least one SNI-scoped frontend targets this listener; must
    /// not exceed the global `buffer_size` (validated at config-load).
    /// Defaults to [`DEFAULT_SNI_PREREAD_MAX_BYTES`].
    pub sni_preread_max_bytes: Option<u32>,
    /// HTTPS listener only: mutual TLS (client certificate authentication)
    /// mode (`none` / `optional` / `required`). Absent and `none` both keep the
    /// historical no-client-auth behavior.
    pub client_auth: Option<ClientAuthConfig>,
    /// HTTPS listener only: filesystem paths to PEM-encoded trusted CA
    /// certificates a client certificate must chain to. Loaded at
    /// config-materialization time (like `certificate`/`key`) and inlined as
    /// PEM into the resulting [`HttpsListenerConfig`].
    pub client_ca_certificates: Option<Vec<String>>,
    /// HTTPS listener only: filesystem paths to PEM-encoded CRLs used to
    /// reject revoked client certificates. Loaded alongside
    /// `client_ca_certificates`.
    pub client_ca_crls: Option<Vec<String>>,
}

pub fn default_sticky_name() -> String {
    DEFAULT_STICKY_NAME.to_string()
}

/// The `h2_stream_read_grace_seconds` of a listener that does not set it.
pub const DEFAULT_H2_STREAM_READ_GRACE_SECONDS: u32 = 1;

/// The most that `h2_stream_read_grace_seconds` can be: the deadline it comes after, as
/// the listener applies it (`0` acts as 1), or its floor of 30 when it is unset.
pub fn h2_stream_read_grace_maximum(h2_stream_idle_timeout_seconds: Option<u32>) -> u32 {
    h2_stream_idle_timeout_seconds.map_or(30, |seconds| seconds.max(1))
}

impl ListenerBuilder {
    /// starts building an HTTP Listener with config values for timeouts,
    /// or defaults if no config is provided
    pub fn new_http(address: SocketAddress) -> ListenerBuilder {
        Self::new(address, ListenerProtocol::Http)
    }

    /// starts building an HTTPS Listener with config values for timeouts,
    /// or defaults if no config is provided
    pub fn new_tcp(address: SocketAddress) -> ListenerBuilder {
        Self::new(address, ListenerProtocol::Tcp)
    }

    /// starts building a TCP Listener with config values for timeouts,
    /// or defaults if no config is provided
    pub fn new_https(address: SocketAddress) -> ListenerBuilder {
        Self::new(address, ListenerProtocol::Https)
    }

    /// starts building a UDP Listener with config values for timeouts,
    /// or defaults if no config is provided
    pub fn new_udp(address: SocketAddress) -> ListenerBuilder {
        Self::new(address, ListenerProtocol::Udp)
    }

    /// starts building a Listener
    fn new(address: SocketAddress, protocol: ListenerProtocol) -> ListenerBuilder {
        ListenerBuilder {
            address: address.into(),
            interface: None,
            answer_301: None,
            answer_401: None,
            answer_400: None,
            answer_404: None,
            answer_408: None,
            answer_413: None,
            answer_421: None,
            answer_502: None,
            answer_503: None,
            answer_504: None,
            answer_507: None,
            answer_429: None,
            back_timeout: None,
            certificate_chain: None,
            certificate: None,
            cipher_list: None,
            cipher_suites: None,
            groups_list: None,
            config: None,
            connect_timeout: None,
            expect_proxy: None,
            front_timeout: None,
            key: None,
            protocol: Some(protocol),
            public_address: None,
            request_timeout: None,
            send_tls13_tickets: None,
            sticky_name: DEFAULT_STICKY_NAME.to_string(),
            tls_versions: None,
            alpn_protocols: None,
            h2_max_rst_stream_per_window: None,
            h2_max_ping_per_window: None,
            h2_max_settings_per_window: None,
            h2_max_empty_data_per_window: None,
            h2_max_window_update_stream0_per_window: None,
            sozu_id_header: None,
            h2_max_continuation_frames: None,
            h2_max_glitch_count: None,
            h2_initial_connection_window: None,
            h2_max_concurrent_streams: None,
            h2_stream_shrink_ratio: None,
            h2_max_rst_stream_lifetime: None,
            h2_max_rst_stream_abusive_lifetime: None,
            h2_max_rst_stream_emitted_lifetime: None,
            h2_max_header_list_size: None,
            h2_max_header_table_size: None,
            h2_max_header_fields: None,
            h2_stream_refusal_percent: None,
            h2_stream_idle_timeout_seconds: None,
            h2_stream_read_grace_seconds: None,
            h2_graceful_shutdown_deadline_seconds: None,
            drain_timeout_seconds: None,
            proxy_protocol_trusted_sources: None,
            strict_sni_binding: None,
            disable_http11: None,
            elide_x_real_ip: None,
            send_x_real_ip: None,
            h2c_prior_knowledge: None,
            forwarded_headers: None,
            elide_client_forwarding_headers: None,
            answers: None,
            hsts: None,
            max_rx_datagram_size: None,
            max_flows: None,
            sni_preread_timeout: None,
            sni_preread_max_bytes: None,
            client_auth: None,
            client_ca_certificates: None,
            client_ca_crls: None,
        }
    }

    /// Set the network interface the listener binds to; `None` clears it.
    pub fn with_interface<S>(&mut self, interface: Option<S>) -> &mut Self
    where
        S: ToString,
    {
        self.interface = interface.map(|interface| interface.to_string());
        self
    }

    /// The validated `interface`: a valid interface name, on a platform that
    /// can bind a socket to an interface.
    fn validated_interface(&self) -> Result<Option<String>, ConfigError> {
        if let Some(interface) = &self.interface {
            validate_listener_interface(interface).map_err(|error| {
                ConfigError::ListenerInterface {
                    address: self.address,
                    error,
                }
            })?;
        }
        Ok(self.interface.clone())
    }

    pub fn with_public_address(&mut self, public_address: Option<SocketAddr>) -> &mut Self {
        if let Some(address) = public_address {
            self.public_address = Some(address);
        }
        self
    }

    pub fn with_answer_404_path<S>(&mut self, answer_404_path: Option<S>) -> &mut Self
    where
        S: ToString,
    {
        if let Some(path) = answer_404_path {
            self.answer_404 = Some(path.to_string());
        }
        self
    }

    pub fn with_answer_503_path<S>(&mut self, answer_503_path: Option<S>) -> &mut Self
    where
        S: ToString,
    {
        if let Some(path) = answer_503_path {
            self.answer_503 = Some(path.to_string());
        }
        self
    }

    pub fn with_tls_versions(&mut self, tls_versions: Vec<TlsVersion>) -> &mut Self {
        self.tls_versions = Some(tls_versions);
        self
    }

    pub fn with_cipher_list(&mut self, cipher_list: Option<Vec<String>>) -> &mut Self {
        self.cipher_list = cipher_list;
        self
    }

    /// Has no effect on the suites: see [`ListenerBuilder::cipher_suites`].
    pub fn with_cipher_suites(&mut self, cipher_suites: Option<Vec<String>>) -> &mut Self {
        self.cipher_suites = cipher_suites;
        self
    }

    pub fn with_alpn_protocols(&mut self, alpn_protocols: Option<Vec<String>>) -> &mut Self {
        self.alpn_protocols = alpn_protocols;
        self
    }

    /// When true, strip any client-supplied `X-Real-IP` header from
    /// forwarded requests (anti-spoofing). Default: false.
    pub fn with_elide_x_real_ip(&mut self, elide_x_real_ip: bool) -> &mut Self {
        self.elide_x_real_ip = Some(elide_x_real_ip);
        self
    }

    /// When true, append a proxy-generated `X-Real-IP` header carrying the
    /// connection peer IP (post-PROXY-v2 unwrap) to every forwarded request.
    /// Default: false.
    pub fn with_send_x_real_ip(&mut self, send_x_real_ip: bool) -> &mut Self {
        self.send_x_real_ip = Some(send_x_real_ip);
        self
    }

    /// When true, serve cleartext HTTP/2 to a client that opens with the
    /// HTTP/2 connection preface (prior knowledge). HTTP listeners only.
    /// Default: false.
    pub fn with_h2c_prior_knowledge(&mut self, h2c_prior_knowledge: bool) -> &mut Self {
        self.h2c_prior_knowledge = Some(h2c_prior_knowledge);
        self
    }

    /// Which forwarding header family this listener adds to every forwarded
    /// request. Default: [`ForwardedHeadersMode::Both`].
    pub fn with_forwarded_headers(&mut self, forwarded_headers: ForwardedHeadersMode) -> &mut Self {
        self.forwarded_headers = Some(forwarded_headers);
        self
    }

    /// When true, remove the forwarding headers a client sends instead of
    /// trusting them (see [`ListenerBuilder::elide_client_forwarding_headers`]).
    /// Default: false.
    pub fn with_elide_client_forwarding_headers(&mut self, elide: bool) -> &mut Self {
        self.elide_client_forwarding_headers = Some(elide);
        self
    }

    pub fn with_expect_proxy(&mut self, expect_proxy: bool) -> &mut Self {
        self.expect_proxy = Some(expect_proxy);
        self
    }

    pub fn with_sticky_name<S>(&mut self, sticky_name: Option<S>) -> &mut Self
    where
        S: ToString,
    {
        if let Some(name) = sticky_name {
            self.sticky_name = name.to_string();
        }
        self
    }

    /// The path of the PEM file of the default certificate, which
    /// [`ListenerBuilder::to_tls`] reads. A worker does not serve the
    /// certificate of a listener: the configuration file gives it to the HTTPS
    /// frontends of the same address that have none, and a program that sends the
    /// listener itself adds its certificates with `AddCertificate`.
    pub fn with_certificate<S>(&mut self, certificate: S) -> &mut Self
    where
        S: ToString,
    {
        self.certificate = Some(certificate.to_string());
        self
    }

    /// The path of the PEM file of the certificates that link the one of
    /// [`ListenerBuilder::with_certificate`] to its authority, which
    /// [`ListenerBuilder::to_tls`] reads.
    pub fn with_certificate_chain(&mut self, certificate_chain: String) -> &mut Self {
        self.certificate_chain = Some(certificate_chain);
        self
    }

    /// The path of the PEM file of the private key of
    /// [`ListenerBuilder::with_certificate`], which [`ListenerBuilder::to_tls`]
    /// reads.
    pub fn with_key<S>(&mut self, key: S) -> &mut Self
    where
        S: ToString,
    {
        self.key = Some(key.to_string());
        self
    }

    pub fn with_front_timeout(&mut self, front_timeout: Option<u32>) -> &mut Self {
        self.front_timeout = front_timeout;
        self
    }

    pub fn with_back_timeout(&mut self, back_timeout: Option<u32>) -> &mut Self {
        self.back_timeout = back_timeout;
        self
    }

    pub fn with_connect_timeout(&mut self, connect_timeout: Option<u32>) -> &mut Self {
        self.connect_timeout = connect_timeout;
        self
    }

    pub fn with_request_timeout(&mut self, request_timeout: Option<u32>) -> &mut Self {
        self.request_timeout = request_timeout;
        self
    }

    /// Set the soft-stop drain of the listener's TCP or WebSocket sessions,
    /// in seconds; `None` leaves it unset (no drain).
    pub fn with_drain_timeout_seconds(&mut self, drain_timeout_seconds: Option<u32>) -> &mut Self {
        self.drain_timeout_seconds = drain_timeout_seconds;
        self
    }

    /// Set the peers allowed to send this listener a PROXY protocol header;
    /// `None` or an empty list lets any peer send it. The entries are
    /// checked when the listener is built.
    pub fn with_proxy_protocol_trusted_sources(
        &mut self,
        proxy_protocol_trusted_sources: Option<Vec<String>>,
    ) -> &mut Self {
        self.proxy_protocol_trusted_sources = proxy_protocol_trusted_sources;
        self
    }

    /// The `proxy_protocol_trusted_sources` of a TCP, HTTP or HTTPS listener,
    /// checked: every entry parses, and a list that names someone goes with
    /// `expect_proxy = true`. Returned as written, since the listener
    /// configuration carries the text and each worker parses it again.
    fn validated_proxy_protocol_trusted_sources(&self) -> Result<Vec<String>, ConfigError> {
        let sources = self
            .proxy_protocol_trusted_sources
            .clone()
            .unwrap_or_default();
        let parsed = TrustedSources::parse(&sources).map_err(|error| {
            ConfigError::ProxyProtocolTrustedSources {
                address: self.address,
                error,
            }
        })?;
        if !parsed.is_empty() && !self.expect_proxy.unwrap_or(false) {
            return Err(ConfigError::ProxyProtocolTrustedSourcesWithoutExpectProxy(
                self.address,
            ));
        }
        Ok(sources)
    }

    /// Register a single per-status answer template file path on this
    /// listener. The path is read off disk into the resulting listener's
    /// `answers` map at build time via [`load_answers`]. Repeated calls
    /// with the same status code overwrite the prior entry.
    pub fn with_answer<S, P>(&mut self, code: S, path: P) -> &mut Self
    where
        S: ToString,
        P: ToString,
    {
        self.answers
            .get_or_insert_with(BTreeMap::new)
            .insert(code.to_string(), path.to_string());
        self
    }

    /// Replace the listener-scope answer-template path map. See
    /// [`Self::with_answer`].
    pub fn with_answers(&mut self, answers: BTreeMap<String, String>) -> &mut Self {
        self.answers = Some(answers);
        self
    }

    /// Get the custom HTTP answers from the file system using the provided paths
    fn get_http_answers(&self) -> Result<Option<CustomHttpAnswers>, ConfigError> {
        let http_answers = CustomHttpAnswers {
            answer_301: read_http_answer_file(&self.answer_301)?,
            answer_400: read_http_answer_file(&self.answer_400)?,
            answer_401: read_http_answer_file(&self.answer_401)?,
            answer_404: read_http_answer_file(&self.answer_404)?,
            answer_408: read_http_answer_file(&self.answer_408)?,
            answer_413: read_http_answer_file(&self.answer_413)?,
            answer_421: read_http_answer_file(&self.answer_421)?,
            answer_502: read_http_answer_file(&self.answer_502)?,
            answer_503: read_http_answer_file(&self.answer_503)?,
            answer_504: read_http_answer_file(&self.answer_504)?,
            answer_507: read_http_answer_file(&self.answer_507)?,
            answer_429: read_http_answer_file(&self.answer_429)?,
        };
        Ok(Some(http_answers))
    }

    /// Build the proto-side `answers` map for this listener.
    ///
    /// Merges, in order:
    /// 1. legacy per-status `answer_NNN` fields (if set), so legacy state
    ///    files round-trip into the new shape;
    /// 2. the explicit `[listeners.answers]` map (loaded via [`load_answers`]),
    ///    so new entries take precedence over legacy ones.
    fn get_listener_answers(&self) -> Result<BTreeMap<String, String>, ConfigError> {
        let mut out = BTreeMap::new();

        // Pull bodies from the legacy per-status fields first so the new map
        // takes precedence on collision. Empty bodies are skipped to keep the
        // proto map minimal.
        macro_rules! merge_legacy {
            ($code:literal, $field:ident) => {
                if let Some(body) = read_http_answer_file(&self.$field)? {
                    out.insert($code.to_owned(), body);
                }
            };
        }
        merge_legacy!("301", answer_301);
        merge_legacy!("400", answer_400);
        merge_legacy!("401", answer_401);
        merge_legacy!("404", answer_404);
        merge_legacy!("408", answer_408);
        merge_legacy!("413", answer_413);
        merge_legacy!("421", answer_421);
        merge_legacy!("502", answer_502);
        merge_legacy!("503", answer_503);
        merge_legacy!("504", answer_504);
        merge_legacy!("507", answer_507);
        merge_legacy!("429", answer_429);

        if let Some(map) = &self.answers {
            let loaded = load_answers(map)?;
            out.extend(loaded);
        }
        Ok(out)
    }

    /// Assign the timeouts of the config to this listener, only if timeouts did not exist
    fn assign_config_timeouts(&mut self, config: &Config) {
        self.front_timeout = Some(self.front_timeout.unwrap_or(config.front_timeout));
        self.back_timeout = Some(self.back_timeout.unwrap_or(config.back_timeout));
        self.connect_timeout = Some(self.connect_timeout.unwrap_or(config.connect_timeout));
        self.request_timeout = Some(self.request_timeout.unwrap_or(config.request_timeout));
    }

    /// Reject an H2 knob the runtime cannot honour, before it reaches a
    /// listener config (sozu-proxy/sozu#1418).
    ///
    /// `UpdateHttp(s)Listener` has refused these values since the knobs
    /// existed (`validate_h2_flood_knobs_http`/`_https`, `crates/command/src/state.rs`)
    /// — the config file and `sozu listener <protocol> add` did not, so the same `0`
    /// an operator could not patch in, they could boot with. It reached
    /// `HttpListenerConfig` untouched, and `crates/proto/src/http.rs::get_h2_flood_config`
    /// handed it to the flood detector, whose `check_flood` compares
    /// `count > threshold`: the first event the counter saw was already a
    /// violation. For `h2_max_header_list_size`/`h2_max_header_fields`, which
    /// double as the HPACK decode budget, that is every request on the
    /// listener; for the per-window and lifetime frame counters it is the
    /// first client that sends the frame they count. Rejecting here rather
    /// than clamping at use keeps the operator's mistake visible — the error
    /// names the key, the value and the minimum.
    ///
    /// The field set and the minimums are deliberately the same as
    /// `validate_h2_flood_knobs_http`'s: a value one door refuses must not get
    /// in through the other. `h2_graceful_shutdown_deadline_seconds = 0` stays
    /// allowed there and here — it means "wait forever".
    fn validate_h2_thresholds(&self) -> Result<(), ConfigError> {
        macro_rules! require_at_least {
            ($builder:ident, $field:ident, $minimum:literal) => {
                if let Some(value) = $builder.$field
                    && u64::from(value) < $minimum
                {
                    return Err(ConfigError::H2ThresholdBelowMinimum {
                        address: $builder.address.to_string(),
                        key: stringify!($field),
                        value: u64::from(value),
                        minimum: $minimum,
                    });
                }
            };
        }
        crate::for_each_h2_knob_floor!(require_at_least, self);
        let maximum = h2_stream_read_grace_maximum(self.h2_stream_idle_timeout_seconds);
        match self.h2_stream_read_grace_seconds {
            Some(value) if value > maximum => Err(ConfigError::H2StreamReadGraceTooLong {
                address: self.address.to_string(),
                value,
                maximum,
            }),
            _ => Ok(()),
        }
    }

    /// Reject mTLS fields on a non-HTTPS listener. Client auth is an
    /// HTTPS-termination control; the HTTP/TCP/UDP conversions have no field to
    /// carry it, so an operator who sets it there must get a typed error rather
    /// than a silently unauthenticated listener.
    fn reject_client_auth_fields(&self, listener_kind: &str) -> Result<(), ConfigError> {
        let has_mtls = self
            .client_auth
            .is_some_and(|m| m != ClientAuthConfig::None)
            || self
                .client_ca_certificates
                .as_ref()
                .is_some_and(|v| !v.is_empty())
            || self.client_ca_crls.as_ref().is_some_and(|v| !v.is_empty());
        if has_mtls {
            return Err(ConfigError::ClientAuthOnNonHttps(format!(
                "{} listener {}",
                listener_kind, self.address
            )));
        }
        Ok(())
    }

    /// build an HTTP listener with config timeouts, using defaults if no config is provided
    pub fn to_http(&mut self, config: Option<&Config>) -> Result<HttpListenerConfig, ConfigError> {
        if self.protocol != Some(ListenerProtocol::Http) {
            return Err(ConfigError::WrongListenerProtocol {
                expected: ListenerProtocol::Http,
                found: self.protocol.to_owned(),
            });
        }
        self.reject_client_auth_fields("HTTP")?;

        self.validate_h2_thresholds()?;

        // RFC 6797 §7.2: `Strict-Transport-Security` MUST NOT appear on
        // plaintext-HTTP responses. Reject an `hsts` table on an HTTP
        // listener at config-load — `HttpListenerConfig` has no `hsts`
        // field, so silently dropping the operator's intent would be a
        // worse failure mode than a typed error here.
        if self.hsts.is_some() {
            return Err(ConfigError::HstsOnPlainHttp(format!(
                "HTTP listener {}",
                self.address
            )));
        }

        if let Some(config) = config {
            self.assign_config_timeouts(config);
        }

        let http_answers = self.get_http_answers()?;
        let answers = self.get_listener_answers()?;

        let interface = self.validated_interface()?;
        let proxy_protocol_trusted_sources = self.validated_proxy_protocol_trusted_sources()?;
        let configuration = HttpListenerConfig {
            address: self.address.into(),
            interface,
            public_address: self.public_address.map(|a| a.into()),
            expect_proxy: self.expect_proxy.unwrap_or(false),
            sticky_name: self.sticky_name.clone(),
            front_timeout: self.front_timeout.unwrap_or(DEFAULT_FRONT_TIMEOUT),
            back_timeout: self.back_timeout.unwrap_or(DEFAULT_BACK_TIMEOUT),
            connect_timeout: self.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT),
            request_timeout: self.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
            http_answers,
            answers,
            h2_max_rst_stream_per_window: self.h2_max_rst_stream_per_window,
            h2_max_ping_per_window: self.h2_max_ping_per_window,
            h2_max_settings_per_window: self.h2_max_settings_per_window,
            h2_max_empty_data_per_window: self.h2_max_empty_data_per_window,
            h2_max_window_update_stream0_per_window: self.h2_max_window_update_stream0_per_window,
            h2_max_continuation_frames: self.h2_max_continuation_frames,
            h2_max_glitch_count: self.h2_max_glitch_count,
            h2_initial_connection_window: self.h2_initial_connection_window,
            h2_max_concurrent_streams: self.h2_max_concurrent_streams,
            h2_stream_shrink_ratio: self.h2_stream_shrink_ratio,
            h2_max_rst_stream_lifetime: self.h2_max_rst_stream_lifetime,
            h2_max_rst_stream_abusive_lifetime: self.h2_max_rst_stream_abusive_lifetime,
            h2_max_rst_stream_emitted_lifetime: self.h2_max_rst_stream_emitted_lifetime,
            h2_max_header_list_size: self.h2_max_header_list_size,
            h2_max_header_table_size: self.h2_max_header_table_size,
            h2_max_header_fields: self.h2_max_header_fields,
            h2_stream_refusal_percent: self.h2_stream_refusal_percent,
            h2_stream_idle_timeout_seconds: self.h2_stream_idle_timeout_seconds,
            h2_stream_read_grace_seconds: self.h2_stream_read_grace_seconds,
            h2_graceful_shutdown_deadline_seconds: self.h2_graceful_shutdown_deadline_seconds,
            drain_timeout_seconds: self.drain_timeout_seconds,
            proxy_protocol_trusted_sources,
            sozu_id_header: self.sozu_id_header.clone(),
            elide_x_real_ip: Some(self.elide_x_real_ip.unwrap_or(false)),
            send_x_real_ip: Some(self.send_x_real_ip.unwrap_or(false)),
            forwarded_headers: Some(ForwardedHeaders::from(
                self.forwarded_headers.unwrap_or_default(),
            ) as i32),
            // Passed through as-is: a listener that never names the key
            // serializes exactly as before it existed.
            elide_client_forwarding_headers: self.elide_client_forwarding_headers,
            // Passed through as-is: unset stays absent on the wire, so a
            // listener that never names the key serializes exactly as before.
            h2c_prior_knowledge: self.h2c_prior_knowledge,
            ..Default::default()
        };

        // POST: the built listener binds exactly the address that was
        // requested — a listener whose address drifted here would bind the
        // wrong socket. (We reached this point only because the protocol guard
        // at entry confirmed this is an HTTP listener.)
        debug_assert_eq!(
            configuration.address,
            self.address.into(),
            "HTTP listener must bind the requested address"
        );
        Ok(configuration)
    }

    /// build an HTTPS listener using defaults if no config or values were provided upstream
    pub fn to_tls(&mut self, config: Option<&Config>) -> Result<HttpsListenerConfig, ConfigError> {
        if self.protocol != Some(ListenerProtocol::Https) {
            return Err(ConfigError::WrongListenerProtocol {
                expected: ListenerProtocol::Https,
                found: self.protocol.to_owned(),
            });
        }

        self.validate_h2_thresholds()?;

        let default_cipher_list = DEFAULT_CIPHER_LIST.into_iter().map(String::from).collect();

        let cipher_list = self.cipher_list.clone().unwrap_or(default_cipher_list);

        if self.cipher_suites.is_some() {
            warn_before_refusal(format_args!(
                "HTTPS listener {}: cipher_suites has no effect, cipher_list alone chooses the \
                 suites of TLS 1.2 and TLS 1.3: name them there",
                self.address
            ));
        }
        let cipher_suites = self
            .cipher_suites
            .clone()
            .unwrap_or_else(|| DEFAULT_CIPHER_LIST.into_iter().map(String::from).collect());

        let signature_algorithms: Vec<String> = DEFAULT_SIGNATURE_ALGORITHMS
            .into_iter()
            .map(String::from)
            .collect();

        let groups_list = self
            .groups_list
            .clone()
            .unwrap_or_else(|| DEFAULT_GROUPS_LIST.into_iter().map(String::from).collect());

        let alpn_protocols: Vec<String> = match &self.alpn_protocols {
            Some(protos) if !protos.is_empty() => {
                for proto in protos {
                    match proto.as_str() {
                        "h2" | "http/1.1" => {}
                        other => return Err(ConfigError::InvalidAlpnProtocol(other.to_owned())),
                    }
                }
                // disable_http11 + http/1.1 ALPN is a self-DoS — every
                // connection negotiates http/1.1 then is
                // immediately refused at `https.rs::upgrade_handshake`.
                // Reject the combination at config load.
                if self.disable_http11.unwrap_or(false) && protos.iter().any(|p| p == "http/1.1") {
                    return Err(ConfigError::DisableHttp11WithHttp11Alpn {
                        address: self.address.to_string(),
                    });
                }
                if !protos.iter().any(|p| p == "http/1.1") && self.disable_http11 != Some(true) {
                    warn!(
                        "HTTPS listener {}: alpn_protocols holds no \"http/1.1\". A client that \
                         offers protocols without \"h2\" fails its TLS handshake, but one that \
                         offers none is still served HTTP/1.1: set disable_http11 = true to \
                         refuse it too",
                        self.address
                    );
                }
                // Deduplicate while preserving order
                let mut seen = std::collections::HashSet::new();
                protos
                    .iter()
                    .filter(|p| seen.insert(p.as_str()))
                    .cloned()
                    .collect()
            }
            _ => {
                // Same self-DoS check on the default ALPN list (which
                // contains "http/1.1") — `disable_http11 = true` with the
                // implicit default ALPN must also be rejected.
                if self.disable_http11.unwrap_or(false)
                    && DEFAULT_ALPN_PROTOCOLS.contains(&"http/1.1")
                {
                    return Err(ConfigError::DisableHttp11WithHttp11Alpn {
                        address: self.address.to_string(),
                    });
                }
                DEFAULT_ALPN_PROTOCOLS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            }
        };

        // An empty list is what a caller that gathers the versions of a command
        // line has when none was typed. No listener can serve without one.
        let versions = match self.tls_versions.as_deref() {
            None | Some([]) => vec![TlsVersion::TlsV12 as i32, TlsVersion::TlsV13 as i32],
            Some(versions) => versions.iter().map(|version| *version as i32).collect(),
        };

        let key = self.key.as_ref().and_then(|path| {
            Config::load_file(path)
                .map_err(|e| {
                    error!("cannot load key at path '{}': {:?}", path, e);
                    e
                })
                .ok()
        });
        let certificate = self.certificate.as_ref().and_then(|path| {
            Config::load_file(path)
                .map_err(|e| {
                    error!("cannot load certificate at path '{}': {:?}", path, e);
                    e
                })
                .ok()
                .map(|certificate| only_certificates(path, certificate))
        });
        let certificate_chain = self
            .certificate_chain
            .as_ref()
            .and_then(|path| {
                Config::load_file(path)
                    .map_err(|e| {
                        error!("cannot load certificate chain at path '{}': {:?}", path, e);
                        e
                    })
                    .ok()
            })
            .map(|chain| {
                let (chain, ignored) = split_certificate_chain_and_tell(chain);
                if !ignored.is_empty() {
                    let path = self.certificate_chain.as_deref().unwrap_or_default();
                    warn!("certificate chain {}: {}", path, ignored);
                }
                chain
            })
            .unwrap_or_default();

        // mTLS: load the trusted-CA and CRL PEM bundles from disk, inlining
        // their contents (like `certificate`/`key` above). Any unreadable path
        // aborts materialization: a dropped CA would weaken trust, and a
        // dropped CRL would silently disable revocation for certificates the
        // operator meant to reject. Failing closed keeps client auth honest.
        //
        // Files are read only for OPTIONAL/REQUIRED. In NONE the runtime
        // ignores CA/CRL data, so a stale path left in the config must not
        // block the whole configuration from loading. That tolerance needs an
        // explicit `client_auth = "none"`: CA or CRL files with no mode at all
        // most likely mean the operator expected client authentication, and
        // the default would start the listener without it.
        let has_client_auth_files = self
            .client_ca_certificates
            .as_ref()
            .is_some_and(|paths| !paths.is_empty())
            || self
                .client_ca_crls
                .as_ref()
                .is_some_and(|paths| !paths.is_empty());
        match self.client_auth {
            None if has_client_auth_files => {
                return Err(ConfigError::ClientAuthModeMissing(format!(
                    "HTTPS listener {}",
                    self.address
                )));
            }
            Some(ClientAuthConfig::None) if has_client_auth_files => {
                warn!(
                    "HTTPS listener {}: client_auth is \"none\", so its client_ca_certificates \
                     and client_ca_crls are ignored and clients are not authenticated",
                    self.address
                );
            }
            _ => {}
        }
        let mode = self.client_auth.unwrap_or_default();
        let client_auth = self
            .client_auth
            .map(|mode| ClientAuthMode::from(mode) as i32);
        let load_pem_paths = |paths: &Option<Vec<String>>| -> Result<Vec<String>, ConfigError> {
            if mode == ClientAuthConfig::None {
                return Ok(Vec::new());
            }
            paths
                .as_ref()
                .map(|list| list.iter().map(|path| Config::load_file(path)).collect())
                .unwrap_or_else(|| Ok(Vec::new()))
        };
        let client_ca_certificates = load_pem_paths(&self.client_ca_certificates)?;
        let client_ca_crls = load_pem_paths(&self.client_ca_crls)?;

        let http_answers = self.get_http_answers()?;
        let answers = self.get_listener_answers()?;

        if let Some(config) = config {
            self.assign_config_timeouts(config);
        }

        let proxy_protocol_trusted_sources = self.validated_proxy_protocol_trusted_sources()?;
        let https_listener_config = HttpsListenerConfig {
            interface: self.validated_interface()?,
            address: self.address.into(),
            sticky_name: self.sticky_name.clone(),
            public_address: self.public_address.map(|a| a.into()),
            cipher_list,
            versions,
            expect_proxy: self.expect_proxy.unwrap_or(false),
            key,
            certificate,
            certificate_chain,
            front_timeout: self.front_timeout.unwrap_or(DEFAULT_FRONT_TIMEOUT),
            back_timeout: self.back_timeout.unwrap_or(DEFAULT_BACK_TIMEOUT),
            connect_timeout: self.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT),
            request_timeout: self.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
            cipher_suites,
            signature_algorithms,
            groups_list,
            active: false,
            send_tls13_tickets: self
                .send_tls13_tickets
                .unwrap_or(DEFAULT_SEND_TLS_13_TICKETS),
            http_answers,
            answers,
            alpn_protocols,
            h2_max_rst_stream_per_window: self.h2_max_rst_stream_per_window,
            h2_max_ping_per_window: self.h2_max_ping_per_window,
            h2_max_settings_per_window: self.h2_max_settings_per_window,
            h2_max_empty_data_per_window: self.h2_max_empty_data_per_window,
            h2_max_window_update_stream0_per_window: self.h2_max_window_update_stream0_per_window,
            h2_max_continuation_frames: self.h2_max_continuation_frames,
            h2_max_glitch_count: self.h2_max_glitch_count,
            h2_initial_connection_window: self.h2_initial_connection_window,
            h2_max_concurrent_streams: self.h2_max_concurrent_streams,
            h2_stream_shrink_ratio: self.h2_stream_shrink_ratio,
            h2_max_rst_stream_lifetime: self.h2_max_rst_stream_lifetime,
            h2_max_rst_stream_abusive_lifetime: self.h2_max_rst_stream_abusive_lifetime,
            h2_max_rst_stream_emitted_lifetime: self.h2_max_rst_stream_emitted_lifetime,
            h2_max_header_list_size: self.h2_max_header_list_size,
            h2_max_header_table_size: self.h2_max_header_table_size,
            h2_max_header_fields: self.h2_max_header_fields,
            h2_stream_refusal_percent: self.h2_stream_refusal_percent,
            strict_sni_binding: self.strict_sni_binding,
            disable_http11: self.disable_http11,
            h2_stream_idle_timeout_seconds: self.h2_stream_idle_timeout_seconds,
            h2_stream_read_grace_seconds: self.h2_stream_read_grace_seconds,
            h2_graceful_shutdown_deadline_seconds: self.h2_graceful_shutdown_deadline_seconds,
            drain_timeout_seconds: self.drain_timeout_seconds,
            proxy_protocol_trusted_sources,
            sozu_id_header: self.sozu_id_header.clone(),
            elide_x_real_ip: Some(self.elide_x_real_ip.unwrap_or(false)),
            send_x_real_ip: Some(self.send_x_real_ip.unwrap_or(false)),
            forwarded_headers: Some(ForwardedHeaders::from(
                self.forwarded_headers.unwrap_or_default(),
            ) as i32),
            // Passed through as-is: a listener that never names the key
            // serializes exactly as before it existed.
            elide_client_forwarding_headers: self.elide_client_forwarding_headers,
            hsts: match self.hsts.as_ref() {
                Some(h) => Some(h.to_proto("listener")?),
                None => None,
            },
            client_auth,
            client_ca_certificates,
            client_ca_crls,
        };

        // POST: the built listener binds the requested address and starts
        // inactive (the protocol guard at entry confirmed this is an HTTPS
        // listener).
        debug_assert_eq!(
            https_listener_config.address,
            self.address.into(),
            "HTTPS listener must bind the requested address"
        );
        debug_assert!(
            !https_listener_config.active,
            "a freshly built HTTPS listener must start inactive"
        );
        // POST: the resolved ALPN list is non-empty, contains only the two
        // protocols Sōzu speaks, and is duplicate-free — the validation/dedup
        // branches above are the sole producers, so a malformed list here would
        // mean an unvalidated path slipped through.
        debug_assert!(
            !https_listener_config.alpn_protocols.is_empty(),
            "resolved ALPN list must not be empty"
        );
        debug_assert!(
            https_listener_config
                .alpn_protocols
                .iter()
                .all(|p| p == "h2" || p == "http/1.1"),
            "resolved ALPN list must contain only h2 and http/1.1"
        );
        debug_assert!(
            {
                let mut seen = std::collections::HashSet::new();
                https_listener_config
                    .alpn_protocols
                    .iter()
                    .all(|p| seen.insert(p))
            },
            "resolved ALPN list must be duplicate-free"
        );
        // POST: disable_http11 + http/1.1 in ALPN is a self-DoS that the
        // validation above rejects — an Ok return must never carry that combo.
        debug_assert!(
            !(self.disable_http11.unwrap_or(false)
                && https_listener_config
                    .alpn_protocols
                    .iter()
                    .any(|p| p == "http/1.1")),
            "disable_http11 with http/1.1 in ALPN must have been rejected"
        );
        Ok(https_listener_config)
    }

    /// build an HTTPS listener using defaults if no config or values were provided upstream
    pub fn to_tcp(&mut self, config: Option<&Config>) -> Result<TcpListenerConfig, ConfigError> {
        if self.protocol != Some(ListenerProtocol::Tcp) {
            return Err(ConfigError::WrongListenerProtocol {
                expected: ListenerProtocol::Tcp,
                found: self.protocol.to_owned(),
            });
        }
        self.reject_client_auth_fields("TCP")?;

        if let Some(config) = config {
            self.assign_config_timeouts(config);
        }

        let proxy_protocol_trusted_sources = self.validated_proxy_protocol_trusted_sources()?;
        let tcp_listener_config = TcpListenerConfig {
            interface: self.validated_interface()?,
            address: self.address.into(),
            public_address: self.public_address.map(|a| a.into()),
            expect_proxy: self.expect_proxy.unwrap_or(false),
            front_timeout: self.front_timeout.unwrap_or(DEFAULT_FRONT_TIMEOUT),
            back_timeout: self.back_timeout.unwrap_or(DEFAULT_BACK_TIMEOUT),
            connect_timeout: self.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT),
            active: false,
            sni_preread_timeout: Some(
                self.sni_preread_timeout
                    .unwrap_or(DEFAULT_SNI_PREREAD_TIMEOUT),
            ),
            sni_preread_max_bytes: Some(
                self.sni_preread_max_bytes
                    .unwrap_or(DEFAULT_SNI_PREREAD_MAX_BYTES),
            ),
            // Passed through as-is: unset stays absent on the wire, so a
            // listener that never names the key serializes exactly as before.
            drain_timeout_seconds: self.drain_timeout_seconds,
            proxy_protocol_trusted_sources,
        };

        // POST: the built listener binds exactly the requested address and is
        // created inactive (activation is a later, explicit step).
        debug_assert_eq!(
            tcp_listener_config.address,
            self.address.into(),
            "TCP listener must bind the requested address"
        );
        debug_assert!(
            !tcp_listener_config.active,
            "a freshly built TCP listener must start inactive"
        );
        Ok(tcp_listener_config)
    }

    /// build a UDP listener. UDP has no `connect_timeout`; flows are keyed by
    /// 4-tuple and torn down on idle.
    ///
    /// Timeouts: an unset `front_timeout` / `back_timeout` falls back to the
    /// UDP-specific defaults ([`DEFAULT_UDP_FRONT_TIMEOUT`] /
    /// [`DEFAULT_UDP_BACK_TIMEOUT`], both 30 s) — *not* the global HTTP/TCP
    /// `front_timeout` (60 s) / `back_timeout`. This keeps the effective
    /// default in lock-step with the CLI help and the proto
    /// `UdpListenerConfig` defaults (both 30 s). The global config is consulted
    /// only for `buffer_size` (the `max_rx_datagram_size` cap).
    ///
    /// Validation:
    /// * `expect_proxy = true` emits a warning and does nothing: a UDP
    ///   listener reads no PROXY protocol header from its clients.
    /// * `max_rx_datagram_size` is clamped to the effective `buffer_size`
    ///   (with a warning) so a datagram can never exceed the pool buffer.
    /// * an explicit non-zero `max_flows` that exceeds ~70% of the soft
    ///   `RLIMIT_NOFILE` emits a warning (the per-flow connected sockets
    ///   would otherwise risk EMFILE).
    pub fn to_udp(&mut self, config: Option<&Config>) -> Result<UdpListenerConfig, ConfigError> {
        if self.protocol != Some(ListenerProtocol::Udp) {
            return Err(ConfigError::WrongListenerProtocol {
                expected: ListenerProtocol::Udp,
                found: self.protocol.to_owned(),
            });
        }
        self.reject_client_auth_fields("UDP")?;
        // A soft stop closes every UDP flow at once (`UdpProxy::notify`'s
        // `SoftStop` arm, `crates/proto/src/udp.rs`) and `UdpListenerConfig` has no
        // field to carry a drain: refuse the key rather than drop it.
        if self
            .drain_timeout_seconds
            .is_some_and(|seconds| seconds > 0)
        {
            return Err(ConfigError::DrainTimeoutOnUdp(self.address.to_string()));
        }
        // A UDP listener reads no PROXY protocol header from its clients, so
        // the list would restrict nothing: refuse it rather than drop it.
        if self
            .proxy_protocol_trusted_sources
            .as_ref()
            .is_some_and(|sources| !sources.is_empty())
        {
            return Err(ConfigError::ProxyProtocolTrustedSourcesOnUdp(
                self.address.to_string(),
            ));
        }
        // Warned about and not refused, unlike the two keys above: files that
        // set it have always been loaded.
        if self.expect_proxy == Some(true) {
            warn_before_refusal(format_args!(
                "UDP listener {}: expect_proxy = true is ignored, a UDP listener reads no PROXY \
                     protocol header. One sent by a client reaches the backend as payload",
                self.address
            ));
        }

        let mut max_rx_datagram_size = self
            .max_rx_datagram_size
            .unwrap_or(DEFAULT_UDP_MAX_RX_DATAGRAM_SIZE);
        let buffer_size = config.map(|c| c.buffer_size).unwrap_or(DEFAULT_BUFFER_SIZE);
        if u64::from(max_rx_datagram_size) > buffer_size {
            warn!(
                "UDP listener {}: max_rx_datagram_size = {} exceeds buffer_size = {}, clamping to buffer_size",
                self.address, max_rx_datagram_size, buffer_size
            );
            max_rx_datagram_size = buffer_size as u32;
        }

        let max_flows = self.max_flows.unwrap_or(DEFAULT_UDP_MAX_FLOWS);
        if max_flows > 0
            && let Some(soft_limit) = soft_rlimit_nofile()
        {
            let advisory = soft_limit.saturating_mul(7) / 10;
            if u64::from(max_flows) > advisory {
                warn!(
                    "UDP listener {}: max_flows = {} exceeds ~70% of the soft RLIMIT_NOFILE ({}); \
                         per-flow connected sockets may hit EMFILE",
                    self.address, max_flows, advisory
                );
            }
        }

        Ok(UdpListenerConfig {
            interface: self.validated_interface()?,
            address: self.address.into(),
            public_address: self.public_address.map(|a| a.into()),
            front_timeout: self.front_timeout.unwrap_or(DEFAULT_UDP_FRONT_TIMEOUT),
            back_timeout: self.back_timeout.unwrap_or(DEFAULT_UDP_BACK_TIMEOUT),
            max_rx_datagram_size,
            max_flows,
            active: false,
        })
    }
}

/// Read the soft `RLIMIT_NOFILE` (max open file descriptors). It is the
/// advisory ceiling for `max_flows` on UDP listeners, and a worker takes its
/// share when `max_flows` is `0`. Returns `None` when the limit cannot be read,
/// so callers skip the advisory check rather than failing config-load.
pub fn soft_rlimit_nofile() -> Option<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` writes into the provided `rlimit` out-parameter and
    // does not retain the pointer. A non-zero return means failure, in which
    // case we ignore the (uninitialised-by-contract) value and return None.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    if rc == 0 {
        // `rlim_t` is a signed integer on FreeBSD, and `u64` on Linux.
        #[allow(clippy::useless_conversion)]
        u64::try_from(limit.rlim_cur).ok()
    } else {
        None
    }
}

/// read a custom HTTP answer from a file
fn read_http_answer_file(path: &Option<String>) -> Result<Option<String>, ConfigError> {
    match path {
        Some(path) => {
            let mut content = String::new();
            let mut file = File::open(path).map_err(|io_error| ConfigError::FileOpen {
                path_to_open: path.to_owned(),
                io_error,
            })?;

            file.read_to_string(&mut content)
                .map_err(|io_error| ConfigError::FileRead {
                    path_to_read: path.to_owned(),
                    io_error,
                })?;

            Ok(Some(content))
        }
        None => Ok(None),
    }
}

/// Resolve a single `answers` map entry into the literal template body
/// the proto layer expects.
///
/// The same resolution rule applies to entries at every layer:
/// * **Listener-level** `[listeners.answers]`, under the `[[listeners]]`
///   entry it belongs to — the global default that fires whenever no more
///   specific override matches.
/// * **Cluster-level** `[clusters.<id>.answers]` — overrides the
///   listener-level default for the matching status code on requests
///   routed to that cluster.
///
/// Two source forms are accepted:
/// * **Filesystem path** — the value starts with the `file://` URI
///   scheme. Everything after the prefix is treated as a path; the
///   path is opened and read into a string. Mirrors the on-disk
///   loading the per-status `read_http_answer_file` helper performs
///   for the deprecated `answer_301`..`answer_507` fields.
/// * **Inline literal** (default) — anything else. The value is taken
///   verbatim as the template body, including an empty string (a
///   0-byte response payload, typical with `Connection: close` and no
///   headers). The bare-string default keeps the common case — a
///   short canned response — typing-light; operators who need a file
///   say so explicitly with `file://`.
pub fn resolve_answer_source(value: &str) -> Result<String, ConfigError> {
    if let Some(path) = value.strip_prefix("file://") {
        let mut content = String::new();
        let mut file = File::open(path).map_err(|io_error| ConfigError::FileOpen {
            path_to_open: path.to_owned(),
            io_error,
        })?;
        file.read_to_string(&mut content)
            .map_err(|io_error| ConfigError::FileRead {
                path_to_read: path.to_owned(),
                io_error,
            })?;
        return Ok(content);
    }
    Ok(value.to_owned())
}

/// Load every per-status template referenced by `answers`.
///
/// `answers` maps an HTTP status code (e.g. `"503"`) to the `file://<path>`
/// of a template or to the template itself — see
/// [`resolve_answer_source`] for the resolution rules. Each entry is
/// resolved into a body string and inserted into the returned map
/// under the same key, ready to be assigned to the proto-level
/// `answers` field on a [`HttpListenerConfig`] / [`HttpsListenerConfig`]
/// / [`Cluster`]. Empty values are skipped (treated as "preserve
/// current") so the caller can use them as a no-op stub in example
/// configs.
///
/// Errors map to the existing `ConfigError::FileOpen` /
/// `ConfigError::FileRead` variants so the operator gets the same
/// diagnostics whether the path comes from this map or from the
/// deprecated per-status `answer_301`..`answer_507` fields.
pub fn load_answers(
    answers: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ConfigError> {
    let mut out = BTreeMap::new();
    for (code, value) in answers {
        if value.is_empty() {
            continue;
        }
        out.insert(code.to_owned(), resolve_answer_source(value)?);
    }
    // POST: the loaded map never invents a status code (every output key is an
    // input key) and never grows past the input — empty-valued entries are
    // skipped, so |out| <= |answers|.
    debug_assert!(
        out.len() <= answers.len(),
        "load_answers must not synthesize entries"
    );
    debug_assert!(
        out.keys().all(|k| answers.contains_key(k)),
        "every loaded status code must come from the input map"
    );
    Ok(out)
}

/// Cardinality knob for metrics labels in the StatsD network drain.
///
/// Mirrors HAProxy's `process|frontend|backend|server` extra-counters opt-in.
/// Operators choose the lowest level that satisfies their dashboards so that
/// the keyspace stays bounded. Each level is a SUPERSET of the previous one:
///
/// - `process` — proxy-only counters (no listener, cluster, or backend label).
/// - `frontend` — reserved for per-listener counters; same as `process` today.
/// - `cluster` — adds per-cluster aggregation. **Default** (preserves the
///   pre-knob behaviour).
/// - `backend` — adds per-backend aggregation (cluster + backend, highest
///   cardinality).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum MetricDetailLevel {
    Process,
    Frontend,
    #[default]
    Cluster,
    Backend,
}

impl From<MetricDetailLevel> for MetricDetail {
    fn from(level: MetricDetailLevel) -> Self {
        match level {
            MetricDetailLevel::Process => MetricDetail::DetailProcess,
            MetricDetailLevel::Frontend => MetricDetail::DetailFrontend,
            MetricDetailLevel::Cluster => MetricDetail::DetailCluster,
            MetricDetailLevel::Backend => MetricDetail::DetailBackend,
        }
    }
}

impl From<MetricDetail> for MetricDetailLevel {
    /// Reverse of [`From<MetricDetailLevel> for MetricDetail`] — used by the
    /// worker side to convert the protobuf wire enum back into the
    /// configuration enum before passing it to `sozu_lib::metrics::setup`.
    fn from(detail: MetricDetail) -> Self {
        match detail {
            MetricDetail::DetailProcess => MetricDetailLevel::Process,
            MetricDetail::DetailFrontend => MetricDetailLevel::Frontend,
            MetricDetail::DetailCluster => MetricDetailLevel::Cluster,
            MetricDetail::DetailBackend => MetricDetailLevel::Backend,
        }
    }
}

/// The forwarding header family an HTTP or HTTPS listener adds to every
/// forwarded request, as spelled in the TOML configuration
/// (`forwarded_headers = "both"`). The wire form is [`ForwardedHeaders`].
///
/// - `both` — **default**, the historical behaviour: `X-Forwarded-For`,
///   `X-Forwarded-Proto`, `X-Forwarded-Port` and RFC 7239 `Forwarded`, a
///   client-supplied chain extended with this hop.
/// - `x_forwarded` — only the `X-Forwarded-*` family, handled as in `both`;
///   a client-supplied `Forwarded` passes through untouched.
/// - `rfc7239` — only `Forwarded` (RFC 7239 §4), a client-supplied chain
///   extended with this hop; a client-supplied `X-Forwarded-For`,
///   `X-Forwarded-Proto`, `X-Forwarded-Port` or `X-Forwarded-Host` is removed.
/// - `none` — no forwarding header is added and client-supplied ones pass
///   through untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardedHeadersMode {
    #[default]
    Both,
    XForwarded,
    Rfc7239,
    None,
}

impl From<ForwardedHeadersMode> for ForwardedHeaders {
    fn from(mode: ForwardedHeadersMode) -> Self {
        match mode {
            ForwardedHeadersMode::Both => ForwardedHeaders::Both,
            ForwardedHeadersMode::XForwarded => ForwardedHeaders::XForwarded,
            ForwardedHeadersMode::Rfc7239 => ForwardedHeaders::Rfc7239,
            ForwardedHeadersMode::None => ForwardedHeaders::None,
        }
    }
}

impl From<ForwardedHeaders> for ForwardedHeadersMode {
    fn from(headers: ForwardedHeaders) -> Self {
        match headers {
            ForwardedHeaders::Both => ForwardedHeadersMode::Both,
            ForwardedHeaders::XForwarded => ForwardedHeadersMode::XForwarded,
            ForwardedHeaders::Rfc7239 => ForwardedHeadersMode::Rfc7239,
            ForwardedHeaders::None => ForwardedHeadersMode::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    pub address: SocketAddr,
    #[serde(default)]
    pub tagged_metrics: bool,
    #[serde(default)]
    pub prefix: Option<String>,
    /// Cardinality knob for label-aware metrics. Defaults to `cluster` to
    /// preserve historical behaviour. See [`MetricDetailLevel`].
    #[serde(default)]
    pub detail: MetricDetailLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[serde(deny_unknown_fields)]
pub enum PathRuleType {
    Prefix,
    Regex,
    Equals,
    /// `REGEX_PATH`: a regex matched against the path up to its first `?`
    /// only, never the query string (sozu-proxy/sozu#1909).
    RegexPath,
    /// `EQUALS_PATH`: a value compared with the path up to its first `?`
    /// only, so `/admin` matches `/admin?x` too, which `EQUALS` does not.
    EqualsPath,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileClusterFrontendConfig {
    pub address: SocketAddr,
    pub hostname: Option<String>,
    /// TCP frontend only (sozu-proxy/sozu#1279): ALPN protocol names to
    /// match, read from the TLS ClientHello during the same preread that
    /// resolves `hostname` (mapped to the wire `sni` field for TCP
    /// frontends). Empty (the default) is the catch-all for this
    /// frontend's `hostname`/SNI on its listener. Rejected on HTTP/HTTPS
    /// frontends — ALPN there is negotiated by the listener's
    /// `alpn_protocols`, not per-frontend.
    #[serde(default)]
    pub alpn: Vec<String>,
    /// creates a path routing rule where the request URL path has to match this
    pub path: Option<String>,
    /// declares whether the path rule is Prefix (default), Regex, Equals, or RegexPath
    /// or EqualsPath (a regex or an exact value for the path without its query string)
    pub path_type: Option<PathRuleType>,
    pub method: Option<String>,
    pub certificate: Option<String>,
    pub key: Option<String>,
    pub certificate_chain: Option<String>,
    /// Has no effect, and the load says so when it holds a version. The TLS
    /// versions are those of the listener: a TLS session is opened with them,
    /// before the name the client asks for is read.
    #[serde(default)]
    pub tls_versions: Vec<TlsVersion>,
    /// `PRE`, `POST` or `TREE`; absent means `TREE`, see
    /// `default_frontend_position`.
    #[serde(default = "default_frontend_position")]
    pub position: RulePosition,
    pub tags: Option<BTreeMap<String, String>>,
    /// Frontend-level redirect policy. Accepted values are `forward`
    /// (default — route to the backend), `permanent`, `found`, `see_other`,
    /// `temporary_redirect` or `permanent_redirect` (return 301, 302, 303,
    /// 307 or 308 with the computed `Location`), `unauthorized` (return 401 with
    /// `WWW-Authenticate: Basic realm=…`), `silent_close` (close without a
    /// response) or `answer` (return `answer_status`). Case-insensitive.
    pub redirect: Option<String>,
    /// Scheme of the `Location` of a 301, 302, 303, 307 or 308. Accepted values are
    /// `use-same` (default — preserve request scheme), `use-http`,
    /// `use-https`. Case-insensitive.
    pub redirect_scheme: Option<String>,
    /// Optional template of the 301, 302, 303, 307 or 308 this frontend answers.
    /// Supports the `%REDIRECT_LOCATION` and other variables documented in
    /// `doc/configure.md`.
    pub redirect_template: Option<String>,
    /// Rewrite host template. Supports `$HOST[n]` / `$PATH[n]` placeholders
    /// populated from regex captures collected during routing.
    pub rewrite_host: Option<String>,
    /// Rewrite path template. Same grammar as `rewrite_host`.
    pub rewrite_path: Option<String>,
    /// Optional literal port override on the rewritten URL.
    pub rewrite_port: Option<u32>,
    /// When true, requests routed through this frontend must carry a valid
    /// `Authorization: Basic <user:pass>` header whose hash matches one of
    /// the cluster's `authorized_hashes`. Default: false.
    pub required_auth: Option<bool>,
    /// Header mutations applied to requests and/or responses passing through
    /// this frontend. See [`HeaderEditConfig`] for the empty-value-deletes
    /// semantics (HAProxy `del-header` parity).
    pub headers: Option<Vec<HeaderEditConfig>>,
    /// Per-frontend HSTS (RFC 6797) policy. When set, overrides any
    /// listener-default HSTS for this frontend. Set `enabled = false`
    /// to suppress an inherited listener default. Per RFC 6797 §7.2,
    /// HSTS is rejected on plain-HTTP frontends at config-load time.
    pub hsts: Option<FileHstsConfig>,
    /// Header predicates the request must all satisfy for this frontend to
    /// match (sozu-proxy/sozu#1253). See [`HeaderPredicateConfig`].
    pub header_predicates: Option<Vec<HeaderPredicateConfig>>,
    /// Status a `redirect = "answer"` frontend answers with, one of
    /// [`FRONTEND_ANSWER_STATUSES`] (sozu-proxy/sozu#1962). Required by that
    /// policy and refused with any other, and on a TCP frontend.
    pub answer_status: Option<u32>,
    /// Priority of this frontend among those it overlaps, on an HTTP or an
    /// HTTPS listener (sozu-proxy/sozu#1963): the matching frontend of the
    /// highest one answers. Absent means 0, and a negative value ranks after
    /// it. Refused on a TCP or a UDP frontend.
    pub priority: Option<i32>,
    /// The clusters of the file that share the requests of this frontend, each
    /// with its weight (sozu-proxy/sozu#2009). Required on a frontend of the top
    /// level ([`FileConfig::frontends`]), refused on one that a cluster declares.
    pub weighted_clusters: Option<Vec<WeightedClusterConfig>>,
}

/// One entry of `frontends.weighted_clusters` (sozu-proxy/sozu#2009):
/// `{ cluster_id = "blue", weight = 95 }`. Maps to the proto [`WeightedCluster`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeightedClusterConfig {
    pub cluster_id: String,
    /// Its share is this weight over the sum of them all; 0 gets no request.
    pub weight: u32,
}

/// The position of a frontend that names none, wherever one is deserialized
/// (`FileClusterFrontendConfig`, `HttpFrontendConfig`, and `HttpFrontend` in
/// `crates/command/src/response.rs`): [`RulePosition::Tree`], as `doc/configure.md`
/// documents and as `RequestHttpFrontend.position` declares
/// (`[default = TREE]` in `crates/command/src/command.proto`).
///
/// Not `RulePosition::default()`: prost derives it from the first variant of
/// the enum, `PRE`. `PRE` rules are consulted before the routing trie, so a
/// frontend on `path = "/"` declared before one on `path = "/admin"` with
/// `required_auth` answered `/admin` without credentials.
pub(crate) fn default_frontend_position() -> RulePosition {
    RulePosition::Tree
}

/// A routing condition on one request header, as serialised under
/// `clusters.<id>.frontends.header_predicates` (sozu-proxy/sozu#1253).
/// Maps to the proto [`HeaderPredicate`] at request-build time.
///
/// `match` accepts `exact`, `regex`, or `present` (case-insensitive).
/// `value` is required for `exact` and `regex` and forbidden for
/// `present`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderPredicateConfig {
    pub name: String,
    #[serde(rename = "match")]
    pub kind: String,
    pub value: Option<String>,
}

/// A single header mutation as serialised under
/// `[[clusters.<id>.frontends.headers]]`. Maps to the proto [`Header`]
/// message at request-build time.
///
/// `position` accepts `request`, `response`, or `both` (case-insensitive).
/// An empty `value` deletes the header by name (HAProxy `del-header` parity).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderEditConfig {
    pub position: String,
    pub key: String,
    pub value: String,
}

/// HSTS (HTTP Strict Transport Security, RFC 6797) policy as serialised
/// on an HTTPS `[[listeners]]` entry, as `hsts = { … }` among its keys or a
/// `[listeners.hsts]` table after its last key (listener default), or
/// under `[clusters.<id>.frontends.hsts]` (per-frontend override). A root
/// `hsts` is refused, see [`ConfigError::RootHstsTable`].
///
/// `enabled` is REQUIRED whenever the block is present — its presence vs
/// absence disambiguates "preserve current" / "explicit disable" / "enable"
/// on hot-reconfig partial updates.
///
/// When `enabled = true` and `max_age` is omitted, sozu substitutes
/// [`DEFAULT_HSTS_MAX_AGE`] (1 year) at config-load time.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileHstsConfig {
    /// REQUIRED. `true` enables HSTS for this scope; `false` suppresses
    /// any inherited listener default (explicit-disable signal).
    pub enabled: Option<bool>,
    /// `Strict-Transport-Security: max-age=<seconds>`. Optional —
    /// defaults to [`DEFAULT_HSTS_MAX_AGE`] when `enabled = true`.
    /// `max_age = 0` is the RFC 6797 §11.4 kill switch and is allowed
    /// silently; `0 < max_age < 86400` warns at config-load.
    pub max_age: Option<u32>,
    /// Append `; includeSubDomains` to the rendered header.
    pub include_subdomains: Option<bool>,
    /// Append `; preload` to the rendered header. Opt-in only — see RFC
    /// 6797 §14.2 and <https://hstspreload.org/>.
    pub preload: Option<bool>,
    /// Operator opt-in to override any backend-supplied
    /// `Strict-Transport-Security` header. RFC 6797 §6.1 default
    /// behaviour is to PRESERVE the backend's value (sozu's edit uses
    /// `HeaderEditMode::SetIfAbsent`). Set this to `true` to harden a
    /// stale or weak upstream HSTS policy centrally — the materialiser
    /// then uses `HeaderEditMode::Set`, replacing any backend STS with
    /// sozu's rendered value.
    pub force_replace_backend: Option<bool>,
}

impl FileHstsConfig {
    /// Validate and convert the file-level [`FileHstsConfig`] into the
    /// proto [`HstsConfig`]. `scope` is a human-readable string (e.g.
    /// "listener" or "frontend api/example.com") surfaced into errors
    /// and warnings so the operator can pinpoint the offending block.
    ///
    /// Validation:
    /// - `enabled` is required when any other field is set
    ///   (`HstsEnabledRequired`); the parser returns the typed error so
    ///   callers can fail fast.
    /// - `enabled = true && max_age = None` substitutes
    ///   [`DEFAULT_HSTS_MAX_AGE`].
    /// - `0 < max_age < 86400` warns (likely misconfig — sub-day max-age
    ///   is useful only for testing).
    /// - `preload = true` with `max_age < DEFAULT_HSTS_MAX_AGE` or
    ///   `include_subdomains != Some(true)` warns (the Chrome HSTS
    ///   preload list will reject the host).
    /// - `max_age = 0` is allowed silently (RFC 6797 §11.4 kill switch).
    pub fn to_proto(&self, scope: &str) -> Result<HstsConfig, ConfigError> {
        let enabled = match self.enabled {
            Some(v) => v,
            None => return Err(ConfigError::HstsEnabledRequired(scope.to_owned())),
        };

        let max_age = match (enabled, self.max_age) {
            (true, None) => Some(DEFAULT_HSTS_MAX_AGE),
            (_, m) => m,
        };

        if let Some(value) = max_age
            && value > 0
            && value < 86_400
        {
            warn!(
                "HSTS max_age = {}s on {} is below 1 day — this is almost certainly a \
                 misconfiguration. RFC 6797 §11.4 reserves max_age = 0 as the explicit kill \
                 switch.",
                value, scope
            );
        }

        let include_subdomains = self.include_subdomains;
        let preload = self.preload;

        if matches!(preload, Some(true)) {
            let max_age_value = max_age.unwrap_or(0);
            if max_age_value < DEFAULT_HSTS_MAX_AGE {
                warn!(
                    "HSTS preload = true on {} with max_age = {}s; the Chrome HSTS preload \
                     list requires max_age >= {} (https://hstspreload.org/).",
                    scope, max_age_value, DEFAULT_HSTS_MAX_AGE
                );
            }
            if include_subdomains != Some(true) {
                warn!(
                    "HSTS preload = true on {} without include_subdomains = true; the Chrome \
                     HSTS preload list requires includeSubDomains \
                     (https://hstspreload.org/).",
                    scope
                );
            }
        }

        let config = HstsConfig {
            enabled: Some(enabled),
            max_age,
            include_subdomains,
            preload,
            force_replace_backend: self.force_replace_backend,
        };

        // POST: a built HstsConfig always records an explicit `enabled` flag
        // (the `None` case errored above), and an enabled policy always carries
        // a max_age — defaulted to DEFAULT_HSTS_MAX_AGE when the operator left
        // it unset, so the worker never emits an `max-age`-less STS header.
        debug_assert_eq!(
            config.enabled,
            Some(enabled),
            "built HSTS config must record the resolved enabled flag"
        );
        debug_assert!(
            !enabled || config.max_age.is_some(),
            "an enabled HSTS policy must carry a max_age"
        );
        Ok(config)
    }
}

impl FileClusterFrontendConfig {
    pub fn to_tcp_front(&self) -> Result<TcpFrontendConfig, ConfigError> {
        if self.path.is_some() {
            return Err(ConfigError::InvalidFrontendConfig(
                "path_prefix".to_string(),
            ));
        }
        if self.certificate.is_some() {
            return Err(ConfigError::InvalidFrontendConfig(
                "certificate".to_string(),
            ));
        }
        if self.certificate_chain.is_some() {
            return Err(ConfigError::InvalidFrontendConfig(
                "certificate_chain".to_string(),
            ));
        }

        if self.header_predicates.is_some() {
            return Err(ConfigError::InvalidFrontendConfig(
                "header_predicates".to_string(),
            ));
        }

        // An HTTP answer has no meaning on a byte stream (sozu-proxy/sozu#1962).
        if self.answer_status.is_some() {
            return Err(ConfigError::InvalidFrontendConfig(
                "answer_status".to_string(),
            ));
        }

        // A byte stream or a datagram is routed without any overlap to rank
        // (sozu-proxy/sozu#1963). An explicit 0 is refused too: the key itself
        // has no meaning here.
        if self.priority.is_some() {
            return Err(ConfigError::InvalidFrontendConfig("priority".to_string()));
        }

        // Only a request draws a cluster (sozu-proxy/sozu#2009).
        if self.weighted_clusters.is_some() {
            return Err(ConfigError::InvalidFrontendConfig(
                "weighted_clusters".to_string(),
            ));
        }

        if !self.tls_versions.is_empty() {
            warn_before_refusal(format_args!(
                "TCP frontend {}: tls_versions has no effect, the client and the backend \
                 choose the TLS version of a TCP connection",
                self.address
            ));
        }
        warn_of_idle_keys(
            format_args!("TCP frontend {}", self.address),
            &[
                ("key", self.key.is_some()),
                ("path_type", self.path_type.is_some()),
                ("method", self.method.is_some()),
                ("position", self.position != default_frontend_position()),
                ("redirect", self.redirect.is_some()),
                ("redirect_scheme", self.redirect_scheme.is_some()),
                ("redirect_template", self.redirect_template.is_some()),
                ("rewrite_host", self.rewrite_host.is_some()),
                ("rewrite_path", self.rewrite_path.is_some()),
                ("rewrite_port", self.rewrite_port.is_some()),
                ("required_auth", self.required_auth == Some(true)),
                (
                    "headers",
                    self.headers.as_ref().is_some_and(|edits| !edits.is_empty()),
                ),
                ("hsts", self.hsts.is_some()),
            ],
            "a TCP cluster relays bytes and reads no request in them",
        );

        // `hostname` maps to the TCP frontend's `sni` (sozu-proxy/sozu#1279):
        // an SNI-scoped frontend reads the same TOML key HTTP frontends use
        // for their routing hostname, validated for the TCP-specific
        // exact-or-single-wildcard shape.
        let sni = match &self.hostname {
            Some(hostname) => Some(validate_sni_pattern(hostname)?),
            None => None,
        };

        // `alpn` only ever gets consulted from within the SNI-scoped
        // preread route table (sozu-proxy/sozu#1279 hardening): a frontend
        // with no `hostname`/`sni` installs the worker's raw no-SNI
        // catch-all path instead, which never looks at `alpn` at all. Left
        // unchecked, this would load fine and then silently never enforce
        // the configured protocol list.
        if sni.is_none() && !self.alpn.is_empty() {
            return Err(ConfigError::AlpnWithoutSni {
                address: self.address,
            });
        }

        let tcp_front = TcpFrontendConfig {
            address: self.address,
            tags: self.tags.clone(),
            sni,
            alpn: self.alpn.clone(),
            // Resolved against `known_addresses` in `populate_clusters`; a
            // bare `to_tcp_front` (no listener context) defaults to TCP.
            udp: false,
        };
        // POST: a TCP frontend binds exactly the requested address and carries
        // no HTTP-only attributes — the guards above reject path / certificate,
        // so an Ok return is a witness that none leaked through (an L7
        // attribute on an L4 frontend is a config-shape violation). `hostname`
        // is intentionally excluded from this witness: it is consumed above
        // into `sni`, not rejected.
        debug_assert_eq!(
            tcp_front.address, self.address,
            "TCP frontend must bind the requested address"
        );
        debug_assert!(
            self.path.is_none() && self.certificate.is_none() && self.certificate_chain.is_none(),
            "a built TCP frontend must carry no HTTP-only attributes"
        );
        debug_assert!(
            tcp_front.sni.is_some() || tcp_front.alpn.is_empty(),
            "a built TCP frontend without sni must never carry a non-empty alpn"
        );
        Ok(tcp_front)
    }

    /// The frontend that the cluster `cluster_id` declares.
    pub fn to_http_front(&self, cluster_id: &str) -> Result<HttpFrontendConfig, ConfigError> {
        if self.weighted_clusters.is_some() {
            return Err(self.wrong_weighted_clusters(
                cluster_id,
                "a frontend that several clusters share is declared in none of them: write it at \
                 the top level of the file, as a [[frontends]] entry",
            ));
        }
        self.to_http_front_of(cluster_id, Vec::new())
    }

    /// The frontend that the top level of the file declares: several clusters share its
    /// requests (sozu-proxy/sozu#2009).
    pub fn to_shared_http_front(&self) -> Result<HttpFrontendConfig, ConfigError> {
        let entries = self.weighted_clusters.as_deref().unwrap_or_default();
        if entries.is_empty() {
            return Err(self.wrong_weighted_clusters(
                "",
                "a [[frontends]] entry names there the clusters that share its requests: write a \
                 frontend of one cluster in that cluster",
            ));
        }
        let clusters: Vec<WeightedCluster> = entries
            .iter()
            .map(|entry| WeightedCluster::new(entry.cluster_id.as_str(), entry.weight))
            .collect();
        self.to_http_front_of(&names_of(&clusters), clusters)
    }

    fn wrong_weighted_clusters(&self, clusters: &str, reason: &'static str) -> ConfigError {
        let hostname = self.hostname.as_deref().unwrap_or_default();
        ConfigError::InvalidWeightedClusters {
            frontend: format!("frontend {clusters}/{hostname}"),
            reason,
        }
    }

    /// `clusters` is what the errors and the logs call the frontend by, before its
    /// hostname: the cluster that declares it, or those of `weighted_clusters`.
    fn to_http_front_of(
        &self,
        clusters: &str,
        weighted_clusters: Vec<WeightedCluster>,
    ) -> Result<HttpFrontendConfig, ConfigError> {
        if !self.alpn.is_empty() {
            return Err(ConfigError::InvalidFrontendConfig("alpn".to_string()));
        }

        let hostname = match &self.hostname {
            Some(hostname) => hostname.to_owned(),
            None => {
                return Err(ConfigError::Missing(MissingKind::Field(
                    "hostname".to_string(),
                )));
            }
        };

        if !self.tls_versions.is_empty() {
            warn_before_refusal(format_args!(
                "frontend {}/{} on {}: tls_versions has no effect on a frontend, the TLS \
                 versions are those of its HTTPS listener: set tls_versions there",
                clusters, hostname, self.address
            ));
        }

        let key_opt = match self.key.as_ref() {
            None => None,
            Some(path) => {
                let key = Config::load_file(path)?;
                Some(key)
            }
        };

        let certificate_opt = match self.certificate.as_ref() {
            None => None,
            Some(path) => {
                let certificate = Config::load_file(path)?;
                Some(only_certificates(path, certificate))
            }
        };

        let certificate_chain = match self.certificate_chain.as_ref() {
            None => None,
            Some(path) => {
                let certificate_chain = Config::load_file(path)?;
                let (certificate_chain, ignored) =
                    split_certificate_chain_and_tell(certificate_chain);
                if !ignored.is_empty() {
                    warn!("certificate chain {}: {}", path, ignored);
                }
                Some(certificate_chain)
            }
        };

        let path = match (self.path.as_ref(), self.path_type.as_ref()) {
            (None, _) => PathRule::prefix("".to_string()),
            (Some(s), Some(PathRuleType::Prefix)) => PathRule::prefix(s.to_string()),
            (Some(s), Some(PathRuleType::Regex)) => PathRule::regex(s.to_string()),
            (Some(s), Some(PathRuleType::Equals)) => PathRule::equals(s.to_string()),
            (Some(s), Some(PathRuleType::RegexPath)) => PathRule::regex_path(s.to_string()),
            (Some(s), Some(PathRuleType::EqualsPath)) => {
                // Refused here so the file names the frontend and Sōzu does
                // not start without it. The main process and the workers
                // refuse the same value, but at boot the main process skips
                // an entry it refuses and starts all the same, which would
                // leave open the path this frontend was written to guard.
                if !PathRule::is_matchable_equals_path(s) {
                    return Err(ConfigError::InvalidPathRule {
                        frontend: format!("frontend {clusters}/{hostname}"),
                        reason: EQUALS_PATH_HOLDS_A_QUERY,
                    });
                }
                PathRule::equals_path(s.to_string())
            }
            (Some(s), None) => PathRule::prefix(s.clone()),
        };

        let redirect = match self.redirect.as_deref() {
            Some(v) => Some(parse_redirect_policy(v)?),
            None => None,
        };
        // Refused here so the file names the frontend; the main process and
        // the workers hold every other path to the same rule.
        validate_answer_policy(redirect.map(|r| r as i32), self.answer_status).map_err(
            |reason| ConfigError::InvalidAnswerPolicy {
                frontend: format!("frontend {clusters}/{hostname}"),
                reason,
            },
        )?;
        validate_weighted_clusters(None, redirect.map(|r| r as i32), &weighted_clusters)
            .map_err(|reason| self.wrong_weighted_clusters(clusters, reason))?;
        let redirect_scheme = match self.redirect_scheme.as_deref() {
            Some(v) => Some(parse_redirect_scheme(v)?),
            None => None,
        };

        let headers = match self.headers.as_ref() {
            Some(entries) => {
                let mut out = Vec::with_capacity(entries.len());
                for (index, entry) in entries.iter().enumerate() {
                    out.push(parse_header_edit(index, entry)?);
                }
                out
            }
            None => Vec::new(),
        };

        // RFC 6797 §7.2: `Strict-Transport-Security` MUST NOT appear on
        // plaintext-HTTP responses. A frontend without a key+certificate
        // pair generates `RequestType::AddHttpFrontend` in
        // `HttpFrontendConfig::generate_requests`, so HSTS configured
        // there would silently target an HTTP frontend. Reject at
        // config-load before the cert-presence branch can consume it.
        let header_predicates = match self.header_predicates.as_ref() {
            Some(entries) => entries
                .iter()
                .enumerate()
                .map(|(index, entry)| parse_header_predicate(index, entry))
                .collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };

        let frontend_serves_https = key_opt.is_some() && certificate_opt.is_some();
        let hsts = match self.hsts.as_ref() {
            Some(h) => {
                if !frontend_serves_https {
                    return Err(ConfigError::HstsOnPlainHttp(format!(
                        "frontend {clusters}/{hostname}"
                    )));
                }
                Some(h.to_proto(&format!("frontend {clusters}/{hostname}"))?)
            }
            None => None,
        };

        Ok(HttpFrontendConfig {
            address: self.address,
            hostname,
            certificate: certificate_opt,
            key: key_opt,
            certificate_chain,
            tls_versions: self.tls_versions.clone(),
            position: self.position,
            path,
            method: self.method.clone(),
            tags: self.tags.clone(),
            redirect,
            redirect_scheme,
            redirect_template: self.redirect_template.clone(),
            rewrite_host: self.rewrite_host.clone(),
            rewrite_path: self.rewrite_path.clone(),
            rewrite_port: self.rewrite_port,
            required_auth: self.required_auth,
            headers,
            hsts,
            header_predicates,
            answer_status: self.answer_status,
            // An explicit 0 ranks like an absent priority, so the two are one
            // frontend, in the upgrade payload as in the state.
            priority: self.priority.filter(|priority| *priority != 0),
            weighted_clusters,
        })
    }
}

/// How an error names a frontend that several clusters share: `blue,green`.
fn names_of(clusters: &[WeightedCluster]) -> String {
    let names: Vec<&str> = clusters.iter().map(|c| c.cluster_id.as_str()).collect();
    names.join(",")
}

/// Validates and normalizes a TCP frontend's SNI pattern
/// (sozu-proxy/sozu#1279): either an exact hostname or a single leading
/// `*.` wildcard label. Rejects an embedded `*` anywhere else (so
/// `*.*.example.com` and `foo.*.com` are both invalid), a bare `*`, any
/// empty label (leading/trailing/consecutive dots), and any non-ASCII
/// character ([`ConfigError::NonAsciiSniPattern`]) — on-wire SNI is always
/// an ASCII A-label (RFC 6066 §3 / IDNA), so a Unicode U-label would load
/// fine but never match at runtime, a silent routing failure. Full IDNA/
/// punycode transformation at config-load is intentionally out of scope
/// (no `idna` dependency in this crate); operators write the A-label form
/// directly, consistent with what the HTTP router produces via
/// `idna::domain_to_ascii` in `crates/proto/src/router/mod.rs`. ASCII-lowercases
/// the accepted pattern for case-insensitive comparison.
///
/// Public: this is the SINGLE SNI shape validator shared by TOML config
/// load (this module) and the worker's request boundary
/// (`TcpListener::validate_new_tcp_front` in `crates/proto/src/tcp.rs`), which an
/// `AddTcpFrontend` sent directly over the command socket, or a
/// `LoadState` replay, can reach without ever going through config-load —
/// both call sites must reject the identical set of malformed shapes.
pub fn validate_sni_pattern(sni: &str) -> Result<String, ConfigError> {
    let invalid = || ConfigError::InvalidSniPattern {
        sni: sni.to_string(),
    };

    if sni.is_empty() {
        return Err(invalid());
    }

    if !sni.is_ascii() {
        return Err(ConfigError::NonAsciiSniPattern {
            sni: sni.to_string(),
        });
    }

    // Only a single leading "*." wildcard label is accepted; strip it (if
    // present) before checking the remainder is otherwise plain and
    // non-empty.
    let remainder = sni.strip_prefix("*.").unwrap_or(sni);

    // `/` is never valid in a hostname — and the SNI route table is a
    // `pattern_trie::TrieNode`, whose insert treats a leftmost label wrapped
    // in `/.../` as a REGEX segment; letting one through would silently
    // widen routing beyond the documented "exact host or one leading `*.`"
    // contract. Checking `remainder` covers the whole pattern: the only
    // stripped prefix is the literal `*.`, which cannot contain `/`.
    if remainder.is_empty() || remainder.contains('*') || remainder.contains('/') {
        return Err(invalid());
    }
    if remainder.split('.').any(|label| label.is_empty()) {
        return Err(invalid());
    }

    let normalized = sni.to_ascii_lowercase();
    // POST: the normalized pattern carries exactly one '*' (the leading
    // wildcard marker) or none at all — never more, since the checks above
    // reject any '*' in the remainder — and is pure ASCII, since non-ASCII
    // input was rejected before normalization (a non-ASCII pattern can
    // never match the ASCII A-label SNI on the wire).
    debug_assert!(
        normalized.matches('*').count() <= 1,
        "a validated SNI pattern must carry at most one wildcard marker"
    );
    debug_assert!(
        normalized.is_ascii(),
        "a validated SNI pattern must be pure ASCII"
    );
    Ok(normalized)
}

/// Parse a redirect policy, in any case, into the proto enum: the value of
/// `redirect` in the file, or of `--redirect` on the command line.
pub fn parse_redirect_policy(value: &str) -> Result<RedirectPolicy, ConfigError> {
    match value.to_ascii_lowercase().as_str() {
        "forward" => Ok(RedirectPolicy::Forward),
        "permanent" => Ok(RedirectPolicy::Permanent),
        "found" => Ok(RedirectPolicy::Found),
        "see_other" => Ok(RedirectPolicy::SeeOther),
        "temporary_redirect" => Ok(RedirectPolicy::TemporaryRedirect),
        "permanent_redirect" => Ok(RedirectPolicy::PermanentRedirect),
        "unauthorized" => Ok(RedirectPolicy::Unauthorized),
        "silent_close" => Ok(RedirectPolicy::SilentClose),
        "answer" => Ok(RedirectPolicy::Answer),
        _ => Err(ConfigError::InvalidRedirectPolicy(value.to_owned())),
    }
}

/// Parse the scheme of a redirect, in any case, into the proto enum: the value
/// of `redirect_scheme` in the file, or of `--redirect-scheme` on the command
/// line.
pub fn parse_redirect_scheme(value: &str) -> Result<RedirectScheme, ConfigError> {
    match value.to_ascii_lowercase().as_str() {
        "use-same" | "use_same" => Ok(RedirectScheme::UseSame),
        "use-http" | "use_http" => Ok(RedirectScheme::UseHttp),
        "use-https" | "use_https" => Ok(RedirectScheme::UseHttps),
        _ => Err(ConfigError::InvalidRedirectScheme(value.to_owned())),
    }
}

/// Parse a `[[clusters.<id>.frontends.headers]]` entry into the proto
/// [`Header`] message. `index` is the zero-based position of `entry` in
/// the source array — surfaced into the error so a multi-entry config
/// pinpoints the bad row instead of just naming the unknown position.
/// An empty `value` is the HAProxy `del-header` parity (deletes the
/// header by name); the proto carries the empty string verbatim.
pub(crate) fn parse_header_edit(
    index: usize,
    entry: &HeaderEditConfig,
) -> Result<Header, ConfigError> {
    let position = match entry.position.to_ascii_lowercase().as_str() {
        "request" => HeaderPosition::Request,
        "response" => HeaderPosition::Response,
        "both" => HeaderPosition::Both,
        _ => {
            return Err(ConfigError::InvalidHeaderPosition {
                index,
                position: entry.position.clone(),
            });
        }
    };
    if !header_name_is_valid_token(entry.key.as_bytes()) {
        return Err(ConfigError::InvalidHeaderBytes {
            index,
            field: "key",
        });
    }
    if header_value_contains_forbidden_controls(entry.value.as_bytes()) {
        return Err(ConfigError::InvalidHeaderBytes {
            index,
            field: "value",
        });
    }
    let header = Header {
        position: position as i32,
        key: entry.key.clone(),
        val: entry.value.clone(),
    };
    // POST: a Header that escapes this function carries a key that is a valid
    // RFC 9110 token and a value free of the forbidden control bytes — the two
    // guards above are the sole gate, so an emitted Header can never inject a
    // CRLF or a bad token onto the H1 wire (mirrors the runtime filter in
    // crates/kawa/src/protocol/h2/converter.rs).
    debug_assert!(
        header_name_is_valid_token(header.key.as_bytes()),
        "an emitted header key must be a valid token"
    );
    debug_assert!(
        !header_value_contains_forbidden_controls(header.val.as_bytes()),
        "an emitted header value must be free of forbidden control bytes"
    );
    Ok(header)
}

/// Parse one `header_predicates` entry of a frontend into the proto
/// [`HeaderPredicate`] (sozu-proxy/sozu#1253), then hold it to
/// [`validate_header_predicate`].
pub(crate) fn parse_header_predicate(
    index: usize,
    entry: &HeaderPredicateConfig,
) -> Result<HeaderPredicate, ConfigError> {
    let kind = match entry.kind.to_ascii_lowercase().as_str() {
        "exact" => HeaderMatchKind::Exact,
        "regex" => HeaderMatchKind::Regex,
        "present" => HeaderMatchKind::Present,
        _ => {
            return Err(ConfigError::InvalidHeaderPredicate {
                index,
                reason: "match must be \"exact\", \"regex\" or \"present\"",
            });
        }
    };
    let predicate = HeaderPredicate {
        name: entry.name.to_owned(),
        kind: kind as i32,
        value: entry.value.to_owned(),
    };
    validate_header_predicate(&predicate)
        .map_err(|reason| ConfigError::InvalidHeaderPredicate { index, reason })?;
    Ok(predicate)
}

/// Validate one frontend header predicate (sozu-proxy/sozu#1253).
///
/// The name must be an RFC 9110 `token`, and neither `Host` nor `Cookie`:
/// like an `affinity_header` ([`validate_affinity_key`]), a predicate on
/// either could never find its header among the request's — H1 folds `Host`
/// into the request authority (H2 sends `:authority`) and both parsers move
/// cookies into a jar — so it would silently never match. `exact` and `regex`
/// need a `value`, `present` refuses one, and an `exact` value carrying a
/// control byte no parsed header value can hold is refused rather than left
/// to never match. A `regex` value's grammar is the router's to check, where
/// it is compiled.
///
/// Called at config load and by the worker's router on every frontend
/// addition, which the main process also runs before accepting one
/// (`validate_frontend_request` in `crates/bin/src/command/requests.rs`), so a TOML
/// load, a saved state and a direct API request are held to the same rule.
pub fn validate_header_predicate(predicate: &HeaderPredicate) -> Result<(), &'static str> {
    let name = predicate.name.as_str();
    if !header_name_is_valid_token(name.as_bytes()) {
        return Err("name must be a non-empty RFC 9110 token (a header field name)");
    }
    if name.eq_ignore_ascii_case("host") {
        return Err(
            "name cannot be Host: the request authority is not a header Sōzu keeps \
             (H1 folds Host into it, H2 sends :authority); route on the hostname instead",
        );
    }
    if name.eq_ignore_ascii_case("cookie") {
        return Err("name cannot be Cookie: cookies are parsed into a jar, not kept as a header");
    }
    match (
        HeaderMatchKind::try_from(predicate.kind),
        predicate.value.as_deref(),
    ) {
        (Err(_), _) => Err("unknown match kind"),
        (Ok(HeaderMatchKind::Present), Some(_)) => Err("a present predicate takes no value"),
        (Ok(HeaderMatchKind::Present), None) => Ok(()),
        (Ok(HeaderMatchKind::Exact | HeaderMatchKind::Regex), None) => {
            Err("an exact or regex predicate requires a value")
        }
        (Ok(HeaderMatchKind::Exact), Some(value))
            if header_value_contains_forbidden_controls(value.as_bytes()) =>
        {
            Err("an exact value cannot carry a control character no header value can hold")
        }
        (Ok(HeaderMatchKind::Exact | HeaderMatchKind::Regex), Some(_)) => Ok(()),
    }
}

/// The statuses a `RedirectPolicy::Answer` frontend may answer with
/// (sozu-proxy/sozu#1962): final error statuses, each with a built-in
/// template an HTTP or HTTPS listener's `answers` map can override. The `3xx`
/// range has its own policies, and `401` has `UNAUTHORIZED`.
pub const FRONTEND_ANSWER_STATUSES: [u16; 4] = [403, 404, 500, 503];

/// Check that a frontend's `redirect` policy and `answer_status` agree
/// (sozu-proxy/sozu#1962), and return the status the frontend answers with.
///
/// `ANSWER` requires a status from [`FRONTEND_ANSWER_STATUSES`], and every
/// other policy, an absent or unknown one included, refuses a status: a field
/// that would silently do nothing is a misconfiguration.
///
/// Called at config load, by the command-line builder, by `ConfigState` before
/// it stores a frontend, and by the worker's router on every frontend
/// addition, which the main process also runs before accepting one
/// (`validate_frontend_request` in `crates/bin/src/command/requests.rs`), so a TOML
/// load, a saved state and a direct API request are held to the same rule,
/// before anything changes.
pub fn validate_answer_policy(
    redirect: Option<i32>,
    answer_status: Option<u32>,
) -> Result<Option<u16>, &'static str> {
    let answers = redirect == Some(RedirectPolicy::Answer as i32);
    let result = match (answers, answer_status) {
        (true, None) => Err("redirect = answer requires an answer_status"),
        (false, Some(_)) => Err("answer_status is only valid with redirect = answer"),
        (false, None) => Ok(None),
        (true, Some(status)) => FRONTEND_ANSWER_STATUSES
            .into_iter()
            .find(|supported| u32::from(*supported) == status)
            .map(Some)
            .ok_or("answer_status must be one of 403, 404, 500 and 503"),
    };
    // Pair assertion: a status comes out exactly when the policy is ANSWER,
    // and it is always one of the supported ones.
    debug_assert!(
        result.is_err() || matches!(result, Ok(Some(_))) == answers,
        "a status is returned exactly for an answer frontend"
    );
    debug_assert!(
        !matches!(result, Ok(Some(status)) if !FRONTEND_ANSWER_STATUSES.contains(&status)),
        "a returned status is always a supported one"
    );
    result
}

/// Check `clusters`, which share the requests of a frontend
/// (`RequestHttpFrontend.weighted_clusters`, sozu-proxy/sozu#2009), against its
/// `cluster_id` and its `redirect` policy. A frontend without any is valid.
///
/// They stand in for `cluster_id`, so a frontend names one or the others. They
/// come with the `FORWARD` policy only: any other one answers every request
/// before a cluster is drawn, and a field that would silently do nothing is a
/// misconfiguration. Each cluster comes once, and at least one has a weight above
/// 0, or no request could draw any.
///
/// Called where [`validate_answer_policy`] is, for the same reason.
pub fn validate_weighted_clusters(
    cluster_id: Option<&str>,
    redirect: Option<i32>,
    clusters: &[WeightedCluster],
) -> Result<(), &'static str> {
    if clusters.is_empty() {
        return Ok(());
    }
    if cluster_id.is_some() {
        return Err("weighted_clusters stands in for cluster_id: name the cluster among them");
    }
    if redirect.is_some_and(|policy| policy != RedirectPolicy::Forward as i32) {
        return Err("weighted_clusters is only valid with redirect = forward");
    }
    let mut seen = HashSet::with_capacity(clusters.len());
    for cluster in clusters {
        if cluster.cluster_id.is_empty() {
            return Err("a weighted cluster has an empty cluster_id");
        }
        if !seen.insert(cluster.cluster_id.as_str()) {
            return Err("weighted_clusters names the same cluster twice");
        }
    }
    if clusters.iter().all(|cluster| cluster.weight == 0) {
        return Err("weighted_clusters needs a weight above 0");
    }
    // Pair assertion: a request can draw a cluster, and each one is itself.
    debug_assert!(clusters.iter().any(|cluster| cluster.weight > 0));
    debug_assert_eq!(seen.len(), clusters.len());
    Ok(())
}

/// Field names follow the RFC 9110 §5.1 `token` grammar: non-empty,
/// composed of `tchar` bytes (alphanumeric plus a closed punctuation
/// list). HTAB and SP are NOT tchar — they belong to field-value
/// grammar and must be rejected in the name. Reusing the more
/// permissive value-side filter would let `Host\t` slip through and
/// produce an invalid header line on the H1 wire (security review
/// LISA-002 follow-up).
pub(crate) fn header_name_is_valid_token(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    bytes.iter().all(|&b| is_tchar(b))
}

/// `tchar = "!" / "#" / "$" / "%" / "&" / "'" / "*" / "+" / "-" / "." /
/// "^" / "_" / "`" / "|" / "~" / DIGIT / ALPHA` per RFC 9110 §5.6.2.
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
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
        )
}

/// Reject any byte that would let a header injection escape the value
/// block on the wire (RFC 9110 §5.5 / RFC 9113 §8.2.1):
/// `\0..=\x08`, `\x0A..=\x1F`, and `\x7F` — the entire C0 control set
/// minus horizontal tab `\x09`, which RFC 9110 explicitly permits in
/// field values. Mirrors the runtime filter at
/// `crates/kawa/src/protocol/h2/converter.rs::call` so config-load and runtime
/// agree on which header values may travel.
pub(crate) fn header_value_contains_forbidden_controls(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&b| matches!(b, 0x00..=0x08 | 0x0A..=0x1F | 0x7F))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
pub enum ListenerProtocol {
    Http,
    Https,
    Tcp,
    Udp,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
pub enum FileClusterProtocolConfig {
    Http,
    Tcp,
}

fn default_health_check_interval() -> u32 {
    10
}
fn default_health_check_timeout() -> u32 {
    5
}
fn default_health_check_threshold() -> u32 {
    3
}
fn default_health_check_uri() -> String {
    "/".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileHealthCheckConfig {
    /// Request target of the HTTP probe. Defaults to `/`; ignored in `TCP`
    /// mode.
    #[serde(default = "default_health_check_uri")]
    pub uri: String,
    #[serde(default = "default_health_check_interval")]
    pub interval: u32,
    #[serde(default = "default_health_check_timeout")]
    pub timeout: u32,
    #[serde(default = "default_health_check_threshold")]
    pub healthy_threshold: u32,
    #[serde(default = "default_health_check_threshold")]
    pub unhealthy_threshold: u32,
    #[serde(default)]
    pub expected_status: u32,
    /// Probe mode, parsed in SCREAMING_SNAKE_CASE: `"HTTP"` (the default)
    /// or `"TCP"`. The TLS modes are not written here: `tls = true` selects
    /// the one that matches.
    #[serde(default)]
    pub mode: Option<HealthCheckMode>,
    /// HTTP mode: statuses that count as healthy, each one of `"200"`,
    /// `"200-399"`, `"2xx"` or `"any"` (see [`parse_http_status_range`]).
    #[serde(default)]
    pub accepted_statuses: Vec<String>,
    /// Port the probe dials on the backend's IP address, in `1..=65535`.
    /// Unset probes the backend's data port.
    #[serde(default)]
    pub port: Option<u32>,
    /// Extra request header fields of the HTTP probe, as an ordered array of
    /// `{ name, value_file }` tables. A value is never written in the
    /// configuration: `value_file` names the file the value is read from when
    /// the probe is set up, and parsing never opens it.
    #[serde(default)]
    pub headers: Vec<FileHealthCheckHeader>,
    /// HTTP mode: method of the probe's request, `"GET"` or `"HEAD"`. Unset
    /// sends `GET`; refused in `TCP` mode, which sends no request.
    #[serde(default)]
    pub method: Option<HealthCheckMethod>,
    /// Probe inside TLS: `"HTTP"` becomes HTTPS, and `"TCP"` a TLS handshake.
    #[serde(default)]
    pub tls: bool,
    /// With `tls`: the name the certificate must be valid for, also the SNI
    /// and the `Host`. Unset verifies the IP address the probe dials.
    #[serde(default)]
    pub sni: Option<String>,
    /// With `tls`: PEM file of the certificate authorities to trust. Read when
    /// the configuration is loaded, and its contents sent in the order.
    #[serde(default)]
    pub ca_file: Option<String>,
    /// With `tls`: `"required"` (the default) or `"none"`.
    #[serde(default)]
    pub verify: Option<HealthCheckVerify>,
    /// With `tls` in HTTP mode: `"http/1.1"` or `"h2"`. Unset follows the
    /// `http2` of the cluster.
    #[serde(default)]
    pub alpn: Option<HealthCheckAlpnName>,
}

/// Whether the TLS client of a probe verifies the backend's certificate, as
/// the configuration file and the CLI spell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthCheckVerify {
    Required,
    None,
}

/// The HTTP version of a probe inside TLS, spelled like its ALPN protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HealthCheckAlpnName {
    #[serde(rename = "http/1.1")]
    Http11,
    #[serde(rename = "h2")]
    H2,
}

impl From<HealthCheckAlpnName> for HealthCheckAlpn {
    fn from(name: HealthCheckAlpnName) -> Self {
        match name {
            HealthCheckAlpnName::Http11 => HealthCheckAlpn::Http11,
            HealthCheckAlpnName::H2 => HealthCheckAlpn::H2,
        }
    }
}

/// The TLS options of a health check, as an operator gives them in the
/// configuration file or on the command line.
#[derive(Default)]
pub struct HealthCheckTlsOptions {
    pub tls: bool,
    pub sni: Option<String>,
    /// The contents of `ca_file`, once read ([`read_health_check_ca_file`]). Only
    /// its certificates are kept.
    pub ca_certificates: Option<String>,
    pub verify: Option<HealthCheckVerify>,
    pub alpn: Option<HealthCheckAlpnName>,
}

impl HealthCheckTlsOptions {
    /// Set the mode and the TLS fields of `config`, whose mode is the one the
    /// operator wrote. Shared by the loader and the CLI, so that both refuse
    /// the same combinations; [`validate_health_check_config`] has the rest.
    pub fn apply_to(self, config: &mut HealthCheckConfig) -> Result<(), &'static str> {
        let written = HealthCheckMode::try_from(config.mode)
            .map_err(|_| "health check mode must be HTTP or TCP")?;
        if !self.tls {
            if self.sni.is_some()
                || self.ca_certificates.is_some()
                || self.verify.is_some()
                || self.alpn.is_some()
            {
                return Err(
                    "health check sni, ca_file, verify and alpn apply to a probe inside TLS: \
                     set tls = true (--tls)",
                );
            }
            debug_assert!(config.tls.is_none() && config.alpn.is_none());
        }
        let mode = match written {
            HealthCheckMode::Http if self.tls => HealthCheckMode::Https,
            HealthCheckMode::Tcp if self.tls => HealthCheckMode::Tls,
            HealthCheckMode::Http | HealthCheckMode::Tcp => return Ok(()),
            HealthCheckMode::Https | HealthCheckMode::Tls => {
                return Err(
                    "health check mode is written HTTP or TCP: set tls = true (--tls) beside it \
                     to probe inside TLS",
                );
            }
        };
        let verification = match (self.verify, &self.ca_certificates) {
            (Some(HealthCheckVerify::None), Some(_)) => {
                return Err("health check ca_file has no use with verify = \"none\": unset one");
            }
            (Some(HealthCheckVerify::None), None) => BackendTlsVerification::None,
            (_, Some(_)) => BackendTlsVerification::CaCertificates,
            (_, None) => BackendTlsVerification::SystemRoots,
        };
        let ca_certificates = self
            .ca_certificates
            .map(|contents| keep_ca_certificates(&contents))
            .transpose()?;
        config.mode = mode as i32;
        config.alpn = self.alpn.map(|alpn| HealthCheckAlpn::from(alpn) as i32);
        config.tls = Some(BackendTlsConfig {
            server_name: self.sni,
            verification: Some(verification as i32),
            ca_certificates: ca_certificates.into_iter().collect(),
        });
        debug_assert!(config.mode != written as i32, "TLS has modes of its own");
        Ok(())
    }
}

/// What an operator should know of the identity a TLS probe verifies, when it
/// is not a name they gave. `None` for every other health check.
pub fn health_check_tls_notice(config: &HealthCheckConfig) -> Option<&'static str> {
    let tls = config.tls.as_ref()?;
    if tls.verification == Some(BackendTlsVerification::None as i32) {
        return Some(
            "the health check does not verify the backend certificate (verify = \"none\"): \
             anyone who can answer in its place passes the probe",
        );
    }
    if tls.server_name.is_some() {
        return None;
    }
    Some(match (tls.verification(), config.headers.is_empty()) {
        (BackendTlsVerification::SystemRoots, true) => {
            "the health check has no sni and no ca_file, so it verifies the backend IP address \
             with the authorities that the system trusts: any public authority can vouch for this \
             address, which the certificate must have as an iPAddress subject alternative name"
        }
        (BackendTlsVerification::SystemRoots, false) => {
            "the health check has no sni and no ca_file, so it verifies the backend IP address \
             with the authorities that the system trusts, and sends header values to whoever \
             answers there with a certificate for this address (an iPAddress subject alternative \
             name) that any public authority vouches for: set sni, or ca_file"
        }
        _ => {
            "the health check has no sni, so it verifies the backend IP address: the certificate \
             must have it as an iPAddress subject alternative name"
        }
    })
}

/// One `[[clusters.<id>.health_check.headers]]` entry: a header name and the
/// file holding its value. Also the reference kept by [`HttpClusterConfig`]
/// and [`TcpClusterConfig`], so a path is stored exactly as written; resolving
/// a relative one is left to the code that reads the file.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileHealthCheckHeader {
    pub name: String,
    pub value_file: String,
}

impl std::fmt::Debug for FileHealthCheckHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileHealthCheckHeader")
            .field("name_len", &self.name.len())
            .field("value_file", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl FileHealthCheckConfig {
    /// Build the proto config, parsing `accepted_statuses` and running
    /// [`validate_health_check_config`] so a bad block is refused at load
    /// time with the cluster it belongs to.
    pub fn to_proto(&self) -> Result<HealthCheckConfig, &'static str> {
        // A proto config names its headers without a value, so a probe built
        // from it alone could never fill them in: keep the references too, via
        // [`Self::to_parts`].
        if !self.headers.is_empty() {
            return Err(
                "health check headers from the configuration file hold `value_file` references, which this conversion would lose: use `to_parts`",
            );
        }
        self.to_parts().map(|(config, _)| config)
    }

    /// The health check as metadata plus the ordered `value_file` references
    /// of its headers. The metadata names the headers and leaves every
    /// fingerprint empty; names are validated, the files of the values are not
    /// touched. `ca_file` is read.
    pub fn to_parts(
        &self,
    ) -> Result<(HealthCheckConfig, Vec<FileHealthCheckHeader>), &'static str> {
        let ca_certificates = self
            .load_ca_file()
            .map_err(|_| "health check ca_file cannot be read")?;
        self.to_parts_with(ca_certificates)
    }

    /// The contents of `ca_file`, if there is one.
    fn load_ca_file(&self) -> Result<Option<String>, ConfigError> {
        let read = |path: &String| {
            read_health_check_ca_file(Path::new(path)).map_err(|io_error| ConfigError::FileRead {
                path_to_read: path.to_owned(),
                io_error,
            })
        };
        self.ca_file.as_ref().map(read).transpose()
    }

    /// [`Self::to_parts`], with the contents of `ca_file` already read.
    fn to_parts_with(
        &self,
        ca_certificates: Option<String>,
    ) -> Result<(HealthCheckConfig, Vec<FileHealthCheckHeader>), &'static str> {
        let accepted_statuses = self
            .accepted_statuses
            .iter()
            .map(|spec| parse_http_status_range(spec))
            .collect::<Result<Vec<_>, _>>()?;
        let mut proto = HealthCheckConfig {
            uri: self.uri.to_owned(),
            interval: self.interval,
            timeout: self.timeout,
            healthy_threshold: self.healthy_threshold,
            unhealthy_threshold: self.unhealthy_threshold,
            expected_status: self.expected_status,
            mode: self.mode.unwrap_or(HealthCheckMode::Http) as i32,
            accepted_statuses,
            port: self.port,
            headers: self
                .headers
                .iter()
                .map(|header| HealthCheckHeader {
                    name: header.name.to_owned(),
                    fingerprint: String::new(),
                })
                .collect(),
            method: self.method.map(|method| method as i32),
            tls: None,
            alpn: None,
        };
        HealthCheckTlsOptions {
            tls: self.tls,
            sni: self.sni.to_owned(),
            ca_certificates,
            verify: self.verify,
            alpn: self.alpn,
        }
        .apply_to(&mut proto)?;
        debug_assert_eq!(
            proto.tls.is_some(),
            self.tls,
            "a proto config has a TLS client iff the file asks for TLS"
        );
        // POST: the proto mirrors the file config exactly — the URI and all
        // timing knobs are carried through verbatim (no clamping or defaulting
        // happens at this layer; defaults are applied by serde at parse time).
        debug_assert_eq!(proto.uri, self.uri, "proto URI must mirror the file config");
        debug_assert!(
            proto.interval == self.interval
                && proto.timeout == self.timeout
                && proto.healthy_threshold == self.healthy_threshold
                && proto.unhealthy_threshold == self.unhealthy_threshold,
            "proto timing knobs must mirror the file config"
        );
        debug_assert_eq!(
            proto.port, self.port,
            "proto probe port must mirror the file config"
        );
        debug_assert_eq!(
            proto.accepted_statuses.len(),
            self.accepted_statuses.len(),
            "every accepted status spec must map to exactly one range"
        );
        debug_assert_eq!(
            proto.headers.len(),
            self.headers.len(),
            "every configured header must map to exactly one proto header"
        );
        validate_health_check_config(&proto)?;
        Ok((proto, self.headers.clone()))
    }
}

/// Lowest and highest valid HTTP status codes: RFC 9110 §15 calls values
/// outside `100..=599` invalid.
pub const HTTP_STATUS_MIN: u32 = 100;
pub const HTTP_STATUS_MAX: u32 = 599;

/// Parse one `accepted_statuses` entry of the TOML file or the CLI:
///
/// - `"any"`: every valid status, `100-599` — any well-formed HTTP response;
/// - `"Nxx"` with `N` in `1..=5`: the class `N00-N99`;
/// - `"A-B"`: the inclusive range `A..=B`;
/// - `"A"`: the single status `A`.
///
/// Bounds must lie in `100..=599` and `A <= B`.
pub fn parse_http_status_range(spec: &str) -> Result<HttpStatusRange, &'static str> {
    const INVALID: &str = "health check accepted status must be a code (\"404\"), a range \
                           (\"200-399\"), a class (\"2xx\") or \"any\"";
    let spec = spec.trim();
    let range = if spec.eq_ignore_ascii_case("any") {
        HttpStatusRange {
            start: HTTP_STATUS_MIN,
            end: HTTP_STATUS_MAX,
        }
    } else if let [class @ b'1'..=b'5', x1, x2] = spec.as_bytes()
        && x1.eq_ignore_ascii_case(&b'x')
        && x2.eq_ignore_ascii_case(&b'x')
    {
        let start = u32::from(class - b'0') * 100;
        HttpStatusRange {
            start,
            end: start + 99,
        }
    } else if let Some((start, end)) = spec.split_once('-') {
        HttpStatusRange {
            start: parse_status_code(start).ok_or(INVALID)?,
            end: parse_status_code(end).ok_or(INVALID)?,
        }
    } else {
        let code = parse_status_code(spec).ok_or(INVALID)?;
        HttpStatusRange {
            start: code,
            end: code,
        }
    };
    validate_http_status_range(&range)?;
    Ok(range)
}

/// A status code is ASCII digits only: `u32::from_str` alone would also take
/// a leading `+`.
fn parse_status_code(code: &str) -> Option<u32> {
    let code = code.trim();
    if code.is_empty() || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    code.parse().ok()
}

fn validate_http_status_range(range: &HttpStatusRange) -> Result<(), &'static str> {
    if range.start < HTTP_STATUS_MIN || range.end > HTTP_STATUS_MAX {
        return Err("health check accepted statuses must lie within 100-599");
    }
    if range.start > range.end {
        return Err("health check accepted status range must not end before it starts");
    }
    debug_assert!(
        (HTTP_STATUS_MIN..=HTTP_STATUS_MAX).contains(&range.start)
            && (HTTP_STATUS_MIN..=HTTP_STATUS_MAX).contains(&range.end),
        "a validated range must lie within the valid status codes"
    );
    Ok(())
}

/// Validate a cluster's client affinity key source, `affinity_header` or
/// `affinity_cookie`.
///
/// At most one of the two may be set, and the one that is must be an RFC 9110
/// `token` (a cookie name is a `token` too, RFC 6265 §4.1.1): a name no
/// request can carry would silently key every request on its source IP.
///
/// Two header names are refused although they are tokens, because the key
/// lookup can never find them among the request's headers: `Host`, which the
/// H1 parser folds into the request authority and elides (H2 carries it as
/// `:authority`), and `Cookie`, whose crumbs both parsers move into the cookie
/// jar — key on one cookie with `affinity_cookie` instead. Names compare
/// case-insensitively, as header names do.
///
/// Called on every `AddCluster`, so a TOML load, a reload, a saved state and
/// a direct API request are held to the same rule as `sozu cluster add`.
pub fn validate_affinity_key(
    affinity_header: Option<&str>,
    affinity_cookie: Option<&str>,
) -> Result<(), &'static str> {
    match (affinity_header, affinity_cookie) {
        (Some(_), Some(_)) => {
            Err("affinity_header and affinity_cookie are mutually exclusive: set at most one")
        }
        (Some(name), None) if !header_name_is_valid_token(name.as_bytes()) => {
            Err("affinity_header must be a non-empty RFC 9110 token (a header field name)")
        }
        (Some(name), None) if name.eq_ignore_ascii_case("host") => Err(
            "affinity_header cannot be Host: the request authority is not a header Sōzu keeps \
             (H1 folds Host into it, H2 sends :authority)",
        ),
        (Some(name), None) if name.eq_ignore_ascii_case("cookie") => Err(
            "affinity_header cannot be Cookie: cookies are parsed into a jar; key on one with \
             affinity_cookie instead",
        ),
        (None, Some(name)) if !header_name_is_valid_token(name.as_bytes()) => {
            Err("affinity_cookie must be a non-empty RFC 6265 cookie name (an RFC 9110 token)")
        }
        _ => Ok(()),
    }
}

/// Default `shard_min_backends`: the reference fleet of *Workload isolation
/// using shuffle sharding* (Colm MacCárthaigh, Amazon Builders' Library,
/// 2019), eight workers in shards of two. Below it the combinations are too
/// few to isolate anything: with four backends in shards of two, six shards
/// exist and nearly every pair of clients overlaps.
pub const DEFAULT_SHARD_MIN_BACKENDS: u32 = 8;

/// Validate a cluster's shuffle-sharding knobs (sozu-proxy/sozu#524).
///
/// `shard_percent` turns sharding on and must lie in `1..=100`;
/// `shard_min_backends` must be at least 2, the smallest shard; and
/// `shard_min_backends` or `shard_mode` without `shard_percent` is refused
/// rather than silently inert. Called at config load and on every
/// `AddCluster`.
pub fn validate_shuffle_sharding(
    shard_percent: Option<u32>,
    shard_min_backends: Option<u32>,
    shard_mode: Option<i32>,
) -> Result<(), &'static str> {
    let Some(percent) = shard_percent else {
        if shard_min_backends.is_some() || shard_mode.is_some() {
            return Err("shard_min_backends and shard_mode require shard_percent");
        }
        return Ok(());
    };
    if !(1..=100).contains(&percent) {
        return Err("shard_percent must lie in 1..=100");
    }
    if shard_min_backends.is_some_and(|minimum| minimum < 2) {
        return Err("shard_min_backends must be at least 2, the smallest shard");
    }
    if shard_mode.is_some_and(|mode| ShardMode::try_from(mode).is_err()) {
        return Err("shard_mode must be FALLBACK or STRICT");
    }
    Ok(())
}

/// Most custom request headers a health check may carry.
pub const HEALTH_CHECK_MAX_HEADERS: usize = 32;
/// Most `name + value + 4` bytes (the `: ` and CRLF an HTTP/1.1 line adds)
/// the custom headers of a health check may sum to.
pub const HEALTH_CHECK_MAX_HEADER_BYTES: usize = 8192;
/// Largest HPACK block the h2c probe may send: one HEADERS frame, which the
/// probe never splits, whose payload stays within the default
/// `SETTINGS_MAX_FRAME_SIZE` of 16384 bytes (RFC 9113 §6.5.2).
pub const HEALTH_CHECK_MAX_HPACK_BLOCK: usize = 16384;
/// Longest `:authority` the h2c probe can name: a [`std::net::SocketAddr`]
/// `Display` is at most `[` + 39 IPv6 digits + `%4294967295` + `]` + `:65535`.
pub const HEALTH_CHECK_MAX_AUTHORITY_LEN: usize = 1 + 39 + 11 + 1 + 6;

/// Header names the probe owns or that would change the connection framing.
const HEALTH_CHECK_FORBIDDEN_HEADERS: [&str; 10] = [
    "host",
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "content-length",
    "te",
    "trailer",
    "upgrade",
    "expect",
];

/// Bytes of an HPACK integer with a 7-bit prefix (RFC 7541 §5.1).
fn hpack_string_length_bytes(length: usize) -> usize {
    if length < 127 {
        return 1;
    }
    let mut rest = length - 127;
    let mut bytes = 1;
    loop {
        bytes += 1;
        rest >>= 7;
        if rest == 0 {
            return bytes;
        }
    }
}

/// Most bytes of PEM a health check may carry in `tls.ca_certificates`. The
/// certificates travel in every order that holds the check, whose frames are
/// bounded, and a private authority needs a few KiB.
pub const HEALTH_CHECK_MAX_CA_BYTES: usize = 64 * 1024;

/// Longest `:authority` the HTTP/2 probe of `cfg` can name: its server name
/// with any port, or the address of a backend.
fn health_check_max_authority_len(cfg: &HealthCheckConfig) -> usize {
    cfg.tls
        .as_ref()
        .and_then(|tls| tls.server_name.as_ref())
        .map_or(HEALTH_CHECK_MAX_AUTHORITY_LEN, |name| {
            name.len() + ":65535".len()
        })
}

/// Whether the probes of `cfg` hold the certificate of a backend against the
/// IP address they dial, which a `unix_path` backend does not have.
pub fn health_check_verifies_backend_ip(cfg: &HealthCheckConfig) -> bool {
    cfg.tls.as_ref().is_some_and(|tls| {
        tls.server_name.is_none() && tls.verification != Some(BackendTlsVerification::None as i32)
    })
}

/// Why no backend of a cluster checked by `cfg` may have a `unix_path`, or
/// `None` when they may.
pub fn health_check_unix_refusal(cfg: &HealthCheckConfig) -> Option<&'static str> {
    if cfg.port.is_some() {
        return Some(HEALTH_CHECK_PORT_UNIX_REFUSED);
    }
    health_check_verifies_backend_ip(cfg).then_some(HEALTH_CHECK_TLS_IP_UNIX_REFUSED)
}

/// Upper bound of the HPACK block the HTTP/2 probe encodes for `cfg`: the
/// four pseudo-headers with the longest possible `:authority`, then every
/// custom field as a literal with a new name (flag byte, the two string
/// lengths, name, value), none Huffman coded.
pub fn health_check_hpack_upper_bound(cfg: &HealthCheckConfig, value_lens: &[usize]) -> usize {
    // `:method GET`, `:scheme http` and `:scheme https` are static-table
    // entries, one byte each.
    let mut bound = 2;
    // `:method HEAD` is not: an indexed name plus the literal value.
    if cfg.method() == HealthCheckMethod::Head {
        bound += hpack_string_length_bytes("HEAD".len()) + "HEAD".len();
    }
    // `:path`: an indexed name, or the whole `/` entry, plus the literal URI.
    bound += 1 + hpack_string_length_bytes(cfg.uri.len()) + cfg.uri.len();
    // `:authority`: an indexed name plus the literal address or server name.
    let authority_len = health_check_max_authority_len(cfg);
    bound += 1 + hpack_string_length_bytes(authority_len) + authority_len;
    for (header, value_len) in cfg.headers.iter().zip(value_lens) {
        bound += 1
            + hpack_string_length_bytes(header.name.len())
            + header.name.len()
            + hpack_string_length_bytes(*value_len)
            + value_len;
    }
    bound
}

/// The per-value rules of a health-check header: no forbidden control byte,
/// and no leading or trailing SP or HTAB. Single source for
/// [`validate_health_check_headers`] and for the protected ingress value
/// (`crate::secret::SecretValue`); the diagnostics are static, they never
/// echo the value.
pub(crate) fn check_health_check_header_value(value: &str) -> Result<(), &'static str> {
    if header_value_contains_forbidden_controls(value.as_bytes()) {
        return Err("health check header value must not contain control bytes");
    }
    // RFC 9113 §8.2.1: a field value must not begin or end with SP or HTAB
    // (an HTTP/2 peer treats such a request as malformed). Protobuf and TOML
    // values keep their exact bytes, so they are refused instead of being
    // silently rewritten.
    if value.starts_with([' ', '\t']) || value.ends_with([' ', '\t']) {
        return Err("health check header value must not begin or end with a space or a tab");
    }
    Ok(())
}

/// Validate the names of the custom `headers` of a health check, which is all
/// a configuration holds of them. Diagnostics are static: they never echo a
/// configured name.
fn validate_health_check_headers(
    cfg: &HealthCheckConfig,
    mode: HealthCheckMode,
) -> Result<(), &'static str> {
    if cfg.headers.is_empty() {
        return Ok(());
    }
    match mode {
        HealthCheckMode::Http | HealthCheckMode::Https => {}
        HealthCheckMode::Tcp => {
            return Err(
                "health check headers apply to HTTP mode only: leave them unset with mode TCP",
            );
        }
        HealthCheckMode::Tls => {
            return Err(
                "health check headers apply to HTTPS mode only: leave them unset with mode TLS",
            );
        }
    }
    // The values would go to whoever answers the probe.
    if cfg
        .tls
        .as_ref()
        .is_some_and(|tls| tls.verification == Some(BackendTlsVerification::None as i32))
    {
        return Err(
            "health check headers need a verified backend certificate: they cannot be combined \
             with verify = \"none\"",
        );
    }
    if cfg.headers.len() > HEALTH_CHECK_MAX_HEADERS {
        return Err("health check carries more than 32 headers");
    }
    for (index, header) in cfg.headers.iter().enumerate() {
        if header.name.starts_with(':')
            || HEALTH_CHECK_FORBIDDEN_HEADERS
                .iter()
                .any(|forbidden| header.name.eq_ignore_ascii_case(forbidden))
        {
            return Err("health check header name is reserved for the probe or its framing");
        }
        if !header_name_is_valid_token(header.name.as_bytes()) {
            return Err("health check header name must be a non-empty RFC 9110 token");
        }
        if cfg.headers[..index]
            .iter()
            .any(|earlier| earlier.name.eq_ignore_ascii_case(&header.name))
        {
            return Err("health check header names must be unique, compared case-insensitively");
        }
        // Empty is an operator order the main process has yet to fingerprint;
        // anything else must be a fingerprint, or it is not metadata at all.
        if !header.fingerprint.is_empty()
            && header
                .fingerprint
                .parse::<crate::secret::HeaderFingerprint>()
                .is_err()
        {
            return Err("health check header fingerprint is malformed");
        }
    }
    Ok(())
}

/// Validate the clear `values` of the custom headers of `cfg`, whose names
/// [`validate_health_check_config`] validates: one value per header in the
/// same order and under the same name, each meeting the per-value rules,
/// within the 8192-byte wire sum and the one-frame HTTP/2 block. Diagnostics
/// are static: they never echo a name or a value, nor any length of a value.
pub fn validate_health_check_header_values(
    cfg: &HealthCheckConfig,
    values: &[HealthCheckHeaderValue],
) -> Result<(), &'static str> {
    if values.len() != cfg.headers.len() {
        return Err("health check carries a header value count different from its header count");
    }
    let mut wire_bytes = 0usize;
    for (header, carrier) in cfg.headers.iter().zip(values) {
        if header.name != carrier.name {
            return Err(
                "health check header values must follow the order and names of the headers",
            );
        }
        let text = std::str::from_utf8(&carrier.value)
            .map_err(|_| "health check header value must be valid UTF-8")?;
        check_health_check_header_value(text)?;
        wire_bytes = wire_bytes
            .saturating_add(header.name.len())
            .saturating_add(carrier.value.len())
            .saturating_add(4);
    }
    if wire_bytes > HEALTH_CHECK_MAX_HEADER_BYTES {
        return Err("health check headers exceed 8192 bytes (name + value + 4 per header)");
    }
    let value_lens: Vec<usize> = values.iter().map(|carrier| carrier.value.len()).collect();
    if health_check_hpack_upper_bound(cfg, &value_lens) > HEALTH_CHECK_MAX_HPACK_BLOCK {
        return Err("health check URI and headers may exceed the 16384-byte HTTP/2 probe block");
    }
    Ok(())
}

/// Whether `name` is a DNS name a TLS client can verify a certificate against
/// and send as SNI: labels of 1 to 63 letters, digits, `-` and `_`, neither
/// beginning nor ending with `-`, 253 bytes at most. The last label is not a
/// number, so no IPv4 address passes. Nothing here that rustls would refuse:
/// `sozu-lib` holds this rule against its `DnsName`.
fn is_dns_server_name(name: &str) -> bool {
    let is_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let last_is_number = name
        .rsplit('.')
        .next()
        .is_none_or(|label| label.bytes().all(|b| b.is_ascii_digit()));
    let is_name = name.len() <= 253 && name.split('.').all(is_label) && !last_is_number;
    debug_assert!(!is_name || name.parse::<std::net::IpAddr>().is_err());
    debug_assert!(!is_name || !name.is_empty() && !name.contains('*'));
    is_name
}

/// Read the `ca_file` of a health check, up to one byte over what
/// [`HealthCheckTlsOptions::apply_to`] accepts, whatever the size of the file.
pub fn read_health_check_ca_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut contents = String::new();
    std::fs::File::open(path)?
        .take(HEALTH_CHECK_MAX_CA_BYTES as u64 + 1)
        .read_to_string(&mut contents)?;
    debug_assert!(contents.len() <= HEALTH_CHECK_MAX_CA_BYTES + 1);
    Ok(contents)
}

const CA_FILE_TOO_LARGE: &str =
    "health check ca_file exceeds 65536 bytes: keep the authorities it needs";
const NOT_A_CA_CERTIFICATE: &str =
    "health check ca_file must hold PEM certificates that parse, and no other PEM block";

/// Split a PEM text in the certificates it holds, armour included, and whether
/// there is anything but blanks around them. Refused: a block of another kind, or
/// one with anything but lines of base64 between its markers. They are still to be
/// decoded.
fn split_ca_certificates(pem: &str) -> Result<(Vec<&str>, bool), &'static str> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut blocks = Vec::new();
    let mut is_commented = false;
    let mut rest = pem;
    loop {
        let start = rest.find(BEGIN);
        let around = &rest[..start.unwrap_or(rest.len())];
        if around.contains("-----BEGIN") || around.contains("-----END") {
            return Err(NOT_A_CA_CERTIFICATE);
        }
        is_commented |= !around.trim().is_empty();
        let Some(start) = start else {
            break;
        };
        let body = &rest[start + BEGIN.len()..];
        let size = body.find(END).ok_or(NOT_A_CA_CERTIFICATE)?;
        let body = &body[..size];
        // The PEM reader ignores the rest of the first line, even in base64, and what
        // follows any other end marker. Another reader ends a line at a lone `\r`.
        let first = body.lines().next().unwrap_or_default();
        let is_base64 = |b: u8| {
            b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b' ' | b'\t' | b'\n')
        };
        if !first.trim().is_empty() || !body.replace("\r\n", "\n").bytes().all(is_base64) {
            return Err(NOT_A_CA_CERTIFICATE);
        }
        let end = start + BEGIN.len() + size + END.len();
        blocks.push(&rest[start..end]);
        rest = &rest[end..];
    }
    debug_assert!(blocks.iter().all(|block| block.starts_with(BEGIN)));
    debug_assert!(blocks.iter().map(|block| block.len()).sum::<usize>() <= pem.len());
    Ok((blocks, is_commented))
}

/// The certificates of a `ca_file`, without the comments that many bundles have
/// around them. What is kept is sent, saved and shown to whoever asks for the
/// cluster, so nothing else of the file may be in it.
fn keep_ca_certificates(contents: &str) -> Result<String, &'static str> {
    if contents.len() > HEALTH_CHECK_MAX_CA_BYTES {
        return Err(CA_FILE_TOO_LARGE);
    }
    let (blocks, _) = split_ca_certificates(contents)?;
    if blocks.is_empty() {
        return Err(NOT_A_CA_CERTIFICATE);
    }
    let kept = blocks.join("\n") + "\n";
    debug_assert!(!kept.is_empty(), "a block has its armour");
    debug_assert!(kept.len() <= contents.len() + blocks.len());
    Ok(kept)
}

/// Check that `certificates` are PEM certificates and nothing else, within
/// [`HEALTH_CHECK_MAX_CA_BYTES`]. Diagnostics are static: what an operator
/// gives by mistake may be a private key.
fn validate_health_check_ca_certificates(certificates: &[String]) -> Result<(), &'static str> {
    let size = certificates
        .iter()
        .fold(0usize, |sum, pem| sum.saturating_add(pem.len()));
    if size > HEALTH_CHECK_MAX_CA_BYTES {
        return Err(CA_FILE_TOO_LARGE);
    }
    for pem in certificates {
        // The PEM reader skips what is around the blocks, and a block whose first line
        // is indented: they would be stored, saved and shown unseen.
        let (blocks, is_commented) = split_ca_certificates(pem)?;
        if is_commented || blocks.is_empty() {
            return Err(NOT_A_CA_CERTIFICATE);
        }
        let mut parsed = 0;
        for block in x509_parser::pem::Pem::iter_from_buffer(pem.as_bytes()) {
            let block = block.map_err(|_| NOT_A_CA_CERTIFICATE)?;
            let parses = block.label == "CERTIFICATE"
                && x509_parser::parse_x509_certificate(&block.contents)
                    .is_ok_and(|(rest, _)| rest.is_empty());
            if !parses {
                return Err(NOT_A_CA_CERTIFICATE);
            }
            parsed += 1;
        }
        if parsed != blocks.len() {
            return Err(NOT_A_CA_CERTIFICATE);
        }
    }
    debug_assert!(size <= HEALTH_CHECK_MAX_CA_BYTES);
    Ok(())
}

/// What stands for one certificate in an answer that leaves them out
/// ([`redact_ca_certificates`]). It is no certificate: a check that holds it is
/// refused, never applied without its authorities.
const REDACTED_CA_CERTIFICATE: &str = "<redacted certificate>";

/// Replace every certificate of `config` with a placeholder, for the answers
/// that hold the check of many clusters or of many workers: 64 KiB each would
/// overflow the largest frame of the command socket.
pub fn redact_ca_certificates(config: &mut HealthCheckConfig) {
    if let Some(tls) = &mut config.tls {
        let count = count_ca_certificates(&tls.ca_certificates);
        tls.ca_certificates = vec![REDACTED_CA_CERTIFICATE.to_owned(); count];
        debug_assert_eq!(count_ca_certificates(&tls.ca_certificates), count);
    }
}

/// How many certificates `ca_certificates` holds, redacted or not.
pub(crate) fn count_ca_certificates(ca_certificates: &[String]) -> usize {
    ca_certificates
        .iter()
        .map(|pem| match pem.as_str() {
            REDACTED_CA_CERTIFICATE => 1,
            pem => pem.matches("-----BEGIN CERTIFICATE-----").count(),
        })
        .sum()
}

/// Validate the `tls` and `alpn` fields of a health check in `mode`. Numbers
/// are checked before use: a generated getter reads an unknown one as the
/// default.
fn validate_health_check_tls(
    cfg: &HealthCheckConfig,
    mode: HealthCheckMode,
) -> Result<(), &'static str> {
    let is_known_alpn = cfg
        .alpn
        .is_none_or(|alpn| HealthCheckAlpn::try_from(alpn).is_ok());
    if !is_known_alpn {
        return Err("health check alpn must be http/1.1 or h2");
    }
    let tls = match (mode, &cfg.tls) {
        (HealthCheckMode::Http | HealthCheckMode::Tcp, None) => None,
        (HealthCheckMode::Https | HealthCheckMode::Tls, Some(tls)) => Some(tls),
        (HealthCheckMode::Http | HealthCheckMode::Tcp, Some(_)) => {
            return Err("health check tls applies to modes HTTPS and TLS only");
        }
        (HealthCheckMode::Https | HealthCheckMode::Tls, None) => {
            return Err("health check modes HTTPS and TLS need tls");
        }
    };
    if cfg.alpn.is_some() && mode != HealthCheckMode::Https {
        return Err("health check alpn applies to an HTTP probe inside TLS only: unset it");
    }
    let Some(tls) = tls else {
        return Ok(());
    };
    if tls
        .server_name
        .as_ref()
        .is_some_and(|name| !is_dns_server_name(name))
    {
        return Err(
            "health check sni must be a DNS name, without a wildcard nor a trailing dot; leave it \
             unset to verify the backend IP address",
        );
    }
    let verification = match tls.verification {
        None => BackendTlsVerification::SystemRoots,
        Some(number) => BackendTlsVerification::try_from(number)
            .map_err(|_| "health check TLS verification is unknown")?,
    };
    match verification {
        BackendTlsVerification::SystemRoots => {
            if !tls.ca_certificates.is_empty() {
                return Err("health check ca_certificates need verification CA_CERTIFICATES");
            }
        }
        BackendTlsVerification::CaCertificates => {
            if tls.ca_certificates.is_empty() {
                return Err("health check TLS verification needs ca_certificates");
            }
            validate_health_check_ca_certificates(&tls.ca_certificates)?;
        }
        BackendTlsVerification::None => {
            if !tls.ca_certificates.is_empty() {
                return Err("health check ca_file has no use with verify = \"none\": unset one");
            }
        }
    }
    debug_assert!(matches!(
        mode,
        HealthCheckMode::Https | HealthCheckMode::Tls
    ));
    debug_assert_eq!(
        tls.ca_certificates.is_empty(),
        verification != BackendTlsVerification::CaCertificates
    );
    Ok(())
}

/// Validate a [`HealthCheckConfig`] for the rules every layer relies on:
/// a known probe mode, strict positive thresholds, a URI that cannot
/// smuggle a second HTTP message on the wire (RFC 9110 §5.1 —
/// request-target; the leading `/` is only required in HTTP mode, the
/// only one that sends it), accepted status ranges within `100..=599`,
/// at most one of `expected_status` / `accepted_statuses`, neither in
/// TCP or TLS mode, which judge no status, a known `method`, unset in TCP and
/// TLS modes, which send no request, a TLS client exactly in the modes that
/// have one, and a probe `port`, when set, within `1..=65535`. Used by
/// the CLI request builder and the worker `SetHealthCheck` handler so
/// off-channel inputs (TOML reload, third-party clients) are
/// constrained the same way as `sozu cluster health-check set`.
///
/// The function is intentionally [`Result<(), &'static str>`] rather
/// than carrying a structured error: the diagnostics only flow into
/// CLI output / worker error responses where the message is the value.
pub fn validate_health_check_config(cfg: &HealthCheckConfig) -> Result<(), &'static str> {
    let Ok(mode) = HealthCheckMode::try_from(cfg.mode) else {
        return Err("health check mode must be HTTP, TCP, HTTPS or TLS");
    };
    let sends_request = match mode {
        HealthCheckMode::Http | HealthCheckMode::Https => true,
        HealthCheckMode::Tcp | HealthCheckMode::Tls => false,
    };
    if cfg.interval == 0 {
        return Err("health check interval must be > 0");
    }
    if cfg.timeout == 0 {
        return Err("health check timeout must be > 0");
    }
    if cfg.healthy_threshold == 0 {
        return Err("health check healthy_threshold must be > 0");
    }
    if cfg.unhealthy_threshold == 0 {
        return Err("health check unhealthy_threshold must be > 0");
    }
    // The URI only reaches the wire in a request; TCP and TLS modes ignore it
    // and may leave it empty. The control-byte check below still applies, so a
    // stored config never carries a URI that would smuggle a second message
    // if displayed or later reused.
    if sends_request && !cfg.uri.starts_with('/') {
        return Err("health check URI must start with '/'");
    }
    if cfg
        .uri
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t'))
    {
        return Err("health check URI must not contain CR, LF, NUL, or other C0 control bytes");
    }
    for range in &cfg.accepted_statuses {
        validate_http_status_range(range)?;
    }
    if cfg.expected_status != 0 && !cfg.accepted_statuses.is_empty() {
        return Err(
            "health check expected_status and accepted_statuses are mutually exclusive: \
             set at most one",
        );
    }
    // A TCP or TLS probe judges no status: a status field set beside it would
    // read as a constraint the probe silently does not apply.
    if cfg.expected_status != 0 || !cfg.accepted_statuses.is_empty() {
        match mode {
            HealthCheckMode::Http | HealthCheckMode::Https => {}
            HealthCheckMode::Tcp => {
                return Err(
                    "health check expected_status and accepted_statuses apply to HTTP mode only: \
                     leave them unset with mode TCP",
                );
            }
            HealthCheckMode::Tls => {
                return Err(
                    "health check expected_status and accepted_statuses apply to HTTPS mode only: \
                     leave them unset with mode TLS",
                );
            }
        }
    }
    // Checked on the number: the generated getter reads an unknown one as GET.
    if let Some(method) = cfg.method {
        if HealthCheckMethod::try_from(method).is_err() {
            return Err("health check method must be GET or HEAD");
        }
        match mode {
            HealthCheckMode::Http | HealthCheckMode::Https => {}
            HealthCheckMode::Tcp => {
                return Err(
                    "health check method applies to HTTP mode only: leave it unset with mode TCP",
                );
            }
            HealthCheckMode::Tls => {
                return Err(
                    "health check method applies to HTTPS mode only: leave it unset with mode TLS",
                );
            }
        }
    }
    validate_health_check_tls(cfg, mode)?;
    // The probe dials `ip:port`: 0 names no port, and a TCP port is 16 bits.
    if cfg
        .port
        .is_some_and(|port| !(1..=u32::from(u16::MAX)).contains(&port))
    {
        return Err("health check port must lie in 1..=65535");
    }
    validate_health_check_headers(cfg, mode)?;
    // POST: a validated config has strictly-positive timing knobs (a zero
    // interval/timeout/threshold would make the health-check loop spin or
    // never converge) and a request-target the worker can splice into an HTTP
    // probe without smuggling a second message. Every Ok return is a witness
    // for all of these.
    debug_assert!(
        cfg.interval > 0
            && cfg.timeout > 0
            && cfg.healthy_threshold > 0
            && cfg.unhealthy_threshold > 0,
        "validated health-check thresholds must all be strictly positive"
    );
    debug_assert!(
        !sends_request || cfg.uri.starts_with('/'),
        "a validated HTTP health-check URI must be an absolute path"
    );
    debug_assert!(
        cfg.expected_status == 0 || cfg.accepted_statuses.is_empty(),
        "a validated health check sets at most one of expected_status and accepted_statuses"
    );
    debug_assert!(
        sends_request || (cfg.expected_status == 0 && cfg.accepted_statuses.is_empty()),
        "a validated health check without a request sets no status field"
    );
    debug_assert!(
        cfg.method
            .is_none_or(|method| sends_request && HealthCheckMethod::try_from(method).is_ok()),
        "a validated method is a known one, on a health check that sends a request"
    );
    debug_assert!(
        cfg.port
            .is_none_or(|port| port != 0 && u16::try_from(port).is_ok()),
        "a validated health-check probe port is a non-zero 16-bit port"
    );
    debug_assert_eq!(
        cfg.tls.is_some(),
        matches!(mode, HealthCheckMode::Https | HealthCheckMode::Tls),
        "a validated health check has a TLS client iff its mode is a TLS one"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileClusterConfig {
    pub frontends: Vec<FileClusterFrontendConfig>,
    pub backends: Vec<FileBackendConfig>,
    pub protocol: FileClusterProtocolConfig,
    pub sticky_session: Option<bool>,
    pub https_redirect: Option<bool>,
    #[serde(default)]
    pub send_proxy: Option<bool>,
    #[serde(default)]
    pub load_balancing: LoadBalancingAlgorithms,
    pub answer_503: Option<String>,
    #[serde(default)]
    pub load_metric: Option<LoadMetric>,
    /// Backend-capability hint: `true` when the backend speaks HTTP/2 (h2c or h2+TLS once #1218 lands).
    /// Does NOT gate H2 at the frontend — frontend H2 is ALPN-negotiated independently (see `alpn_protocols`).
    pub http2: Option<bool>,
    /// Per-cluster HTTP answer template overrides keyed by HTTP status
    /// code (e.g. `"503"`). A `file://<path>` value names a file, any other
    /// value is the template itself — see [`resolve_answer_source`]. Loaded
    /// into [`Cluster::answers`] at build time via [`load_answers`].
    ///
    /// Layering: an entry here overrides the listener-level
    /// `[listeners.answers]` default for the matching status on
    /// requests routed to this cluster. The listener-level map is the
    /// global default; the cluster-level map is the per-cluster
    /// override.
    pub answers: Option<BTreeMap<String, String>>,
    /// Optional explicit port to use when building the `Location` header
    /// for an `https_redirect`. When unset, the listener's effective HTTPS
    /// port is used. Lets operators front a non-standard HTTPS port (e.g.
    /// 8443) on the redirect target while keeping `https_redirect = true`.
    pub https_redirect_port: Option<u32>,
    /// Authorized credentials for HTTP basic authentication, each the salted
    /// `username:$hmac-sha256$<hex(salt)>$<hex(mac)>` or the legacy unsalted
    /// `username:hex(sha256(password))` (lower-case hex), which the main
    /// process salts before storing it (see `crates/command/src/basic_auth.rs`).
    /// Empty list disables auth even when a frontend sets
    /// `required_auth = true` — such requests are rejected with 401.
    pub authorized_hashes: Option<Vec<String>>,
    /// Value of the `WWW-Authenticate` header of the 401 that an
    /// unauthenticated request gets, whole: `Basic realm="staff"`, not the
    /// realm alone. Treated as an opaque value (no template substitution).
    /// When it is unset, the answer has no such header.
    pub www_authenticate: Option<String>,
    /// Override the global per-(cluster, source-IP) connection limit for
    /// this cluster. `None` (field absent) inherits the global default
    /// `max_connections_per_ip`. `Some(0)` is explicit "unlimited for
    /// this cluster". `Some(n > 0)` overrides with the cluster-specific
    /// limit. The source IP is taken from the parsed proxy-protocol
    /// header when present, else `peer_addr`. On a UDP cluster it limits
    /// concurrent flows per datagram source address; UDP never inherits the
    /// global default.
    pub max_connections_per_ip: Option<u64>,
    /// Override the global per-(cluster, source-SUBNET) connection limit
    /// for this cluster. Same three-state semantics as
    /// [`FileClusterConfig::max_connections_per_ip`]: `None` inherits,
    /// `Some(0)` is explicit unlimited, `Some(n > 0)` overrides. This is
    /// an independent counter — a connection must satisfy BOTH caps.
    /// The mask itself is global and boot-time only (`subnet_ipv4_prefix`
    /// / `subnet_ipv6_prefix`), not overridable per cluster.
    pub max_connections_per_subnet: Option<u64>,
    /// Override the global `Retry-After` header value (seconds) emitted
    /// on HTTP 429 responses for this cluster. `None` inherits the global
    /// default. `Some(0)` omits the header. TCP clusters carry this
    /// field for shape uniformity but never emit the header (no HTTP
    /// envelope).
    pub retry_after: Option<u32>,
    /// Optional active health check. The wire format of an HTTP probe follows
    /// `cluster.http2` (HTTP/1.1 when false, HTTP/2 when true), unless `alpn`
    /// is set for a probe inside TLS.
    #[serde(default)]
    pub health_check: Option<FileHealthCheckConfig>,
    /// Optional UDP-specific cluster configuration, parsed from a
    /// `[clusters.<id>.udp]` block. Additive: clusters without a `udp`
    /// block produce `udp: None` on the resulting [`Cluster`].
    #[serde(default)]
    pub udp: Option<FileUdpClusterConfig>,
    /// Key an HTTP/HTTPS cluster's `HRW`/`MAGLEV` selection on the value of
    /// this request header instead of the client's source IP. A request
    /// without the header falls back to its source IP. Mutually exclusive
    /// with `affinity_cookie`; refused on a TCP cluster, which has no request
    /// headers and always keys on the source IP.
    #[serde(default)]
    pub affinity_header: Option<String>,
    /// Same as `affinity_header`, on the value of this request cookie.
    #[serde(default)]
    pub affinity_cookie: Option<String>,
    /// Shuffle sharding: restrict each client to a shard of
    /// `max(2, ceil(shard_percent × N / 100))` of the cluster's N primary
    /// backends, the top of the rendezvous ranking of its affinity key.
    /// Off when unset. See [`validate_shuffle_sharding`].
    #[serde(default)]
    pub shard_percent: Option<u32>,
    /// Sharding applies only from this many primary backends; defaults to
    /// [`DEFAULT_SHARD_MIN_BACKENDS`].
    #[serde(default)]
    pub shard_min_backends: Option<u32>,
    /// `FALLBACK` (default) spills an exhausted shard over to the rest of the
    /// cluster; `STRICT` refuses.
    #[serde(default)]
    pub shard_mode: Option<ShardMode>,
    /// Override the global `max_connection_attempts` for this cluster: how
    /// many backend connections a request may try, the first included,
    /// before it is answered `503` (HTTP) or closed (TCP). `None` inherits
    /// the global value. See [`validate_max_connection_attempts`].
    #[serde(default)]
    pub max_connection_attempts: Option<u32>,
    /// What selection does when health checks hold every backend down
    /// (sozu-proxy/sozu#1986). `true` routes to the backends anyway (the
    /// historical fail-open); `false` refuses: HTTP answers 503, TCP closes,
    /// UDP admits no new flow. Unset: `true`, or on a UDP cluster the legacy
    /// `udp.health.fail_open` when that is set; this key wins over it. See
    /// `Cluster::effective_fail_open` (`crates/command/src/proto/mod.rs`).
    #[serde(default)]
    pub fail_open: Option<bool>,
    /// Default connection cap, per worker, of every backend of this cluster
    /// that sets no `max_connections` of its own (sozu-proxy/sozu#1984).
    /// `None` or `0` leaves those backends unlimited. See
    /// `Cluster::max_connections_per_backend` (`crates/command/src/command.proto`).
    #[serde(default)]
    pub max_connections_per_backend: Option<u32>,
    /// Passive failure detection: how many counted failures take a backend
    /// down. Defaults to [`DEFAULT_ERROR_LIMIT`]. See
    /// [`validate_passive_detection`] and `doc/health_checks.md`.
    #[serde(default)]
    pub error_limit: Option<u32>,
    /// What a backend that reaches `error_limit` becomes: `"backoff"` (the
    /// default) or `"mark_down"`, which requires `health_check`.
    #[serde(default)]
    pub on_error: Option<FileOnError>,
    /// Which failures count: `"connect"` (the default), `"layer4"` or
    /// `"layer7"`, refused on a `protocol = "tcp"` cluster.
    #[serde(default)]
    pub observe: Option<FileObserve>,
}

/// UDP backend health-check configuration, parsed from
/// `[clusters.<id>.udp.health]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileUdpHealthConfig {
    /// probe mode, parsed in SCREAMING_SNAKE_CASE: `"HEALTH_OFF"`,
    /// `"TCP_PROBE"`, or `"UDP_PROBE"`. Unset, it is `UDP_PROBE` when
    /// `udp_probe_payload` is set, and `TCP_PROBE` otherwise.
    pub mode: Option<UdpHealthMode>,
    /// port of a `TCP_PROBE`, 1 to 65535. Any other value loads, and the worker
    /// uses the data port of the backend instead.
    pub tcp_port: Option<u32>,
    pub rise: Option<u32>,
    pub fall: Option<u32>,
    /// Kept for compatibility: the cluster-level `fail_open`
    /// ([`FileClusterConfig::fail_open`]) is preferred and wins when both are
    /// set. Read only when the cluster key is unset.
    pub fail_open: Option<bool>,
    /// hex-free literal payload sent for a `UDP_PROBE`, which opens a TCP
    /// connection without it. A `TCP_PROBE` does not send it.
    pub udp_probe_payload: Option<String>,
    /// `0` loads, and acts as `1`.
    pub probe_interval_seconds: Option<u32>,
    /// `0` loads, and acts as `1`.
    pub probe_timeout_seconds: Option<u32>,
}

impl FileUdpHealthConfig {
    pub fn to_proto(&self) -> UdpHealthConfig {
        UdpHealthConfig {
            mode: self.mode.map(|m| m as i32),
            tcp_port: self.tcp_port,
            rise: self.rise,
            fall: self.fall,
            fail_open: self.fail_open,
            udp_probe_payload: self
                .udp_probe_payload
                .as_ref()
                .map(|p| p.as_bytes().to_owned()),
            probe_interval_seconds: self.probe_interval_seconds,
            probe_timeout_seconds: self.probe_timeout_seconds,
        }
    }
}

/// UDP-specific cluster knobs, parsed from a `[clusters.<id>.udp]` block.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileUdpClusterConfig {
    /// flow affinity key, parsed in SCREAMING_SNAKE_CASE: `"SOURCE_IP"`
    /// (default) or `"SOURCE_IP_PORT"`.
    pub affinity_key: Option<UdpAffinityKey>,
    /// expected replies per flow; 0 = unlimited.
    pub responses: Option<u32>,
    /// max client datagrams per flow; 0 = unlimited.
    pub requests: Option<u32>,
    /// send a PROXY protocol v2 header to the backend.
    pub send_proxy_protocol: Option<bool>,
    /// prepend PPv2 to every datagram; false = first-datagram only.
    pub proxy_protocol_every_datagram: Option<bool>,
    /// optional backend health-check configuration.
    pub health: Option<FileUdpHealthConfig>,
}

impl FileUdpClusterConfig {
    pub fn to_proto(&self) -> UdpClusterConfig {
        UdpClusterConfig {
            affinity_key: self.affinity_key.map(|k| k as i32),
            responses: self.responses,
            requests: self.requests,
            send_proxy_protocol: self.send_proxy_protocol,
            proxy_protocol_every_datagram: self.proxy_protocol_every_datagram,
            health: self.health.as_ref().map(|h| h.to_proto()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    pub address: SocketAddr,
    pub weight: Option<u8>,
    pub sticky_id: Option<String>,
    pub backup: Option<bool>,
    pub backend_id: Option<String>,
    /// Dial this UNIX domain socket (absolute path, or `@name` for the Linux
    /// abstract namespace) instead of `address`, which then only identifies
    /// the backend within its cluster and must be unique there.
    pub unix_path: Option<String>,
    /// The most connections each worker keeps open to this backend
    /// (sozu-proxy/sozu#1984). `None` inherits the cluster's
    /// `max_connections_per_backend`, `Some(0)` is explicitly unlimited.
    #[serde(default)]
    pub max_connections: Option<u32>,
}

/// Check the `unix_path` of a cluster's backends: each parses, and each unix
/// backend's identity `address` is used by no other backend of the cluster,
/// since sozu tells backends apart by address.
fn validate_backend_unix_paths(
    cluster_id: &str,
    backends: &[BackendConfig],
) -> Result<(), ConfigError> {
    for (index, backend) in backends.iter().enumerate() {
        let Some(unix_path) = backend.unix_path.as_deref() else {
            continue;
        };
        let invalid = |reason| ConfigError::InvalidBackendUnixPath {
            cluster_id: cluster_id.to_owned(),
            address: backend.address,
            reason,
        };
        parse_backend_unix_path(unix_path).map_err(invalid)?;
        if backends
            .iter()
            .enumerate()
            .any(|(other, b)| other != index && b.address == backend.address)
        {
            return Err(invalid(
                "a unix backend's address is its identity and must be unique in the cluster",
            ));
        }
    }
    Ok(())
}

/// Turns a `host:port` string into socket addresses.
pub type BackendResolver<'a> = dyn Fn(&str) -> std::io::Result<Vec<SocketAddr>> + 'a;

/// The system resolver (`std::net::ToSocketAddrs`).
pub fn system_resolver(address: &str) -> std::io::Result<Vec<SocketAddr>> {
    address.to_socket_addrs().map(Iterator::collect)
}

/// A backend as written in the configuration file. `address` is either a
/// socket address (`"127.0.0.1:8080"`, `"[::1]:8080"`) or a `host:port`
/// (`"ingress:8080"`) that [`FileBackendConfig::resolve`] turns into one
/// [`BackendConfig`] per resolved address when the file is loaded
/// (sozu-proxy/sozu#347). Workers only ever receive socket addresses.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileBackendConfig {
    pub address: String,
    pub weight: Option<u8>,
    pub sticky_id: Option<String>,
    pub backup: Option<bool>,
    pub backend_id: Option<String>,
    /// Carried unchanged onto every backend this entry resolves to; see
    /// [`BackendConfig::unix_path`].
    pub unix_path: Option<String>,
    /// Carried unchanged onto every backend this entry resolves to, so a
    /// `host:port` caps each resolved address on its own; see
    /// [`BackendConfig::max_connections`].
    #[serde(default)]
    pub max_connections: Option<u32>,
}

/// Whether `host` is spelled like a legacy `inet_aton` address: every
/// dot-separated component is non-empty and either all decimal/octal digits
/// or `0x`/`0X` followed by ASCII hex digits. Ordinary names (`dead.beef`,
/// `123.example.com`) have a non-numeric component and do not match.
fn is_legacy_numeric_host(host: &str) -> bool {
    host.split('.').all(|component| {
        !component.is_empty()
            && match component
                .strip_prefix("0x")
                .or_else(|| component.strip_prefix("0X"))
            {
                Some(hex) => hex.bytes().all(|byte| byte.is_ascii_hexdigit()),
                None => component.bytes().all(|byte| byte.is_ascii_digit()),
            }
    })
}

impl FileBackendConfig {
    /// Resolves this entry into backends, once, through `resolver`
    /// ([`system_resolver`] outside tests).
    ///
    /// A socket-address literal never reaches the resolver and keeps its
    /// configured `backend_id`, or the positional default id
    /// `<cluster_id>-<index>-<address>`, where `index` is the entry's position
    /// in the file's `backends` list, so it does not move when a name before
    /// it resolves to more or fewer addresses. A `host:port`
    /// yields one backend per distinct resolved address, sorted so the
    /// result does not depend on the resolver's answer order, each with a
    /// deterministic id: `<backend_id>-<address>` when `backend_id` is set,
    /// `<cluster_id>-<host:port>-<address>` otherwise. When the name
    /// resolves, a configured `sticky_id` is suffixed with `-<address>` too,
    /// so it stays unique in the cluster and does not change when the answer
    /// grows or shrinks.
    ///
    /// A host made only of dot-separated decimal, octal or `0x` hexadecimal
    /// components that is not a valid IP literal (`010.0.0.1`, `1.2.3`,
    /// `0x7f.1`) is refused before the resolver: getaddrinfo reads such
    /// strings as legacy `inet_aton` shorthand (`8.0.0.1`, `1.2.0.3`,
    /// `127.0.0.1`), which the socket-address parser always rejected. An
    /// unbracketed IPv6 literal (`::1:8080`) is refused the same way:
    /// getaddrinfo would split it on the last colon.
    pub fn resolve(
        &self,
        cluster_id: &str,
        index: usize,
        resolver: &BackendResolver<'_>,
    ) -> Result<Vec<BackendConfig>, ConfigError> {
        if let Ok(address) = self.address.parse::<SocketAddr>() {
            return Ok(vec![BackendConfig {
                address,
                weight: self.weight,
                sticky_id: self.sticky_id.clone(),
                backup: self.backup,
                backend_id: Some(
                    self.backend_id
                        .to_owned()
                        .unwrap_or_else(|| format!("{cluster_id}-{index}-{address}")),
                ),
                unix_path: self.unix_path.clone(),
                max_connections: self.max_connections,
            }]);
        }

        let error = |reason: String| ConfigError::BackendAddressResolution {
            cluster_id: cluster_id.to_owned(),
            address: self.address.clone(),
            reason,
        };
        if let Some((host, _port)) = self.address.rsplit_once(':') {
            if host.contains(':') {
                return Err(error(format!(
                    "{host:?} is an unbracketed IPv6 literal, IPv6 literals must use [address]:port"
                )));
            }
            if !host.is_empty() && is_legacy_numeric_host(host) {
                return Err(error(format!(
                    "{host:?} is not a valid IP address literal and numeric shorthand is not accepted"
                )));
            }
        }
        let addresses = resolver(&self.address).map_err(|io_error| error(io_error.to_string()))?;
        self.expand(cluster_id, addresses)
    }

    /// Turns the addresses a `host:port` entry resolved to into backends:
    /// the naming half of [`FileBackendConfig::resolve`], kept apart from
    /// the resolver so it can be exercised with any set of addresses.
    fn expand(
        &self,
        cluster_id: &str,
        mut addresses: Vec<SocketAddr>,
    ) -> Result<Vec<BackendConfig>, ConfigError> {
        addresses.sort_unstable();
        addresses.dedup();
        if addresses.is_empty() {
            return Err(ConfigError::BackendAddressResolution {
                cluster_id: cluster_id.to_owned(),
                address: self.address.clone(),
                reason: "the name resolved to no address".to_owned(),
            });
        }

        let backends: Vec<BackendConfig> = addresses
            .iter()
            .map(|address| BackendConfig {
                address: *address,
                weight: self.weight,
                sticky_id: self
                    .sticky_id
                    .as_ref()
                    .map(|sticky_id| format!("{sticky_id}-{address}")),
                backup: self.backup,
                backend_id: Some(match &self.backend_id {
                    Some(backend_id) => format!("{backend_id}-{address}"),
                    None => format!("{cluster_id}-{}-{address}", self.address),
                }),
                unix_path: self.unix_path.clone(),
                max_connections: self.max_connections,
            })
            .collect();

        // POST: one backend per distinct resolved address, every one carrying
        // a distinct id. Downstream state keys backends by `(backend_id,
        // address)`, so the address alone already keeps them apart; the
        // address-suffixed id keeps logs, metrics and removals unambiguous.
        debug_assert_eq!(backends.len(), addresses.len());
        debug_assert!(
            backends
                .iter()
                .map(|backend| backend.backend_id.as_deref())
                .collect::<HashSet<_>>()
                .len()
                == backends.len(),
            "resolved backends must carry distinct ids"
        );
        Ok(backends)
    }
}

impl FileClusterConfig {
    pub fn to_cluster_config(
        self,
        cluster_id: &str,
        expect_proxy: &HashSet<SocketAddr>,
    ) -> Result<ClusterConfig, ConfigError> {
        self.to_cluster_config_with(cluster_id, expect_proxy, Some(&system_resolver))
    }

    /// [`FileClusterConfig::to_cluster_config`] with the backend resolver
    /// chosen by the caller. `None` leaves every `host:port` entry out and
    /// keeps only socket-address literals: a control command reads the
    /// configuration for its scalar settings and must not depend on DNS.
    pub fn to_cluster_config_with(
        self,
        cluster_id: &str,
        expect_proxy: &HashSet<SocketAddr>,
        resolver: Option<&BackendResolver<'_>>,
    ) -> Result<ClusterConfig, ConfigError> {
        // PRE: every frontend that converts cleanly must survive into the built
        // cluster — no frontend is silently dropped during conversion.
        let requested_frontend_count = self.frontends.len();
        validate_affinity_key(
            self.affinity_header.as_deref(),
            self.affinity_cookie.as_deref(),
        )
        .map_err(|reason| ConfigError::InvalidAffinityKey {
            cluster_id: cluster_id.to_owned(),
            reason,
        })?;
        validate_shuffle_sharding(
            self.shard_percent,
            self.shard_min_backends,
            self.shard_mode.map(|mode| mode as i32),
        )
        .map_err(|reason| ConfigError::InvalidShuffleSharding {
            cluster_id: cluster_id.to_owned(),
            reason,
        })?;
        if let Some(attempts) = self.max_connection_attempts {
            validate_max_connection_attempts(attempts).map_err(|reason| {
                ConfigError::InvalidMaxConnectionAttempts {
                    cluster_id: Some(cluster_id.to_owned()),
                    value: attempts,
                    reason,
                }
            })?;
        }
        let on_error = self.on_error.map(OnError::from);
        let observe = self.observe.map(ObserveMode::from);
        validate_passive_detection(
            self.error_limit,
            on_error.map(|on_error| on_error as i32),
            observe.map(|observe| observe as i32),
            self.health_check.is_some(),
        )
        .map_err(|reason| ConfigError::InvalidPassiveDetection {
            cluster_id: cluster_id.to_owned(),
            reason,
        })?;
        let mut backends = Vec::with_capacity(self.backends.len());
        for (index, backend) in self.backends.iter().enumerate() {
            match resolver {
                Some(resolver) => backends.extend(backend.resolve(cluster_id, index, resolver)?),
                None if backend.address.parse::<SocketAddr>().is_ok() => {
                    backends.extend(backend.resolve(cluster_id, index, &system_resolver)?)
                }
                None => {}
            }
        }
        // POST: every file entry yields at least one backend when resolving.
        debug_assert!(resolver.is_none() || backends.len() >= self.backends.len());
        let ca_certificates = match &self.health_check {
            Some(health_check) => health_check.load_ca_file()?,
            None => None,
        };
        let (health_check, health_check_header_files) = match self
            .health_check
            .as_ref()
            .map(|health_check| health_check.to_parts_with(ca_certificates))
            .transpose()
            .map_err(|reason| ConfigError::InvalidHealthCheck {
                cluster_id: cluster_id.to_owned(),
                reason,
            })? {
            Some((config, files)) => (Some(config), files),
            None => (None, Vec::new()),
        };
        validate_backend_unix_paths(cluster_id, &backends)?;
        // The file entries, not only the expanded backends: an entry DNS did
        // not expand (no resolver) still names a `unix_path`.
        if let Some(reason) = health_check
            .as_ref()
            .and_then(health_check_unix_refusal)
            .filter(|_| self.backends.iter().any(|b| b.unix_path.is_some()))
        {
            return Err(ConfigError::InvalidHealthCheck {
                cluster_id: cluster_id.to_owned(),
                reason,
            });
        }
        if let Some(notice) = health_check.as_ref().and_then(health_check_tls_notice) {
            warn!("cluster {}: {}", cluster_id, notice);
        }
        match self.protocol {
            FileClusterProtocolConfig::Tcp => {
                // A TCP cluster has no request to read a header or a cookie
                // from: it always keys on the source IP. Refused rather than
                // ignored, so the file never claims a key the proxy does not use.
                if self.affinity_header.is_some() || self.affinity_cookie.is_some() {
                    return Err(ConfigError::InvalidAffinityKey {
                        cluster_id: cluster_id.to_owned(),
                        reason: "a TCP cluster always keys on the client source IP: \
                                 affinity_header and affinity_cookie apply to HTTP clusters only",
                    });
                }
                // A TCP session counts no request, so `requests` would read
                // `0` on every backend: `LEAST_LOADED` would send every
                // connection to the first one and `POWER_OF_TWO` would draw
                // at random (#1983). Nor does it time one (#676). Refused rather
                // than ignored, so the file never claims a metric the proxy does
                // not measure.
                if let Some(reason) = self.load_metric.and_then(tcp_load_metric_refusal) {
                    return Err(ConfigError::InvalidLoadMetric {
                        cluster_id: cluster_id.to_owned(),
                        reason,
                    });
                }
                // The TCP proxy reads no HTTP response: refused rather than
                // silently observed as layer4, so the file never claims a
                // signal the proxy does not read.
                if observe == Some(ObserveMode::Layer7) {
                    return Err(ConfigError::InvalidPassiveDetection {
                        cluster_id: cluster_id.to_owned(),
                        reason: LAYER7_ON_TCP_CLUSTER,
                    });
                }
                warn_of_idle_keys(
                    format_args!("cluster {cluster_id}"),
                    &[
                        ("sticky_session", self.sticky_session == Some(true)),
                        ("https_redirect", self.https_redirect == Some(true)),
                        ("https_redirect_port", self.https_redirect_port.is_some()),
                        ("http2", self.http2 == Some(true)),
                        ("answer_503", self.answer_503.is_some()),
                        (
                            "answers",
                            self.answers.as_ref().is_some_and(|pages| !pages.is_empty()),
                        ),
                        (
                            "authorized_hashes",
                            self.authorized_hashes
                                .as_ref()
                                .is_some_and(|hashes| !hashes.is_empty()),
                        ),
                        ("www_authenticate", self.www_authenticate.is_some()),
                        ("retry_after", self.retry_after.is_some()),
                    ],
                    "a TCP cluster relays bytes and reads no request in them",
                );
                let mut has_expect_proxy = None;
                let mut frontends = Vec::new();
                for f in self.frontends {
                    if expect_proxy.contains(&f.address) {
                        match has_expect_proxy {
                            Some(true) => {}
                            Some(false) => {
                                return Err(ConfigError::Incompatible {
                                    object: ObjectKind::Cluster,
                                    id: cluster_id.to_owned(),
                                    kind: IncompatibilityKind::ProxyProtocol,
                                });
                            }
                            None => has_expect_proxy = Some(true),
                        }
                    } else {
                        match has_expect_proxy {
                            Some(false) => {}
                            Some(true) => {
                                return Err(ConfigError::Incompatible {
                                    object: ObjectKind::Cluster,
                                    id: cluster_id.to_owned(),
                                    kind: IncompatibilityKind::ProxyProtocol,
                                });
                            }
                            None => has_expect_proxy = Some(false),
                        }
                    }
                    let tcp_frontend = f.to_tcp_front()?;
                    frontends.push(tcp_frontend);
                }

                let send_proxy = self.send_proxy.unwrap_or(false);
                let expect_proxy = has_expect_proxy.unwrap_or(false);
                let proxy_protocol = match (send_proxy, expect_proxy) {
                    (true, true) => Some(ProxyProtocolConfig::RelayHeader),
                    (true, false) => Some(ProxyProtocolConfig::SendHeader),
                    (false, true) => Some(ProxyProtocolConfig::ExpectHeader),
                    _ => None,
                };

                let answers = match self.answers.as_ref() {
                    Some(map) => load_answers(map)?,
                    None => BTreeMap::new(),
                };

                let udp = self.udp.as_ref().map(|u| u.to_proto());
                // POST: every requested frontend converted (none dropped), and
                // the resolved proxy-protocol mode is the documented function of
                // the (send, expect) pair — expect-only must never resolve to a
                // send-header mode and vice versa, which would corrupt the wire
                // framing.
                debug_assert_eq!(
                    frontends.len(),
                    requested_frontend_count,
                    "every TCP frontend must survive conversion"
                );
                debug_assert_eq!(
                    proxy_protocol,
                    match (send_proxy, expect_proxy) {
                        (true, true) => Some(ProxyProtocolConfig::RelayHeader),
                        (true, false) => Some(ProxyProtocolConfig::SendHeader),
                        (false, true) => Some(ProxyProtocolConfig::ExpectHeader),
                        (false, false) => None,
                    },
                    "proxy_protocol must be the (send, expect) function"
                );

                Ok(ClusterConfig::Tcp(TcpClusterConfig {
                    cluster_id: cluster_id.to_string(),
                    frontends,
                    backends,
                    proxy_protocol,
                    load_balancing: self.load_balancing,
                    load_metric: self.load_metric,
                    answers,
                    https_redirect_port: self.https_redirect_port,
                    authorized_hashes: self.authorized_hashes.unwrap_or_default(),
                    www_authenticate: self.www_authenticate,
                    max_connections_per_ip: self.max_connections_per_ip,
                    max_connections_per_subnet: self.max_connections_per_subnet,
                    retry_after: self.retry_after,
                    health_check,
                    health_check_header_files,
                    udp,
                    shard_percent: self.shard_percent,
                    shard_min_backends: self.shard_min_backends,
                    shard_mode: self.shard_mode,
                    max_connection_attempts: self.max_connection_attempts,
                    fail_open: self.fail_open,
                    max_connections_per_backend: self.max_connections_per_backend,
                    error_limit: self.error_limit,
                    on_error,
                    observe,
                }))
            }
            FileClusterProtocolConfig::Http => {
                warn_of_idle_keys(
                    format_args!("cluster {cluster_id}"),
                    &[("send_proxy", self.send_proxy == Some(true))],
                    "the backends of an HTTP cluster get the address of the client in the \
                     forwarding headers",
                );
                warn_of_idle_keys(
                    format_args!("cluster {cluster_id}"),
                    &[("udp", self.udp.is_some())],
                    "an HTTP cluster relays no datagram",
                );
                let mut frontends = Vec::new();
                for frontend in self.frontends {
                    let http_frontend = frontend.to_http_front(cluster_id)?;
                    frontends.push(http_frontend);
                }

                let answer_503 = self.answer_503.as_ref().and_then(|path| {
                    Config::load_file(path)
                        .map_err(|e| {
                            error!("cannot load 503 error page at path '{}': {:?}", path, e);
                            e
                        })
                        .ok()
                });

                let answers = match self.answers.as_ref() {
                    Some(map) => load_answers(map)?,
                    None => BTreeMap::new(),
                };

                let udp = self.udp.as_ref().map(|u| u.to_proto());
                // POST: every requested HTTP frontend converted — none dropped
                // (a dropped frontend would silently stop routing a hostname).
                debug_assert_eq!(
                    frontends.len(),
                    requested_frontend_count,
                    "every HTTP frontend must survive conversion"
                );

                Ok(ClusterConfig::Http(HttpClusterConfig {
                    cluster_id: cluster_id.to_string(),
                    frontends,
                    backends,
                    sticky_session: self.sticky_session.unwrap_or(false),
                    https_redirect: self.https_redirect.unwrap_or(false),
                    load_balancing: self.load_balancing,
                    load_metric: self.load_metric,
                    answer_503,
                    http2: self.http2,
                    answers,
                    https_redirect_port: self.https_redirect_port,
                    authorized_hashes: self.authorized_hashes.unwrap_or_default(),
                    www_authenticate: self.www_authenticate,
                    max_connections_per_ip: self.max_connections_per_ip,
                    max_connections_per_subnet: self.max_connections_per_subnet,
                    retry_after: self.retry_after,
                    health_check,
                    health_check_header_files,
                    udp,
                    affinity_header: self.affinity_header,
                    affinity_cookie: self.affinity_cookie,
                    shard_percent: self.shard_percent,
                    shard_min_backends: self.shard_min_backends,
                    shard_mode: self.shard_mode,
                    max_connection_attempts: self.max_connection_attempts,
                    fail_open: self.fail_open,
                    max_connections_per_backend: self.max_connections_per_backend,
                    error_limit: self.error_limit,
                    on_error,
                    observe,
                }))
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpFrontendConfig {
    pub address: SocketAddr,
    pub hostname: String,
    pub path: PathRule,
    pub method: Option<String>,
    pub certificate: Option<String>,
    pub key: Option<String>,
    pub certificate_chain: Option<Vec<String>>,
    #[serde(default)]
    pub tls_versions: Vec<TlsVersion>,
    /// Every release writes it into the upgrade payload; one without it
    /// reads as `TREE`, see `default_frontend_position`.
    #[serde(default = "default_frontend_position")]
    pub position: RulePosition,
    pub tags: Option<BTreeMap<String, String>>,
    /// Resolved redirect policy. `None` keeps the proto-default `FORWARD`.
    #[serde(default)]
    pub redirect: Option<RedirectPolicy>,
    /// Resolved redirect scheme. `None` keeps the proto-default `USE_SAME`.
    #[serde(default)]
    pub redirect_scheme: Option<RedirectScheme>,
    #[serde(default)]
    pub redirect_template: Option<String>,
    #[serde(default)]
    pub rewrite_host: Option<String>,
    #[serde(default)]
    pub rewrite_path: Option<String>,
    #[serde(default)]
    pub rewrite_port: Option<u32>,
    #[serde(default)]
    pub required_auth: Option<bool>,
    /// Header mutations applied to requests and/or responses passing through
    /// this frontend. Empty by default.
    #[serde(default)]
    pub headers: Vec<Header>,
    /// Resolved per-frontend HSTS (RFC 6797) policy. `None` means inherit
    /// the listener default at frontend-add time in the worker.
    #[serde(default)]
    pub hsts: Option<HstsConfig>,
    /// Header predicates the request must all satisfy for this frontend to
    /// match (sozu-proxy/sozu#1253). Empty by default.
    #[serde(default)]
    pub header_predicates: Vec<HeaderPredicate>,
    /// Status of a `RedirectPolicy::Answer` frontend (sozu-proxy/sozu#1962).
    /// Left out of the upgrade payload when absent, so a frontend that does
    /// not answer serializes as it did before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_status: Option<u32>,
    /// Priority among the frontends this one overlaps (sozu-proxy/sozu#1963),
    /// never `Some(0)`. Left out of the upgrade payload when absent: this
    /// struct denies unknown fields, so an older release refuses a payload
    /// that names the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    /// The clusters that share the requests of this frontend
    /// (sozu-proxy/sozu#2009), one of [`Config::frontends`]; empty for the
    /// frontend of a cluster. Left out of the upgrade payload when empty, for the
    /// reason given on `priority`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weighted_clusters: Vec<WeightedCluster>,
}

impl fmt::Debug for HttpFrontendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let certificate = self.certificate.as_ref().map(|_| "[redacted]");
        let certificate_len = self.certificate.as_ref().map(String::len);
        let key = self.key.as_ref().map(|_| "[redacted]");
        let key_len = self.key.as_ref().map(String::len);
        let certificate_chain = self.certificate_chain.as_ref().map(|_| "[redacted]");
        let certificate_chain_count = self.certificate_chain.as_ref().map(Vec::len);
        let certificate_chain_len = self.certificate_chain.as_ref().map(|chain| {
            chain
                .iter()
                .map(String::len)
                .fold(0usize, usize::saturating_add)
        });
        let method_len = self.method.as_ref().map(String::len);
        let redirect_template_len = self.redirect_template.as_ref().map(String::len);
        let rewrite_host_len = self.rewrite_host.as_ref().map(String::len);
        let rewrite_path_len = self.rewrite_path.as_ref().map(String::len);

        f.debug_struct("HttpFrontendConfig")
            .field("address", &self.address)
            .field("hostname_len", &self.hostname.len())
            .field("path_kind", &self.path.kind)
            .field("path_len", &self.path.value.len())
            .field("method_len", &method_len)
            .field("certificate", &certificate)
            .field("certificate_len", &certificate_len)
            .field("key", &key)
            .field("key_len", &key_len)
            .field("certificate_chain", &certificate_chain)
            .field("certificate_chain_count", &certificate_chain_count)
            .field("certificate_chain_len", &certificate_chain_len)
            .field("tls_versions_count", &self.tls_versions.len())
            .field("position", &self.position)
            .field(
                "tags_count",
                &self.tags.as_ref().map(BTreeMap::len).unwrap_or_default(),
            )
            .field("redirect", &self.redirect)
            .field("redirect_scheme", &self.redirect_scheme)
            .field("redirect_template_len", &redirect_template_len)
            .field("rewrite_host_len", &rewrite_host_len)
            .field("rewrite_path_len", &rewrite_path_len)
            .field("rewrite_port", &self.rewrite_port)
            .field("required_auth", &self.required_auth)
            .field("headers_count", &self.headers.len())
            .field("hsts", &self.hsts)
            .field("header_predicates_count", &self.header_predicates.len())
            .field("answer_status", &self.answer_status)
            .field("priority", &self.priority)
            .field("weighted_clusters", &self.weighted_clusters)
            .finish()
    }
}

impl HttpFrontendConfig {
    /// The orders for this frontend of the cluster `cluster_id`.
    pub fn generate_requests(&self, cluster_id: &str) -> Vec<Request> {
        self.requests_for(Some(cluster_id))
    }

    /// The orders for this frontend, whose requests its `weighted_clusters` share.
    pub fn generate_shared_requests(&self) -> Vec<Request> {
        self.requests_for(None)
    }

    fn requests_for(&self, cluster_id: Option<&str>) -> Vec<Request> {
        debug_assert_eq!(
            cluster_id.is_some(),
            self.weighted_clusters.is_empty(),
            "a frontend of the file has one cluster, or several that share it"
        );
        let front = RequestHttpFrontend {
            cluster_id: cluster_id.map(ToOwned::to_owned),
            address: self.address.into(),
            hostname: self.hostname.clone(),
            path: self.path.clone(),
            method: self.method.clone(),
            position: self.position.into(),
            tags: self.tags.clone().unwrap_or_default(),
            redirect: self.redirect.map(|r| r as i32),
            required_auth: self.required_auth,
            redirect_scheme: self.redirect_scheme.map(|s| s as i32),
            redirect_template: self.redirect_template.clone(),
            rewrite_host: self.rewrite_host.clone(),
            rewrite_path: self.rewrite_path.clone(),
            rewrite_port: self.rewrite_port,
            headers: self.headers.clone(),
            hsts: self.hsts,
            header_predicates: self.header_predicates.clone(),
            answer_status: self.answer_status,
            priority: self.priority,
            weighted_clusters: self.weighted_clusters.clone(),
        };
        debug_assert!(
            front.clusters().next().is_some(),
            "a frontend of the file routes to a cluster"
        );

        let (Some(key), Some(certificate)) = (&self.key, &self.certificate) else {
            return vec![RequestType::add_http_frontend(front).into()];
        };
        let certificate = AddCertificate {
            address: self.address.into(),
            certificate: CertificateAndKey {
                key: key.to_owned(),
                certificate: certificate.to_owned(),
                certificate_chain: self.certificate_chain.clone().unwrap_or_default(),
                versions: self.tls_versions.iter().map(|v| *v as i32).collect(),
                // This field is used to override the certificate subject and san, we should not set it when
                // loading the configuration, as we may provide a wildcard certificate for a specific domain.
                // As a result, we will reject legit traffic for others domains as the certificate resolver will
                // not load twice the same certificate and then do not register the certificate for others domains.
                names: vec![],
            },
            expired_at: None,
        };
        vec![
            RequestType::AddCertificate(certificate).into(),
            RequestType::add_https_frontend(front).into(),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpClusterConfig {
    pub cluster_id: String,
    pub frontends: Vec<HttpFrontendConfig>,
    pub backends: Vec<BackendConfig>,
    pub sticky_session: bool,
    pub https_redirect: bool,
    pub load_balancing: LoadBalancingAlgorithms,
    pub load_metric: Option<LoadMetric>,
    pub answer_503: Option<String>,
    pub http2: Option<bool>,
    /// Per-status template body map (already loaded from disk). Maps to
    /// the proto [`Cluster::answers`] field.
    #[serde(default)]
    pub answers: BTreeMap<String, String>,
    #[serde(default)]
    pub https_redirect_port: Option<u32>,
    #[serde(default)]
    pub authorized_hashes: Vec<String>,
    #[serde(default)]
    pub www_authenticate: Option<String>,
    /// Per-cluster override of the global `max_connections_per_ip`. See
    /// [`FileClusterConfig::max_connections_per_ip`] for semantics.
    #[serde(default)]
    pub max_connections_per_ip: Option<u64>,
    /// Per-cluster override of the global `max_connections_per_subnet`.
    /// See [`FileClusterConfig::max_connections_per_subnet`] for
    /// semantics: an independent second cap, not a replacement for the
    /// per-IP one.
    #[serde(default)]
    pub max_connections_per_subnet: Option<u64>,
    /// Per-cluster override of the global `retry_after` HTTP-429 header
    /// value (seconds). See [`FileClusterConfig::retry_after`].
    #[serde(default)]
    pub retry_after: Option<u32>,
    /// Optional active health check. The wire format of an HTTP probe follows
    /// `cluster.http2` (HTTP/1.1 when false, HTTP/2 when true), unless `alpn`
    /// is set for a probe inside TLS.
    #[serde(default)]
    pub health_check: Option<HealthCheckConfig>,
    /// Where each header named by `health_check` reads its value from, in the
    /// same order. References, never values: they are kept for the protected
    /// activation and never copied into an `AddCluster` order.
    #[serde(default)]
    pub health_check_header_files: Vec<FileHealthCheckHeader>,
    /// Optional UDP-specific cluster configuration. Always `None` for HTTP
    /// clusters; carried for shape uniformity with the proto [`Cluster`].
    #[serde(default)]
    pub udp: Option<UdpClusterConfig>,
    /// Request header keying `HRW`/`MAGLEV` selection. See
    /// [`FileClusterConfig::affinity_header`].
    #[serde(default)]
    pub affinity_header: Option<String>,
    /// Request cookie keying `HRW`/`MAGLEV` selection. See
    /// [`FileClusterConfig::affinity_cookie`].
    #[serde(default)]
    pub affinity_cookie: Option<String>,
    /// Shuffle-sharding share of the backends. See
    /// [`FileClusterConfig::shard_percent`].
    #[serde(default)]
    pub shard_percent: Option<u32>,
    /// See [`FileClusterConfig::shard_min_backends`].
    #[serde(default)]
    pub shard_min_backends: Option<u32>,
    /// See [`FileClusterConfig::shard_mode`].
    #[serde(default)]
    pub shard_mode: Option<ShardMode>,
    /// See [`FileClusterConfig::max_connection_attempts`].
    #[serde(default)]
    pub max_connection_attempts: Option<u32>,
    /// See [`FileClusterConfig::fail_open`].
    #[serde(default)]
    pub fail_open: Option<bool>,
    /// See [`FileClusterConfig::max_connections_per_backend`].
    #[serde(default)]
    pub max_connections_per_backend: Option<u32>,
    /// See [`FileClusterConfig::error_limit`].
    #[serde(default)]
    pub error_limit: Option<u32>,
    /// See [`FileClusterConfig::on_error`].
    #[serde(default)]
    pub on_error: Option<OnError>,
    /// See [`FileClusterConfig::observe`].
    #[serde(default)]
    pub observe: Option<ObserveMode>,
}

impl HttpClusterConfig {
    pub fn generate_requests(&self) -> Result<Vec<Request>, ConfigError> {
        // A header name without its value must not reach a worker, and the
        // value-file references do not either: the main process applies them
        // by itself (`SetProtectedHealthCheck`). Refuse before any order is built.
        if !self.health_check_header_files.is_empty() {
            return Err(ConfigError::InvalidHealthCheck {
                cluster_id: self.cluster_id.clone(),
                reason: HEALTH_CHECK_VALUE_FILE_UNSUPPORTED,
            });
        }
        let mut v: Vec<Request> = vec![
            RequestType::add_cluster(Cluster {
                cluster_id: self.cluster_id.clone(),
                sticky_session: self.sticky_session,
                https_redirect: self.https_redirect,
                proxy_protocol: None,
                load_balancing: self.load_balancing as i32,
                answer_503: self.answer_503.clone(),
                load_metric: self.load_metric.map(|s| s as i32),
                http2: self.http2,
                answers: self.answers.clone(),
                https_redirect_port: self.https_redirect_port,
                authorized_hashes: self.authorized_hashes.clone(),
                www_authenticate: self.www_authenticate.clone(),
                max_connections_per_ip: self.max_connections_per_ip,
                max_connections_per_subnet: self.max_connections_per_subnet,
                retry_after: self.retry_after,
                health_check: self.health_check.clone(),
                udp: self.udp.clone(),
                affinity_header: self.affinity_header.clone(),
                affinity_cookie: self.affinity_cookie.clone(),
                shard_percent: self.shard_percent,
                shard_min_backends: self.shard_min_backends,
                shard_mode: self.shard_mode.map(|mode| mode as i32),
                max_connection_attempts: self.max_connection_attempts,
                fail_open: self.fail_open,
                max_connections_per_backend: self.max_connections_per_backend,
                error_limit: self.error_limit,
                on_error: self.on_error.map(|on_error| on_error as i32),
                observe: self.observe.map(|observe| observe as i32),
            })
            .into(),
        ];

        for frontend in &self.frontends {
            let mut orders = frontend.generate_requests(&self.cluster_id);
            v.append(&mut orders);
        }

        for (backend_count, backend) in self.backends.iter().enumerate() {
            let load_balancing_parameters = Some(LoadBalancingParams {
                weight: backend.weight.unwrap_or(DEFAULT_BACKEND_WEIGHT).into(),
            });

            v.push(
                RequestType::add_backend(AddBackend {
                    cluster_id: self.cluster_id.clone(),
                    backend_id: backend.backend_id.clone().unwrap_or_else(|| {
                        format!("{}-{}-{}", self.cluster_id, backend_count, backend.address)
                    }),
                    address: backend.address.into(),
                    load_balancing_parameters,
                    sticky_id: backend.sticky_id.clone(),
                    backup: backend.backup,
                    unix_path: backend.unix_path.clone(),
                    max_connections: backend.max_connections,
                })
                .into(),
            );
        }

        // POST: the order stream begins with exactly one AddCluster and emits
        // exactly one AddBackend per configured backend — a missing AddCluster
        // would orphan every backend, and a miscounted backend set would
        // silently drop or duplicate a backend registration.
        debug_assert!(
            matches!(
                v.first().and_then(|r| r.request_type.as_ref()),
                Some(RequestType::AddCluster(_) | RequestType::AddClusterWithRequestLatency(_))
            ),
            "HTTP cluster orders must lead with an AddCluster"
        );
        debug_assert_eq!(
            v.iter()
                .filter(|r| matches!(
                    r.request_type,
                    Some(RequestType::AddBackend(_)) | Some(RequestType::AddUnixBackend(_))
                ))
                .count(),
            self.backends.len(),
            "one AddBackend order per configured backend"
        );
        Ok(v)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TcpFrontendConfig {
    pub address: SocketAddr,
    pub tags: Option<BTreeMap<String, String>>,
    /// `true` when this frontend's address resolves to a `protocol = "udp"`
    /// listener. Resolved at config-load in `ConfigBuilder::populate_clusters`
    /// from `known_addresses`; selects `AddUdpFrontend` over `AddTcpFrontend`
    /// in [`TcpClusterConfig::generate_requests`]. A UDP cluster is declared as
    /// a `protocol = "tcp"` cluster whose frontends point at UDP listeners and
    /// whose datagram knobs live under `[clusters.<id>.udp]`.
    #[serde(default)]
    pub udp: bool,
    /// SNI hostname this frontend matches, validated and normalized by
    /// [`FileClusterFrontendConfig::to_tcp_front`] (sozu-proxy/sozu#1279).
    /// `None` matches regardless of SNI (a raw-TCP fallback).
    #[serde(default)]
    pub sni: Option<String>,
    /// ALPN protocol names this frontend matches; empty is the catch-all
    /// for its `sni` on this listener.
    #[serde(default)]
    pub alpn: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TcpClusterConfig {
    pub cluster_id: String,
    pub frontends: Vec<TcpFrontendConfig>,
    pub backends: Vec<BackendConfig>,
    #[serde(default)]
    pub proxy_protocol: Option<ProxyProtocolConfig>,
    pub load_balancing: LoadBalancingAlgorithms,
    pub load_metric: Option<LoadMetric>,
    /// Per-status template body map (already loaded from disk). Even
    /// though TCP clusters do not emit HTTP responses, the field is
    /// carried for shape uniformity with [`HttpClusterConfig`].
    #[serde(default)]
    pub answers: BTreeMap<String, String>,
    #[serde(default)]
    pub https_redirect_port: Option<u32>,
    #[serde(default)]
    pub authorized_hashes: Vec<String>,
    #[serde(default)]
    pub www_authenticate: Option<String>,
    /// Per-cluster override of the global `max_connections_per_ip`. See
    /// [`FileClusterConfig::max_connections_per_ip`] for semantics.
    #[serde(default)]
    pub max_connections_per_ip: Option<u64>,
    /// Per-cluster override of the global `max_connections_per_subnet`.
    /// See [`FileClusterConfig::max_connections_per_subnet`] for
    /// semantics: an independent second cap, not a replacement for the
    /// per-IP one.
    #[serde(default)]
    pub max_connections_per_subnet: Option<u64>,
    /// Per-cluster override of the global `retry_after`. TCP listeners
    /// never emit `Retry-After`; the field is carried for shape
    /// uniformity with [`HttpClusterConfig`].
    #[serde(default)]
    pub retry_after: Option<u32>,
    /// Optional active health check, as for [`HttpClusterConfig`]. The `TCP`
    /// mode suits a backend that speaks no HTTP; see
    /// `doc/health_checks.md`.
    #[serde(default)]
    pub health_check: Option<HealthCheckConfig>,
    /// Where each header named by `health_check` reads its value from, in the
    /// same order. References, never values: they are kept for the protected
    /// activation and never copied into an `AddCluster` order.
    #[serde(default)]
    pub health_check_header_files: Vec<FileHealthCheckHeader>,
    /// Optional UDP-specific cluster configuration, parsed from a
    /// `[clusters.<id>.udp]` block on this cluster.
    #[serde(default)]
    pub udp: Option<UdpClusterConfig>,
    /// Shuffle-sharding share of the backends. See
    /// [`FileClusterConfig::shard_percent`].
    #[serde(default)]
    pub shard_percent: Option<u32>,
    /// See [`FileClusterConfig::shard_min_backends`].
    #[serde(default)]
    pub shard_min_backends: Option<u32>,
    /// See [`FileClusterConfig::shard_mode`].
    #[serde(default)]
    pub shard_mode: Option<ShardMode>,
    /// See [`FileClusterConfig::max_connection_attempts`].
    #[serde(default)]
    pub max_connection_attempts: Option<u32>,
    /// See [`FileClusterConfig::fail_open`].
    #[serde(default)]
    pub fail_open: Option<bool>,
    /// See [`FileClusterConfig::max_connections_per_backend`].
    #[serde(default)]
    pub max_connections_per_backend: Option<u32>,
    /// See [`FileClusterConfig::error_limit`].
    #[serde(default)]
    pub error_limit: Option<u32>,
    /// See [`FileClusterConfig::on_error`].
    #[serde(default)]
    pub on_error: Option<OnError>,
    /// See [`FileClusterConfig::observe`].
    #[serde(default)]
    pub observe: Option<ObserveMode>,
}

impl TcpClusterConfig {
    pub fn generate_requests(&self) -> Result<Vec<Request>, ConfigError> {
        // A header name without its value must not reach a worker, and the
        // value-file references do not either: the main process applies them
        // by itself (`SetProtectedHealthCheck`). Refuse before any order is built.
        if !self.health_check_header_files.is_empty() {
            return Err(ConfigError::InvalidHealthCheck {
                cluster_id: self.cluster_id.clone(),
                reason: HEALTH_CHECK_VALUE_FILE_UNSUPPORTED,
            });
        }
        let mut v: Vec<Request> = vec![
            RequestType::add_cluster(Cluster {
                cluster_id: self.cluster_id.clone(),
                sticky_session: false,
                https_redirect: false,
                proxy_protocol: self.proxy_protocol.map(|s| s as i32),
                load_balancing: self.load_balancing as i32,
                load_metric: self.load_metric.map(|s| s as i32),
                answer_503: None,
                http2: None,
                answers: self.answers.clone(),
                https_redirect_port: self.https_redirect_port,
                authorized_hashes: self.authorized_hashes.clone(),
                www_authenticate: self.www_authenticate.clone(),
                max_connections_per_ip: self.max_connections_per_ip,
                max_connections_per_subnet: self.max_connections_per_subnet,
                retry_after: self.retry_after,
                health_check: self.health_check.clone(),
                udp: self.udp.clone(),
                // A TCP cluster always keys on the source IP.
                affinity_header: None,
                affinity_cookie: None,
                shard_percent: self.shard_percent,
                shard_min_backends: self.shard_min_backends,
                shard_mode: self.shard_mode.map(|mode| mode as i32),
                max_connection_attempts: self.max_connection_attempts,
                fail_open: self.fail_open,
                max_connections_per_backend: self.max_connections_per_backend,
                error_limit: self.error_limit,
                on_error: self.on_error.map(|on_error| on_error as i32),
                observe: self.observe.map(|observe| observe as i32),
            })
            .into(),
        ];

        for frontend in &self.frontends {
            // A frontend whose address resolves to a `protocol = "udp"`
            // listener (flagged in `populate_clusters`) is added as a UDP
            // frontend; all others stay TCP. Mixed TCP/UDP frontends on the
            // same cluster are supported.
            if frontend.udp {
                v.push(
                    RequestType::AddUdpFrontend(RequestUdpFrontend {
                        cluster_id: self.cluster_id.clone(),
                        address: frontend.address.into(),
                        tags: frontend.tags.clone().unwrap_or(BTreeMap::new()),
                    })
                    .into(),
                );
            } else {
                v.push(
                    RequestType::AddTcpFrontend(RequestTcpFrontend {
                        cluster_id: self.cluster_id.clone(),
                        address: frontend.address.into(),
                        tags: frontend.tags.clone().unwrap_or(BTreeMap::new()),
                        sni: frontend.sni.clone(),
                        alpn: frontend.alpn.clone(),
                    })
                    .into(),
                );
            }
        }

        for (backend_count, backend) in self.backends.iter().enumerate() {
            let load_balancing_parameters = Some(LoadBalancingParams {
                weight: backend.weight.unwrap_or(DEFAULT_BACKEND_WEIGHT).into(),
            });

            v.push(
                RequestType::add_backend(AddBackend {
                    cluster_id: self.cluster_id.clone(),
                    backend_id: backend.backend_id.clone().unwrap_or_else(|| {
                        format!("{}-{}-{}", self.cluster_id, backend_count, backend.address)
                    }),
                    address: backend.address.into(),
                    load_balancing_parameters,
                    sticky_id: backend.sticky_id.clone(),
                    backup: backend.backup,
                    unix_path: backend.unix_path.clone(),
                    max_connections: backend.max_connections,
                })
                .into(),
            );
        }

        // POST: the order stream leads with one AddCluster and emits exactly
        // one AddTcpFrontend per frontend and one AddBackend per backend — the
        // worker reconstructs the cluster topology solely from these counts.
        debug_assert!(
            matches!(
                v.first().and_then(|r| r.request_type.as_ref()),
                Some(RequestType::AddCluster(_) | RequestType::AddClusterWithRequestLatency(_))
            ),
            "TCP cluster orders must lead with an AddCluster"
        );
        debug_assert_eq!(
            v.iter()
                .filter(|r| matches!(
                    r.request_type,
                    Some(RequestType::AddTcpFrontend(_)) | Some(RequestType::AddUdpFrontend(_))
                ))
                .count(),
            self.frontends.len(),
            "one AddTcpFrontend or AddUdpFrontend order per configured frontend"
        );
        debug_assert_eq!(
            v.iter()
                .filter(|r| matches!(
                    r.request_type,
                    Some(RequestType::AddBackend(_)) | Some(RequestType::AddUnixBackend(_))
                ))
                .count(),
            self.backends.len(),
            "one AddBackend order per configured backend"
        );
        Ok(v)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClusterConfig {
    Http(HttpClusterConfig),
    Tcp(TcpClusterConfig),
}

impl ClusterConfig {
    pub fn generate_requests(&self) -> Result<Vec<Request>, ConfigError> {
        match *self {
            ClusterConfig::Http(ref http) => http.generate_requests(),
            ClusterConfig::Tcp(ref tcp) => tcp.generate_requests(),
        }
    }
}

/// Parsed from the TOML config provided by the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default, Deserialize)]
pub struct FileConfig {
    pub command_socket: Option<String>,
    /// Permission bits of the unix command socket, as an octal string such
    /// as `"0660"` or `"660"`. `None` keeps [`DEFAULT_COMMAND_SOCKET_MODE`].
    /// Parsed by [`parse_command_socket_mode`] when the config is built.
    #[serde(default)]
    pub command_socket_mode: Option<String>,
    /// Path of a dedicated, read-only socket publishing backend state
    /// changes. Absent disables the feature entirely; every other
    /// `events_socket_*` key is refused while this one is absent.
    #[serde(default)]
    pub events_socket: Option<String>,
    /// Permission bits of the events socket, as an octal string. `None` keeps
    /// [`DEFAULT_EVENTS_SOCKET_MODE`]. Parsed by [`parse_events_socket_mode`],
    /// which refuses "other" bits because this socket carries cluster tags.
    #[serde(default)]
    pub events_socket_mode: Option<String>,
    /// Events held for one reader that has stopped draining, before the
    /// publisher starts dropping. See
    /// [`DEFAULT_EVENTS_SOCKET_QUEUE_SIZE`] for how to size it.
    #[serde(default)]
    pub events_socket_queue_size: Option<usize>,
    /// Readers admitted on the events socket at once.
    #[serde(default)]
    pub events_socket_max_readers: Option<usize>,
    /// If set, only these uids may connect. Absent admits whatever the socket
    /// mode admits; an empty list is refused, since it means nobody.
    #[serde(default)]
    pub events_socket_allowed_uids: Option<Vec<u32>>,
    /// If set, only these gids may connect. Same rules as
    /// `events_socket_allowed_uids`.
    #[serde(default)]
    pub events_socket_allowed_gids: Option<Vec<u32>>,
    pub command_buffer_size: Option<u64>,
    pub max_command_buffer_size: Option<u64>,
    pub max_connections: Option<usize>,
    pub min_buffers: Option<u64>,
    pub max_buffers: Option<u64>,
    pub buffer_size: Option<u64>,
    /// Slab-entries-per-connection multiplier. `None` keeps the compile-time
    /// default of 4. Operator-visible escape hatch for fan-out topologies
    /// that exceed 4 backends per session — clamped to [2, 32] at load.
    #[serde(default)]
    pub slab_entries_per_connection: Option<u64>,
    /// Maximum length, in bytes, of a base64-decoded `Authorization: Basic`
    /// payload accepted by the worker's `mux::auth` module. Caps the
    /// per-failed-auth allocation so a hostile peer cannot force the worker
    /// to decode arbitrarily large tokens. RFC 7617 imposes no upper bound
    /// — defaults to 4096, which is well above the realistic
    /// `username:password` shape. Operators running hardened tenants can
    /// lower this to e.g. 256 or 512 to bound the allocation tighter.
    /// Values >= `buffer_size / 3` emit a warning at config-load time
    /// (the credential cap shouldn't dominate the per-frontend buffer).
    #[serde(default)]
    pub basic_auth_max_credential_bytes: Option<u64>,
    /// Default per-(cluster, source-IP) connection limit. `None` keeps
    /// `0` (unlimited). Each cluster may override via its own
    /// `max_connections_per_ip`. The source IP is taken from the parsed
    /// proxy-protocol header when present, else `peer_addr`. When the
    /// limit is reached, HTTP requests are answered with `429 Too Many
    /// Requests` (with optional `Retry-After`) and TCP sessions are
    /// closed gracefully without dialing the backend.
    #[serde(default)]
    pub max_connections_per_ip: Option<u64>,
    /// Default per-(cluster, source-SUBNET) connection limit. `None`
    /// keeps `0` (unlimited), which leaves this limiter inert and the
    /// per-IP behaviour strictly unchanged. It is a SECOND, independent
    /// counter beside `max_connections_per_ip`: the per-IP cap serves
    /// the API-gateway case, the per-subnet cap the denial-of-service
    /// case where an attacker holding a routed prefix takes a fresh
    /// address per connection (sozu-proxy/sozu#1270). Both gates are
    /// consulted and both must admit, so "10 per IP AND 100 per /64" is
    /// expressible. Each cluster may override via its own
    /// `max_connections_per_subnet`.
    #[serde(default)]
    pub max_connections_per_subnet: Option<u64>,
    /// IPv4 prefix length (bits, 0-32) used to derive the subnet key.
    /// `None` keeps 32, which masks nothing. `/24` is the recommended
    /// starting point. Out-of-range values are rejected at config-load
    /// time rather than clamped.
    #[serde(default)]
    pub subnet_ipv4_prefix: Option<u32>,
    /// IPv6 prefix length (bits, 0-128) used to derive the subnet key.
    /// `None` keeps 128, which masks nothing. `/56` is the recommended
    /// starting point. An IPv4-mapped IPv6 source is canonicalised to
    /// IPv4 first and masked with `subnet_ipv4_prefix` instead.
    #[serde(default)]
    pub subnet_ipv6_prefix: Option<u32>,
    /// Default `Retry-After` header value (seconds) sent on HTTP 429
    /// responses. `Some(0)` or `None` keeping the default `0` omits the
    /// header (rendering `Retry-After: 0` invites an immediate retry that
    /// defeats the limit). Per-cluster overrides apply for HTTP listeners
    /// only. TCP listeners ignore this value (no HTTP envelope).
    #[serde(default)]
    pub retry_after: Option<u32>,
    /// Backend connection attempt budget of every request: how many backend
    /// connections a request may try, the first included, before it is
    /// answered `503` (HTTP) or closed (TCP). `None` keeps
    /// [`DEFAULT_MAX_CONNECTION_ATTEMPTS`]. Each cluster may override it with
    /// its own `max_connection_attempts`. Out-of-range values (see
    /// [`validate_max_connection_attempts`]) are rejected at config load.
    #[serde(default)]
    pub max_connection_attempts: Option<u32>,
    /// Requested kernel-pipe capacity, in bytes, for each `splice(2)`
    /// zero-copy direction (Linux only, `splice` feature). `None` keeps
    /// the kernel default (64 KiB). Applied via `fcntl(F_SETPIPE_SZ)`;
    /// the kernel rounds up to a page boundary and clamps at
    /// `/proc/sys/fs/pipe-max-size` (default 1 MiB unprivileged). The
    /// realised capacity is read back via `fcntl(F_GETPIPE_SZ)` and
    /// drives the per-call `len` for `splice_in`. Ignored on non-Linux
    /// targets and on builds without the `splice` feature.
    #[serde(default)]
    pub splice_pipe_capacity_bytes: Option<u64>,
    /// Optional UID allowlist for command-socket requests. `None` (default)
    /// preserves historical behaviour: any same-UID local process can
    /// invoke any verb. When set, requests whose `SO_PEERCRED` UID is not
    /// in the list are rejected. Use to restrict mutating verbs to a
    /// specific operator UID even when other same-UID daemons coexist
    /// (CI runners, monitoring).
    #[serde(default)]
    pub command_allowed_uids: Option<Vec<u32>>,
    pub saved_state: Option<String>,
    #[serde(default)]
    pub automatic_state_save: Option<bool>,
    pub log_level: Option<String>,
    pub log_target: Option<String>,
    #[serde(default)]
    pub log_colored: bool,
    /// Dedicated file path for the control-plane audit log. When set, every
    /// emitted `[AUDIT]` / `Command(...)` line is also appended to this file
    /// opened `O_APPEND | O_CREAT` with mode `0o640` (owner read+write,
    /// group read, world nothing) so operators can separate the audit trail
    /// from the main log stream and protect it with group-scoped ACLs /
    /// logrotate. Independent of the standard `log_target`. `None` keeps
    /// audit lines routed only through the standard logger.
    #[serde(default)]
    pub audit_logs_target: Option<String>,
    /// Dedicated file path for a JSON-encoded mirror of the audit log.
    /// One JSON object per line so SIEM pipelines (Wazuh, Elastic, Loki)
    /// ingest without bespoke parsers. Same `O_APPEND | O_CREAT | 0o640`
    /// as `audit_logs_target`. `None` disables the JSON mirror.
    #[serde(default)]
    pub audit_logs_json_target: Option<String>,
    #[serde(default)]
    pub access_logs_target: Option<String>,
    #[serde(default)]
    pub access_logs_format: Option<AccessLogFormat>,
    #[serde(default)]
    pub access_logs_colored: Option<bool>,
    pub worker_count: Option<u16>,
    pub worker_automatic_restart: Option<bool>,
    pub metrics: Option<MetricsConfig>,
    pub disable_cluster_metrics: Option<bool>,
    pub listeners: Option<Vec<ListenerBuilder>>,
    /// A root-level `hsts` key, never a value of it. HSTS is not a root
    /// setting; a bare `[hsts]` header under a `[[listeners]]` entry is what
    /// produces one, along with every listener key written after it. Read
    /// only so that [`ConfigBuilder::into_config`] refuses the file with
    /// [`ConfigError::RootHstsTable`] rather than build a listener without
    /// those keys.
    #[serde(
        default,
        rename = "hsts",
        skip_serializing,
        deserialize_with = "deserialize_root_hsts"
    )]
    pub root_hsts: Option<RootHsts>,
    pub clusters: Option<HashMap<String, FileClusterConfig>>,
    /// The HTTP and HTTPS frontends whose requests several clusters share, each
    /// with its `weighted_clusters` (sozu-proxy/sozu#2009). They belong to no
    /// cluster more than to another. The others are in the `frontends` of their
    /// cluster.
    pub frontends: Option<Vec<FileClusterFrontendConfig>>,
    pub handle_process_affinity: Option<bool>,
    pub ctl_command_timeout: Option<u64>,
    pub pid_file_path: Option<String>,
    pub activate_listeners: Option<bool>,
    #[serde(default)]
    pub front_timeout: Option<u32>,
    #[serde(default)]
    pub back_timeout: Option<u32>,
    #[serde(default)]
    pub connect_timeout: Option<u32>,
    #[serde(default)]
    pub zombie_check_interval: Option<u32>,
    #[serde(default)]
    pub accept_queue_timeout: Option<u32>,
    #[serde(default)]
    pub evict_on_queue_full: Option<bool>,
    #[serde(default)]
    pub request_timeout: Option<u32>,
    #[serde(default)]
    pub worker_timeout: Option<u32>,
}

impl FileConfig {
    /// Reads and parses the TOML file at `path`. A root-level `hsts` key does
    /// not fail this call: it returns `Ok` with [`FileConfig::root_hsts`] set,
    /// and [`RootHsts::opened_by_header`] filled from the file's text. The
    /// refusal, [`ConfigError::RootHstsTable`], comes from
    /// [`ConfigBuilder::into_config`], which [`Config::load_from_path`] and
    /// [`Config::load_from_path_for_control`] call; a caller that uses this
    /// function alone must call it too, or check `root_hsts` itself.
    pub fn load_from_path(path: &str) -> Result<FileConfig, ConfigError> {
        let data = Config::load_file(path)?;

        let mut config: FileConfig = match toml::from_str(&data) {
            Ok(config) => config,
            Err(e) => {
                return Err(ConfigError::DeserializeToml(toml_error_diagnostic(
                    path, &e,
                )));
            }
        };
        // Every table of the file refuses a key that it does not know. The top
        // level ignores it, so that a file written for another version loads.
        for key in unknown_top_level_keys(&data) {
            let elsewhere = if keys_of::<ListenerBuilder>().contains(&key.as_str()) {
                ". A listener has a key of that name: write it in its [[listeners]] entry"
            } else {
                ""
            };
            warn_before_refusal(format_args!(
                "{}: the top-level key {:?} is unknown, it has no effect and neither has what is \
                 written under it{}",
                path, key, elsewhere
            ));
        }
        // Only the text tells a root `hsts` opened by a table header, the
        // one that takes the listener keys written after it, from one
        // written in place.
        if let Some(found) = config.root_hsts.as_mut() {
            found.opened_by_header = root_hsts_opened_by_header(&data);
        }

        let mut reserved_address: HashSet<ListenerKey> = HashSet::new();

        if let Some(listeners) = config.listeners.as_ref() {
            for listener in listeners.iter() {
                let key = ListenerKey::new(listener.address, listener.interface.as_deref());
                if reserved_address.contains(&key) {
                    return Err(ConfigError::ListenerAlreadyDeclared(key));
                }
                reserved_address.insert(key);
            }
        }

        //FIXME: verify how clusters and listeners share addresses
        /*
        if let Some(ref clusters) = config.clusters {
          for (key, cluster) in clusters.iter() {
            if let (Some(address), Some(port)) = (cluster.ip_address.clone(), cluster.port) {
              let addr = (address, port);
              if reserved_address.contains(&addr) {
                println!("TCP cluster '{}' listening address ( {}:{} ) is already used in the configuration",
                  key, addr.0, addr.1);
                return Err(Error::new(
                  ErrorKind::InvalidData,
                  format!("TCP cluster '{}' listening address ( {}:{} ) is already used in the configuration",
                    key, addr.0, addr.1)));
              } else {
                reserved_address.insert(addr.clone());
              }
            }
          }
        }
        */

        Ok(config)
    }
}

/// A builder that converts [FileConfig] to [Config]
pub struct ConfigBuilder {
    file: FileConfig,
    known_addresses: HashMap<SocketAddr, ListenerProtocol>,
    expect_proxy_addresses: HashSet<SocketAddr>,
    /// `false` skips the resolution of `host:port` backends, see
    /// [`ConfigBuilder::without_backend_resolution`]
    resolve_backends: bool,
    built: Config,
}

impl ConfigBuilder {
    /// starts building a [Config] with values from a [FileConfig], or defaults.
    ///
    /// please provide a config path, usefull for rebuilding the config later.
    pub fn new<S>(file_config: FileConfig, config_path: S) -> Self
    where
        S: ToString,
    {
        let built = Config {
            accept_queue_timeout: file_config
                .accept_queue_timeout
                .unwrap_or(DEFAULT_ACCEPT_QUEUE_TIMEOUT),
            evict_on_queue_full: file_config
                .evict_on_queue_full
                .unwrap_or(DEFAULT_EVICT_ON_QUEUE_FULL),
            activate_listeners: file_config.activate_listeners.unwrap_or(true),
            automatic_state_save: file_config
                .automatic_state_save
                .unwrap_or(DEFAULT_AUTOMATIC_STATE_SAVE),
            back_timeout: file_config.back_timeout.unwrap_or(DEFAULT_BACK_TIMEOUT),
            buffer_size: file_config.buffer_size.unwrap_or(DEFAULT_BUFFER_SIZE),
            command_buffer_size: file_config
                .command_buffer_size
                .unwrap_or(DEFAULT_COMMAND_BUFFER_SIZE),
            config_path: config_path.to_string(),
            connect_timeout: file_config
                .connect_timeout
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT),
            ctl_command_timeout: file_config
                .ctl_command_timeout
                .unwrap_or(DEFAULT_CTL_COMMAND_TIMEOUT),
            front_timeout: file_config.front_timeout.unwrap_or(DEFAULT_FRONT_TIMEOUT),
            handle_process_affinity: file_config.handle_process_affinity.unwrap_or(false),
            access_logs_target: file_config.access_logs_target.clone(),
            audit_logs_target: file_config.audit_logs_target.clone(),
            audit_logs_json_target: file_config.audit_logs_json_target.clone(),
            access_logs_format: file_config.access_logs_format.clone(),
            access_logs_colored: file_config.access_logs_colored,
            log_level: file_config
                .log_level
                .clone()
                .unwrap_or_else(|| String::from("info")),
            log_target: file_config
                .log_target
                .clone()
                .unwrap_or_else(|| String::from("stdout")),
            log_colored: file_config.log_colored,
            max_buffers: file_config.max_buffers.unwrap_or(DEFAULT_MAX_BUFFERS),
            max_command_buffer_size: file_config
                .max_command_buffer_size
                .unwrap_or(DEFAULT_MAX_COMMAND_BUFFER_SIZE),
            max_connections: file_config
                .max_connections
                .unwrap_or(DEFAULT_MAX_CONNECTIONS),
            metrics: file_config.metrics.clone(),
            disable_cluster_metrics: file_config
                .disable_cluster_metrics
                .unwrap_or(DEFAULT_DISABLE_CLUSTER_METRICS),
            min_buffers: std::cmp::min(
                file_config.min_buffers.unwrap_or(DEFAULT_MIN_BUFFERS),
                file_config.max_buffers.unwrap_or(DEFAULT_MAX_BUFFERS),
            ),
            pid_file_path: file_config.pid_file_path.clone(),
            request_timeout: file_config
                .request_timeout
                .unwrap_or(DEFAULT_REQUEST_TIMEOUT),
            saved_state: file_config.saved_state.clone(),
            worker_automatic_restart: file_config
                .worker_automatic_restart
                .unwrap_or(DEFAULT_WORKER_AUTOMATIC_RESTART),
            worker_count: file_config.worker_count.unwrap_or(DEFAULT_WORKER_COUNT),
            zombie_check_interval: file_config
                .zombie_check_interval
                .unwrap_or(DEFAULT_ZOMBIE_CHECK_INTERVAL),
            worker_timeout: file_config.worker_timeout.unwrap_or(DEFAULT_WORKER_TIMEOUT),
            slab_entries_per_connection: file_config.slab_entries_per_connection.map(|n| {
                n.clamp(
                    ServerConfig::MIN_SLAB_ENTRIES_PER_CONNECTION,
                    ServerConfig::MAX_SLAB_ENTRIES_PER_CONNECTION,
                )
            }),
            command_allowed_uids: file_config.command_allowed_uids.clone(),
            basic_auth_max_credential_bytes: file_config.basic_auth_max_credential_bytes,
            max_connections_per_ip: file_config
                .max_connections_per_ip
                .unwrap_or(DEFAULT_MAX_CONNECTIONS_PER_IP),
            max_connections_per_subnet: file_config
                .max_connections_per_subnet
                .unwrap_or(DEFAULT_MAX_CONNECTIONS_PER_SUBNET),
            subnet_ipv4_prefix: file_config
                .subnet_ipv4_prefix
                .unwrap_or(DEFAULT_SUBNET_IPV4_PREFIX),
            subnet_ipv6_prefix: file_config
                .subnet_ipv6_prefix
                .unwrap_or(DEFAULT_SUBNET_IPV6_PREFIX),
            retry_after: file_config.retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
            max_connection_attempts: file_config
                .max_connection_attempts
                .unwrap_or(DEFAULT_MAX_CONNECTION_ATTEMPTS),
            splice_pipe_capacity_bytes: file_config.splice_pipe_capacity_bytes,
            ..Default::default()
        };

        // POST: the buffer free-list floor is clamped to never exceed the
        // ceiling — the `std::cmp::min(min_buffers, max_buffers)` above is the
        // sole guarantor of this, so assert it held.
        debug_assert!(
            built.min_buffers <= built.max_buffers,
            "min_buffers must be clamped to <= max_buffers in the builder"
        );
        // POST: an explicit slab override, if present, was clamped into the
        // documented [MIN, MAX] window; an absent override stays None.
        debug_assert!(
            built.slab_entries_per_connection.is_none_or(|n| {
                (ServerConfig::MIN_SLAB_ENTRIES_PER_CONNECTION
                    ..=ServerConfig::MAX_SLAB_ENTRIES_PER_CONNECTION)
                    .contains(&n)
            }),
            "a set slab_entries_per_connection must be clamped into [MIN, MAX]"
        );

        Self {
            file: file_config,
            known_addresses: HashMap::new(),
            expect_proxy_addresses: HashSet::new(),
            resolve_backends: true,
            built,
        }
    }

    fn push_tls_listener(&mut self, mut listener: ListenerBuilder) -> Result<(), ConfigError> {
        let listener = listener.to_tls(Some(&self.built))?;
        self.built.https_listeners.push(listener);
        Ok(())
    }

    fn push_http_listener(&mut self, mut listener: ListenerBuilder) -> Result<(), ConfigError> {
        let listener = listener.to_http(Some(&self.built))?;
        self.built.http_listeners.push(listener);
        Ok(())
    }

    fn push_tcp_listener(&mut self, mut listener: ListenerBuilder) -> Result<(), ConfigError> {
        let listener = listener.to_tcp(Some(&self.built))?;
        self.built.tcp_listeners.push(listener);
        Ok(())
    }

    fn push_udp_listener(&mut self, mut listener: ListenerBuilder) -> Result<(), ConfigError> {
        let listener = listener.to_udp(Some(&self.built))?;
        self.built.udp_listeners.push(listener);
        Ok(())
    }

    fn populate_listeners(&mut self, listeners: Vec<ListenerBuilder>) -> Result<(), ConfigError> {
        let mut declared: HashSet<ListenerKey> = HashSet::new();
        for listener in listeners.iter() {
            // A listener is identified by (address, interface): two listeners
            // may share an address on different interfaces, never both.
            let key = ListenerKey::new(listener.address, listener.interface.as_deref());
            if !declared.insert(key.clone()) {
                if key.interface.is_none() {
                    return Err(ConfigError::ListenerAddressAlreadyInUse(listener.address));
                }
                return Err(ConfigError::ListenerAlreadyDeclared(key));
            }

            let protocol = listener
                .protocol
                .ok_or(ConfigError::Missing(MissingKind::Protocol))?;

            // Frontends name their listener by address alone, and resolve its
            // protocol from `known_addresses`: listeners sharing an address on
            // different interfaces must agree on it.
            if let Some(known) = self.known_addresses.get(&listener.address)
                && *known != protocol
            {
                return Err(ConfigError::ListenerProtocolMismatchOnAddress(
                    listener.address,
                ));
            }

            self.known_addresses.insert(listener.address, protocol);
            if listener.expect_proxy == Some(true) {
                self.expect_proxy_addresses.insert(listener.address);
            }

            if listener.public_address.is_some() && listener.expect_proxy == Some(true) {
                return Err(ConfigError::Incompatible {
                    object: ObjectKind::Listener,
                    id: listener.address.to_string(),
                    kind: IncompatibilityKind::PublicAddress,
                });
            }

            match protocol {
                ListenerProtocol::Https => self.push_tls_listener(listener.clone())?,
                ListenerProtocol::Http => self.push_http_listener(listener.clone())?,
                ListenerProtocol::Tcp => self.push_tcp_listener(listener.clone())?,
                ListenerProtocol::Udp => self.push_udp_listener(listener.clone())?,
            }
        }
        Ok(())
    }

    fn populate_clusters(
        &mut self,
        mut file_cluster_configs: HashMap<String, FileClusterConfig>,
    ) -> Result<(), ConfigError> {
        for (id, file_cluster_config) in file_cluster_configs.drain() {
            let resolver: Option<&BackendResolver<'_>> =
                self.resolve_backends.then_some(&system_resolver);
            let mut cluster_config = file_cluster_config.to_cluster_config_with(
                id.as_str(),
                &self.expect_proxy_addresses,
                resolver,
            )?;

            match cluster_config {
                ClusterConfig::Http(ref mut http) => {
                    for frontend in http.frontends.iter_mut() {
                        self.bind_http_frontend(&id, frontend)?;
                    }
                }
                ClusterConfig::Tcp(ref mut tcp) => {
                    // Two clusters may ask for one address. The file loads: the
                    // state keeps the first one (`ConfigState::add_tcp_frontend`),
                    // and `sozu config check` names the other.
                    for frontend in tcp.frontends.iter_mut() {
                        match self.known_addresses.get(&frontend.address) {
                            Some(protocol @ (ListenerProtocol::Http | ListenerProtocol::Https)) => {
                                return Err(ConfigError::WrongFrontendProtocol(*protocol));
                            }
                            Some(ListenerProtocol::Udp) => {
                                // A `protocol = "tcp"` cluster whose frontend
                                // points at a `protocol = "udp"` listener is a
                                // UDP cluster (datagram knobs under
                                // `[clusters.<id>.udp]`). Mark the frontend so
                                // `generate_requests` emits `AddUdpFrontend`.
                                frontend.udp = true;
                                warn_of_idle_keys(
                                    format_args!("UDP frontend {}", frontend.address),
                                    &[
                                        ("hostname", frontend.sni.is_some()),
                                        ("alpn", !frontend.alpn.is_empty()),
                                    ],
                                    "a datagram names no host: its cluster gets all those of \
                                     the listener",
                                );
                                // Datagrams are relayed over UDP sockets: a
                                // UNIX stream backend cannot carry them.
                                if let Some(backend) =
                                    tcp.backends.iter().find(|b| b.unix_path.is_some())
                                {
                                    return Err(ConfigError::InvalidBackendUnixPath {
                                        cluster_id: tcp.cluster_id.to_owned(),
                                        address: backend.address,
                                        reason: "a UDP cluster cannot use unix_path backends",
                                    });
                                }
                            }
                            Some(ListenerProtocol::Tcp) => {}
                            None => {
                                // create a default listener for that front
                                self.push_tcp_listener(ListenerBuilder::new(
                                    frontend.address.into(),
                                    ListenerProtocol::Tcp,
                                ))?;
                                self.known_addresses
                                    .insert(frontend.address, ListenerProtocol::Tcp);
                            }
                        }
                    }

                    // A cluster without a frontend in the file may get some of
                    // either kind later.
                    let any_front = !tcp.frontends.is_empty();
                    let all_tcp = any_front && tcp.frontends.iter().all(|front| !front.udp);
                    let all_udp = any_front && tcp.frontends.iter().all(|front| front.udp);
                    let sends_proxy = matches!(
                        tcp.proxy_protocol,
                        Some(ProxyProtocolConfig::SendHeader | ProxyProtocolConfig::RelayHeader)
                    );
                    warn_of_idle_keys(
                        format_args!("cluster {id}"),
                        &[("udp", all_tcp && tcp.udp.is_some())],
                        "none of its frontends is on a UDP listener",
                    );
                    warn_of_idle_keys(
                        format_args!("cluster {id}"),
                        &[("send_proxy", all_udp && sends_proxy)],
                        "its frontends are on UDP listeners: set send_proxy_protocol in its udp \
                         table",
                    );
                }
            }

            self.built.clusters.insert(id, cluster_config);
        }
        Ok(())
    }

    /// Give `frontend` its listener, a default one if the file declares none at its
    /// address, and the certificate of that listener if it has none. `clusters` is what
    /// the logs call it by, before its hostname.
    fn bind_http_frontend(
        &mut self,
        clusters: &str,
        frontend: &mut HttpFrontendConfig,
    ) -> Result<(), ConfigError> {
        let has_certificate = frontend.certificate.is_some();
        let without_certificate = [
            ("key", !has_certificate && frontend.key.is_some()),
            (
                "certificate_chain",
                !has_certificate && frontend.certificate_chain.is_some(),
            ),
        ];
        match self.known_addresses.get(&frontend.address) {
            Some(ListenerProtocol::Tcp) => {
                return Err(ConfigError::WrongFrontendProtocol(ListenerProtocol::Tcp));
            }
            Some(ListenerProtocol::Udp) => {
                return Err(ConfigError::WrongFrontendProtocol(ListenerProtocol::Udp));
            }
            Some(ListenerProtocol::Http) => {
                if frontend.certificate.is_some() {
                    return Err(ConfigError::WrongFrontendProtocol(ListenerProtocol::Http));
                }
            }
            Some(ListenerProtocol::Https) => {
                if frontend.certificate.is_none() {
                    if let Some(https_listener) =
                        self.built.https_listeners.iter().find(|listener| {
                            listener.address == frontend.address.into()
                                && listener.certificate.is_some()
                        })
                    {
                        //println!("using listener certificate for {:}", frontend.address);
                        frontend.certificate.clone_from(&https_listener.certificate);
                        frontend.certificate_chain = Some(https_listener.certificate_chain.clone());
                        frontend.key.clone_from(&https_listener.key);
                    }
                    if frontend.certificate.is_none() {
                        debug!("known addresses: {:?}", self.known_addresses);
                        debug!("frontend: {:?}", frontend);
                        return Err(ConfigError::MissingCertificate {
                            address: frontend.address,
                            hostname: frontend.hostname.to_owned(),
                        });
                    }
                }
            }
            None => {
                // create a default listener for that front
                let file_listener_protocol = if frontend.certificate.is_some() {
                    self.push_tls_listener(ListenerBuilder::new(
                        frontend.address.into(),
                        ListenerProtocol::Https,
                    ))?;

                    ListenerProtocol::Https
                } else {
                    self.push_http_listener(ListenerBuilder::new(
                        frontend.address.into(),
                        ListenerProtocol::Http,
                    ))?;

                    ListenerProtocol::Http
                };
                self.known_addresses
                    .insert(frontend.address, file_listener_protocol);
            }
        }

        // From here on, a certificate means an HTTPS listener.
        let place = format!(
            "frontend {clusters}/{} on {}",
            frontend.hostname, frontend.address
        );
        warn_of_idle_keys(
            format_args!("{place}"),
            &without_certificate,
            if frontend.certificate.is_some() {
                "it takes the certificate and the key of its listener, as it \
                 has no certificate of its own"
            } else {
                "it is served over plain HTTP, as it has no certificate"
            },
        );
        // `HttpFrontendConfig::generate_requests` then asks for
        // an HTTP frontend, which no HTTPS listener takes.
        if frontend.certificate.is_some() && frontend.key.is_none() {
            warn_before_refusal(format_args!(
                "{}: its certificate has no key, so no worker serves it: set \
                 key beside certificate, on the frontend or on its listener, to \
                 a file that can be read",
                place
            ));
        }
        Ok(())
    }

    /// The frontends whose requests several clusters share (sozu-proxy/sozu#2009), once
    /// the clusters are there: each one that they name is an HTTP cluster of the file.
    /// The state and the workers take a frontend that names a cluster they do not hold, as
    /// orders come one by one. In a file, it is a misspelled name, and its share of the
    /// requests would answer 503.
    fn populate_shared_frontends(
        &mut self,
        file_frontends: &[FileClusterFrontendConfig],
    ) -> Result<(), ConfigError> {
        for file_frontend in file_frontends {
            let mut frontend = file_frontend.to_shared_http_front()?;
            let names = names_of(&frontend.weighted_clusters);
            let mut named = frontend.weighted_clusters.iter().map(|c| &c.cluster_id);
            let is_http = |cluster_id: &&String| {
                let cluster = self.built.clusters.get(*cluster_id);
                matches!(cluster, Some(ClusterConfig::Http(_)))
            };
            if let Some(unknown) = named.find(|cluster_id| !is_http(cluster_id)) {
                return Err(ConfigError::UnknownWeightedCluster {
                    frontend: format!("frontend {names}/{}", frontend.hostname),
                    cluster_id: unknown.to_owned(),
                });
            }
            self.bind_http_frontend(&names, &mut frontend)?;
            self.built.frontends.push(frontend);
        }
        debug_assert_eq!(self.built.frontends.len(), file_frontends.len());
        Ok(())
    }

    /// Builds the [`Config`] without resolving `host:port` backends, for a
    /// caller that only reads its scalar settings (the control commands).
    /// Everything else is validated as usual.
    pub fn without_backend_resolution(mut self) -> Self {
        self.resolve_backends = false;
        self
    }

    /// Builds a [`Config`], populated with listeners and clusters
    pub fn into_config(&mut self) -> Result<Config, ConfigError> {
        // A root `hsts` table is read by nothing, and it holds every listener
        // key written after a bare `[hsts]` header (`client_auth` among
        // them): refuse it before building a listener that lost them.
        if let Some(found) = &self.file.root_hsts {
            return Err(ConfigError::RootHstsTable {
                path: self.built.config_path.to_owned(),
                found: found.to_owned(),
            });
        }

        // Subnet prefix lengths must fit their address family. Checked
        // here rather than clamped in `ConfigBuilder::new` (which cannot
        // fail) so a typo such as `subnet_ipv4_prefix = 64` stops the
        // load instead of quietly enforcing /32.
        if self.built.subnet_ipv4_prefix > MAX_SUBNET_IPV4_PREFIX {
            return Err(ConfigError::InvalidSubnetPrefix {
                key: "subnet_ipv4_prefix",
                family: "IPv4",
                value: self.built.subnet_ipv4_prefix,
                maximum: MAX_SUBNET_IPV4_PREFIX,
            });
        }
        if self.built.subnet_ipv6_prefix > MAX_SUBNET_IPV6_PREFIX {
            return Err(ConfigError::InvalidSubnetPrefix {
                key: "subnet_ipv6_prefix",
                family: "IPv6",
                value: self.built.subnet_ipv6_prefix,
                maximum: MAX_SUBNET_IPV6_PREFIX,
            });
        }
        validate_max_connection_attempts(self.built.max_connection_attempts).map_err(|reason| {
            ConfigError::InvalidMaxConnectionAttempts {
                cluster_id: None,
                value: self.built.max_connection_attempts,
                reason,
            }
        })?;

        if let Some(listeners) = &self.file.listeners {
            self.populate_listeners(listeners.clone())?;
        }

        if let Some(file_cluster_configs) = &self.file.clusters {
            self.populate_clusters(file_cluster_configs.clone())?;
        }

        if let Some(file_frontends) = self.file.frontends.to_owned() {
            self.populate_shared_frontends(&file_frontends)?;
        }

        // TCP SNI/ALPN routing invariants (sozu-proxy/sozu#1279). Collect
        // every TCP frontend's (address, sni, alpn) across all clusters,
        // then validate:
        //   (c) a listener must not mix a no-SNI frontend with any
        //       SNI-scoped frontend — an SNI-enabled listener prereads the
        //       ClientHello, so a raw-TCP fallback on the same address is
        //       unreachable for clients that don't send SNI and ambiguous
        //       for those that do;
        //   (b) two frontends on the same (address, sni) must not share an
        //       ALPN protocol, and at most one may leave alpn empty (the
        //       catch-all) — otherwise routing on that listener would
        //       depend on iteration order rather than configuration;
        //   (d)/(e) sni_preread_timeout must not exceed front_timeout, and
        //       sni_preread_max_bytes must not exceed buffer_size, on any
        //       listener an SNI frontend targets. Both are gated on
        //       SNI-presence (not just any TCP listener) so a legacy
        //       TCP-only config with a low front_timeout or small
        //       buffer_size — set long before this feature existed and
        //       never opting into SNI — keeps loading byte-identically.
        type SniAlpnByAddress = HashMap<SocketAddr, Vec<(Option<String>, Vec<String>)>>;
        let mut frontends_by_address: SniAlpnByAddress = HashMap::new();
        let mut addresses_with_no_sni_frontend: HashSet<SocketAddr> = HashSet::new();
        for cluster in self.built.clusters.values() {
            if let ClusterConfig::Tcp(tcp) = cluster {
                for frontend in &tcp.frontends {
                    // A `protocol = "tcp"` cluster frontend resolved against a
                    // `protocol = "udp"` listener (`frontend.udp`, set in
                    // `populate_clusters`) emits `AddUdpFrontend`, which
                    // carries no `sni`/`alpn` on the wire — it is not a real
                    // SNI-preread TCP frontend and must not participate in
                    // these TCP-only invariants.
                    if frontend.udp {
                        continue;
                    }
                    if frontend.sni.is_none() {
                        addresses_with_no_sni_frontend.insert(frontend.address);
                    }
                    frontends_by_address
                        .entry(frontend.address)
                        .or_default()
                        .push((frontend.sni.clone(), frontend.alpn.clone()));
                }
            }
        }

        let mut addresses_with_sni_frontend: HashSet<SocketAddr> = HashSet::new();
        for (address, frontends) in &frontends_by_address {
            if !frontends.iter().any(|(sni, _)| sni.is_some()) {
                continue;
            }
            addresses_with_sni_frontend.insert(*address);

            if addresses_with_no_sni_frontend.contains(address) {
                return Err(ConfigError::TcpListenerMixesSniAndNoSni { address: *address });
            }

            let mut alpn_lists_by_sni: HashMap<Option<String>, Vec<&Vec<String>>> = HashMap::new();
            for (sni, alpn) in frontends {
                alpn_lists_by_sni.entry(sni.clone()).or_default().push(alpn);
            }
            for (sni, alpn_lists) in alpn_lists_by_sni {
                let mut seen_protocols: HashSet<&str> = HashSet::new();
                let mut catch_all_count = 0usize;
                for alpn in alpn_lists {
                    if alpn.is_empty() {
                        catch_all_count += 1;
                        if catch_all_count > 1 {
                            return Err(ConfigError::TcpFrontendMultipleAlpnCatchAll {
                                address: *address,
                                sni: sni.clone(),
                            });
                        }
                        continue;
                    }
                    for protocol in alpn {
                        if !seen_protocols.insert(protocol.as_str()) {
                            return Err(ConfigError::TcpFrontendAlpnOverlap {
                                address: *address,
                                sni: sni.clone(),
                                protocol: protocol.clone(),
                            });
                        }
                    }
                }
            }
        }

        for listener in &self.built.tcp_listeners {
            let address: SocketAddr = listener.address.into();
            if !addresses_with_sni_frontend.contains(&address) {
                continue;
            }
            let sni_preread_timeout = listener
                .sni_preread_timeout
                .unwrap_or(DEFAULT_SNI_PREREAD_TIMEOUT);
            if sni_preread_timeout > listener.front_timeout {
                return Err(ConfigError::SniPrereadTimeoutExceedsFrontTimeout {
                    address,
                    sni_preread_timeout,
                    front_timeout: listener.front_timeout,
                });
            }
            let sni_preread_max_bytes = listener
                .sni_preread_max_bytes
                .unwrap_or(DEFAULT_SNI_PREREAD_MAX_BYTES);
            if sni_preread_max_bytes < MIN_SNI_PREREAD_MAX_BYTES {
                return Err(ConfigError::SniPrereadMaxBytesTooSmall {
                    address,
                    sni_preread_max_bytes,
                    minimum: MIN_SNI_PREREAD_MAX_BYTES,
                });
            }
            if u64::from(sni_preread_max_bytes) > self.built.buffer_size {
                return Err(ConfigError::SniPrereadMaxBytesExceedsBufferSize {
                    address,
                    sni_preread_max_bytes,
                    buffer_size: self.built.buffer_size,
                });
            }
        }

        // RFC 9113 §6.5.2 + §4.1: the H2 mux must accept up to
        // SETTINGS_MAX_FRAME_SIZE (16 384) + 9-byte frame header in a single
        // kawa buffer. If any HTTPS listener advertises "h2" in its ALPN list
        // and the global buffer_size is below H2_MIN_BUFFER_SIZE, the mux
        // deadlocks on full-size DATA / HEADERS / CONTINUATION frames until
        // the session timeout fires. An HTTP listener with
        // `h2c_prior_knowledge` serves the same H2 mux over cleartext
        // (sozu-proxy/sozu#1911), so it counts too. Reject at config load so
        // the failure mode surfaces at boot, not under traffic.
        // Long-form rationale: `crates/proto/src/protocol/mux/LIFECYCLE.md`.
        let h2_listeners = self
            .built
            .https_listeners
            .iter()
            .filter(|l| l.alpn_protocols.iter().any(|p| p == "h2"))
            .count()
            + self
                .built
                .http_listeners
                .iter()
                .filter(|l| l.h2c_prior_knowledge == Some(true))
                .count();
        if h2_listeners > 0 && self.built.buffer_size < H2_MIN_BUFFER_SIZE {
            return Err(ConfigError::BufferSizeTooSmallForH2 {
                buffer_size: self.built.buffer_size,
                minimum: H2_MIN_BUFFER_SIZE,
                listeners: h2_listeners,
            });
        }

        // A worker accepts a connection while `max_connections` leaves room for
        // it and the pool for its buffers (`Worker::create_sessions`,
        // `crates/proto/src/server.rs`). A limit too low for one session therefore
        // closes every client. UDP flows are bound by neither, so a file that
        // only serves UDP keeps such limits, and so does one without a
        // listener, which does not tell what the command socket will add. A
        // pool of no buffer is refused in any file: the worker cannot allocate
        // it, and panics at startup.
        let takes_sessions = !(self.built.http_listeners.is_empty()
            && self.built.https_listeners.is_empty()
            && self.built.tcp_listeners.is_empty());
        if self.built.max_buffers == 0
            || takes_sessions && self.built.max_buffers < BUFFERS_PER_SESSION
        {
            return Err(ConfigError::NoRoomForASession {
                key: "max_buffers",
                value: self.built.max_buffers,
                minimum: BUFFERS_PER_SESSION,
                reason: "a session holds two buffers, and a worker cannot start without any",
            });
        }
        if takes_sessions && self.built.max_connections == 0 {
            return Err(ConfigError::NoRoomForASession {
                key: "max_connections",
                value: 0,
                minimum: 1,
                reason: "a worker would close every connection, as 0 does not mean unlimited",
            });
        }

        // The command channel (`Channel::new`, `crates/command/src/channel.rs`) allocates its
        // initial buffer at `command_buffer_size` and must never let it exceed
        // `max_command_buffer_size` -- every growth/shrink path on that channel reasons
        // against that ceiling. Reject at config load, where the error can name both
        // keys and both values, rather than let a misconfigured pair reach the real
        // master<->worker channel (sozu-proxy/sozu#1416).
        if self.built.command_buffer_size > self.built.max_command_buffer_size {
            return Err(ConfigError::CommandBufferSizeExceedsMax {
                command_buffer_size: self.built.command_buffer_size,
                max_command_buffer_size: self.built.max_command_buffer_size,
            });
        }

        // Warn (no hard reject) when the configured Basic-auth credential
        // cap is large enough to dominate the per-frontend buffer. The
        // worker copies a decoded credential into a transient allocation
        // sized by this cap; values >= 33% of `buffer_size` mean a single
        // failed-auth attempt can hold a third of the buffer's worth of
        // bytes, which combined with in-flight request/response framing
        // pushes the buffer toward back-pressure under load. Log only —
        // operators with deliberate threat models may choose this
        // trade-off, but the surprise needs to be visible.
        if let Some(cap) = self.built.basic_auth_max_credential_bytes {
            let third = self.built.buffer_size / 3;
            if cap >= third {
                warn!(
                    "basic_auth_max_credential_bytes = {} is >= buffer_size / 3 ({}); \
                     a hostile peer can pin ~33% of the per-frontend buffer per failed auth \
                     attempt. Consider lowering basic_auth_max_credential_bytes (typical \
                     credentials are <100 bytes) or raising buffer_size.",
                    cap, third
                );
            }
        }

        for error in read_logging_spec(&self.built.log_level).1 {
            let effect = match &error {
                LogSpecParseError::InvalidLogLevel(filter) if !filter.contains('=') => {
                    "every line is logged, as with \"trace\""
                }
                LogSpecParseError::TooManySlashes(_) => "what follows the first '/' is ignored",
                LogSpecParseError::InvalidLogLevel(_) | LogSpecParseError::TooManyEquals(_) => {
                    "this filter is ignored"
                }
            };
            warn!(
                "log_level = {:?}: {}, {}. A level is off, error, warn, info, debug or trace",
                self.built.log_level, error, effect
            );
        }

        // The eviction batch is 1% of what a worker can hold, by design:
        // the lower of `max_connections` and the sessions the buffer pool
        // backs, two buffers each (`SessionManager::eviction_batch` and
        // `BUFFERS_PER_SESSION`, `crates/proto/src/admission/sessions.rs`), floored at 1. Below
        // 100 sessions the floor means each cap event evicts a larger share
        // than 1% of capacity (e.g. 4% at a capacity of 25), which can
        // surprise an operator who reads the knob as "1% per round". Warn at
        // config load so the discrepancy is visible at boot, not under
        // traffic.
        let backed_by_pool = self.built.max_buffers / BUFFERS_PER_SESSION;
        let eviction_capacity = self
            .built
            .max_connections
            .min(usize::try_from(backed_by_pool).unwrap_or(usize::MAX));
        if self.built.evict_on_queue_full && eviction_capacity < 100 {
            let pct = 100usize.div_ceil(eviction_capacity.max(1));
            warn!(
                "evict_on_queue_full enabled with a capacity of {} sessions (max_connections = \
                 {}, max_buffers = {} backing two buffers per session); the eviction batch \
                 clamps to 1, equivalent to ~{}% of capacity per cap event (the knob is \
                 documented as 1%). Confirm this is intended.",
                eviction_capacity, self.built.max_connections, self.built.max_buffers, pct
            );
        }

        let command_socket_path = self.file.command_socket.clone().unwrap_or({
            let mut path = env::current_dir().map_err(|e| ConfigError::Env(e.to_string()))?;
            path.push("sozu.sock");
            let verified_path = path
                .to_str()
                .ok_or(ConfigError::InvalidPath(path.clone()))?;
            verified_path.to_owned()
        });

        if let (None, Some(true)) = (&self.file.saved_state, &self.file.automatic_state_save) {
            return Err(ConfigError::Missing(MissingKind::SavedState));
        }

        let command_socket_mode = match self.file.command_socket_mode.as_deref() {
            Some(mode) => parse_command_socket_mode(mode)?,
            None => DEFAULT_COMMAND_SOCKET_MODE,
        };

        // The events socket is opt-in. Refuse a configuration that tunes it
        // without enabling it: a typo in `events_socket` would otherwise leave
        // the feature silently off while every tuning key is accepted.
        if self.file.events_socket.is_none() {
            for (key, present) in [
                ("events_socket_mode", self.file.events_socket_mode.is_some()),
                (
                    "events_socket_queue_size",
                    self.file.events_socket_queue_size.is_some(),
                ),
                (
                    "events_socket_max_readers",
                    self.file.events_socket_max_readers.is_some(),
                ),
                (
                    "events_socket_allowed_uids",
                    self.file.events_socket_allowed_uids.is_some(),
                ),
                (
                    "events_socket_allowed_gids",
                    self.file.events_socket_allowed_gids.is_some(),
                ),
            ] {
                if present {
                    return Err(ConfigError::Missing(MissingKind::EventsSocket(key)));
                }
            }
        }

        let events_socket_mode = match self.file.events_socket_mode.as_deref() {
            Some(mode) => parse_events_socket_mode(mode)?,
            None => DEFAULT_EVENTS_SOCKET_MODE,
        };

        let events_socket_queue_size = self
            .file
            .events_socket_queue_size
            .unwrap_or(DEFAULT_EVENTS_SOCKET_QUEUE_SIZE);
        if events_socket_queue_size == 0 || events_socket_queue_size > MAX_EVENTS_SOCKET_QUEUE_SIZE
        {
            return Err(ConfigError::InvalidEventsSocketBound {
                key: "events_socket_queue_size",
                value: events_socket_queue_size,
                expected: "a count in 1..=1000000",
            });
        }

        let events_socket_max_readers = self
            .file
            .events_socket_max_readers
            .unwrap_or(DEFAULT_EVENTS_SOCKET_MAX_READERS);
        if events_socket_max_readers == 0
            || events_socket_max_readers > MAX_EVENTS_SOCKET_MAX_READERS
        {
            return Err(ConfigError::InvalidEventsSocketBound {
                key: "events_socket_max_readers",
                value: events_socket_max_readers,
                expected: "a count in 1..=256",
            });
        }

        // An empty list means "nobody", which is never what an operator wants
        // to express; omitting the key is how you admit everyone the socket
        // mode admits.
        for (key, list) in [
            (
                "events_socket_allowed_uids",
                &self.file.events_socket_allowed_uids,
            ),
            (
                "events_socket_allowed_gids",
                &self.file.events_socket_allowed_gids,
            ),
        ] {
            if list.as_ref().is_some_and(|ids| ids.is_empty()) {
                return Err(ConfigError::InvalidEventsSocketBound {
                    key,
                    value: 0,
                    expected: "at least one id, or omit the key to admit every peer the socket \
                               mode admits",
                });
            }
        }

        let config = Config {
            command_socket: command_socket_path,
            command_socket_mode,
            events_socket: self.file.events_socket.clone(),
            events_socket_mode,
            events_socket_queue_size,
            events_socket_max_readers,
            events_socket_allowed_uids: self.file.events_socket_allowed_uids.clone(),
            events_socket_allowed_gids: self.file.events_socket_allowed_gids.clone(),
            ..self.built.clone()
        };

        // Both sockets are unlinked before `bind(2)`, so the same resolved
        // path for both means one `remove_file` destroys the other's socket.
        if config.events_socket.is_some() {
            let command = config.command_socket_path()?;
            if config.events_socket_path()?.as_deref() == Some(command.as_str()) {
                return Err(ConfigError::SocketPathError(format!(
                    "events_socket and command_socket resolve to the same path ({command}); the \
                     stale-socket unlink of one would destroy the other"
                )));
            }

            // Accepted, but worth saying out loud: each reader owns a channel
            // whose back buffer can grow to `max_command_buffer_size`, and its
            // queue sits behind that, so the two add up per reader.
            let budget = (config.events_socket_max_readers as u64).saturating_mul(
                config
                    .max_command_buffer_size
                    .saturating_add(config.max_command_buffer_size),
            );
            if budget > EVENTS_SOCKET_MEMORY_WARN_BYTES {
                warn!(
                    "events_socket_max_readers ({}) x (max_command_buffer_size ({}) + its queue \
                     budget) allows up to {} bytes of main-process memory for event readers",
                    config.events_socket_max_readers, config.max_command_buffer_size, budget
                );
            }
        }

        // POST: a successfully built config satisfies the buffer-pool
        // invariants every worker relies on.
        // 1. min_buffers <= max_buffers — guaranteed by the `std::cmp::min`
        //    clamp in `new`; a violation would let a worker size its free-list
        //    floor above its ceiling.
        debug_assert!(
            config.min_buffers <= config.max_buffers,
            "min_buffers must not exceed max_buffers"
        );
        // 2. If any HTTPS listener advertises h2 in its ALPN, or any HTTP
        //    listener serves h2c, the global
        //    buffer_size is at least the H2 minimum — otherwise the early
        //    return above would have produced a BufferSizeTooSmallForH2 error
        //    rather than this Ok. (Recomputed here so the assert is independent
        //    of the local `h2_listeners` binding above.)
        debug_assert!(
            !config
                .https_listeners
                .iter()
                .any(|l| l.alpn_protocols.iter().any(|p| p == "h2"))
                && !config
                    .http_listeners
                    .iter()
                    .any(|l| l.h2c_prior_knowledge == Some(true))
                || config.buffer_size >= H2_MIN_BUFFER_SIZE,
            "an h2-advertising config must satisfy the H2 minimum buffer size"
        );
        // 3. The pool has a buffer to allocate, or the worker panics.
        debug_assert!(
            config.max_buffers > 0,
            "a worker cannot allocate a pool of no buffer"
        );
        Ok(config)
    }
}

/// Sōzu configuration, populated with clusters and listeners.
///
/// This struct is used on startup to generate `WorkerRequest`s
#[derive(Clone, PartialEq, Eq, Serialize, Default, Deserialize)]
pub struct Config {
    pub config_path: String,
    pub command_socket: String,
    /// Permission bits applied to the command socket after `bind(2)`, at most
    /// [`MAX_COMMAND_SOCKET_MODE`]. An upgrade snapshot written by a main
    /// process that predates the key deserializes to
    /// [`DEFAULT_COMMAND_SOCKET_MODE`].
    #[serde(default = "default_command_socket_mode")]
    pub command_socket_mode: u32,
    /// Path of the dedicated read-only events socket, or `None` when the
    /// feature is off. Every field below is meaningless while this is `None`.
    ///
    /// Every `events_socket*` field carries `#[serde(default)]` because
    /// `Config` is serialized whole into the upgrade snapshot: a main process
    /// predating these keys hands a newer binary a JSON object without them,
    /// and `main_upgrade_compatibility_matrix_e2e` exercises exactly that.
    #[serde(default)]
    pub events_socket: Option<String>,
    /// Permission bits applied to the events socket after `bind(2)`. Stricter
    /// than the command socket's: see [`parse_events_socket_mode`].
    #[serde(default = "default_events_socket_mode")]
    pub events_socket_mode: u32,
    #[serde(default = "default_events_socket_queue_size")]
    pub events_socket_queue_size: usize,
    #[serde(default = "default_events_socket_max_readers")]
    pub events_socket_max_readers: usize,
    #[serde(default)]
    pub events_socket_allowed_uids: Option<Vec<u32>>,
    #[serde(default)]
    pub events_socket_allowed_gids: Option<Vec<u32>>,
    pub command_buffer_size: u64,
    pub max_command_buffer_size: u64,
    pub max_connections: usize,
    pub min_buffers: u64,
    pub max_buffers: u64,
    pub buffer_size: u64,
    pub saved_state: Option<String>,
    #[serde(default)]
    pub automatic_state_save: bool,
    pub log_level: String,
    pub log_target: String,
    pub log_colored: bool,
    /// Optional dedicated file path for the control-plane audit log. See
    /// `FileConfig::audit_logs_target` for rationale.
    #[serde(default)]
    pub audit_logs_target: Option<String>,
    /// Optional JSON mirror of the audit log; see
    /// `FileConfig::audit_logs_json_target`.
    #[serde(default)]
    pub audit_logs_json_target: Option<String>,
    #[serde(default)]
    pub access_logs_target: Option<String>,
    pub access_logs_format: Option<AccessLogFormat>,
    pub access_logs_colored: Option<bool>,
    pub worker_count: u16,
    pub worker_automatic_restart: bool,
    pub metrics: Option<MetricsConfig>,
    #[serde(default = "default_disable_cluster_metrics")]
    pub disable_cluster_metrics: bool,
    pub http_listeners: Vec<HttpListenerConfig>,
    pub https_listeners: Vec<HttpsListenerConfig>,
    pub tcp_listeners: Vec<TcpListenerConfig>,
    #[serde(default)]
    pub udp_listeners: Vec<UdpListenerConfig>,
    pub clusters: HashMap<String, ClusterConfig>,
    /// The frontends whose requests several of `clusters` share, in the order of
    /// the file (sozu-proxy/sozu#2009). Left out of the upgrade payload when empty,
    /// for the reason given on [`HttpFrontendConfig::priority`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frontends: Vec<HttpFrontendConfig>,
    pub handle_process_affinity: bool,
    pub ctl_command_timeout: u64,
    pub pid_file_path: Option<String>,
    pub activate_listeners: bool,
    #[serde(default = "default_front_timeout")]
    pub front_timeout: u32,
    #[serde(default = "default_back_timeout")]
    pub back_timeout: u32,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout: u32,
    #[serde(default = "default_zombie_check_interval")]
    pub zombie_check_interval: u32,
    #[serde(default = "default_accept_queue_timeout")]
    pub accept_queue_timeout: u32,
    #[serde(default = "default_evict_on_queue_full")]
    pub evict_on_queue_full: bool,
    #[serde(default = "default_request_timeout")]
    pub request_timeout: u32,
    #[serde(default = "default_worker_timeout")]
    pub worker_timeout: u32,
    /// Slab-entries-per-connection multiplier exposed for operators with
    /// fan-out topologies that exceed the default 4 backends per session.
    /// `None` means the default (4) applies; set values are clamped to
    /// [`ServerConfig::MIN_SLAB_ENTRIES_PER_CONNECTION`,
    /// `ServerConfig::MAX_SLAB_ENTRIES_PER_CONNECTION`] = [2, 32]. Slab
    /// capacity is `10 + slab_entries_per_connection * max_connections`.
    #[serde(default)]
    pub slab_entries_per_connection: Option<u64>,
    /// Optional allowlist of UIDs permitted to invoke command-socket
    /// requests. `None` keeps the historical "any same-UID local process"
    /// behaviour. When `Some`, every request whose `SO_PEERCRED` UID is
    /// not in the list is rejected before reaching dispatch.
    #[serde(default)]
    pub command_allowed_uids: Option<Vec<u32>>,
    /// Maximum length, in bytes, of a base64-decoded `Authorization: Basic`
    /// payload accepted by `mux::auth`. `None` keeps the compile-time
    /// default of 4096. Set once on each worker at boot via
    /// [`ServerConfig::basic_auth_max_credential_bytes`].
    #[serde(default)]
    pub basic_auth_max_credential_bytes: Option<u64>,
    /// Default per-(cluster, source-IP) connection limit. `0` means
    /// unlimited. Each cluster may override via its own
    /// `max_connections_per_ip`. Source IP attribution honours the
    /// proxy-protocol header when present. UDP listeners ignore it: only a
    /// cluster's own value limits UDP flows.
    #[serde(default = "default_max_connections_per_ip")]
    pub max_connections_per_ip: u64,
    /// Default per-(cluster, source-SUBNET) connection limit. `0` means
    /// unlimited and is the default, so the subnet limiter is inert
    /// until an operator turns it on. An independent second counter
    /// beside `max_connections_per_ip`, not a replacement: both gates
    /// must admit. Each cluster may override.
    #[serde(default = "default_max_connections_per_subnet")]
    pub max_connections_per_subnet: u64,
    /// IPv4 prefix length (bits, 0-32) defining the subnet key. 32
    /// (default) masks nothing.
    #[serde(default = "default_subnet_ipv4_prefix")]
    pub subnet_ipv4_prefix: u32,
    /// IPv6 prefix length (bits, 0-128) defining the subnet key. 128
    /// (default) masks nothing.
    #[serde(default = "default_subnet_ipv6_prefix")]
    pub subnet_ipv6_prefix: u32,
    /// Default `Retry-After` header value (seconds) emitted on HTTP 429
    /// responses. `0` omits the header.
    #[serde(default = "default_retry_after")]
    pub retry_after: u32,
    /// Backend connection attempt budget of every request, the first attempt
    /// included. Each cluster may override it.
    #[serde(default = "default_max_connection_attempts")]
    pub max_connection_attempts: u32,
    /// Requested kernel-pipe capacity, in bytes, for each `splice(2)`
    /// zero-copy direction. `None` keeps the kernel default of 64 KiB.
    /// Applied via `fcntl(F_SETPIPE_SZ)` per pipe at `SplicePipe::new`;
    /// the kernel rounds up to a page boundary and clamps at
    /// `/proc/sys/fs/pipe-max-size`. Linux-only; ignored on builds
    /// without the `splice` feature.
    #[serde(default)]
    pub splice_pipe_capacity_bytes: Option<u64>,
}

fn default_command_socket_mode() -> u32 {
    DEFAULT_COMMAND_SOCKET_MODE
}

fn default_events_socket_mode() -> u32 {
    DEFAULT_EVENTS_SOCKET_MODE
}

fn default_events_socket_queue_size() -> usize {
    DEFAULT_EVENTS_SOCKET_QUEUE_SIZE
}

fn default_events_socket_max_readers() -> usize {
    DEFAULT_EVENTS_SOCKET_MAX_READERS
}

/// Parse `command_socket_mode`: one to four octal digits, a leading `0`
/// allowed (`"0660"` and `"660"` are the same mode), no `0o` prefix and no
/// sign. The value must not exceed [`MAX_COMMAND_SOCKET_MODE`], which refuses
/// setuid, setgid and the sticky bit, and must keep the owner's read and
/// write bits: without them the proxy's own user could no longer connect to
/// run `status`, `reload` or `upgrade`.
pub fn parse_command_socket_mode(value: &str) -> Result<u32, ConfigError> {
    parse_socket_mode_bits(value).map_err(|reason| ConfigError::InvalidCommandSocketMode {
        value: value.to_owned(),
        reason,
    })
}

/// Parse `events_socket_mode`, with one extra rule on top of the shared
/// `parse_socket_mode_bits` rules: **any "other" bit is refused**.
///
/// (That helper is private, so it is named in prose rather than linked: a
/// rustdoc link from a public item to a private one is refused by
/// `rustdoc::private_intra_doc_links`, which CI gates on.)
///
/// This deliberately diverges from [`parse_command_socket_mode`], which allows
/// `0o006`. The events socket publishes cluster ids and access-log tags, and
/// tags are material this codebase redacts from its own error text (see
/// `ConfigState`, which prints only `tags_count`/`tags_len`). A
/// world-readable push socket of exactly that material should not be
/// expressible by accident; an operator who wants to widen access past the
/// owner can still use a group bit.
pub fn parse_events_socket_mode(value: &str) -> Result<u32, ConfigError> {
    let invalid = |reason| ConfigError::InvalidEventsSocketMode {
        value: value.to_owned(),
        reason,
    };
    let mode = parse_socket_mode_bits(value).map_err(invalid)?;
    if mode & 0o007 != 0 {
        return Err(invalid(
            "the events socket publishes cluster tags, so \"other\" permission bits are refused; \
             use a group bit to widen access",
        ));
    }
    Ok(mode)
}

/// The digit, ceiling and owner-bit rules shared by both socket modes.
///
/// One to four octal digits, a leading `0` allowed (`"0660"` and `"660"` are
/// the same mode), no `0o` prefix and no sign. The value must not exceed
/// [`MAX_COMMAND_SOCKET_MODE`], which refuses setuid, setgid and the sticky
/// bit, and must keep the owner's read and write bits: without them the
/// proxy's own user could no longer connect.
fn parse_socket_mode_bits(value: &str) -> Result<u32, &'static str> {
    if value.is_empty() || value.len() > 4 || !value.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err("expected one to four octal digits, such as \"0660\" or \"660\"");
    }
    let mode = u32::from_str_radix(value, 8).map_err(|_| "expected one to four octal digits")?;
    if mode > MAX_COMMAND_SOCKET_MODE {
        return Err(
            "only permission bits (at most 0777) are allowed; setuid, setgid and sticky are refused",
        );
    }
    if mode & 0o600 != 0o600 {
        return Err("the owner must keep read and write (0600)");
    }
    Ok(mode)
}

fn default_front_timeout() -> u32 {
    DEFAULT_FRONT_TIMEOUT
}

fn default_back_timeout() -> u32 {
    DEFAULT_BACK_TIMEOUT
}

fn default_connect_timeout() -> u32 {
    DEFAULT_CONNECT_TIMEOUT
}

fn default_request_timeout() -> u32 {
    DEFAULT_REQUEST_TIMEOUT
}

fn default_zombie_check_interval() -> u32 {
    DEFAULT_ZOMBIE_CHECK_INTERVAL
}

fn default_accept_queue_timeout() -> u32 {
    DEFAULT_ACCEPT_QUEUE_TIMEOUT
}

fn default_evict_on_queue_full() -> bool {
    DEFAULT_EVICT_ON_QUEUE_FULL
}

fn default_disable_cluster_metrics() -> bool {
    DEFAULT_DISABLE_CLUSTER_METRICS
}

fn default_worker_timeout() -> u32 {
    DEFAULT_WORKER_TIMEOUT
}

fn default_max_connections_per_ip() -> u64 {
    DEFAULT_MAX_CONNECTIONS_PER_IP
}

fn default_max_connections_per_subnet() -> u64 {
    DEFAULT_MAX_CONNECTIONS_PER_SUBNET
}

fn default_subnet_ipv4_prefix() -> u32 {
    DEFAULT_SUBNET_IPV4_PREFIX
}

fn default_subnet_ipv6_prefix() -> u32 {
    DEFAULT_SUBNET_IPV6_PREFIX
}

fn default_retry_after() -> u32 {
    DEFAULT_RETRY_AFTER
}

fn default_max_connection_attempts() -> u32 {
    DEFAULT_MAX_CONNECTION_ATTEMPTS
}

impl Config {
    /// Parse a TOML file and build a config out of it, for the proxy that runs
    /// on it: the backend names are resolved, and the `saved_state` file is
    /// created when it is missing.
    pub fn load_from_path(path: &str) -> Result<Config, ConfigError> {
        let config = Config::build_from_path(path, true)?;
        if let Some(saved_state) = &config.saved_state {
            create_saved_state(saved_state)?;
        }
        Ok(config)
    }

    /// [`Config::load_from_path`], for a caller whose logger is not started:
    /// the warnings about the file are returned instead of logged, because a
    /// logger that is not started drops them. They come even with an error,
    /// in the order of the load. The caller tells them once.
    pub fn load_from_path_with_warnings(path: &str) -> (Result<Config, ConfigError>, Vec<String>) {
        collect_warnings(|| Config::load_from_path(path))
    }

    /// Like [`Config::load_from_path_with_warnings`], for `sozu config check`,
    /// which is not the proxy: it creates nothing, and refuses a `saved_state`
    /// file that no account can create.
    pub fn check_from_path(path: &str) -> (Result<Config, ConfigError>, Vec<String>) {
        collect_warnings(|| {
            let config = Config::build_from_path(path, true)?;
            if let Some(saved_state) = &config.saved_state {
                check_saved_state(saved_state)?;
            }
            Ok(config)
        })
    }

    /// Like [`Config::load_from_path`], but `host:port` backends are not
    /// resolved and the `saved_state` file is not looked at: for the control
    /// commands, which read the scalar settings and must not depend on DNS.
    /// Root types them most of the time, so a command that created the file
    /// left the proxy one it could not read, or followed a link that the
    /// account of the proxy had put there. The rest of the file is validated
    /// as usual.
    pub fn load_from_path_for_control(path: &str) -> Result<Config, ConfigError> {
        Config::build_from_path(path, false)
    }

    /// Parse and validate the file at `path`. This touches no other file than
    /// those it names to be read.
    fn build_from_path(path: &str, resolve_backends: bool) -> Result<Config, ConfigError> {
        let mut builder = ConfigBuilder::new(FileConfig::load_from_path(path)?, path);
        if !resolve_backends {
            builder = builder.without_backend_resolution();
        }
        let mut config = builder.into_config()?;
        config.saved_state = config.saved_state_path()?;
        Ok(config)
    }

    /// yields requests intended to recreate a proxy that match the config
    pub fn generate_config_messages(&self) -> Result<Vec<WorkerRequest>, ConfigError> {
        let mut v = Vec::new();
        let mut count = 0usize;

        for listener in &self.http_listeners {
            v.push(WorkerRequest {
                id: format!("CONFIG-{count}"),
                content: RequestType::AddHttpListener(listener.clone()).into(),
            });
            count += 1;
        }

        for listener in &self.https_listeners {
            v.push(WorkerRequest {
                id: format!("CONFIG-{count}"),
                content: RequestType::add_https_listener(listener.clone()).into(),
            });
            count += 1;
        }

        for listener in &self.tcp_listeners {
            v.push(WorkerRequest {
                id: format!("CONFIG-{count}"),
                content: RequestType::AddTcpListener(listener.clone()).into(),
            });
            count += 1;
        }

        for listener in &self.udp_listeners {
            v.push(WorkerRequest {
                id: format!("CONFIG-{count}"),
                content: RequestType::AddUdpListener(listener.clone()).into(),
            });
            count += 1;
        }

        // In cluster id order, not `HashMap` order: the frontends of one
        // hostname may be spread over several clusters, a worker appends them
        // in the order they come, and that order decides which path rule of
        // one priority answers. Inside a cluster they keep the order of its `frontends`.
        let mut clusters: Vec<(&String, &ClusterConfig)> = self.clusters.iter().collect();
        clusters.sort_unstable_by_key(|(id, _)| *id);
        // The frontends that several clusters share come after all the clusters and their
        // backends: a worker that already serves gives no share to a cluster it has yet to
        // learn about (sozu-proxy/sozu#2009).
        let mut orders = Vec::new();
        for (_, cluster) in clusters {
            orders.append(&mut cluster.generate_requests()?);
        }
        for frontend in &self.frontends {
            orders.append(&mut frontend.generate_shared_requests());
        }
        for content in orders {
            v.push(WorkerRequest {
                id: format!("CONFIG-{count}"),
                content,
            });
            count += 1;
        }

        if self.activate_listeners {
            for listener in &self.http_listeners {
                v.push(WorkerRequest {
                    id: format!("CONFIG-{count}"),
                    content: RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Http.into(),
                        from_scm: false,
                    })
                    .into(),
                });
                count += 1;
            }

            for listener in &self.https_listeners {
                v.push(WorkerRequest {
                    id: format!("CONFIG-{count}"),
                    content: RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Https.into(),
                        from_scm: false,
                    })
                    .into(),
                });
                count += 1;
            }

            for listener in &self.tcp_listeners {
                v.push(WorkerRequest {
                    id: format!("CONFIG-{count}"),
                    content: RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Tcp.into(),
                        from_scm: false,
                    })
                    .into(),
                });
                count += 1;
            }

            for listener in &self.udp_listeners {
                v.push(WorkerRequest {
                    id: format!("CONFIG-{count}"),
                    content: RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Udp.into(),
                        from_scm: false,
                    })
                    .into(),
                });
                count += 1;
            }
        }

        if self.disable_cluster_metrics {
            v.push(WorkerRequest {
                id: format!("CONFIG-{count}"),
                content: RequestType::ConfigureMetrics(MetricsConfiguration::Disabled.into())
                    .into(),
            });
            // count += 1; // uncomment if code is added below
        }

        Ok(v)
    }

    /// Get the path of the UNIX socket used to communicate with Sōzu
    pub fn command_socket_path(&self) -> Result<String, ConfigError> {
        self.resolve_socket_path(&self.command_socket)
    }

    /// Get the path of the dedicated read-only events socket, or `None` when
    /// the feature is off.
    ///
    /// Resolved exactly like [`Self::command_socket_path`], by construction:
    /// relative to the directory holding the configuration file, with only the
    /// parent directory canonicalized, so the socket file itself need not
    /// exist yet but a missing parent is a startup error for both sockets
    /// alike.
    pub fn events_socket_path(&self) -> Result<Option<String>, ConfigError> {
        self.events_socket
            .as_deref()
            .map(|socket| self.resolve_socket_path(socket))
            .transpose()
    }

    /// Resolve one socket path against the configuration file's directory.
    fn resolve_socket_path(&self, socket: &str) -> Result<String, ConfigError> {
        let config_path_buf = PathBuf::from(self.config_path.clone());
        let mut config_dir = config_path_buf
            .parent()
            .ok_or(ConfigError::NoFileParent(
                config_path_buf.to_string_lossy().to_string(),
            ))?
            .to_path_buf();

        let socket_path = PathBuf::from(socket);

        let mut socket_parent_dir = match socket_path.parent() {
            // if the socket path is of the form "./sozu.sock",
            // then the parent is the directory where config.toml is situated
            None => config_dir,
            Some(path) => {
                // concatenate the config directory and the relative path of the socket
                config_dir.push(path);
                // Both are empty for `-c config.toml` and `sozu.sock`, and
                // the empty path is no directory to `canonicalize`.
                if config_dir.as_os_str().is_empty() {
                    config_dir.push(".");
                }
                // canonicalize to remove double dots like /path/to/config/directory/../../path/to/socket/directory/
                config_dir.canonicalize().map_err(|io_error| {
                    ConfigError::SocketPathError(format!(
                        "Could not canonicalize path {config_dir:?}: {io_error}"
                    ))
                })?
            }
        };

        let socket_name = socket_path
            .file_name()
            .ok_or(ConfigError::SocketPathError(format!(
                "could not get command socket file name from {socket_path:?}"
            )))?;

        // concatenate parent directory and socket file name
        socket_parent_dir.push(socket_name);

        let command_socket_path = socket_parent_dir
            .to_str()
            .ok_or(ConfigError::SocketPathError(format!(
                "Invalid socket path {socket_parent_dir:?}"
            )))?
            .to_string();

        Ok(command_socket_path)
    }

    /// The path of the `saved_state` file: a relative one starts from the
    /// directory of the configuration file, an absolute one is kept.
    fn saved_state_path(&self) -> Result<Option<String>, ConfigError> {
        let Some(path) = &self.saved_state else {
            return Ok(None);
        };
        // joined to a directory, it would name that directory
        if path.is_empty() {
            return Err(ConfigError::SaveStatePath("the path is empty".to_owned()));
        }

        let config_dir = Path::new(&self.config_path)
            .parent()
            .ok_or_else(|| ConfigError::NoFileParent(self.config_path.to_owned()))?;
        let saved_state_path = config_dir.join(path);

        saved_state_path
            .to_str()
            .map(|path| Some(path.to_owned()))
            .ok_or_else(|| ConfigError::SaveStatePath(format!("invalid path {saved_state_path:?}")))
    }

    /// read any file to a string
    pub fn load_file(path: &str) -> Result<String, ConfigError> {
        std::fs::read_to_string(path).map_err(|io_error| ConfigError::FileRead {
            path_to_read: path.to_owned(),
            io_error,
        })
    }

    /// read any file to bytes
    pub fn load_file_bytes(path: &str) -> Result<Vec<u8>, ConfigError> {
        std::fs::read(path).map_err(|io_error| ConfigError::FileRead {
            path_to_read: path.to_owned(),
            io_error,
        })
    }
}

/// Create the `saved_state` file at `path`, empty, when it is missing.
fn create_saved_state(path: &str) -> Result<(), ConfigError> {
    match metadata(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            info!("Create an empty state file at '{}'", path);
            // `sozu state save` fills this file with TLS private keys:
            // it is its owner's only, from its first byte.
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .map(drop)
                .map_err(|io_error| {
                    ConfigError::SaveStatePath(format!(
                        "failed to create state file {path:?}: {io_error}"
                    ))
                })
        }
        Err(io_error) => Err(unreachable_saved_state(path, &io_error)),
    }
}

/// Tell what can be told of the `saved_state` file at `path` without creating
/// it: [`create_saved_state`] refuses every path this refuses.
fn check_saved_state(path: &str) -> Result<(), ConfigError> {
    let seen = match metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => match Path::new(path).parent() {
            // a bare file name, created in the working directory
            Some(directory) if directory.as_os_str().is_empty() => Ok(()),
            // the proxy creates the file, in a directory that has to exist
            Some(directory) => metadata(directory).map(drop),
            None => Err(error),
        },
        seen => seen.map(drop),
    };
    match seen {
        // the account that checks may not look there, which says nothing of
        // the account the proxy runs as
        Err(error) if error.kind() != ErrorKind::PermissionDenied => {
            Err(unreachable_saved_state(path, &error))
        }
        _ => Ok(()),
    }
}

fn unreachable_saved_state(path: &str, io_error: &std::io::Error) -> ConfigError {
    ConfigError::SaveStatePath(format!("could not reach state file {path:?}: {io_error}"))
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("config_path", &self.config_path)
            .field("command_socket", &self.command_socket)
            .field(
                "command_socket_mode",
                &format_args!("{:o}", self.command_socket_mode),
            )
            .field("events_socket", &self.events_socket)
            .field(
                "events_socket_mode",
                &format_args!("{:o}", self.events_socket_mode),
            )
            .field("events_socket_queue_size", &self.events_socket_queue_size)
            .field("events_socket_max_readers", &self.events_socket_max_readers)
            // The allow-lists are operator-supplied identities; print only
            // whether they are set and how many, never the ids themselves.
            .field(
                "events_socket_allowed_uids",
                &self.events_socket_allowed_uids.as_ref().map(Vec::len),
            )
            .field(
                "events_socket_allowed_gids",
                &self.events_socket_allowed_gids.as_ref().map(Vec::len),
            )
            .field("command_buffer_size", &self.command_buffer_size)
            .field("max_command_buffer_size", &self.max_command_buffer_size)
            .field("max_connections", &self.max_connections)
            .field("min_buffers", &self.min_buffers)
            .field("max_buffers", &self.max_buffers)
            .field("buffer_size", &self.buffer_size)
            .field("saved_state", &self.saved_state)
            .field("automatic_state_save", &self.automatic_state_save)
            .field("log_level", &self.log_level)
            .field("log_target", &self.log_target)
            .field("access_logs_target", &self.access_logs_target)
            .field("audit_logs_target", &self.audit_logs_target)
            .field("audit_logs_json_target", &self.audit_logs_json_target)
            .field("access_logs_format", &self.access_logs_format)
            .field("worker_count", &self.worker_count)
            .field("worker_automatic_restart", &self.worker_automatic_restart)
            .field("metrics", &self.metrics)
            .field("disable_cluster_metrics", &self.disable_cluster_metrics)
            .field("handle_process_affinity", &self.handle_process_affinity)
            .field("ctl_command_timeout", &self.ctl_command_timeout)
            .field("pid_file_path", &self.pid_file_path)
            .field("activate_listeners", &self.activate_listeners)
            .field("front_timeout", &self.front_timeout)
            .field("back_timeout", &self.back_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("zombie_check_interval", &self.zombie_check_interval)
            .field("accept_queue_timeout", &self.accept_queue_timeout)
            .field("evict_on_queue_full", &self.evict_on_queue_full)
            .field("request_timeout", &self.request_timeout)
            .field("worker_timeout", &self.worker_timeout)
            .finish()
    }
}

/// The diagnostic of a configuration file that does not parse: its path and,
/// when known, the byte range of the offence.
///
/// Neither the source nor `toml::de::Error`'s `Display` is used: the latter
/// quotes the offending line, and a serde type error quotes the offending
/// value, which may be a health-check header credential.
fn toml_error_diagnostic(path: &str, error: &toml::de::Error) -> String {
    match error.span() {
        Some(Range { start, end }) => format!(
            "error parsing the configuration file '{path}' at bytes {start}..{end}: invalid TOML syntax or unexpected value (the offending text is not shown)"
        ),
        None => format!(
            "error parsing the configuration file '{path}': invalid TOML syntax or unexpected value (the offending text is not shown)"
        ),
    }
}

/// What a root-level `hsts` key of a configuration file holds
/// ([`FileConfig::root_hsts`]), kept only to name it in
/// [`ConfigError::RootHstsTable`]: the TOML type of its value and the names
/// of the keys it holds, never a value, which may be a credential the error
/// must not repeat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootHsts {
    /// The TOML type of the value, as `toml::Value::type_str` names it:
    /// `table`, `array`, `string`, `integer`, `float`, `boolean` or
    /// `datetime`.
    pub kind: &'static str,
    /// The keys of the table, or of every table of the array, each once.
    /// They are in file order only because the workspace enables the `toml`
    /// crate's `preserve_order` feature.
    pub keys: Vec<String>,
    /// Whether a table header (`[hsts]`, `[[hsts]]`, `[hsts.<key>]`) opened
    /// the value or a table under it, so that the keys written after that
    /// header, a listener's included, are in it. Only
    /// [`FileConfig::load_from_path`] can tell, from the file's text: a
    /// `FileConfig` deserialized another way carries `false`, and the error
    /// then gives the advice that holds for every spelling.
    pub opened_by_header: bool,
}

impl RootHsts {
    /// Where an `hsts` table belongs, the sentence every advice ends with.
    const PLACES: &'static str = "an `hsts` table belongs on a listener, as an inline table among \
         its keys, `hsts = { enabled = true, max_age = 31536000 }`, or as a `[listeners.hsts]` \
         table after its last key, or on a frontend, as `[clusters.<id>.frontends.hsts]`";

    /// What to do about the value, true for the way it was written.
    fn advice(&self) -> String {
        if self.opened_by_header {
            format!(
                "A table header written after a `[[listeners]]` entry does not nest under it: it \
                 ends the listener's own keys, so every key written after that header, up to the \
                 next one, is in this root value and applies to no listener. Write the HSTS \
                 policy where it is read, {}, and move every other key back into the listener",
                Self::PLACES
            )
        } else if matches!(self.kind, "table" | "array") {
            format!("Write it where it is read: {}", Self::PLACES)
        } else {
            format!("HSTS is a table, and {}", Self::PLACES)
        }
    }

    /// The error names at most this many keys, and how many it left out:
    /// the names come from the file, and the error goes to the logs.
    const KEYS_SHOWN: usize = 16;
    /// A longer key name, possible when quoted, is cut to this many
    /// characters in the error.
    const KEY_CHARS_SHOWN: usize = 64;

    fn write_keys(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, key) in self.keys.iter().take(Self::KEYS_SHOWN).enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            // A quoted key may hold any character, a line break included.
            let shown: String = key.chars().take(Self::KEY_CHARS_SHOWN).collect();
            write!(f, "{}", shown.escape_debug())?;
            if shown.len() < key.len() {
                f.write_str("…")?;
            }
        }
        if self.keys.len() > Self::KEYS_SHOWN {
            write!(f, " and {} more", self.keys.len() - Self::KEYS_SHOWN)?;
        }
        Ok(())
    }
}

impl fmt::Display for RootHsts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.kind, self.keys.is_empty()) {
            ("table", true) => f.write_str("an empty table"),
            ("table", false) => {
                f.write_str("a table holding ")?;
                self.write_keys(f)
            }
            ("array", true) => f.write_str("an array holding no table"),
            ("array", false) => {
                f.write_str("an array whose tables hold ")?;
                self.write_keys(f)
            }
            ("integer", _) => f.write_str("an integer, not a table"),
            (kind, _) => write!(f, "a {kind}, not a table"),
        }
    }
}

/// Deserializes [`FileConfig::root_hsts`] from any TOML value, so that every
/// shape of a root `hsts` key reaches [`ConfigError::RootHstsTable`] rather
/// than a type error that names no key. Keeps the type and the key names,
/// and drops every value.
fn deserialize_root_hsts<'de, D>(deserializer: D) -> Result<Option<RootHsts>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <toml::Value as serde::Deserialize>::deserialize(deserializer)?;
    let tables: Vec<&toml::Table> = match &value {
        toml::Value::Table(table) => vec![table],
        toml::Value::Array(items) => items.iter().filter_map(toml::Value::as_table).collect(),
        _ => Vec::new(),
    };
    let mut seen = HashSet::new();
    let keys = tables
        .into_iter()
        .flat_map(|table| table.keys())
        .filter(|key| seen.insert(key.as_str()))
        .map(ToOwned::to_owned)
        .collect();
    Ok(Some(RootHsts {
        kind: value.type_str(),
        keys,
        opened_by_header: false,
    }))
}

/// The keys of the top level of `text`, in alphabetical order, that
/// [`FileConfig`] does not read.
fn unknown_top_level_keys(text: &str) -> Vec<String> {
    let known = keys_of::<FileConfig>();
    toml::from_str::<BTreeMap<String, serde::de::IgnoredAny>>(text)
        .unwrap_or_default()
        .into_keys()
        .filter(|key| !known.contains(&key.as_str()))
        .collect()
}

/// The keys that the struct `T` is read from, which its `Deserialize` gives to
/// the deserializer that it asks for a struct.
fn keys_of<T: serde::de::DeserializeOwned>() -> &'static [&'static str] {
    struct Keys(&'static [&'static str]);

    impl<'de> serde::Deserializer<'de> for &mut Keys {
        type Error = serde::de::value::Error;

        fn deserialize_struct<V: serde::de::Visitor<'de>>(
            self,
            _name: &'static str,
            keys: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0 = keys;
            self.deserialize_any(visitor)
        }

        /// There is no value to give.
        fn deserialize_any<V: serde::de::Visitor<'de>>(
            self,
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom("only the keys are asked for"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    let mut keys = Keys(&[]);
    let read = T::deserialize(&mut keys);
    debug_assert!(read.is_err() && !keys.0.is_empty(), "`T` is a struct");
    keys.0
}

/// Whether a table header opened the root `hsts` value of `text`, or a table
/// under it ([`RootHsts::opened_by_header`]). `toml` gives a table opened by
/// a header the span of that header, which starts with `[`, where an inline
/// table's starts with `{` and an implicit one's with its key. An array is
/// judged by its tables alone, since an inline array's own span also starts
/// with `[`.
fn root_hsts_opened_by_header(text: &str) -> bool {
    fn opened_by_header(value: &toml::Spanned<toml::de::DeValue<'_>>, text: &str) -> bool {
        match value.get_ref() {
            toml::de::DeValue::Table(table) => {
                text.get(value.span())
                    .is_some_and(|written| written.starts_with('['))
                    || table.values().any(|value| opened_by_header(value, text))
            }
            toml::de::DeValue::Array(array) => {
                array.iter().any(|value| opened_by_header(value, text))
            }
            _ => false,
        }
    }
    toml::de::DeTable::parse(text).is_ok_and(|root| {
        root.get_ref()
            .iter()
            .any(|(key, value)| key.get_ref() == "hsts" && opened_by_header(value, text))
    })
}

impl ServerConfig {
    /// Default number of slab entries per connection. Set to 4 to accommodate
    /// H2 multiplexing (1 frontend + up to 3 backend connections per
    /// frontend with stream multiplexing). Previous value was 2 for H1-only
    /// operation. Operators with topologies that fan out across more
    /// clusters per session can override via `slab_entries_per_connection`
    /// in the config (clamped to [2, 32]).
    pub const DEFAULT_SLAB_ENTRIES_PER_CONNECTION: u64 = 4;
    /// Lower bound for the runtime knob. Below 2 the slab cannot hold one
    /// frontend + one backend per session.
    pub const MIN_SLAB_ENTRIES_PER_CONNECTION: u64 = 2;
    /// Upper bound for the runtime knob. 32 caps memory blow-up from a
    /// runaway config; 32 backends per frontend covers any sane topology.
    pub const MAX_SLAB_ENTRIES_PER_CONNECTION: u64 = 32;

    /// Effective slab-entries-per-connection. Applies the [MIN, MAX] clamp
    /// and falls back to the default when the proto field is absent or 0.
    pub fn effective_slab_entries_per_connection(&self) -> u64 {
        let effective = match self.slab_entries_per_connection {
            Some(0) | None => Self::DEFAULT_SLAB_ENTRIES_PER_CONNECTION,
            Some(n) => n.clamp(
                Self::MIN_SLAB_ENTRIES_PER_CONNECTION,
                Self::MAX_SLAB_ENTRIES_PER_CONNECTION,
            ),
        };
        // POST: the effective value is always inside the documented clamp
        // window [MIN, MAX], regardless of the raw config input. The default
        // itself sits inside that window, so every branch satisfies the bound.
        debug_assert!(
            (Self::MIN_SLAB_ENTRIES_PER_CONNECTION..=Self::MAX_SLAB_ENTRIES_PER_CONNECTION)
                .contains(&effective),
            "effective slab entries per connection must stay within [MIN, MAX]"
        );
        effective
    }

    /// Size of the slab for the Session manager.
    ///
    /// With HTTP/2 multiplexing, each frontend session can have multiple backend
    /// connections (one per cluster), so we allocate
    /// [`Self::effective_slab_entries_per_connection`] entries per connection
    /// instead of the old H1-only multiplier of 2.
    pub fn slab_capacity(&self) -> u64 {
        let per_conn = self.effective_slab_entries_per_connection();
        let capacity = 10 + per_conn * self.max_connections;
        // POST: the slab always reserves the 10-entry base (listeners, command
        // channel, etc.) plus at least MIN entries per connection, so it can
        // never be smaller than the base. Strict `>` for any non-zero
        // max_connections since per_conn >= MIN >= 2.
        debug_assert!(
            capacity >= 10,
            "slab capacity must reserve the base entries"
        );
        debug_assert!(
            self.max_connections == 0 || capacity > 10,
            "a non-zero connection cap must reserve per-connection slab entries"
        );
        capacity
    }
}

/// reduce the config to the bare minimum needed by a worker
impl From<&Config> for ServerConfig {
    fn from(config: &Config) -> Self {
        let metrics = config.metrics.clone().map(|m| ServerMetricsConfig {
            address: m.address.to_string(),
            tagged_metrics: m.tagged_metrics,
            prefix: m.prefix,
            detail: Some(MetricDetail::from(m.detail) as i32),
        });
        let server_config = Self {
            max_connections: config.max_connections as u64,
            front_timeout: config.front_timeout,
            back_timeout: config.back_timeout,
            connect_timeout: config.connect_timeout,
            zombie_check_interval: config.zombie_check_interval,
            accept_queue_timeout: config.accept_queue_timeout,
            min_buffers: config.min_buffers,
            max_buffers: config.max_buffers,
            buffer_size: config.buffer_size,
            log_level: config.log_level.clone(),
            log_target: config.log_target.clone(),
            access_logs_target: config.access_logs_target.clone(),
            audit_logs_target: config.audit_logs_target.clone(),
            audit_logs_json_target: config.audit_logs_json_target.clone(),
            command_buffer_size: config.command_buffer_size,
            max_command_buffer_size: config.max_command_buffer_size,
            metrics,
            access_log_format: ProtobufAccessLogFormat::from(&config.access_logs_format) as i32,
            log_colored: config.log_colored,
            slab_entries_per_connection: config.slab_entries_per_connection,
            basic_auth_max_credential_bytes: config.basic_auth_max_credential_bytes,
            evict_on_queue_full: Some(config.evict_on_queue_full),
            max_connections_per_ip: Some(config.max_connections_per_ip),
            max_connections_per_subnet: Some(config.max_connections_per_subnet),
            subnet_ipv4_prefix: Some(config.subnet_ipv4_prefix),
            subnet_ipv6_prefix: Some(config.subnet_ipv6_prefix),
            retry_after: Some(config.retry_after),
            splice_pipe_capacity_bytes: config.splice_pipe_capacity_bytes,
            max_connection_attempts: Some(config.max_connection_attempts),
            listener_scm_batches: None,
            paused_listener_transfer: None,
            access_logs_colored: config.access_logs_colored,
            disable_cluster_metrics: Some(config.disable_cluster_metrics),
        };

        // POST: the worker-facing config preserves the buffer-pool invariant
        // (min <= max) and carries the sizing knobs through unchanged — a
        // worker derives its slab and buffer pool straight from these, so any
        // drift here would desynchronize the master's view from the worker's.
        debug_assert!(
            server_config.min_buffers <= server_config.max_buffers,
            "ServerConfig must preserve min_buffers <= max_buffers"
        );
        debug_assert_eq!(
            server_config.buffer_size, config.buffer_size,
            "ServerConfig buffer_size must mirror the source config"
        );
        debug_assert_eq!(
            server_config.max_connections, config.max_connections as u64,
            "ServerConfig max_connections must mirror the source config"
        );
        server_config
    }
}

#[cfg(test)]
mod tests {
    use toml::to_string;

    use super::*;

    /// `redirect = "silent_close"` parses, in any case, to
    /// `RedirectPolicy::SilentClose` (sozu-proxy/sozu#767); the hyphenated
    /// spelling is not an alias and is refused like any unknown policy.
    #[test]
    fn silent_close_redirect_policy_parses_case_insensitively() {
        for spelling in ["silent_close", "SILENT_CLOSE", "Silent_Close"] {
            assert_eq!(
                parse_redirect_policy(spelling).ok(),
                Some(RedirectPolicy::SilentClose),
                "{spelling} must parse to SilentClose"
            );
        }
        assert!(matches!(
            parse_redirect_policy("silent-close"),
            Err(ConfigError::InvalidRedirectPolicy(value)) if value == "silent-close"
        ));
    }

    /// A frontend of the file reaches the worker with the policy it names, for
    /// every policy: the page listed `found` and `permanent_redirect`, the
    /// worker answers 302 and 308 for them, and the file was refused.
    ///
    /// TO SEE THIS RED: remove the two arms from `parse_redirect_policy`.
    /// Measured: `redirect = "found" loads: InvalidRedirectPolicy("found")`.
    #[test]
    fn a_frontend_of_the_file_holds_every_redirect_policy() {
        for (value, extra, expected) in [
            ("forward", "", RedirectPolicy::Forward),
            ("permanent", "", RedirectPolicy::Permanent),
            ("found", "", RedirectPolicy::Found),
            ("Found", "", RedirectPolicy::Found),
            ("see_other", "", RedirectPolicy::SeeOther),
            ("temporary_redirect", "", RedirectPolicy::TemporaryRedirect),
            ("permanent_redirect", "", RedirectPolicy::PermanentRedirect),
            ("PERMANENT_REDIRECT", "", RedirectPolicy::PermanentRedirect),
            ("unauthorized", "", RedirectPolicy::Unauthorized),
            ("silent_close", "", RedirectPolicy::SilentClose),
            ("answer", "answer_status = 404", RedirectPolicy::Answer),
        ] {
            let config = build_toml(&format!(
                "[[listeners]]\nprotocol = \"http\"\naddress = \"127.0.0.1:8080\"\n\
                 [clusters.app]\nprotocol = \"http\"\nbackends = []\n\
                 [[clusters.app.frontends]]\naddress = \"127.0.0.1:8080\"\n\
                 hostname = \"app.test\"\nredirect = \"{value}\"\n{extra}"
            ))
            .unwrap_or_else(|error| panic!("redirect = \"{value}\" loads: {error:?}"));
            let sent: Vec<Option<i32>> = config
                .generate_config_messages()
                .expect("the messages of the configuration")
                .into_iter()
                .filter_map(|message| match message.content.request_type {
                    Some(
                        RequestType::AddHttpFrontend(front)
                        | RequestType::AddHttpFrontendWithSilentClose(front)
                        | RequestType::AddHttpFrontendWithAnswer(front)
                        | RequestType::AddHttpFrontendWithExtendedRedirect(front),
                    ) => Some(front.redirect),
                    _ => None,
                })
                .collect();
            assert_eq!(sent, [Some(expected as i32)], "redirect = \"{value}\"");
        }
        assert!(matches!(
            parse_redirect_policy("permanent-redirect"),
            Err(ConfigError::InvalidRedirectPolicy(value)) if value == "permanent-redirect"
        ));
    }

    #[test]
    fn http_frontend_debug_redacts_pem_material() {
        const CERTIFICATE_SECRET: &str = "HTTP_FRONTEND_CERTIFICATE_PEM_SECRET_SENTINEL";
        const CHAIN_SECRET: &str = "HTTP_FRONTEND_CHAIN_PEM_SECRET_SENTINEL";
        const KEY_SECRET: &str = "HTTP_FRONTEND_KEY_PEM_SECRET_SENTINEL";
        const HOSTNAME_SECRET: &str = "HTTP_FRONTEND_HOSTNAME_SECRET_SENTINEL";
        const PATH_SECRET: &str = "HTTP_FRONTEND_PATH_SECRET_SENTINEL";
        const METHOD_SECRET: &str = "HTTP_FRONTEND_METHOD_SECRET_SENTINEL";
        const TAG_KEY_SECRET: &str = "HTTP_FRONTEND_TAG_KEY_SECRET_SENTINEL";
        const TAG_SECRET: &str = "HTTP_FRONTEND_TAG_VALUE_SECRET_SENTINEL";
        const HEADER_KEY_SECRET: &str = "HTTP_FRONTEND_HEADER_KEY_SECRET_SENTINEL";
        const HEADER_SECRET: &str = "HTTP_FRONTEND_HEADER_VALUE_SECRET_SENTINEL";
        const REDIRECT_TEMPLATE_SECRET: &str = "HTTP_FRONTEND_REDIRECT_TEMPLATE_SECRET_SENTINEL";
        const REWRITE_HOST_SECRET: &str = "HTTP_FRONTEND_REWRITE_HOST_SECRET_SENTINEL";
        const REWRITE_PATH_SECRET: &str = "HTTP_FRONTEND_REWRITE_PATH_SECRET_SENTINEL";

        let long_value = |marker: &str| format!("{marker}{}", "x".repeat(4096));
        let certificate = long_value(CERTIFICATE_SECRET);
        let certificate_chain = long_value(CHAIN_SECRET);
        let key = long_value(KEY_SECRET);
        let hostname = long_value(HOSTNAME_SECRET);
        let path = long_value(PATH_SECRET);
        let method = long_value(METHOD_SECRET);
        let redirect_template = long_value(REDIRECT_TEMPLATE_SECRET);
        let rewrite_host = long_value(REWRITE_HOST_SECRET);
        let rewrite_path = long_value(REWRITE_PATH_SECRET);

        let frontend = HttpFrontendConfig {
            address: "127.0.0.1:8443".parse().unwrap(),
            hostname,
            path: PathRule::prefix(path),
            method: Some(method),
            certificate: Some(certificate),
            key: Some(key),
            certificate_chain: Some(vec![certificate_chain]),
            tls_versions: vec![TlsVersion::TlsV13],
            position: RulePosition::Tree,
            tags: Some(BTreeMap::from([(
                long_value(TAG_KEY_SECRET),
                long_value(TAG_SECRET),
            )])),
            redirect: None,
            redirect_scheme: None,
            redirect_template: Some(redirect_template),
            rewrite_host: Some(rewrite_host),
            rewrite_path: Some(rewrite_path),
            rewrite_port: None,
            required_auth: None,
            headers: vec![Header {
                position: HeaderPosition::Request as i32,
                key: long_value(HEADER_KEY_SECRET),
                val: long_value(HEADER_SECRET),
            }],
            hsts: None,
            header_predicates: Vec::new(),
            answer_status: None,
            priority: None,
            weighted_clusters: Vec::new(),
        };

        let output = format!("{frontend:?}");

        let secrets = [
            CERTIFICATE_SECRET,
            CHAIN_SECRET,
            KEY_SECRET,
            HOSTNAME_SECRET,
            PATH_SECRET,
            METHOD_SECRET,
            TAG_KEY_SECRET,
            TAG_SECRET,
            HEADER_KEY_SECRET,
            HEADER_SECRET,
            REDIRECT_TEMPLATE_SECRET,
            REWRITE_HOST_SECRET,
            REWRITE_PATH_SECRET,
        ];
        for secret in secrets {
            assert!(
                !output.contains(secret),
                "HttpFrontendConfig Debug leaked secret marker {secret}: {output}"
            );
        }
        let expected_metadata = [
            "address: 127.0.0.1:8443".to_owned(),
            format!("hostname_len: {}", long_value(HOSTNAME_SECRET).len()),
            format!("path_kind: {}", PathRule::prefix(String::new()).kind),
            format!("path_len: {}", long_value(PATH_SECRET).len()),
            format!("method_len: Some({})", long_value(METHOD_SECRET).len()),
            "certificate: Some(\"[redacted]\")".to_owned(),
            format!(
                "certificate_len: Some({})",
                long_value(CERTIFICATE_SECRET).len()
            ),
            "key: Some(\"[redacted]\")".to_owned(),
            format!("key_len: Some({})", long_value(KEY_SECRET).len()),
            "certificate_chain: Some(\"[redacted]\")".to_owned(),
            "certificate_chain_count: Some(1)".to_owned(),
            format!(
                "certificate_chain_len: Some({})",
                long_value(CHAIN_SECRET).len()
            ),
            "tls_versions_count: 1".to_owned(),
            "tags_count: 1".to_owned(),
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
            "headers_count: 1".to_owned(),
        ];
        for safe_metadata in expected_metadata {
            assert!(
                output.contains(&safe_metadata),
                "HttpFrontendConfig Debug omitted safe metadata {safe_metadata}: {output}"
            );
        }
        assert!(
            output.len() <= 1024,
            "HttpFrontendConfig Debug output is not bounded: {} bytes",
            output.len()
        );

        for (index, request) in frontend
            .generate_requests("safe-cluster-id")
            .into_iter()
            .enumerate()
        {
            let generated_output = format!("{request:?}");
            for secret in secrets {
                assert!(
                    !generated_output.contains(secret),
                    "generated frontend request {index} Debug leaked secret marker {secret}: {generated_output}"
                );
            }
            assert!(
                generated_output.len() <= 2048,
                "generated frontend request {index} Debug output is not bounded: {} bytes",
                generated_output.len()
            );
        }
    }

    #[test]
    fn hsts_to_proto_enabled_substitutes_default_max_age() {
        let cfg = FileHstsConfig {
            enabled: Some(true),
            max_age: None,
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        let proto = cfg.to_proto("test").expect("should validate");
        assert_eq!(proto.enabled, Some(true));
        assert_eq!(proto.max_age, Some(DEFAULT_HSTS_MAX_AGE));
    }

    #[test]
    fn hsts_to_proto_explicit_max_age_kept() {
        let cfg = FileHstsConfig {
            enabled: Some(true),
            max_age: Some(63_072_000),
            include_subdomains: Some(true),
            preload: Some(true),
            force_replace_backend: None,
        };
        let proto = cfg.to_proto("test").expect("should validate");
        assert_eq!(proto.max_age, Some(63_072_000));
        assert_eq!(proto.include_subdomains, Some(true));
        assert_eq!(proto.preload, Some(true));
    }

    #[test]
    fn hsts_to_proto_disabled_keeps_zero_intent() {
        // `enabled = false` means "explicit disable" — the materialiser
        // in `Frontend::new` won't append an edit, so the proto still
        // round-trips with `enabled = Some(false)`.
        let cfg = FileHstsConfig {
            enabled: Some(false),
            max_age: None,
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        let proto = cfg.to_proto("test").expect("should validate");
        assert_eq!(proto.enabled, Some(false));
    }

    #[test]
    fn hsts_to_proto_kill_switch_max_age_zero_allowed() {
        // RFC 6797 §11.4: `max-age=0` instructs the UA to "cease
        // regarding the host as a Known HSTS Host". Explicit operator
        // intent — must NOT warn or fail.
        let cfg = FileHstsConfig {
            enabled: Some(true),
            max_age: Some(0),
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        let proto = cfg.to_proto("test").expect("kill-switch must validate");
        assert_eq!(proto.max_age, Some(0));
    }

    #[test]
    fn hsts_to_proto_missing_enabled_errors() {
        let cfg = FileHstsConfig {
            enabled: None,
            max_age: Some(31_536_000),
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        match cfg.to_proto("test").unwrap_err() {
            ConfigError::HstsEnabledRequired(scope) => assert_eq!(scope, "test"),
            other => panic!("expected HstsEnabledRequired, got {other:?}"),
        }
    }

    #[test]
    fn hsts_rejected_on_http_listener() {
        // RFC 6797 §7.2: an `hsts` table on an HTTP listener must be
        // rejected at TOML config-load — `HttpListenerConfig` carries no
        // `hsts` field and silently dropping the operator's intent
        // would be a worse failure mode than a typed error.
        let mut listener = ListenerBuilder::new(
            SocketAddress::new_v4(127, 0, 0, 1, 8080),
            ListenerProtocol::Http,
        );
        listener.hsts = Some(FileHstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        });
        match listener.to_http(None).unwrap_err() {
            ConfigError::HstsOnPlainHttp(scope) => assert!(
                scope.contains("HTTP listener"),
                "expected scope to mention 'HTTP listener', got {scope:?}"
            ),
            other => panic!("expected HstsOnPlainHttp, got {other:?}"),
        }
    }

    /// Regression for sozu-proxy/sozu#1418: an H2 flood threshold of `0` set
    /// in the config file reached `HttpListenerConfig` untouched. From there
    /// `crates/proto/src/http.rs::get_h2_flood_config` handed it to
    /// `H2FloodDetector::new`, whose `check_flood` compares `count >
    /// threshold` — so the first counted RST_STREAM of every H2 connection
    /// tripped the detector and the listener answered `ENHANCE_YOUR_CALM` to
    /// every client. `UpdateHttpListener` already refused the same value
    /// (`validate_h2_flood_knobs_http`); the config-file path did not.
    #[test]
    fn h2_flood_threshold_zero_rejected_on_http_listener() {
        let mut listener = ListenerBuilder::new(
            SocketAddress::new_v4(127, 0, 0, 1, 8080),
            ListenerProtocol::Http,
        );
        listener.h2_max_rst_stream_per_window = Some(0);
        match listener.to_http(None).unwrap_err() {
            ConfigError::H2ThresholdBelowMinimum {
                key,
                value,
                minimum,
                ..
            } => {
                assert_eq!(key, "h2_max_rst_stream_per_window");
                assert_eq!(value, 0);
                assert_eq!(minimum, 1);
            }
            other => panic!("expected H2ThresholdBelowMinimum, got {other:?}"),
        }
    }

    /// The HTTPS listener path (`to_tls`) carries the same knobs and needs the
    /// same gate (sozu-proxy/sozu#1418). A lifetime cap is used here rather
    /// than a per-window one so the `u64` knobs are covered too.
    #[test]
    fn h2_flood_threshold_zero_rejected_on_https_listener() {
        let mut listener = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
        listener.h2_max_rst_stream_abusive_lifetime = Some(0);
        match listener.to_tls(None).unwrap_err() {
            ConfigError::H2ThresholdBelowMinimum {
                key,
                value,
                minimum,
                ..
            } => {
                assert_eq!(key, "h2_max_rst_stream_abusive_lifetime");
                assert_eq!(value, 0);
                assert_eq!(minimum, 1);
            }
            other => panic!("expected H2ThresholdBelowMinimum, got {other:?}"),
        }
    }

    /// `h2_stream_shrink_ratio` has a runtime floor of 2, not 1
    /// (`crates/proto/src/protocol/mux/h2.rs`'s `.max(2)`), and
    /// `validate_h2_flood_knobs_http` rejects `< 2` on the update path. The
    /// config-file path must agree (sozu-proxy/sozu#1418).
    #[test]
    fn h2_stream_shrink_ratio_below_two_rejected_on_http_listener() {
        let mut listener = ListenerBuilder::new(
            SocketAddress::new_v4(127, 0, 0, 1, 8080),
            ListenerProtocol::Http,
        );
        listener.h2_stream_shrink_ratio = Some(1);
        match listener.to_http(None).unwrap_err() {
            ConfigError::H2ThresholdBelowMinimum {
                key,
                value,
                minimum,
                ..
            } => {
                assert_eq!(key, "h2_stream_shrink_ratio");
                assert_eq!(value, 1);
                assert_eq!(minimum, 2);
            }
            other => panic!("expected H2ThresholdBelowMinimum, got {other:?}"),
        }
    }

    /// The read of late streams lasts no longer than the deadline it comes after, for both
    /// listeners. To SEE THIS RED: leave it out of `validate_h2_thresholds`, or `max(1)` or the
    /// 30 out of `h2_stream_read_grace_maximum`.
    #[test]
    fn h2_stream_read_grace_is_at_most_the_deadline_it_comes_after() {
        for (idle, maximum) in [(None, 30), (Some(10), 10), (Some(0), 1)] {
            for (grace, is_accepted) in [(0, true), (maximum, true), (maximum + 1, false)] {
                let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
                let mut http = ListenerBuilder::new_http(address);
                let mut https = ListenerBuilder::new_https(address);
                for listener in [&mut http, &mut https] {
                    listener.h2_stream_idle_timeout_seconds = idle;
                    listener.h2_stream_read_grace_seconds = Some(grace);
                }
                let http = http.to_http(None);
                let https = https.to_tls(None);
                let kept = http.as_ref().map(|http| http.h2_stream_read_grace_seconds);
                assert_eq!(kept.ok(), is_accepted.then_some(Some(grace)));
                let kept = https
                    .as_ref()
                    .map(|https| https.h2_stream_read_grace_seconds);
                assert_eq!(kept.ok(), is_accepted.then_some(Some(grace)));
                for error in [http.err(), https.err()].into_iter().flatten() {
                    let ConfigError::H2StreamReadGraceTooLong {
                        value,
                        maximum: at_most,
                        ..
                    } = error
                    else {
                        panic!("expected H2StreamReadGraceTooLong, got {error:?}")
                    };
                    assert_eq!((value, at_most), (grace, maximum), "{idle:?}");
                }
            }
        }
    }

    /// The boundary itself must load: every documented minimum is an accepted
    /// value, not a rejected one.
    #[test]
    fn h2_thresholds_at_their_minimum_accepted() {
        let mut listener = ListenerBuilder::new(
            SocketAddress::new_v4(127, 0, 0, 1, 8080),
            ListenerProtocol::Http,
        );
        listener.h2_max_rst_stream_per_window = Some(1);
        listener.h2_max_rst_stream_abusive_lifetime = Some(1);
        listener.h2_stream_shrink_ratio = Some(2);
        let config = listener
            .to_http(None)
            .expect("thresholds at their minimum must be accepted");
        assert_eq!(config.h2_max_rst_stream_per_window, Some(1));
        assert_eq!(config.h2_max_rst_stream_abusive_lifetime, Some(1));
        assert_eq!(config.h2_stream_shrink_ratio, Some(2));
    }

    #[test]
    fn hsts_rejected_on_http_frontend() {
        // A `FileClusterFrontendConfig` without a key+certificate pair
        // generates `RequestType::AddHttpFrontend` in
        // `HttpFrontendConfig::generate_requests`. RFC 6797 §7.2 forbids
        // HSTS on plaintext HTTP, so a `[clusters.<id>.frontends.hsts]`
        // table on a cert-less (HTTP-bound) frontend must be rejected at
        // TOML config-load.
        let frontend = FileClusterFrontendConfig {
            address: "127.0.0.1:8080".parse().unwrap(),
            hostname: Some("example.com".to_owned()),
            alpn: vec![],
            path: None,
            path_type: None,
            method: None,
            certificate: None,
            key: None,
            certificate_chain: None,
            tls_versions: vec![],
            position: RulePosition::Tree,
            tags: None,
            redirect: None,
            redirect_scheme: None,
            redirect_template: None,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            required_auth: None,
            headers: None,
            hsts: Some(FileHstsConfig {
                enabled: Some(true),
                max_age: Some(31_536_000),
                include_subdomains: None,
                preload: None,
                force_replace_backend: None,
            }),
            header_predicates: None,
            answer_status: None,
            priority: None,
            weighted_clusters: None,
        };
        match frontend.to_http_front("api").unwrap_err() {
            ConfigError::HstsOnPlainHttp(scope) => {
                assert!(
                    scope.contains("api") && scope.contains("example.com"),
                    "expected scope to mention 'api' and 'example.com', got {scope:?}"
                );
            }
            other => panic!("expected HstsOnPlainHttp, got {other:?}"),
        }
    }

    /// The HSTS policy every test below expects on the listener: the four
    /// keys the documentation writes, `force_replace_backend` left out.
    fn documented_listener_hsts() -> HstsConfig {
        HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: Some(true),
            preload: Some(false),
            force_replace_backend: None,
        }
    }

    /// Builds `toml_content` the way `Config::load_from_path` does, without
    /// the file and without resolving backend names.
    fn build_toml(toml_content: &str) -> Result<Config, ConfigError> {
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .without_backend_resolution()
            .into_config()
    }

    /// Loads `toml_content` from a file the way `Config::load_from_path`
    /// does, the header detection of `FileConfig::load_from_path` included,
    /// without resolving backend names. Returns the result and the path.
    fn build_file(toml_content: &str) -> (Result<Config, ConfigError>, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml_content).expect("write config");
        let path = path.to_str().expect("utf-8 path").to_owned();
        let result = FileConfig::load_from_path(&path).and_then(|file_config| {
            ConfigBuilder::new(file_config, &path)
                .without_backend_resolution()
                .into_config()
        });
        (result, path)
    }

    /// A bare `[hsts]` header after `[[listeners]]` opens a ROOT table, since a
    /// TOML table header ends the listener's own keys, and nothing reads a
    /// root `hsts`. The file is refused, whatever the shape of the root value,
    /// with an error that names `hsts`, the file, the type of the value and
    /// the keys it holds, and the places an `hsts` table belongs. Only a
    /// value a table header opened is said to hold the keys written after
    /// it. No value written under the key reaches the error, and the key list
    /// it writes is bounded.
    #[test]
    fn a_root_hsts_table_is_refused_naming_hsts() {
        // A value that must never be repeated by the error, which goes to
        // the logs: it stands for a credential or a private path.
        const SENTINEL: &str = "SENTINEL-VALUE-3f9c";
        let listener = "[[listeners]]\nprotocol = \"https\"\naddress = \"127.0.0.1:8443\"\n";
        let documented = "[hsts]\nenabled = true\nmax_age = 31536000\ninclude_subdomains = true\npreload = false\n";
        // (file, TOML type, keys, how the error describes the value, opened
        // by a table header). The keys are compared sorted: their order in
        // `RootHsts::keys` is the file's only because the workspace enables
        // the `toml` crate's `preserve_order` feature, which this test does
        // not hold.
        let cases: [(String, &str, &[&str], &str, bool); 12] = [
            (
                format!("{listener}\n{documented}"),
                "table",
                &["enabled", "include_subdomains", "max_age", "preload"],
                "a table holding ",
                true,
            ),
            (
                format!("hsts = {{ enabled = true }}\n{listener}"),
                "table",
                &["enabled"],
                "a table holding enabled,",
                false,
            ),
            (
                format!("\"hsts\" = {{ enabled = true }}\n{listener}"),
                "table",
                &["enabled"],
                "a table holding enabled,",
                false,
            ),
            (
                format!("hsts.enabled = true\n{listener}"),
                "table",
                &["enabled"],
                "a table holding enabled,",
                false,
            ),
            (
                format!("{listener}\n[hsts.sub]\nenabled = true\n"),
                "table",
                &["sub"],
                "a table holding sub,",
                true,
            ),
            (
                format!(
                    "{listener}\n[hsts]\nenabled = true\nclient_ca_certificates = [\"/etc/{SENTINEL}.pem\"]\n"
                ),
                "table",
                &["client_ca_certificates", "enabled"],
                "a table holding ",
                true,
            ),
            (
                format!(
                    "{listener}\n[[hsts]]\nenabled = true\n[[hsts]]\nenabled = false\nmax_age = 1\n"
                ),
                "array",
                &["enabled", "max_age"],
                "an array whose tables hold ",
                true,
            ),
            (
                format!("hsts = [ {{ enabled = true }} ]\n{listener}"),
                "array",
                &["enabled"],
                "an array whose tables hold enabled,",
                false,
            ),
            (
                format!("hsts = []\n{listener}"),
                "array",
                &[],
                "an array holding no table,",
                false,
            ),
            (
                format!("hsts = true\n{listener}"),
                "boolean",
                &[],
                "a boolean, not a table,",
                false,
            ),
            (
                format!("hsts = 1\n{listener}"),
                "integer",
                &[],
                "an integer, not a table,",
                false,
            ),
            (
                format!("hsts = \"{SENTINEL}\"\n{listener}"),
                "string",
                &[],
                "a string, not a table,",
                false,
            ),
        ];
        for (toml_content, expected_kind, expected_keys, description, header) in cases {
            let (result, file) = build_file(&toml_content);
            let error = result.expect_err("a root-level hsts key must be refused, not dropped");
            let message = error.to_string();
            match error {
                ConfigError::RootHstsTable { path, found } => {
                    assert_eq!(path, file, "{toml_content}");
                    assert_eq!(found.kind, expected_kind, "{toml_content}");
                    assert_eq!(found.opened_by_header, header, "{toml_content}");
                    let mut keys = found.keys;
                    keys.sort();
                    assert_eq!(keys, expected_keys, "{toml_content}");
                }
                other => panic!("expected RootHstsTable for {toml_content:?}, got {other:?}"),
            }
            for needle in [
                file.as_str(),
                "root-level `hsts` key, ",
                description,
                "`hsts = { enabled = true, max_age = 31536000 }`",
                "`[listeners.hsts]`",
                "`[clusters.<id>.frontends.hsts]`",
            ] {
                assert!(message.contains(needle), "{needle:?} not in {message}");
            }
            for key in expected_keys {
                assert!(message.contains(key), "{key:?} not in {message}");
            }
            assert!(!message.contains(SENTINEL), "a value leaked: {message}");
            if header {
                assert!(
                    message.contains("every key written after that header")
                        && message.contains("move every other key back into the listener"),
                    "{message}"
                );
            } else {
                assert!(
                    !message.contains("header") && !message.contains("written after"),
                    "a value no header opened is told about one: {message}"
                );
            }
            if !matches!(expected_kind, "table" | "array") {
                assert!(message.contains("HSTS is a table, and "), "{message}");
            }
        }

        // Deserialized without the file's text, the same header-opened table
        // gets the advice that holds for every spelling.
        let message = build_toml(&format!("{listener}\n{documented}"))
            .expect_err("a root-level hsts key must be refused")
            .to_string();
        assert!(!message.contains("header"), "{message}");

        // The key list is bounded and escaped: 16 names, then how many more,
        // and a quoted key's line break stays on the error's one line.
        let many: String = (0..20).map(|n| format!("k{n:02} = {n}\n")).collect();
        let message = build_toml(&format!("{listener}\n[hsts]\n{many}"))
            .expect_err("a root-level hsts key must be refused")
            .to_string();
        let shown = (0..20)
            .filter(|n| message.contains(&format!("k{n:02}")))
            .count();
        assert_eq!(shown, 16, "{message}");
        assert!(message.contains(" and 4 more"), "{message}");
        let long = "x".repeat(100);
        let message = build_toml(&format!(
            "{listener}\n[hsts]\n\"line\\nbreak\" = 1\n\"{long}\" = 2\n"
        ))
        .expect_err("a root-level hsts key must be refused")
        .to_string();
        assert!(!message.contains('\n'), "{message}");
        assert!(message.contains("line\\nbreak"), "{message}");
        assert!(
            message.contains(&format!("{}…", "x".repeat(64))) && !message.contains(&"x".repeat(65)),
            "{message}"
        );
    }

    /// The case that makes the silent drop a security bug: in the order of
    /// the shipped `crates/bin/config.toml`, the listener's mTLS and TLS keys come
    /// after the HSTS block, so a bare `[hsts]` takes `client_auth` and
    /// `tls_versions` away from the listener. The refusal names them; the
    /// same keys without the header stay on the listener and load.
    #[test]
    fn a_root_hsts_table_holding_client_auth_is_refused() {
        let ca = format!(
            "{}/../lib/assets/mtls/ca-cert.pem",
            env!("CARGO_MANIFEST_DIR")
        );
        let listener_keys = format!(
            "client_auth = \"required\"\nclient_ca_certificates = [\"{ca}\"]\ntls_versions = [\"TLS_V13\"]\n"
        );
        let swallowed = format!(
            "[[listeners]]\nprotocol = \"https\"\naddress = \"127.0.0.1:8443\"\n\
             [hsts]\nenabled = true\n{listener_keys}"
        );

        // The TOML rule itself: these keys are not the listener's.
        let file_config: FileConfig = toml::from_str(&swallowed).expect("valid TOML");
        let parsed = &file_config.listeners.as_ref().expect("one listener")[0];
        assert!(parsed.client_auth.is_none() && parsed.tls_versions.is_none());
        // Sorted: the file order of `RootHsts::keys` comes from the `toml`
        // crate's `preserve_order` feature, which this test does not hold.
        let found = file_config.root_hsts.as_ref().expect("a root hsts");
        let mut keys = found.keys.to_owned();
        keys.sort();
        assert_eq!(
            (found.kind, keys.as_slice()),
            (
                "table",
                &[
                    "client_auth".to_owned(),
                    "client_ca_certificates".to_owned(),
                    "enabled".to_owned(),
                    "tls_versions".to_owned(),
                ][..]
            )
        );

        let message = build_toml(&swallowed)
            .expect_err("a listener that lost client_auth must not load")
            .to_string();
        assert!(
            message.contains("`hsts`")
                && message.contains("client_auth")
                && message.contains("tls_versions"),
            "{message}"
        );

        // Positive space: the same keys inside the listener load and apply.
        let config = build_toml(&format!(
            "[[listeners]]\nprotocol = \"https\"\naddress = \"127.0.0.1:8443\"\n{listener_keys}"
        ))
        .expect("the mTLS keys inside the listener must load");
        let listener = &config.https_listeners[0];
        assert_eq!(
            listener.client_auth,
            Some(ClientAuthMode::ClientAuthRequired as i32)
        );
        assert_eq!(listener.versions, vec![TlsVersion::TlsV13 as i32]);
        assert_eq!(listener.hsts, None);
    }

    /// Both spellings the documentation gives put the policy on the
    /// listener, and keep the listener keys written before or after them.
    #[test]
    fn listener_hsts_inline_or_after_the_last_key_reaches_the_listener() {
        let ca = format!(
            "{}/../lib/assets/mtls/ca-cert.pem",
            env!("CARGO_MANIFEST_DIR")
        );
        let mtls = format!("client_auth = \"required\"\nclient_ca_certificates = [\"{ca}\"]\n");
        let listener = "[[listeners]]\nprotocol = \"https\"\naddress = \"127.0.0.1:8443\"\n";
        for toml_content in [
            format!(
                "{listener}hsts = {{ enabled = true, max_age = 31536000, include_subdomains = true, preload = false }}\n{mtls}"
            ),
            format!(
                "{listener}{mtls}\n[listeners.hsts]\nenabled = true\nmax_age = 31536000\ninclude_subdomains = true\npreload = false\n"
            ),
        ] {
            let file_config: FileConfig = toml::from_str(&toml_content).expect("valid TOML");
            assert_eq!(file_config.root_hsts, None, "{toml_content}");
            assert_eq!(
                file_config.listeners.as_ref().expect("one listener")[0]
                    .hsts
                    .as_ref()
                    .and_then(|hsts| hsts.enabled),
                Some(true),
                "{toml_content}"
            );
            let config = build_toml(&toml_content).expect("a listener hsts must load");
            let built = &config.https_listeners[0];
            assert_eq!(
                built.hsts,
                Some(documented_listener_hsts()),
                "{toml_content}"
            );
            assert_eq!(
                built.client_auth,
                Some(ClientAuthMode::ClientAuthRequired as i32),
                "{toml_content}"
            );
        }
    }

    /// The first TOML examples of these sections of `doc/configure.md` load
    /// as they are printed, but for the files they name, which this test
    /// writes and points them at.
    ///
    /// To SEE THIS RED: remove `protocol = "http"` from the first example of
    /// "PROXY Protocol". The file is refused: its listener has no protocol.
    #[test]
    fn the_documented_configuration_examples_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = dir.path().to_str().expect("utf-8 path");
        let copy = |asset: &str, name: &str| {
            std::fs::copy(format!("../lib/assets/{asset}"), dir.path().join(name))
                .unwrap_or_else(|error| panic!("copy {asset} to {name}: {error}"));
        };
        copy("certificate.pem", "certificate.pem");
        copy("certificate_chain.pem", "chain.pem");
        copy("key.pem", "private-key.pem");
        copy("certificate.pem", "example.com.pem");
        copy("key.pem", "example.com.key");
        for name in ["my-404-answer.http", "my-503-answer.http"] {
            std::fs::write(dir.path().join(name), name).expect("write an answer page");
        }

        for (heading, examples) in [
            ("#### Options specific to HTTP and HTTPS listeners", 2),
            ("##### Certificates", 2),
            ("### Clusters", 1),
            ("## PROXY Protocol", 4),
        ] {
            let blocks = configure_md_toml_blocks(heading);
            assert!(blocks.len() >= examples, "{heading}: {} left", blocks.len());
            for block in &blocks[..examples] {
                let block = block.replace("/path/to", files);
                let table: toml::Table = toml::from_str(&block)
                    .unwrap_or_else(|error| panic!("{block}\nmust be valid TOML: {error}"));
                let config = build_file(&block)
                    .0
                    .unwrap_or_else(|error| panic!("{block}\nmust load, got {error}"));
                let clusters = table.get("clusters").map_or(0, |clusters| {
                    clusters.as_table().expect("a table of clusters").len()
                });
                assert_eq!(config.clusters.len(), clusters, "{block}");
                assert!(
                    clusters + config.http_listeners.len() + config.https_listeners.len() > 0,
                    "{block}\nconfigures nothing"
                );
            }
        }
    }

    /// The ```toml blocks of the `heading` section of `doc/configure.md`, read
    /// from the file, up to the next heading of the same or a higher level.
    fn configure_md_toml_blocks(heading: &str) -> Vec<String> {
        const CONFIGURE_MD: &str = include_str!("../../../doc/configure.md");
        let level = heading.chars().take_while(|&c| c == '#').count();
        let mut lines = CONFIGURE_MD.lines().skip_while(|&line| line != heading);
        assert_eq!(
            lines.next(),
            Some(heading),
            "not a heading of doc/configure.md"
        );
        let (mut blocks, mut block, mut fenced) = (Vec::new(), None::<String>, false);
        for line in lines {
            if line.starts_with("```") {
                if fenced {
                    blocks.extend(block.take());
                } else if line == "```toml" {
                    block = Some(String::new());
                }
                fenced = !fenced;
            } else if let Some(block) = block.as_mut() {
                block.push_str(line);
                block.push('\n');
            } else if !fenced {
                let hashes = line.chars().take_while(|&c| c == '#').count();
                if (1..=level).contains(&hashes) && line[hashes..].starts_with(' ') {
                    break;
                }
            }
        }
        blocks
    }

    /// Every TOML example of the two HSTS sections of `doc/configure.md`,
    /// read from the file: none writes a root-level `hsts`, and each listener
    /// example (the inline form, the `[listeners.hsts]` sub-table, and the
    /// redirect section's listener default) loads with its policy on the
    /// listener. An example edited back into a bare `[hsts]` header after
    /// `[[listeners]]` fails here.
    #[test]
    fn the_documented_listener_hsts_snippets_load() {
        let mut listener_examples = 0;
        for heading in [
            "#### HSTS — HTTP Strict Transport Security (RFC 6797)",
            "### HSTS for the HTTPS counterpart of an automatic redirect",
        ] {
            let blocks = configure_md_toml_blocks(heading);
            assert!(!blocks.is_empty(), "no TOML example under {heading:?}");
            for block in blocks {
                let table: toml::Table = toml::from_str(&block)
                    .unwrap_or_else(|error| panic!("{block}\nmust be valid TOML: {error}"));
                assert!(
                    !table.contains_key("hsts"),
                    "{block}\nwrites a root-level hsts"
                );
                if table.len() != 1 || !table.contains_key("listeners") {
                    continue;
                }
                let config = build_toml(&block)
                    .unwrap_or_else(|error| panic!("{block}\nmust load, got {error}"));
                let hsts = config.https_listeners[0]
                    .hsts
                    .as_ref()
                    .unwrap_or_else(|| panic!("{block}\nmust put HSTS on its listener"));
                assert_eq!(
                    (hsts.enabled, hsts.max_age, hsts.include_subdomains),
                    (Some(true), Some(31_536_000), Some(true)),
                    "{block}"
                );
                listener_examples += 1;
            }
        }
        assert_eq!(
            listener_examples, 3,
            "the inline, sub-table and redirect examples"
        );
    }

    /// The example of the section on custom answers loads as it is written,
    /// with its template files: the listener has its three pages, two read
    /// from a file and one given in place, and the cluster has its own.
    ///
    /// TO SEE THIS RED: write `[listeners.https.answers]` in place of the
    /// `[[listeners]]` entry and its `[listeners.answers]`, as the page did.
    /// Measured: `invalid type: map, expected a sequence`.
    #[test]
    fn the_documented_answers_example_loads() {
        let directory = tempfile::tempdir().expect("tempdir");
        for name in ["401", "404", "MyCluster.503"] {
            std::fs::write(directory.path().join(format!("{name}.http")), name)
                .expect("write the template");
        }
        let blocks = configure_md_toml_blocks("## Custom HTTP answer templates");
        let [example] = blocks.as_slice() else {
            panic!("one TOML example is expected, got {blocks:?}");
        };
        let templates = directory.path().to_str().expect("utf-8 path");
        let example = example.replace("/etc/sozu/templates", templates);
        let config = build_toml(&format!(
            "{example}\n[clusters.MyCluster]\nprotocol = \"http\"\nfrontends = []\nbackends = []\n"
        ))
        .unwrap_or_else(|error| panic!("{example}\nmust load: {error}"));

        let listener = &config.https_listeners[0].answers;
        assert_eq!(listener["401"], "401");
        assert_eq!(listener["404"], "404");
        assert!(
            listener["503"].starts_with("HTTP/1.1 503 ") && listener["503"].ends_with("busy"),
            "{listener:?}"
        );
        let ClusterConfig::Http(cluster) = &config.clusters["MyCluster"] else {
            panic!("MyCluster is an HTTP cluster");
        };
        assert_eq!(cluster.answers["503"], "MyCluster.503");
    }

    /// The example of the section on HTTPS listeners loads as it is written,
    /// with its certificate files: two listeners, and one frontend on each.
    /// Without the certificate, the error names the frontend and the two keys.
    ///
    /// TO SEE THIS RED: remove the certificate from the example, as the page
    /// had it. Measured: `must load: the frontend subdomain.domain.tld on the
    /// HTTPS listener [::]:443 has no certificate`. For the error, return
    /// `WrongFrontendProtocol` from `ConfigBuilder::populate_clusters`:
    /// `got: Can not set this frontend on a Https listener`.
    #[test]
    fn the_documented_https_listener_example_loads() {
        let blocks =
            configure_md_toml_blocks("### HTTPS listener pairing — frontends and cluster protocol");
        let [example] = blocks.as_slice() else {
            panic!("one TOML example is expected, got {blocks:?}");
        };
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../lib/assets");
        let example = example.replace("/etc/sozu/certificates/subdomain.domain.tld", assets);

        let config =
            build_toml(&example).unwrap_or_else(|error| panic!("{example}\nmust load: {error}"));

        assert_eq!(config.http_listeners.len(), 1);
        assert_eq!(config.https_listeners.len(), 1);
        let ClusterConfig::Http(cluster) = &config.clusters["example"] else {
            panic!("the example is an HTTP cluster");
        };
        let ports: Vec<(u16, bool)> = cluster
            .frontends
            .iter()
            .map(|front| (front.address.port(), front.certificate.is_some()))
            .collect();
        assert_eq!(ports, [(80, false), (443, true)]);

        let bare: String = example
            .lines()
            .filter(|line| !line.contains("certificate") && !line.starts_with("key"))
            .flat_map(|line| [line, "\n"])
            .collect();
        let error = build_toml(&bare).expect_err("a frontend without a certificate");
        for part in [
            "subdomain.domain.tld",
            "[::]:443",
            "`certificate` and `key`",
        ] {
            assert!(
                error.to_string().contains(part),
                "the error says {part}, got: {error}"
            );
        }
    }

    /// The three configuration files the repository ships carry no root
    /// `hsts` and still load, and the commented listener HSTS example of
    /// `crates/bin/config.toml`, uncommented where it stands, puts the policy on its
    /// listener without taking the listener keys written after it.
    #[test]
    fn the_shipped_configuration_files_load_and_their_hsts_example_works() {
        let load = |path: &str| {
            let file_config = FileConfig::load_from_path(path)
                .unwrap_or_else(|error| panic!("{path} must parse: {error}"));
            assert_eq!(file_config.root_hsts, None, "{path}");
            ConfigBuilder::new(file_config, path)
                .without_backend_resolution()
                .into_config()
                .unwrap_or_else(|error| panic!("{path} must load: {error}"))
        };
        // Paths inside these files are relative to this crate's directory,
        // the working directory of its tests.
        for path in [
            "../bin/config.toml",
            "../../os-build/config.toml",
            "assets/config.toml",
        ] {
            load(path);
        }

        let shipped =
            std::fs::read_to_string("../bin/config.toml").expect("read crates/bin/config.toml");
        let commented = "# hsts = { enabled = true,";
        assert_eq!(
            shipped.matches(commented).count(),
            1,
            "crates/bin/config.toml must carry its commented listener HSTS example once"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            shipped.replace(commented, "hsts = { enabled = true,"),
        )
        .expect("write the uncommented copy");
        let config = load(path.to_str().expect("utf-8 path"));
        let listener = config
            .https_listeners
            .iter()
            .find(|listener| listener.hsts.is_some())
            .expect("the uncommented example must reach an HTTPS listener");
        assert_eq!(
            listener.hsts,
            Some(HstsConfig {
                force_replace_backend: Some(false),
                ..documented_listener_hsts()
            })
        );
        assert_eq!(
            listener.versions,
            vec![TlsVersion::TlsV12 as i32, TlsVersion::TlsV13 as i32],
            "the listener keeps the tls_versions written after the example"
        );
        assert!(
            !listener.cipher_list.is_empty(),
            "the listener keeps the cipher_list written after the example"
        );
    }

    /// `path_type = "REGEX_PATH"` (sozu-proxy/sozu#1909) parses to the
    /// path-only regex kind, distinct from `"REGEX"`, and a spelling the
    /// enum does not know is still refused.
    #[test]
    fn path_type_regex_path_parses_to_the_path_only_regex_kind() {
        let parse = |path_type: &str| {
            toml::from_str::<FileClusterFrontendConfig>(&format!(
                "address = \"127.0.0.1:8080\"\n\
                 hostname = \"example.com\"\n\
                 path = \"^/api/v2$\"\n\
                 path_type = \"{path_type}\"\n"
            ))
        };
        let frontend = parse("REGEX_PATH").expect("REGEX_PATH must parse");
        assert_eq!(frontend.path_type, Some(PathRuleType::RegexPath));
        let http = frontend
            .to_http_front("api")
            .expect("a REGEX_PATH frontend must convert");
        assert_eq!(http.path, PathRule::regex_path("^/api/v2$"));
        assert_eq!(
            crate::proto::command::PathRuleKind::try_from(http.path.kind),
            Ok(crate::proto::command::PathRuleKind::RegexPath)
        );
        assert_ne!(
            http.path,
            PathRule::regex("^/api/v2$"),
            "REGEX_PATH must not collapse into REGEX"
        );

        let regex = parse("REGEX").expect("REGEX must still parse");
        assert_eq!(regex.path_type, Some(PathRuleType::Regex));
        assert!(
            parse("PATH_REGEX").is_err(),
            "an unknown path_type is refused"
        );
    }

    /// `path_type = "EQUALS_PATH"` parses to the path-only equals kind,
    /// distinct from `"EQUALS"`, which still parses to its own.
    ///
    /// To SEE THIS RED: map `PathRuleType::EqualsPath` to `PathRule::equals`
    /// in `FileClusterFrontendConfig::to_http_front`.
    #[test]
    fn path_type_equals_path_parses_to_the_path_only_equals_kind() {
        let parse = |path_type: &str| {
            toml::from_str::<FileClusterFrontendConfig>(&format!(
                "address = \"127.0.0.1:8080\"\n\
                 hostname = \"example.com\"\n\
                 path = \"/admin\"\n\
                 path_type = \"{path_type}\"\n"
            ))
        };
        let frontend = parse("EQUALS_PATH").expect("EQUALS_PATH must parse");
        assert_eq!(frontend.path_type, Some(PathRuleType::EqualsPath));
        let http = frontend
            .to_http_front("admin")
            .expect("an EQUALS_PATH frontend must convert");
        assert_eq!(http.path, PathRule::equals_path("/admin"));
        assert_eq!(
            crate::proto::command::PathRuleKind::try_from(http.path.kind),
            Ok(crate::proto::command::PathRuleKind::EqualsPath)
        );
        assert_ne!(
            http.path,
            PathRule::equals("/admin"),
            "EQUALS_PATH must not collapse into EQUALS"
        );

        let equals = parse("EQUALS").expect("EQUALS must still parse");
        assert_eq!(equals.path_type, Some(PathRuleType::Equals));
        assert_eq!(
            equals
                .to_http_front("admin")
                .expect("an EQUALS frontend must convert")
                .path,
            PathRule::equals("/admin")
        );
        assert!(
            parse("PATH_EQUALS").is_err(),
            "an unknown path_type is refused"
        );
    }

    /// An `EQUALS_PATH` frontend whose `path` holds a `?` refuses the
    /// configuration: it could never match, and at boot the main process
    /// skips a frontend it refuses and starts without it, so the path the
    /// frontend was written to guard would be served. `EQUALS`, which
    /// compares the query too, keeps such a value.
    ///
    /// To SEE THIS RED: drop the `is_matchable_equals_path` test from the
    /// `PathRuleType::EqualsPath` arm of
    /// `FileClusterFrontendConfig::to_http_front`.
    #[test]
    fn path_type_equals_path_with_a_query_refuses_the_frontend() {
        let frontend = |path: &str, path_type: &str| {
            toml::from_str::<FileClusterFrontendConfig>(&format!(
                "address = \"127.0.0.1:8080\"\n\
                 hostname = \"example.com\"\n\
                 path = \"{path}\"\n\
                 path_type = \"{path_type}\"\n\
                 redirect = \"unauthorized\"\n"
            ))
            .expect("the frontend must parse")
            .to_http_front("guard")
        };

        for path in ["/admin?x=1", "/admin?", "?"] {
            match frontend(path, "EQUALS_PATH") {
                Err(ConfigError::InvalidPathRule {
                    frontend: named,
                    reason,
                }) => {
                    assert_eq!(reason, EQUALS_PATH_HOLDS_A_QUERY, "{path}");
                    assert_eq!(named, "frontend guard/example.com", "{path}");
                }
                other => panic!("{path}: expected InvalidPathRule, got {other:?}"),
            }
        }

        assert_eq!(
            frontend("/admin", "EQUALS_PATH")
                .expect("a path without a query must convert")
                .path,
            PathRule::equals_path("/admin")
        );
        assert_eq!(
            frontend("/admin?x=1", "EQUALS")
                .expect("an EQUALS value may hold its query")
                .path,
            PathRule::equals("/admin?x=1")
        );
        assert!(PathRule::is_matchable_equals_path("/admin"));
        assert!(!PathRule::is_matchable_equals_path("/admin?"));
    }

    #[test]
    fn serialize() {
        let http = ListenerBuilder::new(
            SocketAddress::new_v4(127, 0, 0, 1, 8080),
            ListenerProtocol::Http,
        )
        .with_answer_404_path(Some("404.html"))
        .to_owned();
        println!("http: {:?}", to_string(&http));

        let https = ListenerBuilder::new(
            SocketAddress::new_v4(127, 0, 0, 1, 8443),
            ListenerProtocol::Https,
        )
        .with_answer_404_path(Some("404.html"))
        .to_owned();
        println!("https: {:?}", to_string(&https));

        let listeners = vec![http, https];
        let config = FileConfig {
            command_socket: Some(String::from("./command_folder/sock")),
            worker_count: Some(2),
            worker_automatic_restart: Some(true),
            max_connections: Some(500),
            min_buffers: Some(1),
            max_buffers: Some(500),
            buffer_size: Some(16393),
            metrics: Some(MetricsConfig {
                address: "127.0.0.1:8125".parse().unwrap(),
                tagged_metrics: false,
                prefix: Some(String::from("sozu-metrics")),
                detail: MetricDetailLevel::default(),
            }),
            listeners: Some(listeners),
            ..Default::default()
        };

        println!("config: {:?}", to_string(&config));
        let encoded = to_string(&config).unwrap();
        println!("conf:\n{encoded}");
    }

    #[test]
    fn parse() {
        let path = "assets/config.toml";
        let config = Config::load_from_path(path).unwrap_or_else(|load_error| {
            panic!("Cannot load config from path {path}: {load_error:?}")
        });
        println!("config: {config:#?}");
        //panic!();
    }

    #[test]
    fn multiple_listeners_preserve_per_address_expect_proxy() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "172.16.20.1:80"
            expect_proxy = true

            [[listeners]]
            protocol = "http"
            address = "10.22.0.1:80"
            expect_proxy = false

            [[listeners]]
            protocol = "https"
            address = "192.168.1.1:443"
            expect_proxy = true

            [[listeners]]
            protocol = "https"
            address = "192.168.2.1:443"
            expect_proxy = false
        "#;

        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");

        let listeners = file_config.listeners.as_ref().expect("No listeners found");
        assert_eq!(listeners.len(), 4);

        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("Could not build config");

        assert_eq!(config.http_listeners.len(), 2);
        assert_eq!(config.https_listeners.len(), 2);

        // HTTP listeners
        let http_proxy = config
            .http_listeners
            .iter()
            .find(|l| SocketAddr::from(l.address) == "172.16.20.1:80".parse().unwrap())
            .expect("Listener on 172.16.20.1:80 not found");
        let http_direct = config
            .http_listeners
            .iter()
            .find(|l| SocketAddr::from(l.address) == "10.22.0.1:80".parse().unwrap())
            .expect("Listener on 10.22.0.1:80 not found");

        assert!(http_proxy.expect_proxy);
        assert!(!http_direct.expect_proxy);

        // HTTPS listeners
        let https_proxy = config
            .https_listeners
            .iter()
            .find(|l| SocketAddr::from(l.address) == "192.168.1.1:443".parse().unwrap())
            .expect("Listener on 192.168.1.1:443 not found");
        let https_direct = config
            .https_listeners
            .iter()
            .find(|l| SocketAddr::from(l.address) == "192.168.2.1:443".parse().unwrap())
            .expect("Listener on 192.168.2.1:443 not found");

        assert!(https_proxy.expect_proxy);
        assert!(!https_direct.expect_proxy);
    }

    /// sozu-proxy/sozu#1911: `h2c_prior_knowledge` reaches the HTTP listener
    /// from TOML, and a listener that does not name the key carries none on
    /// the wire — exactly what it serialized to before the key existed.
    #[test]
    fn h2c_prior_knowledge_is_parsed_from_toml_and_absent_when_unset() {
        let toml_content = r#"
            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"
            h2c_prior_knowledge = true

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8081"
            h2c_prior_knowledge = false

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8082"
        "#;

        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("Could not build config");

        let knob = |address: &str| {
            config
                .http_listeners
                .iter()
                .find(|l| SocketAddr::from(l.address) == address.parse().unwrap())
                .unwrap_or_else(|| panic!("listener on {address} not found"))
                .h2c_prior_knowledge
        };
        assert_eq!(knob("127.0.0.1:8080"), Some(true));
        assert_eq!(knob("127.0.0.1:8081"), Some(false));
        assert_eq!(knob("127.0.0.1:8082"), None);
    }

    /// sozu-proxy/sozu#1982: `drain_timeout_seconds` reaches TCP and HTTP
    /// listeners from TOML, and a listener that does not name the key carries
    /// none on the wire, exactly what it serialized to before the key existed.
    #[test]
    fn drain_timeout_seconds_is_parsed_from_toml_and_absent_when_unset() {
        let toml_content = r#"
            [[listeners]]
            protocol = "tcp"
            address = "127.0.0.1:9000"
            drain_timeout_seconds = 300

            [[listeners]]
            protocol = "tcp"
            address = "127.0.0.1:9001"

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"
            drain_timeout_seconds = 30

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8081"
            drain_timeout_seconds = 0

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8082"
        "#;

        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("Could not build config");

        let tcp = |address: &str| {
            config
                .tcp_listeners
                .iter()
                .find(|l| SocketAddr::from(l.address) == address.parse().unwrap())
                .unwrap_or_else(|| panic!("listener on {address} not found"))
                .drain_timeout_seconds
        };
        let http = |address: &str| {
            config
                .http_listeners
                .iter()
                .find(|l| SocketAddr::from(l.address) == address.parse().unwrap())
                .unwrap_or_else(|| panic!("listener on {address} not found"))
                .drain_timeout_seconds
        };
        assert_eq!(tcp("127.0.0.1:9000"), Some(300));
        assert_eq!(tcp("127.0.0.1:9001"), None);
        assert_eq!(http("127.0.0.1:8080"), Some(30));
        assert_eq!(http("127.0.0.1:8081"), Some(0));
        assert_eq!(http("127.0.0.1:8082"), None);
    }

    /// The HTTPS listener carries the key too (its WebSocket sessions drain).
    #[test]
    fn drain_timeout_seconds_reaches_an_https_listener() {
        let address: SocketAddr = "127.0.0.1:8443".parse().unwrap();
        let with = ListenerBuilder::new_https(address.into())
            .with_drain_timeout_seconds(Some(45))
            .to_tls(None)
            .expect("an HTTPS listener with a drain builds");
        assert_eq!(with.drain_timeout_seconds, Some(45));
        let without = ListenerBuilder::new_https(address.into())
            .to_tls(None)
            .expect("an HTTPS listener without a drain builds");
        assert_eq!(without.drain_timeout_seconds, None);
    }

    /// A soft stop closes UDP flows at once and `UdpListenerConfig` has no
    /// field for a drain: a nonzero value is refused rather than dropped,
    /// `0` (no drain) is accepted.
    #[test]
    fn drain_timeout_seconds_is_refused_on_a_udp_listener() {
        let address: SocketAddr = "127.0.0.1:5353".parse().unwrap();
        let error = ListenerBuilder::new_udp(address.into())
            .with_drain_timeout_seconds(Some(5))
            .to_udp(None)
            .expect_err("a UDP listener cannot drain");
        assert!(
            matches!(&error, ConfigError::DrainTimeoutOnUdp(listener) if listener == "127.0.0.1:5353"),
            "{error:?}"
        );
        ListenerBuilder::new_udp(address.into())
            .with_drain_timeout_seconds(Some(0))
            .to_udp(None)
            .expect("drain_timeout_seconds = 0 is no drain, accepted everywhere");
    }

    /// `proxy_protocol_trusted_sources` reaches TCP, HTTP and HTTPS listeners
    /// from TOML as it is written, and a listener that does not name the key
    /// carries an empty list: any peer may send the header, as before the
    /// key existed.
    #[test]
    fn proxy_protocol_trusted_sources_is_parsed_from_toml_and_empty_when_unset() {
        let toml_content = r#"
            [[listeners]]
            protocol = "tcp"
            address = "127.0.0.1:9000"
            expect_proxy = true
            proxy_protocol_trusted_sources = ["192.0.2.7", "10.0.0.0/8"]

            [[listeners]]
            protocol = "tcp"
            address = "127.0.0.1:9001"
            expect_proxy = true

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"
            expect_proxy = true
            proxy_protocol_trusted_sources = ["fd00::/8"]

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8081"
            proxy_protocol_trusted_sources = []

            [[listeners]]
            protocol = "https"
            address = "127.0.0.1:8443"
            expect_proxy = true
            proxy_protocol_trusted_sources = ["127.0.0.1"]
        "#;

        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("Could not build config");

        let at = |address: &str| -> SocketAddr { address.parse().unwrap() };
        let tcp = |address: &str| {
            config
                .tcp_listeners
                .iter()
                .find(|l| SocketAddr::from(l.address) == at(address))
                .unwrap_or_else(|| panic!("listener on {address} not found"))
                .proxy_protocol_trusted_sources
                .to_owned()
        };
        let http = |address: &str| {
            config
                .http_listeners
                .iter()
                .find(|l| SocketAddr::from(l.address) == at(address))
                .unwrap_or_else(|| panic!("listener on {address} not found"))
                .proxy_protocol_trusted_sources
                .to_owned()
        };
        assert_eq!(tcp("127.0.0.1:9000"), ["192.0.2.7", "10.0.0.0/8"]);
        assert!(tcp("127.0.0.1:9001").is_empty());
        assert_eq!(http("127.0.0.1:8080"), ["fd00::/8"]);
        assert!(
            http("127.0.0.1:8081").is_empty(),
            "an empty list names nobody, so it needs no expect_proxy"
        );
        assert_eq!(
            config.https_listeners[0].proxy_protocol_trusted_sources,
            ["127.0.0.1"]
        );
    }

    /// One entry that does not parse refuses the listener, and the error
    /// names the listener and the entry: a list read leniently would trust
    /// someone its author did not name, or nobody.
    ///
    /// TO SEE THIS RED: make
    /// `ListenerBuilder::validated_proxy_protocol_trusted_sources` return the
    /// list without parsing it. Each of the three builders then accepts
    /// `10.1.2.3/8`.
    #[test]
    fn proxy_protocol_trusted_sources_with_a_bad_entry_refuses_the_listener() {
        let address: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let sources = Some(vec!["192.0.2.7".to_owned(), "10.1.2.3/8".to_owned()]);
        let builder = |mut builder: ListenerBuilder| {
            builder
                .with_expect_proxy(true)
                .with_proxy_protocol_trusted_sources(sources.to_owned());
            builder
        };
        let errors = [
            builder(ListenerBuilder::new_http(address.into()))
                .to_http(None)
                .expect_err("an HTTP listener with a bad entry must not build"),
            builder(ListenerBuilder::new_https(address.into()))
                .to_tls(None)
                .expect_err("an HTTPS listener with a bad entry must not build"),
            builder(ListenerBuilder::new_tcp(address.into()))
                .to_tcp(None)
                .expect_err("a TCP listener with a bad entry must not build"),
        ];
        for error in errors {
            assert!(
                matches!(
                    &error,
                    ConfigError::ProxyProtocolTrustedSources {
                        address: listener,
                        error: TrustedSourceError::HostBitsSet { entry, prefix: 8, .. },
                    } if *listener == address && entry == "10.1.2.3/8"
                ),
                "{error:?}"
            );
            let text = error.to_string();
            assert!(
                text.contains("127.0.0.1:8080") && text.contains("10.0.0.0/8"),
                "the message must name the listener and the spelling to use: {text}"
            );
        }
    }

    /// A list that names someone on a listener that reads no PROXY protocol
    /// header would restrict nothing its author expects: it is refused, on
    /// each of the three listener kinds.
    ///
    /// TO SEE THIS RED: drop the `expect_proxy` check of
    /// `ListenerBuilder::validated_proxy_protocol_trusted_sources`.
    #[test]
    fn proxy_protocol_trusted_sources_requires_expect_proxy() {
        let address: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let sources = Some(vec!["192.0.2.7".to_owned()]);
        let errors = [
            ListenerBuilder::new_http(address.into())
                .with_proxy_protocol_trusted_sources(sources.to_owned())
                .to_http(None)
                .expect_err("an HTTP listener without expect_proxy must not build"),
            ListenerBuilder::new_https(address.into())
                .with_proxy_protocol_trusted_sources(sources.to_owned())
                .to_tls(None)
                .expect_err("an HTTPS listener without expect_proxy must not build"),
            ListenerBuilder::new_tcp(address.into())
                .with_expect_proxy(false)
                .with_proxy_protocol_trusted_sources(sources.to_owned())
                .to_tcp(None)
                .expect_err("a TCP listener without expect_proxy must not build"),
        ];
        for error in errors {
            assert!(
                matches!(
                    &error,
                    ConfigError::ProxyProtocolTrustedSourcesWithoutExpectProxy(listener)
                        if *listener == address
                ),
                "{error:?}"
            );
        }
    }

    /// A UDP listener reads no PROXY protocol header: a list that names
    /// someone is refused rather than dropped, an empty one is accepted.
    #[test]
    fn proxy_protocol_trusted_sources_is_refused_on_a_udp_listener() {
        let address: SocketAddr = "127.0.0.1:5353".parse().unwrap();
        let error = ListenerBuilder::new_udp(address.into())
            .with_proxy_protocol_trusted_sources(Some(vec!["192.0.2.7".to_owned()]))
            .to_udp(None)
            .expect_err("a UDP listener has no PROXY protocol header to restrict");
        assert!(
            matches!(&error, ConfigError::ProxyProtocolTrustedSourcesOnUdp(listener) if listener == "127.0.0.1:5353"),
            "{error:?}"
        );
        ListenerBuilder::new_udp(address.into())
            .with_proxy_protocol_trusted_sources(Some(Vec::new()))
            .to_udp(None)
            .expect("an empty list names nobody, accepted everywhere");
    }

    /// A UDP listener reads no PROXY protocol header. `expect_proxy = true`
    /// on it was dropped without a word, while the documentation said that the
    /// file is refused: it is now warned about, and the file still loads. The
    /// next major version is to refuse it, and the warning says so.
    ///
    /// TO SEE THIS RED: remove the warning about `expect_proxy` from
    /// `ListenerBuilder::to_udp`, or use `warn!` for it.
    #[test]
    fn expect_proxy_on_a_udp_listener_is_warned_about() {
        let warnings_about = |expect_proxy: Option<bool>| {
            let logs = crate::state::tests::capture_test_logs(move || {
                let mut listener = ListenerBuilder::new_udp(
                    "127.0.0.1:5353".parse::<SocketAddr>().unwrap().into(),
                );
                listener.expect_proxy = expect_proxy;
                listener.to_udp(None).expect("the listener is built");
                info!("the end of the capture");
            });
            logs.lines()
                .filter(|line| line.contains("WARN") && line.contains("expect_proxy"))
                .map(|line| line.contains("127.0.0.1:5353") && line.contains(REFUSED_LATER))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            warnings_about(Some(true)),
            [true],
            "the listener is named, and what comes next"
        );
        assert!(warnings_about(Some(false)).is_empty());
        assert!(warnings_about(None).is_empty());
    }

    /// #347: builds the HTTP cluster `cluster` from a TOML backend list.
    fn http_cluster_from_backends(backends: &str) -> Result<HttpClusterConfig, ConfigError> {
        let file: FileClusterConfig = toml::from_str(&format!(
            "protocol = \"http\"\nfrontends = []\nbackends = [{backends}]\n"
        ))
        .expect("the cluster must parse");
        match file.to_cluster_config("cluster", &HashSet::new())? {
            ClusterConfig::Http(http) => Ok(http),
            ClusterConfig::Tcp(_) => panic!("an http cluster must build as one"),
        }
    }

    /// #347: a `host:port` backend address is resolved when the file is
    /// loaded, into loopback backends with ids derived from the entry and
    /// the address, and the same file always yields the same backends.
    #[test]
    fn a_backend_hostname_resolves_when_the_file_is_loaded() {
        let backends = r#"{ address = "localhost:8080", weight = 50 }"#;
        let http = http_cluster_from_backends(backends).expect("localhost must resolve");

        assert!(
            !http.backends.is_empty(),
            "localhost resolves to an address"
        );
        let mut ids = HashSet::new();
        for backend in &http.backends {
            assert!(backend.address.ip().is_loopback(), "{backend:?}");
            assert_eq!(backend.address.port(), 8080);
            assert_eq!(backend.weight, Some(50));
            assert_eq!(
                backend.backend_id.as_deref(),
                Some(format!("cluster-localhost:8080-{}", backend.address).as_str())
            );
            assert!(ids.insert(backend.backend_id.clone()), "ids are distinct");
        }
        assert_eq!(
            http_cluster_from_backends(backends)
                .expect("localhost must resolve")
                .backends,
            http.backends,
            "the same file yields the same backends"
        );

        let orders = http.generate_requests().expect("the orders must build");
        let added: Vec<&AddBackend> = orders
            .iter()
            .filter_map(|order| match order.request_type.as_ref() {
                Some(RequestType::AddBackend(add)) => Some(add),
                _ => None,
            })
            .collect();
        assert_eq!(added.len(), http.backends.len());
        for (add, backend) in added.iter().zip(&http.backends) {
            assert_eq!(Some(&add.backend_id), backend.backend_id.as_ref());
            assert_eq!(SocketAddr::from(add.address), backend.address);
        }
    }

    /// #347: a socket-address literal never reaches the resolver and keeps
    /// the positional default id, so existing files load unchanged.
    #[test]
    fn a_literal_backend_address_keeps_its_positional_id() {
        let http = http_cluster_from_backends(
            r#"{ address = "127.0.0.1:8080" }, { address = "[::1]:8081", backend_id = "six" }"#,
        )
        .expect("literals must build");
        assert_eq!(
            http.backends,
            vec![
                BackendConfig {
                    address: "127.0.0.1:8080".parse().unwrap(),
                    weight: None,
                    sticky_id: None,
                    backup: None,
                    backend_id: Some("cluster-0-127.0.0.1:8080".to_owned()),
                    unix_path: None,
                    max_connections: None,
                },
                BackendConfig {
                    address: "[::1]:8081".parse().unwrap(),
                    weight: None,
                    sticky_id: None,
                    backup: None,
                    backend_id: Some("six".to_owned()),
                    unix_path: None,
                    max_connections: None,
                },
            ]
        );
    }

    /// #347: a literal keeps the id of its position in the file, whatever
    /// the number of addresses a name before it resolved to, on the HTTP and
    /// the TCP path alike. The resolver is injected, so the answer size does
    /// not depend on the host.
    #[test]
    fn a_literal_after_a_name_keeps_its_file_position_id() {
        let one: SocketAddr = "10.0.0.2:8080".parse().unwrap();
        let two: SocketAddr = "10.0.0.3:8080".parse().unwrap();
        let answer = |addresses: Vec<SocketAddr>| {
            move |_: &str| -> std::io::Result<Vec<SocketAddr>> { Ok(addresses.clone()) }
        };

        for (protocol, addresses) in [
            ("http", vec![one]),
            ("http", vec![one, two]),
            ("tcp", vec![one]),
            ("tcp", vec![one, two]),
        ] {
            let resolver = answer(addresses.clone());
            let file: FileClusterConfig = toml::from_str(&format!(
                "protocol = \"{protocol}\"\nfrontends = []\n\
                 backends = [{{ address = \"name:8080\" }}, {{ address = \"127.0.0.1:9000\" }}]\n"
            ))
            .expect("the cluster must parse");
            let backends = match file
                .to_cluster_config_with("cluster", &HashSet::new(), Some(&resolver))
                .expect("the cluster must build")
            {
                ClusterConfig::Http(http) => http.backends,
                ClusterConfig::Tcp(tcp) => tcp.backends,
            };
            assert_eq!(backends.len(), addresses.len() + 1, "{protocol}");
            assert_eq!(
                backends.last().and_then(|b| b.backend_id.as_deref()),
                Some("cluster-1-127.0.0.1:9000"),
                "{protocol} with {} resolved address(es)",
                addresses.len()
            );
        }

        let error = toml::from_str::<FileClusterConfig>(
            "protocol = \"tcp\"\nfrontends = []\nbackends = [{ address = \"localhost\" }]\n",
        )
        .expect("the cluster must parse")
        .to_cluster_config("cluster", &HashSet::new())
        .expect_err("a missing port refuses the tcp cluster");
        assert!(matches!(
            error,
            ConfigError::BackendAddressResolution { .. }
        ));
    }

    /// #347: digit-and-dot hosts that are not an IP literal are refused
    /// before the resolver, which would read them as legacy numeric
    /// shorthand (`010.0.0.1` as `8.0.0.1`, `1.2.3` as `1.2.0.3`).
    #[test]
    fn numeric_shorthand_backend_hosts_never_reach_the_resolver() {
        let shorthand = |_: &str| -> std::io::Result<Vec<SocketAddr>> {
            Ok(vec!["8.0.0.1:8080".parse().unwrap()])
        };
        for address in [
            "010.0.0.1:8080",
            "1.2.3:8080",
            "2130706433:8080",
            "0x7f000001:8080",
            "0x7f.1:8080",
            "0X7F.0.0.1:8080",
            "0177.1:8080",
            "0x7f.0177.1:8080",
        ] {
            let entry = FileBackendConfig {
                address: address.to_owned(),
                weight: None,
                sticky_id: None,
                backup: None,
                backend_id: None,
                unix_path: None,
                max_connections: None,
            };
            let error = entry
                .resolve("cluster", 0, &shorthand)
                .expect_err("numeric shorthand must be refused");
            let ConfigError::BackendAddressResolution {
                cluster_id,
                address: entry_address,
                ..
            } = &error
            else {
                panic!("{address}: unexpected error {error:?}");
            };
            assert_eq!(cluster_id, "cluster");
            assert_eq!(entry_address, address);
        }
    }

    /// #347: an IPv6 literal must be bracketed (`[addr]:port`); the
    /// unbracketed forms are refused before the resolver, which splits on
    /// the last colon and would accept them numerically. The bracketed form
    /// still parses directly.
    #[test]
    fn unbracketed_ipv6_backend_hosts_never_reach_the_resolver() {
        let unreachable = |address: &str| -> std::io::Result<Vec<SocketAddr>> {
            panic!("{address}: must not reach the resolver")
        };
        for address in ["::1:8080", "2001:db8::1:8080", "fe80::1%eth0:80"] {
            let entry = FileBackendConfig {
                address: address.to_owned(),
                weight: None,
                sticky_id: None,
                backup: None,
                backend_id: None,
                unix_path: None,
                max_connections: None,
            };
            let error = entry
                .resolve("cluster", 0, &unreachable)
                .expect_err("an unbracketed IPv6 literal must be refused");
            let ConfigError::BackendAddressResolution {
                cluster_id,
                address: entry_address,
                reason,
            } = &error
            else {
                panic!("{address}: unexpected error {error:?}");
            };
            assert_eq!(cluster_id, "cluster");
            assert_eq!(entry_address, address);
            assert!(reason.contains("[address]:port"), "{address}: {reason}");
        }

        let entry = FileBackendConfig {
            address: "[2001:db8::1]:8080".to_owned(),
            weight: Some(3),
            sticky_id: Some("sticky".to_owned()),
            backup: Some(true),
            backend_id: None,
            unix_path: None,
            max_connections: None,
        };
        let backends = entry
            .resolve("cluster", 2, &unreachable)
            .expect("a bracketed IPv6 literal parses directly");
        let address: SocketAddr = "[2001:db8::1]:8080".parse().unwrap();
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].address, address);
        assert_eq!(backends[0].weight, Some(3));
        assert_eq!(backends[0].sticky_id.as_deref(), Some("sticky"));
        assert_eq!(backends[0].backup, Some(true));
        assert_eq!(
            backends[0].backend_id.as_deref(),
            Some("cluster-2-[2001:db8::1]:8080")
        );
    }

    /// #347: names that merely contain digits or hex-looking labels still
    /// reach the resolver.
    #[test]
    fn benign_backend_hostnames_are_not_numeric_shorthand() {
        let resolved = "10.0.0.2:8080".parse::<SocketAddr>().unwrap();
        let resolver = |_: &str| -> std::io::Result<Vec<SocketAddr>> { Ok(vec![resolved]) };
        for address in [
            "123.example.com:8080",
            "dead.beef:8080",
            "0x.example.com:8080",
            "1.2.3.example:8080",
            "localhost:8080",
        ] {
            let entry = FileBackendConfig {
                address: address.to_owned(),
                weight: None,
                sticky_id: None,
                backup: None,
                backend_id: None,
                unix_path: None,
                max_connections: None,
            };
            let backends = entry
                .resolve("cluster", 0, &resolver)
                .unwrap_or_else(|error| panic!("{address}: {error:?}"));
            assert_eq!(backends.len(), 1, "{address}");
        }
        assert!(!is_legacy_numeric_host("dead.beef"));
        assert!(!is_legacy_numeric_host("1..2"));
        assert!(is_legacy_numeric_host("0x7f.1"));
    }

    /// The main process can wait for a worker twice in a row before it answers
    /// ([`DEFAULT_CTL_COMMAND_TIMEOUT`]): with the defaults, the command line is
    /// still there.
    #[test]
    fn the_command_line_waits_longer_than_the_main_process_by_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "command_socket = \"/tmp/sozu_test.sock\"\n").expect("write config");
        let config = Config::load_from_path_for_control(path.to_str().expect("utf-8 path"))
            .expect("control load");

        let worker_timeout = u64::from(config.worker_timeout) * 1_000;
        assert!(
            config.ctl_command_timeout > 2 * worker_timeout,
            "{} ms is too short for two waits of {worker_timeout} ms",
            config.ctl_command_timeout
        );
    }

    /// #347: the control commands load the file without resolving backend
    /// names; the startup and `config check` load still refuses it. `1.2.3`
    /// is refused before any DNS query, so the test needs no network.
    #[test]
    fn a_control_load_does_not_resolve_backend_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "command_socket = \"/tmp/sozu_test.sock\"\n\
             ctl_command_timeout = 4242\n\
             [clusters.app]\n\
             protocol = \"http\"\n\
             frontends = [{ address = \"127.0.0.1:8080\", hostname = \"example.org\" }]\n\
             backends = [{ address = \"1.2.3:8080\" }, { address = \"127.0.0.1:9000\" }]\n",
        )
        .expect("write config");
        let path = path.to_str().expect("utf-8 path");

        assert!(matches!(
            Config::load_from_path(path),
            Err(ConfigError::BackendAddressResolution { .. })
        ));

        let config = Config::load_from_path_for_control(path).expect("control load");
        assert_eq!(config.ctl_command_timeout, 4242);
        let Some(ClusterConfig::Http(app)) = config.clusters.get("app") else {
            panic!("the cluster must still be validated and built");
        };
        assert_eq!(app.backends.len(), 1, "only the literal is kept");
    }

    /// #347: an address that is neither a socket address nor a resolvable
    /// `host:port` refuses the file with an error naming the cluster and the
    /// entry.
    #[test]
    fn an_unresolvable_backend_address_is_a_config_error() {
        for address in ["localhost", "localhost:notaport"] {
            let error = http_cluster_from_backends(&format!(r#"{{ address = "{address}" }}"#))
                .expect_err("the address must not resolve");
            let ConfigError::BackendAddressResolution {
                cluster_id,
                address: entry,
                ..
            } = &error
            else {
                panic!("{address}: unexpected error {error:?}");
            };
            assert_eq!(cluster_id, "cluster");
            assert_eq!(entry, address);
            assert!(error.to_string().contains(address), "{error}");
        }
    }

    /// #152 + #347: every address a name expands to, and a socket-address
    /// literal, keeps the entry's `unix_path`.
    #[test]
    fn every_expanded_backend_keeps_its_unix_path() {
        let entry = |address: &str| FileBackendConfig {
            address: address.to_owned(),
            weight: None,
            sticky_id: None,
            backup: None,
            backend_id: None,
            unix_path: Some("/run/app.sock".to_owned()),
            max_connections: None,
        };
        let v4: SocketAddr = "10.0.0.2:8080".parse().unwrap();
        let v6: SocketAddr = "[fd00::1]:8080".parse().unwrap();
        let expanded = entry("ingress:8080")
            .expand("cluster", vec![v4, v6])
            .expect("two addresses expand");
        assert_eq!(expanded.len(), 2);
        assert!(
            expanded
                .iter()
                .all(|backend| backend.unix_path.as_deref() == Some("/run/app.sock"))
        );

        let literal = entry("127.0.0.1:8080")
            .resolve("cluster", 0, &system_resolver)
            .expect("a literal resolves");
        assert_eq!(literal[0].unix_path.as_deref(), Some("/run/app.sock"));
    }

    /// #347: a name resolving to several addresses yields one backend per
    /// distinct address, sorted, each with a distinct id and, when one is
    /// configured, a distinct sticky id.
    #[test]
    fn a_name_with_several_addresses_expands_into_distinct_backends() {
        let entry = FileBackendConfig {
            address: "ingress:8080".to_owned(),
            weight: None,
            sticky_id: Some("pinned".to_owned()),
            backup: Some(true),
            backend_id: Some("ingress".to_owned()),
            unix_path: None,
            max_connections: None,
        };
        let v4: SocketAddr = "10.0.0.2:8080".parse().unwrap();
        let v6: SocketAddr = "[fd00::1]:8080".parse().unwrap();
        let backends = entry
            .expand("cluster", vec![v6, v4, v6])
            .expect("two addresses expand");
        assert_eq!(
            backends,
            vec![
                BackendConfig {
                    address: v4,
                    weight: None,
                    sticky_id: Some(format!("pinned-{v4}")),
                    backup: Some(true),
                    backend_id: Some(format!("ingress-{v4}")),
                    unix_path: None,
                    max_connections: None,
                },
                BackendConfig {
                    address: v6,
                    weight: None,
                    sticky_id: Some(format!("pinned-{v6}")),
                    backup: Some(true),
                    backend_id: Some(format!("ingress-{v6}")),
                    unix_path: None,
                    max_connections: None,
                },
            ]
        );

        // The sticky id does not depend on how many addresses came back.
        let single = entry.expand("cluster", vec![v4]).expect("one address");
        assert_eq!(single[0].sticky_id, Some(format!("pinned-{v4}")));
        assert!(matches!(
            entry.expand("cluster", Vec::new()),
            Err(ConfigError::BackendAddressResolution { .. })
        ));
    }

    /// #524: `affinity_header` travels from the TOML file to the
    /// `AddCluster` order the workers receive.
    #[test]
    fn an_affinity_header_reaches_the_add_cluster_order() {
        let file: FileClusterConfig = toml::from_str(
            r#"
            protocol = "http"
            load_balancing = "HRW"
            affinity_header = "X-Tenant"
            frontends = []
            backends = []
            "#,
        )
        .expect("the cluster must parse");
        let ClusterConfig::Http(http) = file
            .to_cluster_config("keyed", &HashSet::new())
            .expect("the cluster must build")
        else {
            panic!("an http cluster must build as one");
        };
        let orders = http.generate_requests().expect("the orders must build");
        let Some(RequestType::AddCluster(cluster)) =
            orders.first().and_then(|order| order.request_type.as_ref())
        else {
            panic!("the orders must lead with an AddCluster");
        };
        assert_eq!(cluster.affinity_header.as_deref(), Some("X-Tenant"));
        assert_eq!(cluster.affinity_cookie, None);
    }

    /// #152: a backend's `unix_path` travels from the TOML file to the
    /// `AddUnixBackend` order, next to the identity `address`; a backend
    /// without one keeps `AddBackend`.
    #[test]
    fn a_unix_path_backend_reaches_the_add_unix_backend_order() {
        let file: FileClusterConfig = toml::from_str(
            r#"
            protocol = "http"
            frontends = []
            backends = [
                { address = "127.0.0.1:1", unix_path = "/run/app.sock" },
                { address = "127.0.0.1:2" },
            ]
            "#,
        )
        .expect("the cluster must parse");
        let ClusterConfig::Http(http) = file
            .to_cluster_config("app", &HashSet::new())
            .expect("the cluster must build")
        else {
            panic!("an http cluster must build as one");
        };
        let unix_paths: Vec<_> = http
            .generate_requests()
            .expect("the orders must build")
            .into_iter()
            .filter_map(|order| match order.request_type {
                Some(RequestType::AddUnixBackend(backend)) => {
                    Some(("AddUnixBackend", backend.unix_path))
                }
                Some(RequestType::AddBackend(backend)) => Some(("AddBackend", backend.unix_path)),
                _ => None,
            })
            .collect();
        assert_eq!(
            unix_paths,
            vec![
                ("AddUnixBackend", Some("/run/app.sock".to_owned())),
                ("AddBackend", None)
            ]
        );
    }

    /// #152: sozu tells backends apart by address, so a unix backend's
    /// identity address may not be shared with another backend.
    #[test]
    fn a_unix_path_backend_needs_a_unique_address() {
        for protocol in ["http", "tcp"] {
            let file: FileClusterConfig = toml::from_str(&format!(
                "protocol = \"{protocol}\"\nfrontends = []\nbackends = [\n\
                 {{ address = \"127.0.0.1:1\", unix_path = \"/run/a.sock\" }},\n\
                 {{ address = \"127.0.0.1:1\", unix_path = \"/run/b.sock\" }},\n]\n"
            ))
            .expect("the cluster must parse");
            assert!(
                matches!(
                    file.to_cluster_config("app", &HashSet::new()),
                    Err(ConfigError::InvalidBackendUnixPath { .. })
                ),
                "a {protocol} cluster must refuse a shared unix backend address"
            );
        }
    }

    /// A probe `port` targets a backend IP and a `unix_path` backend has none:
    /// the file refuses the pair, whichever protocol, whether the entry is a
    /// literal or a name DNS expands, and whether or not a resolver runs.
    #[test]
    fn a_health_check_port_and_a_unix_path_backend_never_share_a_file_cluster() {
        let resolver = |_: &str| -> std::io::Result<Vec<SocketAddr>> {
            Ok(vec!["10.0.0.2:8080".parse().unwrap()])
        };
        for protocol in ["http", "tcp"] {
            for address in ["127.0.0.1:1", "ingress:8080"] {
                let build = |health_check: &str, resolver: Option<&BackendResolver<'_>>| {
                    toml::from_str::<FileClusterConfig>(&format!(
                        "protocol = \"{protocol}\"\nfrontends = []\nbackends = [\n\
                         {{ address = \"{address}\", unix_path = \"/run/app.sock\" }},\n]\n\
                         [health_check]\n{health_check}"
                    ))
                    .expect("the cluster must parse")
                    .to_cluster_config_with("app", &HashSet::new(), resolver)
                };
                for resolver in [Some(&resolver as &BackendResolver<'_>), None] {
                    let error = build("mode = \"TCP\"\nport = 8081\n", resolver)
                        .expect_err("a probe port next to a unix backend must be refused");
                    assert!(
                        matches!(
                            &error,
                            ConfigError::InvalidHealthCheck { cluster_id, reason }
                                if cluster_id == "app" && *reason == HEALTH_CHECK_PORT_UNIX_REFUSED
                        ),
                        "{protocol} {address}: unexpected {error:?}"
                    );
                    build("mode = \"TCP\"\n", resolver)
                        .expect("a unix backend without a probe port stays valid");
                }
            }
        }
    }

    /// #152: what `parse_backend_unix_path` accepts and refuses.
    #[test]
    fn parse_backend_unix_path_accepts_absolute_and_abstract_names_only() {
        let path = parse_backend_unix_path("/run/app.sock").expect("an absolute path parses");
        assert_eq!(
            path.as_pathname(),
            Some(std::path::Path::new("/run/app.sock"))
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let named = parse_backend_unix_path("@app").expect("an abstract name parses");
            assert_eq!(named.as_abstract_name(), Some(&b"app"[..]));
            assert_eq!(named.as_pathname(), None);
        }
        let too_long = format!("/{}", "a".repeat(200));
        for refused in ["", "run/app.sock", "@", "/run/a\0b", too_long.as_str()] {
            assert!(
                parse_backend_unix_path(refused).is_err(),
                "{refused:?} must be refused"
            );
        }
    }

    /// #1253: `header_predicates` travel from the TOML file to the
    /// `AddHttpFrontend` order, `match` parsed case-insensitively.
    #[test]
    fn header_predicates_reach_the_add_http_frontend_order() {
        let file: FileClusterConfig = toml::from_str(
            r#"
            protocol = "http"
            frontends = [
              { address = "0.0.0.0:80", hostname = "api.example.com", header_predicates = [
                { name = "X-Canary", match = "EXACT", value = "always" },
                { name = "X-Region", match = "regex", value = "eu-.*" },
                { name = "X-Beta", match = "present" },
              ] },
            ]
            backends = []
            "#,
        )
        .expect("the cluster must parse");
        let ClusterConfig::Http(http) = file
            .to_cluster_config("canary", &HashSet::new())
            .expect("the cluster must build")
        else {
            panic!("an http cluster must build as one");
        };
        let orders = http.generate_requests().expect("the orders must build");
        let front = orders
            .iter()
            .find_map(|order| match order.request_type.as_ref() {
                Some(RequestType::AddHttpFrontendWithHeaderPredicates(front)) => Some(front),
                _ => None,
            })
            .expect("the orders must add the frontend");
        let predicate = |name: &str, kind: HeaderMatchKind, value: Option<&str>| HeaderPredicate {
            name: name.to_owned(),
            kind: kind as i32,
            value: value.map(str::to_owned),
        };
        assert_eq!(
            front.header_predicates,
            vec![
                predicate("X-Canary", HeaderMatchKind::Exact, Some("always")),
                predicate("X-Region", HeaderMatchKind::Regex, Some("eu-.*")),
                predicate("X-Beta", HeaderMatchKind::Present, None),
            ]
        );
    }

    /// sozu-proxy/sozu#1962: `redirect = "answer"` and `answer_status`
    /// travel from the TOML file to an `AddHttpFrontendWithAnswer` order, and
    /// to an `AddHttpFrontendWithAnswer` order still when the frontend also
    /// carries header predicates.
    #[test]
    fn an_answer_frontend_reaches_the_answer_order() {
        for predicates in [
            "",
            r#", header_predicates = [{ name = "X-Canary", match = "present" }]"#,
        ] {
            let file: FileClusterConfig = toml::from_str(&format!(
                r#"
                protocol = "http"
                frontends = [
                  {{ address = "0.0.0.0:80", hostname = "api.example.com", path = "/broken",
                    redirect = "ANSWER", answer_status = 500{predicates} }},
                ]
                backends = []
                "#
            ))
            .expect("the cluster must parse");
            let ClusterConfig::Http(http) = file
                .to_cluster_config("route", &HashSet::new())
                .expect("the cluster must build")
            else {
                panic!("an http cluster must build as one");
            };
            let orders = http.generate_requests().expect("the orders must build");
            let front = orders
                .iter()
                .find_map(|order| match order.request_type.as_ref() {
                    Some(RequestType::AddHttpFrontendWithAnswer(front)) => Some(front),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    panic!("{predicates:?}: the orders must add the answer frontend")
                });
            assert_eq!(front.redirect, Some(RedirectPolicy::Answer as i32));
            assert_eq!(front.answer_status, Some(500));
            assert_eq!(front.cluster_id.as_deref(), Some("route"));
        }
    }

    /// sozu-proxy/sozu#1962: an inconsistent answer policy is refused at
    /// config load, and `answer_status` on a TCP frontend too.
    #[test]
    fn an_inconsistent_answer_policy_is_refused_at_config_load() {
        for (fields, reason) in [
            (
                r#"redirect = "answer""#,
                "redirect = answer requires an answer_status",
            ),
            (
                r#"answer_status = 500"#,
                "answer_status is only valid with redirect = answer",
            ),
            (
                r#"redirect = "forward", answer_status = 404"#,
                "answer_status is only valid with redirect = answer",
            ),
            (
                r#"redirect = "answer", answer_status = 502"#,
                "answer_status must be one of 403, 404, 500 and 503",
            ),
            (
                r#"redirect = "answer", answer_status = 301"#,
                "answer_status must be one of 403, 404, 500 and 503",
            ),
        ] {
            let file: FileClusterConfig = toml::from_str(&format!(
                r#"
                protocol = "http"
                frontends = [
                  {{ address = "0.0.0.0:80", hostname = "api.example.com", {fields} }},
                ]
                backends = []
                "#
            ))
            .expect("the cluster must parse");
            match file.to_cluster_config("route", &HashSet::new()) {
                Err(ConfigError::InvalidAnswerPolicy { reason: got, .. }) => {
                    assert_eq!(got, reason, "{fields}")
                }
                other => panic!("{fields}: expected InvalidAnswerPolicy, got {other:?}"),
            }
        }

        let file: FileClusterConfig = toml::from_str(
            r#"
            protocol = "tcp"
            frontends = [ { address = "0.0.0.0:81", answer_status = 500 } ]
            backends = []
            "#,
        )
        .expect("the cluster must parse");
        match file.to_cluster_config("tcp", &HashSet::new()) {
            Err(ConfigError::InvalidFrontendConfig(field)) => assert_eq!(field, "answer_status"),
            other => panic!("answer_status on a TCP frontend must be refused, got {other:?}"),
        }
    }

    /// sozu-proxy/sozu#1963: `priority` travels from the TOML file to the order
    /// that a worker without the field cannot decode, on HTTP and on HTTPS, and
    /// next to the fields that call for another verb. An explicit 0 ranks like
    /// an absent priority: it is sent as absent, on the historical verb.
    ///
    /// To SEE THIS RED: in `HttpFrontendConfig::generate_requests`, send
    /// `priority: None` on either protocol. Or in
    /// `FileClusterFrontendConfig::to_http_front`, keep `self.priority` as it is
    /// written, and an explicit 0 reaches the order.
    #[test]
    fn a_frontend_priority_reaches_the_priority_order() {
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../lib/assets");
        let certificate = format!(
            r#", certificate = "{assets}/certificate.pem", key = "{assets}/key.pem",
                certificate_chain = "{assets}/certificate_chain.pem""#
        );
        let added = |https: bool, fields: &str| {
            let certificate = if https { certificate.as_str() } else { "" };
            let file: FileClusterConfig = toml::from_str(&format!(
                r#"
                protocol = "http"
                frontends = [
                  {{ address = "0.0.0.0:80", hostname = "api.example.com",
                    path = "/admin"{certificate}{fields} }},
                ]
                backends = []
                "#
            ))
            .unwrap_or_else(|error| panic!("{fields}: the cluster must parse: {error}"));
            let ClusterConfig::Http(http) = file
                .to_cluster_config("route", &HashSet::new())
                .unwrap_or_else(|error| panic!("{fields}: the cluster must build: {error}"))
            else {
                panic!("an http cluster must build as one");
            };
            http.generate_requests()
                .expect("the orders must build")
                .into_iter()
                .filter_map(|order| order.request_type)
                .find(|order| {
                    !matches!(
                        order,
                        RequestType::AddCluster(_) | RequestType::AddCertificate(_)
                    )
                })
                .expect("the orders must add the frontend")
        };

        for extra in [
            "",
            r#", redirect = "answer", answer_status = 403"#,
            r#", header_predicates = [{ name = "X-Canary", match = "present" }]"#,
        ] {
            for priority in [10, -5, i32::MIN, i32::MAX] {
                let fields = format!("{extra}, priority = {priority}");
                match added(false, &fields) {
                    RequestType::AddHttpFrontendWithPriority(front) => {
                        assert_eq!(front.priority, Some(priority), "{fields}")
                    }
                    other => panic!("HTTP{fields}: expected the priority verb, got {other:?}"),
                }
                match added(true, &fields) {
                    RequestType::AddHttpsFrontendWithPriority(front) => {
                        assert_eq!(front.priority, Some(priority), "HTTPS{fields}")
                    }
                    other => panic!("HTTPS{fields}: expected the priority verb, got {other:?}"),
                }
            }
        }
        for fields in ["", ", priority = 0"] {
            match added(false, fields) {
                RequestType::AddHttpFrontend(front) => {
                    assert_eq!(front.priority, None, "HTTP{fields}")
                }
                other => panic!("HTTP{fields}: expected the historical verb, got {other:?}"),
            }
            match added(true, fields) {
                RequestType::AddHttpsFrontend(front) => {
                    assert_eq!(front.priority, None, "HTTPS{fields}")
                }
                other => panic!("HTTPS{fields}: expected the historical verb, got {other:?}"),
            }
        }
    }

    /// sozu-proxy/sozu#1963: a priority ranks HTTP requests, so the file is
    /// refused when a TCP frontend sets one, or a UDP frontend, which is a
    /// frontend of a TCP cluster on a UDP listener.
    ///
    /// To SEE THIS RED: remove the `priority` check from
    /// `FileClusterFrontendConfig::to_tcp_front`.
    #[test]
    fn a_priority_on_a_tcp_or_udp_frontend_is_refused_at_config_load() {
        for protocol in ["tcp", "udp"] {
            for priority in ["10", "-5", "0"] {
                let loaded = build_toml(&format!(
                    "[[listeners]]\nprotocol = \"{protocol}\"\naddress = \"127.0.0.1:5353\"\n\
                     [clusters.relay]\nprotocol = \"tcp\"\nbackends = []\n\
                     [[clusters.relay.frontends]]\naddress = \"127.0.0.1:5353\"\n\
                     priority = {priority}"
                ));
                let error = match loaded {
                    Err(error) => error,
                    Ok(_) => panic!("priority = {priority} on a {protocol} frontend loads"),
                };
                assert!(
                    matches!(&error, ConfigError::InvalidFrontendConfig(field) if field == "priority"),
                    "{protocol}, priority = {priority}: {error:?}"
                );
                assert!(error.to_string().contains("'priority'"), "{error}");
            }
        }
    }

    /// sozu-proxy/sozu#1963: the configuration is part of what a main process
    /// hands to the next one in a hot upgrade, and an older release refuses a
    /// key it does not know. A frontend without a priority must therefore
    /// serialize without the key, as before the field existed.
    ///
    /// To SEE THIS RED: remove `skip_serializing_if` from
    /// `HttpFrontendConfig::priority`. Or drop the field from
    /// the `Debug` of `HttpFrontendConfig`, which is written by hand.
    #[test]
    fn a_frontend_without_a_priority_serializes_without_the_key() {
        for (fields, expected) in [
            ("", None),
            (", priority = 0", None),
            (", priority = 10", Some(10)),
            (", priority = -5", Some(-5)),
        ] {
            let file: FileClusterConfig = toml::from_str(&format!(
                r#"
                protocol = "http"
                frontends = [
                  {{ address = "0.0.0.0:80", hostname = "api.example.com"{fields} }},
                ]
                backends = []
                "#
            ))
            .expect("the cluster must parse");
            let cluster = file
                .to_cluster_config("route", &HashSet::new())
                .expect("the cluster must build");
            let json = cluster_json(&cluster);
            let written = json["frontends"][0]
                .as_object()
                .expect("a frontend is an object");
            assert_eq!(
                written.get("priority"),
                expected.map(serde_json::Value::from).as_ref(),
                "{fields:?}"
            );

            let ClusterConfig::Http(http) = cluster else {
                panic!("an http cluster must build as one");
            };
            let read: HttpFrontendConfig =
                serde_json::from_value(json["frontends"][0].clone()).expect("deserialize");
            assert_eq!(read, http.frontends[0], "{fields:?}");
            assert_eq!(read.priority, expected, "{fields:?}");
            assert!(
                format!("{read:?}").contains(&format!("priority: {expected:?}")),
                "the priority must be in the logs: {read:?}"
            );
        }
    }

    /// The single rule every ingestion path applies (sozu-proxy/sozu#1962).
    #[test]
    fn validate_answer_policy_accepts_only_a_supported_status_with_the_policy() {
        let answer = Some(RedirectPolicy::Answer as i32);
        for status in FRONTEND_ANSWER_STATUSES {
            assert_eq!(
                validate_answer_policy(answer, Some(u32::from(status))),
                Ok(Some(status))
            );
        }
        for policy in [
            None,
            Some(RedirectPolicy::Forward as i32),
            Some(RedirectPolicy::Permanent as i32),
            Some(RedirectPolicy::SilentClose as i32),
            // An enum value this build does not know is not ANSWER either.
            Some(99),
        ] {
            assert_eq!(validate_answer_policy(policy, None), Ok(None));
            assert!(validate_answer_policy(policy, Some(500)).is_err());
        }
        for status in [0, 200, 302, 401, 405, 429, 502, 504, 599, 70_000] {
            assert!(
                validate_answer_policy(answer, Some(status)).is_err(),
                "{status} must be refused"
            );
        }
        assert!(validate_answer_policy(answer, None).is_err());
    }

    /// #1253: a predicate no request could satisfy is refused at config
    /// load with its index, never left to silently match nothing.
    #[test]
    fn unusable_header_predicates_are_refused_at_config_load() {
        for entry in [
            r#"{ name = "X-Canary", match = "equals", value = "1" }"#,
            r#"{ name = "Host", match = "exact", value = "example.com" }"#,
            r#"{ name = "Cookie", match = "present" }"#,
            r#"{ name = "X-Canary", match = "present", value = "1" }"#,
            r#"{ name = "X-Canary", match = "exact" }"#,
            r#"{ name = "X Canary", match = "present" }"#,
        ] {
            let file: FileClusterConfig = toml::from_str(&format!(
                r#"
                protocol = "http"
                frontends = [
                  {{ address = "0.0.0.0:80", hostname = "api.example.com", header_predicates = [
                    {{ name = "X-Valid", match = "present" }},
                    {entry},
                  ] }},
                ]
                backends = []
                "#
            ))
            .expect("the cluster must parse");
            match file.to_cluster_config("canary", &HashSet::new()) {
                Err(ConfigError::InvalidHeaderPredicate { index: 1, .. }) => {}
                other => panic!("{entry}: expected InvalidHeaderPredicate at 1, got {other:?}"),
            }
        }
    }

    /// #524: a TCP cluster has no request to read a header or a cookie
    /// from, so declaring one is refused rather than silently ignored.
    #[test]
    fn a_tcp_cluster_refuses_an_affinity_header_or_cookie() {
        for key in [
            "affinity_header = \"X-Tenant\"",
            "affinity_cookie = \"tenant\"",
        ] {
            let file: FileClusterConfig = toml::from_str(&format!(
                "protocol = \"tcp\"\nload_balancing = \"MAGLEV\"\n{key}\nfrontends = []\nbackends = []\n"
            ))
            .expect("the cluster must parse");
            assert!(
                matches!(
                    file.to_cluster_config("keyed", &HashSet::new()),
                    Err(ConfigError::InvalidAffinityKey { .. })
                ),
                "a TCP cluster must refuse `{key}`"
            );
        }
    }

    /// #1983: a TCP cluster counts no request, so it refuses
    /// `load_metric = "REQUESTS"` under every policy, as it refuses an
    /// affinity header, while it keeps the two metrics a TCP session does
    /// feed, and an HTTP cluster keeps `requests`.
    #[test]
    fn a_tcp_cluster_refuses_the_requests_load_metric() {
        let parse = |protocol: &str, policy: &str, metric: &str| -> FileClusterConfig {
            toml::from_str(&format!(
                "protocol = \"{protocol}\"\nload_balancing = \"{policy}\"\n\
                 load_metric = \"{metric}\"\nfrontends = []\nbackends = []\n"
            ))
            .expect("the cluster must parse")
        };
        for policy in ["LEAST_LOADED", "POWER_OF_TWO", "ROUND_ROBIN"] {
            match parse("tcp", policy, "REQUESTS").to_cluster_config("tcp", &HashSet::new()) {
                Err(ConfigError::InvalidLoadMetric { cluster_id, reason }) => {
                    assert_eq!(cluster_id, "tcp");
                    assert_eq!(reason, TCP_CLUSTER_REQUESTS_METRIC);
                }
                other => panic!("{policy}: expected InvalidLoadMetric, got {other:?}"),
            }
            for metric in ["CONNECTIONS", "CONNECTION_TIME"] {
                match parse("tcp", policy, metric).to_cluster_config("tcp", &HashSet::new()) {
                    Ok(ClusterConfig::Tcp(cluster)) => assert!(
                        cluster
                            .load_metric
                            .is_some_and(|m| m != LoadMetric::Requests),
                        "{policy} {metric}"
                    ),
                    other => panic!("{policy} {metric}: expected a TCP cluster, got {other:?}"),
                }
            }
            match parse("http", policy, "REQUESTS").to_cluster_config("http", &HashSet::new()) {
                Ok(ClusterConfig::Http(cluster)) => {
                    assert_eq!(cluster.load_metric, Some(LoadMetric::Requests), "{policy}");
                }
                other => panic!("{policy}: an HTTP cluster keeps requests, got {other:?}"),
            }
        }
    }

    /// #676: a TCP cluster sends no request to time, so it refuses
    /// `load_metric = "REQUEST_LATENCY"` under every policy, and an HTTP cluster that has it
    /// goes out on the verb that an older worker cannot decode.
    #[test]
    fn request_latency_is_for_http_clusters_and_goes_out_on_its_own_verb() {
        let parse = |protocol: &str, policy: &str, metric: &str| -> FileClusterConfig {
            toml::from_str(&format!(
                "protocol = \"{protocol}\"\nload_balancing = \"{policy}\"\n\
                 load_metric = \"{metric}\"\nfrontends = []\nbackends = []\n"
            ))
            .expect("the cluster must parse")
        };
        for policy in ["LEAST_LOADED", "POWER_OF_TWO", "ROUND_ROBIN"] {
            let refused =
                parse("tcp", policy, "REQUEST_LATENCY").to_cluster_config("its", &HashSet::new());
            assert!(
                matches!(
                    refused,
                    Err(ConfigError::InvalidLoadMetric {
                        reason: TCP_CLUSTER_REQUEST_LATENCY_METRIC,
                        ..
                    })
                ),
                "{policy}: {refused:?}"
            );
            let order_of = |metric: &str| {
                let accepted =
                    parse("http", policy, metric).to_cluster_config("its", &HashSet::new());
                let orders = accepted.and_then(|cluster| cluster.generate_requests());
                let first = orders.expect("an HTTP cluster takes the metric").remove(0);
                first.request_type.expect("an order has a verb")
            };
            let RequestType::AddClusterWithRequestLatency(cluster) = order_of("REQUEST_LATENCY")
            else {
                panic!("{policy}: an older worker would read the metric as CONNECTIONS");
            };
            assert_eq!(cluster.load_metric(), LoadMetric::RequestLatency);
            assert!(matches!(
                order_of("CONNECTION_TIME"),
                RequestType::AddCluster(_)
            ));
        }
    }

    /// #524: at most one key source, and a name a request can carry.
    #[test]
    fn validate_affinity_key_accepts_one_token_and_refuses_the_rest() {
        assert!(validate_affinity_key(None, None).is_ok());
        assert!(validate_affinity_key(Some("X-Tenant"), None).is_ok());
        assert!(validate_affinity_key(None, Some("tenant_id")).is_ok());
        assert!(validate_affinity_key(Some("X-Tenant"), Some("tenant")).is_err());
        for unreachable in ["Host", "host", "HOST", "Cookie", "cookie"] {
            assert!(
                validate_affinity_key(Some(unreachable), None).is_err(),
                "header {unreachable:?} can never be found and must be refused"
            );
        }
        // A cookie merely NAMED like those headers is an ordinary cookie.
        assert!(validate_affinity_key(None, Some("host")).is_ok());
        for bad in ["", "X Tenant", "X-Tenant:", "tenant\r\n", "t=1"] {
            assert!(
                validate_affinity_key(Some(bad), None).is_err(),
                "header {bad:?} must be refused"
            );
            assert!(
                validate_affinity_key(None, Some(bad)).is_err(),
                "cookie {bad:?} must be refused"
            );
        }
    }

    /// #524: shard knobs travel from the TOML file to the `AddCluster`
    /// order, and an invalid combination is refused at load.
    #[test]
    fn shuffle_sharding_reaches_the_add_cluster_order_and_is_validated() {
        let parse = |extra: &str| -> FileClusterConfig {
            toml::from_str(&format!(
                "protocol = \"http\"\nfrontends = []\nbackends = []\n{extra}"
            ))
            .expect("the cluster must parse")
        };
        let ClusterConfig::Http(http) =
            parse("shard_percent = 25\nshard_min_backends = 4\nshard_mode = \"STRICT\"\n")
                .to_cluster_config("sharded", &HashSet::new())
                .expect("a valid sharded cluster builds")
        else {
            panic!("an http cluster must build as one");
        };
        let orders = http.generate_requests().expect("the orders must build");
        let Some(RequestType::AddCluster(cluster)) =
            orders.first().and_then(|order| order.request_type.as_ref())
        else {
            panic!("the orders must lead with an AddCluster");
        };
        assert_eq!(
            (
                cluster.shard_percent,
                cluster.shard_min_backends,
                cluster.shard_mode
            ),
            (Some(25), Some(4), Some(ShardMode::Strict as i32))
        );
        for bad in [
            "shard_percent = 0\n",
            "shard_percent = 101\n",
            "shard_percent = 25\nshard_min_backends = 1\n",
            "shard_min_backends = 8\n",
            "shard_mode = \"STRICT\"\n",
        ] {
            assert!(
                matches!(
                    parse(bad).to_cluster_config("sharded", &HashSet::new()),
                    Err(ConfigError::InvalidShuffleSharding { .. })
                ),
                "{bad:?} must be refused"
            );
        }
    }

    /// #1985: the passive-detection keys travel from the TOML file to the
    /// `AddCluster` order, in their file spellings, and are absent from it
    /// when the file leaves them out, so the defaults stay the worker's.
    #[test]
    fn passive_detection_reaches_the_add_cluster_order() {
        let add_cluster = |protocol: &str, extra: &str| -> Cluster {
            let file: FileClusterConfig = toml::from_str(&format!(
                "protocol = \"{protocol}\"\nfrontends = []\nbackends = []\n{extra}"
            ))
            .expect("the cluster must parse");
            let orders = match file
                .to_cluster_config("passive", &HashSet::new())
                .expect("a valid cluster builds")
            {
                ClusterConfig::Http(http) => http.generate_requests(),
                ClusterConfig::Tcp(tcp) => tcp.generate_requests(),
            }
            .expect("the orders must build");
            match orders.first().and_then(|order| order.request_type.as_ref()) {
                Some(RequestType::AddCluster(cluster)) => cluster.to_owned(),
                other => panic!("the orders must lead with an AddCluster, got {other:?}"),
            }
        };

        let cluster = add_cluster(
            "http",
            "error_limit = 3\non_error = \"mark_down\"\nobserve = \"layer7\"\n\
             [health_check]\nuri = \"/health\"\n",
        );
        assert_eq!(
            (cluster.error_limit, cluster.on_error, cluster.observe),
            (
                Some(3),
                Some(OnError::MarkDown as i32),
                Some(ObserveMode::Layer7 as i32)
            )
        );

        let cluster = add_cluster("tcp", "on_error = \"backoff\"\nobserve = \"layer4\"\n");
        assert_eq!(
            (cluster.error_limit, cluster.on_error, cluster.observe),
            (
                None,
                Some(OnError::Backoff as i32),
                Some(ObserveMode::Layer4 as i32)
            )
        );

        let cluster = add_cluster("http", "");
        assert_eq!(
            (cluster.error_limit, cluster.on_error, cluster.observe),
            (None, None, None),
            "a file without the keys sends none"
        );
    }

    /// #1985: what the loader refuses — an `error_limit` outside
    /// `1..=1000`, `mark_down` without a health check, `layer7` on a TCP
    /// cluster — and what it accepts at the bounds. A misspelled value does
    /// not even parse.
    #[test]
    fn passive_detection_is_validated_at_load() {
        let build = |protocol: &str, extra: &str| {
            let file: FileClusterConfig = toml::from_str(&format!(
                "protocol = \"{protocol}\"\nfrontends = []\nbackends = []\n{extra}"
            ))
            .expect("the cluster must parse");
            file.to_cluster_config("passive", &HashSet::new())
        };
        for (protocol, bad) in [
            ("http", "error_limit = 0\n"),
            ("http", "error_limit = 1001\n"),
            ("http", "on_error = \"mark_down\"\n"),
            ("tcp", "on_error = \"mark_down\"\n"),
            ("tcp", "observe = \"layer7\"\n"),
        ] {
            assert!(
                matches!(
                    build(protocol, bad),
                    Err(ConfigError::InvalidPassiveDetection { .. })
                ),
                "{protocol} cluster: {bad:?} must be refused"
            );
        }
        match build("tcp", "observe = \"layer7\"\n") {
            Err(ConfigError::InvalidPassiveDetection { reason, .. }) => {
                assert_eq!(reason, LAYER7_ON_TCP_CLUSTER)
            }
            other => panic!("expected the layer7 refusal, got {other:?}"),
        }
        match build("http", "on_error = \"mark_down\"\n") {
            Err(ConfigError::InvalidPassiveDetection { reason, .. }) => {
                assert_eq!(reason, MARK_DOWN_REQUIRES_HEALTH_CHECK)
            }
            other => panic!("expected the mark_down refusal, got {other:?}"),
        }
        for (protocol, good) in [
            ("http", "error_limit = 1\n"),
            ("http", "error_limit = 1000\n"),
            (
                "tcp",
                "observe = \"layer4\"\non_error = \"mark_down\"\n[health_check]\nmode = \"TCP\"\n",
            ),
        ] {
            assert!(
                build(protocol, good).is_ok(),
                "{protocol} cluster: {good:?} must be accepted"
            );
        }
        for misspelled in [
            "on_error = \"markdown\"\n",
            "observe = \"l7\"\n",
            "observe = \"LAYER7\"\n",
        ] {
            assert!(
                toml::from_str::<FileClusterConfig>(&format!(
                    "protocol = \"http\"\nfrontends = []\nbackends = []\n{misspelled}"
                ))
                .is_err(),
                "{misspelled:?} must not parse"
            );
        }
    }

    /// #1985: the shared validation the CLI, the loader, the main state and
    /// the worker all run.
    #[test]
    fn validate_passive_detection_covers_range_enums_and_the_health_check() {
        assert!(validate_passive_detection(None, None, None, false).is_ok());
        assert!(validate_passive_detection(Some(1), None, None, false).is_ok());
        assert!(validate_passive_detection(Some(MAX_ERROR_LIMIT), None, None, false).is_ok());
        assert!(validate_passive_detection(Some(0), None, None, false).is_err());
        assert!(validate_passive_detection(Some(MAX_ERROR_LIMIT + 1), None, None, false).is_err());
        assert!(validate_passive_detection(None, Some(7), None, true).is_err());
        assert!(validate_passive_detection(None, None, Some(-1), true).is_err());
        assert_eq!(
            validate_passive_detection(None, Some(OnError::MarkDown as i32), None, false),
            Err(MARK_DOWN_REQUIRES_HEALTH_CHECK)
        );
        assert!(
            validate_passive_detection(
                Some(3),
                Some(OnError::MarkDown as i32),
                Some(ObserveMode::Layer7 as i32),
                true
            )
            .is_ok()
        );
    }

    /// #1801: `accepted_statuses` entries parse to inclusive ranges, and
    /// everything outside the documented syntax or `100..=599` is refused.
    #[test]
    fn http_status_range_parses_codes_ranges_classes_and_any() {
        let range = |start, end| HttpStatusRange { start, end };
        for (spec, expected) in [
            ("404", range(404, 404)),
            ("200-399", range(200, 399)),
            (" 200 - 399 ", range(200, 399)),
            ("2xx", range(200, 299)),
            ("5XX", range(500, 599)),
            ("any", range(100, 599)),
            ("ANY", range(100, 599)),
            ("100-599", range(100, 599)),
        ] {
            assert_eq!(parse_http_status_range(spec), Ok(expected), "{spec:?}");
        }
        for spec in [
            "", "abc", "99", "600", "0", "6xx", "0xx", "2x", "2xxx", "399-200", "200-", "-200",
            "+200", "200-600", "1-2-3", "2xx-3xx",
        ] {
            assert!(
                parse_http_status_range(spec).is_err(),
                "{spec:?} must be refused"
            );
        }
    }

    /// #1801: the rendering used by `sozu cluster health-check list` parses
    /// back to the same range.
    #[test]
    fn http_status_range_display_round_trips_through_the_parser() {
        for spec in ["404", "200-399", "2xx", "any", "101-102"] {
            let range = parse_http_status_range(spec).unwrap();
            assert_eq!(range.to_string(), spec);
            assert_eq!(parse_http_status_range(&range.to_string()), Ok(range));
        }
    }

    /// #1801: validation of the probe mode, the TCP-mode URI exemption, the
    /// range bounds and the `expected_status` / `accepted_statuses`
    /// exclusion — the rules shared by the CLI, the TOML loader, the master
    /// state and the worker.
    #[test]
    fn health_check_validation_covers_mode_uri_and_accepted_statuses() {
        let http = HealthCheckConfig {
            uri: "/health".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            expected_status: 0,
            mode: HealthCheckMode::Http as i32,
            accepted_statuses: Vec::new(),
            port: None,
            headers: Vec::new(),
            method: None,
            tls: None,
            alpn: None,
        };
        assert_eq!(validate_health_check_config(&http), Ok(()));

        // TCP mode ignores the URI, so an empty one is fine; HTTP mode is not.
        let tcp_no_uri = HealthCheckConfig {
            uri: String::new(),
            mode: HealthCheckMode::Tcp as i32,
            ..http.clone()
        };
        assert_eq!(validate_health_check_config(&tcp_no_uri), Ok(()));
        let http_no_uri = HealthCheckConfig {
            uri: String::new(),
            ..http.clone()
        };
        assert!(validate_health_check_config(&http_no_uri).is_err());
        // Control bytes are refused in every mode.
        let tcp_crlf = HealthCheckConfig {
            uri: "/a\r\nGET /b".to_owned(),
            ..tcp_no_uri.clone()
        };
        assert!(validate_health_check_config(&tcp_crlf).is_err());

        // TCP mode judges no status, so status fields beside it are refused.
        let tcp_expected = HealthCheckConfig {
            expected_status: 200,
            ..tcp_no_uri.clone()
        };
        assert!(validate_health_check_config(&tcp_expected).is_err());
        let tcp_accepted = HealthCheckConfig {
            accepted_statuses: vec![HttpStatusRange {
                start: 100,
                end: 599,
            }],
            ..tcp_no_uri.clone()
        };
        assert!(validate_health_check_config(&tcp_accepted).is_err());

        let unknown_mode = HealthCheckConfig {
            mode: 7,
            ..http.clone()
        };
        assert!(validate_health_check_config(&unknown_mode).is_err());

        let accepted = HealthCheckConfig {
            accepted_statuses: vec![HttpStatusRange {
                start: 200,
                end: 499,
            }],
            ..http.clone()
        };
        assert_eq!(validate_health_check_config(&accepted), Ok(()));
        let both = HealthCheckConfig {
            expected_status: 200,
            ..accepted.clone()
        };
        assert!(
            validate_health_check_config(&both).is_err(),
            "expected_status and accepted_statuses must not both be set"
        );
        for (start, end) in [(99, 200), (200, 600), (300, 200)] {
            let bad_range = HealthCheckConfig {
                accepted_statuses: vec![HttpStatusRange { start, end }],
                ..http.clone()
            };
            assert!(
                validate_health_check_config(&bad_range).is_err(),
                "{start}-{end} must be refused"
            );
        }
    }

    /// #1801: the TOML block defaults to HTTP mode on `/`, accepts
    /// `mode = "TCP"` without a `uri`, carries `accepted_statuses` to the
    /// `AddCluster` order, and refuses a bad block at load.
    #[test]
    fn health_check_toml_mode_and_accepted_statuses_reach_the_add_cluster_order() {
        let parse = |block: &str| -> FileClusterConfig {
            toml::from_str(&format!(
                "protocol = \"http\"\nfrontends = []\nbackends = []\n[health_check]\n{block}"
            ))
            .expect("the cluster must parse")
        };
        let health_check = |block: &str| -> HealthCheckConfig {
            let ClusterConfig::Http(http) = parse(block)
                .to_cluster_config("checked", &HashSet::new())
                .expect("a valid health check builds")
            else {
                panic!("an http cluster must build as one");
            };
            let orders = http.generate_requests().expect("the orders must build");
            let Some(RequestType::AddCluster(cluster)) =
                orders.first().and_then(|order| order.request_type.as_ref())
            else {
                panic!("the orders must lead with an AddCluster");
            };
            cluster
                .health_check
                .clone()
                .expect("the health check must travel")
        };

        // A legacy block keeps its meaning: HTTP mode, no list.
        let legacy = health_check("uri = \"/health\"\nexpected_status = 204\n");
        assert_eq!(legacy.mode, HealthCheckMode::Http as i32);
        assert_eq!(
            (legacy.uri.as_str(), legacy.expected_status),
            ("/health", 204)
        );
        assert!(legacy.accepted_statuses.is_empty());

        let defaulted = health_check("");
        assert_eq!(defaulted.mode, HealthCheckMode::Http as i32);
        assert_eq!(defaulted.uri, "/");

        let tcp = health_check("mode = \"TCP\"\n");
        assert_eq!(tcp.mode, HealthCheckMode::Tcp as i32);

        let accepted = health_check("uri = \"/livez\"\naccepted_statuses = [\"2xx\", \"404\"]\n");
        assert_eq!(
            accepted.accepted_statuses,
            vec![
                HttpStatusRange {
                    start: 200,
                    end: 299
                },
                HttpStatusRange {
                    start: 404,
                    end: 404
                },
            ]
        );

        for bad in [
            "accepted_statuses = [\"6xx\"]\n",
            "expected_status = 200\naccepted_statuses = [\"any\"]\n",
            "uri = \"health\"\n",
            "mode = \"TCP\"\nexpected_status = 200\n",
            "mode = \"TCP\"\naccepted_statuses = [\"any\"]\n",
        ] {
            assert!(
                matches!(
                    parse(bad).to_cluster_config("checked", &HashSet::new()),
                    Err(ConfigError::InvalidHealthCheck { .. })
                ),
                "{bad:?} must be refused"
            );
        }
    }

    /// The probe `port` is optional; when set it must be a non-zero 16-bit
    /// port, in either mode.
    #[test]
    fn health_check_validation_bounds_the_probe_port() {
        for mode in [HealthCheckMode::Http, HealthCheckMode::Tcp] {
            let config = |port: Option<u32>| HealthCheckConfig {
                uri: "/health".to_owned(),
                interval: 10,
                timeout: 5,
                healthy_threshold: 3,
                unhealthy_threshold: 3,
                mode: mode as i32,
                port,
                ..Default::default()
            };
            for port in [None, Some(1), Some(8080), Some(65535)] {
                assert_eq!(
                    validate_health_check_config(&config(port)),
                    Ok(()),
                    "{mode:?} probe port {port:?} must be accepted"
                );
            }
            for port in [0, 65536, u32::MAX] {
                assert_eq!(
                    validate_health_check_config(&config(Some(port))),
                    Err("health check port must lie in 1..=65535"),
                    "{mode:?} probe port {port} must be refused"
                );
            }
        }
    }

    /// The TOML `port` reaches the `AddCluster` order, an absent one stays
    /// unset, and an out-of-range one is refused at load.
    #[test]
    fn health_check_toml_port_reaches_the_add_cluster_order() {
        let build = |block: &str| {
            toml::from_str::<FileClusterConfig>(&format!(
                "protocol = \"tcp\"\nfrontends = []\nbackends = []\n[health_check]\n{block}"
            ))
            .expect("the cluster must parse")
            .to_cluster_config("checked", &HashSet::new())
        };
        let port = |block: &str| -> Option<u32> {
            let Ok(ClusterConfig::Tcp(tcp)) = build(block) else {
                panic!("a tcp cluster with a valid health check must build as one");
            };
            tcp.health_check.expect("the health check must travel").port
        };

        assert_eq!(port("mode = \"TCP\"\n"), None);
        assert_eq!(port("mode = \"TCP\"\nport = 8081\n"), Some(8081));
        assert_eq!(port("uri = \"/health\"\nport = 65535\n"), Some(65535));
        for bad in ["port = 0\n", "port = 65536\n"] {
            assert!(
                matches!(build(bad), Err(ConfigError::InvalidHealthCheck { .. })),
                "{bad:?} must be refused"
            );
        }
    }

    /// A valid HTTP health check carrying `headers`, for the header tests.
    fn health_check_with_headers(headers: &[(&str, &str)]) -> HealthCheckConfig {
        HealthCheckConfig {
            uri: "/".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            expected_status: 0,
            mode: HealthCheckMode::Http as i32,
            accepted_statuses: Vec::new(),
            port: None,
            headers: headers
                .iter()
                .map(|(name, _)| HealthCheckHeader {
                    name: (*name).to_owned(),
                    fingerprint: String::new(),
                })
                .collect(),
            method: None,
            tls: None,
            alpn: None,
        }
    }

    /// The probe `method` is optional: unset, `GET` and `HEAD` are the HTTP
    /// probes; an unknown number is refused, and so is any method in TCP mode.
    #[test]
    fn health_check_validation_covers_the_probe_method() {
        let check = |mode: HealthCheckMode, method: Option<i32>| {
            let mut config = health_check_with_headers(&[]);
            config.mode = mode as i32;
            config.method = method;
            validate_health_check_config(&config)
        };
        let get = HealthCheckMethod::Get as i32;
        let head = HealthCheckMethod::Head as i32;
        const UNKNOWN: Result<(), &str> = Err("health check method must be GET or HEAD");
        const TCP: Result<(), &str> =
            Err("health check method applies to HTTP mode only: leave it unset with mode TCP");
        for (mode, method, expected) in [
            (HealthCheckMode::Http, None, Ok(())),
            (HealthCheckMode::Http, Some(get), Ok(())),
            (HealthCheckMode::Http, Some(head), Ok(())),
            (HealthCheckMode::Http, Some(2), UNKNOWN),
            (HealthCheckMode::Http, Some(-1), UNKNOWN),
            (HealthCheckMode::Tcp, None, Ok(())),
            (HealthCheckMode::Tcp, Some(get), TCP),
            (HealthCheckMode::Tcp, Some(head), TCP),
            (HealthCheckMode::Tcp, Some(2), UNKNOWN),
        ] {
            assert_eq!(check(mode, method), expected, "{mode:?} {method:?}");
        }
    }

    /// The TOML `method` reaches the `AddCluster` order of an HTTP and of a
    /// TCP cluster, an absent one stays unset, and a method the probe does not
    /// have, or one beside `mode = "TCP"`, is refused at load.
    #[test]
    fn health_check_toml_method_reaches_the_add_cluster_order() {
        let parse = |protocol: &str, block: &str| {
            toml::from_str::<FileClusterConfig>(&format!(
                "protocol = \"{protocol}\"\nfrontends = []\nbackends = []\n[health_check]\n{block}"
            ))
        };
        let method = |protocol: &str, block: &str| -> Option<i32> {
            let orders = match parse(protocol, block)
                .expect("the cluster must parse")
                .to_cluster_config("checked", &HashSet::new())
                .expect("a valid health check builds")
            {
                ClusterConfig::Http(http) => http.generate_requests(),
                ClusterConfig::Tcp(tcp) => tcp.generate_requests(),
            }
            .expect("the orders must build");
            let Some(RequestType::AddCluster(cluster)) =
                orders.first().and_then(|order| order.request_type.as_ref())
            else {
                panic!("the orders must lead with an AddCluster");
            };
            let check = cluster.health_check.as_ref();
            check.expect("the health check must travel").method
        };

        for protocol in ["http", "tcp"] {
            assert_eq!(method(protocol, ""), None);
            assert_eq!(
                method(protocol, "method = \"GET\"\n"),
                Some(HealthCheckMethod::Get as i32)
            );
            assert_eq!(
                method(protocol, "method = \"HEAD\"\n"),
                Some(HealthCheckMethod::Head as i32)
            );
            for unknown in ["\"POST\"", "\"head\"", "1"] {
                assert!(
                    parse(protocol, &format!("method = {unknown}\n")).is_err(),
                    "{unknown} must not parse"
                );
            }
            assert!(
                matches!(
                    parse(protocol, "mode = \"TCP\"\nmethod = \"HEAD\"\n")
                        .expect("the cluster must parse")
                        .to_cluster_config("checked", &HashSet::new()),
                    Err(ConfigError::InvalidHealthCheck { .. })
                ),
                "a TCP probe sends no request: its method must be refused"
            );
        }
    }

    /// A record written before `method` existed loads without one, and a set
    /// one survives the state file (JSON) and the command socket (protobuf).
    #[test]
    fn health_check_method_defaults_to_unset_and_round_trips() {
        use prost::Message;

        let mut config = health_check_with_headers(&[]);
        config.method = Some(HealthCheckMethod::Head as i32);

        let mut value = serde_json::to_value(&config).expect("serialize");
        let back: HealthCheckConfig =
            serde_json::from_value(value.clone()).expect("the record loads");
        assert_eq!(back, config);
        let removed = value.as_object_mut().expect("an object").remove("method");
        assert!(removed.is_some(), "the key is serialized");
        let legacy: HealthCheckConfig = serde_json::from_value(value).expect("legacy record loads");
        assert_eq!(legacy.method, None);
        assert_eq!(legacy.method(), HealthCheckMethod::Get);

        let decoded = HealthCheckConfig::decode(config.encode_to_vec().as_slice());
        assert_eq!(decoded, Ok(config));
    }

    /// `:method HEAD` takes five bytes more than the static `:method GET`, and
    /// the refusal of a too large HTTP/2 block counts them.
    #[test]
    fn health_check_hpack_bound_counts_the_head_method() {
        let mut config = health_check_with_headers(&[("x", "")]);
        let value = HealthCheckHeaderValue {
            name: "x".to_owned(),
            value: b"v".to_vec(),
        };
        config.uri = "/".to_owned();
        let values = [value];
        // The longest URI that still fits with a GET.
        let spare = HEALTH_CHECK_MAX_HPACK_BLOCK - health_check_hpack_upper_bound(&config, &[1]);
        config.uri = format!("/{}", "a".repeat(spare - 2));
        assert_eq!(
            health_check_hpack_upper_bound(&config, &[1]),
            HEALTH_CHECK_MAX_HPACK_BLOCK
        );
        assert_eq!(
            validate_health_check_header_values(&config, &values),
            Ok(())
        );

        config.method = Some(HealthCheckMethod::Head as i32);
        assert_eq!(
            health_check_hpack_upper_bound(&config, &[1]),
            HEALTH_CHECK_MAX_HPACK_BLOCK + 5
        );
        assert_eq!(
            validate_health_check_header_values(&config, &values),
            Err("health check URI and headers may exceed the 16384-byte HTTP/2 probe block")
        );
        config.uri.truncate(config.uri.len() - 5);
        assert_eq!(
            validate_health_check_header_values(&config, &values),
            Ok(())
        );
    }

    /// Names, then values, through both validators a protected order meets.
    fn check_headers(headers: &[(&str, &str)]) -> Result<(), &'static str> {
        let config = health_check_with_headers(headers);
        validate_health_check_config(&config)?;
        let values: Vec<HealthCheckHeaderValue> = headers
            .iter()
            .map(|(name, value)| HealthCheckHeaderValue {
                name: (*name).to_owned(),
                value: value.as_bytes().to_vec(),
            })
            .collect();
        validate_health_check_header_values(&config, &values)
    }

    /// RFC 9113 §8.2.1: a field value must not begin or end with SP or HTAB.
    /// Direct protobuf and TOML values keep their exact bytes, so a value
    /// that would need trimming is refused rather than silently changed; an
    /// empty value and inner whitespace stay valid.
    #[test]
    fn health_check_header_value_refuses_leading_and_trailing_ows() {
        for value in [" v", "v ", "\tv", "v\t", " ", "\t", " v ", "a b \t"] {
            assert_eq!(
                check_headers(&[("x-a", value)]),
                Err("health check header value must not begin or end with a space or a tab"),
                "{value:?} must be refused"
            );
        }
        for value in ["", "v", "a b", "a\tb", "é ü", "\u{a0}v"] {
            assert_eq!(
                check_headers(&[("x-a", value)]),
                Ok(()),
                "{value:?} must be accepted"
            );
        }
    }

    /// Every refusal class of the custom health-check headers, and the edge
    /// each bound accepts.
    #[test]
    fn health_check_header_validation_covers_every_class() {
        let refused = |headers: &[(&str, &str)], reason: &str| {
            assert_eq!(
                check_headers(headers),
                Err(reason),
                "{headers:?} must be refused"
            );
        };

        // Accepted shapes: ordered, mixed case, empty value, tab inside,
        // obs-text (valid UTF-8 above 0x7F).
        assert_eq!(
            check_headers(&[
                ("Authorization", "Bearer t"),
                ("X-Empty", ""),
                ("x-tab", "a\tb"),
                ("x-utf8", "caf\u{e9} \u{1F600}"),
            ]),
            Ok(())
        );

        // TCP mode sends no request.
        let mut tcp = health_check_with_headers(&[("x-a", "1")]);
        tcp.mode = HealthCheckMode::Tcp as i32;
        assert_eq!(
            validate_health_check_config(&tcp),
            Err("health check headers apply to HTTP mode only: leave them unset with mode TCP")
        );

        // Count: 32 pass, 33 do not.
        let names: Vec<String> = (0..33).map(|i| format!("x-{i}")).collect();
        let many = |count: usize| -> Vec<(&str, &str)> {
            names[..count].iter().map(|n| (n.as_str(), "v")).collect()
        };
        assert_eq!(check_headers(&many(32)), Ok(()));
        refused(&many(33), "health check carries more than 32 headers");

        // Reserved names, whatever the case, and pseudo-header names.
        for name in [
            ":authority",
            ":x",
            "Host",
            "HOST",
            "connection",
            "Keep-Alive",
            "proxy-connection",
            "Transfer-Encoding",
            "content-length",
            "TE",
            "trailer",
            "upgrade",
            "Expect",
        ] {
            refused(
                &[(name, "v")],
                "health check header name is reserved for the probe or its framing",
            );
        }

        // Names that are not an RFC 9110 token.
        for name in [
            "",
            " x",
            "x ",
            "a b",
            "a:b",
            "caf\u{e9}",
            "a\r",
            "a\"b",
            "a(b",
        ] {
            refused(
                &[(name, "v")],
                "health check header name must be a non-empty RFC 9110 token",
            );
        }

        // Control bytes: CR, LF, NUL, other C0 except HTAB, DEL.
        for value in [
            "a\rb", "a\nb", "a\0b", "a\x01b", "a\x08b", "a\x0bb", "a\x1fb", "a\x7fb",
        ] {
            refused(
                &[("x-a", value)],
                "health check header value must not contain control bytes",
            );
        }

        // Duplicate names compare case-insensitively.
        refused(
            &[("X-Token", "1"), ("x-token", "2")],
            "health check header names must be unique, compared case-insensitively",
        );

        // The 8192-byte wire sum is name + value + 4 per header.
        let value_fits = "v".repeat(8192 - 1 - 4);
        assert_eq!(check_headers(&[("x", &value_fits)]), Ok(()));
        let value_over = "v".repeat(8192 - 1 - 4 + 1);
        refused(
            &[("x", &value_over)],
            "health check headers exceed 8192 bytes (name + value + 4 per header)",
        );

        // The HTTP/2 block bound counts the URI as well: the URI alone, or the
        // headers alone, pass; together they may exceed one HEADERS frame.
        let mut long_uri = health_check_with_headers(&[]);
        long_uri.uri = format!("/{}", "a".repeat(9000));
        assert_eq!(validate_health_check_config(&long_uri), Ok(()));
        long_uri.headers = vec![HealthCheckHeader {
            name: "x".to_owned(),
            fingerprint: String::new(),
        }];
        assert_eq!(validate_health_check_config(&long_uri), Ok(()));
        let carrier = HealthCheckHeaderValue {
            name: "x".to_owned(),
            value: "v".repeat(8000).into_bytes(),
        };
        assert_eq!(
            validate_health_check_header_values(&long_uri, &[carrier]),
            Err("health check URI and headers may exceed the 16384-byte HTTP/2 probe block")
        );

        // A value that does not follow its header's name, count or order is
        // refused, and so is one that is not UTF-8, without echoing either.
        let one = health_check_with_headers(&[("x-a", ""), ("x-b", "")]);
        let carrier = |name: &str, value: &[u8]| HealthCheckHeaderValue {
            name: name.to_owned(),
            value: value.to_vec(),
        };
        assert_eq!(
            validate_health_check_header_values(&one, &[carrier("x-a", b"1")]),
            Err("health check carries a header value count different from its header count")
        );
        assert_eq!(
            validate_health_check_header_values(
                &one,
                &[carrier("x-b", b"1"), carrier("x-a", b"2")]
            ),
            Err("health check header values must follow the order and names of the headers")
        );
        assert_eq!(
            validate_health_check_header_values(
                &one,
                &[carrier("x-a", b"1"), carrier("x-b", &[0xff])]
            ),
            Err("health check header value must be valid UTF-8")
        );
        // A fingerprint that is not one is no metadata.
        let mut spoofed = health_check_with_headers(&[("x-a", "")]);
        spoofed.headers[0].fingerprint = "not a fingerprint".to_owned();
        assert_eq!(
            validate_health_check_config(&spoofed),
            Err("health check header fingerprint is malformed")
        );
    }

    /// An older state record or peer carries no `headers`: it loads as an empty
    /// list. A list survives JSON (state file) and protobuf (command socket)
    /// round trips with its order and exact bytes.
    #[test]
    fn health_check_headers_default_empty_and_round_trip_in_order() {
        use prost::Message;

        let config = health_check_with_headers(&[
            ("Z-Last-Alphabetically", "1"),
            ("authorization", "Bearer \u{e9}\tx"),
            ("A-First-Alphabetically", ""),
        ]);

        // JSON without the key.
        let mut value = serde_json::to_value(&config).expect("serialize");
        value
            .as_object_mut()
            .expect("an object")
            .remove("headers")
            .expect("the key is serialized");
        let legacy: HealthCheckConfig = serde_json::from_value(value).expect("legacy record loads");
        assert!(legacy.headers.is_empty());

        // JSON round trip.
        let json = serde_json::to_string(&config).expect("serialize");
        let back: HealthCheckConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, config);
        assert_eq!(
            back.headers
                .iter()
                .map(|h| h.name.as_str())
                .collect::<Vec<_>>(),
            [
                "Z-Last-Alphabetically",
                "authorization",
                "A-First-Alphabetically"
            ]
        );

        // Protobuf: a message without field 10 decodes to an empty list, and
        // the list round-trips in order.
        let headerless = HealthCheckConfig {
            headers: Vec::new(),
            ..config.clone()
        };
        let decoded =
            HealthCheckConfig::decode(headerless.encode_to_vec().as_slice()).expect("decodes");
        assert!(decoded.headers.is_empty());
        let decoded =
            HealthCheckConfig::decode(config.encode_to_vec().as_slice()).expect("decodes");
        assert_eq!(decoded, config);
    }

    /// `[[clusters.<id>.health_check.headers]]` keeps array order down to the
    /// metadata and the `value_file` references, is held to the name
    /// validator, and is refused where it would become a bare `AddCluster`
    /// name with no value.
    ///
    /// Contract change: this test used to give each header a literal `value`
    /// and read the clear values back from `to_protected_parts`, whose exact
    /// bytes and OWS rules it checked here. A configuration now holds no value,
    /// only a `value_file` reference that is stored unread, so the order, the
    /// empty fingerprints, the bare-conversion refusal, the name and mode
    /// refusals and the unknown-key refusal are asserted on `to_parts`; the
    /// byte-exact value rules stay covered by `check_headers` and move to the
    /// moment the file is read.
    #[test]
    fn health_check_toml_headers_split_into_metadata_and_ordered_references() {
        let parse = |block: &str| {
            toml::from_str::<FileHealthCheckConfig>(&format!("uri = \"/health\"\n{block}"))
                .expect("the table parses")
        };

        let file = parse(
            "[[headers]]\nname = \"Z-Second\"\nvalue_file = \"/missing/z\"\n\
             [[headers]]\nname = \"Authorization\"\nvalue_file = \"rel/a\"\n\
             [[headers]]\nname = \"X-Empty\"\nvalue_file = \"/missing/e\"\n",
        );
        let (config, files) = file.to_parts().expect("a valid list builds");
        assert_eq!(
            config
                .headers
                .iter()
                .map(|h| (h.name.as_str(), h.fingerprint.as_str()))
                .collect::<Vec<_>>(),
            [("Z-Second", ""), ("Authorization", ""), ("X-Empty", "")],
            "metadata names the headers and carries no value or fingerprint"
        );
        assert_eq!(
            files
                .iter()
                .map(|f| (f.name.as_str(), f.value_file.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Z-Second", "/missing/z"),
                ("Authorization", "rel/a"),
                ("X-Empty", "/missing/e")
            ]
        );
        // The bare conversion would leave names no probe could fill in.
        assert_eq!(
            file.to_proto(),
            Err(
                "health check headers from the configuration file hold `value_file` references, which this conversion would lose: use `to_parts`"
            )
        );

        // No `headers` key: the bare conversion still works.
        let bare = parse("");
        assert!(bare.to_proto().expect("builds").headers.is_empty());
        assert!(bare.to_parts().expect("builds").1.is_empty());

        // Refusals: TCP mode, reserved name, duplicate name.
        for bad in [
            "mode = \"TCP\"\n[[headers]]\nname = \"x\"\nvalue_file = \"/v\"\n",
            "[[headers]]\nname = \"Host\"\nvalue_file = \"/v\"\n",
            "[[headers]]\nname = \"x\"\nvalue_file = \"/v\"\n\
             [[headers]]\nname = \"X\"\nvalue_file = \"/w\"\n",
        ] {
            assert!(parse(bad).to_parts().is_err(), "{bad:?} must be refused");
        }
        // An unknown table key is a parse error.
        assert!(
            toml::from_str::<FileHealthCheckConfig>(
                "uri = \"/\"\n[[headers]]\nname = \"x\"\nvalue_file = \"/v\"\nextra = 1\n"
            )
            .is_err()
        );
    }

    /// Marker planted in every value the protected-header tests must never
    /// see echoed back, and in the reference path that Debug must redact.
    const HEADER_SENTINEL: &str = "SENTINEL-HEADER-VALUE-7f3a91";
    const REF_SENTINEL: &str = "sentinel-ref-dir-9c1e42";

    /// A file cluster of `protocol` whose health check carries `headers`
    /// as `(name, value_file)` pairs, in order.
    fn value_file_cluster(protocol: &str, headers: &[(&str, &str)]) -> FileClusterConfig {
        let tables: String = headers
            .iter()
            .map(|(name, path)| {
                format!("[[health_check.headers]]\nname = \"{name}\"\nvalue_file = \"{path}\"\n")
            })
            .collect();
        toml::from_str(&format!(
            "protocol = \"{protocol}\"\nfrontends = []\nbackends = []\n\
             [health_check]\nuri = \"/health\"\n{tables}"
        ))
        .expect("a value_file reference parses")
    }

    /// The JSON view of a built cluster, for asserting on serialized
    /// field names and order.
    fn cluster_json(cluster: &ClusterConfig) -> serde_json::Value {
        match cluster {
            ClusterConfig::Http(http) => serde_json::to_value(http),
            ClusterConfig::Tcp(tcp) => serde_json::to_value(tcp),
        }
        .expect("a cluster serializes")
    }

    /// `value_file` is a reference: it is kept unchanged and in order, never
    /// opened (the paths below cannot exist), and reaches both cluster kinds
    /// next to the name-only metadata, through a `Config` serde round trip.
    #[test]
    fn health_check_value_file_is_kept_unopened_in_order_for_http_and_tcp() {
        let missing_a = format!("/{REF_SENTINEL}/missing/a.secret");
        let missing_b = format!("relative/../{REF_SENTINEL}/b.secret");
        let headers = [
            ("Z-Second", missing_a.as_str()),
            ("Authorization", &missing_b),
        ];

        for protocol in ["http", "tcp"] {
            let file = value_file_cluster(protocol, &headers);
            let cluster = file
                .to_cluster_config("checked", &HashSet::new())
                .expect("a reference to a missing file builds: nothing opens it");
            let json = cluster_json(&cluster);

            let metadata: Vec<(&str, &str)> = json["health_check"]["headers"]
                .as_array()
                .expect("the metadata lists the headers")
                .iter()
                .map(|h| {
                    (
                        h["name"].as_str().expect("a name"),
                        h["fingerprint"].as_str().expect("a fingerprint"),
                    )
                })
                .collect();
            assert_eq!(
                metadata,
                [("Z-Second", ""), ("Authorization", "")],
                "{protocol}: ordered names, empty fingerprints"
            );
            assert_eq!(
                json["health_check_header_files"],
                serde_json::json!([
                    { "name": "Z-Second", "value_file": missing_a },
                    { "name": "Authorization", "value_file": missing_b },
                ]),
                "{protocol}: references are stored unchanged and in order"
            );

            let mut config = Config::default();
            config
                .clusters
                .insert("checked".to_owned(), cluster.clone());
            let text = serde_json::to_string(&config).expect("a Config serializes");
            let back: Config = serde_json::from_str(&text).expect("a Config deserializes");
            assert_eq!(
                back.clusters.get("checked"),
                Some(&cluster),
                "{protocol}: references survive Config serde"
            );
        }

        // A cluster without headers carries no reference.
        let bare: FileClusterConfig = toml::from_str(
            "protocol = \"http\"\nfrontends = []\nbackends = []\n[health_check]\nuri = \"/\"\n",
        )
        .expect("parses");
        let built = bare
            .to_cluster_config("bare", &HashSet::new())
            .expect("builds");
        assert_eq!(
            cluster_json(&built)["health_check_header_files"],
            serde_json::json!([])
        );
    }

    /// The old `value = "<secret>"` key and every other shape but a
    /// `value_file` reference are refused, and neither the parse diagnostic
    /// nor Debug echoes a value or a reference path.
    #[test]
    fn health_check_header_refuses_a_literal_or_env_value_and_never_echoes() {
        let parse = |table: &str| {
            toml::from_str::<FileHealthCheckConfig>(&format!("uri = \"/\"\n[[headers]]\n{table}\n"))
        };

        for bad in [
            format!("name = \"x\"\nvalue = \"{HEADER_SENTINEL}\""),
            format!("name = \"x\"\nvalue_env = \"{HEADER_SENTINEL}\""),
            "name = \"x\"".to_owned(),
            "value_file = \"/p\"".to_owned(),
            format!("name = \"x\"\nvalue_file = \"/p\"\nvalue = \"{HEADER_SENTINEL}\""),
            format!("name = \"x\"\nvalue_file = \"/p\"\nvalue_env = \"{HEADER_SENTINEL}\""),
            format!("name = \"x\"\nvalue_file = \"/p\"\nextra = \"{HEADER_SENTINEL}\""),
            format!("name = \"x\"\nvalue_file = 12\nextra = \"{HEADER_SENTINEL}\""),
        ] {
            let error = parse(&bad).expect_err(&format!("{bad:?} must be refused"));
            let diagnostic = toml_error_diagnostic("/etc/sozu.toml", &error);
            assert!(
                !diagnostic.contains(HEADER_SENTINEL),
                "the diagnostic must not echo a value: {diagnostic}"
            );
        }

        let accepted = parse(&format!("name = \"x\"\nvalue_file = \"/{REF_SENTINEL}/v\""))
            .expect("a name and a value_file parse");
        assert_eq!(accepted.headers.len(), 1);
        let debug = format!("{accepted:?}");
        assert!(
            !debug.contains(REF_SENTINEL),
            "Debug must redact the reference path: {debug}"
        );
    }

    /// The main process applies value files itself, so no `WorkerRequest` may leave a
    /// cluster whose header values live in files: the refusal is static, comes
    /// before any order is returned, and names no reference. A cluster without
    /// headers keeps generating its orders.
    #[test]
    fn health_check_value_file_cluster_generates_no_worker_request() {
        for protocol in ["http", "tcp"] {
            let path = format!("/{REF_SENTINEL}/v");
            let file = value_file_cluster(protocol, &[("x-token", &path)]);
            let cluster = file
                .to_cluster_config("guarded", &HashSet::new())
                .expect("builds");

            let direct = cluster
                .generate_requests()
                .expect_err("no order may carry a name without its value");
            assert!(
                matches!(direct, ConfigError::InvalidHealthCheck { .. }),
                "{protocol}: {direct:?}"
            );

            let mut config = Config::default();
            config.clusters.insert("guarded".to_owned(), cluster);
            let error = config
                .generate_config_messages()
                .expect_err("the whole generation is refused before any order is returned");
            let shown = format!("{error} {error:?}");
            assert!(
                matches!(error, ConfigError::InvalidHealthCheck { .. })
                    && shown.contains("guarded")
                    && !shown.contains(REF_SENTINEL),
                "{protocol}: {shown}"
            );
        }

        let headerless: FileClusterConfig = toml::from_str(
            "protocol = \"http\"\nfrontends = []\nbackends = []\n[health_check]\nuri = \"/\"\n",
        )
        .expect("parses");
        let cluster = headerless
            .to_cluster_config("plain", &HashSet::new())
            .expect("builds");
        assert!(cluster.generate_requests().is_ok());
    }

    #[test]
    fn multiple_listeners_generate_correct_worker_requests() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            activate_listeners = true

            [[listeners]]
            protocol = "http"
            address = "172.16.20.1:80"
            expect_proxy = true

            [[listeners]]
            protocol = "http"
            address = "10.22.0.1:80"
            expect_proxy = false
        "#;

        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");

        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("Could not build config");

        let messages = config
            .generate_config_messages()
            .expect("Could not generate config messages");

        let add_listener_count = messages
            .iter()
            .filter(|m| {
                matches!(
                    m.content.request_type,
                    Some(RequestType::AddHttpListener(_))
                )
            })
            .count();

        let activate_listener_count = messages
            .iter()
            .filter(|m| {
                matches!(
                    m.content.request_type,
                    Some(RequestType::ActivateListener(ActivateListener {
                        proxy,
                        ..
                    })) if proxy == ListenerType::Http as i32
                )
            })
            .count();

        assert_eq!(add_listener_count, 2);
        assert_eq!(activate_listener_count, 2);
    }

    /// The path rules of one hostname may be declared in several clusters,
    /// a worker appends them in the order they come and which rule answers
    /// depends on it. The clusters used to come in `HashMap` order, so the
    /// same file could protect `/admin` on one start and not on the next.
    /// They now come in cluster id order, and the frontends of one cluster
    /// in the order the file lists them.
    ///
    /// To SEE THIS RED: in `Config::generate_config_messages`, iterate
    /// `self.clusters.values()` again (eight clusters come sorted by chance
    /// once in 40320 runs).
    #[test]
    fn clusters_are_generated_in_cluster_id_order_and_frontends_in_file_order() {
        let ids = [
            "golf", "alpha", "hotel", "charlie", "foxtrot", "bravo", "echo", "delta",
        ];
        let mut toml_content = String::from(
            r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:8080"
            "#,
        );
        for id in ids {
            toml_content.push_str(&format!(
                r#"
            [clusters.{id}]
            protocol = "http"
            frontends = [
              {{ address = "0.0.0.0:8080", hostname = "e.test", path = "/{id}/z" }},
              {{ address = "0.0.0.0:8080", hostname = "e.test", path = "/{id}/a" }},
            ]
            backends = [ {{ address = "127.0.0.1:1026" }} ]
            "#
            ));
        }
        let file_config: FileConfig =
            toml::from_str(&toml_content).expect("Could not parse TOML config");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("Could not build config");

        let messages = config
            .generate_config_messages()
            .expect("Could not generate config messages");

        let mut sorted = ids.map(String::from);
        sorted.sort();
        let clusters: Vec<String> = messages
            .iter()
            .filter_map(|m| match &m.content.request_type {
                Some(RequestType::AddCluster(cluster)) => Some(cluster.cluster_id.to_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(clusters, sorted);

        let frontends: Vec<String> = messages
            .iter()
            .filter_map(|m| match &m.content.request_type {
                Some(RequestType::AddHttpFrontend(front)) => Some(front.path.value.to_owned()),
                _ => None,
            })
            .collect();
        let expected: Vec<String> = sorted
            .iter()
            .flat_map(|id| [format!("/{id}/z"), format!("/{id}/a")])
            .collect();
        assert_eq!(frontends, expected);
    }

    #[test]
    fn documented_udp_dns_example_loads_and_emits_udp_requests() {
        // The DNS example from doc/configure.md ("#### UDP clusters"): a
        // `protocol = "udp"` listener + a `protocol = "tcp"` cluster whose
        // frontend points at that UDP listener address, with datagram knobs
        // under `[clusters.dns.udp]`. This must load without a
        // `WrongFrontendProtocol` error and emit an `AddUdpListener` and an
        // `AddUdpFrontend` (not `AddTcpFrontend`).
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            activate_listeners = true

            [[listeners]]
            protocol = "udp"
            address  = "0.0.0.0:53"

            [clusters.dns]
            protocol       = "tcp"
            load_balancing = "HRW"
            fail_open      = true
            frontends = [
              { address = "0.0.0.0:53" }
            ]
            backends = [
              { address = "10.0.0.10:53" },
              { address = "10.0.0.11:53" }
            ]

            [clusters.dns.udp]
            affinity_key        = "SOURCE_IP"
            responses           = 1
            requests            = 0
            send_proxy_protocol = true

            [clusters.dns.udp.health]
            mode      = "TCP_PROBE"
            tcp_port  = 53
            rise      = 2
            fall      = 3
        "#;

        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse documented DNS TOML");

        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("documented UDP DNS example must load without WrongFrontendProtocol");

        // The UDP listener was registered.
        assert_eq!(
            config.udp_listeners.len(),
            1,
            "the protocol=\"udp\" listener must be built"
        );

        let messages = config
            .generate_config_messages()
            .expect("Could not generate config messages");

        let add_udp_listener_count = messages
            .iter()
            .filter(|m| matches!(m.content.request_type, Some(RequestType::AddUdpListener(_))))
            .count();
        assert_eq!(
            add_udp_listener_count, 1,
            "must emit exactly one AddUdpListener"
        );

        let add_udp_frontend_count = messages
            .iter()
            .filter(|m| matches!(m.content.request_type, Some(RequestType::AddUdpFrontend(_))))
            .count();
        assert_eq!(
            add_udp_frontend_count, 1,
            "the cluster frontend on the UDP listener must emit AddUdpFrontend"
        );

        // It must NOT have been emitted as a TCP frontend.
        let add_tcp_frontend_count = messages
            .iter()
            .filter(|m| matches!(m.content.request_type, Some(RequestType::AddTcpFrontend(_))))
            .count();
        assert_eq!(
            add_tcp_frontend_count, 0,
            "a UDP-listener-addressed frontend must not be emitted as AddTcpFrontend"
        );

        // The AddUdpFrontend carries the cluster id and address.
        let udp_frontend = messages
            .iter()
            .find_map(|m| match &m.content.request_type {
                Some(RequestType::AddUdpFrontend(f)) => Some(f),
                _ => None,
            })
            .expect("AddUdpFrontend must be present");
        assert_eq!(udp_frontend.cluster_id, "dns");
        assert_eq!(
            SocketAddr::from(udp_frontend.address),
            "0.0.0.0:53".parse().unwrap()
        );

        // The UDP cluster knobs from [clusters.dns.udp] survive onto the
        // AddCluster request.
        let cluster = messages
            .iter()
            .find_map(|m| match &m.content.request_type {
                Some(RequestType::AddCluster(c)) if c.cluster_id == "dns" => Some(c),
                _ => None,
            })
            .expect("AddCluster for 'dns' must be present");
        let udp = cluster
            .udp
            .as_ref()
            .expect("[clusters.dns.udp] block must carry onto the cluster");
        assert_eq!(udp.responses, Some(1));
    }

    /// The `interface` key round-trips from the TOML file into every
    /// listener config and its activation, and a listener that omits it keeps
    /// `interface = None` — today's behaviour. Two listeners may share an
    /// address on different interfaces; the same (address, interface) twice is
    /// still a duplicate.
    #[test]
    fn listener_interface_round_trips_from_the_config_file() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            activate_listeners = true

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:8080"
            interface = "wg0"

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:8080"
            interface = "lo"

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:8081"

            [[listeners]]
            protocol = "https"
            address = "0.0.0.0:8443"
            interface = "wg0"

            [[listeners]]
            protocol = "tcp"
            address = "0.0.0.0:9000"
            interface = "wg0"

            [[listeners]]
            protocol = "udp"
            address = "0.0.0.0:5353"
            interface = "wg0"
        "#;

        let file_config: FileConfig =
            toml::from_str(toml_content).expect("the interface key must parse");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("listeners on one address with different interfaces must build");

        let http: Vec<(String, Option<&str>)> = config
            .http_listeners
            .iter()
            .map(|l| {
                (
                    SocketAddr::from(l.address).to_string(),
                    l.interface.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            http,
            vec![
                ("0.0.0.0:8080".to_owned(), Some("wg0")),
                ("0.0.0.0:8080".to_owned(), Some("lo")),
                ("0.0.0.0:8081".to_owned(), None),
            ]
        );
        assert_eq!(config.https_listeners[0].interface.as_deref(), Some("wg0"));
        assert_eq!(config.tcp_listeners[0].interface.as_deref(), Some("wg0"));
        assert_eq!(config.udp_listeners[0].interface.as_deref(), Some("wg0"));

        let activations: Vec<Option<String>> = config
            .generate_config_messages()
            .expect("generate the config messages")
            .into_iter()
            .filter_map(|request| match request.content.request_type {
                Some(RequestType::ActivateListener(activate)) => Some(activate.interface),
                _ => None,
            })
            .collect();
        assert_eq!(
            activations,
            vec![
                Some("wg0".to_owned()),
                Some("lo".to_owned()),
                None,
                Some("wg0".to_owned()),
                Some("wg0".to_owned()),
                Some("wg0".to_owned()),
            ]
        );

        let duplicate = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:8080"
            interface = "wg0"

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:8080"
            interface = "wg0"
        "#;
        let file_config: FileConfig = toml::from_str(duplicate).expect("parse");
        assert!(
            ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .is_err(),
            "the same (address, interface) twice must be refused"
        );
    }

    /// An interface name the kernel would refuse is reported at config load,
    /// naming the listener and the interface.
    #[test]
    fn invalid_listener_interface_rejected_at_config_load() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:8080"
            interface = "wg/0"
        "#;
        let file_config: FileConfig = toml::from_str(toml_content).expect("parse");
        let error = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect_err("an invalid interface name must be refused");
        let message = error.to_string();
        assert!(message.contains("0.0.0.0:8080"), "{message}");
        assert!(message.contains("wg/0"), "{message}");
    }

    #[test]
    fn duplicate_listener_address_rejected() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:80"

            [[listeners]]
            protocol = "http"
            address = "0.0.0.0:80"
        "#;

        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");

        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();

        assert!(
            result.is_err(),
            "Should reject duplicate listener addresses"
        );
    }

    #[test]
    fn buffer_size_below_h2_minimum_rejected() {
        // Default ALPN ["h2", "http/1.1"] + buffer_size = 8192 must error.
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            buffer_size = 8192

            [[listeners]]
            protocol = "https"
            address = "127.0.0.1:8443"
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        match result {
            Err(ConfigError::BufferSizeTooSmallForH2 {
                buffer_size: 8192,
                minimum: 16_393,
                listeners: 1,
            }) => {}
            other => panic!("expected BufferSizeTooSmallForH2, got {other:?}"),
        }
    }

    #[test]
    fn buffer_size_below_h2_minimum_accepted_when_no_h2_listener() {
        // Drop "h2" from ALPN — buffer_size = 8192 is now valid.
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            buffer_size = 8192

            [[listeners]]
            protocol = "https"
            address = "127.0.0.1:8443"
            alpn_protocols = ["http/1.1"]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        assert!(
            result.is_ok(),
            "non-H2 HTTPS listener with sub-16393 buffer should be accepted: {result:?}"
        );
    }

    /// Load a file made of `limits`, one listener for each protocol of
    /// `listeners`, and `clusters`.
    fn load_with_limits(
        limits: &str,
        listeners: &[&str],
        clusters: &str,
    ) -> Result<Config, ConfigError> {
        let mut toml_content =
            format!("command_socket = \"/tmp/sozu_test.sock\"\nworker_count = 1\n{limits}\n");
        for (index, protocol) in listeners.iter().enumerate() {
            toml_content.push_str(&format!(
                "[[listeners]]\nprotocol = \"{protocol}\"\naddress = \"127.0.0.1:{}\"\n",
                8080 + index
            ));
        }
        toml_content.push_str(clusters);
        let file_config: FileConfig =
            toml::from_str(&toml_content).expect("Could not parse TOML config");
        ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config()
    }

    /// A worker closes every HTTP, HTTPS and TCP connection when
    /// `max_connections` or `max_buffers` has no room for one, and panics at
    /// startup without a buffer. The file is refused, whatever else it serves,
    /// and the lowest values that leave room for a session are not.
    ///
    /// TO SEE THIS RED: in `ConfigBuilder::into_config`, drop either check, one
    /// of the three lists of listeners, or take `BUFFERS_PER_SESSION` as one.
    #[test]
    fn a_limit_without_room_for_a_session_is_rejected() {
        // The listener of a frontend is created when the file declares none.
        let implicit_listener = r#"
            [clusters.api]
            protocol = "http"
            frontends = [ { address = "127.0.0.1:8080", hostname = "example.com" } ]
            backends = [ { address = "127.0.0.1:9090" } ]
        "#;
        for (listeners, clusters) in [
            (&["http"][..], ""),
            (&["https"], ""),
            (&["tcp"], ""),
            (&["udp", "tcp"], ""),
            (&[], implicit_listener),
        ] {
            for (limit, expected_key, expected_value, expected_minimum) in [
                ("max_buffers = 0", "max_buffers", 0, 2),
                ("max_buffers = 1", "max_buffers", 1, 2),
                ("max_connections = 0", "max_connections", 0, 1),
            ] {
                match load_with_limits(limit, listeners, clusters) {
                    Err(
                        ref error @ ConfigError::NoRoomForASession {
                            key,
                            value,
                            minimum,
                            ..
                        },
                    ) => {
                        assert_eq!(
                            (key, value, minimum),
                            (expected_key, expected_value, expected_minimum)
                        );
                        let message = error.to_string();
                        assert!(message.contains(limit), "{message}");
                        assert!(
                            message.contains(&format!("{expected_minimum} or more")),
                            "{message}"
                        );
                    }
                    other => panic!("{limit} beside {listeners:?} must be refused, got {other:?}"),
                }
            }
            let lowest =
                load_with_limits("max_buffers = 2\nmax_connections = 1", listeners, clusters);
            assert!(
                lowest.is_ok(),
                "one session fits beside {listeners:?}: {lowest:?}"
            );
        }
    }

    /// UDP flows take no buffer of the pool and are no connection, so a worker
    /// that only serves UDP works with limits that let no session in. A file
    /// without a listener does not tell what the worker will serve, and keeps
    /// them too. Neither worker starts without a buffer.
    ///
    /// TO SEE THIS RED: in `ConfigBuilder::into_config`, check the limits
    /// whatever the listeners, or refuse no `max_buffers = 0` without one that
    /// takes sessions.
    #[test]
    fn a_limit_that_udp_does_not_use_is_accepted_without_another_listener() {
        for listeners in [&["udp"][..], &[]] {
            for limit in ["max_buffers = 1", "max_connections = 0"] {
                let accepted = load_with_limits(limit, listeners, "");
                assert!(
                    accepted.is_ok(),
                    "{limit} beside {listeners:?} closes no connection: {accepted:?}"
                );
            }
            let refused = load_with_limits("max_buffers = 0", listeners, "");
            assert!(
                matches!(
                    refused,
                    Err(ConfigError::NoRoomForASession {
                        key: "max_buffers",
                        value: 0,
                        ..
                    })
                ),
                "a worker cannot start without a buffer, beside {listeners:?} either: {refused:?}"
            );
        }
    }

    /// An HTTP listener with `h2c_prior_knowledge` runs the H2 mux, so it is
    /// held to the H2 minimum buffer size like an HTTPS listener advertising
    /// `h2` (sozu-proxy/sozu#1911); without the flag the same buffer is fine.
    #[test]
    fn buffer_size_below_h2_minimum_rejected_for_an_h2c_http_listener() {
        let parse = |h2c: bool| {
            let toml_content = format!(
                r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            buffer_size = 8192

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"
            h2c_prior_knowledge = {h2c}
        "#
            );
            let file_config: FileConfig =
                toml::from_str(&toml_content).expect("Could not parse TOML config");
            ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config()
        };
        match parse(true) {
            Err(ConfigError::BufferSizeTooSmallForH2 {
                buffer_size: 8192,
                minimum: 16_393,
                listeners: 1,
            }) => {}
            other => panic!("expected BufferSizeTooSmallForH2, got {other:?}"),
        }
        let accepted = parse(false);
        assert!(
            accepted.is_ok(),
            "an HTTP/1-only HTTP listener with a sub-16393 buffer must be accepted: {accepted:?}"
        );
    }

    fn command_socket_mode_of(mode_line: &str) -> Result<Config, ConfigError> {
        let toml_content = format!(
            r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            {mode_line}
        "#
        );
        let file_config: FileConfig =
            toml::from_str(&toml_content).expect("Could not parse TOML config");
        ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config()
    }

    #[test]
    fn command_socket_mode_defaults_to_0600() {
        let config = command_socket_mode_of("").expect("config without the key must load");
        assert_eq!(config.command_socket_mode, 0o600);
        assert_eq!(DEFAULT_COMMAND_SOCKET_MODE, 0o600);
    }

    #[test]
    fn command_socket_mode_accepts_octal_strings() {
        for (value, expected) in [
            ("0660", 0o660),
            ("660", 0o660),
            ("0600", 0o600),
            ("0666", 0o666),
            ("777", 0o777),
            ("0777", 0o777),
            ("600", 0o600),
            ("0640", 0o640),
        ] {
            let config = command_socket_mode_of(&format!("command_socket_mode = \"{value}\""))
                .unwrap_or_else(|e| panic!("{value:?} must load: {e}"));
            assert_eq!(config.command_socket_mode, expected, "{value:?}");
        }
    }

    #[test]
    fn command_socket_mode_rejects_invalid_values() {
        for value in [
            "", "8", "0668", "abc", "0o660", "0x1b6", "-660", "+660", " 660", "660 ", "1660",
            "2770", "4755", "7777", "01000", "00660", "0", "0000", "0066", "0200", "0400", "0466",
        ] {
            match command_socket_mode_of(&format!("command_socket_mode = \"{value}\"")) {
                Err(ConfigError::InvalidCommandSocketMode {
                    value: rejected, ..
                }) => {
                    assert_eq!(rejected, value)
                }
                other => panic!("{value:?} must be rejected, got {other:?}"),
            }
        }
    }

    #[test]
    fn command_socket_mode_rejects_a_toml_integer() {
        // `660` as a TOML integer is decimal 660 = 0o1224: refuse the type
        // rather than guess which base the operator meant. The refusal is a
        // TOML deserialization error, raised before `parse_command_socket_mode`.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "command_socket = \"/tmp/sozu_test.sock\"\ncommand_socket_mode = 660\n",
        )
        .expect("write config");
        match FileConfig::load_from_path(path.to_str().expect("utf-8 path")) {
            Err(ConfigError::DeserializeToml(message)) => assert!(
                message.contains("config.toml") && message.contains(" at bytes "),
                "the diagnostic keeps the path and the byte range: {message}"
            ),
            other => panic!("an integer mode must fail as DeserializeToml, got {other:?}"),
        }
    }

    #[test]
    fn config_without_command_socket_mode_deserializes_to_0600() {
        // An upgrade snapshot written by a main process that predates the key
        // carries a `Config` without it.
        let mut encoded = serde_json::to_value(Config::default()).expect("serialize Config");
        encoded
            .as_object_mut()
            .expect("Config serializes to an object")
            .remove("command_socket_mode")
            .expect("Config serializes command_socket_mode");
        let decoded: Config = serde_json::from_value(encoded).expect("deserialize Config");
        assert_eq!(decoded.command_socket_mode, 0o600);
    }

    #[test]
    fn command_buffer_size_exceeds_max_rejected() {
        // command_buffer_size > max_command_buffer_size must be rejected at load
        // (sozu-proxy/sozu#1416): otherwise the real command Channel::new starts its
        // front/back buffers larger than the ceiling max_buffer_size is supposed to
        // enforce.
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            command_buffer_size = 2000000
            max_command_buffer_size = 1000000
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        match result {
            Err(ConfigError::CommandBufferSizeExceedsMax {
                command_buffer_size: 2_000_000,
                max_command_buffer_size: 1_000_000,
            }) => {}
            other => panic!("expected CommandBufferSizeExceedsMax, got {other:?}"),
        }
    }

    #[test]
    fn command_buffer_size_equal_to_max_accepted() {
        // The boundary itself (command_buffer_size == max_command_buffer_size) must
        // load: `Channel::new` allocates exactly at the ceiling, never above it.
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            command_buffer_size = 1000000
            max_command_buffer_size = 1000000
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        assert!(
            result.is_ok(),
            "command_buffer_size == max_command_buffer_size should be accepted: {result:?}"
        );
    }

    #[test]
    fn buffer_size_at_h2_minimum_accepted() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            buffer_size = 16393

            [[listeners]]
            protocol = "https"
            address = "127.0.0.1:8443"
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        assert!(
            result.is_ok(),
            "buffer_size at the H2 minimum should be accepted: {result:?}"
        );
    }

    /// Each of the three files given to the builder is found in its own field
    /// of the listener.
    ///
    /// TO SEE THIS RED: write to `certificate` in
    /// `ListenerBuilder::with_certificate_chain`. The listener then has the
    /// chain as its certificate, and no chain.
    #[test]
    fn a_listener_built_with_a_certificate_a_chain_and_a_key_holds_all_three() {
        let pem =
            |body: &str| format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = |name: &str| dir.path().join(name).display().to_string();
        std::fs::write(path("certificate.pem"), pem("bGVhZg==")).expect("write the certificate");
        std::fs::write(
            path("chain.pem"),
            format!("{}\n{}\n", pem("b25l"), pem("dHdv")),
        )
        .expect("write the chain");
        std::fs::write(path("key.pem"), "the key").expect("write the key");

        let mut builder = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
        builder
            .with_certificate(path("certificate.pem"))
            .with_certificate_chain(path("chain.pem"))
            .with_key(path("key.pem"));
        let listener = builder.to_tls(None).expect("to_tls should succeed");

        assert_eq!(listener.certificate, Some(pem("bGVhZg==")));
        assert_eq!(listener.certificate_chain, [pem("b25l"), pem("dHdv")]);
        assert_eq!(listener.key.as_deref(), Some("the key"));
    }

    #[test]
    fn alpn_protocols_default() {
        let mut builder = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
        let config = builder.to_tls(None).expect("to_tls should succeed");
        assert_eq!(config.alpn_protocols, vec!["h2", "http/1.1"]);
    }

    #[test]
    fn alpn_protocols_custom() {
        let mut builder = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
        builder.with_alpn_protocols(Some(vec!["http/1.1".to_owned()]));
        let config = builder.to_tls(None).expect("to_tls should succeed");
        assert_eq!(config.alpn_protocols, vec!["http/1.1"]);
    }

    #[test]
    fn alpn_protocols_invalid_rejected() {
        let mut builder = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
        builder.with_alpn_protocols(Some(vec!["h3".to_owned()]));
        let result = builder.to_tls(None);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("h3"),
            "error should mention the invalid protocol: {err}"
        );
    }

    #[test]
    fn alpn_protocols_empty_uses_default() {
        let mut builder = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
        builder.with_alpn_protocols(Some(vec![]));
        let config = builder.to_tls(None).expect("to_tls should succeed");
        assert_eq!(config.alpn_protocols, vec!["h2", "http/1.1"]);
    }

    #[test]
    fn alpn_protocols_deduplicated() {
        let mut builder = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
        builder.with_alpn_protocols(Some(vec![
            "h2".to_owned(),
            "h2".to_owned(),
            "http/1.1".to_owned(),
        ]));
        let config = builder.to_tls(None).expect("to_tls should succeed");
        assert_eq!(config.alpn_protocols, vec!["h2", "http/1.1"]);
    }

    #[test]
    fn alpn_protocols_order_preserved() {
        let mut builder = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
        builder.with_alpn_protocols(Some(vec!["http/1.1".to_owned(), "h2".to_owned()]));
        let config = builder.to_tls(None).expect("to_tls should succeed");
        assert_eq!(config.alpn_protocols, vec!["http/1.1", "h2"]);
    }

    /// CRLF or NUL in a `[[clusters.<id>.frontends.headers]]` value
    /// would let an operator-supplied config splice arbitrary
    /// header / request lines into the H1 wire on the backend side
    /// (CWE-113). The H2 emission path filters at runtime; we reject
    /// at config-load time as a defense in depth.
    #[test]
    fn parse_header_edit_rejects_crlf_in_value() {
        let entry = HeaderEditConfig {
            position: "request".to_owned(),
            key: "X-Test".to_owned(),
            value: "value\r\nEvil-Header: stolen".to_owned(),
        };
        let err = parse_header_edit(0, &entry).expect_err("CRLF in value must be rejected");
        match err {
            ConfigError::InvalidHeaderBytes { index, field } => {
                assert_eq!(index, 0);
                assert_eq!(field, "value");
            }
            other => panic!("expected InvalidHeaderBytes, got {other:?}"),
        }
    }

    #[test]
    fn parse_header_edit_rejects_lf_in_key() {
        let entry = HeaderEditConfig {
            position: "response".to_owned(),
            key: "X-\nTest".to_owned(),
            value: "ok".to_owned(),
        };
        let err = parse_header_edit(2, &entry).expect_err("LF in key must be rejected");
        match err {
            ConfigError::InvalidHeaderBytes { index, field } => {
                assert_eq!(index, 2);
                assert_eq!(field, "key");
            }
            other => panic!("expected InvalidHeaderBytes, got {other:?}"),
        }
    }

    #[test]
    fn parse_header_edit_rejects_nul() {
        let entry = HeaderEditConfig {
            position: "both".to_owned(),
            key: "X-Test".to_owned(),
            value: "with\0nul".to_owned(),
        };
        assert!(matches!(
            parse_header_edit(0, &entry),
            Err(ConfigError::InvalidHeaderBytes { .. })
        ));
    }

    /// Horizontal tab `\t` (0x09) is permitted in field values per
    /// RFC 9110 §5.5 (folded-header obs-fold parts). The value-side
    /// validator must NOT reject it — otherwise legitimate operator
    /// configs (e.g. `Authorization: Basic\tCREDENTIALS`) become
    /// unusable. The key-side validator IS stricter (token grammar).
    #[test]
    fn parse_header_edit_accepts_tab_in_value() {
        let entry = HeaderEditConfig {
            position: "request".to_owned(),
            key: "X-Test".to_owned(),
            value: "with\ttab".to_owned(),
        };
        let header = parse_header_edit(0, &entry).expect("tab in value must be accepted");
        assert_eq!(header.val, "with\ttab");
    }

    /// Header NAMES follow `token` grammar per RFC 9110 §5.1. HTAB and
    /// SP are NOT tchar; the key-side validator must reject them even
    /// though the value-side validator permits HTAB. Without this,
    /// an operator entry like `key = "Host\t"` would emit `Host\t: …`
    /// on the H1 wire and produce an invalid (but parser-tolerant)
    /// header line that some backends silently accept as `Host:`.
    #[test]
    fn parse_header_edit_rejects_tab_in_key() {
        let entry = HeaderEditConfig {
            position: "request".to_owned(),
            key: "Host\t".to_owned(),
            value: "ok".to_owned(),
        };
        let err = parse_header_edit(0, &entry).expect_err("HTAB in key must be rejected");
        match err {
            ConfigError::InvalidHeaderBytes { field, .. } => assert_eq!(field, "key"),
            other => panic!("expected InvalidHeaderBytes{{field=\"key\"}}, got {other:?}"),
        }
    }

    #[test]
    fn parse_header_edit_rejects_space_in_key() {
        let entry = HeaderEditConfig {
            position: "request".to_owned(),
            key: "X Test".to_owned(),
            value: "ok".to_owned(),
        };
        let err = parse_header_edit(0, &entry).expect_err("SP in key must be rejected");
        assert!(matches!(err, ConfigError::InvalidHeaderBytes { .. }));
    }

    #[test]
    fn parse_header_edit_rejects_empty_key() {
        let entry = HeaderEditConfig {
            position: "request".to_owned(),
            key: String::new(),
            value: "ok".to_owned(),
        };
        let err = parse_header_edit(0, &entry).expect_err("empty key must be rejected");
        assert!(matches!(
            err,
            ConfigError::InvalidHeaderBytes { field: "key", .. }
        ));
    }

    #[test]
    fn parse_header_edit_accepts_clean_value() {
        let entry = HeaderEditConfig {
            position: "request".to_owned(),
            key: "X-Tenant".to_owned(),
            value: "alpha".to_owned(),
        };
        let header = parse_header_edit(0, &entry).expect("clean value must be accepted");
        assert_eq!(header.key, "X-Tenant");
        assert_eq!(header.val, "alpha");
    }

    /// A bare string with no scheme prefix is the inline literal body.
    /// This is the common case — short canned responses inline in TOML
    /// or a `--answer` flag, no disk I/O.
    #[test]
    fn resolve_answer_source_bare_string_is_literal() {
        let body = resolve_answer_source("HTTP/1.1 503 Service Unavailable\r\n\r\nbusy")
            .expect("bare-string source must resolve");
        assert_eq!(body, "HTTP/1.1 503 Service Unavailable\r\n\r\nbusy");
    }

    #[test]
    fn resolve_answer_source_empty_string_is_legitimate() {
        let body = resolve_answer_source("").expect("empty source must resolve");
        assert_eq!(body, "");
    }

    /// `file://` opts into reading the path off disk. A non-existent
    /// path bubbles up as `ConfigError::FileOpen` so the operator gets
    /// the same diagnostics as the existing per-status `answer_NNN`
    /// flow.
    #[test]
    fn resolve_answer_source_file_scheme_missing_file_errors() {
        let err = resolve_answer_source("file:///nonexistent/sozu-test/never.http")
            .expect_err("missing path must error");
        assert!(matches!(err, ConfigError::FileOpen { .. }));
    }

    /// `file://` strips the scheme; an empty path after the scheme is
    /// rejected (empty path on filesystem read).
    #[test]
    fn resolve_answer_source_file_scheme_empty_path_errors() {
        let err = resolve_answer_source("file://").expect_err("empty path must error");
        assert!(matches!(err, ConfigError::FileOpen { .. }));
    }

    // ── TCP SNI/ALPN frontends (sozu-proxy/sozu#1279) ───────────────────────

    /// A legacy-style TCP frontend TOML (no `hostname`/`alpn` keys at all)
    /// must still parse, and the built frontend/listener must carry the
    /// same values as before this feature existed: `sni = None`,
    /// `alpn = []`, and the proto default SNI-preread knobs (unused since
    /// no SNI frontend targets the listener).
    #[test]
    fn legacy_tcp_frontend_toml_without_sni_alpn_parses_unchanged() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:9000"

            [clusters.legacy]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9000" }
            ]
            backends = [
              { address = "10.0.0.1:9000" }
            ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse legacy TCP TOML");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("legacy TCP config without sni/alpn must load unchanged");

        assert_eq!(config.tcp_listeners.len(), 1);
        let listener = &config.tcp_listeners[0];
        assert_eq!(
            listener.sni_preread_timeout,
            Some(DEFAULT_SNI_PREREAD_TIMEOUT),
            "proto default sni_preread_timeout must be populated even though unused"
        );
        assert_eq!(
            listener.sni_preread_max_bytes,
            Some(DEFAULT_SNI_PREREAD_MAX_BYTES),
            "proto default sni_preread_max_bytes must be populated even though unused"
        );

        let messages = config
            .generate_config_messages()
            .expect("Could not generate config messages");
        let tcp_frontend = messages
            .iter()
            .find_map(|m| match &m.content.request_type {
                Some(RequestType::AddTcpFrontend(f)) => Some(f),
                _ => None,
            })
            .expect("AddTcpFrontend must be present");
        assert_eq!(tcp_frontend.sni, None, "legacy frontend must carry no sni");
        assert!(
            tcp_frontend.alpn.is_empty(),
            "legacy frontend must carry no alpn"
        );
    }

    /// sozu#633: the catch-all frontend `doc/configure.md` documents —
    /// `hostname = "*"` with `position = "POST"` — loads from TOML and
    /// reaches the worker as a `Post` rule on `*`. The position is an enum
    /// spelled in upper case: `"Post"` is refused with the serde message the
    /// documentation quotes, rather than silently falling back to `TREE`.
    ///
    /// To SEE THIS RED: in `crates/command/build.rs`, drop the
    /// `#[serde(rename_all = "SCREAMING_SNAKE_CASE")]` enum attribute. The
    /// first `toml::from_str` then fails with
    /// "unknown variant `POST`, expected one of `Pre`, `Post`, `Tree`".
    #[test]
    fn a_catch_all_post_frontend_loads_from_toml_and_rejects_a_mixed_case_position() {
        let catch_all = |position: &str| {
            format!(
                r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"

            [clusters.fallback]
            protocol = "http"
            frontends = [
              {{ address = "127.0.0.1:8080", hostname = "*", position = "{position}" }}
            ]
            backends = [
              {{ address = "10.0.0.1:8000" }}
            ]
        "#
            )
        };

        let file_config: FileConfig = toml::from_str(&catch_all("POST"))
            .expect("an upper-case `position = \"POST\"` must parse");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("a catch-all POST frontend must load");
        let messages = config
            .generate_config_messages()
            .expect("Could not generate config messages");
        let frontend = messages
            .iter()
            .find_map(|m| match &m.content.request_type {
                Some(RequestType::AddHttpFrontend(f)) => Some(f),
                _ => None,
            })
            .expect("AddHttpFrontend must be present");
        assert_eq!(frontend.hostname, "*");
        assert_eq!(frontend.position, RulePosition::Post as i32);

        let error = toml::from_str::<FileConfig>(&catch_all("Post"))
            .expect_err("a mixed-case `position = \"Post\"` must be refused")
            .to_string();
        assert!(
            error.contains("unknown variant `Post`, expected one of `PRE`, `POST`, `TREE`"),
            "unexpected error: {error}",
        );
    }

    /// A file frontend without `position` reaches the worker as a `TREE`
    /// rule, the documented default, on an HTTP and an HTTPS frontend alike,
    /// and an explicit `PRE`, `POST` or `TREE` is kept. Up to 2.3.8 the
    /// absent key took `RulePosition::default()`, prost's first variant
    /// `PRE`, which let a broad `path = "/"` answer a `required_auth`
    /// frontend declared after it;
    /// `test_a_frontend_without_position_keeps_path_scoped_auth_and_deny`
    /// (`crates/testing/e2e/src/tests/frontend_position_tests.rs`) replays that bypass.
    ///
    /// To SEE THIS RED: on `FileClusterFrontendConfig::position`, replace
    /// `#[serde(default = "default_frontend_position")]` with
    /// `#[serde(default)]`. Both frontends of the absent arm then reach the
    /// worker as `PRE` (`0`).
    #[test]
    fn a_frontend_without_position_is_a_tree_rule_and_an_explicit_one_is_kept() {
        let toml_text = |position: Option<&str>| {
            let position = position
                .map(|position| format!(r#", position = "{position}""#))
                .unwrap_or_default();
            format!(
                r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"

            [[listeners]]
            protocol = "https"
            address  = "127.0.0.1:8443"

            [clusters.app]
            protocol = "http"
            frontends = [
              {{ address = "127.0.0.1:8080", hostname = "example.com", path = "/"{position} }},
              {{ address = "127.0.0.1:8443", hostname = "example.com", path = "/", certificate = "assets/certificate.pem", key = "assets/key.pem"{position} }},
            ]
            backends = [
              {{ address = "10.0.0.1:8000" }}
            ]
        "#
            )
        };

        for (position, expected) in [
            (None, RulePosition::Tree),
            (Some("PRE"), RulePosition::Pre),
            (Some("POST"), RulePosition::Post),
            (Some("TREE"), RulePosition::Tree),
        ] {
            let file_config: FileConfig =
                toml::from_str(&toml_text(position)).expect("the configuration must parse");
            let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .expect("the configuration must load");
            let messages = config
                .generate_config_messages()
                .expect("Could not generate config messages");
            let positions: Vec<(&'static str, i32)> = messages
                .iter()
                .filter_map(|m| match &m.content.request_type {
                    Some(RequestType::AddHttpFrontend(f)) => Some(("http", f.position)),
                    Some(RequestType::AddHttpsFrontend(f)) => Some(("https", f.position)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                positions,
                vec![("http", expected as i32), ("https", expected as i32)],
                "position {position:?} must reach the worker as {expected:?}",
            );
            if position.is_none() {
                assert!(
                    positions
                        .iter()
                        .all(|(_, p)| *p != RulePosition::Pre as i32),
                    "a frontend without position must never be a PRE rule: {positions:?}",
                );
            }
        }
    }

    /// What `CHANGELOG.md` says about each place a frontend's position is
    /// read when the key is absent, held claim by claim:
    ///
    /// 1. a protobuf `RequestHttpFrontend` without field 6 decodes to `TREE`
    ///    (`[default = TREE]` in `crates/command/src/command.proto`);
    /// 2. an explicit `PRE` is saved as `"position":0` by
    ///    `ConfigState::write_requests_to_file` and read back as `PRE`;
    /// 3. that saved record without `position` does not parse;
    /// 4. an `HttpFrontendConfig` and an `HttpFrontend`
    ///    (`crates/command/src/response.rs`), the two carried by a hot upgrade,
    ///    read as `TREE` without `position` and stay `PRE` with `"PRE"`;
    /// 5. a TOML frontend without `position` is `TREE` in the `ConfigState`
    ///    it is dispatched into, in the initial state a restarted worker
    ///    receives (`ConfigState::produce_initial_state`) and in a saved
    ///    state read back.
    ///
    /// Claims 1, 2 and 3 characterise behaviour the fix left unchanged. To
    /// SEE THIS RED: replace `#[serde(default = "default_frontend_position")]`
    /// with `#[serde(default)]` on `HttpFrontendConfig::position` or on
    /// `HttpFrontend::position` (claim 4), or on
    /// `FileClusterFrontendConfig::position` (claim 5).
    #[test]
    fn a_missing_position_reads_as_tree_or_is_refused_and_an_explicit_pre_is_kept() {
        use std::io::{Read, Seek, SeekFrom};

        use prost::Message;

        use crate::{parser::parse_several_requests, response::HttpFrontend, state::ConfigState};

        let tree = RulePosition::Tree as i32;
        let pre = RulePosition::Pre as i32;
        // Every claim that fails, so one run names all a mutation breaks.
        let mut broken: Vec<String> = Vec::new();

        // 1. Protobuf, field 6 absent.
        let mut encoded = Vec::new();
        prost::encoding::string::encode(3, &"example.com".to_owned(), &mut encoded);
        let decoded = RequestHttpFrontend::decode(encoded.as_slice())
            .expect("a frontend without position must decode");
        assert_eq!(
            decoded.hostname, "example.com",
            "the encoded field must decode"
        );
        if decoded.position != tree {
            broken.push(format!(
                "1: protobuf without position decoded to {}",
                decoded.position
            ));
        }

        let file_config: FileConfig = toml::from_str(
            r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"

            [clusters.app]
            protocol = "http"
            frontends = [
              { address = "127.0.0.1:8080", hostname = "example.com", path = "/" },
              { address = "127.0.0.1:8080", hostname = "example.com", path = "/pre", position = "PRE" },
            ]
            backends = [
              { address = "10.0.0.1:8000" }
            ]
        "#,
        )
        .expect("the configuration must parse");
        let loaded = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("the configuration must load");
        let mut state = ConfigState::new();
        for message in loaded
            .generate_config_messages()
            .expect("the configuration must yield requests")
        {
            state
                .dispatch(&message.content)
                .expect("the state must accept the configuration");
        }

        // Positions by path, as a state holds them.
        let fronts = |state: &ConfigState| -> Vec<(String, i32)> {
            state
                .http_fronts
                .values()
                .map(|front| (front.path.value.to_owned(), front.position as i32))
                .collect()
        };
        let expected = vec![("/".to_owned(), tree), ("/pre".to_owned(), pre)];
        if fronts(&state) != expected {
            broken.push(format!("5: dispatched state holds {:?}", fronts(&state)));
        }
        let initial: Vec<(String, i32)> = state
            .produce_initial_state()
            .requests
            .iter()
            .filter_map(|request| match &request.content.request_type {
                Some(RequestType::AddHttpFrontend(front)) => {
                    Some((front.path.value.to_owned(), front.position))
                }
                _ => None,
            })
            .collect();
        // The state holds key order; the replay lists the `PRE` rules first.
        let replayed_order = vec![("/pre".to_owned(), pre), ("/".to_owned(), tree)];
        if initial != replayed_order {
            broken.push(format!("5: a restarted worker receives {initial:?}"));
        }

        // 2. and 5. A state save read back.
        let mut file = tempfile::tempfile().expect("create the saved state file");
        state
            .write_requests_to_file(&mut file)
            .expect("the state must save");
        file.seek(SeekFrom::Start(0))
            .expect("rewind the saved state");
        let mut saved = Vec::new();
        file.read_to_end(&mut saved).expect("read the saved state");
        let (remaining, requests) =
            parse_several_requests::<WorkerRequest>(&saved).expect("the saved state must parse");
        assert!(remaining.is_empty(), "the saved state must parse whole");
        let mut replayed = ConfigState::new();
        for request in &requests {
            replayed
                .dispatch(&request.content)
                .expect("the saved state must load");
        }
        if fronts(&replayed) != expected {
            broken.push(format!(
                "2/5: a saved state reads back {:?}",
                fronts(&replayed)
            ));
        }

        // 3. The saved `PRE` record, without its position.
        let saved = String::from_utf8(saved).expect("a saved state is UTF-8");
        let record = saved
            .split("\n\0")
            .find(|record| record.contains(r#""value":"/pre""#))
            .expect("the PRE frontend must be saved");
        assert!(
            record.contains(r#""position":0,"#),
            "an explicit PRE must be saved as 0: {record}"
        );
        let stripped = format!("{}\n\0", record.replacen(r#""position":0,"#, "", 1));
        match parse_several_requests::<WorkerRequest>(stripped.as_bytes()) {
            Ok((rest, parsed)) if parsed.is_empty() && !rest.is_empty() => {}
            outcome => broken.push(format!(
                "3: a saved record without position parsed: {:?}",
                outcome.map(|(rest, parsed)| (rest.len(), parsed.len()))
            )),
        }

        // 4. The configuration and the state a hot upgrade carries.
        let Some(ClusterConfig::Http(cluster)) = loaded.clusters.get("app") else {
            panic!("the cluster must be an HTTP cluster");
        };
        let frontend_config = cluster
            .frontends
            .iter()
            .find(|front| front.position == RulePosition::Pre)
            .expect("the PRE frontend must be configured");
        let frontend = state
            .http_fronts
            .values()
            .find(|front| front.position == RulePosition::Pre)
            .expect("the PRE frontend must be held");
        let configuration = serde_json::to_value(frontend_config).expect("serialize");
        let held = serde_json::to_value(frontend).expect("serialize");
        assert_eq!(
            configuration["position"], "PRE",
            "an explicit PRE must be written"
        );
        assert_eq!(held["position"], "PRE", "an explicit PRE must be written");
        let without = |mut value: serde_json::Value| {
            value
                .as_object_mut()
                .expect("a frontend is an object")
                .remove("position")
                .expect("the position must be written");
            value
        };
        let read: HttpFrontendConfig =
            serde_json::from_value(configuration.clone()).expect("deserialize");
        if read.position != RulePosition::Pre {
            broken.push(format!(
                "4: HttpFrontendConfig with PRE read {:?}",
                read.position
            ));
        }
        let read: HttpFrontendConfig =
            serde_json::from_value(without(configuration)).expect("deserialize");
        if read.position != RulePosition::Tree {
            broken.push(format!(
                "4: HttpFrontendConfig without position read {:?}",
                read.position
            ));
        }
        let read: HttpFrontend = serde_json::from_value(held.clone()).expect("deserialize");
        if read.position != RulePosition::Pre {
            broken.push(format!("4: HttpFrontend with PRE read {:?}", read.position));
        }
        let read: HttpFrontend = serde_json::from_value(without(held)).expect("deserialize");
        if read.position != RulePosition::Tree {
            broken.push(format!(
                "4: HttpFrontend without position read {:?}",
                read.position
            ));
        }

        assert!(broken.is_empty(), "claims that do not hold: {broken:#?}");
    }

    /// sozu#322: `forwarded_headers` is a per-listener enum spelled
    /// `both`, `x_forwarded`, `rfc7239` or `none`. Each value reaches the
    /// wire config of an HTTP and an HTTPS listener, an absent key is
    /// `both` (the historical behaviour), and any other spelling is refused
    /// by serde instead of silently falling back to the default.
    #[test]
    fn forwarded_headers_parses_every_mode_defaults_to_both_and_rejects_others() {
        let listeners = |value: Option<&str>| {
            let line = value
                .map(|value| format!("forwarded_headers = \"{value}\""))
                .unwrap_or_default();
            format!(
                r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"
            {line}

            [[listeners]]
            protocol = "https"
            address  = "127.0.0.1:8443"
            {line}
            "#
            )
        };
        let load = |value: Option<&str>| {
            let file_config: FileConfig =
                toml::from_str(&listeners(value)).expect("the listeners must parse");
            let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .expect("the listeners must load");
            (
                config.http_listeners[0].forwarded_headers,
                config.https_listeners[0].forwarded_headers,
            )
        };

        for (spelling, expected) in [
            (None, ForwardedHeaders::Both),
            (Some("both"), ForwardedHeaders::Both),
            (Some("x_forwarded"), ForwardedHeaders::XForwarded),
            (Some("rfc7239"), ForwardedHeaders::Rfc7239),
            (Some("none"), ForwardedHeaders::None),
        ] {
            let expected = Some(expected as i32);
            assert_eq!(load(spelling), (expected, expected), "{spelling:?}");
        }

        for invalid in ["RFC7239", "x-forwarded", "forwarded", ""] {
            let error = toml::from_str::<FileConfig>(&listeners(Some(invalid)))
                .expect_err("an unknown forwarded_headers value must be refused")
                .to_string();
            assert!(
                error.contains(&format!(
                    "unknown variant `{invalid}`, expected one of `both`, `x_forwarded`, `rfc7239`, `none`"
                )),
                "{invalid:?}: unexpected error: {error}",
            );
        }
    }

    /// `elide_client_forwarding_headers` reaches the HTTP and HTTPS listener
    /// records as written, and stays absent when the key is not written, so a
    /// configuration that never names it produces the same listeners as
    /// before the key existed.
    ///
    /// TO SEE THIS RED: in `ListenerBuilder::to_http` or
    /// `ListenerBuilder::to_tls`, drop the `elide_client_forwarding_headers`
    /// field from the built listener.
    #[test]
    fn elide_client_forwarding_headers_reaches_the_listeners_as_written() {
        let load = |line: &str| {
            let text = format!(
                r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"
            {line}

            [[listeners]]
            protocol = "https"
            address  = "127.0.0.1:8443"
            {line}
            "#
            );
            let file_config: FileConfig = toml::from_str(&text).expect("the listeners must parse");
            let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .expect("the listeners must load");
            (
                config.http_listeners[0].elide_client_forwarding_headers,
                config.https_listeners[0].elide_client_forwarding_headers,
            )
        };

        assert_eq!(load(""), (None, None));
        assert_eq!(
            load("elide_client_forwarding_headers = true"),
            (Some(true), Some(true))
        );
        assert_eq!(
            load("elide_client_forwarding_headers = false"),
            (Some(false), Some(false))
        );
    }

    /// `hostname` on a TCP frontend maps to the wire `sni` field, exact
    /// hostnames and a single leading `*.` wildcard are both accepted.
    #[test]
    fn tcp_frontend_hostname_maps_to_sni_exact_and_wildcard() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:9010"

            [clusters.exact]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9010", hostname = "example.com", alpn = ["h2"] }
            ]
            backends = [ { address = "10.0.0.1:9010" } ]

            [clusters.wildcard]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9010", hostname = "*.example.com" }
            ]
            backends = [ { address = "10.0.0.2:9010" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("exact + wildcard SNI frontends on distinct sni must load");

        let messages = config
            .generate_config_messages()
            .expect("Could not generate config messages");
        let mut frontends: Vec<_> = messages
            .iter()
            .filter_map(|m| match &m.content.request_type {
                Some(RequestType::AddTcpFrontend(f)) => Some(f.clone()),
                _ => None,
            })
            .collect();
        frontends.sort_by(|a, b| a.cluster_id.cmp(&b.cluster_id));

        assert_eq!(frontends.len(), 2);
        assert_eq!(frontends[0].sni, Some("example.com".to_string()));
        assert_eq!(frontends[0].alpn, vec!["h2".to_string()]);
        assert_eq!(frontends[1].sni, Some("*.example.com".to_string()));
        assert!(frontends[1].alpn.is_empty());
    }

    /// (a) An SNI pattern with more than one wildcard label, an embedded
    /// `*`, an empty label, or any `/` (a leftmost `/.../` label would be
    /// inserted into the `pattern_trie` route table as a REGEX segment,
    /// silently widening routing) is rejected at config-load.
    #[test]
    fn tcp_frontend_invalid_sni_pattern_rejected() {
        for invalid in [
            "*.*.example.com",
            "foo.*.com",
            "*",
            "example..com",
            "",
            "/[a-z]+/.example.com",
            "foo/bar.example.com",
        ] {
            let frontend = FileClusterFrontendConfig {
                address: "127.0.0.1:8080".parse().unwrap(),
                hostname: Some(invalid.to_string()),
                alpn: vec![],
                path: None,
                path_type: None,
                method: None,
                certificate: None,
                key: None,
                certificate_chain: None,
                tls_versions: vec![],
                position: RulePosition::Tree,
                tags: None,
                redirect: None,
                redirect_scheme: None,
                redirect_template: None,
                rewrite_host: None,
                rewrite_path: None,
                rewrite_port: None,
                required_auth: None,
                headers: None,
                hsts: None,
                header_predicates: None,
                answer_status: None,
                priority: None,
                weighted_clusters: None,
            };
            match frontend.to_tcp_front() {
                Err(ConfigError::InvalidSniPattern { sni }) => assert_eq!(sni, invalid),
                other => panic!("expected InvalidSniPattern for {invalid:?}, got {other:?}"),
            }
        }
    }

    /// (a) A non-ASCII SNI pattern is rejected loudly: on-wire SNI is
    /// always an ASCII A-label (RFC 6066 / IDNA), so a Unicode U-label in
    /// the config would load fine but never match a ClientHello — a
    /// silent routing failure. The error names the punycode form the
    /// operator must write instead.
    #[test]
    fn tcp_frontend_non_ascii_sni_pattern_rejected() {
        for non_ascii in ["münchen.example", "*.bücher.example", "日本.example"] {
            let frontend = FileClusterFrontendConfig {
                address: "127.0.0.1:8080".parse().unwrap(),
                hostname: Some(non_ascii.to_string()),
                alpn: vec![],
                path: None,
                path_type: None,
                method: None,
                certificate: None,
                key: None,
                certificate_chain: None,
                tls_versions: vec![],
                position: RulePosition::Tree,
                tags: None,
                redirect: None,
                redirect_scheme: None,
                redirect_template: None,
                rewrite_host: None,
                rewrite_path: None,
                rewrite_port: None,
                required_auth: None,
                headers: None,
                hsts: None,
                header_predicates: None,
                answer_status: None,
                priority: None,
                weighted_clusters: None,
            };
            match frontend.to_tcp_front() {
                Err(ConfigError::NonAsciiSniPattern { sni }) => assert_eq!(sni, non_ascii),
                other => panic!("expected NonAsciiSniPattern for {non_ascii:?}, got {other:?}"),
            }
        }
    }

    /// The punycode A-label form of an internationalized hostname — what
    /// the NonAsciiSniPattern error tells the operator to write — is
    /// accepted, both exact and wildcarded, and case-normalized like any
    /// other ASCII pattern.
    #[test]
    fn tcp_frontend_punycode_sni_pattern_accepted() {
        assert_eq!(
            validate_sni_pattern("xn--mnchen-3ya.example").expect("A-label must be accepted"),
            "xn--mnchen-3ya.example"
        );
        assert_eq!(
            validate_sni_pattern("*.xn--bcher-kva.example")
                .expect("wildcarded A-label must be accepted"),
            "*.xn--bcher-kva.example"
        );
        assert_eq!(
            validate_sni_pattern("XN--MNCHEN-3YA.Example")
                .expect("mixed-case A-label must be accepted"),
            "xn--mnchen-3ya.example",
            "A-label patterns are ASCII-lowercased like any other pattern"
        );
    }

    /// `alpn` is a TCP-only concept; setting it on an HTTP frontend is
    /// rejected rather than silently ignored.
    #[test]
    fn alpn_rejected_on_http_frontend() {
        let frontend = FileClusterFrontendConfig {
            address: "127.0.0.1:8080".parse().unwrap(),
            hostname: Some("example.com".to_owned()),
            alpn: vec!["h2".to_string()],
            path: None,
            path_type: None,
            method: None,
            certificate: None,
            key: None,
            certificate_chain: None,
            tls_versions: vec![],
            position: RulePosition::Tree,
            tags: None,
            redirect: None,
            redirect_scheme: None,
            redirect_template: None,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            required_auth: None,
            headers: None,
            hsts: None,
            header_predicates: None,
            answer_status: None,
            priority: None,
            weighted_clusters: None,
        };
        match frontend.to_http_front("api") {
            Err(ConfigError::InvalidFrontendConfig(field)) => assert_eq!(field, "alpn"),
            other => panic!("expected InvalidFrontendConfig(\"alpn\"), got {other:?}"),
        }
    }

    /// `header_predicates` is an HTTP-only guard; a TCP frontend that sets it
    /// is rejected instead of silently routing unconditionally.
    #[test]
    fn header_predicates_rejected_on_tcp_frontend() {
        let frontend = FileClusterFrontendConfig {
            address: "127.0.0.1:8080".parse().unwrap(),
            hostname: None,
            alpn: vec![],
            path: None,
            path_type: None,
            method: None,
            certificate: None,
            key: None,
            certificate_chain: None,
            tls_versions: vec![],
            position: RulePosition::Tree,
            tags: None,
            redirect: None,
            redirect_scheme: None,
            redirect_template: None,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            required_auth: None,
            headers: None,
            hsts: None,
            header_predicates: Some(vec![]),
            answer_status: None,
            priority: None,
            weighted_clusters: None,
        };
        match frontend.to_tcp_front() {
            Err(ConfigError::InvalidFrontendConfig(field)) => {
                assert_eq!(field, "header_predicates")
            }
            other => panic!("expected InvalidFrontendConfig(\"header_predicates\"), got {other:?}"),
        }
    }

    /// A TCP frontend that sets `alpn` but leaves `hostname` (the wire
    /// `sni` field) unset is a config error: an ALPN matcher only ever gets
    /// consulted from within the SNI-scoped preread route table, so a
    /// no-SNI frontend would install the raw catch-all path and silently
    /// never enforce the configured protocol list.
    #[test]
    fn tcp_frontend_alpn_without_sni_rejected() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:9019"

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9019", alpn = ["h2"] }
            ]
            backends = [ { address = "10.0.0.1:9019" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        match result {
            Err(ConfigError::AlpnWithoutSni { address }) => {
                assert_eq!(address.to_string(), "127.0.0.1:9019");
            }
            other => panic!("expected AlpnWithoutSni, got {other:?}"),
        }
    }

    /// (b) Two TCP frontends on the same (address, sni) advertising an
    /// overlapping ALPN protocol is a config error — routing on that
    /// listener would otherwise depend on iteration order.
    #[test]
    fn tcp_frontend_alpn_overlap_rejected() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:9020"

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9020", hostname = "example.com", alpn = ["h2"] }
            ]
            backends = [ { address = "10.0.0.1:9020" } ]

            [clusters.b]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9020", hostname = "example.com", alpn = ["h2", "http/1.1"] }
            ]
            backends = [ { address = "10.0.0.2:9020" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        match result {
            Err(ConfigError::TcpFrontendAlpnOverlap { protocol, .. }) => {
                assert_eq!(protocol, "h2");
            }
            other => panic!("expected TcpFrontendAlpnOverlap, got {other:?}"),
        }
    }

    /// (b) At most one TCP frontend per (address, sni) may leave `alpn`
    /// empty (the catch-all match); a second is as ambiguous as an
    /// overlapping explicit protocol.
    #[test]
    fn tcp_frontend_multiple_alpn_catch_all_rejected() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:9021"

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9021", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.1:9021" } ]

            [clusters.b]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9021", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.2:9021" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        assert!(
            matches!(
                result,
                Err(ConfigError::TcpFrontendMultipleAlpnCatchAll { .. })
            ),
            "expected TcpFrontendMultipleAlpnCatchAll, got {result:?}"
        );
    }

    /// (c) A listener targeted by both a no-SNI frontend and an SNI-scoped
    /// frontend is a config error: an SNI-enabled listener must not also
    /// carry a raw-TCP fallback.
    #[test]
    fn tcp_listener_mixes_sni_and_no_sni_rejected() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:9022"

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9022", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.1:9022" } ]

            [clusters.b]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9022" }
            ]
            backends = [ { address = "10.0.0.2:9022" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        assert!(
            matches!(result, Err(ConfigError::TcpListenerMixesSniAndNoSni { .. })),
            "expected TcpListenerMixesSniAndNoSni, got {result:?}"
        );
    }

    /// (d) `sni_preread_timeout` (proto default: 5s) exceeding the
    /// listener's `front_timeout` is rejected — but only when an SNI
    /// frontend actually targets that listener, so legacy TCP-only
    /// configs with a low front_timeout keep loading unchanged.
    #[test]
    fn sni_preread_timeout_exceeding_front_timeout_rejected() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol      = "tcp"
            address       = "127.0.0.1:9030"
            front_timeout = 2

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9030", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.1:9030" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        match result {
            Err(ConfigError::SniPrereadTimeoutExceedsFrontTimeout {
                sni_preread_timeout: 5,
                front_timeout: 2,
                ..
            }) => {}
            other => panic!("expected SniPrereadTimeoutExceedsFrontTimeout, got {other:?}"),
        }
    }

    /// (e) `sni_preread_max_bytes` (proto default: 16384) exceeding the
    /// global `buffer_size` is rejected — again only when an SNI frontend
    /// targets the listener.
    #[test]
    fn sni_preread_max_bytes_exceeding_buffer_size_rejected() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            buffer_size = 8192

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:9031"

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9031", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.1:9031" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        match result {
            Err(ConfigError::SniPrereadMaxBytesExceedsBufferSize {
                sni_preread_max_bytes: 16384,
                buffer_size: 8192,
                ..
            }) => {}
            other => panic!("expected SniPrereadMaxBytesExceedsBufferSize, got {other:?}"),
        }
    }

    /// `sni_preread_max_bytes = 0` on an SNI-enabled listener is rejected:
    /// the preread shell would issue zero-length reads that never make
    /// progress, spinning until the event-loop iteration guard trips
    /// instead of ever reaching a routing decision.
    #[test]
    fn sni_preread_max_bytes_zero_rejected() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol             = "tcp"
            address              = "127.0.0.1:9033"
            sni_preread_max_bytes = 0

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9033", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.1:9033" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        match result {
            Err(ConfigError::SniPrereadMaxBytesTooSmall {
                sni_preread_max_bytes: 0,
                minimum: 5,
                ..
            }) => {}
            other => panic!("expected SniPrereadMaxBytesTooSmall, got {other:?}"),
        }
    }

    /// The floor itself (`MIN_SNI_PREREAD_MAX_BYTES` = 5 bytes) must load
    /// successfully — only values strictly below it are rejected.
    #[test]
    fn sni_preread_max_bytes_at_the_floor_loads() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol             = "tcp"
            address              = "127.0.0.1:9034"
            sni_preread_max_bytes = 5

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9034", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.1:9034" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        assert!(
            result.is_ok(),
            "sni_preread_max_bytes at the exact floor must load: {result:?}"
        );
    }

    /// Gating proof for (d)/(e): a TCP listener with a low front_timeout
    /// and small buffer_size, but *no* SNI frontend, must load unchanged —
    /// the new knobs are dead weight on a listener that never prereads.
    #[test]
    fn sni_preread_validation_ignored_without_sni_frontend() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            buffer_size = 8192

            [[listeners]]
            protocol      = "tcp"
            address       = "127.0.0.1:9032"
            front_timeout = 2

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9032" }
            ]
            backends = [ { address = "10.0.0.1:9032" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        assert!(
            result.is_ok(),
            "a no-SNI TCP listener must ignore sni_preread validation entirely: {result:?}"
        );
    }

    /// The actual use case sozu-proxy/sozu#1279 exists for: two TCP
    /// frontends sharing the same `(address, sni)` with disjoint,
    /// non-empty `alpn` lists must load successfully and both must be
    /// individually reachable — ALPN multiplexing within one SNI. The
    /// negative tests above only prove overlap is rejected; this proves
    /// non-overlap actually works.
    #[test]
    fn tcp_frontend_disjoint_alpn_same_sni_both_load() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:9040"

            [clusters.h2_cluster]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9040", hostname = "example.com", alpn = ["h2"] }
            ]
            backends = [ { address = "10.0.0.1:9040" } ]

            [clusters.http11_cluster]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9040", hostname = "example.com", alpn = ["http/1.1"] }
            ]
            backends = [ { address = "10.0.0.2:9040" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("disjoint non-empty ALPN lists on the same (address, sni) must load");

        let messages = config
            .generate_config_messages()
            .expect("Could not generate config messages");
        let mut frontends: Vec<_> = messages
            .iter()
            .filter_map(|m| match &m.content.request_type {
                Some(RequestType::AddTcpFrontend(f)) => Some(f.clone()),
                _ => None,
            })
            .collect();
        frontends.sort_by(|a, b| a.cluster_id.cmp(&b.cluster_id));

        assert_eq!(frontends.len(), 2, "both frontends must be emitted");
        assert_eq!(frontends[0].cluster_id, "h2_cluster");
        assert_eq!(frontends[0].sni, Some("example.com".to_string()));
        assert_eq!(frontends[0].alpn, vec!["h2".to_string()]);
        assert_eq!(frontends[1].cluster_id, "http11_cluster");
        assert_eq!(frontends[1].sni, Some("example.com".to_string()));
        assert_eq!(frontends[1].alpn, vec!["http/1.1".to_string()]);
    }

    /// A `protocol = "tcp"` cluster frontend resolved against a
    /// `protocol = "udp"` listener (`TcpFrontendConfig.udp = true`, set in
    /// `populate_clusters`) emits `AddUdpFrontend`, not `AddTcpFrontend` —
    /// it carries no `sni`/`alpn` on the wire and must not participate in
    /// the TCP-only mixing-ban / ALPN-overlap invariants. Two "tcp"
    /// clusters at the same UDP-listener address, one with `hostname` set
    /// and one without, must build and emit their messages rather than
    /// spuriously tripping `TcpListenerMixesSniAndNoSni`.
    ///
    /// Message GENERATION is all this asserts. A UDP address is claimed by
    /// exactly one frontend (`ConfigState::add_udp_frontend`), so at apply
    /// time `load_static_config` admits the first of these two and skips the
    /// second with `Skipping a config entry the state refused`. That is the
    /// config-file face of the same collision, and it is deliberately not
    /// asserted here: this test owns the SNI invariants, not admission.
    #[test]
    fn udp_routed_tcp_frontends_are_excluded_from_sni_invariants() {
        let toml_content = r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1

            [[listeners]]
            protocol = "udp"
            address  = "127.0.0.1:9050"

            [clusters.a]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9050", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.1:9050" } ]

            [clusters.b]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            frontends = [
              { address = "127.0.0.1:9050" }
            ]
            backends = [ { address = "10.0.0.2:9050" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
        assert!(
            result.is_ok(),
            "UDP-routed tcp-cluster frontends must not trip the SNI mixing-ban: {result:?}"
        );

        let config = result.expect("checked is_ok above");
        let messages = config
            .generate_config_messages()
            .expect("Could not generate config messages");
        let add_udp_frontend_count = messages
            .iter()
            .filter(|m| matches!(m.content.request_type, Some(RequestType::AddUdpFrontend(_))))
            .count();
        assert_eq!(
            add_udp_frontend_count, 2,
            "both cluster frontends on the udp listener must emit AddUdpFrontend"
        );
    }

    /// The three subnet keys must travel from TOML through `Config`,
    /// and the per-cluster override with them. Nothing else asserts this
    /// plumbing: a swapped or dropped key would only surface as a cap
    /// that silently never fires.
    #[test]
    fn subnet_connection_limit_keys_round_trip_from_toml() {
        let toml_content = r#"
            command_socket   = "/tmp/sozu.sock"
            saved_state      = "./state.json"
            worker_count     = 1

            max_connections_per_ip     = 10
            max_connections_per_subnet = 100
            subnet_ipv4_prefix         = 24
            subnet_ipv6_prefix         = 56

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"

            [clusters.api]
            protocol       = "http"
            load_balancing = "ROUND_ROBIN"
            max_connections_per_subnet = 7
            frontends = [
              { address = "127.0.0.1:8080", hostname = "example.com" }
            ]
            backends = [ { address = "10.0.0.1:8080" } ]
        "#;
        let file_config: FileConfig =
            toml::from_str(toml_content).expect("Could not parse TOML config");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("a config with valid subnet prefixes must load");

        assert_eq!(
            config.max_connections_per_subnet, 100,
            "the global subnet cap must survive the TOML round trip"
        );
        assert_eq!(
            config.subnet_ipv4_prefix, 24,
            "subnet_ipv4_prefix must survive the TOML round trip"
        );
        assert_eq!(
            config.subnet_ipv6_prefix, 56,
            "subnet_ipv6_prefix must survive the TOML round trip — a swap with the IPv6 \
             key would leave a cap that silently never fires"
        );
        assert_eq!(
            config.max_connections_per_ip, 10,
            "the pre-existing per-IP cap must be unaffected: the two are independent"
        );

        let cluster = config
            .clusters
            .get("api")
            .expect("the staged cluster must be present");
        let override_value = match cluster {
            ClusterConfig::Http(http) => http.max_connections_per_subnet,
            other => panic!("expected an HTTP cluster, got {other:?}"),
        };
        assert_eq!(
            override_value,
            Some(7),
            "the per-cluster subnet override must reach the cluster config"
        );
    }

    /// The backend connection attempt budget (sozu-proxy/sozu#1800): five by
    /// default, set globally and per cluster from TOML, carried to the worker
    /// in `ServerConfig` and to the cluster in its `AddCluster`.
    #[test]
    fn max_connection_attempts_defaults_to_five_and_round_trips_from_toml() {
        let config_with = |global: &str, cluster: &str| -> Config {
            let toml_content = format!(
                r#"
            command_socket = "/tmp/sozu.sock"
            saved_state    = "./state.json"
            worker_count   = 1
            {global}

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"

            [clusters.api]
            protocol       = "http"
            load_balancing = "ROUND_ROBIN"
            {cluster}
            frontends = [
              {{ address = "127.0.0.1:8080", hostname = "example.com" }}
            ]
            backends = [ {{ address = "10.0.0.1:8080" }} ]
        "#
            );
            let file_config: FileConfig =
                toml::from_str(&toml_content).expect("Could not parse TOML config");
            ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .expect("a valid attempt budget must load")
        };
        let cluster_attempts = |config: &Config| match config.clusters.get("api") {
            Some(ClusterConfig::Http(http)) => http.max_connection_attempts,
            other => panic!("expected the HTTP cluster, got {other:?}"),
        };
        let add_cluster_attempts = |config: &Config| {
            config
                .generate_config_messages()
                .expect("Could not generate config messages")
                .into_iter()
                .find_map(|message| match message.content.request_type {
                    Some(RequestType::AddCluster(cluster)) => Some(cluster.max_connection_attempts),
                    _ => None,
                })
                .expect("the cluster is added")
        };

        let defaults = config_with("", "");
        assert_eq!(DEFAULT_MAX_CONNECTION_ATTEMPTS, 5);
        assert_eq!(defaults.max_connection_attempts, 5);
        assert_eq!(
            ServerConfig::from(&defaults).max_connection_attempts,
            Some(5),
            "the worker receives the default"
        );
        assert_eq!(
            cluster_attempts(&defaults),
            None,
            "a cluster inherits by default"
        );
        assert_eq!(add_cluster_attempts(&defaults), None);

        let set = config_with("max_connection_attempts = 2", "max_connection_attempts = 7");
        assert_eq!(set.max_connection_attempts, 2);
        assert_eq!(ServerConfig::from(&set).max_connection_attempts, Some(2));
        assert_eq!(cluster_attempts(&set), Some(7));
        assert_eq!(add_cluster_attempts(&set), Some(7));
    }

    /// A worker learns both keys at launch: `access_logs_colored` as it is, since
    /// an absent key falls back to `log_colored`, and `disable_cluster_metrics`.
    #[test]
    fn a_worker_receives_the_colour_of_access_logs_and_the_cluster_metrics_switch() {
        let launch = |keys: &str| {
            let file_config = toml::from_str(&format!(
                "command_buffer_size = 16384\nworker_count = 2\n{keys}"
            ))
            .expect("Could not parse TOML config");
            let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .expect("a valid configuration");
            ServerConfig::from(&config)
        };
        for (keys, access_logs_colored) in [
            ("log_colored = true", None),
            (
                "log_colored = true\naccess_logs_colored = false",
                Some(false),
            ),
            (
                "log_colored = false\naccess_logs_colored = true",
                Some(true),
            ),
        ] {
            assert_eq!(launch(keys).access_logs_colored, access_logs_colored);
        }
        for (keys, disabled) in [
            ("", false),
            ("disable_cluster_metrics = false", false),
            ("disable_cluster_metrics = true", true),
        ] {
            assert_eq!(launch(keys).disable_cluster_metrics, Some(disabled));
        }
    }

    /// `fail_open` is unset by default and read from the cluster table of an
    /// HTTP, a TCP and a UDP cluster; on a UDP cluster the legacy
    /// `udp.health.fail_open` decides only while the cluster key is unset
    /// (sozu-proxy/sozu#1986).
    #[test]
    fn fail_open_parses_from_the_cluster_table_and_wins_over_udp_health() {
        let add_cluster = |listener: &str, protocol: &str, frontend: &str, cluster: &str| {
            let toml_content = format!(
                r#"
            command_socket = "/tmp/sozu.sock"
            saved_state    = "./state.json"
            worker_count   = 1

            [[listeners]]
            protocol = "{listener}"
            address  = "127.0.0.1:8080"

            [clusters.api]
            protocol       = "{protocol}"
            load_balancing = "ROUND_ROBIN"
            frontends = [ {{ address = "127.0.0.1:8080"{frontend} }} ]
            backends = [ {{ address = "10.0.0.1:8080" }} ]
            {cluster}
        "#
            );
            let file_config: FileConfig =
                toml::from_str(&toml_content).expect("Could not parse TOML config");
            ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .expect("the configuration loads")
                .generate_config_messages()
                .expect("Could not generate config messages")
                .into_iter()
                .find_map(|message| match message.content.request_type {
                    Some(RequestType::AddCluster(cluster)) => Some(cluster),
                    _ => None,
                })
                .expect("the cluster is added")
        };
        let http =
            |cluster: &str| add_cluster("http", "http", r#", hostname = "example.com""#, cluster);
        let tcp = |cluster: &str| add_cluster("tcp", "tcp", "", cluster);
        let udp = |cluster: &str| add_cluster("udp", "tcp", "", cluster);

        for (name, added) in [("http", http("")), ("tcp", tcp("")), ("udp", udp(""))] {
            assert_eq!(added.fail_open, None, "{name}: unset by default");
            assert!(added.effective_fail_open(), "{name}: unset fails open");
        }
        for (name, build) in [
            ("http", &http as &dyn Fn(&str) -> Cluster),
            ("tcp", &tcp),
            ("udp", &udp),
        ] {
            let closed = build("fail_open = false");
            assert_eq!(closed.fail_open, Some(false), "{name}");
            assert!(!closed.effective_fail_open(), "{name}");
            let open = build("fail_open = true");
            assert_eq!(open.fail_open, Some(true), "{name}");
            assert!(open.effective_fail_open(), "{name}");
        }

        let legacy = udp("[clusters.api.udp.health]\nfail_open = false");
        assert_eq!(legacy.fail_open, None);
        assert!(
            !legacy.effective_fail_open(),
            "the legacy UDP key decides while the cluster key is unset"
        );
        let both = udp("fail_open = true\n[clusters.api.udp.health]\nfail_open = false");
        assert_eq!(both.fail_open, Some(true));
        assert!(both.effective_fail_open(), "the cluster key wins");

        let parse = |value: &str| {
            toml::from_str::<FileConfig>(&format!(
                "[clusters.api]\nprotocol = \"http\"\nfail_open = {value}\nfrontends = []\nbackends = []\n"
            ))
        };
        assert!(
            parse("false").is_ok(),
            "the same table with a boolean parses"
        );
        assert!(parse("\"no\"").is_err(), "fail_open is a boolean");
    }

    /// sozu-proxy/sozu#1984: `max_connections_per_backend` on a cluster table
    /// and `max_connections` on a backend entry reach `AddCluster` and
    /// `AddBackend`, for HTTP and TCP clusters, with an unset key staying
    /// unset (inherit, or unlimited) and `0` carried as given.
    #[test]
    fn connection_caps_parse_from_the_cluster_table_and_the_backend_entries() {
        let config_with = |cluster: &str| -> Result<Config, String> {
            let toml_content = format!(
                r#"
            command_socket = "/tmp/sozu.sock"
            saved_state    = "./state.json"
            worker_count   = 1

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"

            [[listeners]]
            protocol = "tcp"
            address  = "127.0.0.1:8081"

            [clusters.api]
            protocol       = "http"
            load_balancing = "ROUND_ROBIN"
            {cluster}
            frontends = [
              {{ address = "127.0.0.1:8080", hostname = "example.com" }}
            ]
            backends = [
              {{ address = "10.0.0.1:8080", max_connections = 2 }},
              {{ address = "10.0.0.2:8080", max_connections = 0 }},
              {{ address = "10.0.0.3:8080" }},
            ]

            [clusters.db]
            protocol       = "tcp"
            load_balancing = "ROUND_ROBIN"
            {cluster}
            frontends = [ {{ address = "127.0.0.1:8081" }} ]
            backends = [
              {{ address = "10.0.1.1:5432", max_connections = 1 }},
              {{ address = "10.0.1.2:5432" }},
            ]
        "#
            );
            let file_config: FileConfig =
                toml::from_str(&toml_content).map_err(|error| error.to_string())?;
            ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .map_err(|error| error.to_string())
        };
        // The cluster default and the backend caps each `AddCluster` /
        // `AddBackend` of `cluster_id` carries, the backends in file order.
        let caps = |config: &Config, cluster_id: &str| {
            let mut cluster_default = None;
            let mut backends = Vec::new();
            for message in config
                .generate_config_messages()
                .expect("Could not generate config messages")
            {
                match message.content.request_type {
                    Some(RequestType::AddCluster(cluster)) if cluster.cluster_id == cluster_id => {
                        cluster_default = Some(cluster.max_connections_per_backend);
                    }
                    Some(RequestType::AddBackend(backend)) if backend.cluster_id == cluster_id => {
                        backends.push(backend.max_connections);
                    }
                    _ => {}
                }
            }
            (cluster_default.expect("the cluster is added"), backends)
        };

        let unset = config_with("").expect("a config without a cluster cap loads");
        assert_eq!(
            caps(&unset, "api"),
            (None, vec![Some(2), Some(0), None]),
            "an unset cluster default stays unset; backend caps are carried as given"
        );
        assert_eq!(caps(&unset, "db"), (None, vec![Some(1), None]));

        let set = config_with("max_connections_per_backend = 16").expect("a cluster cap loads");
        assert_eq!(caps(&set, "api"), (Some(16), vec![Some(2), Some(0), None]));
        assert_eq!(caps(&set, "db"), (Some(16), vec![Some(1), None]));
        match set.clusters.get("api") {
            Some(ClusterConfig::Http(http)) => {
                assert_eq!(http.max_connections_per_backend, Some(16));
                assert_eq!(http.backends[0].max_connections, Some(2));
            }
            other => panic!("expected the HTTP cluster, got {other:?}"),
        }
        match set.clusters.get("db") {
            Some(ClusterConfig::Tcp(tcp)) => {
                assert_eq!(tcp.max_connections_per_backend, Some(16));
                assert_eq!(tcp.backends[0].max_connections, Some(1));
            }
            other => panic!("expected the TCP cluster, got {other:?}"),
        }

        for invalid in [
            "max_connections_per_backend = -1",
            "max_connections_per_backend = \"16\"",
            "max_connections_per_backend = 4294967296",
        ] {
            assert!(
                config_with(invalid).is_err(),
                "{invalid} must be refused: the cap is a u32"
            );
        }
    }

    /// #1984 + #347: a `host:port` backend entry caps every address it
    /// expands to on its own, as a socket-address literal is capped.
    #[test]
    fn every_expanded_backend_keeps_its_connection_cap() {
        let entry = |address: &str| FileBackendConfig {
            address: address.to_owned(),
            weight: None,
            sticky_id: None,
            backup: None,
            backend_id: None,
            unix_path: None,
            max_connections: Some(3),
        };
        let v4: SocketAddr = "10.0.0.2:8080".parse().unwrap();
        let v6: SocketAddr = "[fd00::1]:8080".parse().unwrap();
        let expanded = entry("ingress:8080")
            .expand("cluster", vec![v4, v6])
            .expect("two addresses expand");
        assert_eq!(expanded.len(), 2);
        assert!(
            expanded
                .iter()
                .all(|backend| backend.max_connections == Some(3))
        );
        let literal = entry("127.0.0.1:8080")
            .resolve("cluster", 0, &system_resolver)
            .expect("a literal resolves");
        assert_eq!(literal[0].max_connections, Some(3));
    }

    /// A budget allowing no attempt, or more than the attempt counters hold,
    /// is rejected at load, globally and per cluster; both bounds are
    /// inclusive.
    #[test]
    fn an_out_of_range_max_connection_attempts_is_rejected() {
        let load = |global: &str, cluster: &str| {
            let toml_content = format!(
                r#"
            command_socket = "/tmp/sozu.sock"
            saved_state    = "./state.json"
            worker_count   = 1
            {global}

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"

            [clusters.api]
            protocol       = "http"
            load_balancing = "ROUND_ROBIN"
            {cluster}
            frontends = [
              {{ address = "127.0.0.1:8080", hostname = "example.com" }}
            ]
            backends = [ {{ address = "10.0.0.1:8080" }} ]
        "#
            );
            let file_config: FileConfig =
                toml::from_str(&toml_content).expect("Could not parse TOML config");
            ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config()
        };
        for value in ["0", "256"] {
            let global = format!("max_connection_attempts = {value}");
            assert!(
                matches!(
                    load(&global, ""),
                    Err(ConfigError::InvalidMaxConnectionAttempts {
                        cluster_id: None,
                        ..
                    })
                ),
                "a global budget of {value} must be rejected"
            );
            assert!(
                matches!(
                    load("", &global),
                    Err(ConfigError::InvalidMaxConnectionAttempts {
                        cluster_id: Some(_),
                        ..
                    })
                ),
                "a cluster budget of {value} must be rejected"
            );
        }
        for value in ["1", "255"] {
            let budget = format!("max_connection_attempts = {value}");
            assert!(load(&budget, &budget).is_ok(), "{value} is in range");
        }
    }

    /// An out-of-range prefix is REJECTED, never silently clamped. A
    /// narrowed mask would enforce a policy other than the one written
    /// in the file, and nothing in the config would say so.
    #[test]
    fn an_out_of_range_subnet_prefix_is_rejected_not_clamped() {
        let with_prefixes = |v4: &str, v6: &str| -> String {
            format!(
                r#"
            command_socket = "/tmp/sozu.sock"
            saved_state    = "./state.json"
            worker_count   = 1

            max_connections_per_subnet = 100
            subnet_ipv4_prefix         = {v4}
            subnet_ipv6_prefix         = {v6}

            [[listeners]]
            protocol = "http"
            address  = "127.0.0.1:8080"
        "#
            )
        };

        for (v4, v6, key) in [
            ("33", "56", "subnet_ipv4_prefix"),
            ("24", "129", "subnet_ipv6_prefix"),
        ] {
            let file_config: FileConfig =
                toml::from_str(&with_prefixes(v4, v6)).expect("Could not parse TOML config");
            let result = ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config();
            match result {
                Err(ConfigError::InvalidSubnetPrefix { key: reported, .. }) => {
                    assert_eq!(
                        reported, key,
                        "the rejection must name the key that is out of range"
                    );
                }
                other => panic!("{key} out of range must be rejected, got {other:?}"),
            }
        }

        // Positive space: both bounds are INCLUSIVE, so the widest legal
        // pair must still load.
        let file_config: FileConfig =
            toml::from_str(&with_prefixes("32", "128")).expect("Could not parse TOML config");
        assert!(
            ConfigBuilder::new(file_config, "/tmp/test_config.toml")
                .into_config()
                .is_ok(),
            "the full-width prefixes are legal and are the defaults — they must load"
        );
    }

    #[test]
    fn old_state_file_without_client_auth_fields_deserializes() {
        // A state file written before mTLS landed carries no `client_ca_*`
        // fields. `#[serde(default)]` (via build.rs) must let it round-trip,
        // defaulting the new repeated fields to empty rather than erroring on a
        // missing field.
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let config = ListenerBuilder::new_https(address)
            .to_tls(None)
            .expect("default HTTPS listener config");

        let mut json: serde_json::Value =
            serde_json::to_value(&config).expect("serialize HttpsListenerConfig");
        let obj = json.as_object_mut().expect("object");
        obj.remove("client_ca_certificates");
        obj.remove("client_ca_crls");
        obj.remove("client_auth");

        let restored: HttpsListenerConfig =
            serde_json::from_value(json).expect("old state file must deserialize");
        assert!(restored.client_ca_certificates.is_empty());
        assert!(restored.client_ca_crls.is_empty());
        assert_eq!(restored.client_auth, None);
    }

    #[test]
    fn client_auth_fields_rejected_on_non_https_listener() {
        // A TCP listener carrying client_auth must be rejected, not silently
        // started unauthenticated.
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9000);
        let mut tcp = ListenerBuilder::new_tcp(address);
        tcp.client_auth = Some(ClientAuthConfig::Required);
        assert!(matches!(
            tcp.to_tcp(None),
            Err(ConfigError::ClientAuthOnNonHttps(_))
        ));

        // A CA bundle without an explicit mode is equally a misconfiguration.
        let mut http = ListenerBuilder::new_http(address);
        http.client_ca_certificates = Some(vec!["ca.pem".to_owned()]);
        assert!(matches!(
            http.to_http(None),
            Err(ConfigError::ClientAuthOnNonHttps(_))
        ));
    }

    #[test]
    fn none_mode_ignores_stale_ca_paths() {
        // With client auth disabled, an unreadable CA/CRL path must not block
        // the HTTPS listener from materializing.
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9443);
        let mut https = ListenerBuilder::new_https(address);
        https.client_auth = Some(ClientAuthConfig::None);
        https.client_ca_certificates = Some(vec!["/nonexistent/ca.pem".to_owned()]);
        https.client_ca_crls = Some(vec!["/nonexistent/crl.pem".to_owned()]);
        let config = https.to_tls(None).expect("NONE mode must ignore CA paths");
        assert!(config.client_ca_certificates.is_empty());
        assert!(config.client_ca_crls.is_empty());
    }

    /// The configuration file names the CA and CRL files; the main process
    /// reads them at config-load and sends their contents to the workers, on
    /// the verb a worker that predates mutual TLS cannot decode.
    #[test]
    fn client_auth_listener_inlines_its_ca_and_crl_files_into_the_listener_request() {
        let asset =
            |name: &str| format!("{}/../lib/assets/mtls/{name}", env!("CARGO_MANIFEST_DIR"));
        let (ca_path, crl_path) = (asset("ca-cert.pem"), asset("crl-revoked.pem"));
        let toml_content = format!(
            r#"
            command_socket = "/tmp/sozu.sock"
            saved_state    = "./state.json"
            worker_count   = 1

            [[listeners]]
            protocol = "https"
            address  = "127.0.0.1:8443"
            client_auth = "required"
            client_ca_certificates = ["{ca_path}"]
            client_ca_crls = ["{crl_path}"]
        "#
        );
        let file_config: FileConfig =
            toml::from_str(&toml_content).expect("Could not parse TOML config");
        let config = ConfigBuilder::new(file_config, "/tmp/test_config.toml")
            .into_config()
            .expect("a client auth listener with readable CA and CRL files must load");

        let listeners: Vec<HttpsListenerConfig> = config
            .generate_config_messages()
            .expect("the config must produce its worker requests")
            .into_iter()
            .filter_map(|request| match request.content.request_type {
                Some(RequestType::AddHttpsListenerWithClientAuth(listener)) => Some(listener),
                Some(RequestType::AddHttpsListener(_)) => {
                    panic!("a client auth listener must not go out as AddHttpsListener")
                }
                _ => None,
            })
            .collect();
        assert_eq!(listeners.len(), 1, "one HTTPS listener is configured");
        let listener = &listeners[0];
        assert_eq!(
            listener.client_auth,
            Some(ClientAuthMode::ClientAuthRequired as i32)
        );
        assert_eq!(
            listener.client_ca_certificates,
            vec![std::fs::read_to_string(&ca_path).expect("read the CA fixture")],
            "the CA file content, not its path, must reach the worker"
        );
        assert_eq!(
            listener.client_ca_crls,
            vec![std::fs::read_to_string(&crl_path).expect("read the CRL fixture")],
            "the CRL file content, not its path, must reach the worker"
        );
        assert!(
            listener.client_ca_crls[0].contains("BEGIN X509 CRL"),
            "the inlined CRL is the PEM body"
        );
    }

    #[test]
    fn client_auth_listener_with_an_unreadable_crl_file_does_not_load() {
        // A CRL the operator configured but Sozu cannot read would silently
        // disable the revocation they asked for.
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9443);
        let mut https = ListenerBuilder::new_https(address);
        https.client_auth = Some(ClientAuthConfig::Required);
        https.client_ca_certificates = Some(vec![format!(
            "{}/../lib/assets/mtls/ca-cert.pem",
            env!("CARGO_MANIFEST_DIR")
        )]);
        https.client_ca_crls = Some(vec!["/nonexistent/crl.pem".to_owned()]);
        assert!(
            https.to_tls(None).is_err(),
            "an unreadable CRL file must fail the listener, not drop the revocation check"
        );
    }

    #[test]
    fn client_auth_files_without_a_mode_are_rejected() {
        // The mode defaults to `none`, which ignores these files: a listener
        // naming a CA or a CRL with no mode would start unauthenticated.
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9443);
        for (cas, crls) in [
            (Some(vec!["/etc/sozu/client-ca.pem".to_owned()]), None),
            (None, Some(vec!["/etc/sozu/client-ca.crl.pem".to_owned()])),
        ] {
            let mut https = ListenerBuilder::new_https(address);
            https.client_ca_certificates = cas;
            https.client_ca_crls = crls;
            assert!(matches!(
                https.to_tls(None),
                Err(ConfigError::ClientAuthModeMissing(_))
            ));
        }
        // Positive space: an explicit `none` keeps the files unused (and is
        // only warned about), and no file at all needs no mode.
        let mut explicit_none = ListenerBuilder::new_https(address);
        explicit_none.client_auth = Some(ClientAuthConfig::None);
        explicit_none.client_ca_certificates = Some(vec!["/nonexistent/ca.pem".to_owned()]);
        assert!(explicit_none.to_tls(None).is_ok());
        assert!(ListenerBuilder::new_https(address).to_tls(None).is_ok());
    }

    #[test]
    fn client_auth_config_parses_documented_lowercase_names() {
        // The documented TOML values (`none`/`optional`/`required`) must parse,
        // not just the protobuf enum's SCREAMING_SNAKE_CASE.
        assert_eq!(
            serde_json::from_str::<ClientAuthConfig>("\"required\"").unwrap(),
            ClientAuthConfig::Required
        );
        assert_eq!(
            serde_json::from_str::<ClientAuthConfig>("\"optional\"").unwrap(),
            ClientAuthConfig::Optional
        );
        assert_eq!(
            serde_json::from_str::<ClientAuthConfig>("\"none\"").unwrap(),
            ClientAuthConfig::None
        );
        assert_eq!(
            ClientAuthMode::from(ClientAuthConfig::Required),
            ClientAuthMode::ClientAuthRequired
        );
    }

    /// Build a config whose events-socket keys are the given TOML lines.
    fn events_socket_config(lines: &str) -> Result<Config, ConfigError> {
        let toml_content = format!(
            r#"
            command_socket = "/tmp/sozu_test.sock"
            worker_count = 1
            {lines}
        "#
        );
        let file_config: FileConfig =
            toml::from_str(&toml_content).expect("Could not parse TOML config");
        ConfigBuilder::new(file_config, "/tmp/test_config.toml").into_config()
    }

    #[test]
    fn the_events_socket_is_off_without_its_key() {
        let config = events_socket_config("").expect("a config without the key must load");
        assert!(config.events_socket.is_none());
        assert!(
            config
                .events_socket_path()
                .expect("resolution to succeed")
                .is_none()
        );
        // The tuning keys still carry their defaults, so nothing downstream
        // has to special-case the disabled state.
        assert_eq!(config.events_socket_mode, DEFAULT_EVENTS_SOCKET_MODE);
        assert_eq!(
            config.events_socket_queue_size,
            DEFAULT_EVENTS_SOCKET_QUEUE_SIZE
        );
        assert_eq!(
            config.events_socket_max_readers,
            DEFAULT_EVENTS_SOCKET_MAX_READERS
        );
    }

    /// Tuning the socket without enabling it is refused: a typo in the path
    /// would otherwise disable the feature in silence.
    #[test]
    fn a_tuning_key_without_the_socket_is_refused() {
        for line in [
            r#"events_socket_mode = "0600""#,
            "events_socket_queue_size = 16",
            "events_socket_max_readers = 2",
            "events_socket_allowed_uids = [1000]",
            "events_socket_allowed_gids = [1000]",
        ] {
            let error = events_socket_config(line)
                .expect_err("a tuning key without events_socket must be refused");
            assert!(
                matches!(error, ConfigError::Missing(MissingKind::EventsSocket(_))),
                "{line} gave {error:?}"
            );
        }
    }

    /// The events socket refuses "other" bits, which the command socket
    /// allows, because it publishes cluster tags.
    #[test]
    fn events_socket_mode_refuses_other_bits() {
        for (value, accepted) in [
            ("0600", true),
            ("600", true),
            ("0640", true),
            ("0660", true),
            ("0670", true),
            // "other" bits: refused here, allowed on the command socket.
            ("0644", false),
            ("0666", false),
            ("0777", false),
            ("0601", false),
            // owner must keep read+write, and permission bits only.
            ("0066", false),
            ("04600", false),
            ("", false),
            ("8600", false),
        ] {
            let result = events_socket_config(&format!(
                "events_socket = \"/tmp/sozu_events.sock\"\nevents_socket_mode = \"{value}\""
            ));
            assert_eq!(
                result.is_ok(),
                accepted,
                "events_socket_mode = {value:?} should be accepted={accepted}"
            );
            if !accepted {
                let error = result.expect_err("checked above");
                assert!(
                    matches!(error, ConfigError::InvalidEventsSocketMode { .. }),
                    "{value:?} gave {error:?}"
                );
            }
        }

        // The same "other" bit stays legal on the command socket: this test
        // is pinning a deliberate divergence, not a shared rule.
        assert!(parse_command_socket_mode("0644").is_ok());
        assert!(parse_events_socket_mode("0644").is_err());
    }

    #[test]
    fn events_socket_bounds_are_enforced() {
        for (line, key) in [
            ("events_socket_queue_size = 0", "events_socket_queue_size"),
            (
                "events_socket_queue_size = 2000000",
                "events_socket_queue_size",
            ),
            ("events_socket_max_readers = 0", "events_socket_max_readers"),
            (
                "events_socket_max_readers = 257",
                "events_socket_max_readers",
            ),
        ] {
            let error = events_socket_config(&format!(
                "events_socket = \"/tmp/sozu_events.sock\"\n{line}"
            ))
            .expect_err("an out-of-range bound must be refused");
            match error {
                ConfigError::InvalidEventsSocketBound { key: got, .. } => assert_eq!(got, key),
                other => panic!("{line} gave {other:?}"),
            }
        }

        // The edges themselves are accepted.
        assert!(
            events_socket_config(
                "events_socket = \"/tmp/sozu_events.sock\"\n\
                 events_socket_queue_size = 1\nevents_socket_max_readers = 256"
            )
            .is_ok()
        );
    }

    /// An empty allow-list means nobody, which no operator means to say.
    #[test]
    fn an_empty_allow_list_is_refused() {
        for line in [
            "events_socket_allowed_uids = []",
            "events_socket_allowed_gids = []",
        ] {
            let error = events_socket_config(&format!(
                "events_socket = \"/tmp/sozu_events.sock\"\n{line}"
            ))
            .expect_err("an empty allow-list must be refused");
            assert!(
                matches!(error, ConfigError::InvalidEventsSocketBound { .. }),
                "{line} gave {error:?}"
            );
        }
    }

    /// Both sockets are unlinked before `bind(2)`, so sharing a resolved path
    /// would have one destroy the other's socket file.
    #[test]
    fn the_two_sockets_may_not_share_a_path() {
        let error = events_socket_config("events_socket = \"/tmp/sozu_test.sock\"")
            .expect_err("the same path for both sockets must be refused");
        assert!(
            matches!(error, ConfigError::SocketPathError(_)),
            "got {error:?}"
        );
    }

    /// `sozu -c config.toml`, run from the directory of the file, with
    /// `command_socket = "sozu.sock"`: no path names a directory.
    #[test]
    fn a_socket_and_a_configuration_file_without_a_directory_are_in_the_current_one() {
        let here = std::env::current_dir()
            .and_then(|path| path.canonicalize())
            .expect("the current directory");
        let resolve = |config_path: &str, command_socket: &str| {
            Config {
                config_path: config_path.to_owned(),
                command_socket: command_socket.to_owned(),
                ..Config::default()
            }
            .command_socket_path()
            .expect("a command socket path")
        };

        let expected = here.join("sozu.sock").display().to_string();
        for (config_path, command_socket) in [
            ("config.toml", "sozu.sock"),
            ("config.toml", "./sozu.sock"),
            ("./config.toml", "sozu.sock"),
        ] {
            assert_eq!(
                resolve(config_path, command_socket),
                expected,
                "{config_path} and {command_socket}"
            );
        }
        assert_eq!(resolve("config.toml", "/run/sozu.sock"), "/run/sozu.sock");
    }

    /// The events socket resolves relative to the configuration file's
    /// directory, exactly as the command socket does.
    #[test]
    fn the_events_socket_resolves_like_the_command_socket() {
        let config = Config {
            config_path: "/tmp/test_config.toml".to_string(),
            command_socket: "./sozu.sock".to_string(),
            events_socket: Some("./sozu-events.sock".to_string()),
            ..Default::default()
        };

        assert_eq!(
            config.command_socket_path().expect("command path"),
            "/tmp/sozu.sock"
        );
        assert_eq!(
            config.events_socket_path().expect("events path"),
            Some("/tmp/sozu-events.sock".to_string())
        );
    }

    /// `Config` is serialized whole into the upgrade snapshot, so a main
    /// process predating these keys hands a newer binary a JSON object
    /// without them.
    #[test]
    fn a_config_without_the_events_keys_deserializes() {
        // Build what this binary writes, then strip exactly the keys an older
        // main would not have written. Hand-writing the JSON would only test
        // whichever fields the test author happened to remember.
        let current = Config {
            config_path: "/tmp/test_config.toml".to_string(),
            command_socket: "/tmp/sozu.sock".to_string(),
            events_socket: Some("/tmp/sozu-events.sock".to_string()),
            events_socket_allowed_uids: Some(vec![1000]),
            ..Default::default()
        };

        let mut value = serde_json::to_value(&current).expect("the current config must serialize");
        let object = value.as_object_mut().expect("a config serializes to a map");
        for key in [
            "events_socket",
            "events_socket_mode",
            "events_socket_queue_size",
            "events_socket_max_readers",
            "events_socket_allowed_uids",
            "events_socket_allowed_gids",
        ] {
            assert!(
                object.remove(key).is_some(),
                "{key} must be present before it is stripped, or this test proves nothing"
            );
        }

        let config: Config =
            serde_json::from_value(value).expect("an older snapshot's config must deserialize");
        assert!(config.events_socket.is_none());
        assert_eq!(config.events_socket_mode, DEFAULT_EVENTS_SOCKET_MODE);
        assert_eq!(
            config.events_socket_queue_size,
            DEFAULT_EVENTS_SOCKET_QUEUE_SIZE
        );
        assert_eq!(
            config.events_socket_max_readers,
            DEFAULT_EVENTS_SOCKET_MAX_READERS
        );
        assert!(config.events_socket_allowed_uids.is_none());
    }

    /// Every warning of a load comes back to the caller, once and in the order
    /// of the load: of the listeners, of the frontends, and of the file as a
    /// whole. A load that ends with an error gives those it had. A load that
    /// did not ask for them keeps none.
    ///
    /// TO SEE THIS RED: remove the `warn!` that `config.rs` defines after its
    /// `use`. Measured: `left: []`.
    #[test]
    fn a_load_returns_its_warnings() {
        const LISTENER: &str = r#"
evict_on_queue_full = true
max_connections = 50

[[listeners]]
protocol = "https"
address = "127.0.0.1:8443"
client_auth = "none"
client_ca_certificates = ["/nowhere/ca.pem"]
hsts = { enabled = true, max_age = 60 }
"#;
        const WRONG_CLUSTER: &str = r#"
[clusters.app]
protocol = "tcp"
frontends = [{ address = "127.0.0.1:8443" }]
backends = []
"#;
        let dir = tempfile::tempdir().expect("tempdir");
        let load = |toml_content: &str| {
            let path = dir.path().join("config.toml");
            std::fs::write(&path, toml_content).expect("write config");
            Config::load_from_path_with_warnings(path.to_str().expect("utf-8 path"))
        };
        let starts = |warnings: &[String]| -> Vec<String> {
            warnings
                .iter()
                .map(|warning| warning.chars().take(38).collect())
                .collect()
        };
        let client_auth = "HTTPS listener 127.0.0.1:8443: client_";
        let hsts = "HSTS max_age = 60s on listener is belo";
        let eviction = "evict_on_queue_full enabled with a cap";

        let (loaded, warnings) = load(LISTENER);
        loaded.expect("a file with warnings loads");
        assert_eq!(starts(&warnings), [client_auth, hsts, eviction]);

        // the second load starts from nothing
        let (loaded, warnings) = load(&format!("{LISTENER}{WRONG_CLUSTER}"));
        loaded.expect_err("a TCP frontend on an HTTPS listener is refused");
        assert_eq!(starts(&warnings), [client_auth, hsts]);

        assert!(
            KEPT_WARNINGS.with_borrow(Option::is_none),
            "a warning written after the load goes to the logger"
        );
    }

    /// A private key in the chain of a frontend or of a listener is left out of what the
    /// file gives, and so is one in `certificate`, with a warning that names the file and
    /// shows nothing of the key.
    ///
    /// TO SEE THIS RED: remove the call to `without_other_blocks` in
    /// `split_certificate_chain_and_tell` (`crates/command/src/certificate.rs`).
    #[test]
    fn a_private_key_in_a_chain_file_is_left_out_with_a_warning() {
        let leaf = include_str!("../assets/certificate.pem");
        let key = include_str!("../assets/key.pem");
        let link = include_str!("../../lib/assets/tests/certificate-1y.pem");
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).expect("write a file");
            path.to_str().expect("utf-8 path").to_owned()
        };
        let certificate = write("combined.pem", &format!("{key}{leaf}"));
        let key_path = write("key.pem", key);
        let chain = write("chain.pem", &format!("{key}{link}"));
        let files = format!(
            "certificate = {certificate:?}\nkey = {key_path:?}\ncertificate_chain = {chain:?}\n"
        );
        let config = write(
            "config.toml",
            &format!(
                "[[listeners]]\nprotocol = \"https\"\naddress = \"127.0.0.1:8443\"\n{files}\
                 [clusters.app]\nprotocol = \"http\"\nbackends = []\n\
                 [[clusters.app.frontends]]\naddress = \"127.0.0.1:8443\"\n\
                 hostname = \"app.test\"\n{files}"
            ),
        );
        let (loaded, warnings) = Config::load_from_path_with_warnings(&config);
        let config = loaded.expect("the file loads");
        let warnings: Vec<_> = warnings
            .iter()
            .filter(|warning| warning.contains("ignored 1 private key(s)"))
            .collect();
        assert_eq!(warnings.len(), 2, "the listener and the frontend");
        assert!(warnings.iter().all(|warning| warning.contains(&chain)));
        let body = key.lines().nth(1).expect("the first line of the key");
        assert!(warnings.iter().all(|warning| !warning.contains(body)));

        let listener = &config.https_listeners[0];
        assert_eq!(
            listener.certificate.as_deref().map(str::trim),
            Some(leaf.trim())
        );
        assert_eq!(listener.certificate_chain.len(), 1);
        assert_eq!(listener.certificate_chain[0].trim(), link.trim());
        let sent = config
            .generate_config_messages()
            .expect("the orders")
            .into_iter()
            .find_map(|order| match order.content.request_type {
                Some(RequestType::AddCertificate(add)) => Some(add.certificate),
                _ => None,
            })
            .expect("the certificate of the frontend");
        assert_eq!(sent.certificate.trim(), leaf.trim());
        assert_eq!(sent.certificate_chain.len(), 1);
        assert_eq!(sent.certificate_chain[0].trim(), link.trim());
    }

    /// A `saved_state` that no test of another process creates.
    fn state_file_name(test: &str) -> String {
        format!("{test}-{}.json", std::process::id())
    }

    /// A configuration file in `directory` with this `saved_state`.
    fn file_with_saved_state(directory: &Path, saved_state: &str) -> String {
        let path = directory.join("config.toml");
        std::fs::write(&path, format!("saved_state = {saved_state:?}\n")).expect("write config");
        path.to_str().expect("utf-8 path").to_owned()
    }

    /// A relative `saved_state` starts from the directory of the
    /// configuration file, whatever the working directory: the proxy creates
    /// the file there, for its owner alone. An absolute one is kept.
    ///
    /// TO SEE THIS RED: create the path as the file writes it, as releases up
    /// to 2.3.8. Measured: the load fails with `could not get saved state path
    /// from config file input`, and the empty file is in the working directory.
    #[test]
    fn a_saved_state_starts_from_the_directory_of_the_configuration() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let elsewhere = tempfile::tempdir().expect("tempdir");
        let name = state_file_name("beside-the-configuration");
        let absolute = elsewhere.path().join(&name).display().to_string();

        for (saved_state, expected) in [
            (format!("./{name}"), dir.path().join(format!("./{name}"))),
            (absolute.to_owned(), PathBuf::from(&absolute)),
        ] {
            let config = file_with_saved_state(dir.path(), &saved_state);
            let config = Config::load_from_path(&config).expect("the configuration loads");
            assert_eq!(config.saved_state.as_deref(), expected.to_str());
            let created = metadata(&expected).expect("the state file is created");
            assert_eq!(created.permissions().mode() & 0o777, 0o600);
            assert_eq!(created.len(), 0);
        }
        assert!(
            !Path::new(&name).exists(),
            "the working directory holds no state file"
        );
    }

    /// Only the proxy creates its state file. A control command and the check
    /// give the same path and leave the directory as it was, a dangling link
    /// at the path included.
    ///
    /// TO SEE THIS RED: create the file in every load, as releases up to 2.3.8.
    #[test]
    fn only_the_proxy_creates_its_state_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let name = state_file_name("not-created");
        let config = file_with_saved_state(dir.path(), &name);
        let state_file = dir.path().join(&name);

        let control = Config::load_from_path_for_control(&config).expect("the control load");
        assert_eq!(control.saved_state.as_deref(), state_file.to_str());
        assert!(
            !state_file.exists(),
            "a control command creates no state file"
        );
        let (checked, warnings) = Config::check_from_path(&config);
        assert_eq!(checked.expect("the check").saved_state, control.saved_state);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!state_file.exists(), "the check creates no state file");

        let target = dir.path().join("target-of-the-link");
        std::os::unix::fs::symlink(&target, &state_file).expect("plant the link");
        Config::load_from_path_for_control(&config).expect("the control load");
        Config::check_from_path(&config).0.expect("the check");
        assert!(!target.exists(), "neither follows a link to create a file");
    }

    /// The check refuses the state file that no account can create, and says
    /// which. A control command, which does not use it, does not mind. An
    /// empty path names no file for any of them.
    ///
    /// TO SEE THIS RED: remove the call to `check_saved_state`, or create the
    /// file in every load, as releases up to 2.3.8.
    #[test]
    fn a_check_refuses_a_state_file_nobody_can_create() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = file_with_saved_state(dir.path(), "missing/state.json");

        let started = Config::load_from_path(&config).expect_err("the start fails");
        let checked = Config::check_from_path(&config)
            .0
            .expect_err("the start fails, so does the check");
        for error in [started, checked] {
            let error = error.to_string();
            assert!(
                error.contains("missing/state.json") && error.contains("No such file"),
                "the error names the file and the reason, got: {error}"
            );
        }
        Config::load_from_path_for_control(&config).expect("a control command goes on");

        let config = file_with_saved_state(dir.path(), "");
        for refused in [
            Config::load_from_path(&config),
            Config::load_from_path_for_control(&config),
            Config::check_from_path(&config).0,
        ] {
            assert!(matches!(refused, Err(ConfigError::SaveStatePath(_))));
        }
    }

    /// How every warning about a key that does nothing ends. The next major version
    /// is to do what it says: this text then goes, and so do the warnings.
    const REFUSED_LATER: &str = ". The next major version of Sōzu will refuse such a file";

    /// The TLS settings that load and do nothing are said to, once each, with
    /// the listener or the frontend that holds them. They change nothing to
    /// the listener, and a file without them says nothing.
    ///
    /// TO SEE THIS RED: remove the warning of `cipher_suites` and the two of
    /// `tls_versions`. Measured: no warning, where three are expected. Or use
    /// `warn!` for one of them.
    #[test]
    fn a_tls_setting_without_effect_is_told() {
        let load = |suites: &str, versions: &str| {
            let (config, warnings) = collect_warnings(|| {
                build_toml(&format!(
                    r#"
[[listeners]]
protocol = "https"
address = "127.0.0.1:8443"
{suites}

[clusters.app]
protocol = "http"
backends = []
[[clusters.app.frontends]]
address = "127.0.0.1:8443"
hostname = "app.test"
certificate = "../lib/assets/certificate.pem"
key = "../lib/assets/key.pem"
{versions}

[clusters.relay]
protocol = "tcp"
backends = []
[[clusters.relay.frontends]]
address = "127.0.0.1:9443"
{versions}
"#
                ))
            });
            (config.expect("the file loads"), warnings)
        };

        let (plain, warnings) = load("", "");
        assert_eq!(warnings, Vec::<String>::new());

        let (config, mut warnings) = load(
            r#"cipher_suites = ["TLS13_AES_256_GCM_SHA384"]"#,
            r#"tls_versions = ["TLS_V13"]"#,
        );
        // the clusters come in the order of a `HashMap`
        warnings.sort();
        let expected = [
            "HTTPS listener 127.0.0.1:8443: cipher_suites has no effect",
            "TCP frontend 127.0.0.1:9443: tls_versions has no effect",
            "frontend app/app.test on 127.0.0.1:8443: tls_versions has no effect",
        ];
        assert_eq!(warnings.len(), expected.len(), "{warnings:?}");
        for (warning, expected) in warnings.iter().zip(expected) {
            assert!(warning.starts_with(expected), "{warning}");
            assert!(warning.ends_with(REFUSED_LATER), "{warning}");
        }

        let [listener] = config.https_listeners.as_slice() else {
            panic!("one HTTPS listener: {:?}", config.https_listeners);
        };
        assert_eq!(listener.cipher_list, plain.https_listeners[0].cipher_list);
        assert_eq!(listener.cipher_list, DEFAULT_CIPHER_LIST);
        assert_eq!(listener.versions, plain.https_listeners[0].versions);
    }

    /// The warnings of the file `toml`, which loads, in alphabetical order: the
    /// clusters come in that of a `HashMap`.
    fn warnings_of(toml: &str) -> (Config, Vec<String>) {
        let (config, mut warnings) = collect_warnings(|| build_toml(toml));
        warnings.sort();
        (config.expect("the file loads"), warnings)
    }

    /// The keys of HTTP on a TCP cluster and on its frontends, those of TCP on
    /// an HTTP or a UDP one: they load, and nothing reads them there. Each is
    /// told, in one line per cluster or frontend, which says that the next major
    /// version refuses the file.
    ///
    /// TO SEE THIS RED: in `warn_of_idle_keys`, return at once, drop the filter,
    /// or use `warn!`; or take any key out of a list.
    #[test]
    fn a_key_that_nothing_reads_is_told() {
        let (_, warnings) = warnings_of(
            r#"
[[listeners]]
protocol = "udp"
address = "127.0.0.1:5353"

[clusters.relay]
protocol = "tcp"
sticky_session = true
https_redirect = true
https_redirect_port = 8443
http2 = true
answer_503 = "/nowhere/503.http"
answers = { "503" = "HTTP/1.1 503 Service Unavailable\r\n\r\n" }
authorized_hashes = ["user:00"]
www_authenticate = "staff"
retry_after = 5
backends = []
[clusters.relay.udp]
responses = 1
[[clusters.relay.frontends]]
address = "127.0.0.1:9443"
key = "key.pem"
path_type = "PREFIX"
method = "GET"
position = "PRE"
redirect = "permanent"
redirect_scheme = "use-https"
redirect_template = "HTTP/1.1 301 Moved Permanently\r\n\r\n"
rewrite_host = "www.test"
rewrite_path = "/www"
rewrite_port = 8080
required_auth = true
headers = [{ position = "request", key = "x-a", value = "1" }]
hsts = { enabled = true }

[clusters.dns]
protocol = "tcp"
send_proxy = true
backends = []
[clusters.dns.udp]
responses = 1
[[clusters.dns.frontends]]
address = "127.0.0.1:5353"
hostname = "dns.test"
alpn = ["dot"]

[clusters.web]
protocol = "http"
send_proxy = true
backends = []
[clusters.web.udp]
responses = 1
[[clusters.web.frontends]]
address = "127.0.0.1:8080"
hostname = "web.test"
"#,
        );
        assert_eq!(
            warnings,
            [
                "TCP frontend 127.0.0.1:9443: key, path_type, method, position, redirect, \
                 redirect_scheme, redirect_template, rewrite_host, rewrite_path, rewrite_port, \
                 required_auth, headers, hsts have no effect, a TCP cluster relays bytes and \
                 reads no request in them",
                "UDP frontend 127.0.0.1:5353: hostname, alpn have no effect, a datagram names no \
                 host: its cluster gets all those of the listener",
                "cluster dns: send_proxy has no effect, its frontends are on UDP listeners: set \
                 send_proxy_protocol in its udp table",
                "cluster relay: sticky_session, https_redirect, https_redirect_port, http2, \
                 answer_503, answers, authorized_hashes, www_authenticate, retry_after have no \
                 effect, a TCP cluster relays bytes and reads no request in them",
                "cluster relay: udp has no effect, none of its frontends is on a UDP listener",
                "cluster web: send_proxy has no effect, the backends of an HTTP cluster get the \
                 address of the client in the forwarding headers",
                "cluster web: udp has no effect, an HTTP cluster relays no datagram",
            ]
            .map(|warning| format!("{warning}{REFUSED_LATER}"))
        );
    }

    /// Nothing is said of a key that says no more than its default, of `udp` and
    /// `send_proxy` on a cluster that has frontends of both kinds, nor of `udp` on
    /// one whose frontends are yet to come.
    ///
    /// TO SEE THIS RED: in the lists of `FileClusterConfig::to_cluster_config_with`
    /// and `FileClusterFrontendConfig::to_tcp_front`, take a `false` or an empty
    /// list for a key that is set; or in `ConfigBuilder::populate_clusters`, warn
    /// of `udp` when any frontend is on a TCP listener, or when there is none.
    #[test]
    fn a_key_that_changes_nothing_is_not_told() {
        let (_, warnings) = warnings_of(
            r#"
[[listeners]]
protocol = "udp"
address = "127.0.0.1:5353"

[clusters.both]
protocol = "tcp"
send_proxy = true
sticky_session = false
https_redirect = false
http2 = false
answers = {}
authorized_hashes = []
backends = []
[clusters.both.udp]
send_proxy_protocol = true
[[clusters.both.frontends]]
address = "127.0.0.1:5353"
[[clusters.both.frontends]]
address = "127.0.0.1:9443"
hostname = "both.test"
alpn = ["dot"]
position = "TREE"
required_auth = false
headers = []

[clusters.later]
protocol = "tcp"
send_proxy = true
frontends = []
backends = []
[clusters.later.udp]
send_proxy_protocol = true

[clusters.web]
protocol = "http"
send_proxy = false
backends = []
[[clusters.web.frontends]]
address = "127.0.0.1:8080"
hostname = "web.test"
"#,
        );
        assert_eq!(warnings, Vec::<String>::new());
    }

    /// A certificate and its key come together, on the frontend or on its
    /// listener. One without the other loads. With a certificate alone, no worker
    /// serves the frontend: its order is that of an HTTP frontend, for an HTTPS
    /// listener. A key alone, or a chain, is left aside.
    ///
    /// TO SEE THIS RED: in `ConfigBuilder::populate_clusters`, drop the warning of
    /// a certificate without a key, or the one of a key without a certificate.
    #[test]
    fn a_certificate_without_its_key_is_told() {
        const CERTIFICATE: &str = r#"certificate = "../lib/assets/certificate.pem""#;
        const KEY: &str = r#"key = "../lib/assets/key.pem""#;
        const CHAIN: &str = r#"certificate_chain = "../lib/assets/certificate_chain.pem""#;
        let no_key = [
            "its certificate has no key, so no worker serves it: set key beside \
                       certificate, on the frontend or on its listener, to a file that can be \
                       read",
        ];
        let of_listener = "it takes the certificate and the key of its listener, as it has no \
                           certificate of its own";
        let plain = "it is served over plain HTTP, as it has no certificate";
        let key_of_listener = format!("key has no effect, {of_listener}");
        let key_in_plain = format!("key has no effect, {plain}");
        let both_in_plain = format!("key, certificate_chain have no effect, {plain}");

        // What the listener holds, `None` when the file does not declare it.
        for (listener, frontend, expected) in [
            (Some(("https", vec![])), vec![CERTIFICATE], &no_key[..]),
            (Some(("https", vec![])), vec![CERTIFICATE, CHAIN], &no_key),
            (None, vec![CERTIFICATE], &no_key),
            (Some(("https", vec![CERTIFICATE])), vec![], &no_key),
            (
                Some(("https", vec![CERTIFICATE, KEY])),
                vec![CERTIFICATE],
                &no_key,
            ),
            (
                Some(("https", vec![CERTIFICATE, KEY])),
                vec![KEY],
                &[key_of_listener.as_str()],
            ),
            (Some(("http", vec![])), vec![KEY], &[key_in_plain.as_str()]),
            (None, vec![KEY, CHAIN], &[both_in_plain.as_str()]),
            // Whole, or none where none is needed.
            (Some(("https", vec![])), vec![CERTIFICATE, KEY], &[]),
            (Some(("https", vec![])), vec![CERTIFICATE, KEY, CHAIN], &[]),
            (Some(("https", vec![CERTIFICATE, KEY])), vec![], &[]),
            (None, vec![CERTIFICATE, KEY], &[]),
            (Some(("http", vec![])), vec![], &[]),
            (None, vec![], &[]),
        ] {
            let declared = listener.as_ref().map_or(String::new(), |(protocol, keys)| {
                format!(
                    "[[listeners]]\nprotocol = \"{protocol}\"\naddress = \"127.0.0.1:8443\"\n{}\n",
                    keys.join("\n")
                )
            });
            let toml = format!(
                r#"
{declared}
[clusters.app]
protocol = "http"
backends = []
[[clusters.app.frontends]]
address = "127.0.0.1:8443"
hostname = "app.test"
{}
"#,
                frontend.join("\n")
            );
            let (config, warnings) = warnings_of(&toml);
            let expected: Vec<String> = expected
                .iter()
                .map(|warning| {
                    format!("frontend app/app.test on 127.0.0.1:8443: {warning}{REFUSED_LATER}")
                })
                .collect();
            assert_eq!(warnings, expected, "{toml}");

            // The order fits the listener, unless the warning says otherwise.
            let orders = config.clusters["app"].generate_requests().expect("orders");
            let asks_for_https = orders
                .iter()
                .any(|order| matches!(order.request_type, Some(RequestType::AddHttpsFrontend(_))));
            let speaks_https = config.https_listeners.len() == 1;
            let is_served = asks_for_https == speaks_https;
            let said_unserved = warnings
                .iter()
                .any(|said| said.contains("no worker serves it"));
            assert_eq!(is_served, !said_unserved, "{toml}");
        }
    }

    /// A TCP cluster on the address of an HTTP or HTTPS listener is refused, and
    /// the error names the protocol of that listener.
    ///
    /// TO SEE THIS RED: in `ConfigBuilder::populate_clusters`, answer `Http` for
    /// both. Measured: `Can not set this frontend on a Http listener`.
    #[test]
    fn a_tcp_cluster_on_another_listener_learns_its_protocol() {
        for (protocol, named) in [("http", "Http"), ("https", "Https")] {
            let error = build_toml(&format!(
                r#"
[[listeners]]
protocol = "{protocol}"
address = "127.0.0.1:8443"
[clusters.relay]
protocol = "tcp"
frontends = [{{ address = "127.0.0.1:8443" }}]
backends = []
"#
            ))
            .expect_err("refused");
            assert_eq!(
                error.to_string(),
                format!("Can not set this frontend on a {named} listener")
            );
        }
    }

    /// The file at the top level takes any key, and says which ones it does not
    /// know, and that the next major version refuses it. The table of a listener
    /// written without its prefix is one of them: it takes the keys written after
    /// it away from the listener, `client_auth` included.
    ///
    /// TO SEE THIS RED: in `FileConfig::load_from_path`, drop the loop on
    /// `unknown_top_level_keys`, or its hint.
    #[test]
    fn an_unknown_top_level_key_is_told() {
        let told = |toml: &str| {
            let ((config, path), warnings) = collect_warnings(|| build_file(toml));
            config.expect("the file loads");
            let prefix = format!("{path}: the top-level key ");
            let warnings = warnings.iter().map(|warning| {
                let told = warning.strip_prefix(&prefix);
                let told = told.and_then(|told| told.strip_suffix(REFUSED_LATER));
                told.unwrap_or_else(|| panic!("{warning}")).to_owned()
            });
            warnings.collect::<Vec<_>>()
        };
        let no_effect = "is unknown, it has no effect and neither has what is written under it";
        assert_eq!(
            told(
                "worker_cout = 4\nworker_count = 2\nmetrics.address = \"127.0.0.1:8125\"\n\
                 \"a\\nb\" = 1\n[metriks]\naddress = \"127.0.0.1:8125\"\n[[listener]]\n"
            ),
            ["a\\nb", "listener", "metriks", "worker_cout"]
                .map(|key| format!("\"{key}\" {no_effect}"))
        );
        assert_eq!(
            told(
                r#"
[[listeners]]
protocol = "https"
address = "127.0.0.1:8443"
[answers]
"404" = "HTTP/1.1 404 Not Found\r\n\r\n"
client_auth = "require"
"#
            ),
            [format!(
                "\"answers\" {no_effect}. A listener has a key of that name: write it in its \
                 [[listeners]] entry"
            )]
        );
    }

    /// TO SEE THIS RED: in `ConfigBuilder::into_config`, drop the loop on the errors of
    /// `read_logging_spec`.
    #[test]
    fn a_log_level_that_cannot_be_read_is_told() {
        let told = |log_level: &str| {
            let ((config, _), warnings) =
                collect_warnings(|| build_file(&format!("log_level = {log_level:?}\n")));
            config.expect("the file loads");
            warnings
        };
        let levels = "A level is off, error, warn, info, debug or trace";
        assert_eq!(
            told("warning"),
            [format!(
                "log_level = \"warning\": Invalid log level: warning, every line is logged, \
                 as with \"trace\". {levels}"
            )]
        );
        assert_eq!(
            told("error,sozu_lib=verbose"),
            [format!(
                "log_level = \"error,sozu_lib=verbose\": Invalid log level: sozu_lib=verbose, \
                 this filter is ignored. {levels}"
            )]
        );
        for readable in [
            "off",
            "Info",
            "error, sozu_lib=debug",
            "sozu_lib=trace,warn",
        ] {
            assert_eq!(told(readable), Vec::<String>::new(), "{readable}");
        }
    }

    /// The two sample files load without a warning: each of their keys is known,
    /// and does something where it is.
    ///
    /// TO SEE THIS RED: write `worker_cout = 2` at the top of
    /// `crates/bin/config.toml`.
    #[test]
    fn the_sample_files_give_no_warning() {
        for path in ["../bin/config.toml", "../../os-build/config.toml"] {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/").to_owned() + path;
            let (file, warnings) = collect_warnings(|| FileConfig::load_from_path(&path));
            let file = file.unwrap_or_else(|error| panic!("{path}: {error}"));
            assert_eq!(warnings, Vec::<String>::new(), "{path}");
            let (config, warnings) = collect_warnings(|| {
                let mut builder = ConfigBuilder::new(file, &path).without_backend_resolution();
                builder.into_config()
            });
            config.unwrap_or_else(|error| panic!("{path}: {error}"));
            assert_eq!(warnings, Vec::<String>::new(), "{path}");
        }
    }

    /// An empty `tls_versions` means the default versions, like an absent one:
    /// `sozu listener https add` without `--tls-versions` builds its listener
    /// with an empty list, which the workers refused.
    ///
    /// TO SEE THIS RED: take the list as it is when it is empty. Measured:
    /// `left: []`.
    #[test]
    fn an_empty_list_of_tls_versions_means_the_default_ones() {
        let versions = |tls_versions: Option<Vec<TlsVersion>>| {
            let mut listener =
                ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 8443));
            listener.tls_versions = tls_versions;
            listener.to_tls(None).expect("the listener builds").versions
        };
        let both = [TlsVersion::TlsV12 as i32, TlsVersion::TlsV13 as i32];
        assert_eq!(versions(Some(Vec::new())), both);
        assert_eq!(versions(None), both);
        assert_eq!(
            versions(Some(vec![TlsVersion::TlsV13])),
            [TlsVersion::TlsV13 as i32]
        );
    }

    /// `alpn_protocols = ["h2"]` alone does not require HTTP/2, and the load
    /// says so. With `disable_http11` it does, and there is nothing to say.
    ///
    /// TO SEE THIS RED: give the warning whatever `disable_http11` is.
    /// Measured: `the listener requires HTTP/2`.
    #[test]
    fn an_alpn_of_h2_alone_is_told_unless_http11_is_disabled() {
        let warnings = |alpn_protocols: &str| {
            let (config, warnings) = collect_warnings(|| {
                build_toml(&format!(
                    "[[listeners]]\nprotocol = \"https\"\naddress = \"127.0.0.1:8443\"\n{alpn_protocols}"
                ))
            });
            config.expect("the file loads");
            warnings
        };
        let told = warnings("alpn_protocols = [\"h2\"]");
        assert_eq!(told.len(), 1, "{told:?}");
        for part in [
            "127.0.0.1:8443",
            "is still served HTTP/1.1",
            "disable_http11 = true",
        ] {
            assert!(told[0].contains(part), "{part:?} is missing: {told:?}");
        }
        assert!(
            warnings("alpn_protocols = [\"h2\"]\ndisable_http11 = true").is_empty(),
            "the listener requires HTTP/2"
        );
        assert!(warnings("").is_empty());
    }

    /// A certificate, and a private key that is none.
    fn health_check_pem(name: &str) -> String {
        let path = format!("{}/../lib/assets/mtls/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).expect("a test asset")
    }

    fn tls_check(mode: HealthCheckMode) -> HealthCheckConfig {
        HealthCheckConfig {
            mode: mode as i32,
            tls: Some(BackendTlsConfig {
                server_name: Some("app.internal".to_owned()),
                verification: Some(BackendTlsVerification::CaCertificates as i32),
                ca_certificates: vec![health_check_pem("ca-cert.pem")],
            }),
            ..health_check_with_headers(&[])
        }
    }

    /// TO SEE THIS RED: return `Ok(())` at the head of
    /// `validate_health_check_tls`, or drop a `Tls` arm of
    /// `validate_health_check_config`.
    #[test]
    fn health_check_validation_covers_the_tls_modes() {
        use HealthCheckMode::{Http, Https, Tcp, Tls};
        type Edit = fn(&mut HealthCheckConfig);
        fn tls(config: &mut HealthCheckConfig) -> &mut BackendTlsConfig {
            config.tls.as_mut().expect("a TLS client")
        }
        let accepted: [(HealthCheckMode, Edit); 14] = [
            (Https, |_| {}),
            (Tls, |_| {}),
            (Tls, |c| c.uri.clear()),
            (Https, |c| tls(c).server_name = None),
            (Tls, |c| tls(c).server_name = None),
            (Https, |c| c.method = Some(1)),
            (Https, |c| c.expected_status = 204),
            (Https, |c| c.alpn = Some(HealthCheckAlpn::Http11 as i32)),
            (Https, |c| c.alpn = Some(HealthCheckAlpn::H2 as i32)),
            (Https, |c| c.port = Some(8443)),
            (Tls, |c| {
                tls(c).verification = Some(BackendTlsVerification::None as i32);
                tls(c).ca_certificates.clear();
            }),
            (Https, |c| {
                tls(c).verification = Some(BackendTlsVerification::SystemRoots as i32);
                tls(c).ca_certificates.clear();
            }),
            (Tls, |c| {
                tls(c).verification = None;
                tls(c).ca_certificates.clear();
            }),
            (Https, |c| {
                *tls(c) = BackendTlsConfig::default();
                c.headers = health_check_with_headers(&[("Authorization", "")]).headers;
            }),
        ];
        for (index, (mode, edit)) in accepted.into_iter().enumerate() {
            let mut config = tls_check(mode);
            edit(&mut config);
            assert_eq!(
                validate_health_check_config(&config),
                Ok(()),
                "{mode:?} {index}"
            );
        }

        let header = |config: &mut HealthCheckConfig| {
            config.headers = health_check_with_headers(&[("Authorization", "")]).headers;
        };
        let mut verified = tls_check(Https);
        header(&mut verified);
        assert_eq!(validate_health_check_config(&verified), Ok(()));

        let refused: [(HealthCheckMode, Edit, &str); 27] = [
            (Http, |_| {}, "tls applies to modes"),
            (Tcp, |_| {}, "tls applies to modes"),
            (Https, |c| c.tls = None, "need tls"),
            (Tls, |c| c.tls = None, "need tls"),
            (Https, |c| c.uri = "health".to_owned(), "start with"),
            (Tls, |c| c.expected_status = 200, "HTTPS mode only"),
            (
                Tls,
                |c| {
                    c.accepted_statuses = vec![HttpStatusRange {
                        start: 200,
                        end: 200,
                    }]
                },
                "HTTPS mode only",
            ),
            (Tls, |c| c.method = Some(0), "HTTPS mode only"),
            (
                Tls,
                |c| c.headers = vec![HealthCheckHeader::default()],
                "HTTPS mode only",
            ),
            (Tls, |c| c.alpn = Some(0), "alpn applies"),
            (Http, |c| (c.tls, c.alpn) = (None, Some(0)), "alpn applies"),
            (Tcp, |c| (c.tls, c.alpn) = (None, Some(1)), "alpn applies"),
            (Https, |c| c.alpn = Some(2), "http/1.1 or h2"),
            (Https, |c| c.method = Some(2), "GET or HEAD"),
            (Https, |c| tls(c).verification = Some(3), "unknown"),
            (Https, |c| tls(c).verification = Some(-1), "unknown"),
            (Https, |c| tls(c).verification = Some(0), "CA_CERTIFICATES"),
            (Tls, |c| tls(c).verification = None, "CA_CERTIFICATES"),
            (Https, |c| tls(c).ca_certificates.clear(), "needs ca"),
            (Https, |c| tls(c).verification = Some(2), "no use with"),
            (
                Https,
                |c| tls(c).server_name = Some(String::new()),
                "DNS name",
            ),
            (
                Tls,
                |c| tls(c).server_name = Some("10.0.0.1".to_owned()),
                "DNS name",
            ),
            (
                Https,
                |c| tls(c).ca_certificates.push(String::new()),
                "PEM certificates",
            ),
            (
                Https,
                |c| tls(c).ca_certificates.push(health_check_pem("ca-key.pem")),
                "PEM certificates",
            ),
            (
                Https,
                |c| tls(c).ca_certificates[0].push_str(&health_check_pem("ca-key.pem")),
                "PEM certificates",
            ),
            (
                Https,
                |c| tls(c).ca_certificates[0].push_str("-----BEGIN "),
                "PEM certificates",
            ),
            (
                Https,
                |c| {
                    let bundle = health_check_pem("ca-cert.pem").repeat(200);
                    tls(c).ca_certificates = vec![bundle];
                },
                "65536 bytes",
            ),
        ];
        for (index, (mode, edit, expected)) in refused.into_iter().enumerate() {
            let mut config = tls_check(mode);
            edit(&mut config);
            let error = validate_health_check_config(&config)
                .expect_err(&format!("{mode:?} {index} must be refused"));
            assert!(error.contains(expected), "{mode:?} {index}: {error}");
        }

        let mut unknown = tls_check(Https);
        unknown.mode = 4;
        assert!(validate_health_check_config(&unknown).is_err());

        let mut unverified = tls_check(Https);
        tls(&mut unverified).verification = Some(BackendTlsVerification::None as i32);
        tls(&mut unverified).ca_certificates.clear();
        assert_eq!(validate_health_check_config(&unverified), Ok(()));
        header(&mut unverified);
        let error = validate_health_check_config(&unverified).unwrap_err();
        assert!(error.contains("verified backend"), "{error}");
    }

    /// A certificate that is the PEM of something else, and one cut short, are
    /// refused, and 64 KiB of certificates are the most that is accepted.
    #[test]
    fn health_check_ca_certificates_parse_and_stay_within_their_bound() {
        let pem = health_check_pem("ca-cert.pem");
        let check = |pem: &str| validate_health_check_ca_certificates(&[pem.to_owned()]);
        assert_eq!(check(&pem), Ok(()));
        assert_eq!(check(&pem.repeat(3)), Ok(()));
        assert_eq!(check(&pem.replace('\n', "\r\n")), Ok(()));
        let padded = |size: usize| format!("{}{pem}", "\n".repeat(size - pem.len()));
        assert_eq!(check(&padded(HEALTH_CHECK_MAX_CA_BYTES)), Ok(()));
        assert!(check(&padded(HEALTH_CHECK_MAX_CA_BYTES + 1)).is_err());
        let halves = [
            padded(HEALTH_CHECK_MAX_CA_BYTES / 2),
            padded(HEALTH_CHECK_MAX_CA_BYTES / 2 + 1),
        ];
        assert!(validate_health_check_ca_certificates(&halves).is_err());

        for wrong in [
            String::new(),
            "no certificate".to_owned(),
            pem[..pem.len() / 2].to_owned(),
            pem.replacen("MII", "AAA", 1),
            pem.replace("CERTIFICATE", "PRIVATE KEY"),
            health_check_pem("crl-current.pem"),
            // The reader skips a block whose first line is indented.
            format!("{pem} {}", health_check_pem("ca-key.pem")),
            format!("{pem} {pem}"),
            // Text that the reader ignores would come back in the answer to a query.
            format!("# Bearer 91ab\n{pem}"),
            format!("{pem}MC4CAQAwBQYDK2VwBCIEIA\n"),
            pem.replacen("-----\n", "-----\nComment: Bearer 91ab\n\n", 1),
            pem.replacen("-----\n", "-----Bearer91ab\n", 1),
            pem.replacen("-----END", "-----END x\rBearer 91ab\n-----END", 1),
            pem.replacen("\n-----END", "\r\n-----END x\nBearer 91ab\n-----END", 1),
            pem.replacen("\n-----END", "\r\r\n-----END", 1),
        ] {
            assert!(check(&wrong).is_err(), "{} bytes", wrong.len());
        }
    }

    /// A bundle has comments around its certificates, which are not sent. Another PEM
    /// block refuses the whole file, and so does a file over the bound, which is not
    /// read further.
    ///
    /// TO SEE THIS RED: send the contents of `ca_file` as they are in
    /// `HealthCheckTlsOptions::apply_to`, or read the whole file.
    #[test]
    fn a_ca_file_only_gives_its_certificates() {
        let pem = health_check_pem("ca-cert.pem");
        let apply = |contents: &str| {
            let mut config = tls_check(HealthCheckMode::Https);
            config.mode = HealthCheckMode::Http as i32;
            config.tls = None;
            config.alpn = None;
            let options = HealthCheckTlsOptions {
                tls: true,
                ca_certificates: Some(contents.to_owned()),
                ..Default::default()
            };
            options.apply_to(&mut config)?;
            validate_health_check_config(&config)?;
            Ok::<_, &str>(config.tls.expect("a TLS client").ca_certificates)
        };
        let bundle = format!("# Private authority, Bearer 91ab\n{pem}\nThe next one\n{pem}91ab");
        let expected = pem.repeat(2);
        assert_eq!(apply(&bundle), Ok(vec![expected]));
        for wrong in [
            format!("{pem}{}", health_check_pem("ca-key.pem")),
            format!("{pem} {}", health_check_pem("ca-key.pem")),
            "Bearer 91ab".to_owned(),
            pem[..pem.len() / 2].to_owned(),
        ] {
            assert!(apply(&wrong).is_err(), "{} bytes", wrong.len());
        }
        let padded = format!("{pem}{}", "#".repeat(HEALTH_CHECK_MAX_CA_BYTES));
        assert!(apply(&padded).unwrap_err().contains("65536 bytes"));

        let endless = read_health_check_ca_file(Path::new("/dev/zero")).unwrap();
        assert_eq!(endless.len(), HEALTH_CHECK_MAX_CA_BYTES + 1);
    }

    /// What an operator gives by mistake for a certificate never comes back.
    #[test]
    fn a_health_check_never_prints_the_pem_it_holds() {
        let key = health_check_pem("ca-key.pem");
        let mut config = tls_check(HealthCheckMode::Https);
        config
            .tls
            .as_mut()
            .unwrap()
            .ca_certificates
            .push(key.to_owned());
        let error = validate_health_check_config(&config).unwrap_err();
        let shown = format!(
            "{error} {config:?} {:?}",
            crate::proto::command::SetHealthCheck {
                cluster_id: "app".to_owned(),
                config: config.to_owned(),
            }
        );
        assert!(shown.contains("app.internal"), "{shown}");
        for pem in &config.tls.as_ref().unwrap().ca_certificates {
            for line in pem.lines() {
                assert!(!shown.contains(line), "a line of PEM is printed");
            }
        }
    }

    #[test]
    fn a_health_check_server_name_is_a_plain_dns_name() {
        let label = "a".repeat(63);
        let longest = format!("{label}.{label}.{label}.{}", "a".repeat(61));
        assert_eq!(longest.len(), 253);
        for name in [
            "a",
            "app.internal",
            "APP-1.Internal",
            "_health.app",
            "1.2.3.a4",
            "a--b.c",
            &longest,
        ] {
            assert!(is_dns_server_name(name), "{name}");
        }
        for name in [
            "",
            ".",
            "app.",
            ".app",
            "a..b",
            "*.app.internal",
            "-a.b",
            "a-.b",
            "10.0.0.1",
            "::1",
            "[::1]",
            "a.1",
            "a b",
            "a:443",
            "a/b",
            "é.app",
            "a\r\nHost: b",
            &format!("{label}a.b"),
            &format!("{longest}a"),
        ] {
            assert!(!is_dns_server_name(name), "{name:?}");
        }
    }

    /// The longest request that still fits with a server name, whose length
    /// replaces the one of the longest address.
    #[test]
    fn health_check_hpack_bound_counts_the_server_name() {
        let bound = |name: Option<&str>| {
            let mut config = tls_check(HealthCheckMode::Https);
            config.tls.as_mut().unwrap().server_name = name.map(ToOwned::to_owned);
            health_check_hpack_upper_bound(&config, &[])
        };
        let by_address = bound(None);
        let cleartext = health_check_with_headers(&[]);
        assert_eq!(
            by_address,
            health_check_hpack_upper_bound(&cleartext, &[]),
            "`:scheme https` costs what `:scheme http` does"
        );
        // `a.b:65535` in place of the longest address and its port.
        assert_eq!(by_address - bound(Some("a.b")), 58 - 9);
        // Past 126 bytes the length takes a second byte.
        let long = format!("{}.{}.{}", "a".repeat(63), "b".repeat(63), "c".repeat(63));
        assert_eq!(bound(Some(&long)) - by_address, long.len() + 6 - 58 + 1);

        let mut config = tls_check(HealthCheckMode::Https);
        config.tls.as_mut().unwrap().server_name = Some(long);
        config.headers = health_check_with_headers(&[("x", "")]).headers;
        config.uri = "/".to_owned();
        let value = || HealthCheckHeaderValue {
            name: "x".to_owned(),
            value: b"v".to_vec(),
        };
        let spare = HEALTH_CHECK_MAX_HPACK_BLOCK - health_check_hpack_upper_bound(&config, &[1]);
        config.uri = format!("/{}", "a".repeat(spare - 2));
        assert_eq!(
            validate_health_check_header_values(&config, &[value()]),
            Ok(())
        );
        config.uri.push('a');
        assert!(validate_health_check_header_values(&config, &[value()]).is_err());
    }

    fn file_health_check(toml: &str) -> Result<HealthCheckConfig, &'static str> {
        toml::from_str::<FileHealthCheckConfig>(toml)
            .expect("the health check must parse")
            .to_proto()
    }

    #[test]
    fn health_check_toml_tls_selects_the_tls_modes() {
        let ca = format!(
            "ca_file = \"{}/../lib/assets/mtls/ca-cert.pem\"\n",
            env!("CARGO_MANIFEST_DIR")
        );
        let https = file_health_check(&format!(
            "tls = true\nsni = \"app.internal\"\nalpn = \"h2\"\n{ca}"
        ))
        .unwrap();
        assert_eq!(https.mode, HealthCheckMode::Https as i32);
        assert_eq!(https.alpn, Some(HealthCheckAlpn::H2 as i32));
        assert_eq!(https.tls, tls_check(HealthCheckMode::Https).tls);
        assert_eq!(health_check_tls_notice(&https), None);

        let by_address = file_health_check(&format!(
            "mode = \"TCP\"\ntls = true\nverify = \"required\"\n{ca}"
        ))
        .unwrap();
        assert_eq!(by_address.mode, HealthCheckMode::Tls as i32);
        assert_eq!(by_address.alpn, None);
        assert!(health_check_verifies_backend_ip(&by_address));
        let notice = health_check_tls_notice(&by_address).unwrap();
        assert!(
            notice.contains("verifies the backend IP address"),
            "{notice}"
        );
        assert!(!notice.contains("any public authority"), "{notice}");

        let unverified =
            file_health_check("tls = true\nverify = \"none\"\nalpn = \"http/1.1\"\n").unwrap();
        assert_eq!(unverified.alpn, Some(HealthCheckAlpn::Http11 as i32));
        assert!(!health_check_verifies_backend_ip(&unverified));
        let notice = health_check_tls_notice(&unverified).unwrap();
        assert!(notice.contains("does not verify"), "{notice}");

        // Without a `ca_file` the authorities are the ones of the system.
        for (toml, name) in [
            ("tls = true\nsni = \"a.b\"\n", Some("a.b")),
            ("tls = true\nverify = \"required\"\n", None),
        ] {
            let config = file_health_check(toml).expect(toml);
            let tls = config.tls.as_ref().expect("a TLS client");
            assert_eq!(tls.verification(), BackendTlsVerification::SystemRoots);
            assert_eq!(tls.server_name.as_deref(), name);
            assert!(tls.ca_certificates.is_empty());
            assert_eq!(health_check_verifies_backend_ip(&config), name.is_none());
            assert_eq!(health_check_tls_notice(&config).is_some(), name.is_none());
        }

        // Of an address, any of these authorities can vouch. With headers, more is at stake.
        let mut by_any = file_health_check("tls = true\n").unwrap();
        for has_headers in [false, true] {
            if has_headers {
                by_any.headers = health_check_with_headers(&[("Authorization", "")]).headers;
            }
            for verification in [None, Some(BackendTlsVerification::SystemRoots as i32)] {
                by_any.tls.as_mut().unwrap().verification = verification;
                let notice = health_check_tls_notice(&by_any).unwrap();
                assert!(notice.contains("backend IP address"), "{notice}");
                assert!(notice.contains("any public authority"), "{notice}");
                assert_eq!(
                    notice.contains("sends header values"),
                    has_headers,
                    "{notice}"
                );
            }
        }

        let cleartext = file_health_check("tls = false\n").unwrap();
        assert_eq!(cleartext.tls, None);
        assert_eq!(health_check_tls_notice(&cleartext), None);

        for (toml, expected) in [
            ("mode = \"HTTPS\"\n", "set tls = true"),
            ("mode = \"TLS\"\n", "set tls = true"),
            ("mode = \"HTTPS\"\ntls = true\n", "set tls = true"),
            ("sni = \"a.b\"\n", "set tls = true"),
            ("verify = \"none\"\n", "set tls = true"),
            ("alpn = \"h2\"\n", "set tls = true"),
            (ca.as_str(), "set tls = true"),
            (&format!("tls = true\nverify = \"none\"\n{ca}"), "no use"),
            ("tls = true\nca_file = \"/nonexistent\"\n", "cannot be read"),
        ] {
            let error = file_health_check(toml).expect_err(toml);
            assert!(error.contains(expected), "{toml}: {error}");
        }
        for toml in ["verify = \"off\"", "alpn = \"h3\"", "tls = \"yes\""] {
            assert!(toml::from_str::<FileHealthCheckConfig>(toml).is_err());
        }
    }

    /// The loader names the file it cannot read, and refuses the IP address of
    /// a backend that has none.
    #[test]
    fn a_file_cluster_refuses_an_unreadable_ca_and_an_ip_check_of_a_unix_backend() {
        let build = |health_check: &str| {
            toml::from_str::<FileClusterConfig>(&format!(
                "protocol = \"http\"\nfrontends = []\nbackends = [\n\
                 {{ address = \"127.0.0.1:1\", unix_path = \"/run/app.sock\" }},\n]\n\
                 [health_check]\ntls = true\n{health_check}"
            ))
            .expect("the cluster must parse")
            .to_cluster_config_with("app", &HashSet::new(), None)
        };
        let error = build("ca_file = \"/nonexistent/ca\"\n").unwrap_err();
        assert!(error.to_string().contains("/nonexistent/ca"), "{error}");

        let ca = format!(
            "ca_file = \"{}/../lib/assets/mtls/ca-cert.pem\"\n",
            env!("CARGO_MANIFEST_DIR")
        );
        for mode in ["mode = \"HTTP\"\n", "mode = \"TCP\"\n"] {
            let error = build(&format!("{mode}{ca}")).unwrap_err();
            assert!(
                matches!(
                    &error,
                    ConfigError::InvalidHealthCheck { reason, .. }
                        if *reason == HEALTH_CHECK_TLS_IP_UNIX_REFUSED
                ),
                "unexpected {error:?}"
            );
            build(&format!("{mode}{ca}sni = \"a.b\"\n")).expect("a name needs no address");
            build(&format!("{mode}verify = \"none\"\n")).expect("nothing is verified");
        }
    }
}
