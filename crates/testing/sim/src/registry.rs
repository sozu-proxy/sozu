//! The seeds that failed once, in `seeds/known-failing.toml`.

use std::fmt;

use serde::{Deserialize, Deserializer, de::Error};

use crate::parse_u64;

/// One `[[seed]]` of the registry. The file says what each field is for.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownSeed {
    pub harness: String,
    #[serde(deserialize_with = "seed")]
    pub seed: u64,
    pub steps: usize,
    pub moonpool: String,
    pub commit: String,
    pub issue: String,
    pub note: String,
}

impl fmt::Display for KnownSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:#x} of {} steps, failed on {} with moonpool {}: {} ({})",
            self.seed, self.steps, self.commit, self.moonpool, self.note, self.issue
        )
    }
}

const REGISTRY: &str = include_str!("../seeds/known-failing.toml");

/// The registered seeds of `harness`.
pub(crate) fn known_failing(harness: &str) -> Vec<KnownSeed> {
    let mut known = registry(REGISTRY).expect("seeds/known-failing.toml is not a valid registry");
    known.retain(|known| known.harness == harness);
    known
}

fn registry(text: &str) -> Result<Vec<KnownSeed>, toml::de::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Registry {
        #[serde(default)]
        seed: Vec<KnownSeed>,
    }
    toml::from_str(text).map(|registry: Registry| registry.seed)
}

/// A seed is a string, because a TOML integer stops at `i64::MAX`.
fn seed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_u64(&text).ok_or_else(|| D::Error::custom(format!("{text:?} is not a seed")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: &str = r##"
        [[seed]]
        harness = "udp_simulation"
        seed = "0xffffffffffffffff"
        steps = 3000
        moonpool = "0.9.0"
        commit = "0123abc"
        issue = "https://github.com/sozu-proxy/sozu/issues/1"
        note = "an example"
    "##;

    #[test]
    fn every_registered_seed_names_a_harness() {
        let harnesses = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        for known in registry(REGISTRY).expect("a valid registry") {
            let harness = harnesses.join(format!("{}.rs", known.harness));
            assert!(harness.is_file(), "nothing would ever run {known:?}");
        }
    }

    #[test]
    fn a_seed_is_decimal_or_hexadecimal_and_may_exceed_a_toml_integer() {
        let seed = |entry: &str| registry(entry).expect("a valid entry")[0].seed;
        assert_eq!(seed(ENTRY), u64::MAX);
        assert_eq!(seed(&ENTRY.replace("0xffffffffffffffff", "42")), 42);
    }

    #[test]
    fn a_mistyped_entry_is_refused() {
        for (right, wrong) in [
            ("0xffffffffffffffff", "0xseed"),
            ("commit =", "comit ="),
            ("[[seed]]", "[[seeds]]"),
        ] {
            let entry = ENTRY.replace(right, wrong);
            assert_ne!(entry, ENTRY);
            assert!(registry(&entry).is_err(), "{wrong} was accepted");
        }
    }
}
