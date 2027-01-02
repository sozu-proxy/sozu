//! What a service does with a token that it receives, in two steps, because the body of a request
//! is read between them:
//!
//! 1. [`verify`]: size and shape, root key, signatures, revocation. A caller that fails it gets a
//!    401 before the service reads a byte of its body.
//! 2. [`Verified::authorize`]: the checks and the policies, over facts that the service wrote.
//!
//! The policies are in `policies/`, one file for what every service checks and one for each
//! [`Service`]. The blocks that a holder adds before it passes a token on are in `attenuations/`.
//! All of them are compiled in.
//!
//! Everything that is not allowed is refused, and a refusal is a list of codes: it names the
//! checks that failed, never a value that was expected, nor a part of the token.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt,
    time::Duration,
};

use biscuit_auth::{
    AuthorizerBuilder, AuthorizerLimits, Biscuit, BlockLimits, DeserializationLimits,
    UnverifiedBiscuit,
    builder::{
        Algorithm, BlockBuilder, Check, CheckKind, Fact, Policy as AllowPolicy, Predicate, Rule,
        Term,
    },
    error,
    limits::{BinaryOpKind as Op, TermType, UnaryOpKind},
};
pub use biscuit_auth::{PrivateKey, PublicKey};
use data_encoding::{BASE64URL, BASE64URL_NOPAD, HEXLOWER};
use sha2::{Digest as _, Sha256};

use crate::{
    actions::{Action, ResourceType, Service, operation_text},
    reduction::{self, REDUCED_TYPE},
    types::{Digest, Freshness, Malformed, SignedList},
};

/// Longest life that a service accepts to be left in a token, by type of token, in seconds.
pub const MAX_LIFETIMES: [(&str, u64); 6] = [
    ("account", 90 * 24 * 3600),
    ("session", 15 * 60),
    ("mandate", 7 * 24 * 3600),
    ("service", 24 * 3600),
    ("client", 24 * 3600),
    // Any of them, presented without a proof of possession.
    ("bearer", 3600),
];

/// How far apart the clocks of the issuer and of a service may be, in seconds.
pub const CLOCK_SKEW: u64 = 30;

/// How long a proof of identity is recent, in seconds. The rules ask for a recent one before a
/// privileged action, an enrolment and a mandate longer than [`LONG_GRANT`]. The admin also does
/// before it removes an instance, which no other service sees.
pub const RECENT_PROOF: u64 = 5 * 60;

/// The longest mandate that an operator grants without a recent proof of identity, in seconds.
pub const LONG_GRANT: u64 = 24 * 3600;

/// The most evaluations that one request can ask for. A mandate with more rights or more audiences
/// than an authority block has facts would be refused by every service.
pub const MAX_ROUNDS: usize = MAX_AUTHORITY_FACTS;

const MAX_AUTHORITY_FACTS: usize = 192;
const MAX_AUTHORITY_TERMS: usize = 2;

/// What the authority block of a token can say. The issuer that misspells a limit has to find out, and
/// a service does not act on a token that says more than it understands.
pub(crate) const AUTHORITY: [&str; 13] = [
    "schema",
    "lb_cluster",
    "token_type",
    "subject",
    "holder",
    "expires_at",
    "audience",
    "right",
    "mandate",
    "mandate_revision",
    "account_expires_at",
    "proved_at",
    ONLY_BACKEND_CLUSTER,
];

/// The tokens that are good for each cluster of load balancers that they name. The others are made for
/// one admin, or for one instance.
const OF_SEVERAL_LB_CLUSTERS: [&str; 2] = ["account", "client"];

/// The optional fact that keeps a token to a backend cluster: one fact for each.
pub(crate) const ONLY_BACKEND_CLUSTER: &str = "only_backend_cluster";

/// The facts that a service writes, and that a holder can restrict. They are the only names that a
/// refusal takes from a block that a holder wrote.
const RESTRICTED: [&str; 12] = [
    "service_audience",
    "time",
    "presenter",
    "operation",
    "resource",
    "affects",
    "right_due",
    "backend_cluster",
    "request_revision",
    "idempotency_key",
    "request_digest",
    "service_lb_cluster",
];

/// A token, as it travels. `Debug` hides it: whoever reads a log must not be able to use it.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(Vec<u8>);

impl Token {
    /// Reads what follows `Bearer ` in `Authorization`: base64url, with its padding or without.
    pub fn from_base64(text: &str) -> Result<Self, Malformed> {
        let encoding = if text.ends_with('=') {
            BASE64URL
        } else {
            BASE64URL_NOPAD
        };
        let bytes = encoding.decode(text.as_bytes());
        // The error of the library says which byte is wrong.
        bytes
            .map(Self)
            .map_err(|_| Malformed("a token in base64url"))
    }

    pub fn to_base64(&self) -> String {
        BASE64URL_NOPAD.encode(&self.0)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for Token {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[masked]")
    }
}

/// What the service knows of a request, from its identity, the connection, the route and the
/// validated parameters. Nothing here comes from the token.
#[derive(Clone, Debug)]
pub struct Request {
    /// The second half of the audience: `lb-03` of `http:lb-03`. The admin and the issuer have the
    /// name of their cluster of load balancers.
    pub service_name: String,
    pub lb_cluster: String,
    pub operation: Action,
    /// The target, which the attenuations look at. `*` is a collection.
    pub resource: (ResourceType, String),
    /// The types that the request touches: the right is due on each of them.
    pub affects: Vec<ResourceType>,
    /// The backend clusters that the target depends on: two when the request moves it from one to
    /// the other, none for a collection, and the empty string for "no backend cluster". Each is
    /// evaluated alone, since one match among several facts is enough for a `check if`.
    ///
    /// At the issuer, those that the session or the mandate to sign will be kept to, or that the
    /// mandate to revoke is kept to. None says that it is kept to none, and a token that is kept to
    /// some neither signs nor revokes such a one.
    ///
    /// At the admin, the same about a mandate, and those that a reconciliation changes, to start it,
    /// to cancel it, or to end it by a new revision. The empty string stands for what all of them
    /// share, as a listener. The number of evaluations has a bound, so the admin names them only for a
    /// token that is kept to some: see [`Verified::only_backend_clusters`].
    pub backend_clusters: Vec<String>,
    pub presenter: Presenter,
    /// The header `Desired-Revision`.
    pub revision: Option<String>,
    pub idempotency_key: Option<String>,
    /// Made by [`request_digest`].
    pub request_digest: [u8; 32],
    /// The privileged actions that the configuration of the connector opens.
    pub privileged_actions: Vec<Action>,
    /// What the caller asks the issuer to sign, at the issuer only.
    pub grant: Option<Grant>,
    /// Seconds since the Unix epoch.
    pub now: u64,
}

/// Who the connection says that the caller is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Presenter {
    /// The identity in the certificate of the client. At the issuer, the one that its configuration
    /// gives to the user at the other end of the socket.
    Certificate(String),
    /// Nobody proved who they are. A connector refuses such a client before it looks at its token,
    /// unless its configuration says `bearer-clients = true`. It can then only read.
    Anyone,
}

/// What somebody asks the issuer to sign: a mandate, or the session of an operator who proves who
/// they are.
#[derive(Clone, Debug)]
pub struct Grant {
    /// Every right that it would hold. Without one, nothing is granted.
    pub rights: Vec<(Action, ResourceType)>,
    /// The instances that a mandate would reach, which its author has to reach too. Those of a session
    /// come from the members that the issuer knows, and no rule reads them.
    pub audiences: Vec<String>,
    /// When it would end, in seconds since the Unix epoch. The rules hold it to the end of the account.
    /// They do not hold it to [`MAX_LIFETIMES`], which is about the life left in a token that is shown:
    /// a longer mandate would sleep until it has seven days left. So the issuer caps it first.
    pub until: u64,
    /// The digest of the revision that the mandate is for.
    pub digest: Option<Digest>,
    /// The digest that the journal of the issuer holds for this number of revision, if any. The
    /// journal is read and written in the transaction that signs the mandate.
    pub signed_digest: Option<Digest>,
}

/// What changes from one evaluation of a request to the next.
struct Round<'a> {
    affects: ResourceType,
    backend_cluster: Option<&'a str>,
    grant: Option<GrantRound<'a>>,
}

struct GrantRound<'a> {
    right: Option<(Action, ResourceType)>,
    audience: Option<&'a str>,
    digest: Option<&'a Digest>,
    signed_digest: Option<&'a Digest>,
}

impl Request {
    /// Each type is evaluated with each backend cluster. Each right and each audience of a mandate
    /// has to pass once too: they depend neither on each other nor on the rest, so they take their
    /// turn in the same rounds instead of multiplying them.
    fn rounds(&self) -> Result<Vec<Round<'_>>, Refusal> {
        let affects = unique(&self.affects);
        let mut clusters: Vec<_> = (unique(&self.backend_clusters).into_iter())
            .map(|id| Some(id.as_str()))
            .collect();
        if clusters.is_empty() {
            clusters.push(None);
        }
        let targets = affects.len().saturating_mul(clusters.len());
        if targets == 0 {
            return Ok(Vec::new());
        }
        let grant = (self.grant.as_ref())
            .map(|grant| (grant, unique(&grant.rights), unique(&grant.audiences)));
        let of_grant = grant.as_ref().map_or(0, |(_, rights, audiences)| {
            rights.len().max(audiences.len())
        });
        let rounds = targets.max(of_grant);
        // A caller can repeat a parameter of the query, and each value is one more evaluation.
        if rounds > MAX_ROUNDS {
            return Err(Refusal::one("evaluation-too-costly:TooManyRounds"));
        }
        let round = |turn: usize| {
            let target = turn % targets;
            Round {
                affects: *affects[target / clusters.len()],
                backend_cluster: clusters[target % clusters.len()],
                // A mandate for nothing or for nobody misses a fact that the rules want.
                grant: grant.as_ref().map(|(grant, rights, audiences)| GrantRound {
                    right: in_turn(rights, turn).copied(),
                    audience: in_turn(audiences, turn).map(String::as_str),
                    digest: grant.digest.as_ref(),
                    signed_digest: grant.signed_digest.as_ref(),
                }),
            }
        };
        Ok((0..rounds).map(round).collect())
    }
}

/// The items, each once, in their order.
fn unique<T: Ord>(items: &[T]) -> Vec<&T> {
    let mut seen = BTreeSet::new();
    items.iter().filter(|item| seen.insert(*item)).collect()
}

/// The item whose turn it is. Each gets one in as many turns as there are items.
fn in_turn<'a, T>(items: &[&'a T], turn: usize) -> Option<&'a T> {
    items.get(turn.checked_rem(items.len())?).copied()
}

/// Whom a service believes.
#[derive(Clone, Debug, Default)]
pub struct Trust {
    /// The root keys, by their number. A token names the one that signed it.
    pub keys: HashMap<u32, PublicKey>,
    /// The last list that [`open_revocation_list`] opened. Without one, nothing passes except the
    /// publication of a first one.
    pub revocation_list: Option<RevocationList>,
}

/// Whose token it is. The audit keeps it with each decision, accepted or refused. It holds no part
/// of the token: no signature, no Datalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub subject: String,
    /// `session`, `mandate`, `service`, `client` or `account`. Only the issuer accepts the last one.
    pub token_type: String,
    /// The number of the root key that signed the token.
    pub root_key: u32,
    /// The identifier of the mandate, when the token is one.
    pub mandate: Option<String>,
    /// Ties together the requests made with one authority block, without giving a part of it.
    pub token_ref: String,
}

/// How a request was accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    /// The policy that allowed the request.
    pub policy: String,
    /// What the evaluations cost, all together.
    pub steps: u64,
}

/// Why a request is refused: the codes of everything that failed, sorted.
///
/// The codes are those of `x-biscuit-refusals` in `openapi/http.yaml`, and some that are not for a
/// client of the `http` connector: the checks of the issuer, and `nothing-to-decide`, a mistake of
/// the service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal(pub Vec<String>);

impl Refusal {
    fn one(code: impl Into<String>) -> Self {
        Self(vec![code.into()])
    }

    /// The HTTP status of the answer that a service gives: 401 when the token is worth nothing here,
    /// 403 when it is not enough for this request, 503 when the service cannot decide. The first that
    /// applies wins. A code that is on no list is a mistake of the service: 500.
    ///
    /// `check:recent-proof` is a 403 at an instance, where nobody can prove who they are. The admin,
    /// which hands on the refusals of the issuer, answers 401 `step-up-required`: the operator shows
    /// the token of their account again.
    ///
    /// It is not for a sign-in: whatever the issuer says there, the admin answers 401 `login-refused`.
    pub fn status(&self, service: Service) -> u16 {
        let statuses = self.0.iter().map(|code| status_of(code, service));
        // The contract has them in the order of their numbers, and a mistake comes last.
        statuses
            .min_by_key(|status| (*status == 500, *status))
            .unwrap_or(500)
    }
}

fn status_of(code: &str, service: Service) -> u16 {
    match code {
        "malformed"
        | "root-key-unknown"
        | "signature"
        | "subject"
        | "check:schema"
        | "check:lb-cluster"
        | "check:token-type"
        | "check:audience"
        | "check:holder"
        | "check:own-admin"
        | "check:expired"
        | "check:lifetime"
        | "check:session-facts"
        | "check:whole-token"
        | "check:account-use"
        | "check:own-account" => 401,
        "check:recent-proof" => match service {
            Service::Http => 403,
            Service::Admin | Service::Issuer => 401,
        },
        "check:bearer"
        | "check:attenuated"
        | "check:mandate-revision"
        | "check:privileged"
        | "check:action-known"
        | "check:grant-bounds"
        | "check:revision-digest"
        | "check:within-account-end"
        | "check:backend-cluster"
        | "evaluation-failed" => 403,
        "check:revocation-list" | "evaluation-timeout" => 503,
        _ => match code.split_once(':') {
            Some(("token-limit" | "revoked", _)) => 401,
            Some(("no-right" | "attenuation" | "evaluation-too-costly", _)) => 403,
            _ => 500,
        },
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join(" + "))
    }
}

/// A policy file that does not parse.
#[derive(Debug, thiserror::Error)]
#[error("{file}: {source}: in `{statement}`")]
pub struct PolicyError {
    pub file: String,
    pub statement: String,
    pub source: error::Token,
}

/// One statement of a policy file.
#[derive(Clone, Debug)]
pub struct Statement {
    /// What the refusal is called: the `@id` of the statement, or a fact itself.
    pub id: String,
    pub file: String,
    pub source: String,
    parsed: Parsed,
}

#[derive(Clone, Debug)]
enum Parsed {
    Fact(Fact),
    Check(Check),
    Allow(AllowPolicy),
}

impl Statement {
    pub fn parse(id: &str, file: &str, source: &str) -> Result<Self, PolicyError> {
        let parsed = if source.starts_with("check ") || source.starts_with("reject ") {
            source.try_into().map(Parsed::Check)
        } else if source.starts_with("allow ") || source.starts_with("deny ") {
            source.try_into().map(Parsed::Allow)
        } else {
            source.try_into().map(Parsed::Fact)
        };
        let parsed = parsed.map_err(|source_error| PolicyError {
            file: file.to_owned(),
            statement: source.to_owned(),
            source: source_error,
        })?;
        Ok(Self {
            id: id.to_owned(),
            file: file.to_owned(),
            source: source.to_owned(),
            parsed,
        })
    }

    pub fn is_policy(&self) -> bool {
        matches!(self.parsed, Parsed::Allow(_))
    }
}

/// The checks and the policies of one service, parsed once when it starts.
#[derive(Clone, Debug)]
pub struct Policy {
    service: Service,
    /// For the tests, which take a statement away and look for the case that turns red.
    #[doc(hidden)]
    pub statements: Vec<Statement>,
}

impl Policy {
    /// The policy of a service: what they all check, then what this one does.
    pub fn of(service: Service) -> Self {
        let own = match service {
            Service::Http => ("http.datalog", include_str!("../policies/http.datalog")),
            Service::Admin => ("admin.datalog", include_str!("../policies/admin.datalog")),
            Service::Issuer => ("issuer.datalog", include_str!("../policies/issuer.datalog")),
        };
        let common = ("common.datalog", include_str!("../policies/common.datalog"));
        Self {
            service,
            statements: compiled_in(&[common, own]),
        }
    }
}

/// The checks of [`open_revocation_list`]. No service evaluates them on a token.
#[derive(Clone, Debug)]
pub struct RevocationListPolicy {
    /// For the tests, as those of [`Policy`].
    #[doc(hidden)]
    pub statements: Vec<Statement>,
}

impl RevocationListPolicy {
    pub fn new() -> Self {
        let source = include_str!("../policies/revocation-list.datalog");
        Self {
            statements: compiled_in(&[("revocation-list.datalog", source)]),
        }
    }
}

impl Default for RevocationListPolicy {
    fn default() -> Self {
        Self::new()
    }
}

fn compiled_in(files: &[(&str, &str)]) -> Vec<Statement> {
    let statements = files.iter().flat_map(|(file, text)| {
        split(file, text).expect("a policy of this crate parses: the tests load each of them")
    });
    statements.collect()
}

/// The checks of a file of `attenuations/`, each with its `@id`.
pub(crate) fn checks_of(file: &str, text: &str) -> impl Iterator<Item = (String, Check)> {
    let statements = compiled_in(&[(file, text)]).into_iter();
    statements.filter_map(|statement| match statement.parsed {
        Parsed::Check(check) => Some((statement.id, check)),
        Parsed::Fact(_) | Parsed::Allow(_) => None,
    })
}

/// Splits a file on the `;` that end its statements. Comments and strings may hold one.
fn split(file: &str, text: &str) -> Result<Vec<Statement>, PolicyError> {
    let mut statements = Vec::new();
    let mut id: Option<&str> = None;
    let mut source = String::new();
    for line in text.lines().map(str::trim) {
        if let Some(comment) = line.strip_prefix("//") {
            id = comment.trim().strip_prefix("@id ").map(str::trim).or(id);
            continue;
        }
        let mut quoted = false;
        for c in line.chars() {
            match c {
                '"' => quoted = !quoted,
                ';' if !quoted => {
                    let statement = source.trim();
                    let id = id.take().unwrap_or(statement);
                    statements.push(Statement::parse(id, file, statement)?);
                    source.clear();
                    continue;
                }
                _ => {}
            }
            source.push(c);
        }
        debug_assert!(!quoted, "{file}: a string goes over the end of its line");
        source.push(' ');
    }
    // What follows the last `;` is a statement that lost its own.
    if !source.trim().is_empty() {
        statements.push(Statement::parse("unterminated", file, source.trim())?);
    }
    Ok(statements)
}

/// What a token may hold, refused before its Datalog runs. It starts from `allow_nothing`, so what
/// a later version of Biscuit adds stays refused until somebody allows it here.
pub fn token_limits() -> DeserializationLimits {
    let mut limits = DeserializationLimits::allow_nothing();
    limits.allow_attenuations_without_external_signatures = true;
    limits.allow_sealed_tokens = true;
    limits.allow_unsealed_tokens = true;
    limits.max_token_size = 6 * 1024;
    limits.max_blocks = 4;
    // Ed25519 blocks below Datalog 3.3 are signed with the version 0 of the payload.
    limits.min_signature_version = 0;
    limits.allowed_internal_signing_algorithms = Some(HashSet::from([Algorithm::Ed25519]));

    // Facts only: the checks of a service are its own, in `policies/`.
    let authority = &mut limits.authority;
    authority.max_block_size = 5 * 1024;
    authority.max_facts = MAX_AUTHORITY_FACTS;
    authority.max_symbols_per_block = 192;
    authority.max_terms_per_predicate = MAX_AUTHORITY_TERMS;
    authority.max_name_length = 32;
    // The identifier of a backend cluster has 256 characters, of 4 bytes at most.
    authority.max_string_length = 4 * 256;
    authority.allowed_term_types = Some(HashSet::from([
        TermType::Integer,
        TermType::String,
        TermType::Date,
    ]));

    limits.attenuations = attenuation_limits();
    limits
}

/// Checks only: no fact, no rule, no scope, and no operator whose cost the step counter misses.
fn attenuation_limits() -> BlockLimits {
    let mut block = BlockLimits::allow_nothing();
    block.max_block_size = 1024;
    block.max_checks = 8;
    block.max_symbols_per_block = 32;
    block.max_queries_per_check = 4;
    block.max_predicates_per_body = 4;
    block.max_expressions_per_body = 4;
    block.max_ops_per_expression = 16;
    block.max_terms_per_predicate = 3;
    block.max_name_length = 32;
    block.max_bytes_length = 32;
    // The identifier of a backend cluster has 256 characters, and not all of them are ASCII. The size
    // of the block is the bound.
    block.max_string_length = block.max_block_size;
    block.max_set_length = 32;
    block.max_array_length = 32;
    block.allowed_check_kinds = Some(HashSet::from([
        CheckKind::One,
        CheckKind::All,
        CheckKind::Reject,
    ]));
    block.allowed_term_types = Some(HashSet::from([
        TermType::Integer,
        TermType::String,
        TermType::Date,
        TermType::Bytes,
        TermType::Bool,
        TermType::Set,
        TermType::Array,
    ]));
    block.allowed_unary_ops = Some(HashSet::from([UnaryOpKind::Negate, UnaryOpKind::Parens]));
    block.allowed_binary_ops = Some(HashSet::from([
        Op::LessThan,
        Op::GreaterThan,
        Op::LessOrEqual,
        Op::GreaterOrEqual,
        Op::Equal,
        Op::NotEqual,
        Op::HeterogeneousEqual,
        Op::HeterogeneousNotEqual,
        Op::Contains,
        Op::Prefix,
        Op::And,
        Op::Or,
    ]));
    block
}

/// The limits of the evaluation itself. The steps decide. The time only guards against an engine
/// that would escape them, hence far above the default of 1 ms, which a thread that loses the
/// processor can miss: `tests/official_samples.rs` shows it. A busy machine takes it away for more
/// than 50 ms at times, and a right token must not be refused for that.
pub fn run_limits() -> AuthorizerLimits {
    AuthorizerLimits {
        max_facts: 512,
        max_iterations: 4,
        max_time: Duration::from_millis(500),
        max_steps: 2_000,
    }
}

/// A token that the issuer signed and of which no block is revoked. It allows nothing yet.
pub struct Verified {
    token: Biscuit,
    identity: Identity,
    /// Those that the issuer keeps the token to. None says that it keeps it to none.
    backend_clusters: BTreeSet<String>,
    /// What is left of them after the reductions of the holder.
    within: Option<BTreeSet<String>>,
}

/// The token stays out: the library would display its facts and its checks.
impl fmt::Debug for Verified {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Verified")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// The first step: what the token is worth, whatever the request. The service has not read the body
/// yet, and reads it only if this passes.
pub fn verify(token: &Token, trust: &Trust) -> Result<Verified, Refusal> {
    verify_with_limits(token, trust, &token_limits())
}

/// [`verify`] with other limits than [`token_limits`]. The tests lift them, to show that the
/// policies hold alone. A service has no reason to call it.
#[doc(hidden)]
pub fn verify_with_limits(
    token: &Token,
    trust: &Trust,
    limits: &DeserializationLimits,
) -> Result<Verified, Refusal> {
    let token = open(token.as_bytes(), trust, limits)?;
    not_revoked(&token, trust)?;
    let (identity, backend_clusters) = authority(&token)?;
    let within = kept_within(&token, &identity, &backend_clusters);
    Ok(Verified {
        token,
        identity,
        backend_clusters,
        within,
    })
}

/// The backend clusters that a token is kept to by its issuer and by its holder. It is for the answer
/// of a service, and decides on nothing: the checks of the holder do, read here or not.
fn kept_within(
    token: &Biscuit,
    identity: &Identity,
    of_the_issuer: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    let clusters = Some(of_the_issuer.to_owned()).filter(|clusters| !clusters.is_empty());
    if identity.token_type != REDUCED_TYPE {
        return clusters;
    }
    let added = reduction::added(
        token.block_count(),
        |block| token.block_symbols(block).ok(),
        |block| token.print_block_source(block).ok(),
    );
    (added.iter().flatten()).fold(clusters, reduction::within)
}

fn not_revoked(token: &Biscuit, trust: &Trust) -> Result<(), Refusal> {
    let Some(list) = &trust.revocation_list else {
        return Ok(());
    };
    let ids = token.revocation_identifiers();
    let Some(position) = ids.iter().position(|id| list.revoked.contains(id)) else {
        return Ok(());
    };
    // An ECDSA signature has a second form, which the library lists after the blocks. Only a root
    // key can be on P-256, so that one is of the authority block.
    let block = if position < token.block_count() {
        position
    } else {
        0
    };
    Err(Refusal::one(format!("revoked:block-{block}")))
}

/// Reads who the authority block is about, and the backend clusters that it is kept to. An audit that
/// names one of two subjects lies, and a `check if` is content with the better of two dates.
fn authority(token: &Biscuit) -> Result<(Identity, BTreeSet<String>), Refusal> {
    let builder = AuthorizerBuilder::new().set_limits(run_limits());
    let mut authorizer = builder.build(token).map_err(refused_token)?;
    // Without a scope, a query sees the authority block and the authorizer only.
    let mut values = |name: &str| -> Result<Vec<Fact>, Refusal> {
        let query = format!("data($value) <- {name}($value)");
        authorizer.query(query.as_str()).map_err(stopped)
    };
    let one_text = |facts: Vec<Fact>, code: &str| match facts.as_slice() {
        [fact] => match fact.predicate.terms.as_slice() {
            [Term::Str(text)] => Ok(text.clone()),
            _ => Err(Refusal::one(code)),
        },
        _ => Err(Refusal::one(code)),
    };
    let subject = one_text(values("subject")?, "subject")?;
    let token_type = one_text(values("token_type")?, "check:token-type")?;
    // Each fact starts a line. A name that no policy reads would be a limit that nobody applies.
    let source = token.print_block_source(0).map_err(refused_token)?;
    let mut names = source.lines().filter_map(|line| line.split('(').next());
    if !names.all(|name| AUTHORITY.contains(&name)) {
        return Err(Refusal::one("malformed"));
    }
    // None at all is left to the checks, which have a code for it.
    let mut one_at_most = vec!["expires_at", "account_expires_at", "proved_at"];
    if !OF_SEVERAL_LB_CLUSTERS.contains(&token_type.as_str()) {
        one_at_most.push("lb_cluster");
    }
    for name in one_at_most {
        if values(name)?.len() > 1 {
            return Err(Refusal::one("malformed"));
        }
    }
    let (mandates, revisions) = (values("mandate")?, values("mandate_revision")?);
    let mandate = if token_type == "mandate" {
        one_text(revisions, "malformed")?;
        Some(one_text(mandates, "malformed")?)
    } else if mandates.is_empty() && revisions.is_empty() {
        None
    } else {
        return Err(Refusal::one("malformed"));
    };
    // No fact keeps the token to nothing. So one that is not read as it was meant is refused, or a
    // mistake of the issuer would lift the limit.
    let mut backend_clusters = BTreeSet::new();
    for terms in 0..=MAX_AUTHORITY_TERMS {
        for fact in authorizer
            .query(all_of(ONLY_BACKEND_CLUSTER, terms))
            .map_err(stopped)?
        {
            let fact: Fact = fact;
            match fact.predicate.terms.as_slice() {
                [Term::Str(id)] if !id.is_empty() => backend_clusters.insert(id.clone()),
                _ => return Err(Refusal::one("malformed")),
            };
        }
    }
    let root_key = token.root_key_id();
    debug_assert!(root_key.is_some(), "`open` chose the key by its number");
    let identity = Identity {
        subject,
        token_type,
        root_key: root_key.unwrap_or_default(),
        mandate,
        token_ref: token_ref(&token.revocation_identifiers()),
    };
    Ok((identity, backend_clusters))
}

/// A short digest of the identifier of the first block, which every token has. The identifier itself
/// names what to revoke, so it stays out of an audit.
pub(crate) fn token_ref(revocation_identifiers: &[Vec<u8>]) -> String {
    let first = revocation_identifiers.first().map(Vec::as_slice);
    HEXLOWER.encode(&Sha256::digest(first.unwrap_or_default())[..8])
}

/// The query for the facts of this name that have this many terms.
fn all_of(name: &str, terms: usize) -> Rule {
    let variables = (0..terms).map(|n| Term::Variable(format!("v{n}")));
    let variables: Vec<_> = variables.collect();
    let body = Predicate::new(name.to_owned(), variables.clone());
    let head = Predicate::new("data".to_owned(), variables);
    Rule::new(head, vec![body], vec![], vec![])
}

impl Verified {
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The backend clusters that this token is kept to, or nothing when it is not kept to some. A
    /// service that answers with a part of a collection asks for the right on these, and shows what
    /// belongs to them. The issuer copies them in what it signs for this token.
    ///
    /// The issuer chose them, or the holder of a client token who [reduced](crate::reduction) it. When
    /// the two have none in common, the set is empty: the token reaches none. A block that
    /// [`claims`](crate::reduction::claims) does not read is not counted, and refuses what it refuses.
    pub fn only_backend_clusters(&self) -> Option<&BTreeSet<String>> {
        self.within.as_ref()
    }

    /// The second step: decides on one request. The refusal never says more than codes.
    ///
    /// `trust` can be newer than the one of [`verify`]: a block that was revoked while the body
    /// travelled is refused.
    pub fn authorize(
        &self,
        trust: &Trust,
        policy: &Policy,
        request: &Request,
    ) -> Result<Decision, Refusal> {
        not_revoked(&self.token, trust)?;
        let list = trust.revocation_list.as_ref();
        let freshness = list.and_then(|list| list.freshness(request.now));
        let blocks = self.token.block_count();
        let mut common = ambient_facts(policy.service, request, freshness, blocks);
        let limits = count(self.backend_clusters.len());
        common.push(fact("backend_cluster_limits", [limits]));
        let mut decision: Option<Decision> = None;
        for round in request.rounds()? {
            let facts = common.iter().cloned();
            let facts = facts.chain(round_facts(request.operation, &round));
            let (mut authorizer, names) = with_statements(facts, &policy.statements, &self.token)?;
            let allowed = authorizer.authorize();
            let allowed = allowed.map_err(|e| names.refused(e, round.affects.as_str()))?;
            let steps = decision.map_or(0, |decision| decision.steps);
            decision = Some(Decision {
                policy: names.policies[allowed].clone(),
                steps: steps + authorizer.elapsed_steps(),
            });
        }
        // A request that touches nothing is a mistake of the service, not a permission.
        decision.ok_or_else(|| Refusal::one("nothing-to-decide"))
    }
}

/// Size, shape, root key and signatures.
fn open(bytes: &[u8], trust: &Trust, limits: &DeserializationLimits) -> Result<Biscuit, Refusal> {
    let choose = |id: Option<u32>| {
        id.and_then(|id| trust.keys.get(&id).copied())
            .ok_or(error::Format::UnknownPublicKey)
    };
    Biscuit::from_with_limits(bytes, choose, limits).map_err(refused_token)
}

/// A fact made of terms, never of Datalog: no parameter of a request can add a statement.
fn fact(name: &str, terms: impl Into<Vec<Term>>) -> Fact {
    Fact::new(name.to_owned(), terms)
}

fn text(value: impl AsRef<str>) -> Term {
    Term::Str(value.as_ref().to_owned())
}

fn count(items: usize) -> Term {
    Term::Integer(i64::try_from(items).unwrap_or(i64::MAX))
}

/// What the service knows, for every round.
fn ambient_facts(
    service: Service,
    request: &Request,
    freshness: Option<Freshness>,
    blocks: usize,
) -> Vec<Fact> {
    debug_assert!(blocks >= 1, "a token has an authority block");
    let added = count(blocks - 1);
    let audience = format!("{service}:{}", request.service_name);
    let mut facts = vec![
        fact("service_audience", [text(audience)]),
        fact("service_lb_cluster", [text(&request.lb_cluster)]),
        fact("time", [Term::Date(request.now)]),
        fact("operation", [text(request.operation.as_str())]),
        fact(
            "resource",
            [text(request.resource.0.as_str()), text(&request.resource.1)],
        ),
        // Anyone may present a token whose holder is `bearer`.
        fact("presenter", [text("bearer")]),
        fact("attenuation_blocks", [added]),
        fact(
            "named_backend_clusters",
            [count(request.backend_clusters.len())],
        ),
        fact(
            "request_digest",
            [Term::Bytes(request.request_digest.to_vec())],
        ),
    ];
    if let Presenter::Certificate(identity) = &request.presenter {
        facts.push(fact("presenter", [text(identity)]));
    }
    for (name, value) in [
        ("request_revision", &request.revision),
        ("idempotency_key", &request.idempotency_key),
    ] {
        facts.extend(value.iter().map(|value| fact(name, [text(value)])));
    }
    facts.extend(freshness.map(|freshness| fact("revocation_list", [text(freshness.as_str())])));
    for action in &request.privileged_actions {
        facts.push(fact("privileged_action", [text(action.as_str())]));
    }
    for (token_type, seconds) in MAX_LIFETIMES {
        let latest = request.now.saturating_add(seconds + CLOCK_SKEW);
        facts.push(fact(
            "latest_expiry",
            [text(token_type), Term::Date(latest)],
        ));
    }
    let recent = request.now.saturating_sub(RECENT_PROOF);
    facts.push(fact("recent_proof", [Term::Date(recent)]));
    let latest = request.now.saturating_add(CLOCK_SKEW);
    facts.push(fact("latest_proof", [Term::Date(latest)]));
    if service == Service::Issuer {
        let long = request.now.saturating_add(LONG_GRANT);
        facts.push(fact("long_grant", [Term::Date(long)]));
        let until = request.grant.iter().map(|grant| Term::Date(grant.until));
        facts.extend(until.map(|until| fact("granted_until", [until])));
    }
    facts
}

fn round_facts(operation: Action, round: &Round<'_>) -> Vec<Fact> {
    let right_due = operation_text(&(operation, round.affects));
    let mut facts = vec![
        fact("affects", [text(round.affects.as_str())]),
        fact("right_due", [text(right_due)]),
    ];
    facts.extend((round.backend_cluster).map(|id| fact("backend_cluster", [text(id)])));
    if let Some(grant) = &round.grant {
        facts.extend(grant.right.map(|(action, kind)| {
            let terms = [text(action.as_str()), text(kind.as_str())];
            fact("granted_right", terms)
        }));
        facts.extend((grant.audience).map(|name| fact("granted_audience", [text(name)])));
        facts.extend((grant.digest).map(|digest| fact("granted_digest", [text(digest.as_str())])));
        // No digest reads `none`, so no revision can pass for one that was never signed.
        let signed = grant.signed_digest.map_or("none", Digest::as_str);
        facts.push(fact("signed_digest", [text(signed)]));
    }
    facts
}

/// What the checks and the policies of an authorizer are called, in their order.
struct Names {
    checks: Vec<String>,
    policies: Vec<String>,
}

fn with_statements<'a>(
    facts: impl Iterator<Item = Fact>,
    statements: impl IntoIterator<Item = &'a Statement>,
    token: &Biscuit,
) -> Result<(biscuit_auth::Authorizer, Names), Refusal> {
    let mut names = Names {
        checks: Vec::new(),
        policies: Vec::new(),
    };
    let mut builder = AuthorizerBuilder::new().set_limits(run_limits());
    // Only a parameter that got no value is an error here, and no fact nor policy has one.
    let broken = |_| Refusal::one("evaluation-failed");
    for fact in facts {
        builder = builder.fact(fact).map_err(broken)?;
    }
    for statement in statements {
        builder = match &statement.parsed {
            Parsed::Fact(fact) => builder.fact(fact.clone()),
            Parsed::Check(check) => {
                names.checks.push(statement.id.clone());
                builder.check(check.clone())
            }
            Parsed::Allow(policy) => {
                names.policies.push(statement.id.clone());
                builder.policy(policy.clone())
            }
        }
        .map_err(broken)?;
    }
    let authorizer = builder.build(token).map_err(refused_token)?;
    Ok((authorizer, names))
}

fn refused_token(e: error::Token) -> Refusal {
    use error::Format;
    Refusal::one(match e {
        error::Token::Format(Format::UnknownPublicKey) => "root-key-unknown".to_owned(),
        error::Token::Format(Format::Signature(_) | Format::SealedSignature) => {
            "signature".to_owned()
        }
        error::Token::Format(Format::TokenLimit(limit)) => format!("token-limit:{limit:?}"),
        error::Token::Format(Format::BlockLimit { block_id, limit }) => {
            format!("token-limit:block-{block_id}:{limit:?}")
        }
        _ => "malformed".to_owned(),
    })
}

/// An evaluation that did not end.
fn stopped(e: error::Token) -> Refusal {
    Refusal::one(match e {
        error::Token::RunLimit(error::RunLimit::Timeout) => "evaluation-timeout".to_owned(),
        error::Token::RunLimit(limit) => format!("evaluation-too-costly:{limit:?}"),
        _ => "evaluation-failed".to_owned(),
    })
}

impl Names {
    /// The codes of an evaluation that did not allow. `affects` is the type that had no right.
    ///
    /// The errors of the library hold facts and rules of the token: none of them goes further.
    fn refused(&self, e: error::Token, affects: &str) -> Refusal {
        let error::Token::FailedLogic(logic) = e else {
            return stopped(e);
        };
        let (failed, mut codes) = match logic {
            error::Logic::Unauthorized {
                policy: error::MatchedPolicy::Allow(_),
                checks,
            } => (checks, vec![]),
            error::Logic::NoMatchingPolicy { checks } => {
                (checks, vec![format!("no-right:{affects}")])
            }
            _ => return Refusal::one("evaluation-failed"),
        };
        codes.extend(failed.into_iter().map(|check| match check {
            error::FailedCheck::Authorizer(check) => {
                (self.checks.get(check.check_id as usize)).map_or_else(
                    || "evaluation-failed".to_owned(),
                    |name| format!("check:{name}"),
                )
            }
            error::FailedCheck::Block(check) => {
                format!(
                    "attenuation:block-{}:{}",
                    check.block_id,
                    restricted(&check.rule)
                )
            }
        }));
        codes.sort();
        codes.dedup();
        debug_assert!(!codes.is_empty(), "a refusal has a reason");
        Refusal(codes)
    }
}

/// What a check of a holder restricts: the name of its first fact, when the service writes it. A
/// holder can give any other name to a fact, so that one does not reach a log.
fn restricted(rule: &str) -> &'static str {
    let body = ["check if ", "check all ", "reject if "]
        .iter()
        .find_map(|kind| rule.strip_prefix(kind));
    let name = body.and_then(|body| body.split('(').next());
    (RESTRICTED.iter())
        .find(|known| Some(**known) == name)
        .unwrap_or(&"other")
}

/// What a service keeps of the list of revoked blocks that the issuer signed.
#[derive(Clone, PartialEq, Eq)]
pub struct RevocationList {
    /// Grows with each list. A service never goes back.
    pub serial: u64,
    pub issued_at: u64,
    pub expires_at: u64,
    /// The identifiers of the blocks: the one of an authority block stops all that was made of it.
    pub revoked: HashSet<Vec<u8>>,
}

/// The identifiers stay out: a log must not hold one.
impl fmt::Debug for RevocationList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RevocationList")
            .field("serial", &self.serial)
            .field("issued_at", &self.issued_at)
            .field("expires_at", &self.expires_at)
            .field("revoked", &self.revoked.len())
            .finish()
    }
}

impl RevocationList {
    /// Writes are refused once the list is older than this, in seconds.
    pub const FRESH_FOR: u64 = 10 * 60;

    /// Reads are refused too once it is older than this, in seconds, whatever the end that the
    /// issuer gave it.
    pub const USABLE_FOR: u64 = 24 * 3600;

    /// Nothing once the list is too old or expired: it then allows no more than no list at all. The
    /// blocks that it names stay revoked.
    pub fn freshness(&self, now: u64) -> Option<Freshness> {
        let usable_until = self.issued_at.saturating_add(Self::USABLE_FOR);
        if now >= self.expires_at || now > usable_until {
            None
        } else if now <= self.issued_at.saturating_add(Self::FRESH_FOR) {
            Some(Freshness::Fresh)
        } else {
            Some(Freshness::Stale)
        }
    }
}

/// Why a list is refused: the codes of everything that failed, sorted. They are for the log: the
/// one who sent the list may have a good token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedList(pub Vec<String>);

impl RefusedList {
    /// The list is right, and older than the one that the service has. It can have ended since. The
    /// contract gives it a status of its own, 409.
    pub fn is_rollback(&self) -> bool {
        (self.0.iter()).all(|code| ["check:rollback", "check:expired"].contains(&code.as_str()))
            && self.0.iter().any(|code| code == "check:rollback")
    }

    /// Nothing was decided: the machine was too busy. The same list can be right the next time.
    pub fn is_temporary(&self) -> bool {
        self.0.iter().any(|code| code == "evaluation-timeout")
    }
}

impl From<Refusal> for RefusedList {
    fn from(refusal: Refusal) -> Self {
        Self(refusal.0)
    }
}

impl fmt::Display for RefusedList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join(" + "))
    }
}

/// Opens a list, which is a Biscuit of the issuer that carries no audience, holder nor right.
///
/// The list of `trust` is the one that the service already has: an older one is refused.
pub fn open_revocation_list(
    list: &SignedList,
    trust: &Trust,
    policy: &RevocationListPolicy,
    lb_cluster: &str,
    now: u64,
) -> Result<RevocationList, RefusedList> {
    open_list(list, trust, policy.statements.iter(), lb_cluster, now)
}

/// Opens again the list that the service put aside before it stopped. It may have ended since, and
/// what it revokes has to stay revoked: only [`RevocationList::freshness`] says so, and with such a
/// list every request is refused until the next one comes.
pub fn reopen_revocation_list(
    list: &SignedList,
    trust: &Trust,
    policy: &RevocationListPolicy,
    lb_cluster: &str,
    now: u64,
) -> Result<RevocationList, RefusedList> {
    let statements = (policy.statements.iter()).filter(|statement| statement.id != "expired");
    open_list(list, trust, statements, lb_cluster, now)
}

fn open_list<'a>(
    list: &SignedList,
    trust: &Trust,
    statements: impl Iterator<Item = &'a Statement>,
    lb_cluster: &str,
    now: u64,
) -> Result<RevocationList, RefusedList> {
    let list = open(list.as_bytes(), trust, &list_limits())?;
    let known_serial = trust.revocation_list.as_ref().map_or(0, |list| list.serial);
    let facts = [
        fact("service_lb_cluster", [text(lb_cluster)]),
        fact("time", [Term::Date(now)]),
        fact("latest_issue", [Term::Date(now.saturating_add(CLOCK_SKEW))]),
        fact(
            "known_serial",
            // A serial that does not fit never came from a list: nothing goes past it.
            [Term::Integer(
                i64::try_from(known_serial).unwrap_or(i64::MAX),
            )],
        ),
    ];
    let (mut authorizer, names) = with_statements(facts.into_iter(), statements, &list)?;
    (authorizer.authorize()).map_err(|e| names.refused(e, "list"))?;

    let query =
        "data($n, $at, $e, $ids) <- serial($n), issued_at($at), expires_at($e), revoked($ids)";
    let lists: Vec<Fact> = (authorizer.query(query)).map_err(stopped)?;
    let malformed = || Refusal::one("malformed");
    // Two lists in one would leave the choice to the engine.
    let [list] = lists.as_slice() else {
        return Err(malformed().into());
    };
    let [
        Term::Integer(serial),
        Term::Date(issued_at),
        Term::Date(expires_at),
        Term::Set(ids),
    ] = list.predicate.terms.as_slice()
    else {
        return Err(malformed().into());
    };
    let revoked = ids.iter().map(|id| match id {
        Term::Bytes(id) => Some(id.clone()),
        _ => None,
    });
    Ok(RevocationList {
        serial: u64::try_from(*serial).map_err(|_| malformed())?,
        issued_at: *issued_at,
        expires_at: *expires_at,
        // A list that names something else than blocks revokes less than its author thinks.
        revoked: (revoked.collect::<Option<_>>()).ok_or_else(malformed)?,
    })
}

/// A list is one block, longer than a token and with fewer facts.
fn list_limits() -> DeserializationLimits {
    let mut limits = token_limits();
    limits.max_token_size = 512 * 1024;
    limits.max_blocks = 1;
    let authority = &mut limits.authority;
    authority.max_block_size = 512 * 1024;
    authority.max_facts = 8;
    authority.max_bytes_length = 64;
    authority.max_set_length = 4096;
    (authority.allowed_term_types.get_or_insert_default()).extend([TermType::Bytes, TermType::Set]);
    limits
}

/// What a delegation binds a request to: SHA-256 of the method, the target and the body.
///
/// `target` is the path and the query, as they travel. Neither it nor the method holds a line feed,
/// so no two requests share the bytes that are hashed.
pub fn request_digest(method: &str, target: &str, body: &[u8]) -> [u8; 32] {
    debug_assert!(!method.contains('\n') && !target.contains('\n'));
    let mut hasher = Sha256::new();
    hasher.update(method.as_bytes());
    hasher.update(b"\n");
    hasher.update(target.as_bytes());
    hasher.update(b"\n");
    hasher.update(Sha256::digest(body));
    hasher.finalize().into()
}

/// What a holder knows of the request that it is about to make, and keeps the token to.
///
/// `deadline` is in seconds since the Unix epoch. The token is good before it, and no longer at it.
#[derive(Clone, Debug)]
pub enum Attenuation<'a> {
    /// A write that the admin sends to an instance.
    Write {
        audience: &'a str,
        operation: Action,
        resource: (ResourceType, &'a str),
        idempotency_key: &'a str,
        request_digest: [u8; 32],
        /// The one of the header `Operation-Deadline`.
        deadline: u64,
    },
    /// A read that the admin sends to an instance. Nothing in it binds the token to one request, so
    /// [`attenuate`] refuses an operation that writes.
    Read {
        audience: &'a str,
        operation: Action,
        resource: (ResourceType, &'a str),
        deadline: u64,
    },
    /// `GET /v1/state`, whose answer also holds the certificates.
    ReadState {
        audience: &'a str,
        resource: (ResourceType, &'a str),
        deadline: u64,
    },
    /// An observation that an instance sends to the admin.
    Publication {
        audience: &'a str,
        resource: (ResourceType, &'a str),
        request_digest: [u8; 32],
        deadline: u64,
    },
}

/// Why a token took no more block. It says nothing of the token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotAttenuated {
    #[error("the token is not a Biscuit")]
    Malformed,
    #[error("the token is sealed, or takes no more block")]
    Closed,
    #[error("a write is narrowed to its request, not as a read")]
    NotARead,
    /// More blocks, a longer block or another algorithm than [`token_limits`] takes.
    #[error("every service would refuse the token with this block")]
    BeyondLimits,
}

/// Adds a block that keeps a token to one request. Any holder can do it, without a key of the
/// issuer. The signatures are not checked here: the service that receives the token does.
///
/// `next_key` signs the block that could follow. It has to be new each time and known to nobody
/// else, and the caller draws it, since this crate has no source of random numbers.
pub fn attenuate(
    token: &Token,
    attenuation: &Attenuation<'_>,
    next_key: &PrivateKey,
) -> Result<Token, NotAttenuated> {
    if let Attenuation::Read { operation, .. } = attenuation
        && !operation.is_read()
    {
        return Err(NotAttenuated::NotARead);
    }
    let (template, params) = attenuation.template();
    let block = BlockBuilder::new()
        .code_with_params(template, params, HashMap::new())
        .expect("a template of this crate parses, and its parameters have a value");
    append(token, block, next_key)
}

/// Adds a block to a token, unless every service would refuse what comes out.
pub(crate) fn append(
    token: &Token,
    block: BlockBuilder,
    next_key: &PrivateKey,
) -> Result<Token, NotAttenuated> {
    let token = UnverifiedBiscuit::from_with_limits(token.as_bytes(), &token_limits())
        .map_err(|_| NotAttenuated::Malformed)?;
    let token = (token.append_with_key(next_key, block)).map_err(|_| NotAttenuated::Closed)?;
    let bytes = token.to_vec().map_err(|_| NotAttenuated::Closed)?;
    // Better an error here than a 401 from an instance.
    UnverifiedBiscuit::from_with_limits(&bytes, &token_limits())
        .map_err(|_| NotAttenuated::BeyondLimits)?;
    Ok(Token(bytes))
}

impl Attenuation<'_> {
    fn template(&self) -> (&'static str, HashMap<String, Term>) {
        let bytes = |digest: &[u8; 32]| Term::Bytes(digest.to_vec());
        let (template, mut params, audience, (kind, id), deadline) = match self {
            Self::Write {
                audience,
                operation,
                resource,
                idempotency_key,
                request_digest,
                deadline,
            } => (
                include_str!("../attenuations/delegation.datalog"),
                vec![
                    ("operation", text(operation.as_str())),
                    ("idempotency_key", text(idempotency_key)),
                    ("request_digest", bytes(request_digest)),
                ],
                audience,
                resource,
                deadline,
            ),
            Self::Read {
                audience,
                operation,
                resource,
                deadline,
            } => (
                include_str!("../attenuations/delegation-read.datalog"),
                vec![("operation", text(operation.as_str()))],
                audience,
                resource,
                deadline,
            ),
            Self::ReadState {
                audience,
                resource,
                deadline,
            } => (
                include_str!("../attenuations/delegation-state.datalog"),
                vec![],
                audience,
                resource,
                deadline,
            ),
            Self::Publication {
                audience,
                resource,
                request_digest,
                deadline,
            } => (
                include_str!("../attenuations/publication.datalog"),
                vec![
                    ("operation", text(Action::ObservationPublish.as_str())),
                    ("request_digest", bytes(request_digest)),
                ],
                audience,
                resource,
                deadline,
            ),
        };
        params.extend([
            ("audience", text(audience)),
            ("kind", text(kind.as_str())),
            ("id", text(id)),
            ("deadline", Term::Date(*deadline)),
        ]);
        let params = params
            .into_iter()
            .map(|(name, term)| (name.to_owned(), term));
        (template, params.collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test cannot make an evaluation last, so this one starts from the error.
    #[test]
    fn an_evaluation_that_does_not_end_has_its_own_codes() {
        for (limit, code, status) in [
            (error::RunLimit::Timeout, "evaluation-timeout", 503),
            (
                error::RunLimit::TooManySteps,
                "evaluation-too-costly:TooManySteps",
                403,
            ),
        ] {
            let refusal = stopped(error::Token::RunLimit(limit));
            assert_eq!(refusal, Refusal::one(code));
            assert_eq!(refusal.status(Service::Http), status);
        }
    }
}
