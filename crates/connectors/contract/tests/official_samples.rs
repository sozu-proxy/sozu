//! The samples that every implementation of Biscuit shares, with the limits of this crate.
//!
//! They come from `samples/` of `biscuit-auth`, and the crate that is published holds them as they
//! are here. The library changes version alone: this test says whether it still reads the tokens of
//! the others, and whether [`run_limits`] leaves them the time to be read.

use std::{collections::HashMap, fs, path::Path, sync::Arc};

use biscuit_auth::{
    AuthorizerBuilder, Biscuit,
    builder::{Algorithm, Term},
    datalog::ExternFunc,
};
use data_encoding::HEXLOWER;
use serde_json::{Value, json};
use sozu_connector_contract::biscuit::{PublicKey, run_limits};

fn samples() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/official-samples")
}

fn text(node: &Value) -> &str {
    node.as_str().unwrap_or_else(|| panic!("no string: {node}"))
}

/// The function that `test035_ffi` calls.
fn test_function() -> HashMap<String, ExternFunc> {
    let function = |left, right| match (left, right) {
        (left, None) => Ok(left),
        (Term::Str(left), Some(Term::Str(right))) => Ok(Term::Str(
            if left == right {
                "equal strings"
            } else {
                "different strings"
            }
            .to_owned(),
        )),
        _ => Err("unsupported operands".to_owned()),
    };
    HashMap::from([("test".to_owned(), ExternFunc::new(Arc::new(function)))])
}

fn error(e: &biscuit_auth::error::Token) -> Value {
    json!({ "type": "err", "value": e })
}

/// What a validation gives: the result, the identifiers of the blocks, and the steps when it ran.
fn validate(token: &[u8], root: PublicKey, code: &str) -> (Value, Vec<String>, Option<u64>) {
    let token = match Biscuit::from(token, root) {
        Ok(token) => token,
        Err(e) => return (error(&e), vec![], None),
    };
    let ids = token.revocation_identifiers();
    let ids = ids.iter().map(|id| HEXLOWER.encode(id)).collect();
    let authorizer = AuthorizerBuilder::new()
        .set_extern_funcs(test_function())
        .set_limits(run_limits())
        .code(code)
        .expect("the code of an authorizer");
    let mut authorizer = match authorizer.build(&token) {
        Ok(authorizer) => authorizer,
        Err(e) => return (error(&e), ids, None),
    };
    let result = match authorizer.authorize() {
        Ok(policy) => json!({ "type": "ok", "value": policy }),
        Err(e) => error(&e),
    };
    (result, ids, Some(authorizer.elapsed_steps()))
}

#[test]
fn every_official_sample_gets_its_result() {
    let table = fs::read_to_string(samples().join("samples.json")).expect("samples.json");
    let table: Value = serde_json::from_str(&table).expect("JSON");
    let root = HEXLOWER.decode(text(&table["root_public_key"]).as_bytes());
    let root = PublicKey::from_bytes(&root.expect("hexadecimal"), Algorithm::Ed25519);
    let root = root.expect("a key");

    let cases = table["testcases"].as_array().expect("cases");
    let (mut right, mut validations) = (0, 0);
    let mut wrong = Vec::new();
    for case in cases {
        let (title, file) = (text(&case["title"]), text(&case["filename"]));
        let token = fs::read(samples().join(file)).expect("a token");
        let before = wrong.len();
        for (name, expected) in case["validations"].as_object().expect("validations") {
            validations += 1;
            let code = text(&expected["authorizer_code"]);
            let (result, ids, steps) = validate(&token, root, code);
            let mut compare = |what: &str, found: Value, expected: &Value| {
                if found != *expected {
                    wrong.push(format!(
                        "{file} {name}: {what}: {found} instead of {expected}"
                    ));
                }
            };
            compare("result", result, &expected["result"]);
            compare("blocks", ids.into(), &expected["revocation_ids"]);
            if let (Some(steps), Some(world)) = (steps, expected["world"].as_object()) {
                compare("steps", steps.into(), &world["elapsed_steps"]);
            }
        }
        // The blocks say what they said, in the version of the language that they said. The table
        // describes a token that somebody changed as it was before.
        if let Ok(token) = Biscuit::from(&token, root) {
            for (index, block) in case["token"].as_array().expect("blocks").iter().enumerate() {
                let source = token.print_block_source(index).expect("a block");
                let version = token.block_version(index).expect("a block");
                if source != text(&block["code"]) || json!(version) != block["version"] {
                    wrong.push(format!("{file} block {index}: version {version}: {source}"));
                }
            }
        }
        if wrong.len() == before {
            right += 1;
            println!("same  {file:<46} {title}");
        }
    }
    println!(
        "{right} of {} samples, {validations} validations",
        cases.len()
    );
    assert!(wrong.is_empty(), "\n{}\n", wrong.join("\n"));
    assert_eq!(right, 41);

    // None of the files is left aside.
    let files = fs::read_dir(samples()).expect("samples").count();
    assert_eq!(files, right + 1);
}
