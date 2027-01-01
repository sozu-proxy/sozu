//! What an account opens, and what ends with it.

mod common;

use common::*;
use sozu_connector_contract::{
    actions::{Action, ResourceType, Service},
    biscuit::{Policy, Presenter, Request, Token, verify},
};
use sozu_connector_issuer::issuer::{
    Error, Target,
    accounts::{Role, Stops},
    grants::SessionRequest,
};

const APPLY: &[&str] = &["config:apply:backend"];
const REVOKED: &str = "revoked:block-0";

/// Somebody who can change the backends and nothing else can also list them, publish a revision,
/// and grant a mandate for them: without that, the console would refuse everything to them.
///
/// TO SEE THIS RED: sign `request.asked` instead of `accounts::operations` in `account_contents`
/// (`crates/connectors/issuer/src/issuer/mod.rs`).
#[test]
fn an_account_for_the_backends_works_for_them_alone() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account");
    let session = lab.session(&alice.token, NOW).expect("a session");
    let in_the_console = [
        "config:apply:backend",
        "config:read:backend",
        "desired:read:desired-revision",
        "desired:write:desired-revision",
        "mandate:grant:mandate",
        "mandate:revoke:mandate",
        "member:read:member",
        "reconciliation:cancel:reconciliation",
        "reconciliation:read:reconciliation",
        "reconciliation:start:reconciliation",
    ];
    assert_eq!(session.issued.rights, operations(&in_the_console));

    lab.mandate(&session.token, "r42", APPLY, HOUR, NOW)
        .expect("a mandate for the backends");
    for other in ["config:apply:listener", "config:delete:backend"] {
        let refused = lab.mandate(&session.token, "r42", &[other], HOUR, NOW);
        assert_eq!(codes(refused), ["no-right:mandate"], "{other}");
    }
    // A mandate for both is not half granted.
    let both = ["config:apply:backend", "config:apply:listener"];
    let refused = lab.mandate(&session.token, "r42", &both, HOUR, NOW);
    assert_eq!(codes(refused), ["no-right:mandate"]);

    // The instance decides the same, from the session alone.
    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");
    let ask = |operation| {
        let token = narrowed(&session.token, "http:lb-03", operation);
        instance.ask(&token, &admin(), operation, NOW)
    };
    assert_eq!(ask("config:read:backend"), Ok(()));
    let refused = ask("config:read:listener").expect_err("another type");
    assert_eq!(refused, ["no-right:listener"]);
    assert_eq!(ask("config:apply:backend"), Ok(()));
    let refused = ask("config:delete:backend").expect_err("another action");
    assert_eq!(refused, ["no-right:backend"]);
}

/// The mandate that the issuer signs is the one that the instance takes, for its revision, once the
/// admin has kept it to its request.
#[test]
fn an_instance_takes_the_mandate() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    let mandate = lab.mandate(&session, "r42", APPLY, HOUR, NOW).expect("it");
    let other = lab.mandate(&session, "r43", APPLY, HOUR, NOW).expect("it");
    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");

    let ask = |token: &Token, presenter: &Presenter| {
        let token = narrowed(token, "http:lb-03", "config:apply:backend");
        instance.ask(&token, presenter, "config:apply:backend", NOW)
    };
    assert_eq!(ask(&mandate.given.token, &admin()), Ok(()));
    let refused = ask(&other.given.token, &admin()).expect_err("another revision");
    assert_eq!(refused, ["check:mandate-revision"]);
    let member = certificate("member:lb-03");
    let refused = ask(&mandate.given.token, &member).expect_err("another certificate");
    assert!(refused.contains(&"check:holder".to_owned()), "{refused:?}");
}

/// The role holds the ordinary operations. To enrol an instance, to read the audit and the
/// privileged operations are asked for by name, and no account speaks for an instance.
#[test]
fn an_operator_has_the_ordinary_operations() {
    let operator = Role::Operator.operations();
    assert!(operator.is_superset(&operations(APPLY)));
    for (action, _) in &operator {
        assert!(!action.is_privileged(), "{action:?}");
    }
    assert!(!operator.contains(&(Action::MemberEnroll, ResourceType::Member)));
    assert!(!operator.contains(&(Action::AuditRead, ResourceType::Audit)));

    let lab = lab();
    let refused = lab.account("alice", &["observation:publish:observation"], NOW);
    assert!(
        matches!(refused, Err(Error::NotOfAnAccount(_))),
        "{refused:?}"
    );
    let by_name = [
        "member:enroll:member",
        "audit:read:audit",
        "lifecycle:manage:instance",
    ];
    lab.account("alice", &by_name, NOW)
        .expect("asked for by name");
}

/// A thief signed in with the token of alice and took a mandate. The renewal stops the token, the
/// session and the mandate at once at the issuer, and at the instance with the next list.
///
/// TO SEE THIS RED: give `Stops::default()` instead of `accounts::all` in `renewal`
/// (`crates/connectors/issuer/src/issuer/mod.rs`).
#[test]
fn a_renewal_stops_the_sessions_and_the_mandates() {
    let lab = lab();
    let stolen = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&stolen, NOW).expect("a session").token;
    let mandate = lab
        .mandate(&session, "r42", APPLY, 7 * DAY, NOW)
        .expect("it");
    let now = NOW + MINUTE;

    let renewal = account_request("alice", APPLY, now + 30 * DAY);
    let foreseen = lab.issuer.preview_renewal(&renewal, false, now);
    let (renewed, stops) = lab
        .issuer
        .renew_account(&renewal, false, None, now)
        .expect("renewed");
    let count = |stops: &Stops| (stops.sessions.len(), stops.mandates.len(), stops.kept.len());
    assert_eq!(count(&foreseen.expect("what it stops").stops), (1, 1, 0));
    assert_eq!(count(&stops), (1, 1, 0));

    assert_eq!(codes(lab.session(&stolen, now)), [REVOKED]);
    assert_eq!(
        codes(lab.mandate(&session, "r43", APPLY, HOUR, now)),
        [REVOKED]
    );
    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(now).expect("a list");
    assert_eq!(list.revoked, 3);
    instance.take(&list.list, now).expect("the list");
    let refused = instance.ask(&mandate.given.token, &admin(), "config:apply:backend", now);
    assert_eq!(refused, Err(vec![REVOKED.to_owned()]));

    lab.session(&renewed.token, now).expect("alice signs in");
}

/// With `--keep-mandates`, a mandate goes on when the account could still grant it as it is.
///
/// TO SEE THIS RED: remove either condition of `all_but_covered`
/// (`crates/connectors/issuer/src/issuer/accounts.rs`).
#[test]
fn a_renewal_keeps_the_mandates_that_the_account_still_covers() {
    let lab = lab();
    let both = ["config:apply:backend", "config:apply:frontend"];
    let alice = lab.account("alice", &both, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    let grant = |revision, rights: &[&str], lasts| {
        let mandate = lab.mandate(&session, revision, rights, lasts, NOW);
        mandate.expect("a mandate").mandate
    };
    let covered = grant("r1", &["config:apply:backend"], DAY);
    let of_a_lost_right = grant("r2", &["config:apply:frontend"], DAY);
    let longer_than_the_account = grant("r3", &["config:apply:backend"], 7 * DAY);

    let renewal = account_request("alice", APPLY, NOW + 2 * DAY);
    let (_, stops) = lab
        .issuer
        .renew_account(&renewal, true, None, NOW)
        .expect("renewed");
    let ids = |mandates: &[sozu_connector_issuer::issuer::registry::Mandate]| {
        let mut ids: Vec<_> = mandates
            .iter()
            .map(|mandate| mandate.id.to_owned())
            .collect();
        ids.sort();
        ids
    };
    let mut stopped = [of_a_lost_right, longer_than_the_account];
    stopped.sort();
    assert_eq!(ids(&stops.kept), [covered]);
    assert_eq!(ids(&stops.mandates), stopped);
    assert_eq!(stops.sessions.len(), 1, "the sessions always end");
}

/// A closed account opens nothing, its name is never given again, and it is never opened again.
///
/// TO SEE THIS RED: let `new_account` take the name of a closed account.
#[test]
fn a_closed_account_is_closed_for_good() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    lab.mandate(&session, "r42", APPLY, DAY, NOW)
        .expect("a mandate");

    let stops = lab
        .issuer
        .close_account(&name("alice"), NOW)
        .expect("closed");
    assert_eq!((stops.sessions.len(), stops.mandates.len()), (1, 1));
    assert_eq!(codes(lab.session(&alice, NOW)), [REVOKED]);
    assert_eq!(
        codes(lab.mandate(&session, "r43", APPLY, HOUR, NOW)),
        [REVOKED]
    );

    let again = lab.account("alice", APPLY, NOW);
    assert!(matches!(again, Err(Error::NameTaken(_))), "{again:?}");
    let renewal = account_request("alice", APPLY, NOW + DAY);
    let renewed = lab.issuer.renew_account(&renewal, false, None, NOW);
    assert!(
        matches!(renewed, Err(Error::ClosedAccount(_))),
        "{renewed:?}"
    );
    let closed = lab.issuer.close_account(&name("alice"), NOW);
    assert!(matches!(closed, Err(Error::ClosedAccount(_))), "{closed:?}");
}

/// Sessions and mandates that are over already are not revoked: the lists would only grow.
#[test]
fn what_is_over_needs_no_revocation() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    lab.mandate(&session, "r42", APPLY, HOUR, NOW)
        .expect("a mandate");
    let later = NOW + 2 * HOUR;

    let renewal = account_request("alice", APPLY, later + DAY);
    let (_, stops) = lab
        .issuer
        .renew_account(&renewal, false, None, later)
        .expect("it");
    assert!(stops.sessions.is_empty() && stops.mandates.is_empty());
    let list = lab.issuer.sign_revocation_list(later).expect("a list");
    assert_eq!(list.revoked, 1, "the former account token alone");

    lab.issuer
        .close_account(&name("alice"), later + HOUR)
        .expect("closed");
    // Nor does a list name a token once it is over, on a clock that is 30 seconds late.
    let end = NOW + 30 * DAY;
    for (now, revoked) in [(end + 29, 1), (end + 30, 0)] {
        let list = lab.issuer.sign_revocation_list(now).expect("a list");
        assert_eq!(list.revoked, revoked, "{} seconds after", now - end);
    }
}

/// The account of a token that is good is closed by `account close`, and not by `revoke`, which
/// would leave its sessions and its mandates.
#[test]
fn an_account_token_is_not_revoked_alone() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account");
    let reference = alice.issued.id.reference();

    for target in [
        Target::Token(alice.token.to_owned()),
        Target::Reference(reference),
    ] {
        let refused = lab.issuer.revoke(&target, NOW);
        let Err(Error::AccountToken(account)) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(account, name("alice"));
    }
    lab.session(&alice.token, NOW).expect("it still works");
}

/// A mandate and a session are revoked one by one, from what an audit says of them.
#[test]
fn a_mandate_is_revoked_by_its_identifier() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session");
    let mandate = lab
        .mandate(&session.token, "r42", APPLY, DAY, NOW)
        .expect("it");

    let revoked = lab.issuer.revoke(&Target::Mandate(mandate.mandate), NOW);
    assert_eq!(revoked.expect("revoked"), [mandate.given.issued]);
    let session = Target::Reference(session.issued.id.reference());
    assert_eq!(lab.issuer.revoke(&session, NOW).expect("revoked").len(), 1);
    assert_eq!(lab.issuer.revoke(&session, NOW).expect("nothing more"), []);
    lab.session(&alice, NOW).expect("the account goes on");

    let unknown = Target::Mandate("mdt-0000000000000000".to_owned());
    let unknown = lab.issuer.revoke(&unknown, NOW);
    assert!(
        matches!(unknown, Err(Error::UnknownToken(_))),
        "{unknown:?}"
    );
}

/// The former token of an account is revoked already, and the answer is not that nobody signed it.
#[test]
fn the_former_token_of_an_account_needs_no_revocation() {
    let lab = lab();
    let former = lab.account("alice", APPLY, NOW).expect("an account").issued;
    let renewal = account_request("alice", APPLY, NOW + DAY);
    (lab.issuer.renew_account(&renewal, false, None, NOW)).expect("renewed");
    let former = Target::Reference(former.id.reference());
    assert_eq!(lab.issuer.revoke(&former, NOW).expect("revoked"), []);
}

/// Somebody reads what a renewal stops, and leaves the question open. Meanwhile the account is
/// renewed with fewer operations, or grants a mandate. The late `yes` was for something else.
///
/// TO SEE THIS RED: return `true` in `Renewal::still_is`, then remove either of its conditions.
#[test]
fn a_renewal_does_what_it_showed_or_nothing() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let wide = account_request("alice", APPLY, NOW + DAY);
    let renew = |shown, keep| {
        let renewed = lab.issuer.renew_account(&wide, keep, Some(shown), NOW);
        renewed.map(|(given, _)| given)
    };

    let shown = lab.issuer.preview_renewal(&wide, true, NOW).expect("it");
    let session = lab.session(&alice, NOW).expect("a session").token;
    let granted = lab.mandate(&session, "r42", APPLY, HOUR, NOW);
    granted.expect("a mandate");
    let refused = renew(&shown, true);
    assert!(matches!(refused, Err(Error::Changed(_))), "{refused:?}");

    let shown = lab.issuer.preview_renewal(&wide, false, NOW).expect("it");
    let narrow = account_request("alice", &["config:read:backend"], NOW + DAY);
    (lab.issuer.renew_account(&narrow, false, None, NOW)).expect("renewed");
    let refused = renew(&shown, false);
    assert!(matches!(refused, Err(Error::Changed(_))), "{refused:?}");

    let shown = lab.issuer.preview_renewal(&wide, false, NOW).expect("it");
    renew(&shown, false).expect("nothing changed");
}

/// A session ended, then its account was renewed, and the clock went back to before its end.
#[test]
fn a_clock_that_goes_back_gives_nothing_back() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    let later = NOW + HOUR;
    let renewal = account_request("alice", APPLY, later + DAY);
    (lab.issuer.renew_account(&renewal, false, None, later)).expect("renewed");

    let granted = lab.mandate(&session, "r42", APPLY, HOUR, NOW + MINUTE);
    assert_eq!(codes(granted), ["revoked:block-0"]);
    lab.account("bob", APPLY, NOW + MINUTE).expect("it goes on");
}

/// The clock is eight days ahead while somebody closes an account or revokes a client, then it is
/// right. What looked over then is not, and the lists name it.
///
/// TO SEE THIS RED: keep the tokens that are not over at `now` in `Registry::left_of`, then in
/// `Issuer::revoke`.
#[test]
fn a_clock_that_is_ahead_leaves_nothing_behind() {
    let ahead = NOW + 8 * DAY;
    type Stop = fn(&Lab, u64);
    let stops: [(&str, Stop); 2] = [
        ("closed", |lab, now| {
            (lab.issuer.close_account(&name("alice"), now)).expect("closed");
        }),
        ("renewed", |lab, now| {
            let renewal = account_request("alice", APPLY, now + DAY);
            (lab.issuer.renew_account(&renewal, false, None, now)).expect("renewed");
        }),
    ];
    for (what, stop) in stops {
        let lab = lab();
        let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
        let session = lab.session(&alice, NOW).expect("a session").token;
        (lab.mandate(&session, "r42", APPLY, 7 * DAY, NOW)).expect("a mandate");
        stop(&lab, ahead);
        let list = lab.issuer.sign_revocation_list(NOW + MINUTE);
        // The account token, the session and the mandate.
        assert_eq!(list.expect("a list").revoked, 3, "{what}");
        let registry = lab.issuer.registry().expect("it");
        assert!(registry.mandates_of(&name("alice"), NOW).is_empty());
    }

    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    lab.client_token("ci", APPLY, false, NOW).expect("a token");
    (lab.issuer.revoke(&Target::Client(name("ci")), ahead)).expect("revoked");
    let list = lab.issuer.sign_revocation_list(NOW + MINUTE);
    assert_eq!(list.expect("a list").revoked, 1);
}

/// The admin takes the session for what the console does, and the account token for nothing.
#[test]
fn the_admin_takes_the_session_and_not_the_account_token() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let asked = SessionRequest::default();
    let session = (lab.issuer).open_session(&alice, &admin(), &asked, NOW);
    let session = session.expect("a session").token;
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    // The admin has the same key and the same list as an instance.
    let mut service = lab.instance();
    service.take(&list, NOW).expect("the list");
    let request = Request {
        service_name: LB_CLUSTER.to_owned(),
        lb_cluster: LB_CLUSTER.to_owned(),
        operation: Action::DesiredWrite,
        resource: (ResourceType::DesiredRevision, "*".to_owned()),
        affects: vec![ResourceType::DesiredRevision],
        backend_clusters: Vec::new(),
        presenter: admin(),
        revision: None,
        idempotency_key: None,
        request_digest: [0; 32],
        privileged_actions: Vec::new(),
        grant: None,
        now: NOW,
    };
    let policy = Policy::of(Service::Admin);
    let ask = |token| {
        let verified = verify(token, service.trust()).expect("our token");
        (verified.authorize(service.trust(), &policy, &request)).map(|_| ())
    };
    assert!(ask(&session).is_ok(), "{:?}", ask(&session));
    assert!(ask(&alice).is_err());
}
