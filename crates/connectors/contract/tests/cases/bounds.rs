//! The numbers of the contract, written a second time, and what happens at each side of them.

use std::time::Duration;

use biscuit_auth::{BlockLimits, DeserializationLimits};
use serde::Serialize;
use serde_json::{Value, json};
use sozu_connector_contract::{
    actions::{Action, ResourceType, Service},
    biscuit::{Grant, MAX_ROUNDS, Policy, Presenter, run_limits, token_limits},
};

use crate::{
    refused,
    table::{Built, Case, DAY, Expect, Keys, NOW, Table, append_source, sign, template, token_of},
};

/// What a limit opens: the fields that differ from `allow_nothing`, with their lists sorted.
fn opened(limits: &impl Serialize, nothing: &impl Serialize) -> Value {
    let nothing = json!(nothing);
    let mut opened = json!(limits);
    let fields = opened.as_object_mut().expect("an object");
    fields.retain(|name, value| nothing[name] != *value);
    for list in fields.values_mut().filter_map(Value::as_array_mut) {
        list.sort_by_key(Value::to_string);
    }
    opened
}

/// One line that opens more than it should turns this red, whatever the cases say.
#[test]
fn nothing_else_is_open_in_a_token() {
    let limits = token_limits();
    let mut token = opened(&limits, &DeserializationLimits::allow_nothing());
    for block in ["authority", "attenuations"] {
        token.as_object_mut().expect("an object").remove(block);
    }
    assert_eq!(
        token,
        json!({
            "max_token_size": 6144,
            "max_blocks": 4,
            "min_signature_version": 0,
            "allow_sealed_tokens": true,
            "allow_unsealed_tokens": true,
            "allow_attenuations_without_external_signatures": true,
            "allowed_internal_signing_algorithms": ["ed25519"],
        })
    );
    // Facts only.
    assert_eq!(
        opened(&limits.authority, &BlockLimits::allow_nothing()),
        json!({
            "max_block_size": 5120,
            "max_facts": 192,
            "max_symbols_per_block": 192,
            "max_terms_per_predicate": 2,
            "max_name_length": 32,
            "max_string_length": 256,
            "allowed_term_types": ["date", "integer", "string"],
        })
    );
    // Checks only: neither a fact, nor a rule, nor a scope, nor a closure, nor a regular expression.
    assert_eq!(
        opened(&limits.attenuations, &BlockLimits::allow_nothing()),
        json!({
            "max_block_size": 1024,
            "max_checks": 8,
            "max_symbols_per_block": 32,
            "max_queries_per_check": 4,
            "max_predicates_per_body": 4,
            "max_expressions_per_body": 4,
            "max_ops_per_expression": 16,
            "max_terms_per_predicate": 3,
            "max_name_length": 32,
            "max_bytes_length": 32,
            "max_string_length": 1024,
            "max_set_length": 32,
            "max_array_length": 32,
            "allowed_check_kinds": ["all", "one", "reject"],
            "allowed_term_types": ["array", "bool", "bytes", "date", "integer", "set", "string"],
            "allowed_unary_ops": ["negate", "parens"],
            "allowed_binary_ops": [
                "and",
                "contains",
                "equal",
                "greater_or_equal",
                "greater_than",
                "heterogeneous_equal",
                "heterogeneous_not_equal",
                "less_or_equal",
                "less_than",
                "not_equal",
                "or",
                "prefix",
            ],
        })
    );

    let run = run_limits();
    assert_eq!((run.max_facts, run.max_iterations), (512, 4));
    assert_eq!(run.max_steps, 2_000);
    assert_eq!(run.max_time, Duration::from_millis(50));
}

/// A life is as long as the contract says, and 30 seconds more for the clocks.
#[test]
fn a_token_lives_no_longer_than_its_type() {
    let (table, keys) = (Table::read(), Keys::default());
    const MINUTE: u64 = 60;
    for (service, template_name, case, life, code) in [
        (
            Service::Admin,
            "session",
            "operator-to-admin",
            15 * MINUTE,
            "check:lifetime",
        ),
        (
            Service::Http,
            "mandate",
            "mandate-to-lb-03",
            7 * DAY,
            "check:lifetime",
        ),
        (
            Service::Http,
            "service-controller",
            "stale-list-read",
            DAY,
            "check:lifetime",
        ),
        (
            Service::Http,
            "client-mtls",
            "client-writes",
            DAY,
            "check:lifetime",
        ),
        (
            Service::Http,
            "client-bearer",
            "stale-list-read",
            60 * MINUTE,
            "check:bearer",
        ),
        (
            Service::Issuer,
            "account",
            "account-signs-in",
            90 * DAY,
            "check:lifetime",
        ),
    ] {
        let mut built = keys.build(&table, table.case(case));
        if template_name == "client-bearer" {
            built.request.presenter = Presenter::Anyone;
        }
        let now = built.request.now;
        let mut decide = |expires_at: u64| {
            let token = token_of(&sign(&template(template_name), expires_at, 1, keys.first()));
            // An instance takes no whole mandate, and the issuer takes whole tokens only.
            built.token = match service {
                Service::Issuer => token,
                _ => append_source(&token, "check if operation($any);"),
            };
            built.decide(&Policy::of(service))
        };
        let latest = now + life + 30;
        let decided = decide(latest);
        assert!(decided.is_ok(), "{template_name}: {decided:?}");
        assert_eq!(decide(latest + 1), Err(refused(&[code])), "{template_name}");
    }
}

/// A proof of identity is recent for five minutes, the last second included, at an instance as at the
/// issuer. A mandate of 24 hours does without, and not one second more.
#[test]
fn a_proof_of_identity_is_recent_for_five_minutes() {
    let (table, keys) = (Table::read(), Keys::default());
    let too_old = Err(refused(&["check:recent-proof"]));
    for (service, case) in [
        (Service::Http, "privileged-explicit"),
        (Service::Issuer, "mandate-of-seven-days"),
    ] {
        let mut built = keys.build(&table, table.case(case));
        let policy = Policy::of(service);
        // The tokens of the cases were proved one minute before `NOW`.
        built.request.now = NOW + 4 * 60;
        let source = template(&table.tokens[&built.case.token].template);
        let token = sign(&source, built.request.now + 600, 1, keys.first());
        built.token = match service {
            Service::Issuer => token_of(&token),
            _ => append_source(&token_of(&token), "check if operation($any);"),
        };
        assert!(built.decide(&policy).is_ok(), "{case}");
        built.request.now += 1;
        assert_eq!(built.decide(&policy), too_old, "{case}");

        if let Some(grant) = &mut built.request.grant {
            grant.until = built.request.now + DAY;
            assert!(built.decide(&policy).is_ok(), "a mandate of 24 hours");
            built.request.grant.as_mut().expect("a grant").until += 1;
            assert_eq!(built.decide(&policy), too_old, "one second more");
        }
    }
}

/// What the issuer signs ends with the account at the latest, in the same second.
#[test]
fn nothing_outlives_the_account() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Issuer);
    for (case, end) in [
        ("account-signs-in", NOW + 30 * DAY),
        ("mandate-of-seven-days", NOW + 22 * DAY),
    ] {
        let mut built = keys.build(&table, table.case(case));
        let mut decide = |until: u64| {
            built.request.grant.as_mut().expect("a grant").until = until;
            built.decide(&policy)
        };
        assert!(decide(end).is_ok(), "{case}");
        let too_late = Err(refused(&["check:within-account-end"]));
        assert_eq!(decide(end + 1), too_late, "{case}");
    }
}

/// The issuer learns what it signs in two lists, and neither hides that the other is empty.
#[test]
fn a_grant_for_nothing_or_for_nobody() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Issuer);
    let decide = |case: &str, rights: bool, audiences: bool| {
        let mut built = keys.build(&table, table.case(case));
        let grant = built.request.grant.as_mut().expect("a grant");
        if !rights {
            grant.rights.clear();
        }
        if !audiences {
            grant.audiences.clear();
        }
        built.decide(&policy).map(|_| ())
    };
    let no_mandate = Err(refused(&["check:grant-bounds", "no-right:mandate"]));
    for (rights, audiences) in [(false, true), (true, false), (false, false)] {
        assert_eq!(
            decide("mandate-of-seven-days", rights, audiences),
            no_mandate
        );
    }
    // The first operator signs in before the first instance is enrolled.
    assert_eq!(decide("account-signs-in", true, false), Ok(()));
    let no_session = Err(refused(&["no-right:account"]));
    assert_eq!(decide("account-signs-in", false, true), no_session);
}

fn mandate<'a>(keys: &Keys, table: &'a Table) -> Built<'a> {
    let granted = |case: &&Case| {
        case.request.operation == Action::MandateGrant && case.expect == Expect::Allow
    };
    let case = table
        .cases
        .iter()
        .find(granted)
        .expect("a mandate that is granted");
    keys.build(table, case)
}

/// Each evaluation costs up to 2 000 steps, so a request cannot ask for as many as it wants.
#[test]
fn a_request_has_a_bounded_number_of_evaluations() {
    let (table, keys) = (Table::read(), Keys::default());
    let too_many = Err(refused(&["evaluation-too-costly:TooManyRounds"]));
    assert_eq!(MAX_ROUNDS, 192);

    let (mut built, policy) = (mandate(&keys, &table), Policy::of(Service::Issuer));
    let once = built.decide(&policy).expect("granted");
    let grant = built.request.grant.as_mut().expect("a grant");
    grant.audiences = (grant.audiences.iter().cycle())
        .take(5_000)
        .cloned()
        .collect();
    assert_eq!(
        built.decide(&policy).as_ref(),
        Ok(&once),
        "a copy costs nothing"
    );
    let grant = built.request.grant.as_mut().expect("a grant");
    grant.audiences = (0..=MAX_ROUNDS).map(|n| format!("http:lb-{n}")).collect();
    assert_eq!(built.decide(&policy), too_many);

    let policy = Policy::of(Service::Http);
    let mut built = keys.build(&table, table.case("client-writes"));
    let clusters = |n: usize| (0..n).map(|n| format!("shop-{n}")).collect();
    built.request.backend_clusters = clusters(MAX_ROUNDS);
    assert!(built.decide(&policy).is_ok());
    built.request.backend_clusters = clusters(MAX_ROUNDS + 1);
    assert_eq!(built.decide(&policy), too_many);
}

/// The steps of a decision are those of all its evaluations.
#[test]
fn the_steps_are_added() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Http);
    let mut built = keys.build(&table, table.case("client-writes"));
    let mut steps = |clusters: &[&str]| {
        built.request.backend_clusters = clusters.iter().map(ToString::to_string).collect();
        built.decide(&policy).expect("allowed").steps
    };
    let (one, other) = (steps(&["shop-a"]), steps(&["shop-b"]));
    assert!(one > 0);
    assert_eq!(steps(&["shop-a", "shop-b"]), one + other);
}

/// A grant is for the issuer: elsewhere it takes the place of no type and of no backend cluster.
#[test]
fn a_grant_hides_nothing_of_another_operation() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Http);
    let mut built = keys.build(&table, table.case("client-writes"));
    let on = built.request.affects[0];
    built.token = keys.issue_with_right("client-mtls", Action::ConfigDelete, on);
    built.request.operation = Action::ConfigDelete;
    assert!(built.decide(&policy).is_ok());
    built.request.affects.push(ResourceType::Frontend);
    let refusal = Err(refused(&["no-right:frontend"]));
    assert_eq!(built.decide(&policy), refusal);
    built.request.grant = Some(Grant {
        rights: vec![(Action::ConfigDelete, on)],
        audiences: vec!["http:lb-03".to_owned()],
        until: built.request.now + DAY,
        digest: None,
        signed_digest: None,
    });
    assert_eq!(built.decide(&policy), refusal);
}
