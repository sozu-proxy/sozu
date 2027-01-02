#![allow(clippy::result_large_err)]
#![allow(clippy::too_many_arguments)]

mod command;
mod request_builder;
#[cfg(feature = "tui")]
mod top;

use std::time::Duration;

use sozu_command_lib::{
    certificate::CertificateError,
    channel::{Channel, ChannelError},
    config::{ClusterConfig, Config, ConfigError, HttpFrontendConfig},
    logging::{
        LOGGER, LogError, check_target, eprint_line, setup_default_logging,
        setup_logging_with_config,
    },
    proto::{
        DisplayError,
        command::{RedirectPolicy, Request, Response, request::RequestType},
        display::format_request_type,
    },
    secret::HeaderValueReadError,
};
use sozu_lib::protocol::kawa_h1::answers::HttpAnswers;

use crate::{
    cli::{self, *},
    command::{LeftOut, Rehearsal, answer_pages, http_frontend, without_header_files},
    util::{UtilError, get_config_file_path},
};

#[derive(thiserror::Error, Debug)]
pub enum CtlError {
    #[error("failed to get config: {0}")]
    GetConfig(UtilError),
    /// `sozu exporter pulsar` without `events_socket` in the configuration:
    /// there is nothing for it to read.
    #[cfg(feature = "exporter-pulsar")]
    #[error(
        "events_socket is not set in the Sōzu configuration, so there is no events socket to export from"
    )]
    NoEventsSocket,
    #[cfg(feature = "exporter-pulsar")]
    #[error("failed to read the exporter configuration: {0}")]
    ExporterConfig(sozu_pulsar_connector::svc::config::Error),
    #[cfg(feature = "exporter-pulsar")]
    #[error("the pulsar exporter failed: {0}")]
    Exporter(sozu_pulsar_connector::exporter::Error),
    #[cfg(feature = "connector-pulsar")]
    #[error("the pulsar connector failed: {0}")]
    Connector(sozu_pulsar_connector::Error),
    #[cfg(feature = "connector-pki")]
    #[error("the pki connector failed: {0}")]
    PkiConnector(sozu_pki_connector::Error),
    #[cfg(feature = "connector-acme")]
    #[error("the acme connector failed: {0}")]
    AcmeConnector(sozu_acme_connector::Error),
    #[cfg(any(feature = "connector-admin", feature = "connector-http"))]
    #[error("{0}")]
    Issuer(sozu_connector_issuer::cli::Error),
    #[cfg(feature = "exporter-prometheus")]
    #[error("the prometheus exporter failed: {0}")]
    PrometheusExporter(sozu_prometheus_connector::Error),
    #[error("failed to load config: {0}")]
    LoadConfig(ConfigError),
    #[error("could not create channel to Sōzu. Are you sure the proxy is up?: {0}")]
    CreateChannel(ChannelError),
    #[error("failed to find the path of the command socket: {0}")]
    GetCommandSocketPath(ConfigError),
    #[error("failed to block channel to Sōzu: {0}")]
    BlockChannel(ChannelError),
    #[error("could not display response: {0}")]
    Display(DisplayError),
    #[error("could not write an event on the standard output: {0}")]
    WriteEvent(std::io::Error),
    #[error("could not read message on a blocking channel: {0}")]
    ReadBlocking(ChannelError),
    #[error("Request failed: {0}")]
    Failure(String),
    #[error("could not write request on channel: {0}")]
    WriteRequest(ChannelError),
    #[error("could not get certificate fingerprint")]
    GetFingerprint(CertificateError),
    #[error("could not decode fingerprint")]
    DecodeFingerprint(CertificateError),
    /// What was expected, and what is wrong with the arguments.
    #[error("expected {0}: {1}")]
    ArgsNeeded(String, String),
    #[error("please provide one of the two, {0} or {1}")]
    OneOfTwoNeeded(&'static str, &'static str),
    #[error("cluster {0:?} not found")]
    ClusterNotFound(String),
    #[error("could not load certificate")]
    LoadCertificate(CertificateError),
    #[error("wrong input to create listener")]
    CreateListener(ConfigError),
    #[error("wrong input to create frontend: {0}")]
    CreateFrontend(ConfigError),
    #[error("domain can not be empty")]
    NeedClusterDomain,
    #[error("wrong response from Sōzu: {0:?}")]
    WrongResponse(Response),
    #[error("could not setup the logger: {0}")]
    SetupLogging(LogError),
    /// Each of these pages is named on the standard error beforehand.
    #[error(
        "custom answer pages that do not compile: {0}. The proxy would start without the listeners and the clusters that carry them"
    )]
    AnswerPages(usize),
    /// So is each of these entries.
    #[error("entries that the proxy would leave out when it starts: {0}")]
    LeftOut(usize),
    #[error("could not read the password from standard input: {0}")]
    ReadPassword(std::io::Error),
    #[error("could not draw a Basic-auth salt: {0}")]
    DrawSalt(String),
    #[error("could not resolve path for {0} : {1}")]
    ResolvePath(String, std::io::Error),
    #[error(
        "the main process did not confirm support for protected health check headers: nothing was read or sent"
    )]
    ProtectedHealthCheckUnsupported,
    #[error("could not open the health check header file for `{name}`: {source}")]
    OpenHeaderFile {
        name: String,
        #[source]
        source: std::io::Error,
    },
    #[error("could not read the health check header value for `{name}`: {source}")]
    ReadHeaderValue {
        name: String,
        #[source]
        source: HeaderValueReadError,
    },
    #[cfg(feature = "tui")]
    #[error("failed to spawn thread `{label}`: {source}")]
    SpawnFailed {
        label: &'static str,
        #[source]
        source: std::io::Error,
    },
}

/// Read a password from `input`, dropping one trailing `\n` or `\r\n` so
/// `echo` and `printf %s` give the same entry, and render the salted
/// `authorized_hashes` entry of `username` for it under a fresh salt.
fn hash_password(username: &str, mut input: impl std::io::Read) -> Result<String, CtlError> {
    if !request_builder::looks_like_username(username) {
        return Err(CtlError::ArgsNeeded(
            "a username made of [A-Za-z0-9_-]".to_owned(),
            format!("got {username:?}"),
        ));
    }
    let mut password = Vec::new();
    input
        .read_to_end(&mut password)
        .map_err(CtlError::ReadPassword)?;
    if password.last() == Some(&b'\n') {
        password.pop();
        if password.last() == Some(&b'\r') {
            password.pop();
        }
    }
    if password.is_empty() {
        return Err(CtlError::ArgsNeeded(
            "a password on standard input".to_owned(),
            "got an empty one".to_owned(),
        ));
    }
    let entry = sozu_command_lib::basic_auth::hash_password(username, &password)
        .map_err(|error| CtlError::DrawSalt(error.to_string()));
    password.fill(0);
    entry
}

pub struct CommandManager {
    channel: Channel<Request, Response>,
    /// read timeout of a command's answer, `None` waits without a limit
    timeout: Option<Duration>,
    config: Config,
    /// wether to display the response in JSON
    json: bool,
}

pub fn ctl(args: cli::Args) -> Result<(), CtlError> {
    // `config hash-password` needs neither a configuration file nor the main
    // process: it only turns a password into an `authorized_hashes` entry.
    if let SubCmd::Config {
        cmd: ConfigCmd::HashPassword { username },
    } = &args.cmd
    {
        let entry = hash_password(username, std::io::stdin().lock())?;
        println!("{entry}");
        return Ok(());
    }

    // The issuer needs neither too, nor does the holder of a token: they are on machines that may
    // have no Sōzu.
    #[cfg(any(feature = "connector-admin", feature = "connector-http"))]
    if let SubCmd::Connector {
        cmd: cmd @ (cli::ConnectorCmd::Issuer(_) | cli::ConnectorCmd::Token { .. }),
    } = args.cmd
    {
        return run_connector(cmd, args.json);
    }

    let config_path = get_config_file_path(&args).map_err(CtlError::GetConfig)?;

    // `config check` validates the whole file, backend names included; any
    // other command only needs the settings, and must not depend on DNS.
    let config = match args.cmd {
        SubCmd::Config {
            cmd: ConfigCmd::Check,
        } => {
            let (config, warnings) = Config::check_from_path(config_path);
            // what the proxy logs at its start, on the standard error here:
            // the standard output holds the verdict
            for warning in &warnings {
                eprint_line(format_args!("warning: {warning}"));
            }
            config
        }
        _ => Config::load_from_path_for_control(config_path),
    }
    .map_err(CtlError::LoadConfig)?;

    match log_output(&args) {
        LogOutput::ConfiguredTargets => setup_logging_with_config(&config, "CTL"),
        LogOutput::StandardOutput => setup_client_logging(&config, "CTL"),
        LogOutput::Nowhere => Ok(()),
    }
    .map_err(CtlError::SetupLogging)?;

    // If the command is `config check` then exit because if we are here, the configuration is valid
    if let SubCmd::Config {
        cmd: ConfigCmd::Check,
    } = args.cmd
    {
        check_log_targets(&config).map_err(CtlError::SetupLogging)?;
        check_entries(&config)?;
        println!("Configuration file is valid");
        std::process::exit(0);
    }

    // A connector and an exporter must run WITHOUT the command socket of
    // `CommandManager::new`, which connects eagerly and would refuse to start
    // whenever the proxy is down. They are supposed to outlive that, and each
    // one has its own way to Sōzu: the Pulsar exporter waits for the dedicated
    // events socket and reconnects across a main upgrade, the others talk to
    // the command socket through a client of their own.
    #[cfg(any(
        feature = "connector-acme",
        feature = "connector-admin",
        feature = "connector-http",
        feature = "connector-pki",
        feature = "connector-pulsar"
    ))]
    if let SubCmd::Connector { cmd } = args.cmd {
        return run_connector(cmd, args.json);
    }

    // Matched here because the Pulsar exporter alone reads `config`.
    #[cfg(any(feature = "exporter-pulsar", feature = "exporter-prometheus"))]
    if let SubCmd::Exporter { cmd } = args.cmd {
        return match cmd {
            #[cfg(feature = "exporter-pulsar")]
            ExporterCmd::Pulsar { exporter_config } => {
                run_pulsar_exporter(&config, exporter_config)
            }
            #[cfg(feature = "exporter-prometheus")]
            ExporterCmd::Prometheus { exporter_config } => run_prometheus_exporter(exporter_config),
        };
    }

    // A `--header-file` the CLI can refuse by itself is refused before it
    // connects, opens that file or reads standard input.
    if let SubCmd::Cluster {
        cmd:
            ClusterCmd::HealthCheck {
                cmd: cmd @ HealthCheckCmd::Set { header_files, .. },
            },
    } = &args.cmd
        && !header_files.is_empty()
    {
        request_builder::check_health_check_set(cmd)?;
    }

    let timeout = read_timeout(args.timeout.unwrap_or(config.ctl_command_timeout));
    if !args.json {
        debug!("applying timeout {:?}", timeout);
    }

    let mut command_manager = CommandManager::new(config, timeout, args.json)?;

    command_manager.handle_command(args.cmd)
}

/// Start the logger of a command that connects to the proxy, asks and leaves:
/// on its standard output, at the level of the configuration.
///
/// `log_target` and `access_logs_target` say where the proxy writes, and such
/// a command does not open them. Opening a `file://` target creates the file
/// when it is missing and follows a symbolic link at its path, and a command
/// is typed by root most of the time, while the log directory may belong to
/// the account the proxy runs as. A command that opened the targets left
/// there a log file owned by root, which the proxy could not open for
/// writing, and created with root's rights the file a link of that account
/// pointed to.
pub(crate) fn setup_client_logging(config: &Config, tag: &str) -> Result<(), LogError> {
    setup_default_logging(config.log_colored, &config.log_level, tag)
}

/// What `config check` tells of the two log targets, which it does not open:
/// `check_target` (`crates/command/src/logging/logs.rs`) only reads them.
///
/// The outcome is the one the proxy has at its start. A `log_target` it
/// cannot use sends its logs to its standard output, with a line that says
/// so, and an `access_logs_target` it cannot use stops it.
fn check_log_targets(config: &Config) -> Result<(), LogError> {
    if let Err(error) = check_target(&config.log_target) {
        eprint_line(format_args!("{error}, defaulting to stdout"));
    }
    match &config.access_logs_target {
        Some(target) => check_target(target),
        None => Ok(()),
    }
}

/// What `config check` tells of the entries that the proxy would leave out.
///
/// The outcome is the one the proxy has at its start. It leaves out an entry
/// that it refuses and serves the others (`load_static_config` in
/// `crates/bin/src/command/requests.rs`), so the configuration is not valid: a
/// frontend that is not there may be the one that protects a path. Each entry
/// is named, with the reason, and so is every custom answer page that does not
/// compile. A frontend written twice, with the same settings, is named and the
/// configuration stays valid: the first one does all that the second one says.
/// So is a frontend whose `redirect_template` does not compile: it is served,
/// and answers the page every other redirect of its status gets.
///
/// A cluster with a health check header in a `value_file` yields no order, so
/// the entries are read without these references, as the proxy does.
fn check_entries(config: &Config) -> Result<(), CtlError> {
    // What a start logs of these entries is told below, on the standard error.
    LOGGER.with_borrow_mut(|logger| logger.set_directives(Vec::new()));

    let mut pages = 0;
    let mut left_out_for_a_page = 0;
    let mut left_out = 0;
    let mut start = Rehearsal::default();
    let orders: Vec<RequestType> = without_header_files(config, false)
        .generate_config_messages()
        .map_err(CtlError::LoadConfig)?
        .into_iter()
        .filter_map(|message| message.content.request_type)
        .collect();
    for (index, order) in orders.iter().enumerate() {
        let name = || entry_name(order, orders.get(index + 1));
        let pages_before = pages;
        for (status, page) in answer_pages(order) {
            if let Err((_, error)) = HttpAnswers::template(&status, &page) {
                eprint_line(format_args!(
                    "{}: answer page {status:?} does not compile: {error}",
                    name()
                ));
                pages += 1;
            }
        }
        match start.take(order.to_owned()) {
            Ok(()) => {}
            // Its page is the reason, and it was named.
            Err(_) if pages > pages_before => {
                left_out_for_a_page += 1;
                left_out += 1;
            }
            Err(LeftOut::Taken { by, same: true }) => eprint_line(format_args!(
                "warning: {}: cluster {by} already has this route with the same settings, this one does nothing",
                name()
            )),
            Err(LeftOut::Taken { by, same: false }) => {
                eprint_line(format_args!(
                    "{}: cluster {by} already has this route",
                    name()
                ));
                left_out += 1;
            }
            Err(LeftOut::Refused(reason)) => {
                eprint_line(format_args!("{}: {reason}", name()));
                left_out += 1;
            }
        }
    }

    let mut clusters: Vec<_> = config.clusters.iter().collect();
    clusters.sort_unstable_by_key(|(cluster_id, _)| *cluster_id);
    for (cluster_id, cluster) in clusters {
        let ClusterConfig::Http(cluster) = cluster else {
            continue;
        };
        for frontend in &cluster.frontends {
            if let Some((status, page)) = redirect_page(frontend)
                && let Err((_, error)) = HttpAnswers::template(status, page)
            {
                eprint_line(format_args!(
                    "frontend {cluster_id}/{} ({}): redirect_template does not compile: {error}, defaulting to the usual {status} page",
                    frontend.hostname, frontend.path,
                ));
            }
        }
    }

    match left_out {
        0 => Ok(()),
        _ if left_out == left_out_for_a_page => Err(CtlError::AnswerPages(pages)),
        _ => Err(CtlError::LeftOut(left_out)),
    }
}

/// How `config check` names an entry of the file: its kind, its cluster and its
/// address. `next` is the order that follows it: a certificate comes right
/// before the frontend that it is for.
fn entry_name(order: &RequestType, next: Option<&RequestType>) -> String {
    if let Some((_, front)) = http_frontend(order) {
        let method = match &front.method {
            Some(method) => format!("{method}, "),
            None => String::new(),
        };
        let clusters: Vec<&str> = front.clusters().collect();
        return format!(
            "frontend {}/{} ({method}{}) on {}",
            clusters.join(","),
            front.hostname,
            front.path,
            front.address,
        );
    }
    match order {
        RequestType::AddHttpListener(listener) => format!("HTTP listener {}", listener.address),
        RequestType::AddHttpsListener(listener)
        | RequestType::AddHttpsListenerWithClientAuth(listener) => {
            format!("HTTPS listener {}", listener.address)
        }
        RequestType::AddTcpListener(listener) => format!("TCP listener {}", listener.address),
        RequestType::AddUdpListener(listener) => format!("UDP listener {}", listener.address),
        RequestType::AddCluster(cluster) | RequestType::AddClusterWithRequestLatency(cluster) => {
            format!("cluster {}", cluster.cluster_id)
        }
        RequestType::AddTcpFrontend(front) => {
            format!("TCP frontend {} on {}", front.cluster_id, front.address)
        }
        RequestType::AddUdpFrontend(front) => {
            format!("UDP frontend {} on {}", front.cluster_id, front.address)
        }
        RequestType::AddBackend(backend) | RequestType::AddUnixBackend(backend) => format!(
            "backend {} of cluster {} at {}",
            backend.backend_id, backend.cluster_id, backend.address
        ),
        RequestType::AddCertificate(certificate) => match next {
            Some(next) if http_frontend(next).is_some() => {
                format!("certificate of {}", entry_name(next, None))
            }
            _ => format!("certificate on {}", certificate.address),
        },
        other => format_request_type(other).to_owned(),
    }
}

/// The page a frontend redirects with, when it brings its own, and the status
/// it answers it with. A policy that does not redirect never reads the
/// template, and an empty template is none.
fn redirect_page(frontend: &HttpFrontendConfig) -> Option<(&'static str, &str)> {
    let status = match frontend.redirect? {
        RedirectPolicy::Permanent => "301",
        RedirectPolicy::Found => "302",
        RedirectPolicy::SeeOther => "303",
        RedirectPolicy::TemporaryRedirect => "307",
        RedirectPolicy::PermanentRedirect => "308",
        RedirectPolicy::Forward
        | RedirectPolicy::Unauthorized
        | RedirectPolicy::SilentClose
        | RedirectPolicy::Answer => return None,
    };
    let page = frontend.redirect_template.as_deref()?;
    (!page.is_empty()).then_some((status, page))
}

/// True for the subcommands that run as a service of their own, for as long
/// as the proxy does. They keep the log targets of the configuration.
fn runs_as_a_service(command: &SubCmd) -> bool {
    match command {
        #[cfg(any(
            feature = "connector-acme",
            feature = "connector-admin",
            feature = "connector-http",
            feature = "connector-pki",
            feature = "connector-pulsar"
        ))]
        SubCmd::Connector { .. } => true,
        #[cfg(any(feature = "exporter-pulsar", feature = "exporter-prometheus"))]
        SubCmd::Exporter { .. } => true,
        _ => false,
    }
}

/// Where a command writes its log lines.
#[derive(Debug, PartialEq)]
enum LogOutput {
    /// `log_target` and `access_logs_target`, as the proxy.
    ConfiguredTargets,
    StandardOutput,
    Nowhere,
}

fn log_output(args: &cli::Args) -> LogOutput {
    if runs_as_a_service(&args.cmd) {
        // Whether `--json` is given or not: it has no answer to print, and its
        // log is all that it says.
        LogOutput::ConfiguredTargets
    } else if args.json {
        // Nothing but the answer goes to the standard output.
        LogOutput::Nowhere
    } else {
        LogOutput::StandardOutput
    }
}

/// The read timeout of a command, from `--timeout` or `ctl_command_timeout`
/// in milliseconds, where `0` disables the timeout.
fn read_timeout(millis: u64) -> Option<Duration> {
    (millis != 0).then(|| Duration::from_millis(millis))
}

impl CommandManager {
    pub fn new(config: Config, timeout: Option<Duration>, json: bool) -> Result<Self, CtlError> {
        Ok(Self {
            channel: create_channel(&config)?,
            timeout,
            config,
            json,
        })
    }

    pub fn handle_command(&mut self, command: SubCmd) -> Result<(), CtlError> {
        debug!("Executing command {:?}", command);
        match command {
            SubCmd::Shutdown { hard } => {
                if hard {
                    self.hard_stop()
                } else {
                    self.soft_stop()
                }
            }
            SubCmd::Upgrade { worker } => match worker {
                None => self.upgrade_main(),
                Some(worker_id) => self.upgrade_worker(worker_id),
            },
            SubCmd::Status => self.status(),
            SubCmd::Metrics { cmd } => match cmd {
                MetricsCmd::Get {
                    list,
                    refresh,
                    names,
                    clusters,
                    backends,
                    no_clusters,
                    workers,
                } => self.get_metrics(
                    list,
                    refresh,
                    names,
                    clusters,
                    backends,
                    no_clusters,
                    workers,
                ),
                _ => self.configure_metrics(cmd),
            },
            SubCmd::Logging { filter } => self.logging_filter(filter),
            SubCmd::State { cmd } => match cmd {
                StateCmd::Save { file } => self.save_state(file),
                StateCmd::Load { file } => self.load_state(file),
                StateCmd::Stats => self.count_requests(),
            },
            SubCmd::Reload { file } => self.reload_configuration(file),
            SubCmd::Cluster { cmd } => self.cluster_command(cmd),
            SubCmd::Backend { cmd } => self.backend_command(cmd),
            SubCmd::Frontend { cmd } => match cmd {
                FrontendCmd::Http { cmd } => self.http_frontend_command(cmd),
                FrontendCmd::Https { cmd } => self.https_frontend_command(cmd),
                FrontendCmd::Tcp { cmd } => self.tcp_frontend_command(cmd),
                FrontendCmd::Udp { cmd } => self.udp_frontend_command(cmd),
                FrontendCmd::List {
                    http,
                    https,
                    tcp,
                    domain,
                    cluster_id,
                } => self.list_frontends(http, https, tcp, domain, cluster_id),
            },
            SubCmd::Listener { cmd } => match cmd {
                ListenerCmd::Http { cmd } => self.http_listener_command(cmd),
                ListenerCmd::Https { cmd } => self.https_listener_command(cmd),
                ListenerCmd::Tcp { cmd } => self.tcp_listener_command(cmd),
                ListenerCmd::Udp { cmd } => self.udp_listener_command(cmd),
                ListenerCmd::List => self.list_listeners(),
            },
            SubCmd::Certificate { cmd } => match cmd {
                CertificateCmd::Add {
                    certificate,
                    chain,
                    key,
                    address,
                    tls_versions,
                } => self.add_certificate(address.into(), &certificate, &chain, &key, tls_versions),
                CertificateCmd::Remove {
                    certificate,
                    address,
                    fingerprint,
                } => self.remove_certificate(
                    address.into(),
                    certificate.as_deref(),
                    fingerprint.as_deref(),
                ),
                CertificateCmd::Replace {
                    certificate,
                    chain,
                    key,
                    old_certificate,
                    address,
                    old_fingerprint,
                    tls_versions,
                } => self.replace_certificate(
                    address.into(),
                    &certificate,
                    &chain,
                    &key,
                    old_certificate.as_deref(),
                    old_fingerprint.as_deref(),
                    tls_versions,
                ),
                CertificateCmd::List {
                    fingerprint,
                    domain,
                    query_workers,
                } => self.query_certificates(fingerprint, domain, query_workers),
            },
            SubCmd::Config { cmd: _ } => Ok(()), // noop, handled at the beginning of the method
            SubCmd::Events => self.events(),
            SubCmd::ConnectionLimit { cmd } => self.connection_limit_command(cmd),
            SubCmd::SubnetConnectionLimit { cmd } => self.subnet_connection_limit_command(cmd),
            SubCmd::ConnectionAttempts { cmd } => self.connection_attempts_command(cmd),
            #[cfg(feature = "tui")]
            SubCmd::Top {
                refresh_ms,
                no_mouse,
                skin,
                detail,
                lease_ttl_seconds,
                snapshot,
                tick_once,
                glyphs,
            } => self.run_top(top::TopArgs {
                refresh_ms,
                no_mouse,
                skin,
                detail,
                lease_ttl_seconds,
                snapshot,
                tick_once,
                glyphs,
            }),
            rest => {
                panic!("that command should have been handled earlier: {rest:x?}")
            }
        }
    }
}

/// creates a blocking channel
pub fn create_channel(config: &Config) -> Result<Channel<Request, Response>, CtlError> {
    let command_socket_path = &config
        .command_socket_path()
        .map_err(CtlError::GetCommandSocketPath)?;

    let mut channel = Channel::from_path(
        command_socket_path,
        config.command_buffer_size,
        config.max_command_buffer_size,
    )
    .map_err(CtlError::CreateChannel)?;

    channel.blocking().map_err(CtlError::BlockChannel)?;
    Ok(channel)
}

#[cfg(any(
    feature = "connector-acme",
    feature = "connector-admin",
    feature = "connector-http",
    feature = "connector-pki",
    feature = "connector-pulsar"
))]
/// Run a companion connector in the foreground, until it is interrupted or, for
/// the commands on tokens, until they have answered.
///
/// As for the exporter, `crates/bin/` only parses arguments: the connector crate owns
/// its tokio runtime behind a blocking entry point, so the
/// no-`async fn`-in-`crates/bin/` rule holds.
fn run_connector(
    cmd: cli::ConnectorCmd,
    // The commands on tokens alone have an answer to print.
    #[cfg_attr(
        not(any(feature = "connector-admin", feature = "connector-http")),
        expect(unused_variables)
    )]
    json: bool,
) -> Result<(), CtlError> {
    match cmd {
        #[cfg(feature = "connector-pulsar")]
        cli::ConnectorCmd::Pulsar { connector_config } => {
            use sozu_pulsar_connector::svc::logging::Output;

            sozu_pulsar_connector::run(connector_config, Output::Host).map_err(CtlError::Connector)
        }
        #[cfg(feature = "connector-pki")]
        cli::ConnectorCmd::Pki { connector_config } => {
            use sozu_pki_connector::svc::logging::Output;

            sozu_pki_connector::run(connector_config, Output::Host).map_err(CtlError::PkiConnector)
        }
        #[cfg(feature = "connector-acme")]
        cli::ConnectorCmd::Acme { connector_config } => {
            use sozu_acme_connector::svc::logging::Output;

            sozu_acme_connector::run(connector_config, Output::Host)
                .map_err(CtlError::AcmeConnector)
        }
        #[cfg(any(feature = "connector-admin", feature = "connector-http"))]
        cli::ConnectorCmd::Issuer(issuer) => {
            sozu_connector_issuer::cli::run(issuer, json).map_err(CtlError::Issuer)
        }
        #[cfg(any(feature = "connector-admin", feature = "connector-http"))]
        cli::ConnectorCmd::Token { cmd } => {
            sozu_connector_issuer::cli::token::run(cmd, json).map_err(CtlError::Issuer)
        }
    }
}

#[cfg(feature = "exporter-pulsar")]
/// Run the Pulsar exporter in the foreground until it is interrupted.
///
/// `crates/bin/` only resolves configuration and calls a blocking entry point:
/// every `async fn` lives in `sozu-pulsar-connector`, which owns its tokio
/// runtime, so the no-`async fn`-in-`crates/bin/` rule is not bent here.
fn run_pulsar_exporter(
    config: &Config,
    exporter_config: std::path::PathBuf,
) -> Result<(), CtlError> {
    sozu_pulsar_connector::exporter::run(exporter_configuration(config, exporter_config)?)
        .map_err(CtlError::Exporter)
}

#[cfg(feature = "exporter-prometheus")]
/// Run the Prometheus exporter in the foreground until it is interrupted, as a
/// connector.
fn run_prometheus_exporter(exporter_config: Option<std::path::PathBuf>) -> Result<(), CtlError> {
    use sozu_prometheus_connector::svc::logging::Output;

    sozu_prometheus_connector::run(exporter_config, Output::Host)
        .map_err(CtlError::PrometheusExporter)
}

#[cfg(feature = "exporter-pulsar")]
/// What the exporter needs: the events socket of Sōzu's own configuration, the
/// same `-c` every other subcommand reads, and all that the exporter's file says.
fn exporter_configuration(
    config: &Config,
    exporter_config: std::path::PathBuf,
) -> Result<sozu_pulsar_connector::exporter::ExporterConfiguration, CtlError> {
    use sozu_pulsar_connector::{exporter::ExporterConfiguration, svc::config::ExporterFileConfig};

    let events_socket = config
        .events_socket_path()
        .map_err(CtlError::LoadConfig)?
        .ok_or(CtlError::NoEventsSocket)?;

    // Every section is named, so that a new one cannot be read and forgotten.
    let ExporterFileConfig { pulsar, sentry } =
        ExporterFileConfig::try_from(exporter_config).map_err(CtlError::ExporterConfig)?;

    Ok(ExporterConfiguration {
        events_socket: std::path::PathBuf::from(events_socket),
        // Recognisable broker-side across a restart, and distinct
        // per host when several export the same topic.
        producer_name: format!(
            "sozu-exporter-{}",
            hostname::get()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "unknown".to_owned())
        ),
        pulsar,
        sentry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_timeout_disables_the_read_timeout() {
        assert_eq!(read_timeout(0), None);
    }

    #[test]
    fn non_zero_timeout_bounds_the_read() {
        assert_eq!(read_timeout(1_000), Some(Duration::from_secs(1)));
    }

    fn args(line: &str) -> cli::Args {
        use clap::Parser;

        cli::Args::try_parse_from(line.split(' ')).expect("a command that exists")
    }

    #[test]
    fn the_log_of_a_command_leaves_a_json_answer_alone() {
        assert_eq!(log_output(&args("sozu status")), LogOutput::StandardOutput);
        assert_eq!(log_output(&args("sozu --json status")), LogOutput::Nowhere);
    }

    /// A service has no answer to print, and its log is all that it says.
    #[cfg(any(
        feature = "connector-acme",
        feature = "connector-pki",
        feature = "connector-pulsar",
        feature = "exporter-pulsar",
        feature = "exporter-prometheus"
    ))]
    #[test]
    fn a_service_logs_to_the_configured_targets_even_with_json() {
        for (built, line) in [
            (cfg!(feature = "connector-pulsar"), "sozu connector pulsar"),
            (
                cfg!(feature = "connector-pulsar"),
                "sozu --json connector pulsar",
            ),
            (cfg!(feature = "connector-pki"), "sozu connector pki"),
            (cfg!(feature = "connector-pki"), "sozu --json connector pki"),
            (cfg!(feature = "connector-acme"), "sozu connector acme"),
            (
                cfg!(feature = "connector-acme"),
                "sozu --json connector acme",
            ),
            (
                cfg!(feature = "exporter-pulsar"),
                "sozu exporter pulsar --exporter-config exporter.toml",
            ),
            (
                cfg!(feature = "exporter-pulsar"),
                "sozu --json exporter pulsar --exporter-config exporter.toml",
            ),
            (
                cfg!(feature = "exporter-prometheus"),
                "sozu exporter prometheus",
            ),
            (
                cfg!(feature = "exporter-prometheus"),
                "sozu --json exporter prometheus",
            ),
        ] {
            if !built {
                continue;
            }
            assert_eq!(
                log_output(&args(line)),
                LogOutput::ConfiguredTargets,
                "{line}"
            );
        }
    }

    /// `[sentry]` was read and dropped: nothing reached Sentry, without a word.
    #[cfg(feature = "exporter-pulsar")]
    #[test]
    fn the_exporter_gets_every_section_of_its_file() {
        let directory = tempfile::tempdir().expect("a directory");
        let file = directory.path().join("exporter.toml");
        std::fs::write(
            &file,
            r#"
                [pulsar]
                url = "pulsar://localhost:6650"
                token = "token"
                topic = "persistent://tenant/namespace/events"

                [pulsar.retry]
                timeout = 30000
                keep-alive = 600000
                min-backoff-duration = 100
                max-backoff-duration = 600000
                max-retries = 15

                [sentry]
                dsn = "https://key@sentry.example.com/1"
                environment = "production"
            "#,
        )
        .expect("to write the file");
        let config = Config {
            config_path: directory
                .path()
                .join("sozu.toml")
                .to_string_lossy()
                .into_owned(),
            events_socket: Some("./events.sock".to_owned()),
            ..Config::default()
        };

        let exporter = exporter_configuration(&config, file.to_owned()).expect("a valid file");

        assert_eq!(
            exporter.sentry.expect("the [sentry] section").dsn,
            "https://key@sentry.example.com/1"
        );
        assert_eq!(
            exporter.pulsar.topic,
            "persistent://tenant/namespace/events"
        );
        assert!(
            exporter.events_socket.ends_with("events.sock"),
            "got {:?}",
            exporter.events_socket
        );

        let refused = exporter_configuration(&Config::default(), file);
        assert!(
            matches!(refused, Err(CtlError::NoEventsSocket)),
            "an exporter has nothing to read without it, got {refused:?}"
        );
    }

    /// The template of a frontend counts for the policies that redirect, each
    /// with its own status, and for no other.
    #[test]
    fn a_redirect_page_has_the_status_of_its_policy() {
        use sozu_command_lib::proto::command::{PathRule, RulePosition};

        let status = |redirect: Option<RedirectPolicy>, template: Option<&str>| {
            let frontend = HttpFrontendConfig {
                address: ([127, 0, 0, 1], 8080).into(),
                hostname: "moved.test".to_owned(),
                path: PathRule::prefix("/"),
                method: None,
                certificate: None,
                key: None,
                certificate_chain: None,
                tls_versions: Vec::new(),
                position: RulePosition::Tree,
                tags: None,
                redirect,
                redirect_scheme: None,
                redirect_template: template.map(ToOwned::to_owned),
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
            redirect_page(&frontend).map(|(status, page)| (status, page.to_owned()))
        };
        let page = || "a page".to_owned();

        for (policy, expected) in [
            (RedirectPolicy::Permanent, Some(("301", page()))),
            (RedirectPolicy::Found, Some(("302", page()))),
            (RedirectPolicy::SeeOther, Some(("303", page()))),
            (RedirectPolicy::TemporaryRedirect, Some(("307", page()))),
            (RedirectPolicy::PermanentRedirect, Some(("308", page()))),
            (RedirectPolicy::Forward, None),
            (RedirectPolicy::Unauthorized, None),
            (RedirectPolicy::SilentClose, None),
            (RedirectPolicy::Answer, None),
        ] {
            assert_eq!(
                status(Some(policy), Some("a page")),
                expected,
                "{policy:?} with a template"
            );
            assert_eq!(status(Some(policy), Some("")), None, "{policy:?}, empty");
            assert_eq!(status(Some(policy), None), None, "{policy:?} without one");
        }
        assert_eq!(status(None, Some("a page")), None, "no policy forwards");
    }

    fn verifies(entry: &str, username: &str, password: &[u8]) -> bool {
        use sozu_command_lib::basic_auth::{
            AuthorizedHash, parse_authorized_hash, password_digest, salted_mac,
        };
        matches!(
            parse_authorized_hash(entry),
            Some(AuthorizedHash::Salted { username: u, salt, mac })
                if u == username && salted_mac(&salt, &password_digest(password)) == mac
        )
    }

    #[test]
    fn hash_password_drops_one_trailing_newline() {
        for input in [&b"secret"[..], b"secret\n", b"secret\r\n"] {
            let entry = hash_password("admin", input).expect("an entry");
            assert!(verifies(&entry, "admin", b"secret"), "{input:?} -> {entry}");
        }
        let entry = hash_password("admin", &b"secret\n\n"[..]).expect("an entry");
        assert!(verifies(&entry, "admin", b"secret\n"));
    }

    #[test]
    fn hash_password_refuses_an_empty_password_or_a_bad_username() {
        assert!(hash_password("admin", &b"\n"[..]).is_err());
        assert!(hash_password("ad:min", &b"secret"[..]).is_err());
        assert!(hash_password("", &b"secret"[..]).is_err());
    }
}
