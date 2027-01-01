//! # Sign module
//!
//! What each token holds, and the one place where the issuer signs them. Each is read back with the
//! crate that every service uses, before anybody gets it.

use std::collections::BTreeSet;

use biscuit_auth::{
    UnverifiedBiscuit,
    builder::{Fact, Term},
};
use sozu_connector_contract::{
    actions::Operation,
    biscuit::{
        MAX_LIFETIMES, PublicKey, RefusedList, RevocationList, Token, Trust, token_limits, verify,
    },
    types::{BackendClusterId, SignedList},
};

use crate::issuer::{
    keys::{self, FIRST_ROOT_KEY, RootKey},
    names::Name,
    registry::Issued,
    revocation::{self, MAX_REVOKED, RevocationId},
};

/// The version of the facts, which every service checks.
const SCHEMA: i64 = 1;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Key(#[from] keys::Error),
    #[error("such a token lasts {} at most", duration(*limit))]
    TooLong { limit: u64 },
    #[error("a token has to end after it is signed")]
    AlreadyOver,
    /// Codes of the contract: too many rights or too many instances for one token.
    #[error("every service would refuse this token: {0}")]
    Unusable(String),
    #[error("every service would refuse this revocation list: {0}")]
    UnusableList(RefusedList),
    #[error("{0} tokens are revoked and not over yet, and a list names {MAX_REVOKED} at most")]
    TooManyRevoked(usize),
}

fn duration(seconds: u64) -> String {
    const DAY: u64 = 24 * 3600;
    match seconds {
        seconds if seconds >= 2 * DAY => format!("{} days", seconds / DAY),
        seconds if seconds >= 3600 => format!("{} h", seconds / 3600),
        seconds => format!("{} minutes", seconds / 60),
    }
}

/// The type of a token, with the facts that this type alone holds.
#[derive(Clone, Debug)]
pub(super) enum Kind {
    Account,
    Session {
        account_expires_at: u64,
        proved_at: u64,
    },
    Mandate {
        id: String,
        revision: String,
    },
    Service,
    Client,
}

impl Kind {
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Session { .. } => "session",
            Self::Mandate { .. } => "mandate",
            Self::Service => "service",
            Self::Client => "client",
        }
    }
}

/// The holder of a token that anyone may show. It then only reads, for an hour.
pub(crate) const BEARER: &str = "bearer";

/// What a token says.
#[derive(Clone, Debug)]
pub(super) struct Contents {
    pub(super) kind: Kind,
    pub(super) subject: String,
    /// The identity in the certificate of the one that may show it, or [`BEARER`].
    pub(super) holder: String,
    pub(super) audiences: BTreeSet<String>,
    pub(super) rights: BTreeSet<Operation>,
    /// The backend clusters that it is kept to. None means no limit.
    pub(super) only_backend_clusters: BTreeSet<BackendClusterId>,
    pub(super) expires_at: u64,
}

impl Contents {
    /// The longest life of such a token, in seconds.
    fn longest(&self) -> u64 {
        let of = |name: &str| {
            let limit = MAX_LIFETIMES.iter().find(|(kind, _)| *kind == name);
            // A type without a limit would be one that no service accepts.
            limit.map_or(0, |(_, seconds)| *seconds)
        };
        let of_type = of(self.kind.as_str());
        if self.holder == BEARER {
            of_type.min(of(BEARER))
        } else {
            of_type
        }
    }

    /// Refuses a life that is longer than the type of the token allows.
    ///
    /// This limit is here and nowhere else. The services look at the life that is left in a token:
    /// a mandate of 22 days would be refused for 15 days, then accepted for the last seven.
    pub(super) fn check_life(&self, now: u64) -> Result<(), Error> {
        let limit = self.longest();
        if self.expires_at <= now {
            Err(Error::AlreadyOver)
        } else if self.expires_at - now > limit {
            Err(Error::TooLong { limit })
        } else {
            Ok(())
        }
    }

    /// The facts of the authority block, as `policies/common.datalog` of the contract names them.
    fn facts(&self, lb_cluster: &Name) -> Vec<Fact> {
        let mut facts = vec![
            fact("schema", [Term::Integer(SCHEMA)]),
            fact("lb_cluster", [text(lb_cluster.as_str())]),
            fact("token_type", [text(self.kind.as_str())]),
            fact("subject", [text(&self.subject)]),
            fact("holder", [text(&self.holder)]),
            fact("expires_at", [Term::Date(self.expires_at)]),
        ];
        match &self.kind {
            Kind::Session {
                account_expires_at,
                proved_at,
            } => facts.extend([
                fact("account_expires_at", [Term::Date(*account_expires_at)]),
                fact("proved_at", [Term::Date(*proved_at)]),
            ]),
            Kind::Mandate { id, revision } => facts.extend([
                fact("mandate", [text(id)]),
                fact("mandate_revision", [text(revision)]),
            ]),
            Kind::Account | Kind::Service | Kind::Client => {}
        }
        facts.extend((self.audiences.iter()).map(|name| fact("audience", [text(name)])));
        facts.extend(self.rights.iter().map(|(action, on)| {
            let terms = [text(action.as_str()), text(on.as_str())];
            fact("right", terms)
        }));
        let clusters = self.only_backend_clusters.iter();
        facts.extend(clusters.map(|id| fact("only_backend_cluster", [text(id.as_str())])));
        facts
    }
}

fn fact(name: &str, terms: impl Into<Vec<Term>>) -> Fact {
    Fact::new(name.to_owned(), terms)
}

fn text(value: impl AsRef<str>) -> Term {
    Term::Str(value.as_ref().to_owned())
}

/// A token and what the journal keeps of it. `Debug` shows no part of the token.
#[derive(Clone, Debug)]
pub(super) struct Signed {
    pub(super) token: Token,
    pub(super) issued: Issued,
}

/// The root key, and what it takes to read back what it signs.
pub(super) struct Signer<'a> {
    root: RootKey,
    lb_cluster: &'a Name,
    trust: Trust,
}

impl<'a> Signer<'a> {
    pub(super) fn new(root: RootKey, number: u32, public: PublicKey, lb_cluster: &'a Name) -> Self {
        Self {
            root,
            lb_cluster,
            trust: Trust {
                keys: [(number, public)].into(),
                revocation_list: None,
            },
        }
    }

    /// Whether the services would take a token with these contents. It is signed by a key that
    /// nobody has, and thrown away.
    pub(super) fn would_fit(contents: &Contents, lb_cluster: &'a Name, now: u64) -> bool {
        let root = RootKey::of_nobody();
        let public = root.public();
        (Self::new(root, FIRST_ROOT_KEY, public, lb_cluster).token(contents, now)).is_ok()
    }

    /// Signs a token, never for longer than its type allows.
    pub(super) fn token(&self, contents: &Contents, now: u64) -> Result<Signed, Error> {
        contents.check_life(now)?;
        let token = Token::from(self.root.sign(contents.facts(self.lb_cluster))?);
        let id = self.read_back(&token, contents)?;
        Ok(Signed {
            token,
            issued: Issued {
                id,
                token_type: contents.kind.as_str().to_owned(),
                subject: contents.subject.to_owned(),
                holder: contents.holder.to_owned(),
                audiences: contents.audiences.to_owned(),
                rights: contents.rights.to_owned(),
                only_backend_clusters: contents.only_backend_clusters.to_owned(),
                expires_at: contents.expires_at,
            },
        })
    }

    /// Better an error here than a 401 from each instance.
    fn read_back(&self, token: &Token, contents: &Contents) -> Result<RevocationId, Error> {
        let unusable = |codes: String| Error::Unusable(codes);
        let verified =
            verify(token, &self.trust).map_err(|refusal| unusable(refusal.to_string()))?;
        // A limit that is lost would be a token for everything.
        let limit = verified.only_backend_clusters().into_iter().flatten();
        if !limit.eq(contents
            .only_backend_clusters
            .iter()
            .map(BackendClusterId::as_str))
        {
            return Err(unusable("malformed".to_owned()));
        }
        let identity = verified.identity();
        debug_assert_eq!(identity.subject, contents.subject);
        debug_assert_eq!(identity.token_type, contents.kind.as_str());
        let id = authority_id(token).ok_or_else(|| unusable("malformed".to_owned()))?;
        debug_assert_eq!(id.reference(), identity.token_ref);
        Ok(id)
    }

    /// Signs the list of the revoked tokens. It holds no audience, no holder and no right, so it is
    /// no token.
    pub(super) fn list(
        &self,
        serial: u64,
        revoked: BTreeSet<&RevocationId>,
        now: u64,
    ) -> Result<SignedList, Error> {
        if revoked.len() > MAX_REVOKED {
            return Err(Error::TooManyRevoked(revoked.len()));
        }
        let expires_at = now.saturating_add(RevocationList::USABLE_FOR);
        let blocks = (revoked.iter()).map(|id| Term::Bytes(id.as_bytes().to_vec()));
        let facts = vec![
            fact("schema", [Term::Integer(SCHEMA)]),
            fact("lb_cluster", [text(self.lb_cluster.as_str())]),
            fact("token_type", [text("revocation_list")]),
            fact("issued_at", [Term::Date(now)]),
            fact("expires_at", [Term::Date(expires_at)]),
            fact(
                "serial",
                [Term::Integer(i64::try_from(serial).unwrap_or(i64::MAX))],
            ),
            fact("revoked", [Term::Set(blocks.collect())]),
        ];
        let list = SignedList::from(self.root.sign(facts)?);
        let opened = revocation::read_list(&list, &self.trust, self.lb_cluster, now)
            .map_err(Error::UnusableList)?;
        debug_assert_eq!(opened.serial, serial);
        debug_assert_eq!(opened.revoked.len(), revoked.len());
        Ok(list)
    }
}

/// The identifier of the block that the issuer signed. Revoked, it stops all that was made of it.
pub(super) fn authority_id(token: &Token) -> Option<RevocationId> {
    let token = UnverifiedBiscuit::from_with_limits(token.as_bytes(), &token_limits()).ok()?;
    let id = token.revocation_identifiers().into_iter().next()?;
    Some(RevocationId::new(id))
}
