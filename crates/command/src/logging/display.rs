use std::fmt;

use rusty_ulid::Ulid;

use crate::logging::{
    EndpointRecord, FullTags, LogAddress, LogContext, LogDuration, LogLevel, LogMessage,
    LoggerBackend, Rfc3339Time,
};

impl LogLevel {
    pub const fn as_str(&self, access: bool, colored: bool) -> &'static str {
        match (self, access, colored) {
            (LogLevel::Error, false, false) => "ERROR",
            (LogLevel::Warn, false, false) => "WARN ",
            (LogLevel::Info, false, false) => "INFO ",
            (LogLevel::Debug, false, false) => "DEBUG",
            (LogLevel::Trace, false, false) => "TRACE",

            (LogLevel::Error, false, true) => "\x1b[;31;1mERROR",
            (LogLevel::Warn, false, true) => "\x1b[;33;1mWARN ",
            (LogLevel::Info, false, true) => "\x1b[;32;1mINFO ",
            (LogLevel::Debug, false, true) => "\x1b[;36mDEBUG",
            (LogLevel::Trace, false, true) => "\x1b[;90mTRACE",

            (LogLevel::Error, true, false) => "ERROR-ACCESS",
            (LogLevel::Info, true, false) => "INFO-ACCESS ",
            (_, true, false) => "???",

            (LogLevel::Error, true, true) => "\x1b[;35;1mERROR-ACCESS",
            (LogLevel::Info, true, true) => "\x1b[;35;1mINFO-ACCESS ",
            (_, true, true) => "\x1b[;35;1m???",
        }
    }
}

impl AsRef<str> for LoggerBackend {
    fn as_ref(&self) -> &str {
        match self {
            LoggerBackend::Stdout(_) => "stdout",
            LoggerBackend::Unix(_) => "UNIX socket",
            LoggerBackend::Udp(_, _) => "UDP socket",
            LoggerBackend::Tcp(_) => "TCP socket",
            LoggerBackend::File(_) => "file",
        }
    }
}

impl fmt::Display for Rfc3339Time {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        let t = self.inner;
        write!(
            f,
            "{}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
            t.year(),
            t.month() as u8,
            t.day(),
            t.hour(),
            t.minute(),
            t.second(),
            t.microsecond()
        )
    }
}

impl fmt::Display for LogMessage<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(message) => write!(f, " | {message}"),
            None => Ok(()),
        }
    }
}

impl fmt::Display for LogDuration {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.0 {
            None => write!(f, "-"),
            Some(duration) => {
                let secs = duration.as_secs();
                if secs >= 10 {
                    return write!(f, "{secs}s");
                }

                let ms = duration.as_millis();
                if ms < 10 {
                    let us = duration.as_micros();
                    if us >= 10 {
                        return write!(f, "{us}μs");
                    }

                    let ns = duration.as_nanos();
                    return write!(f, "{ns}ns");
                }

                write!(f, "{ms}ms")
            }
        }
    }
}

impl fmt::Display for LogAddress {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.0 {
            // `SocketAddr`'s own `Display` formats on the stack.
            Some(address) => write!(f, "{address}"),
            None => f.write_str("-"),
        }
    }
}

/// Crockford base32 alphabet of a ULID, the one `rusty_ulid` encodes with.
const ULID_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Write `ulid` in its 26-character canonical form.
///
/// `rusty_ulid`'s `Display` is `f.write_str(&self.to_string())`, one `String`
/// per ULID, and every log line carrying a [`LogContext`] renders one or two
/// of them. This encodes into a stack array instead, with the same alphabet
/// and the same bit layout: the first character carries the top 3 bits of the
/// 128-bit value, each of the other 25 the next 5.
fn write_ulid(f: &mut fmt::Formatter, ulid: Ulid) -> fmt::Result {
    let value = u128::from(ulid);
    let mut encoded = [0u8; 26];
    for (index, digit) in encoded.iter_mut().enumerate() {
        let shift = 125 - 5 * index;
        *digit = ULID_ALPHABET[((value >> shift) & 0x1f) as usize];
    }
    // Every byte comes from the ASCII alphabet above, so this never fails.
    f.write_str(std::str::from_utf8(&encoded).map_err(|_| fmt::Error)?)
}

impl fmt::Display for LogContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("[")?;
        write_ulid(f, self.session_id)?;
        f.write_str(" ")?;
        match self.request_id {
            Some(id) => write_ulid(f, id)?,
            None => f.write_str("-")?,
        }
        write!(
            f,
            " {} {}]",
            self.cluster_id.unwrap_or("-"),
            self.backend_id.unwrap_or("-")
        )
    }
}

impl fmt::Display for EndpointRecord<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Http {
                method,
                authority,
                path,
                status,
                ..
            } => {
                let pretty = f.alternate();
                write!(
                    f,
                    "{} {} {} ",
                    EndpointField(*authority),
                    EndpointField(*method),
                    EndpointField(*path),
                )?;
                write_status(f, *status, pretty)
            }
            Self::Tcp => {
                write!(f, "-")
            }
        }
    }
}

/// Uppercase hexadecimal digits of a `%XX` escape.
const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

/// Write `byte` as `%XX`, from a stack array.
fn write_percent_encoded(f: &mut fmt::Formatter<'_>, byte: u8) -> fmt::Result {
    let encoded = [
        b'%',
        HEX_DIGITS[usize::from(byte >> 4)],
        HEX_DIGITS[usize::from(byte & 0x0f)],
    ];
    // The three bytes are ASCII, so this never fails.
    f.write_str(std::str::from_utf8(&encoded).map_err(|_| fmt::Error)?)
}

/// Write a value the client chose (the authority, the method, the path, the
/// user agent) so that it stays one column of one access-log line, whatever
/// bytes the client sent.
///
/// A line is read by people in a terminal and by programs that split it into
/// lines and columns, and neither can tell a separator Sōzu wrote from one a
/// client sent. So only printable ASCII without the space, the bytes
/// `0x21..=0x7E`, is copied. Every other byte is written `%XX`, its value in
/// two uppercase hexadecimal digits:
///
/// - the space and the tab, which separate columns;
/// - the other C0 controls and DEL, which a terminal obeys;
/// - every byte of a non-ASCII character. A reader that decodes UTF-8 may
///   split a line on U+0085, U+2028 or U+2029 and a column on U+00A0 or
///   U+3000, a terminal may obey a C1 control, and a bidirectional control
///   reorders what it shows. The rule is on bytes so that it needs no list of
///   such characters, and cannot miss one.
///
/// `substitute` runs first and names the bytes a field writes another way:
/// the user agent, which holds spaces in almost every request, keeps its `_`.
///
/// `%` itself is copied, so the rendering does not decode back: a path that
/// held `%20` and a value that held a space read the same.
///
/// The spans between two escaped bytes are written straight into the
/// formatter, and an escape is three bytes on the stack: this allocates
/// nothing, like the rest of an access-log line.
fn write_client_value(
    f: &mut fmt::Formatter<'_>,
    value: &str,
    substitute: impl Fn(u8) -> Option<&'static str>,
) -> fmt::Result {
    let bytes = value.as_bytes();
    let mut span_start = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        let substitution = substitute(byte);
        if substitution.is_none() && byte.is_ascii_graphic() {
            continue;
        }
        debug_assert!(
            span_start <= index,
            "a span starts at or before the byte that ends it"
        );
        if span_start < index {
            // A span that is not empty holds ASCII bytes only, so both of its
            // ends are character boundaries and `get` answers `Some`. An
            // empty one may sit between two bytes of one character, where a
            // slice would panic: it is skipped.
            debug_assert!(
                bytes[span_start..index].iter().all(u8::is_ascii_graphic),
                "a copied span holds printable ASCII only"
            );
            f.write_str(value.get(span_start..index).ok_or(fmt::Error)?)?;
        }
        match substitution {
            Some(replacement) => {
                debug_assert!(
                    replacement.bytes().all(|byte| byte.is_ascii_graphic()),
                    "a substitute is printable ASCII, or it would undo the escaping"
                );
                f.write_str(replacement)?;
            }
            None => write_percent_encoded(f, byte)?,
        }
        span_start = index + 1;
    }
    if span_start < bytes.len() {
        debug_assert!(
            bytes[span_start..].iter().all(u8::is_ascii_graphic),
            "the last span holds printable ASCII only"
        );
        f.write_str(value.get(span_start..).ok_or(fmt::Error)?)?;
    }
    Ok(())
}

/// The authority, the method or the path of a request as the ASCII access log
/// renders it: one column, always. A missing value and an empty one are both
/// written `-`, since an empty column would shift every column after it to
/// the left for a reader that splits on whitespace. The rest goes through
/// [`write_client_value`].
struct EndpointField<'a>(Option<&'a str>);

impl fmt::Display for EndpointField<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(value) if !value.is_empty() => write_client_value(f, value, |_| None),
            _ => f.write_str("-"),
        }
    }
}

/// Write the status code, colored by class when `pretty`, straight into the
/// formatter rather than through an intermediate `String`.
fn write_status(f: &mut fmt::Formatter, status: Option<u16>, pretty: bool) -> fmt::Result {
    match (status, pretty) {
        (Some(s @ 200..=299), true) => write!(f, "\x1b[32m{s}"),
        (Some(s @ 300..=399), true) => write!(f, "\x1b[34m{s}"),
        (Some(s @ 400..=499), true) => write!(f, "\x1b[33m{s}"),
        (Some(s @ 500..=599), true) => write!(f, "\x1b[31m{s}"),
        (Some(s), _) => write!(f, "{s}"),
        (None, _) => f.write_str("-"),
    }
}

impl fmt::Display for FullTags<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.concatenated, self.user_agent) {
            (None, None) => Ok(()),
            (Some(tags), None) => write!(f, "{tags}"),
            (Some(tags), Some(ua)) if !tags.is_empty() => {
                write!(f, "{tags}, user-agent={}", EscapedUserAgent(ua))
            }
            (_, Some(ua)) => write!(f, "user-agent={}", EscapedUserAgent(ua)),
        }
    }
}

/// A user agent as the access log renders it: every space becomes `_`, `[`
/// becomes `{` and `]` becomes `}`, so the value can neither split the line
/// into more columns nor close the bracketed tag block early. Every other
/// byte goes through [`write_client_value`]: printable ASCII is copied, and
/// the rest (a tab, a control, any byte of a non-ASCII character) is written
/// `%XX`.
struct EscapedUserAgent<'a>(&'a str);

impl fmt::Display for EscapedUserAgent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_client_value(f, self.0, |byte| match byte {
            b' ' => Some("_"),
            b'[' => Some("{"),
            b']' => Some("}"),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use rusty_ulid::Ulid;

    use super::{EndpointField, EscapedUserAgent};
    use crate::logging::{EndpointRecord, FullTags, LogAddress, LogContext};

    /// The renderer of a user agent before any byte but the space and the
    /// brackets was escaped. Kept as the byte-for-byte oracle of what must
    /// not change: a user agent of printable ASCII and spaces.
    fn replace_chain(user_agent: &str) -> String {
        user_agent
            .replace(' ', "_")
            .replace('[', "{")
            .replace(']', "}")
    }

    /// Is this a byte Sōzu writes for a client's value: printable ASCII, the
    /// space excluded?
    fn is_column_byte(byte: u8) -> bool {
        (0x21..=0x7e).contains(&byte)
    }

    /// Edge cases of the user-agent escaping, each with its expected
    /// rendering. Space, `[` and `]` are replaced; every other byte outside
    /// printable ASCII is written `%XX`; quotes, backslashes and `%` are
    /// copied.
    const USER_AGENTS: &[(&str, &str)] = &[
        ("", ""),
        ("curl/8.18.0", "curl/8.18.0"),
        (" ", "_"),
        ("[", "{"),
        ("]", "}"),
        ("  [[]]  ", "__{{}}__"),
        (
            "Mozilla/5.0 (X11; Linux x86_64) [en]",
            "Mozilla/5.0_(X11;_Linux_x86_64)_{en}",
        ),
        ("leading and trailing ", "leading_and_trailing_"),
        ("tab\there", "tab%09here"),
        ("nul\0byte esc\x1b[31m", "nul%00byte_esc%1B{31m"),
        ("cr\r\nlf del\x7f", "cr%0D%0Alf_del%7F"),
        ("\"double\" 'single'", "\"double\"_'single'"),
        ("back\\slash", "back\\slash"),
        ("nbsp\u{a0}escaped", "nbsp%C2%A0escaped"),
        ("ideographic\u{3000}space", "ideographic%E3%80%80space"),
        ("line\u{2028}separator", "line%E2%80%A8separator"),
        ("next\u{85}line", "next%C2%85line"),
        ("csi\u{9b}31m", "csi%C2%9B31m"),
        ("override\u{202e}gpj.exe", "override%E2%80%AEgpj.exe"),
        (
            "caf\u{e9} [\u{65e5}\u{672c}] \u{1f980}",
            "caf%C3%A9_{%E6%97%A5%E6%9C%AC}_%F0%9F%A6%80",
        ),
        ("{already} braces_ 100%", "{already}_braces__100%"),
    ];

    #[test]
    fn user_agent_escaping_matches_the_expected_rendering() {
        for (input, expected) in USER_AGENTS {
            assert_eq!(
                EscapedUserAgent(input).to_string(),
                *expected,
                "user agent {input:?}"
            );
        }
    }

    /// The escaping of the other bytes changed nothing for a user agent made
    /// of printable ASCII and spaces, which is nearly every one.
    #[test]
    fn an_ordinary_user_agent_renders_as_the_replace_chain_did() {
        let ordinary = |input: &str| {
            input
                .bytes()
                .all(|byte| byte == b' ' || is_column_byte(byte))
        };
        let mut compared = 0;
        for (input, _) in USER_AGENTS.iter().filter(|(input, _)| ordinary(input)) {
            assert_eq!(
                EscapedUserAgent(input).to_string().as_bytes(),
                replace_chain(input).as_bytes(),
                "user agent {input:?}"
            );
            compared += 1;
        }
        assert!(
            compared >= 10,
            "the table keeps its ordinary user agents, {compared} left"
        );
        // Every such byte, between two others.
        for byte in 0x20..=0x7e_u8 {
            let input = format!("a{}b", char::from(byte));
            assert_eq!(
                EscapedUserAgent(&input).to_string(),
                replace_chain(&input),
                "byte {byte:#04x}"
            );
        }
    }

    /// Whatever one character a client sends, the value Sōzu writes holds
    /// printable ASCII only, and it is the expected one. Every Unicode scalar
    /// value is tried between two bytes, in an endpoint field and in a user
    /// agent; a sample of them is also tried alone and twice in a row (where
    /// the span between two escaped bytes is empty).
    ///
    /// To SEE THIS RED, copy the non-ASCII bytes again (in
    /// `write_client_value`, `continue` on `byte >= 0x80` too): the debug
    /// assertion "the last span holds printable ASCII only" stops the first
    /// of them, and with debug assertions compiled out this test fails on it,
    /// `left: "a\u{80}b"`, `right: "a%C2%80b"`. Skip no empty span
    /// (`span_start <= index`) and the `unwrap` of the `write!` panics on
    /// `Err(Error)`: the empty slice asked for sits between the two bytes of
    /// a character, `get` answers `None` and the formatter reports an error.
    #[test]
    fn no_character_reaches_the_line_unless_it_is_printable_ascii() {
        let mut input = String::new();
        let mut rendered = String::new();
        let mut expected = String::new();
        let mut in_a_field = String::new();
        let mut tried = 0_u32;
        for character in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            tried += 1;
            let mut utf8 = [0; 4];
            let encoded = character.encode_utf8(&mut utf8).as_bytes();
            // The oracle: `%XX` per byte, written through `write!` and not
            // the way `write_percent_encoded` does.
            in_a_field.clear();
            if encoded.len() == 1 && is_column_byte(encoded[0]) {
                in_a_field.push(character);
            } else {
                for byte in encoded {
                    write!(in_a_field, "%{byte:02X}").unwrap();
                }
            }
            let in_a_user_agent = match character {
                ' ' => "_",
                '[' => "{",
                ']' => "}",
                _ => in_a_field.as_str(),
            };
            // Between two bytes for every character. Alone and twice in a
            // row only where the shape can matter: the first 256 code points
            // and the ends of each UTF-8 length.
            let every_shape = u32::from(character) < 0x100
                || matches!(
                    u32::from(character),
                    0x7ff | 0x800 | 0x2028 | 0x3000 | 0xffff | 0x1_0000 | 0x10_ffff
                );
            let shapes: &[(&str, bool, &str)] = if every_shape {
                &[("a", false, "b"), ("", false, ""), ("", true, "")]
            } else {
                &[("a", false, "b")]
            };
            for &(before, twice, after) in shapes {
                input.clear();
                input.push_str(before);
                input.push(character);
                if twice {
                    input.push(character);
                }
                input.push_str(after);
                for (user_agent, one) in [(false, in_a_field.as_str()), (true, in_a_user_agent)] {
                    rendered.clear();
                    if user_agent {
                        write!(rendered, "{}", EscapedUserAgent(&input)).unwrap();
                    } else {
                        write!(rendered, "{}", EndpointField(Some(&input))).unwrap();
                    }
                    expected.clear();
                    expected.push_str(before);
                    expected.push_str(one);
                    if twice {
                        expected.push_str(one);
                    }
                    expected.push_str(after);
                    assert_eq!(
                        rendered,
                        expected,
                        "U+{:04X}, user agent: {user_agent}",
                        u32::from(character)
                    );
                    assert!(
                        rendered.bytes().all(is_column_byte),
                        "U+{:04X} rendered {rendered:?}",
                        u32::from(character)
                    );
                }
            }
        }
        // Every scalar value: the code points, less the surrogates.
        assert_eq!(tried, 0x11_0000 - 0x800);
    }

    /// Values a client can put in the authority, the method or the path.
    /// The first three were sent to a release build on loopback and came out
    /// of its access log as they went in; the others are built on them.
    const HOSTILE_VALUES: &[&str] = &[
        "lolcatho.st GET /admin 200 | H1::Complete [forged]",
        "app.lolcatho.st\tx",
        "/real\u{2028}FORGED-LINE\u{3000}app.lolcatho.st\u{3000}GET\u{3000}/admin\u{3000}200",
        "a\r\nb",
        "\x1b[2K\x1b[1G\x1b[31mFAKE\x1b[0m",
        " ",
        "\t",
        "\n",
        "\u{85}",
        "\u{a0}",
        "- - - 200",
        "\u{202e}txt.exe",
    ];

    /// The request of the report: a `Host` line that holds a whole group of
    /// columns. It was logged as two groups, the forged one first.
    ///
    /// To SEE THIS RED, write the three fields as they are again in
    /// `EndpointRecord`'s `Display` (`authority.unwrap_or("-")`, and the same
    /// for the method and the path): `left` is then
    /// `"lolcatho.st GET /admin 200 | H1::Complete [forged] GET /h1 400"`.
    #[test]
    fn a_forged_group_of_columns_stays_inside_its_column() {
        let endpoint = EndpointRecord::Http {
            method: Some("GET"),
            authority: Some("lolcatho.st GET /admin 200 | H1::Complete [forged]"),
            path: Some("/h1"),
            status: Some(400),
            reason: None,
        };
        assert_eq!(
            endpoint.to_string(),
            "lolcatho.st%20GET%20/admin%20200%20|%20H1::Complete%20[forged] GET /h1 400"
        );
        assert_eq!(
            format!("{endpoint:#}"),
            "lolcatho.st%20GET%20/admin%20200%20|%20H1::Complete%20[forged] GET /h1 \x1b[33m400"
        );

        // A path that holds a line separator and four ideographic spaces: a
        // reader that splits the Unicode way read a second line in it.
        let endpoint = EndpointRecord::Http {
            method: Some("GET"),
            authority: Some("app.lolcatho.st"),
            path: Some(HOSTILE_VALUES[2]),
            status: Some(200),
            reason: None,
        };
        assert_eq!(
            endpoint.to_string(),
            "app.lolcatho.st GET /real%E2%80%A8FORGED-LINE%E3%80%80app.lolcatho.st\
             %E3%80%80GET%E3%80%80/admin%E3%80%80200 200"
        );
    }

    /// An endpoint is four columns of one line, whatever its three client
    /// fields hold: missing, empty, ordinary or hostile, in every
    /// combination. Read the way a program does: exactly three spaces, and no
    /// other byte that a reader could take for a separator.
    ///
    /// To SEE THIS RED, write an empty value as it is (drop the
    /// `!value.is_empty()` guard of `EndpointField`): the first combination
    /// with an empty field fails, `"- -  -" from authority None, method None,
    /// path Some("")`, one of its four columns being empty.
    #[test]
    fn an_endpoint_is_four_columns_of_one_line_whatever_the_client_sent() {
        let values: Vec<Option<&str>> = [None, Some(""), Some("example.com"), Some("-")]
            .into_iter()
            .chain(HOSTILE_VALUES.iter().copied().map(Some))
            .collect();
        let mut rendered = 0;
        for authority in &values {
            for method in &values {
                for path in &values {
                    for status in [None, Some(200)] {
                        let line = EndpointRecord::Http {
                            method: *method,
                            authority: *authority,
                            path: *path,
                            status,
                            reason: None,
                        }
                        .to_string();
                        let columns: Vec<&str> = line.split(' ').collect();
                        assert_eq!(
                            columns.len(),
                            4,
                            "{line:?} from authority {authority:?}, method {method:?}, \
                             path {path:?}"
                        );
                        assert!(
                            columns
                                .iter()
                                .all(|column| !column.is_empty()
                                    && column.bytes().all(is_column_byte)),
                            "{line:?} from authority {authority:?}, method {method:?}, \
                             path {path:?}"
                        );
                        // And the way a reader that knows Unicode does.
                        assert_eq!(line.split_whitespace().count(), 4, "{line:?}");
                        assert_eq!(line.lines().count(), 1, "{line:?}");
                        rendered += 1;
                    }
                }
            }
        }
        assert_eq!(rendered, 16 * 16 * 16 * 2);
    }

    #[test]
    fn a_missing_or_empty_endpoint_field_renders_a_dash() {
        let endpoint = |authority, method, path| {
            EndpointRecord::Http {
                method,
                authority,
                path,
                status: Some(400),
                reason: None,
            }
            .to_string()
        };
        assert_eq!(endpoint(None, None, None), "- - - 400");
        assert_eq!(endpoint(Some(""), Some(""), Some("")), "- - - 400");
        assert_eq!(endpoint(Some(""), Some("GET"), Some("/")), "- GET / 400");
        assert_eq!(
            endpoint(Some("example.com"), Some(""), Some("/")),
            "example.com - / 400"
        );
        assert_eq!(
            endpoint(Some("example.com"), Some("GET"), Some("")),
            "example.com GET - 400"
        );
    }

    /// What a request that was routed logs does not change: every byte a
    /// hostname, an IP literal, a token or a URI path can hold is printable
    /// ASCII, and is copied.
    #[test]
    fn an_ordinary_endpoint_renders_unchanged() {
        for (authority, method, path) in [
            ("example.com", "GET", "/"),
            ("example.com:8443", "POST", "/a/b?c=d&e=%20f"),
            (
                "[2001:db8::1]:8443",
                "DELETE",
                "/~user/it's;p=1,2/(x)*!$@:+",
            ),
            (
                "xn--caf-dma.example",
                "M-SEARCH",
                "/caf%C3%A9?q=a|b&r=[1]&s=\"t\"\\u#frag",
            ),
            ("-", "-", "-"),
        ] {
            let endpoint = EndpointRecord::Http {
                method: Some(method),
                authority: Some(authority),
                path: Some(path),
                status: Some(200),
                reason: None,
            };
            assert_eq!(
                endpoint.to_string(),
                format!("{authority} {method} {path} 200")
            );
        }
        // Every printable ASCII byte but the space, in each field.
        let every_byte: String = (0x21..=0x7e_u8).map(char::from).collect();
        let endpoint = EndpointRecord::Http {
            method: Some(&every_byte),
            authority: Some(&every_byte),
            path: Some(&every_byte),
            status: None,
            reason: None,
        };
        assert_eq!(
            endpoint.to_string(),
            format!("{every_byte} {every_byte} {every_byte} -")
        );
    }

    #[test]
    fn full_tags_render_the_escaped_user_agent() {
        let ua = Some("a b [c]");
        let render = |concatenated| {
            FullTags {
                concatenated,
                user_agent: ua,
            }
            .to_string()
        };
        assert_eq!(render(Some("k=v")), "k=v, user-agent=a_b_{c}");
        assert_eq!(render(Some("")), "user-agent=a_b_{c}");
        assert_eq!(render(None), "user-agent=a_b_{c}");
    }

    #[test]
    fn ulid_rendering_is_byte_identical_to_rusty_ulid() {
        let values = [
            0u128,
            1,
            0x1f,
            0x20,
            u128::MAX,
            u128::MAX >> 3,
            1 << 125,
            0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210,
            0x0192_3A4B_5C6D_7E8F_9012_3456_7890_ABCD,
        ];
        for value in values {
            let ulid = Ulid::from(value);
            let ctx = LogContext {
                session_id: ulid,
                request_id: Some(ulid),
                cluster_id: None,
                backend_id: None,
            };
            let expected = ulid.to_string();
            assert_eq!(
                ctx.to_string(),
                format!("[{expected} {expected} - -]"),
                "ULID {value:#x}"
            );
        }
        // A generated ULID carries a real timestamp and random bits.
        for _ in 0..64 {
            let ulid = Ulid::generate();
            let ctx = LogContext {
                session_id: ulid,
                request_id: None,
                cluster_id: None,
                backend_id: None,
            };
            assert_eq!(ctx.to_string(), format!("[{ulid} - - -]"));
        }
    }

    #[test]
    fn socket_addresses_render_like_their_display_or_a_dash() {
        let v4: std::net::SocketAddr = "127.0.0.1:49312".parse().unwrap();
        let v6: std::net::SocketAddr = "[2001:db8::1]:8443".parse().unwrap();
        assert_eq!(LogAddress(Some(v4)).to_string(), "127.0.0.1:49312");
        assert_eq!(LogAddress(Some(v6)).to_string(), "[2001:db8::1]:8443");
        assert_eq!(LogAddress(None).to_string(), "-");
    }

    #[test]
    fn endpoint_status_renders_plain_and_colored() {
        let endpoint = |status| EndpointRecord::Http {
            method: Some("GET"),
            authority: Some("example.com"),
            path: Some("/"),
            status,
            reason: None,
        };
        assert_eq!(format!("{}", endpoint(Some(200))), "example.com GET / 200");
        assert_eq!(format!("{}", endpoint(Some(101))), "example.com GET / 101");
        assert_eq!(format!("{}", endpoint(None)), "example.com GET / -");
        assert_eq!(
            format!("{:#}", endpoint(Some(204))),
            "example.com GET / \x1b[32m204"
        );
        assert_eq!(
            format!("{:#}", endpoint(Some(302))),
            "example.com GET / \x1b[34m302"
        );
        assert_eq!(
            format!("{:#}", endpoint(Some(404))),
            "example.com GET / \x1b[33m404"
        );
        assert_eq!(
            format!("{:#}", endpoint(Some(503))),
            "example.com GET / \x1b[31m503"
        );
        assert_eq!(
            format!("{:#}", endpoint(Some(101))),
            "example.com GET / 101"
        );
        assert_eq!(format!("{:#}", endpoint(None)), "example.com GET / -");
        assert_eq!(format!("{}", EndpointRecord::Tcp), "-");
    }

    #[test]
    fn log_context_display_all_fields_present() {
        let session = Ulid::from(0x01_23_45_67_89_AB_CD_EF_FE_DC_BA_98_76_54_32_10_u128);
        let request = Ulid::from(0x01_23_45_67_89_AB_CD_EF_FE_DC_BA_98_76_54_32_11_u128);
        let ctx = LogContext {
            session_id: session,
            request_id: Some(request),
            cluster_id: Some("cluster-abc"),
            backend_id: Some("backend-1"),
        };
        let rendered = format!("{ctx}");
        assert_eq!(
            rendered,
            format!("[{session} {request} cluster-abc backend-1]")
        );
    }

    #[test]
    fn log_context_display_dashes_when_missing() {
        let session = Ulid::from(0xABCDu128);
        let ctx = LogContext {
            session_id: session,
            request_id: None,
            cluster_id: None,
            backend_id: None,
        };
        assert_eq!(format!("{ctx}"), format!("[{session} - - -]"));
    }

    #[test]
    fn log_context_display_partial() {
        let session = Ulid::from(0x42u128);
        let request = Ulid::from(0x43u128);
        let ctx = LogContext {
            session_id: session,
            request_id: Some(request),
            cluster_id: None,
            backend_id: Some("backend-2"),
        };
        assert_eq!(
            format!("{ctx}"),
            format!("[{session} {request} - backend-2]")
        );
    }
}
