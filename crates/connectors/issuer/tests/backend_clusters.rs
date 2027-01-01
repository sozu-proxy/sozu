//! An account or a client that is kept to some backend clusters, the clusters of Sōzu: the limit goes
//! in all that is signed for it, and each instance applies it.

mod common;

use common::*;
use sozu_connector_contract::{biscuit::Token, biscuit::verify};
use sozu_connector_issuer::issuer::{
    AccountRequest, ClientRequest, Error,
    grants::{MandateGiven, MandateRequest},
};

const APPLY: &[&str] = &["config:apply:backend"];
const BACKENDS: &str = "config:apply:backend";

/// An account that is kept to these backend clusters, for 30 days.
fn limited(account: &str, asked: &[&str], ids: &[&str]) -> AccountRequest {
    AccountRequest {
        only_backend_clusters: backend_clusters(ids),
        ..account_request(account, asked, NOW + 30 * DAY)
    }
}

fn grant(lab: &Lab, session: &Token, ids: &[&str]) -> Result<MandateGiven, Error> {
    let request = MandateRequest {
        only_backend_clusters: backend_clusters(ids),
        ..mandate_request("r42", APPLY)
    };
    lab.issuer.grant_mandate(session, &admin(), &request, NOW)
}

/// What a service reads in a token, with the public key alone.
fn limit(lab: &Lab, token: &Token) -> Vec<String> {
    let verified = verify(token, &lab.trust()).expect("a good token");
    let limit = verified.only_backend_clusters().into_iter().flatten();
    limit.cloned().collect()
}

/// Two teams share the load balancers. The operator of the shop signs for the shop alone, whatever
/// the admin asks in their name.
///
/// TO SEE THIS RED: in `crates/connectors/issuer/src/issuer/`, leave `only_backend_cluster` out of
/// `Contents::facts` (`sign.rs`), give no limit to `Operator::session`, to the mandate, or to
/// `policy_request` (`grants.rs`).
#[test]
fn what_an_account_signs_has_its_limit() {
    let lab = lab();
    let shop = ["shop-api", "shop-web"];
    let alice = lab
        .issuer
        .open_account(&limited("alice", APPLY, &shop), NOW);
    let alice = alice.expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    let of_both = grant(&lab, &session, &[]).expect("a mandate");
    let of_one = grant(&lab, &session, &["shop-web"]).expect("a mandate");
    assert_eq!(limit(&lab, &alice), shop);
    assert_eq!(limit(&lab, &session), shop);
    assert_eq!(limit(&lab, &of_both.given.token), shop, "nobody said less");
    assert_eq!(limit(&lab, &of_one.given.token), ["shop-web"]);

    for ids in [&["bank"][..], &["bank", "shop-web"]] {
        let refused = grant(&lab, &session, ids);
        assert_eq!(codes(refused), ["check:backend-cluster"], "{ids:?}");
    }

    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");
    let ask = |token: &Token, ids: &[&str]| {
        let token = narrowed(token, "http:lb-03", BACKENDS);
        instance.ask_about(ids, &token, &admin(), BACKENDS, NOW)
    };
    for (token, ids, right) in [
        (&session, &["shop-web"][..], true),
        (&session, &["shop-web", "shop-api"], true),
        (&session, &["bank"], false),
        (&session, &["shop-web", "bank"], false),
        (&of_both.given.token, &["shop-api"], true),
        (&of_both.given.token, &["bank"], false),
        (&of_one.given.token, &["shop-web"], true),
        (&of_one.given.token, &["shop-api"], false),
    ] {
        let expected = if right {
            Ok(())
        } else {
            Err(vec!["check:backend-cluster".to_owned()])
        };
        assert_eq!(ask(token, ids), expected, "{ids:?}");
    }
}

/// An operator without a limit can give less than they hold.
#[test]
fn an_account_without_a_limit_gives_one() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    assert!(limit(&lab, &session).is_empty());
    let all = grant(&lab, &session, &[]).expect("a mandate");
    assert!(limit(&lab, &all.given.token).is_empty());
    let one = grant(&lab, &session, &["bank"]).expect("a mandate");
    assert_eq!(limit(&lab, &one.given.token), ["bank"]);
}

/// A mandate goes on with `--keep-mandates` when the account could still grant it: one for every
/// backend cluster does not, once the account is kept to some.
///
/// TO SEE THIS RED: remove `is_kept_within` from `all_but_covered`, then the emptiness from
/// `is_kept_within` (`crates/connectors/issuer/src/issuer/accounts.rs`).
#[test]
fn a_mandate_goes_on_within_the_new_limit() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let session = lab.session(&alice, NOW).expect("a session").token;
    let grant = |ids| grant(&lab, &session, ids).expect("a mandate").mandate;
    let (of_all, of_web, of_bank) = (grant(&[]), grant(&["shop-web"]), grant(&["bank"]));

    let renewal = limited("alice", APPLY, &["shop-api", "shop-web"]);
    let (_, stops) = (lab.issuer.renew_account(&renewal, true, None, NOW)).expect("renewed");
    let kept: Vec<_> = stops.kept.iter().map(|mandate| &mandate.id).collect();
    assert_eq!(kept, [&of_web]);
    let mut stopped: Vec<_> = stops.mandates.iter().map(|mandate| &mandate.id).collect();
    stopped.sort();
    let mut expected = [&of_all, &of_bank];
    expected.sort();
    assert_eq!(stopped, expected);
}

/// A client of the shop changes the backends of the shop, and not those of the bank.
///
/// TO SEE THIS RED: give no limit in `client_contents`
/// (`crates/connectors/issuer/src/issuer/mod.rs`).
#[test]
fn a_client_is_kept_to_its_backend_clusters() {
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    let request = ClientRequest {
        client: name("ci"),
        members: [name("lb-03")].into(),
        operations: operations(&[BACKENDS, "config:read:backend", "config:apply:listener"]),
        only_backend_clusters: backend_clusters(&["shop-web"]),
        bearer: false,
        lasts: None,
    };
    let token = lab.issuer.sign_client_token(&request, NOW);
    let token = token.expect("a token").token;

    let mut instance = lab.instance();
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    instance.take(&list, NOW).expect("the list");
    let ask = |operation, ids: &[&str]| {
        let token = narrowed(&token, "http:lb-03", operation);
        instance.ask_about(ids, &token, &certificate("client:ci"), operation, NOW)
    };
    assert_eq!(ask(BACKENDS, &["shop-web"]), Ok(()));
    assert_eq!(ask("config:read:backend", &["shop-web"]), Ok(()));
    let refused = Err(vec!["check:backend-cluster".to_owned()]);
    assert_eq!(ask(BACKENDS, &["bank"]), refused);
    assert_eq!(ask("config:read:backend", &["bank"]), refused);
    assert_eq!(ask("config:read:backend", &[]), refused, "the whole list");
    assert_eq!(ask("config:apply:listener", &[]), refused, "a shared one");
}

/// A session names each instance and each backend cluster, and a token has a size. The issuer
/// refuses the account or the instance after which the operator could not sign in.
///
/// TO SEE THIS RED: remove `could_sign_in` from `account_contents`, then the accounts from
/// `refuse_a_long_session` (`crates/connectors/issuer/src/issuer/mod.rs`).
#[test]
fn a_limited_operator_can_always_sign_in() {
    let lab = lab();
    let everything = everything();
    let everything: Vec<&str> = everything.iter().map(String::as_str).collect();
    let account = |account: &str, count: usize| {
        let ids: Vec<String> = (0..count).map(|index| format!("{index:036}")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        lab.issuer
            .open_account(&limited(account, &everything, &ids), NOW)
    };
    let refused = account("alice", 200).expect_err("too many");
    let Error::TooManyBackendClusters { clusters, .. } = refused else {
        panic!("{refused}");
    };
    assert_eq!(clusters, 200);
    // `crates/connectors/contract/README.md` says 70 for three instances.
    let alice = account("alice", 70).expect("an account").token;
    lab.session(&alice, NOW).expect("a session");

    let member = |index: usize| lab.member(&format!("{index:063}"), NOW).map(|_| ());
    let refused = (0..200).map(member).find_map(Result::err).expect("a limit");
    let Error::NoRoomFor { account, instances } = refused else {
        panic!("{refused}");
    };
    assert_eq!(account, name("alice"));
    assert!(instances >= 2, "{instances} instances");
    lab.session(&alice, NOW).expect("alice still signs in");

    (lab.issuer.close_account(&account, NOW)).expect("closed");
    member(instances).expect("a closed account takes no room");
}
