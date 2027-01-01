//! An older copy of the journal took the place of the last one: what was revoked in between is not
//! in it, nor the number of the last list (gate 1.10 of the plan).

mod common;

use std::collections::BTreeSet;

use common::*;
use sozu_connector_contract::{biscuit::Token, types::SignedList};
use sozu_connector_issuer::issuer::{Error, Issuer, Target};

const APPLY: &[&str] = &["config:apply:backend"];
const REVOKED: &str = "revoked:block-0";
const WRITE: &str = "config:apply:backend";

/// The journal of yesterday, and what the world holds from today. Somebody put back the journal
/// alone, or the whole directory: the file that says where the journal ends is then yesterday's too,
/// and the issuer cannot know by itself.
struct Restored {
    lab: Lab,
    instance: Instance,
    /// The list that the instance has.
    list: SignedList,
    serial: u64,
    /// The token of a client, revoked today.
    client: Token,
    /// The account token of an operator, closed today.
    bob: Token,
    alice: Token,
}

const TODAY: u64 = NOW + DAY;

fn restored(whole_directory: bool) -> Restored {
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let bob = lab.account("bob", APPLY, NOW).expect("an account").token;
    let client = lab.client_token("ci", APPLY, false, NOW + HOUR);
    let client = client.expect("a token").token;
    // Lists are signed every minute, so the last number is well after the clock of the copy.
    lab.issuer.sign_revocation_list(NOW).expect("a list");
    let (copy, head) = lab.copy();

    let revoked = lab.issuer.revoke(&Target::Client(name("ci")), TODAY - HOUR);
    assert_eq!(revoked.expect("revoked").len(), 1);
    (lab.issuer.close_account(&name("bob"), TODAY - HOUR)).expect("closed");
    let list = lab.issuer.sign_revocation_list(TODAY).expect("a list");
    let mut instance = lab.instance();
    instance.take(&list.list, TODAY).expect("the last list");

    lab.put_back(&copy, whole_directory.then_some(&head));
    Restored {
        lab,
        instance,
        serial: list.serial,
        list: list.list,
        client,
        bob,
        alice,
    }
}

/// The instances have a list with a number that the journal does not know. They take the next one
/// all the same, because its number comes from the clock too.
///
/// TO SEE THIS RED: give `last.saturating_add(1)` alone in `next_serial`
/// (`crates/connectors/issuer/src/issuer/revocation.rs`).
#[test]
fn the_instances_take_the_next_list_of_a_restored_journal() {
    let Restored {
        lab,
        mut instance,
        list,
        serial,
        client,
        ..
    } = restored(true);
    let soon = TODAY + MINUTE;

    // The issuer does not know yet, and its list names less than the one of the instance.
    let next = lab.issuer.sign_revocation_list(soon).expect("a list");
    assert!(next.serial > serial);

    assert!(lab.issuer.compare_list(&list, soon).expect("compared"));
    let next = lab.issuer.sign_revocation_list(soon).expect("a list");
    instance.take(&next.list, soon).expect("the next list");
    assert_eq!(next.revoked, 2, "the client and the account");
    let presenter = certificate("client:ci");
    assert_eq!(
        instance.ask(&client, &presenter, WRITE, soon),
        Err(vec![REVOKED.to_owned()])
    );
}

/// The issuer signs nothing but lists until somebody runs `issuer restore`.
///
/// TO SEE THIS RED: remove `refuse_an_older_copy` from `Issuer::signer`, then from
/// `Issuer::certificate`.
#[test]
fn nothing_but_a_list_is_signed_before_the_restoration() {
    let Restored {
        lab, list, alice, ..
    } = restored(true);
    let soon = TODAY + MINUTE;
    let session = lab.session(&alice, TODAY).expect("a session").token;
    assert!(lab.issuer.compare_list(&list, soon).expect("compared"));
    let before = lab.changes().len();

    let renewal = account_request("alice", APPLY, soon + DAY);
    let answers = [
        ("account add", lab.account("carol", APPLY, soon).map(|_| ())),
        (
            "account renew",
            lab.issuer
                .renew_account(&renewal, false, None, soon)
                .map(|_| ()),
        ),
        ("session", lab.session(&alice, soon).map(|_| ())),
        (
            "mandate",
            lab.mandate(&session, "r42", APPLY, HOUR, soon).map(|_| ()),
        ),
        ("member", lab.member("lb-04", soon).map(|_| ())),
        ("client", lab.client("ci", soon).map(|_| ())),
        (
            "client token",
            lab.client_token("ci", APPLY, false, soon).map(|_| ()),
        ),
    ];
    for (what, answer) in answers {
        assert!(matches!(answer, Err(Error::Restored)), "{what}: {answer:?}");
    }
    assert_eq!(lab.changes().len(), before, "nothing was signed");

    // Another process finds the same in the journal.
    let issuer = Issuer::open(&lab.state()).expect("the issuer");
    assert!(issuer.registry().expect("it").restoration.is_some());
    issuer.sign_revocation_list(soon).expect("a list");
    // What takes something away goes on.
    issuer.close_account(&name("alice"), soon).expect("closed");
}

/// `issuer restore` takes back what the list revokes. The account that was closed is open in the
/// copy: its token stays refused, and the command names it.
///
/// TO SEE THIS RED: give `Vec::new()` instead of `take_over` in `Issuer::restore`.
#[test]
fn the_restoration_takes_back_what_was_revoked() {
    let Restored {
        lab,
        mut instance,
        list,
        client,
        bob,
        alice,
        ..
    } = restored(false);
    let soon = TODAY + MINUTE;

    let restoration = (lab.issuer.preview_restoration(&list, soon)).expect("the accounts");
    assert!(!restoration.known);
    let open: Vec<_> = (restoration.open.iter())
        .map(|after| (after.account.as_str(), after.revoked))
        .collect();
    assert_eq!(open, [("alice", false), ("bob", true)]);
    assert_eq!(lab.issuer.restore(&list, soon).expect("restored"), 2);

    assert_eq!(codes(lab.session(&bob, soon)), [REVOKED]);
    lab.session(&alice, soon).expect("the others sign in");
    let next = lab.issuer.sign_revocation_list(soon).expect("a list");
    instance.take(&next.list, soon).expect("the next list");
    let refused = instance.ask(&client, &certificate("client:ci"), WRITE, soon);
    assert_eq!(refused, Err(vec![REVOKED.to_owned()]));

    // The same list a second time, and any older one, say nothing more.
    assert!(!lab.issuer.compare_list(&list, soon).expect("compared"));
    let again = lab.issuer.restore(&list, soon);
    assert!(matches!(again, Err(Error::KnownList)), "{again:?}");
}

/// The list of an instance that was off for two days is over, and still names what was revoked.
#[test]
fn a_list_that_is_over_restores_too() {
    let Restored { lab, list, bob, .. } = restored(false);
    let later = TODAY + 2 * DAY;

    assert_eq!(lab.issuer.restore(&list, later).expect("restored"), 2);
    assert_eq!(codes(lab.session(&bob, later)), [REVOKED]);
}

/// The journal alone was put back, as `README.md` says. The issuer finds out by itself, and signs
/// nothing: its next list would be newer than the one of the instances, and give back what was
/// revoked.
///
/// TO SEE THIS RED: remove `older_copy` from `Issuer::list_signer`, then from
/// `refuse_an_older_copy` (`crates/connectors/issuer/src/issuer/mod.rs`), or write the head of an
/// older copy in `Journal::append`.
#[test]
fn an_older_copy_signs_nothing_at_all() {
    let Restored {
        lab, list, client, ..
    } = restored(false);
    let soon = TODAY + MINUTE;

    // To revoke goes on, and does not make this journal the newest one.
    let revoked = lab.issuer.revoke(&Target::Token(client), soon);
    assert_eq!(revoked.expect("revoked").len(), 1);
    let refused = lab.issuer.sign_revocation_list(soon);
    assert!(matches!(refused, Err(Error::OlderCopy)), "{refused:?}");
    let refused = lab.account("carol", APPLY, soon);
    assert!(matches!(refused, Err(Error::OlderCopy)), "{refused:?}");
    let refused = lab.client("other", soon);
    assert!(matches!(refused, Err(Error::OlderCopy)), "{refused:?}");

    lab.issuer.restore(&list, soon).expect("restored");
    let next = lab.issuer.sign_revocation_list(soon).expect("a list");
    assert_eq!(next.revoked, 2);
    lab.account("carol", APPLY, soon).expect("it signs again");
}

/// A command shows a list to the issuer, the one of `--out` or of the directory of an instance. It
/// is not the newest one, so what was revoked after it is not in it, and the next list would give it
/// back. Only `issuer restore` takes the word of somebody that a list is the newest one.
///
/// TO SEE THIS RED: set `older_copy` to `false` when `RestorationFound` applies
/// (`crates/connectors/issuer/src/issuer/registry.rs`).
#[test]
fn a_list_that_is_shown_does_not_make_an_older_copy_the_last_one() {
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    let (copy, _) = lab.copy();
    lab.client_token("ci", APPLY, false, NOW).expect("a token");
    let between = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    (lab.issuer.revoke(&Target::Client(name("ci")), NOW)).expect("revoked");
    let newest = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    lab.put_back(&copy, None);

    for shown in [&between, &newest] {
        assert!(lab.issuer.compare_list(shown, NOW).expect("compared"));
        let refused = lab.issuer.sign_revocation_list(NOW);
        assert!(matches!(refused, Err(Error::OlderCopy)), "{refused:?}");
        let refused = lab.account("carol", APPLY, NOW);
        assert!(refused.is_err(), "{refused:?}");
    }
    assert_eq!(lab.issuer.restore(&newest, NOW).expect("restored"), 1);
    let next = lab.issuer.sign_revocation_list(NOW).expect("a list");
    assert_eq!(next.revoked, 1);
}

/// A machine that starts again without its battery says that it is last summer. What the journal does
/// not know stays revoked for as long as a token can last from the time of the newest list.
///
/// TO SEE THIS RED: give `now` instead of the number of the list in `take_over`, then instead of
/// `registry.latest(now)` in `found_token` (`crates/connectors/issuer/src/issuer/mod.rs`).
#[test]
fn a_clock_that_is_behind_forgets_nothing() {
    let summer = NOW - 200 * DAY;
    let lab = lab();
    lab.client("ci", NOW).expect("a certificate");
    let (copy, head) = lab.copy();
    let token = || {
        lab.client_token("ci", APPLY, false, TODAY)
            .expect("a token")
    };
    let (revoked, found) = (token().token, token().token);
    (lab.issuer.revoke(&Target::Token(revoked), TODAY)).expect("revoked");
    let list = lab.issuer.sign_revocation_list(TODAY).expect("a list").list;
    let named = || {
        let list = lab.issuer.sign_revocation_list(TODAY + HOUR);
        list.expect("a list").revoked
    };

    lab.put_back(&copy, None);
    assert_eq!(lab.issuer.restore(&list, summer).expect("restored"), 1);
    assert_eq!(named(), 1, "what the list names");
    lab.put_back(&copy, None);
    lab.issuer.restore(&list, summer).expect("restored");
    let found = Target::Token(found);
    lab.issuer.revoke(&found, summer).expect("revoked");
    assert_eq!(named(), 2, "and what somebody found");

    // Nobody knows that the whole directory was put back. The last line says the time.
    lab.put_back(&copy, Some(&head));
    lab.account("alice", APPLY, summer).expect("an account");
    let revoked = lab.issuer.revoke(&found, summer).expect("revoked");
    assert!(revoked[0].expires_at > NOW, "{}", revoked[0].expires_at);
}

/// An account was narrowed after the copy. The list names its former token, unless this one was over:
/// then nothing tells it, and the account counts as changed all the same.
///
/// TO SEE THIS RED: leave the end of the token out when `Restored` applies
/// (`crates/connectors/issuer/src/issuer/registry.rs`), then out of `Issuer::preview_restoration`.
#[test]
fn what_an_account_held_can_be_outdated() {
    let lab = lab();
    for (account, lasts) in [("alice", DAY), ("bob", 30 * DAY), ("carol", 30 * DAY)] {
        let request = account_request(account, APPLY, NOW + lasts);
        lab.issuer.open_account(&request, NOW).expect("an account");
    }
    let (copy, _) = lab.copy();
    for account in ["alice", "bob"] {
        let request = account_request(account, &["config:read:backend"], NOW + 30 * DAY);
        (lab.issuer.renew_account(&request, false, None, NOW)).expect("renewed");
    }
    let later = NOW + 2 * DAY;
    let list = lab.issuer.sign_revocation_list(later).expect("a list").list;
    lab.put_back(&copy, None);

    let restoration = lab.issuer.preview_restoration(&list, later).expect("it");
    let shown = (restoration.open.iter()).map(|after| (after.revoked, after.over));
    let expected = [(false, true), (true, false), (false, false)];
    assert_eq!(shown.collect::<Vec<_>>(), expected);
    lab.issuer.restore(&list, later).expect("restored");
    let outdated = || {
        let accounts = lab.issuer.registry().expect("it").accounts;
        (accounts.values().map(|account| account.outdated)).collect::<Vec<_>>()
    };
    assert_eq!(outdated(), [true, true, false]);
    let request = account_request("alice", APPLY, later + DAY);
    (lab.issuer.renew_account(&request, false, None, later)).expect("renewed");
    assert_eq!(outdated(), [false, true, false], "somebody said it");
}

/// Nothing was revoked after the copy, so the newest list is one that the journal knows. An older
/// one is not the newest: an instance had a later number.
///
/// TO SEE THIS RED: return `Ok((opened, known))` first in `newest_list`, then refuse every list that
/// the journal knows.
#[test]
fn the_newest_list_can_be_one_that_the_journal_knows() {
    let lab = lab();
    let older = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    let newest = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    let (copy, _) = lab.copy();
    lab.account("alice", APPLY, NOW).expect("an account");
    lab.put_back(&copy, None);

    let refused = lab.issuer.restore(&older, NOW);
    assert!(matches!(refused, Err(Error::OlderList(_))), "{refused:?}");
    let restoration = lab.issuer.preview_restoration(&newest, NOW).expect("it");
    assert!(restoration.known, "the command says it");
    assert_eq!(lab.issuer.restore(&newest, NOW).expect("restored"), 0);
    lab.account("alice", APPLY, NOW).expect("it signs again");

    // The same once a list showed that the journal is an older copy.
    let Restored { lab, list, .. } = restored(true);
    let between = lab.issuer.sign_revocation_list(TODAY - HOUR).expect("it");
    assert!(lab.issuer.compare_list(&list, TODAY).expect("compared"));
    let refused = lab.issuer.restore(&between.list, TODAY);
    assert!(matches!(refused, Err(Error::OlderList(_))), "{refused:?}");
}

/// The issuer signs a list just after the copy, with the number that the lost one had.
///
/// TO SEE THIS RED: compare the numbers alone in `Registry::knows_list`
/// (`crates/connectors/issuer/src/issuer/registry.rs`).
#[test]
fn two_lists_of_one_number_are_two_lists() {
    let Restored {
        lab, list, serial, ..
    } = restored(true);
    let same = lab.issuer.sign_revocation_list(TODAY).expect("a list");
    assert_eq!(same.serial, serial);
    assert!(
        lab.issuer.compare_list(&list, TODAY).expect("compared"),
        "the journal is an older copy"
    );
    assert_eq!(lab.issuer.restore(&list, TODAY).expect("restored"), 2);
}

/// The issuer did sign these tokens, and its journal knows nothing of it: the account was renewed
/// after the copy.
///
/// TO SEE THIS RED: remove `issuer:not-the-account-token` from `Issuer::open_session`.
#[test]
fn an_account_token_from_after_the_copy_opens_nothing() {
    let lab = lab();
    lab.account("alice", APPLY, NOW).expect("an account");
    let (copy, _) = lab.copy();
    let renewal = account_request("alice", APPLY, NOW + 2 * DAY);
    let renewed = lab.issuer.renew_account(&renewal, false, None, NOW);
    let (renewed, _) = renewed.expect("renewed");
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    lab.put_back(&copy, None);
    lab.issuer.restore(&list, NOW).expect("restored");

    let answer = lab.session(&renewed.token, NOW);
    assert_eq!(codes(answer), ["issuer:not-the-account-token"]);
}

/// A session of an open account, that the journal does not know.
///
/// TO SEE THIS RED: remove `issuer:session-over` from `Issuer::grant_mandate`, then give the end of
/// an account to every token in `found_token`.
#[test]
fn a_session_from_after_the_copy_grants_nothing() {
    let lab = lab();
    let alice = lab.account("alice", APPLY, NOW).expect("an account").token;
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    let (copy, _) = lab.copy();
    let session = lab.session(&alice, NOW).expect("a session").token;
    lab.put_back(&copy, None);
    lab.issuer.restore(&list, NOW).expect("restored");

    let granted = lab.mandate(&session, "r42", APPLY, HOUR, NOW);
    assert_eq!(codes(granted), ["issuer:session-over"]);
    // It is revoked with the token alone, for as long as a session can last.
    let revoked = (lab.issuer.revoke(&Target::Token(session), NOW)).expect("revoked");
    assert_eq!(revoked[0].expires_at, NOW + 15 * MINUTE);
}

/// The number of the list that restored the journal counts, even when the clock is behind it.
///
/// TO SEE THIS RED: remove `restored` from `Registry::last_serial`.
#[test]
fn the_next_number_is_above_the_list_that_restored() {
    let Restored {
        lab, list, serial, ..
    } = restored(false);
    lab.issuer.restore(&list, TODAY).expect("restored");
    let next = lab.issuer.sign_revocation_list(TODAY - HOUR);
    assert_eq!(next.expect("a list").serial, serial + 1);
}

/// A list does not say when a token ends. What the copy does not know stays in the lists for as
/// long as the longest token, and what it knows until its own end.
#[test]
fn what_comes_from_a_list_stays_revoked_until_it_is_over() {
    let lab = lab();
    let dave = account_request("dave", APPLY, NOW + 10 * DAY);
    lab.issuer.open_account(&dave, NOW).expect("an account");
    let (copy, _) = lab.copy();
    lab.issuer.close_account(&name("dave"), NOW).expect("it");
    let carol = account_request("carol", APPLY, NOW + 90 * DAY);
    lab.issuer.open_account(&carol, NOW).expect("an account");
    (lab.issuer.close_account(&name("carol"), NOW)).expect("closed");
    let list = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    lab.put_back(&copy, None);
    lab.issuer.restore(&list, NOW + DAY).expect("restored");

    let named = |now: u64| {
        lab.issuer
            .sign_revocation_list(now)
            .expect("a list")
            .revoked
    };
    assert_eq!(named(NOW + 9 * DAY), 2);
    assert_eq!(named(NOW + 11 * DAY), 1, "the token of dave is over");
    assert_eq!(named(NOW + 90 * DAY), 1, "the token of carol is not");
    assert_eq!(named(NOW + 92 * DAY), 0);
}

/// A list of somebody else, or one that the journal knows, stops nothing and restores nothing.
#[test]
fn only_an_unknown_list_of_this_issuer_shows_an_older_copy() {
    let lab = lab();
    let known = lab.issuer.sign_revocation_list(NOW).expect("a list").list;
    lab.issuer.sign_revocation_list(NOW).expect("a newer list");
    assert!(!lab.issuer.compare_list(&known, NOW).expect("compared"));
    assert!(matches!(
        lab.issuer.restore(&known, NOW),
        Err(Error::KnownList)
    ));

    let other = common::lab();
    let foreign = other.issuer.sign_revocation_list(NOW + 5).expect("a list");
    let compared = lab.issuer.compare_list(&foreign.list, NOW);
    assert!(
        matches!(compared, Err(Error::NotOurList(_))),
        "{compared:?}"
    );
    let restored = lab.issuer.restore(&foreign.list, NOW);
    assert!(
        matches!(restored, Err(Error::NotOurList(_))),
        "{restored:?}"
    );
    // A token that the issuer did sign is no list either.
    let token = lab.account("alice", APPLY, NOW).expect("an account").token;
    let token = SignedList::from(token.as_bytes().to_vec());
    let compared = lab.issuer.compare_list(&token, NOW);
    assert!(
        matches!(compared, Err(Error::NotOurList(_))),
        "{compared:?}"
    );

    assert!(lab.issuer.registry().expect("it").restoration.is_none());
    lab.account("bob", APPLY, NOW).expect("it still signs");
}

/// A list from when the clock was an hour ahead is still one of this issuer.
///
/// TO SEE THIS RED: remove `check:issued-at` from `read_list`
/// (`crates/connectors/issuer/src/issuer/revocation.rs`).
#[test]
fn a_list_from_a_clock_that_was_ahead_is_read() {
    let lab = lab();
    let ahead = lab.issuer.sign_revocation_list(NOW + HOUR).expect("it");
    assert!(!lab.issuer.compare_list(&ahead.list, NOW).expect("compared"));
    let next = lab.issuer.sign_revocation_list(NOW).expect("a list");
    assert_eq!(next.serial, ahead.serial + 1);
}

/// The numbers only go up, whatever the clock does.
#[test]
fn a_clock_that_goes_back_gives_no_smaller_number() {
    let lab = lab();
    let mut serials = Vec::new();
    for now in [NOW, NOW, NOW - DAY, NOW + 1, NOW + HOUR] {
        serials.push(lab.issuer.sign_revocation_list(now).expect("a list").serial);
    }
    assert_eq!(serials, [NOW, NOW + 1, NOW + 2, NOW + 3, NOW + HOUR]);
    assert_eq!(BTreeSet::from_iter(&serials).len(), serials.len());
}
