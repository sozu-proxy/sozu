//! An issuer in a directory of its own, and what stands around it: an instance of Sōzu that holds
//! the public key alone, and machines that ask for certificates.

// Each file of `tests/` compiles this module, and uses a part of it.
#![allow(dead_code)]

pub mod program;

use std::{collections::BTreeSet, fs, path::PathBuf};

use data_encoding::HEXLOWER;
use rcgen::{CertificateParams, KeyPair};
use sha2::{Digest as _, Sha256};
use sozu_connector_contract::{
    actions::{Action, Operation, ResourceType, Service, account_operations, operation_text},
    biscuit::{
        Attenuation, Policy, Presenter, PrivateKey, PublicKey, RefusedList, Request,
        RevocationListPolicy, Token, Trust, attenuate, open_revocation_list, verify,
    },
    types::{BackendClusterId, Digest, SignedList},
};
pub use sozu_connector_issuer::issuer::Given;
use sozu_connector_issuer::issuer::{
    AccountRequest, ClientRequest, Error, Issuer, MemberIdentity,
    ca::{self, Certificate, Endpoint},
    grants::{MandateGiven, MandateRequest, SessionRequest},
    names::Name,
};
use tempfile::TempDir;

/// 2027-01-01, at noon.
pub const NOW: u64 = 1_798_804_800;
pub const MINUTE: u64 = 60;
pub const HOUR: u64 = 3600;
pub const DAY: u64 = 24 * HOUR;

pub const LB_CLUSTER: &str = "jardin";

const HEAD: &str = "journal.head";

const IDEMPOTENCY_KEY: &str = "0192";

pub struct Lab {
    pub directory: TempDir,
    pub issuer: Issuer,
}

/// An issuer that knows one instance, `lb-03`.
pub fn lab() -> Lab {
    let directory = tempfile::tempdir().expect("a directory");
    let state = directory.path().join("issuer");
    let issuer = Issuer::init(&state, &name(LB_CLUSTER), &[], NOW).expect("to create an issuer");
    let lab = Lab { directory, issuer };
    lab.member("lb-03", NOW).expect("to sign an instance");
    lab
}

impl Lab {
    pub fn state(&self) -> PathBuf {
        self.directory.path().join("issuer")
    }

    pub fn journal(&self) -> PathBuf {
        self.state().join("journal.jsonl")
    }

    /// A copy of the journal, and of the file that says where it ends.
    pub fn copy(&self) -> (Vec<u8>, Vec<u8>) {
        let read = |path| fs::read(path).expect("a file of the issuer");
        (read(self.journal()), read(self.state().join(HEAD)))
    }

    /// Puts a journal in the place of this one. Without `head`, nothing says where it ends.
    pub fn put_back(&self, journal: &[u8], head: Option<&[u8]>) {
        fs::write(self.journal(), journal).expect("the journal");
        let path = self.state().join(HEAD);
        match head {
            Some(head) => fs::write(path, head).expect("its end"),
            None => fs::remove_file(path).expect("to lose its end"),
        }
    }

    /// Adds a line with these changes, as if the issuer had made them one by one.
    pub fn add_line(&self, changes: &[serde_json::Value]) {
        let line = serde_json::json!({"at": NOW, "changes": changes}).to_string() + "\n";
        let journal = [self.copy().0, line.as_bytes().to_vec()].concat();
        let head = serde_json::json!({
            "length": journal.len(),
            "digest": HEXLOWER.encode(&Sha256::digest(&journal)),
        });
        self.put_back(&journal, Some(head.to_string().as_bytes()));
    }

    /// The changes that the journal holds, one by one.
    pub fn changes(&self) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(self.journal()).expect("the journal");
        (text.lines())
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a line of JSON"))
            .flat_map(|line| line["changes"].as_array().expect("its changes").to_owned())
            .collect()
    }

    /// What the journal noted of each refusal: what was asked, and the codes.
    pub fn refusals(&self) -> Vec<(String, Vec<String>)> {
        (self.changes().into_iter())
            .filter(|change| change["change"] == "refused")
            .map(|change| {
                let codes = serde_json::from_value(change["codes"].to_owned());
                let asked = change["asked"].as_str().expect("what was asked");
                (asked.to_owned(), codes.expect("the codes"))
            })
            .collect()
    }

    pub fn public_key(&self) -> PublicKey {
        public_key(&self.issuer)
    }

    pub fn member(&self, member: &str, now: u64) -> Result<MemberIdentity, Error> {
        let endpoints = [endpoint(&format!("{member}.example.com"))];
        (self.issuer).sign_member(&name(member), &self.machine(&[]).1, &endpoints, now)
    }

    pub fn client(&self, client: &str, now: u64) -> Result<Certificate, Error> {
        self.issuer
            .sign_client(&name(client), &self.machine(&[]).1, now)
    }

    /// The key of a machine, which stays there, and its request.
    pub fn machine(&self, names: &[&str]) -> (KeyPair, ca::Request) {
        let (key, pem) = certificate_request(names);
        let path = self.directory.path().join("request.pem");
        fs::write(&path, pem).expect("to write the request");
        let request = ca::Request::read(&path).expect("a request");
        (key, request)
    }

    pub fn client_token(
        &self,
        client: &str,
        rights: &[&str],
        bearer: bool,
        now: u64,
    ) -> Result<Given, Error> {
        let request = ClientRequest {
            client: name(client),
            members: [name("lb-03")].into(),
            operations: operations(rights),
            only_backend_clusters: BTreeSet::new(),
            bearer,
            lasts: None,
        };
        self.issuer.sign_client_token(&request, now)
    }

    /// An account that lasts 30 days.
    pub fn account(&self, account: &str, asked: &[&str], now: u64) -> Result<Given, Error> {
        (self.issuer).open_account(&account_request(account, asked, now + 30 * DAY), now)
    }

    pub fn session(&self, account_token: &Token, now: u64) -> Result<Given, Error> {
        (self.issuer).open_session(account_token, &admin(), &SessionRequest::default(), now)
    }

    pub fn mandate(
        &self,
        session: &Token,
        revision: &str,
        rights: &[&str],
        lasts: u64,
        now: u64,
    ) -> Result<MandateGiven, Error> {
        let request = MandateRequest {
            lasts: Some(lasts),
            ..mandate_request(revision, rights)
        };
        self.issuer.grant_mandate(session, &admin(), &request, now)
    }

    /// An instance that was just installed.
    pub fn instance(&self) -> Instance {
        Instance::of(&self.issuer)
    }

    /// The public root key, as every service gets it, and no list yet.
    pub fn trust(&self) -> Trust {
        trust(&self.issuer)
    }
}

fn public_key(issuer: &Issuer) -> PublicKey {
    let registry = issuer.registry().expect("the registry");
    registry.root_keys[&registry.root_key]
}

fn trust(issuer: &Issuer) -> Trust {
    Trust {
        keys: [(1, public_key(issuer))].into(),
        revocation_list: None,
    }
}

/// `lb-03`, as its connector will decide. It holds the public key and the last list, and nothing
/// else of the issuer.
pub struct Instance {
    trust: Trust,
}

impl Instance {
    /// An instance of this issuer that was just installed.
    pub fn of(issuer: &Issuer) -> Self {
        Self {
            trust: trust(issuer),
        }
    }

    /// `PUT /v1/revocation-list`
    pub fn take(&mut self, list: &SignedList, now: u64) -> Result<(), RefusedList> {
        let policy = RevocationListPolicy::new();
        let list = open_revocation_list(list, &self.trust, &policy, LB_CLUSTER, now)?;
        self.trust.revocation_list = Some(list);
        Ok(())
    }

    pub fn trust(&self) -> &Trust {
        &self.trust
    }

    /// Asks for one operation, and gives the codes of the refusal.
    pub fn ask(
        &self,
        token: &Token,
        presenter: &Presenter,
        operation: &str,
        now: u64,
    ) -> Result<(), Vec<String>> {
        self.ask_about(&[], token, presenter, operation, now)
    }

    /// The same, for a request that names these backend clusters.
    pub fn ask_about(
        &self,
        backend_clusters: &[&str],
        token: &Token,
        presenter: &Presenter,
        operation: &str,
        now: u64,
    ) -> Result<(), Vec<String>> {
        let (action, on) = one_operation(operation);
        let request = Request {
            service_name: "lb-03".to_owned(),
            lb_cluster: LB_CLUSTER.to_owned(),
            operation: action,
            resource: (on, "*".to_owned()),
            affects: vec![on],
            backend_clusters: backend_clusters.iter().map(|id| (*id).into()).collect(),
            presenter: presenter.to_owned(),
            revision: Some("r42".to_owned()),
            idempotency_key: Some(IDEMPOTENCY_KEY.to_owned()),
            request_digest: [0; 32],
            privileged_actions: Vec::new(),
            grant: None,
            now,
        };
        let verified = verify(token, &self.trust).map_err(|refusal| refusal.0)?;
        (verified.authorize(&self.trust, &Policy::of(Service::Http), &request))
            .map(|_| ())
            .map_err(|refusal| refusal.0)
    }
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap_or_else(|_| panic!("{text} is no name"))
}

pub fn endpoint(text: &str) -> Endpoint {
    text.parse().expect("a DNS name or an address")
}

/// `config:apply:backend`
pub fn operations(texts: &[&str]) -> BTreeSet<Operation> {
    let every = Action::ALL.iter().flat_map(|action| {
        let types = ResourceType::ALL.iter();
        types.map(move |on| (*action, *on))
    });
    let every: Vec<Operation> = every.collect();
    let one = |text: &&str| {
        let found = every.iter().find(|one| operation_text(one) == *text);
        *found.unwrap_or_else(|| panic!("{text} is no operation"))
    };
    texts.iter().map(one).collect()
}

pub fn backend_clusters(ids: &[&str]) -> BTreeSet<BackendClusterId> {
    let ids = ids.iter().map(|id| id.parse().expect("an identifier"));
    ids.collect()
}

fn one_operation(text: &str) -> Operation {
    let operation = operations(&[text]).pop_first();
    operation.expect("one operation")
}

/// Everything that an account can hold.
pub fn everything() -> Vec<String> {
    account_operations().iter().map(operation_text).collect()
}

pub fn account_request(account: &str, asked: &[&str], expires_at: u64) -> AccountRequest {
    AccountRequest {
        account: name(account),
        asked: operations(asked),
        only_backend_clusters: BTreeSet::new(),
        expires_at,
    }
}

/// For `lb-03`, for as long as nobody asks for a recent proof.
pub fn mandate_request(revision: &str, rights: &[&str]) -> MandateRequest {
    MandateRequest {
        revision: revision.to_owned(),
        digest: digest('a'),
        audiences: ["http:lb-03".to_owned()].into(),
        rights: operations(rights),
        only_backend_clusters: BTreeSet::new(),
        lasts: None,
    }
}

pub fn digest(digit: char) -> Digest {
    let text = format!("sha256:{}", String::from(digit).repeat(64));
    serde_json::from_value(text.into()).expect("a digest")
}

/// The other end of the socket, as the configuration of the issuer says it.
pub fn admin() -> Presenter {
    certificate(&format!("admin:{LB_CLUSTER}"))
}

pub fn certificate(identity: &str) -> Presenter {
    Presenter::Certificate(identity.to_owned())
}

/// A key, and the request that it signs for these DNS names.
pub fn certificate_request(names: &[&str]) -> (KeyPair, String) {
    let key = KeyPair::generate().expect("a key");
    let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    let parameters = CertificateParams::new(names).expect("the names");
    let request = parameters.serialize_request(&key).expect("a request");
    (key, request.pem().expect("PEM"))
}

/// The same token, with the block that its holder adds to keep it to the one request that
/// [`Instance::ask`] makes for this operation.
pub fn narrowed(token: &Token, audience: &str, operation: &str) -> Token {
    let (operation, on) = one_operation(operation);
    let (resource, deadline) = ((on, "*"), NOW + MINUTE);
    let block = if operation.is_read() {
        Attenuation::Read {
            audience,
            operation,
            resource,
            deadline,
        }
    } else {
        Attenuation::Write {
            audience,
            operation,
            resource,
            idempotency_key: IDEMPOTENCY_KEY,
            request_digest: [0; 32],
            deadline,
        }
    };
    attenuate(token, &block, &PrivateKey::new()).expect("a narrowed token")
}

/// The codes of a refusal that the issuer noted.
pub fn codes<T: std::fmt::Debug>(answer: Result<T, Error>) -> Vec<String> {
    match answer.expect_err("a refusal") {
        Error::Refused(refused) => refused.codes,
        other => panic!("another error: {other}"),
    }
}
