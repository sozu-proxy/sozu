//! # Grants module
//!
//! What the admin asks for with the token of somebody: a session, then a mandate. The policy of the
//! contract decides what the token allows, and the registry whether its account still is open.
//!
//! A refusal is noted in the journal with its codes. The codes that start with `issuer:` are those
//! of a rule that no policy holds.

use std::collections::BTreeSet;

use sozu_connector_contract::{
    actions::{Action, Operation, ResourceType, Service},
    biscuit::{Grant, Identity, LONG_GRANT, Presenter, Request, Token, Verified, verify},
    types::{BackendClusterId, Digest},
};

use crate::issuer::{
    Error, Given, Issuer, SESSION, accounts, audience, given,
    names::{self, Holder, Name},
    refuse_an_older_copy,
    registry::{Account, Change, Issued, Refused, Registry},
    revocation::{
        MAX_BEFORE_A_MANDATE, MAX_BEFORE_A_SESSION, MAX_MANDATES_OF_AN_ACCOUNT,
        MAX_SESSIONS_OF_AN_ACCOUNT,
    },
    sign::{self, Contents, Kind, Signer},
};

/// What an operator who shows their account token asks for. The session is kept to the same backend
/// clusters as the account, whatever they ask.
#[derive(Clone, Debug, Default)]
pub struct SessionRequest {
    /// The account of the session that asks for a new proof: the token of another account is then
    /// refused. None to sign in.
    pub account: Option<Name>,
    /// Everything that the account holds, when it is absent.
    pub operations: Option<BTreeSet<Operation>>,
    /// In seconds. [`SESSION`] when it is absent, or less when the account ends before.
    pub lasts: Option<u64>,
}

/// What an operator lets the controller do.
#[derive(Clone, Debug)]
pub struct MandateRequest {
    /// `r42`
    pub revision: String,
    /// The digest of this revision.
    pub digest: Digest,
    /// `http:lb-03`
    pub audiences: BTreeSet<String>,
    pub rights: BTreeSet<Operation>,
    /// The backend clusters that it is kept to. Those of the account when there is none.
    pub only_backend_clusters: BTreeSet<BackendClusterId>,
    /// In seconds. [`LONG_GRANT`] when it is absent, or less when the account ends before.
    pub lasts: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct MandateGiven {
    pub mandate: String,
    pub given: Given,
}

impl Issuer {
    /// Opens a session for the operator who shows their account token: the same operations or fewer,
    /// for 15 minutes at most, on every instance whose certificate is not over. The request names no
    /// instance, because no rule could check it.
    ///
    /// `presenter` is who the connection says that the caller is.
    pub fn open_session(
        &self,
        account_token: &Token,
        presenter: &Presenter,
        asked: &SessionRequest,
        now: u64,
    ) -> Result<Given, Error> {
        self.transaction(now, |registry| {
            refuse_an_older_copy(registry)?;
            let verified = verified("session", registry, account_token, now)?;
            let refused = |codes| refused("session", codes, Some(verified.identity()));
            let one = |code: &str| refused(vec![code.to_owned()]);
            let (name, account) = author(registry, &verified).map_err(one)?;
            let live = registry.sessions_of(&name, now).len();
            let signer = if live < MAX_SESSIONS_OF_AN_ACCOUNT {
                self.signer(registry, MAX_BEFORE_A_SESSION, now)
            } else {
                Err(Error::TooManyTokens(live))
            };
            let signer = signer.map_err(|err| noted(err, one))?;
            let account_end = account.token.expires_at;
            let rights = (asked.operations.to_owned())
                .unwrap_or_else(|| accounts::operations_of(&account.token));
            let until = match asked.lasts {
                Some(seconds) => now.saturating_add(seconds),
                None => now.saturating_add(SESSION).min(account_end),
            };
            let grant = Grant {
                rights: rights.iter().copied().collect(),
                audiences: Vec::new(),
                until,
                digest: None,
                signed_digest: None,
            };
            let proved = asked.account.as_ref().map_or("*", Name::as_str);
            let target = (Action::AccountProve, ResourceType::Account, proved);
            let clusters = &account.token.only_backend_clusters;
            let request = policy_request(registry, presenter, target, clusters, grant, now);
            (verified.authorize(&registry.trust(now), &self.policy, &request))
                .map_err(|refusal| refused(refusal.0))?;
            if sign::authority_id(account_token).as_ref() != Some(&account.token.id) {
                return Err(one("issuer:not-the-account-token"));
            }

            let kind = Kind::Session {
                account_expires_at: account_end,
                proved_at: now,
            };
            let members = registry.live_members(now);
            let operator = Operator {
                rights,
                ..Operator::of(&account.token)
            };
            let contents = operator.session(&registry.lb_cluster, kind, members, until);
            let signed = (signer.token(&contents, now)).map_err(|err| noted(err.into(), one))?;
            let change = Change::SessionOpened {
                account: name,
                proved_at: now,
                token: signed.issued.to_owned(),
            };
            Ok((vec![change], given(signed)))
        })
    }

    /// Signs the mandate that lets the controller bring one revision to some instances, for the
    /// operator of this session: no more than they hold, on the backend clusters that they are kept
    /// to, for 7 days at most, and never after the end of their account.
    pub fn grant_mandate(
        &self,
        session: &Token,
        presenter: &Presenter,
        asked: &MandateRequest,
        now: u64,
    ) -> Result<MandateGiven, Error> {
        self.transaction(now, |registry| {
            refuse_an_older_copy(registry)?;
            let verified = verified("mandate", registry, session, now)?;
            let refused = |codes| refused("mandate", codes, Some(verified.identity()));
            let one = |code: &str| refused(vec![code.to_owned()]);
            let (name, account) = author(registry, &verified).map_err(one)?;
            let live = registry.mandates_of(&name, now).len();
            let signer = if live < MAX_MANDATES_OF_AN_ACCOUNT {
                self.signer(registry, MAX_BEFORE_A_MANDATE, now)
            } else {
                Err(Error::TooManyTokens(live))
            };
            let signer = signer.map_err(|err| noted(err, one))?;
            let number = names::revision_number(&asked.revision)
                .ok_or_else(|| one("issuer:malformed-revision"))?;
            let until = match asked.lasts {
                Some(seconds) => now.saturating_add(seconds),
                None => (now.saturating_add(LONG_GRANT)).min(account.token.expires_at),
            };
            let grant = Grant {
                rights: asked.rights.iter().copied().collect(),
                audiences: asked.audiences.iter().cloned().collect(),
                until,
                digest: Some(asked.digest.to_owned()),
                signed_digest: registry.revisions.get(&number).cloned(),
            };
            let mandate = names::new_mandate();
            let target = (Action::MandateGrant, ResourceType::Mandate, &*mandate);
            let clusters = if asked.only_backend_clusters.is_empty() {
                &account.token.only_backend_clusters
            } else {
                &asked.only_backend_clusters
            };
            let request = policy_request(registry, presenter, target, clusters, grant, now);
            (verified.authorize(&registry.trust(now), &self.policy, &request))
                .map_err(|refusal| refused(refusal.0))?;
            let open = sign::authority_id(session).and_then(|id| registry.sessions.get(&id));
            if open.is_none_or(|session| session.account_token != account.token.id) {
                return Err(one("issuer:session-over"));
            }

            let lb_cluster = &registry.lb_cluster;
            let contents = Contents {
                kind: Kind::Mandate {
                    id: mandate.to_owned(),
                    revision: asked.revision.to_owned(),
                },
                subject: format!("controller:{lb_cluster}"),
                holder: Holder::Admin.identity(lb_cluster),
                audiences: asked.audiences.to_owned(),
                rights: asked.rights.to_owned(),
                only_backend_clusters: clusters.to_owned(),
                expires_at: until,
            };
            let signed = (signer.token(&contents, now)).map_err(|err| noted(err.into(), one))?;
            let change = Change::MandateGranted {
                mandate: mandate.to_owned(),
                account: name,
                revision: asked.revision.to_owned(),
                digest: asked.digest.to_owned(),
                token: signed.issued.to_owned(),
            };
            let answer = MandateGiven {
                mandate,
                given: given(signed),
            };
            Ok((vec![change], answer))
        })
    }
}

/// Whom a session is for, and what it holds.
pub(super) struct Operator<'a> {
    pub(super) subject: &'a str,
    pub(super) rights: BTreeSet<Operation>,
    pub(super) only_backend_clusters: &'a BTreeSet<BackendClusterId>,
}

impl<'a> Operator<'a> {
    /// The operator of this account token, with all that it holds.
    pub(super) fn of(account_token: &'a Issued) -> Self {
        Self {
            subject: &account_token.subject,
            rights: accounts::operations_of(account_token),
            only_backend_clusters: &account_token.only_backend_clusters,
        }
    }

    /// Whether a token can hold a session with these instances.
    pub(super) fn could_sign_in(
        self,
        registry: &Registry,
        members: &BTreeSet<&Name>,
        now: u64,
    ) -> bool {
        let until = now.saturating_add(SESSION);
        let kind = Kind::Session {
            account_expires_at: until,
            proved_at: now,
        };
        let lb_cluster = &registry.lb_cluster;
        let contents = self.session(lb_cluster, kind, members.iter().copied(), until);
        Signer::would_fit(&contents, lb_cluster, now)
    }

    fn session<'b>(
        self,
        lb_cluster: &Name,
        kind: Kind,
        members: impl Iterator<Item = &'b Name>,
        expires_at: u64,
    ) -> Contents {
        let audiences = (members.map(|member| audience(Service::Http, member)))
            .chain([Service::Admin, Service::Issuer].map(|to| audience(to, lb_cluster)));
        Contents {
            kind,
            subject: self.subject.to_owned(),
            holder: Holder::Admin.identity(lb_cluster),
            audiences: audiences.collect(),
            rights: self.rights,
            only_backend_clusters: self.only_backend_clusters.to_owned(),
            expires_at,
        }
    }
}

fn verified(asked: &str, registry: &Registry, token: &Token, now: u64) -> Result<Verified, Error> {
    verify(token, &registry.trust(now)).map_err(|refusal| refused(asked, refusal.0, None))
}

fn refused(asked: &str, codes: Vec<String>, identity: Option<&Identity>) -> Error {
    Error::Refused(Refused {
        asked: asked.to_owned(),
        codes,
        subject: identity.map(|identity| identity.subject.to_owned()),
        token: identity.map(|identity| identity.token_ref.to_owned()),
    })
}

/// A life that is too long, or one token too many, is a refusal, which the journal notes as the
/// others.
fn noted(error: Error, refused: impl Fn(&str) -> Error) -> Error {
    match error {
        Error::Sign(sign::Error::TooLong { .. }) => refused("issuer:too-long"),
        Error::Sign(sign::Error::AlreadyOver) => refused("issuer:already-over"),
        // Too many instances, or too many backend clusters, in one mandate.
        Error::Sign(sign::Error::Unusable(_)) => refused("issuer:too-large"),
        Error::TooManyTokens(_) => refused("issuer:too-many-tokens"),
        other => other,
    }
}

/// The open account in whose name a token speaks. The registry comes before the end of a token: one
/// that is still good opens nothing once its account is closed.
fn author<'a>(
    registry: &'a Registry,
    verified: &Verified,
) -> Result<(Name, &'a Account), &'static str> {
    let subject = verified.identity().subject.strip_prefix("user:");
    let name: Name = (subject.and_then(|name| name.parse().ok())).ok_or("issuer:no-account")?;
    let account = registry.accounts.get(&name).ok_or("issuer:no-account")?;
    if !account.open {
        return Err("issuer:account-closed");
    }
    Ok((name, account))
}

/// What the policy of the issuer decides on.
fn policy_request(
    registry: &Registry,
    presenter: &Presenter,
    (operation, on, id): (Action, ResourceType, &str),
    clusters: &BTreeSet<BackendClusterId>,
    grant: Grant,
    now: u64,
) -> Request {
    Request {
        service_name: registry.lb_cluster.to_string(),
        lb_cluster: registry.lb_cluster.to_string(),
        operation,
        resource: (on, id.to_owned()),
        affects: vec![on],
        // None says that what is signed has no limit: the policy refuses it to an author who has one.
        backend_clusters: clusters.iter().map(BackendClusterId::to_string).collect(),
        presenter: presenter.to_owned(),
        revision: None,
        idempotency_key: None,
        // Only a block that somebody adds looks at it, and the issuer takes whole tokens.
        request_digest: [0; 32],
        privileged_actions: Vec::new(),
        grant: Some(grant),
        now,
    }
}
