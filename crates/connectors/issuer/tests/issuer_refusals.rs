//! What the issuer refuses to sign for the admin, which could be somebody else's by then. Each
//! refusal is in the journal (gate 1.7 of the plan).

mod common;

use std::ops::Range;

use common::*;
use sozu_connector_contract::biscuit::Presenter;
use sozu_connector_issuer::issuer::{
    Error, SESSION, Target,
    grants::{MandateRequest, SessionRequest},
    revocation::{
        MAX_BEFORE_A_MANDATE, MAX_BEFORE_A_SESSION, MAX_MANDATES_OF_AN_ACCOUNT,
        MAX_SESSIONS_OF_AN_ACCOUNT, MAX_TOKENS,
    },
    sign,
};

const APPLY: &[&str] = &["config:apply:backend"];

/// The five refusals of the gate.
///
/// TO SEE THIS RED, each alone: remove `grant-bounds` from `policies/issuer.datalog` of the
/// contract; give `signed_digest: None` to the policy in `Issuer::grant_mandate`, and take the
/// digest away from `Registry::apply`; remove `check_life` from `Signer::token`, or give another
/// limit to one type there.
#[test]
fn the_issuer_signs_no_more_than_the_policies_and_its_own_limits() {
    let lab = lab();
    let everything = everything();
    let everything: Vec<&str> = everything.iter().map(String::as_str).collect();
    let alice = lab.account("alice", &everything, NOW).expect("an account");
    let session = lab.session(&alice.token, NOW).expect("a session").token;
    let first = lab.mandate(&session, "r42", APPLY, HOUR, NOW);
    first.expect("the first mandate of r42");
    let signed = lab.changes().len();

    let ask = |change: &dyn Fn(&mut MandateRequest)| {
        let mut request = mandate_request("r43", APPLY);
        change(&mut request);
        codes(lab.issuer.grant_mandate(&session, &admin(), &request, NOW))
    };
    let privileged = ask(&|request| request.rights = operations(&["lifecycle:manage:instance"]));
    let to_the_admin = ask(&|request| request.audiences = ["admin:jardin".to_owned()].into());
    let other_digest = ask(&|request| {
        request.revision = "r42".to_owned();
        request.digest = digest('b');
    });
    let too_long = ask(&|request| request.lasts = Some(22 * DAY));
    let an_hour = SessionRequest {
        operations: None,
        lasts: Some(HOUR),
        ..SessionRequest::default()
    };
    let an_hour = codes((lab.issuer).open_session(&alice.token, &admin(), &an_hour, NOW));

    assert!(
        privileged.contains(&"check:grant-bounds".to_owned()),
        "{privileged:?}"
    );
    assert_eq!(to_the_admin, ["check:grant-bounds"]);
    assert_eq!(other_digest, ["check:revision-digest"]);
    assert_eq!(too_long, ["issuer:too-long"]);
    assert_eq!(an_hour, ["issuer:too-long"]);

    let of = |asked: &str, codes: &[String]| (asked.to_owned(), codes.to_vec());
    assert_eq!(
        lab.refusals(),
        [
            of("mandate", &privileged),
            of("mandate", &to_the_admin),
            of("mandate", &other_digest),
            of("mandate", &too_long),
            of("session", &an_hour),
        ]
    );
    assert_eq!(lab.changes().len(), signed + 5, "nothing else was written");
    for change in &lab.changes()[signed..] {
        assert_eq!(
            change["subject"], "user:alice",
            "the journal says who asked"
        );
    }
}

/// The policies of the contract take a mandate of 22 days, and a service only looks at the life
/// that is left in it. So the limit is the issuer's: seven days, and not a second more.
#[test]
fn a_mandate_lasts_seven_days_and_a_session_fifteen_minutes() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session");
    assert_eq!(session.issued.expires_at, NOW + 15 * MINUTE);

    let week = lab.mandate(&session.token, "r42", APPLY, 7 * DAY, NOW);
    assert_eq!(week.expect("a week").given.issued.expires_at, NOW + 7 * DAY);
    let more = lab.mandate(&session.token, "r42", APPLY, 7 * DAY + 1, NOW);
    assert_eq!(codes(more), ["issuer:too-long"]);

    for (lasts, accepted) in [(SESSION, true), (SESSION + 1, false), (0, false)] {
        let asked = SessionRequest {
            operations: None,
            lasts: Some(lasts),
            ..SessionRequest::default()
        };
        let answer = lab.issuer.open_session(&alice, &admin(), &asked, NOW);
        assert_eq!(answer.is_ok(), accepted, "{lasts} seconds");
    }
}

/// Without a duration, a mandate lasts a day. One that lasts longer wants a proof of identity
/// younger than five minutes.
#[test]
fn a_mandate_of_more_than_a_day_wants_a_recent_proof() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    let later = NOW + 6 * MINUTE;

    let day = mandate_request("r42", APPLY);
    let day = lab.issuer.grant_mandate(&session, &admin(), &day, later);
    assert_eq!(day.expect("a day").given.issued.expires_at, later + DAY);
    let week = lab.mandate(&session, "r42", APPLY, 7 * DAY, later);
    assert_eq!(codes(week), ["check:recent-proof"]);
}

/// What is signed in the name of an account ends with it.
#[test]
fn nothing_outlives_the_account() {
    let lab = lab();
    let end = NOW + 10 * MINUTE;
    let request = account_request("alice", APPLY, end);
    let alice = lab.issuer.open_account(&request, NOW).expect("an account");

    let session = lab.session(&alice.token, NOW).expect("a session");
    assert_eq!(session.issued.expires_at, end, "less than 15 minutes");
    let mandate = mandate_request("r42", APPLY);
    let mandate = (lab.issuer).grant_mandate(&session.token, &admin(), &mandate, NOW);
    let mandate = mandate.expect("a mandate").given.issued;
    assert_eq!(mandate.expires_at, end, "less than a day");

    let longer = lab.mandate(&session.token, "r42", APPLY, HOUR, NOW);
    assert_eq!(codes(longer), ["check:within-account-end"]);
    let longer = SessionRequest {
        operations: None,
        lasts: Some(11 * MINUTE),
        ..SessionRequest::default()
    };
    let longer = lab
        .issuer
        .open_session(&alice.token, &admin(), &longer, NOW);
    assert_eq!(codes(longer), ["check:within-account-end"]);
}

/// A session holds the operations of the account or fewer, and the admin cannot ask for more.
#[test]
fn a_session_holds_no_more_than_the_account() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let ask = |asked: &[&str]| {
        let asked = SessionRequest {
            operations: Some(operations(asked)),
            lasts: None,
            ..SessionRequest::default()
        };
        lab.issuer.open_session(&alice, &admin(), &asked, NOW)
    };

    let fewer = ask(&["config:read:backend"]).expect("a session");
    assert_eq!(fewer.issued.rights, operations(&["config:read:backend"]));
    for asked in [
        &["config:read:backend", "config:apply:listener"][..],
        // A session cannot renew its own proof.
        &["config:read:backend", "account:prove:account"],
        &[],
    ] {
        assert_eq!(codes(ask(asked)), ["no-right:account"], "{asked:?}");
    }
}

/// The issuer reads the token that it signed, whole, from the admin, and from nobody else.
#[test]
fn a_token_opens_nothing_in_other_hands_or_in_another_form() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;

    for presenter in [certificate("member:lb-03"), Presenter::Anyone] {
        let asked = SessionRequest::default();
        let answer = lab.issuer.open_session(&alice, &presenter, &asked, NOW);
        let refused = codes(answer);
        assert!(refused.contains(&"check:holder".to_owned()), "{refused:?}");
    }
    let narrowed = codes(lab.session(
        &narrowed(&alice, "issuer:jardin", "config:read:backend"),
        NOW,
    ));
    assert!(
        narrowed.contains(&"check:whole-token".to_owned()),
        "{narrowed:?}"
    );
    // A session opens no session: it would renew its own proof.
    let renewed = codes(lab.session(&session, NOW));
    assert!(
        renewed.contains(&"check:account-use".to_owned()),
        "{renewed:?}"
    );
    // An account token grants nothing by itself.
    let granted = codes(lab.mandate(&alice, "r42", APPLY, HOUR, NOW));
    assert!(
        granted.contains(&"check:account-use".to_owned()),
        "{granted:?}"
    );

    // What another issuer signed leaves no line: anybody can make as much of it as they want.
    let before = lab.changes().len();
    let other = common::lab();
    let refused = lab.session(
        &other
            .account("alice", APPLY, NOW)
            .expect("an account")
            .token,
        NOW,
    );
    assert_eq!(codes(refused), ["signature"]);
    assert_eq!(lab.changes().len(), before);
}

/// A session that asks for a new proof says whose it is. The token of another operator is no proof.
///
/// TO SEE THIS RED: give `"*"` to the policy for every session in `Issuer::open_session`.
#[test]
fn a_new_proof_is_for_the_account_of_the_session() {
    let lab = lab();
    let bob = lab.account("bob", APPLY, NOW).expect("an account").token;
    let prove = |account: &str| {
        let asked = SessionRequest {
            account: Some(name(account)),
            ..SessionRequest::default()
        };
        lab.issuer.open_session(&bob, &admin(), &asked, NOW)
    };
    prove("bob").expect("a session");
    assert_eq!(codes(prove("alice")), ["check:own-account"]);
}

/// A name that is no revision would be a free text in the journal and in a token.
#[test]
fn a_mandate_is_for_a_revision() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;

    for revision in ["", "42", "r", "r-1", "r42 ", "r1234567890123"] {
        let answer = lab.mandate(&session, revision, APPLY, HOUR, NOW);
        assert_eq!(codes(answer), ["issuer:malformed-revision"], "{revision:?}");
    }
}

/// `r42` and `r042` have the form of the contract, and are one revision with one content.
///
/// TO SEE THIS RED: compare the texts of the revisions instead of their numbers.
#[test]
fn a_revision_has_one_number() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    (lab.mandate(&session, "r42", APPLY, HOUR, NOW)).expect("a mandate");

    let mut other = mandate_request("r042", APPLY);
    other.digest = digest('b');
    let refused = lab.issuer.grant_mandate(&session, &admin(), &other, NOW);
    assert_eq!(codes(refused), ["check:revision-digest"]);
    (lab.mandate(&session, "r042", APPLY, HOUR, NOW)).expect("the same content");
}

/// Copies of the change that signed a token, each with one of these numbers in its name.
fn copies(change: &serde_json::Value, numbers: Range<usize>) -> Vec<serde_json::Value> {
    let copy = |index: usize| {
        let mut copy = change.to_owned();
        copy["token"]["id"] = format!("{index:0128x}").into();
        if copy["mandate"].is_string() {
            copy["mandate"] = format!("mdt-{index:016}").into();
        }
        copy
    };
    numbers.map(copy).collect()
}

/// An admin that somebody took over asks for all the mandates that it can. Its operators still sign
/// in, and the other accounts too.
///
/// TO SEE THIS RED: count the sessions of an account in `Issuer::grant_mandate`, or its mandates in
/// `Issuer::open_session` (`crates/connectors/issuer/src/issuer/grants.rs`).
#[test]
fn an_account_has_so_many_sessions_and_so_many_mandates() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let bob = lab.account("bob", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    let opened = lab.changes().pop().expect("the session");
    (lab.mandate(&session, "r42", APPLY, HOUR, NOW)).expect("a mandate");
    let granted = lab.changes().pop().expect("the mandate");

    lab.add_line(&copies(&granted, 0..MAX_MANDATES_OF_AN_ACCOUNT - 2));
    (lab.mandate(&session, "r42", APPLY, HOUR, NOW)).expect("the last one");
    let refused = lab.mandate(&session, "r42", APPLY, HOUR, NOW);
    assert_eq!(codes(refused), ["issuer:too-many-tokens"]);
    lab.session(&alice, NOW).expect("she still signs in");

    lab.add_line(&copies(
        &opened,
        1000..1000 + MAX_SESSIONS_OF_AN_ACCOUNT - 3,
    ));
    lab.session(&alice, NOW).expect("the last one");
    assert_eq!(codes(lab.session(&alice, NOW)), ["issuer:too-many-tokens"]);
    let session = lab.session(&bob, NOW).expect("the others sign in").token;
    (lab.mandate(&session, "r42", APPLY, HOUR, NOW)).expect("and publish");
}

/// What the admin asks for stops first, mandates before sessions, and what somebody signs at the
/// command line stops before no revocation list could name it all. Otherwise one closure would stop
/// every list, and with them every instance.
///
/// TO SEE THIS RED: remove the count from `Issuer::signer`, or give `MAX_TOKENS` to it in
/// `Issuer::open_session`, then in `Issuer::grant_mandate`.
#[test]
fn everything_that_is_signed_fits_in_a_revocation_list() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    lab.client("ci", NOW).expect("a certificate");
    let token = || lab.client_token("ci", APPLY, false, NOW);
    token().expect("a token");
    let signed = lab.changes().pop().expect("the token");

    lab.add_line(&copies(&signed, 0..MAX_BEFORE_A_MANDATE));
    let refused = lab.mandate(&session, "r42", APPLY, HOUR, NOW);
    assert_eq!(codes(refused), ["issuer:too-many-tokens"]);
    lab.session(&alice, NOW).expect("a session");

    lab.add_line(&copies(&signed, MAX_BEFORE_A_MANDATE..MAX_BEFORE_A_SESSION));
    assert_eq!(codes(lab.session(&alice, NOW)), ["issuer:too-many-tokens"]);
    token().expect("a token");

    lab.add_line(&copies(&signed, MAX_BEFORE_A_SESSION..MAX_TOKENS));
    let refused = token();
    assert!(
        matches!(refused, Err(Error::TooManyTokens(_))),
        "{refused:?}"
    );

    // All of it is revoked, and the list names it.
    (lab.issuer.close_account(&name("alice"), NOW)).expect("closed");
    let clients = lab.issuer.revoke(&Target::Client(name("ci")), NOW);
    assert!(clients.expect("revoked").len() > MAX_TOKENS);
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list");
    assert!(list.revoked > MAX_TOKENS, "{} revoked", list.revoked);
}

/// A mandate that names so many backend clusters that no token holds it. The journal notes what a
/// good token was refused, this too.
///
/// TO SEE THIS RED: remove `issuer:too-large` from `noted`
/// (`crates/connectors/issuer/src/issuer/grants.rs`).
#[test]
fn a_mandate_that_no_token_holds_is_noted() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    let ids: Vec<String> = (0..180).map(|index| format!("{index:0200}")).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let request = MandateRequest {
        only_backend_clusters: backend_clusters(&ids),
        ..mandate_request("r42", APPLY)
    };
    let refused = lab.issuer.grant_mandate(&session, &admin(), &request, NOW);
    assert_eq!(codes(refused), ["issuer:too-large"]);
    assert_eq!(lab.refusals().len(), 1);
}

/// A session names every instance, and a token has a size. The issuer refuses the instance after
/// which nobody could sign in, and forgets those whose certificate is over.
///
/// TO SEE THIS RED: remove `refuse_a_long_session` from `Issuer::sign_member`, then take every member
/// in `Registry::live_members`.
#[test]
fn an_operator_can_always_sign_in() {
    let lab = lab();
    let everything = everything();
    let everything: Vec<&str> = everything.iter().map(String::as_str).collect();
    let alice = lab.account("alice", &everything, NOW).expect("an account");
    let member = |index: usize, now| lab.member(&format!("{index:063}"), now).map(|_| ());

    let mut signed = (0..200).map(|index| member(index, NOW));
    let refused = signed.find_map(Result::err).expect("a limit");
    let Error::TooManyInstances(count) = refused else {
        panic!("{refused}");
    };
    assert!(count > 40, "{count} instances");
    member(0, NOW).expect("the others are renewed");
    let session = lab.session(&alice.token, NOW).expect("a session");
    assert_eq!(session.issued.audiences.len(), count + 2);

    let later = NOW + 31 * DAY;
    member(count, later).expect("the former ones left");
    let renewal = account_request("alice", &everything, later + DAY);
    let alice = (lab.issuer.renew_account(&renewal, false, None, later)).expect("renewed");
    let session = lab.session(&alice.0.token, later).expect("a session");
    assert_eq!(session.issued.audiences.len(), 1 + 2);
}

/// The commands have the same limits, and say them.
#[test]
fn no_command_signs_for_longer_than_a_service_accepts() {
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    let too_long = |answer: Result<_, Error>| match answer.map(|_: common::Given| ()) {
        Err(Error::Sign(error @ sign::Error::TooLong { .. })) => error.to_string(),
        other => panic!("expected a limit, got {other:?}"),
    };

    let account = account_request("alice", APPLY, NOW + 90 * DAY + 1);
    let account = too_long(lab.issuer.open_account(&account, NOW));
    assert_eq!(account, "such a token lasts 90 days at most");

    for (bearer, longest, text) in [
        (false, DAY, "such a token lasts 24 h at most"),
        (true, HOUR, "such a token lasts 1 h at most"),
    ] {
        let ask = |lasts: u64| {
            let request = sozu_connector_issuer::issuer::ClientRequest {
                client: name("ci"),
                members: [name("lb-03")].into(),
                operations: operations(&["config:read:backend"]),
                only_backend_clusters: Default::default(),
                bearer,
                lasts: Some(lasts),
            };
            lab.issuer.sign_client_token(&request, NOW)
        };
        ask(longest).expect("the longest one");
        assert_eq!(too_long(ask(longest + 1)), text);
    }
    assert!(lab.issuer.registry().expect("it").accounts.is_empty());
}
