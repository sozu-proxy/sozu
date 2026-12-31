//! A frontend whose requests several clusters share (`weighted_clusters`,
//! sozu-proxy/sozu#2009), from the configuration file to the state that the main
//! process and the workers keep. Which cluster each request goes to is tested with
//! the router, in `crates/proto/src/router/weighted.rs`.

use std::slice;

use prost::Message;
use sozu_command_lib::{
    config::{Config, ConfigBuilder, ConfigError, FileConfig, validate_weighted_clusters},
    proto::command::{
        Cluster, FrontendFilters, PathRule, QueryClusterByDomain, RedirectPolicy,
        ReplaceHttpFrontend, Request, RequestHttpFrontend, RulePosition, SocketAddress,
        WeightedCluster, request::RequestType,
    },
    state::{ConfigState, StateError},
};

/// The frontend `path` of `app.test`, whose requests `targets` share.
fn shared(path: &str, targets: &[WeightedCluster]) -> RequestHttpFrontend {
    RequestHttpFrontend {
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: "app.test".to_owned(),
        path: PathRule::prefix(path),
        position: RulePosition::Tree.into(),
        weighted_clusters: targets.to_vec(),
        ..Default::default()
    }
}

/// The frontend `path` of `app.test`, whose requests all go to `cluster_id`.
fn on_one(path: &str, cluster_id: &str) -> RequestHttpFrontend {
    RequestHttpFrontend {
        cluster_id: Some(cluster_id.to_owned()),
        ..shared(path, &[])
    }
}

fn blue_and_green(blue: u32, green: u32) -> [WeightedCluster; 2] {
    [
        WeightedCluster::new("blue", blue),
        WeightedCluster::new("green", green),
    ]
}

fn dispatch(state: &mut ConfigState, order: RequestType) {
    let shown = format!("{order:?}");
    let result = state.dispatch(&order.into());
    assert!(result.is_ok(), "{shown}: {result:?}");
}

fn add(https: bool, front: &RequestHttpFrontend) -> RequestType {
    if https {
        RequestType::add_https_frontend(front.to_owned())
    } else {
        RequestType::add_http_frontend(front.to_owned())
    }
}

fn remove(https: bool, front: &RequestHttpFrontend) -> RequestType {
    if https {
        RequestType::remove_https_frontend(front.to_owned())
    } else {
        RequestType::remove_http_frontend(front.to_owned())
    }
}

fn replace(https: bool, front: &RequestHttpFrontend, current: Option<&str>) -> RequestType {
    let replace = ReplaceHttpFrontend {
        frontend: front.to_owned(),
        current_cluster_id: current.map(str::to_owned),
    };
    if https {
        RequestType::replace_https_frontend(replace)
    } else {
        RequestType::replace_http_frontend(replace)
    }
}

/// A state that holds these clusters.
fn state_with(clusters: &[&str]) -> ConfigState {
    let mut state = ConfigState::new();
    for cluster_id in clusters {
        let cluster = Cluster {
            cluster_id: (*cluster_id).to_owned(),
            ..Default::default()
        };
        dispatch(&mut state, RequestType::AddCluster(cluster));
    }
    state
}

/// The frontends of both protocols, as orders would give them.
fn stored(state: &ConfigState) -> Vec<RequestHttpFrontend> {
    let fronts = state
        .http_fronts
        .values()
        .chain(state.https_fronts.values());
    fronts.map(|front| front.to_owned().into()).collect()
}

/// The clusters and the frontends of `state`, without what it counts of the orders.
fn content(state: &ConfigState) -> impl PartialEq + std::fmt::Debug + use<> {
    (
        state.clusters.to_owned(),
        state.http_fronts.to_owned(),
        state.https_fronts.to_owned(),
    )
}

/// Give `order` to `state`, which refuses it and does not change.
fn refused(state: &mut ConfigState, order: RequestType) -> StateError {
    let before = content(state);
    let error = state
        .dispatch(&order.into())
        .expect_err("the state refuses the order");
    assert_eq!(
        content(state),
        before,
        "a refused order changes nothing: {error}"
    );
    error
}

// ── The orders ──────────────────────────────────────────────────────────────

/// The orders of a worker that predates `weighted_clusters`: it skips the field, and
/// would make a route that answers every request 401.
#[derive(Clone, PartialEq, prost::Message)]
struct OldRequest {
    #[prost(oneof = "OldRequestType", tags = "15, 17, 66, 68, 81, 82, 83, 84")]
    request_type: Option<OldRequestType>,
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, PartialEq, prost::Oneof)]
enum OldRequestType {
    #[prost(message, tag = "15")]
    AddHttp(RequestHttpFrontend),
    #[prost(message, tag = "17")]
    AddHttps(RequestHttpFrontend),
    #[prost(message, tag = "66")]
    AddHttpWithHeaderPredicates(RequestHttpFrontend),
    #[prost(message, tag = "68")]
    AddHttpsWithHeaderPredicates(RequestHttpFrontend),
    #[prost(message, tag = "81")]
    AddHttpWithPriority(RequestHttpFrontend),
    #[prost(message, tag = "82")]
    AddHttpsWithPriority(RequestHttpFrontend),
    #[prost(message, tag = "83")]
    ReplaceHttp(ReplaceHttpFrontend),
    #[prost(message, tag = "84")]
    ReplaceHttps(ReplaceHttpFrontend),
}

/// Whatever else the frontend carries, it leaves on tags 85 to 88, which such a worker
/// answers with an error, and an order that a client put on an older verb moves there.
///
/// To SEE THIS RED: in `RequestType::add_http_frontend` or
/// `RequestType::replace_http_frontend` (`crates/command/src/request.rs`), or in one of
/// their HTTPS twins, look at the weighted clusters after another field.
#[test]
fn weighted_clusters_leave_on_verbs_that_older_workers_cannot_decode() {
    let weighted = shared("/", &blue_and_green(95, 5));
    let ranked = RequestHttpFrontend {
        priority: Some(10),
        ..weighted.to_owned()
    };
    let both = |front: &RequestHttpFrontend| ReplaceHttpFrontend {
        frontend: front.to_owned(),
        current_cluster_id: None,
    };
    for front in [&weighted, &ranked] {
        for (sent, tag) in [
            (RequestType::AddHttpFrontend(front.to_owned()), 85),
            (
                RequestType::AddHttpFrontendWithPriority(front.to_owned()),
                85,
            ),
            (RequestType::AddHttpsFrontend(front.to_owned()), 86),
            (
                RequestType::AddHttpsFrontendWithPriority(front.to_owned()),
                86,
            ),
            (RequestType::ReplaceHttpFrontend(both(front)), 87),
            (RequestType::ReplaceHttpsFrontend(both(front)), 88),
        ] {
            let order = Request::from(sent.to_owned().into_canonical());
            let bytes = order.encode_to_vec();
            // key = (tag << 3) | length-delimited(2), as a varint
            let key: [u8; 2] = [((tag << 3) | 2) as u8 & 0x7f | 0x80, (tag >> 4) as u8];
            assert_eq!(bytes[..2], key, "{sent:?} leaves on tag {tag}");
            assert_eq!(Request::decode(bytes.as_slice()), Ok(order.to_owned()));
            let old = OldRequest::decode(bytes.as_slice()).expect("the envelope decodes");
            assert_eq!(old.request_type, None, "{sent:?}");

            let destinations = order.get_destinations();
            assert_eq!(destinations, Request::from(sent).get_destinations());
            assert_ne!(destinations.to_http_proxy, destinations.to_https_proxy);
        }
    }
}

/// A frontend without weighted clusters keeps the verb that older workers read, and
/// leaves the new one if a client chose it. A removal names the frontend, not what it
/// does, and keeps its verb too.
#[test]
fn a_frontend_without_weighted_clusters_keeps_its_verb() {
    let front = on_one("/", "blue");
    let replace = ReplaceHttpFrontend {
        frontend: front.to_owned(),
        current_cluster_id: None,
    };
    for (chosen, historical) in [
        (
            RequestType::AddHttpFrontendWithWeightedClusters(front.to_owned()),
            RequestType::AddHttpFrontend(front.to_owned()),
        ),
        (
            RequestType::AddHttpsFrontendWithWeightedClusters(front.to_owned()),
            RequestType::AddHttpsFrontend(front.to_owned()),
        ),
        (
            RequestType::ReplaceHttpFrontendWithWeightedClusters(replace.to_owned()),
            RequestType::ReplaceHttpFrontend(replace.to_owned()),
        ),
        (
            RequestType::ReplaceHttpsFrontendWithWeightedClusters(replace.to_owned()),
            RequestType::ReplaceHttpsFrontend(replace),
        ),
    ] {
        assert_eq!(chosen.into_canonical(), historical);
    }

    let weighted = shared("/", &blue_and_green(95, 5));
    for order in [
        RequestType::RemoveHttpFrontend(weighted.to_owned()),
        RequestType::RemoveHttpsFrontend(weighted),
    ] {
        assert_eq!(order.to_owned().into_canonical(), order);
    }
}

/// `weighted_clusters` is field 20 of a frontend. A frontend without any is written as
/// before the field existed, to a worker and to an upgraded main process.
#[test]
fn a_frontend_without_weighted_clusters_is_written_as_before() {
    let weighted = shared("/", &[WeightedCluster::new("b", 5)]);
    let bytes = weighted.encode_to_vec();
    // key = (20 << 3) | length-delimited(2), then { cluster_id: "b", weight: 5 }.
    let field = [0xA2, 0x01, 5, 0x0A, 1, b'b', 0x10, 5];
    assert!(bytes.ends_with(&field), "{bytes:?}");

    let plain = shared("/", &[]);
    assert!(!plain.encode_to_vec().contains(&0xA2));
    let stored = |front: RequestHttpFrontend| front.to_frontend().expect("it converts");
    let json = serde_json::to_string(&stored(plain)).expect("it serializes");
    assert!(!json.contains("weighted_clusters"), "{json}");
    let json = serde_json::to_string(&stored(weighted.to_owned())).expect("it serializes");
    let read: sozu_command_lib::response::HttpFrontend =
        serde_json::from_str(&json).expect("it deserializes");
    assert_eq!(RequestHttpFrontend::from(read), weighted);
}

/// The logs show the weights and the lengths of the cluster ids, never the ids.
#[test]
fn the_debug_of_an_order_tells_the_weights_and_no_cluster() {
    let clusters = [
        WeightedCluster::new("SECRET_CLUSTER", 95),
        WeightedCluster::new("SECRET_CLUSTER_TOO", 5),
    ];
    let front = shared("/", &clusters);
    let stored = front.to_owned().to_frontend().expect("it converts");
    for output in [
        format!("{:?}", add(false, &front)),
        format!("{:?}", add(true, &front)),
        format!("{:?}", replace(false, &front, Some("SECRET_CLUSTER"))),
        format!("{:?}", replace(true, &front, Some("SECRET_CLUSTER"))),
        format!("{stored:?}"),
    ] {
        assert!(!output.contains("SECRET_CLUSTER"), "{output}");
        for shown in ["weight: 95", "weight: 5", "cluster_id_len: 18"] {
            assert!(output.contains(shown), "{shown} is not in {output}");
        }
    }
}

// ── What a list may hold ────────────────────────────────────────────────────

#[test]
fn a_list_is_refused_with_its_reason() {
    let cluster = WeightedCluster::new::<&str>;
    let forward = Some(RedirectPolicy::Forward as i32);
    for (clusters, reason) in [
        (vec![cluster("", 1)], "empty cluster_id"),
        (vec![cluster("blue", 1), cluster("blue", 2)], "twice"),
        (vec![cluster("blue", 0), cluster("green", 0)], "above 0"),
    ] {
        let error = validate_weighted_clusters(None, forward, &clusters).unwrap_err();
        assert!(error.contains(reason), "{clusters:?}: {error}");
    }

    let valid = [cluster("blue", 0), cluster("green", u32::MAX)];
    assert_eq!(validate_weighted_clusters(None, None, &valid), Ok(()));
    assert_eq!(validate_weighted_clusters(None, forward, &valid), Ok(()));
    // One cluster is enough: a rollout can end, or start, on such a list.
    assert_eq!(validate_weighted_clusters(None, None, &valid[1..]), Ok(()));
    assert!(validate_weighted_clusters(Some("blue"), None, &valid).is_err());
    for policy in [
        RedirectPolicy::Permanent,
        RedirectPolicy::Unauthorized,
        RedirectPolicy::SilentClose,
        RedirectPolicy::Answer,
    ] {
        assert!(validate_weighted_clusters(None, Some(policy as i32), &valid).is_err());
    }
    assert_eq!(validate_weighted_clusters(Some("blue"), None, &[]), Ok(()));
}

/// The state checks an add and a replacement, on either protocol.
#[test]
fn the_state_refuses_a_list_that_shares_nothing() {
    for https in [false, true] {
        let mut state = state_with(&["blue", "green"]);
        let nothing = shared("/", &blue_and_green(0, 0));
        let field = |error| match error {
            StateError::InvalidValue { field, .. } => field,
            other => panic!("{other:?}"),
        };
        let error = refused(&mut state, add(https, &nothing));
        assert_eq!(field(error), "weighted_clusters");

        dispatch(&mut state, add(https, &shared("/", &blue_and_green(95, 5))));
        let error = refused(&mut state, replace(https, &nothing, None));
        assert_eq!(field(error), "weighted_clusters");
    }
}

// ── The state ───────────────────────────────────────────────────────────────

/// Weights move in place: the frontend keeps its route key and its place, and the
/// replacement is taken back whole if no worker took it.
#[test]
fn the_weights_change_in_place_and_come_back() {
    for https in [false, true] {
        let mut state = state_with(&["blue", "green", "red"]);
        let steps = [
            // From one cluster to two, which the order names nothing for: blue is in both.
            on_one("/", "blue"),
            shared("/", &blue_and_green(95, 5)),
            shared("/", &blue_and_green(50, 50)),
            shared("/", &blue_and_green(0, 100)),
            on_one("/", "green"),
        ];
        dispatch(&mut state, add(https, &steps[0]));
        for (before, after) in steps.iter().zip(&steps[1..]) {
            let order = replace(https, after, None);
            let undo = state
                .undo_for(&order)
                .expect("a replacement has an inverse");
            let unchanged = content(&state);
            dispatch(&mut state, order);
            assert_eq!(stored(&state), slice::from_ref(after));

            let mut taken_back = state.to_owned();
            taken_back.undo(&undo).expect("it is taken back");
            assert_eq!(stored(&taken_back), slice::from_ref(before));
            assert_eq!(content(&taken_back), unchanged);
        }

        // A list without a cluster of the frontend names the one it replaces.
        let elsewhere = shared("/", &[WeightedCluster::new("red", 1)]);
        refused(&mut state, replace(https, &elsewhere, None));
        refused(&mut state, replace(https, &elsewhere, Some("blue")));
        dispatch(&mut state, replace(https, &elsewhere, Some("green")));
        assert_eq!(stored(&state), [elsewhere]);
    }
}

/// A removal names the frontend by one of its clusters, or by them all, and not by
/// another one. Its undo gives every weight back.
#[test]
fn a_removal_names_any_cluster_of_the_frontend() {
    let weighted = shared("/", &blue_and_green(95, 5));
    for https in [false, true] {
        let mut state = state_with(&["blue", "green", "red"]);
        dispatch(&mut state, add(https, &weighted));
        for stranger in [on_one("/", "red"), shared("/", &[])] {
            refused(&mut state, remove(https, &stranger));
        }
        for named in [
            on_one("/", "blue"),
            on_one("/", "green"),
            weighted.to_owned(),
        ] {
            let order = remove(https, &named);
            let undo = state.undo_for(&order).expect("a removal has an inverse");
            let before = content(&state);
            dispatch(&mut state, order);
            assert_eq!(stored(&state), []);
            state.undo(&undo).expect("it is taken back");
            assert_eq!(content(&state), before);
            assert_eq!(stored(&state), slice::from_ref(&weighted));
        }
    }
}

/// A cluster that shares requests is not removed, whatever its weight: its frontends
/// would lose the others, or give them its share. Once no frontend names it, it goes, and
/// takes with it the frontends of its own only.
///
/// To SEE THIS RED: in `ConfigState::remove_cluster` (`crates/command/src/state.rs`),
/// leave out the test of `count_frontends_shared_by`.
#[test]
fn a_cluster_that_shares_requests_is_not_removed() {
    for https in [false, true] {
        for green in [5, 0] {
            let mut state = state_with(&["blue", "green"]);
            dispatch(&mut state, add(https, &on_one("/own", "green")));
            dispatch(
                &mut state,
                add(https, &shared("/", &blue_and_green(95, green))),
            );
            let removal = || RequestType::RemoveCluster("green".to_owned());

            assert_eq!(state.cluster_removal_requests("green"), []);
            match refused(&mut state, removal()) {
                error @ StateError::ClusterSharesFrontends { frontends: 1, .. } => {
                    let text = error.to_string();
                    assert!(!text.contains("green"), "{text}");
                    assert!(text.contains("cluster_id_bytes=5"), "{text}");
                }
                other => panic!("{other:?}"),
            }

            let only_blue = shared("/", &blue_and_green(95, 0)[..1]);
            dispatch(&mut state, replace(https, &only_blue, None));
            dispatch(&mut state, removal());
            assert_eq!(stored(&state), [only_blue]);
        }
    }
}

/// A saved state, and the diff between two states, bring back every weight. The diff
/// removes a cluster after the frontends that shared their requests with it.
#[test]
fn a_replay_and_a_diff_converge() {
    let with = |clusters: &[&str], fronts: &[RequestHttpFrontend]| {
        let mut state = state_with(clusters);
        for front in fronts {
            dispatch(&mut state, add(false, front));
            dispatch(&mut state, add(true, front));
        }
        state
    };
    let states = [
        with(&["blue"], &[on_one("/", "blue")]),
        with(&["blue", "green"], &[shared("/", &blue_and_green(95, 5))]),
        with(&["blue", "green"], &[shared("/", &blue_and_green(5, 95))]),
        with(
            &["green"],
            &[
                on_one("/", "green"),
                // No cluster of this name: its share answers 503.
                shared("/later", &blue_and_green(1, 1)),
            ],
        ),
        with(&["green"], &[]),
        with(&[], &[]),
    ];
    for from in &states {
        let mut replayed = ConfigState::new();
        for order in from.produce_initial_state().requests {
            replayed
                .dispatch(&order.content)
                .expect("a replay is accepted");
        }
        assert_eq!(content(&replayed), content(from));

        for to in &states {
            let mut state = from.to_owned();
            for order in from.diff(to) {
                let result = state.dispatch(&order);
                assert!(result.is_ok(), "{order:?}: {result:?}");
            }
            assert_eq!(content(&state), content(to));
        }
    }
}

/// The frontend belongs to each cluster that shares it: in the hash that tells workers
/// apart, in what a query of a cluster or of a domain answers, and in a filtered list.
#[test]
fn the_frontend_is_one_of_each_of_its_clusters() {
    let mut state = state_with(&["blue", "green", "red"]);
    let bare = state.hash_state();
    let weighted = shared("/", &blue_and_green(95, 5));
    dispatch(&mut state, add(false, &weighted));
    let before = state.hash_state();
    dispatch(
        &mut state,
        replace(false, &shared("/", &blue_and_green(94, 6)), None),
    );
    let after = state.hash_state();
    for cluster_id in ["blue", "green"] {
        assert_ne!(before[cluster_id], bare[cluster_id]);
        assert_ne!(before[cluster_id], after[cluster_id]);
    }
    assert_eq!(before["red"], after["red"]);

    for (cluster_id, count) in [("blue", 1), ("green", 1), ("red", 0)] {
        let information = state.cluster_state(cluster_id).expect("the cluster exists");
        assert_eq!(information.http_frontends.len(), count, "{cluster_id}");
        let listed = state.list_frontends(FrontendFilters {
            http: true,
            cluster_id: Some(cluster_id.to_owned()),
            ..Default::default()
        });
        assert_eq!(listed.http_frontends.len(), count, "{cluster_id}");
    }
    let query = QueryClusterByDomain {
        hostname: "app.test".to_owned(),
        path: None,
    };
    let found = state.get_cluster_ids_by_domain(query.hostname, query.path);
    let mut found: Vec<&str> = found.iter().map(|id| id.as_ref()).collect();
    found.sort_unstable();
    assert_eq!(found, ["blue", "green"]);
}

// ── The configuration file ──────────────────────────────────────────────────

/// A file with the clusters `blue`, whose frontend has the fields `of_blue`,
/// `green`, and `raw`, which is a TCP one. Its top level has one frontend with the fields
/// `at_the_top`, or none if there are none.
fn config_of(of_blue: &str, at_the_top: &str) -> Result<Config, ConfigError> {
    let header = match at_the_top {
        "" => "",
        _ => "[[frontends]]\naddress = \"127.0.0.1:8080\"\nhostname = \"app.test\"",
    };
    let file = format!(
        r#"
        [[listeners]]
        protocol = "http"
        address = "127.0.0.1:8080"
        [[listeners]]
        protocol = "tcp"
        address = "127.0.0.1:8081"
        [clusters.blue]
        protocol = "http"
        frontends = [{{ address = "127.0.0.1:8080", hostname = "blue.test"{of_blue} }}]
        backends = [{{ address = "127.0.0.1:9000" }}]
        [clusters.green]
        protocol = "http"
        frontends = []
        backends = [{{ address = "127.0.0.1:9001" }}]
        [clusters.raw]
        protocol = "tcp"
        frontends = [{{ address = "127.0.0.1:8081" }}]
        backends = [{{ address = "127.0.0.1:9002" }}]
        {header}
        {at_the_top}
        "#
    );
    let file: FileConfig = toml::from_str(&file).expect("the file is valid TOML");
    ConfigBuilder::new(file, "/tmp/weighted.toml")
        .without_backend_resolution()
        .into_config()
}

/// The clusters that share requests, and their backends, are ordered before the
/// frontend: a worker that serves while it reloads has no share to answer 503. The payload
/// of an upgrade has that frontend too, and stays as it was for a file without any.
///
/// To SEE THIS RED: in `Config::generate_config_messages`, send the frontends of the top
/// level before the clusters. Or never serialize `Config::frontends`.
#[test]
fn a_file_gives_the_clusters_before_the_frontend_they_share() {
    let config = config_of(
        "",
        r#"weighted_clusters = [
            { cluster_id = "green", weight = 5 },
            { cluster_id = "blue", weight = 95 } ]"#,
    )
    .expect("the file is valid");
    let json = serde_json::to_value(&config).expect("it serializes");
    assert_eq!(
        serde_json::from_value::<Config>(json).expect("it is read"),
        config
    );
    let without = config_of("", "").expect("the file is valid");
    let json = serde_json::to_value(&without).expect("it serializes");
    assert_eq!(json.get("frontends"), None);

    let orders = config.generate_config_messages().expect("it gives orders");
    let orders: Vec<RequestType> = orders
        .into_iter()
        .filter_map(|order| order.content.request_type)
        .collect();
    let place = |wanted: &dyn Fn(&RequestType) -> bool| {
        orders
            .iter()
            .position(wanted)
            .expect("the file gives this order")
    };
    let shared = place(&|order| {
        let RequestType::AddHttpFrontendWithWeightedClusters(front) = order else {
            return false;
        };
        assert_eq!(front.cluster_id, None);
        assert_eq!(front.hostname, "app.test");
        // In the order of the file.
        let written = [
            WeightedCluster::new("green", 5),
            WeightedCluster::new("blue", 95),
        ];
        assert_eq!(front.weighted_clusters, written);
        true
    });
    for wanted in ["blue", "green"] {
        let cluster = place(
            &|order| matches!(order, RequestType::AddCluster(cluster) if cluster.cluster_id == wanted),
        );
        let backend = place(
            &|order| matches!(order, RequestType::AddBackend(backend) if backend.cluster_id == wanted),
        );
        assert!(cluster < backend && backend < shared, "{wanted}");
    }

    let mut state = ConfigState::new();
    for order in orders {
        dispatch(&mut state, order);
    }
    assert_eq!(state.http_fronts.len(), 2);
}

/// A file that names a cluster it does not declare is refused: a misspelled name would
/// answer 503 to a share of the requests.
#[test]
fn a_file_with_a_wrong_list_is_refused() {
    let list = |clusters: &str| format!("weighted_clusters = [{clusters}]");
    let blue = r#"{ cluster_id = "blue", weight = 1 }"#;
    let refused = |of_blue: &str, at_the_top: &str, frontend: &str, reason: &str| match config_of(
        of_blue, at_the_top,
    ) {
        Err(error @ ConfigError::InvalidWeightedClusters { .. }) => {
            let text = error.to_string();
            assert!(text.contains(reason), "{of_blue}{at_the_top}: {text}");
            assert!(text.contains(frontend), "{of_blue}{at_the_top}: {text}");
        }
        other => panic!("{of_blue}{at_the_top}: {other:?}"),
    };
    for (fields, frontend, reason) in [
        // A frontend of the top level is there for its list.
        (
            "path = \"/a\"",
            "frontend /app.test",
            "names there the clusters",
        ),
        (&list(""), "frontend /app.test", "names there the clusters"),
        (
            &list(&format!("{blue}, {blue}")),
            "frontend blue,blue/app.test",
            "twice",
        ),
        (
            &list(r#"{ cluster_id = "blue", weight = 0 }"#),
            "frontend blue/app.test",
            "a weight above 0",
        ),
        (
            &format!("{}\nredirect = \"permanent\"", list(blue)),
            "frontend blue/app.test",
            "redirect = forward",
        ),
    ] {
        refused("", fields, frontend, reason);
    }
    // The frontend of a cluster has no list, not even an empty one or that cluster alone.
    for clusters in ["", blue, r#"{ cluster_id = "green", weight = 1 }"#] {
        let fields = format!(", {}", list(clusters));
        refused(&fields, "", "frontend blue/blue.test", "at the top level");
    }
    for unknown in ["gren", "raw"] {
        let fields = list(&format!(
            r#"{blue}, {{ cluster_id = "{unknown}", weight = 1 }}"#
        ));
        match config_of("", &fields) {
            Err(ConfigError::UnknownWeightedCluster { cluster_id, .. }) => {
                assert_eq!(cluster_id, unknown);
            }
            other => panic!("{fields}: {other:?}"),
        }
    }
    // What a target is not, and where all the requests would go beside the list.
    for (extra, key) in [
        (
            r#"weighted_clusters = [{ answer_status = 500, weight = 1 }]"#,
            "answer_status",
        ),
        (r#"cluster_id = "blue""#, "cluster_id"),
    ] {
        let file = format!(
            "[[frontends]]\naddress = \"127.0.0.1:8080\"\nhostname = \"app.test\"\n{extra}"
        );
        let error = toml::from_str::<FileConfig>(&file).expect_err(extra);
        assert!(
            error
                .to_string()
                .contains(&format!("unknown field `{key}`")),
            "{error}"
        );
    }
}

/// Only a request draws a cluster: a TCP or UDP frontend has one.
#[test]
fn a_file_with_a_list_on_a_tcp_or_udp_frontend_is_refused() {
    for protocol in ["tcp", "udp"] {
        let file = format!(
            r#"
            [[listeners]]
            protocol = "{protocol}"
            address = "127.0.0.1:8081"
            [clusters.raw]
            protocol = "tcp"
            frontends = [{{ address = "127.0.0.1:8081",
                weighted_clusters = [{{ cluster_id = "raw", weight = 1 }}] }}]
            backends = []
            "#
        );
        let file: FileConfig = toml::from_str(&file).expect("the file is valid TOML");
        let loaded = ConfigBuilder::new(file, "/tmp/weighted.toml").into_config();
        assert!(
            matches!(&loaded, Err(ConfigError::InvalidFrontendConfig(field))
                if field == "weighted_clusters"),
            "{protocol}: {loaded:?}"
        );
    }
}
