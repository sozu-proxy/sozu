//! The numbers of the contract, written a second time, and what happens at each side of them.

use std::time::Duration;

use biscuit_auth::{BlockLimits, DeserializationLimits};
use serde::Serialize;
use serde_json::{Value, json};
use sozu_connector_contract::{
    actions::{Action, ResourceType, Service, account_operations},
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
            "max_string_length": 1024,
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
    assert_eq!(run.max_time, Duration::from_millis(500));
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

/// A proof of identity is recent for five minutes, the last second included, and is not made later than
/// now, give or take the clocks. Each privileged action asks for one, and so does a mandate of more
/// than 24 hours.
#[test]
fn a_proof_of_identity_is_recent_for_five_minutes() {
    let (table, keys) = (Table::read(), Keys::default());
    let refusal = Err(refused(&["check:recent-proof"]));
    // The tokens of the cases were proved one minute before `NOW`.
    let proved = NOW - 60;
    let both_sides = |built: &mut Built<'_>, policy: &Policy, what: &str| {
        for (at, is_recent) in [
            (proved - 31, false),
            (proved - 30, true),
            (proved + 5 * 60, true),
            (proved + 5 * 60 + 1, false),
        ] {
            built.request.now = at;
            let decided = built.decide(policy);
            if is_recent {
                assert!(decided.is_ok(), "{what} at {at}: {decided:?}");
            } else {
                assert_eq!(decided, refusal, "{what} at {at}");
            }
        }
    };

    let privileged = Service::Http.actions().iter().filter(|a| a.is_privileged());
    let mut actions = 0;
    for action in privileged {
        let mut built = keys.build(&table, table.case("privileged-explicit"));
        let on = built.request.affects[0];
        let token = keys.issue_with_right("session-operations", *action, on);
        built.token = append_source(&token, "check if operation($any);");
        built.request.operation = *action;
        built.request.privileged_actions = vec![*action];
        both_sides(&mut built, &Policy::of(Service::Http), action.as_str());
        actions += 1;
    }
    assert_eq!(actions, 5);

    let policy = Policy::of(Service::Issuer);
    let mut built = keys.build(&table, table.case("mandate-of-seven-days"));
    built.token = token_of(&sign(&template("session"), NOW + 600, 1, keys.first()));
    both_sides(&mut built, &policy, "a mandate of seven days");
    // At the last instant, the proof is too old: 24 hours do without, and not one second more.
    let day = built.request.now + DAY;
    for (until, expected) in [(day, None), (day + 1, Some(&refusal))] {
        built.request.grant.as_mut().expect("a grant").until = until;
        let decided = built.decide(&policy);
        match expected {
            None => assert!(decided.is_ok(), "{decided:?}"),
            Some(refusal) => assert_eq!(&decided, refusal),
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

/// A limit to some backend clusters makes the token longer. The session of an operator has the most
/// facts besides: one for each operation, and one for each instance.
#[test]
fn a_token_is_kept_to_as_many_backend_clusters_as_the_readme_says() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Issuer);
    let rights: String = (account_operations().iter())
        .map(|(action, on)| format!("right(\"{action}\", \"{on}\");\n"))
        .collect();
    let grant = |members: usize, clusters: &[String]| {
        let mut built = keys.build(&table, table.case("grant-a-mandate"));
        let session = template("session");
        let bare = (session.lines())
            .filter(|line| !line.starts_with("right(") && !line.starts_with("audience(\"http:"));
        let source: String = (bare.map(|line| format!("{line}\n")))
            .chain([rights.clone()])
            .chain((1..=members).map(|n| format!("audience(\"http:lb-{n:02}\");\n")))
            .chain((clusters.iter()).map(|id| format!("only_backend_cluster(\"{id}\");\n")))
            .collect();
        built.token = token_of(&sign(&source, NOW + 900, 1, keys.first()));
        built.request.backend_clusters = clusters.to_vec();
        built.decide(&policy).map(|_| ())
    };
    let named = |n: usize, length: usize| -> Vec<String> {
        (0..n).map(|n| format!("{n:0>length$}")).collect()
    };
    for (members, length, fits) in [(3, 36, 70), (3, 24, 95), (64, 36, 40), (64, 24, 55)] {
        let (most, beyond) = (named(fits, length), named(2 * fits, length));
        assert_eq!(grant(members, &most), Ok(()), "{members} {length}");
        // The token is refused as a shape, before anything is evaluated.
        let refusal = grant(members, &beyond).expect_err("too long");
        assert!(refusal.0[0].starts_with("token-limit:"), "{refusal}");
    }
    // An identifier has 256 characters at most, and each of them has 4 bytes at most.
    assert_eq!(grant(3, &["🦀".repeat(256)]), Ok(()));
}
