//! The block that the holder of a client token adds to keep it to less. Each thing that it says
//! refuses a request that differs by this thing only, and the holder reads back what it wrote.

use std::collections::BTreeSet;

use biscuit_auth::builder::{BlockBuilder, Op, Term};
use sozu_connector_contract::{
    actions::{Action, HTTP_ROUTES, Operation, ResourceType, Service},
    biscuit::{NotAttenuated, Policy, PrivateKey, Refusal, Token, verify},
    reduction::{Claims, NotReduced, Reduction, claims, reduce},
};

use crate::{
    refused,
    table::{
        Built, DAY, Keys, NOW, Table, append, append_source, sign, template, token_of, unverified,
    },
};

const UNTIL: u64 = NOW + 60;

fn names(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn only_the_audience() -> Reduction {
    Reduction {
        audiences: Some(names(&["http:lb-03"])),
        ..Reduction::default()
    }
}

fn only_the_operations() -> Reduction {
    Reduction {
        operations: Some(BTreeSet::from([
            (Action::ConfigApply, ResourceType::Backend),
            (Action::LifecycleManage, ResourceType::Instance),
        ])),
        ..Reduction::default()
    }
}

fn only_clusters(clusters: &[&str]) -> Reduction {
    Reduction {
        backend_clusters: Some(names(clusters)),
        ..Reduction::default()
    }
}

fn only_the_clusters() -> Reduction {
    only_clusters(&["shop-web", "shop-api"])
}

fn only_until(until: u64) -> Reduction {
    Reduction {
        until: Some(until),
        ..Reduction::default()
    }
}

fn all_of_them() -> Reduction {
    Reduction {
        audiences: only_the_audience().audiences,
        operations: only_the_operations().operations,
        backend_clusters: only_the_clusters().backend_clusters,
        until: Some(UNTIL),
    }
}

fn reduced(token: &Token, reduction: &Reduction) -> Token {
    reduce(token, reduction, &PrivateKey::new()).expect("reduced")
}

/// A client that holds every operation used here, on two instances.
fn client(keys: &Keys) -> Token {
    let more = "audience(\"http:lb-02\");\nright(\"config:delete\", \"backend\");\n";
    token_of(&sign(
        &format!("{}{more}", template("client-mtls")),
        NOW + 600,
        1,
        keys.first(),
    ))
}

/// A write that [`all_of_them`] allows.
fn write<'a>(keys: &Keys, table: &'a Table) -> Built<'a> {
    let mut built = keys.build(table, table.case("client-writes"));
    built.token = client(keys);
    built.request.backend_clusters = vec!["shop-web".to_owned()];
    built
}

/// What a refusal calls the difference, and the difference.
type Difference = (&'static str, fn(&mut Built));

const AUDIENCE: Difference = ("service_audience", |built| {
    built.request.service_name = "lb-02".to_owned();
});
const ACTION: Difference = ("right_due", |built| {
    built.request.operation = Action::ConfigDelete;
});
/// Both the action and the type are in the reduction, each with another.
const TYPE: Difference = ("right_due", |built| {
    built.request.affects = vec![ResourceType::Frontend];
});
const ONE_TYPE_OF_TWO: Difference = ("right_due", |built| {
    built.request.affects.push(ResourceType::Frontend);
});
const CLUSTER: Difference = ("backend_cluster", |built| {
    built.request.backend_clusters = vec!["blog".to_owned()];
});
const ONE_CLUSTER_OF_TWO: Difference = ("backend_cluster", |built| {
    built.request.backend_clusters.push("blog".to_owned());
});
const NO_CLUSTER: Difference = ("backend_cluster", |built| {
    built.request.backend_clusters.clear();
});
const TIME: Difference = ("time", |built| built.request.now = UNTIL);

const DIFFERENCES: [Difference; 8] = [
    AUDIENCE,
    ACTION,
    TYPE,
    ONE_TYPE_OF_TWO,
    CLUSTER,
    ONE_CLUSTER_OF_TWO,
    NO_CLUSTER,
    TIME,
];

/// What it says is held, what it does not say stays as it was, and both for every request.
#[test]
fn a_reduction_takes_what_it_says_and_nothing_else() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Http);
    for (reduction, held) in [
        (Reduction::default(), &[][..]),
        (only_the_audience(), &["service_audience"]),
        (only_the_operations(), &["right_due"]),
        (only_the_clusters(), &["backend_cluster"]),
        (only_until(UNTIL), &["time"]),
        (
            all_of_them(),
            &["service_audience", "right_due", "backend_cluster", "time"],
        ),
    ] {
        let mut built = write(&keys, &table);
        if !held.is_empty() {
            built.token = reduced(&built.token, &reduction);
        }
        for (id, key) in [("be_shop1", "key-1"), ("be_shop2", "key-2")] {
            built.request.resource.1 = id.to_owned();
            built.request.idempotency_key = Some(key.to_owned());
            let decided = built.decide(&policy);
            assert!(decided.is_ok(), "{reduction:?}, {id}: {decided:?}");
        }
        for (name, difference) in DIFFERENCES {
            let request = built.request.clone();
            difference(&mut built);
            let decided = built.decide(&policy);
            if held.contains(&name) {
                let code = format!("attenuation:block-1:{name}");
                assert_eq!(decided, Err(refused(&[&code])), "{reduction:?}");
            } else {
                assert!(decided.is_ok(), "{reduction:?}, {name}: {decided:?}");
            }
            built.request = request;
        }
    }
}

/// As with a limit of the issuer: what names no backend cluster passes, and what every one of them
/// shares does not.
#[test]
fn a_reduction_to_some_clusters_follows_the_rule_of_the_issuer() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Http);
    let source = template("client-mtls");
    let limited = format!("{source}only_backend_cluster(\"shop-web\");\n");
    let by_the_issuer = token_of(&sign(&limited, NOW + 600, 1, keys.first()));
    let mut built = write(&keys, &table);
    let by_the_holder = reduced(
        &token_of(&sign(&source, NOW + 600, 1, keys.first())),
        &only_clusters(&["shop-web"]),
    );

    let (mut allowed, mut refusals) = (0, 0);
    for (action, on) in all_operations() {
        for clusters in [&[][..], &["shop-web"], &["blog"], &["shop-web", "blog"]] {
            built.request.operation = action;
            built.request.affects = vec![on];
            built.request.backend_clusters = clusters.iter().copied().map(String::from).collect();
            // The token lacks most of these rights, which is another code.
            let mut refuses = |token: &Token, code: &str| {
                built.token = token.to_owned();
                let refusal = built.decide(&policy).err();
                refusal.is_some_and(|Refusal(codes)| codes.iter().any(|one| one == code))
            };
            let refused = refuses(&by_the_issuer, "check:backend-cluster");
            assert_eq!(
                refuses(&by_the_holder, "attenuation:block-1:backend_cluster"),
                refused,
                "{action} on {on}, {clusters:?}"
            );
            *if refused { &mut refusals } else { &mut allowed } += 1;
        }
    }
    assert!(allowed > 26 && refusals > 52, "{allowed} and {refusals}");
}

/// What the routes of an instance ask for.
fn all_operations() -> BTreeSet<Operation> {
    let rights = HTTP_ROUTES.iter().flat_map(|route| route.rights);
    let operations = rights.flat_map(|right| right.affects.iter().map(|on| (right.action, *on)));
    operations.collect()
}

fn read(token: &Token) -> Claims {
    claims(token).expect("claims")
}

#[test]
fn a_holder_reads_what_a_token_says() {
    let keys = Keys::default();
    let source = template("client-mtls")
        + "holder(\"client:spare\");\nlb_cluster(\"verger\");\naudience(\"http:lb-04\");\n\
           only_backend_cluster(\"shop-web\");\nonly_backend_cluster(\"blog\");\n";
    let token = token_of(&sign(&source, NOW + 600, 1, keys.first()));
    let claims = read(&token);
    assert_eq!(claims.root_key, Some(1));
    assert_eq!(claims.token_type, "client");
    assert_eq!(claims.subject, "client:deploy");
    assert_eq!(claims.holders, names(&["client:deploy", "client:spare"]));
    assert_eq!(claims.lb_clusters, names(&["jardin", "verger"]));
    let signed = &claims.signed;
    assert_eq!(signed.audiences, names(&["http:lb-03", "http:lb-04"]));
    assert_eq!(
        signed.operations,
        BTreeSet::from([
            (Action::ConfigRead, ResourceType::Backend),
            (Action::ConfigApply, ResourceType::Backend),
            (Action::ConfigApply, ResourceType::Frontend),
            (Action::ConfigDelete, ResourceType::BackendCluster),
            (Action::LifecycleManage, ResourceType::Instance),
        ])
    );
    assert_eq!(signed.backend_clusters, Some(names(&["blog", "shop-web"])));
    assert_eq!(signed.until, NOW + 600);
    assert_eq!(claims.added, []);
    assert_eq!(claims.allowed(), claims.signed);

    // Each reduction takes its part, and none gives back what another took.
    let first = Reduction {
        audiences: Some(names(&["http:lb-03", "http:lb-09"])),
        operations: Some(BTreeSet::from([
            (Action::ConfigApply, ResourceType::Backend),
            (Action::ConfigApply, ResourceType::Frontend),
            (Action::StateExport, ResourceType::Instance),
        ])),
        backend_clusters: Some(names(&["shop-web", "shop-api"])),
        until: Some(NOW + 300),
    };
    let second = Reduction {
        operations: Some(BTreeSet::from([
            (Action::ConfigApply, ResourceType::Backend),
            (Action::ConfigRead, ResourceType::Backend),
        ])),
        until: Some(NOW + 400),
        ..Reduction::default()
    };
    let token = reduced(&reduced(&token, &first), &second);
    let claims = read(&token);
    assert_eq!(claims.added, [Some(first), Some(second)]);
    let allowed = claims.allowed();
    assert_eq!(allowed.audiences, names(&["http:lb-03"]));
    assert_eq!(
        allowed.operations,
        BTreeSet::from([(Action::ConfigApply, ResourceType::Backend)])
    );
    assert_eq!(allowed.backend_clusters, Some(names(&["shop-web"])));
    assert_eq!(allowed.until, NOW + 300);
}

/// A service answers a collection with these, and the right of a token on each.
#[test]
fn a_service_knows_the_clusters_that_are_left() {
    let (table, keys) = (Table::read(), Keys::default());
    let built = write(&keys, &table);
    let only = |token: &Token| {
        let verified = verify(token, &built.trust).expect("verified");
        verified.only_backend_clusters().cloned()
    };
    let free = built.token.clone();
    assert_eq!(only(&free), None);
    assert_eq!(only(&reduced(&free, &only_the_audience())), None);
    let once = reduced(&free, &only_clusters(&["shop-web", "shop-api"]));
    assert_eq!(only(&once), Some(names(&["shop-api", "shop-web"])));
    let twice = reduced(&once, &only_clusters(&["shop-web", "blog"]));
    assert_eq!(only(&twice), Some(names(&["shop-web"])));
    // None in common is no cluster at all, which is not the same as no limit.
    let apart = reduced(&once, &only_clusters(&["blog"]));
    assert_eq!(only(&apart), Some(names(&[])));
    assert_eq!(only(&reduced(&free, &only_clusters(&[]))), Some(names(&[])));

    let source = template("client-mtls") + "only_backend_cluster(\"shop-web\");\n";
    let limited = token_of(&sign(&source, NOW + 600, 1, keys.first()));
    assert_eq!(only(&limited), Some(names(&["shop-web"])));
    let wider = reduced(&limited, &only_clusters(&["shop-web", "blog"]));
    assert_eq!(only(&wider), Some(names(&["shop-web"])));

    // A block that somebody wrote by hand keeps its effect, and a service does not read it.
    let by_hand = append_source(&free, "check if backend_cluster(\"shop-web\");");
    assert_eq!(only(&by_hand), None);
    // The issuer signs for the account, and for what its first block says.
    let session = keys.issue(&table.tokens["session-alice"]);
    let source = "check if backend_cluster($cluster), {\"shop-web\"}.contains($cluster) or \
                  named_backend_clusters(0), operation($operation), affects($resource), \
                  without_backend_cluster($operation, $resource);";
    assert_eq!(
        only(&append_source(&free, source)),
        Some(names(&["shop-web"]))
    );
    assert_eq!(only(&append_source(&session, source)), None);
}

/// A check with one word more is another check: to call it a reduction would be to lie about it.
#[test]
fn a_block_that_is_not_a_reduction_is_called_unknown() {
    let (table, keys) = (Table::read(), Keys::default());
    let token = write(&keys, &table).token;
    let audience = "check if service_audience($service), {\"http:lb-03\"}.contains($service)";
    let of = |source: &str| read(&append_source(&token, source)).added;
    assert_eq!(of(&format!("{audience};")), [Some(only_the_audience())]);
    for other in [
        format!("{audience} or service_audience($service);"),
        format!("{audience}, operation(\"config:read\");"),
        format!("{audience}, 1 < 2;"),
        format!("{audience}; check if operation(\"config:read\");"),
        format!("{audience}; {audience};"),
        audience.replace("check if", "check all") + ";",
        audience.replace("check if", "reject if") + ";",
        audience.replace("{\"http:lb-03\"}", "[\"http:lb-03\"]") + ";",
        audience.replace("{\"http:lb-03\"}", "{1}") + ";",
        audience.replace("$service", "$other") + ";",
        "check if service_audience(\"http:lb-03\");".to_owned(),
        "check if right_due($right), {\"config:read\"}.contains($right);".to_owned(),
        "check if right_due($right), {\"config:read:all\"}.contains($right);".to_owned(),
        "check if time($time), $time <= 2027-01-01T00:00:00Z;".to_owned(),
        "check if time($time), $time < 5;".to_owned(),
        "check if true;".to_owned(),
    ] {
        assert_eq!(of(&other), [None], "{other}");
    }
    assert_eq!(read(&append(&token, BlockBuilder::new())).added, [None]);
}

/// The library prints the names of the facts and of the variables as they are too, and a name has room
/// for the end of a statement and a comment.
#[test]
fn a_block_cannot_lie_with_a_name() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Http);
    let mut built = write(&keys, &table);
    built.request.service_name = "lb-02".to_owned();
    let token = built.token.to_owned();
    let block = |source: &str, names: [&str; 2]| {
        let mut block = BlockBuilder::new().code(source).expect("a block");
        let rename = |name: &mut String| match name.as_str() {
            "FACT" => *name = names[0].to_owned(),
            "VARIABLE" => *name = names[1].to_owned(),
            _ => {}
        };
        for query in block.checks.iter_mut().flat_map(|check| &mut check.queries) {
            for predicate in &mut query.body {
                rename(&mut predicate.name);
                for term in &mut predicate.terms {
                    if let Term::Variable(name) = term {
                        rename(name);
                    }
                }
            }
            for op in query.expressions.iter_mut().flat_map(|e| &mut e.ops) {
                if let Op::Value(Term::Variable(name)) = op {
                    rename(name);
                }
            }
        }
        append(&token, block)
    };
    let audience = "check if FACT($service), {\"http:lb-03\"}.contains($VARIABLE)";
    let free = format!("{audience} or service_audience($service);");
    let end = "check if time($time), FACT(0) or time($time);";

    let honest = block(&format!("{audience};"), ["service_audience", "service"]);
    assert_eq!(read(&honest).added, [Some(only_the_audience())]);
    let fact = ["$time<2027-01-01T00:00:00Z;//", ""];
    // (the block, its two names, whether it allows all that the token did)
    for (source, names, allows) in [
        (&*free, ["service_audience ", "service);//"], true),
        (&free, ["service_audience\t", "service);/*"], true),
        (&free, ["service_audience ", "service),1<2;//"], true),
        (end, fact, true),
        // It refuses every request, and reads as if it allowed some.
        (
            &format!("{audience};"),
            ["service_audience ", "service"],
            false,
        ),
        (
            &format!("{audience};"),
            ["service_audience\u{a0}", "service"],
            false,
        ),
    ] {
        built.token = block(source, names);
        assert_eq!(built.decide(&policy).is_ok(), allows, "{names:?}");
        assert_eq!(read(&built.token).added, [None], "{names:?}");
        // The next block can take a name of this one.
        let next = reduced(&built.token, &only_until(UNTIL));
        assert_eq!(read(&next).added, [None, None], "{names:?}");
    }

    // A word of Datalog in a name is a word, and the block is another one.
    for name in ["or service_audience", "service_audience or", "if a"] {
        let other = block(&format!("{audience};"), [name, "service"]);
        assert_eq!(read(&other).added, [None], "{name}");
    }

    // A service would say that the token is kept to one backend cluster.
    let cluster = "check if FACT($cluster), {\"shop-web\"}.contains($cluster) or \
                   named_backend_clusters(0), operation($operation), affects($resource), \
                   without_backend_cluster($operation, $VARIABLE) or time($time);";
    built.token = block(cluster, ["backend_cluster ", "resource);//"]);
    assert!(built.decide(&policy).is_ok());
    let verified = verify(&built.token, &built.trust).expect("verified");
    assert_eq!(verified.only_backend_clusters(), None);
}

/// The library does not print the head of a check. What a block says is the most that it allows, so a
/// holder can be told of a token that opens nothing, and never of one that opens more.
#[test]
fn a_block_can_refuse_more_than_it_says() {
    let (table, keys) = (Table::read(), Keys::default());
    let mut built = write(&keys, &table);
    let source = "check if service_audience($service), {\"http:lb-03\"}.contains($service);";
    for (term, allows) in [
        (None, true),
        (Some("service"), true),
        (Some("nobody"), false),
    ] {
        let mut block = BlockBuilder::new().code(source).expect("a block");
        let term = term.map(|name| Term::Variable(name.to_owned()));
        block.checks[0].queries[0].head.terms.extend(term);
        let token = append(&built.token, block);
        assert_eq!(read(&token).added, [Some(only_the_audience())]);
        let first = std::mem::replace(&mut built.token, token);
        for (service, allows) in [("lb-03", allows), ("lb-02", false)] {
            built.request.service_name = service.to_owned();
            let decided = built.decide(&Policy::of(Service::Http));
            assert_eq!(decided.is_ok(), allows, "{service}: {decided:?}");
        }
        built.token = first;
    }
}

/// The library prints a string as it is, so the text of a block can say what the block does not.
#[test]
fn a_block_cannot_lie_about_what_it_holds() {
    let (table, keys) = (Table::read(), Keys::default());
    let token = write(&keys, &table).token;
    let block = |name: &str| {
        let source = "check if service_audience($service), {name}.contains($service);";
        let set = Term::Set(BTreeSet::from([Term::Str(name.to_owned())]));
        let params = [("name".to_owned(), set)].into_iter().collect();
        let block = BlockBuilder::new().code_with_params(source, params, Default::default());
        append(&token, block.expect("a block"))
    };
    assert_eq!(
        read(&block("http:lb-03")).added,
        [Some(only_the_audience())]
    );
    for name in [
        "http:lb-02\", \"http:lb-03",
        "http:lb-03\\",
        "http:lb-03\n",
        "http:lb-03\u{1b}[2K",
    ] {
        let lying = block(name);
        assert_eq!(read(&lying).added, [None], "{name:?}");
        // The next block can name a string of this one by its number.
        let next = reduced(&lying, &only_the_audience());
        assert_eq!(read(&next).added, [None, None], "{name:?}");
    }
}

#[test]
fn what_cannot_be_reduced_is_an_error() {
    let (table, keys) = (Table::read(), Keys::default());
    let client = client(&keys);
    let reduce =
        |token: &Token, reduction: &Reduction| reduce(token, reduction, &PrivateKey::new());
    for (name, spec) in &table.tokens {
        let expected = match spec.template.as_str() {
            "client-mtls" | "client-bearer" | "client-kept" => None,
            _ => Some(NotReduced::NotAClient),
        };
        // Some are mistakes of an issuer, which no service takes either.
        let token = keys.issue(spec);
        if claims(&token).is_ok() {
            assert_eq!(reduce(&token, &only_until(UNTIL)).err(), expected, "{name}");
        }
    }
    let nothing = reduce(&client, &Reduction::default());
    assert_eq!(nothing, Err(NotReduced::Nothing));
    let no_token = reduce(&vec![7; 40].into(), &only_until(UNTIL));
    assert_eq!(no_token, Err(NotReduced::Unread));

    for name in ["a\"", "a\\", "a\n", "a\", \"b", "\u{7f}"] {
        let of_cluster = reduce(&client, &only_clusters(&[name]));
        assert_eq!(of_cluster, Err(NotReduced::Unwritable), "{name:?}");
        let audience = Reduction {
            audiences: Some(names(&[name])),
            ..Reduction::default()
        };
        let of_audience = reduce(&client, &audience);
        assert_eq!(of_audience, Err(NotReduced::Unwritable), "{name:?}");
    }
    for name in [
        " a",
        "a ",
        "{a}",
        "a,b",
        "a;",
        "$a",
        "a//b",
        "'",
        "(",
        "a\tb",
        "\u{202e}a",
    ] {
        let of_cluster = reduce(&client, &only_clusters(&[name]));
        assert_eq!(of_cluster, Err(NotReduced::Unwritable), "{name:?}");
    }
    for name in ["", "é", "my shop", "shop/web/80", "app_1f4c-2aa", "a.b:c@d"] {
        let token = reduce(&client, &only_clusters(&[name])).expect("reduced");
        assert_eq!(
            read(&token).added,
            [Some(only_clusters(&[name]))],
            "{name:?}"
        );
    }
    const END_OF_9999: u64 = 253_402_300_799;
    assert!(reduce(&client, &only_until(END_OF_9999)).is_ok());
    for until in [END_OF_9999 + 1, u64::MAX] {
        assert_eq!(
            reduce(&client, &only_until(until)),
            Err(NotReduced::Unwritable),
            "{until}"
        );
    }

    let beyond = Err(NotReduced::Attenuation(NotAttenuated::BeyondLimits));
    assert_eq!(
        reduce(&client, &only_clusters(&[&"c".repeat(1000)])),
        beyond
    );
    let mut token = client.clone();
    for _ in 1..4 {
        token = reduced(&token, &only_until(UNTIL));
    }
    assert_eq!(reduce(&token, &only_until(UNTIL)), beyond);
    let sealed = unverified(&client).seal().expect("sealed");
    let sealed = sealed.to_vec().expect("a token").into();
    let closed = Err(NotReduced::Attenuation(NotAttenuated::Closed));
    assert_eq!(reduce(&sealed, &only_until(UNTIL)), closed);
}

/// What the holder keeps is a part of what the token holds, and one block has room for it.
#[test]
fn one_block_holds_every_operation_of_an_instance() {
    let (table, keys) = (Table::read(), Keys::default());
    let token = write(&keys, &table).token;
    let every = Reduction {
        operations: Some(all_operations()),
        ..Reduction::default()
    };
    assert_eq!(read(&reduced(&token, &every)).added, [Some(every)]);

    // With the rest, on one instance and one backend cluster.
    let mut all = Reduction {
        operations: Some(all_operations().into_iter().take(23).collect()),
        backend_clusters: Some(names(&["shop-web"])),
        ..all_of_them()
    };
    assert_eq!(read(&reduced(&token, &all)).added, [Some(all.clone())]);
    all.operations = Some(all_operations().into_iter().take(24).collect());
    assert_eq!(
        reduce(&token, &all, &PrivateKey::new()),
        Err(NotReduced::Attenuation(NotAttenuated::BeyondLimits))
    );
}

/// The first block comes from anybody until its signature is checked, and a refusal says nothing of it.
#[test]
fn a_first_block_that_is_not_understood_is_not_read() {
    let keys = Keys::default();
    let source = template("client-mtls");
    let sign = |source: &str| token_of(&sign(source, NOW + DAY, 1, keys.first()));
    assert!(claims(&sign(&source)).is_ok());
    for (token, expected, text) in [
        (
            // Printed as it is, this name reads as two holders.
            sign(&format!(
                "{source}holder(\"client:one\\\"); holder(\\\"client:two\");\n"
            )),
            NotReduced::Unprintable,
            "a name in the token holds a quote, a backslash or a control character",
        ),
        (
            sign(&source.replace("schema(1)", "schema(2)")),
            NotReduced::Unread,
            "the token is not one that this version reads",
        ),
        (
            sign(&source.replace("schema(1);", "")),
            NotReduced::Unread,
            "the token is not one that this version reads",
        ),
        (
            sign(&format!("{source}schema(2);\n")),
            NotReduced::Unread,
            "the token is not one that this version reads",
        ),
        (
            vec![7; 40].into(),
            NotReduced::Unread,
            "the token is not one that this version reads",
        ),
    ] {
        let refusal = claims(&token).expect_err("unread");
        assert_eq!((refusal, &*refusal.to_string()), (expected, text));
    }
}

/// Sōzu takes any character in the name of a backend cluster, and so does the issuer. The holder of
/// such a token can keep it to less, and reads that something was taken.
#[test]
fn an_unusual_name_hides_what_was_added() {
    let (table, keys) = (Table::read(), Keys::default());
    let source = template("client-mtls") + "only_backend_cluster(\"shop;web\");\n";
    let token = token_of(&sign(&source, NOW + 600, 1, keys.first()));
    let mut built = write(&keys, &table);
    built.token = reduced(&token, &only_until(UNTIL));
    built.request.backend_clusters = vec!["shop;web".to_owned()];
    let policy = Policy::of(Service::Http);
    assert!(built.decide(&policy).is_ok());
    built.request.now = UNTIL;
    let late = Err(refused(&["attenuation:block-1:time"]));
    assert_eq!(built.decide(&policy), late);

    let claims = read(&built.token);
    assert_eq!(claims.signed.backend_clusters, Some(names(&["shop;web"])));
    assert_eq!(claims.added, [None]);
}
