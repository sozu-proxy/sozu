use std::{collections::BTreeMap, io::IsTerminal, net::SocketAddr, path::PathBuf};

use clap::{ArgAction, CommandFactory, FromArgMatches, Parser, Subcommand};
use sozu_command_lib::{
    config::{ForwardedHeadersMode, HealthCheckAlpnName, HealthCheckVerify},
    proto::command::{
        HealthCheckMethod, HealthCheckMode, LoadBalancingAlgorithms, ObserveMode, OnError,
        RulePosition, TlsVersion, WeightedCluster,
    },
    trusted_sources::IpNetwork,
};
use sozu_lib::protocol::kawa_h1::parser::selected_scanner;

#[derive(Parser, PartialEq, Eq, Clone, Debug)]
#[clap(author, version, about)]
pub struct Args {
    #[clap(
        short = 'c',
        long = "config",
        global = true,
        help = "Sets a custom config file"
    )]
    pub config: Option<String>,
    #[clap(
        short = 't',
        long = "timeout",
        global = true,
        help = "Sets a custom timeout for commands (in milliseconds). 0 disables the timeout"
    )]
    pub timeout: Option<u64>,
    #[clap(
        short = 'j',
        long = "json",
        global = true,
        help = "display responses to queries in a JSON format"
    )]
    pub json: bool,
    #[clap(subcommand)]
    pub cmd: SubCmd,
}

/// What `sozu --version` prints behind the name: the version, the features in the
/// binary, and what this processor makes of `simd`.
fn long_version(features: &str) -> String {
    format!(
        "{} ({})\n{}\n{}{}",
        env!("CARGO_PKG_VERSION"),
        env!("SOZU_BUILD_GIT"),
        features,
        SCANNER_LABEL,
        selected_scanner(),
    )
}

/// The start of the line of `sozu --version` that names the scanner in use:
/// `sse4.2`, `neon`, or `scalar`.
const SCANNER_LABEL: &str = "HTTP/1 scan on this processor: ";

impl paw::ParseArgs for Args {
    type Error = std::io::Error;

    fn parse_args() -> Result<Self, Self::Error> {
        const GREEN: &str = "\x1b[32m";
        const RED: &str = "\x1b[31m";
        const RESET: &str = "\x1b[0m";

        // ANSI escapes are emitted only when stdout is a real TTY. Redirected
        // output (`sozu --version > file`, package-metadata capture, systemd
        // journal) must stay raw ASCII so scripts and downstream parsers do
        // not ingest escape codes. The logger-colour preference is not
        // consulted because the logger is initialised after argument parsing,
        // so its thread-local state is always `false` at this point.
        let plain_features = env!("SOZU_BUILD_FEATURES");
        let use_color = std::io::stdout().is_terminal();
        let features: String = if use_color {
            plain_features
                .split(' ')
                .map(|flag| {
                    if let Some(name) = flag.strip_prefix('+') {
                        format!("{GREEN}+{name}{RESET}")
                    } else if let Some(name) = flag.strip_prefix('-') {
                        format!("{RED}-{name}{RESET}")
                    } else {
                        flag.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            plain_features.to_owned()
        };

        let long_version = long_version(&features);

        // clap requires &'static str for long_version. This intentional leak occurs once
        // during argument parsing (~300 bytes) and lasts for the process lifetime.
        let cmd = Self::command().long_version(long_version.leak() as &'static str);
        let matches = cmd.get_matches();
        Self::from_arg_matches(&matches)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
    }
}

// The `Listener` variant balloons through its HttpListenerCmd/HttpsListenerCmd
// `Update` subvariants. Clap-derive's top-level enum can't be Boxed without
// breaking the derive; accept the disparity.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum SubCmd {
    #[clap(name = "start", about = "launch the main process")]
    Start,
    #[clap(
        name = "worker",
        about = "start a worker (internal command, should not be used directly)"
    )]
    Worker {
        #[clap(long = "id", help = "worker identifier")]
        id: i32,
        #[clap(
            long = "fd",
            help = "IPC file descriptor of the worker to main channel"
        )]
        fd: i32,
        #[clap(
            long = "scm",
            help = "IPC SCM_RIGHTS file descriptor of the worker to main scm socket"
        )]
        scm: i32,
        #[clap(
            long = "configuration-state-fd",
            help = "configuration data file descriptor"
        )]
        configuration_state_fd: i32,
        #[clap(long, hide = true)]
        listener_scm_batches: bool,
        #[clap(long, hide = true, requires = "listener_scm_batches")]
        paused_listener_transfer: Option<String>,
        #[clap(
            long = "command-buffer-size",
            help = "Worker's channel buffer size",
            default_value = "1000000"
        )]
        command_buffer_size: u64,
        #[clap(
            long = "max-command-buffer-size",
            help = "Worker's channel max buffer size"
        )]
        max_command_buffer_size: Option<u64>,
    },
    #[clap(
        name = "upgrade-probe",
        about = "check main-upgrade protocol support (internal command)"
    )]
    UpgradeProbe {
        #[clap(long = "protocol", help = "main-upgrade protocol version")]
        protocol: u16,
    },
    #[clap(
        name = "main",
        about = "start a new main process (internal command, should not be used directly)"
    )]
    Main {
        #[clap(long = "fd", help = "IPC file descriptor")]
        fd: i32,
        #[clap(
            long = "upgrade-fd",
            help = "upgrade data descriptor: a file for the legacy and protocol 2 readers, a socket for protocol 3"
        )]
        upgrade_fd: i32,
        #[clap(long = "upgrade-protocol", help = "main-upgrade protocol version")]
        upgrade_protocol: Option<u16>,
        #[clap(
            long = "command-buffer-size",
            help = "Main process channel buffer size",
            default_value = "1000000"
        )]
        command_buffer_size: u64,
        #[clap(
            long = "max-command-buffer-size",
            help = "Main process channel max buffer size"
        )]
        max_command_buffer_size: Option<u64>,
    },

    // sozu command line
    #[clap(name = "shutdown", about = "shuts down the proxy")]
    Shutdown {
        #[clap(long = "hard", help = "do not wait for connections to finish")]
        hard: bool,
    },
    #[clap(
        name = "upgrade",
        about = "upgrade the main process, then every worker; with --worker, that worker only. Without --worker, each worker has 60 seconds between two messages: a longer --timeout lengthens that, a shorter one does not shorten it, and 0 removes the limit."
    )]
    Upgrade {
        #[clap(
            long = "worker",
            help = "upgrade this worker only, not the main process"
        )]
        worker: Option<u32>,
    },

    #[clap(name = "status", about = "gets information on the running workers")]
    Status,
    #[clap(
        name = "capabilities",
        about = "tells which recent orders the main process and every worker know"
    )]
    Capabilities,
    #[clap(
        name = "metrics",
        about = "gets statistics on the main process and its workers"
    )]
    Metrics {
        #[clap(subcommand)]
        cmd: MetricsCmd,
    },
    #[clap(name = "logging", about = "change logging level")]
    Logging {
        #[clap(name = "filter")]
        filter: String,
    },
    #[clap(name = "state", about = "state management")]
    State {
        #[clap(subcommand)]
        cmd: StateCmd,
    },
    #[clap(
        name = "reload",
        about = "Reads the configuration file of the proxy again and applies its routing configuration (listeners, clusters, frontends and backends)"
    )]
    Reload {
        #[clap(
            short = 'f',
            long = "file",
            help = "use a different configuration file from the current one. A relative path starts from the current directory"
        )]
        file: Option<String>,
    },
    #[clap(name = "cluster", about = "cluster management")]
    Cluster {
        #[clap(subcommand)]
        cmd: ClusterCmd,
    },
    #[clap(name = "backend", about = "backend management")]
    Backend {
        #[clap(subcommand)]
        cmd: BackendCmd,
    },
    #[clap(name = "frontend", about = "frontend management")]
    Frontend {
        #[clap(subcommand)]
        cmd: FrontendCmd,
    },
    #[clap(name = "listener", about = "listener management")]
    Listener {
        #[clap(subcommand)]
        cmd: ListenerCmd,
    },
    #[clap(name = "certificate", about = "list, add and remove certificates")]
    Certificate {
        #[clap(subcommand)]
        cmd: CertificateCmd,
    },
    #[clap(name = "config", about = "configuration file management")]
    Config {
        #[clap(subcommand)]
        cmd: ConfigCmd,
    },
    #[clap(
        name = "events",
        about = "follow the events of Sōzu, one line each: backends that go down and come back, workers that die, changes of the configuration"
    )]
    Events,
    #[clap(
        name = "connection-limit",
        about = "manage the per-(cluster, source-IP) connection limit at runtime"
    )]
    ConnectionLimit {
        #[clap(subcommand)]
        cmd: ConnectionLimitCmd,
    },
    #[clap(
        name = "subnet-connection-limit",
        about = "manage the per-(cluster, source-subnet) connection limit at runtime"
    )]
    SubnetConnectionLimit {
        #[clap(subcommand)]
        cmd: SubnetConnectionLimitCmd,
    },
    #[clap(
        name = "connection-attempts",
        about = "manage the global backend connection attempt budget of a request at runtime"
    )]
    ConnectionAttempts {
        #[clap(subcommand)]
        cmd: ConnectionAttemptsCmd,
    },
    /// Run a companion connector from this binary. Each connector has its
    /// Cargo feature, on by default except `connector-acme`, `connector-admin`
    /// and `connector-http`; without the feature the subcommand does not exist.
    /// `issuer` comes with each of the last two.
    #[cfg(any(
        feature = "connector-acme",
        feature = "connector-admin",
        feature = "connector-http",
        feature = "connector-pki",
        feature = "connector-pulsar"
    ))]
    #[clap(
        name = "connector",
        about = "run a companion connector from this binary"
    )]
    Connector {
        #[clap(subcommand)]
        cmd: ConnectorCmd,
    },
    /// Give the events or the metrics of Sōzu to another system. Each exporter
    /// has its Cargo feature, on by default; without the feature the subcommand
    /// does not exist.
    #[cfg(any(feature = "exporter-pulsar", feature = "exporter-prometheus"))]
    #[clap(
        name = "exporter",
        about = "give the events or the metrics of Sōzu to another system"
    )]
    Exporter {
        #[clap(subcommand)]
        cmd: ExporterCmd,
    },
    /// Live operator TUI: btop/htop-style overview of clusters, backends,
    /// listeners, and H2 health. Built behind the `tui` Cargo feature so
    /// production binaries stay lean. v1 is read-only; the cardinality lease
    /// is auto-applied (DETAIL_BACKEND, TTL ~60s) and self-clears on exit.
    #[cfg(feature = "tui")]
    #[clap(
        name = "top",
        about = "live operator TUI (btop/htop-style) for clusters, backends, listeners, H2"
    )]
    Top {
        /// Data poll interval in milliseconds; the render loop is capped
        /// independently at 30 fps regardless of this value.
        #[clap(long = "refresh-ms", default_value_t = 1000)]
        refresh_ms: u64,
        /// Disable mouse capture. Useful inside multiplexers that mis-route
        /// SGR mouse events.
        #[clap(long = "no-mouse")]
        no_mouse: bool,
        /// Skin name. Looked up under `$XDG_CONFIG_HOME/sozu/skins/<name>.toml`;
        /// `SOZU_TOP_SKIN` env var takes precedence when both are set.
        #[clap(long = "skin")]
        skin: Option<String>,
        /// Override the cardinality lease level. Default: `Backend`
        /// (auto-elevate, lease self-expires server-side).
        #[clap(long = "detail", value_enum)]
        detail: Option<TopDetail>,
        /// Lease TTL in seconds, at most 300; renewed at half of it. 0 uses
        /// the default of the workers.
        #[clap(
            long = "lease-ttl-seconds",
            default_value_t = 60,
            value_parser = clap::value_parser!(u32)
                .range(..=sozu_lib::metrics::LEASE_TTL_MAX.as_secs() as i64)
        )]
        lease_ttl_seconds: u32,
        /// Render N frames to stdout and exit (test affordance, no terminal
        /// control). The first frame waits for metrics, and the command fails
        /// when none come within 5 seconds and a poll interval.
        #[clap(long = "snapshot")]
        snapshot: Option<u32>,
        /// Draw one frame with the first metrics and exit (test affordance).
        /// Fails like `--snapshot` when none come.
        #[clap(long = "tick-once")]
        tick_once: bool,
        /// Force a glyph mode; auto-detect by default
        /// (Braille → Block → TTY-ASCII).
        #[clap(long = "glyphs", value_enum)]
        glyphs: Option<TopGlyphs>,
    },
}

/// `--detail` clap value enum for `sozu top`. Mirrors `MetricDetailLevel`
/// without leaking the proto-generated type into the CLI surface.
#[cfg(feature = "tui")]
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum TopDetail {
    /// Proxy-only counters (smallest keyspace).
    Process,
    /// Same as `process` today; reserved for per-listener (frontend) counters.
    Frontend,
    /// Adds per-cluster aggregation (current Sōzu default).
    Cluster,
    /// Adds per-backend aggregation (cluster + backend, highest cardinality).
    Backend,
}

/// `--forwarded-headers` clap value enum for `sozu listener {http,https}`.
/// Mirrors `ForwardedHeadersMode` with the TOML spellings, without leaking
/// the configuration type into the CLI surface.
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum ForwardedHeadersArg {
    /// `X-Forwarded-*` and RFC 7239 `Forwarded` (the default).
    #[value(name = "both")]
    Both,
    /// Only the `X-Forwarded-*` family.
    #[value(name = "x_forwarded")]
    XForwarded,
    /// Only RFC 7239 `Forwarded`; client `X-Forwarded-*` headers are removed.
    #[value(name = "rfc7239")]
    Rfc7239,
    /// No forwarding header; client ones pass through untouched.
    #[value(name = "none")]
    None,
}

impl From<ForwardedHeadersArg> for ForwardedHeadersMode {
    fn from(arg: ForwardedHeadersArg) -> Self {
        match arg {
            ForwardedHeadersArg::Both => ForwardedHeadersMode::Both,
            ForwardedHeadersArg::XForwarded => ForwardedHeadersMode::XForwarded,
            ForwardedHeadersArg::Rfc7239 => ForwardedHeadersMode::Rfc7239,
            ForwardedHeadersArg::None => ForwardedHeadersMode::None,
        }
    }
}

/// `--mode` clap value enum for `sozu cluster health-check set`. Mirrors
/// the proto `HealthCheckMode` with lowercase spellings.
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum HealthCheckModeArg {
    /// HTTP `GET <uri>`, or `HEAD <uri>` with `--method`; healthy iff the
    /// response status is accepted.
    Http,
    /// Healthy iff the TCP connection is established within the timeout, and the
    /// TLS handshake too with `--tls`.
    Tcp,
    /// Refused, with a hint: it is spelled `--mode http --tls`.
    #[value(hide = true)]
    Https,
    /// Refused, with a hint: it is spelled `--mode tcp --tls`.
    #[value(hide = true)]
    Tls,
}

impl From<HealthCheckModeArg> for HealthCheckMode {
    fn from(arg: HealthCheckModeArg) -> Self {
        match arg {
            HealthCheckModeArg::Http => HealthCheckMode::Http,
            HealthCheckModeArg::Tcp => HealthCheckMode::Tcp,
            HealthCheckModeArg::Https => HealthCheckMode::Https,
            HealthCheckModeArg::Tls => HealthCheckMode::Tls,
        }
    }
}

/// `--verify` clap value enum for `sozu cluster health-check set`, spelled as in
/// the configuration file.
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum HealthCheckVerifyArg {
    /// The certificate must come from an authority of `--ca-file`, or of the system
    /// without one (the default).
    Required,
    /// Any certificate passes. Refused with `--header-file`.
    None,
}

impl From<HealthCheckVerifyArg> for HealthCheckVerify {
    fn from(arg: HealthCheckVerifyArg) -> Self {
        match arg {
            HealthCheckVerifyArg::Required => HealthCheckVerify::Required,
            HealthCheckVerifyArg::None => HealthCheckVerify::None,
        }
    }
}

/// `--alpn` clap value enum for `sozu cluster health-check set`, spelled as on
/// the wire and in the configuration file.
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum HealthCheckAlpnArg {
    #[value(name = "http/1.1")]
    Http11,
    H2,
}

impl From<HealthCheckAlpnArg> for HealthCheckAlpnName {
    fn from(arg: HealthCheckAlpnArg) -> Self {
        match arg {
            HealthCheckAlpnArg::Http11 => HealthCheckAlpnName::Http11,
            HealthCheckAlpnArg::H2 => HealthCheckAlpnName::H2,
        }
    }
}

/// `--method` clap value enum for `sozu cluster health-check set`. Mirrors
/// the proto `HealthCheckMethod`, spelled as on the wire and in the
/// configuration file.
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
#[value(rename_all = "UPPER")]
pub enum HealthCheckMethodArg {
    Get,
    /// The response carries no body; its status is judged as for `GET`.
    Head,
}

impl From<HealthCheckMethodArg> for HealthCheckMethod {
    fn from(arg: HealthCheckMethodArg) -> Self {
        match arg {
            HealthCheckMethodArg::Get => HealthCheckMethod::Get,
            HealthCheckMethodArg::Head => HealthCheckMethod::Head,
        }
    }
}

/// `--on-error` clap value enum for `sozu cluster add`. Mirrors the proto
/// `OnError` with the configuration file's spellings.
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum OnErrorArg {
    /// Report the backend down and keep sending it trial traffic each time
    /// its backoff window ends (the default).
    #[value(name = "backoff")]
    Backoff,
    /// Take the backend out of selection until the active health check
    /// passes; requires a health check, which `cluster add` never sends.
    #[value(name = "mark_down")]
    MarkDown,
}

impl From<OnErrorArg> for OnError {
    fn from(arg: OnErrorArg) -> Self {
        match arg {
            OnErrorArg::Backoff => OnError::Backoff,
            OnErrorArg::MarkDown => OnError::MarkDown,
        }
    }
}

/// `--observe` clap value enum for `sozu cluster add`. Mirrors the proto
/// `ObserveMode` with the configuration file's spellings.
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum ObserveArg {
    /// Count failed connections only (the default).
    #[value(name = "connect")]
    Connect,
    /// Also count established backend connections that reset, error out or
    /// close while they owe a response.
    #[value(name = "layer4")]
    Layer4,
    /// `layer4`, plus every 5xx response a backend sends.
    #[value(name = "layer7")]
    Layer7,
}

impl From<ObserveArg> for ObserveMode {
    fn from(arg: ObserveArg) -> Self {
        match arg {
            ObserveArg::Connect => ObserveMode::Connect,
            ObserveArg::Layer4 => ObserveMode::Layer4,
            ObserveArg::Layer7 => ObserveMode::Layer7,
        }
    }
}

/// `--glyphs` clap value enum for `sozu top`. Three modes mirroring btop:
/// Braille (highest density), Block (compatible Unicode), TTY-ASCII fallback.
#[cfg(feature = "tui")]
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum TopGlyphs {
    /// Highest-density Unicode Braille mosaics. Default when the terminal
    /// reports Unicode-capable locale + adequate font.
    Braille,
    /// Plain Unicode block elements; broadest Unicode terminal compatibility.
    Block,
    /// 7-bit ASCII fallback for `linux`/`dumb` TERMs and serial consoles.
    Tty,
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ConnectionLimitCmd {
    #[clap(
        name = "set",
        about = "set the global per-(cluster, source-IP) connection limit. `0` disables the feature."
    )]
    Set {
        #[clap(
            help = "maximum simultaneous connections per (cluster, source-IP) pair (0 = unlimited)"
        )]
        limit: u64,
    },
    #[clap(
        name = "remove",
        about = "disable the global per-(cluster, source-IP) limit (equivalent to `set 0`)"
    )]
    Remove,
    #[clap(
        name = "show",
        about = "show the current global per-(cluster, source-IP) connection limit"
    )]
    Show,
}

/// Runtime surface for the per-(cluster, source-SUBNET) connection
/// limit — the twin of [`ConnectionLimitCmd`].
///
/// Only the limit is settable. The subnet prefix lengths
/// (`subnet_ipv4_prefix` / `subnet_ipv6_prefix`) are boot-time TOML keys:
/// changing a mask would re-key every live counter, so it takes a
/// restart. `show` reports them alongside the limit so an operator can
/// see what the live cap is a cap on.
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum SubnetConnectionLimitCmd {
    #[clap(
        name = "set",
        about = "set the global per-(cluster, source-subnet) connection limit. `0` disables the feature."
    )]
    Set {
        #[clap(
            help = "maximum simultaneous connections per (cluster, source-subnet) pair (0 = unlimited)"
        )]
        limit: u64,
    },
    #[clap(
        name = "remove",
        about = "disable the global per-(cluster, source-subnet) limit (equivalent to `set 0`)"
    )]
    Remove,
    #[clap(
        name = "show",
        about = "show the current global per-(cluster, source-subnet) connection limit and the subnet prefixes in force"
    )]
    Show,
}

/// Runtime surface for the global backend connection attempt budget
/// (`max_connection_attempts`, sozu-proxy/sozu#1800).
///
/// Non-sticky, like `connection-limit`: a worker started later reads the
/// value from the configuration file, so mirror the change there to make it
/// durable. A cluster's own budget (`sozu cluster connection-attempts`)
/// takes precedence over this one.
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ConnectionAttemptsCmd {
    #[clap(
        name = "set",
        about = "set how many backend connections a request may try, the first included, before it is answered 503, or a TCP session is closed (1..=255)"
    )]
    Set {
        #[clap(help = "backend connection attempts per request, the first included (1..=255)")]
        attempts: u32,
    },
}

/// Per-cluster override of the backend connection attempt budget, set on a
/// running cluster by re-sending its configuration with the field changed.
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ClusterConnectionAttemptsCmd {
    #[clap(
        name = "set",
        about = "set the backend connection attempt budget of this cluster's requests (1..=255)"
    )]
    Set {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
        #[clap(help = "backend connection attempts per request, the first included (1..=255)")]
        attempts: u32,
    },
    #[clap(
        name = "unset",
        about = "remove this cluster's budget, so its requests use the global one"
    )]
    Unset {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum MetricsCmd {
    #[clap(
        name = "enable",
        about = "Keep the metrics of clusters and backends in the memory of the workers, as Sōzu does by default"
    )]
    Enable,
    #[clap(
        name = "disable",
        about = "Stop keeping the metrics of clusters and backends in the memory of the workers. The other metrics, and what goes to statsd, do not change"
    )]
    Disable,
    #[clap(name = "clear", about = "Deletes local metrics data")]
    Clear,
    #[clap(
        name = "get",
        about = "get all metrics, filtered, or a list of available metrics"
    )]
    Get {
        #[clap(short, long, help = "list the available metrics on the proxy level")]
        list: bool,
        #[clap(short, long, help = "refresh metrics results (in seconds)")]
        refresh: Option<u32>,
        #[clap(
            short = 'n',
            long = "names",
            help = "show only the metrics of these names, separated by commas",
            use_value_delimiter = true
        )]
        names: Vec<String>,
        #[clap(
            short = 'k',
            long = "clusters",
            help = "show only these clusters: a list of cluster ids (= application id), separated by commas",
            use_value_delimiter = true
        )]
        clusters: Vec<String>,
        #[clap(
            short = 'b',
            long="backends",
            help = "show only these backends: a list of backend ids, separated by commas. \
                With --clusters, only in these clusters",
            use_value_delimiter = true
            // parse(try_from_str = split_slash)
        )]
        backends: Vec<String>,
        #[clap(
            long = "no-clusters",
            help = "get only the metrics of main process and workers (no cluster metrics)"
        )]
        no_clusters: bool,
        #[clap(
            short = 'w',
            long = "workers",
            help = "display metrics of each worker, without merging by metric name or cluster id (takes more space). \
                Merged, a metric is the sum of the workers, except gauges such as percentages and dates: \
                see \"Merged value of a gauge\" in doc/configure.md"
        )]
        workers: bool,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum StateCmd {
    #[clap(name = "save", about = "Save state to that file")]
    Save {
        #[clap(
            short = 'f',
            long = "file",
            help = "path to the file. A relative path starts from the current directory"
        )]
        file: String,
    },
    #[clap(name = "load", about = "Load state from that file")]
    Load {
        #[clap(
            short = 'f',
            long = "file",
            help = "path to the file. A relative path starts from the current directory"
        )]
        file: String,
    },
    #[clap(
        name = "stats",
        about = "show the counts of requests that were received since startup"
    )]
    Stats,
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ClusterCmd {
    #[clap(
        name = "list",
        about = "Query clusters, all of them, or filtered by id or domain"
    )]
    List {
        #[clap(short = 'i', long = "id", help = "cluster identifier")]
        id: Option<String>,
        #[clap(short = 'd', long = "domain", help = "cluster domain name")]
        domain: Option<String>,
    },
    #[clap(
        name = "remove",
        about = "Remove a cluster, with every frontend and backend that names it. Refused while it shares a frontend with other clusters"
    )]
    Remove {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
    },
    #[clap(
        name = "tags",
        about = "Show the access-log tags carried by a cluster's frontends (for instance owner_id)"
    )]
    Tags {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
    },
    #[clap(name = "add", about = "Add a cluster")]
    Add {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
        #[clap(short = 's', long = "sticky-session")]
        sticky_session: bool,
        #[clap(short = 'r', long = "https-redirect")]
        https_redirect: bool,
        #[clap(
            long = "send-proxy",
            help = "Enforces use of the PROXY protocol version 2 over any connection established to this server."
        )]
        send_proxy: bool,
        #[clap(
            long = "expect-proxy",
            help = "Configures the client-facing connection to receive a PROXY protocol header version 2"
        )]
        expect_proxy: bool,
        #[clap(
            long = "load-balancing-policy",
            help = "Configures the load balancing policy. Possible values: 'round_robin', 'random', 'power_of_two', 'least_loaded', 'hrw', 'maglev' (case-insensitive). 'hrw' and 'maglev' pin each client to one backend: on UDP clusters on the source IP, or source IP and port per the UDP affinity_key of the cluster, and on HTTP, HTTPS and TCP clusters on the client source IP (or --affinity-header / --affinity-cookie)."
        )]
        load_balancing_policy: LoadBalancingAlgorithms,
        #[clap(
            long = "http2",
            help = "Use HTTP/2 for backend connections to this cluster"
        )]
        http2: bool,
        #[clap(
            long = "https-redirect-port",
            help = "Port to use when building the Location header for an https_redirect (defaults to the listener's effective HTTPS port)"
        )]
        https_redirect_port: Option<u32>,
        #[clap(
            long = "www-authenticate",
            help = "Realm string emitted in the WWW-Authenticate header on a 401 response (e.g. 'Basic realm=\"sozu\"')"
        )]
        www_authenticate: Option<String>,
        #[clap(
            long = "authorized-hash",
            help = "Authorized credential, formatted as the salted 'username:$hmac-sha256$<hex(salt)>$<hex(mac)>' (generate with: printf %s \"$password\" | sozu config hash-password --username <user>) or the legacy unsalted 'username:hex(sha256(password))', which the main process salts before storing it. Repeatable."
        )]
        authorized_hash: Vec<String>,
        #[clap(
            long = "answer",
            help = "Per-status HTTP answer template for this cluster. Format: <code>=<body> for an inline literal (the value is taken verbatim, no disk I/O), or <code>=file://<path> to load the body off disk. Repeatable. Examples: --answer 503='HTTP/1.1 503 Service Unavailable\\r\\n\\r\\nbusy' , --answer 503=file:///etc/sozu/503.http ."
        )]
        answer: Vec<String>,
        #[clap(
            long = "affinity-header",
            conflicts_with = "affinity_cookie",
            help = "With the 'hrw' or 'maglev' policy on an HTTP/HTTPS cluster, pin each client on the value of this request header instead of its source IP; shuffle sharding (--shard-percent) reads the same key under any policy. A request without the header is keyed on its source IP."
        )]
        affinity_header: Option<String>,
        #[clap(
            long = "affinity-cookie",
            help = "With the 'hrw' or 'maglev' policy on an HTTP/HTTPS cluster, pin each client on the value of this request cookie instead of its source IP; shuffle sharding (--shard-percent) reads the same key under any policy. A request without the cookie is keyed on its source IP."
        )]
        affinity_cookie: Option<String>,
        #[clap(
            long = "shard-percent",
            help = "Shuffle sharding: restrict each client to a shard of max(2, ceil(percent x N / 100)) of the cluster's N primary backends, the top of the rendezvous ranking of its affinity key (1..=100). Off when unset."
        )]
        shard_percent: Option<u32>,
        #[clap(
            long = "shard-min-backends",
            requires = "shard_percent",
            help = "Shard only while the cluster has at least this many primary backends (default 8, at least 2)."
        )]
        shard_min_backends: Option<u32>,
        #[clap(
            long = "shard-strict",
            requires = "shard_percent",
            help = "When no backend of a client's shard can take a connection, refuse (503) instead of spilling over to the rest of the cluster."
        )]
        shard_strict: bool,
        #[clap(
            long = "max-connection-attempts",
            help = "How many backend connections a request to this cluster may try, the first included, before it is answered 503, or a TCP session is closed (1..=255). Defaults to the global max_connection_attempts."
        )]
        max_connection_attempts: Option<u32>,
        // Paired boolean flags — fold to Option<bool> in the request builder
        #[clap(long = "fail-open", action = ArgAction::SetTrue, overrides_with = "no_fail_open",
               help = "When health checks mark every backend down, route to them anyway (the default)")]
        fail_open: bool,
        #[clap(long = "no-fail-open", action = ArgAction::SetTrue, overrides_with = "fail_open",
               help = "When health checks mark every backend down, refuse: answer 503 (HTTP), close the connection (TCP) or drop the new flow (UDP)")]
        no_fail_open: bool,
        #[clap(
            long = "max-connections-per-backend",
            help = "Default cap on the connections each worker keeps open to one backend of this cluster, for every backend without its own --max-connections. A backend at its cap takes no new connection; when every usable backend is at its cap, HTTP answers 503 and TCP closes. 0 or unset: unlimited."
        )]
        max_connections_per_backend: Option<u32>,
        #[clap(
            long = "error-limit",
            help = "Passive failure detection: how many counted failures take a backend of this cluster down (1..=1000, default 6). --observe selects which failures count."
        )]
        error_limit: Option<u32>,
        #[clap(
            long = "on-error",
            value_enum,
            help = "What a backend that reaches --error-limit becomes: 'backoff' (the default) keeps sending it trial traffic when each backoff window ends; 'mark_down' takes it out of selection until the active health check passes, and is refused here because this command sends no health check: set it in the configuration file."
        )]
        on_error: Option<OnErrorArg>,
        #[clap(
            long = "observe",
            value_enum,
            help = "Which failures count toward --error-limit: 'connect' (the default) counts failed connections; 'layer4' also counts established backend connections that reset, error out or close while they owe a response; 'layer7' also counts every 5xx a backend answers (HTTP clusters; a TCP session observes it as layer4)."
        )]
        observe: Option<ObserveArg>,
    },
    #[clap(
        name = "h2",
        about = "Enable or disable HTTP/2 for backend connections"
    )]
    H2 {
        #[clap(subcommand)]
        cmd: ClusterH2Cmd,
    },
    #[clap(name = "health-check", about = "Configure backend health checks")]
    HealthCheck {
        #[clap(subcommand)]
        cmd: HealthCheckCmd,
    },
    #[clap(
        name = "connection-attempts",
        about = "Set or unset the backend connection attempt budget of a running cluster"
    )]
    ConnectionAttempts {
        #[clap(subcommand)]
        cmd: ClusterConnectionAttemptsCmd,
    },
    /// Close, on every worker, the sessions holding a backend connection to
    /// the cluster, or to one of its backends. Idle, TCP and WebSocket
    /// sessions close at once; a session with HTTP work in flight finishes it
    /// first (HTTP/1.1 `Connection: close`, HTTP/2 GOAWAY). Not saved.
    #[clap(
        name = "close-sessions",
        about = "Close the sessions of a cluster, or of one of its backends, on every worker"
    )]
    CloseSessions {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
        #[clap(
            long = "backend-id",
            help = "only the sessions connected to this backend"
        )]
        backend_id: Option<String>,
        #[clap(
            short = 'a',
            long = "address",
            help = "only the sessions connected to the backend at this address, format: IP:port"
        )]
        address: Option<SocketAddr>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ClusterH2Cmd {
    #[clap(name = "enable", about = "Enable HTTP/2 for backend connections")]
    Enable {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
    },
    #[clap(name = "disable", about = "Disable HTTP/2 for backend connections")]
    Disable {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum HealthCheckCmd {
    #[clap(name = "set", about = "Set or update the health check for a cluster")]
    Set {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
        #[clap(
            long = "mode",
            value_enum,
            default_value = "http",
            help = "probe mode: http (request <uri>, judge the status) or tcp (healthy iff the TCP connection is established); --tls puts either inside TLS"
        )]
        mode: HealthCheckModeArg,
        #[clap(
            short = 'u',
            long = "uri",
            help = "HTTP probe URI path (e.g. /health); ignored in tcp mode",
            default_value = "/"
        )]
        uri: String,
        #[clap(
            long = "interval",
            help = "check interval in seconds",
            default_value = "10"
        )]
        interval: u32,
        // Not `--timeout`: the global `-t/--timeout` (command timeout, u64)
        // shares the clap id `timeout`, and the clash panicked every
        // `health-check set` invocation on the u32/u64 downcast.
        #[clap(
            id = "probe_timeout",
            long = "probe-timeout",
            help = "check timeout in seconds",
            default_value = "5"
        )]
        timeout: u32,
        #[clap(
            long = "healthy-threshold",
            help = "consecutive successes to mark healthy",
            default_value = "3"
        )]
        healthy_threshold: u32,
        #[clap(
            long = "unhealthy-threshold",
            help = "consecutive failures to mark unhealthy",
            default_value = "3"
        )]
        unhealthy_threshold: u32,
        #[clap(
            long = "expected-status",
            help = "expected HTTP status code (0 = any 2xx); exclusive with --accepted-statuses",
            default_value = "0"
        )]
        expected_status: u32,
        #[clap(
            long = "accepted-statuses",
            value_delimiter = ',',
            help = "HTTP statuses counted as healthy, comma-separated codes, ranges, classes or any (e.g. 200-399,404 or 2xx or any)"
        )]
        accepted_statuses: Vec<String>,
        #[clap(
            long = "port",
            help = "port the probe dials on the backend's IP address, 1-65535 (default: the backend's data port)"
        )]
        port: Option<u32>,
        #[clap(
            long = "method",
            value_enum,
            help = "HTTP probe method (default: GET); refused in tcp mode"
        )]
        method: Option<HealthCheckMethodArg>,
        #[clap(
            long = "header-file",
            value_name = "NAME=PATH",
            help = "send the header NAME on every HTTP probe, with its value read from the file PATH (`-` reads standard input, at most once); one final line ending is removed. Repeatable, up to 32. Needs a main process that supports protected health check headers"
        )]
        header_files: Vec<String>,
        #[clap(
            long = "tls",
            help = "probe inside TLS: HTTPS in http mode; in tcp mode, healthy iff the TLS handshake completes"
        )]
        tls: bool,
        #[clap(
            long = "sni",
            help = "with --tls: the DNS name the certificate must be valid for, also sent as SNI and Host (default: verify the IP address of each backend)"
        )]
        sni: Option<String>,
        #[clap(
            long = "ca-file",
            value_name = "PATH",
            help = "with --tls: PEM file of the certificate authorities to trust instead of the ones of the system; its contents are sent, 64 KiB at most"
        )]
        ca_file: Option<PathBuf>,
        #[clap(
            long = "verify",
            value_enum,
            help = "with --tls: verify the backend certificate (default: required)"
        )]
        verify: Option<HealthCheckVerifyArg>,
        #[clap(
            long = "alpn",
            value_enum,
            help = "with --tls in http mode: the HTTP version of the probe (default: the one of the cluster's backends)"
        )]
        alpn: Option<HealthCheckAlpnArg>,
    },
    #[clap(name = "remove", about = "Remove the health check from a cluster")]
    Remove {
        #[clap(short = 'i', long = "id", help = "cluster id")]
        id: String,
    },
    #[clap(name = "list", about = "List health check configurations")]
    List {
        #[clap(
            short = 'i',
            long = "id",
            help = "filter by cluster id (lists all if omitted)"
        )]
        id: Option<String>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum BackendCmd {
    #[clap(name = "remove", about = "Remove a backend")]
    Remove {
        #[clap(short = 'i', long = "id")]
        id: String,
        #[clap(long = "backend-id")]
        backend_id: String,
        #[clap(
            short = 'a',
            long = "address",
            help = "server address, format: IP:port"
        )]
        address: SocketAddr,
    },
    #[clap(name = "add", about = "Add a backend")]
    Add {
        #[clap(short = 'i', long = "id")]
        id: String,
        #[clap(long = "backend-id")]
        backend_id: String,
        #[clap(
            short = 'a',
            long = "address",
            help = "server address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            short = 's',
            long = "sticky-id",
            help = "value for the sticky session cookie (default: the backend id)"
        )]
        sticky_id: Option<String>,
        #[clap(short = 'b', long = "backup", help = "set backend as a backup backend")]
        backup: Option<bool>,
        #[clap(
            long = "unix-path",
            help = "dial this UNIX domain socket instead of the address: an absolute path, \
                    or @name for a Linux abstract socket; the address then only identifies \
                    the backend and must be unique in the cluster"
        )]
        unix_path: Option<String>,
        #[clap(
            long = "max-connections",
            help = "Cap on the connections each worker keeps open to this backend. At its cap the backend takes no new connection until one closes. Unset: inherit the cluster's max_connections_per_backend; 0: unlimited."
        )]
        max_connections: Option<u32>,
        #[clap(
            long = "weight",
            help = "Share of the traffic, against the weights of the other backends of the cluster: 0 to 255. Default: 100"
        )]
        weight: Option<u8>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum FrontendCmd {
    #[clap(name = "http", about = "HTTP frontend management")]
    Http {
        #[clap(subcommand)]
        cmd: HttpFrontendCmd,
    },
    #[clap(name = "https", about = "HTTPS frontend management")]
    Https {
        #[clap(subcommand)]
        cmd: HttpFrontendCmd,
    },
    #[clap(name = "tcp", about = "TCP frontend management")]
    Tcp {
        #[clap(subcommand)]
        cmd: TcpFrontendCmd,
    },
    #[clap(name = "udp", about = "UDP frontend management")]
    Udp {
        #[clap(subcommand)]
        cmd: UdpFrontendCmd,
    },
    #[clap(name = "list", about = "List frontends using filters")]
    List {
        #[clap(long = "http", help = "filter for http frontends")]
        http: bool,
        #[clap(long = "https", help = "filter for https frontends")]
        https: bool,
        #[clap(long = "tcp", help = "filter for tcp frontends")]
        tcp: bool,
        #[clap(
            short = 'd',
            long = "domain",
            help = "filter by domain name (for http & https frontends)"
        )]
        domain: Option<String>,
        #[clap(
            short = 'i',
            long = "cluster-id",
            help = "filter by cluster id (frontends that deny traffic never match)"
        )]
        cluster_id: Option<String>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ClusterId {
    /// traffic will go to the backend servers with this cluster id
    Id {
        /// traffic will go to the backend servers with this cluster id
        id: String,
    },
    /// traffic to this frontend will be rejected with HTTP 401, or answered
    /// as its `--redirect` policy says (a redirect, `silent_close`, `answer`)
    Deny,
}

/// The proto `cluster_id` field of a frontend request: `None` denies.
#[allow(clippy::from_over_into)]
impl std::convert::Into<Option<String>> for ClusterId {
    fn into(self) -> Option<String> {
        match self {
            ClusterId::Deny => None,
            ClusterId::Id { id } => Some(id),
        }
    }
}

/// Where the requests of an HTTP or HTTPS frontend go.
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum FrontendTarget {
    /// traffic will go to the backend servers with this cluster id
    Id {
        /// traffic will go to the backend servers with this cluster id
        id: String,
    },
    /// several clusters share the traffic, request by request: 'weighted blue=95 green=5'
    Weighted {
        /// a cluster and its weight. Its share is its weight over the sum of them all; a weight
        /// of 0 gets no request. Repeatable
        #[clap(required = true, value_name = "CLUSTER=WEIGHT", value_parser = parse_weighted_cluster)]
        clusters: Vec<WeightedCluster>,
    },
    /// traffic to this frontend will be rejected with HTTP 401, or answered
    /// as its `--redirect` policy says (a redirect, `silent_close`, `answer`)
    Deny,
}

impl FrontendTarget {
    /// The `cluster_id` and the `weighted_clusters` of a frontend request: neither
    /// denies.
    pub fn into_clusters(self) -> (Option<String>, Vec<WeightedCluster>) {
        match self {
            FrontendTarget::Deny => (None, Vec::new()),
            FrontendTarget::Id { id } => (Some(id), Vec::new()),
            FrontendTarget::Weighted { clusters } => (None, clusters),
        }
    }
}

/// `<cluster id>=<weight>`. The weight follows the last `=`, since a cluster id may hold one.
fn parse_weighted_cluster(share: &str) -> Result<WeightedCluster, String> {
    let (cluster_id, weight) = share
        .rsplit_once('=')
        .ok_or_else(|| format!("'{share}' has no weight, format: <cluster id>=<weight>"))?;
    if cluster_id.is_empty() {
        return Err("the cluster id is empty".to_owned());
    }
    let weight = weight
        .parse()
        .map_err(|error| format!("invalid weight '{weight}': {error}"))?;
    Ok(WeightedCluster::new(cluster_id, weight))
}

/// What `sozu frontend {http,https} replace` says after its options.
const REPLACE_FRONTEND_HELP: &str = "\
The whole frontend is replaced: without --required-auth, a protected frontend becomes open.

The address, the hostname, the path, the method and the header predicates name the frontend, which \
must exist. It is refused if another cluster holds it, unless --current-cluster names that cluster. \
A frontend that several clusters share is held by each of them.

To change the weights, name them all again: `weighted blue=50 green=50` after `weighted blue=95 \
green=5`. No connection is closed, and the next requests follow the new weights.

Upgrade every worker first: an older one keeps the frontend it has, and the command fails.";

/// `--position` clap value enum for `sozu frontend {http,https} replace`.
/// Mirrors `RulePosition`.
#[derive(clap::ValueEnum, PartialEq, Eq, Clone, Copy, Debug)]
pub enum RulePositionArg {
    /// Before every `tree` frontend.
    Pre,
    /// The position of a frontend that names none.
    Tree,
    /// After every `tree` frontend.
    Post,
}

impl From<RulePositionArg> for RulePosition {
    fn from(arg: RulePositionArg) -> Self {
        match arg {
            RulePositionArg::Pre => RulePosition::Pre,
            RulePositionArg::Tree => RulePosition::Tree,
            RulePositionArg::Post => RulePosition::Post,
        }
    }
}

// The frontend that `add` creates and that `replace` puts in place of another.
// Not a doc comment: clap would make it the description of `add`.
#[derive(clap::Args, PartialEq, Eq, Clone, Debug)]
pub struct HttpFrontendArgs {
    #[clap(
        short = 'a',
        long = "address",
        help = "frontend address, format: IP:port"
    )]
    pub address: SocketAddr,
    #[clap(subcommand, name = "cluster_id")]
    pub cluster_id: FrontendTarget,
    #[clap(long = "hostname", aliases = &["host"])]
    pub hostname: String,
    #[clap(short = 'p', long = "path-prefix", help = "URL prefix of the frontend")]
    pub path_prefix: Option<String>,
    #[clap(
        long = "path-regex",
        help = "the frontend URL path should match this regex"
    )]
    pub path_regex: Option<String>,
    #[clap(
        long = "path-equals",
        help = "the frontend URL path should equal this value exactly, query string included"
    )]
    pub path_equals: Option<String>,
    #[clap(
        long = "path-regex-path",
        help = "the frontend URL path, up to its first '?' (query string excluded), should match this regex, anchored at both ends; the original query string is appended to a --rewrite-path that carries no '?' of its own"
    )]
    pub path_regex_path: Option<String>,
    #[clap(
        long = "path-equals-path",
        help = "the frontend URL path, up to its first '?' (query string excluded), should equal this value, so '/admin' also matches '/admin?x', which --path-equals does not; the value holds no '?'"
    )]
    pub path_equals_path: Option<String>,
    #[clap(
        short = 'm',
        long = "method",
        help = "HTTP method, matched case-sensitively (RFC 9110 §9.1): write it in the exact case the client sends"
    )]
    pub method: Option<String>,
    #[clap(long = "tags", help = "Specify tag (key-value pair) to apply on front-end (example: 'key=value, other-key=other-value')", value_parser = parse_tags)]
    pub tags: Option<BTreeMap<String, String>>,
    #[clap(
        long = "redirect",
        help = "Redirect policy. Possible values: 'forward' (default), 'permanent' (301), 'found' (302), 'see_other' (303), 'temporary_redirect' (307), 'permanent_redirect' (308), 'unauthorized' (401), 'silent_close' (close without any response), 'answer' (answer --answer-status without contacting a backend)"
    )]
    pub redirect: Option<String>,
    #[clap(
        long = "answer-status",
        help = "Status answered by a '--redirect answer' frontend: 403, 404, 500 or 503. Required by that policy and refused with any other."
    )]
    pub answer_status: Option<u32>,
    #[clap(
        long = "priority",
        allow_negative_numbers = true,
        help = "Priority of this frontend among the frontends it overlaps, a signed integer: of those that match a request, the one with the highest priority answers. Default: 0; a negative value ranks after it. Not part of the frontend identity: `replace` changes it, and the frontend then goes last of its new priority. Every worker must know this option: an older one fails the request."
    )]
    pub priority: Option<i32>,
    #[clap(
        long = "redirect-scheme",
        help = "Scheme of the Location of a 301, 302, 303, 307 or 308 redirect. Possible values: 'use-same' (default), 'use-http', 'use-https'"
    )]
    pub redirect_scheme: Option<String>,
    #[clap(
        long = "redirect-template",
        help = "Optional template of the 301, 302, 303, 307 or 308 answer. Supports %REDIRECT_LOCATION."
    )]
    pub redirect_template: Option<String>,
    #[clap(
        long = "rewrite-host",
        help = "Rewrite request host with this template. Supports $HOST[n] / $PATH[n] capture placeholders."
    )]
    pub rewrite_host: Option<String>,
    #[clap(
        long = "rewrite-path",
        help = "Rewrite request path with this template. Same grammar as --rewrite-host."
    )]
    pub rewrite_path: Option<String>,
    #[clap(
        long = "rewrite-port",
        help = "Override the port in the rewritten URL (1..=65535)."
    )]
    pub rewrite_port: Option<u32>,
    #[clap(
        long = "required-auth",
        help = "Require a valid Authorization: Basic header on this frontend."
    )]
    pub required_auth: bool,
    #[clap(
        long = "header",
        help = "Header mutation, format: <position>=<name>=<value>. Position is 'request', 'response', or 'both'. Empty <value> deletes the header (HAProxy del-header parity). Repeatable. To replace a header, pass it twice: first with an empty value (deletes the existing one), then with the new value (sets it). The runtime applies all deletes before any sets."
    )]
    pub header: Vec<String>,
    #[clap(
        long = "match-header",
        help = "Header predicate the request must satisfy for this frontend to match, format: <match>=<name>[=<value>]. <match> is 'exact' (the first <name> header equals <value>, byte for byte), 'regex' (it matches the regex <value>, anchored at both ends like --path-regex) or 'present' (the header is carried, no <value>). <name> is case-insensitive and cannot be Host or Cookie. Repeatable: every predicate must hold. Part of the frontend identity, so `frontend remove` must repeat the same predicates."
    )]
    pub match_header: Vec<String>,
    #[clap(
        long = "hsts-max-age",
        help = "HSTS (RFC 6797) `max-age` directive in seconds. Setting any of the --hsts-* flags enables HSTS on this frontend. Defaults to 31536000 (1 year, HSTS preload list minimum) when --hsts-max-age is omitted but another --hsts-* flag is set. `0` is the RFC 6797 §11.4 kill switch."
    )]
    pub hsts_max_age: Option<u32>,
    #[clap(
        long = "hsts-include-subdomains",
        help = "Append `; includeSubDomains` to the rendered HSTS header. Implies HSTS enabled."
    )]
    pub hsts_include_subdomains: bool,
    #[clap(
        long = "hsts-preload",
        help = "Append `; preload` to the rendered HSTS header (Chrome HSTS preload list — see https://hstspreload.org/). Implies HSTS enabled. Opt-in only; once submitted, removal from the preload list is slow and partial (RFC 6797 §14.2)."
    )]
    pub hsts_preload: bool,
    #[clap(
        long = "hsts-disabled",
        conflicts_with_all = ["hsts_max_age", "hsts_include_subdomains", "hsts_preload", "hsts_force_replace_backend"],
        help = "Explicitly disable HSTS on this frontend, suppressing any inherited listener-default HSTS. Mutually exclusive with --hsts-max-age / --hsts-include-subdomains / --hsts-preload / --hsts-force-replace-backend."
    )]
    pub hsts_disabled: bool,
    #[clap(
        long = "hsts-force-replace-backend",
        help = "Override any backend-supplied `Strict-Transport-Security` header with sozu's typed policy instead of preserving it (RFC 6797 §6.1 backend-wins is the default). Use when upstream backends emit a stale or weak HSTS policy that the operator wants to harden centrally. Implies HSTS enabled."
    )]
    pub hsts_force_replace_backend: bool,
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum HttpFrontendCmd {
    #[clap(name = "add")]
    Add(HttpFrontendArgs),
    #[clap(
        name = "replace",
        about = "Replace a frontend in place, whole: an option left out returns to its default",
        after_help = REPLACE_FRONTEND_HELP
    )]
    Replace {
        #[clap(flatten)]
        frontend: HttpFrontendArgs,
        #[clap(
            long = "position",
            value_enum,
            ignore_case = true,
            default_value = "tree",
            help = "Position that the frontend holds. It cannot change: another one is refused."
        )]
        position: RulePositionArg,
        #[clap(
            long = "current-cluster",
            help = "Cluster that the frontend routes to now, required to move it to another one; one of them if several share it. Empty (\"\"): the frontend has no cluster now."
        )]
        current_cluster: Option<String>,
    },
    #[clap(name = "remove")]
    Remove {
        #[clap(
            short = 'a',
            long = "address",
            help = "frontend address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(subcommand, name = "cluster_id")]
        cluster_id: ClusterId,
        #[clap(long = "hostname", aliases = &["host"])]
        hostname: String,
        #[clap(short = 'p', long = "path-prefix", help = "URL prefix of the frontend")]
        path_prefix: Option<String>,
        #[clap(
            long = "path-regex",
            help = "the frontend URL path should match this regex"
        )]
        path_regex: Option<String>,
        #[clap(
            long = "path-equals",
            help = "the frontend URL path should equal this value exactly, query string included"
        )]
        path_equals: Option<String>,
        #[clap(
            long = "path-regex-path",
            help = "the frontend URL path, up to its first '?' (query string excluded), should match this regex, anchored at both ends; the original query string is appended to a --rewrite-path that carries no '?' of its own"
        )]
        path_regex_path: Option<String>,
        #[clap(
            long = "path-equals-path",
            help = "the frontend URL path, up to its first '?' (query string excluded), should equal this value, so '/admin' also matches '/admin?x', which --path-equals does not; the value holds no '?'"
        )]
        path_equals_path: Option<String>,
        #[clap(
            short = 'm',
            long = "method",
            help = "HTTP method, matched case-sensitively (RFC 9110 §9.1): write it in the exact case the client sends"
        )]
        method: Option<String>,
        #[clap(
            long = "match-header",
            help = "Header predicate of the frontend to remove, format: <match>=<name>[=<value>], as given to `frontend add`. Repeatable."
        )]
        match_header: Vec<String>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum TcpFrontendCmd {
    #[clap(name = "add")]
    Add {
        #[clap(
            short = 'i',
            long = "id",
            help = "the id of the cluster to which the frontend belongs"
        )]
        id: String,
        #[clap(
            short = 'a',
            long = "address",
            help = "frontend address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "tags",
            help = "Specify tag (key-value pair) to apply on front-end (example: 'key=value, other-key=other-value')",
            value_parser = parse_tags
        )]
        tags: Option<BTreeMap<String, String>>,
        #[clap(
            long = "sni",
            help = "SNI hostname to match against the TLS ClientHello, read via preread on the listener before any bytes are relayed to a backend. Either an exact hostname (e.g. 'example.com') or a single leading '*.' wildcard label (e.g. '*.example.com'). Omit for a legacy no-SNI catch-all frontend; a listener cannot mix SNI-scoped and no-SNI frontends."
        )]
        sni: Option<String>,
        #[clap(
            long = "alpn",
            help = "ALPN protocol name to match, read from the same ClientHello preread as --sni (repeatable, e.g. --alpn h2 --alpn http/1.1). Omit to make this frontend the catch-all for its --sni on this listener: at most one frontend per (address, sni) may omit --alpn, and no two frontends on the same (address, sni) may share a protocol name."
        )]
        alpn: Vec<String>,
    },
    #[clap(name = "remove")]
    Remove {
        #[clap(
            short = 'i',
            long = "id",
            help = "the id of the cluster to which the frontend belongs"
        )]
        id: String,
        #[clap(
            short = 'a',
            long = "address",
            help = "frontend address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "sni",
            help = "SNI pattern this frontend was added with. Must match exactly (same string, same wildcard shape) to identify the route entry to remove; omit only if the frontend was added without --sni. A mismatch removes nothing, silently."
        )]
        sni: Option<String>,
        #[clap(
            long = "alpn",
            help = "ALPN protocol(s) this frontend was added with (repeatable). Must match the exact set used on add; omit only if the frontend was added without --alpn. A mismatch removes nothing, silently."
        )]
        alpn: Vec<String>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum UdpFrontendCmd {
    #[clap(name = "add")]
    Add {
        #[clap(
            short = 'i',
            long = "id",
            help = "the id of the cluster to which the frontend belongs"
        )]
        id: String,
        #[clap(
            short = 'a',
            long = "address",
            help = "frontend address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "tags",
            help = "Specify tag (key-value pair) to apply on front-end (example: 'key=value, other-key=other-value')",
            value_parser = parse_tags
        )]
        tags: Option<BTreeMap<String, String>>,
    },
    #[clap(name = "remove")]
    Remove {
        #[clap(
            short = 'i',
            long = "id",
            help = "the id of the cluster to which the frontend belongs"
        )]
        id: String,
        #[clap(
            short = 'a',
            long = "address",
            help = "frontend address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "tags",
            help = "the tags the frontend was added with; they are part of its identity, so a frontend added with --tags is only removed by repeating them (example: 'key=value, other-key=other-value')",
            value_parser = parse_tags
        )]
        tags: Option<BTreeMap<String, String>>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ListenerCmd {
    #[clap(name = "http", about = "HTTP listener management")]
    Http {
        #[clap(subcommand)]
        cmd: HttpListenerCmd,
    },
    #[clap(name = "https", about = "HTTPS listener management")]
    Https {
        #[clap(subcommand)]
        cmd: HttpsListenerCmd,
    },
    #[clap(name = "tcp", about = "TCP listener management")]
    Tcp {
        #[clap(subcommand)]
        cmd: TcpListenerCmd,
    },
    #[clap(name = "udp", about = "UDP listener management")]
    Udp {
        #[clap(subcommand)]
        cmd: UdpListenerCmd,
    },
    #[clap(name = "list", about = "List all listeners")]
    List,
}

// `Update` carries ~20 Option<T> fields and is the dominant variant; accept
// the size disparity rather than Box the variant (clap-derive doesn't help
// when you Box a subcommand struct).
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum HttpListenerCmd {
    #[clap(name = "add")]
    Add {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface to bind the listener to (SO_BINDTODEVICE, Linux only), e.g. wg0; part of the listener identity, so listeners may share an address on different interfaces"
        )]
        interface: Option<String>,
        #[clap(
            long = "public-address",
            help = "the address clients reach, when it differs from the listening address: announced to the backends in Forwarded (by=) and X-Forwarded-Port"
        )]
        public_address: Option<SocketAddr>,
        #[clap(
            long = "answer-404",
            help = "path to file of the 404 answer sent to the client when a frontend is not found"
        )]
        answer_404: Option<String>,
        #[clap(
            long = "answer-503",
            help = "path to file of the 503 answer sent to the client when a cluster has no backends available"
        )]
        answer_503: Option<String>,
        #[clap(
            long = "expect-proxy",
            help = "Configures the client socket to receive a PROXY protocol header"
        )]
        expect_proxy: bool,
        #[clap(
            long = "proxy-protocol-trusted-sources",
            value_delimiter = ',',
            value_parser = parse_trusted_source,
            help = "Peers allowed to send this listener a PROXY protocol header, as IP addresses or CIDR networks (comma-separated: 192.0.2.7,10.0.0.0/8); a connection from any other peer is closed when it is accepted. Requires --expect-proxy. Default: any peer"
        )]
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        #[clap(long = "sticky-name", help = "sticky session cookie name")]
        sticky_name: Option<String>,
        #[clap(
            long = "front-timeout",
            help = "maximum time of inactivity for a frontend socket"
        )]
        front_timeout: Option<u32>,
        #[clap(
            long = "back-timeout",
            help = "maximum time of inactivity for a backend socket"
        )]
        back_timeout: Option<u32>,
        #[clap(
            long = "request-timeout",
            help = "maximum time to receive the head of an HTTP/1.1 request, in seconds"
        )]
        request_timeout: Option<u32>,
        #[clap(
            long = "connect-timeout",
            help = "maximum time to connect to a backend server"
        )]
        connect_timeout: Option<u32>,
        #[clap(
            long = "forwarded-headers",
            value_enum,
            help = "forwarding header family added to every forwarded request (default: both)"
        )]
        forwarded_headers: Option<ForwardedHeadersArg>,
        #[clap(long = "elide-client-forwarding-headers", action = ArgAction::SetTrue,
               overrides_with = "no_elide_client_forwarding_headers",
               help = "Remove the X-Forwarded-Proto, -Port, -Host, X-Real-IP and correlation header a client sends, and their spellings with `_`, before Sōzu adds its own, for a listener that clients reach directly")]
        elide_client_forwarding_headers: bool,
        #[clap(long = "no-elide-client-forwarding-headers", action = ArgAction::SetTrue,
               overrides_with = "elide_client_forwarding_headers",
               help = "Forward the X-Forwarded-Proto, -Port, -Host, X-Real-IP and correlation header a client sends (the default), for a listener behind a load balancer that sets them")]
        no_elide_client_forwarding_headers: bool,
        #[clap(
            long = "h2c-prior-knowledge",
            help = "serve cleartext HTTP/2 to clients that open with the HTTP/2 connection preface (prior knowledge); others stay HTTP/1.x"
        )]
        h2c_prior_knowledge: bool,
        #[clap(
            long = "drain-timeout-seconds",
            help = "Seconds a soft stop (worker upgrade, shutdown, SIGTERM) lets an upgraded WebSocket session keep forwarding, and an HTTP/1.1 connection between two requests stay open; 0 closes both at once. Unset: at once for WebSocket, 5 seconds for HTTP/1.1"
        )]
        drain_timeout_seconds: Option<u32>,
    },
    #[clap(name = "remove")]
    Remove {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "activate")]
    Activate {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "deactivate")]
    Deactivate {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "update", about = "Patch a running HTTP listener in place")]
    Update {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "public-address",
            help = "the address clients reach, when it differs from the listening address: announced to the backends in Forwarded (by=) and X-Forwarded-Port"
        )]
        public_address: Option<SocketAddr>,
        #[clap(long = "sticky-name", help = "sticky session cookie name")]
        sticky_name: Option<String>,
        #[clap(
            long = "front-timeout",
            help = "maximum time of inactivity for a frontend socket, in seconds"
        )]
        front_timeout: Option<u32>,
        #[clap(
            long = "back-timeout",
            help = "maximum time of inactivity for a backend socket, in seconds"
        )]
        back_timeout: Option<u32>,
        #[clap(
            long = "connect-timeout",
            help = "maximum time to connect to a backend server, in seconds"
        )]
        connect_timeout: Option<u32>,
        #[clap(
            long = "request-timeout",
            help = "maximum time to receive the head of an HTTP/1.1 request, in seconds"
        )]
        request_timeout: Option<u32>,

        // Paired boolean flags — fold to Option<bool> in the request builder
        #[clap(long = "expect-proxy", action = ArgAction::SetTrue, overrides_with = "no_expect_proxy",
               help = "Enable PROXY protocol header on the client socket")]
        expect_proxy: bool,
        #[clap(long = "no-expect-proxy", action = ArgAction::SetTrue, overrides_with = "expect_proxy",
               help = "Disable PROXY protocol header on the client socket")]
        no_expect_proxy: bool,
        // Trusted sources: either --proxy-protocol-trusted-sources a,b (set)
        // or --clear-proxy-protocol-trusted-sources (empty list = any peer)
        #[clap(
            long = "proxy-protocol-trusted-sources",
            value_delimiter = ',',
            value_parser = parse_trusted_source,
            conflicts_with = "clear_proxy_protocol_trusted_sources",
            help = "Replace the peers allowed to send this listener a PROXY protocol header, as IP addresses or CIDR networks (comma-separated: 192.0.2.7,10.0.0.0/8); applies to connections accepted from then on. Requires expect-proxy on the listener"
        )]
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        #[clap(long = "clear-proxy-protocol-trusted-sources", action = ArgAction::SetTrue,
               help = "Let any peer send this listener a PROXY protocol header again")]
        clear_proxy_protocol_trusted_sources: bool,
        #[clap(long = "h2c-prior-knowledge", action = ArgAction::SetTrue, overrides_with = "no_h2c_prior_knowledge",
               help = "Serve cleartext HTTP/2 to clients that open with the connection preface (new connections only)")]
        h2c_prior_knowledge: bool,
        #[clap(long = "no-h2c-prior-knowledge", action = ArgAction::SetTrue, overrides_with = "h2c_prior_knowledge",
               help = "Stop serving cleartext HTTP/2; a connection preface is answered 400 (new connections only)")]
        no_h2c_prior_knowledge: bool,

        // H2 flood knobs
        #[clap(
            long,
            help = "Maximum RST_STREAM frames per second window (CVE-2023-44487, CVE-2019-9514); must be >= 1"
        )]
        h2_max_rst_stream_per_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum PING frames per second window (CVE-2019-9512); must be >= 1"
        )]
        h2_max_ping_per_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum SETTINGS frames per second window (CVE-2019-9515); must be >= 1"
        )]
        h2_max_settings_per_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum empty DATA frames per second window (CVE-2019-9518); must be >= 1"
        )]
        h2_max_empty_data_per_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum CONTINUATION frames per header block (CVE-2024-27316); must be >= 1"
        )]
        h2_max_continuation_frames: Option<u32>,
        #[clap(
            long,
            help = "Maximum accumulated protocol anomalies before ENHANCE_YOUR_CALM; must be >= 1"
        )]
        h2_max_glitch_count: Option<u32>,
        #[clap(
            long,
            help = "Connection-level receive window size in bytes (RFC 9113 §6.9.2)"
        )]
        h2_initial_connection_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum concurrent H2 streams (SETTINGS_MAX_CONCURRENT_STREAMS); must be >= 1"
        )]
        h2_max_concurrent_streams: Option<u32>,
        #[clap(
            long,
            help = "Shrink threshold ratio for recycled stream slots; must be >= 2"
        )]
        h2_stream_shrink_ratio: Option<u32>,
        #[clap(
            long,
            help = "Floor of the lifetime cap on RST_STREAM frames received; trips past it once the resets after a response or on a closed stream exceed the streams a backend answered (CVE-2023-44487)"
        )]
        h2_max_rst_stream_lifetime: Option<u64>,
        #[clap(
            long,
            help = "Floor of the cap on pre-response RST_STREAM frames; trips past it once the pre-response resets, received plus provoked, exceed the streams a backend answered (Rapid Reset, CVE-2023-44487)"
        )]
        h2_max_rst_stream_abusive_lifetime: Option<u64>,
        #[clap(
            long,
            help = "Floor of the cap on peer-provoked RST_STREAM frames emitted by the server; trips past it once the pre-response resets, received plus provoked, exceed the streams a backend answered (CVE-2025-8671)"
        )]
        h2_max_rst_stream_emitted_lifetime: Option<u64>,
        #[clap(
            long,
            help = "Maximum HPACK-decoded header list size per request, announced in SETTINGS and enforced (RFC 9113 §6.5.2)"
        )]
        h2_max_header_list_size: Option<u32>,
        #[clap(long, help = "Maximum HPACK dynamic table size accepted from the peer")]
        h2_max_header_table_size: Option<u32>,
        #[clap(
            long,
            help = "Maximum materialized header fields per request, incl. cookie crumbs (HTTP/2 header-bomb mitigation)"
        )]
        h2_max_header_fields: Option<u32>,
        #[clap(
            long,
            help = "Percent of the pre-response RST_STREAM cap floor at which new streams are refused with REFUSED_STREAM; 0 disables"
        )]
        h2_stream_refusal_percent: Option<u32>,
        #[clap(long, help = "Per-stream idle timeout in seconds")]
        h2_stream_idle_timeout_seconds: Option<u32>,
        #[clap(
            long,
            help = "Seconds a stream past its idle timeout may stay until what its peer already sent is read; at most the idle timeout, 0 = none"
        )]
        h2_stream_read_grace_seconds: Option<u32>,
        #[clap(
            long,
            help = "Seconds to wait after GOAWAY(NO_ERROR) before force-closing; 0 = wait forever"
        )]
        h2_graceful_shutdown_deadline_seconds: Option<u32>,
        #[clap(
            long = "drain-timeout-seconds",
            help = "Seconds a soft stop (worker upgrade, shutdown, SIGTERM) lets an upgraded WebSocket session keep forwarding, and an HTTP/1.1 connection between two requests stay open; 0 closes both at once. Unset: at once for WebSocket, 5 seconds for HTTP/1.1"
        )]
        drain_timeout_seconds: Option<u32>,
        #[clap(
            long,
            help = "Maximum unsolicited connection-level (stream 0) WINDOW_UPDATE frames per window, beyond two per DATA frame sent (must be >= 1)"
        )]
        h2_max_window_update_stream0_per_window: Option<u32>,
        #[clap(
            long,
            help = "Name of the correlation header injected per request (e.g. \"Sozu-Id\")"
        )]
        sozu_id_header: Option<String>,
        #[clap(
            long = "forwarded-headers",
            value_enum,
            help = "forwarding header family added to every forwarded request (default: both)"
        )]
        forwarded_headers: Option<ForwardedHeadersArg>,
        #[clap(long = "elide-client-forwarding-headers", action = ArgAction::SetTrue,
               overrides_with = "no_elide_client_forwarding_headers",
               help = "Remove the X-Forwarded-Proto, -Port, -Host, X-Real-IP and correlation header a client sends, and their spellings with `_`, before Sōzu adds its own, for a listener that clients reach directly; reaches the next HTTP/2 stream and the next HTTP/1.1 connection")]
        elide_client_forwarding_headers: bool,
        #[clap(long = "no-elide-client-forwarding-headers", action = ArgAction::SetTrue,
               overrides_with = "elide_client_forwarding_headers",
               help = "Forward the X-Forwarded-Proto, -Port, -Host, X-Real-IP and correlation header a client sends (the default), for a listener behind a load balancer that sets them; reaches the next HTTP/2 stream and the next HTTP/1.1 connection")]
        no_elide_client_forwarding_headers: bool,

        // Listener-default HTTP answer bodies (file paths)
        #[clap(long, help = "path to file for the 301 answer body")]
        answer_301: Option<PathBuf>,
        #[clap(long, help = "path to file for the 401 answer body")]
        answer_401: Option<PathBuf>,
        #[clap(long, help = "path to file for the 404 answer body")]
        answer_404: Option<PathBuf>,
        #[clap(long, help = "path to file for the 408 answer body")]
        answer_408: Option<PathBuf>,
        #[clap(
            long,
            help = "path to file for the 413 answer body (request head larger than buffer_size)"
        )]
        answer_413: Option<PathBuf>,
        #[clap(long, help = "path to file for the 421 answer body")]
        answer_421: Option<PathBuf>,
        #[clap(
            long,
            help = "path to file for the 429 answer body (per-(cluster, source-IP) connection limit)"
        )]
        answer_429: Option<PathBuf>,
        #[clap(long, help = "path to file for the 502 answer body")]
        answer_502: Option<PathBuf>,
        #[clap(long, help = "path to file for the 503 answer body")]
        answer_503: Option<PathBuf>,
        #[clap(long, help = "path to file for the 504 answer body")]
        answer_504: Option<PathBuf>,
        #[clap(
            long,
            help = "path to file for the 507 answer body (response head larger than buffer_size)"
        )]
        answer_507: Option<PathBuf>,
    },
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum HttpsListenerCmd {
    #[clap(name = "add")]
    Add {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface to bind the listener to (SO_BINDTODEVICE, Linux only), e.g. wg0; part of the listener identity, so listeners may share an address on different interfaces"
        )]
        interface: Option<String>,
        #[clap(
            long = "public-address",
            help = "the address clients reach, when it differs from the listening address: announced to the backends in Forwarded (by=) and X-Forwarded-Port"
        )]
        public_address: Option<SocketAddr>,
        #[clap(
            long = "answer-404",
            help = "path to file of the 404 answer sent to the client when a frontend is not found"
        )]
        answer_404: Option<String>,
        #[clap(
            long = "answer-503",
            help = "path to file of the 503 answer sent to the client when a cluster has no backends available"
        )]
        answer_503: Option<String>,
        #[clap(
            long = "tls-versions",
            help = "TLS version to accept, TLS_V12 or TLS_V13; repeat the option for several. Default: both"
        )]
        tls_versions: Vec<TlsVersion>,
        #[clap(
            long = "tls-cipher-list",
            help = "List of TLS cipher list to use (TLSv1.2 and TLSv1.3)"
        )]
        cipher_list: Option<Vec<String>>,
        #[clap(
            long = "expect-proxy",
            help = "Configures the client socket to receive a PROXY protocol header"
        )]
        expect_proxy: bool,
        #[clap(
            long = "proxy-protocol-trusted-sources",
            value_delimiter = ',',
            value_parser = parse_trusted_source,
            help = "Peers allowed to send this listener a PROXY protocol header, as IP addresses or CIDR networks (comma-separated: 192.0.2.7,10.0.0.0/8); a connection from any other peer is closed when it is accepted. Requires --expect-proxy. Default: any peer"
        )]
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        #[clap(long = "sticky-name", help = "sticky session cookie name")]
        sticky_name: Option<String>,
        #[clap(
            long = "front-timeout",
            help = "maximum time of inactivity for a frontend socket"
        )]
        front_timeout: Option<u32>,
        #[clap(
            long = "back-timeout",
            help = "maximum time of inactivity for a backend socket"
        )]
        back_timeout: Option<u32>,
        #[clap(
            long = "request-timeout",
            help = "maximum time for the TLS handshake, then for the head of an HTTP/1.1 request, in seconds"
        )]
        request_timeout: Option<u32>,
        #[clap(
            long = "connect-timeout",
            help = "maximum time to connect to a backend server"
        )]
        connect_timeout: Option<u32>,
        #[clap(
            long = "forwarded-headers",
            value_enum,
            help = "forwarding header family added to every forwarded request (default: both)"
        )]
        forwarded_headers: Option<ForwardedHeadersArg>,
        #[clap(long = "elide-client-forwarding-headers", action = ArgAction::SetTrue,
               overrides_with = "no_elide_client_forwarding_headers",
               help = "Remove the X-Forwarded-Proto, -Port, -Host, X-Real-IP and correlation header a client sends, and their spellings with `_`, before Sōzu adds its own, for a listener that clients reach directly")]
        elide_client_forwarding_headers: bool,
        #[clap(long = "no-elide-client-forwarding-headers", action = ArgAction::SetTrue,
               overrides_with = "elide_client_forwarding_headers",
               help = "Forward the X-Forwarded-Proto, -Port, -Host, X-Real-IP and correlation header a client sends (the default), for a listener behind a load balancer that sets them")]
        no_elide_client_forwarding_headers: bool,
        #[clap(
            long = "drain-timeout-seconds",
            help = "Seconds a soft stop (worker upgrade, shutdown, SIGTERM) lets an upgraded WebSocket session keep forwarding, and an HTTP/1.1 connection between two requests stay open; 0 closes both at once. Unset: at once for WebSocket, 5 seconds for HTTP/1.1"
        )]
        drain_timeout_seconds: Option<u32>,
    },
    #[clap(name = "remove")]
    Remove {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "activate")]
    Activate {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "deactivate")]
    Deactivate {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "update", about = "Patch a running HTTPS listener in place")]
    Update {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "public-address",
            help = "the address clients reach, when it differs from the listening address: announced to the backends in Forwarded (by=) and X-Forwarded-Port"
        )]
        public_address: Option<SocketAddr>,
        #[clap(long = "sticky-name", help = "sticky session cookie name")]
        sticky_name: Option<String>,
        #[clap(
            long = "front-timeout",
            help = "maximum time of inactivity for a frontend socket, in seconds"
        )]
        front_timeout: Option<u32>,
        #[clap(
            long = "back-timeout",
            help = "maximum time of inactivity for a backend socket, in seconds"
        )]
        back_timeout: Option<u32>,
        #[clap(
            long = "connect-timeout",
            help = "maximum time to connect to a backend server, in seconds"
        )]
        connect_timeout: Option<u32>,
        #[clap(
            long = "request-timeout",
            help = "maximum time for the TLS handshake, then for the head of an HTTP/1.1 request, in seconds"
        )]
        request_timeout: Option<u32>,

        // Paired boolean flags — fold to Option<bool> in the request builder
        #[clap(long = "expect-proxy", action = ArgAction::SetTrue, overrides_with = "no_expect_proxy",
               help = "Enable PROXY protocol header on the client socket")]
        expect_proxy: bool,
        #[clap(long = "no-expect-proxy", action = ArgAction::SetTrue, overrides_with = "expect_proxy",
               help = "Disable PROXY protocol header on the client socket")]
        no_expect_proxy: bool,
        // Trusted sources: either --proxy-protocol-trusted-sources a,b (set)
        // or --clear-proxy-protocol-trusted-sources (empty list = any peer)
        #[clap(
            long = "proxy-protocol-trusted-sources",
            value_delimiter = ',',
            value_parser = parse_trusted_source,
            conflicts_with = "clear_proxy_protocol_trusted_sources",
            help = "Replace the peers allowed to send this listener a PROXY protocol header, as IP addresses or CIDR networks (comma-separated: 192.0.2.7,10.0.0.0/8); applies to connections accepted from then on. Requires expect-proxy on the listener"
        )]
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        #[clap(long = "clear-proxy-protocol-trusted-sources", action = ArgAction::SetTrue,
               help = "Let any peer send this listener a PROXY protocol header again")]
        clear_proxy_protocol_trusted_sources: bool,
        #[clap(long = "strict-sni-binding", action = ArgAction::SetTrue, overrides_with = "no_strict_sni_binding",
               help = "Require :authority/Host to be covered by the certificate served on the connection, wildcards included, or to equal the TLS SNI when no certificate covers it (CWE-346/CWE-444)")]
        strict_sni_binding: bool,
        #[clap(long = "no-strict-sni-binding", action = ArgAction::SetTrue, overrides_with = "strict_sni_binding",
               help = "Accept any :authority/Host, whatever the certificate of the connection covers")]
        no_strict_sni_binding: bool,
        #[clap(long = "disable-http11", action = ArgAction::SetTrue, overrides_with = "enable_http11",
               help = "Only accept H2 connections; HTTP/1.1 is dropped at handshake")]
        disable_http11: bool,
        #[clap(long = "enable-http11", action = ArgAction::SetTrue, overrides_with = "disable_http11",
               help = "Re-enable HTTP/1.1 connections alongside H2")]
        enable_http11: bool,

        // ALPN: either --alpn-protocols h2,http/1.1 (set) or --reset-alpn (empty vec = default)
        #[clap(
            long,
            value_delimiter = ',',
            conflicts_with = "reset_alpn",
            help = "Set ALPN protocols to advertise (comma-separated: h2,http/1.1)"
        )]
        alpn_protocols: Option<Vec<String>>,
        #[clap(long = "reset-alpn", action = ArgAction::SetTrue,
               help = "Reset ALPN to the built-in default ([\"h2\", \"http/1.1\"])")]
        reset_alpn: bool,

        // H2 flood knobs
        #[clap(
            long,
            help = "Maximum RST_STREAM frames per second window (CVE-2023-44487, CVE-2019-9514); must be >= 1"
        )]
        h2_max_rst_stream_per_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum PING frames per second window (CVE-2019-9512); must be >= 1"
        )]
        h2_max_ping_per_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum SETTINGS frames per second window (CVE-2019-9515); must be >= 1"
        )]
        h2_max_settings_per_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum empty DATA frames per second window (CVE-2019-9518); must be >= 1"
        )]
        h2_max_empty_data_per_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum CONTINUATION frames per header block (CVE-2024-27316); must be >= 1"
        )]
        h2_max_continuation_frames: Option<u32>,
        #[clap(
            long,
            help = "Maximum accumulated protocol anomalies before ENHANCE_YOUR_CALM; must be >= 1"
        )]
        h2_max_glitch_count: Option<u32>,
        #[clap(
            long,
            help = "Connection-level receive window size in bytes (RFC 9113 §6.9.2)"
        )]
        h2_initial_connection_window: Option<u32>,
        #[clap(
            long,
            help = "Maximum concurrent H2 streams (SETTINGS_MAX_CONCURRENT_STREAMS); must be >= 1"
        )]
        h2_max_concurrent_streams: Option<u32>,
        #[clap(
            long,
            help = "Shrink threshold ratio for recycled stream slots; must be >= 2"
        )]
        h2_stream_shrink_ratio: Option<u32>,
        #[clap(
            long,
            help = "Floor of the lifetime cap on RST_STREAM frames received; trips past it once the resets after a response or on a closed stream exceed the streams a backend answered (CVE-2023-44487)"
        )]
        h2_max_rst_stream_lifetime: Option<u64>,
        #[clap(
            long,
            help = "Floor of the cap on pre-response RST_STREAM frames; trips past it once the pre-response resets, received plus provoked, exceed the streams a backend answered (Rapid Reset, CVE-2023-44487)"
        )]
        h2_max_rst_stream_abusive_lifetime: Option<u64>,
        #[clap(
            long,
            help = "Floor of the cap on peer-provoked RST_STREAM frames emitted by the server; trips past it once the pre-response resets, received plus provoked, exceed the streams a backend answered (CVE-2025-8671)"
        )]
        h2_max_rst_stream_emitted_lifetime: Option<u64>,
        #[clap(
            long,
            help = "Maximum HPACK-decoded header list size per request, announced in SETTINGS and enforced (RFC 9113 §6.5.2)"
        )]
        h2_max_header_list_size: Option<u32>,
        #[clap(long, help = "Maximum HPACK dynamic table size accepted from the peer")]
        h2_max_header_table_size: Option<u32>,
        #[clap(
            long,
            help = "Maximum materialized header fields per request, incl. cookie crumbs (HTTP/2 header-bomb mitigation)"
        )]
        h2_max_header_fields: Option<u32>,
        #[clap(
            long,
            help = "Percent of the pre-response RST_STREAM cap floor at which new streams are refused with REFUSED_STREAM; 0 disables"
        )]
        h2_stream_refusal_percent: Option<u32>,
        #[clap(long, help = "Per-stream idle timeout in seconds")]
        h2_stream_idle_timeout_seconds: Option<u32>,
        #[clap(
            long,
            help = "Seconds a stream past its idle timeout may stay until what its peer already sent is read; at most the idle timeout, 0 = none"
        )]
        h2_stream_read_grace_seconds: Option<u32>,
        #[clap(
            long,
            help = "Seconds to wait after GOAWAY(NO_ERROR) before force-closing; 0 = wait forever"
        )]
        h2_graceful_shutdown_deadline_seconds: Option<u32>,
        #[clap(
            long = "drain-timeout-seconds",
            help = "Seconds a soft stop (worker upgrade, shutdown, SIGTERM) lets an upgraded WebSocket session keep forwarding, and an HTTP/1.1 connection between two requests stay open; 0 closes both at once. Unset: at once for WebSocket, 5 seconds for HTTP/1.1"
        )]
        drain_timeout_seconds: Option<u32>,
        #[clap(
            long,
            help = "Maximum unsolicited connection-level (stream 0) WINDOW_UPDATE frames per window, beyond two per DATA frame sent (must be >= 1)"
        )]
        h2_max_window_update_stream0_per_window: Option<u32>,
        #[clap(
            long,
            help = "Name of the correlation header injected per request (e.g. \"Sozu-Id\")"
        )]
        sozu_id_header: Option<String>,
        #[clap(
            long = "forwarded-headers",
            value_enum,
            help = "forwarding header family added to every forwarded request (default: both)"
        )]
        forwarded_headers: Option<ForwardedHeadersArg>,
        #[clap(long = "elide-client-forwarding-headers", action = ArgAction::SetTrue,
               overrides_with = "no_elide_client_forwarding_headers",
               help = "Remove the X-Forwarded-Proto, -Port, -Host, X-Real-IP and correlation header a client sends, and their spellings with `_`, before Sōzu adds its own, for a listener that clients reach directly; reaches the next HTTP/2 stream and the next HTTP/1.1 connection")]
        elide_client_forwarding_headers: bool,
        #[clap(long = "no-elide-client-forwarding-headers", action = ArgAction::SetTrue,
               overrides_with = "elide_client_forwarding_headers",
               help = "Forward the X-Forwarded-Proto, -Port, -Host, X-Real-IP and correlation header a client sends (the default), for a listener behind a load balancer that sets them; reaches the next HTTP/2 stream and the next HTTP/1.1 connection")]
        no_elide_client_forwarding_headers: bool,

        // Listener-default HTTP answer bodies (file paths)
        #[clap(long, help = "path to file for the 301 answer body")]
        answer_301: Option<PathBuf>,
        #[clap(long, help = "path to file for the 401 answer body")]
        answer_401: Option<PathBuf>,
        #[clap(long, help = "path to file for the 404 answer body")]
        answer_404: Option<PathBuf>,
        #[clap(long, help = "path to file for the 408 answer body")]
        answer_408: Option<PathBuf>,
        #[clap(
            long,
            help = "path to file for the 413 answer body (request head larger than buffer_size)"
        )]
        answer_413: Option<PathBuf>,
        #[clap(long, help = "path to file for the 421 answer body")]
        answer_421: Option<PathBuf>,
        #[clap(
            long,
            help = "path to file for the 429 answer body (per-(cluster, source-IP) connection limit)"
        )]
        answer_429: Option<PathBuf>,
        #[clap(long, help = "path to file for the 502 answer body")]
        answer_502: Option<PathBuf>,
        #[clap(long, help = "path to file for the 503 answer body")]
        answer_503: Option<PathBuf>,
        #[clap(long, help = "path to file for the 504 answer body")]
        answer_504: Option<PathBuf>,
        #[clap(
            long,
            help = "path to file for the 507 answer body (response head larger than buffer_size)"
        )]
        answer_507: Option<PathBuf>,

        // ── HSTS (RFC 6797) listener-default knobs ──
        // Same surface as `frontend https add`. The full `HstsConfig`
        // patch follows the documented full-object replacement
        // semantics on `UpdateHttpsListenerConfig.hsts`: when any of
        // these flags is supplied the listener's HSTS policy is
        // replaced wholesale, and `Router::refresh_inheriting_hsts`
        // reflows the new policy onto every frontend that inherits
        // from this listener (no per-frontend override).
        #[clap(
            long = "hsts-max-age",
            help = "HSTS (RFC 6797) `max-age` directive in seconds. Setting any of the --hsts-* flags replaces the listener's HSTS policy and refreshes inheriting frontends. Defaults to 31536000 (1 year, HSTS preload list minimum) when --hsts-max-age is omitted but another --hsts-* flag is set. `0` is the RFC 6797 §11.4 kill switch."
        )]
        hsts_max_age: Option<u32>,
        #[clap(
            long = "hsts-include-subdomains",
            help = "Append `; includeSubDomains` to the rendered HSTS header. Implies HSTS enabled."
        )]
        hsts_include_subdomains: bool,
        #[clap(
            long = "hsts-preload",
            help = "Append `; preload` to the rendered HSTS header (Chrome HSTS preload list — see https://hstspreload.org/). Implies HSTS enabled. Opt-in only; once submitted, removal from the preload list is slow and partial (RFC 6797 §14.2)."
        )]
        hsts_preload: bool,
        #[clap(
            long = "hsts-disabled",
            conflicts_with_all = ["hsts_max_age", "hsts_include_subdomains", "hsts_preload", "hsts_force_replace_backend"],
            help = "Explicitly disable the listener-default HSTS, suppressing it for inheriting frontends. Mutually exclusive with --hsts-max-age / --hsts-include-subdomains / --hsts-preload / --hsts-force-replace-backend."
        )]
        hsts_disabled: bool,
        #[clap(
            long = "hsts-force-replace-backend",
            help = "Override any backend-supplied `Strict-Transport-Security` header with sōzu's typed policy instead of preserving it (RFC 6797 §6.1 backend-wins is the default). Implies HSTS enabled."
        )]
        hsts_force_replace_backend: bool,
    },
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum TcpListenerCmd {
    #[clap(name = "add")]
    Add {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface to bind the listener to (SO_BINDTODEVICE, Linux only), e.g. wg0; part of the listener identity, so listeners may share an address on different interfaces"
        )]
        interface: Option<String>,
        #[clap(
            long = "public-address",
            help = "the address clients reach, when it differs from the listening address: the destination announced to the backends in a PROXY protocol header"
        )]
        public_address: Option<SocketAddr>,
        #[clap(
            long = "expect-proxy",
            help = "Configures the client socket to receive a PROXY protocol header"
        )]
        expect_proxy: bool,
        #[clap(
            long = "proxy-protocol-trusted-sources",
            value_delimiter = ',',
            value_parser = parse_trusted_source,
            help = "Peers allowed to send this listener a PROXY protocol header, as IP addresses or CIDR networks (comma-separated: 192.0.2.7,10.0.0.0/8); a connection from any other peer is closed when it is accepted. Requires --expect-proxy. Default: any peer"
        )]
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        #[clap(
            long = "sni-preread-timeout",
            help = "Time allowed to receive enough bytes of the TLS ClientHello to read the SNI extension, in seconds. Only meaningful once at least one SNI-scoped TCP frontend (see 'frontend tcp add --sni') targets this listener; must not exceed the listener's front_timeout. Defaults to 5. Not patchable via 'listener tcp update' — remove and re-add the listener to change it."
        )]
        sni_preread_timeout: Option<u32>,
        #[clap(
            long = "sni-preread-max-bytes",
            help = "Maximum bytes buffered while prereading the TLS ClientHello looking for the SNI extension. Only meaningful once at least one SNI-scoped TCP frontend targets this listener; clamped to buffer_size at runtime. Defaults to 16384. Not patchable via 'listener tcp update' — remove and re-add the listener to change it."
        )]
        sni_preread_max_bytes: Option<u32>,
        #[clap(
            long = "drain-timeout-seconds",
            help = "Seconds a soft stop (worker upgrade, shutdown, SIGTERM) lets a TCP session keep forwarding before closing it; 0 closes it at once (default)"
        )]
        drain_timeout_seconds: Option<u32>,
    },
    #[clap(name = "remove")]
    Remove {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "activate")]
    Activate {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "deactivate")]
    Deactivate {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "update", about = "Patch a running TCP listener in place")]
    Update {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "public-address",
            help = "the address clients reach, when it differs from the listening address: the destination announced to the backends in a PROXY protocol header"
        )]
        public_address: Option<SocketAddr>,
        #[clap(
            long = "front-timeout",
            help = "maximum time of inactivity for a frontend socket, in seconds. A byte received from either side restarts this timeout and --back-timeout: the shorter of the two closes a connection on which neither side sends"
        )]
        front_timeout: Option<u32>,
        #[clap(
            long = "back-timeout",
            help = "maximum time of inactivity for a backend socket, in seconds"
        )]
        back_timeout: Option<u32>,
        #[clap(
            long = "connect-timeout",
            help = "maximum time to connect to a backend server, in seconds"
        )]
        connect_timeout: Option<u32>,
        #[clap(
            long = "drain-timeout-seconds",
            help = "Seconds a soft stop (worker upgrade, shutdown, SIGTERM) lets a TCP session keep forwarding before closing it; 0 closes it at once (default)"
        )]
        drain_timeout_seconds: Option<u32>,

        // Paired boolean flags — fold to Option<bool> in the request builder
        #[clap(long = "expect-proxy", action = ArgAction::SetTrue, overrides_with = "no_expect_proxy",
               help = "Enable PROXY protocol header on the client socket")]
        expect_proxy: bool,
        #[clap(long = "no-expect-proxy", action = ArgAction::SetTrue, overrides_with = "expect_proxy",
               help = "Disable PROXY protocol header on the client socket")]
        no_expect_proxy: bool,
        // Trusted sources: either --proxy-protocol-trusted-sources a,b (set)
        // or --clear-proxy-protocol-trusted-sources (empty list = any peer)
        #[clap(
            long = "proxy-protocol-trusted-sources",
            value_delimiter = ',',
            value_parser = parse_trusted_source,
            conflicts_with = "clear_proxy_protocol_trusted_sources",
            help = "Replace the peers allowed to send this listener a PROXY protocol header, as IP addresses or CIDR networks (comma-separated: 192.0.2.7,10.0.0.0/8); applies to connections accepted from then on. Requires expect-proxy on the listener"
        )]
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        #[clap(long = "clear-proxy-protocol-trusted-sources", action = ArgAction::SetTrue,
               help = "Let any peer send this listener a PROXY protocol header again")]
        clear_proxy_protocol_trusted_sources: bool,
    },
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum UdpListenerCmd {
    #[clap(name = "add")]
    Add {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface to bind the listener to (SO_BINDTODEVICE, Linux only), e.g. wg0; part of the listener identity, so listeners may share an address on different interfaces"
        )]
        interface: Option<String>,
        #[clap(
            long = "public-address",
            help = "the address clients reach, when it differs from the listening address: the destination announced to the backends in a PROXY protocol header"
        )]
        public_address: Option<SocketAddr>,
        #[clap(
            long = "front-timeout",
            help = "maximum time of inactivity for a client flow, in seconds (default 30)"
        )]
        front_timeout: Option<u32>,
        #[clap(
            long = "back-timeout",
            help = "maximum time of inactivity for an upstream flow, in seconds (default 30)"
        )]
        back_timeout: Option<u32>,
        #[clap(
            long = "max-rx-datagram-size",
            help = "maximum received datagram size in bytes, capped at buffer_size (default 1500)"
        )]
        max_rx_datagram_size: Option<u32>,
        #[clap(
            long = "max-flows",
            help = "maximum number of concurrent flows in each worker; 0 = auto (~70% soft RLIMIT_NOFILE) (default 0)"
        )]
        max_flows: Option<u32>,
    },
    #[clap(name = "remove")]
    Remove {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "activate")]
    Activate {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "deactivate")]
    Deactivate {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "interface",
            help = "network interface of the listener, when it was added with one"
        )]
        interface: Option<String>,
    },
    #[clap(name = "update", about = "Patch a running UDP listener in place")]
    Update {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(
            long = "public-address",
            help = "the address clients reach, when it differs from the listening address: the destination announced to the backends in a PROXY protocol header"
        )]
        public_address: Option<SocketAddr>,
        #[clap(
            long = "front-timeout",
            help = "maximum time of inactivity for a client flow, in seconds"
        )]
        front_timeout: Option<u32>,
        #[clap(
            long = "back-timeout",
            help = "maximum time of inactivity for an upstream flow, in seconds"
        )]
        back_timeout: Option<u32>,
        #[clap(
            long = "max-rx-datagram-size",
            help = "maximum received datagram size in bytes, capped at buffer_size"
        )]
        max_rx_datagram_size: Option<u32>,
        #[clap(
            long = "max-flows",
            help = "maximum number of concurrent flows in each worker; 0 = auto (~70% soft RLIMIT_NOFILE)"
        )]
        max_flows: Option<u32>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum CertificateCmd {
    #[clap(
        name = "list",
        about = "Query all certificates, or filtered by fingerprint or domain name.
This command queries the state of Sōzu by default, but can show results for all workers.
Use the --json option to get a much more verbose result, with certificate contents."
    )]
    List {
        #[clap(
            short = 'f',
            long = "fingerprint",
            help = "get the certificate for a given fingerprint"
        )]
        fingerprint: Option<String>,
        #[clap(
            short = 'd',
            long = "domain",
            help = "show the certificate Sōzu would present for this host. Resolved through the \
                    SNI trie, so a wildcard certificate answers for the hosts it serves; this is \
                    NOT an exact-SAN filter. At most one certificate per HTTPS listener. Ignores \
                    --fingerprint. See doc/configure_cli.md"
        )]
        domain: Option<String>,
        #[clap(
            short = 'w',
            long = "workers",
            help = "Show results for each worker (slower)"
        )]
        query_workers: bool,
    },
    #[clap(name = "add", about = "Add a certificate")]
    Add {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(long = "certificate", help = "path to the certificate")]
        certificate: String,
        #[clap(long = "certificate-chain", help = "path to the certificate chain")]
        chain: String,
        #[clap(long = "key", help = "path to the key")]
        key: String,
        #[clap(long = "tls-versions", help = "has no effect: the TLS versions are those of the HTTPS listener, see 'listener https add --tls-versions'",
                value_parser = parse_tls_versions)]
        tls_versions: Vec<TlsVersion>,
    },
    #[clap(name = "remove", about = "Remove a certificate")]
    Remove {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(aliases = &["cert"], long = "certificate", help = "path to the certificate")]
        certificate: Option<String>,
        #[clap(short = 'f', long = "fingerprint", help = "certificate fingerprint")]
        fingerprint: Option<String>,
    },
    #[clap(name = "replace", about = "Replace an existing certificate")]
    Replace {
        #[clap(
            short = 'a',
            long = "address",
            help = "listener address, format: IP:port"
        )]
        address: SocketAddr,
        #[clap(long = "new-certificate", help = "path to the new certificate")]
        certificate: String,
        #[clap(
            long = "new-certificate-chain",
            help = "path to the new certificate chain"
        )]
        chain: String,
        #[clap(long = "new-key", help = "path to the new key")]
        key: String,
        #[clap(
            aliases = &["old-cert"],
            long = "old-certificate",
            help = "path to the old certificate"
        )]
        old_certificate: Option<String>,
        #[clap(
            short = 'f',
            long = "fingerprint",
            help = "old certificate fingerprint"
        )]
        old_fingerprint: Option<String>,
        #[clap(long = "tls-versions", help = "has no effect: the TLS versions are those of the HTTPS listener, see 'listener https add --tls-versions'",
                value_parser = parse_tls_versions)]
        tls_versions: Vec<TlsVersion>,
    },
}

#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ConfigCmd {
    #[clap(
        name = "check",
        about = "check the configuration file and the custom answer pages it names, name the entries that a start would leave out, and exit"
    )]
    Check,
    #[clap(
        name = "hash-password",
        about = "print a salted Basic-auth entry for a cluster's authorized_hashes, reading the password from standard input (one trailing newline is dropped); needs no configuration file"
    )]
    HashPassword {
        #[clap(
            long = "username",
            help = "username of the entry, made of [A-Za-z0-9_-]"
        )]
        username: String,
    },
}

/// Check one `--proxy-protocol-trusted-sources` entry while the command line
/// is parsed, so a misspelt network is reported with its reason and its
/// position instead of the fixed text the main process answers. The entry
/// is kept as written: the listener configuration carries the text.
fn parse_trusted_source(entry: &str) -> Result<String, String> {
    entry
        .parse::<IpNetwork>()
        .map(|_| entry.to_owned())
        .map_err(|error| error.to_string())
}

fn parse_tls_versions(i: &str) -> Result<TlsVersion, String> {
    match i {
        "TLSv1" => {
            eprintln!("warning: TLS 1.0 is deprecated and insecure (RFC 8996)");
            Ok(TlsVersion::TlsV10)
        }
        "TLS_V11" => {
            eprintln!("warning: TLS 1.1 is deprecated and insecure (RFC 8996)");
            Ok(TlsVersion::TlsV11)
        }
        "TLS_V12" => Ok(TlsVersion::TlsV12),
        "TLS_V13" => Ok(TlsVersion::TlsV13),
        s => Err(format!("unrecognized TLS version: {s}")),
    }
}

fn parse_tags(string_to_parse: &str) -> Result<BTreeMap<String, String>, String> {
    let mut tags: BTreeMap<String, String> = BTreeMap::new();

    for s in string_to_parse.split(',') {
        if let Some((key, value)) = s.trim().split_once('=') {
            tags.insert(key.to_owned(), value.to_owned());
        } else {
            return Err(format!(
                "something went wrong while parsing the tags '{string_to_parse}'"
            ));
        }
    }

    Ok(tags)
}

#[cfg(test)]
mod tests {
    #[test]
    fn main_upgrade_accepts_the_legacy_missing_marker_and_exposes_the_v2_probe() {
        use clap::Parser;

        let legacy =
            super::Args::try_parse_from(["sozu", "main", "--fd", "3", "--upgrade-fd", "4"])
                .expect("the exact 2.2.1 invocation without a marker must select legacy upgrade");
        assert!(matches!(
            legacy.cmd,
            super::SubCmd::Main {
                upgrade_protocol: None,
                ..
            }
        ));

        let v2 = super::Args::try_parse_from([
            "sozu",
            "main",
            "--fd",
            "3",
            "--upgrade-fd",
            "4",
            "--upgrade-protocol",
            "2",
        ])
        .expect("an explicit V2 marker must keep selecting protocol V2");
        assert!(matches!(
            v2.cmd,
            super::SubCmd::Main {
                upgrade_protocol: Some(2),
                ..
            }
        ));

        let parsed = super::Args::try_parse_from(["sozu", "upgrade-probe", "--protocol", "2"])
            .expect("a V2 binary must expose a side-effect-free capability probe");
        assert!(matches!(
            parsed.cmd,
            super::SubCmd::UpgradeProbe { protocol: 2 }
        ));
    }

    /// The workers refuse a longer lease, so the command line does too, before
    /// `sozu top` starts without the metrics of the backends.
    #[cfg(feature = "tui")]
    #[test]
    fn top_refuses_a_lease_that_the_workers_refuse() {
        use clap::{CommandFactory, Parser};

        let ttl = |value: &str| {
            super::Args::try_parse_from(["sozu", "top", "--lease-ttl-seconds", value]).map(|args| {
                match args.cmd {
                    super::SubCmd::Top {
                        lease_ttl_seconds, ..
                    } => lease_ttl_seconds,
                    other => panic!("expected the top subcommand, got {other:?}"),
                }
            })
        };
        let max = sozu_lib::metrics::LEASE_TTL_MAX.as_secs();
        assert_eq!(ttl(&max.to_string()).expect("the longest lease"), 300);
        assert_eq!(ttl("0").expect("the default of the workers"), 0);
        let error = ttl(&(max + 1).to_string()).expect_err("longer than the longest");
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);

        let help = super::Args::command()
            .find_subcommand_mut("top")
            .expect("the top subcommand")
            .render_long_help()
            .to_string();
        assert!(help.contains(&format!("at most {max};")), "{help}");
    }

    #[test]
    fn parse_tags_from_string() {
        use super::*;

        let tags_to_parse =
            "owner=John ,uuid=0dd8d7b1-a50a-461a-b1f9-5211a5f45a83=, hexkey=#846e84";

        assert_eq!(
            Ok(BTreeMap::from([
                ("owner".to_owned(), "John".to_owned()),
                (
                    "uuid".to_owned(),
                    "0dd8d7b1-a50a-461a-b1f9-5211a5f45a83=".to_owned(),
                ),
                ("hexkey".to_owned(), "#846e84".to_owned())
            ])),
            parse_tags(tags_to_parse)
        );
    }

    // ── HSTS flags on `sozu listener https update` ──
    // Validates the clap surface exposed for the hot listener-default
    // HSTS patch path (UpdateHttpsListenerConfig.hsts). The destructure
    // has to stay in lock-step with `request_builder.rs::https_listener_command`
    // — these tests catch a missed field rename or a forgotten dispatch
    // arg the next time clap-derive grows another `Update` knob.

    fn extract_https_update(args: super::Args) -> super::HttpsListenerCmd {
        match args.cmd {
            super::SubCmd::Listener {
                cmd: super::ListenerCmd::Https { cmd },
            } => cmd,
            other => panic!("expected listener https subcommand, got {other:?}"),
        }
    }

    /// `-a` and `--address` give the address of any command that takes one.
    #[test]
    fn an_address_has_a_short_and_a_long_name() {
        use clap::CommandFactory;

        fn check(command: &clap::Command, path: &str, seen: &mut usize) {
            for argument in command.get_arguments() {
                if argument.get_id() == "address" {
                    *seen += 1;
                    assert_eq!(argument.get_short(), Some('a'), "{path}");
                    assert_eq!(argument.get_long(), Some("address"), "{path}");
                    assert!(argument.get_help().is_some(), "{path}");
                }
            }
            for subcommand in command.get_subcommands() {
                check(
                    subcommand,
                    &format!("{path} {}", subcommand.get_name()),
                    seen,
                );
            }
        }

        let mut seen = 0;
        check(&super::Args::command(), "sozu", &mut seen);
        assert!(seen > 0, "no command takes an address");
    }

    #[test]
    fn a_listener_is_added_with_either_name_of_the_address() {
        use super::*;

        let expected: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        for protocol in ["http", "https"] {
            for name in ["-a", "--address"] {
                let args = ["sozu", "listener", protocol, "add", name, "127.0.0.1:8080"];
                let args = Args::try_parse_from(args)
                    .unwrap_or_else(|error| panic!("{protocol} {name}: {error}"));
                let address = match args.cmd {
                    SubCmd::Listener {
                        cmd:
                            ListenerCmd::Http {
                                cmd: HttpListenerCmd::Add { address, .. },
                            }
                            | ListenerCmd::Https {
                                cmd: HttpsListenerCmd::Add { address, .. },
                            },
                    } => address,
                    other => panic!("unexpected {other:?}"),
                };
                assert_eq!(address, expected, "{protocol} {name}");
            }
        }
    }

    /// `--interface` is accepted wherever a listener is named: added, and
    /// then targeted by remove / activate / deactivate.
    #[test]
    fn listener_commands_parse_the_interface_flag() {
        use super::*;

        let parse = |args: &[&str]| -> ListenerCmd {
            let mut argv = vec!["sozu", "listener"];
            argv.extend_from_slice(args);
            match Args::try_parse_from(argv)
                .expect("clap should accept --interface")
                .cmd
            {
                SubCmd::Listener { cmd } => cmd,
                other => panic!("expected a listener subcommand, got {other:?}"),
            }
        };

        match parse(&["http", "add", "-a", "0.0.0.0:80", "--interface", "wg0"]) {
            ListenerCmd::Http {
                cmd: HttpListenerCmd::Add { interface, .. },
            } => assert_eq!(interface.as_deref(), Some("wg0")),
            other => panic!("unexpected {other:?}"),
        }
        match parse(&[
            "https",
            "activate",
            "-a",
            "0.0.0.0:443",
            "--interface",
            "wg0",
        ]) {
            ListenerCmd::Https {
                cmd: HttpsListenerCmd::Activate { interface, .. },
            } => assert_eq!(interface.as_deref(), Some("wg0")),
            other => panic!("unexpected {other:?}"),
        }
        match parse(&[
            "tcp",
            "deactivate",
            "-a",
            "0.0.0.0:22",
            "--interface",
            "wg0",
        ]) {
            ListenerCmd::Tcp {
                cmd: TcpListenerCmd::Deactivate { interface, .. },
            } => assert_eq!(interface.as_deref(), Some("wg0")),
            other => panic!("unexpected {other:?}"),
        }
        match parse(&["udp", "remove", "-a", "0.0.0.0:53"]) {
            ListenerCmd::Udp {
                cmd: UdpListenerCmd::Remove { interface, .. },
            } => assert_eq!(interface, None, "--interface stays optional"),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// sozu#1982: `--drain-timeout-seconds` is accepted on `add` and `update`
    /// of TCP, HTTP and HTTPS listeners, and is absent when not given.
    #[test]
    fn listener_commands_parse_the_drain_timeout_flag() {
        use super::*;

        let parse = |args: &[&str]| -> ListenerCmd {
            let mut argv = vec!["sozu", "listener"];
            argv.extend_from_slice(args);
            match Args::try_parse_from(argv)
                .expect("clap should accept --drain-timeout-seconds")
                .cmd
            {
                SubCmd::Listener { cmd } => cmd,
                other => panic!("expected a listener subcommand, got {other:?}"),
            }
        };
        let drain = ["--drain-timeout-seconds", "30"];
        let with = |protocol: &str, verb: &str, address: &str| {
            let mut args = vec![protocol, verb, "-a", address];
            args.extend_from_slice(&drain);
            parse(&args)
        };

        for cmd in [
            with("tcp", "add", "0.0.0.0:5432"),
            with("tcp", "update", "0.0.0.0:5432"),
            with("http", "add", "0.0.0.0:80"),
            with("http", "update", "0.0.0.0:80"),
            with("https", "add", "0.0.0.0:443"),
            with("https", "update", "0.0.0.0:443"),
        ] {
            let drain_timeout_seconds = match cmd {
                ListenerCmd::Tcp {
                    cmd:
                        TcpListenerCmd::Add {
                            drain_timeout_seconds,
                            ..
                        }
                        | TcpListenerCmd::Update {
                            drain_timeout_seconds,
                            ..
                        },
                } => drain_timeout_seconds,
                ListenerCmd::Http {
                    cmd:
                        HttpListenerCmd::Add {
                            drain_timeout_seconds,
                            ..
                        }
                        | HttpListenerCmd::Update {
                            drain_timeout_seconds,
                            ..
                        },
                } => drain_timeout_seconds,
                ListenerCmd::Https {
                    cmd:
                        HttpsListenerCmd::Add {
                            drain_timeout_seconds,
                            ..
                        }
                        | HttpsListenerCmd::Update {
                            drain_timeout_seconds,
                            ..
                        },
                } => drain_timeout_seconds,
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(drain_timeout_seconds, Some(30));
        }
        match parse(&["tcp", "update", "-a", "0.0.0.0:5432"]) {
            ListenerCmd::Tcp {
                cmd:
                    TcpListenerCmd::Update {
                        drain_timeout_seconds,
                        ..
                    },
            } => assert_eq!(drain_timeout_seconds, None, "the flag stays optional"),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// `--proxy-protocol-trusted-sources` is accepted on `add` and `update`
    /// of TCP, HTTP and HTTPS listeners as a comma-separated list kept as
    /// written, and is absent when not given. An entry that is not an
    /// address or a network is refused when the command line is parsed, with
    /// the reason; `update` also takes
    /// `--clear-proxy-protocol-trusted-sources`, never together with a list.
    ///
    /// To SEE THIS RED: drop `value_parser = parse_trusted_source` from one
    /// of the six flags. `10.1.2.3/8` is then accepted there.
    #[test]
    fn listener_commands_parse_the_trusted_sources_flags() {
        use super::*;

        let try_parse = |args: &[&str]| {
            let mut argv = vec!["sozu", "listener"];
            argv.extend_from_slice(args);
            Args::try_parse_from(argv).map(|args| match args.cmd {
                SubCmd::Listener { cmd } => cmd,
                other => panic!("expected a listener subcommand, got {other:?}"),
            })
        };
        // (list, cleared) as the command carries them; `add` has no
        // `--clear` flag, read as `false`.
        let flags = |cmd: ListenerCmd| -> (Option<Vec<String>>, bool) {
            match cmd {
                ListenerCmd::Tcp {
                    cmd:
                        TcpListenerCmd::Add {
                            proxy_protocol_trusted_sources,
                            ..
                        },
                }
                | ListenerCmd::Http {
                    cmd:
                        HttpListenerCmd::Add {
                            proxy_protocol_trusted_sources,
                            ..
                        },
                }
                | ListenerCmd::Https {
                    cmd:
                        HttpsListenerCmd::Add {
                            proxy_protocol_trusted_sources,
                            ..
                        },
                } => (proxy_protocol_trusted_sources, false),
                ListenerCmd::Tcp {
                    cmd:
                        TcpListenerCmd::Update {
                            proxy_protocol_trusted_sources,
                            clear_proxy_protocol_trusted_sources,
                            ..
                        },
                }
                | ListenerCmd::Http {
                    cmd:
                        HttpListenerCmd::Update {
                            proxy_protocol_trusted_sources,
                            clear_proxy_protocol_trusted_sources,
                            ..
                        },
                }
                | ListenerCmd::Https {
                    cmd:
                        HttpsListenerCmd::Update {
                            proxy_protocol_trusted_sources,
                            clear_proxy_protocol_trusted_sources,
                            ..
                        },
                } => (
                    proxy_protocol_trusted_sources,
                    clear_proxy_protocol_trusted_sources,
                ),
                other => panic!("unexpected {other:?}"),
            }
        };
        const FLAG: &str = "--proxy-protocol-trusted-sources";
        const CLEAR: &str = "--clear-proxy-protocol-trusted-sources";

        for (protocol, address) in [
            ("tcp", "0.0.0.0:5432"),
            ("http", "0.0.0.0:80"),
            ("https", "0.0.0.0:443"),
        ] {
            for verb in ["add", "update"] {
                let case = format!("listener {protocol} {verb}");
                let base = [protocol, verb, "-a", address];

                let with = [&base[..], &[FLAG, "192.0.2.7,10.0.0.0/8,fd00::/8"]].concat();
                assert_eq!(
                    flags(try_parse(&with).unwrap_or_else(|e| panic!("{case}: {e}"))),
                    (
                        Some(vec![
                            "192.0.2.7".to_owned(),
                            "10.0.0.0/8".to_owned(),
                            "fd00::/8".to_owned(),
                        ]),
                        false
                    ),
                    "{case}"
                );
                assert_eq!(
                    flags(try_parse(&base).unwrap_or_else(|e| panic!("{case}: {e}"))),
                    (None, false),
                    "{case}: the flag stays optional"
                );

                let bad = [&base[..], &[FLAG, "192.0.2.7,10.1.2.3/8"]].concat();
                let error = try_parse(&bad)
                    .expect_err("an entry with host bits set must be refused")
                    .to_string();
                assert!(
                    error.contains("10.1.2.3/8") && error.contains("10.0.0.0/8"),
                    "{case}: the error must name the entry and the spelling to use: {error}"
                );
            }

            let case = format!("listener {protocol} update");
            let base = [protocol, "update", "-a", address];
            assert_eq!(
                flags(
                    try_parse(&[&base[..], &[CLEAR]].concat())
                        .unwrap_or_else(|e| panic!("{case}: {e}"))
                ),
                (None, true),
                "{case}"
            );
            try_parse(&[&base[..], &[CLEAR, FLAG, "192.0.2.7"]].concat())
                .expect_err("a list and the flag that clears it are refused together");
            try_parse(&[protocol, "add", "-a", address, CLEAR])
                .expect_err("`add` has nothing to clear");
        }
    }

    /// `--elide-client-forwarding-headers` and
    /// `--no-elide-client-forwarding-headers` are taken by `listener http`
    /// and `listener https`, `add` and `update` alike; neither is set when
    /// neither is given, and of the two the last one given wins.
    ///
    /// To SEE THIS RED: drop both `overrides_with` of one command's pair
    /// (clap applies one of them both ways). Giving both flags then sets
    /// both.
    #[test]
    fn listener_commands_parse_the_client_forwarding_header_flags() {
        use super::*;

        const ON: &str = "--elide-client-forwarding-headers";
        const OFF: &str = "--no-elide-client-forwarding-headers";
        // (on, off) as the command carries them.
        let flags = |args: &[&str]| -> (bool, bool) {
            let mut argv = vec!["sozu", "listener"];
            argv.extend_from_slice(args);
            let args = Args::try_parse_from(argv).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            match args.cmd {
                SubCmd::Listener {
                    cmd:
                        ListenerCmd::Http {
                            cmd:
                                HttpListenerCmd::Add {
                                    elide_client_forwarding_headers,
                                    no_elide_client_forwarding_headers,
                                    ..
                                }
                                | HttpListenerCmd::Update {
                                    elide_client_forwarding_headers,
                                    no_elide_client_forwarding_headers,
                                    ..
                                },
                        }
                        | ListenerCmd::Https {
                            cmd:
                                HttpsListenerCmd::Add {
                                    elide_client_forwarding_headers,
                                    no_elide_client_forwarding_headers,
                                    ..
                                }
                                | HttpsListenerCmd::Update {
                                    elide_client_forwarding_headers,
                                    no_elide_client_forwarding_headers,
                                    ..
                                },
                        },
                } => (
                    elide_client_forwarding_headers,
                    no_elide_client_forwarding_headers,
                ),
                other => panic!("expected an HTTP or HTTPS listener command, got {other:?}"),
            }
        };

        for (protocol, address) in [("http", "0.0.0.0:80"), ("https", "0.0.0.0:443")] {
            for verb in ["add", "update"] {
                let base = [protocol, verb, "-a", address];
                let with = |extra: &[&str]| flags(&[&base[..], extra].concat());
                assert_eq!(with(&[]), (false, false), "{protocol} {verb}");
                assert_eq!(with(&[ON]), (true, false), "{protocol} {verb} {ON}");
                assert_eq!(with(&[OFF]), (false, true), "{protocol} {verb} {OFF}");
                assert_eq!(
                    with(&[ON, OFF]),
                    (false, true),
                    "{protocol} {verb}: the last wins"
                );
                assert_eq!(
                    with(&[OFF, ON]),
                    (true, false),
                    "{protocol} {verb}: the last wins"
                );
            }
        }
    }

    /// sozu#322: `--forwarded-headers` takes the TOML spellings on
    /// `listener https update`, and any other spelling is refused.
    #[test]
    fn listener_https_update_parses_forwarded_headers() {
        use super::*;

        let parse = |value: &str| {
            Args::try_parse_from([
                "sozu",
                "listener",
                "https",
                "update",
                "-a",
                "127.0.0.1:443",
                "--forwarded-headers",
                value,
            ])
        };
        for (value, expected) in [
            ("both", ForwardedHeadersArg::Both),
            ("x_forwarded", ForwardedHeadersArg::XForwarded),
            ("rfc7239", ForwardedHeadersArg::Rfc7239),
            ("none", ForwardedHeadersArg::None),
        ] {
            let args = parse(value).expect("clap should accept a known --forwarded-headers");
            let HttpsListenerCmd::Update {
                forwarded_headers, ..
            } = extract_https_update(args)
            else {
                panic!("expected HttpsListenerCmd::Update");
            };
            assert_eq!(forwarded_headers, Some(expected), "{value}");
        }
        assert!(
            parse("x-forwarded").is_err(),
            "an unknown --forwarded-headers spelling must be refused"
        );
    }

    /// #1801: `sozu cluster health-check set` takes `--mode` and
    /// `--accepted-statuses`, and no longer requires `--uri`.
    #[test]
    fn cluster_health_check_set_parses_mode_and_accepted_statuses() {
        use super::*;

        let parse = |extra: &[&str]| -> HealthCheckCmd {
            let mut argv = vec!["sozu", "cluster", "health-check", "set", "--id", "app"];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv)
                .expect("clap should accept the health-check flags")
                .cmd
            {
                SubCmd::Cluster {
                    cmd: ClusterCmd::HealthCheck { cmd },
                } => cmd,
                other => panic!("expected cluster health-check, got {other:?}"),
            }
        };

        let HealthCheckCmd::Set {
            mode,
            uri,
            timeout,
            expected_status,
            accepted_statuses,
            ..
        } = parse(&[])
        else {
            panic!("expected HealthCheckCmd::Set");
        };
        assert_eq!(mode, HealthCheckModeArg::Http, "http stays the default");
        assert_eq!((uri.as_str(), timeout, expected_status), ("/", 5, 0));
        assert!(accepted_statuses.is_empty());

        // The probe timeout has its own flag; the global `-t/--timeout`
        // (command timeout) still parses beside it.
        let args = Args::try_parse_from([
            "sozu",
            "--timeout",
            "1000",
            "cluster",
            "health-check",
            "set",
            "--id",
            "app",
            "--probe-timeout",
            "2",
        ])
        .expect("clap should accept both timeouts");
        assert_eq!(args.timeout, Some(1000));
        let SubCmd::Cluster {
            cmd:
                ClusterCmd::HealthCheck {
                    cmd: HealthCheckCmd::Set { timeout, .. },
                },
        } = args.cmd
        else {
            panic!("expected cluster health-check set");
        };
        assert_eq!(timeout, 2);

        let HealthCheckCmd::Set { mode, .. } = parse(&["--mode", "tcp"]) else {
            panic!("expected HealthCheckCmd::Set");
        };
        assert_eq!(HealthCheckMode::from(mode), HealthCheckMode::Tcp);

        let HealthCheckCmd::Set {
            accepted_statuses, ..
        } = parse(&["--uri", "/livez", "--accepted-statuses", "200-399,404"])
        else {
            panic!("expected HealthCheckCmd::Set");
        };
        assert_eq!(accepted_statuses, vec!["200-399", "404"]);
    }

    /// `sozu cluster health-check set` leaves the probe port unset by
    /// default, so the probe dials the data port, and takes `--port`.
    #[test]
    fn cluster_health_check_set_parses_probe_port() {
        use super::*;

        let port = |extra: &[&str]| -> Option<u32> {
            let mut argv = vec!["sozu", "cluster", "health-check", "set", "--id", "app"];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv)
                .expect("clap should accept the health-check flags")
                .cmd
            {
                SubCmd::Cluster {
                    cmd:
                        ClusterCmd::HealthCheck {
                            cmd: HealthCheckCmd::Set { port, .. },
                        },
                } => port,
                other => panic!("expected cluster health-check set, got {other:?}"),
            }
        };

        assert_eq!(port(&[]), None);
        assert_eq!(port(&["--mode", "tcp", "--port", "8081"]), Some(8081));
    }

    /// `sozu cluster health-check set` leaves the probe method unset by
    /// default, so that `--mode tcp` alone stays valid, and takes `--method`.
    #[test]
    fn cluster_health_check_set_parses_probe_method() {
        use super::*;

        let method = |extra: &[&str]| -> Option<Option<HealthCheckMethod>> {
            let mut argv = vec!["sozu", "cluster", "health-check", "set", "--id", "app"];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv).ok()?.cmd {
                SubCmd::Cluster {
                    cmd:
                        ClusterCmd::HealthCheck {
                            cmd: HealthCheckCmd::Set { method, .. },
                        },
                } => Some(method.map(HealthCheckMethod::from)),
                other => panic!("expected cluster health-check set, got {other:?}"),
            }
        };

        assert_eq!(method(&[]), Some(None));
        assert_eq!(
            method(&["--method", "GET"]),
            Some(Some(HealthCheckMethod::Get))
        );
        assert_eq!(
            method(&["--method", "HEAD"]),
            Some(Some(HealthCheckMethod::Head))
        );
        assert_eq!(method(&["--method", "POST"]), None, "refused by clap");
    }

    /// `sozu cluster add` leaves fail-open unset by default; `--no-fail-open`
    /// and `--fail-open` set it, and the last of the pair wins
    /// (sozu-proxy/sozu#1986).
    #[test]
    fn cluster_add_parses_the_fail_open_pair() {
        use super::*;

        let flags = |extra: &[&str]| -> (bool, bool) {
            let mut argv = vec![
                "sozu",
                "cluster",
                "add",
                "--id",
                "app",
                "--load-balancing-policy",
                "round_robin",
            ];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv)
                .expect("clap should accept the fail-open flags")
                .cmd
            {
                SubCmd::Cluster {
                    cmd:
                        ClusterCmd::Add {
                            fail_open,
                            no_fail_open,
                            ..
                        },
                } => (fail_open, no_fail_open),
                other => panic!("expected cluster add, got {other:?}"),
            }
        };

        assert_eq!(flags(&[]), (false, false), "unset by default");
        assert_eq!(flags(&["--no-fail-open"]), (false, true));
        assert_eq!(flags(&["--fail-open"]), (true, false));
        assert_eq!(
            flags(&["--fail-open", "--no-fail-open"]),
            (false, true),
            "the last flag of the pair wins"
        );
    }

    #[test]
    fn listener_https_update_parses_hsts_enabling_flags() {
        use super::*;

        let args = Args::try_parse_from([
            "sozu",
            "listener",
            "https",
            "update",
            "-a",
            "127.0.0.1:443",
            "--hsts-max-age",
            "31536000",
            "--hsts-include-subdomains",
            "--hsts-force-replace-backend",
        ])
        .expect("clap should accept --hsts-* on listener https update");

        let HttpsListenerCmd::Update {
            hsts_max_age,
            hsts_include_subdomains,
            hsts_preload,
            hsts_disabled,
            hsts_force_replace_backend,
            ..
        } = extract_https_update(args)
        else {
            panic!("expected HttpsListenerCmd::Update");
        };
        assert_eq!(hsts_max_age, Some(31_536_000));
        assert!(hsts_include_subdomains);
        assert!(!hsts_preload);
        assert!(!hsts_disabled);
        assert!(hsts_force_replace_backend);
    }

    #[test]
    fn listener_https_update_parses_hsts_disabled_alone() {
        use super::*;

        let args = Args::try_parse_from([
            "sozu",
            "listener",
            "https",
            "update",
            "-a",
            "127.0.0.1:443",
            "--hsts-disabled",
        ])
        .expect("clap should accept --hsts-disabled on listener https update");

        let HttpsListenerCmd::Update {
            hsts_disabled,
            hsts_max_age,
            hsts_include_subdomains,
            hsts_preload,
            hsts_force_replace_backend,
            ..
        } = extract_https_update(args)
        else {
            panic!("expected HttpsListenerCmd::Update");
        };
        assert!(hsts_disabled);
        assert_eq!(hsts_max_age, None);
        assert!(!hsts_include_subdomains);
        assert!(!hsts_preload);
        assert!(!hsts_force_replace_backend);
    }

    #[test]
    fn listener_https_update_no_hsts_flags_inherits_listener_default() {
        use super::*;

        // Sanity: the new flags are all optional and the existing
        // surface still parses with no `--hsts-*` argument at all.
        let args = Args::try_parse_from([
            "sozu",
            "listener",
            "https",
            "update",
            "-a",
            "127.0.0.1:443",
            "--front-timeout",
            "120",
        ])
        .expect("clap should accept the existing listener-update surface unchanged");

        let HttpsListenerCmd::Update {
            hsts_max_age,
            hsts_include_subdomains,
            hsts_preload,
            hsts_disabled,
            hsts_force_replace_backend,
            front_timeout,
            ..
        } = extract_https_update(args)
        else {
            panic!("expected HttpsListenerCmd::Update");
        };
        assert_eq!(hsts_max_age, None);
        assert!(!hsts_include_subdomains);
        assert!(!hsts_preload);
        assert!(!hsts_disabled);
        assert!(!hsts_force_replace_backend);
        assert_eq!(front_timeout, Some(120));
    }

    #[test]
    fn listener_https_update_hsts_disabled_conflicts_with_max_age() {
        use super::*;

        let err = Args::try_parse_from([
            "sozu",
            "listener",
            "https",
            "update",
            "-a",
            "127.0.0.1:443",
            "--hsts-disabled",
            "--hsts-max-age",
            "31536000",
        ])
        .expect_err("clap should reject --hsts-disabled with --hsts-max-age");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn listener_https_update_hsts_disabled_conflicts_with_force_replace_backend() {
        use super::*;

        let err = Args::try_parse_from([
            "sozu",
            "listener",
            "https",
            "update",
            "-a",
            "127.0.0.1:443",
            "--hsts-disabled",
            "--hsts-force-replace-backend",
        ])
        .expect_err("clap should reject --hsts-disabled with --hsts-force-replace-backend");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    // ── `--load-balancing-policy` help text vs. the parser ──
    // The flag's help is hand-written, while the values are consumed by
    // `FromStr for LoadBalancingAlgorithms` (`crates/command/src/request.rs`). The two
    // drifted at `7555d383`, which renamed the accepted `roundrobin` to
    // `round_robin` without sweeping this file, so the help went on naming two
    // spellings clap rejects outright and omitted four it accepts (issue #1429).
    // These guards derive the expected list from the proto enum itself rather
    // than restating it, so adding a variant to `command.proto` below
    // `LOAD_BALANCING_DISCRIMINANT_SCAN` fails here until the help names it. A
    // discriminant at or beyond that bound is the one case that escapes them
    // for a proto-declared variant. They see nothing else: what they compare is
    // the proto enum against the help, so a `FromStr` arm with no proto
    // counterpart — an alias such as `"rr" => RoundRobin` in
    // `crates/command/src/request.rs` — is invisible to both. It would be accepted on
    // the command line while the help never named it, which is this very bug
    // again. Do not add one without naming it in the help.

    /// Upper bound of the discriminant scan below. `LoadBalancingAlgorithms`
    /// declares 0..=5 today; the headroom covers future values, including ones
    /// added past a `reserved` gap.
    const LOAD_BALANCING_DISCRIMINANT_SCAN: i32 = 1024;

    /// Every `LoadBalancingAlgorithms` variant the protobuf schema declares with
    /// a discriminant below `LOAD_BALANCING_DISCRIMINANT_SCAN`.
    ///
    /// The scan deliberately does NOT stop at the first gap. `reserved 6;` next
    /// to `WEIGHTED = 7;` is the canonical protobuf idiom for retiring an enum
    /// value, and a scan that broke at the gap would never see `WEIGHTED`, so
    /// these guards would pass green while the help omitted an accepted value,
    /// precisely the drift they exist to catch.
    fn declared_load_balancing_algorithms() -> Vec<super::LoadBalancingAlgorithms> {
        let declared: Vec<super::LoadBalancingAlgorithms> = (0..LOAD_BALANCING_DISCRIMINANT_SCAN)
            .filter_map(|discriminant| super::LoadBalancingAlgorithms::try_from(discriminant).ok())
            .collect();
        assert!(
            !declared.is_empty(),
            "LoadBalancingAlgorithms declares no variant"
        );
        declared
    }

    /// The rendered help of `sozu cluster add --load-balancing-policy`.
    fn load_balancing_policy_help() -> String {
        use clap::CommandFactory;

        let command = super::Args::command();
        let cluster = command
            .find_subcommand("cluster")
            .expect("`cluster` subcommand");
        let add = cluster.find_subcommand("add").expect("`cluster add`");
        let arg = add
            .get_arguments()
            .find(|arg| arg.get_long() == Some("load-balancing-policy"))
            .expect("`--load-balancing-policy` argument");

        arg.get_help()
            .expect("`--load-balancing-policy` carries a help string")
            .to_string()
    }

    /// Every single-quoted token in `help`, in order.
    ///
    /// Pairs quotes positionally, so the help string must not contain a prose
    /// apostrophe (`the cluster's policy`) — that would shift every later
    /// token. An odd quote count is caught here; a balanced prose pair instead
    /// surfaces as a token the parser rejects, which fails the guard below
    /// rather than passing silently.
    fn quoted_tokens(help: &str) -> Vec<String> {
        assert_eq!(
            help.matches('\'').count() % 2,
            0,
            "`--load-balancing-policy` help has an unbalanced quote: {help}"
        );
        help.split('\'')
            .skip(1)
            .step_by(2)
            .map(ToOwned::to_owned)
            .collect()
    }

    #[test]
    fn load_balancing_policy_help_names_every_accepted_value() {
        use super::*;
        use std::str::FromStr;

        let help = load_balancing_policy_help();
        let quoted = quoted_tokens(&help);

        for algorithm in declared_load_balancing_algorithms() {
            // `FromStr` lowercases its input, so the protobuf name lowercased is
            // the canonical command-line spelling.
            let spelling = algorithm.as_str_name().to_lowercase();

            assert_eq!(
                LoadBalancingAlgorithms::from_str(&spelling).ok(),
                Some(algorithm),
                "`{spelling}` must round-trip through FromStr back to {algorithm:?}"
            );
            assert!(
                quoted.iter().any(|token| token == &spelling),
                "`--load-balancing-policy` help omits the accepted value `{spelling}`. help:\n{help}"
            );
        }
    }

    #[test]
    fn load_balancing_policy_help_names_no_rejected_value() {
        use super::*;
        use std::str::FromStr;

        let help = load_balancing_policy_help();

        for token in quoted_tokens(&help) {
            assert!(
                LoadBalancingAlgorithms::from_str(&token).is_ok(),
                "`--load-balancing-policy` help names `{token}`, which the parser rejects. help:\n{help}"
            );
        }
    }

    /// `sozu --version` says of each feature of `Cargo.toml` whether it is in the
    /// binary. `crates/bin/build.rs` has the list of those it names.
    #[test]
    fn the_version_names_every_cargo_feature() {
        let (_, section) = include_str!("../Cargo.toml")
            .split_once("\n[features]\n")
            .expect("the manifest has features");
        let features: Vec<&str> = section
            .lines()
            .take_while(|line| !line.starts_with('['))
            .filter_map(|line| line.split_once(" = ["))
            .map(|(name, _)| name)
            .filter(|name| *name != "default" && !name.starts_with('#'))
            .collect();
        assert!(features.contains(&"tui"), "{features:?}");

        let named: Vec<&str> = env!("SOZU_BUILD_FEATURES")
            .split(' ')
            .map(|flag| flag.trim_start_matches(['+', '-']))
            .collect();
        for feature in features {
            assert!(
                named.contains(&feature),
                "`{feature}` is not in the output of `sozu --version`: {named:?}"
            );
        }
    }

    /// `simd` in the features says what is in the binary, and the last line of
    /// `sozu --version` what this processor runs: the same package runs on
    /// processors with SSE4.2 and on others.
    ///
    /// TO SEE THIS RED: write `"scalar"` in place of `selected_scanner()` in
    /// `long_version`, on a processor with a vector scan. Measured on 2026-12-28:
    /// `left: Some("scalar")`, `right: Some("sse4.2")`.
    #[test]
    fn the_version_names_the_scanner_of_this_processor() {
        use super::{SCANNER_LABEL, long_version};

        let features = env!("SOZU_BUILD_FEATURES");
        let has_vector_scan = cfg!(any(
            target_arch = "x86_64",
            all(
                target_arch = "aarch64",
                target_feature = "neon",
                target_endian = "little"
            )
        ));
        let is_reported = features.split(' ').any(|flag| flag == "+simd");
        assert_eq!(is_reported, cfg!(feature = "simd") && has_vector_scan);

        #[cfg(target_arch = "x86_64")]
        let vector = std::is_x86_feature_detected!("sse4.2").then_some("sse4.2");
        #[cfg(not(target_arch = "x86_64"))]
        let vector = has_vector_scan.then_some("neon");

        let version = long_version(features);
        let lines: Vec<&str> = version.lines().collect();
        assert_eq!(lines.len(), 3, "{version}");
        assert_eq!(lines[1], features);
        let scanner = lines[2].strip_prefix(SCANNER_LABEL);
        if is_reported {
            assert_eq!(scanner, Some(vector.unwrap_or("scalar")));
        } else {
            // Another package of the same command may turn `kawa/simd` on.
            assert!(
                scanner == Some("scalar") || (scanner.is_some() && scanner == vector),
                "{version}"
            );
        }
    }

    /// `sozu backend add --max-connections` and `sozu cluster add
    /// --max-connections-per-backend` reach their parsed command, and both
    /// stay unset when not given, so a backend inherits the cluster default
    /// and a cluster stays unlimited (sozu-proxy/sozu#1984).
    #[test]
    fn backend_and_cluster_add_parse_their_connection_caps() {
        use clap::Parser;

        use super::*;

        let backend_cap = |extra: &[&str]| {
            let mut argv = vec![
                "sozu",
                "backend",
                "add",
                "--id",
                "app",
                "--backend-id",
                "app-0",
                "--address",
                "127.0.0.1:8080",
            ];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv).expect("backend add parses").cmd {
                SubCmd::Backend {
                    cmd:
                        BackendCmd::Add {
                            max_connections, ..
                        },
                } => max_connections,
                other => panic!("expected backend add, got {other:?}"),
            }
        };
        assert_eq!(backend_cap(&[]), None, "unset inherits the cluster default");
        assert_eq!(backend_cap(&["--max-connections", "0"]), Some(0));
        assert_eq!(backend_cap(&["--max-connections", "64"]), Some(64));
        assert!(
            Args::try_parse_from([
                "sozu",
                "backend",
                "add",
                "--id",
                "app",
                "--backend-id",
                "app-0",
                "--address",
                "127.0.0.1:8080",
                "--max-connections",
                "-1",
            ])
            .is_err(),
            "a negative cap must not parse"
        );

        let cluster_cap = |extra: &[&str]| {
            let mut argv = vec![
                "sozu",
                "cluster",
                "add",
                "--id",
                "app",
                "--load-balancing-policy",
                "round_robin",
            ];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv).expect("cluster add parses").cmd {
                SubCmd::Cluster {
                    cmd:
                        ClusterCmd::Add {
                            max_connections_per_backend,
                            ..
                        },
                } => max_connections_per_backend,
                other => panic!("expected cluster add, got {other:?}"),
            }
        };
        assert_eq!(
            cluster_cap(&[]),
            None,
            "unset leaves the backends unlimited"
        );
        assert_eq!(
            cluster_cap(&["--max-connections-per-backend", "32"]),
            Some(32)
        );
    }

    /// A connector or an exporter is a subcommand of the builds that have its
    /// feature, and of no other.
    #[test]
    fn a_service_exists_with_its_feature_only() {
        use clap::CommandFactory;

        let command = super::Args::command();
        for (group, services) in [
            (
                "connector",
                &[
                    ("acme", cfg!(feature = "connector-acme")),
                    (
                        "issuer",
                        cfg!(any(feature = "connector-admin", feature = "connector-http")),
                    ),
                    ("pki", cfg!(feature = "connector-pki")),
                    ("pulsar", cfg!(feature = "connector-pulsar")),
                    (
                        "token",
                        cfg!(any(feature = "connector-admin", feature = "connector-http")),
                    ),
                ][..],
            ),
            (
                "exporter",
                &[
                    ("pulsar", cfg!(feature = "exporter-pulsar")),
                    ("prometheus", cfg!(feature = "exporter-prometheus")),
                ],
            ),
        ] {
            let found = command.find_subcommand(group);

            assert_eq!(
                found.is_some(),
                services.iter().any(|(_, built)| *built),
                "`sozu {group}`"
            );
            for (name, built) in services {
                assert_eq!(
                    found.is_some_and(|group| group.find_subcommand(name).is_some()),
                    *built,
                    "`sozu {group} {name}`"
                );
            }
        }
    }

    /// `--config` is the file of Sōzu: the help of the exporter named it for
    /// the exporter's own.
    #[cfg(any(
        feature = "connector-acme",
        feature = "connector-pki",
        feature = "connector-pulsar",
        feature = "exporter-pulsar",
        feature = "exporter-prometheus"
    ))]
    #[test]
    fn the_help_of_a_service_names_the_option_of_its_file() {
        use clap::Parser;

        for (built, service, name, option) in [
            (
                cfg!(feature = "exporter-pulsar"),
                "exporter",
                "pulsar",
                "--exporter-config",
            ),
            (
                cfg!(feature = "exporter-prometheus"),
                "exporter",
                "prometheus",
                "--exporter-config",
            ),
            (
                cfg!(feature = "connector-pulsar"),
                "connector",
                "pulsar",
                "--connector-config",
            ),
            (
                cfg!(feature = "connector-pki"),
                "connector",
                "pki",
                "--connector-config",
            ),
            (
                cfg!(feature = "connector-acme"),
                "connector",
                "acme",
                "--connector-config",
            ),
        ] {
            if !built {
                continue;
            }
            let help = super::Args::try_parse_from(["sozu", service, name, "--help"])
                .expect_err("a help text")
                .to_string();

            assert!(help.contains(option), "got {help}");
            for note in ["the exporter's own `--config`", "clap"] {
                assert!(!help.contains(note), "got {help}");
            }
        }
    }
}

/// Exporters available in this build. One variant per `exporter-*` feature.
#[cfg(any(feature = "exporter-pulsar", feature = "exporter-prometheus"))]
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ExporterCmd {
    /// Read the dedicated events socket and publish every backend state
    /// change to a Pulsar topic.
    ///
    /// Needs `events_socket` set in the Sōzu configuration, which the global
    /// `-c` names. The file of `--exporter-config` (`-e`) says where to
    /// publish, in the same `[pulsar]` section as the one of
    /// `sozu-pulsar-connector`.
    #[cfg(feature = "exporter-pulsar")]
    #[clap(name = "pulsar", about = "publish backend events to a Pulsar topic")]
    Pulsar {
        /// Path to the exporter's configuration file: a `[pulsar]` section
        /// with `url`, `token` and `topic`, plus `[pulsar.retry]`, and
        /// optionally `[sentry]`.
        //
        // Deliberately NOT `--config`: `sozu` already has a global
        // `-c/--config` for its own configuration, typed as a `String`, and a
        // second `--config` of another type makes clap panic at access time
        // with "Mismatch between definition and access of `config`".
        //
        // The FIELD name matters as much as the flag: clap identifies an
        // argument by its field id, so a second field named `config` collides
        // with the global one whatever the flag is called.
        #[clap(short = 'e', long = "exporter-config")]
        exporter_config: PathBuf,
    },
    /// Serve the metrics of Sōzu over HTTP, on a `/metrics` route, for a
    /// Prometheus server to read.
    ///
    /// The global `-c` names the configuration of Sōzu, whose `log_target` and
    /// `log_level` this command follows. The file of `--exporter-config`
    /// (`-e`) names it too, in `[sozu] configuration`, to find the command
    /// socket.
    #[cfg(feature = "exporter-prometheus")]
    #[clap(
        name = "prometheus",
        about = "serve the metrics of Sōzu to a Prometheus server"
    )]
    Prometheus {
        /// Path to the exporter's configuration file. Omitted, the exporter
        /// searches the usual locations of `sozu-prometheus-connector`.
        //
        // The names of the option and of the field: see `Pulsar` above.
        #[clap(short = 'e', long = "exporter-config")]
        exporter_config: Option<PathBuf>,
    },
}

/// Connectors available in this build. One variant per `connector-*` feature, and the
/// tokens of the `http` and `admin` connectors, which are to come: their issuer, and
/// what their holders do with them.
#[cfg(any(
    feature = "connector-acme",
    feature = "connector-admin",
    feature = "connector-http",
    feature = "connector-pki",
    feature = "connector-pulsar"
))]
#[derive(Subcommand, PartialEq, Eq, Clone, Debug)]
pub enum ConnectorCmd {
    /// Consume a Pulsar topic and apply the requests it carries to Sōzu.
    ///
    /// The reverse direction to `sozu exporter pulsar`, which publishes
    /// Sōzu's own events to a topic.
    #[cfg(feature = "connector-pulsar")]
    #[clap(name = "pulsar", about = "apply requests from a Pulsar topic to Sōzu")]
    Pulsar {
        /// Path to the connector's configuration file. Omitted, the connector
        /// searches its usual locations, as the standalone binary does.
        //
        // Named `--connector-config`, not `--config`: clap identifies an
        // argument by its field id, and `sozu` already has a global
        // `-c/--config` of a different type.
        #[clap(short = 'n', long = "connector-config")]
        connector_config: Option<PathBuf>,
    },
    /// Watch a directory of certificates and load them into Sōzu.
    ///
    /// The global `-c` names the configuration of Sōzu, whose `log_target` and
    /// `log_level` this command follows. The file of `--connector-config`
    /// (`-n`) names it too, in `[sozu] configuration`, to find the command
    /// socket.
    #[cfg(feature = "connector-pki")]
    #[clap(name = "pki", about = "load the certificates of a directory into Sōzu")]
    Pki {
        /// Path to the connector's configuration file. Omitted, the connector
        /// searches its usual locations, as the standalone binary does.
        //
        // The names of the option and of the field: see `Pulsar` above.
        #[clap(short = 'n', long = "connector-config")]
        connector_config: Option<PathBuf>,
    },
    /// Obtain certificates from an ACME server, such as Let's Encrypt, renew
    /// them and load them into Sōzu.
    ///
    /// `-c` and `-n` are those of `sozu connector pki`.
    #[cfg(feature = "connector-acme")]
    #[clap(
        name = "acme",
        about = "obtain certificates from an ACME server and load them into Sōzu"
    )]
    Acme {
        /// Path to the connector's configuration file. Omitted, the connector
        /// searches its usual locations, as the standalone binary does.
        //
        // The names of the option and of the field: see `Pulsar` above.
        #[clap(short = 'n', long = "connector-config")]
        connector_config: Option<PathBuf>,
    },
    /// Sign the tokens and the certificates that the `http` and `admin`
    /// connectors accept, and revoke the tokens.
    ///
    /// The issuer alone holds the private root key. Run it on a machine, or at
    /// least under an account, that no connector uses. It reads no configuration
    /// of Sōzu, and runs where there is no Sōzu. The global `--json` prints its
    /// answers in JSON.
    #[cfg(any(feature = "connector-admin", feature = "connector-http"))]
    #[clap(
        name = "issuer",
        about = "sign the tokens and the certificates of the connectors, and revoke the tokens"
    )]
    Issuer(sozu_connector_issuer::cli::IssuerArgs),
    /// Read a token that the issuer signed, or make one that does less from the
    /// token of a client.
    ///
    /// The holder of a token can do it: it needs neither a key nor the issuer.
    /// It reads no configuration of Sōzu, and runs where there is no Sōzu. The
    /// global `--json` prints its answers in JSON.
    #[cfg(any(feature = "connector-admin", feature = "connector-http"))]
    #[clap(name = "token", about = "read a token, or make one that does less")]
    Token {
        #[clap(subcommand)]
        cmd: sozu_connector_issuer::cli::token::TokenCmd,
    },
}
