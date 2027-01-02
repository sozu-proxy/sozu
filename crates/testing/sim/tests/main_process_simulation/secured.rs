//! The HTTPS listener of a worker, and what a visitor who comes to it agrees on with this worker.
//!
//! A visitor names the server that it wants (SNI), and is shown a certificate. From the end of
//! the handshake on, the worker answers for the names of this certificate only. Which one it is
//! depends on what the listener has at that moment ([`Present`]). That is not always what the
//! configuration of the worker says: one that refused a certificate shows the one that takes its
//! place all the same.

use std::time::{Duration, Instant};

use moonpool_walk::Rng;
use rustls::pki_types::CertificateDer;
use sozu_command_lib::{
    proto::command::{ListenerType, request::RequestType},
    state::ConfigState,
};
use sozu_sim::{
    certificates::{self, Held, Offer, Present, leaf_called},
    tls::{self, TlsClient},
};

use crate::{
    files::{HOSTNAMES, SECURED},
    traffic::SLOWNESS,
};

/// The rule: what the HTTPS listener of a worker has when this one starts with the configuration
/// `state`, if it starts with this listener.
pub fn given(state: &ConfigState) -> Option<Present> {
    let is_there = !state.https_listeners.is_empty();
    is_there.then(|| Present::recorded(state, SECURED))
}

/// The rule: what it has once the worker has done `order`. It had `present` before, and the
/// configuration of the worker was `state`.
pub fn changed(
    present: Option<Present>,
    order: &RequestType,
    state: &ConfigState,
) -> Option<Present> {
    let Some(mut present) = present else {
        // Those that came while it was not there have waited for it.
        let comes = matches!(order, RequestType::AddHttpsListener(_));
        return comes.then(|| Present::recorded(state, SECURED));
    };
    match order {
        RequestType::RemoveListener(listener) => {
            return (listener.proxy != i32::from(ListenerType::Https)).then_some(present);
        }
        RequestType::AddCertificate(add) => {
            let new = Held::from(&Offer::of(&add.certificate, add.expired_at));
            if present.holds(new.leaf).is_none() {
                present.0.push(new);
            }
        }
        RequestType::RemoveCertificate(remove) => {
            present.remove(leaf_called(&remove.fingerprint));
        }
        RequestType::ReplaceCertificate(replace) => {
            let new = Offer::of(&replace.new_certificate, replace.new_expired_at);
            present.replace(leaf_called(&replace.old_fingerprint), Held::from(&new));
        }
        _ => {}
    }
    Some(present)
}

/// How long somebody takes who forgets the handshake for a while. A worker that leaves does not
/// wait that long ([`PATIENCE`](crate::visitor::PATIENCE)), but any other one does.
const STALL: Duration = Duration::from_secs(3);

/// The TLS of a visitor.
pub struct Handshake {
    client: TlsClient,
    /// The server that it asks for.
    pub name: &'static str,
    /// What it speaks once the handshake is over.
    protocol: &'static str,
    /// How long it takes for the last word, if it takes its time, and until when it does.
    pause: Option<Duration>,
    pub hesitates: Option<Instant>,
    /// It has said it.
    is_settled: bool,
    /// What it says as soon as it can.
    waiting: Vec<u8>,
    /// The certificate that its worker is to show, once this one has read the first word.
    due: Option<&'static str>,
    /// The names that its worker answers for, once this one has read the last word.
    names: Option<Vec<String>>,
}

impl Handshake {
    /// The one of a visitor who would rather speak HTTP/2, or does not know it.
    pub fn draw(rng: &mut Rng, is_http2: bool) -> Handshake {
        let name = *rng.pick(&HOSTNAMES).expect("not empty");
        let protocols = if is_http2 {
            vec!["h2", "http/1.1"]
        } else {
            vec!["http/1.1"]
        };
        let offer = tls::Offer {
            protocols,
            ..tls::Offer::to(name)
        };
        let pause = match rng.below(8) {
            0 | 1 => Some(SLOWNESS),
            2 => Some(STALL),
            _ => None,
        };
        Handshake {
            client: TlsClient::hello(&offer),
            name,
            protocol: offer.protocols[0],
            pause,
            hesitates: None,
            is_settled: false,
            waiting: Vec::new(),
            due: None,
            names: None,
        }
    }

    /// The visitor has `bytes` to say. Returns what it can send now.
    pub fn say(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.waiting.extend(bytes);
        if self.hesitates.is_some() {
            return Vec::new();
        }
        if self.client.is_ready() && !self.waiting.is_empty() {
            self.client.say(&self.waiting);
            self.waiting.clear();
        }
        let wire = self.client.outgoing().to_vec();
        self.client.left(wire.len());
        self.is_settled = self.client.is_ready();
        wire
    }

    /// Whether all of it has left.
    pub fn has_said_all(&self) -> bool {
        self.waiting.is_empty()
    }

    /// Say that nothing comes behind.
    pub fn end(&mut self) {
        self.client.end();
    }

    /// The time is `now`. In `haste`, nobody takes their time, but for those who stall.
    pub fn goes_on(&mut self, now: Instant, haste: bool) {
        let is_hurried = haste && self.pause == Some(SLOWNESS);
        self.hesitates.take_if(|until| is_hurried || *until <= now);
    }

    /// Whether the worker said that nothing comes behind.
    pub fn is_told_the_end(&mut self) -> bool {
        self.client.is_told_the_end()
    }

    /// The visitor received `wire` at the time `now`. Returns what it says.
    pub fn hear(&mut self, wire: &[u8], now: Instant) -> Vec<u8> {
        let was_ready = self.client.is_ready();
        let bytes = self.client.hear(wire).expect("TLS");
        if self.client.is_ready() && !was_ready {
            let shown = self.client.certificate().expect("a certificate");
            let shown = certificates::label(&CertificateDer::from(shown));
            assert_eq!(Some(shown), self.due, "what {} shows", self.name);
            let chosen = self.client.protocol();
            assert_eq!(chosen, Some(self.protocol.as_bytes()), "the best one");
            self.hesitates = self.pause.map(|pause| now + pause);
        }
        bytes
    }

    /// Its worker has read all that it said, with the certificates `present` in its listener.
    pub fn is_read(&mut self, present: &Present) {
        let held = present.serves(self.name);
        if self.due.is_none() {
            self.due = Some(held.map_or(certificates::DEFAULT, |held| held.label));
        } else if self.is_settled && self.names.is_none() {
            // Without a certificate for this name, it still answers for it.
            let alone = || vec![self.name.to_owned()];
            self.names = Some(held.map_or_else(alone, Held::names));
        }
    }

    /// Whether it is over for the worker.
    pub fn is_over(&self) -> bool {
        self.names.is_some()
    }

    /// The rule: whether the worker answers for `host`.
    pub fn is_for(&self, host: &str) -> bool {
        let (_, parent) = host.split_once('.').expect("a name with a parent");
        let mut names = self.names.iter().flatten();
        names.any(|name| name == host || name.strip_prefix("*.") == Some(parent))
    }
}
