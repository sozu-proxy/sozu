//! # Issuer module
//!
//! What signs the tokens and the certificates that the connectors accept, and what revokes the
//! tokens. A certificate goes on until its end: it opens nothing without a token. The issuer is the
//! only one that holds the private root key, and it runs apart, as an account of its own.
//!
//! Each change is one transaction of the journal: read what is known, decide, sign, write the line,
//! and only then give the answer. The time is an argument everywhere.
//!
//! What the admin will ask over a socket, a session and a mandate, is here and has no command:
//! [`Issuer::open_session`] and [`Issuer::grant_mandate`] (`grants.rs`).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use sozu_connector_contract::{
    actions::{
        Action, NotOfAnAccount, Operation, ResourceType, Service,
        account_operations as every_operation, operation_text,
    },
    biscuit::{Policy, RefusedList, RevocationList, Token, verify},
    types::{BackendClusterId, SignedList},
};
use zeroize::Zeroizing;

use crate::issuer::{
    accounts::Stops,
    ca::{Authority, Certificate, Endpoint},
    grants::Operator,
    journal::{Decision, Journal},
    keys::{FIRST_ROOT_KEY, Keys},
    names::{Holder, Name},
    registry::{Change, FORMAT, Issued, Mandate, Refused, Registry},
    revocation::{MAX_TOKENS, RevocationId},
    sign::{BEARER, Contents, Kind, Signed, Signer},
};

pub mod accounts;
pub mod ca;
pub mod files;
pub mod grants;
pub mod journal;
pub mod keys;
pub mod names;
pub mod registry;
pub mod revocation;
pub mod sign;

/// The longest life of a session, in seconds.
pub const SESSION: u64 = 15 * 60;

/// The life of the token of an instance or of a client with a certificate, in seconds.
pub const SERVICE: u64 = 24 * 3600;

/// The life of a token that anyone may show, in seconds.
pub const BEARER_LIFETIME: u64 = 3600;

/// Where the identity of the admin is once `issuer init` ends.
const ADMIN: &str = "admin";

/// No variant holds a token, a key, nor the raw identifier of a token.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    File(#[from] files::Error),
    #[error(transparent)]
    Journal(#[from] journal::Error),
    #[error(transparent)]
    Key(#[from] keys::Error),
    #[error(transparent)]
    Certificate(#[from] ca::Error),
    #[error(transparent)]
    Sign(#[from] sign::Error),
    #[error("'{0}' holds something already, and an issuer never takes the place of another one")]
    NotEmpty(PathBuf),
    #[error(
        "this journal is an older copy: run `restore --revocation-list <file>` with the \
         newest list of an instance. Until then the issuer signs revocation lists only"
    )]
    Restored,
    #[error(
        "this journal is an older copy: it does not hold what `journal.head` says, or this file is not \
         there. Run `restore --revocation-list <file>` with the newest list of an instance. \
         Until then the issuer signs nothing, because its next list would give back what it revoked \
         since"
    )]
    OlderCopy,
    #[error(
        "{0} tokens are not over yet, and the issuer signs no more: one revocation list could not \
         name them all"
    )]
    TooManyTokens(usize),
    #[error(
        "with one more instance than these {0}, no operator could sign in: a session names each, and \
         a token has a size. An instance counts until its certificate is over"
    )]
    TooManyInstances(usize),
    #[error(
        "with one more instance than these {instances}, `{account}` could not sign in: a session \
         names each instance and each backend cluster that the account is kept to, and a token has a \
         size. Renew the account with fewer backend clusters first"
    )]
    NoRoomFor { account: Name, instances: usize },
    #[error(
        "nobody could sign in with this account: a session would name these {clusters} backend \
         clusters and {instances} instances, and a token has a size. Open several accounts, with \
         fewer backend clusters each"
    )]
    TooManyBackendClusters { clusters: usize, instances: usize },
    #[error("the name `{0}` is taken: the audit names it, even once the account is closed")]
    NameTaken(Name),
    #[error("no account `{0}`")]
    UnknownAccount(Name),
    #[error("the account `{0}` is closed")]
    ClosedAccount(Name),
    #[error(transparent)]
    NotOfAnAccount(#[from] NotOfAnAccount),
    #[error("an account without an operation opens nothing")]
    NoOperation,
    #[error("a token that names no instance opens nothing")]
    NoMember,
    #[error("no instance `{name}`. {}", known("The known ones are", members))]
    UnknownMember { name: Name, members: Vec<String> },
    #[error(
        "the client `{0}` has no certificate that lasts: sign one with `client-certificate`, or ask \
         for a token that anyone may show, to read only, with `--bearer`"
    )]
    NoCertificate(Name),
    #[error("{} is no operation of an instance", operation_text(.0))]
    NotOfAnInstance(Operation),
    #[error("{} is no read, and a token that anyone may show only reads", operation_text(.0))]
    NotARead(Operation),
    #[error("the account `{0}` changed while this command waited: run it again")]
    Changed(Name),
    #[error("nothing that the issuer signed has this name: `{0}`")]
    UnknownToken(String),
    /// Whoever pastes a token there by mistake does not get it back on the screen.
    #[error("expected {0}")]
    NotAReference(&'static str),
    #[error("this issuer did not sign this token: {0}")]
    NotOurs(String),
    #[error(
        "this token opens the account `{0}`, whose sessions and mandates would go on: run \
         `account renew {0}` or `account close {0}`, which stop everything"
    )]
    AccountToken(Name),
    #[error("this issuer did not sign this revocation list: {0}")]
    NotOurList(RefusedList),
    #[error(
        "the journal knows this list already, so it says nothing of what came after: take the \
         newest one that an instance holds"
    )]
    KnownList,
    #[error(
        "this list is older than the number {0}, which an instance had: take the newest one that an \
         instance holds"
    )]
    OlderList(u64),
    #[error("refused: {}", .0.codes.join(" + "))]
    Refused(Refused),
}

fn known(what: &str, names: &[String]) -> String {
    if names.is_empty() {
        "There is none yet".to_owned()
    } else {
        format!("{what} {}", names.join(", "))
    }
}

/// An issuer, and the directory that it alone reads.
pub struct Issuer {
    directory: PathBuf,
    journal: Journal,
    keys: Keys,
    policy: Policy,
}

/// What to do of an account.
#[derive(Clone, Debug)]
pub struct AccountRequest {
    pub account: Name,
    /// The operations that the account is for. [`accounts::operations`] adds those of the console.
    pub asked: BTreeSet<Operation>,
    /// The backend clusters that the account is kept to, and all that it signs for with it. None
    /// means no limit.
    pub only_backend_clusters: BTreeSet<BackendClusterId>,
    /// In seconds since the Unix epoch.
    pub expires_at: u64,
}

/// A token that was signed, and its end.
#[derive(Clone, Debug)]
pub struct Given {
    pub token: Token,
    pub issued: Issued,
}

/// What an instance needs to start.
#[derive(Clone, Debug)]
pub struct MemberIdentity {
    pub certificate: Certificate,
    pub given: Given,
}

/// What a client may do on some instances.
#[derive(Clone, Debug)]
pub struct ClientRequest {
    pub client: Name,
    pub members: BTreeSet<Name>,
    pub operations: BTreeSet<Operation>,
    /// The backend clusters that the token is kept to. None means no limit.
    pub only_backend_clusters: BTreeSet<BackendClusterId>,
    /// Anyone may show the token. It then only reads.
    pub bearer: bool,
    /// In seconds. As long as the contract allows, when it is absent.
    pub lasts: Option<u64>,
}

/// What to revoke. An account is renewed or closed instead.
#[derive(Clone, Debug)]
pub enum Target {
    /// A token that somebody found.
    Token(Token),
    /// The reference of a token in an audit.
    Reference(String),
    Mandate(String),
    /// Every token of this client.
    Client(Name),
    /// Every token of this instance.
    Member(Name),
}

/// A list that was signed, and its number.
#[derive(Clone, Debug)]
pub struct ListGiven {
    pub list: SignedList,
    pub serial: u64,
    /// How many tokens it names.
    pub revoked: usize,
}

/// What a renewal would stop, to show it before it is done.
#[derive(Clone, Debug)]
pub struct Renewal {
    pub stops: Stops,
    /// The account token that it takes the place of.
    former: RevocationId,
}

impl Renewal {
    /// Whether nothing happened since `self` that whoever read it would want to know: another
    /// renewal, or a mandate that would go on.
    fn still_is(&self, now: &Self) -> bool {
        let shown = |kept: &Mandate| self.stops.kept.iter().any(|known| known.id == kept.id);
        self.former == now.former && now.stops.kept.iter().all(shown)
    }
}

/// What [`Issuer::restore`] would do.
#[derive(Clone, Debug)]
pub struct Restoration {
    /// The accounts that it would leave open.
    pub open: Vec<AfterRestoration>,
    /// The journal knows this list: unless an instance has a newer one, nothing was revoked after
    /// the copy.
    pub known: bool,
}

/// An open account, once the journal is restored.
#[derive(Clone, Debug)]
pub struct AfterRestoration {
    pub account: Name,
    /// The list names its token: the account was closed or renewed after the copy.
    pub revoked: bool,
    /// Its token is over. A list no longer names it then, so the same could have happened.
    pub over: bool,
}

impl Issuer {
    /// Creates the root key, the authority, the identity of the admin, then the journal. A crash in
    /// between leaves a directory that no command takes.
    pub fn init(
        directory: &Path,
        lb_cluster: &Name,
        admin_endpoints: &[Endpoint],
        now: u64,
    ) -> Result<Self, Error> {
        files::create_directory(directory)?;
        let directory = &files::resolve(directory)?;
        files::refuse_rights_under(directory)?;
        if !files::is_empty(directory)? {
            return Err(Error::NotEmpty(directory.to_owned()));
        }
        let issuer = Self::at(directory);
        let (root, key) = issuer.keys.create()?;
        let authority = Authority::create(directory, lb_cluster, &key, now)?;

        let admin = directory.join(ADMIN);
        files::create_directory(&admin)?;
        let admin_key = keys::new_certificate_key()?;
        let request = ca::Request::of(&admin, &admin_key)?;
        let holder = Holder::Admin;
        let certificate =
            authority.sign(key, &request, &holder, lb_cluster, admin_endpoints, now)?;
        let pem = Zeroizing::new(admin_key.serialize_pem());
        files::write_new(&admin.join("admin.key"), pem.as_bytes())?;
        files::write_new(&admin.join("admin.pem"), certificate.pem.as_bytes())?;
        files::write_new(&admin.join("authority.pem"), authority.pem.as_bytes())?;
        let key = root.to_string();
        let name = public_key_file(lb_cluster, FIRST_ROOT_KEY);
        files::write_new(&admin.join(name), format!("{key}\n").as_bytes())?;

        let changes = vec![
            Change::Initialised {
                format: FORMAT,
                lb_cluster: lb_cluster.to_owned(),
                root_key: FIRST_ROOT_KEY,
                public_key: key,
            },
            Change::CertificateSigned {
                holder,
                certificate: certificate.issued,
            },
        ];
        issuer.journal.create(now, changes)?;
        Ok(issuer)
    }

    /// Opens what [`init`](Self::init) made, and refuses it when another account has a right on any
    /// of its files.
    pub fn open(directory: &Path) -> Result<Self, Error> {
        let directory = files::resolve(directory)?;
        files::refuse_rights_under(&directory)?;
        Ok(Self::at(&directory))
    }

    /// Refuses a path in the directory of the issuer, where what a command writes for somebody could
    /// take the place of a key.
    pub fn refuse_inside(&self, path: &Path) -> Result<(), Error> {
        Ok(files::refuse_inside(&self.directory, path)?)
    }

    fn at(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
            journal: Journal::new(directory),
            keys: Keys::new(directory),
            policy: Policy::of(Service::Issuer),
        }
    }

    /// Where the identity of the admin is.
    pub fn admin_directory(&self) -> PathBuf {
        self.directory.join(ADMIN)
    }

    pub fn registry(&self) -> Result<Registry, Error> {
        Ok(self.journal.read()?)
    }

    /// The certificate of the authority, in PEM, its fingerprint and its end.
    pub fn authority(&self) -> Result<(String, String, u64), Error> {
        let authority = Authority::read(&self.directory)?;
        Ok((authority.pem, authority.fingerprint, authority.expires_at))
    }

    /// A transaction that notes what a token was refused. What the issuer did not sign leaves no
    /// line: anybody can make as much of it as they want.
    fn transaction<T>(
        &self,
        now: u64,
        decide: impl FnOnce(&Registry) -> Decision<T, Error>,
    ) -> Result<T, Error> {
        self.journal.transaction(now, decide, |error| match error {
            Error::Refused(refused) if refused.subject.is_some() => {
                Some(Change::Refused(refused.to_owned()))
            }
            _ => None,
        })
    }

    /// What signs everything but a revocation list: it refuses while the journal is an older copy,
    /// and when `most` tokens are not over.
    fn signer<'a>(
        &self,
        registry: &'a Registry,
        most: usize,
        now: u64,
    ) -> Result<Signer<'a>, Error> {
        refuse_an_older_copy(registry)?;
        let tokens = registry.not_over(now);
        if tokens >= most {
            return Err(Error::TooManyTokens(tokens));
        }
        self.list_signer(registry)
    }

    fn list_signer<'a>(&self, registry: &'a Registry) -> Result<Signer<'a>, Error> {
        if registry.older_copy {
            return Err(Error::OlderCopy);
        }
        let number = registry.root_key;
        let public = (registry.root_keys.get(&number)).ok_or(journal::Error::Contradiction)?;
        let root = self.keys.root(number, public)?;
        Ok(Signer::new(root, number, *public, &registry.lb_cluster))
    }

    // -------------------------------------------------------------------------
    // Accounts

    /// Says what [`open_account`](Self::open_account) would refuse, before anybody reads what the
    /// account would hold.
    pub fn check_new_account(&self, request: &AccountRequest, now: u64) -> Result<(), Error> {
        new_account(&self.registry()?, request, now).map(|_| ())
    }

    /// Opens an account and signs its token.
    pub fn open_account(&self, request: &AccountRequest, now: u64) -> Result<Given, Error> {
        self.transaction(now, |registry| {
            let contents = new_account(registry, request, now)?;
            let signed = (self.signer(registry, MAX_TOKENS, now)?).token(&contents, now)?;
            let change = Change::AccountOpened {
                account: request.account.to_owned(),
                asked: request.asked.to_owned(),
                token: signed.issued.to_owned(),
            };
            Ok((vec![change], given(signed)))
        })
    }

    /// What [`renew_account`](Self::renew_account) would stop, or refuse.
    pub fn preview_renewal(
        &self,
        request: &AccountRequest,
        keep_mandates: bool,
        now: u64,
    ) -> Result<Renewal, Error> {
        renewal(&self.registry()?, request, keep_mandates, now).map(|(_, renewal)| renewal)
    }

    /// Signs a new token for an account, and stops the former one with all that came from it: its
    /// sessions and its mandates, in the same transaction. Otherwise a thief would keep a session,
    /// and take a mandate of seven days with it.
    ///
    /// With `keep_mandates`, a mandate goes on when the account could still grant it as it is.
    ///
    /// `shown` is what somebody read before they said yes. The renewal is refused when it would do
    /// something else by now.
    pub fn renew_account(
        &self,
        request: &AccountRequest,
        keep_mandates: bool,
        shown: Option<&Renewal>,
        now: u64,
    ) -> Result<(Given, Stops), Error> {
        self.transaction(now, |registry| {
            let account = open_account(registry, &request.account)?;
            let (contents, renewal) = renewal(registry, request, keep_mandates, now)?;
            if shown.is_some_and(|shown| !shown.still_is(&renewal)) {
                return Err(Error::Changed(request.account.to_owned()));
            }
            let stops = renewal.stops;
            let signed = (self.signer(registry, MAX_TOKENS, now)?).token(&contents, now)?;
            let left = (registry.left_of(&request.account))
                .filter(|token| !stops.kept.iter().any(|kept| kept.token.id == token.id));
            let mut changes = revoke_all(left.chain([&account.token]));
            changes.push(Change::AccountRenewed {
                account: request.account.to_owned(),
                asked: request.asked.to_owned(),
                token: signed.issued.to_owned(),
            });
            Ok((changes, (given(signed), stops)))
        })
    }

    /// What [`close_account`](Self::close_account) would stop.
    pub fn stopped_by_closure(&self, account: &Name, now: u64) -> Result<Stops, Error> {
        let registry = self.registry()?;
        open_account(&registry, account)?;
        Ok(accounts::all(&registry, account, now))
    }

    /// Closes an account for good, with its sessions and its mandates. It signs nothing, so it works
    /// on an older copy of the journal too.
    pub fn close_account(&self, account: &Name, now: u64) -> Result<Stops, Error> {
        self.transaction(now, |registry| {
            let token = &open_account(registry, account)?.token;
            let stops = accounts::all(registry, account, now);
            let mut changes = revoke_all(registry.left_of(account).chain([token]));
            changes.push(Change::AccountClosed {
                account: account.to_owned(),
            });
            Ok((changes, stops))
        })
    }

    // -------------------------------------------------------------------------
    // Instances and clients

    /// Signs the certificate and the token of an instance, which lets it publish its observations
    /// and nothing else. The same call renews them.
    ///
    /// It refuses an instance that would leave no room in a session for the operations of an account
    /// that has them all, or for the backend clusters of one that is open. Otherwise nobody could
    /// sign in any more.
    pub fn sign_member(
        &self,
        member: &Name,
        request: &ca::Request,
        endpoints: &[Endpoint],
        now: u64,
    ) -> Result<MemberIdentity, Error> {
        self.transaction(now, |registry| {
            let mut members: BTreeSet<&Name> = registry.live_members(now).collect();
            members.insert(member);
            refuse_a_long_session(registry, &members, now)?;
            let holder = Holder::Member(member.to_owned());
            let identity = holder.identity(&registry.lb_cluster);
            let contents = Contents {
                kind: Kind::Service,
                subject: identity.to_owned(),
                holder: identity,
                audiences: [audience(Service::Admin, &registry.lb_cluster)].into(),
                rights: [(Action::ObservationPublish, ResourceType::Observation)].into(),
                only_backend_clusters: BTreeSet::new(),
                expires_at: now.saturating_add(SERVICE),
            };
            let signed = (self.signer(registry, MAX_TOKENS, now)?).token(&contents, now)?;
            let certificate = self.certificate(registry, &holder, request, endpoints, now)?;
            let changes = vec![
                Change::CertificateSigned {
                    holder: holder.to_owned(),
                    certificate: certificate.issued.to_owned(),
                },
                Change::TokenSigned {
                    holder,
                    token: signed.issued.to_owned(),
                },
            ];
            let identity = MemberIdentity {
                certificate,
                given: given(signed),
            };
            Ok((changes, identity))
        })
    }

    /// Signs the certificate of a client. It opens nothing without a token.
    pub fn sign_client(
        &self,
        client: &Name,
        request: &ca::Request,
        now: u64,
    ) -> Result<Certificate, Error> {
        self.transaction(now, |registry| {
            let holder = Holder::Client(client.to_owned());
            let certificate = self.certificate(registry, &holder, request, &[], now)?;
            let change = Change::CertificateSigned {
                holder,
                certificate: certificate.issued.to_owned(),
            };
            Ok((vec![change], certificate))
        })
    }

    fn certificate(
        &self,
        registry: &Registry,
        holder: &Holder,
        request: &ca::Request,
        endpoints: &[Endpoint],
        now: u64,
    ) -> Result<Certificate, Error> {
        refuse_an_older_copy(registry)?;
        let authority = Authority::read(&self.directory)?;
        let key = self.keys.authority()?;
        let lb_cluster = &registry.lb_cluster;
        Ok(authority.sign(key, request, holder, lb_cluster, endpoints, now)?)
    }

    /// Signs the token of a client, for some instances. It belongs to the certificate of this client,
    /// unless anyone may show it.
    pub fn sign_client_token(&self, request: &ClientRequest, now: u64) -> Result<Given, Error> {
        self.transaction(now, |registry| {
            let contents = client_contents(registry, request, now)?;
            let signed = (self.signer(registry, MAX_TOKENS, now)?).token(&contents, now)?;
            let change = Change::TokenSigned {
                holder: Holder::Client(request.client.to_owned()),
                token: signed.issued.to_owned(),
            };
            Ok((vec![change], given(signed)))
        })
    }

    // -------------------------------------------------------------------------
    // Revocation

    /// Revokes tokens, and gives those that still worked. The services know it from the next list.
    ///
    /// What is over is revoked too: on a clock that is ahead, it only looks so.
    pub fn revoke(&self, target: &Target, now: u64) -> Result<Vec<Issued>, Error> {
        self.transaction(now, |registry| {
            let mut tokens = find(registry, target, now)?;
            tokens.retain(|token| !registry.revoked.contains_key(&token.id));
            let mut accounts = registry.accounts.iter();
            let opened = accounts
                .find(|(_, account)| tokens.iter().any(|token| token.id == account.token.id));
            if let Some((name, _)) = opened {
                return Err(Error::AccountToken(name.to_owned()));
            }
            let changes = revoke_all(tokens.iter());
            tokens.retain(|token| registry.is_live(token, now));
            Ok((changes, tokens))
        })
    }

    /// Signs the list of what is revoked, for the instances. They want a new one every 10 minutes.
    pub fn sign_revocation_list(&self, now: u64) -> Result<ListGiven, Error> {
        self.transaction(now, |registry| {
            let last = registry.last_serial().unwrap_or_default();
            let serial = revocation::next_serial(last, now);
            let revoked: BTreeSet<_> = revocation::listed(&registry.revoked, now).collect();
            let count = revoked.len();
            let list = self.list_signer(registry)?.list(serial, revoked, now)?;
            let change = Change::ListSigned {
                serial,
                list: revocation::list_reference(&list),
            };
            let answer = ListGiven {
                list,
                serial,
                revoked: count,
            };
            Ok((vec![change], answer))
        })
    }

    /// Compares the newest list that a service holds with the journal. One that the journal does not
    /// know shows that this journal is an older copy: the issuer takes what the list revokes, and
    /// signs revocation lists only until [`restore`](Self::restore).
    ///
    /// Gives whether the journal is an older copy.
    pub fn compare_list(&self, list: &SignedList, now: u64) -> Result<bool, Error> {
        self.transaction(now, |registry| {
            let opened = open_list(registry, list, now)?;
            if registry.knows_list(opened.serial, &revocation::list_reference(list)) {
                return Ok((Vec::new(), is_an_older_copy(registry)));
            }
            let mut changes = take_over(registry, &opened, now);
            changes.push(Change::RestorationFound {
                serial: opened.serial,
            });
            Ok((changes, true))
        })
    }

    /// What [`restore`](Self::restore) would do, or refuse.
    pub fn preview_restoration(&self, list: &SignedList, now: u64) -> Result<Restoration, Error> {
        let registry = self.registry()?;
        let (list, known) = newest_list(&registry, list, now)?;
        let latest = registry.latest(now).max(list.serial);
        let open = registry.accounts.iter().filter(|(_, account)| account.open);
        let open = open.map(|(name, account)| AfterRestoration {
            account: name.to_owned(),
            revoked: list.revoked.contains(account.token.id.as_bytes())
                || registry.revoked.contains_key(&account.token.id),
            over: account.token.expires_at <= latest,
        });
        Ok(Restoration {
            open: open.collect(),
            known,
        })
    }

    /// Takes the newest list that an instance holds into a journal that was restored from an older
    /// copy, and lets the issuer sign again. Gives how many tokens this list revokes.
    pub fn restore(&self, list: &SignedList, now: u64) -> Result<usize, Error> {
        self.transaction(now, |registry| {
            let (list, _) = newest_list(registry, list, now)?;
            let mut changes = take_over(registry, &list, now);
            changes.push(Change::Restored {
                serial: list.serial,
            });
            Ok((changes, list.revoked.len()))
        })
    }
}

/// `http:lb-03`
pub(crate) fn audience(service: Service, name: &Name) -> String {
    format!("{service}:{name}")
}

fn given(signed: Signed) -> Given {
    Given {
        token: signed.token,
        issued: signed.issued,
    }
}

fn open_account<'a>(registry: &'a Registry, name: &Name) -> Result<&'a registry::Account, Error> {
    let account =
        (registry.accounts.get(name)).ok_or_else(|| Error::UnknownAccount(name.to_owned()))?;
    if !account.open {
        return Err(Error::ClosedAccount(name.to_owned()));
    }
    Ok(account)
}

/// The operations of an account, `account:prove` not among them.
fn account_operations(request: &AccountRequest) -> Result<BTreeSet<Operation>, Error> {
    if request.asked.is_empty() {
        return Err(Error::NoOperation);
    }
    Ok(accounts::operations(&request.asked)?)
}

/// The token of an account with which its operator can sign in.
fn account_contents(
    registry: &Registry,
    request: &AccountRequest,
    now: u64,
) -> Result<Contents, Error> {
    let lb_cluster = &registry.lb_cluster;
    let contents = Contents {
        kind: Kind::Account,
        subject: format!("user:{}", request.account),
        // The admin carries it to the issuer: it alone opens the socket.
        holder: Holder::Admin.identity(lb_cluster),
        audiences: [audience(Service::Issuer, lb_cluster)].into(),
        rights: accounts::rights(&account_operations(request)?),
        only_backend_clusters: request.only_backend_clusters.to_owned(),
        expires_at: request.expires_at,
    };
    contents.check_life(now)?;
    let members = registry.live_members(now).collect();
    let operator = Operator {
        subject: &contents.subject,
        rights: account_operations(request)?,
        only_backend_clusters: &contents.only_backend_clusters,
    };
    if !operator.could_sign_in(registry, &members, now) {
        return Err(Error::TooManyBackendClusters {
            clusters: contents.only_backend_clusters.len(),
            instances: members.len(),
        });
    }
    Ok(contents)
}

/// Refuses these instances when a session could not name them all.
fn refuse_a_long_session(
    registry: &Registry,
    members: &BTreeSet<&Name>,
    now: u64,
) -> Result<(), Error> {
    let instances = members.len() - 1;
    // Without a limit, no account holds more than this one.
    let longest = Operator {
        subject: &format!("user:{}", "x".repeat(63)),
        rights: every_operation(),
        only_backend_clusters: &BTreeSet::new(),
    };
    if !longest.could_sign_in(registry, members, now) {
        return Err(Error::TooManyInstances(instances));
    }
    let limited = (registry.accounts.iter()).filter(|(_, account)| {
        let token = &account.token;
        account.open && token.expires_at > now && !token.only_backend_clusters.is_empty()
    });
    for (name, account) in limited {
        if !Operator::of(&account.token).could_sign_in(registry, members, now) {
            return Err(Error::NoRoomFor {
                account: name.to_owned(),
                instances,
            });
        }
    }
    Ok(())
}

fn client_contents(
    registry: &Registry,
    request: &ClientRequest,
    now: u64,
) -> Result<Contents, Error> {
    if request.members.is_empty() {
        return Err(Error::NoMember);
    }
    for member in &request.members {
        if !registry.members.contains_key(member) {
            return Err(Error::UnknownMember {
                name: member.to_owned(),
                members: registry.members.keys().map(Name::to_string).collect(),
            });
        }
    }
    let certificate = (registry.clients.get(&request.client))
        .and_then(|known| known.certificate.as_ref())
        .filter(|certificate| certificate.expires_at > now);
    if !request.bearer && certificate.is_none() {
        return Err(Error::NoCertificate(request.client.to_owned()));
    }
    if request.operations.is_empty() {
        return Err(Error::NoOperation);
    }
    let known = client_operations();
    for operation in &request.operations {
        if !known.contains(operation) {
            return Err(Error::NotOfAnInstance(*operation));
        }
        if request.bearer && !operation.0.is_read() {
            return Err(Error::NotARead(*operation));
        }
    }
    let identity = Holder::Client(request.client.to_owned()).identity(&registry.lb_cluster);
    let (holder, longest) = if request.bearer {
        (BEARER.to_owned(), BEARER_LIFETIME)
    } else {
        (identity.to_owned(), SERVICE)
    };
    Ok(Contents {
        kind: Kind::Client,
        subject: identity,
        holder,
        audiences: (request.members.iter())
            .map(|member| audience(Service::Http, member))
            .collect(),
        rights: request.operations.to_owned(),
        only_backend_clusters: request.only_backend_clusters.to_owned(),
        expires_at: now.saturating_add(request.lasts.unwrap_or(longest)),
    })
}

/// What the token of a new account holds.
fn new_account(registry: &Registry, request: &AccountRequest, now: u64) -> Result<Contents, Error> {
    refuse_an_older_copy(registry)?;
    if registry.accounts.contains_key(&request.account) {
        return Err(Error::NameTaken(request.account.to_owned()));
    }
    account_contents(registry, request, now)
}

/// What the next token of an account holds, and what stops for it.
fn renewal(
    registry: &Registry,
    request: &AccountRequest,
    keep_mandates: bool,
    now: u64,
) -> Result<(Contents, Renewal), Error> {
    refuse_an_older_copy(registry)?;
    let account = &request.account;
    let former = open_account(registry, account)?.token.id.to_owned();
    let contents = account_contents(registry, request, now)?;
    let stops = if keep_mandates {
        accounts::all_but_covered(registry, account, &contents, now)
    } else {
        accounts::all(registry, account, now)
    };
    Ok((contents, Renewal { stops, former }))
}

/// Until the newest list is taken back, the issuer does not know what it revoked.
fn refuse_an_older_copy(registry: &Registry) -> Result<(), Error> {
    if registry.older_copy {
        Err(Error::OlderCopy)
    } else if registry.restoration.is_some() {
        Err(Error::Restored)
    } else {
        Ok(())
    }
}

/// Whether the journal waits for [`Issuer::restore`].
pub fn is_an_older_copy(registry: &Registry) -> bool {
    refuse_an_older_copy(registry).is_err()
}

fn revoke_all<'a>(tokens: impl Iterator<Item = &'a Issued>) -> Vec<Change> {
    tokens
        .map(|token| Change::Revoked {
            id: token.id.to_owned(),
            until: token.expires_at,
        })
        .collect()
}

/// What a client can be allowed on an instance: what its routes ask for.
pub fn client_operations() -> BTreeSet<Operation> {
    use sozu_connector_contract::actions::HTTP_ROUTES;

    (HTTP_ROUTES.iter())
        .flat_map(|route| route.rights)
        .flat_map(|right| right.affects.iter().map(|on| (right.action, *on)))
        .collect()
}

/// The tokens that a target names, over or not. An instance and a client can have a certificate and
/// no token yet.
fn find(registry: &Registry, target: &Target, now: u64) -> Result<Vec<Issued>, Error> {
    let unknown = |name: &str| Error::UnknownToken(name.to_owned());
    match target {
        Target::Token(token) => Ok(vec![found_token(registry, token, now)?]),
        Target::Reference(reference) => {
            if !names::is_a_reference(reference) {
                return Err(Error::NotAReference("16 hexadecimal digits"));
            }
            if let Some(token) = registry
                .tokens()
                .find(|token| token.id.reference() == *reference)
            {
                return Ok(vec![token.to_owned()]);
            }
            // The former token of an account, which its renewal revoked.
            let mut revoked = registry.revoked.keys();
            (revoked.any(|id| id.reference() == *reference))
                .then(Vec::new)
                .ok_or_else(|| unknown(reference))
        }
        Target::Mandate(id) => {
            if !names::is_a_mandate(id) {
                return Err(Error::NotAReference("`mdt-` and 16 letters and digits"));
            }
            (registry.mandates.get(id))
                .map(|mandate| vec![mandate.token.to_owned()])
                .ok_or_else(|| unknown(id))
        }
        Target::Client(name) => (registry.clients.get(name))
            .map(|client| client.tokens.to_owned())
            .ok_or_else(|| unknown(name.as_str())),
        Target::Member(name) => (registry.members.get(name))
            .map(|member| member.tokens.to_owned())
            .ok_or_else(|| unknown(name.as_str())),
    }
}

/// A token that somebody found. It is revoked even when the journal does not know it, as after a
/// restoration: the signature is enough.
fn found_token(registry: &Registry, token: &Token, now: u64) -> Result<Issued, Error> {
    let verified =
        verify(token, &registry.keys()).map_err(|refusal| Error::NotOurs(refusal.to_string()))?;
    let id = sign::authority_id(token).ok_or_else(|| Error::NotOurs("malformed".to_owned()))?;
    if let Some(known) = registry.tokens().find(|known| known.id == id) {
        return Ok(known.to_owned());
    }
    let identity = verified.identity();
    Ok(Issued {
        id,
        expires_at: revocation::latest_end(&identity.token_type, registry.latest(now)),
        token_type: identity.token_type.to_owned(),
        subject: identity.subject.to_owned(),
        holder: String::new(),
        audiences: BTreeSet::new(),
        rights: BTreeSet::new(),
        only_backend_clusters: BTreeSet::new(),
    })
}

fn open_list(registry: &Registry, list: &SignedList, now: u64) -> Result<RevocationList, Error> {
    revocation::read_list(list, &registry.keys(), &registry.lb_cluster, now)
        .map_err(Error::NotOurList)
}

/// The list that somebody gives as the newest one, and whether the journal knows it.
fn newest_list(
    registry: &Registry,
    list: &SignedList,
    now: u64,
) -> Result<(RevocationList, bool), Error> {
    let opened = open_list(registry, list, now)?;
    let known = registry.knows_list(opened.serial, &revocation::list_reference(list));
    if known && !is_an_older_copy(registry) {
        return Err(Error::KnownList);
    }
    // An instance had a list with this number, so an older one is not the newest.
    let least = if registry.older_copy {
        registry.last_serial()
    } else {
        registry.restoration
    };
    match least {
        Some(least) if opened.serial < least => Err(Error::OlderList(least)),
        _ => Ok((opened, known)),
    }
}

/// What a list revokes and the journal does not know. The list does not say when each token ends:
/// one that the journal does not know either stays revoked for as long as the longest one.
fn take_over(registry: &Registry, list: &RevocationList, now: u64) -> Vec<Change> {
    let latest = registry.latest(now).max(list.serial);
    let ends: BTreeMap<_, _> = (registry.tokens())
        .map(|token| (&token.id, token.expires_at))
        .collect();
    (list.revoked.iter())
        .map(|id| RevocationId::new(id.to_owned()))
        .filter(|id| !registry.revoked.contains_key(id))
        .map(|id| {
            let until = ends.get(&id).copied();
            let until = until.unwrap_or_else(|| revocation::latest_end("account", latest));
            Change::Revoked { id, until }
        })
        .collect()
}

/// Whether this is a token of any issuer, and not another text in base64url.
pub(crate) fn is_a_token(token: &Token) -> bool {
    sign::authority_id(token).is_some()
}

/// The public root keys, each with the name of the file that holds it. The name says the number,
/// which chooses the key of a token.
pub fn public_keys(registry: &Registry) -> Vec<(String, String)> {
    (registry.root_keys.iter())
        .map(|(number, key)| {
            let name = public_key_file(&registry.lb_cluster, *number);
            (name, format!("{key}\n"))
        })
        .collect()
}

fn public_key_file(lb_cluster: &Name, number: u32) -> String {
    format!("{lb_cluster}-{number}.pub")
}
