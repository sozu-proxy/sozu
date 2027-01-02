//! Every part of a request is known by all who answer `QueryCapabilities`, or
//! has a capability that says who knows it.
//!
//! A worker skips a field or an enum value that it does not know, and answers
//! `OK`. So each part of `command.proto` that a [`Request`] can hold is in one
//! of two places: `capabilities/before.txt`, which has what was there when
//! `QueryCapabilities` came, and [`SINCE`], which has what came later and how a
//! client can tell that a process knows it. This test fails until a new part is
//! in the second. Nothing may be added to the first.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::RangeInclusive,
};

use prost::Message;
use prost_types::{
    DescriptorProto, EnumDescriptorProto, FileDescriptorSet, field_descriptor_proto::Type,
};
use sozu_command_lib::proto::command::{Capability, Request};

/// What `command.proto` had when `QueryCapabilities` came.
const BEFORE: &str = include_str!("capabilities/before.txt");
/// Its number of lines: a part that came later goes in [`SINCE`].
const PARTS_BEFORE: usize = 608;

/// The verbs of then that a capability tells, by their numbers in `Request`.
const VERBS_BEFORE: &[(RangeInclusive<i32>, Capability)] = &[
    (63..=64, Capability::HttpsClientAuth),
    (65..=65, Capability::SessionClose),
    (66..=69, Capability::HeaderPredicates),
    (70..=71, Capability::SilentClose),
    (72..=72, Capability::UnixBackend),
    (73..=75, Capability::ProtectedHealthCheck),
    (77..=78, Capability::FixedAnswer),
    (79..=80, Capability::ExtendedRedirect),
    (81..=82, Capability::FrontendPriority),
    (83..=84, Capability::FrontendReplace),
    (85..=88, Capability::WeightedClusters),
];

/// How a client can tell that a process knows a part that came later.
enum Told {
    /// It lists this capability, which came with the part or after it. One of
    /// [`VERBS_BEFORE`] proves nothing: every process that answers lists them.
    #[expect(dead_code, reason = "no part of a request came later so far")]
    By(Capability),
    /// It needs none, for this reason.
    Otherwise(&'static str),
}

/// What came later, as the failure of this test writes it.
const SINCE: &[(&str, Told)] = &[(
    "Request.query_capabilities = 97",
    Told::Otherwise("to answer it is the proof"),
)];

fn schema() -> FileDescriptorSet {
    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/command.descriptor"));
    FileDescriptorSet::decode(bytes.as_slice()).expect("the descriptor that build.rs wrote")
}

/// The messages of the schema by their full name, such as `Cluster.AnswersEntry`
/// for the entry of a map.
fn messages(schema: &FileDescriptorSet) -> BTreeMap<String, &DescriptorProto> {
    let mut found = BTreeMap::new();
    let top = schema.file.iter().flat_map(|file| &file.message_type);
    let mut waiting: Vec<_> = top.map(|message| (String::new(), message)).collect();
    while let Some((outer, message)) = waiting.pop() {
        let name = format!("{outer}{}", message.name());
        let nested = message.nested_type.iter();
        waiting.extend(nested.map(|inner| (format!("{name}."), inner)));
        found.insert(name, message);
    }
    found
}

/// The fields and the enum values of every type that `.command.Request` holds.
fn parts_of_a_request(schema: &FileDescriptorSet) -> BTreeSet<String> {
    let messages = messages(schema);
    let enums: BTreeMap<&str, &EnumDescriptorProto> = schema
        .file
        .iter()
        .flat_map(|file| &file.enum_type)
        .map(|values| (values.name(), values))
        .collect();

    let mut parts = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut waiting = vec!["Request"];
    while let Some(message) = waiting.pop() {
        if !seen.insert(message) {
            continue;
        }
        for field in &messages[message].field {
            parts.insert(format!("{message}.{} = {}", field.name(), field.number()));
            let type_name = field.type_name();
            let type_name = type_name.strip_prefix(".command.").unwrap_or(type_name);
            match field.r#type() {
                Type::Message => waiting.push(type_name),
                Type::Enum => parts.extend(
                    enums[type_name]
                        .value
                        .iter()
                        .map(|value| format!("{type_name}.{} = {}", value.name(), value.number())),
                ),
                _ => {}
            }
        }
    }
    parts
}

/// TO SEE THIS RED: add a field to `Cluster` in `command.proto`, then file it in
/// `SINCE` with a capability of `VERBS_BEFORE`.
#[test]
fn what_came_after_the_question_says_how_it_is_told() {
    let parts = parts_of_a_request(&schema());
    let before: BTreeSet<String> = BEFORE.lines().map(ToOwned::to_owned).collect();
    assert_eq!(
        before.len(),
        PARTS_BEFORE,
        "before.txt does not change: what came later goes in `SINCE`"
    );
    let since: BTreeSet<String> = SINCE.iter().map(|(part, _)| (*part).to_owned()).collect();

    let twice: Vec<_> = before.intersection(&since).collect();
    assert!(twice.is_empty(), "both before and since: {twice:#?}");
    let filed: BTreeSet<String> = before.union(&since).cloned().collect();
    let new: Vec<_> = parts.difference(&filed).collect();
    assert!(
        new.is_empty(),
        "a worker that answers QueryCapabilities may not know these parts of a request. Give \
         them a new value of `Capability` (`command.proto`), let `RequestType::capability` tell \
         it for an order that holds them, and name both in `SINCE`: {new:#?}"
    );
    let gone: Vec<_> = filed.difference(&parts).collect();
    assert!(
        gone.is_empty(),
        "no request holds these any more: {gone:#?}"
    );
    for (part, told) in SINCE {
        match told {
            Told::By(capability) => assert!(
                VERBS_BEFORE.iter().all(|(_, before)| before != capability),
                "{part}: a process that predates it lists {capability:?} too"
            ),
            Told::Otherwise(reason) => {
                assert!(!reason.is_empty(), "{part} says why it needs no capability");
            }
        }
    }
}

/// TO SEE THIS RED: add a value to `Capability` in `command.proto`.
#[test]
fn this_build_lists_every_capability_of_the_schema() {
    let schema = schema();
    let declared: BTreeSet<i32> = schema
        .file
        .iter()
        .flat_map(|file| &file.enum_type)
        .filter(|values| values.name() == "Capability")
        .flat_map(|values| &values.value)
        .map(|value| value.number())
        .collect();
    let listed: BTreeSet<i32> = Capability::ALL.map(i32::from).into();
    assert!(!declared.is_empty());
    assert_eq!(
        declared, listed,
        "`Capability::ALL` and `command.proto` differ"
    );
}

/// The request that holds the field `number` of `Request` and nothing else. The
/// payload is empty, so a field that has to be there takes its default.
fn request_with(number: i32) -> Option<Request> {
    // A length-delimited field, then a varint, which is what the others are.
    [2u64, 0].into_iter().find_map(|wire_type| {
        let mut bytes = Vec::new();
        prost::encoding::encode_varint(
            (u64::from(number.unsigned_abs()) << 3) | wire_type,
            &mut bytes,
        );
        bytes.push(0);
        Request::decode(bytes.as_slice()).ok()
    })
}

/// A client looks at the order to send to know which capability to ask for, so
/// each verb tells the right one, and each capability has a verb.
///
/// TO SEE THIS RED: in `RequestType::capability`, exchange two capabilities, or
/// move a verb among those that need none.
#[test]
fn each_verb_needs_the_capability_it_came_with() {
    let schema = schema();
    let mut needed = BTreeSet::new();
    for field in &messages(&schema)["Request"].field {
        let (name, number) = (field.name(), field.number());
        let part = format!("Request.{name} = {number}");
        let expected = match SINCE.iter().find(|(since, _)| *since == part) {
            Some((_, Told::By(capability))) => Some(*capability),
            Some((_, Told::Otherwise(_))) => None,
            None => VERBS_BEFORE
                .iter()
                .find(|(numbers, _)| numbers.contains(&number))
                .map(|(_, capability)| *capability),
        };
        let verb = request_with(number)
            .and_then(|request| request.request_type)
            .unwrap_or_else(|| panic!("{name} does not decode"));
        assert_eq!(verb.capability(), expected, "{name}");
        needed.extend(expected);
    }
    assert_eq!(needed, Capability::ALL.into());
}
