//! End-to-end coverage for the removal of a `PRE` or `POST` HTTP frontend on
//! a live worker, sent as `sozu frontend http remove` builds it.
//!
//! The CLI has no position flag, so its removal carries the proto default,
//! `TREE`. The main process state names a frontend by a route key without
//! its position and removed the stored `PRE` or `POST` frontend, while the
//! worker removes the rule by its position: it searched the tree, found
//! nothing, acknowledged, and kept serving the rule. An open `PRE` `/`
//! frontend that shadowed a `required_auth` frontend on `/admin` kept
//! answering `/admin` without credentials after the operator removed it.
//!
//! The main process now gives the removal the position of the frontend its
//! state held (`ConfigState::align_frontend_removal`, `crates/command/src/state.rs`,
//! called by `worker_request` and `apply_saved_entry` in
//! `crates/bin/src/command/requests.rs`), and so does
//! the harness, which stands in for the main process
//! (`Worker::send_proxy_request`, `crates/testing/e2e/src/sozu/worker.rs`). The worker is
//! never restarted: a restarted worker rebuilds its routes from the state and
//! never showed the defect.
//!
//! ## Test list
//! 1. [`test_cli_removal_of_a_pre_frontend_stops_routing_it`]
//! 2. [`test_cli_removal_of_a_post_frontend_stops_routing_it`]
//! 3. [`test_removal_naming_the_wrong_position_stops_routing_the_frontend`]
//! 4. [`test_cli_removal_of_a_tree_frontend_stops_routing_it`] (control)

use std::{net::SocketAddr, time::Duration};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, Cluster, ListenerType, PathRule, RequestHttpFrontend, ResponseStatus,
        RulePosition, request::RequestType,
    },
};

use crate::{
    mock::{
        aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend, client::Client,
    },
    port_registry::attach_reserved_http_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

use super::tests::create_local_address;

const CLUSTER: &str = "frontend_removal_cluster";

/// SHA-256 of the literal byte string `"secret"`, lowercase hex, as
/// `redirect_rewrite_auth_tests` pins it.
const SECRET_SHA256_HEX: &str = "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b";

/// The removal of the open `/` frontend of `localhost`. `None` is the one
/// `sozu frontend http remove --address <front> --hostname localhost
/// --path-prefix / id <cluster>` builds: every field but the frontend's
/// identity, the position included, at its default. `Some` names a position.
fn removal(front_address: SocketAddr, position: Option<RulePosition>) -> RequestHttpFrontend {
    let cli = RequestHttpFrontend {
        cluster_id: Some(CLUSTER.to_owned()),
        address: front_address.into(),
        hostname: String::from("localhost"),
        path: PathRule::prefix(String::from("/")),
        ..Default::default()
    };
    match position {
        Some(position) => RequestHttpFrontend {
            position: position.into(),
            ..cli
        },
        None => cli,
    }
}

/// The answer to one `GET` on a fresh connection, empty when none came.
/// `Connection: close` ends it on EOF, the builtin 404 and 401 included.
fn get(front_address: SocketAddr, path: &str, credentials: Option<&str>, label: &str) -> String {
    let authorization = credentials
        .map(|credentials| {
            let token = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                credentials.as_bytes(),
            );
            format!("Authorization: Basic {token}\r\n")
        })
        .unwrap_or_default();
    let mut client = Client::new(
        format!("REMOVAL-{label}"),
        front_address,
        format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\n{authorization}Connection: close\r\n\r\n"
        ),
    );
    client.connect();
    client.send();
    let response = client
        .receive_until_eof(Duration::from_secs(3))
        .unwrap_or_default();
    println!("REMOVAL-{label}: {response:?}");
    response
}

fn status_is(response: &str, status: u16) -> bool {
    response.starts_with(&format!("HTTP/1.1 {status} "))
}

/// One worker, one cluster with Basic auth, and on `localhost` an open `/`
/// frontend at `stored` beside a `required_auth` `TREE` frontend on `/admin`.
/// The open frontend is removed by a request naming `sent` (`None`: the
/// CLI's), then, on the same worker, `GET /` must answer 404, and `GET /admin`
/// 401 without the password and 200 with it.
fn try_removal_stops_routing(stored: RulePosition, sent: Option<RulePosition>) -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();

    let (config, mut listeners, state) = Worker::empty_config();
    attach_reserved_http_listener(&mut listeners, front_address);
    let mut worker = Worker::start_new_worker_owned("FRONTEND-REMOVAL", config, listeners, state);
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
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        authorized_hashes: vec![format!("admin:{SECRET_SHA256_HEX}")],
        www_authenticate: Some("Basic realm=\"sozu\"".to_owned()),
        ..Worker::default_cluster(CLUSTER)
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    worker.send_proxy_request_type(RequestType::add_http_frontend(RequestHttpFrontend {
        position: stored.into(),
        ..Worker::default_http_frontend(CLUSTER, front_address)
    }));
    worker.send_proxy_request_type(RequestType::add_http_frontend(RequestHttpFrontend {
        path: PathRule::prefix(String::from("/admin")),
        required_auth: Some(true),
        ..Worker::default_http_frontend(CLUSTER, front_address)
    }));
    worker.read_to_last();

    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_0",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    // Premise: the open frontend routes before its removal.
    let routed_before = status_is(&get(front_address, "/", None, "before"), 200);

    worker.send_proxy_request_type(RequestType::remove_http_frontend(removal(
        front_address,
        sent,
    )));
    let removed = worker
        .read_proxy_response()
        .is_some_and(|response| response.status == ResponseStatus::Ok as i32);

    let gone = status_is(&get(front_address, "/", None, "root-after"), 404);
    let denied = status_is(&get(front_address, "/admin", None, "admin-after"), 401)
        && status_is(
            &get(front_address, "/admin", Some("admin:wrong"), "wrong-after"),
            401,
        );
    let served = status_is(
        &get(front_address, "/admin", Some("admin:secret"), "auth-after"),
        200,
    );

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    println!(
        "FRONTEND-REMOVAL stored={stored:?} sent={sent:?}: routed_before={routed_before} removed={removed} gone={gone} denied={denied} served={served} stopped={stopped}"
    );
    if routed_before && removed && gone && denied && served && stopped {
        State::Success
    } else {
        State::Fail
    }
}

/// TO SEE THIS RED: drop the `position` assignment in
/// `ConfigState::align_frontend_removal` (`crates/command/src/state.rs`): the worker
/// acknowledges a `TREE` removal that found nothing, `GET /` keeps answering
/// 200, and the `PRE` `/` keeps answering `GET /admin` without the password.
#[test]
fn test_cli_removal_of_a_pre_frontend_stops_routing_it() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "frontend removal: the CLI's removal of a PRE frontend stops routing it on a live worker",
            || try_removal_stops_routing(RulePosition::Pre, None),
        ),
        State::Success,
    );
}

/// TO SEE THIS RED: as for [`test_cli_removal_of_a_pre_frontend_stops_routing_it`];
/// the `POST` `/` keeps answering `GET /`.
#[test]
fn test_cli_removal_of_a_post_frontend_stops_routing_it() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "frontend removal: the CLI's removal of a POST frontend stops routing it on a live worker",
            || try_removal_stops_routing(RulePosition::Post, None),
        ),
        State::Success,
    );
}

/// A client of the command socket that names a position other than the
/// stored one removes the frontend the state holds under that route key.
///
/// TO SEE THIS RED: as for [`test_cli_removal_of_a_pre_frontend_stops_routing_it`];
/// the worker refuses a `POST` removal that finds nothing, and the `PRE` `/`
/// keeps routing.
#[test]
fn test_removal_naming_the_wrong_position_stops_routing_the_frontend() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "frontend removal: a removal naming POST removes the PRE frontend the state holds",
            || try_removal_stops_routing(RulePosition::Pre, Some(RulePosition::Post)),
        ),
        State::Success,
    );
}

/// Control: the CLI's removal of a `TREE` frontend, which always worked,
/// still does.
#[test]
fn test_cli_removal_of_a_tree_frontend_stops_routing_it() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "frontend removal: the CLI's removal of a TREE frontend stops routing it on a live worker",
            || try_removal_stops_routing(RulePosition::Tree, None),
        ),
        State::Success,
    );
}
