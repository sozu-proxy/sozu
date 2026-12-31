//! The certificates that the harnesses give to a listener (`crates/lib/assets/resolver/`), and
//! the rule of which one a client receives.
//!
//! They have names and dates in common, and an order may override both ([`Offer`]), so that many
//! expire together. The rule is a list of those in place, in the order they were stored
//! ([`Present`]).

use std::{fmt, net::SocketAddr, sync::LazyLock};

use moonpool_walk::Rng;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use sozu_command_lib::{
    certificate::{Fingerprint, calculate_fingerprint},
    proto::command::{AddCertificate, CertificateAndKey, ReplaceCertificate, SocketAddress},
    state::ConfigState,
};

/// 2035-01-01 and 2036-01-01, at midnight UTC.
pub const Y2035: i64 = 2_051_222_400;
pub const Y2036: i64 = 2_082_758_400;

macro_rules! asset {
    ($($name:literal),+) => {
        include_str!(concat!("../../../lib/assets/resolver/", $($name),+))
    };
}

/// A certificate of `crates/lib/assets/resolver/`, and what is written in it.
pub struct Leaf {
    pub label: &'static str,
    pub certificate: &'static str,
    pub key: &'static str,
    pub names: &'static str,
    pub expires: i64,
}

macro_rules! leaf {
    ($label:literal, $expires:ident, $names:literal) => {
        Leaf {
            label: $label,
            certificate: asset!($label, "-cert.pem"),
            key: asset!($label, "-key.pem"),
            names: $names,
            expires: $expires,
        }
    };
}

impl Leaf {
    /// The files of the certificate and of its key, for a configuration to name them.
    pub fn paths(&self) -> [String; 2] {
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/../../lib/assets/resolver/");
        ["cert", "key"].map(|part| format!("{folder}{}-{part}.pem", self.label))
    }
}

pub const LEAVES: [Leaf; 6] = [
    leaf!("apex-2035", Y2035, "example.test www.example.test"),
    leaf!("apex-2036", Y2036, "example.test www.example.test"),
    leaf!("wildcard-2035", Y2035, "*.example.test example.test"),
    leaf!(
        "api-2036",
        Y2036,
        "API.Example.Test api.example.test *.API.Example.Test"
    ),
    leaf!("deep-2035", Y2035, "a.api.example.test"),
    leaf!(
        "wide-2036",
        Y2036,
        "*.test *.example.test www.example.test api.example.test a.api.example.test"
    ),
];

/// The certificate that signed the others, which an order may give as a chain.
pub const ISSUER: &str = asset!("ca-cert.pem");

/// What an order may have a certificate serve instead of its own names.
const NAMES: [&str; 9] = [
    "test",
    "*.test",
    "example.test",
    "*.example.test",
    "www.example.test",
    "api.example.test",
    "*.api.example.test",
    "a.api.example.test",
    "*.a.api.example.test",
];

/// How a client and the state name each of [`LEAVES`], and then the issuer.
pub static KNOWN: LazyLock<Vec<(CertificateDer<'static>, Fingerprint)>> = LazyLock::new(|| {
    let known = |pem: &str| {
        let der = CertificateDer::from_pem_slice(pem.as_bytes()).expect("a certificate");
        let fingerprint = calculate_fingerprint(pem.as_bytes()).expect("a certificate");
        (der, Fingerprint(fingerprint))
    };
    let leaves = LEAVES.iter().map(|leaf| leaf.certificate);
    leaves.chain([ISSUER]).map(known).collect()
});

/// How an order names one of [`LEAVES`].
pub fn fingerprint(leaf: usize) -> String {
    KNOWN[leaf].1.to_string()
}

/// Which one of [`LEAVES`] a state names by this `fingerprint`.
pub fn leaf_of(fingerprint: &Fingerprint) -> usize {
    let leaf = KNOWN.iter().position(|(_, known)| known == fingerprint);
    leaf.expect("a certificate that was ordered")
}

/// The same for an order.
pub fn leaf_called(fingerprint: &str) -> usize {
    leaf_of(&fingerprint.parse().expect("a fingerprint"))
}

/// What a client receives when no certificate is for it.
pub const DEFAULT: &str = "the default certificate";

/// Which certificate a client received.
pub fn label(der: &CertificateDer<'_>) -> &'static str {
    match KNOWN.iter().position(|(known, _)| known == der) {
        Some(leaf) if leaf < LEAVES.len() => LEAVES[leaf].label,
        Some(_) => "the issuer",
        None => DEFAULT,
    }
}

/// What an order carries. Without names or a date, those of the certificate
/// count.
#[derive(Clone)]
pub struct Offer {
    /// Its place in [`LEAVES`].
    pub leaf: usize,
    pub names: Vec<String>,
    pub expired_at: Option<i64>,
    /// It brings its issuer along.
    pub chain: bool,
}

impl Offer {
    pub fn draw(rng: &mut Rng) -> Self {
        let leaf = rng.index(LEAVES.len()).expect("not empty");
        let names = match rng.below(4) {
            0 | 1 => Vec::new(),
            2 => split(LEAVES[leaf].names),
            _ => (0..=rng.below(3)).map(|_| Self::draw_name(rng)).collect(),
        };
        let expired_at = match rng.below(4) {
            0 | 1 => None,
            2 => Some(LEAVES[leaf].expires),
            _ => rng.pick(&[-1, Y2035, Y2036, Y2036 + 1]).copied(),
        };
        Offer {
            leaf,
            names,
            expired_at,
            chain: rng.chance(1, 4),
        }
    }

    /// What an order brings, or what a state holds: a `certificate`, and the date that was given
    /// with it.
    pub fn of(certificate: &CertificateAndKey, expired_at: Option<i64>) -> Self {
        let fingerprint = certificate.fingerprint().expect("a certificate");
        Offer {
            leaf: leaf_of(&fingerprint),
            names: certificate.names.clone(),
            expired_at,
            chain: !certificate.certificate_chain.is_empty(),
        }
    }

    fn draw_name(rng: &mut Rng) -> String {
        let name = rng.pick(&NAMES).expect("not empty");
        if rng.chance(1, 4) {
            name.to_ascii_uppercase()
        } else {
            name.to_string()
        }
    }

    fn payload(&self) -> CertificateAndKey {
        let leaf = &LEAVES[self.leaf];
        CertificateAndKey {
            certificate: leaf.certificate.to_owned(),
            certificate_chain: self.chain.then(|| ISSUER.to_owned()).into_iter().collect(),
            key: leaf.key.to_owned(),
            versions: Vec::new(),
            names: self.names.clone(),
        }
    }

    /// The order that adds it to the listener at `address`.
    pub fn add(&self, address: SocketAddress) -> AddCertificate {
        AddCertificate {
            address,
            certificate: self.payload(),
            expired_at: self.expired_at,
        }
    }

    /// The order that has it take the place of `old`, one of [`LEAVES`].
    pub fn replace(&self, address: SocketAddress, old: usize) -> ReplaceCertificate {
        ReplaceCertificate {
            address,
            new_certificate: self.payload(),
            old_fingerprint: fingerprint(old),
            new_expired_at: self.expired_at,
        }
    }
}

impl fmt::Debug for Offer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", LEAVES[self.leaf].label)?;
        if !self.names.is_empty() {
            write!(f, " for {:?}", self.names)?;
        }
        if let Some(date) = self.expired_at {
            write!(f, " until {date}")?;
        }
        f.write_str(if self.chain { " and its issuer" } else { "" })
    }
}

fn split(names: &str) -> Vec<String> {
    names.split(' ').map(ToOwned::to_owned).collect()
}

/// A certificate in place.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    pub leaf: usize,
    pub label: &'static str,
    names: Vec<String>,
    pub expires: i64,
    pub chain: bool,
}

impl From<&Offer> for Held {
    fn from(offer: &Offer) -> Self {
        let leaf = &LEAVES[offer.leaf];
        Held {
            leaf: offer.leaf,
            label: leaf.label,
            names: if offer.names.is_empty() {
                split(leaf.names)
            } else {
                offer.names.clone()
            },
            expires: offer.expired_at.unwrap_or(leaf.expires),
            chain: offer.chain,
        }
    }
}

impl Held {
    /// The names as DNS compares them.
    pub fn names(&self) -> Vec<String> {
        self.names.iter().map(|n| n.to_ascii_lowercase()).collect()
    }

    /// The same certificate again, spelled another way when there is one.
    pub fn again(&self, rng: &mut Rng) -> Offer {
        let leaf = &LEAVES[self.leaf];
        let own_names = self.names == split(leaf.names);
        let own_date = self.expires == leaf.expires;
        Offer {
            leaf: self.leaf,
            names: if own_names && rng.chance(1, 2) {
                Vec::new()
            } else {
                self.names.clone()
            },
            expired_at: (!own_date || rng.chance(1, 2)).then_some(self.expires),
            chain: self.chain,
        }
    }
}

/// The rule: the certificates in place, in the order they were stored.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Present(pub Vec<Held>);

impl Present {
    /// Those that `state` holds for the listener at `address`, in its order.
    pub fn recorded(state: &ConfigState, address: SocketAddr) -> Self {
        let entries = state.ordered_certificate_entries(address).into_iter();
        let held = entries.map(|(_, certificate, given)| {
            let offer = Offer::of(certificate, given.expired_at);
            Held::from(&offer)
        });
        Present(held.collect())
    }

    pub fn carrying(&self, name: &str) -> impl Iterator<Item = &Held> {
        let carries = move |held: &&Held| held.names().iter().any(|carried| carried == name);
        self.0.iter().filter(carries)
    }

    /// Of those that expire together, `max_by_key` returns the last.
    pub fn latest(&self, name: &str) -> Option<&Held> {
        self.carrying(name).max_by_key(|held| held.expires)
    }

    /// The wildcard that covers `host`, which is in lower case.
    pub fn wildcard(&self, host: &str) -> Option<&Held> {
        let (_, parent) = host.split_once('.')?;
        self.latest(&format!("*.{parent}"))
    }

    /// The one that a client receives when it asks for `host`.
    pub fn serves(&self, host: &str) -> Option<&Held> {
        self.latest(host).or_else(|| self.wildcard(host))
    }

    pub fn holds(&self, leaf: usize) -> Option<&Held> {
        self.0.iter().find(|held| held.leaf == leaf)
    }

    /// Whether `held` leaves one of its names to another one that expires at
    /// the same time, only because that one was stored later.
    pub fn loses(&self, held: &Held) -> bool {
        held.names().iter().any(|name| {
            self.latest(name)
                .is_some_and(|winner| winner.leaf != held.leaf && winner.expires == held.expires)
        })
    }

    pub fn remove(&mut self, leaf: usize) {
        self.0.retain(|held| held.leaf != leaf);
    }

    pub fn replace(&mut self, old: usize, new: Held) {
        let leaf = new.leaf;
        if self.holds(leaf) != Some(&new) {
            self.remove(leaf);
            self.0.push(new);
        }
        if old != leaf {
            self.remove(old);
        }
    }
}
