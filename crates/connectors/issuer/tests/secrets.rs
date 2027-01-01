//! What lets somebody act in the name of another stays in its file: the commands and the errors
//! name a token by its reference.

mod common;

use std::fs;

use common::{program::Program, *};
use data_encoding::{BASE64, BASE64URL_NOPAD, HEXLOWER};
use sozu_connector_issuer::issuer::{Issuer, grants::SessionRequest};

/// Each form of some bytes that could be in a text, cut in the middle so that a part is found too.
fn forms(secret: &[u8]) -> Vec<String> {
    let middle = &secret[secret.len() / 3 / 3 * 3..];
    let long = &middle[..middle.len().min(24) / 3 * 3];
    let decimal: Vec<String> = long[..6].iter().map(u8::to_string).collect();
    vec![
        HEXLOWER.encode(long),
        HEXLOWER.encode(long).to_uppercase(),
        BASE64.encode(long),
        BASE64URL_NOPAD.encode(long),
        decimal.join(", "),
    ]
}

/// The secrets that an issuer holds: the lines of its keys, the identifiers in its journal and the
/// tokens in the files.
fn secrets(state: &std::path::Path, tokens: &[String]) -> Vec<String> {
    let mut secrets = Vec::new();
    for key in ["root-1.key", "authority.key", "admin/admin.key"] {
        let pem = fs::read_to_string(state.join(key)).expect("a key");
        let body: String = pem.lines().filter(|line| !line.starts_with("--")).collect();
        let der = BASE64.decode(body.as_bytes()).expect("base64");
        secrets.extend(forms(&der));
        secrets.extend(
            pem.lines()
                .filter(|line| !line.starts_with("--"))
                .map(str::to_owned),
        );
    }
    let journal = fs::read_to_string(state.join("journal.jsonl")).expect("the journal");
    for part in journal.split("\"id\":\"").skip(1) {
        let id = part.split('"').next().expect("an identifier");
        secrets.extend(forms(&HEXLOWER.decode(id.as_bytes()).expect("hexadecimal")));
    }
    for token in tokens {
        secrets.extend(forms(
            &BASE64URL_NOPAD
                .decode(token.trim().as_bytes())
                .expect("a token"),
        ));
        secrets.push(token.trim()[40..80].to_owned());
    }
    secrets.sort();
    secrets.dedup();
    secrets
}

/// TO SEE THIS RED: print `given.token.to_base64()` in the text of any command, or the identifier
/// of a token instead of its reference in `token_json` (`crates/connectors/issuer/src/cli.rs`), or
/// take the `--client` of `revoke` as a `Name`, which clap would print.
#[test]
fn no_command_prints_what_it_signs() {
    let program = Program::new();
    let mut said = Vec::new();
    let mut tokens = vec![program.read("lb-03/token.biscuit")];
    let mut run = |line: &str, written: Option<&str>| {
        for json in ["", "--json "] {
            let answer = program.run(&format!("{json}{line}"));
            said.push((line.to_owned(), answer.output + &answer.error));
        }
        tokens.extend(written.map(|path| program.read(path)));
    };
    let add = "account add alice --role operator --out alice";
    run(add, Some("alice"));
    run(
        "account renew alice --yes --keep-mandates --out alice",
        Some("alice"),
    );
    let client =
        "client-token --client ci --member lb-03 --allow config:read:backend --out ci.token";
    run(client, Some("ci.token"));
    run(
        "token attenuate --token-file ci.token --expires 10m --out script",
        Some("script"),
    );
    run(
        "member-certificate --member lb-03 --request machine.csr --out lb-03",
        Some("lb-03/token.biscuit"),
    );
    run(
        "client-certificate --client ci --request machine.csr --out ci",
        None,
    );
    for line in [
        "show",
        "account list",
        "account show alice",
        // Refusals too.
        add,
        "account renew bob --yes --out alice",
        "revoke --token-file alice",
        "revoke --token-file machine.csr",
        "revocation-list --out list --last-known alice",
        "restore --revocation-list alice --yes",
        "client-token --client ci --member lb-30 --allow config:read:backend --out ci.token",
        // A file in the place of another.
        "client-certificate --client ci --request alice --out ci",
        "client-certificate --client ci --request state/root-1.key --out ci",
        "revoke --token-file state/root-1.key",
        "revoke --token-file ci.token",
        "revocation-list --out list",
        "account close alice --yes",
        "token show --token-file ci.token --root-key lb-03/jardin-1.pub",
        "token show --token-file script",
        "token show --token-file alice --root-key state/root-1.key",
        "token show --token-file state/root-1.key",
        "token attenuate --token-file alice --expires 10m --out script",
        "token attenuate --token-file ci.token --member lb-30 --out script",
    ] {
        run(line, None);
    }
    // A token in the place of a name, of a path or of a reference.
    let pasted = program.read("alice");
    for option in [
        "--token-ref",
        "--mandate",
        "--client",
        "--member",
        "--token-file",
    ] {
        run(&format!("revoke {option} {}", pasted.trim()), None);
    }
    for line in [
        format!("token show --token-file {}", pasted.trim()),
        format!("token show --token-file alice --root-key {}", pasted.trim()),
        format!(
            "token attenuate --expires 1m --out script --token-file {}",
            pasted.trim()
        ),
    ] {
        run(&line, None);
    }
    let pasted = program.read("list");
    run(
        &format!("restore --revocation-list {}", pasted.trim()),
        None,
    );
    run(
        &format!("revocation-list --out list --last-known {}", pasted.trim()),
        None,
    );

    let secrets = secrets(&program.path("state"), &tokens);
    assert!(
        secrets.len() > 50,
        "{} secrets: are they read?",
        secrets.len()
    );
    for (line, text) in &said {
        let line = &line[..line.len().min(40)];
        assert!(!text.is_empty(), "{line}");
        for secret in &secrets {
            assert!(!text.contains(secret.as_str()), "{line}: {text}");
        }
    }
}

/// Nor does a value of the library when somebody logs it.
///
/// TO SEE THIS RED: derive `Debug` on `RevocationId`
/// (`crates/connectors/issuer/src/issuer/revocation.rs`).
#[test]
fn no_value_shows_a_token_in_a_log() {
    let lab = lab();
    let apply = &["config:apply:backend"];
    let alice = lab.account("alice", apply, NOW).expect("an account");
    let session = lab.session(&alice.token, NOW).expect("a session");
    let mandate = lab
        .mandate(&session.token, "r42", apply, HOUR, NOW)
        .expect("it");
    let member = lab.member("lb-04", NOW).expect("an instance");
    let bad_session =
        lab.issuer
            .open_session(&session.token, &admin(), &SessionRequest::default(), NOW);
    let bad_revocation = lab.issuer.revoke(
        &sozu_connector_issuer::issuer::Target::Token(alice.token.to_owned()),
        NOW,
    );
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list");
    let tokens = [
        &alice.token,
        &session.token,
        &mandate.given.token,
        &member.given.token,
    ];
    let secrets = secrets(&lab.state(), &tokens.map(|token| token.to_base64()));

    let registry = Issuer::open(&lab.state())
        .expect("it")
        .registry()
        .expect("it");
    for text in [
        format!("{alice:?} {alice:#?}"),
        format!("{session:?} {mandate:?} {member:?} {list:?}"),
        format!(
            "{bad_session:?} {}",
            bad_session.as_ref().expect_err("a refusal")
        ),
        format!(
            "{bad_revocation:?} {}",
            bad_revocation.as_ref().expect_err("a refusal")
        ),
        format!("{registry:?}"),
    ] {
        for secret in &secrets {
            assert!(!text.contains(secret.as_str()), "{text}");
        }
    }
    // The journal of a refusal has the reference alone.
    let changes = lab.changes();
    let refused = changes.iter().find(|change| change["change"] == "refused");
    let refused = refused.expect("the refused session");
    assert_eq!(refused["token"], session.issued.id.reference());
}
