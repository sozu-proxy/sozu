//! Reads `tests/fixtures/cases.json`, signs its tokens with keys drawn for the run, and decides on
//! each case. No key is on disk.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::Path,
};

use biscuit_auth::{
    Biscuit, DeserializationLimits, UnverifiedBiscuit,
    builder::{BlockBuilder, Term},
    datalog::SymbolTable,
};
use serde::{Deserialize, de::DeserializeOwned};
use sozu_connector_contract::{
    actions::{Action, ResourceType, Service},
    biscuit::{
        self, Decision, Grant, Policy, Presenter, PrivateKey, Refusal, Request, RevocationList,
        Token, Trust, Verified, token_limits, verify_with_limits,
    },
    reduction::{Reduction, reduce},
    types::Digest,
};

/// The instant of the cases: 2026-12-31T12:00:00Z.
pub const NOW: u64 = 1_798_718_400;
pub const DAY: u64 = 24 * 3600;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    #[expect(dead_code, reason = "for who reads the file")]
    pub about: Vec<String>,
    pub tokens: BTreeMap<String, TokenSpec>,
    pub cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenSpec {
    pub template: String,
    /// Seconds from `NOW`.
    pub expires_in: u64,
    #[serde(default = "first_key")]
    pub root_key: u32,
    /// Signed by a key that no service knows, under the number of a known one.
    #[serde(default)]
    pub forged: bool,
    /// Mistakes of an issuer: `[what the template says, what it says instead]`.
    #[serde(default)]
    pub replace: Vec<(String, String)>,
    #[expect(dead_code, reason = "for who reads the file")]
    pub about: String,
}

const fn first_key() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    #[expect(dead_code, reason = "for who reads the file")]
    pub direction: String,
    pub title: String,
    pub token: String,
    #[serde(default)]
    pub attenuations: Vec<Attenuation>,
    #[serde(default)]
    pub sealed: bool,
    pub request: RequestSpec,
    #[serde(default)]
    pub service: ServiceSpec,
    pub expect: Expect,
    /// All the codes of the refusal, sorted: a case that is refused for one more reason fails.
    #[serde(default)]
    pub reasons: Vec<String>,
    #[expect(dead_code, reason = "for who reads the file")]
    pub why: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Expect {
    Allow,
    Deny,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Attenuation {
    Delegation(Narrowing),
    DelegationRead(Narrowing),
    DelegationState(Narrowing),
    Publication(Narrowing),
    Reduction(Reduced),
    /// What a holder writes by hand.
    Raw(String),
    /// The same block, this many times.
    Repeat(usize, String),
}

/// What the holder knows when it narrows a token: the call that it is about to make.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Narrowing {
    pub audience: String,
    /// Nothing for `delegation_state`, whose template names its two actions.
    pub operation: Option<Action>,
    pub resource: (ResourceType, String),
    #[serde(default)]
    pub idempotency_key: String,
    #[serde(default)]
    pub body: String,
    /// Seconds from `NOW`, of the end of the delegation.
    pub until: u64,
}

/// What the holder of a client token keeps it to. What is absent stays as it was.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reduced {
    pub audiences: Option<BTreeSet<String>>,
    pub operations: Option<BTreeSet<(Action, ResourceType)>>,
    pub backend_clusters: Option<BTreeSet<String>>,
    /// Seconds from `NOW`.
    pub until: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestSpec {
    /// The audience of the service that receives the request.
    pub to: String,
    /// The cluster of load balancers of this service.
    #[serde(default = "jardin")]
    pub lb_cluster: String,
    pub operation: Action,
    pub resource: (ResourceType, String),
    /// Defaults to the type of `resource`.
    #[serde(default)]
    pub affects: Vec<ResourceType>,
    #[serde(default)]
    pub backend_clusters: Vec<String>,
    /// The identity in the client certificate; nothing without one.
    pub presenter: Option<String>,
    pub revision: Option<String>,
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub body: String,
    /// Seconds from `NOW`.
    #[serde(default)]
    pub at: u64,
    #[serde(default)]
    pub granted_rights: Vec<(Action, ResourceType)>,
    #[serde(default)]
    pub granted_audiences: Vec<String>,
    /// The digest of the revision that a mandate is asked for.
    pub granted_digest: Option<Digest>,
    /// Seconds from the instant of the request to the end of what it asks for.
    pub granted_for: Option<u64>,
}

fn jardin() -> String {
    "jardin".to_owned()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServiceSpec {
    pub root_keys: Vec<u32>,
    /// `token` revokes its authority block, `token/1` the first block appended to it.
    pub revoked: Option<String>,
    /// `fresh`, `stale` or `absent`.
    pub revocation_list: String,
    /// The privileged actions that the configuration opens.
    pub privileged_actions: Vec<Action>,
    /// What the journal of the issuer holds for the revision asked for.
    pub signed_digest: Option<Digest>,
    /// Lifts the limits on what a block may hold, to show that the policies hold without them.
    pub without_token_limits: bool,
}

impl Default for ServiceSpec {
    fn default() -> Self {
        Self {
            root_keys: vec![1],
            revoked: None,
            revocation_list: "fresh".to_owned(),
            privileged_actions: Vec::new(),
            signed_digest: None,
            without_token_limits: false,
        }
    }
}

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    fs::read_to_string(path.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

pub fn template(name: &str) -> String {
    fixture(&format!("tokens/{name}.datalog"))
}

fn json<T: DeserializeOwned>(name: &str) -> T {
    serde_json::from_str(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

impl Table {
    pub fn read() -> Self {
        json("cases.json")
    }

    pub fn case(&self, id: &str) -> &Case {
        let case = self.cases.iter().find(|case| case.id == id);
        case.unwrap_or_else(|| panic!("no case {id}"))
    }
}

impl Case {
    /// The service that decides on this case, and its name.
    pub fn service(&self) -> (Service, &str) {
        let (service, name) = self.request.to.split_once(':').expect("an audience");
        (service.parse().expect("a service"), name)
    }
}

/// The target of the cases. A real service hashes the path and the query that it received.
fn digest(operation: Option<Action>, resource: &(ResourceType, String), body: &str) -> [u8; 32] {
    let target = format!("/v1/{}/{}", resource.0, resource.1);
    let operation = operation.map_or("", Action::as_str);
    biscuit::request_digest(operation, &target, body.as_bytes())
}

/// The dates that a template leaves to the issuer. The account of the cases ends in 22 days, and its
/// token was shown one minute ago.
pub fn dates(expires_at: u64) -> HashMap<String, Term> {
    let dates = [
        ("expires_at", expires_at),
        ("account_expires_at", NOW + 22 * DAY),
        ("proved_at", NOW - 60),
    ];
    (dates.into_iter())
        .map(|(name, date)| (name.to_owned(), Term::Date(date)))
        .collect()
}

/// Signs the authority block that `source` says. Only the issuer does this.
pub fn sign(source: &str, expires_at: u64, root_key: u32, key: &PrivateKey) -> Biscuit {
    Biscuit::builder()
        .code_with_params(source, dates(expires_at), HashMap::new())
        .unwrap_or_else(|e| panic!("{source}: {e}"))
        .root_key_id(root_key)
        // `build` would give the next block the algorithm of the root key. The blocks stay in
        // Ed25519, whatever holds the root key.
        .build_with_key_pair(key, SymbolTable::new(), &PrivateKey::new())
        .expect("a token")
}

pub fn token_of(signed: &Biscuit) -> Token {
    Token::from(signed.to_vec().expect("a token"))
}

/// Signs a list of revoked blocks. Only the issuer does this.
pub fn sign_list(
    revoked: impl IntoIterator<Item = Vec<u8>>,
    serial: i64,
    issued_at: u64,
    key: &PrivateKey,
) -> Vec<u8> {
    let revoked = revoked.into_iter().map(Term::Bytes).collect();
    let params = [
        ("issued_at", Term::Date(issued_at)),
        ("expires_at", Term::Date(issued_at + DAY)),
        ("serial", Term::Integer(serial)),
        ("revoked", Term::Set(revoked)),
    ];
    sign_list_of(&template("revocation-list"), params, key)
}

pub fn sign_list_of<'a>(
    source: &str,
    params: impl IntoIterator<Item = (&'a str, Term)>,
    key: &PrivateKey,
) -> Vec<u8> {
    let params = (params.into_iter()).map(|(name, term)| (name.to_owned(), term));
    Biscuit::builder()
        .code_with_params(source, params.collect(), HashMap::new())
        .expect("a list")
        .root_key_id(1)
        .build(key)
        .and_then(|list| list.to_vec())
        .expect("a list")
}

pub fn unverified(token: &Token) -> UnverifiedBiscuit {
    UnverifiedBiscuit::from(token.as_bytes()).expect("a token")
}

/// The identifiers of the blocks of a token, which are their signatures.
pub fn block_ids(token: &Token) -> Vec<Vec<u8>> {
    unverified(token).revocation_identifiers()
}

/// Appends a block: what a dishonest holder can try.
pub fn append(token: &Token, block: BlockBuilder) -> Token {
    let token = unverified(token).append(block).expect("append");
    Token::from(token.to_vec().expect("a token"))
}

pub fn append_source(token: &Token, source: &str) -> Token {
    let block = BlockBuilder::new().code(source);
    append(token, block.unwrap_or_else(|e| panic!("{source}: {e}")))
}

fn attenuate(token: Token, attenuation: &Attenuation) -> Token {
    use biscuit::Attenuation as To;
    let operation = |narrowing: &Narrowing| narrowing.operation.expect("an operation");
    let digest_of = |n: &Narrowing| digest(n.operation, &n.resource, &n.body);
    let to = match attenuation {
        Attenuation::Delegation(n) => To::Write {
            audience: &n.audience,
            operation: operation(n),
            resource: (n.resource.0, &n.resource.1),
            idempotency_key: &n.idempotency_key,
            request_digest: digest_of(n),
            deadline: NOW + n.until,
        },
        Attenuation::DelegationRead(n) => To::Read {
            audience: &n.audience,
            operation: operation(n),
            resource: (n.resource.0, &n.resource.1),
            deadline: NOW + n.until,
        },
        Attenuation::DelegationState(n) => To::ReadState {
            audience: &n.audience,
            resource: (n.resource.0, &n.resource.1),
            deadline: NOW + n.until,
        },
        Attenuation::Publication(n) => To::Publication {
            audience: &n.audience,
            resource: (n.resource.0, &n.resource.1),
            request_digest: digest_of(n),
            deadline: NOW + n.until,
        },
        Attenuation::Reduction(to) => {
            let reduction = Reduction {
                audiences: to.audiences.clone(),
                operations: to.operations.clone(),
                backend_clusters: to.backend_clusters.clone(),
                until: to.until.map(|until| NOW + until),
            };
            return reduce(&token, &reduction, &PrivateKey::new()).expect("reduce");
        }
        Attenuation::Raw(source) => return append_source(&token, source),
        Attenuation::Repeat(times, source) => {
            return (0..*times).fold(token, |token, _| append_source(&token, source));
        }
    };
    biscuit::attenuate(&token, &to, &PrivateKey::new()).expect("attenuate")
}

/// The root keys of a run.
pub struct Keys(HashMap<u32, PrivateKey>);

impl Default for Keys {
    fn default() -> Self {
        Self((1..=2).map(|id| (id, PrivateKey::new())).collect())
    }
}

/// A case that is ready: its token is built once, then decided on under several policies.
pub struct Built<'a> {
    pub case: &'a Case,
    pub token: Token,
    pub trust: Trust,
    pub request: Request,
    pub limits: DeserializationLimits,
}

impl Keys {
    pub fn first(&self) -> &PrivateKey {
        &self.0[&1]
    }

    pub fn issue(&self, spec: &TokenSpec) -> Token {
        let source = (spec.replace.iter()).fold(template(&spec.template), |source, (from, to)| {
            assert!(source.contains(from), "{}: no {from}", spec.template);
            source.replace(from, to)
        });
        let forger = PrivateKey::new();
        let key = if spec.forged {
            &forger
        } else {
            &self.0[&spec.root_key]
        };
        token_of(&sign(&source, NOW + spec.expires_in, spec.root_key, key))
    }

    /// A token of a template, whose only right is this one.
    pub fn issue_with_right(&self, template_name: &str, action: Action, on: ResourceType) -> Token {
        let source: String = (template(template_name).lines())
            .filter(|line| !line.starts_with("right("))
            .chain([format!("right(\"{action}\", \"{on}\");").as_str()])
            .flat_map(|line| [line, "\n"])
            .collect();
        token_of(&sign(&source, NOW + 600, 1, self.first()))
    }

    pub fn build<'a>(&self, table: &'a Table, case: &'a Case) -> Built<'a> {
        let spec = table.tokens.get(&case.token);
        let spec = spec.unwrap_or_else(|| panic!("{}: no token {}", case.id, case.token));
        let mut token = (case.attenuations.iter()).fold(self.issue(spec), attenuate);
        if case.sealed {
            let sealed = unverified(&token).seal().expect("seal");
            token = Token::from(sealed.to_vec().expect("a token"));
        }

        let (request, service) = (&case.request, &case.service);
        assert!(
            request.granted_for.is_some()
                || request.operation != Action::MandateGrant && request.granted_rights.is_empty(),
            "{}: what it asks for has no end",
            case.id
        );
        let now = NOW + request.at;
        let revoked = service.revoked.iter().map(|which| {
            let block = (which.split_once('/')).map_or(0, |(_, n)| n.parse().expect("a block"));
            block_ids(&token)[block].clone()
        });
        let issued_at = match service.revocation_list.as_str() {
            "fresh" => Some(now),
            "stale" => Some(now - RevocationList::FRESH_FOR - 1),
            "absent" => None,
            other => panic!("{}: no list is {other}", case.id),
        };
        Built {
            case,
            trust: Trust {
                keys: (service.root_keys.iter())
                    .map(|id| (*id, self.0[id].public()))
                    .collect(),
                revocation_list: issued_at.map(|issued_at| RevocationList {
                    serial: 1,
                    issued_at,
                    expires_at: issued_at + DAY,
                    revoked: revoked.collect(),
                }),
            },
            request: Request {
                service_name: case.service().1.to_owned(),
                lb_cluster: request.lb_cluster.clone(),
                operation: request.operation,
                resource: request.resource.clone(),
                affects: if request.affects.is_empty() {
                    vec![request.resource.0]
                } else {
                    request.affects.clone()
                },
                backend_clusters: request.backend_clusters.clone(),
                presenter: (request.presenter.clone())
                    .map_or(Presenter::Anyone, Presenter::Certificate),
                revision: request.revision.clone(),
                idempotency_key: request.idempotency_key.clone(),
                request_digest: digest(Some(request.operation), &request.resource, &request.body),
                privileged_actions: service.privileged_actions.clone(),
                // A request that asks for a grant under the name of another operation is a case too.
                grant: request.granted_for.map(|granted_for| Grant {
                    rights: request.granted_rights.clone(),
                    audiences: request.granted_audiences.clone(),
                    until: now + granted_for,
                    digest: request.granted_digest.clone(),
                    signed_digest: service.signed_digest.clone(),
                }),
                now,
            },
            limits: if service.without_token_limits {
                DeserializationLimits::allow_everything()
            } else {
                token_limits()
            },
            token,
        }
    }
}

impl Built<'_> {
    pub fn verify(&self) -> Result<Verified, Refusal> {
        verify_with_limits(&self.token, &self.trust, &self.limits)
    }

    pub fn decide(&self, policy: &Policy) -> Result<Decision, Refusal> {
        self.decide_once_verified(&self.verify(), policy)
    }

    /// Several policies can decide on one token, whose signatures are verified once.
    pub fn decide_once_verified(
        &self,
        verified: &Result<Verified, Refusal>,
        policy: &Policy,
    ) -> Result<Decision, Refusal> {
        let verified = verified.as_ref().map_err(Clone::clone)?;
        verified.authorize(&self.trust, policy, &self.request)
    }

    /// Why the case does not get what `cases.json` says, or nothing when it does.
    pub fn mismatch(&self, decided: Result<Decision, Refusal>) -> Option<String> {
        let expected = &self.case.reasons;
        match (self.case.expect, decided) {
            (Expect::Allow, Ok(_)) => None,
            (Expect::Deny, Err(Refusal(reasons))) if reasons == *expected => None,
            (Expect::Allow, Err(refusal)) => Some(format!("expected ALLOWED, refused: {refusal}")),
            (Expect::Deny, Ok(_)) => Some(format!(
                "expected refused ({}), ALLOWED",
                expected.join(" + ")
            )),
            (Expect::Deny, Err(refusal)) => Some(format!(
                "expected refused ({}), refused for another reason: {refusal}",
                expected.join(" + ")
            )),
        }
    }
}
