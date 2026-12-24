//! The method of a request (RFC 9110 §9), read from its token.

use std::{fmt, ops::Deref};

/// The method of a request.
///
/// Its `Debug` output does not hold the token of a method that is not one of
/// the eight of RFC 9110: a client chooses it, and its length.
#[derive(PartialEq, Eq, Clone)]
pub enum Method {
    Get,
    Post,
    Head,
    Options,
    Put,
    Delete,
    Trace,
    Connect,
    Custom(String),
}

impl fmt::Debug for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Get => f.write_str("Get"),
            Self::Post => f.write_str("Post"),
            Self::Head => f.write_str("Head"),
            Self::Options => f.write_str("Options"),
            Self::Put => f.write_str("Put"),
            Self::Delete => f.write_str("Delete"),
            Self::Trace => f.write_str("Trace"),
            Self::Connect => f.write_str("Connect"),
            Self::Custom(custom) => write!(f, "Custom(bytes={})", custom.len()),
        }
    }
}

impl Method {
    /// Classify a method token.
    ///
    /// RFC 9110 §9.1 makes the method token case-SENSITIVE, and the origin
    /// server receives the bytes the client actually sent. The match is
    /// therefore exact: anything that is not one of the eight canonical
    /// spellings becomes [`Method::Custom`], carrying the token verbatim.
    /// A lowercase `get` is a custom method, not [`Method::Get`]
    /// (sozu-proxy/sozu#1451).
    pub fn new(s: &[u8]) -> Method {
        match s {
            b"GET" => Method::Get,
            b"POST" => Method::Post,
            b"HEAD" => Method::Head,
            b"OPTIONS" => Method::Options,
            b"PUT" => Method::Put,
            b"DELETE" => Method::Delete,
            b"TRACE" => Method::Trace,
            b"CONNECT" => Method::Connect,
            _ => Method::Custom(String::from_utf8_lossy(s).into_owned()),
        }
    }

    /// RFC 9110 §9.2.2: is re-issuing this request equivalent to issuing it
    /// once?
    ///
    /// For whoever decides whether a request already written to a pooled
    /// connection may be replayed on a fresh one, after the peer turned out to
    /// have closed it. `Method::Custom` is deliberately NOT idempotent: an
    /// extension method whose semantics are not known here is treated like
    /// POST, matching nginx's closed `POST, LOCK, PATCH` list being an
    /// opt-in carve-out rather than an inferred property, and pingora's
    /// `http::Method::is_idempotent` returning false for anything it does
    /// not recognise as safe.
    ///
    /// `CONNECT` is excluded: RFC 9110 §9.3.6 makes it neither safe nor
    /// idempotent.
    ///
    /// The classification this reads is case-sensitive, so it agrees with
    /// what the origin sees: [`Method::new`] matches the eight canonical
    /// spellings exactly (RFC 9110 §9.1), and a lowercase `get` is a
    /// [`Method::Custom`] judged non-idempotent here rather than a
    /// [`Method::Get`] judged replayable. That divergence was real until
    /// sozu-proxy/sozu#1451 made the match exact; the stale-upstream replay
    /// (sozu-proxy/sozu#1442) was the caller for which it was load-bearing.
    pub fn is_idempotent(&self) -> bool {
        match self {
            Method::Get
            | Method::Head
            | Method::Put
            | Method::Delete
            | Method::Options
            | Method::Trace => true,
            Method::Post | Method::Connect | Method::Custom(_) => false,
        }
    }
}

impl AsRef<str> for Method {
    fn as_ref(&self) -> &str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Trace => "TRACE",
            Self::Connect => "CONNECT",
            Self::Custom(custom) => custom,
        }
    }
}

impl Deref for Method {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_method_does_not_assume_utf8() {
        let method = Method::new(b"\xFFBAD");

        assert_eq!(method, Method::Custom("\u{FFFD}BAD".to_owned()));
    }

    #[test]
    fn custom_method_debug_is_bounded() {
        const METHOD_SECRET: &str = "CUSTOM_METHOD_DEBUG_SECRET_SENTINEL";

        let custom = format!("{METHOD_SECRET}{}", "x".repeat(4096));
        let custom_len = custom.len();
        let output = format!("{:?}", Method::Custom(custom));

        assert!(
            !output.contains(METHOD_SECRET),
            "custom Method Debug leaked its payload: {output}"
        );
        assert!(
            output.contains(&format!("bytes={custom_len}")),
            "custom Method Debug omitted its byte length: {output}"
        );
        assert!(
            output.len() <= 128,
            "custom Method Debug is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn lowercase_verb_is_custom_and_not_idempotent() {
        // RFC 9110 §9.1 makes the method token case-sensitive, and the origin
        // receives the bytes the client actually sent. A lowercase or mixed-case
        // spelling must therefore NOT be classified as the canonical verb it
        // resembles — above all it must not inherit that verb's idempotence and
        // become replayable on a fresh upstream (sozu-proxy/sozu#1451).
        let spellings: [&[u8]; 11] = [
            b"get", b"Get", b"gEt", b"put", b"Put", b"delete", b"head", b"options", b"trace",
            b"post", b"Post",
        ];

        for raw in spellings {
            let method = Method::new(raw);
            let spelling = String::from_utf8_lossy(raw).into_owned();

            assert_eq!(
                method,
                Method::Custom(spelling.clone()),
                "{spelling} must parse as a custom method, not as a known verb"
            );
            assert!(
                !method.is_idempotent(),
                "{spelling} must not be judged idempotent"
            );
        }
    }

    #[test]
    fn canonical_verbs_keep_their_variant() {
        assert_eq!(Method::new(b"GET"), Method::Get);
        assert_eq!(Method::new(b"POST"), Method::Post);
        assert_eq!(Method::new(b"HEAD"), Method::Head);
        assert_eq!(Method::new(b"OPTIONS"), Method::Options);
        assert_eq!(Method::new(b"PUT"), Method::Put);
        assert_eq!(Method::new(b"DELETE"), Method::Delete);
        assert_eq!(Method::new(b"TRACE"), Method::Trace);
        assert_eq!(Method::new(b"CONNECT"), Method::Connect);
    }

    /// RFC 9110 §9.2.2, and nothing is known of a method it does not define.
    #[test]
    fn a_method_that_may_be_sent_twice_is_one_the_rfc_names() {
        for (token, idempotent) in [
            ("GET", true),
            ("HEAD", true),
            ("PUT", true),
            ("DELETE", true),
            ("OPTIONS", true),
            ("TRACE", true),
            ("POST", false),
            ("CONNECT", false),
            ("PATCH", false),
            ("PROPFIND", false),
        ] {
            let method = Method::new(token.as_bytes());
            assert_eq!(method.is_idempotent(), idempotent, "{token}");
            assert_eq!(method.to_string(), token, "written as it was read");
        }
    }
}
