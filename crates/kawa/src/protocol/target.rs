//! The target of a request (RFC 9112 §3.2): the form it takes on the request
//! line, and whether its path can be looked up.
//!
//! What a server may read in that path is in [`crate::path`].

use crate::{method::Method, Store};

/// Whether a server can look `path` up at all: a path that starts with `/`, an
/// empty path, a bare query (`http://h?k=v` has the path `?k=v`), or the `*` of
/// `OPTIONS *`, in any case as the parser reads it (`options *`, RFC 9112
/// §3.2.4).
///
/// Any other first byte is what is left when the parser ends an absolute-form
/// authority at `#`, or, with `tolerant-parsing`, at a byte above 0x9F: `GET
/// http://h#/../admin/x` leaves `#/../admin/x`. No reading of [`crate::path`]
/// applies to such a path, and no prefix covers it, while a backend may serve
/// something else than nothing for it: refuse it.
pub fn is_routable(path: &[u8], method: &Method) -> bool {
    match path.first() {
        None | Some(b'/' | b'?') => true,
        _ => {
            path == b"*"
                && match method {
                    Method::Options => true,
                    // The parser picks the asterisk form whatever the case of the
                    // method (`parse_url`), while `Method::new` keeps the
                    // token as sent (RFC 9110 §9.1).
                    Method::Custom(token) => token.eq_ignore_ascii_case("OPTIONS"),
                    _ => false,
                }
        }
    }
}

/// The origin-form request target (RFC 9112 §3.2.1) that replaces an
/// absolute-form `uri` once the authority was rewritten, or `None` when `uri` is
/// in another form and names no authority. Forwarded as it is, an absolute form
/// wins over the rewritten `Host` (RFC 9112 §3.2.2). `buffer` is that of the
/// message the three come from.
///
/// The forms are the ones the HTTP/1.1 parser told apart when it parsed `uri`
/// into `path`:
/// - the origin form (`/x?k=v`), the asterisk form of `OPTIONS` (`*`) and an
///   empty target name no authority;
/// - the authority form of `CONNECT` (`host:port`) is nothing but an
///   authority, and is never turned into a path;
/// - anything else is the absolute form (`http://host/x`), whose `path` is
///   what follows the authority, which the parser ends at the first `/`, `?` or
///   `#` and strips of any userinfo. A `path` that does not start with `/`
///   (`?k=v`) gets a `/` in front, so that the target is in origin form
///   whatever the client put after the authority. A target with
///   nothing after the authority has the path `/`, or `*` for `OPTIONS`,
///   which is what RFC 9112 §3.2.4 has a proxy send.
///
/// A request read over HTTP/2 carries a `uri` equal to its `:path`, which
/// [`crate::h2::headers::decode_head`] only accepts as `*` or starting with `/`,
/// so its target is never replaced.
pub fn origin_form_target(
    buffer: &[u8],
    method: &Store,
    uri: &Store,
    path: &Store,
) -> Option<Store> {
    let uri_bytes = uri.data_opt(buffer)?;
    let is_connect = method
        .data_opt(buffer)
        .is_some_and(|method| method.eq_ignore_ascii_case(b"CONNECT"));
    if uri_bytes.is_empty() || uri_bytes[0] == b'/' || uri_bytes == b"*" || is_connect {
        return None;
    }
    let path_bytes = path.data_opt(buffer);
    // The parser fills `path` whenever it accepts a request line, and gives an
    // absolute-form target with an empty path `/` (or `*` for `OPTIONS`).
    debug_assert!(
        path_bytes.is_some_and(|path| !path.is_empty()),
        "an absolute-form target must come with the path kawa parsed from it"
    );
    let path_bytes = path_bytes?;
    let target = if path_bytes.first() == Some(&b'/') || path_bytes == b"*" {
        path.clone()
    } else {
        let mut target = Vec::with_capacity(path_bytes.len() + 1);
        target.push(b'/');
        target.extend_from_slice(path_bytes);
        Store::from_vec(target)
    };
    debug_assert!(
        target
            .data_opt(buffer)
            .is_some_and(|target| target.first() == Some(&b'/') || target == b"*"),
        "an origin-form target starts with `/`, or is `*` for OPTIONS"
    );
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{h1, Buffer, Kawa, Kind, SliceBuffer, StatusLine};

    /// What [`is_routable`] lets through: a path that starts with `/`, an
    /// empty path, a bare query and the `*` of `OPTIONS *`, the method in any
    /// case; nothing else, `*` under another method included.
    #[test]
    fn only_a_path_that_starts_with_a_slash_is_routable() {
        for (path, method, routable) in [
            ("/", Method::Get, true),
            ("/admin/secret.txt", Method::Get, true),
            ("//admin/secret.txt", Method::Get, true),
            ("", Method::Get, true),
            ("?k=v", Method::Get, true),
            ("?/../admin/secret.txt", Method::Get, true),
            ("*", Method::Options, true),
            ("*", Method::Get, false),
            ("**", Method::Options, false),
            ("*/admin", Method::Options, false),
            ("#/../admin/secret.txt", Method::Get, false),
            ("#/../admin/secret.txt", Method::Options, false),
            ("#", Method::Get, false),
            ("~/../admin/x", Method::Get, false),
            ("\u{e1}/../admin/x", Method::Get, false),
            ("admin/x", Method::Get, false),
            // A method does not make a path routable, and a path starting
            // with `/` is routable under every method.
            ("/", Method::Connect, true),
            ("*", Method::Connect, false),
            ("lolcatho.st:443", Method::Connect, false),
            // kawa reads `*` as the asterisk form whatever the case of the
            // method; the token is kept as sent.
            ("*", Method::new(b"options"), true),
            ("*", Method::new(b"Options"), true),
            ("*", Method::new(b"OPTIONSX"), false),
            ("*", Method::new(b"get"), false),
        ] {
            assert_eq!(
                is_routable(path.as_bytes(), &method),
                routable,
                "{path:?} under {method:?}"
            );
        }
    }

    /// The request line is written with the target that replaces the one the
    /// client sent, once the authority was rewritten. A target that names no
    /// authority, or nothing else, is written as it came.
    #[test]
    fn only_an_absolute_form_becomes_an_origin_form() {
        for (method, sent, written) in [
            ("GET", "http://a.test/x?k=v", "/x?k=v"),
            ("GET", "http://a.test:8080/x", "/x"),
            ("GET", "http://user:pw@a.test/x", "/x"),
            ("GET", "http://a.test//b/../x", "//b/../x"),
            ("GET", "http://a.test", "/"),
            ("GET", "http://a.test?k=v", "/?k=v"),
            ("GET", "http://a.test?", "/?"),
            ("OPTIONS", "http://a.test", "*"),
            ("OPTIONS", "http://a.test/", "/"),
            ("GET", "/x?u=http://a.test/", "/x?u=http://a.test/"),
            ("GET", "//a.test/x", "//a.test/x"),
            ("OPTIONS", "*", "*"),
            ("CONNECT", "a.test:443", "a.test:443"),
            ("connect", "a.test:443", "a.test:443"),
        ] {
            let mut buf = [0; 256];
            let mut kawa = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buf)));
            let request = format!("{method} {sent} HTTP/1.1\r\nHost: a.test\r\n\r\n");
            kawa.storage.space()[..request.len()].copy_from_slice(request.as_bytes());
            kawa.storage.fill(request.len());
            h1::parse(&mut kawa, &mut h1::NoCallbacks);
            assert!(kawa.is_terminated(), "{request}");
            let target = {
                let StatusLine::Request {
                    method, uri, path, ..
                } = &kawa.detached.status_line
                else {
                    unreachable!("a request was parsed")
                };
                origin_form_target(kawa.storage.buffer(), method, uri, path)
            };
            assert_eq!(target.is_some(), sent != written, "{request}");
            if let (Some(target), StatusLine::Request { uri, .. }) =
                (target, &mut kawa.detached.status_line)
            {
                *uri = target;
            }
            kawa.prepare(&mut h1::BlockConverter);
            let sent: Vec<u8> = kawa
                .as_io_slice()
                .iter()
                .flat_map(|slice| slice.to_vec())
                .collect();
            let line = format!("{method} {written} HTTP/1.1\r\n");
            assert!(sent.starts_with(line.as_bytes()), "{request}");
        }
    }
}
