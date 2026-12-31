//! HTTP Basic authentication helpers shared by the H1 and H2 mux paths.
//!
//! Each cluster's `authorized_hashes` holds entries in one of the two forms
//! of [`sozu_command_lib::basic_auth`]: the salted
//! `username:$hmac-sha256$<hex(salt)>$<hex(mac)>`, which the main process
//! writes, or the legacy unsalted `username:hex(sha256(password))`, still
//! accepted so a worker keeps serving a state an older main produced. On
//! every request that traverses a frontend with `required_auth = true`, the
//! mux extracts the `Authorization: Basic <token>` header from the front
//! kawa, decodes the base64 token, splits on the first `:` into
//! `<user>:<password>` and hashes the password with SHA-256 once. For each
//! entry it then rebuilds the candidate in that entry's own form — under the
//! entry's salt for a salted one — and compares it with
//! [`subtle::ConstantTimeEq`] over a full pass, never short-circuiting, so
//! the time spent validating a credential does not leak which slot matched
//! (or whether any did at all). A worker never draws a salt.
//!
//! The extractor is intentionally permissive (`Option`-returning) — any
//! malformed input is reported as "no credential", and the caller emits
//! the standard 401 response. We never panic on hostile input.

use base64::{Engine, engine::general_purpose::STANDARD};
use kawa::field::compare_no_case;
use sozu_command_lib::basic_auth::{
    AuthorizedHash, PasswordDigest, legacy_entry, parse_authorized_hash, password_digest,
    salted_entry,
};
use subtle::ConstantTimeEq;

use super::GenericHttpStream;

/// Built-in default for the maximum length, in bytes, of a base64-decoded
/// `Authorization: Basic` payload. RFC 7617 does not impose a limit, but
/// credentials longer than 4 KiB are pathological for HTTP Basic.
/// Operators can override via `basic_auth_max_credential_bytes` in the
/// main TOML config; the override is committed once at worker boot via
/// [`set_max_decoded_credential_bytes`].
const DEFAULT_MAX_DECODED_CREDENTIAL_BYTES: usize = 4096;

/// Process-wide override for [`DEFAULT_MAX_DECODED_CREDENTIAL_BYTES`].
/// Set once on each worker at startup from
/// [`sozu_command::proto::command::ServerConfig::basic_auth_max_credential_bytes`]
/// via [`set_max_decoded_credential_bytes`]. Reading uses a relaxed
/// `OnceLock::get` so the auth fast path stays branch-and-load with no
/// atomic hand-off. Set-once semantics are sufficient because the cap is
/// a global hardening knob — it never changes after boot.
static MAX_DECODED_CREDENTIAL_BYTES_OVERRIDE: std::sync::OnceLock<usize> =
    std::sync::OnceLock::new();

/// Install the operator-configured cap. Called from
/// `lib::server::Server::try_new_from_config` exactly once per worker
/// process. Subsequent calls are no-ops (the `OnceLock` rejects the
/// second `set`); the first wins. A `0` value is treated as "use the
/// built-in default" so an operator config that explicitly sets `0` does
/// not disable Basic-auth length-bound protection by accident.
pub fn set_max_decoded_credential_bytes(cap: usize) {
    if cap == 0 {
        return;
    }
    let _ = MAX_DECODED_CREDENTIAL_BYTES_OVERRIDE.set(cap);
}

/// Resolve the active cap: operator override when present, otherwise the
/// built-in [`DEFAULT_MAX_DECODED_CREDENTIAL_BYTES`].
fn max_decoded_credential_bytes() -> usize {
    MAX_DECODED_CREDENTIAL_BYTES_OVERRIDE
        .get()
        .copied()
        .unwrap_or(DEFAULT_MAX_DECODED_CREDENTIAL_BYTES)
}

/// Find the first `Authorization` header value in the front kawa.
///
/// Returns the raw bytes of the header value. Header names are matched
/// case-insensitively per RFC 9110 §5.1. Returns `None` when no such header
/// is present, elided ones included.
pub fn extract_authorization_header(kawa: &GenericHttpStream) -> Option<Vec<u8>> {
    kawa.header(b"authorization").map(ToOwned::to_owned)
}

/// Decode a `Basic <token>` value into its username and the SHA-256 of its
/// password, the inputs [`check_authorized_hashes`] derives every candidate
/// from. Returns `None` for any malformed input — wrong scheme, non-base64
/// token, missing `:`, non-UTF-8 username, or oversized payload.
pub fn decode_basic_credentials(value: &[u8]) -> Option<(String, PasswordDigest)> {
    // Trim leading SP only. RFC 7235 §2.1 / RFC 9110 §11.4 define the
    // header value's grammar as `auth-scheme [ 1*SP token68 ]`, so HTAB
    // is not permitted between the value start and the scheme. Some
    // clients still emit a leading SP run before the scheme; that's
    // tolerated here because the OWS preceding the field-value is
    // already stripped by the parser.
    let mut rest = value;
    while let Some((&b' ', tail)) = rest.split_first() {
        rest = tail;
    }

    // RFC 7617 § 2 mandates ASCII-case-insensitive `Basic` scheme prefix.
    let scheme_len = b"Basic".len();
    if rest.len() < scheme_len || !compare_no_case(&rest[..scheme_len], b"basic") {
        return None;
    }
    rest = &rest[scheme_len..];

    // RFC 7235 §2.1: scheme and token68 are separated by `1*SP`.
    // Reject HTAB and reject zero spaces (the scheme-token boundary must
    // exist). Multiple leading spaces are tolerated for compatibility
    // with clients that emit `Basic  abc==`.
    let mut saw_space = false;
    while let Some((&b' ', tail)) = rest.split_first() {
        rest = tail;
        saw_space = true;
    }
    if !saw_space || rest.is_empty() {
        return None;
    }

    // ── Pre-decode length cap ──
    //
    // base64 expands 3 bytes → 4 characters. The post-decode length check
    // below would still allocate the full decoded payload before the
    // rejection runs, so a peer can force a per-attempt allocation up to
    // the request-buffer cap on every failed Basic-auth probe.
    // `basic_auth_max_credential_bytes` is meant as a per-request memory
    // bound; cap the *encoded* size first so `STANDARD.decode` never sees
    // a payload bigger than the bound it implies. The `+ 4` slack covers
    // up to two `=` padding characters plus rounding.
    let max_decoded = max_decoded_credential_bytes();
    let max_encoded = max_decoded.saturating_mul(4).saturating_add(2) / 3 + 4;
    if rest.len() > max_encoded {
        return None;
    }

    let decoded = STANDARD.decode(rest).ok()?;
    if decoded.len() > max_decoded {
        return None;
    }

    let colon = decoded.iter().position(|&b| b == b':')?;
    let username = std::str::from_utf8(&decoded[..colon]).ok()?;
    let password = &decoded[colon + 1..];

    Some((username.to_owned(), password_digest(password)))
}

/// Maximum byte length of a credential entry we are willing to compare in
/// constant time. The salted form is the username plus a 111-byte tail and
/// the legacy one the username plus 65 bytes. The envelope was 256 when
/// only the legacy form existed, which admitted usernames up to 191 bytes;
/// the main process now salts every legacy entry, so the envelope grows to
/// 320 to keep admitting every username it admitted before (up to 209
/// bytes salted), while the per-compare stack buffer stays small.
const AUTH_COMPARE_PAD_LEN: usize = 320;

/// Pad `input` into a fixed-length envelope so [`subtle::ConstantTimeEq`]
/// runs its full byte-loop regardless of whether the candidate and the
/// stored hash differ in length. The trailing 8 bytes encode the input's
/// actual length as little-endian `u64` so two inputs that share a prefix
/// but differ in total length cannot collide post-padding.
fn pad_for_constant_time_compare(input: &[u8]) -> [u8; AUTH_COMPARE_PAD_LEN + 8] {
    let mut buf = [0u8; AUTH_COMPARE_PAD_LEN + 8];
    let n = input.len().min(AUTH_COMPARE_PAD_LEN);
    buf[..n].copy_from_slice(&input[..n]);
    buf[AUTH_COMPARE_PAD_LEN..].copy_from_slice(&(input.len() as u64).to_le_bytes());
    buf
}

/// Compare the credential of `username` and `digest` against every entry in
/// `authorized_hashes` using constant-time equality. Returns `true` if any
/// entry matches.
///
/// For each entry the candidate is rendered in that entry's form: the legacy
/// `username:hex(digest)`, or the salted entry of `username` under the
/// entry's own salt. An entry that parses as neither form matches nothing.
///
/// Both sides are padded to a fixed `AUTH_COMPARE_PAD_LEN` envelope plus
/// a length suffix before [`subtle::ConstantTimeEq`] runs, so:
///   * the per-entry compare loop iterates the full padded length even
///     when the candidate and the stored hash differ in length (subtle's
///     slice `ct_eq` short-circuits on length mismatch — the padding here
///     defeats that leak);
///   * the outer loop iterates the entire slice on every call regardless
///     of where (or whether) a match is found, so the time spent
///     validating a credential does not vary with the position of the
///     matching entry.
///
/// This defeats timing side-channel attacks that would otherwise leak
/// the size of the realm, the length of the matching username, or the
/// index of the matching credential.
///
/// ── Length-bound prelude ──
///
/// `pad_for_constant_time_compare` silently truncates inputs longer than
/// `AUTH_COMPARE_PAD_LEN`. Two credentials that share their first
/// `AUTH_COMPARE_PAD_LEN` bytes — for example, the same long username with different password
/// digests — would produce identical padded buffers (and identical length
/// suffixes if the inputs share a length), letting a bogus password
/// authenticate as the long-username slot. The per-entry guard in the loop
/// below skips any candidate or entry that would be truncated before the
/// compare runs, so the constant-time compare only ever sees values we can
/// encode without loss. Operator config should never produce such an
/// entry, but we refuse to silently truncate one if it slips through.
pub fn check_authorized_hashes(
    username: &str,
    digest: &PasswordDigest,
    authorized_hashes: &[String],
) -> bool {
    // No candidate of a username this long fits the envelope, whatever the
    // entry: refuse before rendering one per entry. The bound depends on the
    // username length only, never on the password.
    if username.len() + 1 + 64 > AUTH_COMPARE_PAD_LEN {
        return false;
    }
    let mut matched = subtle::Choice::from(0u8);
    for hash in authorized_hashes {
        let candidate = match parse_authorized_hash(hash) {
            Some(AuthorizedHash::Legacy { .. }) => legacy_entry(username, digest),
            Some(AuthorizedHash::Salted { salt, .. }) => salted_entry(username, &salt, digest),
            None => continue,
        };
        if candidate.len() > AUTH_COMPARE_PAD_LEN || hash.len() > AUTH_COMPARE_PAD_LEN {
            continue;
        }
        let candidate_padded = pad_for_constant_time_compare(candidate.as_bytes());
        let entry_padded = pad_for_constant_time_compare(hash.as_bytes());
        // Both buffers are exactly `AUTH_COMPARE_PAD_LEN + 8` bytes, so
        // subtle's slice `ct_eq` runs the full byte-loop instead of
        // bailing on length. `BitOr` over `Choice` likewise does not
        // branch.
        matched |= candidate_padded.as_slice().ct_eq(entry_padded.as_slice());
    }
    bool::from(matched)
}

/// Convenience: pull `Authorization` from the kawa, canonicalise, and
/// compare in constant time against the authorized list.
pub fn check_basic(kawa: &GenericHttpStream, authorized_hashes: &[String]) -> bool {
    if authorized_hashes.is_empty() {
        return false;
    }
    let Some(header_value) = extract_authorization_header(kawa) else {
        return false;
    };
    let Some((username, digest)) = decode_basic_credentials(&header_value) else {
        return false;
    };
    check_authorized_hashes(&username, &digest, authorized_hashes)
}

#[cfg(test)]
mod tests {
    use sozu_command_lib::basic_auth::{SALT_LEN, salted_entry};

    use super::*;

    /// SHA-256 of the literal byte string `"secret"`, lowercase hex.
    /// Computed once and pinned here so the unit tests don't have to
    /// re-derive it on every run.
    const SECRET_SHA256_HEX: &str =
        "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b";

    const SALT: [u8; SALT_LEN] = *b"0123456789abcdef";

    /// Fixed byte length of the salted tail, `:$hmac-sha256$<32 hex>$<64 hex>`.
    const SALTED_TAIL_LEN: usize = 1 + 13 + 32 + 1 + 64;

    fn digest(password: &str) -> PasswordDigest {
        password_digest(password.as_bytes())
    }

    fn salted(username: &str, password: &str) -> String {
        salted_entry(username, &SALT, &digest(password))
    }

    /// Credentials are read from the head alone. `Authorization` is among the
    /// trailer fields `HttpContext::filter_request_trailers`
    /// (`crates/proto/src/protocol/kawa_h1/editor.rs`) elides, which the parser
    /// callbacks of this test leave in place: the lookup does not rely on it.
    #[test]
    fn a_trailer_field_is_no_credential() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = GenericHttpStream::new(
            kawa::Kind::Request,
            kawa::Buffer::new(pool.checkout().expect("the pool must hand out a buffer")),
        );
        let request = b"POST / HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n\
            1\r\na\r\n0\r\nAuthorization: Basic YWRtaW46c2VjcmV0\r\n\r\n";
        kawa.storage.space()[..request.len()].copy_from_slice(request);
        kawa.storage.fill(request.len());
        kawa::h1::parse(&mut kawa, &mut kawa::h1::NoCallbacks);
        assert!(kawa.is_terminated(), "premise: the trailers are there too");
        assert_eq!(extract_authorization_header(&kawa), None);
    }

    #[test]
    fn decode_round_trips_admin_secret() {
        // base64("admin:secret") = "YWRtaW46c2VjcmV0"
        let (username, digest) = decode_basic_credentials(b"Basic YWRtaW46c2VjcmV0")
            .expect("well-formed credential should decode");
        assert_eq!(username, "admin");
        assert_eq!(hex::encode(digest), SECRET_SHA256_HEX);
    }

    #[test]
    fn decode_is_case_insensitive_on_scheme() {
        let (username, digest) = decode_basic_credentials(b"basic YWRtaW46c2VjcmV0")
            .expect("lowercase scheme should still decode");
        assert_eq!(username, "admin");
        assert_eq!(hex::encode(digest), SECRET_SHA256_HEX);
    }

    #[test]
    fn decode_rejects_non_basic_scheme() {
        assert!(decode_basic_credentials(b"Bearer token").is_none());
    }

    #[test]
    fn decode_rejects_garbage_base64() {
        assert!(decode_basic_credentials(b"Basic !!not-base64!!").is_none());
    }

    #[test]
    fn decode_rejects_missing_colon() {
        // base64("admin") = "YWRtaW4="
        assert!(decode_basic_credentials(b"Basic YWRtaW4=").is_none());
    }

    #[test]
    fn decode_rejects_oversized_payload() {
        // 5 KB+ base64 payload — well above the active cap.
        let payload = "a".repeat(max_decoded_credential_bytes() * 2);
        let token = STANDARD.encode(format!("{payload}:pwd"));
        let header = format!("Basic {token}");
        assert!(decode_basic_credentials(header.as_bytes()).is_none());
    }

    /// The post-decode length check used to let `STANDARD.decode` allocate
    /// the full payload before rejection, so an attacker could force a
    /// per-attempt allocation up to the request-buffer cap on every
    /// failed Basic-auth probe. The pre-decode length cap rejects an
    /// oversized encoded payload before any allocation.
    ///
    /// We don't measure the allocator directly here; instead we pass an
    /// encoded payload that is *much* larger than `max_decoded * 4 / 3`
    /// and assert `None`. Combined with the source code's pre-decode
    /// guard, that's enough to pin the contract.
    #[test]
    fn decode_rejects_oversized_encoded_payload_before_decode() {
        // 16× the maximum encoded budget. Without the pre-decode cap,
        // base64::STANDARD::decode would allocate ~12× max_decoded bytes
        // before the post-decode rejection ran.
        let oversize = "A".repeat(max_decoded_credential_bytes() * 16);
        let header = format!("Basic {oversize}");
        assert!(decode_basic_credentials(header.as_bytes()).is_none());
    }

    /// Calling `set_max_decoded_credential_bytes(0)` is a no-op so an
    /// operator config that explicitly zeroes the field cannot disable
    /// the hardening cap by accident — the default 4096 stays in force.
    #[test]
    fn set_max_decoded_credential_bytes_zero_is_noop() {
        let before = max_decoded_credential_bytes();
        set_max_decoded_credential_bytes(0);
        assert_eq!(max_decoded_credential_bytes(), before);
    }

    #[test]
    fn check_authorized_hashes_full_pass_match() {
        let other = "user:0000000000000000000000000000000000000000000000000000000000000000";
        let list = [other.to_owned(), format!("admin:{SECRET_SHA256_HEX}")];
        assert!(check_authorized_hashes("admin", &digest("secret"), &list));
    }

    #[test]
    fn check_authorized_hashes_rejects_wrong_password() {
        let list = [format!("admin:{SECRET_SHA256_HEX}")];
        assert!(!check_authorized_hashes("admin", &digest("wrong"), &list));
    }

    /// The salted entry the main process stores authenticates the password
    /// it was derived from, and only that password and that username.
    #[test]
    fn check_authorized_hashes_accepts_a_salted_entry() {
        let list = [salted("admin", "secret")];
        assert!(check_authorized_hashes("admin", &digest("secret"), &list));
        assert!(!check_authorized_hashes("admin", &digest("wrong"), &list));
        assert!(!check_authorized_hashes("other", &digest("secret"), &list));
    }

    /// A salted entry is not the legacy digest under another name: the
    /// unsalted `sha256(password)` must not be accepted in its place, which
    /// it would be if the worker compared digests rather than entries.
    #[test]
    fn check_authorized_hashes_salt_changes_the_stored_value() {
        let entry = salted("admin", "secret");
        assert!(!entry.contains(SECRET_SHA256_HEX));
        let other_salt = salted_entry("admin", b"fedcba9876543210", &digest("secret"));
        assert_ne!(
            entry, other_salt,
            "identical passwords no longer share a hash"
        );
        // Both still authenticate the same password.
        assert!(check_authorized_hashes(
            "admin",
            &digest("secret"),
            &[entry, other_salt]
        ));
    }

    #[test]
    fn check_authorized_hashes_mixed_list() {
        let list = [
            format!("legacy:{SECRET_SHA256_HEX}"),
            salted("modern", "secret"),
        ];
        assert!(check_authorized_hashes("legacy", &digest("secret"), &list));
        assert!(check_authorized_hashes("modern", &digest("secret"), &list));
        assert!(!check_authorized_hashes("modern", &digest("nope"), &list));
    }

    /// A malformed entry matches nothing, not even a credential whose
    /// rendering happens to equal its text.
    #[test]
    fn check_authorized_hashes_skips_unparseable_entries() {
        let list = ["admin".to_owned(), "admin:$hmac-sha256$zz$zz".to_owned()];
        assert!(!check_authorized_hashes("admin", &digest("secret"), &list));
    }

    /// `pad_for_constant_time_compare` truncates inputs to
    /// `AUTH_COMPARE_PAD_LEN` bytes. Two credentials whose first bytes match — e.g. the same long username with different password
    /// digests past the envelope — would otherwise produce identical padded
    /// buffers and authenticate as each other. Any candidate or entry longer
    /// than the envelope is skipped before the compare runs.
    #[test]
    fn check_authorized_hashes_rejects_overlong_candidate() {
        // Username large enough that the `:hex64` suffix sits past the
        // envelope: 300 bytes of `a` + ":" + 64 hex = 365 bytes total.
        let long_user = "a".repeat(300);
        let stored = format!("{long_user}:{SECRET_SHA256_HEX}");
        assert!(stored.len() > AUTH_COMPARE_PAD_LEN);
        let list = [stored];
        // The right password does not authenticate either: the entry can
        // never be compared without truncation.
        assert!(!check_authorized_hashes(
            &long_user,
            &digest("wrong"),
            &list
        ));
        assert!(!check_authorized_hashes(
            &long_user,
            &digest("secret"),
            &list
        ));
    }

    /// Stored entries that are themselves overlong are skipped rather than
    /// silently truncated. An operator config containing such an entry
    /// would not authenticate any candidate against it; that is preferred
    /// over admitting a collision.
    #[test]
    fn check_authorized_hashes_skips_overlong_stored_entry() {
        let overlong = salted(&"a".repeat(250), "secret");
        assert!(overlong.len() > AUTH_COMPARE_PAD_LEN);
        // The valid entry still matches; the overlong stored entry is skipped.
        let list = [overlong, salted("admin", "secret")];
        assert!(check_authorized_hashes("admin", &digest("secret"), &list));
    }

    /// The longest username a legacy entry admitted before salting existed
    /// (256 - 65 = 191 bytes) still authenticates once the main has salted
    /// its entry: salting must not lock out a configuration that worked.
    #[test]
    fn check_authorized_hashes_admits_the_longest_legacy_username_salted() {
        let username = "u".repeat(256 - 65);
        assert_eq!(
            username.len() + SALTED_TAIL_LEN,
            salted(&username, "secret").len()
        );
        let list = [salted(&username, "secret")];
        assert!(check_authorized_hashes(&username, &digest("secret"), &list));
        assert!(!check_authorized_hashes(&username, &digest("wrong"), &list));
    }

    #[test]
    fn check_authorized_hashes_rejects_when_list_empty() {
        assert!(!check_authorized_hashes("admin", &digest("secret"), &[]));
    }
}
