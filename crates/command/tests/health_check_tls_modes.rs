//! A peer that predates TLS probes refuses them, and never runs them in
//! cleartext.
//!
//! `HealthCheckConfig.tls` is a field such a peer skips. If a TLS probe were an
//! HTTP one with that field beside it, the peer would send the request, and its
//! `Authorization` header, in cleartext. So TLS probes have modes of their own,
//! which every published peer refuses: it checks the number of the mode, on the
//! orders that carry a health check, before it does anything else. These tests
//! pin that with a hand-written copy of the previous schema and of that check,
//! so no old binary is needed.

use prost::Message;
use sozu_command_lib::proto::command::{
    BackendTlsConfig, BackendTlsVerification, HealthCheckAlpn, HealthCheckConfig,
    HealthCheckHeader, HealthCheckMode, HttpStatusRange,
};

/// `HealthCheckMode` as the previous schema declared it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
enum OldMode {
    Http = 0,
    Tcp = 1,
}

/// `HealthCheckConfig` as the previous schema declared it: neither `tls` nor
/// `alpn`.
#[derive(Clone, PartialEq, prost::Message)]
struct OldHealthCheckConfig {
    #[prost(string, required, tag = "1")]
    uri: String,
    #[prost(uint32, required, tag = "2", default = "10")]
    interval: u32,
    #[prost(uint32, required, tag = "3", default = "5")]
    timeout: u32,
    #[prost(uint32, required, tag = "4", default = "3")]
    healthy_threshold: u32,
    #[prost(uint32, required, tag = "5", default = "3")]
    unhealthy_threshold: u32,
    #[prost(uint32, required, tag = "6", default = "0")]
    expected_status: u32,
    #[prost(enumeration = "OldMode", required, tag = "7", default = "Http")]
    mode: i32,
    #[prost(message, repeated, tag = "8")]
    accepted_statuses: Vec<HttpStatusRange>,
    #[prost(uint32, optional, tag = "9")]
    port: Option<u32>,
    #[prost(message, repeated, tag = "10")]
    headers: Vec<HealthCheckHeader>,
    #[prost(int32, optional, tag = "12")]
    method: Option<i32>,
}

/// What the validator of the previous schema says of a mode: the first check of
/// its `validate_health_check_config`.
fn old_validator(config: &OldHealthCheckConfig) -> Result<OldMode, &'static str> {
    OldMode::try_from(config.mode).map_err(|_| "health check mode must be HTTP or TCP")
}

fn check(mode: HealthCheckMode, tls: bool) -> HealthCheckConfig {
    HealthCheckConfig {
        uri: "/health".to_owned(),
        interval: 11,
        timeout: 6,
        healthy_threshold: 4,
        unhealthy_threshold: 2,
        expected_status: 204,
        mode: mode as i32,
        accepted_statuses: vec![HttpStatusRange {
            start: 200,
            end: 299,
        }],
        port: Some(8443),
        headers: vec![HealthCheckHeader {
            name: "Authorization".to_owned(),
            fingerprint: "a fingerprint".to_owned(),
        }],
        method: Some(1),
        tls: tls.then(|| BackendTlsConfig {
            server_name: Some("app.internal".to_owned()),
            verification: Some(BackendTlsVerification::CaCertificates as i32),
            ca_certificates: vec!["a certificate".to_owned()],
        }),
        alpn: tls.then_some(HealthCheckAlpn::H2 as i32),
    }
}

fn as_an_old_peer_reads(config: &HealthCheckConfig) -> OldHealthCheckConfig {
    OldHealthCheckConfig::decode(config.encode_to_vec().as_slice())
        .expect("an unknown field must be skipped, not fail the decode")
}

/// TO SEE THIS RED: give `HEALTH_CHECK_MODE_HTTPS` or `HEALTH_CHECK_MODE_TLS`
/// the number of a mode that an old peer knows, in the `check` below.
#[test]
fn an_old_peer_refuses_the_tls_modes() {
    for (mode, number) in [(HealthCheckMode::Https, 2), (HealthCheckMode::Tls, 3)] {
        let read = as_an_old_peer_reads(&check(mode, true));
        assert_eq!(read.mode, number, "the number survives the decode");
        assert_eq!(
            old_validator(&read),
            Err("health check mode must be HTTP or TCP"),
            "{mode:?}"
        );
    }
    for (mode, old) in [
        (HealthCheckMode::Http, OldMode::Http),
        (HealthCheckMode::Tcp, OldMode::Tcp),
    ] {
        assert_eq!(
            old_validator(&as_an_old_peer_reads(&check(mode, false))),
            Ok(old)
        );
    }
}

/// Why the modes exist: an old peer reads the rest of the check as if nothing
/// was missing, so only the mode stops it. That also holds for a TLS client
/// beside mode HTTP, which this version refuses to send
/// (`validate_health_check_config`).
#[test]
fn an_old_peer_skips_the_tls_client_and_reads_the_rest() {
    let config = check(HealthCheckMode::Https, true);
    let read = as_an_old_peer_reads(&config);
    assert_eq!(read.uri, config.uri);
    assert_eq!(
        (
            read.interval,
            read.timeout,
            read.healthy_threshold,
            read.unhealthy_threshold,
            read.expected_status,
            read.port,
            read.method
        ),
        (11, 6, 4, 2, 204, Some(8443), Some(1))
    );
    assert_eq!(read.accepted_statuses, config.accepted_statuses);
    assert_eq!(read.headers, config.headers);

    let downgraded = as_an_old_peer_reads(&check(HealthCheckMode::Http, true));
    assert_eq!(old_validator(&downgraded), Ok(OldMode::Http));
    assert_eq!(
        sozu_command_lib::config::validate_health_check_config(&HealthCheckConfig {
            expected_status: 0,
            headers: Vec::new(),
            ..check(HealthCheckMode::Http, true)
        }),
        Err("health check tls applies to modes HTTPS and TLS only")
    );
}
