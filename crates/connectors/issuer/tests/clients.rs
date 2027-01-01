//! The tokens of the clients and of the instances, as the services of the contract read them.

mod common;

use common::*;
use sozu_connector_contract::biscuit::Presenter;
use sozu_connector_issuer::issuer::{Error, Target};

const READ: &str = "config:read:backend";
const WRITE: &str = "config:apply:backend";

/// A client that writes has both its token and its certificate. Without the second one, whoever
/// copied the token only gets a refusal.
///
/// TO SEE THIS RED: sign `BEARER` as the holder in both branches of `client_contents`
/// (`crates/connectors/issuer/src/issuer/mod.rs`).
#[test]
fn a_client_writes_with_its_certificate_only() {
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    let given = lab
        .client_token("ci", &[READ, WRITE], false, NOW)
        .expect("a token");
    assert_eq!(given.issued.expires_at, NOW + DAY);
    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");
    let ask =
        |presenter: &Presenter, operation| instance.ask(&given.token, presenter, operation, NOW);

    let ci = certificate("client:ci");
    assert_eq!(ask(&ci, WRITE), Ok(()));
    assert_eq!(ask(&ci, READ), Ok(()));
    assert_eq!(
        ask(&ci, "config:delete:backend"),
        Err(vec!["no-right:backend".to_owned()])
    );
    for other in [Presenter::Anyone, certificate("client:other"), admin()] {
        let refused = ask(&other, WRITE).expect_err("without the certificate");
        assert!(
            refused.contains(&"check:holder".to_owned()),
            "{other:?}: {refused:?}"
        );
    }
    let later = instance.ask(&given.token, &ci, READ, NOW + DAY);
    assert!(later.is_err(), "a day later");
}

/// The instance refuses a revoked token from the next list.
///
/// TO SEE THIS RED: give `Vec::new()` instead of `revoke_all` in `Issuer::revoke`.
#[test]
fn a_revoked_client_is_refused() {
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    let given = lab
        .client_token("ci", &[WRITE], false, NOW)
        .expect("a token");
    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");
    let ci = certificate("client:ci");

    let revoked = lab
        .issuer
        .revoke(&Target::Client(name("ci")), NOW)
        .expect("revoked");
    assert_eq!(revoked, [given.issued]);
    assert_eq!(
        instance.ask(&given.token, &ci, WRITE, NOW),
        Ok(()),
        "before the list"
    );
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the next list");
    let refused = instance.ask(&given.token, &ci, WRITE, NOW);
    assert_eq!(refused, Err(vec!["revoked:block-0".to_owned()]));

    let next = lab
        .client_token("ci", &[WRITE], false, NOW)
        .expect("another token");
    assert_eq!(instance.ask(&next.token, &ci, WRITE, NOW), Ok(()));
}

/// A token that anyone may show only reads, for an hour.
///
/// TO SEE THIS RED: remove `NotARead` from `client_contents`.
#[test]
fn a_token_that_anyone_shows_only_reads() {
    let lab = lab();
    let refused = lab.client_token("grafana", &[READ, WRITE], true, NOW);
    assert!(matches!(refused, Err(Error::NotARead(_))), "{refused:?}");

    let given = lab
        .client_token("grafana", &[READ], true, NOW)
        .expect("a token");
    assert_eq!(given.issued.expires_at, NOW + HOUR);
    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");
    assert_eq!(
        instance.ask(&given.token, &Presenter::Anyone, READ, NOW),
        Ok(())
    );
}

/// Each mistake of whoever types the command is found before anything is signed.
#[test]
fn a_client_token_is_for_what_exists() {
    let lab = lab();
    let refused = lab.client_token("ci", &[READ], false, NOW);
    assert!(
        matches!(refused, Err(Error::NoCertificate(_))),
        "{refused:?}"
    );
    lab.client("ci", NOW).expect("a certificate");
    let refused = lab.client_token("ci", &[READ], false, NOW + 30 * DAY);
    assert!(
        matches!(refused, Err(Error::NoCertificate(_))),
        "it is over: {refused:?}"
    );
    let refused = lab.client_token("ci", &[], false, NOW);
    assert!(matches!(refused, Err(Error::NoOperation)), "{refused:?}");
    let refused = lab.client_token("ci", &["desired:write:desired-revision"], false, NOW);
    assert!(
        matches!(refused, Err(Error::NotOfAnInstance(_))),
        "{refused:?}"
    );

    let request = sozu_connector_issuer::issuer::ClientRequest {
        client: name("ci"),
        members: [name("lb-30")].into(),
        operations: operations(&[READ]),
        only_backend_clusters: Default::default(),
        bearer: false,
        lasts: None,
    };
    let refused = lab
        .issuer
        .sign_client_token(&request, NOW)
        .expect_err("no such instance");
    assert_eq!(
        refused.to_string(),
        "no instance `lb-30`. The known ones are lb-03"
    );
    let nowhere = sozu_connector_issuer::issuer::ClientRequest {
        members: Default::default(),
        ..request
    };
    let refused = lab.issuer.sign_client_token(&nowhere, NOW);
    assert!(matches!(refused, Err(Error::NoMember)), "{refused:?}");
}

/// Somebody found a token: it is enough to revoke it, even narrowed, or when the journal is an
/// older copy that does not name it. The instances take it with the next list, once the journal is
/// restored.
#[test]
fn a_token_that_somebody_found_is_revoked() {
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    let newest = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    let (copy, _) = lab.copy();
    let lost = lab
        .client_token("ci", &[WRITE], false, NOW)
        .expect("a token")
        .token;
    lab.put_back(&copy, None);

    let found = narrowed(&lost, "http:lb-03", WRITE);
    let revoked = lab.issuer.revoke(&Target::Token(found.to_owned()), NOW);
    assert_eq!(revoked.expect("revoked").len(), 1);
    let again = lab.issuer.revoke(&Target::Token(found), NOW);
    assert_eq!(again.expect("nothing more"), []);
    let mut instance = lab.instance();
    lab.issuer.restore(&newest, NOW).expect("restored");
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");
    let refused = instance.ask(&lost, &certificate("client:ci"), WRITE, NOW);
    assert_eq!(refused, Err(vec!["revoked:block-0".to_owned()]));

    let other = common::lab();
    other.client("ci", NOW).expect("a certificate");
    let foreign = other
        .client_token("ci", &[WRITE], false, NOW)
        .expect("a token")
        .token;
    let refused = lab.issuer.revoke(&Target::Token(foreign), NOW);
    assert!(matches!(refused, Err(Error::NotOurs(_))), "{refused:?}");
}

/// The token of an instance publishes its observations, and opens no instance.
#[test]
fn the_token_of_an_instance_only_publishes() {
    let lab = lab();
    let member = lab.member("lb-04", NOW).expect("an instance").given;
    assert_eq!(
        member.issued.rights,
        operations(&["observation:publish:observation"])
    );
    assert_eq!(member.issued.audiences, ["admin:jardin".to_owned()].into());
    assert_eq!(member.issued.expires_at, NOW + DAY);

    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");
    let refused = instance.ask(&member.token, &certificate("member:lb-04"), READ, NOW);
    assert!(refused.is_err());

    // Withdrawn, all its tokens are refused.
    lab.member("lb-04", NOW + HOUR).expect("renewed");
    let revoked = lab
        .issuer
        .revoke(&Target::Member(name("lb-04")), NOW + HOUR);
    assert_eq!(revoked.expect("revoked").len(), 2);
}
