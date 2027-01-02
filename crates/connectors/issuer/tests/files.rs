//! What the issuer does of its files: who may read them, and what a crash or a mistake leaves.

mod common;

use std::{
    fs::{self, OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

use common::*;
use sozu_connector_issuer::issuer::{Error, Issuer, Target, files, journal};

const APPLY: &[&str] = &["config:apply:backend"];

fn mode(path: &Path) -> u32 {
    let metadata = fs::symlink_metadata(path).expect("a file");
    metadata.permissions().mode() & 0o7777
}

/// Somebody puts an older copy of the journal in the place of this one, and leaves the file that says
/// where the last one ended. Only the journal that holds this very end there is the last one, or
/// goes on from it.
///
/// TO SEE THIS RED: in `Journal::content` (`crates/connectors/issuer/src/issuer/journal.rs`), take any
/// head, then any journal of its length.
#[test]
fn the_journal_has_to_hold_its_end() {
    let lab = lab();
    let is_older = || lab.issuer.registry().expect("a journal").older_copy;
    let (before, before_head) = lab.copy();
    lab.account("alice", APPLY, NOW).expect("an account");
    let (alice, alice_head) = lab.copy();
    assert!(!is_older());
    lab.put_back(&before, Some(&alice_head));
    assert!(is_older(), "the head is ahead");

    // Another transaction, whose line has the same length.
    lab.put_back(&before, Some(&before_head));
    assert!(!is_older());
    lab.account("carol", APPLY, NOW).expect("an account");
    let (carol, carol_head) = lab.copy();
    assert_eq!(alice.len(), carol.len());
    lab.put_back(&alice, Some(&carol_head));
    let refused = lab.issuer.registry();
    assert!(
        matches!(refused, Err(Error::Journal(journal::Error::Changed(_)))),
        "another line ends there: {refused:?}"
    );

    for head in [&b""[..], b"{}", &alice_head[..alice_head.len() - 1]] {
        lab.put_back(&alice, Some(head));
        assert!(is_older(), "the head says nothing");
    }
    // A crash between the line and its head leaves the former one, which this journal holds.
    lab.put_back(&alice, Some(&before_head));
    assert!(!is_older());
}

/// One digit of an identifier that the journal revokes changes. Each line still reads, and the next
/// list would name a token that nobody has in the place of the revoked one. `issuer restore` would
/// take this for the truth, so nothing goes on before another copy is there.
///
/// TO SEE THIS RED: compare the lengths alone in `Head::is_in`, then give `true` instead of
/// `Error::Changed` in `Journal::content`.
#[test]
fn a_digit_that_changes_in_the_journal_is_seen() {
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    lab.client_token("ci", APPLY, false, NOW).expect("a token");
    (lab.issuer.revoke(&Target::Client(name("ci")), NOW)).expect("revoked");
    lab.account("alice", APPLY, NOW).expect("an account");
    let (mut journal, head) = lab.copy();
    let revoked = b"\"change\":\"revoked\",\"id\":\"";
    let at = (journal.windows(revoked.len())).position(|window| window == revoked);
    let digit = &mut journal[at.expect("a revoked token") + revoked.len()];
    *digit = if *digit == b'0' { b'1' } else { b'0' };
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    lab.put_back(&journal, Some(&head));

    let answers = [
        lab.issuer.sign_revocation_list(NOW).map(|_| ()),
        lab.issuer.restore(&list, NOW).map(|_| ()),
        (lab.issuer.revoke(&Target::Client(name("ci")), NOW)).map(|_| ()),
    ];
    for answer in answers {
        assert!(
            matches!(answer, Err(Error::Journal(journal::Error::Changed(_)))),
            "{answer:?}"
        );
    }
}

/// Somebody revokes what they know of before they find the newest list. The older copy gets longer
/// than the journal was, and is still an older copy.
///
/// TO SEE THIS RED: leave the head of an older copy there in `Journal::append`.
#[test]
fn an_older_copy_stays_one_when_it_grows() {
    let lab = lab();
    for client in ["ci", "other"] {
        lab.client(client, NOW).expect("a certificate");
        (lab.client_token(client, APPLY, false, NOW)).expect("a token");
    }
    let (copy, _) = lab.copy();
    let newest = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    let (last, head) = lab.copy();
    lab.put_back(&copy, Some(&head));

    for client in ["ci", "other"] {
        (lab.issuer.revoke(&Target::Client(name(client)), NOW)).expect("revoked");
        let refused = lab.issuer.sign_revocation_list(NOW);
        assert!(matches!(refused, Err(Error::OlderCopy)), "{refused:?}");
    }
    assert!(fs::read(lab.journal()).expect("it").len() > last.len());
    lab.issuer.restore(&newest, NOW).expect("restored");
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list");
    assert_eq!(list.revoked, 2);
}

/// The disk has room for the line, and not for the file that says where the journal ends. Whoever
/// asked hears of it, and nothing is signed before that file is right: a copy of the journal made
/// in the meantime would pass for the last one.
///
/// TO SEE THIS RED: drop the error of `write_head` in `Journal::append`, then the one of
/// `Journal::transaction` (`crates/connectors/issuer/src/issuer/journal.rs`).
#[test]
fn an_end_that_cannot_be_written_is_an_error() {
    let lab = lab();
    let head = lab.state().join("journal.head");
    // `write_over` renames a new file, which a directory of this name refuses.
    let (_, before) = lab.copy();
    fs::remove_file(&head).expect("removed");
    let elsewhere = lab.directory.path().join("elsewhere.head");
    fs::write(&elsewhere, &before).expect("the same");
    fs::set_permissions(&elsewhere, Permissions::from_mode(0o600)).expect("closed");
    symlink(&elsewhere, &head).expect("a link");

    let refused = lab.account("alice", APPLY, NOW);
    assert!(
        matches!(refused, Err(Error::Journal(journal::Error::Unfinished(_)))),
        "{refused:?}"
    );
    let length = lab.copy().0.len();
    let refused = lab.issuer.sign_revocation_list(NOW);
    assert!(
        matches!(refused, Err(Error::Journal(journal::Error::File(_)))),
        "{refused:?}"
    );
    assert_eq!(lab.copy().0.len(), length, "nothing was signed");

    // Once it can be written, the first command does it before anything else.
    fs::remove_file(&head).expect("removed");
    fs::write(&head, &before).expect("the one of before");
    fs::set_permissions(&head, Permissions::from_mode(0o600)).expect("closed");
    let refused = lab.account("alice", APPLY, NOW);
    assert!(matches!(refused, Err(Error::NameTaken(_))), "{refused:?}");
    let (journal, now) = lab.copy();
    assert_ne!(now, before, "a refusal too writes where the journal ends");
    lab.put_back(&journal[..length - 1], Some(&now));
    assert!(lab.issuer.registry().expect("a journal").older_copy);
}

/// Everything that `init` makes is for the account of the issuer, whatever its umask.
#[test]
fn nobody_else_reads_what_the_issuer_keeps() {
    fn walk(path: &Path, found: &mut Vec<String>) {
        let expected = if path.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(mode(path), expected, "{}", path.display());
        found.push(
            path.file_name()
                .expect("a name")
                .to_string_lossy()
                .into_owned(),
        );
        if path.is_dir() {
            for entry in fs::read_dir(path).expect("a directory") {
                walk(&entry.expect("an entry").path(), found);
            }
        }
    }

    let lab = lab();
    let mut found = Vec::new();
    walk(&lab.state(), &mut found);
    found.sort();
    let expected = [
        "admin",
        "admin.key",
        "admin.pem",
        "authority.key",
        "authority.pem",
        "authority.pem",
        "issuer",
        "jardin-1.pub",
        "journal.head",
        "journal.jsonl",
        "root-1.key",
    ];
    assert_eq!(found, expected);
}

/// One right of another account, on any file or directory, and the issuer does not start.
///
/// TO SEE THIS RED: remove `refuse_rights_under` from `Issuer::open`.
#[test]
fn files_that_others_can_use_stop_the_issuer() {
    let lab = lab();
    for (name, good) in [
        ("", 0o700),
        ("root-1.key", 0o600),
        ("authority.key", 0o600),
        ("authority.pem", 0o600),
        ("journal.jsonl", 0o600),
        ("admin", 0o700),
        ("admin/admin.key", 0o600),
    ] {
        let path = lab.state().join(name);
        for right in [0o040, 0o020, 0o010, 0o004, 0o002, 0o001] {
            fs::set_permissions(&path, Permissions::from_mode(good | right)).expect("opened");
            let refused = Issuer::open(&lab.state()).err().expect("a refusal");
            assert!(
                matches!(refused, Error::File(files::Error::TooOpen { .. })),
                "{name} {right:o}: {refused}"
            );
        }
        fs::set_permissions(&path, Permissions::from_mode(good)).expect("closed");
    }
    Issuer::open(&lab.state()).expect("closed again");
}

/// The same through a link to the directory, which another account could have put there.
///
/// TO SEE THIS RED: remove `files::resolve` from `Issuer::open`, and accept a link in
/// `refuse_rights_under` (`crates/connectors/issuer/src/issuer/files.rs`).
#[test]
fn a_link_to_an_open_directory_is_refused() {
    let lab = lab();
    let link = lab.directory.path().join("link");
    symlink(lab.state(), &link).expect("a link");
    Issuer::open(&link).expect("a closed directory");
    for (name, good, open) in [("", 0o700, 0o777), ("admin/admin.key", 0o600, 0o666)] {
        let path = lab.state().join(name);
        fs::set_permissions(&path, Permissions::from_mode(open)).expect("opened");
        let refused = Issuer::open(&link).err().expect("a refusal");
        assert!(
            matches!(refused, Error::File(files::Error::TooOpen { .. })),
            "{name}: {refused}"
        );
        fs::set_permissions(&path, Permissions::from_mode(good)).expect("closed");
    }

    let target = lab.directory.path().join("target");
    fs::create_dir(&target).expect("a directory");
    fs::set_permissions(&target, Permissions::from_mode(0o777)).expect("opened");
    let link = lab.directory.path().join("other-link");
    symlink(&target, &link).expect("a link");
    let refused = Issuer::init(&link, &name("jardin"), &[], NOW).err();
    assert!(
        matches!(refused, Some(Error::File(files::Error::TooOpen { .. }))),
        "{refused:?}"
    );
}

/// A key is read through a link only when its target is closed too: the check is on what is read.
#[test]
fn a_link_to_a_file_that_others_can_use_is_refused() {
    let lab = lab();
    let key = lab.state().join("root-1.key");
    let elsewhere = lab.directory.path().join("elsewhere.key");
    fs::rename(&key, &elsewhere).expect("moved");
    symlink(&elsewhere, &key).expect("a link");
    lab.account("alice", APPLY, NOW).expect("a closed target");

    fs::set_permissions(&elsewhere, Permissions::from_mode(0o644)).expect("opened");
    let refused = lab.account("bob", APPLY, NOW);
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(lab.issuer.registry().expect("it").accounts.len(), 1);
}

/// A key that is not the one of the journal signs nothing: no service would take its tokens.
#[test]
fn another_root_key_is_refused() {
    let (lab, other) = (lab(), common::lab());
    let key = fs::read(other.state().join("root-1.key")).expect("another key");
    fs::write(lab.state().join("root-1.key"), key).expect("replaced");

    let refused = lab.account("alice", APPLY, NOW);
    assert!(matches!(refused, Err(Error::Key(_))), "{refused:?}");
}

/// An issuer never takes the place of another one, whose keys would be lost.
#[test]
fn init_takes_an_empty_directory_only() {
    let lab = lab();
    let init = |directory: &Path| Issuer::init(directory, &name("jardin"), &[], NOW).err();
    let refused = init(&lab.state()).expect("a refusal");
    assert!(matches!(refused, Error::NotEmpty(_)), "{refused}");
    lab.account("alice", APPLY, NOW)
        .expect("the first one is whole");

    let open = lab.directory.path().join("open");
    fs::create_dir(&open).expect("a directory");
    fs::set_permissions(&open, Permissions::from_mode(0o755)).expect("opened");
    let refused = init(&open).expect("a refusal");
    assert!(
        matches!(refused, Error::File(files::Error::TooOpen { .. })),
        "{refused}"
    );
    assert_eq!(
        fs::read_dir(&open).expect("it").count(),
        0,
        "no key is in it"
    );
}

/// A crash in the middle of a line leaves a transaction that did not happen: nobody got its
/// answer. The next one takes its place.
///
/// TO SEE THIS RED: give `0` instead of `content.length` to `append` in `Journal::transaction`, or
/// remove `set_len` from it (`crates/connectors/issuer/src/issuer/journal.rs`).
#[test]
fn a_line_without_its_end_did_not_happen() {
    let lab = lab();
    lab.account("alice", APPLY, NOW).expect("an account");
    let (whole, head) = lab.copy();
    lab.account("bob", APPLY, NOW).expect("an account");
    let (longer, _) = lab.copy();

    for cut in [whole.len() + 1, whole.len() + 200, longer.len() - 1] {
        // The file that says where the journal ends comes after the line.
        lab.put_back(&longer[..cut], Some(&head));
        let accounts = lab.issuer.registry().expect("it").accounts;
        assert_eq!(accounts.len(), 1, "cut at {cut}");
        lab.account("carol", APPLY, NOW).expect("the next one");
        let accounts = lab.issuer.registry().expect("it").accounts;
        let names: Vec<_> = accounts.keys().map(|name| name.as_str()).collect();
        assert_eq!(names, ["alice", "carol"], "cut at {cut}");
    }
}

/// Anything else that is wrong in the journal stops the issuer, and the error says where without
/// what is written there.
#[test]
fn a_damaged_journal_stops_the_issuer() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account");
    lab.account("bob", APPLY, NOW).expect("an account");
    let journal = fs::read_to_string(lab.journal()).expect("the journal");
    let lines: Vec<&str> = journal.split_inclusive('\n').collect();
    let id = journal.split("\"id\":\"").nth(2).expect("an identifier");
    let id = &id[..128];

    let twice = lines[2].repeat(2);
    let damages = [
        (
            "a byte",
            journal.replacen("account-opened", "account-0pened", 1),
            3,
        ),
        ("a line twice", lines[..2].concat() + &twice, 4),
        ("no first line", lines[1..].concat(), 1),
        (
            "an unknown field",
            journal.replacen("\"at\":", "\"to\":0,\"at\":", 1),
            1,
        ),
        ("an empty line", format!("{}\n{}", lines[0], lines[1]), 2),
    ];
    for (what, text, line) in damages {
        fs::write(lab.journal(), text).expect("damaged");
        let refused = lab
            .issuer
            .revoke(&Target::Token(alice.token.to_owned()), NOW);
        let refused = refused.expect_err(what);
        let Error::Journal(journal::Error::Damaged(_, at)) = &refused else {
            panic!("{what}: {refused}");
        };
        assert_eq!(*at, line, "{what}");
        for text in [refused.to_string(), format!("{refused:?}")] {
            assert!(!text.contains(id), "{what}: {text}");
        }
    }
    fs::write(lab.journal(), "").expect("emptied");
    let refused = lab.issuer.registry().expect_err("empty");
    assert!(
        matches!(refused, Error::Journal(journal::Error::Empty(_))),
        "{refused}"
    );
}

/// Two commands at the same time give two lines, one after the other, and two numbers.
///
/// TO SEE THIS RED: remove `file.lock()` from `Journal::transaction`.
#[test]
fn transactions_wait_for_each_other() {
    let lab = lab();
    std::thread::scope(|scope| {
        for thread in 0..4 {
            let lab = &lab;
            scope.spawn(move || {
                for turn in 0..5 {
                    let name = format!("user-{thread}-{turn}");
                    lab.account(&name, APPLY, NOW).expect("an account");
                    lab.issuer.sign_revocation_list(NOW).expect("a list");
                }
            });
        }
    });
    let registry = lab.issuer.registry().expect("the journal is whole");
    assert_eq!(registry.accounts.len(), 20);
    assert_eq!(registry.lists.len(), 20, "no number twice");
}

/// The journal is only added to: what it said stays, byte for byte.
#[test]
fn nothing_is_ever_changed_in_the_journal() {
    let lab = lab();
    let mut before = fs::read(lab.journal()).expect("the journal");
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let steps: [&dyn Fn(); 5] = [
        &|| drop(lab.session(&alice, NOW).expect("a session")),
        &|| {
            drop(
                lab.mandate(&alice, "r42", APPLY, HOUR, NOW)
                    .expect_err("a refusal"),
            )
        },
        &|| drop(lab.issuer.sign_revocation_list(NOW).expect("a list")),
        &|| {
            drop(
                lab.issuer
                    .close_account(&name("alice"), NOW)
                    .expect("closed"),
            )
        },
        &|| drop(lab.issuer.sign_revocation_list(NOW).expect("a list")),
    ];
    for step in steps {
        step();
        let after = fs::read(lab.journal()).expect("the journal");
        assert!(after.len() > before.len() && after.starts_with(&before));
        before = after;
    }
    // A reader that adds nothing changes nothing.
    lab.issuer.registry().expect("read");
    assert_eq!(fs::read(lab.journal()).expect("the journal"), before);
    // And a line that somebody adds without its end is not read as one.
    let mut file = OpenOptions::new()
        .append(true)
        .open(lab.journal())
        .expect("it");
    file.write_all(b"{\"at\":1").expect("written");
    lab.issuer.registry().expect("read");
}
