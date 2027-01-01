//! What the holder of a token does with it, as somebody types the commands: read what it allows, and
//! make one that does less. What a service decides on it is asked of the policies of the contract.

mod common;

use std::{fs, os::unix::fs::PermissionsExt, time::SystemTime};

use biscuit_auth::{Biscuit, UnverifiedBiscuit};
use common::{program::Program, *};
use data_encoding::BASE64URL_NOPAD;
use serde_json::json;
use sozu_connector_contract::{
    biscuit::{PrivateKey, Token},
    types::SignedList,
};
use sozu_connector_issuer::issuer::Issuer;

const SIGN: &str = "client-token --client ci --member lb-03 --member lb-04 \
                    --allow config:read:backend --allow config:apply:backend \
                    --allow config:read:frontend --allow config:apply:listener --out ci.biscuit";

/// An issuer whose client `ci` has a token for two instances, in `ci.biscuit`.
fn program() -> Program {
    let program = Program::new();
    program.good("member-certificate --member lb-04 --request machine.csr --out lb-04");
    program.good(SIGN);
    program
}

/// The program reads the clock of the machine.
fn now() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.expect("after 1970").as_secs()
}

fn token(program: &Program, file: &str) -> Token {
    Token::from_base64(program.read(file).trim()).expect("a token")
}

fn write(program: &Program, file: &str, token: &[u8]) {
    let text = BASE64URL_NOPAD.encode(token);
    fs::write(program.path(file), text).expect("a file");
}

/// `lb-03`, with the last list of the issuer.
fn instance(program: &Program) -> Instance {
    let mut instance = Instance::of(&Issuer::open(&program.path("state")).expect("the issuer"));
    program.good("revocation-list --out list");
    let list = BASE64URL_NOPAD.decode(program.read("list").trim().as_bytes());
    let list = SignedList::from(list.expect("base64url"));
    instance.take(&list, now()).expect("the list");
    instance
}

/// The new token does what the command said, for the same client, and the first one does as before.
///
/// TO SEE THIS RED: leave one of the four fields of `Reduction` empty in `execute`
/// (`crates/connectors/issuer/src/cli/token.rs`).
#[test]
fn a_client_gives_a_script_less_than_it_holds() {
    let program = program();
    let said = program.good(
        "token attenuate --token-file ci.biscuit --member lb-03 --allow config:read:backend \
         --allow config:apply:listener --backend-cluster shop-web --expires 10m --out script",
    );
    for expected in [
        "Services: `http:lb-03`\n",
        "Operations: config:read:backend, config:apply:listener\n",
        "Backend clusters: `shop-web`\n",
        "Shown by: the certificate of `client:ci`\n",
        "Reductions: 1\n",
        "reach every backend cluster: config:apply:listener\n",
    ] {
        assert!(said.output.contains(expected), "{expected}: {said:?}");
    }
    let mode = fs::metadata(program.path("script")).expect("a file");
    assert_eq!(mode.permissions().mode() & 0o7777, 0o600);

    let (instance, ci) = (instance(&program), certificate("client:ci"));
    let (first, script) = (token(&program, "ci.biscuit"), token(&program, "script"));
    let (soon, late) = (now(), now() + 601);
    let refused = |code: &str| Err(vec![format!("attenuation:block-1:{code}")]);
    for (operation, cluster, at, expected) in [
        ("config:read:backend", "shop-web", soon, Ok(())),
        (
            "config:read:backend",
            "blog",
            soon,
            refused("backend_cluster"),
        ),
        (
            "config:apply:backend",
            "shop-web",
            soon,
            refused("right_due"),
        ),
        (
            "config:read:frontend",
            "shop-web",
            soon,
            refused("right_due"),
        ),
        ("config:read:backend", "shop-web", late, refused("time")),
    ] {
        let ask = |token| instance.ask_about(&[cluster], token, &ci, operation, at);
        assert_eq!(ask(&script), expected, "{operation} on {cluster}");
        assert_eq!(ask(&first), Ok(()), "{operation} on {cluster}");
    }
    let other = certificate("client:other");
    let stolen = instance.ask_about(&["shop-web"], &script, &other, "config:read:backend", soon);
    assert_eq!(
        stolen,
        Err(vec!["check:bearer".to_owned(), "check:holder".to_owned()])
    );

    program.good("token attenuate --token-file ci.biscuit --member lb-04 --out elsewhere");
    let elsewhere = token(&program, "elsewhere");
    let asked = instance.ask(&elsewhere, &ci, "config:read:backend", soon);
    assert_eq!(asked, refused("service_audience"));
}

/// Somebody who found the token of a script is enough to stop it, and the token that it came from.
#[test]
fn to_revoke_a_reduced_token_revokes_the_first_one() {
    let program = program();
    program.good("token attenuate --token-file ci.biscuit --expires 10m --out script");
    let reference = |file: &str| {
        let shown = program.good(&format!("--json token show --token-file {file}"));
        shown.json()["token_ref"].clone()
    };
    assert_eq!(reference("script"), reference("ci.biscuit"));
    let revoked = program.good("--json revoke --token-file script").json();
    assert_eq!(revoked["revoked"][0]["token_ref"], reference("script"));

    let (instance, ci) = (instance(&program), certificate("client:ci"));
    for file in ["script", "ci.biscuit"] {
        let token = token(&program, file);
        let asked = instance.ask(&token, &ci, "config:read:backend", now());
        assert_eq!(asked, Err(vec!["revoked:block-0".to_owned()]), "{file}");
    }
}

/// A reduction to what the token does not hold would open nothing, and its holder would find out from
/// a refusal of the instance.
///
/// TO SEE THIS RED: remove each refusal of `check` (`crates/connectors/issuer/src/cli/token.rs`).
#[test]
fn what_would_open_nothing_is_not_written() {
    let program = program();
    program.good(
        "token attenuate --token-file ci.biscuit --member lb-03 --allow config:read:backend \
         --backend-cluster shop-web --expires 1h --out script",
    );
    program.good("account add alice --role operator --out alice");
    for (arguments, expected) in [
        ("ci.biscuit --member lb-05", "the instance `http:lb-05`"),
        (
            "ci.biscuit --allow config:read:limit",
            "hold config:read:limit",
        ),
        ("ci.biscuit --allow config:write:backend", "expected one of"),
        ("ci.biscuit --expires 25h", "the token ends at"),
        ("ci.biscuit --expires 0s", "an end that is past"),
        ("ci.biscuit --expires 2027-01-01", "an end that is past"),
        ("ci.biscuit", "--member <MEMBERS>|--allow <ALLOW>"),
        ("script --member lb-04", "the instance `http:lb-04`"),
        (
            "script --allow config:apply:backend",
            "config:apply:backend",
        ),
        (
            "script --backend-cluster blog",
            "the backend cluster `blog`",
        ),
        ("script --expires 2h", "the token ends at"),
        (
            "ci.biscuit --backend-cluster a;b",
            "is not made of words of letters, digits and",
        ),
        ("alice --expires 1h", "renew the account with fewer"),
        ("lb-03/token.biscuit --expires 1h", "of type `service`"),
        ("machine.csr --expires 1h", "is not a token in base64url"),
        ("missing --expires 1h", "missing"),
    ] {
        let line = format!("token attenuate --out other --token-file {arguments}");
        let error = program.bad(&line);
        assert!(error.contains(expected), "{line}: {error}");
        assert!(!program.path("other").exists(), "{line}");
    }
}

/// Nobody can make the first token again from the one of a script, nor the token of an account from
/// anything.
///
/// TO SEE THIS RED: remove the refusal `WouldBeLost` of `execute`
/// (`crates/connectors/issuer/src/cli/token.rs`).
#[test]
fn a_reduction_takes_the_place_of_another_one_only() {
    let program = program();
    program.good("token attenuate --token-file ci.biscuit --expires 1h --out script");
    program.good("token attenuate --token-file script --expires 50m --out twice");
    program.good("account add alice --role operator --out alice");
    program.good("client-certificate --client dash --request machine.csr --out dash-certificate");
    program.good(
        &SIGN
            .replace("client ci", "client dash")
            .replace("ci.biscuit", "dash"),
    );
    program.good("token attenuate --token-file dash --expires 1h --out of-dash");
    program.good("token attenuate --token-file of-dash --expires 50m --out of-dash-twice");
    fs::write(program.path("notes"), "what I have to do").expect("a file");
    fs::hard_link(program.path("script"), program.path("link")).expect("a link");
    for (out, expected) in [
        ("script", "would be lost"),
        ("./lb-03/../script", "would be lost"),
        ("link", "would be lost"),
        ("ci.biscuit", "would be lost"),
        ("alice", "would be lost"),
        ("lb-03/token.biscuit", "would be lost"),
        ("of-dash-twice", "would be lost"),
        ("notes", "it is no token"),
    ] {
        let former = program.read(out);
        let line = format!("token attenuate --token-file script --expires 1m --out {out}");
        let error = program.bad(&line);
        assert!(error.contains(expected), "{line}: {error}");
        assert_eq!(program.read(out), former, "{line}");
    }

    // The same command again, and with the next token of the client.
    for from in ["ci.biscuit", "renewed"] {
        program.good(&SIGN.replace("ci.biscuit", "renewed"));
        for out in ["script", "twice"] {
            let former = program.read(out);
            let line = format!("token attenuate --token-file {from} --expires 1m --out {out}");
            program.good(&line);
            assert_ne!(program.read(out), former, "{line}");
        }
    }

    // As `mktemp` leaves it.
    fs::write(program.path("empty"), "").expect("a file");
    program.good("token attenuate --token-file ci.biscuit --expires 1m --out empty");

    let pasted = program.read("ci.biscuit");
    let line = "token attenuate --token-file ci.biscuit --expires 1m --out";
    let error = program.bad(&format!("{line} {}", pasted.trim()));
    assert!(error.contains("and not what it holds"), "{error}");
    assert!(!error.contains(&pasted[..40]), "{error}");
}

/// A token takes three reductions, and each can only take.
#[test]
fn a_token_is_reduced_three_times() {
    let program = program();
    for (from, to, minutes) in [("ci.biscuit", "1", 50), ("1", "2", 40), ("2", "3", 30)] {
        program.good(&format!(
            "token attenuate --token-file {from} --expires {minutes}m --out {to}"
        ));
    }
    let error = program.bad("token attenuate --token-file 3 --expires 20m --out 4");
    assert!(error.contains("takes no more reduction"), "{error}");
    assert!(!program.path("4").exists());
    let shown = program.good("--json token show --token-file 3").json();
    assert_eq!(shown["reductions"], 3);

    // One that is too long gets another answer, because something can be done about it.
    let clusters: Vec<_> = (0..40)
        .map(|n| format!("--backend-cluster shop-{n}"))
        .collect();
    let line = format!(
        "token attenuate --token-file ci.biscuit --out 5 {}",
        clusters.join(" ")
    );
    let error = program.bad(&line);
    assert!(error.contains("too much for one reduction"), "{error}");
    assert!(!program.path("5").exists());
}

/// What a token says is worth the signature that somebody checked, so the command says which.
///
/// TO SEE THIS RED: give `Signature::Good` without `is_signed_by`
/// (`crates/connectors/issuer/src/cli/token.rs`).
#[test]
fn a_token_is_shown_with_what_is_known_of_it() {
    let program = program();
    program.good("token attenuate --token-file ci.biscuit --member lb-03 --out script");
    let shown = program.good("--json token show --token-file script").json();
    let expires_at = shown["expires_at"].clone();
    assert_eq!(
        shown,
        json!({
            "token_ref": shown["token_ref"],
            "token_type": "client",
            "subject": "client:ci",
            "root_key": 1,
            "signature": "not_checked",
            "holders": ["client:ci"],
            "lb_clusters": ["jardin"],
            "audiences": ["http:lb-03"],
            "operations": [
                "config:read:frontend",
                "config:read:backend",
                "config:apply:listener",
                "config:apply:backend",
            ],
            "only_backend_clusters": null,
            "expires_at": expires_at,
            "over": false,
            "reductions": 1,
            "unknown_restrictions": 0,
        })
    );
    for file in ["script", "ci.biscuit", "lb-03/token.biscuit"] {
        let line = format!("token show --token-file {file}");
        let said = program.good(&line).output;
        assert!(said.contains("Signature: not checked"), "{said}");
        assert!(said.contains("whether the token is revoked"), "{said}");
        let said = program.good(&format!("{line} --root-key lb-03/jardin-1.pub"));
        assert!(said.output.contains("Signature: good\n"), "{said:?}");
    }

    // Somebody changed the last block, which the root key does not sign.
    let mut changed = token(&program, "script").as_bytes().to_vec();
    let found = changed.windows(5).rposition(|bytes| bytes == b"lb-03");
    changed[found.expect("the instance") + 4] = b'4';
    write(&program, "changed", &changed);
    program.good("token show --token-file changed");
    let error = program.bad("token show --token-file changed --root-key lb-03/jardin-1.pub");
    assert!(error.contains("not signed with this root key"), "{error}");

    // Another issuer signed it, or somebody changed the key that was given.
    let other = Program::new();
    fs::copy(other.path("lb-03/jardin-1.pub"), program.path("other.pub")).expect("a copy");
    let error = program.bad("token show --token-file script --root-key other.pub");
    assert!(error.contains("not signed with this root key"), "{error}");
    for file in ["machine.csr", "state/root-1.key", "ci.biscuit"] {
        let error = program.bad(&format!("token show --token-file script --root-key {file}"));
        assert!(
            error.contains("is not a public root key"),
            "{file}: {error}"
        );
    }

    let bearer = "client-token --client dash --member lb-03 --allow config:read:backend --bearer \
                  --backend-cluster all --out dash";
    program.good(bearer);
    let said = program.good("token show --token-file dash").output;
    assert!(said.contains("Shown by: anyone who has it\n"), "{said}");
    assert!(said.contains("Backend clusters: `all`\n"), "{said}");
    let said = program.good("token attenuate --token-file dash --expires 10m --out less");
    assert!(
        said.output.contains("Shown by: anyone who has it\n"),
        "{said:?}"
    );

    // Its holder closed it to any other block.
    let sealed = UnverifiedBiscuit::from(token(&program, "script").as_bytes());
    let sealed = sealed.and_then(|token| token.seal()).expect("sealed");
    write(&program, "sealed", &sealed.to_vec().expect("bytes"));
    program.good("token show --token-file sealed --root-key lb-03/jardin-1.pub");
    let error = program.bad("token attenuate --token-file sealed --expires 1m --out other");
    assert!(error.contains("takes no more reduction"), "{error}");
}

/// Sōzu takes any character in the name of a backend cluster, and the issuer does too.
#[test]
fn the_names_of_sozu_are_shown_as_they_are() {
    let program = program();
    let sign = |name: &str| {
        let (command, rest) = SIGN.split_once(' ').expect("a command");
        program.good_with(&[command, "--backend-cluster", name], rest);
    };
    sign("a`, `b");
    let said = program.good("token show --token-file ci.biscuit").output;
    let clusters = "Backend clusters: `a\\`, \\`b`\n";
    assert!(said.contains(clusters), "{said}");
    let said = program.good("token attenuate --token-file ci.biscuit --expires 1h --out less");
    assert!(said.output.contains(clusters), "{said:?}");
    let unread = "1 of its restrictions are not known to this command: it allows less";
    assert!(said.output.contains(unread), "{said:?}");

    sign("a\"b");
    for line in [
        "token show --token-file ci.biscuit",
        "token attenuate --token-file ci.biscuit --expires 1h --out other",
    ] {
        let error = program.bad(line);
        assert!(
            error.contains("a name with a quote, a backslash"),
            "{error}"
        );
    }
}

/// The holder of a token can have got it from anybody, and what it says goes to a terminal.
#[test]
fn a_token_of_a_stranger_is_read_with_care() {
    let program = program();
    let source = |subject: &str, expires_at: &str| {
        format!(
            "schema(1); lb_cluster(\"jardin\"); token_type(\"client\"); subject(\"{subject}\"); \
             holder(\"bearer\"); audience(\"http:lb-03\"); right(\"config:read\", \"backend\"); \
             expires_at({expires_at});"
        )
    };
    let sign = |source: &str| {
        let token = Biscuit::builder().code(source).expect("Datalog");
        token.build(&PrivateKey::new()).expect("a token")
    };
    let far = "2099-01-01T00:00:00Z";
    let good = sign(&source("client:dash", far));
    write(&program, "good", &good.to_vec().expect("bytes"));
    let said = program.good("token show --token-file good").output;
    assert!(
        said.contains("It needs the public root key, with"),
        "{said}"
    );

    let hidden = sign(&source("client:\u{202e}dash", far));
    write(&program, "hidden", &hidden.to_vec().expect("bytes"));
    let said = program.good("token show --token-file hidden").output;
    assert!(said.contains("`client:\\u{202e}dash`"), "{said}");

    let over = sign(&source("client:dash", "2026-12-31T23:00:00Z"));
    write(&program, "over", &over.to_vec().expect("bytes"));
    let said = program.good("token show --token-file over").output;
    assert!(
        said.contains("Over since: 2026-12-31T23:00:00Z\n"),
        "{said}"
    );
    let error = program.bad("token attenuate --token-file over --member lb-03 --out other");
    assert!(error.contains("over since 2026-12-31T23:00:00Z"), "{error}");

    for (name, source) in [
        ("escape", source("client:\u{1b}[2Kdash", far)),
        (
            "quote",
            source("client:dash\\\"); right(\\\"state:export", far),
        ),
        (
            "another fact",
            source("client:dash", far) + "only_member(\"lb-04\");",
        ),
        (
            "another right",
            source("client:dash", far) + "right(\"all\", \"all\");",
        ),
        (
            "two ends",
            source("client:dash", far) + "expires_at(2026-01-01T00:00:00Z);",
        ),
        (
            "no end",
            source("client:dash", far).replace("expires_at(2099-01-01T00:00:00Z);", ""),
        ),
    ] {
        write(&program, "token", &sign(&source).to_vec().expect("bytes"));
        let error = program.bad("token show --token-file token");
        let expected = match name {
            "escape" | "quote" => "holds a name with a quote, a backslash or a control character",
            _ => "holds no token that this version reads",
        };
        assert!(error.contains(expected), "{name}: {error}");
        assert!(!error.contains("dash"), "{name}: {error}");
    }

    // A block that the command does not know can take away all that it shows.
    let by_hand = UnverifiedBiscuit::from(token(&program, "ci.biscuit").as_bytes());
    let block = biscuit_auth::builder::BlockBuilder::new().code("check if operation(\"none\");");
    let by_hand = by_hand.and_then(|token| token.append(block.expect("a block")));
    let by_hand = by_hand.and_then(|token| token.to_vec()).expect("a token");
    write(&program, "by-hand", &by_hand);
    let said = program.good("token show --token-file by-hand").output;
    assert!(
        said.contains("1 of its restrictions are not known"),
        "{said}"
    );
    assert!(!said.contains("check if"), "{said}");
    let line = "--json token attenuate --token-file by-hand --expires 1h --out less";
    let said = program.good(line).json();
    assert_eq!(said["token"]["unknown_restrictions"], 1);
    assert_eq!(said["token"]["reductions"], 2);
}
