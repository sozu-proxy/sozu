use std::{
    collections::BTreeMap,
    fs::File,
    io::Read as IoRead,
    os::fd::AsFd,
    path::{Path, PathBuf},
};

use sozu_command_lib::basic_auth::parse_authorized_hash;
use sozu_command_lib::{
    certificate::{
        decode_fingerprint, get_fingerprint_from_certificate_path, load_full_certificate,
    },
    config::{
        DEFAULT_BACKEND_WEIGHT, ForwardedHeadersMode, HEALTH_CHECK_MAX_HEADER_BYTES,
        HealthCheckTlsOptions, ListenerBuilder, health_check_tls_notice, parse_http_status_range,
        parse_redirect_policy, parse_redirect_scheme, read_health_check_ca_file,
        validate_health_check_config, validate_health_check_header_values,
    },
    logging::eprint_line,
    proto::command::{
        ActivateListener, AddBackend, AddCertificate, AlpnProtocols, CloseSessions, Cluster,
        CountRequests, CustomHttpAnswers, DeactivateListener, ForwardedHeaders, FrontendFilters,
        HardStop, HealthCheckConfig, HealthCheckHeader, HealthCheckHeaderValue, HealthCheckMethod,
        HealthCheckMode, ListListeners, ListedFrontends, ListenerType, LoadBalancingParams,
        MetricsConfiguration, ObserveMode, OnError, PathRule, ProxyProtocolConfig,
        ProxyProtocolTrustedSources, QueryCertificatesFilters, QueryClusterByDomain,
        QueryClustersHashes, QueryHealthChecks, QueryMaxConnectionsPerIp,
        QueryMaxConnectionsPerSubnet, RemoveBackend, RemoveCertificate, RemoveListener,
        ReplaceCertificate, ReplaceHttpFrontend, RequestHttpFrontend, RequestTcpFrontend,
        RequestUdpFrontend, ResponseContent, RulePosition, SetHealthCheck, SetProtectedHealthCheck,
        ShardMode, SocketAddress, SoftStop, Status, SubscribeEvents, TlsVersion,
        UpdateHttpListenerConfig, UpdateHttpsListenerConfig, UpdateTcpListenerConfig,
        UpdateUdpListenerConfig, request::RequestType, response_content::ContentType,
    },
    proto::display::print_json_response,
    secret::read_header_value,
    tags::{ClusterTags, fold_listed_frontends},
};

use super::CtlError;
use crate::{
    cli::{
        BackendCmd, ClusterCmd, ClusterConnectionAttemptsCmd, ClusterH2Cmd, ConnectionAttemptsCmd,
        ConnectionLimitCmd, ForwardedHeadersArg, HealthCheckCmd, HttpFrontendArgs, HttpFrontendCmd,
        HttpListenerCmd, HttpsListenerCmd, MetricsCmd, RulePositionArg, SubnetConnectionLimitCmd,
        TcpFrontendCmd, TcpListenerCmd, UdpFrontendCmd, UdpListenerCmd,
    },
    ctl::CommandManager,
};

/// The order of a `sozu backend` command.
fn backend_order(cmd: BackendCmd) -> RequestType {
    match cmd {
        BackendCmd::Add {
            id,
            backend_id,
            address,
            sticky_id,
            backup,
            unix_path,
            max_connections,
            weight,
        } => RequestType::add_backend(AddBackend {
            cluster_id: id,
            address: address.into(),
            backend_id,
            // Spelled out when it is the default, as for a backend of the
            // configuration file: the two are then one and the same backend.
            load_balancing_parameters: Some(LoadBalancingParams {
                weight: weight.unwrap_or(DEFAULT_BACKEND_WEIGHT).into(),
            }),
            sticky_id,
            backup,
            unix_path,
            max_connections,
        }),
        BackendCmd::Remove {
            id,
            backend_id,
            address,
        } => RequestType::RemoveBackend(RemoveBackend {
            cluster_id: id,
            address: address.into(),
            backend_id,
        }),
    }
}

/// Where the value of one `--header-file NAME=PATH` is read from.
enum HeaderSource {
    Stdin,
    Path(PathBuf),
}

/// What `health-check set` asks for. The configuration names its headers in
/// declared order and carries no fingerprint, which the main process computes;
/// `header_files` holds the source of each value, in the same order.
struct HealthCheckSet {
    cluster_id: String,
    config: HealthCheckConfig,
    header_files: Vec<(String, HeaderSource)>,
}

impl TryFrom<HealthCheckCmd> for HealthCheckSet {
    type Error = CtlError;

    /// Validate every part of a `health-check set` the CLI can judge alone,
    /// before any header file is opened, standard input read, or request sent.
    /// The `--ca-file`, which holds no secret, is read here. The diagnostics
    /// never echo a specification, which may hold a path typed as a name.
    fn try_from(cmd: HealthCheckCmd) -> Result<Self, CtlError> {
        let HealthCheckCmd::Set {
            id,
            mode,
            uri,
            interval,
            timeout,
            healthy_threshold,
            unhealthy_threshold,
            expected_status,
            accepted_statuses,
            port,
            method,
            header_files,
            tls,
            sni,
            ca_file,
            verify,
            alpn,
        } = cmd
        else {
            return Err(CtlError::Failure(
                "only `health-check set` carries a configuration".to_owned(),
            ));
        };
        let accepted_statuses = accepted_statuses
            .iter()
            .map(|spec| parse_http_status_range(spec))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|reason| CtlError::Failure(reason.to_owned()))?;
        let header_files = header_files
            .iter()
            .map(|spec| parse_header_file(spec))
            .collect::<Result<Vec<_>, _>>()?;
        let mut config = HealthCheckConfig {
            uri,
            interval,
            timeout,
            healthy_threshold,
            unhealthy_threshold,
            expected_status,
            mode: HealthCheckMode::from(mode) as i32,
            accepted_statuses,
            port,
            headers: header_files
                .iter()
                .map(|(name, _)| HealthCheckHeader {
                    name: name.to_owned(),
                    fingerprint: String::new(),
                })
                .collect(),
            method: method.map(|method| HealthCheckMethod::from(method) as i32),
            tls: None,
            alpn: None,
        };
        let options = HealthCheckTlsOptions {
            tls,
            sni,
            ca_certificates: ca_file.as_deref().map(read_ca_file).transpose()?,
            verify: verify.map(Into::into),
            alpn: alpn.map(Into::into),
        };
        options
            .apply_to(&mut config)
            .and_then(|()| validate_health_check_config(&config))
            .map_err(|reason| CtlError::Failure(reason.to_owned()))?;
        let from_stdin = header_files
            .iter()
            .filter(|(_, source)| matches!(source, HeaderSource::Stdin))
            .count();
        if from_stdin > 1 {
            return Err(CtlError::Failure(
                "standard input can be the source of one header only: give `-` once".to_owned(),
            ));
        }
        Ok(Self {
            cluster_id: id,
            config,
            header_files,
        })
    }
}

/// Read the authorities of `--ca-file`. A diagnostic never quotes the contents: the
/// file may be a private key given by mistake.
fn read_ca_file(path: &Path) -> Result<String, CtlError> {
    read_health_check_ca_file(path)
        .map_err(|error| CtlError::Failure(format!("could not read --ca-file: {error}")))
}

/// Split a `--header-file NAME=PATH` at its first `=`, which a header name
/// cannot contain. The name is validated with the whole configuration.
fn parse_header_file(spec: &str) -> Result<(String, HeaderSource), CtlError> {
    match spec.split_once('=') {
        Some((name, path)) if !path.is_empty() => {
            let source = if path == "-" {
                HeaderSource::Stdin
            } else {
                HeaderSource::Path(PathBuf::from(path))
            };
            Ok((name.to_owned(), source))
        }
        _ => Err(CtlError::Failure(
            "--header-file expects NAME=PATH: a header name and the file holding its value"
                .to_owned(),
        )),
    }
}

/// Refuse, before the CLI connects, a `health-check set --header-file` that
/// the main process is not needed to judge.
pub(super) fn check_health_check_set(cmd: &HealthCheckCmd) -> Result<(), CtlError> {
    HealthCheckSet::try_from(cmd.to_owned()).map(|_| ())
}

/// Read every header value, in declared order, from its file or from standard
/// input. The bytes are kept exactly but for one final line ending, and only
/// the protected reader holds them: no diagnostic shows one.
fn read_header_values(
    header_files: Vec<(String, HeaderSource)>,
) -> Result<Vec<HealthCheckHeaderValue>, CtlError> {
    header_files
        .into_iter()
        .map(|(name, source)| {
            let opened = match source {
                // A duplicate of the descriptor, read unbuffered: `Stdin` would
                // keep a copy of the value in a buffer nothing wipes.
                HeaderSource::Stdin => std::io::stdin()
                    .as_fd()
                    .try_clone_to_owned()
                    .map(File::from),
                HeaderSource::Path(path) => File::open(path),
            }
            .map_err(|source| CtlError::OpenHeaderFile {
                name: name.to_owned(),
                source,
            })?;
            read_header_value(name.to_owned(), opened, HEALTH_CHECK_MAX_HEADER_BYTES)
                .map_err(|source| CtlError::ReadHeaderValue { name, source })
        })
        .collect()
}

/// Say that `--tls-versions` does nothing on a certificate. The versions are
/// sent all the same: a worker counts them when it compares two certificates.
fn warn_of_certificate_versions(versions: &[TlsVersion]) {
    if !versions.is_empty() {
        eprint_line(format_args!(
            "warning: --tls-versions has no effect on a certificate, the TLS versions are those \
             of the HTTPS listener"
        ));
    }
}

/// The path to send to the main process for a file named on the command line.
///
/// The main process opens the file, and its working directory is not the one the
/// command is typed in: a relative path starts from the latter. An absolute
/// one is taken as it is, even if that directory was removed.
fn absolute_path(path: &str) -> Result<String, CtlError> {
    if Path::new(path).is_absolute() {
        return Ok(path.to_owned());
    }
    std::env::current_dir()
        .and_then(|directory| join_path(&directory, path))
        .map_err(|error| CtlError::ResolvePath(path.to_owned(), error))
}

/// `path` as seen from `directory`. A result that is not UTF-8 cannot be sent,
/// and is refused: a lossy conversion would name another file.
fn join_path(directory: &Path, path: &str) -> std::io::Result<String> {
    directory
        .join(path)
        .into_os_string()
        .into_string()
        .map_err(|path| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not UTF-8", path.display()),
            )
        })
}

impl CommandManager {
    pub fn save_state(&mut self, path: String) -> Result<(), CtlError> {
        debug!("Saving the state to file {}", path);

        self.send_request(RequestType::SaveState(absolute_path(&path)?).into())
    }

    pub fn load_state(&mut self, path: String) -> Result<(), CtlError> {
        debug!("Loading the state on path {}", path);

        self.send_request(RequestType::LoadState(absolute_path(&path)?).into())
    }

    pub fn count_requests(&mut self) -> Result<(), CtlError> {
        self.send_request(RequestType::CountRequests(CountRequests {}).into())
    }

    pub fn soft_stop(&mut self) -> Result<(), CtlError> {
        debug!("shutting down proxy softly");

        self.send_request_no_timeout(RequestType::SoftStop(SoftStop {}).into())
    }

    pub fn hard_stop(&mut self) -> Result<(), CtlError> {
        debug!("shutting down proxy the hard way");

        self.send_request(RequestType::HardStop(HardStop {}).into())
    }

    pub fn status(&mut self) -> Result<(), CtlError> {
        debug!("Requesting status…");

        self.send_request(RequestType::Status(Status {}).into())
    }

    pub fn configure_metrics(&mut self, cmd: MetricsCmd) -> Result<(), CtlError> {
        debug!("Configuring metrics: {:?}", cmd);

        let configuration = match cmd {
            MetricsCmd::Enable => MetricsConfiguration::Enabled,
            MetricsCmd::Disable => MetricsConfiguration::Disabled,
            MetricsCmd::Clear => MetricsConfiguration::Clear,
            _ => return Ok(()), // completely unlikely
        };

        self.send_request(RequestType::ConfigureMetrics(configuration as i32).into())
    }

    pub fn reload_configuration(&mut self, path: Option<String>) -> Result<(), CtlError> {
        debug!("Reloading configuration…");

        // the empty path is the configuration in use
        let path = match path {
            Some(path) if !path.is_empty() => absolute_path(&path)?,
            _ => String::new(),
        };
        self.send_request(RequestType::ReloadConfiguration(path).into())
    }

    pub fn list_frontends(
        &mut self,
        http: bool,
        https: bool,
        tcp: bool,
        domain: Option<String>,
        cluster_id: Option<String>,
    ) -> Result<(), CtlError> {
        debug!("Listing frontends");

        let request = RequestType::ListFrontends(FrontendFilters {
            http,
            https,
            tcp,
            domain,
            cluster_id: cluster_id.to_owned(),
        })
        .into();

        let Some(cluster_id) = cluster_id else {
            return self.send_request(request);
        };

        // A main process older than `FrontendFilters.cluster_id` skips the
        // unknown field and answers with every cluster's frontends. Filter the
        // reply here too, so a mixed-version CLI never lists other clusters.
        let mut response = self.send_request_get_response(request, true)?;
        if let Some(ResponseContent {
            content_type: Some(ContentType::FrontendList(frontends)),
        }) = response.content.as_mut()
        {
            retain_cluster_frontends(frontends, &cluster_id);
        }
        response.display(self.json).map_err(CtlError::Display)
    }

    pub fn events(&mut self) -> Result<(), CtlError> {
        self.send_request_no_timeout(RequestType::SubscribeEvents(SubscribeEvents {}).into())
    }

    pub fn backend_command(&mut self, cmd: BackendCmd) -> Result<(), CtlError> {
        self.send_request(backend_order(cmd).into())
    }

    pub fn cluster_command(&mut self, cmd: ClusterCmd) -> Result<(), CtlError> {
        match cmd {
            ClusterCmd::Add {
                id,
                sticky_session,
                https_redirect,
                send_proxy,
                expect_proxy,
                load_balancing_policy,
                http2,
                https_redirect_port,
                www_authenticate,
                authorized_hash,
                answer,
                affinity_header,
                affinity_cookie,
                shard_percent,
                shard_min_backends,
                shard_strict,
                max_connection_attempts,
                fail_open: fail_open_flag,
                no_fail_open: no_fail_open_flag,
                max_connections_per_backend,
                error_limit,
                on_error,
                observe,
            } => {
                let proxy_protocol = match (send_proxy, expect_proxy) {
                    (true, true) => Some(ProxyProtocolConfig::RelayHeader),
                    (true, false) => Some(ProxyProtocolConfig::SendHeader),
                    (false, true) => Some(ProxyProtocolConfig::ExpectHeader),
                    _ => None,
                };

                // Validate every authorized hash is a salted or a legacy
                // entry before sending so a typo (missing colon, uppercase
                // hex, non-hex chars) surfaces here with a friendly message
                // rather than silently rejecting traffic on the worker.
                for hash in &authorized_hash {
                    if !looks_like_authorized_hash(hash) {
                        return Err(CtlError::ArgsNeeded(
                            "valid `username:$hmac-sha256$<hex(salt)>$<hex(mac)>` \
                             or `username:hex(sha256(password))`"
                                .to_string(),
                            format!(
                                "got {hash:?}; produce one with: \
                                 printf %s '<password>' | sozu config hash-password --username <user>"
                            ),
                        ));
                    }
                }

                // The proto carries `https_redirect_port` as `u32` (matches
                // the rewrite_port shape on the frontend) but real TCP
                // ports are 16-bit. Reject out-of-range values up front so
                // a typo doesn't render `Location: https://host:70000/...`
                // on the wire.
                if let Some(port) = https_redirect_port
                    && (port == 0 || port > u16::MAX as u32)
                {
                    return Err(CtlError::ArgsNeeded(
                        "TCP port in 1..=65535".to_string(),
                        format!("got https_redirect_port={port}"),
                    ));
                }

                // The worker's `AddCluster` gate refuses the same thing; checking
                // here names the flag instead of a proto field.
                sozu_command_lib::config::validate_affinity_key(
                    affinity_header.as_deref(),
                    affinity_cookie.as_deref(),
                )
                .map_err(|reason| {
                    CtlError::ArgsNeeded(
                        "a valid --affinity-header or --affinity-cookie name".to_string(),
                        reason.to_owned(),
                    )
                })?;

                if let Some(attempts) = max_connection_attempts {
                    validate_attempts_flag(attempts)?;
                }

                // Neither flag leaves the field unset: the cluster then fails
                // open, or follows its UDP block's legacy `fail_open`.
                let fail_open = if fail_open_flag {
                    Some(true)
                } else if no_fail_open_flag {
                    Some(false)
                } else {
                    None
                };
                // `cluster add` sends no health check, and an `AddCluster`
                // without one drops the cluster's, so the main state refuses
                // `mark_down` here whatever the cluster held: say so before
                // sending, naming the flags.
                let on_error = on_error.map(|arg| OnError::from(arg) as i32);
                let observe = observe.map(|arg| ObserveMode::from(arg) as i32);
                sozu_command_lib::config::validate_passive_detection(
                    error_limit,
                    on_error,
                    observe,
                    false,
                )
                .map_err(|reason| {
                    CtlError::ArgsNeeded(
                        "--error-limit in 1..=1000 and --on-error backoff (mark_down needs the \
                         cluster's health check in the same order: set it in the configuration file)"
                            .to_string(),
                        reason.to_owned(),
                    )
                })?;

                let shard_mode = shard_strict.then_some(ShardMode::Strict as i32);
                sozu_command_lib::config::validate_shuffle_sharding(
                    shard_percent,
                    shard_min_backends,
                    shard_mode,
                )
                .map_err(|reason| {
                    CtlError::ArgsNeeded(
                        "valid --shard-percent / --shard-min-backends".to_string(),
                        reason.to_owned(),
                    )
                })?;

                // Resolve each `--answer code=value` entry. The
                // right-hand side is the literal template body by
                // default; `file://<path>` opts into reading the body
                // off disk. Funnels through the canonical
                // `resolve_answer_source` helper so the CLI and TOML
                // loader stay in sync.
                //
                // Cluster-level entries override the listener-level
                // `answers` map (which itself is the global default for
                // every status code on that listener). Both layers
                // accept the same `<body> | file://<path>` value form.
                let mut answers_map = std::collections::BTreeMap::new();
                for entry in &answer {
                    let (code, value) = match entry.split_once('=') {
                        Some((c, v)) if !v.is_empty() => (c, v),
                        _ => {
                            return Err(CtlError::ArgsNeeded(
                                "<code>=<body>|file://<path>".to_string(),
                                format!("got {entry:?}"),
                            ));
                        }
                    };
                    let body =
                        sozu_command_lib::config::resolve_answer_source(value).map_err(|e| {
                            CtlError::ArgsNeeded(
                                "literal body or readable file://<path>".to_string(),
                                format!("{value:?}: {e}"),
                            )
                        })?;
                    answers_map.insert(code.to_owned(), body);
                }

                self.send_request(
                    RequestType::AddCluster(Cluster {
                        cluster_id: id,
                        sticky_session,
                        https_redirect,
                        proxy_protocol: proxy_protocol.map(|pp| pp as i32),
                        load_balancing: load_balancing_policy as i32,
                        http2: if http2 { Some(true) } else { None },
                        answers: answers_map,
                        https_redirect_port,
                        authorized_hashes: authorized_hash,
                        www_authenticate,
                        affinity_header,
                        affinity_cookie,
                        shard_percent,
                        shard_min_backends,
                        shard_mode,
                        max_connection_attempts,
                        fail_open,
                        max_connections_per_backend,
                        error_limit,
                        on_error,
                        observe,
                        ..Default::default()
                    })
                    .into(),
                )
            }
            ClusterCmd::Remove { id } => self.send_request(RequestType::RemoveCluster(id).into()),
            ClusterCmd::CloseSessions {
                id,
                backend_id,
                address,
            } => self.send_request(
                RequestType::CloseSessions(CloseSessions {
                    cluster_id: id,
                    backend_id,
                    address: address.map(SocketAddress::from),
                })
                .into(),
            ),
            ClusterCmd::ConnectionAttempts { cmd } => self.cluster_connection_attempts_command(cmd),
            ClusterCmd::Tags { id } => self.cluster_tags(id),
            ClusterCmd::H2 { cmd } => self.cluster_h2_command(cmd),
            ClusterCmd::HealthCheck { cmd } => self.health_check_command(cmd),
            ClusterCmd::List {
                id: cluster_id,
                domain,
            } => {
                if cluster_id.is_some() && domain.is_some() {
                    return Err(CtlError::OneOfTwoNeeded("a cluster id", "a domain name"));
                }

                let request = if let Some(ref cluster_id) = cluster_id {
                    RequestType::QueryClusterById(cluster_id.to_string()).into()
                } else if let Some(ref domain) = domain {
                    let splitted: Vec<String> =
                        domain.splitn(2, '/').map(|elem| elem.to_string()).collect();

                    if splitted.is_empty() {
                        return Err(CtlError::NeedClusterDomain)?;
                    }

                    let query_domain = QueryClusterByDomain {
                        hostname: splitted.first().ok_or(CtlError::NeedClusterDomain)?.clone(),
                        path: splitted.get(1).cloned().map(|path| format!("/{path}")), // We add the / again because of the splitn removing it
                    };

                    RequestType::QueryClustersByDomain(query_domain).into()
                } else {
                    RequestType::QueryClustersHashes(QueryClustersHashes {}).into()
                };

                self.send_request(request)
            }
        }
    }

    /// Show the access-log tags carried by every frontend of a cluster.
    ///
    /// Tags belong to frontends, not to clusters: `owner_id`, `env` and the
    /// like are attached with `frontend {http,https,tcp,udp} add --tags`, and
    /// are what ends up in the `tags` map of an access log. A cluster is
    /// usually fronted by several frontends, so this folds their tags into a
    /// single `key -> values` view, and reports a key whose value differs
    /// between frontends by listing every value it takes.
    ///
    /// The main process filters the frontends by cluster, so the reply only
    /// carries this cluster's frontends and stays far below
    /// `max_command_buffer_size` however many frontends the proxy has. The
    /// fold still filters by cluster: a main process predating the
    /// `cluster_id` filter ignores it and answers with every frontend.
    pub fn cluster_tags(&mut self, cluster_id: String) -> Result<(), CtlError> {
        let response = self.send_request_get_response(
            RequestType::ListFrontends(FrontendFilters {
                cluster_id: Some(cluster_id.to_owned()),
                ..Default::default()
            })
            .into(),
            true,
        )?;

        let cluster_tags = match response
            .content
            .as_ref()
            .and_then(|c| c.content_type.as_ref())
        {
            Some(ContentType::FrontendList(frontends)) => {
                fold_listed_frontends(frontends, cluster_id)
            }
            _ => return Err(CtlError::WrongResponse(response)),
        };
        let ClusterTags {
            cluster_id,
            frontend_count,
            tags,
        } = &cluster_tags;

        if self.json {
            return print_json_response(&cluster_tags).map_err(CtlError::Display);
        }

        if *frontend_count == 0 {
            println!("no frontend routes to cluster \"{cluster_id}\"");
            return Ok(());
        }
        if tags.is_empty() {
            println!(
                "{frontend_count} frontend(s) route to cluster \"{cluster_id}\", none of them \
                 carries an access-log tag"
            );
            return Ok(());
        }

        println!(
            "access-log tags of the {frontend_count} frontend(s) of cluster \"{cluster_id}\":"
        );
        let width = tags.keys().map(String::len).max().unwrap_or_default();
        for (key, values) in tags {
            let values = values
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            println!("  {key:<width$}  {values}");
        }

        Ok(())
    }

    pub fn cluster_h2_command(&mut self, cmd: ClusterH2Cmd) -> Result<(), CtlError> {
        let (cluster_id, enable) = match cmd {
            ClusterH2Cmd::Enable { id } => (id, true),
            ClusterH2Cmd::Disable { id } => (id, false),
        };

        let request = RequestType::QueryClusterById(cluster_id.clone()).into();
        let response = self.send_request_get_response(request, true)?;

        let cluster = response
            .content
            .and_then(|content| content.content_type)
            .and_then(|content_type| find_cluster_configuration(content_type, &cluster_id))
            .ok_or_else(|| CtlError::ClusterNotFound(cluster_id.to_owned()))?;

        let updated = Cluster {
            http2: Some(enable),
            ..cluster
        };

        self.send_request(RequestType::add_cluster(updated).into())
    }

    /// Drives `sozu cluster connection-attempts {set|unset}`: the cluster's
    /// configuration is read back and re-sent with only
    /// `max_connection_attempts` changed, as `sozu cluster h2` does for
    /// `http2`. The change is part of the cluster's state, so it is saved
    /// with it and reaches workers started later.
    pub fn cluster_connection_attempts_command(
        &mut self,
        cmd: ClusterConnectionAttemptsCmd,
    ) -> Result<(), CtlError> {
        let (cluster_id, attempts) = match cmd {
            ClusterConnectionAttemptsCmd::Set { id, attempts } => {
                validate_attempts_flag(attempts)?;
                (id, Some(attempts))
            }
            ClusterConnectionAttemptsCmd::Unset { id } => (id, None),
        };

        let request = RequestType::QueryClusterById(cluster_id.clone()).into();
        let response = self.send_request_get_response(request, true)?;

        let cluster = response
            .content
            .and_then(|content| content.content_type)
            .and_then(|content_type| find_cluster_configuration(content_type, &cluster_id))
            .ok_or_else(|| CtlError::ClusterNotFound(cluster_id.to_owned()))?;

        let updated = Cluster {
            max_connection_attempts: attempts,
            ..cluster
        };

        self.send_request(RequestType::add_cluster(updated).into())
    }

    /// Drives `sozu connection-attempts set`: changes the global backend
    /// connection attempt budget on every worker. Non-sticky, like
    /// `connection_limit_command`: a worker started later reads the
    /// configuration file.
    pub fn connection_attempts_command(
        &mut self,
        cmd: ConnectionAttemptsCmd,
    ) -> Result<(), CtlError> {
        match cmd {
            ConnectionAttemptsCmd::Set { attempts } => {
                validate_attempts_flag(attempts)?;
                self.send_request(RequestType::SetMaxConnectionAttempts(attempts).into())
            }
        }
    }

    pub fn health_check_command(&mut self, cmd: HealthCheckCmd) -> Result<(), CtlError> {
        match cmd {
            set @ HealthCheckCmd::Set { .. } => {
                self.set_health_check(HealthCheckSet::try_from(set)?)
            }
            HealthCheckCmd::Remove { id } => {
                self.send_request(RequestType::RemoveHealthCheck(id).into())
            }
            HealthCheckCmd::List { id } => self.send_request(
                RequestType::QueryHealthChecks(QueryHealthChecks { cluster_id: id }).into(),
            ),
        }
    }

    /// Send a validated `health-check set`. Without `--header-file` it is the
    /// ordinary `SetHealthCheck`, with no capability query. With some, nothing
    /// is read until the main process confirmed the protected protocol, and
    /// the values then travel in one `SetProtectedHealthCheck`.
    fn set_health_check(&mut self, set: HealthCheckSet) -> Result<(), CtlError> {
        let HealthCheckSet {
            cluster_id,
            config,
            header_files,
        } = set;
        if config.timeout >= config.interval {
            warn!(
                "health check timeout ({}s) >= interval ({}s), checks may overlap",
                config.timeout, config.interval
            );
        }
        if let Some(notice) = health_check_tls_notice(&config) {
            warn!("{}", notice);
        }
        if header_files.is_empty() {
            return self.send_request(
                RequestType::SetHealthCheck(SetHealthCheck { cluster_id, config }).into(),
            );
        }
        self.require_protected_health_check_support()?;
        let values = read_header_values(header_files)?;
        validate_health_check_header_values(&config, &values)
            .map_err(|reason| CtlError::Failure(reason.to_owned()))?;
        self.send_request(
            RequestType::SetProtectedHealthCheck(SetProtectedHealthCheck {
                cluster_id,
                config,
                values,
            })
            .into(),
        )
    }

    pub fn tcp_frontend_command(&mut self, cmd: TcpFrontendCmd) -> Result<(), CtlError> {
        match cmd {
            TcpFrontendCmd::Add {
                id,
                address,
                tags,
                sni,
                alpn,
            } => self.send_request(
                RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: id,
                    address: address.into(),
                    tags: tags.unwrap_or(BTreeMap::new()),
                    sni,
                    alpn,
                })
                .into(),
            ),
            TcpFrontendCmd::Remove {
                id,
                address,
                sni,
                alpn,
            } => self.send_request(
                RequestType::RemoveTcpFrontend(RequestTcpFrontend {
                    cluster_id: id,
                    address: address.into(),
                    sni,
                    alpn,
                    ..Default::default()
                })
                .into(),
            ),
        }
    }

    pub fn udp_frontend_command(&mut self, cmd: UdpFrontendCmd) -> Result<(), CtlError> {
        match cmd {
            UdpFrontendCmd::Add { id, address, tags } => self.send_request(
                RequestType::AddUdpFrontend(RequestUdpFrontend {
                    cluster_id: id,
                    address: address.into(),
                    tags: tags.unwrap_or(BTreeMap::new()),
                })
                .into(),
            ),
            // `remove_udp_frontend` keys on (cluster_id, address, tags), the
            // very identity `add_udp_frontend` admits, so the tags travel with
            // the removal exactly as `--sni` / `--alpn` do on the TCP remove
            // above.
            UdpFrontendCmd::Remove { id, address, tags } => self.send_request(
                RequestType::RemoveUdpFrontend(RequestUdpFrontend {
                    cluster_id: id,
                    address: address.into(),
                    tags: tags.unwrap_or_default(),
                })
                .into(),
            ),
        }
    }

    pub fn http_frontend_command(&mut self, cmd: HttpFrontendCmd) -> Result<(), CtlError> {
        match cmd {
            HttpFrontendCmd::Add(frontend) => {
                let frontend = build_http_frontend_add(frontend)?;
                self.send_request(RequestType::add_http_frontend(frontend).into())
            }
            HttpFrontendCmd::Replace {
                frontend,
                position,
                current_cluster,
            } => {
                let replace = build_http_frontend_replace(frontend, position, current_cluster)?;
                self.send_request(RequestType::replace_http_frontend(replace).into())
            }
            HttpFrontendCmd::Remove {
                hostname,
                path_prefix,
                path_regex,
                path_equals,
                path_regex_path,
                path_equals_path,
                address,
                method,
                cluster_id: route,
                match_header,
            } => {
                let header_predicates = parse_match_headers(&match_header)?;
                self.send_request(
                    RequestType::remove_http_frontend(RequestHttpFrontend {
                        cluster_id: route.into(),
                        address: address.into(),
                        hostname,
                        path: PathRule::from_cli_options(
                            path_prefix,
                            path_regex,
                            path_equals,
                            path_regex_path,
                            path_equals_path,
                        ),
                        method,
                        header_predicates,
                        ..Default::default()
                    })
                    .into(),
                )
            }
        }
    }

    pub fn https_frontend_command(&mut self, cmd: HttpFrontendCmd) -> Result<(), CtlError> {
        match cmd {
            HttpFrontendCmd::Add(frontend) => {
                let frontend = build_http_frontend_add(frontend)?;
                self.send_request(RequestType::add_https_frontend(frontend).into())
            }
            HttpFrontendCmd::Replace {
                frontend,
                position,
                current_cluster,
            } => {
                let replace = build_http_frontend_replace(frontend, position, current_cluster)?;
                self.send_request(RequestType::replace_https_frontend(replace).into())
            }
            HttpFrontendCmd::Remove {
                hostname,
                path_prefix,
                path_regex,
                path_equals,
                path_regex_path,
                path_equals_path,
                address,
                method,
                cluster_id: route,
                match_header,
            } => {
                let header_predicates = parse_match_headers(&match_header)?;
                self.send_request(
                    RequestType::remove_https_frontend(RequestHttpFrontend {
                        cluster_id: route.into(),
                        address: address.into(),
                        hostname,
                        path: PathRule::from_cli_options(
                            path_prefix,
                            path_regex,
                            path_equals,
                            path_regex_path,
                            path_equals_path,
                        ),
                        method,
                        header_predicates,
                        ..Default::default()
                    })
                    .into(),
                )
            }
        }
    }

    pub fn https_listener_command(&mut self, cmd: HttpsListenerCmd) -> Result<(), CtlError> {
        match cmd {
            HttpsListenerCmd::Add {
                address,
                interface,
                public_address,
                answer_404,
                answer_503,
                tls_versions,
                cipher_list,
                expect_proxy,
                proxy_protocol_trusted_sources,
                sticky_name,
                front_timeout,
                back_timeout,
                request_timeout,
                connect_timeout,
                forwarded_headers,
                elide_client_forwarding_headers,
                no_elide_client_forwarding_headers,
                drain_timeout_seconds,
            } => {
                let mut builder = ListenerBuilder::new_https(address.into());
                if let Some(mode) = forwarded_headers {
                    builder.with_forwarded_headers(mode.into());
                }
                // Only an explicit flag reaches the wire: an unset key stays
                // absent and the worker reads it as its default, off.
                if let Some(elide) = flag_pair(
                    elide_client_forwarding_headers,
                    no_elide_client_forwarding_headers,
                ) {
                    builder.with_elide_client_forwarding_headers(elide);
                }
                let https_listener = builder
                    .with_drain_timeout_seconds(drain_timeout_seconds)
                    .with_interface(interface)
                    .with_public_address(public_address)
                    .with_answer_404_path(answer_404)
                    .with_answer_503_path(answer_503)
                    .with_tls_versions(tls_versions)
                    .with_cipher_list(cipher_list)
                    .with_expect_proxy(expect_proxy)
                    .with_proxy_protocol_trusted_sources(proxy_protocol_trusted_sources)
                    .with_sticky_name(sticky_name)
                    .with_front_timeout(front_timeout)
                    .with_back_timeout(back_timeout)
                    .with_request_timeout(request_timeout)
                    .with_connect_timeout(connect_timeout)
                    .to_tls(Some(&self.config))
                    .map_err(CtlError::CreateListener)?;

                self.send_request(RequestType::add_https_listener(https_listener).into())
            }
            HttpsListenerCmd::Remove { address, interface } => {
                self.remove_listener(address.into(), interface, ListenerType::Https)
            }
            HttpsListenerCmd::Activate { address, interface } => {
                self.activate_listener(address.into(), interface, ListenerType::Https)
            }
            HttpsListenerCmd::Deactivate { address, interface } => {
                self.deactivate_listener(address.into(), interface, ListenerType::Https)
            }
            HttpsListenerCmd::Update {
                address,
                public_address,
                sticky_name,
                front_timeout,
                back_timeout,
                connect_timeout,
                request_timeout,
                expect_proxy,
                no_expect_proxy,
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
                strict_sni_binding,
                no_strict_sni_binding,
                disable_http11,
                enable_http11,
                alpn_protocols,
                reset_alpn,
                h2_max_rst_stream_per_window,
                h2_max_ping_per_window,
                h2_max_settings_per_window,
                h2_max_empty_data_per_window,
                h2_max_continuation_frames,
                h2_max_glitch_count,
                h2_initial_connection_window,
                h2_max_concurrent_streams,
                h2_stream_shrink_ratio,
                h2_max_rst_stream_lifetime,
                h2_max_rst_stream_abusive_lifetime,
                h2_max_rst_stream_emitted_lifetime,
                h2_max_header_list_size,
                h2_max_header_table_size,
                h2_max_header_fields,
                h2_stream_refusal_percent,
                h2_stream_idle_timeout_seconds,
                h2_stream_read_grace_seconds,
                h2_graceful_shutdown_deadline_seconds,
                drain_timeout_seconds,
                h2_max_window_update_stream0_per_window,
                sozu_id_header,
                forwarded_headers,
                elide_client_forwarding_headers,
                no_elide_client_forwarding_headers,
                answer_301,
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
                hsts_max_age,
                hsts_include_subdomains,
                hsts_preload,
                hsts_disabled,
                hsts_force_replace_backend,
            } => self.update_https_listener_command(
                address,
                public_address,
                sticky_name,
                front_timeout,
                back_timeout,
                connect_timeout,
                request_timeout,
                expect_proxy,
                no_expect_proxy,
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
                strict_sni_binding,
                no_strict_sni_binding,
                disable_http11,
                enable_http11,
                alpn_protocols,
                reset_alpn,
                h2_max_rst_stream_per_window,
                h2_max_ping_per_window,
                h2_max_settings_per_window,
                h2_max_empty_data_per_window,
                h2_max_continuation_frames,
                h2_max_glitch_count,
                h2_initial_connection_window,
                h2_max_concurrent_streams,
                h2_stream_shrink_ratio,
                h2_max_rst_stream_lifetime,
                h2_max_rst_stream_abusive_lifetime,
                h2_max_rst_stream_emitted_lifetime,
                h2_max_header_list_size,
                h2_max_header_table_size,
                h2_max_header_fields,
                h2_stream_refusal_percent,
                h2_stream_idle_timeout_seconds,
                h2_stream_read_grace_seconds,
                h2_graceful_shutdown_deadline_seconds,
                drain_timeout_seconds,
                h2_max_window_update_stream0_per_window,
                sozu_id_header,
                forwarded_headers,
                flag_pair(
                    elide_client_forwarding_headers,
                    no_elide_client_forwarding_headers,
                ),
                answer_301,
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
                hsts_max_age,
                hsts_include_subdomains,
                hsts_preload,
                hsts_disabled,
                hsts_force_replace_backend,
            ),
        }
    }

    pub fn http_listener_command(&mut self, cmd: HttpListenerCmd) -> Result<(), CtlError> {
        match cmd {
            HttpListenerCmd::Add {
                address,
                interface,
                public_address,
                answer_404,
                answer_503,
                expect_proxy,
                proxy_protocol_trusted_sources,
                sticky_name,
                front_timeout,
                back_timeout,
                request_timeout,
                connect_timeout,
                forwarded_headers,
                elide_client_forwarding_headers,
                no_elide_client_forwarding_headers,
                h2c_prior_knowledge,
                drain_timeout_seconds,
            } => {
                let mut builder = ListenerBuilder::new_http(address.into());
                if let Some(mode) = forwarded_headers {
                    builder.with_forwarded_headers(mode.into());
                }
                // Only an explicit flag reaches the wire: an unset key stays
                // absent and the worker reads it as its default, off.
                if let Some(elide) = flag_pair(
                    elide_client_forwarding_headers,
                    no_elide_client_forwarding_headers,
                ) {
                    builder.with_elide_client_forwarding_headers(elide);
                }
                // Only an explicit flag reaches the wire: an unset key stays
                // absent, exactly as before the knob existed.
                if h2c_prior_knowledge {
                    builder.with_h2c_prior_knowledge(true);
                }
                let http_listener = builder
                    .with_drain_timeout_seconds(drain_timeout_seconds)
                    .with_interface(interface)
                    .with_public_address(public_address)
                    .with_answer_404_path(answer_404)
                    .with_answer_503_path(answer_503)
                    .with_expect_proxy(expect_proxy)
                    .with_proxy_protocol_trusted_sources(proxy_protocol_trusted_sources)
                    .with_sticky_name(sticky_name)
                    .with_front_timeout(front_timeout)
                    .with_request_timeout(request_timeout)
                    .with_back_timeout(back_timeout)
                    .with_connect_timeout(connect_timeout)
                    .to_http(Some(&self.config))
                    .map_err(CtlError::CreateListener)?;

                self.send_request(RequestType::AddHttpListener(http_listener).into())
            }
            HttpListenerCmd::Remove { address, interface } => {
                self.remove_listener(address.into(), interface, ListenerType::Http)
            }
            HttpListenerCmd::Activate { address, interface } => {
                self.activate_listener(address.into(), interface, ListenerType::Http)
            }
            HttpListenerCmd::Deactivate { address, interface } => {
                self.deactivate_listener(address.into(), interface, ListenerType::Http)
            }
            HttpListenerCmd::Update {
                address,
                public_address,
                sticky_name,
                front_timeout,
                back_timeout,
                connect_timeout,
                request_timeout,
                expect_proxy,
                no_expect_proxy,
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
                h2c_prior_knowledge,
                no_h2c_prior_knowledge,
                h2_max_rst_stream_per_window,
                h2_max_ping_per_window,
                h2_max_settings_per_window,
                h2_max_empty_data_per_window,
                h2_max_continuation_frames,
                h2_max_glitch_count,
                h2_initial_connection_window,
                h2_max_concurrent_streams,
                h2_stream_shrink_ratio,
                h2_max_rst_stream_lifetime,
                h2_max_rst_stream_abusive_lifetime,
                h2_max_rst_stream_emitted_lifetime,
                h2_max_header_list_size,
                h2_max_header_table_size,
                h2_max_header_fields,
                h2_stream_refusal_percent,
                h2_stream_idle_timeout_seconds,
                h2_stream_read_grace_seconds,
                h2_graceful_shutdown_deadline_seconds,
                drain_timeout_seconds,
                h2_max_window_update_stream0_per_window,
                sozu_id_header,
                forwarded_headers,
                elide_client_forwarding_headers,
                no_elide_client_forwarding_headers,
                answer_301,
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
            } => self.update_http_listener_command(
                address,
                public_address,
                sticky_name,
                front_timeout,
                back_timeout,
                connect_timeout,
                request_timeout,
                expect_proxy,
                no_expect_proxy,
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
                h2c_prior_knowledge,
                no_h2c_prior_knowledge,
                h2_max_rst_stream_per_window,
                h2_max_ping_per_window,
                h2_max_settings_per_window,
                h2_max_empty_data_per_window,
                h2_max_continuation_frames,
                h2_max_glitch_count,
                h2_initial_connection_window,
                h2_max_concurrent_streams,
                h2_stream_shrink_ratio,
                h2_max_rst_stream_lifetime,
                h2_max_rst_stream_abusive_lifetime,
                h2_max_rst_stream_emitted_lifetime,
                h2_max_header_list_size,
                h2_max_header_table_size,
                h2_max_header_fields,
                h2_stream_refusal_percent,
                h2_stream_idle_timeout_seconds,
                h2_stream_read_grace_seconds,
                h2_graceful_shutdown_deadline_seconds,
                drain_timeout_seconds,
                h2_max_window_update_stream0_per_window,
                sozu_id_header,
                forwarded_headers,
                flag_pair(
                    elide_client_forwarding_headers,
                    no_elide_client_forwarding_headers,
                ),
                answer_301,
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
            ),
        }
    }

    pub fn tcp_listener_command(&mut self, cmd: TcpListenerCmd) -> Result<(), CtlError> {
        match cmd {
            TcpListenerCmd::Add {
                address,
                interface,
                public_address,
                expect_proxy,
                proxy_protocol_trusted_sources,
                sni_preread_timeout,
                sni_preread_max_bytes,
                drain_timeout_seconds,
            } => {
                let mut listener_builder = ListenerBuilder::new_tcp(address.into());
                listener_builder
                    .with_interface(interface)
                    .with_public_address(public_address)
                    .with_expect_proxy(expect_proxy)
                    .with_proxy_protocol_trusted_sources(proxy_protocol_trusted_sources)
                    .with_drain_timeout_seconds(drain_timeout_seconds);
                // No `with_sni_preread_timeout`/`with_sni_preread_max_bytes`
                // builder methods exist yet — `ListenerBuilder`'s fields are
                // all `pub`, so set them directly rather than adding two
                // trivial builder methods out of this CLI's ownership scope.
                listener_builder.sni_preread_timeout = sni_preread_timeout;
                listener_builder.sni_preread_max_bytes = sni_preread_max_bytes;
                let listener = listener_builder
                    .to_tcp(Some(&self.config))
                    .map_err(CtlError::CreateListener)?;

                self.send_request(RequestType::AddTcpListener(listener).into())
            }
            TcpListenerCmd::Remove { address, interface } => {
                self.remove_listener(address.into(), interface, ListenerType::Tcp)
            }
            TcpListenerCmd::Activate { address, interface } => {
                self.activate_listener(address.into(), interface, ListenerType::Tcp)
            }
            TcpListenerCmd::Deactivate { address, interface } => {
                self.deactivate_listener(address.into(), interface, ListenerType::Tcp)
            }
            TcpListenerCmd::Update {
                address,
                public_address,
                front_timeout,
                back_timeout,
                connect_timeout,
                drain_timeout_seconds,
                expect_proxy,
                no_expect_proxy,
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
            } => self.update_tcp_listener_command(
                address,
                public_address,
                front_timeout,
                back_timeout,
                connect_timeout,
                drain_timeout_seconds,
                expect_proxy,
                no_expect_proxy,
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
            ),
        }
    }

    pub fn udp_listener_command(&mut self, cmd: UdpListenerCmd) -> Result<(), CtlError> {
        match cmd {
            UdpListenerCmd::Add {
                address,
                interface,
                public_address,
                front_timeout,
                back_timeout,
                max_rx_datagram_size,
                max_flows,
            } => {
                let mut builder = ListenerBuilder::new_udp(address.into());
                builder
                    .with_interface(interface)
                    .with_public_address(public_address)
                    .with_front_timeout(front_timeout)
                    .with_back_timeout(back_timeout);
                // `ListenerBuilder` exposes no dedicated setters for the two
                // UDP-only knobs; assign the public fields directly. `to_udp`
                // applies the documented defaults (1500 / 0) when left `None`.
                builder.max_rx_datagram_size = max_rx_datagram_size;
                builder.max_flows = max_flows;

                let listener = builder
                    .to_udp(Some(&self.config))
                    .map_err(CtlError::CreateListener)?;

                self.send_request(RequestType::AddUdpListener(listener).into())
            }
            UdpListenerCmd::Remove { address, interface } => {
                self.remove_listener(address.into(), interface, ListenerType::Udp)
            }
            UdpListenerCmd::Activate { address, interface } => {
                self.activate_listener(address.into(), interface, ListenerType::Udp)
            }
            UdpListenerCmd::Deactivate { address, interface } => {
                self.deactivate_listener(address.into(), interface, ListenerType::Udp)
            }
            UdpListenerCmd::Update {
                address,
                public_address,
                front_timeout,
                back_timeout,
                max_rx_datagram_size,
                max_flows,
            } => self.update_udp_listener_command(
                address,
                public_address,
                front_timeout,
                back_timeout,
                max_rx_datagram_size,
                max_flows,
            ),
        }
    }

    pub fn list_listeners(&mut self) -> Result<(), CtlError> {
        self.send_request(RequestType::ListListeners(ListListeners {}).into())
    }

    /// Patch a running HTTP listener in place. Only `Some` fields in the patch
    /// are applied; `None` fields preserve the listener's current value.
    #[allow(clippy::too_many_arguments)]
    pub fn update_http_listener_command(
        &mut self,
        address: std::net::SocketAddr,
        public_address: Option<std::net::SocketAddr>,
        sticky_name: Option<String>,
        front_timeout: Option<u32>,
        back_timeout: Option<u32>,
        connect_timeout: Option<u32>,
        request_timeout: Option<u32>,
        expect_proxy_flag: bool,
        no_expect_proxy_flag: bool,
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        clear_proxy_protocol_trusted_sources: bool,
        h2c_prior_knowledge_flag: bool,
        no_h2c_prior_knowledge_flag: bool,
        h2_max_rst_stream_per_window: Option<u32>,
        h2_max_ping_per_window: Option<u32>,
        h2_max_settings_per_window: Option<u32>,
        h2_max_empty_data_per_window: Option<u32>,
        h2_max_continuation_frames: Option<u32>,
        h2_max_glitch_count: Option<u32>,
        h2_initial_connection_window: Option<u32>,
        h2_max_concurrent_streams: Option<u32>,
        h2_stream_shrink_ratio: Option<u32>,
        h2_max_rst_stream_lifetime: Option<u64>,
        h2_max_rst_stream_abusive_lifetime: Option<u64>,
        h2_max_rst_stream_emitted_lifetime: Option<u64>,
        h2_max_header_list_size: Option<u32>,
        h2_max_header_table_size: Option<u32>,
        h2_max_header_fields: Option<u32>,
        h2_stream_refusal_percent: Option<u32>,
        h2_stream_idle_timeout_seconds: Option<u32>,
        h2_stream_read_grace_seconds: Option<u32>,
        h2_graceful_shutdown_deadline_seconds: Option<u32>,
        drain_timeout_seconds: Option<u32>,
        h2_max_window_update_stream0_per_window: Option<u32>,
        sozu_id_header: Option<String>,
        forwarded_headers: Option<ForwardedHeadersArg>,
        elide_client_forwarding_headers: Option<bool>,
        answer_301: Option<PathBuf>,
        answer_401: Option<PathBuf>,
        answer_404: Option<PathBuf>,
        answer_408: Option<PathBuf>,
        answer_413: Option<PathBuf>,
        answer_421: Option<PathBuf>,
        answer_429: Option<PathBuf>,
        answer_502: Option<PathBuf>,
        answer_503: Option<PathBuf>,
        answer_504: Option<PathBuf>,
        answer_507: Option<PathBuf>,
    ) -> Result<(), CtlError> {
        let expect_proxy = if expect_proxy_flag {
            Some(true)
        } else if no_expect_proxy_flag {
            Some(false)
        } else {
            None
        };

        let h2c_prior_knowledge = if h2c_prior_knowledge_flag {
            Some(true)
        } else if no_h2c_prior_knowledge_flag {
            Some(false)
        } else {
            None
        };

        let http_answers = build_http_answers(
            answer_301, answer_401, answer_404, answer_408, answer_413, answer_421, answer_429,
            answer_502, answer_503, answer_504, answer_507,
        )?;

        let patch = UpdateHttpListenerConfig {
            address: address.into(),
            public_address: public_address.map(|a| a.into()),
            expect_proxy,
            proxy_protocol_trusted_sources: trusted_sources_patch(
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
            ),
            sticky_name,
            front_timeout,
            back_timeout,
            connect_timeout,
            request_timeout,
            http_answers,
            h2_max_rst_stream_per_window,
            h2_max_ping_per_window,
            h2_max_settings_per_window,
            h2_max_empty_data_per_window,
            h2_max_continuation_frames,
            h2_max_glitch_count,
            h2_initial_connection_window,
            h2_max_concurrent_streams,
            h2_stream_shrink_ratio,
            h2_max_rst_stream_lifetime,
            h2_max_rst_stream_abusive_lifetime,
            h2_max_rst_stream_emitted_lifetime,
            h2_max_header_list_size,
            h2_max_header_table_size,
            h2_max_header_fields,
            h2_stream_refusal_percent,
            h2_stream_idle_timeout_seconds,
            h2_stream_read_grace_seconds,
            h2_graceful_shutdown_deadline_seconds,
            drain_timeout_seconds,
            h2_max_window_update_stream0_per_window,
            sozu_id_header,
            forwarded_headers: forwarded_headers
                .map(|mode| ForwardedHeaders::from(ForwardedHeadersMode::from(mode)) as i32),
            elide_client_forwarding_headers,
            h2c_prior_knowledge,
            ..Default::default()
        };
        self.send_request(RequestType::UpdateHttpListener(patch).into())
    }

    /// Patch a running HTTPS listener in place. Only `Some` fields in the patch
    /// are applied; `None` fields preserve the listener's current value.
    #[allow(clippy::too_many_arguments)]
    pub fn update_https_listener_command(
        &mut self,
        address: std::net::SocketAddr,
        public_address: Option<std::net::SocketAddr>,
        sticky_name: Option<String>,
        front_timeout: Option<u32>,
        back_timeout: Option<u32>,
        connect_timeout: Option<u32>,
        request_timeout: Option<u32>,
        expect_proxy_flag: bool,
        no_expect_proxy_flag: bool,
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        clear_proxy_protocol_trusted_sources: bool,
        strict_sni_binding_flag: bool,
        no_strict_sni_binding_flag: bool,
        disable_http11_flag: bool,
        enable_http11_flag: bool,
        alpn_protocols: Option<Vec<String>>,
        reset_alpn: bool,
        h2_max_rst_stream_per_window: Option<u32>,
        h2_max_ping_per_window: Option<u32>,
        h2_max_settings_per_window: Option<u32>,
        h2_max_empty_data_per_window: Option<u32>,
        h2_max_continuation_frames: Option<u32>,
        h2_max_glitch_count: Option<u32>,
        h2_initial_connection_window: Option<u32>,
        h2_max_concurrent_streams: Option<u32>,
        h2_stream_shrink_ratio: Option<u32>,
        h2_max_rst_stream_lifetime: Option<u64>,
        h2_max_rst_stream_abusive_lifetime: Option<u64>,
        h2_max_rst_stream_emitted_lifetime: Option<u64>,
        h2_max_header_list_size: Option<u32>,
        h2_max_header_table_size: Option<u32>,
        h2_max_header_fields: Option<u32>,
        h2_stream_refusal_percent: Option<u32>,
        h2_stream_idle_timeout_seconds: Option<u32>,
        h2_stream_read_grace_seconds: Option<u32>,
        h2_graceful_shutdown_deadline_seconds: Option<u32>,
        drain_timeout_seconds: Option<u32>,
        h2_max_window_update_stream0_per_window: Option<u32>,
        sozu_id_header: Option<String>,
        forwarded_headers: Option<ForwardedHeadersArg>,
        elide_client_forwarding_headers: Option<bool>,
        answer_301: Option<PathBuf>,
        answer_401: Option<PathBuf>,
        answer_404: Option<PathBuf>,
        answer_408: Option<PathBuf>,
        answer_413: Option<PathBuf>,
        answer_421: Option<PathBuf>,
        answer_429: Option<PathBuf>,
        answer_502: Option<PathBuf>,
        answer_503: Option<PathBuf>,
        answer_504: Option<PathBuf>,
        answer_507: Option<PathBuf>,
        hsts_max_age: Option<u32>,
        hsts_include_subdomains: bool,
        hsts_preload: bool,
        hsts_disabled: bool,
        hsts_force_replace_backend: bool,
    ) -> Result<(), CtlError> {
        let expect_proxy = if expect_proxy_flag {
            Some(true)
        } else if no_expect_proxy_flag {
            Some(false)
        } else {
            None
        };

        let strict_sni_binding = if strict_sni_binding_flag {
            Some(true)
        } else if no_strict_sni_binding_flag {
            Some(false)
        } else {
            None
        };

        let disable_http11 = if disable_http11_flag {
            Some(true)
        } else if enable_http11_flag {
            Some(false)
        } else {
            None
        };

        // `--reset-alpn` ⇒ Some(AlpnProtocols { values: [] }) = "reset to default"
        // `--alpn-protocols h2,http/1.1` ⇒ Some(AlpnProtocols { values: [...] })
        // neither ⇒ None = "preserve current value"
        let alpn_protocols_patch = if reset_alpn {
            Some(AlpnProtocols { values: vec![] })
        } else {
            alpn_protocols.map(|values| AlpnProtocols { values })
        };

        let http_answers = build_http_answers(
            answer_301, answer_401, answer_404, answer_408, answer_413, answer_421, answer_429,
            answer_502, answer_503, answer_504, answer_507,
        )?;

        // Reuses the same builder as `frontend https add` so the
        // mutual-exclusion rules and the canonical
        // `DEFAULT_HSTS_MAX_AGE` substitution stay in lock-step
        // between the two CLI surfaces.
        let hsts = build_hsts_from_cli(
            hsts_max_age,
            hsts_include_subdomains,
            hsts_preload,
            hsts_disabled,
            hsts_force_replace_backend,
        )?;

        let patch = UpdateHttpsListenerConfig {
            address: address.into(),
            public_address: public_address.map(|a| a.into()),
            expect_proxy,
            proxy_protocol_trusted_sources: trusted_sources_patch(
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
            ),
            sticky_name,
            front_timeout,
            back_timeout,
            connect_timeout,
            request_timeout,
            http_answers,
            alpn_protocols: alpn_protocols_patch,
            strict_sni_binding,
            disable_http11,
            h2_max_rst_stream_per_window,
            h2_max_ping_per_window,
            h2_max_settings_per_window,
            h2_max_empty_data_per_window,
            h2_max_continuation_frames,
            h2_max_glitch_count,
            h2_initial_connection_window,
            h2_max_concurrent_streams,
            h2_stream_shrink_ratio,
            h2_max_rst_stream_lifetime,
            h2_max_rst_stream_abusive_lifetime,
            h2_max_rst_stream_emitted_lifetime,
            h2_max_header_list_size,
            h2_max_header_table_size,
            h2_max_header_fields,
            h2_stream_refusal_percent,
            h2_stream_idle_timeout_seconds,
            h2_stream_read_grace_seconds,
            h2_graceful_shutdown_deadline_seconds,
            drain_timeout_seconds,
            h2_max_window_update_stream0_per_window,
            sozu_id_header,
            forwarded_headers: forwarded_headers
                .map(|mode| ForwardedHeaders::from(ForwardedHeadersMode::from(mode)) as i32),
            elide_client_forwarding_headers,
            hsts,
            ..Default::default()
        };
        self.send_request(RequestType::UpdateHttpsListener(patch).into())
    }

    /// Patch a running TCP listener in place. Only `Some` fields in the patch
    /// are applied; `None` fields preserve the listener's current value.
    pub fn update_tcp_listener_command(
        &mut self,
        address: std::net::SocketAddr,
        public_address: Option<std::net::SocketAddr>,
        front_timeout: Option<u32>,
        back_timeout: Option<u32>,
        connect_timeout: Option<u32>,
        drain_timeout_seconds: Option<u32>,
        expect_proxy_flag: bool,
        no_expect_proxy_flag: bool,
        proxy_protocol_trusted_sources: Option<Vec<String>>,
        clear_proxy_protocol_trusted_sources: bool,
    ) -> Result<(), CtlError> {
        let expect_proxy = if expect_proxy_flag {
            Some(true)
        } else if no_expect_proxy_flag {
            Some(false)
        } else {
            None
        };

        let patch = UpdateTcpListenerConfig {
            address: address.into(),
            public_address: public_address.map(|a| a.into()),
            expect_proxy,
            proxy_protocol_trusted_sources: trusted_sources_patch(
                proxy_protocol_trusted_sources,
                clear_proxy_protocol_trusted_sources,
            ),
            front_timeout,
            back_timeout,
            connect_timeout,
            drain_timeout_seconds,
        };
        self.send_request(RequestType::UpdateTcpListener(patch).into())
    }

    /// Patch a running UDP listener in place. Only `Some` fields in the patch
    /// are applied; `None` fields preserve the listener's current value.
    pub fn update_udp_listener_command(
        &mut self,
        address: std::net::SocketAddr,
        public_address: Option<std::net::SocketAddr>,
        front_timeout: Option<u32>,
        back_timeout: Option<u32>,
        max_rx_datagram_size: Option<u32>,
        max_flows: Option<u32>,
    ) -> Result<(), CtlError> {
        let patch = UpdateUdpListenerConfig {
            address: address.into(),
            public_address: public_address.map(|a| a.into()),
            front_timeout,
            back_timeout,
            max_rx_datagram_size,
            max_flows,
        };
        self.send_request(RequestType::UpdateUdpListener(patch).into())
    }

    pub fn remove_listener(
        &mut self,
        address: SocketAddress,
        interface: Option<String>,
        listener_type: ListenerType,
    ) -> Result<(), CtlError> {
        self.send_request(
            RequestType::RemoveListener(RemoveListener {
                interface,
                address,
                proxy: listener_type.into(),
            })
            .into(),
        )
    }

    pub fn activate_listener(
        &mut self,
        address: SocketAddress,
        interface: Option<String>,
        listener_type: ListenerType,
    ) -> Result<(), CtlError> {
        self.send_request(
            RequestType::ActivateListener(ActivateListener {
                interface,
                address,
                proxy: listener_type.into(),
                from_scm: false,
            })
            .into(),
        )
    }

    pub fn deactivate_listener(
        &mut self,
        address: SocketAddress,
        interface: Option<String>,
        listener_type: ListenerType,
    ) -> Result<(), CtlError> {
        self.send_request(
            RequestType::DeactivateListener(DeactivateListener {
                interface,
                address,
                proxy: listener_type.into(),
                to_scm: false,
            })
            .into(),
        )
    }

    pub fn logging_filter(&mut self, filter: String) -> Result<(), CtlError> {
        self.send_request(RequestType::Logging(filter).into())
    }

    pub fn add_certificate(
        &mut self,
        address: SocketAddress,
        certificate_path: &str,
        certificate_chain_path: &str,
        key_path: &str,
        versions: Vec<TlsVersion>,
    ) -> Result<(), CtlError> {
        warn_of_certificate_versions(&versions);
        let new_certificate = load_full_certificate(
            certificate_path,
            certificate_chain_path,
            key_path,
            versions,
            vec![],
        )
        .map_err(CtlError::LoadCertificate)?;

        self.send_request(
            RequestType::AddCertificate(AddCertificate {
                address,
                certificate: new_certificate,
                expired_at: None,
            })
            .into(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn replace_certificate(
        &mut self,
        address: SocketAddress,
        new_certificate_path: &str,
        new_certificate_chain_path: &str,
        new_key_path: &str,
        old_certificate_path: Option<&str>,
        old_fingerprint: Option<&str>,
        versions: Vec<TlsVersion>,
    ) -> Result<(), CtlError> {
        let old_fingerprint = match (old_certificate_path, old_fingerprint) {
            (None, None) | (Some(_), Some(_)) => {
                return Err(CtlError::OneOfTwoNeeded(
                    "the path to the old certificate",
                    "the fingerprint of the old certificate",
                ));
            }
            (Some(old_certificate_path), None) => {
                get_fingerprint_from_certificate_path(old_certificate_path)
                    .map_err(CtlError::GetFingerprint)?
            }
            (None, Some(fingerprint)) => {
                decode_fingerprint(fingerprint).map_err(CtlError::DecodeFingerprint)?
            }
        };

        warn_of_certificate_versions(&versions);
        let new_certificate = load_full_certificate(
            new_certificate_path,
            new_certificate_chain_path,
            new_key_path,
            versions,
            vec![],
        )
        .map_err(CtlError::LoadCertificate)?;

        self.send_request(
            RequestType::ReplaceCertificate(ReplaceCertificate {
                address,
                new_certificate,
                old_fingerprint: old_fingerprint.to_string(),
                new_expired_at: None,
            })
            .into(),
        )?;

        Ok(())
    }

    pub fn remove_certificate(
        &mut self,
        address: SocketAddress,
        certificate_path: Option<&str>,
        fingerprint: Option<&str>,
    ) -> Result<(), CtlError> {
        let fingerprint = match (certificate_path, fingerprint) {
            (None, None) | (Some(_), Some(_)) => {
                return Err(CtlError::OneOfTwoNeeded(
                    "the path to the certificate",
                    "the fingerprint of the certificate",
                ));
            }
            (Some(certificate_path), None) => {
                get_fingerprint_from_certificate_path(certificate_path)
                    .map_err(CtlError::GetFingerprint)?
            }
            (None, Some(fingerprint)) => {
                decode_fingerprint(fingerprint).map_err(CtlError::DecodeFingerprint)?
            }
        };

        self.send_request(
            RequestType::RemoveCertificate(RemoveCertificate {
                address,
                fingerprint: fingerprint.to_string(),
            })
            .into(),
        )
    }

    pub fn query_certificates(
        &mut self,
        fingerprint: Option<String>,
        domain: Option<String>,
        query_workers: bool,
    ) -> Result<(), CtlError> {
        let filters = QueryCertificatesFilters {
            domain,
            fingerprint,
        };

        if query_workers {
            self.send_request(RequestType::QueryCertificatesFromWorkers(filters).into())
        } else {
            self.send_request(RequestType::QueryCertificatesFromTheState(filters).into())
        }
    }

    pub fn upgrade_worker(&mut self, worker_id: u32) -> Result<(), CtlError> {
        debug!("upgrading worker {}", worker_id);
        self.send_request(RequestType::UpgradeWorker(worker_id).into())
    }

    /// Drives `sozu connection-limit {set|remove|show}` from the CLI to
    /// the worker via the command socket. The setter is non-sticky:
    /// workers reset to the TOML-configured value on restart, so
    /// operators must mirror the change in the config to make it
    /// durable. The query path returns the live in-memory value.
    pub fn connection_limit_command(&mut self, cmd: ConnectionLimitCmd) -> Result<(), CtlError> {
        match cmd {
            ConnectionLimitCmd::Set { limit } => {
                self.send_request(RequestType::SetMaxConnectionsPerIp(limit).into())
            }
            ConnectionLimitCmd::Remove => {
                self.send_request(RequestType::SetMaxConnectionsPerIp(0).into())
            }
            ConnectionLimitCmd::Show => self.send_request(
                RequestType::QueryMaxConnectionsPerIp(QueryMaxConnectionsPerIp {}).into(),
            ),
        }
    }

    /// Drives `sozu subnet-connection-limit {set|remove|show}` — the twin
    /// of `connection_limit_command`, on the independent per-subnet
    /// counter. Non-sticky in exactly the same way: workers reset to the
    /// TOML-configured value on restart, so operators must mirror the
    /// change in the config to make it durable. Only the limit is
    /// settable; the subnet prefixes are boot-time TOML keys and `show`
    /// reports them read-only.
    pub fn subnet_connection_limit_command(
        &mut self,
        cmd: SubnetConnectionLimitCmd,
    ) -> Result<(), CtlError> {
        match cmd {
            SubnetConnectionLimitCmd::Set { limit } => {
                self.send_request(RequestType::SetMaxConnectionsPerSubnet(limit).into())
            }
            SubnetConnectionLimitCmd::Remove => {
                self.send_request(RequestType::SetMaxConnectionsPerSubnet(0).into())
            }
            SubnetConnectionLimitCmd::Show => self.send_request(
                RequestType::QueryMaxConnectionsPerSubnet(QueryMaxConnectionsPerSubnet {}).into(),
            ),
        }
    }
}

/// Refuse a backend connection attempt budget outside `1..=255` before it is
/// sent, naming the flag rather than the proto field the worker would cite.
fn validate_attempts_flag(attempts: u32) -> Result<(), CtlError> {
    sozu_command_lib::config::validate_max_connection_attempts(attempts).map_err(|reason| {
        CtlError::ArgsNeeded(
            "a backend connection attempt count in 1..=255".to_string(),
            format!("got {attempts}: {reason}"),
        )
    })
}

fn find_cluster_configuration(content_type: ContentType, cluster_id: &str) -> Option<Cluster> {
    match content_type {
        ContentType::Clusters(infos) => infos
            .vec
            .into_iter()
            .find(|info| {
                info.configuration
                    .as_ref()
                    .is_some_and(|cluster| cluster.cluster_id == cluster_id)
            })
            .and_then(|info| info.configuration),
        ContentType::WorkerResponses(mut worker_responses) => {
            if let Some(content) = worker_responses.map.remove("main") {
                return content
                    .content_type
                    .and_then(|content_type| find_cluster_configuration(content_type, cluster_id));
            }

            worker_responses.map.into_values().find_map(|content| {
                content
                    .content_type
                    .and_then(|content_type| find_cluster_configuration(content_type, cluster_id))
            })
        }
        _ => None,
    }
}

/// Build a [`RequestHttpFrontend`] from the policy fields collected by
/// `HttpFrontendCmd::Add` and `HttpFrontendCmd::Replace`. The same builder
/// feeds the add and the replacement verbs of HTTP and HTTPS, so the four
/// commands stay in lock-step.
///
/// Validates each policy field up front and refuses a malformed input rather
/// than letting a silent default reach the worker.
fn build_http_frontend_add(args: HttpFrontendArgs) -> Result<RequestHttpFrontend, CtlError> {
    let HttpFrontendArgs {
        hostname,
        path_prefix,
        path_regex,
        path_equals,
        path_regex_path,
        path_equals_path,
        address,
        method,
        cluster_id: target,
        tags,
        redirect,
        answer_status,
        priority,
        redirect_scheme,
        redirect_template,
        rewrite_host,
        rewrite_path,
        rewrite_port,
        required_auth,
        header,
        match_header,
        hsts_max_age,
        hsts_include_subdomains,
        hsts_preload,
        hsts_disabled,
        hsts_force_replace_backend,
    } = args;

    let redirect_proto = redirect
        .as_deref()
        .map(parse_redirect_policy)
        .transpose()
        .map_err(CtlError::CreateFrontend)?
        .map(|policy| policy as i32);

    // `--redirect answer` and `--answer-status` go together
    // (sozu-proxy/sozu#1962), with the rule the main process and the workers
    // apply, so a mismatch is refused here with the reason.
    sozu_command_lib::config::validate_answer_policy(redirect_proto, answer_status).map_err(
        |reason| {
            CtlError::ArgsNeeded(
                "--answer-status in {403, 404, 500, 503}, with --redirect answer only".to_owned(),
                reason.to_owned(),
            )
        },
    )?;

    // As above, for the clusters that share the requests
    // (sozu-proxy/sozu#2009).
    let (cluster_id, weighted_clusters) = target.into_clusters();
    sozu_command_lib::config::validate_weighted_clusters(
        cluster_id.as_deref(),
        redirect_proto,
        &weighted_clusters,
    )
    .map_err(|reason| {
        CtlError::ArgsNeeded(
            "distinct weighted clusters, one weight above 0 at least".to_owned(),
            reason.to_owned(),
        )
    })?;

    let redirect_scheme_proto = redirect_scheme
        .as_deref()
        .map(parse_redirect_scheme)
        .transpose()
        .map_err(CtlError::CreateFrontend)?
        .map(|scheme| scheme as i32);

    if let Some(port) = rewrite_port
        && (port == 0 || port > u16::MAX as u32)
    {
        return Err(CtlError::ArgsNeeded(
            "TCP port in 1..=65535".to_owned(),
            format!("got rewrite_port={port}"),
        ));
    }

    // Each `--header` entry is `<position>=<key>=<value>`. Split on the
    // first two `=` so the value may contain further `=` bytes (common
    // in cookie / quoted strings). Empty value preserves HAProxy
    // `del-header` parity.
    let mut headers_proto = Vec::with_capacity(header.len());
    for (index, raw) in header.iter().enumerate() {
        let (position, rest) = raw.split_once('=').ok_or_else(|| {
            CtlError::ArgsNeeded(
                "<position>=<name>=<value>".to_owned(),
                format!("--header[{index}] = {raw:?} (missing first `=`)"),
            )
        })?;
        let (key, val) = rest.split_once('=').ok_or_else(|| {
            CtlError::ArgsNeeded(
                "<position>=<name>=<value>".to_owned(),
                format!("--header[{index}] = {raw:?} (missing second `=`)"),
            )
        })?;
        let position_proto = match position.to_ascii_lowercase().as_str() {
            "request" => sozu_command_lib::proto::command::HeaderPosition::Request as i32,
            "response" => sozu_command_lib::proto::command::HeaderPosition::Response as i32,
            "both" => sozu_command_lib::proto::command::HeaderPosition::Both as i32,
            other => {
                return Err(CtlError::ArgsNeeded(
                    "header position in {request, response, both}".to_owned(),
                    format!("--header[{index}] position={other:?}"),
                ));
            }
        };
        // Reject CRLF / NUL / other C0 controls. CRLF in the value would
        // let an operator (or a misuse via piped CLI args) splice
        // arbitrary header / request lines into the H1 wire on the
        // backend side (CWE-113 / request smuggling). The H2 emission
        // path filters values at runtime; the H1 path serialises raw,
        // so we reject at CLI parse time as a defense in depth and to
        // give a clear error.
        //
        // The KEY check is stricter than the value check — RFC 9110
        // §5.1 field names follow the `token` grammar (no HTAB, no SP,
        // no C0 controls); reusing the value-side predicate would let
        // `Host\t` slip through and produce an invalid header line on
        // the wire (security review follow-up on `da845c71`).
        if !is_valid_header_name(key.as_bytes()) {
            return Err(CtlError::ArgsNeeded(
                "header key matching RFC 9110 token grammar (alphanumeric or one of !#$%&'*+-.^_`|~)".to_owned(),
                format!("--header[{index}] key={key:?}"),
            ));
        }
        if header_value_has_control_byte(val.as_bytes()) {
            return Err(CtlError::ArgsNeeded(
                "header value without control characters (NUL / CR / LF / other C0)".to_owned(),
                format!("--header[{index}] val={val:?}"),
            ));
        }
        headers_proto.push(sozu_command_lib::proto::command::Header {
            position: position_proto,
            key: key.to_owned(),
            val: val.to_owned(),
        });
    }

    let header_predicates = parse_match_headers(&match_header)?;

    // Build the typed HSTS block from the four `--hsts-*` flags. Layering:
    // - `--hsts-disabled` is mutually exclusive with the enabling flags;
    //   if combined we error rather than silently picking one (operator
    //   intent is ambiguous).
    // - any of `--hsts-max-age`, `--hsts-include-subdomains`,
    //   `--hsts-preload` flips the frontend into "explicit enable"; the
    //   worker substitutes `DEFAULT_HSTS_MAX_AGE = 31_536_000` if
    //   `--hsts-max-age` is omitted (matching the TOML semantics in
    //   `crates/command/src/config.rs::FileHstsConfig::to_proto`).
    // - none of the flags = `None` = inherit listener default.
    let hsts_proto = build_hsts_from_cli(
        hsts_max_age,
        hsts_include_subdomains,
        hsts_preload,
        hsts_disabled,
        hsts_force_replace_backend,
    )?;

    Ok(RequestHttpFrontend {
        cluster_id,
        address: address.into(),
        hostname,
        path: PathRule::from_cli_options(
            path_prefix,
            path_regex,
            path_equals,
            path_regex_path,
            path_equals_path,
        ),
        method,
        position: RulePosition::Tree.into(),
        tags: tags.unwrap_or_default(),
        redirect: redirect_proto,
        redirect_scheme: redirect_scheme_proto,
        redirect_template,
        rewrite_host,
        rewrite_path,
        rewrite_port,
        required_auth: if required_auth { Some(true) } else { None },
        headers: headers_proto,
        hsts: hsts_proto,
        header_predicates,
        answer_status,
        priority,
        weighted_clusters,
    })
}

/// Build the order of `frontend {http,https} replace`: the frontend that `add`
/// would send, at `position`.
fn build_http_frontend_replace(
    frontend: HttpFrontendArgs,
    position: RulePositionArg,
    current_cluster_id: Option<String>,
) -> Result<ReplaceHttpFrontend, CtlError> {
    Ok(ReplaceHttpFrontend {
        frontend: RequestHttpFrontend {
            position: RulePosition::from(position).into(),
            ..build_http_frontend_add(frontend)?
        },
        current_cluster_id,
    })
}

/// Parse the repeatable `--match-header <match>=<name>[=<value>]` flag of
/// `frontend {http,https} {add,replace,remove}` into header predicates
/// (sozu-proxy/sozu#1253). The value is everything after the second `=`, so
/// it may itself carry `=`. Each predicate is then held to
/// `validate_header_predicate`, the rule the main process and the workers
/// apply, so a bad one is refused here with the reason.
fn parse_match_headers(
    raw_predicates: &[String],
) -> Result<Vec<sozu_command_lib::proto::command::HeaderPredicate>, CtlError> {
    use sozu_command_lib::proto::command::{HeaderMatchKind, HeaderPredicate};

    let mut predicates = Vec::with_capacity(raw_predicates.len());
    for (index, raw) in raw_predicates.iter().enumerate() {
        let (kind, rest) = raw.split_once('=').ok_or_else(|| {
            CtlError::ArgsNeeded(
                "<match>=<name>[=<value>]".to_owned(),
                format!("--match-header[{index}] = {raw:?} (missing first `=`)"),
            )
        })?;
        let kind = match kind.to_ascii_lowercase().as_str() {
            "exact" => HeaderMatchKind::Exact,
            "regex" => HeaderMatchKind::Regex,
            "present" => HeaderMatchKind::Present,
            other => {
                return Err(CtlError::ArgsNeeded(
                    "header match in {exact, regex, present}".to_owned(),
                    format!("--match-header[{index}] match={other:?}"),
                ));
            }
        };
        let (name, value) = match rest.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (rest, None),
        };
        let predicate = HeaderPredicate {
            name: name.to_owned(),
            kind: kind as i32,
            value,
        };
        sozu_command_lib::config::validate_header_predicate(&predicate).map_err(|reason| {
            CtlError::ArgsNeeded(
                "a valid header predicate".to_owned(),
                format!("--match-header[{index}]: {reason}"),
            )
        })?;
        predicates.push(predicate);
    }
    Ok(predicates)
}

/// Combine the four `--hsts-*` CLI flags into an `Option<HstsConfig>`.
/// `None` = inherit listener default; `Some(HstsConfig { enabled: Some(false), .. })`
/// = explicit disable (suppresses listener default); `Some(HstsConfig { enabled: Some(true), .. })`
/// = explicit enable with the specified knobs (the helper substitutes the
/// canonical `DEFAULT_HSTS_MAX_AGE = 31_536_000` here so the IPC payload
/// is self-contained — the worker no longer needs to apply a default for
/// CLI-built frontends; only the TOML loader path still substitutes there
/// because `FileHstsConfig` carries the typed `Option<u32>` shape).
/// `--hsts-disabled` mutually excludes the three enabling flags; the
/// function returns a typed `CtlError::ArgsNeeded` rather than silently
/// picking an interpretation.
fn build_hsts_from_cli(
    max_age: Option<u32>,
    include_subdomains: bool,
    preload: bool,
    disabled: bool,
    force_replace_backend: bool,
) -> Result<Option<sozu_command_lib::proto::command::HstsConfig>, CtlError> {
    use sozu_command_lib::proto::command::HstsConfig;

    let any_enabling = max_age.is_some() || include_subdomains || preload || force_replace_backend;
    if disabled && any_enabling {
        return Err(CtlError::ArgsNeeded(
            "either --hsts-disabled OR (--hsts-max-age | --hsts-include-subdomains | --hsts-preload | --hsts-force-replace-backend) — not both"
                .to_owned(),
            "got --hsts-disabled together with one of the enabling flags".to_owned(),
        ));
    }
    if disabled {
        return Ok(Some(HstsConfig {
            enabled: Some(false),
            max_age: None,
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        }));
    }
    if !any_enabling {
        return Ok(None);
    }
    Ok(Some(HstsConfig {
        enabled: Some(true),
        // Substitute the canonical default at CLI-build time so the
        // resulting IPC payload renders end-to-end without the worker
        // having to re-apply a default. Mirrors the TOML loader's
        // substitution in `FileHstsConfig::to_proto`.
        max_age: max_age.or(Some(sozu_command_lib::config::DEFAULT_HSTS_MAX_AGE)),
        include_subdomains: if include_subdomains { Some(true) } else { None },
        preload: if preload { Some(true) } else { None },
        force_replace_backend: if force_replace_backend {
            Some(true)
        } else {
            None
        },
    }))
}

#[cfg(test)]
mod hsts_cli_tests {
    use super::*;
    use sozu_command_lib::config::DEFAULT_HSTS_MAX_AGE;

    #[test]
    fn no_flags_returns_none() {
        // No `--hsts-*` flags = inherit listener default.
        assert!(matches!(
            build_hsts_from_cli(None, false, false, false, false),
            Ok(None)
        ));
    }

    #[test]
    fn disabled_only_returns_some_disabled() {
        let out = build_hsts_from_cli(None, false, false, true, false)
            .expect("should validate")
            .expect("should be Some");
        assert_eq!(out.enabled, Some(false));
        assert_eq!(out.max_age, None);
        assert_eq!(out.include_subdomains, None);
        assert_eq!(out.preload, None);
        assert_eq!(out.force_replace_backend, None);
    }

    #[test]
    fn partial_enabling_substitutes_default_max_age() {
        // Operator opted into HSTS via --hsts-include-subdomains alone;
        // helper must substitute the canonical default so the worker
        // does not see a `max_age = None` and silently no-op the render.
        let out = build_hsts_from_cli(None, true, false, false, false)
            .expect("should validate")
            .expect("should be Some");
        assert_eq!(out.enabled, Some(true));
        assert_eq!(out.max_age, Some(DEFAULT_HSTS_MAX_AGE));
        assert_eq!(out.include_subdomains, Some(true));
        assert_eq!(out.force_replace_backend, None);
    }

    #[test]
    fn explicit_max_age_kept() {
        let out = build_hsts_from_cli(Some(63_072_000), true, true, false, false)
            .expect("should validate")
            .expect("should be Some");
        assert_eq!(out.max_age, Some(63_072_000));
        assert_eq!(out.preload, Some(true));
    }

    #[test]
    fn force_replace_backend_alone_enables_with_default_max_age() {
        // Setting --hsts-force-replace-backend on its own is also an
        // enabling flag — operator wants override semantics; the
        // canonical default max-age applies.
        let out = build_hsts_from_cli(None, false, false, false, true)
            .expect("should validate")
            .expect("should be Some");
        assert_eq!(out.enabled, Some(true));
        assert_eq!(out.max_age, Some(DEFAULT_HSTS_MAX_AGE));
        assert_eq!(out.force_replace_backend, Some(true));
    }

    #[test]
    fn disabled_with_force_replace_returns_args_needed() {
        match build_hsts_from_cli(None, false, false, true, true).unwrap_err() {
            CtlError::ArgsNeeded(_, _) => {}
            other => panic!("expected ArgsNeeded, got {other:?}"),
        }
    }

    #[test]
    fn disabled_with_enabling_flags_returns_args_needed() {
        match build_hsts_from_cli(Some(31_536_000), false, false, true, false).unwrap_err() {
            CtlError::ArgsNeeded(_, _) => {}
            other => panic!("expected ArgsNeeded, got {other:?}"),
        }
    }
}

/// Reject NUL / CR / LF / other C0 controls in a header value. HTAB
/// (`\x09`) is permitted per RFC 9110 §5.5 and matches the runtime
/// filter at `lib::protocol::mux::converter::call`.
fn header_value_has_control_byte(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&b| matches!(b, 0x00..=0x08 | 0x0A..=0x1F | 0x7F))
}

/// Header field names follow the RFC 9110 §5.1 `token` grammar: a
/// non-empty sequence of `tchar` bytes (alphanumeric plus a closed
/// punctuation list). HTAB and SP are NOT tchar — they belong to
/// field-VALUE grammar. Reusing `header_value_has_control_byte` for
/// keys would let `Host\t` slip through and produce an invalid header
/// line on the H1 backend wire.
fn is_valid_header_name(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    bytes.iter().all(|&b| {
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
    })
}

/// Validate that `s` is an entry of `Cluster.authorized_hashes` in either
/// form of `parse_authorized_hash` (`crates/command/src/basic_auth.rs`): the salted
/// `<user>:$hmac-sha256$<hex32>$<hex64>` or the legacy `<user>:<hex64>`.
/// The CLI keeps its stricter username alphabet, `[A-Za-z0-9_-]+`.
pub(crate) fn looks_like_authorized_hash(s: &str) -> bool {
    parse_authorized_hash(s).is_some_and(|entry| looks_like_username(entry.username()))
}

/// The username alphabet the CLI accepts, `[A-Za-z0-9_-]+`.
pub(crate) fn looks_like_username(username: &str) -> bool {
    !username.is_empty()
        && username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Load the content of an HTTP-answer file path. Returns `None` if the path is
/// `None`. Mirrors the logic in `crates/command/src/config.rs::read_http_answer_file`.
fn read_answer_path(path: &Option<PathBuf>) -> Result<Option<String>, CtlError> {
    let Some(path) = path else { return Ok(None) };
    let mut content = String::new();
    File::open(path)
        .and_then(|mut f| f.read_to_string(&mut content))
        .map_err(|io_error| CtlError::ResolvePath(path.display().to_string(), io_error))?;
    Ok(Some(content))
}

/// The value an `--X` / `--no-X` pair of `listener ... add|update` flags
/// gives a listener key: `Some(true)` for the first, `Some(false)` for the
/// second, `None` when neither is given, so the key is left out (`add`) or
/// left as it is (`update`). clap's `overrides_with` keeps only the last of
/// the two, so they never arrive together.
fn flag_pair(on: bool, off: bool) -> Option<bool> {
    debug_assert!(!(on && off), "clap must keep only the last of a flag pair");
    if on {
        Some(true)
    } else if off {
        Some(false)
    } else {
        None
    }
}

/// Fold the two `sozu listener ... update` flags for the PROXY protocol
/// sources into the patch field:
///
/// - `--clear-proxy-protocol-trusted-sources`: `Some` of an empty list, any
///   peer may send the header again;
/// - `--proxy-protocol-trusted-sources a,b`: `Some` of that list;
/// - neither: `None`, the listener keeps the list it has.
///
/// clap refuses the two flags together, and has checked each entry
/// (`parse_trusted_source` in `crates/bin/src/cli.rs`).
fn trusted_sources_patch(
    sources: Option<Vec<String>>,
    clear: bool,
) -> Option<ProxyProtocolTrustedSources> {
    debug_assert!(
        !(clear && sources.is_some()),
        "clap must refuse a list together with the flag that clears it"
    );
    if clear {
        Some(ProxyProtocolTrustedSources {
            sources: Vec::new(),
        })
    } else {
        sources.map(|sources| ProxyProtocolTrustedSources { sources })
    }
}

/// Build a [`CustomHttpAnswers`] proto from optional file-path arguments.
/// Returns `None` when every path argument is `None` (no-op on the listener).
#[allow(clippy::too_many_arguments)]
fn build_http_answers(
    answer_301: Option<PathBuf>,
    answer_401: Option<PathBuf>,
    answer_404: Option<PathBuf>,
    answer_408: Option<PathBuf>,
    answer_413: Option<PathBuf>,
    answer_421: Option<PathBuf>,
    answer_429: Option<PathBuf>,
    answer_502: Option<PathBuf>,
    answer_503: Option<PathBuf>,
    answer_504: Option<PathBuf>,
    answer_507: Option<PathBuf>,
) -> Result<Option<CustomHttpAnswers>, CtlError> {
    // Only produce the sub-message when at least one path was given.
    if answer_301.is_none()
        && answer_401.is_none()
        && answer_404.is_none()
        && answer_408.is_none()
        && answer_413.is_none()
        && answer_421.is_none()
        && answer_429.is_none()
        && answer_502.is_none()
        && answer_503.is_none()
        && answer_504.is_none()
        && answer_507.is_none()
    {
        return Ok(None);
    }
    Ok(Some(CustomHttpAnswers {
        answer_301: read_answer_path(&answer_301)?,
        answer_400: None, // not exposed via the CLI update verb
        answer_401: read_answer_path(&answer_401)?,
        answer_404: read_answer_path(&answer_404)?,
        answer_408: read_answer_path(&answer_408)?,
        answer_413: read_answer_path(&answer_413)?,
        answer_421: read_answer_path(&answer_421)?,
        answer_429: read_answer_path(&answer_429)?,
        answer_502: read_answer_path(&answer_502)?,
        answer_503: read_answer_path(&answer_503)?,
        answer_504: read_answer_path(&answer_504)?,
        answer_507: read_answer_path(&answer_507)?,
    }))
}

/// Keep only the frontends routing to `cluster_id`, alone or with others, mirroring the main
/// process's `FrontendFilters.cluster_id` semantics.
///
/// An HTTP/HTTPS frontend with no cluster id is a `Deny` rule: it routes to no
/// cluster at all, so it never matches.
fn retain_cluster_frontends(frontends: &mut ListedFrontends, cluster_id: &str) {
    frontends
        .http_frontends
        .retain(|frontend| frontend.routes_to(cluster_id));
    frontends
        .https_frontends
        .retain(|frontend| frontend.routes_to(cluster_id));
    frontends
        .tcp_frontends
        .retain(|frontend| frontend.cluster_id == cluster_id);
    frontends
        .udp_frontends
        .retain(|frontend| frontend.cluster_id == cluster_id);
}

#[cfg(test)]
mod tests {
    use sozu_command_lib::proto::command::{
        ClusterInformation, ClusterInformations, LoadBalancingAlgorithms, WorkerResponses,
    };
    use sozu_command_lib::state::ConfigState;

    use super::*;

    fn cluster(cluster_id: &str, sticky_session: bool) -> Cluster {
        Cluster {
            cluster_id: cluster_id.to_owned(),
            sticky_session,
            https_redirect: false,
            load_balancing: LoadBalancingAlgorithms::RoundRobin as i32,
            ..Default::default()
        }
    }

    fn clusters_response(clusters: Vec<Cluster>) -> ContentType {
        ContentType::Clusters(ClusterInformations {
            vec: clusters
                .into_iter()
                .map(|cluster| ClusterInformation {
                    configuration: Some(cluster),
                    ..Default::default()
                })
                .collect(),
        })
    }

    fn response_content(content_type: ContentType) -> ResponseContent {
        ResponseContent {
            content_type: Some(content_type),
        }
    }

    /// `sozu cluster h2` and `sozu cluster connection-attempts` change one field of the
    /// cluster that the main process gave them. One that compares latencies goes back on the
    /// verb that an older main process cannot decode: on the other one, it would compare
    /// connections from then on.
    ///
    /// TO SEE THIS RED: send `RequestType::AddCluster` from either command.
    #[test]
    fn a_cluster_read_back_goes_out_on_the_verb_of_its_metric() {
        use std::time::Duration;

        use sozu_command_lib::{
            channel::Channel,
            config::Config,
            proto::command::{LoadMetric, Request, Response, ResponseStatus},
        };

        let timed = Cluster {
            load_metric: Some(LoadMetric::RequestLatency as i32),
            ..cluster("app", false)
        };
        let id = || "app".to_owned();
        let sent_by = |command: &dyn Fn(&mut CommandManager) -> Result<(), CtlError>| {
            let (channel, mut main) = Channel::<Request, Response>::generate(4096, 65536).unwrap();
            main.blocking().unwrap();
            let found = clusters_response(vec![timed.to_owned()]);
            for content in [Some(response_content(found)), None] {
                main.write_message(&Response {
                    status: ResponseStatus::Ok as i32,
                    message: String::new(),
                    content,
                })
                .unwrap();
            }
            let mut manager = CommandManager {
                channel,
                timeout: Some(Duration::from_secs(5)),
                config: Config::default(),
                json: true,
            };
            command(&mut manager).expect("the main process answered");
            main.read_message().expect("the question");
            main.read_message().expect("the order").request_type
        };
        assert_eq!(
            sent_by(&|manager| manager.cluster_h2_command(ClusterH2Cmd::Enable { id: id() })),
            Some(RequestType::AddClusterWithRequestLatency(Cluster {
                http2: Some(true),
                ..timed.to_owned()
            }))
        );
        assert_eq!(
            sent_by(&|manager| {
                let attempts = 2;
                let set = ClusterConnectionAttemptsCmd::Set { id: id(), attempts };
                manager.cluster_connection_attempts_command(set)
            }),
            Some(RequestType::AddClusterWithRequestLatency(Cluster {
                max_connection_attempts: Some(2),
                ..timed.to_owned()
            }))
        );
    }

    /// `--method` reaches the order as given; unset it stays unset, which is
    /// the only method that `--mode tcp` takes.
    #[test]
    fn health_check_set_carries_the_probe_method() {
        use clap::Parser;

        use crate::cli::{Args, ClusterCmd, SubCmd};

        let method = |extra: &[&str]| {
            let mut argv = vec!["sozu", "cluster", "health-check", "set", "--id", "app"];
            argv.extend_from_slice(extra);
            let args = Args::try_parse_from(argv).expect("clap accepts the flags");
            let SubCmd::Cluster {
                cmd: ClusterCmd::HealthCheck { cmd },
            } = args.cmd
            else {
                panic!("expected cluster health-check");
            };
            HealthCheckSet::try_from(cmd)
                .map(|set| set.config.method)
                .map_err(|error| error.to_string())
        };

        assert_eq!(method(&[]), Ok(None));
        assert_eq!(
            method(&["--method", "HEAD"]),
            Ok(Some(HealthCheckMethod::Head as i32))
        );
        assert_eq!(
            method(&["--method", "GET"]),
            Ok(Some(HealthCheckMethod::Get as i32))
        );
        assert_eq!(method(&["--mode", "tcp"]), Ok(None));
        let refused = method(&["--mode", "tcp", "--method", "HEAD"])
            .expect_err("a TCP probe sends no request");
        assert!(refused.contains("HTTP mode only"), "{refused}");
    }

    /// The flags of a probe inside TLS, and what they become. No diagnostic quotes the
    /// file that `--ca-file` names.
    ///
    /// TO SEE THIS RED: give `HealthCheckTlsOptions` the defaults in
    /// `HealthCheckSet::try_from`, or do not bound `read_ca_file`.
    #[test]
    fn health_check_set_carries_the_tls_client() {
        use clap::Parser;
        use sozu_command_lib::proto::command::{BackendTlsVerification, HealthCheckAlpn};

        use crate::cli::{Args, ClusterCmd, SubCmd};

        let set = |extra: &[&str]| {
            let mut argv = vec!["sozu", "cluster", "health-check", "set", "--id", "app"];
            argv.extend_from_slice(extra);
            let args = Args::try_parse_from(argv).expect("clap accepts the flags");
            let SubCmd::Cluster {
                cmd: ClusterCmd::HealthCheck { cmd },
            } = args.cmd
            else {
                panic!("expected cluster health-check");
            };
            HealthCheckSet::try_from(cmd)
                .map(|set| set.config)
                .map_err(|error| error.to_string())
        };
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../lib/assets");
        let ca = format!("{assets}/mtls/ca-cert.pem");
        let key = format!("{assets}/tests/key-1y.pem");

        let https = set(&[
            "--tls",
            "--sni",
            "app.internal",
            "--ca-file",
            &ca,
            "--alpn",
            "h2",
        ])
        .expect("a check");
        assert_eq!(https.mode(), HealthCheckMode::Https);
        assert_eq!(https.alpn, Some(HealthCheckAlpn::H2 as i32));
        let tls = https.tls.expect("a client");
        assert_eq!(tls.server_name.as_deref(), Some("app.internal"));
        assert_eq!(tls.verification(), BackendTlsVerification::CaCertificates);
        assert_eq!(tls.ca_certificates, [std::fs::read_to_string(&ca).unwrap()]);

        let handshake = set(&["--mode", "tcp", "--tls", "--verify", "none"]).expect("a check");
        assert_eq!(handshake.mode(), HealthCheckMode::Tls);
        let tls = handshake.tls.expect("a client");
        assert_eq!(tls.verification(), BackendTlsVerification::None);
        assert!(tls.server_name.is_none() && tls.ca_certificates.is_empty());

        for extra in [&["--tls"][..], &["--tls", "--verify", "required"]] {
            let tls = set(extra).expect("a check").tls.expect("a client");
            assert_eq!(tls.verification(), BackendTlsVerification::SystemRoots);
            assert!(tls.ca_certificates.is_empty(), "{extra:?}");
        }

        let directory = tempfile::tempdir().expect("a directory");
        let large = directory.path().join("large.pem");
        let bundle = tls_bundle_over_the_bound(&ca);
        std::fs::write(&large, bundle).expect("writable");
        let large = large.to_str().expect("a path");
        for (extra, reason) in [
            (&["--sni", "app.internal"][..], "--tls"),
            (&["--ca-file", &ca], "--tls"),
            (&["--mode", "https"], "--tls"),
            (&["--mode", "tls"], "--tls"),
            (&["--tls", "--verify", "none", "--ca-file", &ca], "no use"),
            (
                &["--mode", "tcp", "--tls", "--ca-file", &ca, "--alpn", "h2"],
                "alpn",
            ),
            (&["--tls", "--ca-file", &key], "must hold PEM certificates"),
            (&["--tls", "--ca-file", large], "exceeds 65536 bytes"),
            (
                &["--tls", "--ca-file", "/nonexistent"],
                "could not read --ca-file",
            ),
            (
                &[
                    "--tls",
                    "--verify",
                    "none",
                    "--header-file",
                    "Authorization=/nonexistent",
                ],
                "headers",
            ),
        ] {
            let refused = set(extra).expect_err(reason);
            assert!(refused.contains(reason), "{extra:?}: {refused}");
            assert!(!refused.contains("BEGIN"), "{refused}");
        }
    }

    /// The certificate of `ca`, over and over, past what a health check may hold.
    fn tls_bundle_over_the_bound(ca: &str) -> String {
        let pem = std::fs::read_to_string(ca).expect("a certificate");
        pem.repeat(sozu_command_lib::config::HEALTH_CHECK_MAX_CA_BYTES / pem.len() + 2)
    }

    #[test]
    fn finds_cluster_configuration_from_direct_cluster_response() {
        let found = find_cluster_configuration(
            clusters_response(vec![cluster("other", false), cluster("target", true)]),
            "target",
        );

        assert_eq!(found.map(|cluster| cluster.sticky_session), Some(true));
    }

    #[test]
    fn finds_cluster_configuration_from_main_worker_response() {
        let mut map = BTreeMap::new();
        map.insert(
            "0".to_owned(),
            response_content(clusters_response(vec![cluster("target", true)])),
        );
        map.insert(
            "main".to_owned(),
            response_content(clusters_response(vec![cluster("target", false)])),
        );

        let found = find_cluster_configuration(
            ContentType::WorkerResponses(WorkerResponses { map }),
            "target",
        );

        assert_eq!(found.map(|cluster| cluster.sticky_session), Some(false));
    }

    #[test]
    fn falls_back_to_worker_cluster_response_when_main_is_absent() {
        let mut map = BTreeMap::new();
        map.insert(
            "0".to_owned(),
            response_content(clusters_response(vec![cluster("target", true)])),
        );

        let found = find_cluster_configuration(
            ContentType::WorkerResponses(WorkerResponses { map }),
            "target",
        );

        assert_eq!(
            found.map(|cluster| cluster.cluster_id),
            Some("target".to_owned())
        );
    }

    #[test]
    fn does_not_fall_back_to_worker_when_main_is_present() {
        let mut map = BTreeMap::new();
        map.insert(
            "0".to_owned(),
            response_content(clusters_response(vec![cluster("target", true)])),
        );
        map.insert(
            "main".to_owned(),
            response_content(clusters_response(vec![cluster("other", false)])),
        );

        let found = find_cluster_configuration(
            ContentType::WorkerResponses(WorkerResponses { map }),
            "target",
        );

        assert!(found.is_none());
    }

    #[test]
    fn returns_none_when_cluster_is_missing() {
        let found =
            find_cluster_configuration(clusters_response(vec![cluster("other", false)]), "target");

        assert!(found.is_none());
    }

    #[test]
    fn accepts_canonical_user_hex64() {
        assert!(looks_like_authorized_hash(
            "admin:2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        ));
    }

    #[test]
    fn accepts_salted_entry() {
        assert!(looks_like_authorized_hash(
            "admin:$hmac-sha256$30313233343536373839616263646566$\
             5945231bef724058f9df21601ffaa010c173a273ea6801e43efc711dac850b82"
        ));
    }

    #[test]
    fn rejects_salted_entry_with_short_salt() {
        assert!(!looks_like_authorized_hash(
            "admin:$hmac-sha256$3031$\
             5945231bef724058f9df21601ffaa010c173a273ea6801e43efc711dac850b82"
        ));
    }

    #[test]
    fn rejects_missing_colon() {
        assert!(!looks_like_authorized_hash("admin"));
    }

    #[test]
    fn rejects_short_hex_tail() {
        assert!(!looks_like_authorized_hash("admin:deadbeef"));
    }

    #[test]
    fn rejects_uppercase_hex() {
        assert!(!looks_like_authorized_hash(
            "admin:2BB80D537B1DA3E38BD30361AA855686BDE0EACD7162FEF6A25FE97BF527A25B"
        ));
    }

    #[test]
    fn rejects_empty_username() {
        assert!(!looks_like_authorized_hash(
            ":2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        ));
    }

    #[test]
    fn rejects_non_alnum_username() {
        assert!(!looks_like_authorized_hash(
            "admin user:2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        ));
    }

    /// A main process that predates `FrontendFilters.cluster_id` decodes the
    /// request without it and lists every cluster. The CLI-side fallback must
    /// turn that reply into exactly what an up-to-date main process returns.
    #[test]
    fn retain_cluster_frontends_matches_main_process_filter() {
        let mut state = ConfigState::default();
        for (cluster_id, hostname, port) in [
            (Some("wanted"), "wanted.example.com", 6379u16),
            (Some("other"), "other.example.com", 6380),
            // a `Deny` frontend: routes to no cluster
            (None, "denied.example.com", 6381),
        ] {
            for request in [
                RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: cluster_id.map(ToOwned::to_owned),
                    hostname: hostname.to_owned(),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                }),
                RequestType::AddHttpsFrontend(RequestHttpFrontend {
                    cluster_id: cluster_id.map(ToOwned::to_owned),
                    hostname: hostname.to_owned(),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                }),
            ] {
                state
                    .dispatch(&request.into())
                    .expect("add http(s) frontend");
            }
            let Some(cluster_id) = cluster_id else {
                continue;
            };
            for request in [
                RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: cluster_id.to_owned(),
                    address: SocketAddress::new_v4(0, 0, 0, 0, port),
                    ..Default::default()
                }),
                RequestType::AddUdpFrontend(RequestUdpFrontend {
                    cluster_id: cluster_id.to_owned(),
                    address: SocketAddress::new_v4(0, 0, 0, 0, port + 1000),
                    ..Default::default()
                }),
            ] {
                state
                    .dispatch(&request.into())
                    .expect("add tcp/udp frontend");
            }
        }

        // what an old main process answers: tag 5 is dropped on decode
        let mut old_reply = state.list_frontends(FrontendFilters::default());
        assert_eq!(
            old_reply.http_frontends.len(),
            3,
            "the old reply must carry other clusters' and `Deny` frontends"
        );
        retain_cluster_frontends(&mut old_reply, "wanted");

        let new_reply = state.list_frontends(FrontendFilters {
            cluster_id: Some("wanted".to_owned()),
            ..Default::default()
        });
        assert_eq!(old_reply, new_reply);
        for count in [
            new_reply.http_frontends.len(),
            new_reply.https_frontends.len(),
            new_reply.tcp_frontends.len(),
            new_reply.udp_frontends.len(),
        ] {
            assert_eq!(count, 1, "one frontend of `wanted` per protocol");
        }
    }
}

#[cfg(test)]
mod path_tests {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    use super::*;

    /// TO SEE THIS RED: return `to_string_lossy` from `join_path`. Measured: a
    /// path that holds the replacement character.
    #[test]
    fn a_path_that_cannot_be_sent_is_refused() {
        let latin1 = Path::new(OsStr::from_bytes(b"/srv/caf\xe9"));
        let error = join_path(latin1, "state.json").expect_err("the path is not UTF-8");
        assert!(error.to_string().contains("is not UTF-8"), "{error}");
    }
}

#[cfg(test)]
mod backend_order_tests {
    use clap::Parser;

    use super::*;
    use crate::cli::{Args, SubCmd};

    fn add(options: &[&str]) -> Result<AddBackend, clap::Error> {
        let mut argv = vec!["sozu", "backend", "add", "--id", "app"];
        argv.extend(["--backend-id", "app-0", "--address", "127.0.0.1:8080"]);
        argv.extend(options);
        let SubCmd::Backend { cmd } = Args::try_parse_from(argv)?.cmd else {
            panic!("`backend add` is another command");
        };
        match backend_order(cmd) {
            RequestType::AddBackend(order) => Ok(order),
            other => panic!("`backend add` sends {other:?}"),
        }
    }

    /// A backend added without `--weight` weighs as much as one of the
    /// configuration file without `weight`, and the option sets any weight a
    /// file can.
    ///
    /// TO SEE THIS RED: send `LoadBalancingParams::default()` in
    /// `backend_order`, as before.
    #[test]
    fn backend_add_sends_the_weight_of_its_option_or_the_one_of_a_file() {
        for (options, weight) in [
            (&[][..], 100),
            (&["--weight", "30"], 30),
            (&["--weight", "0"], 0),
            (&["--weight", "255"], 255),
        ] {
            assert_eq!(
                add(options)
                    .expect("a valid command")
                    .load_balancing_parameters,
                Some(LoadBalancingParams { weight }),
                "{options:?}"
            );
        }
        for refused in ["256", "-1", "heavy"] {
            assert!(add(&["--weight", refused]).is_err(), "--weight {refused}");
        }
    }
}

#[cfg(test)]
mod flag_pair_tests {
    use super::*;

    /// An `--X` / `--no-X` pair folds into the three states of a listener
    /// key: on, off, or absent. Absent matters for
    /// `elide_client_forwarding_headers`, whose default is on: a listener
    /// added without either flag must not carry `false`.
    ///
    /// To SEE THIS RED: make the last branch of `flag_pair` answer
    /// `Some(false)`.
    #[test]
    fn a_flag_pair_folds_into_on_off_or_absent() {
        assert_eq!(flag_pair(true, false), Some(true));
        assert_eq!(flag_pair(false, true), Some(false));
        assert_eq!(flag_pair(false, false), None);
    }
}

#[cfg(test)]
mod trusted_sources_cli_tests {
    use super::*;

    /// The two `listener ... update` flags fold into the three states of the
    /// patch field: absent keeps the list, a list replaces it, and the clear
    /// flag sends an empty list, which is a value and not an absence.
    ///
    /// To SEE THIS RED: make the `clear` branch of `trusted_sources_patch`
    /// answer `None`. `--clear-proxy-protocol-trusted-sources` then changes
    /// nothing on the listener.
    #[test]
    fn the_update_flags_fold_into_keep_replace_or_clear() {
        assert_eq!(trusted_sources_patch(None, false), None);
        assert_eq!(
            trusted_sources_patch(Some(vec!["192.0.2.7".to_owned()]), false),
            Some(ProxyProtocolTrustedSources {
                sources: vec!["192.0.2.7".to_owned()],
            })
        );
        assert_eq!(
            trusted_sources_patch(None, true),
            Some(ProxyProtocolTrustedSources {
                sources: Vec::new(),
            })
        );
    }
}

#[cfg(test)]
mod match_header_cli_tests {
    use super::*;
    use sozu_command_lib::proto::command::{HeaderMatchKind, HeaderPredicate};

    /// The frontend of an `add` command.
    fn added(cmd: HttpFrontendCmd) -> HttpFrontendArgs {
        match cmd {
            HttpFrontendCmd::Add(frontend) => frontend,
            other => panic!("not an add: {other:?}"),
        }
    }

    /// `frontend http add --path-equals-path <value>` builds an `EQUALS_PATH`
    /// frontend, and `--path-equals` still builds an `EQUALS` one.
    ///
    /// To SEE THIS RED: drop `path_equals_path` from the
    /// `PathRule::from_cli_options` call of `build_http_frontend_add`: the
    /// frontend then carries the default prefix rule, which matches every
    /// path of the hostname.
    #[test]
    fn the_path_equals_path_flag_builds_a_path_only_equals_frontend() {
        use clap::Parser;
        use sozu_command_lib::proto::command::PathRule;

        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: HttpFrontendCmd,
        }
        let build = |args: &[&str]| {
            let mut argv = vec![
                "frontend",
                "add",
                "--address",
                "127.0.0.1:8080",
                "--hostname",
                "example.com",
            ];
            argv.extend_from_slice(args);
            argv.push("deny");
            let Wrapper { cmd } = Wrapper::try_parse_from(argv).expect("the flags must parse");
            build_http_frontend_add(added(cmd))
                .expect("the frontend must build")
                .path
        };
        assert_eq!(
            build(&["--path-equals-path", "/admin"]),
            PathRule::equals_path("/admin")
        );
        assert_eq!(
            build(&["--path-equals", "/admin"]),
            PathRule::equals("/admin")
        );
    }

    /// `frontend http add --redirect answer --answer-status <code>` builds an
    /// answer frontend, clusterless or not, and a mismatch is refused before
    /// anything is sent (sozu-proxy/sozu#1962).
    #[test]
    fn answer_status_flag_builds_an_answer_frontend_or_is_refused() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: HttpFrontendCmd,
        }
        let build = |args: &[&str]| {
            let mut argv = vec![
                "frontend",
                "add",
                "--address",
                "127.0.0.1:8080",
                "--hostname",
                "example.com",
            ];
            argv.extend_from_slice(args);
            let Wrapper { cmd } = Wrapper::try_parse_from(argv).expect("the flags must parse");
            build_http_frontend_add(added(cmd))
        };

        for (args, cluster_id) in [
            (
                &[
                    "--redirect",
                    "answer",
                    "--answer-status",
                    "500",
                    "id",
                    "route",
                ][..],
                Some("route"),
            ),
            (
                &["--redirect", "ANSWER", "--answer-status", "503", "deny"][..],
                None,
            ),
        ] {
            let front = build(args).expect("a consistent answer frontend must build");
            assert_eq!(
                front.redirect,
                Some(sozu_command_lib::proto::command::RedirectPolicy::Answer as i32)
            );
            assert!(matches!(front.answer_status, Some(500 | 503)));
            assert_eq!(front.cluster_id.as_deref(), cluster_id);
            assert!(matches!(
                RequestType::add_http_frontend(front),
                RequestType::AddHttpFrontendWithAnswer(_)
            ));
        }
        for args in [
            &["--redirect", "answer", "id", "route"][..],
            &["--answer-status", "500", "id", "route"][..],
            &[
                "--redirect",
                "forward",
                "--answer-status",
                "404",
                "id",
                "route",
            ][..],
            &[
                "--redirect",
                "answer",
                "--answer-status",
                "502",
                "id",
                "route",
            ][..],
        ] {
            assert!(
                matches!(build(args), Err(CtlError::ArgsNeeded(..))),
                "{args:?} must be refused"
            );
        }
    }

    /// Weights that share nothing, or that nobody can follow, stop at the command line:
    /// a share without a weight or without a cluster, a cluster named twice, only
    /// weights of 0, or a redirect beside them. The list of a cluster has the
    /// frontends that it shares (sozu-proxy/sozu#2009).
    ///
    /// TO SEE THIS RED: in `build_http_frontend_add`, do not call
    /// `validate_weighted_clusters`. Or in `retain_cluster_frontends`, compare
    /// `cluster_id`.
    #[test]
    fn weighted_clusters_are_checked_before_they_go_out() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: HttpFrontendCmd,
        }
        let build = |args: &str| {
            let command = "frontend add --address 127.0.0.1:8080 --hostname example.com";
            let argv = command.split(' ').chain(args.split(' '));
            let Wrapper { cmd } =
                Wrapper::try_parse_from(argv).map_err(|error| error.to_string())?;
            build_http_frontend_add(added(cmd)).map_err(|error| error.to_string())
        };
        for (args, reason) in [
            ("weighted", "CLUSTER=WEIGHT"),
            ("weighted blue", "'blue' has no weight"),
            ("weighted =5", "the cluster id is empty"),
            ("weighted blue=-1", "invalid weight '-1'"),
            ("weighted blue=4294967296", "invalid weight '4294967296'"),
            ("weighted blue=1 blue=2", "twice"),
            ("weighted blue=0 green=0", "weight"),
            ("--redirect permanent weighted blue=1", "redirect"),
        ] {
            let said = build(args).expect_err(args);
            assert!(said.contains(reason), "{args}: {said}");
        }

        let mut listed = ListedFrontends {
            http_frontends: vec![build("weighted blue=1 green=0").expect("two clusters")],
            ..Default::default()
        };
        listed.https_frontends = listed.http_frontends.to_owned();
        for (cluster_id, count) in [("blue", 1), ("green", 1), ("red", 0)] {
            let mut kept = listed.to_owned();
            retain_cluster_frontends(&mut kept, cluster_id);
            assert_eq!(kept.http_frontends.len(), count, "{cluster_id}");
            assert_eq!(kept.https_frontends.len(), count, "{cluster_id}");
        }
    }

    /// `frontend http add --priority <N>` and its HTTPS twin send the frontend
    /// on the verb that a worker without the field cannot decode, whatever the
    /// other flags call for. A negative value is a value, not an unknown flag,
    /// and 0 keeps the verb of the other flags (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `build_http_frontend_add`, build the frontend with
    /// `priority: None`. Or remove `allow_negative_numbers` from the flag
    /// (`crates/bin/src/cli.rs`): `--priority -5` is then refused.
    #[test]
    fn the_priority_flag_sends_the_frontend_on_the_priority_verb() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: HttpFrontendCmd,
        }
        let parse = |args: &[&str]| {
            let mut argv = vec![
                "frontend",
                "add",
                "--address",
                "127.0.0.1:8080",
                "--hostname",
                "example.com",
            ];
            argv.extend_from_slice(args);
            argv.push("deny");
            Wrapper::try_parse_from(argv)
        };
        let build = |args: &[&str]| {
            let Wrapper { cmd } =
                parse(args).unwrap_or_else(|error| panic!("{args:?} must parse: {error}"));
            build_http_frontend_add(added(cmd))
                .unwrap_or_else(|error| panic!("{args:?} must build: {error}"))
        };

        for (flags, http_verb, https_verb) in [
            (
                &[][..],
                RequestType::AddHttpFrontend as fn(RequestHttpFrontend) -> RequestType,
                RequestType::AddHttpsFrontend as fn(RequestHttpFrontend) -> RequestType,
            ),
            (
                &["--redirect", "silent_close"],
                RequestType::AddHttpFrontendWithSilentClose,
                RequestType::AddHttpsFrontendWithSilentClose,
            ),
            (
                &["--match-header", "present=X-Canary"],
                RequestType::AddHttpFrontendWithHeaderPredicates,
                RequestType::AddHttpsFrontendWithHeaderPredicates,
            ),
            (
                &["--redirect", "answer", "--answer-status", "403"],
                RequestType::AddHttpFrontendWithAnswer,
                RequestType::AddHttpsFrontendWithAnswer,
            ),
        ] {
            let without = build(flags);
            assert_eq!(without.priority, None, "{flags:?}");
            for (given, priority) in [("10", 10), ("-5", -5), ("-2147483648", i32::MIN)] {
                let front = build(&[flags, &["--priority", given]].concat());
                let expected = RequestHttpFrontend {
                    priority: Some(priority),
                    ..without.to_owned()
                };
                assert_eq!(
                    RequestType::add_http_frontend(front.to_owned()),
                    RequestType::AddHttpFrontendWithPriority(expected.to_owned()),
                    "{flags:?} --priority {given}"
                );
                assert_eq!(
                    RequestType::add_https_frontend(front),
                    RequestType::AddHttpsFrontendWithPriority(expected),
                    "HTTPS, {flags:?} --priority {given}"
                );
            }
            for front in [without, build(&[flags, &["--priority", "0"]].concat())] {
                assert_eq!(
                    RequestType::add_http_frontend(front.to_owned()),
                    http_verb(front.to_owned()),
                    "{flags:?}"
                );
                assert_eq!(
                    RequestType::add_https_frontend(front.to_owned()),
                    https_verb(front),
                    "HTTPS, {flags:?}"
                );
            }
        }
        for refused in ["high", "1.5", "2147483648"] {
            assert!(parse(&["--priority", refused]).is_err(), "{refused}");
        }
    }

    /// `--redirect` takes the values of the file, in any case, and refuses the
    /// others with the message of the file.
    ///
    /// TO SEE THIS RED: remove the arms `found` and `permanent_redirect` from
    /// `parse_redirect_policy` (`crates/command/src/config.rs`). Measured:
    /// `--redirect found: CreateFrontend(InvalidRedirectPolicy("found"))`.
    #[test]
    fn the_redirect_flag_takes_the_values_of_the_file() {
        use clap::Parser;
        use sozu_command_lib::proto::command::{RedirectPolicy, RedirectScheme};

        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: HttpFrontendCmd,
        }
        let build = |policy: &str, scheme: &str| {
            let Wrapper { cmd } = Wrapper::try_parse_from([
                "frontend",
                "add",
                "--address",
                "127.0.0.1:8080",
                "--hostname",
                "example.com",
                "--redirect",
                policy,
                "--redirect-scheme",
                scheme,
                "deny",
            ])
            .expect("the flags must parse");
            build_http_frontend_add(added(cmd))
        };

        for (value, policy) in [
            ("permanent", RedirectPolicy::Permanent),
            ("found", RedirectPolicy::Found),
            ("see_other", RedirectPolicy::SeeOther),
            ("temporary_redirect", RedirectPolicy::TemporaryRedirect),
            ("Permanent_Redirect", RedirectPolicy::PermanentRedirect),
        ] {
            let front = build(value, "use-https")
                .unwrap_or_else(|error| panic!("--redirect {value}: {error:?}"));
            assert_eq!(front.redirect, Some(policy as i32));
            assert_eq!(front.redirect_scheme, Some(RedirectScheme::UseHttps as i32));
        }
        let refused = |policy, scheme| build(policy, scheme).expect_err("refused").to_string();
        let error = refused("fund", "use-https");
        assert!(
            error.contains("'fund'") && error.contains("\"found\""),
            "the error names the value and the accepted ones, got: {error}"
        );
        let error = refused("found", "https");
        assert!(
            error.contains("'https'") && error.contains("use-https"),
            "the error names the value and the accepted ones, got: {error}"
        );
    }

    fn parse(raw: &[&str]) -> Result<Vec<HeaderPredicate>, CtlError> {
        parse_match_headers(&raw.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    /// sozu-proxy/sozu#1253: `--match-header <match>=<name>[=<value>]`,
    /// the value keeping any further `=`.
    #[test]
    fn match_header_flags_parse_into_predicates() {
        let predicates = parse(&[
            "exact=X-Canary=a=b",
            "REGEX=X-Region=eu-.*",
            "present=X-Beta",
        ])
        .expect("valid flags must parse");
        assert_eq!(
            predicates,
            vec![
                HeaderPredicate {
                    name: "X-Canary".to_owned(),
                    kind: HeaderMatchKind::Exact as i32,
                    value: Some("a=b".to_owned()),
                },
                HeaderPredicate {
                    name: "X-Region".to_owned(),
                    kind: HeaderMatchKind::Regex as i32,
                    value: Some("eu-.*".to_owned()),
                },
                HeaderPredicate {
                    name: "X-Beta".to_owned(),
                    kind: HeaderMatchKind::Present as i32,
                    value: None,
                },
            ]
        );
    }

    #[test]
    fn unusable_match_header_flags_are_refused() {
        for raw in [
            "X-Canary",
            "equals=X-Canary=1",
            "exact=X-Canary",
            "present=X-Canary=1",
            "exact=Host=example.com",
            "present=cookie",
        ] {
            assert!(
                matches!(parse(&[raw]), Err(CtlError::ArgsNeeded(..))),
                "{raw} must be refused"
            );
        }
    }
}
