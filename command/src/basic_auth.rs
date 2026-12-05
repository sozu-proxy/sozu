//! HTTP Basic-auth credential entries, as stored in `Cluster.authorized_hashes`.
//!
//! Two entry forms are accepted:
//!
//! * **legacy**: `<user>:<hex(sha256(password))>`. The digest is unsalted, so
//!   identical passwords share one value and a precomputed table cracks it;
//! * **salted**: `<user>:$hmac-sha256$<hex(salt)>$<hex(mac)>`, where the salt
//!   is [`SALT_LEN`](crate::basic_auth::SALT_LEN) random bytes and
//!   `mac = HMAC-SHA256(key = salt, message = sha256(password))`.
//!
//! The salted form carries its own salt, so a saved state, a hot-upgrade
//! handover and every `AddCluster` replay keep it without a protocol change.
//! The main process salts every legacy entry before it reaches its state and
//! the workers ([`salt_authorized_hashes`](crate::basic_auth::salt_authorized_hashes)): it reuses the salt of the entry
//! the state already holds when that entry verifies the same password, and
//! draws a new one otherwise. Workers verify both forms and never draw a salt,
//! because the salt has to be the same in the main and in every worker for
//! their state hashes to agree.
//!
//! The salt defeats precomputation and shared hashes; it does not slow a
//! brute force of a weak password. A slow KDF is deliberately not used: it
//! would run on every unauthenticated request inside a single-threaded worker.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Prefix of the salted form, right after the `<user>:` part.
pub const SALTED_SCHEME: &str = "$hmac-sha256$";

/// Length of a salt, in bytes.
pub const SALT_LEN: usize = 16;

/// `SHA-256(password)`, the value both entry forms are derived from.
pub type PasswordDigest = [u8; 32];

/// One parsed `authorized_hashes` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizedHash<'a> {
    /// `<user>:<hex(sha256(password))>`
    Legacy {
        username: &'a str,
        digest: PasswordDigest,
    },
    /// `<user>:$hmac-sha256$<hex(salt)>$<hex(mac)>`
    Salted {
        username: &'a str,
        salt: [u8; SALT_LEN],
        mac: [u8; 32],
    },
}

impl<'a> AuthorizedHash<'a> {
    pub fn username(&self) -> &'a str {
        match self {
            AuthorizedHash::Legacy { username, .. } | AuthorizedHash::Salted { username, .. } => {
                username
            }
        }
    }
}

/// Decode exactly `N` bytes from lowercase hex. Uppercase is refused so an
/// entry has a single spelling, the one [`salted_entry`] produces.
fn decode_lower_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut out = [0u8; N];
    hex::decode_to_slice(hex, &mut out).ok()?;
    Some(out)
}

/// Parse an entry. Returns `None` for anything that is neither form: no `:`,
/// or a malformed digest, salt or MAC. The username is everything before the
/// first `:`, as RFC 7617 splits the decoded credentials, and is otherwise
/// not restricted — not even to be non-empty, since RFC 7617 allows an empty
/// user-id: the worker always accepted any username a configuration file
/// names.
pub fn parse_authorized_hash(entry: &str) -> Option<AuthorizedHash<'_>> {
    let (username, rest) = entry.split_once(':')?;
    if let Some(salted) = rest.strip_prefix(SALTED_SCHEME) {
        let (salt, mac) = salted.split_once('$')?;
        return Some(AuthorizedHash::Salted {
            username,
            salt: decode_lower_hex(salt)?,
            mac: decode_lower_hex(mac)?,
        });
    }
    Some(AuthorizedHash::Legacy {
        username,
        digest: decode_lower_hex(rest)?,
    })
}

/// `SHA-256(password)`.
pub fn password_digest(password: &[u8]) -> PasswordDigest {
    Sha256::digest(password).into()
}

/// `HMAC-SHA256(key = salt, message = digest)`.
pub fn salted_mac(salt: &[u8; SALT_LEN], digest: &PasswordDigest) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(salt).expect("HMAC accepts a key of any length");
    mac.update(digest);
    mac.finalize().into_bytes().into()
}

/// Render the salted entry of `username` for a password digest.
pub fn salted_entry(username: &str, salt: &[u8; SALT_LEN], digest: &PasswordDigest) -> String {
    format!(
        "{username}:{SALTED_SCHEME}{}${}",
        hex::encode(salt),
        hex::encode(salted_mac(salt, digest))
    )
}

/// Render the legacy entry of `username` for a password digest.
pub fn legacy_entry(username: &str, digest: &PasswordDigest) -> String {
    format!("{username}:{}", hex::encode(digest))
}

/// Draw a fresh salt from the operating system.
pub fn generate_salt() -> Result<[u8; SALT_LEN], getrandom::Error> {
    let mut salt = [0u8; SALT_LEN];
    getrandom::fill(&mut salt)?;
    Ok(salt)
}

/// The salted entry of `username` for `password`, under a fresh salt. Backs
/// `sozu config hash-password`.
pub fn hash_password(username: &str, password: &[u8]) -> Result<String, getrandom::Error> {
    Ok(salted_entry(
        username,
        &generate_salt()?,
        &password_digest(password),
    ))
}

/// Turn every legacy entry of `incoming` into a salted one.
///
/// The salt comes from `current`, the entries the state already holds for the
/// same cluster, when one of them is the salted entry of the same username
/// and password: a reload or a replay of an unchanged configuration then
/// yields the very entry the state holds, and the cluster stays identical.
/// Otherwise a fresh salt is drawn. Salted and unparseable entries are kept
/// as they are; an unparseable entry matches no request.
///
/// Only the main process may call this: a worker drawing its own salt would
/// hold a state the main's hash does not match.
pub fn salt_authorized_hashes(
    incoming: &mut [String],
    current: &[String],
) -> Result<(), getrandom::Error> {
    for entry in incoming.iter_mut() {
        let Some(AuthorizedHash::Legacy { username, digest }) = parse_authorized_hash(entry) else {
            continue;
        };
        let reused = current.iter().find(|existing| {
            matches!(
                parse_authorized_hash(existing),
                Some(AuthorizedHash::Salted { username: existing_user, salt, mac })
                    if existing_user == username && salted_mac(&salt, &digest) == mac
            )
        });
        let salted = match reused {
            Some(existing) => existing.to_owned(),
            None => salted_entry(username, &generate_salt()?, &digest),
        };
        debug_assert!(
            matches!(
                parse_authorized_hash(&salted),
                Some(AuthorizedHash::Salted { username: u, .. }) if u == username
            ),
            "a salted entry keeps its username and parses back as salted"
        );
        *entry = salted;
    }
    debug_assert!(
        incoming.iter().all(|entry| !matches!(
            parse_authorized_hash(entry),
            Some(AuthorizedHash::Legacy { .. })
        )),
        "no legacy entry survives salting"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `printf 'secret' | sha256sum`
    const SECRET_SHA256_HEX: &str =
        "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b";

    const SALT: [u8; SALT_LEN] = *b"0123456789abcdef";

    #[test]
    fn password_digest_matches_sha256sum() {
        assert_eq!(hex::encode(password_digest(b"secret")), SECRET_SHA256_HEX);
    }

    /// Pinned against an independent implementation:
    /// `printf secret | openssl dgst -sha256 -binary | openssl dgst -sha256
    /// -mac HMAC -macopt hexkey:30313233343536373839616263646566`.
    #[test]
    fn salted_entry_is_pinned() {
        let entry = salted_entry("admin", &SALT, &password_digest(b"secret"));
        assert_eq!(
            entry,
            "admin:$hmac-sha256$30313233343536373839616263646566$\
             5945231bef724058f9df21601ffaa010c173a273ea6801e43efc711dac850b82"
        );
    }

    #[test]
    fn parse_accepts_both_forms() {
        let legacy = format!("admin:{SECRET_SHA256_HEX}");
        assert_eq!(
            parse_authorized_hash(&legacy),
            Some(AuthorizedHash::Legacy {
                username: "admin",
                digest: password_digest(b"secret"),
            })
        );
        let salted = salted_entry("admin", &SALT, &password_digest(b"secret"));
        assert_eq!(
            parse_authorized_hash(&salted),
            Some(AuthorizedHash::Salted {
                username: "admin",
                salt: SALT,
                mac: salted_mac(&SALT, &password_digest(b"secret")),
            })
        );
    }

    #[test]
    fn parse_keeps_any_username() {
        let entry = format!("john.doe@example:{SECRET_SHA256_HEX}");
        assert_eq!(
            parse_authorized_hash(&entry).map(|parsed| parsed.username()),
            Some("john.doe@example")
        );
        let empty = format!(":{SECRET_SHA256_HEX}");
        assert_eq!(
            parse_authorized_hash(&empty).map(|parsed| parsed.username()),
            Some("")
        );
    }

    #[test]
    fn parse_refuses_malformed_entries() {
        for entry in [
            "admin",
            &format!("admin:{}", SECRET_SHA256_HEX.to_uppercase()),
            "admin:deadbeef",
            "admin:$hmac-sha256$3031$00",
            "admin:$hmac-sha256$30313233343536373839616263646566",
            &format!("admin:$sha512$30313233343536373839616263646566${SECRET_SHA256_HEX}"),
        ] {
            assert_eq!(parse_authorized_hash(entry), None, "{entry:?}");
        }
    }

    #[test]
    fn salting_draws_a_salt_when_the_state_has_none() {
        let mut incoming = vec![format!("admin:{SECRET_SHA256_HEX}")];
        salt_authorized_hashes(&mut incoming, &[]).unwrap();
        let Some(AuthorizedHash::Salted {
            username,
            salt,
            mac,
        }) = parse_authorized_hash(&incoming[0])
        else {
            panic!("expected a salted entry, got {:?}", incoming[0]);
        };
        assert_eq!(username, "admin");
        assert_eq!(mac, salted_mac(&salt, &password_digest(b"secret")));
    }

    #[test]
    fn salting_reuses_the_salt_the_state_holds() {
        let current = vec![salted_entry("admin", &SALT, &password_digest(b"secret"))];
        let mut incoming = vec![format!("admin:{SECRET_SHA256_HEX}")];
        salt_authorized_hashes(&mut incoming, &current).unwrap();
        assert_eq!(incoming, current);
        // Idempotent: salting the result again changes nothing.
        salt_authorized_hashes(&mut incoming, &current).unwrap();
        assert_eq!(incoming, current);
    }

    #[test]
    fn salting_does_not_reuse_another_user_or_password() {
        let current = vec![
            salted_entry("other", &SALT, &password_digest(b"secret")),
            salted_entry("admin", &SALT, &password_digest(b"changed")),
        ];
        let mut incoming = vec![format!("admin:{SECRET_SHA256_HEX}")];
        salt_authorized_hashes(&mut incoming, &current).unwrap();
        assert!(!current.contains(&incoming[0]));
        assert!(matches!(
            parse_authorized_hash(&incoming[0]),
            Some(AuthorizedHash::Salted { username: "admin", salt, .. }) if salt != SALT
        ));
    }

    #[test]
    fn salting_keeps_salted_and_unparseable_entries() {
        let salted = salted_entry("admin", &SALT, &password_digest(b"secret"));
        let mut incoming = vec![salted.to_owned(), "garbage".to_owned()];
        salt_authorized_hashes(&mut incoming, &[]).unwrap();
        assert_eq!(incoming, vec![salted, "garbage".to_owned()]);
    }

    #[test]
    fn hash_password_round_trips() {
        let entry = hash_password("admin", b"secret").unwrap();
        let Some(AuthorizedHash::Salted { salt, mac, .. }) = parse_authorized_hash(&entry) else {
            panic!("expected a salted entry, got {entry:?}");
        };
        assert_eq!(mac, salted_mac(&salt, &password_digest(b"secret")));
        // Two calls draw two salts.
        assert_ne!(entry, hash_password("admin", b"secret").unwrap());
    }
}
