//! A connector between an ACME server, a name server and a Sōzu.

mod fakes;

use std::{
    collections::HashMap,
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use fakes::{
    Bench, a_while,
    acme::{DAY, problem},
    dns::Forgery,
    listener, log, rights, until,
};
use rcgen::{CertificateParams, KeyPair};
use sozu_acme_connector::{
    Error,
    svc::{certificate::Certificate, loader, store},
};
use sozu_command_lib::proto::command::{RemoveCertificate, request::RequestType};
use sozu_pki_connector::svc::certificates::{self as pki, Metadata};
use time::OffsetDateTime;
use tokio::time::timeout;

/// Write a certificate in the state directory, as an earlier run of the connector did once
/// Sōzu had accepted it.
fn write_certificate(
    bench: &Bench,
    name: &str,
    domain: &str,
    from: SystemTime,
    to: SystemTime,
) -> Certificate {
    let mut params = CertificateParams::new(vec![domain.to_owned()]).expect("a name");
    params.not_before = OffsetDateTime::from(from);
    params.not_after = OffsetDateTime::from(to);
    let key = KeyPair::generate().expect("a key");
    let certificate = params.self_signed(&key).expect("a certificate");
    let bundle = Certificate::bundle(&key.serialize_pem(), &certificate.pem());
    let certificate = Certificate::parse(&bundle).expect("a certificate");
    let store = bench.store();
    store
        .save_certificate(name, &bundle)
        .and_then(|()| store.accept(name, &certificate.fingerprint))
        .expect("to write the certificate");
    certificate
}

/// A certificate that is due for renewal, and valid for twenty days more.
fn write_due_certificate(bench: &Bench, name: &str, domain: &str) -> Certificate {
    let now = SystemTime::now();
    write_certificate(bench, name, domain, now - 70 * DAY, now + 20 * DAY)
}

/// Where the last certificate that was obtained is. The connector can stop between the
/// answer of Sōzu and the move of the file.
fn path_of(bench: &Bench, name: &str) -> PathBuf {
    let store = bench.store();
    let obtained = store.obtained_path(name);
    if obtained.exists() {
        obtained
    } else {
        store.accepted_path(name)
    }
}

/// The last certificate that was obtained.
fn saved(bench: &Bench, name: &str) -> Certificate {
    let bundle = fs::read_to_string(path_of(bench, name)).expect("to read");
    Certificate::parse(&bundle).expect("a certificate")
}

/// The certificate that Sōzu accepted, once the connector knows it.
async fn accepted(bench: &Bench, name: &str) -> Certificate {
    let store = bench.store();
    until("certificate that Sōzu accepted", || {
        !store.obtained_path(name).exists() && store.accepted_path(name).exists()
    })
    .await;
    let accepted = store.accepted(name).expect("to read");
    accepted.expect("a certificate")
}

/// What `sozu-pki-connector` sends when the directory of its pki goes from `current` to
/// this certificate.
async fn order_of_the_pki_connector(
    pki: &Path,
    current: &HashMap<PathBuf, Metadata>,
    bundle: &str,
) -> (RequestType, HashMap<PathBuf, Metadata>) {
    let (key, chain) = bundle.split_at(bundle.find("-----BEGIN CERTIFICATE").expect("one"));
    let directory = pki.join("site");
    fs::create_dir_all(&directory).expect("to create the directory");
    fs::write(directory.join("site.key"), key).expect("to write the key");
    fs::write(directory.join("site.crt"), chain).expect("to write the chain");

    let found = pki::find(pki, current).await.expect("the pki");
    let mut orders =
        pki::message::create(listener(), current, &found.metadata, &found.certificates)
            .expect("the orders");
    assert_eq!(orders.len(), 1, "{:?}", found.unusable);
    (orders.remove(0).1, found.metadata)
}

#[tokio::test]
async fn a_certificate_is_obtained_then_loaded_as_the_pki_connector_does() {
    let mut bench = Bench::new().await;
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    a_while().await;
    connector.stop().await;

    let bundle = fs::read_to_string(path_of(&bench, "site")).expect("to read");
    let pki = bench.directory.path().join("pki");
    let (add, current) = order_of_the_pki_connector(&pki, &HashMap::new(), &bundle).await;
    assert!(matches!(add, RequestType::AddCertificate(_)));
    assert_eq!(bench.sozu.run().accepted, [add], "one order, and the same");
    let first = Certificate::parse(&bundle).expect("a certificate");
    assert_eq!(first.material.certificate_chain.len(), 1, "the authority");

    // The renewal, with what the first certificate left in Sōzu.
    let (from, to) = (first.validity.not_before, SystemTime::now() + DAY);
    bench.sozu.restart();
    write_certificate(&bench, "site", "www.example.com", from - 70 * DAY, to);
    let old = saved(&bench, "site");
    let connector = bench.start();
    until("renewal", || {
        let run = bench.sozu.run();
        run.accepted.len() == 2 && run.held() != [old.fingerprint.to_owned()]
    })
    .await;
    connector.stop().await;

    let bundle = fs::read_to_string(path_of(&bench, "site")).expect("to read");
    let (replace, _) = order_of_the_pki_connector(&pki, &current, &bundle).await;
    let RequestType::ReplaceCertificate(mut replace) = replace else {
        panic!("a renewal is a replacement, got {replace:?}");
    };
    replace.old_fingerprint = old.fingerprint.to_string();
    let run = bench.sozu.run();
    assert_eq!(
        run.accepted,
        [
            loader::message(listener(), &old, None),
            RequestType::ReplaceCertificate(replace)
        ]
    );
    assert_eq!(run.held(), [saved(&bench, "site").fingerprint]);
    assert!(run.refused.is_empty());
}

/// The certificate and the account are files of the account of the connector only, in
/// directories of its own.
#[tokio::test]
async fn what_the_connector_writes_is_for_its_account_only() {
    let bench = Bench::new().await;
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    connector.stop().await;

    let rights = rights(&bench.state_directory());
    let count = |name: &str| {
        rights
            .iter()
            .filter(|(path, _)| path.ends_with(name))
            .count()
    };
    assert_eq!(
        (count("site.pem"), count("account.json")),
        (1, 1),
        "{rights:?}"
    );
    for (path, mode) in &rights {
        let expected = if path.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(*mode, expected, "{}: {mode:o}", path.display());
    }
}

/// Both domains ask for a record at the same name: the ACME server only validates them
/// when the zone has the two values together.
#[tokio::test]
async fn a_wildcard_and_its_apex_are_in_one_order() {
    let mut bench = Bench::new().await;
    bench.certificates = vec![("site", vec!["example.com", "*.example.com"])];
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    connector.stop().await;

    let certificate = saved(&bench, "site");
    assert!(certificate.covers(&["example.com".to_owned(), "*.example.com".to_owned()]));
    assert_eq!(bench.acme.directory().orders.len(), 1);

    let zone = bench.dns.zone();
    assert_eq!(zone.added.len(), 2);
    assert!(
        zone.added
            .iter()
            .all(|(name, _)| name == "_acme-challenge.example.com"),
        "{:?}",
        zone.added
    );
    assert_ne!(zone.added[0].1, zone.added[1].1);
    assert_eq!(zone.records, [], "both are removed");
    assert_eq!(zone.added, zone.removed);
}

/// The other records of the zone are not those of the connector.
#[tokio::test]
async fn a_record_that_was_there_stays() {
    let bench = Bench::new().await;
    let other = (
        "_acme-challenge.www.example.com".to_owned(),
        "other".to_owned(),
    );
    bench.dns.zone().records.push(other.to_owned());
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    connector.stop().await;

    assert_eq!(bench.dns.zone().records, [other]);
}

#[tokio::test]
async fn several_certificates_use_one_account() {
    let mut bench = Bench::new().await;
    bench.certificates = vec![
        ("first", vec!["first.example.com"]),
        ("second", vec!["second.example.com"]),
    ];
    bench.acme_options = "profile = \"shortlived\"";
    let connector = bench.start();
    until("certificates in Sōzu", || {
        bench.sozu.run().held().len() == 2
    })
    .await;
    connector.stop().await;

    let directory = bench.acme.directory();
    assert_eq!(directory.accounts.len(), 1);
    assert_eq!(directory.agreements[0]["termsOfServiceAgreed"], true);
    assert_eq!(
        directory.agreements[0]["contact"],
        serde_json::json!(["mailto:admin@example.com"])
    );
    for order in &directory.orders {
        assert_eq!(order.profile.as_deref(), Some("shortlived"));
    }
}

#[tokio::test]
async fn a_valid_certificate_is_loaded_without_an_order() {
    let mut bench = Bench::new().await;
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    connector.stop().await;
    let held = bench.sozu.run().held();

    bench.sozu.restart();
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    a_while().await;
    connector.stop().await;

    assert_eq!(bench.sozu.run().held(), held);
    assert_eq!(bench.sozu.run().accepted.len(), 1);
    assert_eq!(bench.acme.directory().orders.len(), 1, "the first one");
}

#[tokio::test]
async fn a_sozu_that_restarts_gets_the_certificates_again() {
    let mut bench = Bench::new().await;
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    let held = bench.sozu.run().held();

    bench.sozu.restart();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    connector.stop().await;

    assert_eq!(bench.sozu.run().held(), held);
    assert_eq!(bench.acme.directory().orders.len(), 1);
}

/// No clock can hold this time. `instant_acme` adds it to the time of the day, which
/// panics.
#[tokio::test]
async fn a_retry_after_out_of_range_does_not_end_the_connector() {
    let bench = Bench::new().await;
    bench.acme.directory().retry_after = Some("18446744073709551615");

    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    connector.stop().await;

    assert_eq!(bench.acme.directory().orders.len(), 1);
}

/// The certificate stays in Sōzu, the reason is in the log with the domain, and the ACME
/// server is left in peace.
#[tokio::test]
async fn a_renewal_that_fails_keeps_the_certificate_and_waits() {
    log::capture();
    let mut bench = Bench::new().await;
    bench.certificates = vec![("due", vec!["due.example.com"])];
    let old = write_due_certificate(&bench, "due", "due.example.com");
    let mut refusal = problem(429, "rateLimited", "too many certificates already issued");
    refusal.retry_after = Some("7200");
    bench.acme.directory().refusal = Some(refusal);

    let connector = bench.start();
    until("attempt", || bench.acme.directory().attempts > 0).await;
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    a_while().await;
    assert_eq!(
        bench.sozu.run().accepted,
        [loader::message(listener(), &old, None)],
        "it is neither removed nor replaced"
    );

    bench.sozu.restart();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    connector.stop().await;

    let held = bench.sozu.run().held();
    assert_eq!(held, std::slice::from_ref(&old.fingerprint));
    assert_eq!(saved(&bench, "due"), old, "nor is its file");
    assert_eq!(
        bench.acme.directory().attempts,
        1,
        "it waits before another order"
    );

    let errors = log::lines_with(&["ERROR", "Could not obtain a certificate", "due.example.com"]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    for word in [
        "too many certificates already issued",
        "rateLimited",
        "kept=true",
        // The two hours that the ACME server asked for, a little later. The first delay is
        // ten minutes at most.
        "retry_in_seconds=71",
    ] {
        assert!(errors[0].contains(word), "{word} is not in {}", errors[0]);
    }
}

/// The page of a proxy in front of the ACME server is not JSON.
#[tokio::test]
async fn an_answer_that_is_not_the_one_of_an_acme_server_is_named() {
    log::capture();
    let mut bench = Bench::new().await;
    bench.certificates = vec![("page", vec!["page.example.com"])];
    let mut refusal = problem(503, "", "");
    refusal.body = "<html>Service Unavailable</html>".to_owned();
    bench.acme.directory().refusal = Some(refusal);

    let connector = bench.start();
    let words = ["Could not obtain a certificate", "page.example.com", "503"];
    until("error", || !log::lines_with(&words).is_empty()).await;
    connector.stop().await;
}

/// The records are removed when the ACME server does not validate the domain too.
#[tokio::test]
async fn a_domain_that_is_not_validated_leaves_no_record() {
    log::capture();
    let mut bench = Bench::new().await;
    bench.certificates = vec![("lost", vec!["lost.example.com", "*.lost.example.com"])];
    bench.dns.zone().is_idle = true;

    let connector = bench.start();
    let words = ["Could not obtain a certificate", "name=\"lost\""];
    until("error", || !log::lines_with(&words).is_empty()).await;
    connector.stop().await;

    let error = log::lines_with(&words).remove(0);
    assert!(
        error.contains("'lost.example.com': ") && error.contains("no TXT record that is right"),
        "the error has the domain and the reason of the ACME server, got {error}"
    );
    let zone = bench.dns.zone();
    assert_eq!(zone.added.len(), 2);
    assert_eq!(zone.removed, zone.added);
    assert!(bench.sozu.run().accepted.is_empty());
}

#[tokio::test]
async fn an_order_that_is_interrupted_leaves_no_record() {
    let mut bench = Bench::new().await;
    bench.propagation_delay = 3600;
    let connector = bench.start();
    until("record", || !bench.dns.zone().records.is_empty()).await;
    connector.stop().await;

    assert_eq!(bench.dns.zone().records, []);
    assert_eq!(bench.acme.directory().orders.len(), 1);
}

/// The error says what is wrong with the key, and the ACME server is not asked to look
/// for a record that is not there: it counts the domains that it does not validate.
#[tokio::test]
async fn a_wrong_tsig_key_is_named() {
    log::capture();
    for (name, domain, key_name, secret, expected) in [
        (
            "other-secret",
            "other-secret.example.com",
            fakes::dns::KEY_NAME,
            &b"another secret"[..],
            "BADSIG",
        ),
        (
            "other-name",
            "other-name.example.com",
            "another-key",
            fakes::dns::SECRET,
            "BADKEY",
        ),
    ] {
        let mut bench = Bench::new().await;
        bench.certificates = vec![(name, vec![domain])];
        bench.key_name = key_name;
        bench.secret = secret.to_vec();

        let connector = bench.start();
        let words = ["Could not obtain a certificate", name];
        until("error", || !log::lines_with(&words).is_empty()).await;
        connector.stop().await;

        let error = log::lines_with(&words).remove(0);
        for word in [expected, domain, &bench.dns.address.to_string()] {
            assert!(error.contains(word), "{word} is not in {error}");
        }
        assert_eq!(bench.dns.zone().added, []);
        let removals = log::lines_with(&["Could not remove", domain]);
        assert!(removals.is_empty(), "there was no record, got {removals:?}");
        assert!(bench.sozu.run().accepted.is_empty());
        let answer = &bench.acme.directory().orders[0];
        assert!(!answer.is_answered(), "no challenge is answered");
    }
}

/// Anyone on the way can write `NOERROR`.
#[tokio::test]
async fn an_answer_of_the_name_server_without_a_valid_signature_is_refused() {
    log::capture();
    for (name, forgery) in [
        ("forged-old", Forgery::Old),
        ("forged-other-key", Forgery::OtherKey),
        ("forged-unsigned", Forgery::Unsigned),
    ] {
        let mut bench = Bench::new().await;
        bench.certificates = vec![(name, vec!["www.example.com"])];
        bench.dns.zone().forgery = Some(forgery);

        let connector = bench.start();
        let words = ["Could not obtain a certificate", name, "valid signature"];
        until(name, || !log::lines_with(&words).is_empty()).await;
        connector.stop().await;
        assert!(bench.sozu.run().accepted.is_empty());
        assert!(!bench.acme.directory().orders[0].is_answered(), "{name}");

        // The name server did the update, whatever its answer is worth.
        let zone = bench.dns.zone();
        assert_eq!(zone.added.len(), 1);
        assert_eq!(zone.records, []);
    }
}

/// An ACME server that could choose the name of a record could write in the whole zone.
#[tokio::test]
async fn a_record_for_a_domain_that_was_not_ordered_is_not_added() {
    log::capture();
    for (name, asks_for) in [
        ("asks-other", ("dns", "other.example.com")),
        ("asks-parent", ("dns", "example.com")),
        ("asks-wildcard", ("dns", "*.www.example.com")),
        ("asks-nothing", ("dns", "")),
        ("asks-address", ("ip", "192.0.2.1")),
    ] {
        let mut bench = Bench::new().await;
        bench.certificates = vec![(name, vec!["www.example.com"])];
        bench.acme.directory().asks_for = Some(asks_for);

        let connector = bench.start();
        let words = ["Could not obtain a certificate", name, "not in the order"];
        until(name, || !log::lines_with(&words).is_empty()).await;
        connector.stop().await;

        assert_eq!(bench.dns.zone().added, [], "{name}");
        assert!(!bench.acme.directory().orders[0].is_answered(), "{name}");
    }
}

/// A certificate of six days that a server issued when this machine was four days late:
/// it is due at once.
#[tokio::test]
async fn a_certificate_that_is_due_when_it_is_issued_is_loaded_and_not_ordered_again() {
    let bench = Bench::new().await;
    {
        let mut directory = bench.acme.directory();
        directory.lifetime = 6 * DAY;
        directory.age = 5 * DAY;
    }
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    a_while().await;
    connector.stop().await;

    assert_eq!(bench.acme.directory().attempts, 1);
    let left = saved(&bench, "site")
        .validity
        .not_after
        .duration_since(SystemTime::now())
        .expect("a valid certificate");
    assert!(left < DAY + Duration::from_secs(1));
}

/// A domain that is added to the configuration does not take the others down.
#[tokio::test]
async fn a_certificate_for_other_domains_is_served_until_the_new_one() {
    let mut bench = Bench::new().await;
    bench.certificates = vec![("site", vec!["www.example.com", "new.example.com"])];
    let now = SystemTime::now();
    let old = write_certificate(&bench, "site", "www.example.com", now, now + 90 * DAY);

    let connector = bench.start();
    until("renewal", || bench.sozu.run().accepted.len() == 2).await;
    connector.stop().await;

    let new = saved(&bench, "site");
    assert!(new.covers(&["new.example.com".to_owned()]));
    assert_eq!(
        bench.sozu.run().accepted,
        [
            loader::message(listener(), &old, None),
            loader::message(listener(), &new, Some(&old.fingerprint)),
        ]
    );
}

/// Another client of the command socket removed the last certificate of the listener, and
/// Sōzu replaces nothing on such a listener. The next check is an hour later: the listener
/// has the new certificate without it.
#[tokio::test]
async fn a_replacement_that_sozu_refuses_becomes_an_addition() {
    let mut bench = Bench::new().await;
    bench.propagation_delay = 1;
    bench.interval = 3_600_000;
    let old = write_due_certificate(&bench, "site", "www.example.com");

    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    let removal = RequestType::RemoveCertificate(RemoveCertificate {
        address: listener().into(),
        fingerprint: old.fingerprint.to_string(),
    });
    let removed = (bench.sozu.run().state).dispatch(&removal.to_owned().into());
    removed.expect("another client to remove the certificate");
    assert_eq!(bench.sozu.run().held(), []);
    until("removal", || bench.sozu.run().accepted.len() == 3).await;
    a_while().await;
    connector.stop().await;

    let new = saved(&bench, "site");
    let run = bench.sozu.run();
    assert_eq!(
        run.refused,
        [loader::message(listener(), &new, Some(&old.fingerprint))]
    );
    assert_eq!(
        run.accepted,
        [
            loader::message(listener(), &old, None),
            loader::message(listener(), &new, None),
            removal
        ]
    );
    assert_eq!(run.held(), [new.fingerprint]);
}

/// Sōzu refuses the new certificate, then restarts, then the connector does. The one that
/// it accepted is served all along, and the new one is neither lost nor ordered again.
#[tokio::test]
async fn a_certificate_that_sozu_refuses_does_not_cost_the_former_one() {
    let mut bench = Bench::new().await;
    let old = write_due_certificate(&bench, "site", "www.example.com");
    let is_held = |bench: &Bench, certificate: &Certificate| {
        bench.sozu.run().held() == [certificate.fingerprint.to_owned()]
    };
    bench.sozu.run().takes_only = Some(vec![old.fingerprint.to_owned()]);

    let connector = bench.start();
    until("refusal", || !bench.sozu.run().refused.is_empty()).await;
    let new = saved(&bench, "site");
    assert_ne!(new, old);
    bench.sozu.restart();
    until("former certificate", || is_held(&bench, &old)).await;
    connector.stop().await;

    bench.sozu.restart();
    let connector = bench.start();
    until("former certificate", || is_held(&bench, &old)).await;
    until("two checks", || bench.sozu.run().refused.len() >= 3).await;
    let store = bench.store();
    assert!(is_held(&bench, &old), "it is not removed");
    let [add_new, replace, add_old] = [
        loader::message(listener(), &new, None),
        loader::message(listener(), &new, Some(&old.fingerprint)),
        loader::message(listener(), &old, None),
    ];
    {
        let run = bench.sozu.run();
        assert_eq!(run.refused[..3], [add_new.to_owned(), replace, add_new]);
        assert!(run.accepted.iter().all(|order| *order == add_old));
    }
    assert_eq!(store.accepted("site").expect("to read"), Some(old));
    assert_eq!(
        store.obtained("site").expect("to read").as_ref(),
        Some(&new)
    );

    bench.sozu.run().takes_only = None;
    until("new certificate", || is_held(&bench, &new)).await;
    assert_eq!(accepted(&bench, "site").await, new);
    connector.stop().await;
    assert_eq!(bench.acme.directory().attempts, 1, "one order for all this");
}

/// Sōzu can refuse the former certificate too, for example when a worker does not answer in
/// time. It still serves that one, which stays until another one is accepted.
#[tokio::test]
async fn a_sozu_that_refuses_every_certificate_keeps_the_former_one() {
    let mut bench = Bench::new().await;
    bench.propagation_delay = 1;
    let old = write_due_certificate(&bench, "site", "www.example.com");

    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    bench.sozu.run().takes_only = Some(vec![]);
    let add_old = loader::message(listener(), &old, None);
    until("refusal", || bench.sozu.run().refused.contains(&add_old)).await;
    a_while().await;
    assert_eq!(bench.sozu.run().accepted, [add_old], "no removal");
    assert_eq!(bench.sozu.run().held(), [old.fingerprint]);

    bench.sozu.run().takes_only = None;
    let new = accepted(&bench, "site").await;
    until("removal", || {
        bench.sozu.run().held() == [new.fingerprint.to_owned()]
    })
    .await;
    connector.stop().await;
}

/// A Sōzu that is not there refuses nothing: the new certificate waits for it on disk, and
/// the former one stays until then.
#[tokio::test]
async fn a_certificate_obtained_without_sozu_waits_for_it() {
    let mut bench = Bench::new().await;
    let old = write_due_certificate(&bench, "site", "www.example.com");
    bench.sozu.stop();

    let connector = bench.start();
    let store = bench.store();
    until("new certificate", || store.obtained_path("site").exists()).await;
    a_while().await;
    connector.stop().await;
    let new = store.obtained("site").expect("to read");
    let new = new.expect("the new certificate");
    assert_ne!(new, old);
    assert_eq!(store.accepted("site").expect("to read"), Some(old));

    bench.sozu.start_again();
    let connector = bench.start();
    assert_eq!(accepted(&bench, "site").await, new);
    connector.stop().await;
    assert_eq!(
        bench.sozu.run().accepted,
        [loader::message(listener(), &new, None)]
    );
    assert_eq!(
        bench.acme.directory().attempts,
        1,
        "it is not ordered again"
    );
}

/// An expired certificate has nothing to give to Sōzu, nor does a file that is not one,
/// whatever its bytes. The others are loaded without waiting for the orders.
#[tokio::test]
async fn a_certificate_that_cannot_be_served_is_ordered_again() {
    log::capture();
    let mut bench = Bench::new().await;
    bench.certificates = vec![
        ("over", vec!["over.example.com"]),
        ("half", vec!["half.example.com"]),
        ("empty", vec!["empty.example.com"]),
        ("binary", vec!["binary.example.com"]),
        ("not-text", vec!["not-text.example.com"]),
        ("valid", vec!["valid.example.com"]),
    ];
    let now = SystemTime::now();
    write_certificate(
        &bench,
        "over",
        "over.example.com",
        now - 90 * DAY,
        now - DAY,
    );
    let damage = |name: &str, damaged: &dyn Fn(Vec<u8>) -> Vec<u8>| {
        let domain = format!("{name}.example.com");
        write_certificate(&bench, name, &domain, now, now + 90 * DAY);
        let path = bench.store().accepted_path(name);
        let bytes = fs::read(&path).expect("to read");
        fs::write(&path, damaged(bytes)).expect("to write");
    };
    damage("half", &|bytes| bytes[..bytes.len() / 2].to_vec());
    damage("empty", &|_| Vec::new());
    damage("binary", &|_| vec![0xff, 0x00, 0xfe, 0x0a, 0x80]);
    damage("not-text", &|mut bytes| {
        let middle = bytes.len() / 2;
        bytes[middle] = 0xff;
        bytes
    });
    let valid = write_certificate(&bench, "valid", "valid.example.com", now, now + 90 * DAY);

    let connector = bench.start();
    until("certificates in Sōzu", || {
        bench.sozu.run().held().len() == 6
    })
    .await;
    for name in ["over", "half", "empty", "binary", "not-text"] {
        let certificate = accepted(&bench, name).await;
        assert!(!certificate.validity.is_over(SystemTime::now()));
        assert!(bench.sozu.run().held().contains(&certificate.fingerprint));
    }
    connector.stop().await;

    assert_eq!(bench.acme.directory().orders.len(), 5);
    let run = bench.sozu.run();
    assert_eq!(run.accepted.len(), 6);
    assert_eq!(
        run.accepted[0],
        loader::message(listener(), &valid, None),
        "it does not wait for the orders of the others"
    );
    for name in ["half", "empty", "binary", "not-text"] {
        let path = bench.store().accepted_path(name).display().to_string();
        let errors = log::lines_with(&["ERROR", "Could not use a certificate", &path]);
        assert_eq!(errors.len(), 1, "{name}: {errors:?}");
    }
}

/// The rights are checked at start, and not by an order that is two months away.
#[tokio::test]
async fn the_connector_does_not_start_with_a_key_that_others_can_read() {
    let bench = Bench::new().await;
    let connector = bench.start();
    accepted(&bench, "site").await;
    connector.stop().await;
    let is_a_key = |path: &Path| path.is_file();

    let paths = rights(&bench.state_directory());
    assert_eq!(paths.iter().filter(|(path, _)| is_a_key(path)).count(), 2);
    for (path, mode) in paths {
        fs::set_permissions(&path, Permissions::from_mode(mode | 0o004)).expect("the rights");
        let outcome = sozu_acme_connector::serve(bench.config(), std::future::pending());
        let outcome = timeout(Duration::from_secs(10), outcome).await;
        assert!(
            matches!(&outcome, Ok(Err(Error::Store(store::Error::TooOpen { path: named, .. }))) if *named == path),
            "{path:?}: {outcome:?}"
        );
        fs::set_permissions(&path, Permissions::from_mode(mode)).expect("the rights");
    }
}

/// An account that cannot be read is named at start, and does not keep the certificates
/// from Sōzu.
#[tokio::test]
async fn a_damaged_account_is_named_at_start() {
    log::capture();
    let mut bench = Bench::new().await;
    let connector = bench.start();
    accepted(&bench, "site").await;
    connector.stop().await;
    let mut paths = rights(&bench.state_directory()).into_iter();
    let account = paths.find(|(path, _)| path.ends_with("account.json"));
    let (account, _) = account.expect("an account");
    fs::write(&account, [b'{', 0xff]).expect("to write");
    let held = bench.sozu.run().held();

    bench.sozu.restart();
    let connector = bench.start();
    until("certificate in Sōzu", || bench.sozu.run().held() == held).await;
    connector.stop().await;

    let path = account.display().to_string();
    let errors = log::lines_with(&["ERROR", "Could not read the ACME account", &path]);
    assert_eq!(errors.len(), 1, "{errors:?}");
}

#[tokio::test]
async fn the_connector_does_not_start_before_the_terms_of_service_are_accepted() {
    let bench = Bench::new().await;
    let mut config = bench.config();
    config.acme.accept_terms_of_service = false;

    let outcome = sozu_acme_connector::serve(config, std::future::pending()).await;

    assert!(
        matches!(outcome, Err(Error::TermsOfService)),
        "got {outcome:?}"
    );
    assert!(bench.acme.directory().accounts.is_empty());
    assert!(!bench.state_directory().exists());
}

/// The certificate of an ACME server is checked, as the ones that Sōzu serves are.
#[tokio::test]
async fn an_acme_server_that_no_authority_knows_is_refused() {
    log::capture();
    let mut bench = Bench::new().await;
    bench.certificates = vec![("unknown", vec!["www.example.com"])];
    let other = Bench::new().await;
    fs::copy(&other.acme.ca_file, &bench.acme.ca_file).expect("to copy");

    let connector = bench.start();
    let words = [
        "Could not obtain a certificate",
        "\"unknown\"",
        "invalid peer certificate",
    ];
    until("error", || !log::lines_with(&words).is_empty()).await;
    connector.stop().await;
    assert!(bench.acme.directory().accounts.is_empty());
}
