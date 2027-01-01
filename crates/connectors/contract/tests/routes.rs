//! The routes, the actions and the codes of refusal are written three times: in the OpenAPI
//! documents, in the policies and in the code. They say the same.

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use common::{Document, strings};
use serde_json::{Value, json};
use sozu_connector_contract::{
    actions::{Action, HTTP_ROUTES, OnRefusal, ResourceType, Right, Service, Source},
    biscuit::{Policy, Refusal},
    types::{PrivilegedAction, Verb},
};

/// The operations of the `http` connector that need a token, in the order of the document.
fn protected(document: &Document) -> impl Iterator<Item = (&str, &str, &Value)> {
    let operations = document.operations();
    operations.filter(|(_, _, operation)| operation["security"] != json!([]))
}

fn as_json(right: &Right) -> Value {
    let clusters = right.backend_clusters.iter();
    let clusters: Vec<_> = clusters.map(ToString::to_string).collect();
    json!({
        "action": right.action,
        "resource": {"type": right.resource.0, "id": right.resource.1.to_string()},
        "affects": right.affects,
        "backend-clusters": clusters,
        "on-refusal": match right.on_refusal {
            OnRefusal::Deny => "deny",
            OnRefusal::Gap => "gap",
        },
    })
}

/// The rights of an operation, with the default of `on-refusal`.
fn described(operation: &Value) -> Value {
    let mut rights = operation["x-biscuit"].clone();
    for right in rights.as_array_mut().expect("rights") {
        let right = right.as_object_mut().expect("a right");
        right.entry("on-refusal").or_insert_with(|| json!("deny"));
    }
    rights
}

#[test]
fn the_table_of_routes_is_the_one_of_the_document() {
    let document = Document::read("http");
    let described: BTreeMap<_, _> = protected(&document)
        .map(|(path, method, operation)| {
            (
                (path.to_owned(), method.to_owned()),
                self::described(operation),
            )
        })
        .collect();
    let coded: BTreeMap<_, _> = (HTTP_ROUTES.iter())
        .map(|route| {
            let method = route.method.as_str().to_lowercase();
            let rights: Vec<_> = route.rights.iter().map(as_json).collect();
            ((route.path.to_owned(), method), Value::from(rights))
        })
        .collect();
    assert_eq!(HTTP_ROUTES.len(), coded.len(), "a route is there twice");
    for (route, rights) in &described {
        assert_eq!(coded.get(route), Some(rights), "{route:?}");
    }
    assert_eq!(coded.len(), described.len());
    assert_eq!(coded.len(), 46);

    let open: Vec<_> = (document.operations())
        .filter(|(_, _, operation)| operation["security"] == json!([]))
        .map(|(path, method, _)| (method, path))
        .collect();
    assert_eq!(open, [("get", "/livez"), ("get", "/readyz")]);
}

/// The actions of a policy: the name, and whether it is a read and privileged.
fn actions_of(policy: &Policy) -> BTreeMap<String, (bool, bool)> {
    let facts = policy.statements.iter();
    let facts = facts.filter_map(|s| s.source.strip_prefix("action(")?.strip_suffix(')'));
    facts
        .map(|terms| {
            let terms: Vec<_> = terms
                .split(", ")
                .map(|term| term.trim_matches('"'))
                .collect();
            let [name, class, scope] = terms.as_slice() else {
                panic!("three terms: {terms:?}");
            };
            assert!(matches!(*class, "read" | "write"), "{class}");
            assert!(matches!(*scope, "ordinary" | "privileged"), "{scope}");
            (
                (*name).to_owned(),
                (*class == "read", *scope == "privileged"),
            )
        })
        .collect()
}

#[test]
fn the_actions_of_the_code_are_those_of_the_policies() {
    for service in Service::ALL {
        let coded: BTreeMap<_, _> = (service.actions().iter())
            .map(|action| {
                (
                    action.to_string(),
                    (action.is_read(), action.is_privileged()),
                )
            })
            .collect();
        assert_eq!(
            coded.len(),
            service.actions().len(),
            "{service}: one is there twice"
        );
        assert_eq!(actions_of(&Policy::of(*service)), coded, "{service}");
    }
    let of_a_service: BTreeSet<_> = (Service::ALL.iter()).flat_map(|s| s.actions()).collect();
    assert_eq!(of_a_service, Action::ALL.iter().collect());
}

#[test]
fn the_actions_of_the_http_connector_are_those_of_its_routes() {
    let document = Document::read("http");
    let used: BTreeSet<String> = protected(&document)
        .flat_map(|(_, _, operation)| operation["x-biscuit"].as_array().expect("rights"))
        .map(|right| right["action"].as_str().expect("an action").to_owned())
        .collect();
    let coded = Service::Http.actions().iter().map(ToString::to_string);
    assert_eq!(used, coded.collect());

    let privileged = Service::Http.actions().iter().filter(|a| a.is_privileged());
    let privileged: BTreeSet<_> = privileged.map(|action| action.as_str()).collect();
    let listed: BTreeSet<_> = PrivilegedAction::ALL.iter().map(|a| a.as_str()).collect();
    assert_eq!(privileged, listed);
}

/// The types that an action can be about.
fn types_of(action: Action) -> &'static [ResourceType] {
    use ResourceType::*;
    match action {
        Action::ConfigRead | Action::ConfigApply => {
            &[Listener, Frontend, BackendCluster, Backend, Limit]
        }
        Action::ConfigDelete => &[Listener, Frontend, BackendCluster, Backend, Certificate],
        Action::CertificateRead | Action::CertificateApply => &[Certificate],
        Action::RevocationPublish => &[RevocationList],
        Action::SessionClose => &[BackendCluster],
        _ => &[Instance],
    }
}

/// The types of resources that an answer can show.
fn shown(document: &Document, node: &Value, seen: &mut BTreeSet<String>) {
    match node {
        Value::Array(items) => items.iter().for_each(|item| shown(document, item, seen)),
        Value::Object(fields) => {
            if let Some(target) = node.get("$ref").and_then(Value::as_str) {
                let name = target.rsplit('/').next().expect("a name");
                if seen.insert(name.to_owned()) {
                    shown(document, document.resolve(node), seen);
                }
            }
            (fields.values()).for_each(|field| shown(document, field, seen));
        }
        _ => {}
    }
}

fn type_of_schema(name: &str) -> Option<ResourceType> {
    Some(match name {
        "Listener" => ResourceType::Listener,
        "Frontend" | "RouteKey" => ResourceType::Frontend,
        "BackendCluster" => ResourceType::BackendCluster,
        "Backend" | "BackendKey" => ResourceType::Backend,
        "Limit" => ResourceType::Limit,
        "Certificate" => ResourceType::Certificate,
        _ => return None,
    })
}

/// What a route declares to the authorizer is what its request names and what its answer shows.
#[test]
fn a_route_declares_what_it_touches() {
    let document = Document::read("http");
    for (path, method, operation) in protected(&document) {
        let place = format!("{method} {path}");
        let route = HTTP_ROUTES
            .iter()
            .find(|route| route.path == path && route.method.as_str().eq_ignore_ascii_case(method));
        let rights = route.expect("a route").rights;

        // Where the document says that a value comes from.
        let of_path = document.object("/paths")[path].get("parameters");
        let parameters = [of_path, operation.get("parameters")].into_iter().flatten();
        let parameters: Vec<&Value> = parameters
            .flat_map(|list| list.as_array().expect("parameters"))
            .map(|parameter| document.resolve(parameter))
            .collect();
        let source = |parameter: &&Value| {
            let (place, name) = (parameter["in"].as_str(), parameter["name"].as_str());
            let (place, name) = (place.expect("in"), name.expect("name"));
            format!("$request.{place}.{name}")
        };
        let mut sources: BTreeSet<String> = parameters.iter().map(source).collect();
        let required = parameters.iter().filter(|p| p["required"] == json!(true));
        let required: BTreeSet<String> = required.map(source).collect();
        if let Some(body) = operation.pointer("/requestBody/content/application~1json/schema") {
            let body = document.resolve(body);
            let shapes = body.get("oneOf").and_then(Value::as_array);
            let shapes: Vec<&Value> = shapes.map_or_else(|| vec![body], |s| s.iter().collect());
            let fields = |shape: &&Value| -> BTreeSet<String> {
                let fields = document.resolve(shape)["properties"].as_object();
                let names = fields.expect("fields").keys();
                names.map(|name| format!("$request.body#/{name}")).collect()
            };
            // Only what every shape has.
            let common = shapes.iter().map(fields).reduce(|a, b| &a & &b);
            sources.extend(common.expect("a shape"));
        }

        for right in rights {
            let types = types_of(right.action);
            assert!(!right.affects.is_empty(), "{place}");
            assert!(
                right.affects.iter().all(|t| types.contains(t)),
                "{place}: {right:?}"
            );

            let id = right.resource.1.to_string();
            for named in id
                .split(['{', '}'])
                .filter(|part| part.starts_with("$request."))
            {
                assert!(sources.contains(named), "{place}: no {named}");
            }
            // Every backend cluster that the request names, and nothing else.
            let clusters: BTreeSet<_> = right
                .backend_clusters
                .iter()
                .map(ToString::to_string)
                .collect();
            let named = |source: &&String| {
                let name = source.rsplit(['.', '/']).next();
                source.contains("request.body") && name == Some("backend_cluster_id")
                    || !source.contains("request.body") && source.ends_with("backend_cluster_id")
            };
            let given: BTreeSet<_> = sources.iter().filter(named).cloned().collect();
            assert_eq!(clusters, given, "{place}");
            // A route that forgets to say that one is required lets a caller leave it out.
            for source in right.backend_clusters {
                let is_required = required.contains(&source.to_string());
                match source {
                    Source::Query(name) => assert!(!is_required, "{place}: {name}"),
                    Source::RequiredQuery(name) => assert!(is_required, "{place}: {name}"),
                    _ => {}
                }
            }

            // Only the certificates may be missing of an answer.
            let gap = right.on_refusal == OnRefusal::Gap;
            assert!(!gap || right.action == Action::CertificateRead, "{place}");
        }

        let scopes = strings(&operation["security"][0]["biscuit"]);
        let due = rights
            .iter()
            .filter(|right| right.on_refusal == OnRefusal::Deny);
        let due: Vec<_> = due.map(|right| right.action.as_str()).collect();
        assert_eq!(scopes, due, "{place}");

        let privileged = rights.iter().any(|right| right.action.is_privileged());
        assert_eq!(privileged, path.starts_with("/v1/privileged/"), "{place}");
        assert_eq!(
            privileged,
            operation.get("x-privileged") == Some(&json!(true)),
            "{place}"
        );

        assert_eq!(
            rights.iter().all(|right| right.action.is_read()),
            method == "get",
            "{place}"
        );
        if method == "get" {
            let mut names = BTreeSet::new();
            shown(&document, &operation["responses"]["200"], &mut names);
            let types: BTreeSet<_> = names
                .iter()
                .filter_map(|name| type_of_schema(name))
                .collect();
            let declared = rights
                .iter()
                .flat_map(|right| right.affects)
                .copied()
                .collect();
            let hidden: Vec<_> = types.difference(&declared).collect();
            assert!(
                hidden.is_empty(),
                "{place} shows {hidden:?} without the right"
            );
        } else {
            assert!(
                sources.contains("$request.header.Idempotency-Key"),
                "{place}"
            );
        }
    }
}

/// The verbs of the command socket that only read.
const READS: [&str; 13] = [
    "ListWorkers",
    "Status",
    "CountRequests",
    "ListListeners",
    "ListFrontends",
    "QueryClustersHashes",
    "QueryClusterById",
    "QueryMetrics",
    "QueryCertificatesFromTheState",
    "QueryCertificatesFromWorkers",
    "QueryMaxConnectionsPerIp",
    "QueryMaxConnectionsPerSubnet",
    "QueryProtectedHealthCheckSupport",
];

/// The verbs are those of `command.proto`, and no `GET` sends one that changes something.
#[test]
fn the_verbs_are_those_of_the_command_socket() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../command/src/command.proto");
    let proto = fs::read_to_string(path).expect("command.proto");
    let verbs = proto.split("oneof request_type {").nth(1).expect("verbs");
    let verbs = verbs.split("\n  }").next().expect("verbs");
    let of_sozu: BTreeSet<String> = (verbs.lines())
        .filter(|line| !line.trim_start().starts_with("//"))
        .filter_map(|line| line.split_once('=')?.0.split_whitespace().nth(1))
        .map(|name| name.replace('_', ""))
        .collect();
    assert!(of_sozu.contains("savestate"), "{of_sozu:?}");

    let document = Document::read("http");
    let writes: BTreeSet<&str> = Verb::ALL.iter().map(|verb| verb.as_str()).collect();
    let mut used = BTreeSet::new();
    for (path, method, operation) in protected(&document) {
        for verb in strings(&operation["x-sozu-commands"]) {
            let known = of_sozu.contains(&verb.to_lowercase());
            assert!(known, "{method} {path}: Sōzu has no {verb}");
            let is_read = READS.contains(&verb);
            assert!(is_read || writes.contains(verb), "{method} {path}: {verb}");
            assert!(is_read || method != "get", "{method} {path} sends {verb}");
            used.insert(verb);
        }
    }
    let unused: Vec<_> = writes.difference(&used).collect();
    assert!(unused.is_empty(), "no route sends {unused:?}");
}

/// The status that `x-biscuit-refusals` gives to a code: one, and one only.
fn status_of(document: &Document, code: &str) -> Option<u16> {
    let statuses = document.object("/x-biscuit-refusals").iter();
    let mut found = statuses.filter(|(_, patterns)| {
        strings(patterns)
            .into_iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(start) => code
                    .strip_prefix(start)
                    .is_some_and(|rest| !rest.is_empty()),
                None => code == pattern,
            })
    });
    let status = found.next()?.0.parse().expect("a status");
    assert!(found.next().is_none(), "{code} has two statuses");
    Some(status)
}

#[test]
fn a_refusal_has_the_status_of_the_document() {
    let document = Document::read("http");
    let status =
        |codes: &[&str]| Refusal(codes.iter().map(|code| (*code).to_owned()).collect()).status();
    for (expected, patterns) in document.object("/x-biscuit-refusals") {
        let expected: u16 = expected.parse().expect("a status");
        for pattern in strings(patterns) {
            let code = pattern.replace('*', "block-1:audience");
            assert_eq!(status(&[&code]), expected, "{code}");
        }
    }
    // With several reasons, 401 wins, then 403.
    assert_eq!(
        status(&["check:revocation-list", "no-right:backend", "signature"]),
        401
    );
    assert_eq!(status(&["check:revocation-list", "no-right:backend"]), 403);
    assert_eq!(status(&["check:revocation-list"]), 503);
    // What is on no list is a mistake of the connector, and hides none of the others.
    for mistake in [
        &["new-code"][..],
        &["check:new"],
        &["nothing-to-decide"],
        &[],
    ] {
        assert_eq!(status(mistake), 500, "{mistake:?}");
    }
    assert_eq!(status(&["new-code", "check:revocation-list"]), 503);
    // These two are for the client of the issuer.
    assert_eq!(status(&["check:grant-bounds"]), 403);
    assert_eq!(status(&["check:revision-digest"]), 403);

    // The names of the checks are in the policies, and the status of each is in the document.
    for service in Service::ALL {
        for statement in Policy::of(*service).statements {
            if statement.source.starts_with("check ") {
                let code = format!("check:{}", statement.id);
                let of_issuer = matches!(statement.id.as_str(), "grant-bounds" | "revision-digest");
                assert_eq!(status_of(&document, &code).is_none(), of_issuer, "{code}");
            }
        }
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cases.json");
    let cases: Value =
        serde_json::from_str(&fs::read_to_string(path).expect("cases")).expect("JSON");
    for case in cases["cases"].as_array().expect("cases") {
        let to = case["request"]["to"].as_str().expect("an audience");
        let Some(codes) = case.get("reasons").filter(|_| to.starts_with("http:")) else {
            continue;
        };
        for code in strings(codes) {
            let described = status_of(&document, code);
            assert_eq!(described, Some(status(&[code])), "{}: {code}", case["id"]);
        }
    }
}

/// The admin asks for rights that its policy knows, and hides only what has a type of resource.
#[test]
fn the_rights_of_the_admin_are_known() {
    let (document, http) = (Document::read("admin"), Document::read("http"));
    let mut used = BTreeSet::new();
    for (path, method, operation) in document.operations() {
        for right in operation["x-rights"].as_array().expect("rights") {
            let right = strings(right);
            let (action, on) = (right[0].parse(), right[1].parse::<ResourceType>());
            let action: Action = action.unwrap_or_else(|e| panic!("{method} {path}: {e}"));
            let on = on.unwrap_or_else(|e| panic!("{method} {path}: {e}"));
            assert!(
                Service::Admin.actions().contains(&action),
                "{method} {path}: {action}"
            );
            let of_an_instance = matches!(action, Action::ConfigRead | Action::CertificateRead);
            let hides = right.get(2) == Some(&"hides");
            assert!(hides || right.len() == 2, "{method} {path}: {right:?}");
            assert_eq!(hides, of_an_instance, "{method} {path}: {right:?}");
            assert!(
                !hides || types_of(action).contains(&on),
                "{method} {path}: {right:?}"
            );
            used.insert(action);
        }
    }
    assert_eq!(used, Service::Admin.actions().iter().copied().collect());

    // The admin keeps a resource with the fields that the `http` connector takes.
    let (kept, sent) = (
        document.object("/components/schemas"),
        http.object("/components/schemas"),
    );
    let sources = kept
        .values()
        .filter_map(|schema| schema.get("x-fields-from"));
    let sources = Value::from_iter(sources.cloned());
    assert_eq!(strings(&sources).len(), 6);
    for source in strings(&sources) {
        assert!(
            sent.contains_key(source),
            "the http connector has no {source}"
        );
    }
}
