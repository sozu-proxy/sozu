//! The blocks that a holder adds to keep a token to one request. Each thing that a block says has
//! a request that differs from the right one by this thing only, and that the block refuses.

use biscuit_auth::Algorithm;
use sozu_connector_contract::{
    actions::{Action, ResourceType, Service},
    biscuit::{Attenuation, NotAttenuated, Policy, Presenter, PrivateKey, Refusal, attenuate},
};

use crate::table::{Built, Keys, NOW, Table, sign, template, token_of};

const DEADLINE: u64 = NOW + 25;
const DIGEST: [u8; 32] = [7; 32];

/// What a refusal calls the difference, and the difference.
type Difference = (&'static str, fn(&mut Built));

const AUDIENCE: Difference = ("service_audience", |built| {
    built.request.service_name = "lb-02".to_owned();
});
const OPERATION: Difference = ("operation", |built| {
    built.request.operation = Action::MetricsRead;
});
const TARGET: Difference = ("resource", |built| built.request.resource.1.push('0'));
const TYPE: Difference = ("resource", |built| {
    built.request.resource.0 = ResourceType::Listener;
});
const TIME: Difference = ("time", |built| built.request.now = DEADLINE);
const KEY: Difference = ("idempotency_key", |built| {
    built.request.idempotency_key = Some("key-2".to_owned());
});
const NO_KEY: Difference = ("idempotency_key", |built| {
    built.request.idempotency_key = None;
});
const BODY: Difference = ("request_digest", |built| {
    built.request.request_digest = [8; 32];
});

fn write<'a>(operation: Action, key: &'a str, id: &'a str) -> Attenuation<'a> {
    Attenuation::Write {
        audience: "http:lb-03",
        operation,
        resource: (ResourceType::Backend, id),
        idempotency_key: key,
        request_digest: DIGEST,
        deadline: DEADLINE,
    }
}

fn read(operation: Action) -> Attenuation<'static> {
    Attenuation::Read {
        audience: "http:lb-03",
        operation,
        resource: (ResourceType::Backend, "be_shop1"),
        deadline: DEADLINE,
    }
}

/// The request that a block is made for, with the session of Alice: she may do all the others too.
fn to_lb_03<'a>(keys: &Keys, table: &'a Table, operation: Action) -> Built<'a> {
    let mut built = keys.build(table, table.case("admin-to-lb-03"));
    built.token = keys.issue(&table.tokens["session-alice"]);
    let request = &mut built.request;
    request.operation = operation;
    request.resource = (ResourceType::Backend, "be_shop1".to_owned());
    request.affects = vec![ResourceType::Backend];
    request.backend_clusters.clear();
    request.idempotency_key = Some("key-1".to_owned());
    request.request_digest = DIGEST;
    built
}

/// The codes that come from the block. The checks of the service can have some too.
fn of_the_block(refusal: &Refusal) -> Vec<&str> {
    let codes = refusal.0.iter().map(String::as_str);
    codes
        .filter(|code| code.starts_with("attenuation:"))
        .collect()
}

#[test]
fn a_block_holds_each_thing_that_it_says() {
    let (table, keys) = (Table::read(), Keys::default());
    let http = Policy::of(Service::Http);
    let mut publication = keys.build(&table, table.case("operator-to-admin"));
    publication.token = keys.issue(&table.tokens["service-lb-03"]);
    publication.request.operation = Action::ObservationPublish;
    publication.request.resource = (ResourceType::Observation, "lb-03".to_owned());
    publication.request.affects = vec![ResourceType::Observation];
    publication.request.presenter = Presenter::Certificate("member:lb-03".to_owned());
    publication.request.request_digest = DIGEST;

    let apply = Action::ConfigApply;
    let state = Attenuation::ReadState {
        audience: "http:lb-03",
        resource: (ResourceType::Backend, "be_shop1"),
        deadline: DEADLINE,
    };
    let published = Attenuation::Publication {
        audience: "admin:jardin",
        resource: (ResourceType::Observation, "lb-03"),
        request_digest: DIGEST,
        deadline: DEADLINE,
    };
    let blocks: [(&Policy, Built, Attenuation, &[Difference]); 4] = [
        (
            &http,
            to_lb_03(&keys, &table, apply),
            write(apply, "key-1", "be_shop1"),
            &[AUDIENCE, OPERATION, TARGET, TYPE, TIME, KEY, NO_KEY, BODY],
        ),
        (
            &http,
            to_lb_03(&keys, &table, Action::ConfigRead),
            read(Action::ConfigRead),
            &[AUDIENCE, OPERATION, TARGET, TYPE, TIME],
        ),
        (
            &http,
            to_lb_03(&keys, &table, Action::ConfigRead),
            state,
            &[AUDIENCE, OPERATION, TARGET, TYPE, TIME],
        ),
        (
            &Policy::of(Service::Admin),
            publication,
            published,
            &[AUDIENCE, OPERATION, TARGET, TYPE, TIME, BODY],
        ),
    ];
    for (policy, mut built, block, differences) in blocks {
        built.token = attenuate(&built.token, &block, &PrivateKey::new()).expect("narrowed");
        let decided = built.decide(policy);
        assert!(decided.is_ok(), "{block:?}: {decided:?}");

        for (name, difference) in differences {
            let request = built.request.clone();
            difference(&mut built);
            let refusal = built.decide(policy).expect_err(name);
            let code = format!("attenuation:block-1:{name}");
            assert_eq!(of_the_block(&refusal), [code], "{block:?}: {refusal}");
            built.request = request;
        }
    }
}

/// The names that the contract allows pass, and what every service would refuse is an error for the
/// holder, who can do something about it.
#[test]
fn a_block_that_no_service_takes_is_not_made() {
    let (table, keys) = (Table::read(), Keys::default());
    let policy = Policy::of(Service::Http);
    let mut built = to_lb_03(&keys, &table, Action::ConfigApply);

    let (member, key, id) = ("m".repeat(128), "k".repeat(200), "c".repeat(256));
    let audience = format!("http:{member}");
    let source = template("session").replace("http:lb-03", &audience);
    let session = token_of(&sign(&source, NOW + 600, 1, keys.first()));
    let mut block = write(Action::ConfigApply, &key, &id);
    if let Attenuation::Write {
        audience: of_block, ..
    } = &mut block
    {
        *of_block = &audience;
    }
    built.token = attenuate(&session, &block, &PrivateKey::new()).expect("narrowed");
    built.request.service_name.clone_from(&member);
    built.request.resource.1.clone_from(&id);
    built.request.idempotency_key = Some(key);
    let decided = built.decide(&policy);
    assert!(decided.is_ok(), "{decided:?}");

    let too_long = "c".repeat(1024);
    let block = write(Action::ConfigApply, "key-1", &too_long);
    let beyond = Err(NotAttenuated::BeyondLimits);
    assert_eq!(attenuate(&session, &block, &PrivateKey::new()), beyond);

    let block = read(Action::ConfigRead);
    let of_p256 = PrivateKey::new_with_algorithm(Algorithm::Secp256r1);
    assert_eq!(attenuate(&session, &block, &of_p256), beyond);

    let mut token = session;
    for _ in 1..4 {
        token = attenuate(&token, &block, &PrivateKey::new()).expect("four blocks at most");
    }
    assert_eq!(attenuate(&token, &block, &PrivateKey::new()), beyond);
}

/// The block of a read does not hold the body, so a write that it narrowed could be made again with
/// another one.
#[test]
fn a_write_is_not_narrowed_as_a_read() {
    let (table, keys) = (Table::read(), Keys::default());
    let session = keys.issue(&table.tokens["session-alice"]);
    for action in Action::ALL {
        let narrowed = attenuate(&session, &read(*action), &PrivateKey::new());
        let expected = (!action.is_read()).then_some(NotAttenuated::NotARead);
        assert_eq!(narrowed.err(), expected, "{action}");
    }
}

/// Neither bytes that are no token, nor a token that takes no more block, can be narrowed.
#[test]
fn a_sealed_token_takes_no_attenuation() {
    let (table, keys) = (Table::read(), Keys::default());
    let sealed = keys.build(&table, table.case("sealed-delegation")).token;
    let narrowed = |token| attenuate(token, &read(Action::ConfigRead), &PrivateKey::new());
    assert_eq!(narrowed(&sealed), Err(NotAttenuated::Closed));
    assert_eq!(narrowed(&vec![7; 40].into()), Err(NotAttenuated::Malformed));
}
