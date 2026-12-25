//! Field names, tokens and comma-separated lists, as RFC 9110 §5 spells them.
//!
//! The HTTP/1.1 parser compares names and trims values with these functions.
//! A program that edits a message reads the lines of its own fields with them
//! ([`crate::Kawa::header_lines`] gives it the lines). It must not frame the
//! message again: two readings of one field are how a request is smuggled, and
//! [`crate::Kawa::body_size`] holds that of the parser. Pure functions of bytes.

use std::cmp::Ordering;

pub use super::h1::parser::primitives::trim_ows;

/// Whether `left` and `right` are the same field name, or any other token
/// that ignores case: equal once the case of their ASCII letters is ignored.
///
/// Letters only. `_` and DEL, or `^` and `~`, also differ by the one bit
/// that tells `a` from `A`, and they are different names.
#[inline]
pub fn compare_no_case(left: &[u8], right: &[u8]) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// The total order whose equality is [`compare_no_case`], to sort names and
/// to look one up by binary search.
pub fn cmp_no_case(left: &[u8], right: &[u8]) -> Ordering {
    left.iter()
        .map(u8::to_ascii_lowercase)
        .cmp(right.iter().map(u8::to_ascii_lowercase))
}

/// Whether `byte` is a `tchar`, a byte a token is made of (RFC 9110 §5.6.2):
///
/// ```text
/// tchar = "!" / "#" / "$" / "%" / "&" / "'" / "*" / "+" / "-" / "." /
///         DIGIT / "^" / "_" / "`" / ALPHA / "|" / "~"
/// ```
///
/// The scanners of the HTTP/1.1 parser also take `"` and `/`, in a method
/// ([`tchar`](crate::h1::parser::primitives::tchar)) and in a field name
/// ([`name_char`](crate::h1::parser::primitives::name_char)). With the
/// `tolerant-parsing` feature, the first one takes the bytes from `0xA0` too.
#[inline]
pub fn is_tchar(byte: u8) -> bool {
    TCHAR[usize::from(byte)]
}

/// [`is_tchar`] of every byte. A lookup, because it runs on each byte of the
/// field names of an HTTP/2 head.
static TCHAR: [bool; 256] = {
    let mut table = [false; 256];
    let mut byte = 0;
    while byte < table.len() {
        table[byte] = matches!(
            byte as u8,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'0'..=b'9'
                | b'A'..=b'Z'
                | b'^'
                | b'_'
                | b'`'
                | b'a'..=b'z'
                | b'|'
                | b'~'
        );
        byte += 1;
    }
    table
};

/// Whether `value` is a `token` (RFC 9110 §5.6.2): one or more [`is_tchar`].
pub fn is_token(value: &[u8]) -> bool {
    !value.is_empty() && value.iter().all(|byte| is_tchar(*byte))
}

/// The elements of a comma-separated field value (RFC 9110 §5.6.1), with
/// the whitespace around them trimmed and the empty ones skipped.
///
/// A quoted string is not special: a comma inside one splits it. Only a list
/// of tokens, such as `Connection` or `Upgrade`, can be read this way. The
/// parser is stricter with the codings of a `Transfer-Encoding`: it skips an
/// empty last one in a response, and refuses a request that has one.
pub fn list_elements(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value
        .split(|byte| *byte == b',')
        .map(<[u8]>::trim_ascii)
        .filter(|element| !element.is_empty())
}

/// Whether the comma-separated field value `value` lists `element`, in any
/// case: `close` in a `Connection` line, for one (RFC 9110 §7.6.1).
pub fn has_list_element(value: &[u8], element: &[u8]) -> bool {
    debug_assert!(
        is_token(element),
        "a list is searched for a token, never for an empty or a compound element"
    );
    list_elements(value).any(|listed| compare_no_case(listed, element))
}

/// Whether `bytes` has neither CR nor LF. In the value of a header written on
/// the wire, either one would end the line, and what follows would read as
/// another header (CWE-93, CWE-113).
pub fn is_crlf_free(bytes: &[u8]) -> bool {
    !bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n'))
}

/// The names that RFC 9110 §6.5.1 keeps out of the trailer section of a
/// request, in lower case: fields "whose evaluation is necessary prior to
/// receiving the content, such as those that describe message framing, routing,
/// authentication, request modifiers, response controls, or content format",
/// plus the connection-specific fields of RFC 9110 §7.6.1.
///
/// RFC 9110 names only the categories. The concrete names are the ones its
/// predecessor, RFC 7230 §4.1.2, gave as examples for each category, read on the
/// request side:
///
/// - framing: `Content-Length`, `Transfer-Encoding`;
/// - routing: `Host`;
/// - request modifiers, "controls and conditionals in Section 5 of \[RFC7231\]":
///   `Cache-Control`, `Expect`, `Max-Forwards`, `Pragma`, `Range`, `TE`
///   (RFC 7231 §5.1) and `If-Match`, `If-None-Match`, `If-Modified-Since`,
///   `If-Unmodified-Since`, `If-Range` (RFC 7231 §5.2);
/// - authentication, "see \[RFC7235\] and \[RFC6265\]": `Authorization`,
///   `Proxy-Authorization`, `Cookie`;
/// - how to process the content: `Content-Encoding`, `Content-Type`,
///   `Content-Range`, `Trailer`.
///
/// Response control data (RFC 7231 §7.1) describes a response, and has no
/// request-side meaning to protect. The connection-specific fields `Connection`,
/// `Keep-Alive`, `Proxy-Connection` and `Upgrade` are here because RFC 9110
/// §7.6.1 has an intermediary remove them before forwarding, trailer or not.
/// `TE` and `Transfer-Encoding` are in that §7.6.1 list too.
///
/// RFC 7230 §4.1.2 says why a recipient must not act on them: "A recipient MUST
/// ignore (or consider as an error) any fields that are forbidden to be sent in a
/// trailer, since processing them as if they were present in the header section
/// might bypass external security filters." RFC 9112 §7.1.2 lets a recipient
/// "selectively retain or discard the received trailer fields".
pub const TRAILER_FORBIDDEN_FIELDS: [&[u8]; 25] = [
    // framing
    b"content-length",
    b"transfer-encoding",
    // routing
    b"host",
    // request modifiers: controls
    b"cache-control",
    b"expect",
    b"max-forwards",
    b"pragma",
    b"range",
    b"te",
    // request modifiers: conditionals
    b"if-match",
    b"if-none-match",
    b"if-modified-since",
    b"if-unmodified-since",
    b"if-range",
    // authentication
    b"authorization",
    b"proxy-authorization",
    b"cookie",
    // how to process the content
    b"content-encoding",
    b"content-type",
    b"content-range",
    b"trailer",
    // connection-specific
    b"connection",
    b"keep-alive",
    b"proxy-connection",
    b"upgrade",
];

/// Whether `name`, in any case, is one of [`TRAILER_FORBIDDEN_FIELDS`].
pub fn is_trailer_forbidden_field(name: &[u8]) -> bool {
    TRAILER_FORBIDDEN_FIELDS
        .iter()
        .any(|forbidden| compare_no_case(name, forbidden))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h1::parser::primitives::{name_char, tchar};

    /// Every pair of bytes: letters lose their case and nothing else does.
    /// The former reading set bit 5 on both sides, which also made `^` equal
    /// to `~`, `[` to `{` and CR to `-`.
    #[test]
    fn only_letters_lose_their_case() {
        for a in 0..=u8::MAX {
            for b in 0..=u8::MAX {
                let expected = a == b || (a.is_ascii_alphabetic() && a ^ b == 0x20);
                assert_eq!(compare_no_case(&[a], &[b]), expected, "{a:#04x} {b:#04x}");
                assert_eq!(
                    cmp_no_case(&[a], &[b]) == Ordering::Equal,
                    expected,
                    "{a:#04x} {b:#04x}"
                );
            }
        }
        assert!(compare_no_case(b"Transfer-Encoding", b"transfer-encodinG"));
        assert!(!compare_no_case(
            b"transfer\rencoding",
            b"transfer-encoding"
        ));
        assert!(!compare_no_case(b"host", b"hosts"));
        assert!(compare_no_case(b"", b""));
    }

    #[test]
    fn names_are_ordered_without_case() {
        let mut names = [&b"te"[..], b"Host", b"TE", b"a", b"host-", b"B"];
        names.sort_by(|left, right| cmp_no_case(left, right));
        assert_eq!(names, [&b"a"[..], b"B", b"Host", b"host-", b"te", b"TE"]);
    }

    /// The differences with the parser's own tables are stated in the
    /// documentation of `is_tchar`: change both together.
    #[test]
    fn a_tchar_is_the_grammar_and_the_parser_takes_more() {
        const SEPARATORS: &[u8] = b"\"(),/:;<=>?@[\\]{} \t";
        for byte in 0..=u8::MAX {
            let expected = byte.is_ascii_graphic() && !SEPARATORS.contains(&byte);
            assert_eq!(is_tchar(byte), expected, "{byte:#04x}");
            let in_a_name = expected || byte == b'"' || byte == b'/';
            assert_eq!(name_char::predicate(byte), in_a_name, "{byte:#04x}");
            assert_eq!(
                tchar::predicate(byte),
                in_a_name || (cfg!(feature = "tolerant-parsing") && byte >= 0xA0),
                "{byte:#04x}"
            );
        }
        assert!(is_token(b"X-Forwarded-For") && is_token(b"!"));
        assert!(!is_token(b"") && !is_token(b"a b") && !is_token(b"HTTP/2.0"));
    }

    #[test]
    fn a_list_gives_its_elements_trimmed_and_without_the_empty_ones() {
        let elements = |value: &'static [u8]| list_elements(value).collect::<Vec<_>>();
        assert_eq!(elements(b"a"), [b"a"]);
        assert_eq!(elements(b" a ,\tB\t,,c , "), [b"a", b"B", b"c"]);
        assert_eq!(elements(b"a b;q=1, c"), [&b"a b;q=1"[..], b"c"]);
        assert!(elements(b"").is_empty() && elements(b" , ,").is_empty());
    }

    #[test]
    fn a_list_is_searched_without_case_and_by_whole_element() {
        assert!(has_list_element(b"keep-alive, Close", b"close"));
        assert!(has_list_element(b"CLOSE", b"close"));
        assert!(!has_list_element(b"closed, not-close", b"close"));
        assert!(!has_list_element(b"", b"close"));
    }

    #[test]
    fn a_line_end_is_found_wherever_it_is() {
        assert!(is_crlf_free(b""));
        assert!(is_crlf_free(b"a\tb\0\x0b\xff"));
        for bytes in [&b"\ra"[..], b"a\n", b"a\r\nb"] {
            assert!(!is_crlf_free(bytes), "{bytes:?}");
        }
    }

    #[test]
    fn a_forbidden_trailer_is_known_in_any_case() {
        for name in TRAILER_FORBIDDEN_FIELDS {
            assert!(is_token(name) && !name.iter().any(u8::is_ascii_uppercase));
            assert!(is_trailer_forbidden_field(&name.to_ascii_uppercase()));
        }
        for name in [&b""[..], b"grpc-status", b"x-host", b"hos", b"digest"] {
            assert!(!is_trailer_forbidden_field(name), "{name:?}");
        }
    }
}
