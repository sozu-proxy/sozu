//! Plays `tests/fixtures/cases.json`, then shows that a case holds each statement of the policies.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    num::NonZeroUsize,
    thread,
};

use biscuit_auth::{
    Algorithm, Biscuit, UnverifiedBiscuit,
    builder::{BlockBuilder, Check, CheckKind, Predicate, Rule, Term},
};
use data_encoding::{BASE64URL, BASE64URL_NOPAD, HEXLOWER};
use sozu_connector_contract::{
    actions::{Action, ResourceType, Service},
    biscuit::{Policy, PrivateKey, Refusal, Statement, Token, Verified},
};

use crate::{
    mutations::mutations,
    table::{Built, Expect, Keys, NOW, Table, append, append_source, block_ids, sign, template},
};

mod attenuations;
mod bounds;
mod mutations;
mod reception;
mod reductions;
mod revocation_list;
mod table;

fn refused(codes: &[&str]) -> Refusal {
    Refusal(codes.iter().map(|code| (*code).to_owned()).collect())
}

fn policies() -> BTreeMap<Service, Policy> {
    (Service::ALL.iter())
        .map(|service| (*service, Policy::of(*service)))
        .collect()
}

fn build<'a>(table: &'a Table, keys: &Keys) -> Vec<Built<'a>> {
    (table.cases.iter())
        .map(|case| keys.build(table, case))
        .collect()
}

#[test]
fn every_case_gets_its_decision() {
    let (table, policies) = (Table::read(), policies());
    let (mut ids, mut wrong, mut allowed) = (HashSet::new(), Vec::new(), 0);
    for built in build(&table, &Keys::default()) {
        let case = built.case;
        assert!(ids.insert(&case.id), "{}: two cases of this name", case.id);
        let policy = &policies[&case.service().0];
        let verified = built.verify();
        let decided = built.decide_once_verified(&verified, policy);
        match &decided {
            Ok(decision) => {
                allowed += 1;
                let subject = verified.as_ref().map(|token| &token.identity().subject);
                println!(
                    "allowed  {:<36} {} by `{}`, {} steps",
                    case.id,
                    subject.expect("verified"),
                    decision.policy,
                    decision.steps
                );
            }
            Err(refusal) => println!("refused  {:<36} {refusal}", case.id),
        }
        let mismatch = built.mismatch(decided.clone());
        wrong.extend(mismatch.map(|why| format!("{} ({}): {why}", case.id, case.title)));

        // What a log can hold: neither the token, nor a signature, nor a value of an attenuation.
        let logged = format!(
            "{decided:?} {verified:?} {:?} {:?}",
            built.token, built.trust
        );
        assert!(logged.contains("[masked]"));
        assert!(!logged.contains(&built.token.to_base64()), "{}", case.id);
        for signature in block_ids(&built.token) {
            let as_list = format!("{signature:?}");
            assert!(
                !logged.contains(&HEXLOWER.encode(&signature)),
                "{}",
                case.id
            );
            assert!(!logged.contains(&as_list), "{}", case.id);
        }
        assert!(!logged.contains("check if"), "{}: Datalog", case.id);
    }
    println!(
        "{} cases: {allowed} allowed, {} refused",
        ids.len(),
        ids.len() - allowed
    );
    assert!(wrong.is_empty(), "\n{}\n", wrong.join("\n"));
}

/// Each action of the closed lists is granted by its right and by nothing else.
#[test]
fn every_action_needs_its_right() {
    let (keys, table) = (Keys::default(), Table::read());
    let mut actions = 0;
    for (service, policy) in policies() {
        for (action, built) in action_cases(service, &keys, &table) {
            let with = built.decide(&policy);
            assert!(with.is_ok(), "{service} {action}: {with:?}");

            let (template, affects) = (
                &table.tokens[&built.case.token].template,
                built.request.affects[0],
            );
            for (other_action, other_type) in [
                (other(action, Action::ALL), affects),
                (action, other(affects, ResourceType::ALL)),
            ] {
                let without = Built {
                    token: keys.issue_with_right(template, other_action, other_type),
                    trust: built.trust.clone(),
                    request: built.request.clone(),
                    limits: built.limits.clone(),
                    case: built.case,
                };
                assert_eq!(
                    without.decide(&policy),
                    Err(Refusal(vec![format!("no-right:{affects}")])),
                    "{service} {action} with {other_action} on {other_type}"
                );
            }
            actions += 1;
        }
    }
    println!("{actions} actions, each allowed with its right and refused without it");
    let listed: usize = (Service::ALL.iter())
        .map(|service| service.actions().len())
        .sum();
    assert_eq!(
        actions,
        listed - 4,
        "all but `mandate:grant`, twice, `observation:publish` and `account:prove`"
    );
}

fn other<T: Copy + PartialEq>(one: T, all: &[T]) -> T {
    *(all.iter().find(|other| **other != one)).expect("two of them")
}

/// Removes each statement, each branch and each term, and counts the cases that turn red.
#[test]
fn every_statement_is_held_by_a_case() {
    type Once<'a> = (Built<'a>, Result<Verified, Refusal>);
    let (table, policies, keys) = (Table::read(), policies(), Keys::default());
    let mut cases = BTreeMap::<Service, Vec<Once>>::new();
    for built in build(&table, &keys) {
        let (service, verified) = (built.case.service().0, built.verify());
        let decided = built.decide_once_verified(&verified, &policies[&service]);
        // A case that is already red proves nothing about a mutation.
        if built.mismatch(decided).is_none() {
            cases.entry(service).or_default().push((built, verified));
        }
    }
    let of_actions: BTreeMap<Service, Vec<(Action, Once)>> = (Service::ALL.iter())
        .map(|service| {
            let built = action_cases(*service, &keys, &table).into_iter();
            let once = built.map(|(action, built)| {
                let verified = built.verify();
                (action, (built, verified))
            });
            (*service, once.collect())
        })
        .collect();
    let mut mutants = Vec::new();
    for (service, policy) in &policies {
        for (index, statement) in policy.statements.iter().enumerate() {
            for (name, mutation) in mutations(statement) {
                let mut mutated = policy.clone();
                match mutation {
                    Some(mutation) => mutated.statements[index] = mutation,
                    None => drop(mutated.statements.remove(index)),
                }
                mutants.push((*service, statement, name, mutated));
            }
        }
    }
    let turned_red = |service: &Service, statement: &Statement, mutated: &Policy| {
        let red = (cases[service].iter())
            .filter(|(built, verified)| {
                let decided = built.decide_once_verified(verified, mutated);
                built.mismatch(decided).is_some()
            })
            .map(|(built, _)| built.case.id.clone());
        let of_actions = (of_actions[service].iter())
            .filter(|_| statement.source.starts_with("action("))
            .filter(|(_, (built, verified))| built.decide_once_verified(verified, mutated).is_err())
            .map(|(action, _)| format!("action {action}"));
        red.chain(of_actions).collect::<Vec<_>>()
    };

    // Thousands of evaluations without optimisation.
    let threads = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let mut held = BTreeMap::<(&str, &str), BTreeSet<String>>::new();
    thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|first| {
                let (mutants, turned_red) = (&mutants, &turned_red);
                scope.spawn(move || {
                    (mutants.iter().skip(first).step_by(threads))
                        .map(|(service, statement, name, mutated)| {
                            let red = turned_red(service, statement, mutated);
                            ((statement.file.as_str(), name.as_str()), red)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        // common.datalog is in three policies: one of them is enough to hold a statement of it.
        for (mutant, red) in workers
            .into_iter()
            .flat_map(|w| w.join().expect("no panic"))
        {
            held.entry(mutant).or_default().extend(red);
        }
    });
    for ((file, name), red) in &held {
        let first: Vec<_> = red.iter().take(3).map(String::as_str).collect();
        println!(
            "{file:<16} {name:<74} {:>2} red: {}",
            red.len(),
            first.join(", ")
        );
    }
    let unheld: Vec<_> = held.iter().filter(|(_, red)| red.is_empty()).collect();
    println!(
        "{} mutations, {} without a red case",
        held.len(),
        unheld.len()
    );
    assert!(unheld.is_empty(), "without a red case: {unheld:?}");
}

/// One accepted request per action of a service, with a token that holds one right.
fn action_cases<'a>(service: Service, keys: &Keys, table: &'a Table) -> Vec<(Action, Built<'a>)> {
    let model = match service {
        Service::Http => "client-writes",
        Service::Admin => "operator-to-admin",
        Service::Issuer => "revoke-a-mandate",
    };
    let case = table.case(model);
    (service.actions().iter())
        // These three have policies of their own, and cases in `cases.json`.
        .filter(|action| {
            !matches!(
                action,
                Action::ObservationPublish | Action::MandateGrant | Action::AccountProve
            )
        })
        .map(|action| {
            let mut built = keys.build(table, case);
            let on = ResourceType::Limit;
            built.request.operation = *action;
            built.request.affects = vec![on];
            built.request.privileged_actions = vec![*action];
            let template = &table.tokens[&case.token].template;
            built.token = keys.issue_with_right(template, *action, on);
            (*action, built)
        })
        .collect()
}

/// No policy that allows, no permission: the services rely on this default of the library.
#[test]
fn nothing_is_allowed_by_default() {
    let (table, keys) = (Table::read(), Keys::default());
    let case = table.case("operator-to-admin");
    assert_eq!(case.expect, Expect::Allow);
    let mut built = keys.build(&table, case);
    let mut policy = Policy::of(Service::Admin);
    assert!(built.decide(&policy).is_ok());
    policy.statements.retain(|statement| !statement.is_policy());
    assert_eq!(
        built.decide(&policy),
        Err(refused(&["no-right:desired-revision"]))
    );

    // Nor is a request that touches nothing.
    built.request.affects.clear();
    let policy = Policy::of(Service::Admin);
    assert_eq!(built.decide(&policy), Err(refused(&["nothing-to-decide"])));
}

/// Any implementation of Biscuit since 3.0 reads our tokens, so any client can narrow them.
#[test]
fn the_templates_stay_in_the_first_version_of_the_language() {
    let (table, keys) = (Table::read(), Keys::default());
    let accepted = (table.cases.iter()).filter(|case| case.expect == Expect::Allow);
    for built in accepted.map(|case| keys.build(&table, case)) {
        let token = UnverifiedBiscuit::from(built.token.as_bytes()).expect("token");
        for block in 0..token.block_count() {
            let version = token.block_version(block);
            assert_eq!(version, Ok(3), "{} block {block}", built.case.id);
        }
    }
}

/// A root key in an HSM that only knows P-256 changes the key of the services, nothing else.
#[test]
fn a_p256_root_key_changes_nothing_else() {
    let (table, keys) = (Table::read(), Keys::default());
    let mut built = keys.build(&table, table.case("operator-to-admin"));
    let root = PrivateKey::new_with_algorithm(Algorithm::Secp256r1);
    let token = sign(&template("session"), NOW + 900, 3, &root);
    built.token = Token::from(token.to_vec().expect("a token"));
    built.trust.keys.insert(3, root.public());
    assert!(built.decide(&Policy::of(Service::Admin)).is_ok());
    let verified = built.verify().expect("verified");
    assert_eq!(verified.identity().subject, "user:alice");
    assert_eq!(verified.identity().root_key, 3);

    // Such a signature has two forms. To revoke one revokes the other, and the code is the same.
    let forms = block_ids(&built.token);
    assert_eq!(forms.len(), 2);
    for form in forms {
        let list = built.trust.revocation_list.as_mut().expect("a list");
        list.revoked = HashSet::from([form]);
        assert_eq!(built.verify().err(), Some(refused(&["revoked:block-0"])));
    }
}

/// A block signed by a third party has no use in version 1, so it is refused as a shape.
#[test]
fn a_third_party_block_is_refused() {
    let (table, keys) = (Table::read(), Keys::default());
    let mut built = keys.build(&table, table.case("client-writes"));
    let policy = Policy::of(Service::Http);
    assert!(built.decide(&policy).is_ok());

    let token = Biscuit::from(built.token.as_bytes(), keys.first().public()).expect("a token");
    let stranger = PrivateKey::new();
    let block = BlockBuilder::new().code("check if true;").expect("a block");
    let request = token.third_party_request().expect("a request");
    let block = request.create_block(&stranger, block).expect("a block");
    let token = token.append_third_party(stranger.public(), block);
    built.token = Token::from(token.and_then(|token| token.to_vec()).expect("a token"));
    assert_eq!(
        built.decide(&policy),
        Err(refused(&[
            "token-limit:block-1:AttenuationsWithExternalSignaturesNotAllowed"
        ]))
    );
}

/// A holder chooses the names of the facts in its checks. None of them may reach a log.
#[test]
fn a_refusal_repeats_nothing_that_a_holder_wrote() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Http);
    let mut built = keys.build(&table, table.case("client-writes"));
    let token = built.token.clone();
    for (name, code) in [
        ("time", "attenuation:block-1:time"),
        ("secret", "attenuation:block-1:other"),
        ("time\nWARN forged", "attenuation:block-1:other"),
        ("check:audience", "attenuation:block-1:other"),
        ("right", "attenuation:block-1:other"),
    ] {
        let body = Predicate::new(name.to_owned(), [Term::Str("no one".to_owned())]);
        let head = Predicate::new("query".to_owned(), Vec::<Term>::new());
        let check = Check {
            queries: vec![Rule::new(head, vec![body], vec![], vec![])],
            kind: CheckKind::One,
        };
        let block = BlockBuilder::new().check(check).expect("a block");
        built.token = append(&token, block);
        assert_eq!(built.decide(&policy), Err(refused(&[code])), "{name:?}");
    }

    for (source, code) in [
        ("check if 1 > 2;", "attenuation:block-1:other"),
        (
            "check all operation($a), $a === \"x\";",
            "attenuation:block-1:operation",
        ),
        ("reject if operation($a);", "attenuation:block-1:operation"),
        // The comparison of a date with a string is an error of the library, which displays it.
        ("check if time($t), $t < \"secret\";", "evaluation-failed"),
    ] {
        built.token = append_source(&token, source);
        assert_eq!(built.decide(&policy), Err(refused(&[code])), "{source}");
    }
}

#[test]
fn a_token_travels_in_base64url() {
    let (table, keys) = (Table::read(), Keys::default());
    let token = keys.issue(&table.tokens["session-alice"]);
    let bare = BASE64URL_NOPAD.encode(token.as_bytes());
    assert_eq!(token.to_base64(), bare);
    assert_eq!(Token::from_base64(&bare).as_ref(), Ok(&token));
    let padded = BASE64URL.encode(token.as_bytes());
    assert_eq!(Token::from_base64(&padded).as_ref(), Ok(&token));
    for wrong in ["+/+/", "a b", "AAAAA", "AA=", "é"] {
        let refused = Token::from_base64(wrong).expect_err("not base64url");
        assert!(!format!("{refused} {refused:?}").contains(wrong), "{wrong}");
    }
}

/// Any byte may come from the network.
#[test]
fn bytes_that_are_no_token_are_refused() {
    let (table, keys) = (Table::read(), Keys::default());
    let mut built = keys.build(&table, table.case("client-writes"));
    let policy = Policy::of(Service::Http);
    let token = built.token.as_bytes().to_vec();
    // The error of the library says what it read, so it stays out of the code.
    for noise in [vec![], vec![7; 40]] {
        built.token = Token::from(noise);
        assert_eq!(built.decide(&policy), Err(refused(&["malformed"])));
    }
    for length in 0..token.len() {
        built.token = Token::from(token[..length].to_vec());
        assert!(built.decide(&policy).is_err(), "{length} bytes");
    }
    for index in 0..token.len() {
        let mut changed = token.clone();
        changed[index] ^= 1;
        built.token = Token::from(changed);
        let decided = built.decide(&policy);
        assert!(decided.is_err(), "byte {index} changed: {decided:?}");
    }
}

/// The two lists of names never meet: a fact of the issuer cannot pass for one of the service.
#[test]
fn authority_and_ambient_names_are_disjoint() {
    let table = Table::read();
    let authority: BTreeSet<String> = (table.tokens.values())
        .flat_map(|spec| {
            let facts = template(&spec.template);
            let names = facts.lines().filter(|line| !line.starts_with("//"));
            names
                .filter_map(|line| Some(line.split_once('(')?.0.to_owned()))
                .collect::<Vec<_>>()
        })
        .collect();
    let ambient = BTreeSet::from(
        [
            "service_audience",
            "service_lb_cluster",
            "time",
            "latest_expiry",
            "presenter",
            "operation",
            "resource",
            "affects",
            "backend_cluster",
            "named_backend_clusters",
            "backend_cluster_limits",
            "without_backend_cluster",
            "attenuation_blocks",
            "request_revision",
            "idempotency_key",
            "request_digest",
            "revocation_list",
            "privileged_action",
            "granted_right",
            "granted_audience",
            "granted_digest",
            "granted_until",
            "signed_digest",
            "long_grant",
            "recent_proof",
            "latest_proof",
            "grantable",
            "action",
            "accepted_type",
        ]
        .map(str::to_owned),
    );
    assert!(authority.contains("right"));
    assert_eq!(authority.intersection(&ambient).next(), None);

    // Every name that a policy uses is on one of the lists, so a typo does not stay a check that
    // nothing satisfies, or an `or` that nothing takes.
    let used: BTreeSet<String> = (policies().values())
        .flat_map(|policy| policy.statements.iter().flat_map(predicates))
        .collect();
    let known: BTreeSet<String> = authority.union(&ambient).cloned().collect();
    let unknown: Vec<_> = used.difference(&known).collect();
    assert!(unknown.is_empty(), "{unknown:?}");
}

/// The names before a `(`, except those of methods.
fn predicates(statement: &Statement) -> Vec<String> {
    let before = statement.source.split('(');
    let count = before.clone().count();
    before
        .take(count - 1)
        .filter_map(|before| {
            let name = before.rsplit(|c: char| !c.is_alphanumeric() && c != '_' && c != '.');
            name.map(str::to_owned).next()
        })
        .filter(|name| !name.is_empty() && !name.starts_with('.') && !name.contains('.'))
        .collect()
}
