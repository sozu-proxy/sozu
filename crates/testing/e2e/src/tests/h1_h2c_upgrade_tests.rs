//! The cleartext HTTP/2 upgrade, `Upgrade: h2c`, never opens a tunnel.
//!
//! A client that sends `Upgrade: h2c` with `Connection: Upgrade,
//! HTTP2-Settings` and an `HTTP2-Settings` field asks its server to switch the
//! connection to HTTP/2 (RFC 7540 §3.2; RFC 9113 §3.1 deprecates the token).
//! Sōzu never answers it itself (`HttpListener`, `crates/proto/src/http.rs`), but it
//! used to forward it: an h2c-capable backend then answered 101, the request
//! having asked for one, and `HttpSession::upgrade_mux` (`crates/proto/src/http.rs`)
//! turned the client connection into a raw `Pipe` to that backend. Over it the
//! client spoke HTTP/2 straight to the backend and could reach any of its
//! routes, past Sōzu's per-frontend routing, `required_auth` and path rules,
//! header edits and access log: h2c smuggling.
//!
//! `strip_h2c_upgrade` (`crates/kawa/src/protocol/h1/connection.rs`) now removes the
//! h2c protocol from `Upgrade`, every `HTTP2-Settings` field, and the options
//! of `Connection` that nominated them, so the backend answers in HTTP/1.1,
//! the fallback the h2c upgrade was designed around. `requests_upgrade`
//! (same file) reads an offer of h2c alone as no upgrade request, so a backend
//! that answers 101 anyway, or an operator request-header edit that puts
//! `Upgrade: h2c` back, gets the 502 of an unsolicited 101
//! (`crates/testing/e2e/src/tests/h1_unsolicited_upgrade_tests.rs`), whose two-cluster probe
//! these tests reuse. `HttpContext::on_response_headers`
//! (`crates/proto/src/protocol/kawa_h1/editor.rs`) also refuses a 101 whose own `Upgrade` lists h2c, even to a request
//! that asked: a lenient spelling of h2c the strip leaves in place, or an
//! operator edit offering h2c beside WebSocket, cannot open an h2c tunnel.
//!
//! A WebSocket upgrade keeps tunnelling: `test_requested_upgrade_still_tunnels`
//! and `test_requested_upgrade_over_tls_still_tunnels`
//! (`crates/testing/e2e/src/tests/h1_unsolicited_upgrade_tests.rs`) and `test_websocket_upgrade`
//! (`crates/testing/e2e/src/tests/mux_tests.rs`) are the guards, and the WebSocket offered
//! beside h2c below must still tunnel.

use super::h1_unsolicited_upgrade_tests::{
    BARE_101, CROSS_HOST_SECOND, Front, MARKER, Observation, Route, TLS_SECOND, TUNNEL_PAYLOAD,
    WEBSOCKET_101, assert_refused, cross_host_routes, path_routes, probe,
};

/// The 101 an h2c-capable backend answers an h2c upgrade with.
const H2C_101: &str =
    "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n";

/// A backend's ordinary HTTP/1.1 answer.
const OK_200: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

/// The h2c upgrade exactly as `curl --http2 http://a.test/plain` sends it.
const H2C_FIRST: &str = "GET /plain HTTP/1.1\r\nHost: a.test\r\nUpgrade: h2c\r\n\
    Connection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n";

/// The values of every `name` field of a request head, lower-cased, in wire
/// order.
fn field_values(head: &str, name: &str) -> Vec<String> {
    let prefix = format!("{name}:");
    head.split("\r\n")
        .map(str::to_ascii_lowercase)
        .filter(|line| line.starts_with(&prefix))
        .map(|line| line[prefix.len()..].trim().to_owned())
        .collect()
}

/// The non-empty elements of every `name` field of a request head.
fn list_elements(head: &str, name: &str) -> Vec<String> {
    field_values(head, name)
        .iter()
        .flat_map(|value| value.split(','))
        .map(|element| element.trim().to_owned())
        .filter(|element| !element.is_empty())
        .collect()
}

/// Backend A received nothing of the h2c upgrade: no h2c protocol in any
/// `Upgrade` line, no `HTTP2-Settings` field, and no `http2-settings` option
/// in `Connection`.
fn assert_h2c_stripped(label: &str, observation: &Observation) {
    let head = &observation.a_first_request;
    assert!(
        !list_elements(head, "upgrade")
            .iter()
            .any(|protocol| protocol.split('/').next() == Some("h2c")),
        "{label}: the h2c protocol was forwarded to the backend: {head:?}"
    );
    assert!(
        field_values(head, "http2-settings").is_empty(),
        "{label}: HTTP2-Settings was forwarded to the backend: {head:?}"
    );
    assert!(
        !list_elements(head, "connection").contains(&"http2-settings".to_owned()),
        "{label}: Connection still nominates http2-settings: {head:?}"
    );
}

/// The h2c-only request `first` reaches backend A with nothing of the
/// upgrade left, so A's 101 is unsolicited: refused with a 502, counted, and
/// no tunnel carries the client's next request to A.
fn assert_h2c_101_refused(
    label: &str,
    front: Front,
    routes: [Route; 2],
    first: &str,
    second: &str,
    single_write: bool,
) {
    let observation = probe(label, front, routes, first, second, single_write, H2C_101);
    assert_h2c_stripped(label, &observation);
    assert!(
        field_values(&observation.a_first_request, "upgrade").is_empty(),
        "{label}: no protocol is left, so no Upgrade field is forwarded: {:?}",
        observation.a_first_request
    );
    assert!(
        !list_elements(&observation.a_first_request, "connection").contains(&"upgrade".to_owned()),
        "{label}: no protocol is left, so Connection must not nominate upgrade: {:?}",
        observation.a_first_request
    );
    assert_refused(label, &observation);
}

/// `curl --http2` against an h2c-capable backend: the backend never sees the
/// upgrade and answers in HTTP/1.1, the client gets that answer, and the
/// connection stays HTTP/1.1 under Sōzu, so the client's next request is
/// routed (to cluster B) rather than piped to A.
#[test]
fn test_an_h2c_upgrade_is_answered_in_http11() {
    let label = "H2C-UPGRADE-ANSWERED-200";
    let observation = probe(
        label,
        Front::Http,
        cross_host_routes(),
        H2C_FIRST,
        CROSS_HOST_SECOND,
        false,
        OK_200,
    );
    assert_h2c_stripped(label, &observation);
    assert!(
        field_values(&observation.a_first_request, "upgrade").is_empty(),
        "{label}: no Upgrade field is forwarded: {:?}",
        observation.a_first_request
    );
    assert!(
        !list_elements(&observation.a_first_request, "connection").contains(&"upgrade".to_owned()),
        "{label}: Connection must not nominate upgrade: {:?}",
        observation.a_first_request
    );
    assert!(
        observation.client_first.starts_with("HTTP/1.1 200 OK\r\n"),
        "{label}: the client gets the backend's HTTP/1.1 answer, got {:?}",
        observation.client_first
    );
    assert!(
        observation.b_received.contains(MARKER),
        "{label}: the next request is routed to cluster B, got {:?}",
        observation.b_received
    );
    assert!(
        !observation.a_all().contains(MARKER),
        "{label}: the next request never reaches backend A: {:?}",
        observation.a_all()
    );
    assert_eq!(observation.refusals, 0, "{label}: nothing was refused");
    assert!(
        observation.stopped,
        "{label}: the worker did not stop cleanly"
    );
}

/// A backend that answers 101 to the stripped request, whatever it was sent:
/// the 101 is unsolicited and refused, and no tunnel opens.
#[test]
fn test_a_101_to_an_h2c_upgrade_is_refused() {
    assert_h2c_101_refused(
        "H2C-UPGRADE-101",
        Front::Http,
        cross_host_routes(),
        H2C_FIRST,
        CROSS_HOST_SECOND,
        false,
    );
}

/// The same with the next request in the first write: it already sits in the
/// frontend buffer when the 101 arrives.
#[test]
fn test_a_101_to_an_h2c_upgrade_with_a_pipelined_request_is_refused() {
    assert_h2c_101_refused(
        "H2C-UPGRADE-101-ONE-WRITE",
        Front::Http,
        cross_host_routes(),
        H2C_FIRST,
        CROSS_HOST_SECOND,
        true,
    );
}

/// Field names and the h2c token are matched without case.
#[test]
fn test_a_101_to_an_upper_case_h2c_upgrade_is_refused() {
    assert_h2c_101_refused(
        "H2C-UPGRADE-101-CASE",
        Front::Http,
        cross_host_routes(),
        "GET /plain HTTP/1.1\r\nHost: a.test\r\nUpgrade: H2C\r\n\
         Connection: upgrade, http2-settings\r\nhttp2-settings: AAMAAABkAAQAAP__\r\n\r\n",
        CROSS_HOST_SECOND,
        false,
    );
}

/// Optional whitespace, spaces and tabs, around the token and the options.
#[test]
fn test_a_101_to_an_h2c_upgrade_with_whitespace_is_refused() {
    assert_h2c_101_refused(
        "H2C-UPGRADE-101-OWS",
        Front::Http,
        cross_host_routes(),
        "GET /plain HTTP/1.1\r\nHost: a.test\r\nUpgrade: \t h2c \t\r\n\
         Connection: Upgrade ,\tHTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
        CROSS_HOST_SECOND,
        false,
    );
}

/// `Upgrade: h2c` that `Connection` does not nominate is stripped too: it was
/// forwarded verbatim before.
#[test]
fn test_an_h2c_upgrade_not_nominated_by_connection_is_stripped() {
    assert_h2c_101_refused(
        "H2C-UPGRADE-NOT-NOMINATED",
        Front::Http,
        cross_host_routes(),
        "GET /plain HTTP/1.1\r\nHost: a.test\r\nUpgrade: h2c\r\nConnection: keep-alive\r\n\r\n",
        CROSS_HOST_SECOND,
        false,
    );
}

/// `HTTP2-Settings` without `Upgrade` is elided, with the option naming it.
#[test]
fn test_http2_settings_without_upgrade_is_stripped() {
    assert_h2c_101_refused(
        "HTTP2-SETTINGS-WITHOUT-UPGRADE",
        Front::Http,
        cross_host_routes(),
        "GET /plain HTTP/1.1\r\nHost: a.test\r\nConnection: HTTP2-Settings\r\n\
         HTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
        CROSS_HOST_SECOND,
        false,
    );
}

/// The HTTPS listener (`HttpsSession::upgrade_mux`, `crates/proto/src/https.rs`): h2c
/// is the cleartext token, but a client can send it over TLS all the same.
#[test]
fn test_a_101_to_an_h2c_upgrade_over_tls_is_refused() {
    assert_h2c_101_refused(
        "H2C-UPGRADE-101-TLS",
        Front::Https,
        path_routes("localhost"),
        "GET /x/plain HTTP/1.1\r\nHost: localhost\r\nUpgrade: h2c\r\n\
         Connection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
        TLS_SECOND,
        false,
    );
}

/// A WebSocket offered beside h2c, in one `Upgrade` line or two, keeps its
/// upgrade: only h2c and `http2-settings` go, and the backend's WebSocket 101
/// still tunnels the client's next bytes to it.
#[test]
fn test_a_websocket_offered_beside_h2c_still_tunnels() {
    for (label, upgrade) in [
        (
            "H2C-BESIDE-WEBSOCKET-ONE-LINE",
            "Upgrade: websocket, h2c\r\n",
        ),
        (
            "H2C-BESIDE-WEBSOCKET-TWO-LINES",
            "Upgrade: h2c\r\nUpgrade: websocket\r\n",
        ),
    ] {
        let first = format!(
            "GET /ws HTTP/1.1\r\nHost: a.test\r\n{upgrade}Connection: Upgrade, HTTP2-Settings\r\n\
             HTTP2-Settings: AAMAAABkAAQAAP__\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        let observation = probe(
            label,
            Front::Http,
            cross_host_routes(),
            &first,
            TUNNEL_PAYLOAD,
            false,
            WEBSOCKET_101,
        );
        assert_h2c_stripped(label, &observation);
        assert_eq!(
            field_values(&observation.a_first_request, "upgrade"),
            ["websocket"],
            "{label}: the WebSocket offer is forwarded alone: {:?}",
            observation.a_first_request
        );
        assert!(
            list_elements(&observation.a_first_request, "connection")
                .contains(&"upgrade".to_owned()),
            "{label}: Connection still nominates upgrade: {:?}",
            observation.a_first_request
        );
        assert!(
            observation
                .client_first
                .starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
            "{label}: the WebSocket upgrade reaches the client, got {:?}",
            observation.client_first
        );
        assert!(
            observation.a_after_answer.contains(TUNNEL_PAYLOAD),
            "{label}: the tunnel carries the client's bytes to backend A, got {:?}",
            observation.a_after_answer
        );
        assert!(
            observation.b_received.is_empty(),
            "{label}: tunnelled bytes are never routed to backend B, got {:?}",
            observation.b_received
        );
        assert_eq!(observation.refusals, 0, "{label}: nothing was refused");
        assert!(
            observation.stopped,
            "{label}: the worker did not stop cleanly"
        );
    }
}

/// An operator request-header edit runs after the strip and may put
/// `Upgrade: h2c` and `Connection: upgrade` back. The backend then receives
/// them, but `requests_upgrade` still reads an offer of h2c alone as no
/// upgrade request, so its 101 is refused rather than tunnelled.
#[test]
fn test_an_operator_edit_that_adds_an_h2c_upgrade_cannot_open_a_tunnel() {
    let label = "H2C-UPGRADE-OPERATOR-EDIT";
    let mut routes = cross_host_routes();
    routes[0].request_edits = &[("Upgrade", "h2c"), ("Connection", "upgrade")];
    let observation = probe(
        label,
        Front::Http,
        routes,
        "GET /plain HTTP/1.1\r\nHost: a.test\r\n\r\n",
        CROSS_HOST_SECOND,
        false,
        BARE_101,
    );
    assert_eq!(
        field_values(&observation.a_first_request, "upgrade"),
        ["h2c"],
        "{label}: premise failed — the operator edit did not reach the backend: {:?}",
        observation.a_first_request
    );
    assert!(
        list_elements(&observation.a_first_request, "connection").contains(&"upgrade".to_owned()),
        "{label}: premise failed — the operator Connection edit did not reach the backend: {:?}",
        observation.a_first_request
    );
    assert_refused(label, &observation);
}

/// `is_h2c_protocol` (`crates/kawa/src/protocol/h1/connection.rs`) matches whole
/// `Upgrade` elements, so a lenient spelling of h2c survives the strip and
/// the request asks for an upgrade. A backend that reads it as h2c anyway
/// and answers a 101 naming h2c is refused by
/// `HttpContext::on_response_headers`: such a 101 can only answer an h2c
/// offer, which Sōzu never forwards, so it is unsolicited by construction.
#[test]
fn test_a_101_naming_h2c_to_a_lenient_h2c_spelling_is_refused() {
    for (label, upgrade) in [
        ("H2C-LENIENT-QUOTED", "\"h2c\""),
        ("H2C-LENIENT-PARAMETER", "h2c;q=1"),
        ("H2C-LENIENT-SPACE-SEPARATED", "websocket h2c"),
    ] {
        let first = format!(
            "GET /plain HTTP/1.1\r\nHost: a.test\r\nUpgrade: {upgrade}\r\nConnection: Upgrade\r\n\r\n"
        );
        let observation = probe(
            label,
            Front::Http,
            cross_host_routes(),
            &first,
            CROSS_HOST_SECOND,
            false,
            H2C_101,
        );
        assert_eq!(
            field_values(&observation.a_first_request, "upgrade"),
            [upgrade],
            "{label}: premise failed — the lenient spelling did not reach the backend: {:?}",
            observation.a_first_request
        );
        assert_refused(label, &observation);
    }
}

/// An operator request-header edit that offers h2c beside another protocol
/// makes the request ask for an upgrade, but a backend 101 that switches to
/// h2c is still refused: the response names h2c.
#[test]
fn test_an_operator_edit_offering_h2c_beside_websocket_cannot_open_an_h2c_tunnel() {
    let label = "H2C-BESIDE-WEBSOCKET-OPERATOR-EDIT";
    let mut routes = cross_host_routes();
    routes[0].request_edits = &[("Upgrade", "websocket, h2c"), ("Connection", "upgrade")];
    let observation = probe(
        label,
        Front::Http,
        routes,
        "GET /plain HTTP/1.1\r\nHost: a.test\r\n\r\n",
        CROSS_HOST_SECOND,
        false,
        H2C_101,
    );
    assert_eq!(
        field_values(&observation.a_first_request, "upgrade"),
        ["websocket, h2c"],
        "{label}: premise failed — the operator edit did not reach the backend: {:?}",
        observation.a_first_request
    );
    assert!(
        list_elements(&observation.a_first_request, "connection").contains(&"upgrade".to_owned()),
        "{label}: premise failed — the operator Connection edit did not reach the backend: {:?}",
        observation.a_first_request
    );
    assert_refused(label, &observation);
}
