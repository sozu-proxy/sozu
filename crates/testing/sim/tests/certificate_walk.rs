//! A random walk ([`moonpool_walk`]) over the certificates of an HTTPS
//! listener: the resolver that answers the handshakes and the [`ConfigState`]
//! that fills it again, against a model of both, the list of the certificates in
//! place in the order they were stored.
//!
//! # What must hold
//!
//! 1. A client receives, for the name it asks, the certificate that expires
//!    last among those that carry this name, and the last one stored when two
//!    expire together. A wildcard stands for one label, and only answers for a
//!    name that no certificate carries.
//! 2. The resolver knows no other name, and tells when the first certificate
//!    expires.
//! 3. A refused order changes nothing: a certificate is never lost to a
//!    replacement that cannot be stored. Neither does a certificate added twice,
//!    nor one replaced by itself unchanged.
//! 4. The state holds the same certificates in the same order. A worker that
//!    starts, a listener that comes back and a main process that was upgraded
//!    therefore serve what the others do.
//!
//! # How it is driven
//!
//! As in production: the main process checks an order
//! ([`build_validated_certificate`]) and records it, then a worker applies it.
//! After each step, a real `ClientHello` for each name of a small world goes
//! through [`MutexCertificateResolver`], as rustls does. The certificates are
//! real too (`crates/lib/assets/resolver/`). They have names and dates in common,
//! and an order may override both, so that many expire together.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    fmt::Write,
    str::FromStr,
    sync::{Arc, LazyLock},
};

use moonpool_walk::{Cx, Model, Phase, Rng, Walk, sometimes};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore,
    pki_types::ServerName,
    server::{Accepted, Acceptor, ResolvesServerCert},
};
use sozu_command_lib::{
    certificate::Fingerprint,
    proto::command::{
        AddCertificate, RemoveCertificate, Request, SocketAddress, request::RequestType,
    },
    state::ConfigState,
};
use sozu_proto::{
    crypto::default_provider,
    tls::{MutexCertificateResolver, build_validated_certificate},
};
use sozu_sim::{
    Campaign,
    certificates::{Held, KNOWN, LEAVES, Offer, Present, fingerprint, label},
};

/// `SOZU_CERTIFICATE_SIM_SEED`, `SOZU_CERTIFICATE_SIM_SEEDS` and
/// `SOZU_CERTIFICATE_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "CERTIFICATE",
    seeds: 128,
    steps: 150,
};

const TIE: &str = "a name is served by the last stored of two that expire together";
const EXACT: &str = "a name is served by its certificate while a wildcard expires later";
const SOONER: &str = "a removal leaves a name to a certificate that expires sooner";
const WILDCARD: &str = "a removal leaves a name to a wildcard";
const UNCHANGED: &str = "a certificate that loses a tie is replaced by itself, unchanged";
const CHANGED: &str = "a certificate is replaced by itself, changed";
const MERGED: &str = "a certificate is replaced by another one in place";
const IGNORED: &str = "a certificate in place is added again, changed";
const REFUSED: &str = "a replacement is refused";
const RESTARTED: &str = "a worker starts while two certificates tie";

/// The names the clients ask.
const HOSTS: [&str; 12] = [
    "test",
    "example.test",
    "www.example.test",
    "WWW.Example.Test",
    "api.example.test",
    "a.api.example.test",
    // Only a wildcard answers for these four. The last one is the common name
    // of `api-2036`, which counts for nothing beside its alternative names.
    "new.example.test",
    "b.api.example.test",
    "b.a.api.example.test",
    "common-name.test",
    // Nothing answers for these two.
    "a.www.example.test",
    "example.invalid",
];

/// The first message of a client, for each of [`HOSTS`].
static HELLOS: LazyLock<Vec<Accepted>> = LazyLock::new(|| {
    let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .expect("the provider supports TLS")
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    let config = Arc::new(config);
    let hello = |host| {
        let name = ServerName::try_from(host).expect("a host name");
        let mut client = ClientConnection::new(config.clone(), name).expect("a client");
        let mut wire = Vec::new();
        client.write_tls(&mut wire).expect("a vector takes it");
        let mut acceptor = Acceptor::default();
        acceptor.read_tls(&mut wire.as_slice()).expect("all of it");
        let accepted = acceptor.accept().ok().flatten();
        accepted.expect("a whole ClientHello")
    };
    HOSTS.into_iter().map(hello).collect()
});

fn address() -> SocketAddress {
    SocketAddress::new_v4(127, 0, 0, 1, 443)
}

/// What a worker keeps of the certificates of one listener.
#[derive(Default)]
struct Worker {
    state: ConfigState,
    resolver: MutexCertificateResolver,
}

impl Worker {
    fn apply(&mut self, request: &Request) {
        let recorded = self.state.dispatch(request);
        recorded.expect("a worker records what the main process recorded");
        self.resolve(request).expect("and applies it");
    }

    /// Hand an order to the resolver alone, as `HttpsProxy` does
    /// (`crates/proto/src/https.rs`).
    fn resolve(&self, request: &Request) -> Result<(), String> {
        let mut resolver = self.resolver.0.lock().expect("no other thread");
        let outcome = match request.request_type.as_ref().expect("an order") {
            RequestType::AddCertificate(add) => resolver.add_certificate(add).map(|_| ()),
            RequestType::ReplaceCertificate(new) => resolver.replace_certificate(new).map(|_| ()),
            RequestType::RemoveCertificate(remove) => {
                let fingerprint = Fingerprint::from_str(&remove.fingerprint);
                resolver.remove_certificate(&fingerprint.expect("the state checked it"))
            }
            other => panic!("not an order on certificates: {other:?}"),
        };
        outcome.map_err(|error| error.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Add a certificate, maybe one that is in place.
    Add,
    /// Remove a certificate, maybe one that is not in place.
    Remove,
    /// Replace a certificate, maybe one that is not in place.
    Replace,
    /// Replace a certificate by itself, changed or not.
    Refresh,
    /// Send an order that must be refused.
    Refuse,
    /// Start another worker.
    Restart,
    /// Remove the listener of the worker and add it back.
    Relisten,
    /// Hand the state over to another main process.
    Upgrade,
}

/// What makes a replacement wrong.
#[derive(Clone, Copy, Debug)]
enum Flaw {
    NotPem,
    NotX509,
    OtherKey,
    NoKey,
    BadChain,
    BadName,
    /// The certificate to replace is not named in hexadecimal.
    BadFingerprint,
    /// The certificate to replace is on another listener, which has none.
    OtherAddress,
}

const FLAWS: [Flaw; 8] = [
    Flaw::NotPem,
    Flaw::NotX509,
    Flaw::OtherKey,
    Flaw::NoKey,
    Flaw::BadChain,
    Flaw::BadName,
    Flaw::BadFingerprint,
    Flaw::OtherAddress,
];

const NOT_X509: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Added(Offer),
    Removed(&'static str),
    Replaced { old: &'static str, new: Offer },
    Refused { flaw: Flaw, new: Offer },
}

struct Listener {
    main: ConfigState,
    worker: Worker,
    present: Present,
}

impl Listener {
    /// What the main process does with an order (`worker_request` in
    /// `crates/bin/src/command/requests.rs`).
    fn order(&mut self, order: RequestType) -> Result<(), String> {
        let new = match &order {
            RequestType::AddCertificate(add) => Some(add.clone()),
            RequestType::ReplaceCertificate(replace) => Some(AddCertificate {
                address: replace.address,
                certificate: replace.new_certificate.clone(),
                expired_at: replace.new_expired_at,
            }),
            _ => None,
        };
        if let Some(new) = new {
            build_validated_certificate(&new).map_err(|error| error.to_string())?;
        }
        let request = Request::from(order);
        let recorded = self.main.dispatch(&request);
        recorded.map_err(|error| error.to_string())?;
        self.worker.apply(&request);
        Ok(())
    }

    /// Mostly a certificate that is in place.
    fn draw(&self, rng: &mut Rng) -> usize {
        match rng.pick(&self.present.0) {
            Some(held) if rng.chance(3, 4) => held.leaf,
            _ => rng.index(LEAVES.len()).expect("not empty"),
        }
    }

    fn remove(&mut self, leaf: usize, cx: &mut Cx<'_, Self>) {
        cx.record(Event::Removed(LEAVES[leaf].label));
        let order = RemoveCertificate {
            address: address(),
            fingerprint: fingerprint(leaf),
        };
        assert_eq!(self.order(RequestType::RemoveCertificate(order)), Ok(()));
        let before = self.present.clone();
        self.present.remove(leaf);
        for host in HOSTS {
            if let Some(old) = before.latest(host) {
                let new = self.present.latest(host);
                sometimes!(new.is_some_and(|new| new.expires < old.expires), SOONER);
                let covered = self.present.wildcard(host).is_some();
                sometimes!(new.is_none() && covered, WILDCARD);
            }
        }
    }

    fn replace(&mut self, old: usize, offer: &Offer, cx: &mut Cx<'_, Self>) {
        cx.record(Event::Replaced {
            old: LEAVES[old].label,
            new: offer.clone(),
        });
        let outcome = self.order(RequestType::ReplaceCertificate(
            offer.replace(address(), old),
        ));
        if self.present.0.is_empty() {
            assert!(outcome.is_err(), "this listener has no certificate");
            return;
        }
        assert_eq!(outcome, Ok(()));
        let new = Held::from(offer);
        if let Some(held) = self.present.holds(new.leaf) {
            let itself = old == new.leaf;
            let unchanged = *held == new;
            sometimes!(itself && unchanged && self.present.loses(held), UNCHANGED);
            sometimes!(itself && !unchanged, CHANGED);
            sometimes!(!itself, MERGED);
        }
        self.present.replace(old, new);
    }

    fn refuse(&mut self, cx: &mut Cx<'_, Self>) {
        let flaw = *cx.rng().pick(&FLAWS).expect("not empty");
        let new = Offer::draw(cx.rng());
        let mut order = new.replace(address(), self.draw(cx.rng()));
        let certificate = &mut order.new_certificate;
        match flaw {
            Flaw::NotPem => certificate.certificate = "a certificate".to_owned(),
            Flaw::NotX509 => certificate.certificate = NOT_X509.to_owned(),
            Flaw::OtherKey => {
                certificate.key = LEAVES[(new.leaf + 1) % LEAVES.len()].key.to_owned();
            }
            Flaw::NoKey => certificate.key.clear(),
            Flaw::BadChain => {
                let chain = &mut certificate.certificate_chain;
                chain.push(NOT_X509.replace("AAAA", "?"));
            }
            Flaw::BadName => {
                let long = "a".repeat(4_097);
                let names = ["", ".example.test", "example.test/", "/[a-z]+/.test", &long];
                let name = cx.rng().pick(&names).expect("not empty");
                certificate.names.push(name.to_string());
            }
            Flaw::BadFingerprint => order.old_fingerprint = "a fingerprint".to_owned(),
            Flaw::OtherAddress => order.address = SocketAddress::new_v4(127, 0, 0, 2, 443),
        }
        cx.record(Event::Refused { flaw, new });
        sometimes!(!self.present.0.is_empty(), REFUSED);

        let add = AddCertificate {
            address: order.address,
            certificate: order.new_certificate.clone(),
            expired_at: order.new_expired_at,
        };
        let remove = RemoveCertificate {
            address: order.address,
            fingerprint: order.old_fingerprint.clone(),
        };
        let mut orders = vec![RequestType::ReplaceCertificate(order)];
        match flaw {
            Flaw::BadFingerprint => orders.push(RequestType::RemoveCertificate(remove)),
            Flaw::OtherAddress => {}
            _ => orders.push(RequestType::AddCertificate(add)),
        }
        // The resolver leaves these two to the state.
        let left = matches!(flaw, Flaw::BadFingerprint | Flaw::OtherAddress);
        for order in orders {
            let outcome = self.order(order.clone());
            assert!(outcome.is_err(), "the main process takes it: {flaw:?}");
            if !left {
                let outcome = self.worker.resolve(&Request::from(order));
                assert!(outcome.is_err(), "the resolver takes it: {flaw:?}");
            }
        }
    }
}

impl Model for Listener {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(_cx: &mut Cx<'_, Self>) -> Self {
        Listener {
            main: ConfigState::default(),
            worker: Worker::default(),
            present: Present::default(),
        }
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Add,
            Action::Remove,
            Action::Replace,
            Action::Refresh,
            Action::Refuse,
            Action::Restart,
            Action::Relisten,
            Action::Upgrade,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (Action::Remove, _) => 15,
            // The tail takes everything out.
            (_, Phase::Quiet | Phase::Settle) => 0,
            (Action::Add, _) => 30,
            (Action::Replace | Action::Refresh | Action::Refuse, _) => 15,
            (Action::Restart | Action::Relisten | Action::Upgrade, _) => 5,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        match action {
            Action::Add => {
                let offer = Offer::draw(cx.rng());
                let outcome = self.order(RequestType::AddCertificate(offer.add(address())));
                let new = Held::from(&offer);
                cx.record(Event::Added(offer));
                assert_eq!(outcome, Ok(()));
                match self.present.holds(new.leaf) {
                    Some(held) => sometimes!(*held != new, IGNORED),
                    None => self.present.0.push(new),
                }
            }
            Action::Remove if cx.phase() == Phase::Chaos => {
                let leaf = self.draw(cx.rng());
                self.remove(leaf, cx);
            }
            Action::Remove => {
                if let Some(held) = self.present.0.first() {
                    self.remove(held.leaf, cx);
                }
            }
            Action::Replace => {
                let (old, offer) = (self.draw(cx.rng()), Offer::draw(cx.rng()));
                self.replace(old, &offer, cx);
            }
            Action::Refresh => {
                if let Some(held) = cx.rng().pick(&self.present.0).cloned() {
                    let mut offer = held.again(cx.rng());
                    if cx.rng().chance(1, 2) {
                        offer = Offer {
                            leaf: held.leaf,
                            ..Offer::draw(cx.rng())
                        };
                    }
                    self.replace(held.leaf, &offer, cx);
                }
            }
            Action::Refuse => self.refuse(cx),
            Action::Restart => {
                self.worker = Worker::default();
                for request in self.main.produce_initial_state().requests {
                    self.worker.apply(&request.content);
                }
                let mut held = self.present.0.iter();
                sometimes!(held.any(|held| self.present.loses(held)), RESTARTED);
            }
            Action::Relisten => {
                self.worker.resolver = MutexCertificateResolver::default();
                let retained = &self.worker.state;
                let retained = retained.certificate_add_requests_for_address(address().into());
                for add in retained {
                    let order = Request::from(RequestType::AddCertificate(add));
                    self.worker.resolve(&order).expect("it was in place");
                }
            }
            Action::Upgrade => {
                let state = serde_json::to_string(&self.main).expect("a state to hand over");
                self.main = serde_json::from_str(&state).expect("the same state");
            }
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        for (host, hello) in HOSTS.iter().zip(HELLOS.iter()) {
            // rustls gives the name in lower case.
            let host = host.to_ascii_lowercase();
            let resolver = &self.worker.resolver;
            let served = resolver.resolve(hello.client_hello()).expect("always one");
            let served: Vec<_> = served.cert.iter().map(label).collect();
            let names = resolver.names_for_sni(host.as_bytes());
            let Some(held) = self.present.serves(&host) else {
                assert_eq!(served, ["the default certificate"], "for {host}");
                assert_eq!(names, None, "for {host}");
                continue;
            };
            let issuer = held.chain.then_some("the issuer");
            let expected: Vec<_> = [held.label].into_iter().chain(issuer).collect();
            assert_eq!(served, expected, "for {host}");
            assert_eq!(names, Some(held.names()), "for {host}");
            let exact = held.names().contains(&host);
            let ties = |other: &Held| other.leaf != held.leaf && other.expires == held.expires;
            sometimes!(exact && self.present.carrying(&host).any(ties), TIE);
            let outlived = |wildcard: &Held| wildcard.expires > held.expires;
            sometimes!(
                exact && self.present.wildcard(&host).is_some_and(outlived),
                EXACT
            );
        }

        let resolver = self.worker.resolver.0.lock().expect("no other thread");
        let known: BTreeMap<_, _> = resolver.domains.to_hashmap().into_iter().collect();
        let mut expected = BTreeMap::new();
        for name in self.present.0.iter().flat_map(Held::names) {
            let latest = self.present.latest(&name).expect("one carries it");
            expected.insert(name.into_bytes(), KNOWN[latest.leaf].1.clone());
        }
        assert_eq!(known, expected, "the names that the resolver knows");
        for (leaf, (_, fingerprint)) in KNOWN.iter().enumerate() {
            let held = resolver.get_certificate(fingerprint).is_some();
            assert_eq!(held, self.present.holds(leaf).is_some(), "leaf {leaf}");
        }
        let soonest = self.present.0.iter().map(|held| held.expires).min();
        assert_eq!(resolver.soonest_expiration(), soonest);

        for (whose, state) in [("main", &self.main), ("worker", &self.worker.state)] {
            let recorded = Present::recorded(state, address().into());
            assert_eq!(recorded, self.present, "the {whose} state");
        }
    }

    fn converged(&self) -> Result<(), String> {
        if self.present.0.is_empty() {
            return Ok(());
        }
        Err("some certificates are still in place".to_owned())
    }

    fn finish(&mut self) {
        // Its `Debug` counts all it holds, down to the names of its index.
        let resolver = self.worker.resolver.0.lock().expect("no other thread");
        let empty = MutexCertificateResolver::default();
        let empty = empty.0.lock().expect("no other thread");
        assert_eq!(format!("{resolver:?}"), format!("{empty:?}"));
        for state in [&self.main, &self.worker.state] {
            assert!(state.certificates.is_empty(), "an address is left");
            assert!(state.certificate_metadata.is_empty(), "an order is left");
        }
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            TIE, EXACT, SOONER, WILDCARD, UNCHANGED, CHANGED, MERGED, IGNORED, REFUSED, RESTARTED,
        ]
    }

    fn describe(&self) -> String {
        let mut state = String::from("in place, in the order they were stored:");
        for held in &self.present.0 {
            write!(state, "\n{held:?}").expect("a string takes it");
        }
        state
    }
}

fn walk() -> Walk<Listener> {
    // No message and nothing to crash: every step is one of the actions. Each
    // settle round removes one certificate.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(LEAVES.len() as u64)
}

#[test]
fn certificate_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn certificate_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
