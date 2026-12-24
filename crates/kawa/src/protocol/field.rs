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
/// parser is stricter with the codings of a `Transfer-Encoding`: it does not
/// skip an empty last one, so `chunked,` is not chunked.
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
}
