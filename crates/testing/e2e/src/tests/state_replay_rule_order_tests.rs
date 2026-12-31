//! End-to-end coverage for the order in which a worker receives the rules it
//! already had again.
//!
//! A worker appends the rules it receives, and which rule answers depends on
//! that order: in the trie a method-less `EQUALS`, `REGEX` or `REGEX_PATH`
//! rule loses to a later match of its hostname (`TreeSelection::offer`,
//! `crates/proto/src/router/mod.rs`), and the `PRE` rules of an address, like its
//! `POST` rules, answer with the first match whatever its hostname
//! (`Router::lookup`). The main process kept its frontends in a map sorted by
//! route key and replayed them in that order to every worker it built from its
//! state: a restarted worker, the worker of a `sozu upgrade`, and the workers
//! fed by `sozu state load`. A worker kept them the same way in its own state,
//! and replayed them in that order into a listener added back on an address
//! whose last listener had been removed. A configuration whose running worker
//! protected `/admin` then handed the next router the open rule first, and
//! `/admin` answered without credentials.
//!
//! Each pair below is declared the documented way, and against its key order:
//! on `tree.test` an open `REGEX /.*` then a protected `EQUALS /admin` (`=`
//! sorts before `R`), on `regex-path.test` an open `REGEX /.*` then a
//! protected `REGEX_PATH /admin.*` (`Q` sorts before `R`), on `pre.test` a
//! protected `PRE /admin` then an open `PRE /` (`/` sorts before `/admin`).
//! The last three pairs span two hostnames: a protected `PRE /admin` on
//! `app.cross` then an open `PRE /` on `*.cross`, the same on `app.rx` then
//! the regex hostname `/[a-z]+/.rx`, and a protected `POST /admin` on
//! `app.post` then an open `POST /` on `*` (`*` and `/` sort before letters).
//! `Worker::upgrade` builds the next worker from
//! `ConfigState::produce_initial_state`, the replay every one of the main
//! process paths uses. A listener added back is replayed by
//! `Worker::notify_add_http_listener` and `Worker::notify_add_https_listener`
//! (`crates/proto/src/server.rs`) from the worker's own state.
//!
//! The frontends that wait for a listener can be replaced while it is away, and each keeps
//! its place (`ConfigState::replace_frontend_in`, `crates/command/src/state.rs`). Added
//! last instead, the first rule of a pair would answer after the second one once the
//! listener is added back, and `/admin` would answer without credentials.
//!
//! A frontend with a priority depends on none of that: it answers before the ones of its
//! hostname that rank below it, whatever the order the worker received them in
//! (sozu-proxy/sozu#1963). The last two tests declare a protected `EQUALS /admin` of
//! priority 10 before an open `REGEX /.*`, the order that leaves `/admin` open without the
//! priority, and expect the running worker, the worker whose listener was removed and added
//! back, and the worker built from the state to protect it.
//!
//! ## Test list
//! 1. [`test_a_worker_built_from_the_state_keeps_protecting_admin`]
//! 2. [`test_an_http_listener_added_back_keeps_protecting_admin`]
//! 3. [`test_an_https_listener_added_back_keeps_protecting_admin`]
//! 4. [`test_an_http_rule_replaced_without_its_listener_keeps_protecting_admin`]
//! 5. [`test_an_https_rule_replaced_without_its_listener_keeps_protecting_admin`]
//! 6. [`test_an_http_priority_keeps_protecting_admin`]
//! 7. [`test_an_https_priority_keeps_protecting_admin`]

use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, Cluster, DeactivateListener,
        ListenerType, PathRule, RemoveListener, ReplaceHttpFrontend, RequestHttpFrontend,
        ResponseStatus, RulePosition, request::RequestType,
    },
};

use super::tests::create_local_address;
use crate::{
    mock::{
        aggregator::SimpleAggregator,
        async_backend::BackendHandle as AsyncBackend,
        client::Client,
        https_client::{build_https_client, resolve_prepared_request},
    },
    port_registry::attach_reserved_http_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

pub(super) const CLUSTER: &str = "state_replay_cluster";

/// The hostnames, each with the path a client may reach without credentials.
const HOSTNAMES: [(&str, &str); 6] = [
    ("tree.test", "/x"),
    ("regex-path.test", "/x"),
    ("pre.test", "/x"),
    ("app.cross", "/x"),
    ("app.rx", "/x"),
    ("app.post", "/x"),
];

/// A frontend of [`CLUSTER`] on `front_address`, protected or open.
pub(super) fn front(
    front_address: SocketAddr,
    hostname: &str,
    path: PathRule,
    position: RulePosition,
    protected: bool,
) -> RequestHttpFrontend {
    RequestHttpFrontend {
        hostname: hostname.to_owned(),
        path,
        position: position.into(),
        required_auth: protected.then_some(true),
        ..Worker::default_http_frontend(CLUSTER, front_address)
    }
}

/// The frontends of [`HOSTNAMES`] in the order an operator declares them, most
/// specific last in the trie and first in the `PRE` and `POST` lists. The last
/// three pairs put a rule of another hostname in the same list: `*.cross`, the
/// regex hostname `/[a-z]+/.rx` and `*` match `app.cross`, `app.rx` and
/// `app.post`.
fn frontends(front_address: SocketAddr) -> [RequestHttpFrontend; 12] {
    [
        front(
            front_address,
            "tree.test",
            PathRule::regex("/.*"),
            RulePosition::Tree,
            false,
        ),
        front(
            front_address,
            "tree.test",
            PathRule::equals("/admin"),
            RulePosition::Tree,
            true,
        ),
        front(
            front_address,
            "regex-path.test",
            PathRule::regex("/.*"),
            RulePosition::Tree,
            false,
        ),
        front(
            front_address,
            "regex-path.test",
            PathRule::regex_path("/admin.*"),
            RulePosition::Tree,
            true,
        ),
        front(
            front_address,
            "pre.test",
            PathRule::prefix("/admin"),
            RulePosition::Pre,
            true,
        ),
        front(
            front_address,
            "pre.test",
            PathRule::prefix("/"),
            RulePosition::Pre,
            false,
        ),
        front(
            front_address,
            "app.cross",
            PathRule::prefix("/admin"),
            RulePosition::Pre,
            true,
        ),
        front(
            front_address,
            "*.cross",
            PathRule::prefix("/"),
            RulePosition::Pre,
            false,
        ),
        front(
            front_address,
            "app.rx",
            PathRule::prefix("/admin"),
            RulePosition::Pre,
            true,
        ),
        front(
            front_address,
            "/[a-z]+/.rx",
            PathRule::prefix("/"),
            RulePosition::Pre,
            false,
        ),
        front(
            front_address,
            "app.post",
            PathRule::prefix("/admin"),
            RulePosition::Post,
            true,
        ),
        front(
            front_address,
            "*",
            PathRule::prefix("/"),
            RulePosition::Post,
            false,
        ),
    ]
}

/// The cluster every frontend routes to: Basic auth `admin:secret`.
pub(super) fn protected_cluster() -> Cluster {
    Cluster {
        authorized_hashes: vec![
            sozu_command_lib::basic_auth::hash_password("admin", b"secret")
                .expect("a salted entry"),
        ],
        www_authenticate: Some("Basic realm=\"sozu\"".to_owned()),
        ..Worker::default_cluster(CLUSTER)
    }
}

pub(super) fn authorization() -> String {
    format!("Basic {}", STANDARD.encode(b"admin:secret"))
}

/// The status line of `GET path` on `hostname`, on a fresh connection.
pub(super) fn status(
    front_address: SocketAddr,
    hostname: &str,
    path: &str,
    credentials: bool,
) -> String {
    let authorization = if credentials {
        format!("Authorization: {}\r\n", authorization())
    } else {
        String::new()
    };
    let mut client = Client::new(
        format!("STATE-ORDER-{hostname}{path}"),
        front_address,
        format!(
            "GET {path} HTTP/1.1\r\nHost: {hostname}\r\n{authorization}Connection: close\r\n\r\n"
        ),
    );
    client.connect();
    client.send();
    let response = client
        .receive_until_eof(Duration::from_secs(3))
        .unwrap_or_default();
    response.lines().next().unwrap_or_default().to_owned()
}

/// Whether every hostname refuses `/admin` without credentials, serves it with
/// them, and serves its open path.
fn admin_is_protected(front_address: SocketAddr, phase: &str) -> bool {
    let mut protected = true;
    for (hostname, open_path) in HOSTNAMES {
        let without = status(front_address, hostname, "/admin", false);
        let with = status(front_address, hostname, "/admin", true);
        let open = status(front_address, hostname, open_path, false);
        println!(
            "STATE-ORDER {phase}: {hostname} /admin without credentials: {without:?}, with: {with:?}, {open_path}: {open:?}"
        );
        protected &= without.starts_with("HTTP/1.1 401")
            && with.starts_with("HTTP/1.1 200")
            && open.starts_with("HTTP/1.1 200");
    }
    protected
}

/// A worker with one active HTTP listener on `front_address`, [`CLUSTER`] with
/// one backend on `back_address`, and the frontends of [`HOSTNAMES`].
fn http_worker(name: &str, front_address: SocketAddr, back_address: SocketAddr) -> Worker {
    http_worker_with(name, front_address, back_address, &frontends(front_address))
}

/// [`http_worker`], with `frontends` in the order given, each on the verb it calls for.
pub(super) fn http_worker_with(
    name: &str,
    front_address: SocketAddr,
    back_address: SocketAddr,
    frontends: &[RequestHttpFrontend],
) -> Worker {
    let (config, mut listeners, state) = Worker::empty_config();
    attach_reserved_http_listener(&mut listeners, front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpListener(
        ListenerBuilder::new_http(front_address.into())
            .to_http(None)
            .expect("could not build the http listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(protected_cluster()));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    for front in frontends {
        worker.send_proxy_request_type(RequestType::add_http_frontend(front.to_owned()));
    }
    worker.read_to_last();
    worker
}

/// Deactivate the listener on `front_address`, remove it, add it back with
/// `add` and activate it, the way `sozu listener <protocol> deactivate`,
/// `remove`, `add` and `activate` do. Returns `true` when the worker answered
/// every order `Ok`.
pub(super) fn remove_and_add_back(
    worker: &mut Worker,
    front_address: SocketAddr,
    proxy: ListenerType,
    add: RequestType,
) -> bool {
    remove_and_add_back_around(worker, front_address, proxy, add, Vec::new())
}

/// [`remove_and_add_back`], with orders to accept as well while the listener is away.
fn remove_and_add_back_around(
    worker: &mut Worker,
    front_address: SocketAddr,
    proxy: ListenerType,
    add: RequestType,
    meanwhile: Vec<RequestType>,
) -> bool {
    let away = [
        RequestType::DeactivateListener(DeactivateListener {
            interface: None,
            address: front_address.into(),
            proxy: proxy.into(),
            to_scm: false,
        }),
        RequestType::RemoveListener(RemoveListener {
            interface: None,
            address: front_address.into(),
            proxy: proxy.into(),
        }),
    ];
    let back = [
        add,
        RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front_address.into(),
            proxy: proxy.into(),
            from_scm: false,
        }),
    ];
    let mut all_ok = true;
    for order in away.into_iter().chain(meanwhile).chain(back) {
        worker.send_proxy_request_type(order);
        all_ok &= worker
            .read_proxy_response()
            .is_some_and(|response| response.status == ResponseStatus::Ok as i32);
    }
    println!("STATE-ORDER: {proxy:?} listener removed and added back, every answer ok={all_ok}");
    all_ok
}

/// `front`, with a tag that it did not have.
fn tagged(front: RequestHttpFrontend) -> ReplaceHttpFrontend {
    ReplaceHttpFrontend {
        current_cluster_id: front.cluster_id.to_owned(),
        frontend: RequestHttpFrontend {
            tags: BTreeMap::from([("owner".to_owned(), "sozu".to_owned())]),
            ..front
        },
    }
}

/// To SEE THIS RED: in `fronts_in_replay_order` (`crates/command/src/state.rs`),
/// rank every frontend without its arrival number (`let arrival: Option<u64>
/// = None;`), so the rules are replayed in route-key order again. The running
/// worker still protects `/admin` on every hostname, and the upgraded one
/// serves it without credentials on every one. (Pushing the `http_fronts`
/// values in map order from `ConfigState::generate_requests` instead trips
/// that function's debug postcondition before the upgraded worker starts.)
fn try_a_worker_built_from_the_state_keeps_protecting_admin() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("STATE-ORDER", front_address, back_address);

    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let live = admin_is_protected(front_address, "live");
    let mut upgraded = worker.upgrade("STATE-ORDER-UPGRADED");
    let after_upgrade = admin_is_protected(front_address, "upgraded");

    upgraded.soft_stop();
    let stopped = worker.wait_for_server_stop() && upgraded.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!("STATE-ORDER: live={live} after_upgrade={after_upgrade} stopped={stopped}");
    if live && after_upgrade && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_a_worker_built_from_the_state_keeps_protecting_admin() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "state replay: a worker built from the state receives the path rules of a hostname in the order they were added",
            try_a_worker_built_from_the_state_keeps_protecting_admin,
        ),
        State::Success,
    );
}

/// To SEE THIS RED: in `Worker::notify_add_http_listener`
/// (`crates/proto/src/server.rs`), collect `retained_frontends` from
/// `self.config_state.http_fronts.values()`, filtered by address, again. The
/// worker protects `/admin` on every hostname until its listener is removed,
/// and serves it without credentials on every one once the listener is added
/// back.
fn try_an_http_listener_added_back_keeps_protecting_admin() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("STATE-ORDER-HTTP-READD", front_address, back_address);

    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let live = admin_is_protected(front_address, "live");
    let added_back = remove_and_add_back(
        &mut worker,
        front_address,
        ListenerType::Http,
        RequestType::AddHttpListener(
            ListenerBuilder::new_http(front_address.into())
                .to_http(None)
                .expect("could not build the http listener config"),
        ),
    );
    let after = admin_is_protected(front_address, "listener added back");

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!(
        "STATE-ORDER HTTP: live={live} added_back={added_back} after={after} stopped={stopped}"
    );
    if live && added_back && after && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_http_listener_added_back_keeps_protecting_admin() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "state replay: an HTTP listener added back gets the path rules of a hostname in the order they were added",
            try_an_http_listener_added_back_keeps_protecting_admin,
        ),
        State::Success,
    );
}

/// To SEE THIS RED: in `ConfigState::replace_frontend_in` (`crates/command/src/state.rs`),
/// call `record_front_order` for every replacement. The worker protects `/admin` on every
/// hostname until its listener is removed, and serves it without credentials on every one
/// once the listener is added back.
fn try_an_http_rule_replaced_without_its_listener_keeps_protecting_admin() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("STATE-ORDER-HTTP-REPLACED", front_address, back_address);

    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let live = admin_is_protected(front_address, "live");
    let first_of_each_pair = frontends(front_address).into_iter().step_by(2);
    let added_back = remove_and_add_back_around(
        &mut worker,
        front_address,
        ListenerType::Http,
        RequestType::AddHttpListener(
            ListenerBuilder::new_http(front_address.into())
                .to_http(None)
                .expect("could not build the http listener config"),
        ),
        first_of_each_pair
            .map(|front| RequestType::ReplaceHttpFrontend(tagged(front)))
            .collect(),
    );
    let after = admin_is_protected(front_address, "rules replaced");

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!(
        "STATE-ORDER HTTP: live={live} added_back={added_back} after={after} stopped={stopped}"
    );
    if live && added_back && after && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_http_rule_replaced_without_its_listener_keeps_protecting_admin() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "state replay: an HTTP frontend replaced while its listener is away keeps its place among the rules",
            try_an_http_rule_replaced_without_its_listener_keeps_protecting_admin,
        ),
        State::Success,
    );
}

/// The status of `GET path` on `https://localhost:<port>`, on a fresh
/// connection, with or without credentials.
pub(super) fn https_status(
    front_address: SocketAddr,
    path: &str,
    credentials: bool,
) -> Option<u16> {
    let mut builder = hyper::Request::builder()
        .method("GET")
        .uri(format!("https://localhost:{}{path}", front_address.port()));
    if credentials {
        builder = builder.header("authorization", authorization());
    }
    let request = builder
        .body(String::new())
        .expect("the test request must build");
    resolve_prepared_request(&build_https_client(), request).map(|(status, _)| status.as_u16())
}

/// Whether `localhost` refuses `/admin` and `/pre/admin` without credentials,
/// serves them with credentials, and serves `/x` and `/pre/x`.
fn https_admin_is_protected(front_address: SocketAddr, phase: &str) -> bool {
    let mut protected = true;
    for (admin, open_path) in [("/admin", "/x"), ("/pre/admin", "/pre/x")] {
        let without = https_status(front_address, admin, false);
        let with = https_status(front_address, admin, true);
        let open = https_status(front_address, open_path, false);
        println!(
            "STATE-ORDER HTTPS {phase}: {admin} without credentials: {without:?}, with: {with:?}, {open_path}: {open:?}"
        );
        protected &= without == Some(401) && with == Some(200) && open == Some(200);
    }
    protected
}

/// The frontends of an HTTPS listener, in pairs like those of [`frontends`]. The
/// certificate's name is `localhost`, so the trie rules are on it, and so is the protected
/// `PRE` rule an open `PRE` rule on `*` follows.
fn https_frontends(front_address: SocketAddr) -> [RequestHttpFrontend; 4] {
    [
        front(
            front_address,
            "localhost",
            PathRule::regex("/.*"),
            RulePosition::Tree,
            false,
        ),
        front(
            front_address,
            "localhost",
            PathRule::equals("/admin"),
            RulePosition::Tree,
            true,
        ),
        front(
            front_address,
            "localhost",
            PathRule::prefix("/pre/admin"),
            RulePosition::Pre,
            true,
        ),
        front(
            front_address,
            "*",
            PathRule::prefix("/pre"),
            RulePosition::Pre,
            false,
        ),
    ]
}

pub(super) fn https_listener(front_address: SocketAddr) -> RequestType {
    RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.into())
            .to_tls(None)
            .expect("could not build the https listener config"),
    )
}

/// A worker with one active HTTPS listener on `front_address`, [`CLUSTER`] with
/// one backend on `back_address`, and the frontends of [`https_frontends`].
fn https_worker(name: &str, front_address: SocketAddr, back_address: SocketAddr) -> Worker {
    https_worker_with(
        name,
        front_address,
        back_address,
        &https_frontends(front_address),
    )
}

/// [`https_worker`], with `frontends` in the order given, each on the verb it calls for.
pub(super) fn https_worker_with(
    name: &str,
    front_address: SocketAddr,
    back_address: SocketAddr,
    frontends: &[RequestHttpFrontend],
) -> Worker {
    let (config, listeners, state) = Worker::empty_https_config(front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
    worker.send_proxy_request_type(https_listener(front_address));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(protected_cluster()));
    for front in frontends {
        worker.send_proxy_request_type(RequestType::add_https_frontend(front.to_owned()));
    }
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address.into(),
        certificate: CertificateAndKey {
            certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
            key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
            certificate_chain: vec![],
            versions: vec![],
            names: vec![],
        },
        expired_at: None,
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    worker.read_to_last();
    worker
}

/// To SEE THIS RED: in `Worker::notify_add_https_listener`
/// (`crates/proto/src/server.rs`), collect `retained_frontends` from
/// `self.config_state.https_fronts.values()`, filtered by address, again. The
/// worker protects `/admin` and `/pre/admin` until its listener is removed,
/// and serves both without credentials once the listener is added back.
fn try_an_https_listener_added_back_keeps_protecting_admin() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = https_worker("STATE-ORDER-HTTPS-READD", front_address, back_address);
    let listener = || https_listener(front_address);

    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let live = https_admin_is_protected(front_address, "live");
    let added_back =
        remove_and_add_back(&mut worker, front_address, ListenerType::Https, listener());
    let after = https_admin_is_protected(front_address, "listener added back");

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!(
        "STATE-ORDER HTTPS: live={live} added_back={added_back} after={after} stopped={stopped}"
    );
    if live && added_back && after && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_https_listener_added_back_keeps_protecting_admin() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "state replay: an HTTPS listener added back gets the path rules of a hostname in the order they were added",
            try_an_https_listener_added_back_keeps_protecting_admin,
        ),
        State::Success,
    );
}

/// To SEE THIS RED: in `ConfigState::replace_frontend_in` (`crates/command/src/state.rs`),
/// call `record_front_order` for every replacement. The worker protects `/admin` and
/// `/pre/admin` until its listener is removed, and serves both without credentials once the
/// listener is added back.
fn try_an_https_rule_replaced_without_its_listener_keeps_protecting_admin() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = https_worker("STATE-ORDER-HTTPS-REPLACED", front_address, back_address);

    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let live = https_admin_is_protected(front_address, "live");
    let first_of_each_pair = https_frontends(front_address).into_iter().step_by(2);
    let added_back = remove_and_add_back_around(
        &mut worker,
        front_address,
        ListenerType::Https,
        https_listener(front_address),
        first_of_each_pair
            .map(|front| RequestType::ReplaceHttpsFrontend(tagged(front)))
            .collect(),
    );
    let after = https_admin_is_protected(front_address, "rules replaced");

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!(
        "STATE-ORDER HTTPS: live={live} added_back={added_back} after={after} stopped={stopped}"
    );
    if live && added_back && after && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_https_rule_replaced_without_its_listener_keeps_protecting_admin() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "state replay: an HTTPS frontend replaced while its listener is away keeps its place among the rules",
            try_an_https_rule_replaced_without_its_listener_keeps_protecting_admin,
        ),
        State::Success,
    );
}

/// A protected `EQUALS /admin` of priority 10, then an open method-less
/// `REGEX /.*`, both on `hostname`. Without the priority the later rule of the
/// two answers, so this order leaves `/admin` open.
fn prioritised_frontends(front_address: SocketAddr, hostname: &str) -> [RequestHttpFrontend; 2] {
    let rule =
        |path, protected| front(front_address, hostname, path, RulePosition::Tree, protected);
    [
        RequestHttpFrontend {
            priority: Some(10),
            ..rule(PathRule::equals("/admin"), true)
        },
        rule(PathRule::regex("/.*"), false),
    ]
}

/// To SEE THIS RED: in `RequestHttpFrontend::to_frontend`
/// (`crates/command/src/request.rs`), store no priority: the running worker
/// already serves `/admin` without credentials. Or in
/// `Worker::notify_add_http_listener` (`crates/proto/src/server.rs`), clear the
/// priority of the `retained_frontends`: only the listener added back serves it.
/// Or in `ConfigState::produce_initial_state` (`crates/command/src/state.rs`),
/// clear the priority of the frontends: only the worker built from the state
/// serves it.
fn try_an_http_priority_keeps_protecting_admin() -> State {
    const HOSTNAME: &str = "priority.test";
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker_with(
        "PRIORITY-HTTP",
        front_address,
        back_address,
        &prioritised_frontends(front_address, HOSTNAME),
    );
    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );
    let is_protected = |phase: &str| {
        let without = status(front_address, HOSTNAME, "/admin", false);
        let with = status(front_address, HOSTNAME, "/admin", true);
        let open = status(front_address, HOSTNAME, "/x", false);
        println!(
            "PRIORITY HTTP {phase}: /admin without credentials: {without:?}, with: {with:?}, /x: {open:?}"
        );
        without.starts_with("HTTP/1.1 401")
            && with.starts_with("HTTP/1.1 200")
            && open.starts_with("HTTP/1.1 200")
    };

    let live = is_protected("live");
    let added_back = remove_and_add_back(
        &mut worker,
        front_address,
        ListenerType::Http,
        RequestType::AddHttpListener(
            ListenerBuilder::new_http(front_address.into())
                .to_http(None)
                .expect("could not build the http listener config"),
        ),
    );
    let after_add_back = is_protected("listener added back");
    let mut upgraded = worker.upgrade("PRIORITY-HTTP-UPGRADED");
    let after_upgrade = is_protected("upgraded");

    upgraded.soft_stop();
    let stopped = worker.wait_for_server_stop() && upgraded.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!(
        "PRIORITY HTTP: live={live} added_back={added_back} after_add_back={after_add_back} after_upgrade={after_upgrade} stopped={stopped}"
    );
    if live && added_back && after_add_back && after_upgrade && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_http_priority_keeps_protecting_admin() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "priority: a protected HTTP path rule of a higher priority answers before an open one added after it, live, on a listener added back and on a worker built from the state",
            try_an_http_priority_keeps_protecting_admin,
        ),
        State::Success,
    );
}

/// To SEE THIS RED: as [`try_an_http_priority_keeps_protecting_admin`], the last
/// change in `Worker::notify_add_https_listener`. The certificate's name is
/// `localhost`, so the two rules are on it.
fn try_an_https_priority_keeps_protecting_admin() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = https_worker_with(
        "PRIORITY-HTTPS",
        front_address,
        back_address,
        &prioritised_frontends(front_address, "localhost"),
    );
    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );
    let is_protected = |phase: &str| {
        let without = https_status(front_address, "/admin", false);
        let with = https_status(front_address, "/admin", true);
        let open = https_status(front_address, "/x", false);
        println!(
            "PRIORITY HTTPS {phase}: /admin without credentials: {without:?}, with: {with:?}, /x: {open:?}"
        );
        without == Some(401) && with == Some(200) && open == Some(200)
    };

    let live = is_protected("live");
    let added_back = remove_and_add_back(
        &mut worker,
        front_address,
        ListenerType::Https,
        https_listener(front_address),
    );
    let after_add_back = is_protected("listener added back");
    let mut upgraded = worker.upgrade("PRIORITY-HTTPS-UPGRADED");
    let after_upgrade = is_protected("upgraded");

    upgraded.soft_stop();
    let stopped = worker.wait_for_server_stop() && upgraded.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!(
        "PRIORITY HTTPS: live={live} added_back={added_back} after_add_back={after_add_back} after_upgrade={after_upgrade} stopped={stopped}"
    );
    if live && added_back && after_add_back && after_upgrade && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_https_priority_keeps_protecting_admin() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "priority: a protected HTTPS path rule of a higher priority answers before an open one added after it, live, on a listener added back and on a worker built from the state",
            try_an_https_priority_keeps_protecting_admin,
        ),
        State::Success,
    );
}
