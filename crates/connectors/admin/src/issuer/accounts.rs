//! # Accounts module
//!
//! The accounts of the operators: which operations they hold, and what ends with them.

use std::{collections::BTreeSet, str::FromStr};

use sozu_connector_contract::{
    actions::{
        Action, NotOfAnAccount, Operation, ResourceType, Unknown, account_operations,
        with_the_console,
    },
    types::BackendClusterId,
};

use crate::issuer::{
    names::Name,
    registry::{Issued, Mandate, Registry},
    sign::Contents,
};

/// How long an account token lasts when nobody says it, in seconds.
pub const DEFAULT_LIFETIME: u64 = 30 * 24 * 3600;

/// A word for a list of operations. The token holds the operations, never the word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// All the ordinary operations, without `member:enroll` nor `audit:read`.
    Operator,
}

impl Role {
    pub const ALL: [(&str, Self); 1] = [("operator", Self::Operator)];

    pub fn operations(self) -> BTreeSet<Operation> {
        match self {
            Self::Operator => (account_operations().into_iter())
                .filter(|(action, _)| {
                    !action.is_privileged()
                        && !matches!(action, Action::MemberEnroll | Action::AuditRead)
                })
                .collect(),
        }
    }
}

impl FromStr for Role {
    type Err = Unknown;

    fn from_str(text: &str) -> Result<Self, Unknown> {
        let known = Self::ALL.iter().find(|(name, _)| *name == text);
        known.map(|(_, role)| *role).ok_or(Unknown("role"))
    }
}

/// What an account holds when somebody asks for some operations: these, and those of the console
/// that go with them. The command shows the ones that were added, before it signs.
pub fn operations(asked: &BTreeSet<Operation>) -> Result<BTreeSet<Operation>, NotOfAnAccount> {
    with_the_console(asked.iter().copied())
}

/// What the account token holds: the operations of the account, and the proof of who it is.
pub(super) fn rights(operations: &BTreeSet<Operation>) -> BTreeSet<Operation> {
    let prove = (Action::AccountProve, ResourceType::Account);
    operations.iter().copied().chain([prove]).collect()
}

/// The operations of an account, from its token. A session holds no other one.
pub fn operations_of(token: &Issued) -> BTreeSet<Operation> {
    (token.rights.iter().copied())
        .filter(|(action, _)| *action != Action::AccountProve)
        .collect()
}

/// Whether what is kept to `these` backend clusters stays within `those`. None means no limit.
pub(super) fn is_kept_within(
    these: &BTreeSet<BackendClusterId>,
    those: &BTreeSet<BackendClusterId>,
) -> bool {
    those.is_empty() || (!these.is_empty() && these.is_subset(those))
}

/// What an account leaves behind when its token changes or when it closes, and that still works.
#[derive(Clone, Debug, Default)]
pub struct Stops {
    pub sessions: Vec<Issued>,
    pub mandates: Vec<Mandate>,
    /// The mandates that go on.
    pub kept: Vec<Mandate>,
}

/// Everything that was signed in the name of an account, and that still works.
pub(super) fn all(registry: &Registry, account: &Name, now: u64) -> Stops {
    let sessions = registry.sessions_of(account, now).into_iter();
    Stops {
        sessions: sessions.map(|session| session.token.to_owned()).collect(),
        mandates: (registry.mandates_of(account, now).into_iter())
            .map(Mandate::to_owned)
            .collect(),
        kept: Vec::new(),
    }
}

/// The same, minus the mandates that an account with this token could grant today. The sessions
/// always end: they hold the former operations, and a thief could have one.
pub(super) fn all_but_covered(
    registry: &Registry,
    account: &Name,
    next: &Contents,
    now: u64,
) -> Stops {
    let stops = all(registry, account, now);
    let (kept, mandates) = stops.mandates.into_iter().partition(|mandate| {
        mandate.token.rights.is_subset(&next.rights)
            && is_kept_within(&mandate.token.only_backend_clusters, &next.only_backend_clusters)
            // A mandate ends at the latest with the account.
            && mandate.token.expires_at <= next.expires_at
    });
    Stops {
        sessions: stops.sessions,
        mandates,
        kept,
    }
}
