//! The first step: what a token is worth before the service reads the body, and whose it is.

use std::collections::{HashMap, HashSet};

use biscuit_auth::{
    Algorithm, Biscuit, UnverifiedBiscuit,
    builder::{Fact, Term},
};
use data_encoding::HEXLOWER;
use sozu_connector_contract::{
    actions::Service,
    biscuit::{Policy, PrivateKey, Token, request_digest, verify},
};

use crate::{
    refused,
    table::{Keys, NOW, Table, append_source, block_ids, dates, sign, template, token_of},
};

/// What the audit needs is known before the decision, so a refusal is logged with it too.
#[test]
fn a_verified_token_says_whose_it_is() {
    let (table, keys) = (Table::read(), Keys::default());
    let built = keys.build(&table, table.case("mandate-to-lb-03"));
    let verified = verify(&built.token, &built.trust).expect("verified");
    let identity = verified.identity();
    assert_eq!(identity.subject, "controller:jardin");
    assert_eq!(identity.token_type, "mandate");
    assert_eq!(identity.mandate.as_deref(), Some("mdt-01KDT0N2"));
    assert_eq!(identity.root_key, 1);
    // Short, and not a part of the signature that it is made from.
    assert_eq!(identity.token_ref.len(), 16);
    let signature = HEXLOWER.encode(&block_ids(&built.token)[0]);
    assert!(!signature.contains(&identity.token_ref));

    // Two delegations of one token are tied together.
    let other = append_source(&built.token, "check if operation($any);");
    let other = verify(&other, &built.trust).expect("verified");
    assert_eq!(other.identity(), identity);

    let refused = keys.build(&table, table.case("wrong-audience"));
    assert!(refused.decide(&Policy::of(Service::Http)).is_err());
    let verified = verify(&refused.token, &refused.trust).expect("verified");
    assert_eq!(verified.identity().subject, "controller:jardin");

    let session = keys.issue(&table.tokens["session-alice"]);
    let session = verify(&session, &built.trust).expect("verified");
    assert_eq!(session.identity().token_type, "session");
    assert_eq!(session.identity().mandate, None);
}

/// An audit that names one of two subjects lies, and with two ends of life each check takes the one
/// that suits it.
#[test]
fn an_authority_says_one_thing_only() {
    let (table, keys) = (Table::read(), Keys::default());
    let trust = keys.build(&table, table.case("operator-to-admin")).trust;
    let verified = |source: &str| {
        let token = token_of(&sign(source, NOW + 600, 1, keys.first()));
        verify(&token, &trust).map(|verified| verified.identity().subject.clone())
    };
    let (session, mandate) = (template("session"), template("mandate"));
    assert!(verified(&session).is_ok() && verified(&mandate).is_ok());
    for (source, added, code) in [
        (&session, "subject(\"user:mallory\");", "subject"),
        (&session, "subject(7);", "subject"),
        (&session, "token_type(\"service\");", "check:token-type"),
        (&session, "lb_cluster(\"verger\");", "malformed"),
        (&session, "expires_at(2020-01-01T00:00:00Z);", "malformed"),
        (
            &session,
            "account_expires_at(2020-01-01T00:00:00Z);",
            "malformed",
        ),
        (&session, "proved_at(2020-01-01T00:00:00Z);", "malformed"),
        (&session, "mandate(\"mdt-1\");", "malformed"),
        (&session, "mandate_revision(\"r42\");", "malformed"),
        (&mandate, "mandate(\"mdt-1\");", "malformed"),
        (&mandate, "mandate_revision(\"r43\");", "malformed"),
    ] {
        let source = format!("{source}\n{added}");
        assert_eq!(verified(&source), Err(refused(&[code])), "{added}");
    }
    // A person or a program can work on several clusters of load balancers. What is signed for one
    // admin or one instance names one.
    for name in ["account", "client-mtls", "client-bearer", "client-kept"] {
        let two = template(name) + "\nlb_cluster(\"verger\");";
        assert!(verified(&two).is_ok(), "{name}");
    }
    for name in ["mandate", "service-controller", "service-member"] {
        let two = template(name) + "\nlb_cluster(\"verger\");";
        assert_eq!(verified(&two), Err(refused(&["malformed"])), "{name}");
    }
    for (source, name, code) in [
        (&session, "subject(", "subject"),
        (&session, "token_type(", "check:token-type"),
        (&mandate, "mandate(", "malformed"),
        (&mandate, "mandate_revision(", "malformed"),
    ] {
        let kept: Vec<_> = source
            .lines()
            .filter(|line| !line.starts_with(name))
            .collect();
        assert!(kept.len() < source.lines().count(), "{name}");
        assert_eq!(
            verified(&kept.join("\n")),
            Err(refused(&[code])),
            "no {name}"
        );
    }
}

/// The limit is optional, so a mistake of the issuer in it must not read as no limit at all.
#[test]
fn a_limit_to_some_backend_clusters_is_read_or_refused() {
    let (table, keys) = (Table::read(), Keys::default());
    let trust = keys.build(&table, table.case("operator-to-admin")).trust;
    let clusters = |source: &str| {
        let token = token_of(&sign(source, NOW + 600, 1, keys.first()));
        let verified = verify(&token, &trust)?;
        let clusters = verified.only_backend_clusters().cloned();
        Ok(clusters.map(|clusters| clusters.into_iter().collect::<Vec<_>>()))
    };
    let (session, kept) = (template("session"), template("client-kept"));
    assert_eq!(clusters(&session), Ok(None));
    let shop = ["shop-api", "shop-web"].map(str::to_owned).to_vec();
    assert_eq!(clusters(&kept), Ok(Some(shop)));
    for source in [&session, &kept] {
        for wrong in [
            "only_backend_cluster(\"\");",
            "only_backend_cluster(7);",
            "only_backend_cluster(\"shop-web\", \"shop-api\");",
            // Nothing reads these names, so the token would be kept to nothing.
            "only_backend_clusters(\"shop-web\");",
            "only_cluster(\"shop-web\");",
        ] {
            let refusal = Err(refused(&["malformed"]));
            assert_eq!(clusters(&format!("{source}\n{wrong}")), refusal, "{wrong}");
        }
    }

    // The text of the language has no fact without a term, and a program can still make one.
    let empty = Fact::new("only_backend_cluster".to_owned(), Vec::<Term>::new());
    let token = (Biscuit::builder().code_with_params(&session, dates(NOW + 600), HashMap::new()))
        .and_then(|builder| builder.fact(empty))
        .and_then(|builder| builder.root_key_id(1).build(keys.first()))
        .expect("a token");
    let refusal = verify(&token_of(&token), &trust).err();
    assert_eq!(refusal, Some(refused(&["malformed"])));
}

/// The issuer makes none of these, and a service takes none of them.
#[test]
fn a_shape_that_no_issuer_makes_is_refused() {
    let (table, keys) = (Table::read(), Keys::default());
    let trust = keys.build(&table, table.case("operator-to-admin")).trust;
    let verified = |token: &Token| verify(token, &trust).map(|_| ());
    let session = template("session");

    for (added, code) in [
        ("check if true;", "token-limit:block-0:TooManyChecks"),
        (
            "right($a, \"limit\") <- right($a, \"backend\");",
            "token-limit:block-0:TooManyRules",
        ),
    ] {
        let token = sign(&format!("{session}\n{added}"), NOW + 600, 1, keys.first());
        assert_eq!(
            verified(&token_of(&token)),
            Err(refused(&[code])),
            "{added}"
        );
    }

    // Without the number of its key, a token that a known key signed.
    let dates = dates(NOW + 600);
    let unnumbered = (Biscuit::builder().code_with_params(&session, dates, HashMap::new()))
        .and_then(|builder| builder.build(keys.first()))
        .expect("a token");
    let refusal = Err(refused(&["root-key-unknown"]));
    assert_eq!(verified(&token_of(&unnumbered)), refusal);

    // A block on P-256 has two signatures, and a list of revoked blocks could name the other one.
    let token = token_of(&sign(&session, NOW + 600, 1, keys.first()));
    let of_p256 = PrivateKey::new_with_algorithm(Algorithm::Secp256r1);
    let block = biscuit_auth::builder::BlockBuilder::new();
    let appended = (UnverifiedBiscuit::from(token.as_bytes()))
        .and_then(|token| token.append_with_key(&of_p256, block))
        .and_then(|token| token.to_vec())
        .expect("a token");
    let refusal = verified(&Token::from(appended)).expect_err("refused");
    println!("{refusal}");
    assert_eq!(refusal.status(Service::Http), 401);
    assert!(refusal.0[0].starts_with("token-limit:"), "{refusal}");
}

/// The body can take a while, and the service can receive a list in the meantime.
#[test]
fn a_block_revoked_while_the_body_travels_is_refused() {
    let (table, keys) = (Table::read(), Keys::default());
    let mut built = keys.build(&table, table.case("client-writes"));
    let policy = Policy::of(Service::Http);
    let verified = verify(&built.token, &built.trust).expect("verified");
    assert!(
        verified
            .authorize(&built.trust, &policy, &built.request)
            .is_ok()
    );
    let list = built.trust.revocation_list.as_mut().expect("a list");
    list.revoked = HashSet::from([block_ids(&built.token)[0].clone()]);
    assert_eq!(
        verified.authorize(&built.trust, &policy, &built.request),
        Err(refused(&["revoked:block-0"]))
    );
}

/// Another implementation has to find the same bytes: this digest was computed in Python.
#[test]
fn the_digest_of_a_request_is_the_one_of_the_contract() {
    let target = "/v1/backend-clusters/shop-web?dry_run=true";
    let body = br#"{"load_balancing":{"algorithm":"round_robin"}}"#;
    assert_eq!(
        HEXLOWER.encode(&request_digest("PUT", target, body)),
        "181cea5c66e8a2ef5b8001185d09ca614f250d8b3226240495b18c7d01df8749"
    );
}
