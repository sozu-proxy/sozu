//! The canonical form against the vectors of RFC 8785 and of the contract.

use std::net::{SocketAddr, SocketAddrV6};

use serde_json::{Value, json};
use sozu_connector_contract::{
    canonical::{
        NotCanonical, backend_key, digest, effects_digest, frontend_id, listener_id,
        to_canonical_json,
    },
    types::{Protocol, RouteKey, SocketAddress},
};

fn canonical(text: &str) -> String {
    let value: Value = serde_json::from_str(text).expect("JSON");
    to_canonical_json(&value).expect("a canonical form")
}

/// The zone of an IPv6 address is a number here, and a name in a text: neither goes through.
#[test]
fn an_address_with_a_zone_is_refused() {
    let zoned =
        |scope_id| SocketAddrV6::new("fe80::1".parse().expect("an address"), 80, 0, scope_id);
    assert!(SocketAddress::try_from(SocketAddr::from(zoned(0))).is_ok());
    assert!(SocketAddress::try_from(SocketAddr::from(zoned(2))).is_err());
}

fn address(text: &str) -> SocketAddress {
    text.parse().expect("an address")
}

fn route(key: Value) -> RouteKey {
    serde_json::from_value(key).expect("a key")
}

/// RFC 8785, section 3.2.3: the order is the one of UTF-16, where U+1F600 is before U+FB33.
#[test]
fn keys_are_in_the_order_of_utf_16() {
    let given = r#"{
        "\u20ac": "Euro Sign",
        "\r": "Carriage Return",
        "\ufb33": "Hebrew Letter Dalet With Dagesh",
        "1": "One",
        "\ud83d\ude00": "Emoji: Grinning Face",
        "\u0080": "Control",
        "\u00f6": "Latin Small Letter O With Diaeresis"
    }"#;
    assert_eq!(
        canonical(given),
        "{\"\\r\":\"Carriage Return\",\"1\":\"One\",\"\u{80}\":\"Control\",\
         \"ö\":\"Latin Small Letter O With Diaeresis\",\"€\":\"Euro Sign\",\
         \"😀\":\"Emoji: Grinning Face\",\"\u{fb33}\":\"Hebrew Letter Dalet With Dagesh\"}"
    );
}

/// RFC 8785, section 3.2.2: which characters are escaped, and how.
#[test]
fn strings_are_escaped_one_way() {
    let given = r#"{"string": "\u20ac$\u000F\u000aA'\u0042\u0022\u005c\\\"\/", "literals": [null, true, false]}"#;
    assert_eq!(
        canonical(given),
        r#"{"literals":[null,true,false],"string":"€$\u000f\nA'B\"\\\\\"/"}"#
    );
    assert_eq!(
        canonical(r#""\b\t\f\u001f\u007f\u2028""#),
        "\"\\b\\t\\f\\u001f\u{7f}\u{2028}\""
    );
    // Neither the spaces nor the order of who wrote it are left, at any depth.
    assert_eq!(
        canonical(r#" { "b" : [ { "d" : 1 , "c" : {} } ] , "a" : [ ] } "#),
        r#"{"a":[],"b":[{"c":{},"d":1}]}"#
    );
}

/// Two languages write an integer the same way as long as a `double` holds it.
#[test]
fn a_number_is_an_integer_that_every_language_holds() {
    let largest = 9_007_199_254_740_991_i64;
    assert_eq!(
        to_canonical_json(&[0, 7, -7, largest, -largest]).expect("integers"),
        "[0,7,-7,9007199254740991,-9007199254740991]"
    );
    for wrong in [
        json!(largest + 1),
        json!(-largest - 1),
        json!(u64::MAX),
        json!(i64::MIN),
        json!(1.5),
        json!(1.0),
    ] {
        let refused = to_canonical_json(&json!({ "deep": [wrong] }));
        assert!(matches!(refused, Err(NotCanonical::Number)), "{refused:?}");
    }
}

#[test]
fn a_digest_says_its_algorithm() {
    assert_eq!(
        digest(&json!({})).expect("a digest").as_str(),
        "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
    );
    let (one, other) = (json!({"a": 1, "b": 2}), json!({"b": 2, "a": 1}));
    assert_eq!(digest(&one).expect("one"), digest(&other).expect("other"));
    assert_ne!(
        digest(&one).expect("one"),
        digest(&json!({"a": 1})).expect("less")
    );
}

/// The vectors of the contract, which Python computed.
#[test]
fn an_identifier_is_made_of_the_key_only() {
    let https = address("192.0.2.10:443");
    assert_eq!(
        listener_id(Protocol::Https, https, None).as_str(),
        "lst_ek5lyjmmimsztpffcesge5moim"
    );
    assert_ne!(
        listener_id(Protocol::Https, https, Some("eth0")),
        listener_id(Protocol::Https, https, None)
    );

    for (key, expected) in [
        (
            json!({
                "protocol": "https", "address": "192.0.2.10:443", "hostname": "www.example.com",
                "path": {"kind": "prefix", "value": "/"},
            }),
            "fe_j74ouiruo2kckarm4ytcjpvrzm",
        ),
        (
            json!({
                "protocol": "https", "address": "192.0.2.10:443", "hostname": "api.example.com",
                "path": {"kind": "prefix", "value": "/v2"}, "method": "POST",
                "header_predicates": [{"name": "X-Canary", "kind": "exact", "value": "1"}],
            }),
            "fe_a4w6p2dl6akzgkljwyfllpon7e",
        ),
        (
            json!({"protocol": "udp", "address": "192.0.2.10:53"}),
            "fe_wzb2ge7s2q3jjg5i3fpknp62uz",
        ),
    ] {
        assert_eq!(frontend_id(&route(key)).as_str(), expected);
    }

    let backend = address("198.51.100.11:8080");
    let key = |cluster: &str, id: &str| {
        let (cluster, id) = (cluster.parse(), id.parse());
        backend_key(
            &cluster.expect("a cluster"),
            &id.expect("a backend"),
            backend,
        )
    };
    assert_eq!(
        key("shop-web", "web-1").as_str(),
        "be_ed5azdvnvhqqk5c4bpxak6bawl"
    );
    // No separator to guess: what is in one name does not go to the next.
    assert_ne!(key("shop", "-web"), key("shop-", "web"));
}

/// What says the same gives the same identifier, and nothing else does.
#[test]
fn an_identifier_ignores_how_the_key_was_written() {
    let key = |method: Value, predicates: Value| {
        route(json!({
            "protocol": "http", "address": "[2001:DB8:0::1]:80", "hostname": "www.example.com",
            "path": {"kind": "equals", "value": "/"}, "method": method,
            "header_predicates": predicates,
        }))
    };
    let a = json!({"name": "x-a", "kind": "present"});
    let b = json!({"name": "x-b", "kind": "exact", "value": "1"});
    let id = |predicates: Value| frontend_id(&key(Value::Null, predicates));
    let both = id(json!([a, b]));
    assert_eq!(both, id(json!([b, a, b])));
    assert_eq!(
        both,
        id(json!([{"name": "X-A", "kind": "present", "value": null}, b]))
    );
    assert_ne!(both, id(json!([a])));
    assert_ne!(
        both,
        id(json!([a, {"name": "x-b", "kind": "regex", "value": "1"}]))
    );
    // The value of a predicate has a case.
    assert_ne!(
        id(json!([{"name": "x-a", "kind": "exact", "value": "A"}])),
        id(json!([{"name": "x-a", "kind": "exact", "value": "a"}]))
    );
    assert_ne!(id(json!([])), frontend_id(&key(json!("GET"), json!([]))));

    let absent = json!({
        "protocol": "http", "address": "[2001:db8::1]:80", "hostname": "www.example.com",
        "path": {"kind": "equals", "value": "/"},
    });
    assert_eq!(id(json!([])), frontend_id(&route(absent)));

    // The order of ALPN protocols is a preference, so it stays.
    let tcp = |alpn: Value| {
        frontend_id(&route(json!({
            "protocol": "tcp", "address": "192.0.2.10:443", "sni": "db.example.com", "alpn": alpn,
        })))
    };
    assert_ne!(
        tcp(json!(["h2", "http/1.1"])),
        tcp(json!(["http/1.1", "h2"]))
    );
}

/// The vectors are those of `sha256sum`.
#[test]
fn the_digest_of_effects_changes_with_each_of_them() {
    let (a, b) = (("be_a", "W/\"1\""), ("fe_b", "W/\"2\""));
    let both = effects_digest([a, b]);
    assert_eq!(
        both.as_str(),
        "sha256:7a77a9e8d3c454115fc57a2815bcd38e3f94a9363b2705394561c0a3e418b153"
    );
    assert_eq!(both, effects_digest([b, a]));
    assert_ne!(both, effects_digest([a]));
    assert_ne!(both, effects_digest([a, ("fe_b", "W/\"3\"")]));
    assert_eq!(
        effects_digest([]).as_str(),
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}
