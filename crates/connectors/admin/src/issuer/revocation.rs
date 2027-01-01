//! # Revocation module
//!
//! What names a revoked token, and the signed list of them that each service holds.

use std::{collections::BTreeMap, fmt};

use biscuit_auth::{Biscuit, builder::Term};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use sha2::{Digest as _, Sha256};
use sozu_connector_contract::{
    biscuit::{
        CLOCK_SKEW, MAX_LIFETIMES, RefusedList, RevocationList, RevocationListPolicy, Trust,
        open_revocation_list,
    },
    types::SignedList,
};

use crate::issuer::names::Name;

/// The most blocks that a service reads in a list.
pub const MAX_REVOKED: usize = 4096;

/// How many tokens that are not over the issuer signs at most, revoked or not: a list has to hold
/// them all, the day when everything is revoked. The rest is for tokens that the journal does not
/// know, as after a restoration.
pub const MAX_TOKENS: usize = MAX_REVOKED - 256;

/// The same for a session, which the admin asks for without anybody at the command line. However many
/// it asks for, the instances, the clients and the accounts can still be renewed.
pub const MAX_BEFORE_A_SESSION: usize = MAX_REVOKED / 4 * 3;

/// The same for a mandate, which can last seven days. However many there are, the operators can still
/// sign in: what blocks them then is over after 15 minutes.
pub const MAX_BEFORE_A_MANDATE: usize = MAX_REVOKED / 2;

/// The live sessions of one account, at most.
pub const MAX_SESSIONS_OF_AN_ACCOUNT: usize = 64;

/// The live mandates of one account, at most.
pub const MAX_MANDATES_OF_AN_ACCOUNT: usize = 128;

/// What names a block: its signature. `Debug` hides it, and no log nor answer holds one. Use
/// [`reference`](Self::reference) instead.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RevocationId(Vec<u8>);

impl RevocationId {
    pub(super) fn new(id: Vec<u8>) -> Self {
        Self(id)
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// How the audit of each service names a token: `token_ref` of
    /// [`Identity`](sozu_connector_contract::biscuit::Identity).
    pub fn reference(&self) -> String {
        short_digest(&self.0)
    }
}

impl fmt::Debug for RevocationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[masked]")
    }
}

/// In the journal only, which nobody but the issuer reads.
impl Serialize for RevocationId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&HEXLOWER.encode_display(&self.0))
    }
}

impl<'de> Deserialize<'de> for RevocationId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let id = HEXLOWER.decode(text.as_bytes());
        id.map(Self)
            .map_err(|_| D::Error::custom("expected a revocation identifier"))
    }
}

/// The number of the next list. Each service refuses a smaller one than it has.
///
/// The time counts as much as the last number. An issuer whose journal was restored from an older
/// copy would otherwise go back to a number that every service has passed, and no write would be
/// accepted until it caught up.
pub(super) fn next_serial(last: u64, now: u64) -> u64 {
    last.saturating_add(1).max(now)
}

/// The blocks that a list names now: those of the tokens that are not over, on the slowest clock.
pub(super) fn listed(
    revoked: &BTreeMap<RevocationId, u64>,
    now: u64,
) -> impl Iterator<Item = &RevocationId> {
    (revoked.iter())
        .filter(move |(_, until)| !is_over(**until, now))
        .map(|(id, _)| id)
}

/// Whether a token that ends then is over for every service, the one with the slowest clock too.
pub(super) fn is_over(until: u64, now: u64) -> bool {
    until.saturating_add(CLOCK_SKEW) <= now
}

/// What tells a list from another one that has its number.
pub(super) fn list_reference(list: &SignedList) -> String {
    short_digest(list.as_bytes())
}

fn short_digest(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes)[..8])
}

/// When a token is over at the latest, given its type alone.
pub(super) fn latest_end(token_type: &str, now: u64) -> u64 {
    let of_type = MAX_LIFETIMES.iter().find(|(name, _)| *name == token_type);
    let longest = MAX_LIFETIMES.iter().map(|(_, seconds)| *seconds).max();
    let seconds = of_type.map(|(_, seconds)| *seconds).or(longest);
    now.saturating_add(seconds.unwrap_or(u64::MAX))
}

/// Opens a list that this issuer signed, even one that is over: it still names what was revoked. So
/// does one that is not good yet, because it was signed when the clock was ahead.
pub(super) fn read_list(
    list: &SignedList,
    trust: &Trust,
    lb_cluster: &Name,
    now: u64,
) -> Result<RevocationList, RefusedList> {
    debug_assert!(trust.revocation_list.is_none(), "an older list is read too");
    let policy = RevocationListPolicy::new();
    let open = |now| open_revocation_list(list, trust, &policy, lb_cluster.as_str(), now);
    match open(now) {
        // Its shape, its signature and all its other rules passed. Only the time did not.
        Err(refused) if refused.0 == ["check:expired"] || refused.0 == ["check:issued-at"] => {
            let issued_at = issued_at(list, trust).ok_or(refused)?;
            open(issued_at)
        }
        opened => opened,
    }
}

/// When a list was signed, once the contract has opened it.
fn issued_at(list: &SignedList, trust: &Trust) -> Option<u64> {
    let choose = |number: Option<u32>| {
        number
            .and_then(|number| trust.keys.get(&number).copied())
            .ok_or(biscuit_auth::error::Format::UnknownPublicKey)
    };
    let list = Biscuit::from(list.as_bytes(), choose).ok()?;
    let query = "data($at) <- issued_at($at)";
    let facts: Vec<biscuit_auth::builder::Fact> = list.authorizer().ok()?.query(query).ok()?;
    match facts.as_slice() {
        [fact] => match fact.predicate.terms.as_slice() {
            [Term::Date(at)] => Some(*at),
            _ => None,
        },
        _ => None,
    }
}
