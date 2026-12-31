//! End-to-end coverage for the order in which a worker receives the trie rules
//! of two regex hostnames that overlap.
//!
//! The routing trie keeps the regex labels of one node in a list and tries them
//! in the order they entered it (`TrieNode::lookup_recursive`,
//! `crates/proto/src/router/pattern_trie.rs`), moving to the next one when the rules
//! below a label do not match the path. A protected `PREFIX /admin` on
//! `/app[0-9]+/.example.com` declared before an open `REGEX /.*` on
//! `/[a-z0-9]+/.example.com` therefore protects `app1.example.com/admin` on a
//! worker started from the configuration. The main process replayed the trie
//! hostnames in route-key order, where `/[a-z0-9]+/` comes first since `[`
//! sorts before `a`, to every worker it built from its state: a restarted
//! worker, the worker of a `sozu upgrade`, and the workers fed by
//! `sozu state load`. A worker replayed them the same way into a listener
//! added back. Each of those handed the next router the open hostname first,
//! and `app1.example.com/admin` answered without credentials.
//!
//! `Worker::upgrade` builds the next worker from
//! `ConfigState::produce_initial_state`, the replay every one of the main
//! process paths uses. A listener added back is replayed by
//! `Worker::notify_add_http_listener` and `Worker::notify_add_https_listener`
//! (`crates/proto/src/server.rs`) from the worker's own state.
//!
//! ## Test list
//! 1. [`test_a_worker_built_from_the_state_keeps_protecting_admin_on_a_regex_hostname`]
//! 2. [`test_an_http_listener_added_back_keeps_protecting_admin_on_a_regex_hostname`]
//! 3. [`test_an_https_listener_added_back_keeps_protecting_admin_on_a_regex_hostname`]

use std::net::SocketAddr;

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, ListenerType, PathRule,
        RequestHttpFrontend, RulePosition, request::RequestType,
    },
};

use super::{
    state_replay_rule_order_tests::{
        CLUSTER, front, https_status, protected_cluster, remove_and_add_back, status,
    },
    tests::create_local_address,
};
use crate::{
    mock::{aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend},
    port_registry::attach_reserved_http_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// The two trie rules in the order an operator declares them: the protected
/// regex hostname first. Both regex hostnames match `app1.example.com`; only
/// the open one matches `web1.example.com`.
fn frontends(front_address: SocketAddr) -> [RequestHttpFrontend; 2] {
    [
        front(
            front_address,
            "/app[0-9]+/.example.com",
            PathRule::prefix("/admin"),
            RulePosition::Tree,
            true,
        ),
        front(
            front_address,
            "/[a-z0-9]+/.example.com",
            PathRule::regex("/.*"),
            RulePosition::Tree,
            false,
        ),
    ]
}

/// Whether `app1.example.com` refuses `/admin` without credentials, serves it
/// with them and serves `/`, and whether the open rule serves
/// `web1.example.com/admin`.
fn admin_is_protected(front_address: SocketAddr, phase: &str) -> bool {
    let without = status(front_address, "app1.example.com", "/admin", false);
    let with = status(front_address, "app1.example.com", "/admin", true);
    let open = status(front_address, "app1.example.com", "/", false);
    let other = status(front_address, "web1.example.com", "/admin", false);
    println!(
        "REGEX-ORDER {phase}: app1.example.com /admin without credentials: {without:?}, with: \
         {with:?}, /: {open:?}; web1.example.com /admin: {other:?}"
    );
    without.starts_with("HTTP/1.1 401")
        && with.starts_with("HTTP/1.1 200")
        && open.starts_with("HTTP/1.1 200")
        && other.starts_with("HTTP/1.1 200")
}

/// A worker with one active HTTP listener on `front_address`, [`CLUSTER`] with
/// one backend on `back_address`, and the frontends of [`frontends`].
fn http_worker(name: &str, front_address: SocketAddr, back_address: SocketAddr) -> Worker {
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
    for front in frontends(front_address) {
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(front));
    }
    worker.read_to_last();
    worker
}

/// To SEE THIS RED: in `trie_group_ranks` (`crates/command/src/state.rs`), rank
/// every regex segment as if it had no number (`None` in place of
/// `segments.get(key).copied()`), so the trie hostnames are replayed in
/// route-key order again. The running worker still protects
/// `app1.example.com/admin`, and the upgraded one serves it without
/// credentials.
fn try_a_worker_built_from_the_state_keeps_protecting_admin_on_a_regex_hostname() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("REGEX-ORDER", front_address, back_address);

    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let live = admin_is_protected(front_address, "live");
    let mut upgraded = worker.upgrade("REGEX-ORDER-UPGRADED");
    let after_upgrade = admin_is_protected(front_address, "upgraded");

    upgraded.soft_stop();
    let stopped = worker.wait_for_server_stop() && upgraded.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!("REGEX-ORDER: live={live} after_upgrade={after_upgrade} stopped={stopped}");
    if live && after_upgrade && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_a_worker_built_from_the_state_keeps_protecting_admin_on_a_regex_hostname() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "state replay: a worker built from the state receives two overlapping regex hostnames in the order they entered the trie",
            try_a_worker_built_from_the_state_keeps_protecting_admin_on_a_regex_hostname,
        ),
        State::Success,
    );
}

/// To SEE THIS RED: the change of
/// [`try_a_worker_built_from_the_state_keeps_protecting_admin_on_a_regex_hostname`],
/// which `ConfigState::http_fronts_in_replay_order` (`crates/command/src/state.rs`)
/// shares with the listener's replay. The worker protects
/// `app1.example.com/admin` until its listener is removed, and serves it
/// without credentials once the listener is added back.
fn try_an_http_listener_added_back_keeps_protecting_admin_on_a_regex_hostname() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("REGEX-ORDER-HTTP-READD", front_address, back_address);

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
        "REGEX-ORDER HTTP: live={live} added_back={added_back} after={after} stopped={stopped}"
    );
    if live && added_back && after && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_http_listener_added_back_keeps_protecting_admin_on_a_regex_hostname() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "state replay: an HTTP listener added back gets two overlapping regex hostnames in the order they entered the trie",
            try_an_http_listener_added_back_keeps_protecting_admin_on_a_regex_hostname,
        ),
        State::Success,
    );
}

/// Whether `localhost` refuses `/admin` without credentials, and serves it
/// with credentials and `/x` without.
fn https_admin_is_protected(front_address: SocketAddr, phase: &str) -> bool {
    let without = https_status(front_address, "/admin", false);
    let with = https_status(front_address, "/admin", true);
    let open = https_status(front_address, "/x", false);
    println!(
        "REGEX-ORDER HTTPS {phase}: /admin without credentials: {without:?}, with: {with:?}, /x: {open:?}"
    );
    without == Some(401) && with == Some(200) && open == Some(200)
}

/// To SEE THIS RED: the change of
/// [`try_a_worker_built_from_the_state_keeps_protecting_admin_on_a_regex_hostname`],
/// which `ConfigState::https_fronts_in_replay_order` (`crates/command/src/state.rs`)
/// shares with the listener's replay. The worker protects `/admin` until its
/// listener is removed, and serves it without credentials once the listener
/// is added back.
fn try_an_https_listener_added_back_keeps_protecting_admin_on_a_regex_hostname() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();

    let (config, listeners, state) = Worker::empty_https_config(front_address);
    let mut worker =
        Worker::start_new_worker_owned("REGEX-ORDER-HTTPS-READD", config, listeners, state);
    let listener = || {
        RequestType::AddHttpsListener(
            ListenerBuilder::new_https(front_address.into())
                .to_tls(None)
                .expect("could not build the https listener config"),
        )
    };
    worker.send_proxy_request_type(listener());
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(protected_cluster()));
    // The certificate's name is `localhost`, so both regex hostnames match it:
    // the protected one first, against its key order (`[` sorts before `l`).
    for front in [
        front(
            front_address,
            "/local[a-z]+/",
            PathRule::prefix("/admin"),
            RulePosition::Tree,
            true,
        ),
        front(
            front_address,
            "/[a-z]+/",
            PathRule::regex("/.*"),
            RulePosition::Tree,
            false,
        ),
    ] {
        worker.send_proxy_request_type(RequestType::AddHttpsFrontend(front));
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
        "REGEX-ORDER HTTPS: live={live} added_back={added_back} after={after} stopped={stopped}"
    );
    if live && added_back && after && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_https_listener_added_back_keeps_protecting_admin_on_a_regex_hostname() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "state replay: an HTTPS listener added back gets two overlapping regex hostnames in the order they entered the trie",
            try_an_https_listener_added_back_keeps_protecting_admin_on_a_regex_hostname,
        ),
        State::Success,
    );
}
