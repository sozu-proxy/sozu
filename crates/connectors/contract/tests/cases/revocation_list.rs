//! The list of revoked blocks is itself a token of the issuer: what a service accepts of it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use biscuit_auth::builder::Term;
use sozu_connector_contract::{
    actions::Service,
    biscuit::{
        CLOCK_SKEW, Policy, PrivateKey, RefusedList, RevocationList, RevocationListPolicy, Token,
        Trust, open_revocation_list, reopen_revocation_list,
    },
    types::{Freshness, SignedList},
};

use crate::{
    mutations::mutations,
    refused,
    table::{DAY, Keys, NOW, Table, append_source, sign_list, sign_list_of, template},
};

fn trusting(key: &PrivateKey) -> Trust {
    Trust {
        keys: HashMap::from([(1, key.public())]),
        ..Trust::default()
    }
}

/// What the admin forwards, and what the service has when it receives it.
struct Delivery {
    list: SignedList,
    trust: Trust,
    lb_cluster: &'static str,
    now: u64,
}

fn refused_list(codes: &[&str]) -> RefusedList {
    refused(codes).into()
}

/// A list that a service already has. Only its serial counts.
fn known(serial: u64) -> Option<RevocationList> {
    Some(RevocationList {
        serial,
        issued_at: NOW - 60,
        expires_at: NOW - 60 + DAY,
        revoked: HashSet::new(),
    })
}

impl Delivery {
    fn new(key: &PrivateKey, list: Vec<u8>) -> Self {
        Self {
            list: list.into(),
            trust: trusting(key),
            lb_cluster: "jardin",
            now: NOW,
        }
    }

    fn knowing(mut self, serial: u64) -> Self {
        self.trust.revocation_list = known(serial);
        self
    }

    fn open_with(&self, policy: &RevocationListPolicy) -> Result<RevocationList, RefusedList> {
        let Self {
            list,
            trust,
            lb_cluster,
            now,
        } = self;
        open_revocation_list(list, trust, policy, lb_cluster, *now)
    }

    fn open(&self) -> Result<RevocationList, RefusedList> {
        self.open_with(&RevocationListPolicy::new())
    }
}

/// The deliveries that are refused, with their codes.
fn refused_deliveries(key: &PrivateKey) -> Vec<(Delivery, &'static [&'static str])> {
    let list = sign_list([vec![1; 64]], 17, NOW, key);
    let delivery = || Delivery::new(key, list.clone());
    let params = || {
        [
            ("issued_at", Term::Date(NOW)),
            ("expires_at", Term::Date(NOW + DAY)),
            ("serial", Term::Integer(17)),
            ("revoked", Term::Set([Term::Bytes(vec![1; 64])].into())),
        ]
    };
    let signed_as = |from: &str, to: &str| {
        let source = template("revocation-list");
        assert!(source.contains(from), "{from}");
        sign_list_of(&source.replace(from, to), params(), key)
    };
    vec![
        (delivery().knowing(18), &["check:rollback"]),
        (
            Delivery {
                now: NOW + DAY,
                ..delivery().knowing(18)
            },
            &["check:expired", "check:rollback"],
        ),
        (
            Delivery {
                now: NOW + DAY,
                ..delivery()
            },
            &["check:expired"],
        ),
        (
            Delivery {
                lb_cluster: "verger",
                ..delivery()
            },
            &["check:lb-cluster"],
        ),
        (
            Delivery {
                now: NOW - CLOCK_SKEW - 1,
                ..delivery()
            },
            &["check:issued-at"],
        ),
        (
            Delivery::new(key, signed_as("schema(1)", "schema(2)")),
            &["check:schema"],
        ),
        (
            Delivery::new(key, signed_as("\"revocation_list\"", "\"session\"")),
            &["check:not-a-list"],
        ),
        (
            Delivery::new(
                key,
                sign_list_of(
                    &template("revocation-list").replace("revoked({revoked});", ""),
                    params().into_iter().filter(|(name, _)| *name != "revoked"),
                    key,
                ),
            ),
            &["no-right:list"],
        ),
    ]
}

#[test]
fn a_list_is_opened_once_and_never_goes_back() {
    let key = PrivateKey::new();
    let ids: HashSet<_> = [vec![1; 64], vec![2; 64]].into();
    let mut delivery = Delivery::new(&key, sign_list(ids.clone(), 17, NOW, &key)).knowing(17);
    let expected = RevocationList {
        serial: 17,
        issued_at: NOW,
        expires_at: NOW + DAY,
        revoked: ids,
    };
    assert_eq!(delivery.open().as_ref(), Ok(&expected));
    // Dated by a clock that is ahead: 30 seconds are tolerated.
    delivery.now = NOW - CLOCK_SKEW;
    assert_eq!(delivery.open().as_ref(), Ok(&expected));

    for (delivery, codes) in refused_deliveries(&key) {
        let refusal = delivery.open().expect_err("refused");
        assert_eq!(refusal, refused_list(codes));
        // The only refusal to which the contract gives a status.
        assert_eq!(refusal.is_rollback(), codes.contains(&"check:rollback"));
    }
    // No list goes past a serial that none can have.
    let delivery = Delivery::new(&key, sign_list([], 17, NOW, &key)).knowing(u64::MAX);
    assert_eq!(delivery.open(), Err(refused_list(&["check:rollback"])));

    let forger = PrivateKey::new();
    let forged = Delivery::new(&key, sign_list([], 99, NOW, &forger));
    assert_eq!(forged.open(), Err(refused_list(&["signature"])));

    // A list is one block: a check that somebody adds would only make it expire sooner.
    let list = Token::from(sign_list([], 17, NOW, &key));
    let longer = append_source(&list, "check if true;");
    assert_eq!(
        Delivery::new(&key, longer.as_bytes().to_vec()).open(),
        Err(refused_list(&["token-limit:TooManyBlocks"]))
    );
}

/// TO SEE THIS RED: in `reopen_revocation_list`, keep every statement, or none.
#[test]
fn a_list_that_has_ended_is_opened_again_and_allows_nothing() {
    let key = PrivateKey::new();
    let reopen = |delivery: &Delivery| {
        let policy = RevocationListPolicy::new();
        let Delivery {
            list,
            trust,
            lb_cluster,
            now,
        } = delivery;
        reopen_revocation_list(list, trust, &policy, lb_cluster, *now)
    };
    for (delivery, codes) in refused_deliveries(&key) {
        let others: Vec<_> = (codes.iter().copied())
            .filter(|code| *code != "check:expired")
            .collect();
        match others.as_slice() {
            [] => {
                let list = reopen(&delivery).expect("the same list");
                assert_eq!(list.freshness(delivery.now), None);
                assert!(list.revoked.contains(&vec![1; 64]));
            }
            others => assert_eq!(reopen(&delivery), Err(refused_list(others))),
        }
    }
}

/// The gate of the policies of the services, for this one.
#[test]
fn every_statement_of_the_list_is_held() {
    let key = PrivateKey::new();
    let policy = RevocationListPolicy::new();
    let refused = refused_deliveries(&key);
    let accepted = Delivery::new(&key, sign_list([vec![1; 64]], 17, NOW, &key));
    let mut held = BTreeMap::<String, usize>::new();
    for (index, statement) in policy.statements.iter().enumerate() {
        for (name, mutated) in mutations(statement) {
            let mut policy = policy.clone();
            match mutated {
                Some(mutated) => policy.statements[index] = mutated,
                None => drop(policy.statements.remove(index)),
            }
            let red = (refused.iter())
                .filter(|(delivery, codes)| delivery.open_with(&policy) != Err(refused_list(codes)))
                .count();
            let red = red + usize::from(accepted.open_with(&policy).is_err());
            held.insert(name, red);
        }
    }
    println!("{held:#?}");
    assert!(held.len() >= policy.statements.len());
    let unheld: BTreeSet<_> = held.iter().filter(|(_, red)| **red == 0).collect();
    assert!(unheld.is_empty(), "no delivery turns red: {unheld:?}");
}

#[test]
fn a_list_gets_stale_then_expires() {
    let key = PrivateKey::new();
    let list = Delivery::new(&key, sign_list([], 1, NOW, &key));
    let list = list.open().expect("a list");
    for (age, freshness) in [
        (0, Some(Freshness::Fresh)),
        (600, Some(Freshness::Fresh)),
        (601, Some(Freshness::Stale)),
        (DAY - 1, Some(Freshness::Stale)),
        (DAY, None),
    ] {
        assert_eq!(list.freshness(NOW + age), freshness, "{age} s");
    }

    // A day is the most, even when the issuer gave the list a month.
    let params = [
        ("issued_at", Term::Date(NOW)),
        ("expires_at", Term::Date(NOW + 30 * DAY)),
        ("serial", Term::Integer(1)),
        ("revoked", Term::Set([].into())),
    ];
    let long = sign_list_of(&template("revocation-list"), params, &key);
    let long = Delivery::new(&key, long).open().expect("a list");
    assert_eq!(long.freshness(NOW + DAY), Some(Freshness::Stale));
    assert_eq!(long.freshness(NOW + DAY + 1), None);

    // A service that only has an expired list reads no more than one that has none.
    let (keys, table) = (Keys::default(), Table::read());
    let mut built = keys.build(&table, table.case("stale-list-read"));
    let policy = Policy::of(Service::Http);
    assert!(built.decide(&policy).is_ok());
    let held = built.trust.revocation_list.as_mut().expect("a stale list");
    held.issued_at = built.request.now - DAY;
    held.expires_at = built.request.now;
    assert_eq!(
        built.decide(&policy),
        Err(refused(&["check:revocation-list"]))
    );
}

/// Its size at the limit of the schema: 4096 blocks revoked at once.
#[test]
fn a_full_list_fits() {
    let key = PrivateKey::new();
    let list_of = |n: u32| {
        let ids = (0..n).map(|i| i.to_be_bytes().repeat(16));
        sign_list(ids, 1, NOW, &key)
    };
    let full = list_of(4096);
    println!("list of 4096 blocks: {} bytes", full.len());
    let opened = Delivery::new(&key, full).open().expect("a list");
    assert_eq!(opened.revoked.len(), 4096);
    assert_eq!(
        Delivery::new(&key, list_of(4097)).open(),
        Err(refused_list(&["token-limit:block-0:SetTooLong"]))
    );
}

/// A token is not a list, and a list is not a token.
#[test]
fn a_list_and_a_token_do_not_stand_for_each_other() {
    let (keys, table) = (Keys::default(), Table::read());
    let mut built = keys.build(&table, table.case("no-list-bootstrap"));
    let token = keys.issue(&table.tokens["service-lb-03"]);
    assert_eq!(
        Delivery::new(keys.first(), token.as_bytes().to_vec()).open(),
        Err(refused_list(&[
            "check:issued-at",
            "check:not-a-list",
            "check:rollback",
            "no-right:list"
        ]))
    );

    built.token = Token::from(sign_list([], 1, NOW, keys.first()));
    assert_eq!(
        built.decide(&Policy::of(Service::Http)),
        Err(refused(&["token-limit:block-0:TermTypeNotAllowed"]))
    );
}

/// A list that revokes less than its author thinks is worse than none.
#[test]
fn a_list_that_names_no_block_is_refused() {
    let key = PrivateKey::new();
    let with = |serial: i64, revoked: Term| {
        let params = [
            ("issued_at", Term::Date(NOW)),
            ("expires_at", Term::Date(NOW + DAY)),
            ("serial", Term::Integer(serial)),
            ("revoked", revoked),
        ];
        let list = sign_list_of(&template("revocation-list"), params, &key);
        Delivery::new(&key, list).open()
    };
    assert!(with(1, Term::Set([].into())).is_ok());
    for (serial, revoked) in [
        (1, Term::Set([Term::Str("0101".to_owned())].into())),
        (1, Term::Str("0101".to_owned())),
    ] {
        assert_eq!(with(serial, revoked), Err(refused_list(&["malformed"])));
    }
    assert_eq!(
        with(-1, Term::Set([].into())),
        Err(refused_list(&["check:rollback"]))
    );

    // Two of them in one: which is the right one?
    let two = template("revocation-list") + "\nrevoked({other});";
    let list = sign_list_of(
        &two,
        [
            ("issued_at", Term::Date(NOW)),
            ("expires_at", Term::Date(NOW + DAY)),
            ("serial", Term::Integer(1)),
            ("revoked", Term::Set([Term::Bytes(vec![1; 64])].into())),
            ("other", Term::Set([].into())),
        ],
        &key,
    );
    assert_eq!(
        Delivery::new(&key, list).open(),
        Err(refused_list(&["malformed"]))
    );
}
