//! The commands, as somebody types them: what they write, what they say and what they ask.

mod common;

use std::{fs, os::unix::fs::PermissionsExt, path::Path};

use common::{program::Program, *};
use sozu_admin_connector::{cli::Expiry, issuer::Issuer};

fn mode(path: &Path) -> u32 {
    let metadata = fs::metadata(path).expect("a file");
    metadata.permissions().mode() & 0o7777
}

/// The files of an instance and of a client are all that they need, and nobody else reads them.
#[test]
fn a_machine_gets_all_that_it_needs() {
    let program = Program::new();
    for (directory, expected) in [
        (
            "lb-03",
            &[
                "authority.pem",
                "certificate.pem",
                "jardin-1.pub",
                "revocation-list",
                "token.biscuit",
            ][..],
        ),
        ("ci", &["authority.pem", "certificate.pem"]),
    ] {
        let directory = program.path(directory);
        let entries = fs::read_dir(&directory).expect("the directory");
        let mut names: Vec<_> = entries
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .into_string()
                    .expect("text")
            })
            .collect();
        names.sort();
        assert_eq!(names, expected);
        for name in names {
            assert_eq!(mode(&directory.join(name)), 0o600);
        }
    }
    let key = program.read("lb-03/jardin-1.pub");
    assert!(key.starts_with("ed25519/") && key.len() == 73, "{key}");
    assert!(program.good("show").output.contains(key.trim()));
}

/// An account is added with what the console needs, which the command shows before it signs.
#[test]
fn an_account_is_shown_before_it_is_signed() {
    let program = Program::new();
    let said = program.good("account add alice --allow config:apply:backend --out alice.biscuit");
    let (before, after) = said.output.split_once("Wrote the token").expect("it");
    assert!(
        before.contains("holds these operations: config:apply:backend\n"),
        "{before}"
    );
    assert!(
        before.contains("desired:write:desired-revision"),
        "{before}"
    );
    assert!(after.contains("good until"), "{after}");
    assert_eq!(mode(&program.path("alice.biscuit")), 0o600);

    // What would be refused is found first, and leaves no file.
    for (line, expected) in [
        (
            "account add alice --role operator --out other",
            "the name `alice` is taken",
        ),
        (
            "account add bob --role operator --out alice.biscuit",
            "is there already",
        ),
        ("account add bob --out other", "at least one operation"),
        (
            "account add bob --role operator --expires 91d --out other",
            "90 days at most",
        ),
        (
            "account add bob --role operator --expires 2026-01-01 --out other",
            "has to end after",
        ),
        (
            "account add bob --role operator --out missing/other",
            "missing/other",
        ),
        ("account add bob --role admin --out other", "--role"),
        (
            "account add bob --allow config:write:backend --out other",
            "expected one of",
        ),
        ("account add Bob --role operator --out other", "<ACCOUNT>"),
    ] {
        let error = program.bad(line);
        assert!(error.contains(expected), "{line}: {error}");
        assert!(!program.path("other").exists());
    }
    let accounts = program.good("--json account list").json();
    assert_eq!(accounts["accounts"].as_array().map(Vec::len), Some(1));
}

/// A program reads JSON and nothing else on the standard output. What the command has to show
/// before it acts goes to the other one.
#[test]
fn a_program_reads_json() {
    let program = Program::new();
    let added = "--json account add alice --allow config:apply:backend --out alice.biscuit";
    let added = program.good(added);
    let answer = added.json();
    assert_eq!(answer["account"]["state"], "open");
    assert_eq!(
        answer["account"]["operations"],
        serde_json::json!(["config:apply:backend"])
    );
    assert!(added.error.contains("holds these operations"));

    let renewed = program
        .good("--json account renew alice --yes --out alice.biscuit")
        .json();
    assert_ne!(
        renewed["account"]["token_ref"],
        answer["account"]["token_ref"]
    );
    for line in [
        "--json show",
        "--json account show alice",
        "--json revocation-list --out list",
        "--json client-token --client ci --member lb-03 --allow config:read:backend --out ci.token",
        "--json revoke --client ci",
        "--json client-certificate --client ci --request machine.csr --out ci",
        "--json member-certificate --member lb-04 --request machine.csr --out lb-04",
        "--json account close alice --yes",
    ] {
        assert!(program.good(line).json().is_object(), "{line}");
    }
}

/// To renew or to close an account stops what its operator does: the command says what, and waits
/// for a yes.
///
/// TO SEE THIS RED: return `Ok(())` first in `Terminal::confirm`
/// (`crates/connectors/admin/src/cli.rs`).
#[test]
fn what_stops_an_operator_asks_first() {
    let program = Program::new();
    program.good("account add alice --allow config:apply:backend --out alice.biscuit");
    let token = program.read("alice.biscuit");

    for line in [
        "account renew alice --out alice.biscuit",
        "account close alice",
    ] {
        for input in ["", "no\n", "yess\n", "\n"] {
            let said = program.answer(line, input);
            assert_eq!(said.code, Some(1), "{line}, {input:?}");
            assert!(
                said.output.contains("This stops the current token"),
                "{said:?}"
            );
            assert!(said.error.contains("nothing was done"), "{said:?}");
        }
    }
    assert_eq!(program.read("alice.biscuit"), token);

    let renewed = program.answer("account renew alice --out alice.biscuit", "yes\n");
    assert_eq!(renewed.code, Some(0), "{renewed:?}");
    assert_ne!(program.read("alice.biscuit"), token);
    assert!(
        renewed.output.contains("config:apply:backend"),
        "the same operations"
    );
    let other = "account renew alice --allow config:read:backend --yes --out alice.biscuit";
    let other = program.good(other).output;
    assert!(!other.contains("config:apply:backend"), "{other}");
    assert_eq!(program.answer("account close alice", "yes\n").code, Some(0));
    assert!(
        program
            .good("account list")
            .output
            .starts_with("alice: closed")
    );
}

/// A copy of the journal from before the last list: the command finds it out from the file that it
/// is about to replace, and nothing else is signed before `restore`.
///
/// TO SEE THIS RED: read `last_known` alone, and not the former file, in `Terminal::execute`.
#[test]
fn a_restored_journal_is_found_from_the_former_list() {
    let program = Program::new();
    let client = "client-token --client ci --member lb-03 --allow config:read:backend --out token";
    program.good(client);
    let copy = program.read("state/journal.jsonl");
    let head = program.read("state/journal.head");
    program.good("revoke --token-file token");
    program.good("revocation-list --out list");
    let newest = program.read("list");
    fs::write(program.path("newest"), &newest).expect("a copy of the list");
    fs::write(program.path("state/journal.jsonl"), copy).expect("the older copy");
    fs::write(program.path("state/journal.head"), head).expect("the older copy");

    let said = program.good("revocation-list --out list");
    assert!(
        said.output.contains("1 revoked"),
        "it has what the former one named: {said:?}"
    );
    assert!(said.error.contains("issuer restore"), "{said:?}");
    assert!(program.bad(client).contains("issuer restore"));
    assert!(program.good("show").output.contains("issuer restore"));

    let said = program.answer("restore --revocation-list newest", "no\n");
    assert_eq!(said.code, Some(1));
    let said = program.answer("restore --revocation-list newest", "yes\n");
    assert_eq!(said.code, Some(0), "{said:?}");
    program.good(client);
}

/// The same with a list from elsewhere, and when an instance is renewed in its directory. The whole
/// directory of the issuer was put back, so nothing else tells that it is an older one.
///
/// TO SEE THIS RED: leave `last_known` out of `Terminal::execute`, then `compare_list` out of
/// `member_certificate`.
#[test]
fn every_list_that_a_command_reads_is_compared() {
    for line in [
        "revocation-list --out other --last-known lb-03/revocation-list",
        "member-certificate --member lb-03 --request machine.csr --out lb-03",
    ] {
        let program = Program::new();
        let files = ["state/journal.jsonl", "state/journal.head"];
        let copies = files.map(|file| program.read(file));
        program.good("member-certificate --member lb-03 --request machine.csr --out lb-03");
        for (file, copy) in files.iter().zip(copies) {
            fs::write(program.path(file), copy).expect("the older copy");
        }
        assert_eq!(program.good("--json show").json()["older_copy"], false);
        program.run(line);
        let show = program.good("--json show").json();
        assert_eq!(show["older_copy"], true, "{line}");
    }
}

/// Without the file that says where the journal ends, the command signs no list, and says what to do.
#[test]
fn a_journal_that_was_put_back_waits_for_its_restoration() {
    let program = Program::new();
    fs::remove_file(program.path("state/journal.head")).expect("removed");
    for line in [
        "revocation-list --out list",
        "member-certificate --member lb-03 --request machine.csr --out lb-03",
        "account add alice --role operator --out alice",
    ] {
        let error = program.bad(line);
        assert!(error.contains("issuer restore"), "{line}: {error}");
    }
    let show = program.good("show").output;
    assert!(show.contains("issuer restore"), "{show}");
    let said = program.good("restore --revocation-list lb-03/revocation-list --yes");
    assert!(said.output.contains("knows this list already"), "{said:?}");
    program.good("revocation-list --out list");
}

/// The list that a command finds in its own `--out` is not the newest one: what was revoked after it
/// would be given back. Nobody said that it is, so the issuer signs no list from it.
///
/// TO SEE THIS RED: set `older_copy` to `false` when `RestorationFound` applies
/// (`crates/connectors/admin/src/issuer/registry.rs`).
#[test]
fn the_former_list_of_an_older_copy_signs_nothing() {
    let program = Program::new();
    let client = "client-token --client ci --member lb-03 --allow config:read:backend --out token";
    let copy = program.read("state/journal.jsonl");
    program.good(client);
    program.good("revocation-list --out list");
    program.good("member-certificate --member lb-03 --request machine.csr --out lb-03");
    program.good("revoke --client ci");
    program.good("revocation-list --out newest");
    fs::write(program.path("state/journal.jsonl"), copy).expect("the older copy");

    let commands = [
        "revocation-list --out list",
        "member-certificate --member lb-03 --request machine.csr --out lb-03",
        "revocation-list --out other",
    ];
    for line in commands.iter().chain(&commands) {
        let error = program.bad(line);
        assert!(error.contains("issuer restore"), "{line}: {error}");
    }
    program.good("restore --revocation-list newest --yes");
    let said = program.good("revocation-list --out list");
    assert!(said.output.contains("1 revoked"), "{said:?}");
}

/// The account was narrowed after the copy. Its journal does not know it, so what it says of the
/// account is not what somebody decided last: to renew it takes its operations and its limit.
///
/// TO SEE THIS RED: remove `Error::Forgotten` from `Terminal::account`
/// (`crates/connectors/admin/src/cli.rs`).
#[test]
fn a_restored_account_takes_back_no_former_right() {
    let program = Program::new();
    program.good("account add alice --role operator --out alice");
    program.good("account add bob --role operator --out bob");
    let copy = program.read("state/journal.jsonl");
    program.good(
        "account renew alice --allow config:read:backend --backend-cluster shop-web --yes --out alice",
    );
    program.good("revocation-list --out list");
    fs::write(program.path("state/journal.jsonl"), copy).expect("the older copy");
    program.good("restore --revocation-list list --yes");

    let renew = |options: &str| format!("account renew alice --yes --out alice {options}");
    for options in [
        "",
        "--allow config:read:backend",
        "--role operator",
        "--backend-cluster shop-web",
        "--all-backend-clusters",
    ] {
        let error = program.bad(&renew(options));
        assert!(error.contains("issuer restore"), "{options}: {error}");
    }
    program.good(&renew(
        "--allow config:read:backend --backend-cluster shop-web",
    ));
    program.good(&renew(""));
    let alice = program.good("--json account show alice").json();
    assert_eq!(
        alice["only_backend_clusters"],
        serde_json::json!(["shop-web"])
    );
    program.good("account renew bob --yes --out bob");
}

/// A backend cluster can have the name `all`, which is not the same as no limit.
///
/// TO SEE THIS RED: take the backticks out of `limit_text` (`crates/connectors/admin/src/cli.rs`).
#[test]
fn a_backend_cluster_called_all_is_a_limit() {
    let program = Program::new();
    let limited = "account add alice --role operator --backend-cluster all --out alice";
    let said = program.good(limited).output;
    assert!(
        said.contains("`all`") && !said.contains("no limit"),
        "{said}"
    );
    let said = program
        .good("account add bob --role operator --out bob")
        .output;
    assert!(said.contains("no limit"), "{said}");
}

/// JSON goes to a terminal too, and it lets the characters after U+007F through. One of them starts
/// the same orders as an escape.
///
/// TO SEE THIS RED: give what `serde_json` writes in `json_text`
/// (`crates/connectors/admin/src/cli.rs`).
#[test]
fn the_json_orders_nothing_to_a_terminal() {
    let program = Program::new();
    let wanted = "shop\u{9b}31mred";
    let state = program.path("state");
    let mut request = account_request("alice", &["config:apply:backend"], u64::MAX >> 1);
    request.expires_at = NOW + 30 * DAY;
    request.only_backend_clusters = backend_clusters(&[wanted]);
    let issuer = Issuer::open(&state).expect("the issuer");
    issuer.open_account(&request, NOW).expect("an account");

    for line in ["account show alice", "--json account show alice"] {
        let said = program.good(line);
        let orders = |c: char| c.is_control() && c != '\n';
        assert!(!said.output.contains(orders), "{line}: {said:?}");
    }
    let shown = program.good("--json account show alice").json();
    assert_eq!(shown["only_backend_clusters"], serde_json::json!([wanted]));
}

/// A mistake in `--out` loses nothing: a token takes the place of a token, whoever signed it, and of
/// no other file.
///
/// TO SEE THIS RED: give `Delivery::replacing` to every path in `over_a_token`
/// (`crates/connectors/admin/src/cli.rs`).
#[test]
fn a_token_takes_the_place_of_a_token_only() {
    let program = Program::new();
    let client = "client-token --client ci --member lb-03 --allow config:read:backend --out";
    program.good(&format!("{client} token"));
    program.good(&format!("{client} token"));
    program.good("revocation-list --out list");
    for (name, content) in [
        ("precious.key", "-----BEGIN PRIVATE KEY-----".to_owned()),
        ("number", "AAAA".to_owned()),
        ("list", program.read("list")),
    ] {
        fs::write(program.path(name), &content).expect("a file");
        let signed = program.read("state/journal.jsonl");
        let error = program.bad(&format!("{client} {name}"));
        assert!(error.contains("it is no token"), "{name}: {error}");
        assert_eq!(program.read(name), content);
        assert_eq!(program.read("state/journal.jsonl"), signed, "{name}");
    }
    // As `mktemp` leaves it.
    fs::write(program.path("empty"), "").expect("a file");
    program.good(&format!("{client} empty"));
    assert!(!program.read("empty").is_empty());
}

/// What a command writes for somebody never takes the place of a file of the issuer, and never goes
/// where another account could change it.
///
/// TO SEE THIS RED: remove `refuse_inside`, then `create_directory_for_others`, from the commands
/// (`crates/connectors/admin/src/cli.rs`).
#[test]
fn what_is_given_goes_elsewhere_and_to_nobody_else() {
    let program = Program::new();
    program.good("account add alice --role operator --out alice");
    std::os::unix::fs::symlink(program.path("state"), program.path("link")).expect("a link");
    let key = program.read("state/root-1.key");
    for line in [
        "client-token --client ci --member lb-03 --allow config:read:backend --out state/root-1.key",
        "client-token --client ci --member lb-03 --allow config:read:backend --out link/root-1.key",
        "account renew alice --yes --out state/../state/journal.jsonl",
        "account add bob --role operator --out state/bob",
        "revocation-list --out state/list",
        "member-certificate --member lb-03 --request machine.csr --out state",
        "client-certificate --client ci --request machine.csr --out state/new",
    ] {
        let error = program.bad(line);
        assert!(error.contains("directory of the issuer"), "{line}: {error}");
    }
    // Once `nothing` exists, this path leads to the directory of the issuer.
    for out in ["nothing/../state", "nothing/../state/new"] {
        let line = format!("client-certificate --client ci --request machine.csr --out {out}");
        let error = program.bad(&line);
        assert!(error.contains(".."), "{line}: {error}");
    }
    assert_eq!(program.read("state/root-1.key"), key);
    assert!(!program.path("state/new").exists());
    assert!(!program.path("state/certificate.pem").exists());

    let open = program.path("open");
    fs::create_dir(&open).expect("a directory");
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).expect("opened");
    for line in [
        "member-certificate --member lb-03 --request machine.csr --out open",
        "client-certificate --client ci --request machine.csr --out open",
    ] {
        let error = program.bad(line);
        assert!(error.contains("other accounts can use"), "{line}: {error}");
    }
    assert_eq!(fs::read_dir(&open).expect("it").count(), 0);
}

/// No name takes the place of another file.
#[test]
fn a_client_can_have_any_name() {
    let program = Program::new();
    program.good("client-certificate --client authority --request machine.csr --out authority");
    let certificate = program.read("authority/certificate.pem");
    assert_ne!(certificate, program.read("authority/authority.pem"));
}

/// Somebody leaves the question open, and the account is renewed with fewer operations. The late
/// `yes` gives nothing back, and nothing is left in the directory of the token while it waits.
///
/// TO SEE THIS RED: give `None` to `renew_account`, or prepare the file before the question, in
/// `Terminal::account`.
#[test]
fn a_late_yes_does_not_undo_what_came_before() {
    let program = Program::new();
    program.good("account add alice --allow config:apply:backend --out alice");
    let entries = || fs::read_dir(program.directory.path()).expect("it").count();
    let before = entries();
    let said = program.answer_late("account renew alice --out alice", || {
        assert_eq!(entries(), before, "no file waits for its name");
        program.good("account renew alice --allow config:read:backend --yes --out alice");
    });
    assert_eq!(said.code, Some(1), "{said:?}");
    assert!(said.error.contains("changed while"), "{said:?}");
    let alice = program.good("account show alice").output;
    assert!(!alice.contains("config:apply:backend"), "{alice}");
}

/// An account stays kept to its backend clusters when it is renewed, until somebody says otherwise.
/// What it holds for nothing is said before it is signed.
///
/// TO SEE THIS RED: leave the former ones out of `account renew`, then `of_no_use` out of
/// `operations_text` (`crates/connectors/admin/src/cli.rs`).
#[test]
fn a_limit_stays_until_somebody_changes_it() {
    let program = Program::new();
    let limit = || program.good("--json account show alice").json()["only_backend_clusters"].take();
    let said = program.good(
        "account add alice --role operator --backend-cluster shop-web --backend-cluster shop-api \
         --out alice",
    );
    assert!(said.output.contains("`shop-api`, `shop-web`"), "{said:?}");
    let (_, useless) = (said.output.split_once("refused to it all the same")).expect("a warning");
    let useless = useless.lines().next().expect("a line");
    assert!(useless.contains("config:apply:listener"), "{useless}");
    assert!(!useless.contains("config:apply:backend"), "{useless}");
    assert_eq!(limit(), serde_json::json!(["shop-api", "shop-web"]));

    for (options, expected) in [
        ("", serde_json::json!(["shop-api", "shop-web"])),
        ("--backend-cluster bank", serde_json::json!(["bank"])),
        ("--all-backend-clusters", serde_json::Value::Null),
    ] {
        program.good(&format!("account renew alice {options} --yes --out alice"));
        assert_eq!(limit(), expected, "{options}");
    }
    let both = "account renew alice --all-backend-clusters --backend-cluster bank --out alice";
    assert!(program.bad(both).contains("cannot be used with"));

    let said = program.good(
        "client-token --client ci --member lb-03 --allow config:apply:listener \
         --backend-cluster shop-web --out token",
    );
    assert!(
        said.output.contains("backend clusters: `shop-web`"),
        "{said:?}"
    );
    assert!(
        said.output.contains("refused to it all the same"),
        "{said:?}"
    );
}

/// A certificate goes on: who revokes after a theft has to read it.
#[test]
fn to_revoke_says_that_the_certificate_goes_on() {
    let program = Program::new();
    for line in ["revoke --member lb-03", "revoke --client ci"] {
        let said = program.good(line).output;
        assert!(said.contains("use another name"), "{line}: {said}");
    }
}

/// The list goes over a list, and over nothing else that somebody names by mistake.
#[test]
fn a_list_takes_the_place_of_a_list() {
    let program = Program::new();
    fs::write(program.path("notes"), "what I have to do\n").expect("a file");
    let error = program.bad("revocation-list --out notes");
    assert!(error.contains("is not a revocation list"), "{error}");
    assert_eq!(program.read("notes"), "what I have to do\n");
    for out in ["/dev/stdout", "."] {
        let error = program.bad(&format!("revocation-list --out {out}"));
        assert!(error.contains("is not a regular file"), "{error}");
    }
}

/// One target, and a word for each that is unknown.
#[test]
fn something_is_revoked_by_one_name() {
    let program = Program::new();
    fs::write(program.path("garbage"), "not a token\n").expect("a file");
    for (line, expected) in [
        ("revoke", "--client"),
        ("revoke --client ci --member lb-03", "cannot be used with"),
        ("revoke --client other", "has this name: `other`"),
        ("revoke --client Other", "the value of `--client`"),
        (
            "revoke --token-ref 0011223344556677",
            "has this name: `0011223344556677`",
        ),
        ("revoke --token-ref 0011", "expected 16 hexadecimal digits"),
        ("revoke --mandate 0011", "expected `mdt-`"),
        (
            "revoke --token-file garbage",
            "garbage is not a token in base64url",
        ),
        ("revoke --token-file missing", "failed to read 'missing'"),
    ] {
        let error = program.bad(line);
        assert!(error.contains(expected), "{line}: {error}");
    }
    let said = program.good("revoke --member lb-03");
    assert!(said.output.contains("member:lb-03"), "{said:?}");
    assert!(
        said.output.contains("issuer revocation-list"),
        "how the instances know it"
    );
    let said = program.good("revoke --member lb-03");
    assert!(said.output.starts_with("Nothing to revoke"), "{said:?}");
}

#[test]
fn an_end_is_a_duration_or_a_date() {
    for (text, expected) in [
        ("30d", Expiry::After(30 * 24 * 3600)),
        ("12h", Expiry::After(12 * 3600)),
        ("45m", Expiry::After(45 * 60)),
        ("90s", Expiry::After(90)),
        ("2027-02-28", Expiry::At(1_803_772_800)),
        ("2027-02-28T18:00:00Z", Expiry::At(1_803_837_600)),
        ("2027-02-28T18:00:00+01:00", Expiry::At(1_803_834_000)),
    ] {
        assert_eq!(text.parse(), Ok(expected), "{text}");
    }
    for bad in [
        "",
        "d",
        "30",
        "-1d",
        "+1d",
        "1.5h",
        "30 d",
        "99999999999999999999d",
        "213503982334602d",
        "2027-02-30",
        "28/02/2027",
        "1969-01-01",
        "é",
    ] {
        assert!(bad.parse::<Expiry>().is_err(), "{bad}");
    }
}

/// When the line of the journal cannot be written, nobody gets the token, and the next command finds
/// the journal as it was.
///
/// TO SEE THIS RED: ignore what `append` answers in `Journal::transaction`
/// (`crates/connectors/admin/src/issuer/journal.rs`).
#[test]
fn no_token_leaves_before_its_line_is_written() {
    let program = Program::new();
    let account = |name: &str| format!("account add {name} --role operator --out {name}.biscuit");
    // A journal that is longer than the file of a token.
    for index in 0..4 {
        program.good(&account(&format!("user-{index}")));
    }
    let token = fs::metadata(program.path("user-0.biscuit")).expect("it");
    let before = program.read("state/journal.jsonl");
    let blocks = before.len() / 512;
    assert!(token.len() < (blocks * 512) as u64, "{} bytes", token.len());

    let said = program.short_of_disk(blocks, &account("alice"));
    assert_eq!(said.code, Some(1), "{said:?}");
    assert!(
        said.error.contains("nothing was signed nor revoked"),
        "{said:?}"
    );
    assert!(!program.path("alice.biscuit").exists(), "no token");
    assert_eq!(program.read("state/journal.jsonl"), before);
    program.good(&account("alice"));
}
