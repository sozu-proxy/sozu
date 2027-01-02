//! What a `sozu` command sends to the main process, and what it says to the
//! operator beside the answer.
//!
//! Each test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`) against a peer
//! that holds the command socket in place of a main process, keeps the requests
//! and gives the answers of the test. No proxy, no port: not `#[ignore]`d.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    os::unix::net::UnixListener,
    path::Path,
    process::{Command, Output, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use clap::CommandFactory;
use mio::net::UnixStream;
use nix::pty::openpty;
use sozu::cli::Args;
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        AggregatedCapabilities, Capabilities, Capability, CertificateAndKey,
        CertificatesWithFingerprints, Header, HeaderMatchKind, HeaderPosition, HeaderPredicate,
        HstsConfig, HttpsListenerConfig, ListedFrontends, ListenersList, PathRule, RedirectPolicy,
        RedirectScheme, ReplaceHttpFrontend, Request, RequestHttpFrontend, Response,
        ResponseStatus, RulePosition, SocketAddress, TlsVersion, WeightedCluster,
        request::RequestType, response_content::ContentType,
    },
};

/// A peer that holds the command socket in place of a main process. It answers
/// one request with each of the answers of a test, then it closes the
/// connection.
struct MainProcess {
    directory: tempfile::TempDir,
    requests: JoinHandle<Vec<RequestType>>,
}

impl MainProcess {
    fn answering(answers: Vec<Response>) -> Self {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket = directory.path().join("command.sock");
        fs::write(
            directory.path().join("config.toml"),
            format!("command_socket = {socket:?}\n"),
        )
        .expect("write the configuration");
        let listener = UnixListener::bind(&socket).expect("hold the command socket");
        listener.set_nonblocking(true).expect("nonblocking accept");

        let requests = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "the command did not connect");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept the command: {error}"),
                }
            };
            let mut channel: Channel<Response, Request> =
                Channel::new(UnixStream::from_std(stream), 16_384, 163_840);
            channel.blocking().expect("a blocking channel");
            answers
                .iter()
                .map(|answer| {
                    let request = channel
                        .read_message_blocking_timeout(Some(Duration::from_secs(10)))
                        .expect("the request of the command");
                    channel.write_message(answer).expect("answer the command");
                    request.request_type.expect("a request of a known type")
                })
                .collect()
        });
        Self {
            directory,
            requests,
        }
    }

    /// The command `sozu` with `arguments`, which talks to this main process.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sozu"));
        command
            .arg("--config")
            .arg(self.directory.path().join("config.toml"))
            .args(["--timeout", "10000"])
            .args(arguments);
        command
    }
}

/// Run one `sozu` command from `directory` and return the request it sent with
/// its output.
fn sozu(directory: &Path, arguments: &[&str]) -> (RequestType, Output) {
    let done = Response::new(ResponseStatus::Ok, "done".into(), None);
    sozu_answered(directory, arguments, done)
}

/// [`sozu`], with the answer of the main process.
fn sozu_answered(directory: &Path, arguments: &[&str], answer: Response) -> (RequestType, Output) {
    let main_process = MainProcess::answering(vec![answer]);
    let output = main_process
        .command(arguments)
        .current_dir(directory)
        .output()
        .expect("run sozu");
    let said = [output.stdout.as_slice(), &output.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    let request = main_process
        .requests
        .join()
        .unwrap_or_else(|_| panic!("{arguments:?} sends no request: {said}"))
        .remove(0);
    assert!(
        output.status.success(),
        "{arguments:?} fails although it was answered: {said}"
    );
    (request, output)
}

/// The TLS versions of a certificate are sent, since a worker counts them when
/// it compares two certificates, and no handshake reads them: the command says
/// so on its standard error. It says nothing when none is given.
///
/// TO SEE THIS RED: remove the calls to `warn_of_certificate_versions`
/// (`crates/bin/src/ctl/request_builder.rs`). Measured: an empty standard
/// error.
#[test]
fn the_tls_versions_of_a_certificate_are_said_to_have_no_effect() {
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/assets");
    for command in [
        &[
            "certificate",
            "add",
            "--certificate",
            "certificate.pem",
            "--certificate-chain",
            "certificate_chain.pem",
            "--key",
            "key.pem",
        ][..],
        &[
            "certificate",
            "replace",
            "--new-certificate",
            "certificate.pem",
            "--new-certificate-chain",
            "certificate_chain.pem",
            "--new-key",
            "key.pem",
            "--old-certificate",
            "local-certificate.pem",
        ],
    ] {
        for versions in [&["--tls-versions", "TLS_V13"][..], &[]] {
            let arguments = [command, &["--address", "127.0.0.1:8443"], versions].concat();

            let (request, output) = sozu(&assets, &arguments);

            let certificate = match request {
                RequestType::AddCertificate(add) => add.certificate,
                RequestType::ReplaceCertificate(replace) => replace.new_certificate,
                other => panic!("{arguments:?} sent {other:?}"),
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            if versions.is_empty() {
                assert!(certificate.versions.is_empty());
                assert_eq!(stderr, "", "{arguments:?}");
            } else {
                assert_eq!(certificate.versions, [TlsVersion::TlsV13 as i32]);
                assert!(
                    stderr.contains("warning: --tls-versions has no effect on a certificate"),
                    "{arguments:?} says that the versions do nothing, got: {stderr}"
                );
            }
        }
    }
}

/// `sozu listener https add` without `--tls-versions` asks for a listener that
/// accepts TLS 1.2 and TLS 1.3, not for one without any version, which the
/// workers refuse.
///
/// TO SEE THIS RED: in `ListenerBuilder::to_tls`
/// (`crates/command/src/config.rs`), take an empty list as it is. Measured:
/// `left: []`.
#[test]
fn a_listener_added_without_tls_versions_accepts_the_default_ones() {
    let directory = tempfile::tempdir().expect("tempdir");
    let add = ["listener", "https", "add", "-a", "127.0.0.1:8443"];

    let (request, _) = sozu(directory.path(), &add);

    let RequestType::AddHttpsListener(listener) = request else {
        panic!("the command adds an HTTPS listener, got {request:?}");
    };
    assert_eq!(
        listener.versions,
        [TlsVersion::TlsV12 as i32, TlsVersion::TlsV13 as i32]
    );
}

/// The main process opens the file a command names, from its own working
/// directory: each of the three commands that name one sends an absolute path,
/// which starts from the directory the command is typed in.
///
/// TO SEE THIS RED: in `CommandManager::load_state` and
/// `CommandManager::reload_configuration`
/// (`crates/bin/src/ctl/request_builder.rs`), send the path as it is typed.
/// Measured: `left: "state.json"`.
#[test]
fn a_relative_path_starts_from_the_directory_of_the_command() {
    let directory = tempfile::tempdir().expect("tempdir");
    let typed_in = directory.path().canonicalize().expect("canonical path");
    let sent = |arguments: &[&str]| match sozu(&typed_in, arguments).0 {
        RequestType::SaveState(path)
        | RequestType::LoadState(path)
        | RequestType::ReloadConfiguration(path) => path,
        other => panic!("{arguments:?} sent {other:?}"),
    };
    let here = |name: &str| typed_in.join(name).display().to_string();

    for command in [&["state", "load"][..], &["state", "save"], &["reload"]] {
        let sent = |file: &str| sent(&[command, &["--file", file]].concat());
        assert_eq!(sent("state.json"), here("state.json"), "{command:?}");
        assert_eq!(sent("../state.json"), here("../state.json"), "{command:?}");
        assert_eq!(sent("/srv/state.json"), "/srv/state.json", "{command:?}");
    }
    assert_eq!(sent(&["reload"]), "", "no path: the configuration in use");
}

/// What a command prints ends up in files, in tickets and in the logs of what
/// ran it: no list prints a private key, although the main process sends it to
/// root and to the user Sōzu runs as.
///
/// TO SEE THIS RED: print `content_type` as it came in
/// `ResponseContent::display` (`crates/command/src/proto/display.rs`).
#[test]
fn no_list_prints_a_private_key() {
    let key = "-----BEGIN PRIVATE KEY-----";
    let listener = HttpsListenerConfig {
        address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
        key: Some(key.to_owned()),
        ..Default::default()
    };
    let certificate = CertificateAndKey {
        certificate: include_str!("../../lib/assets/certificate.pem").to_owned(),
        key: key.to_owned(),
        ..Default::default()
    };
    let listeners = ContentType::ListenersList(ListenersList {
        https_listeners: BTreeMap::from([("127.0.0.1:8443".to_owned(), listener)]),
        ..Default::default()
    });
    let certificates = ContentType::CertificatesWithFingerprints(CertificatesWithFingerprints {
        certs: BTreeMap::from([("fingerprint".to_owned(), certificate)]),
        ..Default::default()
    });
    let directory = tempfile::tempdir().expect("tempdir");

    for (arguments, content, says_that_it_has_one) in [
        (&["listener", "list"][..], &listeners, true),
        (&["--json", "listener", "list"], &listeners, true),
        // The text is a table of names and dates.
        (&["certificate", "list"], &certificates, false),
        (&["--json", "certificate", "list"], &certificates, true),
    ] {
        let answer = Response::new(
            ResponseStatus::Ok,
            "done".into(),
            Some(content.to_owned().into()),
        );

        let (_, output) = sozu_answered(directory.path(), arguments, answer);

        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(!printed.contains("PRIVATE KEY"), "{arguments:?}: {printed}");
        assert_eq!(
            printed.contains("[redacted]"),
            says_that_it_has_one,
            "{arguments:?}: {printed}"
        );
    }
}

/// `sozu frontend http add --priority` and its HTTPS twin each send the verb of
/// their protocol, with the priority (sozu-proxy/sozu#1963).
///
/// To SEE THIS RED: in `CommandManager::https_frontend_command`
/// (`crates/bin/src/ctl/request_builder.rs`), send the frontend with
/// `RequestType::AddHttpsFrontend`. The main process would still move it to its
/// verb, but one that predates the field would drop the priority in silence.
#[test]
fn a_frontend_added_with_a_priority_is_sent_on_the_priority_verb() {
    let directory = tempfile::tempdir().expect("tempdir");
    let sent = |protocol: &str| {
        let add = [
            "frontend",
            protocol,
            "add",
            "--address",
            "127.0.0.1:8080",
            "--hostname",
            "example.com",
            "--priority",
            "-5",
            "id",
            "app",
        ];
        sozu(directory.path(), &add).0
    };

    match sent("http") {
        RequestType::AddHttpFrontendWithPriority(front) => assert_eq!(front.priority, Some(-5)),
        other => panic!("the HTTP frontend went out as {other:?}"),
    }
    match sent("https") {
        RequestType::AddHttpsFrontendWithPriority(front) => assert_eq!(front.priority, Some(-5)),
        other => panic!("the HTTPS frontend went out as {other:?}"),
    }
}

/// The replacement that `sozu frontend <protocol> replace` sends with `options`,
/// the cluster being the last of them, and whether it is on the HTTPS verb.
fn replacement(protocol: &str, options: &[&str]) -> (ReplaceHttpFrontend, bool) {
    let directory = tempfile::tempdir().expect("tempdir");
    let replace = [
        "frontend",
        protocol,
        "replace",
        "--address",
        "127.0.0.1:8080",
        "--hostname",
        "example.com",
    ];
    match sozu(directory.path(), &[&replace, options].concat()).0 {
        RequestType::ReplaceHttpFrontend(replace) => (replace, false),
        RequestType::ReplaceHttpsFrontend(replace) => (replace, true),
        other => panic!("{options:?} went out as {other:?}"),
    }
}

/// `sozu frontend http replace` and its HTTPS twin each send the verb of their
/// protocol, with every option of `add` (sozu-proxy/sozu#2181).
///
/// TO SEE THIS RED: in `CommandManager::http_frontend_command`
/// (`crates/bin/src/ctl/request_builder.rs`), send a replacement with
/// `RequestType::add_http_frontend`, or with the verb of HTTPS.
#[test]
fn a_replacement_goes_out_whole_on_the_verb_of_its_protocol() {
    let options = "--path-prefix /api --method GET --tags owner=a --redirect answer \
                   --answer-status 503 --priority -5 --redirect-scheme use-https \
                   --redirect-template moved --rewrite-host new.example.com \
                   --rewrite-path /v2 --rewrite-port 8443 --required-auth \
                   --header request=X-Env=prod --match-header exact=X-Canary=1 \
                   --hsts-max-age 60 --hsts-include-subdomains --hsts-preload \
                   --hsts-force-replace-backend id app";
    let options: Vec<_> = options.split_whitespace().collect();
    let frontend = RequestHttpFrontend {
        cluster_id: Some("app".to_owned()),
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: "example.com".to_owned(),
        path: PathRule::prefix("/api"),
        method: Some("GET".to_owned()),
        position: RulePosition::Tree.into(),
        tags: BTreeMap::from([("owner".to_owned(), "a".to_owned())]),
        redirect: Some(RedirectPolicy::Answer.into()),
        redirect_scheme: Some(RedirectScheme::UseHttps.into()),
        redirect_template: Some("moved".to_owned()),
        rewrite_host: Some("new.example.com".to_owned()),
        rewrite_path: Some("/v2".to_owned()),
        rewrite_port: Some(8443),
        required_auth: Some(true),
        headers: vec![Header {
            position: HeaderPosition::Request.into(),
            key: "X-Env".to_owned(),
            val: "prod".to_owned(),
        }],
        hsts: Some(HstsConfig {
            enabled: Some(true),
            max_age: Some(60),
            include_subdomains: Some(true),
            preload: Some(true),
            force_replace_backend: Some(true),
        }),
        header_predicates: vec![HeaderPredicate {
            name: "X-Canary".to_owned(),
            kind: HeaderMatchKind::Exact.into(),
            value: Some("1".to_owned()),
        }],
        answer_status: Some(503),
        priority: Some(-5),
        weighted_clusters: Vec::new(),
    };
    let expected = ReplaceHttpFrontend {
        frontend,
        current_cluster_id: None,
    };

    assert_eq!(
        replacement("http", &options),
        (expected.to_owned(), false),
        "HTTP"
    );
    assert_eq!(replacement("https", &options), (expected, true), "HTTPS");
}

/// `weighted` names the clusters that share the requests of a frontend, with their
/// weights. Both protocols send them on the verb that an older worker refuses, `add` as
/// `replace`, and `sozu frontend list` shows them as they were typed
/// (sozu-proxy/sozu#2009).
///
/// TO SEE THIS RED: in `parse_weighted_cluster` (`crates/bin/src/cli.rs`), split at the
/// first `=`. Or in `CommandManager::https_frontend_command`
/// (`crates/bin/src/ctl/request_builder.rs`), send `RequestType::ReplaceHttpsFrontend`.
#[test]
fn the_clusters_that_share_a_frontend_go_out_with_their_weights() {
    let directory = tempfile::tempdir().expect("tempdir");
    let sent = |protocol: &str, verb: &str| {
        let options = "--address 127.0.0.1:8080 --hostname example.com --required-auth \
                       weighted blue=95 a=b=0 green=5";
        let options = options.split_whitespace();
        let arguments: Vec<_> = ["frontend", protocol, verb]
            .into_iter()
            .chain(options)
            .collect();
        sozu(directory.path(), &arguments).0
    };
    let front = RequestHttpFrontend {
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: "example.com".to_owned(),
        path: PathRule::prefix(""),
        position: RulePosition::Tree.into(),
        required_auth: Some(true),
        weighted_clusters: vec![
            WeightedCluster::new("blue", 95),
            WeightedCluster::new("a=b", 0),
            WeightedCluster::new("green", 5),
        ],
        ..Default::default()
    };
    let replacement = ReplaceHttpFrontend {
        frontend: front.to_owned(),
        current_cluster_id: None,
    };
    assert_eq!(
        sent("http", "add"),
        RequestType::AddHttpFrontendWithWeightedClusters(front.to_owned())
    );
    assert_eq!(
        sent("https", "add"),
        RequestType::AddHttpsFrontendWithWeightedClusters(front.to_owned())
    );
    assert_eq!(
        sent("http", "replace"),
        RequestType::ReplaceHttpFrontendWithWeightedClusters(replacement.to_owned())
    );
    assert_eq!(
        sent("https", "replace"),
        RequestType::ReplaceHttpsFrontendWithWeightedClusters(replacement)
    );

    let listed = ListedFrontends {
        http_frontends: vec![front],
        ..Default::default()
    };
    let list = ["frontend", "list", "--http"];
    let answer = |listed| {
        let content = ContentType::FrontendList(listed).into();
        Response::new(ResponseStatus::Ok, "listed".to_owned(), Some(content))
    };
    let (_, output) = sozu_answered(directory.path(), &list, answer(listed));
    let said = String::from_utf8_lossy(&output.stdout);
    for share in ["blue=95", "a=b=0", "green=5"] {
        assert!(said.contains(share), "no {share}: {said}");
    }
}

/// `--position` names the position that the frontend holds, `tree` if it is left
/// out: the main process refuses another one (sozu-proxy/sozu#2181).
///
/// TO SEE THIS RED: in `build_http_frontend_replace`
/// (`crates/bin/src/ctl/request_builder.rs`), leave `position` out. Or make `pre`
/// the default of the option (`crates/bin/src/cli.rs`).
#[test]
fn a_replacement_names_the_position_of_the_frontend() {
    for (option, position) in [
        (&[][..], RulePosition::Tree),
        (&["--position", "tree"], RulePosition::Tree),
        (&["--position", "pre"], RulePosition::Pre),
        (&["--position", "post"], RulePosition::Post),
        // As the main process and the configuration file write it.
        (&["--position", "PRE"], RulePosition::Pre),
    ] {
        let (sent, _) = replacement("http", &[option, &["id", "app"]].concat());
        assert_eq!(sent.frontend.position(), position, "{option:?}");
    }
}

/// `--current-cluster` lets a frontend move to another cluster, and an empty
/// value names a frontend that has none. `deny` gives the frontend no cluster, as
/// it does in `add` (sozu-proxy/sozu#2181).
///
/// TO SEE THIS RED: in `build_http_frontend_replace`
/// (`crates/bin/src/ctl/request_builder.rs`), send `current_cluster_id: None`, or
/// filter out an empty one. Or make an empty identifier of `ClusterId::Deny`
/// (`crates/bin/src/cli.rs`).
#[test]
fn a_replacement_names_the_cluster_it_leaves_and_the_one_it_takes() {
    let clusters = |options: &[&str]| {
        let (sent, _) = replacement("https", options);
        (sent.current_cluster_id, sent.frontend.cluster_id)
    };
    let some = |cluster: &str| Some(cluster.to_owned());

    assert_eq!(clusters(&["id", "new"]), (None, some("new")));
    assert_eq!(
        clusters(&["--current-cluster", "old", "id", "new"]),
        (some("old"), some("new"))
    );
    assert_eq!(
        clusters(&["--current-cluster", "", "id", "new"]),
        (some(""), some("new"))
    );
    assert_eq!(
        clusters(&["--current-cluster", "old", "deny"]),
        (some("old"), None)
    );
}

/// `add` and `replace` share their options, except the two that only a
/// replacement has. The help of `replace` warns that an option left out is lost
/// (sozu-proxy/sozu#2181).
///
/// TO SEE THIS RED: move `position` from `HttpFrontendCmd::Replace` to
/// `HttpFrontendArgs` (`crates/bin/src/cli.rs`).
#[test]
fn the_options_of_a_replacement_are_not_options_of_an_add() {
    let command = Args::command();
    for protocol in ["http", "https"] {
        let help = |verb: &str| {
            command
                .find_subcommand("frontend")
                .and_then(|frontend| frontend.find_subcommand(protocol))
                .and_then(|protocol| protocol.find_subcommand(verb))
                .unwrap_or_else(|| panic!("no `sozu frontend {protocol} {verb}`"))
                .to_owned()
        };
        let options = |verb: &str| {
            help(verb)
                .get_arguments()
                .filter_map(|argument| argument.get_long().map(str::to_owned))
                .collect::<BTreeSet<_>>()
        };

        let mut expected = options("add");
        for option in ["position", "current-cluster"] {
            assert!(expected.insert(option.to_owned()), "`add` has --{option}");
        }
        assert_eq!(options("replace"), expected, "{protocol}");

        let said = help("replace").render_help().to_string();
        assert!(
            said.contains("without --required-auth, a protected frontend becomes open"),
            "{said}"
        );
        assert!(
            !said.contains("remove the frontend"),
            "--priority still says to remove the frontend: {said}"
        );
        let said = help("add").render_help().to_string();
        assert!(
            !said.contains("remove the frontend"),
            "--priority still says to remove the frontend: {said}"
        );
    }
}

/// The help says what `--path-equals` compares, an exact value and not a regex, and
/// what `--request-timeout` bounds, the head of a request and not its body.
///
/// TO SEE THIS RED: write "regex" again in the help of `path_equals`, or "a complete
/// request" in that of `request_timeout` (`crates/bin/src/cli.rs`).
#[test]
fn the_help_of_an_exact_path_and_of_the_request_timeout_is_right() {
    let command = Args::command();
    let help = |path: &[&str], option: &str| {
        path.iter()
            .fold(&command, |command, name| {
                command
                    .find_subcommand(name)
                    .unwrap_or_else(|| panic!("no `{name}` in {path:?}"))
            })
            .get_arguments()
            .find(|argument| argument.get_long() == Some(option))
            .and_then(|argument| argument.get_help())
            .unwrap_or_else(|| panic!("no help of --{option} in {path:?}"))
            .to_string()
    };
    for protocol in ["http", "https"] {
        for verb in ["add", "replace", "remove"] {
            let said = help(&["frontend", protocol, verb], "path-equals");
            assert!(
                said.contains("exactly") && !said.contains("regex"),
                "{said}"
            );
        }
        for verb in ["add", "update"] {
            let said = help(&["listener", protocol, verb], "request-timeout");
            assert!(said.contains("the head of an HTTP/1.1 request"), "{said}");
        }
    }
}

/// `sozu frontend list` shows the priority of a frontend, in the table and in
/// JSON (sozu-proxy/sozu#1963).
///
/// To SEE THIS RED: remove the priority column from `http_frontends_table`
/// (`crates/command/src/proto/display.rs`).
#[test]
fn the_list_of_the_frontends_gives_their_priority() {
    let front = |priority| RequestHttpFrontend {
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: "example.com".to_owned(),
        priority: Some(priority),
        ..Default::default()
    };
    let frontends = ContentType::FrontendList(ListedFrontends {
        http_frontends: vec![front(1234)],
        https_frontends: vec![front(-5678)],
        ..Default::default()
    });
    let directory = tempfile::tempdir().expect("tempdir");
    let printed = |arguments: &[&str]| {
        let content = Some(frontends.to_owned().into());
        let answer = Response::new(ResponseStatus::Ok, "done".into(), content);
        let (_, output) = sozu_answered(directory.path(), arguments, answer);
        String::from_utf8(output.stdout).expect("text")
    };

    let table = printed(&["frontend", "list"]);
    for shown in ["priority", " 1234 ", " -5678 "] {
        assert!(table.contains(shown), "{shown:?} is not in\n{table}");
    }
    let json = printed(&["--json", "frontend", "list"]);
    for shown in [r#""priority": 1234"#, r#""priority": -5678"#] {
        assert!(json.contains(shown), "{shown:?} is not in\n{json}");
    }
}

/// `sozu capabilities` names who does not know a capability, and a worker that said
/// nothing is one of them. In JSON, its place says that it said nothing.
///
/// TO SEE THIS RED: in `describe_capabilities`
/// (`crates/command/src/proto/display.rs`), take a worker without capabilities for one
/// that knows them all.
#[test]
fn the_capabilities_name_who_does_not_know() {
    let all = Capabilities::of_this_build;
    let older = Capabilities {
        known: vec![Capability::HeaderPredicates.into()],
    };
    let workers = [(0, Some(all())), (1, Some(older)), (2, None)];
    let directory = tempfile::tempdir().expect("tempdir");
    let printed = |workers: &[(u32, Option<Capabilities>)], arguments: &[&str]| {
        let answer = AggregatedCapabilities::new(all(), workers.to_vec());
        let content = Some(ContentType::AggregatedCapabilities(answer).into());
        let answer = Response::new(ResponseStatus::Ok, "done".into(), content);
        let (request, output) = sozu_answered(directory.path(), arguments, answer);
        assert!(matches!(request, RequestType::QueryCapabilities(_)));
        String::from_utf8(output.stdout).expect("text")
    };
    let cells = |table: &str, capability: &str| -> Vec<String> {
        let line = table.lines().find(|line| line.contains(capability));
        let line = line.unwrap_or_else(|| panic!("{capability} is not in\n{table}"));
        let cells = line.split('│').map(str::trim);
        cells
            .filter(|cell| !cell.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    };

    let table = printed(&workers, &["capabilities"]);
    assert_eq!(
        cells(&table, "header-predicates"),
        ["header-predicates", "no", "worker 2"]
    );
    assert_eq!(
        cells(&table, "weighted-clusters"),
        ["weighted-clusters", "no", "worker 1, worker 2"]
    );
    assert!(table.contains("No answer from worker 2"), "{table}");

    let table = printed(&workers[..2], &["capabilities"]);
    assert_eq!(
        cells(&table, "header-predicates"),
        ["header-predicates", "yes"]
    );
    assert!(!table.contains("No answer"), "{table}");

    let json = printed(&workers, &["--json", "capabilities"]);
    let json: serde_json::Value = serde_json::from_str(&json).expect("JSON");
    let answer = &json["AGGREGATED_CAPABILITIES"];
    assert_eq!(answer["common"], serde_json::Value::Null);
    assert_eq!(
        answer["workers"][1]["capabilities"]["known"],
        serde_json::json!(["HEADER_PREDICATES"])
    );
    assert_eq!(answer["workers"][2]["worker_id"], 2);
    assert_eq!(
        answer["workers"][2]["capabilities"],
        serde_json::Value::Null
    );
}

/// Two answers to tell from each other.
fn two_answers() -> Vec<Response> {
    ["first", "second"]
        .map(|message| Response::new(ResponseStatus::Ok, message.into(), None))
        .into()
}

/// What `sozu --json metrics get` writes is one JSON document, for a program to
/// read.
///
/// TO SEE THIS RED: in `CommandManager::get_metrics`
/// (`crates/bin/src/ctl/command.rs`), write `termion::cursor::Save` before the
/// answer. Measured: `left: "\u{1b}[s{}\n"`.
#[test]
fn the_metrics_in_json_are_nothing_but_json() {
    let directory = tempfile::tempdir().expect("tempdir");

    let (request, output) = sozu(directory.path(), &["--json", "metrics", "get"]);

    assert!(matches!(request, RequestType::QueryMetrics(_)));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "{}\n");
}

/// A refused query of the metrics ends the command with an error, as any other
/// refused order does.
///
/// TO SEE THIS RED: in `CommandManager::get_metrics`
/// (`crates/bin/src/ctl/command.rs`), display a `Failure` as an answer.
/// Measured: the command ends with the exit code 0.
#[test]
fn a_refused_query_of_the_metrics_is_an_error() {
    let refusal = Response::new(ResponseStatus::Failure, "no such worker".into(), None);
    let main_process = MainProcess::answering(vec![refusal]);

    let output = main_process
        .command(&["metrics", "get"])
        .output()
        .expect("run sozu");

    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no such worker"), "it says why: {stderr}");
}

/// `sozu metrics get --refresh` writes one answer after the other to a file or
/// to a program, without the escape sequences of a terminal, and says on its
/// standard error that the main process left.
///
/// TO SEE THIS RED: in `CommandManager::get_metrics`
/// (`crates/bin/src/ctl/command.rs`), clear the screen without asking
/// `is_terminal`. Measured: `\u{1b}[2J\u{1b}[1;1H` between the two answers.
#[test]
fn refreshed_metrics_hold_no_escape_sequence_outside_a_terminal() {
    let main_process = MainProcess::answering(two_answers());

    let output = main_process
        .command(&["metrics", "get", "--refresh", "0"])
        .output()
        .expect("run sozu");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.ends_with("Success: first\nNo content\nSuccess: second\nNo content\n"),
        "{stdout:?}"
    );
    assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
    assert!(!output.status.success(), "the main process left");
    assert!(!output.stderr.is_empty(), "and the command says so");
}

/// On a terminal, `sozu metrics get --refresh` clears the screen for the next
/// answer, once this answer is there: the last one is still on the screen, above
/// the error, when the main process leaves.
///
/// TO SEE THIS RED: in `CommandManager::get_metrics`
/// (`crates/bin/src/ctl/command.rs`), clear the screen before the query.
/// Measured: `\u{1b}[2J\u{1b}[1;1H` after the last answer too.
#[test]
fn refreshed_metrics_take_the_place_of_the_last_ones_on_a_terminal() {
    let main_process = MainProcess::answering(two_answers());
    let terminal = openpty(None, None).expect("a terminal");

    let mut command = main_process.command(&["metrics", "get", "--refresh", "0"]);
    let mut process = command
        .stdout(terminal.slave)
        .stderr(Stdio::null())
        .spawn()
        .expect("run sozu");
    // It holds the terminal too, which ends with the last process that does.
    drop(command);
    let mut screen = Vec::new();
    // Linux ends the reads of a terminal that nobody holds with an error.
    let _ = File::from(terminal.master).read_to_end(&mut screen);
    process.wait().expect("the end of sozu");

    let screen = String::from_utf8_lossy(&screen);
    let clear = "\u{1b}[2J\u{1b}[1;1H";
    assert!(
        screen.ends_with(&format!(
            "Success: first\r\nNo content\r\n{clear}Success: second\r\nNo content\r\n"
        )),
        "{screen:?}"
    );
}

/// The main process gives a worker ten seconds to answer, so a command without
/// `--timeout` waits for more than the second it used to: it printed `Timeout is
/// reached` for an order that succeeded.
///
/// TO SEE THIS RED: set `DEFAULT_CTL_COMMAND_TIMEOUT`
/// (`crates/command/src/config.rs`) to 1000. Measured: `Timeout is reached: 1s`.
#[test]
fn a_command_waits_for_an_order_that_takes_more_than_a_second() {
    let directory = tempfile::tempdir().expect("tempdir");
    let socket = directory.path().join("command.sock");
    let config = directory.path().join("config.toml");
    fs::write(&config, format!("command_socket = {socket:?}\n")).expect("write the configuration");
    let listener = UnixListener::bind(&socket).expect("hold the command socket");
    thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept the command");
        let mut channel: Channel<Response, Request> =
            Channel::new(UnixStream::from_std(stream), 16_384, 163_840);
        channel.blocking().expect("a blocking channel");
        channel.read_message().expect("the request of the command");
        let processing = Response::new(ResponseStatus::Processing, "processing".into(), None);
        channel.write_message(&processing).expect("a first answer");
        thread::sleep(Duration::from_millis(1_500));
        // Fails if the command has left, which the test sees by itself.
        let _ = channel.write_message(&Response::new(ResponseStatus::Ok, "done".into(), None));
    });

    let output = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .arg("--config")
        .arg(&config)
        .args(["listener", "https", "add", "--address", "127.0.0.1:8443"])
        .output()
        .expect("run sozu");
    let said = [output.stdout.as_slice(), &output.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    assert!(output.status.success(), "the command gave up: {said}");
}

/// A command that Sōzu refuses to send, or cannot finish, says why. Whatever the
/// reason, it asked to choose between two arguments: `Please provide either one,
/// cluster not found OR a`.
///
/// TO SEE THIS RED: give `CtlError::ArgsNeeded` (`crates/bin/src/ctl/mod.rs`) the
/// text above, or return it for the two others.
#[test]
fn a_command_that_cannot_be_sent_says_what_is_wrong() {
    let without_a_cluster = Response::new(ResponseStatus::Ok, "queried".into(), None);
    for (arguments, answers, expected) in [
        (
            "cluster add --id a --load-balancing-policy random --https-redirect-port 0",
            vec![],
            "expected TCP port in 1..=65535: got https_redirect_port=0",
        ),
        (
            "certificate remove --address 127.0.0.1:8443",
            vec![],
            "please provide one of the two, the path to the certificate or the fingerprint of \
             the certificate",
        ),
        (
            "cluster h2 enable --id a",
            vec![without_a_cluster],
            "cluster \"a\" not found",
        ),
    ] {
        let main_process = MainProcess::answering(answers);
        let mut command = main_process.command(&arguments.split(' ').collect::<Vec<_>>());
        let output = command.output().expect("run sozu");
        let said = [output.stdout.as_slice(), &output.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(
            said.lines().any(|line| line == expected),
            "{arguments:?} does not say {expected:?}: {said}"
        );
        assert!(!output.status.success(), "{arguments:?} succeeds");
    }
}
