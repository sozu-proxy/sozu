//! # Registry module
//!
//! What the issuer knows, which is what its journal says: nothing else holds a state.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};
use sozu_connector_contract::{
    actions::Operation,
    biscuit::{PublicKey, RevocationList, Trust},
    types::{BackendClusterId, Digest},
};

use crate::issuer::{
    accounts::is_kept_within,
    names::{Holder, Name, revision_number},
    revocation::{self, RevocationId},
};

/// The version of the lines of the journal.
pub(super) const FORMAT: u32 = 1;

/// A token that was signed. It names the token and cannot make one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Issued {
    pub id: RevocationId,
    pub token_type: String,
    pub subject: String,
    pub holder: String,
    pub audiences: BTreeSet<String>,
    pub rights: BTreeSet<Operation>,
    /// The backend clusters that it is kept to. None means no limit.
    pub only_backend_clusters: BTreeSet<BackendClusterId>,
    pub expires_at: u64,
}

/// A certificate that was signed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertificateIssued {
    pub serial: String,
    /// SHA-256 of the certificate.
    pub fingerprint: String,
    /// The DNS names and the addresses, next to the identity.
    pub names: Vec<String>,
    pub expires_at: u64,
}

/// Something that was asked with a token, and refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refused {
    /// `session` or `mandate`.
    pub asked: String,
    /// Those of the contract, and those of the issuer, which start with `issuer:`.
    pub codes: Vec<String>,
    /// Whose token it was, once its signature is verified.
    pub subject: Option<String>,
    /// The reference of this token.
    pub token: Option<String>,
}

/// One fact of the journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Change {
    /// The first line, and no other.
    Initialised {
        format: u32,
        lb_cluster: Name,
        root_key: u32,
        /// `ed25519/…`
        public_key: String,
    },
    CertificateSigned {
        holder: Holder,
        certificate: CertificateIssued,
    },
    /// The token of an instance or of a client.
    TokenSigned {
        holder: Holder,
        token: Issued,
    },
    AccountOpened {
        account: Name,
        asked: BTreeSet<Operation>,
        token: Issued,
    },
    AccountRenewed {
        account: Name,
        asked: BTreeSet<Operation>,
        token: Issued,
    },
    AccountClosed {
        account: Name,
    },
    SessionOpened {
        account: Name,
        proved_at: u64,
        token: Issued,
    },
    MandateGranted {
        mandate: String,
        account: Name,
        revision: String,
        digest: Digest,
        token: Issued,
    },
    Revoked {
        id: RevocationId,
        /// When the token is over, and no list has to name it any more.
        until: u64,
    },
    ListSigned {
        serial: u64,
        /// From [`revocation::list_reference`].
        list: String,
    },
    Refused(Refused),
    /// Somebody showed a list that this journal does not know: it is an older copy.
    RestorationFound {
        serial: u64,
    },
    /// `issuer restore` was confirmed.
    Restored {
        serial: u64,
    },
}

#[derive(Clone, Debug)]
pub struct Account {
    pub open: bool,
    /// What somebody asked for, without what the command added.
    pub asked: BTreeSet<Operation>,
    /// The only token that opens a session. Its rights are the operations of the account, and
    /// `account:prove`.
    pub token: Issued,
    pub last_sign_in: Option<u64>,
    /// When the token was signed.
    pub renewed_at: u64,
    /// How many times somebody signed in with this token.
    pub sign_ins: u64,
    /// A restoration found that somebody renewed or closed the account after the copy, or that they
    /// could have done it without a trace in the list. What it holds here can then be wider than what
    /// was decided last. The next renewal says what it holds.
    pub outdated: bool,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub account: Name,
    pub proved_at: u64,
    /// The account token that opened it.
    pub account_token: RevocationId,
    pub token: Issued,
}

#[derive(Clone, Debug)]
pub struct Mandate {
    pub id: String,
    pub account: Name,
    pub granted_at: u64,
    pub revision: String,
    pub digest: Digest,
    pub token: Issued,
}

/// An instance or a client.
#[derive(Clone, Debug, Default)]
pub struct Known {
    pub certificate: Option<CertificateIssued>,
    pub tokens: Vec<Issued>,
}

/// What the lines of the journal make, once they are all read.
#[derive(Clone, Debug)]
pub struct Registry {
    pub lb_cluster: Name,
    /// The number of the root key that signs.
    pub root_key: u32,
    pub root_keys: BTreeMap<u32, PublicKey>,
    pub accounts: BTreeMap<Name, Account>,
    pub sessions: BTreeMap<RevocationId, Session>,
    pub mandates: BTreeMap<String, Mandate>,
    pub members: BTreeMap<Name, Known>,
    pub clients: BTreeMap<Name, Known>,
    /// The digest that each number of revision names, from the first mandate that was signed for it.
    pub revisions: BTreeMap<u64, Digest>,
    pub revoked: BTreeMap<RevocationId, u64>,
    /// Each list that was signed: its number and its reference. Two journals can give one number to
    /// two lists, when one is an older copy of the other.
    pub lists: BTreeMap<u64, String>,
    /// The list that showed that this journal is an older copy, until `issuer restore`.
    pub restoration: Option<u64>,
    /// The list that the last `issuer restore` took. What it and the older ones name is revoked.
    pub restored: Option<u64>,
    /// This journal is not the one that the issuer wrote last, as [`journal`](super::journal) found
    /// out. No line says it.
    pub older_copy: bool,
    /// The latest time of a line. A clock can go back.
    latest: u64,
}

/// A line that says something impossible after the ones before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Impossible;

impl Registry {
    /// The registry that the first change of a journal makes.
    pub(super) fn first(at: u64, change: &Change) -> Result<Self, Impossible> {
        let Change::Initialised {
            format: FORMAT,
            lb_cluster,
            root_key,
            public_key,
        } = change
        else {
            return Err(Impossible);
        };
        let public_key: PublicKey = public_key.parse().map_err(|_| Impossible)?;
        Ok(Self {
            lb_cluster: lb_cluster.to_owned(),
            root_key: *root_key,
            root_keys: [(*root_key, public_key)].into(),
            accounts: BTreeMap::new(),
            sessions: BTreeMap::new(),
            mandates: BTreeMap::new(),
            members: BTreeMap::new(),
            clients: BTreeMap::new(),
            revisions: BTreeMap::new(),
            revoked: BTreeMap::new(),
            lists: BTreeMap::new(),
            restoration: None,
            restored: None,
            older_copy: false,
            latest: at,
        })
    }

    /// Takes one change, made at `at`.
    pub(super) fn apply(&mut self, at: u64, change: &Change) -> Result<(), Impossible> {
        self.latest = self.latest.max(at);
        match change {
            Change::Initialised { .. } => return Err(Impossible),
            Change::CertificateSigned {
                holder,
                certificate,
            } => {
                if let Some(known) = self.known(holder) {
                    known.certificate = Some(certificate.to_owned());
                }
            }
            Change::TokenSigned { holder, token } => {
                let known = self.known(holder).ok_or(Impossible)?;
                known.tokens.push(token.to_owned());
            }
            Change::AccountOpened {
                account,
                asked,
                token,
            } => {
                let opened = Account {
                    open: true,
                    asked: asked.to_owned(),
                    token: token.to_owned(),
                    last_sign_in: None,
                    renewed_at: at,
                    sign_ins: 0,
                    outdated: false,
                };
                // The name of a closed account stays taken.
                if (self.accounts.insert(account.to_owned(), opened)).is_some() {
                    return Err(Impossible);
                }
            }
            Change::AccountRenewed {
                account,
                asked,
                token,
            } => {
                let account = self.open_account_mut(account)?;
                account.asked = asked.to_owned();
                account.token = token.to_owned();
                account.renewed_at = at;
                account.sign_ins = 0;
                account.outdated = false;
            }
            Change::AccountClosed { account } => self.open_account_mut(account)?.open = false,
            Change::SessionOpened {
                account: name,
                proved_at,
                token,
            } => {
                let account = self.open_account_mut(name)?;
                account.last_sign_in = Some(at);
                account.sign_ins += 1;
                let session = Session {
                    account: name.to_owned(),
                    proved_at: *proved_at,
                    account_token: account.token.id.to_owned(),
                    token: token.to_owned(),
                };
                self.sessions.insert(token.id.to_owned(), session);
            }
            Change::MandateGranted {
                mandate,
                account,
                revision,
                digest,
                token,
            } => {
                self.open_account_mut(account)?;
                let number = revision_number(revision).ok_or(Impossible)?;
                let signed = (self.revisions.entry(number)).or_insert_with(|| digest.to_owned());
                if signed != digest {
                    return Err(Impossible);
                }
                let granted = Mandate {
                    id: mandate.to_owned(),
                    account: account.to_owned(),
                    granted_at: at,
                    revision: revision.to_owned(),
                    digest: digest.to_owned(),
                    token: token.to_owned(),
                };
                if (self.mandates.insert(mandate.to_owned(), granted)).is_some() {
                    return Err(Impossible);
                }
            }
            Change::Revoked { id, until } => {
                let end = self.revoked.entry(id.to_owned()).or_default();
                *end = (*end).max(*until);
            }
            Change::ListSigned { serial, list } => {
                if (self.last_serial()).is_some_and(|last| *serial <= last) {
                    return Err(Impossible);
                }
                self.lists.insert(*serial, list.to_owned());
            }
            Change::Refused(_) => {}
            Change::RestorationFound { serial } => {
                // There can be a newer list, so an older copy stays one until somebody says that it is
                // the newest.
                self.restoration = self.restoration.max(Some(*serial));
            }
            Change::Restored { serial } => {
                self.restoration = None;
                self.restored = self.restored.max(Some(*serial));
                self.older_copy = false;
                let now = self.latest(at);
                for account in self.accounts.values_mut() {
                    account.outdated = account.open
                        && (account.token.expires_at <= now
                            || self.revoked.contains_key(&account.token.id));
                }
            }
        }
        Ok(())
    }

    /// What has to hold after the last transaction. Only the debug builds look.
    pub(super) fn check_invariants(&self) {
        if !cfg!(debug_assertions) {
            return;
        }
        let is_revoked = |token: &Issued| self.revoked.contains_key(&token.id);
        assert!(self.root_keys.contains_key(&self.root_key));
        for (name, account) in &self.accounts {
            assert_eq!(account.token.subject, format!("user:{name}"));
            assert!(
                account.open || is_revoked(&account.token),
                "the token of a closed account is revoked"
            );
        }
        let limit = |token: &Issued| token.only_backend_clusters.to_owned();
        for session in self.sessions.values() {
            let account = self.accounts.get(&session.account);
            assert!(account.is_some(), "a session has an account");
            assert!(
                account.is_some_and(|account| {
                    account.open
                        && account.token.id == session.account_token
                        && limit(&account.token) == limit(&session.token)
                }) || is_revoked(&session.token),
                "a session has the limit of the account token that opened it, and ends with it"
            );
        }
        for mandate in self.mandates.values() {
            let account = self.accounts.get(&mandate.account);
            assert!(account.is_some(), "a mandate has an author");
            assert!(
                account.is_some_and(|account| {
                    account.open && is_kept_within(&limit(&mandate.token), &limit(&account.token))
                }) || is_revoked(&mandate.token),
                "a mandate has the limit of the account of its author, and ends with it"
            );
            assert_eq!(
                revision_number(&mandate.revision).and_then(|number| self.revisions.get(&number)),
                Some(&mandate.digest),
                "a revision names one content"
            );
        }
    }

    fn known(&mut self, holder: &Holder) -> Option<&mut Known> {
        match holder {
            Holder::Admin => None,
            Holder::Member(name) => Some(self.members.entry(name.to_owned()).or_default()),
            Holder::Client(name) => Some(self.clients.entry(name.to_owned()).or_default()),
        }
    }

    fn open_account_mut(&mut self, name: &Name) -> Result<&mut Account, Impossible> {
        (self.accounts.get_mut(name))
            .filter(|account| account.open)
            .ok_or(Impossible)
    }

    /// The number that the next list has to pass: some service can have a list with this one.
    pub fn last_serial(&self) -> Option<u64> {
        (self.lists.last_key_value().map(|(serial, _)| *serial))
            .max(self.restoration)
            .max(self.restored)
    }

    /// Whether this journal has all that this list says. Each list names what the ones before it did,
    /// as long as it is not over.
    pub(super) fn knows_list(&self, serial: u64, reference: &str) -> bool {
        (self.lists.get(&serial)).is_some_and(|known| known == reference)
            || self.restored.is_some_and(|restored| serial <= restored)
    }

    /// The time, for what would go wrong if it were too early: a clock can go back.
    ///
    /// The number of a list is never below its time, and a list can come from after this journal.
    pub(super) fn latest(&self, now: u64) -> u64 {
        now.max(self.latest)
            .max(self.last_serial().unwrap_or_default())
    }

    /// Whether this token still works: neither over nor revoked.
    pub fn is_live(&self, token: &Issued, now: u64) -> bool {
        token.expires_at > now && !self.revoked.contains_key(&token.id)
    }

    /// Every token that was signed.
    pub fn tokens(&self) -> impl Iterator<Item = &Issued> {
        let of_holders = (self.members.values())
            .chain(self.clients.values())
            .flat_map(|known| &known.tokens);
        (self.accounts.values().map(|account| &account.token))
            .chain(self.sessions.values().map(|session| &session.token))
            .chain(self.mandates.values().map(|mandate| &mandate.token))
            .chain(of_holders)
    }

    /// How many tokens a list would name, if all of them were revoked now.
    pub(super) fn not_over(&self, now: u64) -> usize {
        let signed = self
            .tokens()
            .filter(|token| !revocation::is_over(token.expires_at, now));
        let all: BTreeSet<_> = (signed.map(|token| &token.id))
            .chain(revocation::listed(&self.revoked, now))
            .collect();
        all.len()
    }

    /// The instances whose certificate is not over. The others left, or have to ask for another one.
    pub fn live_members(&self, now: u64) -> impl Iterator<Item = &Name> {
        (self.members.iter())
            .filter(move |(_, known)| {
                let certificate = known.certificate.as_ref();
                certificate.is_some_and(|certificate| certificate.expires_at > now)
            })
            .map(|(name, _)| name)
    }

    /// What is left to revoke of the sessions and the mandates of an account, over or not: what looks
    /// over on a clock that is ahead works again once the clock is right.
    pub(super) fn left_of(&self, account: &Name) -> impl Iterator<Item = &Issued> {
        let sessions = self.sessions.values().map(|one| (&one.account, &one.token));
        let mandates = self.mandates.values().map(|one| (&one.account, &one.token));
        (sessions.chain(mandates))
            .filter(move |(name, token)| *name == account && !self.revoked.contains_key(&token.id))
            .map(|(_, token)| token)
    }

    /// The live sessions of an account.
    pub fn sessions_of(&self, account: &Name, now: u64) -> Vec<&Session> {
        (self.sessions.values())
            .filter(|session| session.account == *account && self.is_live(&session.token, now))
            .collect()
    }

    /// The live mandates that an account granted.
    pub fn mandates_of(&self, account: &Name, now: u64) -> Vec<&Mandate> {
        (self.mandates.values())
            .filter(|mandate| mandate.account == *account && self.is_live(&mandate.token, now))
            .collect()
    }

    /// Whom the issuer believes: itself, minus what it revoked. Its own list is always fresh.
    pub(super) fn trust(&self, now: u64) -> Trust {
        let revoked: HashSet<Vec<u8>> = (self.revoked.keys())
            .map(|id| id.as_bytes().to_vec())
            .collect();
        Trust {
            revocation_list: Some(RevocationList {
                serial: self.last_serial().unwrap_or_default(),
                issued_at: now,
                expires_at: now.saturating_add(RevocationList::USABLE_FOR),
                revoked,
            }),
            ..self.keys()
        }
    }

    /// The root keys alone, to read what this issuer signed even when it is revoked.
    pub(super) fn keys(&self) -> Trust {
        Trust {
            keys: (self.root_keys.iter())
                .map(|(number, key)| (*number, *key))
                .collect(),
            revocation_list: None,
        }
    }
}
