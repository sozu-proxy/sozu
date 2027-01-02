//! Which credentials authenticate a connection, and not the one request that carries them.
//!
//! HTTP gives each request its own credentials (RFC 9110 §11.4), but a server that speaks
//! `NTLM` or `Negotiate` (RFC 4559) may keep who the client is with the connection, and
//! serve every request behind as his. Such a connection to a backend is for one client.
//!
//! [`may_bind_connection`] reads the fields that name a scheme. It looks for what a server
//! may read there, not only for what a client may send: in doubt, the answer is yes.

use kawa::field::{compare_no_case, is_tchar};

/// Whether `value` names a scheme that authenticates the connection, in any case, or whether
/// a server might read one in it.
///
/// `value` is a line of `WWW-Authenticate` or `Proxy-Authenticate`: challenges with a comma
/// between them, as between the parameters of each one (RFC 9110 §11.6.1). A line of
/// `Authorization` or `Proxy-Authorization` has the form of one challenge.
///
/// Only a name that begins an element of the list counts: the credentials of another scheme
/// or a quoted string may hold `NTLM` or `, Negotiate` for another reason. A value that is
/// not UTF-8, or that does not divide into challenges, is in doubt.
pub(crate) fn may_bind_connection(value: &[u8]) -> bool {
    let answer = std::str::from_utf8(value)
        .ok()
        .and_then(|value| names_a_binding_scheme(value.as_bytes()));
    // Post: only a name that is there is found, and one that stands alone is.
    debug_assert!(
        answer != Some(true)
            || BINDING_SCHEMES.iter().any(|scheme| {
                (value.windows(scheme.len())).any(|window| compare_no_case(window, scheme))
            }),
        "a scheme was found that the value does not hold"
    );
    debug_assert!(
        answer != Some(false) || !is_binding_scheme(value.trim_ascii()),
        "the one scheme of the value was missed"
    );
    answer.unwrap_or(true)
}

/// The schemes of RFC 4559 and of the servers that came before it, and the second name that
/// Microsoft gives to the same authentication (\[MS-N2HT\], "Negotiate and Nego2 HTTP
/// Authentication Protocol").
const BINDING_SCHEMES: [&[u8]; 3] = [b"NTLM", b"Negotiate", b"Nego2"];

fn is_binding_scheme(name: &[u8]) -> bool {
    (BINDING_SCHEMES.iter()).any(|scheme| compare_no_case(name, scheme))
}

/// Whether a challenge of `value` has one of [`BINDING_SCHEMES`]. `None` in doubt.
fn names_a_binding_scheme(value: &[u8]) -> Option<bool> {
    let mut left = value;
    // Whether a parameter may come: it belongs to the challenge before it.
    let mut is_in_challenge = false;
    loop {
        let before = left.len();
        left = skip_spaces(left);
        if let [b',', behind @ ..] = left {
            left = behind;
            continue;
        }
        if left.is_empty() {
            return Some(false);
        }
        let (name, rest) = split_while(left, is_tchar);
        let behind = skip_spaces(rest);
        left = if name.is_empty() {
            return None;
        } else if is_binding_scheme(name) {
            return Some(true);
        } else if let [b'=', value @ ..] = behind {
            if !is_in_challenge {
                return None;
            }
            skip_value(skip_spaces(value))?
        } else {
            is_in_challenge = true;
            match behind.first() {
                None | Some(b',') => behind,
                Some(_) if behind.len() < rest.len() => skip_credentials(behind)?,
                // Something is stuck to the name, which is no scheme.
                Some(_) => return None,
            }
        };
        left = skip_spaces(left);
        if !matches!(left, [] | [b',', ..]) {
            return None;
        }
        debug_assert!(left.len() < before, "each element is read once");
    }
}

/// What is behind the first thing that follows a scheme: its parameter, or a word that is
/// all it has (`token68`).
fn skip_credentials(input: &[u8]) -> Option<&[u8]> {
    let (name, rest) = split_while(input, is_tchar);
    if let [b'=', value @ ..] = skip_spaces(rest)
        && !name.is_empty()
    {
        let value = skip_spaces(value);
        // The padding of a `token68` looks like a parameter without its value.
        return match value.first() {
            None | Some(b',') => Some(value),
            Some(_) => skip_value(value),
        };
    }
    let (word, rest) = split_while(input, is_in_word);
    (!word.is_empty()).then_some(rest)
}

/// What is behind the value of a parameter: a quoted string, or a word. More goes in a word
/// than in a token, since servers and clients write `realm=a/b`, and no scheme hides there.
fn skip_value(input: &[u8]) -> Option<&[u8]> {
    if let [b'"', quoted @ ..] = input {
        return skip_quoted(quoted);
    }
    let (word, rest) = split_while(input, is_in_word);
    (!word.is_empty()).then_some(rest)
}

/// What is behind the quote that ends the string in which `input` begins. `None` when none
/// does.
fn skip_quoted(input: &[u8]) -> Option<&[u8]> {
    let mut is_escaped = false;
    let end = input.iter().position(|byte| {
        let ends = *byte == b'"' && !is_escaped;
        is_escaped = *byte == b'\\' && !is_escaped;
        ends
    })?;
    debug_assert_eq!(input[end], b'"');
    Some(&input[end + 1..])
}

/// A visible character of ASCII that begins or ends nothing.
fn is_in_word(byte: u8) -> bool {
    byte.is_ascii_graphic() && !matches!(byte, b'"' | b',')
}

fn skip_spaces(input: &[u8]) -> &[u8] {
    split_while(input, |byte| matches!(byte, b' ' | b'\t')).1
}

fn split_while(input: &[u8], is_in: impl Fn(u8) -> bool) -> (&[u8], &[u8]) {
    let end = input.iter().position(|byte| !is_in(*byte));
    input.split_at(end.unwrap_or(input.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_allocations::allocations;

    #[track_caller]
    fn assert_binds(values: &[&str]) {
        for value in values {
            assert!(may_bind_connection(value.as_bytes()), "{value:?}");
        }
    }

    #[track_caller]
    fn assert_does_not_bind(values: &[&str]) {
        for value in values {
            assert!(!may_bind_connection(value.as_bytes()), "{value:?}");
        }
    }

    /// TO SEE THIS RED: compare the scheme with `==` in `names_a_binding_scheme`, or look
    /// at the first challenge alone.
    #[test]
    fn a_scheme_is_found_in_any_case_and_in_any_challenge() {
        assert_binds(&[
            "NTLM",
            "ntlm",
            "nTlM",
            "Negotiate",
            "NEGOTIATE",
            "negotiate YIIJvwYGKwYBBQUCoIIJszCCCa+gDTALBgkqhkiG9w==",
            "NTLM TlRMTVNTUAABAAAAB4IIogAAAAAAAAAAAAAAAAAAAAA=",
            "NTLM\tTlRMTVNTUAAB",
            "  NTLM  ",
            ",, NTLM",
            "Basic realm=\"a\", NTLM",
            "NTLM, Basic realm=\"a\"",
            "Basic realm=\"a\",Negotiate,NTLM",
            "Nego2 YIGCBgYrBgEFBQKgeDB2",
            "Basic realm=\"a\", nego2",
            "Digest realm=\"a, b\", nonce=\"c\", stale=FALSE, negotiate",
            "Basic realm = \"a\" , NTLM",
            "Basic dXNlcjpwYXNz==, Negotiate",
            "Basic realm=\"a \\\" b\", NTLM",
            "Bearer, ntlm",
        ]);
    }

    /// A word of another scheme that looks like one that binds is only a word.
    ///
    /// TO SEE THIS RED: search the value for the names, or cut it at every comma.
    #[test]
    fn the_name_of_a_scheme_elsewhere_in_a_value_binds_nothing() {
        assert_does_not_bind(&[
            "",
            " , ",
            "Basic realm=\"NTLM\"",
            "Basic realm=\"a, Negotiate\"",
            "Basic realm=\"a \\\", NTLM, \\\\\"",
            "Basic realm=\"a\", charset=\"NTLM, Negotiate\"",
            "Basic NTLM",
            "Bearer Negotiate",
            "Basic TlRMTVNTUAAB/NTLM+abc==",
            "Digest realm=NTLM, qop=negotiate",
            "Digest username=\"NTLM\", realm=\"Negotiate\"",
            "Digest ntlm=\"yes\"",
            "NTLMv2",
            "Nego",
            "Basic Nego2",
            "X-Negotiate abc",
        ]);
    }

    /// The credentials and the challenges that clients and servers send are not in doubt.
    #[test]
    fn what_is_in_use_is_not_in_doubt() {
        assert_does_not_bind(&[
            "Basic dXNlcjpwYXNz",
            "Basic dXNlcjpwYXNzdw==",
            "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9P",
            "Bearer realm=\"example\", error=\"invalid_token\", error_description=\"it expired\"",
            "Digest username=\"Mufasa\", realm=\"http-auth@example.org\", uri=\"/dir/index.html\", \
             algorithm=MD5, nc=00000001, qop=auth, response=\"8ca523f5e9506fed4657c9700eebdbec\"",
            "AWS4-HMAC-SHA256 Credential=AKIA/20130524/us-east-1/s3/aws4_request,\
             SignedHeaders=host;range;x-amz-date,Signature=fe5f80f77d5fa3beca038a248ff027",
            "Basic realm=/admin",
            "Basic realm=\"caf\u{e9}\"",
            "DPoP Kz~8mXK1EalYznwH-LC-1fBAo.4Ljp~zsPE_NeO.gxU",
        ]);
    }

    /// TO SEE THIS RED: answer `false` where `names_a_binding_scheme` is in doubt.
    #[test]
    fn a_value_in_doubt_binds() {
        assert_binds(&[
            // No end to the string.
            "Basic realm=\"a",
            "Basic realm=\"a\\\"",
            "Basic realm=\"a\\\", NTLM",
            // Something behind a value, or stuck to it.
            "Basic realm=\"a\" NTLM",
            "Basic realm=\"a\";NTLM",
            "Basic realm=a NTLM",
            "Basic realm=a\"b, NTLM\"",
            "Basic abc NTLM",
            // A parameter of no challenge, with no value, or with the name of a scheme.
            "realm=\"a\"",
            "NTLM=abc",
            "Basic realm=\"a\", negotiate=abc",
            "Basic realm=\"a\", nonce=",
            "Basic realm=\"a\", nonce=, NTLM",
            // What begins as no token.
            "\"NTLM\"",
            "Basic realm=\"a\", \"NTLM\"",
            "=NTLM",
            "a:b",
            "Basic \"NTLM\"",
            "Basic realm=\"a\", \u{ff2e}TLM",
        ]);
        for value in [&b"Basic realm=\"\xff\""[..], b"\xc3", b"Bearer \x80abc"] {
            assert!(may_bind_connection(value), "{value:?} is not UTF-8");
        }
    }

    /// TO SEE THIS RED: copy the value in `may_bind_connection`, in lower case for instance.
    #[test]
    fn a_value_is_read_without_an_allocation() {
        let mut long = "Basic realm=\"a, b\", ".repeat(1_000);
        long.push_str("NTLM");
        let before = allocations();
        let binds = may_bind_connection(long.as_bytes());
        assert_eq!((allocations() - before, binds), (0, true));
    }
}
