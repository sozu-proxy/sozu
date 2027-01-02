//! The types take what the schemas of `openapi/http.yaml` take, and refuse what they refuse.
//!
//! Each schema gives its samples: every field, only those it needs, each word, each bound. What is
//! next to them is wrong: a field less, one more, a word that is on no list, a number too far.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{Document, strings};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use sozu_connector_contract::{
    canonical,
    types::{self, *},
};

/// Reads a value as a type and writes it again.
type ReadAndWrite = fn(&Value) -> Result<Value, String>;

fn through<T: Serialize + DeserializeOwned>(value: &Value) -> Result<Value, String> {
    let read: T = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    serde_json::to_value(read).map_err(|e| e.to_string())
}

macro_rules! table {
    ($($name:ident)+) => { [$((stringify!($name), through::<types::$name> as ReadAndWrite),)+] };
}

/// Each schema and its type, which have the same name.
fn schemas() -> BTreeMap<&'static str, ReadAndWrite> {
    BTreeMap::from(table! {
        Timestamp SocketAddress Etag ListenerId FrontendId BackendKey BackendClusterId Fingerprint
        OperationId BootId SecretReference WorkerState SozuIdentity Instance Capability
        Capabilities ListenerTimeouts Http2Settings Hsts Forwarding ClientAuth ListenerTls
        ListenerTlsPatch UdpListenerSettings Listener ListenerCreate ListenerPatch PathMatch
        HeaderPredicate Tags HttpRouteKey TcpRouteKey UdpRouteKey RouteKey Redirect Rewrite
        HeaderEditWrite HeaderEdit HttpFrontend TcpFrontend UdpFrontend Frontend
        HttpFrontendWrite TcpFrontendWrite UdpFrontendWrite FrontendCreate StatusRange
        HealthCheckTls HealthCheckWrite HealthCheck LoadBalancing BackendClusterLimits
        FailureHandling UdpBackendClusterSettings BackendClusterWrite BackendCluster BackendWrite
        Backend DeletionEffects CertificateWrite Certificate Limit Limits LimitWrite Gap
        InstanceState MetricValue BackendClusterMetrics Metrics BackendStateEvent EventGap
        WorkerOutcome CommandOutcome Operation Problem LifecycleRequest StateExportRequest
        StateImportRequest ReloadRequest SessionClosureRequest RevocationListWrite
        RevocationListStatus
    })
}

/// A value that a schema takes, and what the type writes after it read it.
#[derive(Clone, Debug)]
struct Sample {
    given: Value,
    written: Value,
}

impl Sample {
    fn same(value: impl Into<Value>) -> Self {
        let value = value.into();
        Self {
            given: value.clone(),
            written: value,
        }
    }
}

/// Strings that match a pattern, and strings that do not.
fn of_pattern(pattern: &str) -> (Vec<String>, Vec<String>) {
    let (a, b) = ("a".repeat(64), "0".repeat(63));
    let (right, wrong): (Vec<&str>, Vec<&str>) = match pattern {
        r"^(\d{1,3}(\.\d{1,3}){3}|\[[0-9A-Fa-f:.]+\]):\d{1,5}$" => (
            vec!["192.0.2.10:443", "[2001:db8::1]:8080"],
            vec![
                "192.0.2.10",
                "localhost:80",
                "[fe80::1%eth0]:80",
                "[fe80::1%0]:80",
                "192.0.2.999:80",
            ],
        ),
        "^lst_[a-z2-7]{26}$" => (
            vec!["lst_ek5lyjmmimsztpffcesge5moim"],
            vec![
                "lst_ek5lyjmmimsztpffcesge5moi",
                "lst_ek5lyjmmimsztpffcesge5moi1",
                "fe_ek5lyjmmimsztpffcesge5moim",
            ],
        ),
        "^fe_[a-z2-7]{26}$" => (
            vec!["fe_j74ouiruo2kckarm4ytcjpvrzm"],
            vec![
                "fe_J74ouiruo2kckarm4ytcjpvrzm",
                "j74ouiruo2kckarm4ytcjpvrzm",
            ],
        ),
        "^be_[a-z2-7]{26}$" => (
            vec!["be_ed5azdvnvhqqk5c4bpxak6bawl"],
            vec!["be_ed5azdvnvhqqk5c4bpxak6bawl\n", "be_"],
        ),
        "^[0-9a-f]{64}$" => (vec![&a], vec![&b, "sha256:00"]),
        "^op_[0-9A-HJKMNP-TV-Z]{26}$" => (
            vec!["op_01KDT0Q7M3E7RB6QKX1M4TVN2C"],
            vec![
                "op_01KDT0Q7M3E7RB6QKX1M4TVN2U",
                "op_01kdt0q7m3e7rb6qkx1m4tvn2c",
            ],
        ),
        "^boot_[0-9A-HJKMNP-TV-Z]{26}$" => (
            vec!["boot_01KDSZ9Y3E7RB6QKX1M4TVN2C8"],
            vec![
                "boot_01KDSZ9Y3E7RB6QKX1M4TVN2CI",
                "01KDSZ9Y3E7RB6QKX1M4TVN2C8",
            ],
        ),
        "^[a-z0-9][a-z0-9._-]{0,127}$" => (
            vec!["shop-tls", "0.a_b-c"],
            vec!["../key", ".key", "a/b", "Key", ""],
        ),
        "^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$" => {
            (vec!["v3", "2026-12-31", &a], vec!["-1", "v 3", ""])
        }
        "^http:" => (vec!["http:lb-03"], vec!["admin:jardin", "https:lb-03"]),
        "^sha256:[0-9a-f]{64}$" => {
            let digest = format!("sha256:{a}");
            return (
                vec![digest.clone()],
                vec![a, digest + "0", "sha256:".to_owned()],
            );
        }
        "^[a-z0-9][a-z0-9-]{0,63}$" => (vec!["nightly", "0-a", &a], vec!["a.b", "-a", "/etc", ""]),
        "^[A-Za-z0-9_-]+$" => (vec!["Eq_-"], vec!["", "a+/b", "AA=="]),
        other => panic!("give samples for the pattern {other}"),
    };
    let owned = |strings: Vec<&str>| strings.into_iter().map(str::to_owned).collect();
    (owned(right), owned(wrong))
}

fn is_ref(schema: &Value) -> bool {
    schema.get("$ref").is_some()
}

/// What a schema says of `null`, beside its own type: `type: [string, "null"]`.
fn types_of(schema: &Value) -> Vec<&str> {
    match &schema["type"] {
        Value::String(name) => vec![name],
        names => strings(names),
    }
}

fn required(schema: &Value) -> BTreeSet<&str> {
    let required = schema.get("required");
    required.map_or_else(BTreeSet::new, |names| strings(names).into_iter().collect())
}

fn with(object: &Value, name: &str, field: Value) -> Value {
    let mut object = object.as_object().expect("an object").clone();
    object.insert(name.to_owned(), field);
    object.into()
}

fn without(object: &Value, name: &str) -> Value {
    let mut object = object.as_object().expect("an object").clone();
    object.remove(name);
    object.into()
}

impl Document {
    /// The values that a schema takes: one of each kind, the first with all its fields.
    fn samples(&self, schema: &Value) -> Vec<Sample> {
        if let Some(constant) = schema.get("const") {
            return vec![Sample::same(constant.clone())];
        }
        if let Some(shapes) = schema.get("oneOf") {
            let shapes = shapes.as_array().expect("shapes");
            return shapes.iter().flat_map(|s| self.nested(s)).collect();
        }
        if is_ref(schema) {
            return self.samples(self.resolve(schema));
        }
        let mut samples = Vec::new();
        for kind in types_of(schema) {
            samples.extend(match kind {
                "null" => vec![Sample::same(Value::Null)],
                "boolean" => vec![Sample::same(true), Sample::same(false)],
                "string" | "integer" if schema.get("enum").is_some() => {
                    let words = schema["enum"].as_array().expect("words").iter();
                    words
                        .filter(|w| !w.is_null())
                        .cloned()
                        .map(Sample::same)
                        .collect()
                }
                "string" => match schema.get("pattern").and_then(Value::as_str) {
                    Some(pattern) => of_pattern(pattern)
                        .0
                        .into_iter()
                        .map(Sample::same)
                        .collect(),
                    // In characters: `é` is two bytes.
                    None if schema.get("minLength").is_some() => {
                        let longest = schema["maxLength"].as_u64().expect("a longest length");
                        let longest = usize::try_from(longest).expect("a length");
                        vec![Sample::same("text"), Sample::same("é".repeat(longest))]
                    }
                    None => vec![Sample::same("text")],
                },
                "integer" => [
                    Some(&json!(1)),
                    schema.get("minimum"),
                    schema.get("maximum"),
                ]
                .into_iter()
                .flatten()
                .filter(|n| {
                    schema
                        .get("minimum")
                        .is_none_or(|min| n.as_i64() >= min.as_i64())
                })
                .cloned()
                .map(Sample::same)
                .collect(),
                "array" => {
                    let items = self.nested(&schema["items"]);
                    let (given, written) = (
                        items.iter().map(|s| s.given.clone()),
                        items.iter().map(|s| s.written.clone()),
                    );
                    vec![
                        Sample {
                            given: given.collect(),
                            written: written.collect(),
                        },
                        Sample::same(json!([])),
                    ]
                }
                "object" => self.objects(schema),
                other => panic!("a schema of type {other}"),
            });
        }
        samples
    }

    /// Inside another schema, one value of each shape is enough: each schema has its own turn.
    fn nested(&self, schema: &Value) -> Vec<Sample> {
        let target = self.resolve(schema);
        let mut samples = self.samples(target);
        if is_ref(schema) && target.get("oneOf").is_none() {
            samples.truncate(1);
        }
        samples
    }

    fn objects(&self, schema: &Value) -> Vec<Sample> {
        let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
            let field = &schema["additionalProperties"];
            assert!(field.is_object(), "a map says what it holds: {schema}");
            let names = schema.pointer("/propertyNames/enum");
            let names = names.map_or_else(|| vec!["503", "owner"], strings);
            let fields: Vec<_> = self.nested(field);
            let fields = names.iter().zip(fields.iter().cycle());
            let (given, written): (Map<_, _>, Map<_, _>) = fields
                .map(|(name, s)| {
                    let name = (*name).to_owned();
                    ((name.clone(), s.given.clone()), (name, s.written.clone()))
                })
                .unzip();
            let full = Sample {
                given: given.into(),
                written: written.into(),
            };
            return vec![full, Sample::same(json!({}))];
        };
        let required = required(schema);
        let fields: BTreeMap<&str, Vec<Sample>> = (properties.iter())
            .map(|(name, field)| (name.as_str(), self.nested(field)))
            .collect();
        let object = |names: &mut dyn Iterator<Item = &&str>| {
            let (given, written): (Map<_, _>, Map<_, _>) = names
                .map(|name| {
                    let first = fields[name][0].clone();
                    (
                        ((*name).to_owned(), first.given),
                        ((*name).to_owned(), first.written),
                    )
                })
                .unzip();
            Sample {
                given: given.into(),
                written: written.into(),
            }
        };
        let full = object(&mut fields.keys());
        let mut samples = vec![full.clone(), object(&mut required.iter())];
        for (name, field) in &fields {
            samples.extend(field.iter().skip(1).map(|field| Sample {
                given: with(&full.given, name, field.given.clone()),
                // An optional field that is `null` says the same as an absent one.
                written: if field.written.is_null() && !required.contains(name) {
                    without(&full.written, name)
                } else {
                    with(&full.written, name, field.written.clone())
                },
            }));
        }
        if schema.get("additionalProperties") != Some(&json!(false)) {
            // A later version of the connector can say more. Its clients ignore it.
            samples.push(Sample {
                given: with(&full.given, "added_later", json!(1)),
                written: full.written,
            });
        }
        samples
    }

    /// The values that a schema refuses, close to those that it takes.
    fn wrong(&self, schema: &Value) -> Vec<Value> {
        let schema = self.resolve(schema);
        if let Some(constant) = schema.get("const") {
            let other = if constant.is_boolean() {
                json!(false)
            } else {
                json!("other")
            };
            return vec![other, Value::Null, json!(7)];
        }
        if let Some(shapes) = schema.get("oneOf").and_then(Value::as_array) {
            let takes_null = shapes.iter().any(|shape| shape["type"] == "null");
            let shapes = shapes.iter().filter(|shape| shape["type"] != "null");
            let wrong = shapes.flat_map(|shape| self.wrong(shape));
            return wrong
                .filter(|value| !(takes_null && value.is_null()))
                .collect();
        }
        let kinds = types_of(schema);
        let mut wrong = vec![json!(1.5), json!([[]])];
        if !kinds.contains(&"null") {
            wrong.push(Value::Null);
        }
        for kind in kinds {
            match kind {
                "null" => {}
                "boolean" => wrong.extend([json!("true"), json!(1)]),
                "string" => {
                    wrong.extend([json!(7), json!({}), json!(true)]);
                    if schema.get("enum").is_some() {
                        wrong.extend([json!("no-such-word"), json!("")]);
                    }
                    // A name has both bounds, and its type holds them.
                    if schema.get("minLength").is_some() {
                        let longest = schema["maxLength"].as_u64().expect("a longest length");
                        let longest = usize::try_from(longest).expect("a length");
                        wrong.extend([json!(""), json!("é".repeat(longest + 1))]);
                    }
                    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
                        wrong.extend(of_pattern(pattern).1.into_iter().map(Value::from));
                    }
                }
                "integer" => {
                    wrong.push(json!("1"));
                    if schema.get("enum").is_some() {
                        wrong.extend([json!(0), json!(404_000)]);
                    }
                    let bound = |name: &str| schema.get(name).and_then(Value::as_i64);
                    wrong.extend(bound("minimum").map(|minimum| json!(minimum - 1)));
                    wrong.extend(bound("maximum").map(|maximum| json!(maximum + 1)));
                }
                "array" => {
                    wrong.push(json!({}));
                    let items = self.wrong(&schema["items"]).into_iter();
                    wrong.extend(items.map(|item| json!([item])));
                }
                "object" => wrong.extend(self.wrong_objects(schema)),
                other => panic!("a schema of type {other}"),
            }
        }
        wrong
    }

    fn wrong_objects(&self, schema: &Value) -> Vec<Value> {
        let full = self.objects(schema).swap_remove(0).given;
        let fields: Vec<Value> = full
            .as_object()
            .expect("an object")
            .values()
            .cloned()
            .collect();
        // An object without names is another thing, even with all its fields in their order.
        let mut wrong = vec![json!([]), fields.into(), json!("text")];
        let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
            let fields = self.wrong(&schema["additionalProperties"]).into_iter();
            let names = schema.pointer("/propertyNames/enum");
            let name = names.map_or("503", |names| strings(names)[0]);
            wrong.extend(fields.map(|field| json!({ name: field })));
            wrong.extend(names.map(|_| json!({ "no_such_name": 1 })));
            return wrong;
        };
        wrong.extend(required(schema).iter().map(|name| without(&full, name)));
        if schema.get("additionalProperties") == Some(&json!(false)) {
            wrong.push(with(&full, "no_such_field", json!(1)));
        }
        for (name, field) in properties {
            let fields = self.wrong(field).into_iter();
            wrong.extend(fields.map(|field| with(&full, name, field)));
        }
        wrong
    }
}

#[test]
fn every_schema_has_its_type() {
    let document = Document::read("http");
    let described: BTreeSet<&str> = (document.object("/components/schemas").keys())
        .map(String::as_str)
        .collect();
    let types = schemas();
    assert_eq!(described, types.keys().copied().collect());
    assert_eq!(described.len(), 82);
}

#[test]
fn a_type_takes_what_its_schema_takes() {
    let document = Document::read("http");
    let mut count = 0;
    for (name, through) in schemas() {
        for sample in document.samples(&document.object("/components/schemas")[name]) {
            let written = through(&sample.given);
            let written = written.unwrap_or_else(|e| panic!("{name}: {e}: {}", sample.given));
            assert_eq!(written, sample.written, "{name}: {}", sample.given);
            count += 1;
        }
    }
    println!("{count} values read and written");
    assert!(count > 700, "{count}");
}

#[test]
fn a_type_refuses_what_its_schema_refuses() {
    let document = Document::read("http");
    let (mut count, mut taken) = (0, Vec::new());
    for (name, through) in schemas() {
        for value in document.wrong(&document.object("/components/schemas")[name]) {
            count += 1;
            if through(&value).is_ok() {
                taken.push(format!("{name}: {value}"));
            }
        }
    }
    println!("{count} values refused");
    taken.truncate(20);
    assert!(taken.is_empty(), "taken:\n{}", taken.join("\n"));
    assert!(count > 3000, "{count}");
}

/// The pages are in no schema of their own.
#[test]
fn a_page_is_an_object() {
    let page = json!({"items": [], "next_page_token": null, "epoch": "e1"});
    assert!(through::<Page<Listener>>(&page).is_ok());
    for wrong in [json!([[], null, "e1"]), without(&page, "next_page_token")] {
        assert!(through::<Page<Listener>>(&wrong).is_err(), "{wrong}");
    }
}

/// Two readers of one body could each take another of the two values.
#[test]
fn a_field_is_there_once() {
    let once = r#"{"protocol": "udp", "address": "192.0.2.10:53"}"#;
    let twice = r#"{"protocol": "udp", "address": "192.0.2.10:53", "address": "192.0.2.11:53"}"#;
    assert!(serde_json::from_str::<UdpRouteKey>(once).is_ok());
    assert!(serde_json::from_str::<UdpRouteKey>(twice).is_err());
    // With several shapes, the value is read before its type is known.
    assert!(serde_json::from_str::<RouteKey>(once).is_ok());
    assert!(serde_json::from_str::<RouteKey>(twice).is_err());
}

/// Calls `seen` on each example of a body: where it is, its schema, and the value.
fn examples(document: &Document, seen: &mut dyn FnMut(&str, &Value, &Value)) {
    let mut media = |place: &str, content: &Value| {
        for (kind, entry) in content.as_object().expect("content") {
            let examples = entry["examples"].as_object();
            let examples = examples.unwrap_or_else(|| panic!("{place}: no example of {kind}"));
            for (name, example) in examples {
                let value = &document.resolve(example)["value"];
                seen(&format!("{place} {name}"), &entry["schema"], value);
            }
        }
    };
    for (path, method, operation) in document.operations() {
        let place = format!("{method} {path}");
        if let Some(body) = operation.get("requestBody") {
            media(&place, &body["content"]);
        }
        for (status, response) in operation["responses"].as_object().expect("responses") {
            if let Some(content) = document.resolve(response).get("content") {
                media(&format!("{place} {status}"), content);
            }
        }
    }
}

/// The type of a body: the one of its schema, or a page of items.
fn of_body(types: &BTreeMap<&str, ReadAndWrite>, schema: &Value) -> ReadAndWrite {
    let name = |schema: &Value| {
        let target = schema["$ref"].as_str().expect("a named schema");
        target.rsplit('/').next().expect("a name").to_owned()
    };
    if is_ref(schema) {
        return types[name(schema).as_str()];
    }
    match name(&schema["properties"]["items"]["items"]).as_str() {
        "Listener" => through::<Page<Listener>>,
        "Frontend" => through::<Page<Frontend>>,
        "BackendCluster" => through::<Page<BackendCluster>>,
        "Backend" => through::<Page<Backend>>,
        "Certificate" => through::<Page<Certificate>>,
        "Operation" => through::<OperationPage>,
        "WorkerState" => through::<Workers>,
        other => panic!("no page of {other}"),
    }
}

/// An optional field that is `null` is written as an absent one.
fn same(given: &Value, written: &Value) -> bool {
    match (given, written) {
        (Value::Object(given), Value::Object(written)) => {
            let known = written.keys().all(|name| given.contains_key(name));
            let mut fields = given.iter();
            known
                && fields.all(|(name, field)| {
                    (written.get(name)).map_or(field.is_null(), |written| same(field, written))
                })
        }
        (Value::Array(given), Value::Array(written)) => {
            given.len() == written.len() && given.iter().zip(written).all(|(g, w)| same(g, w))
        }
        _ => given == written,
    }
}

#[test]
fn every_example_has_its_type() {
    let document = Document::read("http");
    let types = schemas();
    let mut count = 0;
    let mut check = |place: &str, through: ReadAndWrite, value: &Value| {
        let written = through(value).unwrap_or_else(|e| panic!("{place}: {e}"));
        assert!(same(value, &written), "{place}: {value} became {written}");
        count += 1;
    };
    examples(&document, &mut |place, schema, value| {
        let Some(stream) = value.as_str() else {
            return check(place, of_body(&types, schema), value);
        };
        for message in stream.trim().split("\n\n") {
            let line = |name: &str| {
                let found = message.lines().find_map(|line| line.strip_prefix(name));
                found.unwrap_or_else(|| panic!("{place}: no `{name}` in {message}"))
            };
            let data = serde_json::from_str(line("data: ")).expect("JSON");
            let of_event = match line("event: ") {
                "backend-state" => types["BackendStateEvent"],
                "gap" => types["EventGap"],
                other => panic!("{place}: no event is {other}"),
            };
            check(place, of_event, &data);
        }
    });
    println!("{count} examples");
    assert!(count > 1000, "{count}");
}

/// Calls `seen` on each object of a value.
fn objects(value: &Value, seen: &mut dyn FnMut(&Value)) {
    match value {
        Value::Object(fields) => {
            seen(value);
            fields.values().for_each(|field| objects(field, seen));
        }
        Value::Array(items) => items.iter().for_each(|item| objects(item, seen)),
        _ => {}
    }
}

/// The identifiers of the examples are the ones that the code computes.
#[test]
fn every_identifier_of_an_example_is_computed() {
    fn read<T: DeserializeOwned>(value: &Value) -> T {
        serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("{e}: {value}"))
    }
    let document = Document::read("http");
    let mut counts = BTreeMap::<&str, usize>::new();
    examples(&document, &mut |place, _, value| {
        objects(value, &mut |object| {
            let has = |names: &[&str]| names.iter().all(|name| object.get(name).is_some());
            let (name, computed) = if has(&["frontend_id", "key"]) {
                let id = canonical::frontend_id(&read(&object["key"]));
                ("frontend_id", id.to_string())
            } else if has(&["listener_id", "protocol", "address", "interface"]) {
                let (protocol, address) = (read(&object["protocol"]), read(&object["address"]));
                let interface = object["interface"].as_str();
                let id = canonical::listener_id(protocol, address, interface);
                ("listener_id", id.to_string())
            } else if has(&["backend_key", "backend_cluster_id", "backend_id", "address"]) {
                let key = canonical::backend_key(
                    &read(&object["backend_cluster_id"]),
                    &read(&object["backend_id"]),
                    read(&object["address"]),
                );
                ("backend_key", key.to_string())
            } else if has(&["effects_digest"]) {
                let effects: DeletionEffects = read(object);
                let frontends = effects.frontends.iter();
                let frontends = frontends.map(|f| (f.frontend_id.as_str(), f.etag.as_str()));
                let backends = effects.backends.iter();
                let backends = backends.map(|b| (b.backend_key.as_str(), b.etag.as_str()));
                let digest = canonical::effects_digest(frontends.chain(backends));
                ("effects_digest", digest.to_string())
            } else {
                return;
            };
            assert_eq!(object[name], computed.as_str(), "{place}");
            *counts.entry(name).or_default() += 1;
        });
    });
    println!("{counts:?}");
    assert_eq!(counts.len(), 4, "{counts:?}");
}

/// TO SEE THIS RED: compare the whole name with the lists in `HeaderName::is_sensitive`, or do not
/// lower its case.
#[test]
fn the_name_of_a_header_says_that_its_value_is_hidden() {
    let is_sensitive = |name: &str| {
        let name: HeaderName = name.parse().expect("a name");
        name.is_sensitive()
    };
    for name in [
        "authorization",
        "Proxy-Authorization",
        "Cookie",
        "set-cookie",
        "X-API-Key",
        "x-apikey",
        "x_api_key",
        "Ocp-Apim-Subscription-Key",
        "x-auth",
        "x-auth-token",
        "X-AccessToken",
        "x-amz-security-token",
        "x-vault-token",
        "x-client-secret",
        "x-jwt-assertion",
        "x-session-id",
        "x-hub-signature-256",
        "x-user-password",
    ] {
        assert!(is_sensitive(name), "{name}");
    }
    for name in [
        "host",
        "x-forwarded-for",
        "x-real-ip",
        "x-author",
        "www-authenticate",
        "surrogate-key",
        "x-key",
        "x-request-id",
        "strict-transport-security",
        "cache-control",
        "x-inside",
    ] {
        assert!(!is_sensitive(name), "{name}");
    }
}

/// A log that shows a request shows no value of a header, and no list.
#[test]
fn a_secret_value_is_not_displayed() {
    let frontend = json!({
        "key": {
            "protocol": "https", "address": "192.0.2.10:443", "hostname": "www.example.com",
            "path": {"kind": "prefix", "value": "/"},
            "header_predicates": [{"name": "x-key", "kind": "exact", "value": "hunter2"}],
        },
        "header_edits": [{"applies_to": "request", "name": "authorization", "value": "hunter2"}],
    });
    let read: FrontendCreate = serde_json::from_value(frontend.clone()).expect("a frontend");
    let shown = format!("{read:?}");
    assert!(
        shown.contains("[masked]") && !shown.contains("hunter2"),
        "{shown}"
    );
    assert!(
        serde_json::to_string(&read)
            .expect("JSON")
            .contains("hunter2")
    );

    let edit = json!({
        "applies_to": "request", "name": "authorization", "value": null, "value_masked": true,
        "secret_ref": null,
    });
    assert!(serde_json::from_value::<HeaderEdit>(edit.clone()).is_ok());
    for (value, hidden) in [(json!(424_242), "424242"), (json!(["hunter2"]), "hunter2")] {
        let edit = with(&edit, "value", value);
        let refused = serde_json::from_value::<HeaderEdit>(edit).expect_err("no string");
        assert!(!refused.to_string().contains(hidden), "{refused}");
    }

    let list = |text: &str| serde_json::from_value::<RevocationListWrite>(json!({"list": text}));
    let shown = format!("{:?}", list("aHVudGVyMg").expect("a list"));
    assert_eq!(shown, "RevocationListWrite { list: [masked] }");
    let refused = list("aHVudGVyMg==").expect_err("padding").to_string();
    assert!(!refused.contains("aHVudGVyMg"), "{refused}");
}
