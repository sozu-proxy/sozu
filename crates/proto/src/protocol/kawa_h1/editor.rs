//! H1 request/response header editor.
//!
//! Captures method/authority/path on parse, rewrites hop-by-hop and
//! forwarding headers (`X-Forwarded-*`, `Forwarded`, `Connection`,
//! WebSocket-upgrade signalling, optional `traceparent`), and surfaces the
//! canonical `LogContext` used by the access-log envelope. Acts as the
//! Kawa `ParserCallbacks` implementation for the H1 mux path.

use std::{
    borrow::Cow,
    fmt::Write as _,
    io::Write as _,
    net::{IpAddr, SocketAddr},
    rc::Rc,
    str::from_utf8,
    sync::Arc,
};

/// A header edit of a frontend, captured at routing time so that the emission
/// boundary applies it without touching the `Rc<[HeaderEdit]>` slices of the
/// routing layer. HSTS uses `HeaderEditMode::SetIfAbsent` to preserve the
/// `Strict-Transport-Security` of a backend (RFC 6797 §6.1), and
/// `HeaderEditMode::Set` with `force_replace_backend = true`.
pub use kawa::edit::{HeaderEdit as HeaderEditSnapshot, HeaderEditMode};
/// The names both frontends keep out of a request trailer section, beside
/// [`TRAILER_SPOOF_VECTOR_HEADERS`]: [`HttpContext::filter_request_trailers`]
/// elides them from an H1 chunked section, and `pkawa::handle_trailer`
/// (`crates/proto/src/protocol/mux/pkawa.rs`) from an H2 trailer block
/// (sozu-proxy/sozu#1714), once `kawa::h2::headers::decode_trailers` has refused
/// the connection-specific ones as RFC 9113 §8.2.2 requires.
pub use kawa::field::{TRAILER_FORBIDDEN_FIELDS, is_trailer_forbidden_field};
use kawa::{
    field::{compare_no_case, has_list_element, is_crlf_free, is_tchar, list_elements},
    h1::connection::{
        has_upgrade_fields, is_h2c_protocol, lists_field, merge_connection_options_into_close,
        record_upgrade_offer, requests_upgrade, strip_h2c_upgrade,
        switches_only_to_offered_protocols,
    },
    h1::trailers::{filter_new_trailers, reads_as_request_line},
    response::status_has_no_content,
};
use rusty_ulid::Ulid;
use sozu_command_lib::{
    logging::{CachedTags, LogContext},
    proto::command::ForwardedHeaders,
};

use crate::metrics::names;
use crate::{
    Protocol, RetrieveClusterError,
    pool::Checkout,
    protocol::{
        http::{GenericHttpStream, connection_auth::may_bind_connection, parser::Method},
        pipe::WebSocketContext,
    },
};

/// What one walk over the header lines of a request, as it is forwarded, tells of the
/// connection it leaves on ([`HttpContext::record_sent_request`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SentFields {
    /// An `Upgrade` that is not empty. Beside a `Connection` that lists `upgrade`,
    /// this is `kawa::h1::connection::has_upgrade_fields`.
    has_upgrade: bool,
    lists_upgrade: bool,
    lists_close: bool,
    lists_keep_alive: bool,
    /// Credentials that authenticate the connection, or are in doubt
    /// (`may_bind_connection`).
    may_bind_connection: bool,
}

impl SentFields {
    fn read<'a>(lines: impl Iterator<Item = (&'a [u8], &'a [u8])>) -> Self {
        let mut fields = Self::default();
        for (key, val) in lines {
            if compare_no_case(key, b"connection") {
                fields.lists_upgrade |= has_list_element(val, b"upgrade");
                fields.lists_close |= has_list_element(val, b"close");
                fields.lists_keep_alive |= has_list_element(val, b"keep-alive");
            } else if compare_no_case(key, b"upgrade") {
                fields.has_upgrade |= !val.is_empty();
            } else if compare_no_case(key, b"authorization")
                || compare_no_case(key, b"proxy-authorization")
            {
                fields.may_bind_connection |= may_bind_connection(val);
            }
        }
        fields
    }
}

/// Whether a line of `Connection` in `request` lists `close`.
fn says_close<T: kawa::AsBuffer>(request: &kawa::Kawa<T>) -> bool {
    lists_field(request, b"connection", |val| {
        has_list_element(val, b"close")
    })
}

fn has_body<T: kawa::AsBuffer>(message: &kawa::Kawa<T>) -> bool {
    !matches!(
        message.body_size,
        kawa::BodySize::Empty | kawa::BodySize::Length(0)
    )
}

#[cfg(feature = "opentelemetry")]
fn parse_traceparent(val: &kawa::Store, buf: &[u8]) -> Option<([u8; 32], [u8; 16])> {
    let val = val.data(buf);
    let (version, val) = parse_hex::<2>(val)?;
    if version.as_slice() != b"00" {
        return None;
    }
    let val = skip_separator(val)?;
    let (trace_id, val) = parse_hex::<32>(val)?;
    let val = skip_separator(val)?;
    let (parent_id, val) = parse_hex::<16>(val)?;
    let val = skip_separator(val)?;
    let (_, val) = parse_hex::<2>(val)?;
    val.is_empty().then_some((trace_id, parent_id))
}

#[cfg(feature = "opentelemetry")]
fn parse_hex<const N: usize>(buf: &[u8]) -> Option<([u8; N], &[u8])> {
    let val: [u8; N] = buf.get(..N)?.try_into().unwrap();
    val.iter()
        .all(|c| c.is_ascii_hexdigit())
        .then_some((val, &buf[N..]))
}

#[cfg(feature = "opentelemetry")]
fn skip_separator(buf: &[u8]) -> Option<&[u8]> {
    buf.first().filter(|b| **b == b'-').map(|_| &buf[1..])
}

#[cfg(feature = "opentelemetry")]
fn random_id<const N: usize>() -> [u8; N] {
    use rand::RngExt;
    const CHARSET: &[u8] = b"0123456789abcdef";
    let mut rng = rand::rng();
    let mut buf = [0; N];
    buf.fill_with(|| {
        let n = rng.random_range(0..CHARSET.len());
        CHARSET[n]
    });
    buf
}

#[cfg(feature = "opentelemetry")]
fn build_traceparent(trace_id: &[u8; 32], parent_id: &[u8; 16]) -> [u8; 55] {
    // Pre: the ids are hex (they come from a parsed traceparent or our own
    // hex `random_id`). Hex digits are inherently CR/LF-free, so this also
    // upholds the anti-injection guarantee for the value we splice into the
    // `traceparent` header. Inline (not via `is_crlf_free`) so the release
    // build under `--features opentelemetry` still compiles (HARD RULE 2).
    debug_assert!(
        trace_id.iter().all(u8::is_ascii_hexdigit) && parent_id.iter().all(u8::is_ascii_hexdigit),
        "traceparent ids must be hex (CR/LF-free header value)"
    );
    let mut buf = [0; 55];
    buf[..3].copy_from_slice(b"00-");
    buf[3..35].copy_from_slice(trace_id);
    buf[35] = b'-';
    buf[36..52].copy_from_slice(parent_id);
    buf[52..55].copy_from_slice(b"-01");
    // Post: the value is exactly the `00-<trace>-<parent>-01` shape with the
    // dash separators at the fixed offsets the parser expects.
    debug_assert!(
        buf[2] == b'-' && buf[35] == b'-' && buf[52] == b'-',
        "traceparent must carry dash separators at fixed offsets"
    );
    buf
}

/// Whether `coding`, one element of a `Transfer-Encoding` list, is the chunked
/// transfer coding, in any case. A coding may carry parameters
/// (`token *( OWS ";" OWS transfer-parameter )`, RFC 9112 §7); chunked defines
/// none, and one spelled with them is still a second chunked.
fn is_chunked_coding(coding: &[u8]) -> bool {
    let name = coding
        .split(|byte| *byte == b';')
        .next()
        .unwrap_or_default();
    compare_no_case(name.trim_ascii(), b"chunked")
}

/// Whether some clients take a response of this status for an empty one,
/// whatever its head says. RFC 9110 §15.3.6 forbids content in a 205, but a
/// backend can write some, and RFC 9112 §6.3 frames it like any other, as Sōzu
/// does. Chromium, Apache HttpClient 4 and Ruby's `Net::HTTP` end a 205 at its
/// head, and `Net::HTTP` ends a 305 there too, a status that RFC 9110 §15.4.6
/// deprecates.
fn is_read_as_empty(status: u16) -> bool {
    matches!(status, 205 | 305)
}

/// How many bytes of content the `Content-Range` `value` names, or `None` when
/// it names none: a range that the backend could not satisfy (`bytes */1234`),
/// another unit, or a value that is not valid (RFC 9110 §14.4).
///
/// No rule of RFC 9112 §6.3 ends a message there, but wget and aria2 take this
/// length rather than the one of `Content-Length`, and Ruby's `Net::HTTP` takes
/// it when the response states no other.
fn content_range_length(value: &[u8]) -> Option<usize> {
    // `usize::from_str` alone would also accept a leading `+`.
    let number = |digits: &str| {
        let is_decimal = digits.bytes().all(|byte| byte.is_ascii_digit());
        digits.parse::<usize>().ok().filter(|_| is_decimal)
    };
    let (unit, range) = from_utf8(value).ok()?.split_once(' ')?;
    let (positions, complete) = range.split_once('/')?;
    let (first, last) = positions.split_once('-')?;
    let (first, last) = (number(first)?, number(last)?);
    let is_valid = unit.eq_ignore_ascii_case("bytes")
        && first <= last
        && (complete == "*" || number(complete)? > last);
    if !is_valid {
        return None;
    }
    (last - first).checked_add(1)
}

/// Whether `option`, one element of a `Connection` list, is one Sōzu acts on
/// itself and so forwards as its own: `close` (RFC 9112 §9.6), `keep-alive`
/// (RFC 9112 §9.3, Appendix C.2.2) and `upgrade` (RFC 9110 §7.8), matched
/// without case. `strip_connection_nominated_fields` drops every other one.
fn is_own_connection_option(option: &[u8]) -> bool {
    compare_no_case(option, b"close")
        || compare_no_case(option, b"keep-alive")
        || compare_no_case(option, b"upgrade")
}

/// Whether a `Connection` line is forwarded as the peer spelled it: it lists at
/// least one option and only Sōzu's own (`is_own_connection_option`). The
/// callbacks test it inside a header walk they already make.
fn keeps_connection_line(val: &[u8]) -> bool {
    kawa::h1::connection::keeps_connection_line(val, is_own_connection_option)
}

/// Act as the intermediary RFC 9110 §7.6.1 describes on an HTTP/1.x message
/// with a `Connection` line that `keeps_connection_line` refuses: remove every
/// field its `Connection` lines nominate, and forward `Connection` with only the
/// options Sōzu itself acts on (`is_own_connection_option`).
///
/// Forwarded verbatim, a peer's `Connection` reads as Sōzu's own to the next
/// hop, which then deletes the fields it names. On a request, those are the
/// forwarding headers `HttpContext::on_request_headers` pushes after this strip
/// and the operator's request edits, appended later at routing; on a response,
/// the `Sozu-Id` pushed after it and the response edits and HSTS that
/// `ConnectionH1::poll_write_target` (`crates/proto/src/protocol/mux/h1.rs`) adds after the
/// callback. `strip_h2c_upgrade` and the shutdown merge decide the upgrade.
fn strip_connection_nominated_fields(message: &mut GenericHttpStream) {
    kawa::h1::connection::strip_connection_nominated_fields(message, is_own_connection_option);
}

/// Write the ";for=..;by=.." portion of a Forwarded header into `buf`
/// without heap-allocating a `String`.
///
/// RFC 7239 §6 requires IPv6 literals to be enclosed in square brackets
/// inside a quoted string (the `IP-literal` production is `"[" IPv6address "]"`).
/// Emitting a bare IPv6 like `for="2001:db8::1:8080"` is ambiguous: the
/// trailing `:1:8080` could parse as `::1` + port `8080` or as the literal
/// `:1:8080` with no port. Matches HAProxy's behaviour
/// (`_7239_print_ip6` in `src/http_ext.c`), which is the de-facto reference
/// implementation of RFC 7239 in the proxy world. See sozu issue #1254.
fn write_forwarded_for_by(buf: &mut Vec<u8>, peer_ip: IpAddr, peer_port: u16, public_ip: IpAddr) {
    let before = buf.len();
    buf.extend_from_slice(b";for=\"");
    write_ip_literal(buf, peer_ip);
    buf.push(b':');
    let mut port_buf = itoa::Buffer::new();
    buf.extend_from_slice(port_buf.format(peer_port).as_bytes());
    buf.extend_from_slice(b"\";by=");
    match public_ip {
        IpAddr::V4(_) => {
            let _ = write!(buf, "{public_ip}");
        }
        IpAddr::V6(_) => {
            buf.push(b'"');
            write_ip_literal(buf, public_ip);
            buf.push(b'"');
        }
    }
    // Post: the fragment grew the buffer and the whole appended span is
    // CR/LF-free — it is spliced verbatim into a `Forwarded` header value,
    // so a stray CR/LF would let an attacker-influenced peer address split
    // the header (CWE-93). `peer_ip`/`public_ip` are `IpAddr` and the port
    // is a `u16`, so no untrusted bytes reach here, but the guard pins the
    // anti-injection contract against future edits to this fragment.
    debug_assert!(
        buf.len() > before,
        "the Forwarded ;for=;by= fragment must emit bytes"
    );
    debug_assert!(
        is_crlf_free(&buf[before..]),
        "the Forwarded fragment must be CR/LF-free (anti-injection)"
    );
}

/// Write an `IP-literal` per RFC 3986 §3.2.2 / RFC 7239 §6: IPv4 verbatim,
/// IPv6 wrapped in `[...]`. Caller is responsible for any surrounding quotes
/// required by the embedding syntax (RFC 7239 mandates them for IPv6).
fn write_ip_literal(buf: &mut Vec<u8>, ip: IpAddr) {
    let before = buf.len();
    match ip {
        IpAddr::V4(_) => {
            let _ = write!(buf, "{ip}");
        }
        IpAddr::V6(_) => {
            buf.push(b'[');
            let _ = write!(buf, "{ip}");
            buf.push(b']');
        }
    }
    // Post: a non-empty literal was appended (every IpAddr renders to at
    // least one byte) and the emitted bytes carry no CR/LF — an IpAddr can
    // only render `[0-9a-fA-F:.]` plus the brackets we add, so this is a
    // belt-and-suspenders guard on the value we splice into a header.
    debug_assert!(buf.len() > before, "write_ip_literal must emit bytes");
    debug_assert!(
        is_crlf_free(&buf[before..]),
        "an IP literal spliced into a header must be CR/LF-free"
    );
    // IPv6 is bracketed on both ends; IPv4 is bare (RFC 3986 §3.2.2).
    debug_assert_eq!(
        matches!(ip, IpAddr::V6(_)),
        buf[before] == b'[' && buf[buf.len() - 1] == b']',
        "IPv6 literals are bracketed, IPv4 literals are not"
    );
}

/// Write ", proto=<proto>;for=..;by=.." (the suffix appended to an existing Forwarded value).
fn write_forwarded_suffix(
    buf: &mut Vec<u8>,
    proto: &str,
    peer_ip: IpAddr,
    peer_port: u16,
    public_ip: IpAddr,
) {
    // Pre: `proto` is the proxy-chosen scheme label ("http"/"https"), never
    // attacker-controlled — assert it carries no CR/LF before it is spliced
    // into the `Forwarded` value (anti-injection, CWE-93).
    debug_assert!(
        is_crlf_free(proto.as_bytes()),
        "the proto label spliced into Forwarded must be CR/LF-free"
    );
    let before = buf.len();
    buf.extend_from_slice(b", proto=");
    buf.extend_from_slice(proto.as_bytes());
    write_forwarded_for_by(buf, peer_ip, peer_port, public_ip);
    // Post: the suffix grew the buffer, begins with the `, proto=`
    // separator (so it appends cleanly to an existing value), and the whole
    // appended span is CR/LF-free.
    debug_assert!(
        buf.len() > before + b", proto=".len(),
        "the Forwarded suffix must emit the separator plus a value"
    );
    debug_assert!(
        buf[before..].starts_with(b", proto="),
        "the Forwarded suffix must start with the `, proto=` separator"
    );
    debug_assert!(
        is_crlf_free(&buf[before..]),
        "the Forwarded suffix must be CR/LF-free (anti-injection)"
    );
}

/// The separator a hop is appended to a client-supplied chain with. A
/// rendered hop starts with it, and a synthesised header shares the same
/// rendering from just past it (`kawa::Store::Shared`'s start offset).
const HOP_SEPARATOR: &[u8] = b", ";

/// Whether a listener in `mode` adds the `X-Forwarded-*` family
/// (`X-Forwarded-For`, `-Proto`, `-Port`, and `-Host` on a host rewrite).
pub(crate) fn emits_x_forwarded(mode: ForwardedHeaders) -> bool {
    matches!(mode, ForwardedHeaders::Both | ForwardedHeaders::XForwarded)
}

/// Whether a listener in `mode` adds an RFC 7239 `Forwarded` element.
pub(crate) fn emits_rfc7239(mode: ForwardedHeaders) -> bool {
    matches!(mode, ForwardedHeaders::Both | ForwardedHeaders::Rfc7239)
}

/// Whether a listener in `mode` removes a client-supplied
/// `X-Forwarded-For`, `-Proto`, `-Port` or `-Host`: only `rfc7239` does, so
/// that the backend sees one forwarding family, whose last element Sōzu
/// wrote (RFC 7239 §8.1: the header fields a client sends cannot be
/// trusted).
pub(crate) fn strips_x_forwarded(mode: ForwardedHeaders) -> bool {
    mode == ForwardedHeaders::Rfc7239
}

/// Whether `key` names one of the `X-Forwarded-*` headers the editor
/// manages: the ones `strips_x_forwarded` removes.
fn is_managed_x_forwarded(key: &[u8]) -> bool {
    compare_no_case(key, b"X-Forwarded-For")
        || compare_no_case(key, b"X-Forwarded-Proto")
        || compare_no_case(key, b"X-Forwarded-Port")
        || compare_no_case(key, b"X-Forwarded-Host")
}

/// Whether `a` and `b` are the same header name once case is ignored and
/// `_` is read as `-`, the way CGI and WSGI servers fold a header into the
/// same `HTTP_*` variable (RFC 3875 §4.1.18).
fn same_folded_name(a: &[u8], b: &[u8]) -> bool {
    let fold = |byte: u8| match byte {
        b'_' => b'-',
        other => other.to_ascii_lowercase(),
    };
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| fold(*x) == fold(*y))
}

/// Whether a listener with `elide_client_forwarding_headers` removes a
/// client header named `key`: a header a client sends to pose as a proxy in
/// front of Sōzu. That is `X-Forwarded-Proto`, `X-Forwarded-Port`,
/// `X-Forwarded-Host`, `X-Real-IP` and the listener's correlation header
/// (`correlation`, `Sozu-Id` unless renamed), in any case and with `_` in
/// place of any `-`; and `X-Forwarded-For` written with a `_`, which a CGI
/// or WSGI backend reads as the `X-Forwarded-For` chain Sōzu extends.
/// `X-Forwarded-For` itself, `Forwarded` and `X-Request-Id` are not matched:
/// Sōzu extends the first two and keeps the third on purpose.
fn is_client_forwarding_header(key: &[u8], correlation: &str) -> bool {
    // The chains Sōzu extends are never removed, even under a correlation
    // header renamed after one of them: the option would otherwise cut the
    // chain it is meant to protect.
    if compare_no_case(key, b"X-Forwarded-For") || compare_no_case(key, b"Forwarded") {
        return false;
    }
    [
        b"x-forwarded-proto".as_slice(),
        b"x-forwarded-port",
        b"x-forwarded-host",
        b"x-real-ip",
        correlation.as_bytes(),
    ]
    .iter()
    .any(|name| same_folded_name(key, name))
        || (key.contains(&b'_') && same_folded_name(key, b"x-forwarded-for"))
}

/// Whether `value` is a well-formed RFC 7239 §4 `Forwarded` field value:
///
/// ```text
/// Forwarded         = 1#forwarded-element
/// forwarded-element = [ forwarded-pair ] *( ";" [ forwarded-pair ] )
/// forwarded-pair    = token "=" value
/// value             = token / quoted-string
/// ```
///
/// with `token` and `quoted-string` from RFC 9110 §5.6.2 / §5.6.4. As RFC
/// 9110 §5.6.1 asks of a list recipient, empty list elements and optional
/// whitespace around `,` are accepted; whitespace is also tolerated around
/// `;`. An empty value is an empty list. What matters is that a parser reads
/// the value as a sequence of complete elements, so the element Sōzu appends
/// after a `, ` is read as one of its own: an unclosed quoted-string would
/// swallow it.
fn is_valid_forwarded(value: &[u8]) -> bool {
    let skip_ows = |i: &mut usize| {
        while *i < value.len() && matches!(value[*i], b' ' | b'\t') {
            *i += 1;
        }
    };
    let mut i = 0;
    loop {
        // One forwarded-element: optional pairs separated by `;`.
        loop {
            skip_ows(&mut i);
            if i < value.len() && is_tchar(value[i]) {
                // token "="
                while i < value.len() && is_tchar(value[i]) {
                    i += 1;
                }
                if value.get(i) != Some(&b'=') {
                    return false;
                }
                i += 1;
                // value = token / quoted-string
                match value.get(i) {
                    Some(b'"') => {
                        i += 1;
                        loop {
                            match value.get(i) {
                                None => return false,
                                Some(b'"') => {
                                    i += 1;
                                    break;
                                }
                                Some(b'\\') => match value.get(i + 1) {
                                    Some(&escaped)
                                        if escaped == b'\t'
                                            || escaped == b' '
                                            || (0x21..=0x7e).contains(&escaped)
                                            || escaped >= 0x80 =>
                                    {
                                        i += 2
                                    }
                                    _ => return false,
                                },
                                Some(&byte)
                                    if byte == b'\t'
                                        || byte == b' '
                                        || byte == 0x21
                                        || (0x23..=0x7e).contains(&byte)
                                        || byte >= 0x80 =>
                                {
                                    i += 1
                                }
                                Some(_) => return false,
                            }
                        }
                    }
                    Some(&byte) if is_tchar(byte) => {
                        while i < value.len() && is_tchar(value[i]) {
                            i += 1;
                        }
                    }
                    _ => return false,
                }
            }
            skip_ows(&mut i);
            if value.get(i) == Some(&b';') {
                i += 1;
            } else {
                break;
            }
        }
        match value.get(i) {
            None => return true,
            Some(b',') => i += 1,
            Some(_) => return false,
        }
    }
}

/// The forwarding values of one connection, rendered once from the inputs
/// they depend on and shared by every request that reuses those inputs.
///
/// Neither value depends on the request: the peer and public addresses and
/// the protocol are connection-scoped, so the second and later requests of
/// a keep-alive connection forward them without a heap operation
/// (`kawa::Store::Shared` bumps a reference count). A client-supplied
/// `X-Forwarded-For` or `Forwarded` chain is request-scoped and is never
/// kept here: the rendered hop is appended to a copy of it.
/// `HttpContext::forwarding_hop` renders the values again whenever an input
/// differs from the ones they were rendered from.
#[derive(Debug)]
pub(crate) struct ForwardingHop {
    protocol: Protocol,
    public_address: SocketAddr,
    session_address: Option<SocketAddr>,
    /// The `X-Forwarded-Port` value: the public port.
    port: Rc<[u8]>,
    /// `, <peer ip>`: the hop appended to a client `X-Forwarded-For`; past
    /// `HOP_SEPARATOR`, the value of a synthesised `X-Forwarded-For` and
    /// of `X-Real-IP`. `None` without a peer address.
    x_forwarded_for: Option<Rc<[u8]>>,
    /// `, proto=<proto>;for="<peer>";by=<public>`: the element appended to a
    /// client `Forwarded`; past `HOP_SEPARATOR`, the value of a
    /// synthesised `Forwarded`. `None` without a peer address.
    forwarded: Option<Rc<[u8]>>,
}

impl ForwardingHop {
    /// Render the forwarding values of `protocol`, labelled `proto`, for
    /// the given public and peer addresses.
    fn render(
        protocol: Protocol,
        proto: &str,
        public_address: SocketAddr,
        session_address: Option<SocketAddr>,
    ) -> Self {
        let mut port_buf = itoa::Buffer::new();
        let port = Rc::from(port_buf.format(public_address.port()).as_bytes());
        let (x_forwarded_for, forwarded) = match session_address {
            Some(peer) => {
                // One scratch renders both values, each copied out once at
                // its exact size.
                let mut scratch = Vec::with_capacity(128);
                scratch.extend_from_slice(HOP_SEPARATOR);
                let _ = write!(scratch, "{}", peer.ip());
                let x_forwarded_for = Rc::<[u8]>::from(&scratch[..]);
                scratch.clear();
                write_forwarded_suffix(
                    &mut scratch,
                    proto,
                    peer.ip(),
                    peer.port(),
                    public_address.ip(),
                );
                (Some(x_forwarded_for), Some(Rc::<[u8]>::from(&scratch[..])))
            }
            None => (None, None),
        };
        let hop = Self {
            protocol,
            public_address,
            session_address,
            port,
            x_forwarded_for,
            forwarded,
        };
        // Post: both peer values exist exactly when there is a peer, each
        // starts with the separator and carries a value past it, and every
        // rendered byte is CR/LF-free — they are spliced verbatim into
        // header values (anti-injection, CWE-93).
        debug_assert!(
            hop.x_forwarded_for.is_some() == session_address.is_some()
                && hop.forwarded.is_some() == session_address.is_some(),
            "the peer values are rendered exactly when there is a peer"
        );
        debug_assert!(
            [&hop.x_forwarded_for, &hop.forwarded]
                .into_iter()
                .flatten()
                .all(|value| value.len() > HOP_SEPARATOR.len()
                    && value.starts_with(HOP_SEPARATOR)
                    && is_crlf_free(value)),
            "a rendered hop is the separator followed by a CR/LF-free value"
        );
        debug_assert!(
            !hop.port.is_empty() && hop.port.iter().all(u8::is_ascii_digit),
            "the X-Forwarded-Port value is the rendered public port"
        );
        hop
    }

    /// Whether these values were rendered from exactly these inputs.
    fn renders(
        &self,
        protocol: Protocol,
        public_address: SocketAddr,
        session_address: Option<SocketAddr>,
    ) -> bool {
        self.protocol == protocol
            && self.public_address == public_address
            && self.session_address == session_address
    }
}

/// A synthesised header value: `hop` past its `HOP_SEPARATOR`, shared.
fn synthesised_from_hop(hop: &Rc<[u8]>) -> kawa::Store {
    debug_assert!(
        hop.starts_with(HOP_SEPARATOR),
        "a rendered hop starts with the separator"
    );
    kawa::Store::Shared(hop.clone(), HOP_SEPARATOR.len() as u32)
}

/// A client-supplied chain `client` extended with `hop`, in one allocation
/// of the exact size of the result.
fn extended_chain(client: &[u8], hop: &[u8]) -> kawa::Store {
    let mut value = Vec::with_capacity(client.len() + hop.len());
    value.extend_from_slice(client);
    value.extend_from_slice(hop);
    // Post: the client chain is kept as a prefix, our CR/LF-free hop is
    // appended after it (anti-injection), and the buffer is full, so
    // `kawa::Store::from_vec` keeps it without reallocating.
    debug_assert!(
        value.starts_with(client) && value.len() > client.len(),
        "a client chain is only ever extended"
    );
    debug_assert!(
        is_crlf_free(&value[client.len()..]) && value.len() == value.capacity(),
        "the appended hop is CR/LF-free and the value exactly sized"
    );
    kawa::Store::from_vec(value)
}

/// This is the container used to store and use information about the session from within a Kawa parser callback
#[derive(Debug)]
pub struct HttpContext {
    // ========== Write only
    /// set to false if Kawa finds a "Connection" header with a "close" value in the response,
    /// or if the response is a non-persistent HTTP/1.0 one (RFC 9112 §9.3)
    pub keep_alive_backend: bool,
    /// set to false if Kawa finds a "Connection" header with a "close" value in the request, or
    /// both framings (`request_has_two_framings`), or if the connection of an HTTP/1.0 client is
    /// not to be kept (`client_is_http10`), or if a client may end the response before Sōzu does
    /// (`is_read_as_empty`, `content_range_length`)
    pub keep_alive_frontend: bool,
    /// The request came with both `Content-Length` and `Transfer-Encoding`:
    /// the client connection closes behind its response, which says so
    /// (RFC 9112 §6.1). Set by `on_content_length_overridden`.
    pub(crate) request_has_two_framings: bool,
    /// Trailers of the request went to an HTTP/1.1 backend, whose connection
    /// gets no other request (`ConnectionH1::end_stream`,
    /// `crates/proto/src/protocol/mux/h1.rs`). Set by
    /// `ConnectionH1::poll_write_target`.
    pub(crate) request_has_trailers: bool,
    /// The response came with both framings: its backend connection gets no other
    /// request (`ConnectionH1::end_stream`, `crates/proto/src/protocol/mux/h1.rs`).
    /// Set by `on_content_length_overridden`.
    pub(crate) response_has_two_framings: bool,
    /// Sōzu told the backend that the connection closes behind this request,
    /// which came with a body and the fields of an upgrade: it gets no other
    /// request (`ConnectionH1::end_stream`, `crates/proto/src/protocol/mux/h1.rs`).
    /// Written by `record_upgrade_request` only.
    pub(crate) upgrade_closes_backend: bool,
    /// What the backend was sent lets it close the connection behind its response,
    /// which only should say so (RFC 9112 §9.3, §9.6): a `close`, of the client or
    /// of Sōzu, or an HTTP/1.0 request that does not ask for `keep-alive`. The
    /// request of another client would be lost there. True whenever
    /// `upgrade_closes_backend` is. Written by `record_sent_request` only.
    pub(crate) backend_may_close: bool,
    /// The request or its response names a scheme that authenticates the
    /// connection to the backend, or is in doubt (`may_bind_connection`,
    /// `crates/proto/src/protocol/kawa_h1/connection_auth.rs`): the server may take
    /// whoever writes there next for this client. Known as soon as the
    /// request is (`record_sent_request`), since the first request of a client
    /// can carry its credentials, and whatever the status of the response,
    /// since a 200 can end the exchange (RFC 4559 §5).
    pub(crate) authenticates_connection: bool,
    /// The client speaks HTTP/1.0. Its connection closes behind the response
    /// unless it asked for `keep-alive` and can tell where the response ends
    /// (RFC 9112 §9.3), and it is sent neither an interim response nor chunks
    /// (`ConnectionH1::poll_write_target`, `crates/proto/src/protocol/mux/h1.rs`).
    pub(crate) client_is_http10: bool,
    /// the value of the sticky session cookie in the request
    pub sticky_session_found: Option<String>,
    // ---------- Status Line
    /// the value of the method in the request line
    pub method: Option<Method>,
    /// the value of the authority of the request (in the request line of "Host" header)
    pub authority: Option<String>,
    /// the value of the path in the request line
    pub path: Option<String>,
    /// the value of the status code in the response line
    pub status: Option<u16>,
    /// the value of the reason in the response line: the `'static` phrase
    /// RFC 9110 §15 registers for the status code when the backend sent
    /// exactly that phrase, a copy otherwise (`standard_reason`)
    pub reason: Option<Cow<'static, str>>,
    // ---------- Additional optional data
    /// Value of the `User-Agent` header, as the access log records it
    /// (`logged_value`).
    pub user_agent: Option<String>,
    /// Value of the `x-request-id` header observed (if propagated from the
    /// client/upstream LB) or generated (from `self.id`). Universal correlation
    /// header — populated unconditionally by `on_request_headers` so the access
    /// log can record the value forwarded to the backend, whatever its octets
    /// (`logged_value`). `Rc` because a generated value is the one rendering
    /// of `self.id` that the forwarded `X-Request-Id` and both correlation
    /// headers share (`kawa::Store::Shared`).
    pub x_request_id: Option<Rc<str>>,
    /// Value of the client-supplied `X-Forwarded-For` header as observed
    /// before Sōzu appended its own hop, verbatim but for the octets that
    /// are not UTF-8 (`logged_value`). Captured here, not at
    /// request edit time, so the access log records the upstream-attested
    /// chain even when Sōzu also appends its own peer to the forwarded
    /// header. `None` if the request had no `X-Forwarded-For` header.
    pub xff_chain: Option<String>,

    #[cfg(feature = "opentelemetry")]
    pub otel: Option<sozu_command::logging::OpenTelemetry>,

    // ========== Read only
    /// signals wether Kawa should write a "Connection" header with a "close" value (request and response)
    pub closing: bool,
    /// Whether a soft stop left the connection time for this exchange, its last one: the
    /// answer says so, even when it is a page of the operator. Implies [`Self::closing`].
    pub closes_after_grace: bool,
    /// Connection/session ULID — stable across all requests multiplexed on this
    /// TCP or TLS connection. Used as the first slot in the legacy log-context
    /// bracket `[session req cluster backend]` and emitted into
    /// `ProtobufAccessLog.session_id`.
    pub session_id: Ulid,
    /// Request ULID: the value of the correlation header, named "Sozu-Id" by
    /// default, that Kawa should write (request and response), of a generated
    /// `X-Request-Id` and of `%REQUEST_ID`. Request-scoped: `reset` replaces
    /// it for each keep-alive request, unlike [`Self::session_id`].
    pub id: Ulid,
    pub backend_id: Option<Rc<str>>,
    pub cluster_id: Option<sozu_command_lib::state::ClusterId>,
    /// Configured cluster lifetime that owns this request's labelled metrics.
    /// Captured after routing so successive requests on one H1 keep-alive
    /// connection may belong to successive lifetimes of the same cluster id.
    pub(crate) cluster_metrics_incarnation: crate::metrics::ClusterMetricsCapture,
    /// The client affinity key `Router::plan_connect`
    /// (`crates/proto/src/protocol/mux/router.rs`) derived for this request when its
    /// cluster selects with `HRW` or `MAGLEV`: the hash of the cluster's
    /// `affinity_header` / `affinity_cookie` value, else of the client source
    /// IP. `None` under every other policy. Stored next to `cluster_id` for the
    /// same reason: a replay finds the request's header blocks drained and
    /// reuses the key the first attempt derived.
    pub affinity_key: Option<u64>,
    /// the value of the protocol Kawa should write in the Forwarded headers of the request
    pub protocol: Protocol,
    /// the value of the public address Kawa should write in the Forwarded headers of the request
    pub public_address: SocketAddr,
    /// the value of the session address Kawa should write in the Forwarded headers of the request
    pub session_address: Option<SocketAddr>,
    /// the name of the cookie Kawa should read from the request to get the sticky session
    pub sticky_name: String,
    /// the sticky session that should be used
    /// used to create a "Set-Cookie" header in the response in case it differs from sticky_session_found
    pub sticky_session: Option<String>,
    /// the address of the backend server
    pub backend_address: Option<SocketAddr>,
    /// The TLS Server Name Indication (SNI) hostname negotiated at handshake.
    ///
    /// Populated for HTTPS listeners when the client sent an SNI extension (see
    /// `https.rs::upgrade_handshake`). Used by the routing layer to enforce the
    /// TLS trust boundary against the HTTP `:authority` / `Host` header — without
    /// this check, an attacker holding a valid certificate for tenant A could
    /// open TLS with SNI=A then send requests with `:authority=tenantB` and
    /// reach tenant B's backend (CWE-346 / CWE-444).
    ///
    /// `None` when the listener is plaintext HTTP or the client omitted SNI.
    /// Stored pre-lowercased and without a port for direct exact-match comparison.
    pub tls_server_name: Option<String>,
    /// Snapshot of the SAN set of the certificate Sōzu actually served at
    /// the TLS handshake. Captured once in `https.rs::upgrade_handshake`
    /// from the resolver and frozen for the connection lifetime so H2
    /// stream coalescing (RFC 7540 §9.1.1 / RFC 9113 §9.1.1) accepts any
    /// `:authority` covered by the certificate, with RFC 6125 §6.4.3
    /// wildcard handling. `None` for plaintext listeners, and when no
    /// certificate covered the SNI and the generated one was served: the
    /// router then compares the authority with `tls_server_name` itself.
    /// Never `Some` of an empty list. `Arc` so the snapshot is shared across
    /// every per-stream `HttpContext` without re-allocation.
    pub tls_cert_names: Option<Arc<Vec<String>>>,
    /// Whether the router must reject this request when its authority is
    /// covered by neither `tls_cert_names` nor, when that is `None`,
    /// `tls_server_name` (CWE-346 / CWE-444). Mirrors
    /// `HttpsListenerConfig::strict_sni_binding`. Set from the mux
    /// `Context` at stream creation time (see `Context::create_stream`).
    /// Plaintext listeners still never hit the check because
    /// `tls_server_name` is `None`.
    pub strict_sni_binding: bool,
    /// When `true`, the request-side block walk in `on_request_headers`
    /// strips any client-supplied `X-Real-IP` header before forwarding
    /// (anti-spoofing). Mirrors `HttpListenerConfig::elide_x_real_ip` /
    /// `HttpsListenerConfig::elide_x_real_ip`. Set from the mux `Context`
    /// at stream creation (see `Context::create_stream`); listener-scoped
    /// and never reset across keep-alive requests. Independent of
    /// `send_x_real_ip`. The same flag is plumbed into
    /// `pkawa::handle_trailer` so trailer HEADERS frames cannot bypass
    /// the elision.
    pub elide_x_real_ip: bool,
    /// When `true`, `on_request_headers` injects a proxy-generated
    /// `X-Real-IP` header carrying `session_address.ip()` (post-PROXY-v2
    /// unwrap, i.e. the original client IP). Mirrors
    /// `HttpListenerConfig::send_x_real_ip` /
    /// `HttpsListenerConfig::send_x_real_ip`. Set from the mux `Context`
    /// at stream creation (see `Context::create_stream`); listener-scoped
    /// and never reset across keep-alive requests. Independent of
    /// `elide_x_real_ip`. When `session_address` is `None` (raw socket
    /// without a peer), no header is appended — identical to the
    /// existing X-Forwarded-For / Forwarded synthesis behaviour.
    pub send_x_real_ip: bool,
    /// Which forwarding header family `on_request_headers` adds to the
    /// request. Mirrors `HttpListenerConfig::forwarded_headers` /
    /// `HttpsListenerConfig::forwarded_headers`. Set from the mux `Context`
    /// at stream creation (see `Context::create_stream`); listener-scoped
    /// and never reset across keep-alive requests. Independent of
    /// `elide_x_real_ip` and `send_x_real_ip`: `X-Real-IP` belongs to
    /// neither family. `Both`, the default, is the historical behaviour.
    pub forwarded_headers: ForwardedHeaders,
    /// When `true`, `on_request_headers` removes the forwarding headers a
    /// client sends instead of trusting them: the names
    /// `is_client_forwarding_header` matches. Sōzu's own values are still
    /// added as `forwarded_headers`, `send_x_real_ip` and the correlation
    /// header say. Mirrors
    /// `HttpListenerConfig::elide_client_forwarding_headers` /
    /// `HttpsListenerConfig::elide_client_forwarding_headers`. Set from the
    /// mux `Context` at stream creation (see `Context::create_stream`);
    /// listener-scoped and never reset across keep-alive requests.
    pub elide_client_forwarding_headers: bool,
    /// Most trailer fields an H1 chunked request may carry, elided ones
    /// included; one more makes `HttpContext::filter_request_trailers`
    /// reject the request. Mirrors the listener's `h2_max_header_fields`,
    /// the bound `pkawa::handle_trailer` (`crates/proto/src/protocol/mux/pkawa.rs`)
    /// applies to an H2 trailer block, so both frontends admit the same
    /// number of trailer fields. Set from the mux `Context` at stream
    /// creation (see `Context::create_stream`); listener-scoped and never
    /// reset across keep-alive requests.
    pub max_trailer_fields: u32,
    /// Trailer fields of the current H1 request counted so far by
    /// `HttpContext::filter_request_trailers`. Request-scoped: `reset`
    /// zeroes it, so each pipelined request has its own budget.
    pub trailer_fields: u32,
    /// Negotiated TLS protocol version as a short label (e.g. `"TLSv1.3"`).
    /// Captured from `rustls_version_label` at handshake completion and
    /// propagated from the mux `Context`. `None` for plaintext listeners.
    pub tls_version: Option<&'static str>,
    /// Negotiated TLS cipher suite as a short label (e.g.
    /// `"TLS_AES_128_GCM_SHA256"`). Captured from `rustls_ciphersuite_label`
    /// at handshake completion and propagated from the mux `Context`. `None`
    /// for plaintext listeners.
    pub tls_cipher: Option<&'static str>,
    /// Negotiated ALPN protocol (e.g. `"h2"`, `"http/1.1"`). Captured from
    /// rustls at handshake completion and propagated from the mux `Context`.
    /// `None` for plaintext listeners or when no ALPN was negotiated.
    pub tls_alpn: Option<&'static str>,
    /// Name of the correlation header Sozu injects into every request and
    /// response. Defaults to `"Sozu-Id"` via [`crate::L7ListenerHandler::get_sozu_id_header`].
    /// Populated at stream creation from the listener config's `sozu_id_header`
    /// knob. Stored as an owned `String` so it survives a listener hot-reload
    /// that changes the value.
    pub sozu_id_header: String,
    /// Resolved `Location` URL stashed by the routing layer when a frontend
    /// triggers a redirect (one of the five redirect policies or the legacy
    /// `cluster.https_redirect`). Read by the 301, 302, 303, 307 and 308
    /// answers so the response carries the correct target URL — including
    /// optional `cluster.https_redirect_port` and rewrite-template captures.
    /// `None` when the request is not redirecting.
    pub redirect_location: Option<String>,
    /// `WWW-Authenticate` realm stashed by the routing layer when a
    /// frontend rejects an unauthenticated request (`required_auth = true`
    /// without a valid `Authorization: Basic` header, or
    /// `RedirectPolicy::UNAUTHORIZED`). Read by the default-answer 401
    /// path so the response carries the cluster's configured
    /// `www_authenticate` value. `None` falls back to template default
    /// (header is elided when no realm is configured).
    pub www_authenticate: Option<String>,
    /// Original authority captured before a rewrite-host fired; emitted
    /// back to the backend as `X-Forwarded-Host` so the backend can
    /// reconstruct the public URL even though `:authority` / `Host` was
    /// rewritten on the wire. `None` when no host rewrite happened.
    pub original_authority: Option<String>,
    /// Per-frontend response-side header edits (set/replace/delete)
    /// stashed by the routing layer for the emission boundary in
    /// `mux/h1.rs::writable` and `mux/h2.rs::write_streams` to apply
    /// before `kawa.prepare(...)`. Empty when the frontend has no
    /// response-side header policy. An entry with an empty `val`
    /// deletes the header by name (HAProxy `del-header` parity); a
    /// non-empty `val` set/replaces.
    pub headers_response: Vec<HeaderEditSnapshot>,
    /// Resolved `Retry-After` value (seconds) for an HTTP 429 default
    /// answer. Computed in `Router::plan_connect` when the per-(cluster,
    /// source-IP) connection limit is hit, by folding the cluster's
    /// `retry_after` override over the global default. `None` (or
    /// `Some(0)`) tells the answer engine to omit the `Retry-After`
    /// header entirely — `Retry-After: 0` invites an immediate retry
    /// that defeats the limit. Unused for any other status code.
    pub retry_after_seconds: Option<u32>,
    /// Frontend-supplied template body that overrides the listener /
    /// cluster default for a single request that a redirect policy answers
    /// (301, 302, 303, 307 or 308). Stashed by the routing layer
    /// from `RouteResult::redirect_template` and consumed by
    /// `mux::answers::set_default_answer_with_retry_after`,
    /// which compiles the body via `HttpAnswers::render_inline_redirect` and
    /// renders it with the same `(REDIRECT_LOCATION, ROUTE,
    /// REQUEST_ID)` variable schema as the persistent template chain.
    /// `None` falls back to the cluster / listener default. Unused for
    /// any other status code or for the legacy
    /// `cluster.https_redirect = true` path (which never sets it).
    pub frontend_redirect_template: Option<String>,
    /// Resolved redirect status code stashed by the routing layer when
    /// a frontend's `RedirectPolicy` is one of the redirect variants.
    /// 301 = `Permanent`, 302 = `Found`, 303 = `SeeOther`,
    /// 307 = `TemporaryRedirect`, 308 = `PermanentRedirect`.
    /// `None` falls back to 301 for the legacy
    /// `cluster.https_redirect = true` path. Closes #1009.
    pub redirect_status: Option<u16>,
    /// Access-log tags of the frontend rule that matched this request,
    /// stashed by the routing layer from `RouteResult::tags` (see
    /// `mux/router.rs::route_from_request`) and read back by
    /// `mux/stream.rs::generate_access_log`.
    ///
    /// The matched frontend is the only correct owner of these tags: the
    /// operator configures them per frontend RULE (`*.example.com`,
    /// `/foo.*/.example.com`, a Pre/Post string), while the request only
    /// ever carries a concrete authority. Resolving them here — rather
    /// than by looking the authority up in the listener's
    /// `BTreeMap<String, CachedTags>` — is what makes a wildcard, regex,
    /// ported or differently-cased frontend log its tags at all
    /// (sozu#1379). `Rc` because the same `CachedTags` is shared by every
    /// stream routed to that frontend, and because it must outlive a
    /// frontend removed mid-request.
    ///
    /// `None` until the request is routed, and for a request that matched
    /// no frontend at all.
    pub tags: Option<Rc<CachedTags>>,
    /// The forwarding values rendered for this connection, reused by every
    /// request whose inputs match (`HttpContext::forwarding_hop`).
    /// Connection-scoped: `reset` keeps it. `None` until the first request
    /// is edited.
    pub(crate) forwarding_hop: Option<ForwardingHop>,
    /// The timer that ended this request, logged as the `message` of its
    /// access log. Set by `Mux::timeout_inner`
    /// (`crates/proto/src/protocol/mux/mod.rs`) when it answers or cuts the
    /// request, to one of `client_timeout`,
    /// `client_timeout_during_response`, `backend_timeout` and
    /// `backend_response_timeout`: operators match on them, see the
    /// access-log section of `doc/configure.md`. `None` when no timer ended
    /// the request: `Stream::generate_access_log`
    /// (`crates/proto/src/protocol/mux/stream.rs`) then logs the message of its
    /// caller, such as `H1::Complete`. Request-scoped: `reset` clears it, or
    /// the next request of a connection that a 504 page keeps open would be
    /// logged as timed out too.
    pub access_log_message: Option<&'static str>,
    /// The routed cluster has backends, but none could be selected for this
    /// request — every one failing its health check, backing off after
    /// connection failures, or at its `max_connections` — so Sōzu answered
    /// 503 without contacting one. That is a backend outage or saturation,
    /// not a routing miss: the H2 RST caps count
    /// such a stream as routed to a backend (`routed_to_a_backend`,
    /// `crates/proto/src/protocol/mux/h2.rs`). Request-scoped: `reset` clears it.
    pub backends_unavailable: bool,
    /// The request Sōzu forwarded asked to switch protocols
    /// (`requests_upgrade`): set through `record_sent_request` by
    /// `on_request_headers`, and again by `apply_request_rewrites_and_headers`
    /// (`crates/proto/src/protocol/mux/router.rs`) after operator request-header
    /// edits. `on_response_headers` refuses a 101 unless it is set, so a
    /// backend can never turn a connection it was not asked to upgrade
    /// into a `Pipe` that captures the client's next requests.
    /// Request-scoped: `reset` clears it. Crate-private like
    /// `forwarding_hop`: it is this crate's own record, and no code outside
    /// it may license a 101.
    pub(crate) upgrade_requested: bool,
    /// The protocols the forwarded request offered, when it asks for an
    /// upgrade: the distinct names (`upgrade_protocol_name`, compared
    /// without case) of the elements of its non-elided `Upgrade` lines, in
    /// offer order and at most `MAX_UPGRADE_OFFER_NAMES` of them, each
    /// followed by a comma so `list_elements` reads them as one list. A name
    /// that is not a token, or h2c, is left out: no forwarded 101 can name
    /// it. Empty when the request asks for none. A 101 must name at least
    /// one of them and nothing else (`switches_only_to_offered_protocols`),
    /// so a backend cannot open a tunnel with a 101 that switches to no
    /// protocol the client offered (RFC 9110 §7.8). Written with
    /// `upgrade_requested` by `record_upgrade_request` only, so the two
    /// always describe the same request, and filled only for a request that
    /// asks: no other request allocates for it. Request-scoped: `reset`
    /// clears it, keeping its capacity for the next request of the
    /// connection.
    pub(crate) upgrade_offer: Vec<u8>,
}

/// A ULID in its canonical 26-character Crockford base-32 form, rendered on
/// the stack: `Ulid`'s `Display` allocates a `String` to render it.
fn render_ulid(id: Ulid) -> [u8; 26] {
    const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let value = u128::from(id);
    let mut rendered = [0u8; 26];
    // 26 digits of 5 bits carry 130 bits: the first digit holds the top 3
    // bits of the 128-bit value, every later one the next 5.
    for (index, digit) in rendered.iter_mut().enumerate() {
        let shift = 5 * (25 - index);
        *digit = CROCKFORD[((value >> shift) & 0x1f) as usize];
    }
    // Post: every digit is a Crockford base-32 character, so the rendering
    // is ASCII and CR/LF-free wherever it is spliced into a header.
    debug_assert!(
        rendered.iter().all(|digit| CROCKFORD.contains(digit)),
        "a rendered ULID must only carry Crockford base-32 digits"
    );
    rendered
}

/// The reason phrase RFC 9110 §15 registers for `code`, plus 429 from
/// RFC 6585 §4, or `None` for a code it registers none for.
///
/// `on_response_headers` captures a backend's reason for the access log by
/// reference to this phrase when the two are byte-identical, and copies it
/// otherwise: an older name (`Payload Too Large`), a different case or a
/// custom phrase is recorded verbatim, never normalised.
fn standard_reason(code: u16) -> Option<&'static str> {
    let phrase = match code {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        421 => "Misdirected Request",
        422 => "Unprocessable Content",
        426 => "Upgrade Required",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => return None,
    };
    // Post: a registered phrase is non-empty and CR/LF-free; it is only ever
    // compared with, and logged in place of, identical wire bytes.
    debug_assert!(
        !phrase.is_empty() && is_crlf_free(phrase.as_bytes()),
        "a registered reason phrase is a non-empty single-line token"
    );
    Some(phrase)
}

/// A value of a message as the access log records it: the value itself when
/// it is UTF-8. In any other, each octet that is not part of a character is
/// written `%XX`, as the text format writes each octet that is not printable
/// ASCII (`write_client_value`, `crates/command/src/logging/display.rs`).
///
/// RFC 9110 §5.5 lets a field value hold any octet above 0x7F (obs-text), and
/// Sōzu forwards such a value unchanged. The access log keeps it too, in a
/// form that a protobuf `string` can hold.
fn logged_value(value: &[u8]) -> Cow<'_, str> {
    if let Ok(value) = from_utf8(value) {
        return Cow::Borrowed(value);
    }
    let escaped: usize = value.utf8_chunks().map(|chunk| chunk.invalid().len()).sum();
    debug_assert!(
        escaped > 0,
        "a value that is not UTF-8 holds an octet to escape"
    );
    let length = value.len() + 2 * escaped;
    let mut logged = String::with_capacity(length);
    for chunk in value.utf8_chunks() {
        logged.push_str(chunk.valid());
        for octet in chunk.invalid() {
            write!(logged, "%{octet:02X}").expect("writing to a String never fails");
        }
    }
    debug_assert_eq!(
        logged.len(),
        length,
        "an escape writes one octet in three, and nothing else changes"
    );
    Cow::Owned(logged)
}

/// Whether `kawa` carries a non-elided `Content-Length` whose value is not
/// `1*DIGIT` (RFC 9110 §8.6).
///
/// kawa 0.7.1 read the value with `usize::from_str`, which also accepts one
/// leading `+`, and left the field line in place with its original
/// spelling (CleverCloud/kawa#25). kawa >= 0.7.2 checks `1*DIGIT` itself
/// before the header callback (CleverCloud/kawa#26), so under the locked
/// kawa this helper never finds a non-digit value on a parsed message: it
/// is defense in depth against a kawa regression. Only non-elided lines are
/// judged, because they are the ones the H1 serializer forwards: kawa elides
/// a second line equal to the first, and every Content-Length beside a
/// Transfer-Encoding.
fn has_non_digit_content_length(kawa: &GenericHttpStream) -> bool {
    lists_field(kawa, b"content-length", |val| {
        val.is_empty() || !val.iter().all(u8::is_ascii_digit)
    })
}

/// The store of a correlation-header name: the default `Sozu-Id` — what
/// `L7ListenerHandler::get_sozu_id_header` (`crates/proto/src/lib.rs`) and its
/// `HttpListener` and `HttpsListener` implementations answer when the
/// listener does not rename it — is a `'static` literal and costs nothing; a
/// renamed header is copied.
fn correlation_header_name(name: &str) -> kawa::Store {
    const DEFAULT: &str = "Sozu-Id";
    if name == DEFAULT {
        kawa::Store::Static(DEFAULT.as_bytes())
    } else {
        kawa::Store::from_slice(name.as_bytes())
    }
}

/// Header names a request trailer section may never carry past Sōzu, in
/// lower case. This is the single list shared by both frontends:
/// `pkawa::handle_trailer` (`crates/proto/src/protocol/mux/pkawa.rs`) drops them from
/// an H2 trailer HEADERS frame, and [`HttpContext::filter_request_trailers`]
/// from an H1 chunked trailer section. Both also drop
/// [`TRAILER_FORBIDDEN_FIELDS`] from a request trailer section, and the fields
/// whose value makes a request line of them ([`reads_as_request_line`]).
///
/// RFC 9110 §6.5.1 forbids trailers from carrying fields that affect message
/// routing or request semantics. Each name here is client attribution that
/// Sōzu handles on the header block only: `HttpContext::on_request_headers`
/// replaces, elides or preserves `X-Real-IP` and `X-Request-Id`, and
/// synthesises, extends, removes or passes through `X-Forwarded-For`,
/// `Forwarded`, `X-Forwarded-Proto`, `X-Forwarded-Port` and
/// `X-Forwarded-Host` according to the listener's `forwarded_headers` mode
/// (`apply_request_rewrites_and_headers` in
/// `crates/proto/src/protocol/mux/router.rs` also injects `X-Forwarded-Host` on a
/// host rewrite). A trailer copy would bypass that handling
/// and hand a forged value to any backend that merges trailers into its
/// header view (sozu-proxy/sozu#1689), so they are dropped unconditionally.
pub const TRAILER_SPOOF_VECTOR_HEADERS: [&[u8]; 7] = [
    b"x-real-ip",
    b"x-forwarded-for",
    b"forwarded",
    b"x-request-id",
    b"x-forwarded-proto",
    b"x-forwarded-port",
    b"x-forwarded-host",
];

/// Returns true if `name`, in any case, is one of
/// [`TRAILER_SPOOF_VECTOR_HEADERS`].
pub fn is_trailer_spoof_vector(name: &[u8]) -> bool {
    TRAILER_SPOOF_VECTOR_HEADERS
        .iter()
        .any(|spoofed| compare_no_case(name, spoofed))
}

/// What [`HttpContext::filter_request_trailers`] did to the trailer fields
/// the last parse appended.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TrailerFilterOutcome {
    /// Fields elided because they are in [`TRAILER_SPOOF_VECTOR_HEADERS`].
    pub spoof_vectors: usize,
    /// Fields elided because they are in [`TRAILER_FORBIDDEN_FIELDS`], or
    /// because their line [`reads_as_request_line`].
    pub forbidden: usize,
    /// The trailer section went over `HttpContext::max_trailer_fields`, and
    /// the request was marked in error.
    pub over_limit: bool,
}

impl kawa::h1::ParserCallbacks<Checkout> for HttpContext {
    /// Keep no connection behind a message that carries both `Content-Length`
    /// and `Transfer-Encoding`.
    ///
    /// kawa ends its body by the second and takes the first out, so whoever
    /// reads what Sōzu forwards finds the same end. The peer that it came from
    /// may have found another one. A proxy that read it by its length takes the
    /// bytes behind the last chunk for the rest of it, and Sōzu would take them
    /// for the next message: a request that this proxy never checked, or the
    /// answer to a request sent since (CWE-444). RFC 9112 §6.1 has a server
    /// close the connection behind the response to such a request.
    ///
    /// A response leaves `keep_alive_backend` alone: cleared, it would have a
    /// body cut before its last chunk pass for one that ends with the
    /// connection (`shared::end_stream_decision`,
    /// `crates/proto/src/protocol/mux/shared.rs`).
    fn on_content_length_overridden(&mut self, stream: &GenericHttpStream) {
        match stream.kind {
            kawa::Kind::Request => {
                self.request_has_two_framings = true;
                self.keep_alive_frontend = false;
            }
            kawa::Kind::Response => self.response_has_two_framings = true,
        }
    }

    fn on_headers(&mut self, stream: &mut GenericHttpStream) {
        match stream.kind {
            kawa::Kind::Request => self.on_request_headers(stream),
            kawa::Kind::Response => self.on_response_headers(stream),
        }
    }
}

impl HttpContext {
    /// Creates a new instance
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: Ulid,
        request_id: Ulid,
        protocol: Protocol,
        public_address: SocketAddr,
        session_address: Option<SocketAddr>,
        sticky_name: String,
        sozu_id_header: String,
        elide_x_real_ip: bool,
        send_x_real_ip: bool,
    ) -> Self {
        Self {
            session_id,
            id: request_id,
            backend_id: None,
            cluster_id: None,
            cluster_metrics_incarnation: Default::default(),
            affinity_key: None,

            closing: false,
            closes_after_grace: false,
            keep_alive_backend: true,
            keep_alive_frontend: true,
            request_has_two_framings: false,
            request_has_trailers: false,
            response_has_two_framings: false,
            upgrade_closes_backend: false,
            backend_may_close: false,
            authenticates_connection: false,
            client_is_http10: false,
            protocol,
            public_address,
            session_address,
            sticky_name,
            sticky_session: None,
            sticky_session_found: None,

            method: None,
            authority: None,
            path: None,
            status: None,
            reason: None,
            user_agent: None,
            x_request_id: None,
            xff_chain: None,

            #[cfg(feature = "opentelemetry")]
            otel: Default::default(),

            backend_address: None,
            tls_server_name: None,
            tls_cert_names: None,
            strict_sni_binding: true,
            elide_x_real_ip,
            send_x_real_ip,
            forwarded_headers: ForwardedHeaders::Both,
            elide_client_forwarding_headers: false,
            max_trailer_fields: crate::protocol::mux::H2FloodConfig::default().max_header_fields(),
            trailer_fields: 0,
            tls_version: None,
            tls_cipher: None,
            tls_alpn: None,
            sozu_id_header,
            redirect_location: None,
            www_authenticate: None,
            original_authority: None,
            headers_response: Vec::new(),
            retry_after_seconds: None,
            frontend_redirect_template: None,
            redirect_status: None,
            tags: None,
            forwarding_hop: None,
            access_log_message: None,
            backends_unavailable: false,
            upgrade_requested: false,
            upgrade_offer: Vec::new(),
        }
    }

    /// Record what `request`, as Sōzu forwards it, means for the connection to
    /// the backend: the upgrade it asks for (`Self::record_upgrade_request`),
    /// whether the backend may close behind it (`Self::backend_may_close`), and
    /// whether it authenticates the connection
    /// (`Self::authenticates_connection`). Called by `on_request_headers` once
    /// the h2c strip and the shutdown merge have run, and again by
    /// `apply_request_rewrites_and_headers` (`crates/proto/src/protocol/mux/router.rs`)
    /// after operator request-header edits: what an edit removed was not sent.
    ///
    /// One walk over the fields, without an allocation, unless the request has
    /// an upgrade.
    pub(crate) fn record_sent_request<T: kawa::AsBuffer>(&mut self, request: &mut kawa::Kawa<T>) {
        let fields = SentFields::read(request.header_lines());
        self.record_upgrade_request(request, &fields);
        let is_http10 = matches!(
            request.detached.status_line,
            kawa::StatusLine::Request {
                version: kawa::Version::V10,
                ..
            }
        );
        self.backend_may_close = fields.lists_close
            || self.upgrade_closes_backend
            || (is_http10 && !fields.lists_keep_alive);
        self.authenticates_connection = fields.may_bind_connection;
        // Post: a close that was announced is known, whoever announced it.
        debug_assert!(
            self.backend_may_close || !says_close(request),
            "a backend that was told to close may close"
        );
        // Post: so are credentials that bind the connection.
        debug_assert!(
            self.authenticates_connection
                || !lists_field(request, b"authorization", may_bind_connection),
            "the credentials of a request bind its connection before any response"
        );
    }

    /// Whether the connection to the backend is for this client alone from now on,
    /// `request` being what is forwarded on it: a server that keeps who the client
    /// is with the connection would take the next one for him
    /// (`Self::authenticates_connection`), and one that ignores the body of a GET, a
    /// HEAD or a DELETE, to which RFC 9110 §9.3 gives no meaning, leaves it in front
    /// of the next request (CWE-444). A body that comes with another method, which a
    /// server can ignore too, is not told apart.
    ///
    /// Asked when the request is written: the body of a request in HTTP/2 is not
    /// known yet when `on_request_headers` runs.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no connection is shared between clients yet")
    )]
    pub(crate) fn makes_connection_private<T: kawa::AsBuffer>(
        &self,
        request: &kawa::Kawa<T>,
    ) -> bool {
        debug_assert_eq!(request.kind, kawa::Kind::Request);
        debug_assert!(self.method.is_some(), "a forwarded request has a method");
        let body_may_be_ignored = has_body(request)
            && matches!(
                self.method,
                Some(Method::Get | Method::Head | Method::Delete)
            );
        self.authenticates_connection || body_may_be_ignored
    }

    /// Record whether `request`, of which `fields` was read, asks to switch
    /// protocols (`kawa::h1::connection::requests_upgrade`) and, when it does,
    /// the protocols its `Upgrade` lines offer
    /// (`kawa::h1::connection::record_upgrade_offer`), which a 101 must name
    /// (`Self::on_response_headers`). A request that does not ask
    /// leaves the offer empty and allocates nothing. Only names a forwarded
    /// 101 could switch to are kept, once each and at most
    /// `MAX_UPGRADE_OFFER_NAMES` of them.
    ///
    /// The request is forwarded as the client wrote it, unless it also has a
    /// body: its `Connection` then says `close`, and the backend connection gets
    /// no other request (`Self::upgrade_closes_backend`). The body comes before
    /// the new protocol (RFC 9110 §7.8), but some servers end an upgrade request
    /// at its head and, when they stay in HTTP/1.1, take its body for the next
    /// request, which Sōzu never routed nor checked (CWE-444, CVE-2026-69243 in
    /// aiohttp). Both fields are enough, since such a server may not look at the
    /// version or at the protocol. A server reads no request behind one that says
    /// `close` (RFC 9112 §9.6), and may still agree to the upgrade: what follows
    /// its 101 is not a request.
    fn record_upgrade_request<T: kawa::AsBuffer>(
        &mut self,
        request: &mut kawa::Kawa<T>,
        fields: &SentFields,
    ) {
        let has_both_fields = fields.has_upgrade && fields.lists_upgrade;
        self.upgrade_requested = has_both_fields && requests_upgrade(request);
        self.upgrade_offer.clear();
        if self.upgrade_requested {
            record_upgrade_offer(request, &mut self.upgrade_offer);
        }
        // Post: an offer is recorded only when the request asks.
        debug_assert!(
            self.upgrade_requested || self.upgrade_offer.is_empty(),
            "a request that asks for no upgrade offers nothing"
        );
        debug_assert!(
            has_both_fields || !requests_upgrade(request),
            "a request that asks for an upgrade has both of its fields"
        );

        let announces_close = has_both_fields && has_body(request);
        if announces_close {
            merge_connection_options_into_close(request, false);
        }
        // An edit that takes the `Upgrade` away leaves the close announced
        // before it, unless it takes the `Connection` away too.
        self.upgrade_closes_backend =
            announces_close || (self.upgrade_closes_backend && fields.lists_close);
        // Post: a backend that gets no other request was told so.
        debug_assert!(
            !self.upgrade_closes_backend || says_close(request),
            "the close of the backend connection is announced"
        );
        // Post: the close takes nothing from the upgrade.
        debug_assert_eq!(
            has_both_fields,
            has_upgrade_fields(request),
            "a request keeps its upgrade beside the close"
        );
    }

    pub(crate) fn set_cluster_metrics_incarnation(
        &mut self,
        incarnation: crate::metrics::ClusterMetricsCapture,
    ) {
        self.cluster_metrics_incarnation = incarnation;
    }

    pub(crate) fn cluster_metrics_incarnation(&self) -> crate::metrics::ClusterMetricsCapture {
        self.cluster_metrics_incarnation
    }

    /// Callback for request:
    ///
    /// - edit headers (connection, forwarded, sticky cookie, sozu-id,
    ///   x-request-id, x-real-ip)
    /// - save information:
    ///   - method
    ///   - authority
    ///   - path
    ///   - front keep-alive
    ///   - sticky cookie
    ///   - user-agent
    ///   - x-request-id (preserved if present, else derived from `self.id`)
    fn on_request_headers(&mut self, request: &mut GenericHttpStream) {
        // Editing never drops a block — it only elides in place (key set to
        // Empty, length preserved) or pushes new headers. Snapshot the count
        // so the postcondition can pin "blocks only grow" for the whole edit.
        let blocks_at_entry = request.blocks.len();

        // Defense-in-depth against CL.TE request smuggling (CWE-444, RFC 9110 §7.6 /
        // RFC 9112 §6.1; reopen of #726). kawa leaves every Transfer-Encoding field line
        // in place, so we reason about ALL surviving TE headers rather than its aggregate
        // `body_size`. Reject:
        //   * more than one non-elided TE header  (RFC 9112 §6.1: chunked must be applied
        //     once and be the final coding; several field lines cannot be safely
        //     reconciled here, and forwarding them all hands the backend the combining
        //     problem we just declined to solve), or
        //   * a TE header whose field value does not end in `chunked`, or
        //   * a TE header that lists `chunked` more than once, or
        //   * a TE header in an HTTP/1.0 request, or
        //   * a TE header present while kawa did not adopt chunked framing.
        //
        // WHICH CLAUSE ACTUALLY FIRES, against the kawa this workspace pins (`^0.7.2`,
        // locked at 0.7.2; its Transfer-Encoding handling is 0.7.1's). Read from kawa's
        // `process_headers` (its `src/protocol/h1/parser/mod.rs`), not measured here: kawa resolves the
        // combined Transfer-Encoding BEFORE this callback and, for a REQUEST whose
        // combined final coding is not chunked, errors the parse and returns without
        // calling `callbacks.on_headers` at all (RFC 9112 §6.3). It judges the LAST TE
        // line, per RFC 9110 §5.3 combining, so an earlier `chunked` line can no longer
        // latch chunked framing on its own — that latch was a kawa 0.7.0 shape.
        //   * the COUNT clause is the one that fires on traffic kawa accepted:
        //     `Transfer-Encoding: identity` followed by `Transfer-Encoding: chunked`
        //     combines to a chunked-final coding, so kawa parses it clean, and forwarding
        //     both lines is what we refuse.
        //   * the REPEATED CODING clause fires too: kawa frames `chunked, chunked` on its
        //     final coding, once, as RFC 9112 §6.3 says. A sender MUST NOT apply chunked
        //     twice (§6.1), and forwarding the list leaves the backend to decide what the
        //     first one stands for.
        //   * the HTTP/1.0 clause fires too. Transfer-Encoding came with HTTP/1.1, and
        //     RFC 9112 §6.1 has a recipient treat the framing of an HTTP/1.0 message that
        //     carries it as faulty. kawa frames the body as chunked and leaves the verdict
        //     to its caller. Sōzu used to forward such a request as it came, `HTTP/1.0`
        //     included, on a backend connection it keeps open: a backend that ignores
        //     Transfer-Encoding in HTTP/1.0, as Go's `net/http` does, read an empty body
        //     and, under `Connection: keep-alive`, took the chunks for the next request.
        //     The response side has its own rule: `on_response_headers` closes the
        //     backend behind such a response.
        //   * the other two cannot fire on a request kawa accepted: a surviving TE line is
        //     chunked-final (or kawa already refused the request), and `body_size` is then
        //     Chunked. `chunked, gzip` never reaches this code — kawa refused it. They are
        //     defense in depth against a kawa regression. Keep them; do not describe them
        //     as closing a live hole.
        //
        // OWS IS NOT AMBIGUITY, and this guard must not treat it as one. kawa >=0.7.1
        // trims OWS from every field value at parse time (`trim_ows` in its
        // `parser/primitives.rs`, RFC 9112 §5), so `header.val` here already reads
        // `chunked` for `Transfer-Encoding: chunked\t`: the suffix check passes,
        // `body_size` is Chunked, the request is ACCEPTED — and it reaches the backend
        // spelled `chunked`, with the Content-Length elided. Measured:
        // `test_h1_te_ows_forwarded_canonically` (`crates/testing/e2e/src/tests/h1_security_tests.rs`)
        // sends exactly that request and pins the forwarded bytes. An obfuscated coding
        // over a valid chunked body is legal traffic; refusing it would refuse legal
        // traffic.
        //
        // kawa 0.7.0 is what the suffix check was written against: it framed on the
        // trimmed reading but forwarded the field line verbatim, so a backend that did not
        // itself trim saw neither a coding it recognized nor a Content-Length, and read
        // our chunked body as a pipelined request — a TE.TE desync. 0.7.1 closed that at
        // the source. Do not reintroduce a trailing-OWS rejection here to compensate.
        //
        // The `trailing-tab` / `trailing-space` rows of that module's `TE_SMUGGLING_CASES`
        // still answer 400, for their invalid chunked BODY (`Hello` is not a chunk) and
        // not through this predicate — as that table's own doc comment says. Their 400 is
        // not evidence that this guard rejects an obfuscated coding.
        //
        // The same walk flags a `Connection` line that
        // `strip_connection_nominated_fields` must rewrite, so a request
        // that needs no strip pays no header walk for it.
        let (te_count, te_all_suffix_chunked, te_repeats_chunked, rewrites_connection_line) = {
            const CHUNKED: &[u8] = b"chunked";
            let buf0 = request.storage.buffer();
            let mut te_count = 0usize;
            let mut te_all_suffix_chunked = true;
            let mut te_repeats_chunked = false;
            let mut rewrites_connection_line = false;
            for block in &request.blocks {
                if let kawa::Block::Header(header) = block
                    && !header.is_elided()
                {
                    let key = header.key.data(buf0);
                    if compare_no_case(key, b"transfer-encoding") {
                        let val = header.val.data(buf0);
                        te_count += 1;
                        te_all_suffix_chunked &= val.len() >= CHUNKED.len()
                            && compare_no_case(&val[val.len() - CHUNKED.len()..], CHUNKED);
                        // What precedes the final coding: nothing in most requests.
                        let before = &val[..val.len().saturating_sub(CHUNKED.len())];
                        te_repeats_chunked |= list_elements(before).any(is_chunked_coding);
                    } else if compare_no_case(key, b"connection") {
                        rewrites_connection_line |=
                            !keeps_connection_line(header.val.data_opt(buf0).unwrap_or_default());
                    }
                }
            }
            (
                te_count,
                te_all_suffix_chunked,
                te_repeats_chunked,
                rewrites_connection_line,
            )
        };
        let is_http10 = matches!(
            request.detached.status_line,
            kawa::StatusLine::Request {
                version: kawa::Version::V10,
                ..
            }
        );
        self.client_is_http10 = is_http10;
        if te_count > 1
            || (te_count == 1
                && (is_http10
                    || !te_all_suffix_chunked
                    || te_repeats_chunked
                    || request.body_size != kawa::BodySize::Chunked))
        {
            incr!(names::http::FRONTEND_TE_SMUGGLING);
            warn!(
                "{} rejecting request: ambiguous Transfer-Encoding framing (possible CL.TE request smuggling)",
                self.log_context()
            );
            request
                .parsing_phase
                .error("Transfer-Encoding conflicts with message framing".into());
            return;
        }

        // RFC 9110 §8.6: `Content-Length = 1*DIGIT`, and a sender MUST NOT
        // forward a message whose Content-Length does not match it. kawa
        // 0.7.1 framed `Content-Length: +5` as 5 bytes and left the line to be
        // forwarded as sent: a backend that refuses or re-reads `+5` takes the
        // body for the start of the next request — never routed, never
        // Basic-auth checked (CWE-444, sozu#1652). RFC 9112 §6.3 rule 5 makes
        // it an unrecoverable framing error: 400. kawa >= 0.7.2 refuses every
        // non-digit value before calling back (CleverCloud/kawa#26), so this
        // clause no longer fires on a request kawa accepted: it is defense in
        // depth against a kawa regression — keep it, and do not describe it
        // as closing a live hole. A list of equal values
        // (`5, 5`), which RFC 9110 §8.6 lets a recipient either collapse or
        // reject, is rejected — kawa already refuses it. `005` is `1*DIGIT`
        // and is forwarded as sent, as the H2 path forwards it. Mirrors
        // `RejectReason::DuplicateCl` on the H2 side (`write_regular_header`,
        // `crates/kawa/src/protocol/h2/headers.rs`), which is why this cannot
        // fire for an H2 request.
        if has_non_digit_content_length(request) {
            incr!(names::http::FRONTEND_CONTENT_LENGTH_INVALID);
            warn!(
                "{} rejecting request: Content-Length is not 1*DIGIT (possible request smuggling)",
                self.log_context()
            );
            request
                .parsing_phase
                .error("Content-Length is not 1*DIGIT".into());
            return;
        }

        // RFC 9112 §3.2: a request-target carries no fragment, so it never
        // holds a `#`. kawa admits `#` in the request line and keeps it in the
        // path Sōzu routes on, and the H1 serializer forwards the target as
        // received. The router cuts the query at `?` only, so `GET /panel#`
        // missed an `EQUALS`, an anchored `REGEX` or a `REGEX_PATH` rule for
        // `/panel` and fell to a broader frontend of the same host, skipping
        // that rule's `required_auth` or deny, while a backend that drops the
        // fragment served `/panel`. Refuse it with a 400, before routing. The
        // whole target is judged, not the path, so the absolute form
        // `http://host#/x` is refused too; `%23` is not a fragment and is
        // forwarded as sent. Mirrors `RejectReason::InvalidPath` on the H2
        // side (`kawa::h2::headers::decode_head`, `crates/kawa/src/protocol/h2/headers.rs`),
        // which refuses `#` in `:path` before calling this callback and builds
        // `uri` from that `:path`, which is why this cannot fire for an H2
        // request.
        let target_has_fragment = match &request.detached.status_line {
            kawa::StatusLine::Request { uri, .. } => uri
                .data_opt(request.storage.buffer())
                .is_some_and(|uri| uri.contains(&b'#')),
            kawa::StatusLine::Response { .. } | kawa::StatusLine::Unknown => false,
        };
        if target_has_fragment {
            incr!(names::http::FRONTEND_REQUEST_TARGET_FRAGMENT);
            warn!(
                "{} rejecting request: request-target carries a fragment (`#`)",
                self.log_context()
            );
            request
                .parsing_phase
                .error("request-target carries a fragment".into());
            return;
        }

        // RFC 9110 §9.3.6: CONNECT asks the recipient for a tunnel to the
        // authority in its target. Sōzu sets up no tunnel. It used to forward
        // the request as any other, to the cluster its authority routed to,
        // and to relay the backend's answer as an ordinary response. After a
        // 2xx the client and the backend each believe they hold a tunnel, and
        // no byte of it is relayed: behind a 2xx with no framing Sōzu holds
        // the client's bytes back until the backend closes, and behind a
        // framed one it parses them as a new request. Refuse it with a 400,
        // before routing. The method is compared without case, as kawa's
        // `parse_url` does when it picks the authority form for the target.
        // Mirrors `RejectReason::ConnectMethod` on the H2 side
        // (`kawa::h2::headers::decode_head`, `crates/kawa/src/protocol/h2/headers.rs`),
        // which refuses the block before calling this callback, which is why this
        // cannot fire for an H2 request.
        let method_is_connect = match &request.detached.status_line {
            kawa::StatusLine::Request { method, .. } => method
                .data_opt(request.storage.buffer())
                .is_some_and(|method| compare_no_case(method, b"CONNECT")),
            kawa::StatusLine::Response { .. } | kawa::StatusLine::Unknown => false,
        };
        if method_is_connect {
            incr!(names::http::FRONTEND_CONNECT_METHOD);
            warn!(
                "{} rejecting request: the CONNECT method is not supported",
                self.log_context()
            );
            request
                .parsing_phase
                .error("the CONNECT method is not supported".into());
            return;
        }

        // RFC 9110 §7.6.1: a field the client's `Connection` nominates is
        // for this hop only. Removed here, after the framing checks above
        // (whose fields survive a nomination) and before anything else
        // reads a field, so the sticky cookie, the forwarding walk below,
        // the router's header predicates and Basic auth
        // (`Router::route_from_request`, `crates/proto/src/protocol/mux/router.rs`)
        // and the backend all see one set of fields. Before the walk, not
        // after: the walk records a client
        // `X-Forwarded-For`, `Forwarded`, `X-Forwarded-Proto` or
        // `X-Forwarded-Port` and then skips synthesising Sōzu's own, which
        // an elision afterwards would leave the request without. Only
        // `close`, `keep-alive` and `upgrade` are forwarded in `Connection`,
        // so a next hop that honours it cannot delete the forwarding headers
        // pushed below or the operator's request edits, appended at routing.
        // Flagged by the Transfer-Encoding walk above: a request whose
        // `Connection` lists only those options, or that has none, skips it.
        debug_assert_eq!(
            rewrites_connection_line,
            lists_field(request, b"connection", |val| !keeps_connection_line(val)),
            "the framing walk flags every Connection line to rewrite"
        );
        if rewrites_connection_line {
            strip_connection_nominated_fields(request);
        }

        let buf = request.storage.mut_buffer();

        // Captures the request line
        if let kawa::StatusLine::Request {
            method,
            authority,
            path,
            ..
        } = &request.detached.status_line
        {
            self.method = method.data_opt(buf).map(Method::new);
            self.authority = authority
                .data_opt(buf)
                .and_then(|data| from_utf8(data).ok())
                .map(ToOwned::to_owned);
            self.path = path
                .data_opt(buf)
                .and_then(|data| from_utf8(data).ok())
                .map(ToOwned::to_owned);
        }

        // A request with neither Content-Length nor Transfer-Encoding has no
        // body, whatever its method or version (RFC 9112 §6.3 rule 7);
        // close-delimited framing (rule 8) is for responses only. kawa 0.7.1
        // did not make that distinction: `kawa::h1::parse` mapped
        // `BodySize::Empty` to `ParsingPhase::Body` for both kinds, and that
        // arm takes every byte left in the buffer. A request pipelined behind
        // this one would then be forwarded raw as its "body" to this
        // request's backend: never routed, never Basic-auth checked, without
        // `Sozu-Id` or `X-Forwarded-*` (CWE-444, sozu#1650). End it here
        // instead, so the flags block kawa pushes right after this callback
        // carries `end_stream`, and the next request stays unparsed for its
        // own turn.
        //
        // kawa >= 0.7.2 applies rule 7 itself (CleverCloud/kawa#27): it maps
        // `BodySize::Empty` to `ParsingPhase::Terminated` for a request before
        // calling back, so this branch no longer fires on the H1 path. It is
        // defense in depth against a kawa regression — keep it.
        //
        // The `ParsingPhase::Body` conjunct is what confines this to kawa's
        // H1 parser, which set that phase before calling back (kawa 0.7.1).
        // `kawa::h2::headers::decode_head` calls this same callback for an H2 request
        // while its `body_size` is still `Empty` and its phase still the
        // initial one, then frames a request whose DATA follows as chunked
        // unless the callback terminated it: `Empty` alone would drop that
        // body. Pinned by `an_h2_request_is_left_for_pkawa_to_frame`.
        if request.parsing_phase == kawa::ParsingPhase::Body
            && request.body_size == kawa::BodySize::Empty
        {
            request.parsing_phase = kawa::ParsingPhase::Terminated;
        }

        let public_port = self.public_address.port();
        let proto = match self.protocol {
            Protocol::HTTP => "http",
            Protocol::HTTPS => "https",
            _ => unreachable!(),
        };

        // `proto` is the proxy-resolved scheme label, sourced from the
        // listener protocol (never from request bytes). The match above
        // already rejects anything but HTTP/HTTPS; pin that it is one of the
        // two CR/LF-free literals we splice into forwarding headers.
        debug_assert!(
            proto == "http" || proto == "https",
            "proto must be the http/https scheme label"
        );

        // Find and remove the sticky_name cookie
        // if found its value is stored in sticky_session_found
        for cookie in &mut request.detached.jar {
            let key = cookie.key.data(buf);
            if key == self.sticky_name.as_bytes() {
                let val = cookie.val.data(buf);
                self.sticky_session_found = from_utf8(val).ok().map(ToOwned::to_owned);
                cookie.elide();
                // Post: the matched sticky cookie is gone from the forwarded
                // jar so the backend never sees Sōzu's own session cookie.
                debug_assert!(
                    cookie.is_elided(),
                    "the matched sticky cookie must be elided after capture"
                );
            }
        }

        // If found:
        // - set keep_alive_frontend to false if Connection lists "close"
        //   (RFC 9110 §7.6.1, RFC 9112 §9.6), as on the response side,
        //   shutting down or not
        // - note a "keep-alive" option (HTTP/1.0)
        // - remove Proxy-Connection
        // - update value of X-Forwarded-Proto
        // - update value of X-Forwarded-Port
        // - store X-Forwarded-For
        // - store Forwarded
        // - store User-Agent
        let forwarded_headers = self.forwarded_headers;
        let emits_x_forwarded = emits_x_forwarded(forwarded_headers);
        let emits_rfc7239 = emits_rfc7239(forwarded_headers);
        let strips_x_forwarded = strips_x_forwarded(forwarded_headers);
        // A mode that strips the client X-Forwarded-* family never adds it.
        debug_assert!(
            !(strips_x_forwarded && emits_x_forwarded),
            "a mode that strips X-Forwarded-* must not emit it"
        );
        let mut asks_keep_alive = false;
        let mut x_for = None;
        let mut forwarded = None;
        let mut has_x_port = false;
        let mut has_x_proto = false;
        let mut has_x_request_id = false;
        #[cfg(feature = "opentelemetry")]
        let mut traceparent: Option<&mut kawa::Pair> = None;
        #[cfg(feature = "opentelemetry")]
        let mut tracestate: Option<&mut kawa::Pair> = None;
        for block in &mut request.blocks {
            match block {
                kawa::Block::Header(header) if !header.is_elided() => {
                    let key = header.key.data(buf);
                    if compare_no_case(key, b"connection") {
                        let val = header.val.data(buf);
                        self.keep_alive_frontend &= !has_list_element(val, b"close");
                        asks_keep_alive |= has_list_element(val, b"keep-alive");
                    } else if compare_no_case(key, b"proxy-connection") {
                        // RFC 9110 §7.6.1 has an intermediary remove it. Some
                        // servers read it as `Connection`, with an `upgrade`
                        // that `record_sent_request` would not see.
                        header.elide();
                    } else if self.elide_client_forwarding_headers
                        && is_client_forwarding_header(key, &self.sozu_id_header)
                    {
                        // A listener clients reach directly: whatever they
                        // send under these names is their own claim, not an
                        // earlier proxy's, so it is removed instead of
                        // trusted (RFC 7239 §8.1). With it gone, the
                        // walk below sees no client X-Forwarded-Proto or
                        // -Port and Sōzu adds its own, as `forwarded_headers`
                        // says; `send_x_real_ip` and the correlation header
                        // are added after the walk as usual.
                        incr!(names::http::CLIENT_FORWARDING_HEADER_ELIDED);
                        header.elide();
                        debug_assert!(
                            header.is_elided(),
                            "a client forwarding header must be elided when the listener says so"
                        );
                    } else if strips_x_forwarded && is_managed_x_forwarded(key) {
                        // `rfc7239`: a client X-Forwarded-For, -Proto,
                        // -Port or -Host is removed, not trusted. The
                        // X-Forwarded-For value is still recorded for the
                        // access log, which keeps what the client attested.
                        if compare_no_case(key, b"X-Forwarded-For") {
                            self.xff_chain = header
                                .val
                                .data_opt(buf)
                                .map(|data| logged_value(data).into_owned());
                        }
                        header.elide();
                        // Post: the client value never reaches the backend.
                        debug_assert!(
                            header.is_elided(),
                            "a client X-Forwarded-* header must be elided in rfc7239 mode"
                        );
                    } else if !emits_x_forwarded
                        && (compare_no_case(key, b"X-Forwarded-Proto")
                            || compare_no_case(key, b"X-Forwarded-Port"))
                    {
                        // `none`: Sōzu takes no stance on a client
                        // X-Forwarded-Proto or -Port — it neither trusts nor
                        // replaces them, so they pass through as sent.
                        debug_assert!(
                            forwarded_headers == ForwardedHeaders::None,
                            "only `none` passes a client X-Forwarded-Proto/-Port through"
                        );
                    } else if compare_no_case(key, b"X-Forwarded-Proto") {
                        has_x_proto = true;
                        // header.val = kawa::Store::Static(proto.as_bytes());
                        incr!(names::http::TRUSTING_X_PROTO);
                        let val = header.val.data(buf);
                        if !compare_no_case(val, proto.as_bytes()) {
                            incr!(names::http::TRUSTING_X_PROTO_DIFF);
                            debug!(
                                "{} Trusting X-Forwarded-Proto for {:?} even though {:?} != {}",
                                self.log_context(),
                                self.authority,
                                val,
                                proto
                            );
                        }
                    } else if compare_no_case(key, b"X-Forwarded-Port") {
                        has_x_port = true;
                        // header.val = kawa::Store::from_string(public_port.to_string());
                        incr!(names::http::TRUSTING_X_PORT);
                        let val = header.val.data(buf);
                        let mut port_buf = itoa::Buffer::new();
                        let expected = port_buf.format(public_port);
                        if !compare_no_case(val, expected.as_bytes()) {
                            incr!(names::http::TRUSTING_X_PORT_DIFF);
                            debug!(
                                "{} Trusting X-Forwarded-Port for {:?} even though {:?} != {}",
                                self.log_context(),
                                self.authority,
                                val,
                                expected
                            );
                        }
                    } else if compare_no_case(key, b"X-Forwarded-For") {
                        // Snapshot the upstream-attested chain before we
                        // potentially append our own peer below — the access
                        // log records the value the client/upstream LB
                        // forwarded, not the rewritten value Sōzu emits.
                        self.xff_chain = header
                            .val
                            .data_opt(buf)
                            .map(|data| logged_value(data).into_owned());
                        x_for = Some(header);
                    } else if compare_no_case(key, b"X-Real-IP") && self.elide_x_real_ip {
                        // Anti-spoofing: a client cannot supply its own
                        // `X-Real-IP` and have it reach the backend. The
                        // proxy-injected value (when `send_x_real_ip` is
                        // also set) is appended after this loop. Trailer
                        // fields bypass this callback; they are covered by
                        // `TRAILER_SPOOF_VECTOR_HEADERS`, dropped from H2
                        // trailer HEADERS frames by `pkawa::handle_trailer`
                        // and from H1 chunked trailers by
                        // `HttpContext::filter_request_trailers`.
                        debug_assert!(
                            self.elide_x_real_ip,
                            "X-Real-IP is only elided when anti-spoofing is enabled"
                        );
                        header.elide();
                        // Post: the spoofable client value is stripped before
                        // forwarding (anti-spoofing invariant, CWE-348).
                        debug_assert!(
                            header.is_elided(),
                            "client X-Real-IP must be elided when elide_x_real_ip is set"
                        );
                    } else if compare_no_case(key, b"Forwarded") {
                        if emits_rfc7239
                            && !is_valid_forwarded(header.val.data_opt(buf).unwrap_or_default())
                        {
                            // A malformed client chain cannot be extended:
                            // an unclosed quoted-string would swallow the
                            // element appended after it. RFC 7239 §4 lets a
                            // proxy remove the field; the element Sōzu adds
                            // then goes to an earlier well-formed line or a
                            // synthesised one, so it is always parseable
                            // and last. The counter is the operator-visible
                            // trace of the removal; the log stays at debug.
                            incr!(names::http::FORWARDED_MALFORMED_ELIDED);
                            debug!(
                                "{} eliding a malformed client Forwarded header",
                                self.log_context()
                            );
                            header.elide();
                            debug_assert!(
                                header.is_elided(),
                                "a malformed client Forwarded must be elided"
                            );
                        } else {
                            forwarded = Some(header);
                        }
                    } else if compare_no_case(key, b"User-Agent") {
                        self.user_agent = header
                            .val
                            .data_opt(buf)
                            .map(|data| logged_value(data).into_owned());
                    } else if compare_no_case(key, b"X-Request-Id") {
                        // RFC: not standardized, but the de-facto correlation
                        // header used by Envoy/HAProxy/most LBs. Preserve the
                        // client-supplied value verbatim — overwriting it
                        // breaks end-to-end request tracing.
                        has_x_request_id = true;
                        self.x_request_id = header
                            .val
                            .data_opt(buf)
                            .map(|data| Rc::from(logged_value(data)));
                    } else {
                        #[cfg(feature = "opentelemetry")]
                        if compare_no_case(key, b"traceparent") {
                            if let Some(hdr) = traceparent {
                                hdr.elide();
                            }
                            traceparent = Some(header);
                        } else if compare_no_case(key, b"tracestate") {
                            if let Some(hdr) = tracestate {
                                hdr.elide();
                            }
                            tracestate = Some(header);
                        }
                    }
                }
                _ => {}
            }
        }

        // RFC 9112 §9.3: an HTTP/1.0 connection persists only when its client
        // asks for it. Without the option the client waits for the close, and
        // may take it for the end of the response. A backend that speaks
        // HTTP/1.1 sees the version of the request and closes too; one that
        // speaks HTTP/2, or keeps its connection all the same, does not.
        self.keep_alive_frontend &= !is_http10 || asks_keep_alive;

        #[cfg(feature = "opentelemetry")]
        let (otel, has_traceparent) = {
            let mut otel = sozu_command_lib::logging::OpenTelemetry::default();
            let tp = traceparent
                .as_ref()
                .and_then(|hdr| parse_traceparent(&hdr.val, buf))
                .map(|(trace_id, parent_id)| (trace_id, Some(parent_id)));
            // Remove tracestate if no traceparent is present
            if let (None, Some(tracestate)) = (tp, tracestate) {
                tracestate.elide();
            }
            let (trace_id, parent_id) = tp.unwrap_or_else(|| (random_id(), None));
            otel.trace_id = trace_id;
            otel.parent_span_id = parent_id;
            otel.span_id = random_id();
            // Modify header if present
            if let Some(id) = &mut traceparent {
                let new_val = build_traceparent(&otel.trace_id, &otel.span_id);
                id.val.modify(buf, &new_val);
            }
            (otel, traceparent.is_some())
        };

        // The connection's forwarding values, rendered by its first request
        // and shared by the next ones: a reference-count bump each, never a
        // copy (`HttpContext::forwarding_hop`).
        let (port_hop, x_forwarded_for_hop, forwarded_hop) = {
            let hop = self.forwarding_hop(proto);
            (
                hop.port.clone(),
                hop.x_forwarded_for.clone(),
                hop.forwarded.clone(),
            )
        };

        // If session_address is set:
        // - append its ip address to the list of "X-Forwarded-For" if it was found, creates it if not
        // - append "proto=[PROTO];for=[PEER];by=[PUBLIC]" to the list of "Forwarded" if it was found, creates it if not
        if let (Some(x_forwarded_for_hop), Some(forwarded_hop)) =
            (x_forwarded_for_hop, forwarded_hop)
        {
            let has_x_for = x_for.is_some();
            let has_forwarded = forwarded.is_some();

            // A client-supplied chain is request-scoped: it is extended into
            // one exact-size copy (`extended_chain`), never kept. A mode
            // that does not emit a family leaves its client chain as sent
            // (`rfc7239` elided the X-Forwarded-For lines in the walk above).
            if emits_x_forwarded && let Some(header) = x_for {
                header.val = extended_chain(header.val.data(buf), &x_forwarded_for_hop);
            }
            if emits_rfc7239 && let Some(header) = &mut forwarded {
                header.val = extended_chain(header.val.data(buf), &forwarded_hop);
            }

            if emits_x_forwarded && !has_x_for {
                let blocks_before = request.blocks.len();
                request.push_block(kawa::Block::Header(kawa::Pair {
                    key: kawa::Store::Static(b"X-Forwarded-For"),
                    val: synthesised_from_hop(&x_forwarded_for_hop),
                }));
                debug_assert_eq!(
                    request.blocks.len(),
                    blocks_before + 1,
                    "creating X-Forwarded-For must push exactly one block"
                );
            }
            if emits_rfc7239 && !has_forwarded {
                let blocks_before = request.blocks.len();
                request.push_block(kawa::Block::Header(kawa::Pair {
                    key: kawa::Store::Static(b"Forwarded"),
                    val: synthesised_from_hop(&forwarded_hop),
                }));
                debug_assert_eq!(
                    request.blocks.len(),
                    blocks_before + 1,
                    "creating Forwarded must push exactly one block"
                );
            }

            // Inject a proxy-generated `X-Real-IP` header carrying the
            // peer IP (post-PROXY-v2 unwrap, so the original client IP
            // even when the upstream presented PROXY-v2). Folded into the
            // peer arm so missing peers (raw socket, no PROXY-v2) skip the
            // injection silently — identical to the X-Forwarded-For /
            // Forwarded synthesis behaviour above. `X-Real-IP` belongs to
            // neither forwarding family, so `forwarded_headers` never gates
            // it: the hop is rendered in every mode. It shares the
            // X-Forwarded-For rendering of the peer. Any client-supplied
            // `X-Real-IP` was either elided in the block walk (if
            // `elide_x_real_ip` is on) or passes through; this header is
            // appended last so order in the resulting block list is
            // deterministic for tests.
            if self.send_x_real_ip {
                let blocks_before = request.blocks.len();
                request.push_block(kawa::Block::Header(kawa::Pair {
                    key: kawa::Store::Static(b"X-Real-IP"),
                    val: synthesised_from_hop(&x_forwarded_for_hop),
                }));
                debug_assert_eq!(
                    request.blocks.len(),
                    blocks_before + 1,
                    "injecting X-Real-IP must push exactly one block"
                );
            }
        }

        #[cfg(feature = "opentelemetry")]
        {
            if !has_traceparent {
                let val = build_traceparent(&otel.trace_id, &otel.span_id);
                request.push_block(kawa::Block::Header(kawa::Pair {
                    key: kawa::Store::Static(b"traceparent"),
                    val: kawa::Store::from_slice(&val),
                }));
            }
            self.otel = Some(otel);
        }

        if emits_x_forwarded && !has_x_port {
            request.push_block(kawa::Block::Header(kawa::Pair {
                key: kawa::Store::Static(b"X-Forwarded-Port"),
                val: kawa::Store::Shared(port_hop, 0),
            }));
        }
        if emits_x_forwarded && !has_x_proto {
            request.push_block(kawa::Block::Header(kawa::Pair {
                key: kawa::Store::Static(b"X-Forwarded-Proto"),
                val: kawa::Store::Static(proto.as_bytes()),
            }));
        }
        // A shutting-down Sōzu closes the client connection after this
        // response (`ConnectionH1::handle_write`, `crates/proto/src/protocol/mux/h1.rs`),
        // so the request announces the close too. Only Sōzu's own options
        // are left to merge with it (`strip_connection_nominated_fields`,
        // above). It refuses a protocol upgrade, which would begin a tunnel
        // in a worker that stops: at once, or after what is left of the
        // listener's `drain_timeout_seconds`. Dropping the `upgrade`
        // option with its `Upgrade` field lets the backend answer in
        // HTTP/1.1, which it always may (RFC 9110 §7.8), and the client
        // retry the upgrade on a new connection.
        // The h2c upgrade is stripped first, shutting down or not; its
        // `http2-settings` option already went with the nominated fields
        // above, so no merge can keep it.
        strip_h2c_upgrade(request);
        if self.closing {
            merge_connection_options_into_close(request, true);
        }
        // Read after the shutdown merge above, which may have withdrawn the
        // upgrade: what is recorded is what the backend is asked, with the
        // protocols it is offered.
        self.record_sent_request(request);
        debug_assert!(
            !(self.closing && self.upgrade_requested),
            "a shutting-down request must never ask for an upgrade"
        );
        // Inject "X-Request-Id" derived from the request ULID when the client
        // (or upstream LB) did not already supply one. When already present,
        // the header is left untouched in the block list — preserving the
        // client-supplied value end-to-end is the whole point of this header.
        // Either way, `self.x_request_id` is populated so the access log
        // records the exact value forwarded to the backend.
        if has_x_request_id {
            incr!(names::http::X_REQUEST_ID_PROPAGATED);
        } else {
            // The one rendering of `self.id` this request allocates: the
            // forwarded header, the access log and both correlation headers
            // share it (`Self::shared_id`).
            let rendered = render_ulid(self.id);
            let value: Rc<str> = Rc::from(from_utf8(&rendered).expect("a rendered ULID is ASCII"));
            // The generated id is a ULID rendering — Crockford base-32, so
            // CR/LF-free by construction.
            debug_assert!(
                is_crlf_free(value.as_bytes()),
                "the generated X-Request-Id must be CR/LF-free"
            );
            request.push_block(kawa::Block::Header(kawa::Pair {
                key: kawa::Store::Static(b"X-Request-Id"),
                val: kawa::Store::Shared(Rc::<[u8]>::from(value.clone()), 0),
            }));
            self.x_request_id = Some(value);
            incr!(names::http::X_REQUEST_ID_GENERATED);
        }
        // Either branch leaves the forwarded value recorded for the access
        // log so it matches exactly what the backend receives.
        debug_assert!(
            self.x_request_id.is_some(),
            "on_request_headers must record the forwarded X-Request-Id"
        );

        // Create a custom correlation header (defaults to "Sozu-Id", can be
        // renamed via the `sozu_id_header` listener config knob).
        let blocks_before_sozu_id = request.blocks.len();
        request.push_block(kawa::Block::Header(kawa::Pair {
            key: correlation_header_name(&self.sozu_id_header),
            val: kawa::Store::Shared(self.shared_id(), 0),
        }));
        debug_assert_eq!(
            request.blocks.len(),
            blocks_before_sozu_id + 1,
            "the Sozu-Id correlation header must be pushed exactly once"
        );

        // Postcondition: the whole edit only ever added or elided headers —
        // the block count is monotonically non-decreasing (a removed header
        // is elided in place, never popped), so the backend never loses a
        // header it should have seen.
        debug_assert!(
            request.blocks.len() >= blocks_at_entry,
            "header editing must never drop a block from the request"
        );
        // Postcondition: `rfc7239` forwards no X-Forwarded-* header the
        // editor manages, client-supplied or synthesised.
        debug_assert!(
            !strips_x_forwarded
                || request.blocks.iter().all(|block| match block {
                    kawa::Block::Header(header) if !header.is_elided() =>
                        !is_managed_x_forwarded(header.key.data(request.storage.buffer())),
                    _ => true,
                }),
            "rfc7239 mode must forward no X-Forwarded-For/-Proto/-Port/-Host"
        );
    }

    /// Callback for response:
    ///
    /// - edit headers (connection, set-cookie, sozu-id)
    /// - forward an HTTP/1.0 response as HTTP/1.1 (RFC 9110 §6.2)
    /// - save information:
    ///   - status code
    ///   - reason
    ///   - back keep-alive (cleared by `Connection: close`, by a
    ///     close-delimited body of any version, and by a non-persistent
    ///     HTTP/1.0 response)
    fn on_response_headers(&mut self, response: &mut GenericHttpStream) {
        // Like the request path, response editing only adds or elides — pin
        // the entry count so the postcondition can assert "blocks only grow".
        let blocks_at_entry = response.blocks.len();

        // The response mirror of the request's Content-Length clause: a
        // proxy that receives an invalid Content-Length MUST discard the
        // response and answer 502 (RFC 9112 §6.3 rule 5). Failing the parse
        // here does that: `ConnectionH1::handle_read` ends the backend stream,
        // and `shared::end_stream_decision` answers the client 502 since no
        // byte of the response was consumed. Checked before the 204/304/1xx
        // override of `body_size`, which leaves the field line in place.
        // kawa >= 0.7.2 already fails such a response before calling back
        // (CleverCloud/kawa#26) — the same 502 through the same path — so
        // this clause is defense in depth against a kawa regression.
        if has_non_digit_content_length(response) {
            incr!(names::http::BACKEND_CONTENT_LENGTH_INVALID);
            warn!(
                "{} rejecting response: Content-Length is not 1*DIGIT",
                self.log_context()
            );
            response
                .parsing_phase
                .error("Content-Length is not 1*DIGIT".into());
            return;
        }

        // A 101 switches the rest of the client connection to whatever the
        // backend speaks: `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`)
        // answers it with `MuxResult::Upgrade`, and `HttpSession::upgrade_mux`
        // (`crates/proto/src/http.rs`) / `HttpsSession::upgrade_mux` (`crates/proto/src/https.rs`)
        // hand the session to a `Pipe` that forwards every later client byte
        // to this backend, unrouted. RFC 9110 §7.8 lets a server send 101
        // only to a request that asked for it (`requests_upgrade`); one that
        // answers 101 to anything else — a plain GET, an HTTP/1.0 request, an
        // `Upgrade` its `Connection` does not nominate, any H2 request (RFC
        // 9113 §8.6 has no 101) — would otherwise capture the client's next
        // requests, whatever their host, cluster or cookies, past routing,
        // header editing, `strict_sni_binding` and the access log. Such a
        // response is invalid: failing the parse here, before the status is
        // captured, takes the same path as the Content-Length clause above —
        // `ConnectionH1::handle_read` ends the backend stream and closes that
        // connection, whose protocol state is now unknown, and
        // `shared::end_stream_decision` answers the client 502. No byte of
        // the 101 has reached the client by then: the H1 frontend's
        // `ConnectionH1::poll_write_target` holds a head back until its parse
        // completes, and the H2 frontend's `ConnectionH2::write_streams`
        // (`crates/proto/src/protocol/mux/h2.rs`) prepares nothing before the main
        // phase. An interim response forwarded before the 101 was cleared
        // with what it had consumed, so the 502 follows it as the final
        // response. The H2-backend twin is the `101` refusal of
        // `pkawa::handle_header` (`crates/proto/src/protocol/mux/pkawa.rs`).
        //
        // A 101 whose `Upgrade` lists h2c (`is_h2c_protocol`) is refused
        // too, even to a request that asked: it can only answer an h2c
        // offer, and Sōzu never forwards one (`strip_h2c_upgrade`), so it is
        // unsolicited by construction. A client's lenient spelling of h2c
        // that the whole-element match leaves in place (`"h2c"`, `h2c;q=1`,
        // `websocket h2c`), or an operator edit offering h2c beside another
        // protocol, makes the request ask; a backend that switched to h2c on
        // it would otherwise tunnel the client connection as raw HTTP/2
        // (h2c smuggling).
        //
        // Last, a 101 to a request that asked must switch to a protocol that
        // request offered, and name it (RFC 9110 §7.8): its `Upgrade` must
        // list at least one protocol, each a token with an optional
        // `/version` token, and only protocols of the forwarded offer
        // (`switches_only_to_offered_protocols`, against
        // `HttpContext::upgrade_offer`), so a 101 echoing a lenient spelling
        // of h2c is refused here. A 101 with no `Upgrade`, or naming
        // another protocol, comes from a backend that switched to nothing
        // the client asked for: one that answers a client-chosen status (an
        // httpbin-style `/status/101`) keeps speaking HTTP/1.1, and the
        // tunnel would carry the client's next requests to it unrouted, past
        // `required_auth` and deny frontends on the same backend. Only a 101
        // is scanned, and only when the request asked.
        if matches!(
            response.detached.status_line,
            kawa::StatusLine::Response { code: 101, .. }
        ) {
            let names_h2c = self.upgrade_requested
                && lists_field(response, b"upgrade", |val| {
                    list_elements(val).any(is_h2c_protocol)
                });
            let switches_to_unoffered = self.upgrade_requested
                && !names_h2c
                && !switches_only_to_offered_protocols(response, &self.upgrade_offer);
            if !self.upgrade_requested || names_h2c || switches_to_unoffered {
                // The page of the 502 gives the reason to the client: it must
                // hold no word of the status line that the backend sent.
                incr!(names::http::BACKEND_UNSOLICITED_UPGRADE);
                if names_h2c {
                    warn!(
                        "{} rejecting response: 101 Switching Protocols names h2c, which Sōzu never forwards",
                        self.log_context()
                    );
                    response
                        .parsing_phase
                        .error("a 101 that names h2c, which Sōzu never forwards".into());
                } else if switches_to_unoffered {
                    warn!(
                        "{} rejecting response: 101 Switching Protocols names no protocol, or one the request did not offer",
                        self.log_context()
                    );
                    response.parsing_phase.error(
                        "a 101 that names no protocol, or one the request did not offer".into(),
                    );
                } else {
                    warn!(
                        "{} rejecting response: 101 Switching Protocols to a request that did not ask for an upgrade",
                        self.log_context()
                    );
                    response
                        .parsing_phase
                        .error("a 101 to a request that did not ask for an upgrade".into());
                }
                // Post: the refused 101 can no longer be forwarded, and its
                // status was not captured for the access log.
                debug_assert!(
                    response.is_error() && self.status != Some(101),
                    "an unsolicited 101 must fail the parse before its status is captured"
                );
                return;
            }
            // Post: a forwarded 101 answers a request that asked, names no
            // h2c, and names only protocols that request offered.
            debug_assert!(
                self.upgrade_requested && !names_h2c && !switches_to_unoffered,
                "only a requested 101 that names no h2c and only offered protocols may be forwarded"
            );
            debug_assert!(
                !self.upgrade_offer.is_empty(),
                "a forwarded 101 answers a request that offered a protocol"
            );
        }

        let buf = &mut response.storage.mut_buffer();

        // Captures the response line
        if let kawa::StatusLine::Response { code, reason, .. } = &response.detached.status_line {
            self.status = Some(*code);
            // The standard phrase for the code is borrowed, anything else
            // copied: the access log records the wire bytes either way.
            self.reason = reason
                .data_opt(buf)
                .map(|data| match standard_reason(*code) {
                    Some(phrase) if phrase.as_bytes() == data => Cow::Borrowed(phrase),
                    _ => Cow::Owned(logged_value(data).into_owned()),
                });
            // Post: the captured reason is the wire reason, as the access log
            // records it, whichever representation carries it.
            debug_assert_eq!(
                self.reason.as_deref(),
                reason.data_opt(buf).map(logged_value).as_deref(),
                "the captured reason must be the backend's own bytes"
            );
            debug_assert!(
                !matches!(&self.reason, Some(Cow::Owned(owned))
                    if standard_reason(*code) == Some(owned.as_str())),
                "a standard reason must be borrowed, never copied"
            );
        }

        if self.method == Some(Method::Head) {
            response.parsing_phase = kawa::ParsingPhase::Terminated;
        }

        let (is_http10, is_interim) = match &response.detached.status_line {
            kawa::StatusLine::Response { version, code, .. } => (
                matches!(version, kawa::Version::V10),
                (100..200).contains(code),
            ),
            _ => (false, false),
        };

        // If found:
        // - set keep_alive_backend to false if Connection lists "close",
        //   shutting down or not
        // - note a "close" and a "keep-alive" option, and Transfer-Encoding
        //   (HTTP/1.0)
        // - note a Content-Range that does not name the length of the response
        // - note a challenge that authenticates the backend connection
        // - flag a line `strip_connection_nominated_fields` must rewrite
        let mut announces_close = false;
        let mut asks_keep_alive = false;
        let mut has_transfer_encoding = false;
        let mut range_differs = false;
        let mut rewrites_connection_line = false;
        for block in &mut response.blocks {
            match block {
                kawa::Block::Header(header) if !header.is_elided() => {
                    let key = header.key.data(buf);
                    if compare_no_case(key, b"connection") {
                        let val = header.val.data(buf);
                        let is_close = has_list_element(val, b"close");
                        announces_close |= is_close;
                        self.keep_alive_backend &= !is_close;
                        asks_keep_alive |= has_list_element(val, b"keep-alive");
                        rewrites_connection_line |= !keeps_connection_line(val);
                    } else if compare_no_case(key, b"transfer-encoding") {
                        has_transfer_encoding = true;
                    } else if compare_no_case(key, b"content-range") {
                        range_differs |=
                            content_range_length(header.val.data(buf)).is_none_or(|length| {
                                response.body_size != kawa::BodySize::Length(length)
                            });
                    } else if compare_no_case(key, b"www-authenticate")
                        || compare_no_case(key, b"proxy-authenticate")
                    {
                        self.authenticates_connection |= may_bind_connection(header.val.data(buf));
                    }
                }
                _ => {}
            }
        }

        // The mirror of the request side: a field the backend's `Connection`
        // nominates is for this hop only, and the line keeps only Sōzu's own
        // options, so a proxy between Sōzu and the client cannot be told to
        // delete the `Sozu-Id` pushed below or the response edits and HSTS
        // `ConnectionH1::poll_write_target` (`crates/proto/src/protocol/mux/h1.rs`) adds after
        // this callback. A 101 keeps its `Connection: Upgrade`. After the
        // walk above, which flags it, so a response that needs no strip pays
        // no header walk for it: the walk read only `close` and
        // `keep-alive`, which the strip keeps.
        debug_assert_eq!(
            rewrites_connection_line,
            lists_field(response, b"connection", |val| !keeps_connection_line(val)),
            "the response walk flags every Connection line to rewrite"
        );
        if rewrites_connection_line {
            strip_connection_nominated_fields(response);
        }
        // Post: the walk's reading of the options survives the strip.
        debug_assert!(
            announces_close
                == lists_field(response, b"connection", |val| {
                    has_list_element(val, b"close")
                })
                && asks_keep_alive
                    == lists_field(response, b"connection", |val| {
                        has_list_element(val, b"keep-alive")
                    }),
            "the strip keeps every close and keep-alive the walk read"
        );

        // A final response with neither `Content-Length` nor a chunked
        // `Transfer-Encoding` is delimited by the close of the backend
        // connection (RFC 9112 §6.3 rule 8), whatever its HTTP version and
        // whether or not it carries `Connection: close`: that option is
        // advisory (RFC 9112 §9.6) and the framing does not depend on it.
        // kawa maps such a response to `ParsingPhase::Body` with
        // `BodySize::Empty` before calling back; a 1xx, a 204 and a 304
        // arrive as `Length(0)`, a response to HEAD is `Terminated` above,
        // and an H2 response reaches this callback in the initial phase, so
        // none of them matches. The backend connection cannot be kept after
        // such a response, so `keep_alive_backend` is cleared: the backend
        // EOF then ends the body (`ConnectionH1::terminate_close_delimited`,
        // `crates/proto/src/protocol/mux/h1.rs`) instead of being judged a truncation
        // that resets an H2 stream or drops the unwritten tail of an H1 one
        // (`shared::end_stream_decision`, `ForwardUnterminated`), and an H1
        // client connection closes after the response
        // (`ConnectionH1::handle_write`).
        let close_delimited = !is_interim
            && response.parsing_phase == kawa::ParsingPhase::Body
            && response.body_size == kawa::BodySize::Empty;
        if close_delimited {
            self.keep_alive_backend = false;
        }
        // Some clients end a response before Sōzu does. They then send their
        // next request on the connection, where Sōzu still forwards whatever
        // this backend sends: the backend would answer a request meant for
        // another cluster and, behind a proxy that carries several users over
        // one connection, the request of another user. The announced close
        // holds every client to this one response (RFC 9112 §9.6), wherever
        // it ends it.
        //
        // Whatever the framing, a 205 is taken for an empty response
        // (`is_read_as_empty`), and the content is ended at the length that
        // a `Content-Range` names (`content_range_length`). They agree with
        // Sōzu only on a length of zero, since an empty chunked body still has
        // a last chunk, and on a range as long as the `Content-Length`.
        // Nothing else would close the connection behind such a response.
        //
        // A 205 read over HTTP/2 that states no length announces the close
        // even when nothing follows its head, which this callback cannot see.
        let may_have_content = !response.is_terminated()
            && response.body_size != kawa::BodySize::Length(0)
            && !self.status.is_some_and(status_has_no_content);
        let has_another_end =
            may_have_content && (range_differs || self.status.is_some_and(is_read_as_empty));
        if has_another_end {
            self.keep_alive_frontend = false;
        }
        // A response that the close ends is ended sooner too: at its head by
        // wget, unless its status is a 2xx, and by Varnish, when it asks for
        // `keep-alive`; with the compressed stream of a `Content-Encoding` by
        // aria2; at the last chunk by the clients that look for one once a
        // `Transfer-Encoding` names `chunked`, even without ending with it.
        // They all announce the close, not these alone, for the clients that
        // nobody tried.
        let ends_the_connection = has_another_end || close_delimited;
        // Post: Sōzu makes the close it is about to announce.
        debug_assert!(
            !ends_the_connection || !(self.keep_alive_frontend && self.keep_alive_backend),
            "a client connection is kept behind a response that ends it"
        );

        // RFC 9110 §6.2: Sōzu answers in its own version, HTTP/1.1, whatever
        // the backend spoke. kawa serialises `Version::V10` as `HTTP/1.0` for
        // an H1 client (the H2 converter ignores the version), so only an
        // HTTP/1.0 response needs rewriting.
        //
        // HTTP/1.0 is not persistent unless the response asks to be with a
        // `keep-alive` connection option (RFC 9112 §9.3); a close-delimited
        // body (cleared above) ends with the close whatever it asked,
        // and `Transfer-Encoding` in an HTTP/1.0 message is faulty framing
        // that closes the connection after it (RFC 9112 §6.1). Forwarded as
        // HTTP/1.1 the client would read it as persistent, so a
        // non-persistent one clears `keep_alive_backend`, which lets the
        // backend EOF end a close-delimited body
        // (`ConnectionH1::terminate_close_delimited`,
        // `crates/proto/src/protocol/mux/h1.rs`) and closes an H1 client connection
        // after the response (`ConnectionH1::handle_write`), and announces that
        // close (RFC 9112 §9.6), as a close-delimited response of any version
        // does (`ends_the_connection`, above).
        //
        // A shutting-down Sōzu closes the client connection after the
        // response too (`ConnectionH1::handle_write` keeps none once `closing`
        // is set), in
        // HTTP/1.1 as in HTTP/1.0, and announces it the same way. Either
        // close merges the response's `Connection` options, Sōzu's own only
        // since `strip_connection_nominated_fields`, into one line ending in
        // `close`, dropping the `keep-alive` the close contradicts. The H2
        // converter drops that line with every connection-specific header.
        //
        // An interim 1xx says nothing about the connection: its persistence
        // belongs to the final response, which runs this callback again, and
        // a 101 must keep its `Connection: Upgrade` (RFC 9110 §7.8).
        if is_http10 && !is_interim && (!asks_keep_alive || has_transfer_encoding) {
            self.keep_alive_backend = false;
        }
        // The connection of an HTTP/1.0 client that asked for it is kept when
        // the client can tell where the response ends: by its length, or
        // because it has no content. It is sent no chunk
        // (`ConnectionH1::poll_write_target`, `crates/proto/src/protocol/mux/h1.rs`),
        // so the close ends any other. A response read over HTTP/2 that states
        // no length is one of these, even when nothing follows its head, which
        // this callback cannot see.
        let has_own_end = response.is_terminated()
            || matches!(response.body_size, kawa::BodySize::Length(_))
            || self.status.is_some_and(status_has_no_content);
        if self.client_is_http10 {
            self.keep_alive_frontend &= self.keep_alive_backend && has_own_end;
        }
        // The same goes for the close behind a request that carries both
        // `Content-Length` and `Transfer-Encoding`, whose backend knows of one
        // (`on_content_length_overridden`), and for the client that speaks
        // HTTP/1.0. A connection kept for that client says `keep-alive`, which
        // it waits for (RFC 9112 §9.3), and which a backend that speaks
        // another version has no reason to say.
        debug_assert!(
            !(self.request_has_two_framings && self.keep_alive_frontend),
            "a client connection is kept behind a request with two framings"
        );
        if !is_interim
            && (self.closing
                || self.request_has_two_framings
                || ends_the_connection
                || (is_http10 && !self.keep_alive_backend)
                || (self.client_is_http10 && !self.keep_alive_frontend))
        {
            merge_connection_options_into_close(response, false);
            announces_close = true;
        } else if self.client_is_http10 && !is_interim && !asks_keep_alive {
            response.push_block(kawa::Block::Header(kawa::Pair {
                key: kawa::Store::Static(b"Connection"),
                val: kawa::Store::Static(b"keep-alive"),
            }));
        }
        if is_http10 {
            if let kawa::StatusLine::Response { version, .. } = &mut response.detached.status_line {
                *version = kawa::Version::V11;
            }
            // Post: the backend's version never reaches the client, and a
            // final response the backend will not keep announces the close. An
            // interim one may find `keep_alive_backend` cleared by the one
            // before it.
            debug_assert!(
                matches!(
                    response.detached.status_line,
                    kawa::StatusLine::Response {
                        version: kawa::Version::V11,
                        ..
                    }
                ),
                "an HTTP/1.0 response must be forwarded as HTTP/1.1"
            );
            debug_assert!(
                is_interim || self.keep_alive_backend || announces_close,
                "a non-persistent HTTP/1.0 response must carry Connection: close"
            );
        }

        // If the sticky_session is set and differs from the one found in the request
        // create a "Set-Cookie" header to update the sticky_name value
        if let Some(sticky_session) = &self.sticky_session
            && self.sticky_session != self.sticky_session_found
        {
            let blocks_before = response.blocks.len();
            let mut cookie_buf =
                Vec::with_capacity(self.sticky_name.len() + 1 + sticky_session.len() + 8);
            cookie_buf.extend_from_slice(self.sticky_name.as_bytes());
            cookie_buf.push(b'=');
            cookie_buf.extend_from_slice(sticky_session.as_bytes());
            cookie_buf.extend_from_slice(b"; Path=/");
            // The cookie value is `name=session; Path=/`, built from the
            // proxy-controlled sticky name + session id — assert it is
            // well-formed (contains the `=` separator, ends with the
            // attribute suffix) and CR/LF-free so it cannot inject an
            // extra Set-Cookie / split the response (CWE-113).
            debug_assert!(
                cookie_buf.contains(&b'='),
                "the Set-Cookie value must carry the name=value separator"
            );
            debug_assert!(
                cookie_buf.ends_with(b"; Path=/"),
                "the Set-Cookie value must end with the Path attribute"
            );
            debug_assert!(
                is_crlf_free(&cookie_buf),
                "the synthesised Set-Cookie value must be CR/LF-free (anti-injection)"
            );
            response.push_block(kawa::Block::Header(kawa::Pair {
                key: kawa::Store::Static(b"Set-Cookie"),
                val: kawa::Store::from_vec(cookie_buf),
            }));
            debug_assert_eq!(
                response.blocks.len(),
                blocks_before + 1,
                "synthesising Set-Cookie must push exactly one block"
            );
        }

        // Create a custom correlation header (defaults to "Sozu-Id", can be
        // renamed via the `sozu_id_header` listener config knob).
        let blocks_before_sozu_id = response.blocks.len();
        response.push_block(kawa::Block::Header(kawa::Pair {
            key: correlation_header_name(&self.sozu_id_header),
            val: kawa::Store::Shared(self.shared_id(), 0),
        }));
        debug_assert_eq!(
            response.blocks.len(),
            blocks_before_sozu_id + 1,
            "the Sozu-Id correlation header must be pushed exactly once"
        );

        // Postcondition: response editing only added or elided headers, so
        // the block count never decreased.
        debug_assert!(
            response.blocks.len() >= blocks_at_entry,
            "header editing must never drop a block from the response"
        );
    }

    /// The connection's forwarding values for the current inputs, rendered
    /// only when the cached ones were rendered from different inputs — the
    /// first request of a connection, or an input changed since.
    fn forwarding_hop(&mut self, proto: &str) -> &ForwardingHop {
        let (protocol, public_address, session_address) =
            (self.protocol, self.public_address, self.session_address);
        let cached = self
            .forwarding_hop
            .as_ref()
            .is_some_and(|hop| hop.renders(protocol, public_address, session_address));
        if !cached {
            self.forwarding_hop = Some(ForwardingHop::render(
                protocol,
                proto,
                public_address,
                session_address,
            ));
        }
        let hop = self
            .forwarding_hop
            .as_ref()
            .expect("the forwarding values were just rendered or reused");
        // Post: the values handed out were rendered from the current inputs.
        debug_assert!(
            hop.renders(protocol, public_address, session_address),
            "the forwarding values must match the current inputs"
        );
        hop
    }

    /// `self.id` rendered, as a shared value for the correlation header.
    ///
    /// When the request carried no `X-Request-Id`, `on_request_headers`
    /// generated one from `self.id` and kept it in `self.x_request_id`: the
    /// same 26 bytes, shared with a reference-count bump. A client-supplied
    /// `X-Request-Id` is a different value, and `self.id` is then rendered
    /// into a copy of its own, because the correlation header always carries
    /// Sōzu's id, whatever the client sent.
    fn shared_id(&self) -> Rc<[u8]> {
        let rendered = render_ulid(self.id);
        let shared = match &self.x_request_id {
            Some(generated) if generated.as_bytes() == rendered => {
                Rc::<[u8]>::from(generated.clone())
            }
            _ => Rc::from(&rendered[..]),
        };
        debug_assert_eq!(
            &*shared, &rendered,
            "the correlation header must carry this request's own id"
        );
        shared
    }

    /// Police the trailer fields that the last `kawa::h1::parse` appended
    /// to the trailer section of a chunked H1 request.
    ///
    /// - A field in [`TRAILER_SPOOF_VECTOR_HEADERS`] (client attribution,
    ///   sozu-proxy/sozu#1689) or in [`TRAILER_FORBIDDEN_FIELDS`] (framing,
    ///   routing, request modifiers, authentication, content processing and
    ///   connection-specific fields, RFC 9110 §6.5.1, sozu-proxy/sozu#1701)
    ///   is elided, and counted in `http.trailer.spoof_vector_elided` or
    ///   `http.trailer.forbidden_field_elided`.
    /// - So is, in the second, a field whose line [`reads_as_request_line`].
    ///   A backend that does not read the trailer section takes that line for
    ///   the next request of the connection, which Sōzu has neither routed nor
    ///   checked (CWE-444). Dropping every trailer would keep them from the
    ///   backends that read them, and it is too late to say that the connection
    ///   closes: the head is gone when the trailers come.
    /// - Every field, elided or not, counts against `max_trailer_fields`,
    ///   as `pkawa::handle_trailer` (`crates/proto/src/protocol/mux/pkawa.rs`) counts
    ///   an H2 trailer block. The field that goes over the limit marks the
    ///   request in error, so the caller's existing parse-error path answers
    ///   400 (or cuts a response that already started), and
    ///   `http.trailer.field_limit_exceeded` is incremented.
    ///
    /// `kawa::h1::trailers::filter_new_trailers` walks the fields: call this
    /// after each `kawa::h1::parse` of a frontend request, with
    /// `first_new_block` set to `kawa.blocks.len()` read just before that
    /// parse, so that each field is examined and counted once. The count of the
    /// section lives in `trailer_fields` rather than in the queue, which
    /// `prepare` empties between parses.
    ///
    /// Only requests are filtered: a response trailer travels towards the
    /// client, which does not take client attribution from it.
    pub fn filter_request_trailers(
        &mut self,
        kawa: &mut GenericHttpStream,
        first_new_block: usize,
    ) -> TrailerFilterOutcome {
        let mut outcome = TrailerFilterOutcome::default();
        if !matches!(kawa.kind, kawa::Kind::Request) {
            return outcome;
        }
        let fields = filter_new_trailers(kawa, first_new_block, |name, value| {
            if is_trailer_spoof_vector(name) {
                outcome.spoof_vectors += 1;
                incr!(names::http::TRAILER_SPOOF_VECTOR_ELIDED);
                true
            } else if is_trailer_forbidden_field(name) || reads_as_request_line(value) {
                outcome.forbidden += 1;
                incr!(names::http::TRAILER_FORBIDDEN_FIELD_ELIDED);
                true
            } else {
                false
            }
        });
        if fields == 0 {
            return outcome;
        }
        // Pre: the count never passes the limit, the field that would have
        // passed it turned the request into an error, which stops parsing.
        debug_assert!(
            self.trailer_fields <= self.max_trailer_fields,
            "an admitted trailer section fits max_trailer_fields"
        );
        let fields = u32::try_from(fields).unwrap_or(u32::MAX);
        self.trailer_fields = self.trailer_fields.saturating_add(fields);
        if self.trailer_fields > self.max_trailer_fields {
            outcome.over_limit = true;
            incr!(names::http::TRAILER_FIELD_LIMIT_EXCEEDED);
            kawa.parsing_phase
                .error("trailer section exceeds max_trailer_fields".into());
        }
        // Post: each new field is elided for one reason at most, and a section
        // over the limit never leaves the request forwardable.
        debug_assert!(
            outcome.spoof_vectors.saturating_add(outcome.forbidden) <= fields as usize,
            "only the fields of the last parse are elided"
        );
        debug_assert!(
            !outcome.over_limit || kawa.is_error(),
            "a trailer section over the limit marks the request in error"
        );
        outcome
    }

    /// Prepare this context for the next request of a keep-alive connection,
    /// which `request_id` identifies.
    ///
    /// The request id is request-scoped like the rest of what this clears:
    /// `Sozu-Id`, a generated `X-Request-Id`, `%REQUEST_ID` and the access
    /// log's `request_id` all read `self.id`, so keeping it would give every
    /// request of the connection the first one's id. The caller mints it —
    /// `ConnectionH1` from `Context::next_request_id`
    /// (`crates/proto/src/protocol/mux/mod.rs`), the same source that numbers H2
    /// streams — because this struct owns neither a clock nor an RNG.
    /// See [`Self::closes_after_grace`].
    pub(crate) fn close_after_grace(&mut self) {
        self.closing = true;
        self.closes_after_grace = true;
    }

    pub fn reset(&mut self, request_id: Ulid) {
        // Snapshot the connection-scoped identity + TLS/listener fields that
        // reset() must NOT touch (set once at handshake, reused across every
        // keep-alive request). Cheap to copy — all `Copy`. Read only inside
        // the postcondition `debug_assert!`s below, so dead code in release.
        let session_id_before = self.session_id;
        let id_before = self.id;
        debug_assert_ne!(
            request_id, id_before,
            "the next request of a connection needs an id of its own"
        );
        let strict_sni_before = self.strict_sni_binding;
        let elide_before = self.elide_x_real_ip;
        let send_before = self.send_x_real_ip;
        let forwarded_headers_before = self.forwarded_headers;
        let elide_client_forwarding_before = self.elide_client_forwarding_headers;
        let max_trailer_fields_before = self.max_trailer_fields;
        let tls_version_before = self.tls_version;
        let tls_cipher_before = self.tls_cipher;
        let tls_alpn_before = self.tls_alpn;
        let forwarding_hop_before = self
            .forwarding_hop
            .as_ref()
            .map(|hop| Rc::as_ptr(&hop.port));

        self.id = request_id;
        self.keep_alive_backend = true;
        self.keep_alive_frontend = true;
        self.request_has_two_framings = false;
        self.request_has_trailers = false;
        self.response_has_two_framings = false;
        self.upgrade_closes_backend = false;
        self.backend_may_close = false;
        self.authenticates_connection = false;
        self.client_is_http10 = false;
        self.sticky_session_found = None;
        // The sticky-session answer is request-scoped (#1822):
        // `backend_from_request` writes it only when the request's frontend
        // sticks, and `on_response_headers` answers with a `Set-Cookie` for
        // any value left here, so keeping it would hand a request to a
        // frontend that does not stick the previous request's cookie.
        self.sticky_session = None;
        self.affinity_key = None;
        // Where the previous request went is not where this one goes. It may
        // go nowhere: Sōzu answers it (a 400, a 404, a 408) before the router
        // writes these again, and would log and count that answer under a
        // cluster and a backend that never saw it.
        self.cluster_id = None;
        self.backend_id = None;
        self.backend_address = None;
        self.cluster_metrics_incarnation = Default::default();
        self.method = None;
        self.authority = None;
        self.path = None;
        self.status = None;
        self.reason = None;
        self.user_agent = None;
        self.x_request_id = None;
        self.xff_chain = None;
        // Written once the whole head is read, so an answer that comes before (a 400,
        // a 408) would be logged under the trace of the previous request.
        #[cfg(feature = "opentelemetry")]
        {
            self.otel = None;
        }
        self.redirect_location = None;
        self.www_authenticate = None;
        self.original_authority = None;
        // The matched frontend's access-log tags and its redirect stash are
        // written by `Router::route_from_request`
        // (`crates/proto/src/protocol/mux/router.rs`) only once a frontend matched,
        // after every early return for a request that never reaches routing
        // (a malformed route, an unknown host, an SNI/authority mismatch).
        // Keeping them would hand such a request the previous request's tags
        // in its access log, in place of the listener fallback
        // `Stream::generate_access_log` (`crates/proto/src/protocol/mux/stream.rs`)
        // documents, and the previous request's redirect status and template
        // to a legacy `https_redirect` answer, which never sets them itself.
        self.tags = None;
        self.frontend_redirect_template = None;
        self.redirect_status = None;
        self.headers_response.clear();
        self.trailer_fields = 0;
        self.access_log_message = None;
        self.backends_unavailable = false;
        // A stale `true` would let the next request's backend answer 101 to
        // a request that never asked for it, and a stale offer would let it
        // name a protocol only the previous request offered. `clear` keeps
        // the offer's capacity, so a connection allocates for it once.
        self.upgrade_requested = false;
        self.upgrade_offer.clear();
        // Note: tls_server_name, tls_version, tls_cipher, tls_alpn,
        // strict_sni_binding, elide_x_real_ip, send_x_real_ip,
        // forwarded_headers, elide_client_forwarding_headers and
        // max_trailer_fields are
        // connection-scoped — set once at handshake completion and reused
        // across every keep-alive request, so reset() intentionally leaves
        // them in place. So is forwarding_hop, rendered from connection-
        // scoped inputs only.

        // Post: request-scoped state is fully cleared (a stale value here
        // would leak across pipelined requests on the same connection).
        debug_assert!(
            self.method.is_none()
                && self.cluster_id.is_none()
                && self.backend_id.is_none()
                && self.backend_address.is_none()
                && self.sticky_session.is_none()
                && self.authority.is_none()
                && self.path.is_none()
                && self.status.is_none()
                && self.x_request_id.is_none()
                && self.tags.is_none()
                && self.frontend_redirect_template.is_none()
                && self.redirect_status.is_none()
                && self.headers_response.is_empty()
                && self.trailer_fields == 0
                && self.access_log_message.is_none()
                && !self.backends_unavailable
                && !self.request_has_two_framings
                && !self.request_has_trailers
                && !self.response_has_two_framings
                && !self.upgrade_closes_backend
                && !self.backend_may_close
                && !self.authenticates_connection
                && !self.client_is_http10
                && !self.upgrade_requested
                && self.upgrade_offer.is_empty(),
            "reset() must clear all request-scoped state"
        );
        #[cfg(feature = "opentelemetry")]
        debug_assert!(self.otel.is_none(), "reset() must forget the trace too");
        debug_assert!(
            self.keep_alive_backend && self.keep_alive_frontend,
            "reset() must restore keep-alive to its optimistic default"
        );
        // Post: connection-scoped identity + TLS/listener knobs are untouched.
        debug_assert_eq!(
            self.session_id, session_id_before,
            "reset() must preserve the connection session id"
        );
        debug_assert!(
            self.id == request_id && self.id != id_before,
            "reset() must give the next request its own id"
        );
        debug_assert!(
            self.strict_sni_binding == strict_sni_before
                && self.elide_x_real_ip == elide_before
                && self.send_x_real_ip == send_before
                && self.forwarded_headers == forwarded_headers_before
                && self.elide_client_forwarding_headers == elide_client_forwarding_before
                && self.max_trailer_fields == max_trailer_fields_before
                && self.tls_version == tls_version_before
                && self.tls_cipher == tls_cipher_before
                && self.tls_alpn == tls_alpn_before,
            "reset() must preserve connection-scoped TLS/listener knobs"
        );
        debug_assert_eq!(
            self.forwarding_hop
                .as_ref()
                .map(|hop| Rc::as_ptr(&hop.port)),
            forwarding_hop_before,
            "reset() must keep the connection's forwarding values"
        );
    }

    #[inline]
    pub fn extract_route(&self) -> Result<(&str, &str, &Method), RetrieveClusterError> {
        let given_method = self.method.as_ref().ok_or(RetrieveClusterError::NoMethod)?;
        let given_authority = self
            .authority
            .as_deref()
            .ok_or(RetrieveClusterError::NoHost)?;
        let given_path = self.path.as_deref().ok_or(RetrieveClusterError::NoPath)?;

        // Post: the triple is returned in (authority, path, method) order —
        // pin it against a future field-swap regression that would route to
        // the wrong cluster. (Both fields can be empty strings on the wire,
        // so we assert the mapping, not non-emptiness.)
        debug_assert!(
            std::ptr::eq(given_authority, self.authority.as_deref().unwrap())
                && std::ptr::eq(given_path, self.path.as_deref().unwrap()),
            "extract_route must return (authority, path, method) in order"
        );
        Ok((given_authority, given_path, given_method))
    }

    pub fn get_route(&self) -> String {
        if let Some(method) = &self.method {
            if let Some(authority) = &self.authority {
                if let Some(path) = &self.path {
                    return format!("{method} {authority}{path}");
                }
                return format!("{method} {authority}");
            }
            return format!("{method}");
        }
        String::new()
    }

    pub fn websocket_context(&self) -> WebSocketContext {
        WebSocketContext::Http {
            method: self.method.clone(),
            authority: self.authority.clone(),
            path: self.path.clone(),
            reason: self.reason.as_deref().map(ToOwned::to_owned),
            status: self.status,
        }
    }

    pub fn log_context(&self) -> LogContext<'_> {
        let ctx = LogContext {
            session_id: self.session_id,
            request_id: Some(self.id),
            cluster_id: self.cluster_id.as_deref(),
            backend_id: self.backend_id.as_deref(),
        };
        // The access-log bracket `[session req cluster backend]` is keyed on
        // session + request id; both must always be present so the log line
        // is correlatable. cluster/backend are legitimately absent before
        // routing, so they are not asserted here.
        debug_assert!(
            ctx.request_id.is_some(),
            "log_context must always carry the request id for correlation"
        );
        ctx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The name the assertions below have for it.
    use kawa::field::has_list_element as has_connection_option;
    use std::cell::Cell;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    /// Helper to create a minimal HttpContext for testing.
    fn make_context() -> HttpContext {
        HttpContext::new(
            Ulid::generate(),
            Ulid::generate(),
            Protocol::HTTP,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080),
            Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                54321,
            )),
            "SERVERID".to_owned(),
            "Sozu-Id".to_owned(),
            false,
            false,
        )
    }

    // ── sozu_id_header ──────────────────────────────────────────────────

    #[test]
    fn test_sozu_id_header_default_name_stored_on_context() {
        // The make_context helper uses the documented default "Sozu-Id" to
        // match the trait default on `L7ListenerHandler::get_sozu_id_header`.
        let ctx = make_context();
        assert_eq!(ctx.sozu_id_header, "Sozu-Id");
    }

    #[test]
    fn test_sozu_id_header_custom_name_stored_on_context() {
        // Operator-provided rename is carried verbatim onto the HttpContext.
        let ctx = HttpContext::new(
            Ulid::generate(),
            Ulid::generate(),
            Protocol::HTTP,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080),
            None,
            "SERVERID".to_owned(),
            "X-Edge-Id".to_owned(),
            false,
            false,
        );
        assert_eq!(ctx.sozu_id_header, "X-Edge-Id");
    }

    // ── extract_route ──────────────────────────────────────────────────

    #[test]
    fn test_extract_route_all_present() {
        let mut ctx = make_context();
        ctx.method = Some(Method::Get);
        ctx.authority = Some("example.com".to_owned());
        ctx.path = Some("/index.html".to_owned());

        let (authority, path, method) = ctx.extract_route().unwrap();
        assert_eq!(authority, "example.com");
        assert_eq!(path, "/index.html");
        assert_eq!(method, &Method::Get);
    }

    #[test]
    fn test_extract_route_no_method() {
        let mut ctx = make_context();
        ctx.authority = Some("example.com".to_owned());
        ctx.path = Some("/".to_owned());

        let err = ctx.extract_route().unwrap_err();
        assert!(matches!(err, RetrieveClusterError::NoMethod));
    }

    #[test]
    fn test_extract_route_no_host() {
        let mut ctx = make_context();
        ctx.method = Some(Method::Get);
        ctx.path = Some("/".to_owned());

        let err = ctx.extract_route().unwrap_err();
        assert!(matches!(err, RetrieveClusterError::NoHost));
    }

    #[test]
    fn test_extract_route_no_path() {
        let mut ctx = make_context();
        ctx.method = Some(Method::Get);
        ctx.authority = Some("example.com".to_owned());

        let err = ctx.extract_route().unwrap_err();
        assert!(matches!(err, RetrieveClusterError::NoPath));
    }

    // ── get_route ──────────────────────────────────────────────────────

    #[test]
    fn test_get_route_all_present() {
        let mut ctx = make_context();
        ctx.method = Some(Method::Get);
        ctx.authority = Some("example.com".to_owned());
        ctx.path = Some("/api/v1".to_owned());

        assert_eq!(ctx.get_route(), "GET example.com/api/v1");
    }

    #[test]
    fn test_get_route_method_and_authority_only() {
        let mut ctx = make_context();
        ctx.method = Some(Method::Post);
        ctx.authority = Some("example.com".to_owned());

        assert_eq!(ctx.get_route(), "POST example.com");
    }

    #[test]
    fn test_get_route_method_only() {
        let mut ctx = make_context();
        ctx.method = Some(Method::Delete);

        assert_eq!(ctx.get_route(), "DELETE");
    }

    #[test]
    fn test_get_route_empty() {
        let ctx = make_context();
        assert_eq!(ctx.get_route(), "");
    }

    // ── reset ──────────────────────────────────────────────────────────

    #[test]
    fn test_reset_clears_request_response_state() {
        let mut ctx = make_context();
        ctx.keep_alive_backend = false;
        ctx.keep_alive_frontend = false;
        ctx.sticky_session_found = Some("abc123".to_owned());
        ctx.method = Some(Method::Post);
        ctx.authority = Some("example.com".to_owned());
        ctx.path = Some("/upload".to_owned());
        ctx.status = Some(200);
        ctx.reason = Some(Cow::Owned("Fine".to_owned()));
        ctx.user_agent = Some("curl/7.81".to_owned());
        ctx.x_request_id = Some(Rc::from("client-xrid-123"));
        ctx.xff_chain = Some("203.0.113.5, 198.51.100.10".to_owned());
        ctx.redirect_location = Some("https://example.com/".to_owned());
        ctx.www_authenticate = Some("Basic realm=\"sozu\"".to_owned());
        ctx.original_authority = Some("old.example.com".to_owned());
        ctx.tags = Some(Rc::new(CachedTags::new(std::collections::BTreeMap::from(
            [("owner".to_owned(), "team-a".to_owned())],
        ))));
        ctx.frontend_redirect_template = Some("HTTP/1.1 302 Found\r\n\r\n".to_owned());
        ctx.redirect_status = Some(302);
        ctx.headers_response.push(HeaderEditSnapshot {
            key: b"X-Cache".to_vec(),
            val: b"HIT".to_vec(),
            mode: HeaderEditMode::Append,
        });
        ctx.upgrade_requested = true;
        ctx.upgrade_offer.extend_from_slice(b"websocket,");

        ctx.reset(Ulid::generate());

        assert!(ctx.keep_alive_backend);
        assert!(ctx.keep_alive_frontend);
        assert!(ctx.sticky_session_found.is_none());
        assert!(ctx.method.is_none());
        assert!(ctx.authority.is_none());
        assert!(ctx.path.is_none());
        assert!(ctx.status.is_none());
        assert!(ctx.reason.is_none());
        assert!(ctx.user_agent.is_none());
        assert!(ctx.x_request_id.is_none());
        assert!(ctx.xff_chain.is_none());
        // The four stash slots written by the routing layer must clear
        // between pipelined H1 requests; otherwise a future code path that
        // emits a 301 / 401 default-answer without re-routing would
        // inherit a stale Location / WWW-Authenticate from a prior request,
        // or the backend would receive a stale X-Forwarded-Host or a stale
        // response-side header edit.
        assert!(ctx.redirect_location.is_none());
        assert!(ctx.www_authenticate.is_none());
        assert!(ctx.original_authority.is_none());
        assert!(ctx.headers_response.is_empty());
        // The frontend that matched one request owns its access-log tags
        // and its redirect stash; a later request of the connection that is
        // refused before routing must not read them back.
        assert!(ctx.tags.is_none());
        assert!(ctx.frontend_redirect_template.is_none());
        assert!(ctx.redirect_status.is_none());
        // One request asking for an upgrade must not let the backend of the
        // next one switch the connection with a 101 it was never asked for,
        // nor to a protocol only the previous request offered.
        assert!(!ctx.upgrade_requested);
        assert!(ctx.upgrade_offer.is_empty());
    }

    #[test]
    fn test_reset_preserves_tls_metadata() {
        // TLS metadata is connection-scoped (set once at handshake, reused
        // across every keep-alive request) — reset() must leave it intact
        // so the access log of the second request still carries it.
        let mut ctx = make_context();
        ctx.tls_server_name = Some("example.com".to_owned());
        ctx.tls_version = Some("TLSv1.3");
        ctx.tls_cipher = Some("TLS_AES_128_GCM_SHA256");
        ctx.tls_alpn = Some("h2");
        ctx.strict_sni_binding = false;

        ctx.reset(Ulid::generate());

        assert_eq!(ctx.tls_server_name.as_deref(), Some("example.com"));
        assert_eq!(ctx.tls_version, Some("TLSv1.3"));
        assert_eq!(ctx.tls_cipher, Some("TLS_AES_128_GCM_SHA256"));
        assert_eq!(ctx.tls_alpn, Some("h2"));
        assert!(!ctx.strict_sni_binding);
    }

    #[test]
    fn test_reset_preserves_connection_state() {
        let mut ctx = make_context();
        ctx.closing = true;
        ctx.cluster_id = Some("cluster-1".into());
        ctx.backend_id = Some("backend-1".into());
        // `sticky_session` is request-scoped, not connection state (#1822):
        // `reset_clears_the_sticky_session_answer_of_the_previous_request`
        // pins that it is cleared.

        let original_id = ctx.id;
        let original_protocol = ctx.protocol;
        let original_public_address = ctx.public_address;

        let next_id = Ulid::generate();
        ctx.reset(next_id);

        // Connection-level state is preserved
        assert!(ctx.closing);
        // The cluster, the backend and the id are request-scoped: a keep-alive
        // connection's next request must not inherit the previous one's.
        assert_eq!(ctx.cluster_id, None);
        assert_eq!(ctx.backend_id, None);
        assert_ne!(ctx.id, original_id);
        assert_eq!(ctx.id, next_id);
        assert_eq!(ctx.protocol, original_protocol);
        assert_eq!(ctx.public_address, original_public_address);
    }

    /// A request that Sōzu answers before it routes it (a 400, a 404, a 408)
    /// has neither cluster nor backend. The logs and the metrics of that answer
    /// named the ones of the request before it on the connection.
    ///
    /// TO SEE THIS RED: keep one of the three in `HttpContext::reset`.
    #[test]
    fn reset_forgets_where_the_previous_request_went() {
        let mut ctx = make_context();
        ctx.cluster_id = Some("cluster-1".into());
        ctx.backend_id = Some("backend-1".into());
        ctx.backend_address = Some("127.0.0.1:1026".parse().expect("a socket address"));

        ctx.reset(Ulid::generate());

        let logged = ctx.log_context();
        assert_eq!((logged.cluster_id, logged.backend_id), (None, None));
        assert_eq!(ctx.backend_address, None);
    }

    /// The response a context's editor builds for `bytes`, serialised.
    fn edited_response(ctx: &mut HttpContext, bytes: &[u8]) -> String {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Response,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
        kawa.storage.fill(bytes.len());
        kawa::h1::parse(&mut kawa, ctx);
        assert!(!kawa.is_error(), "premise: the response must parse");
        serialized_request(&mut kawa)
    }

    /// #1822: the sticky-session cookie `backend_from_request` chose for one
    /// request of a keep-alive connection is not the next request's. That
    /// call writes `sticky_session` only when the request's frontend sticks,
    /// so a request to a frontend that does not stick, following one to a
    /// frontend that does, used to answer with the previous request's
    /// `Set-Cookie`, naming a backend of another cluster that frontend
    /// never asked for and cannot use.
    ///
    /// TO SEE THIS RED: drop `self.sticky_session = None;` from
    /// `HttpContext::reset`.
    #[test]
    fn reset_clears_the_sticky_session_answer_of_the_previous_request() {
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nb";
        let mut ctx = make_context();
        // Request A, to a sticky frontend whose client sent no cookie: the
        // router answers with the chosen backend's sticky id.
        ctx.sticky_session = Some("sticky-a".to_owned());
        let first = edited_response(&mut ctx, RESPONSE);
        assert!(
            first.contains("Set-Cookie: SERVERID=sticky-a; Path=/\r\n"),
            "premise: the sticky request is answered with its cookie, got {first:?}"
        );

        // Request B, on the same connection, to a frontend that does not
        // stick: the router leaves `sticky_session` as `reset` left it.
        ctx.reset(Ulid::generate());
        assert_eq!(
            ctx.sticky_session, None,
            "reset must clear the previous request's sticky-session answer"
        );
        let second = edited_response(&mut ctx, RESPONSE);
        assert!(
            !second.to_ascii_lowercase().contains("set-cookie"),
            "a request to a frontend that does not stick must not carry the \
             previous request's cookie, got {second:?}"
        );
    }

    /// The timer that ended a request is not carried into the next one: a 504
    /// whose template leaves out `Connection: close` keeps the connection
    /// open, and the request that follows it timed out nowhere.
    ///
    /// TO SEE THIS RED: drop `self.access_log_message = None` from
    /// `HttpContext::reset`.
    #[test]
    fn reset_clears_the_timeout_of_the_previous_request() {
        let mut ctx = make_context();
        ctx.access_log_message = Some("backend_timeout");
        ctx.reset(Ulid::generate());
        assert_eq!(ctx.access_log_message, None);
    }

    // ── write_forwarded_for_by (RFC 7239 §6 IP-literal bracketing) ──────
    //
    // Locks in the IPv6 bracket+quote contract that matches HAProxy
    // (`_7239_print_ip6` in `src/http_ext.c`) and prevents regression to
    // the ambiguous `for="2001:db8::1:8080"` form flagged in issue #1254.

    use std::net::Ipv6Addr;

    fn render_for_by(peer: SocketAddr, public_ip: IpAddr) -> String {
        let mut buf = Vec::new();
        write_forwarded_for_by(&mut buf, peer.ip(), peer.port(), public_ip);
        String::from_utf8(buf).expect("forwarded fragment must be ASCII")
    }

    fn render_suffix(proto: &str, peer: SocketAddr, public_ip: IpAddr) -> String {
        let mut buf = Vec::new();
        write_forwarded_suffix(&mut buf, proto, peer.ip(), peer.port(), public_ip);
        String::from_utf8(buf).expect("forwarded fragment must be ASCII")
    }

    #[test]
    fn test_forwarded_ipv4_peer_ipv4_by_unchanged() {
        // IPv4 must keep the pre-fix wire format: unquoted `by=`, bare IPv4 in
        // `for=`. Sōzu emits `for=` quoted unconditionally (HAProxy emits it
        // quoted only when a port is attached; we always attach a port).
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 54321);
        let public_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        assert_eq!(
            render_for_by(peer, public_ip),
            r#";for="203.0.113.7:54321";by=198.51.100.1"#,
        );
    }

    #[test]
    fn test_forwarded_ipv6_peer_brackets_disambiguate_port() {
        // Regression for issue #1254: without brackets, `for="2001:db8::1:8080"`
        // is ambiguous (could parse as `::1` + port `8080` or `:1:8080` literal).
        let peer = SocketAddr::new(IpAddr::V6("2001:db8::1".parse::<Ipv6Addr>().unwrap()), 8080);
        let public_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        assert_eq!(
            render_for_by(peer, public_ip),
            r#";for="[2001:db8::1]:8080";by=198.51.100.1"#,
        );
    }

    #[test]
    fn test_forwarded_ipv6_public_address_bracketed_and_quoted() {
        // `by=` carries no port but RFC 7239 §6 still requires the IP-literal
        // brackets for IPv6, and the value must be quoted because the literal
        // contains `:`.
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 54321);
        let public_ip = IpAddr::V6("2001:db8::2".parse::<Ipv6Addr>().unwrap());
        assert_eq!(
            render_for_by(peer, public_ip),
            r#";for="203.0.113.7:54321";by="[2001:db8::2]""#,
        );
    }

    #[test]
    fn test_forwarded_ipv6_peer_and_public_both_bracketed() {
        let peer = SocketAddr::new(IpAddr::V6("2001:db8::1".parse::<Ipv6Addr>().unwrap()), 8080);
        let public_ip = IpAddr::V6("2001:db8::2".parse::<Ipv6Addr>().unwrap());
        assert_eq!(
            render_for_by(peer, public_ip),
            r#";for="[2001:db8::1]:8080";by="[2001:db8::2]""#,
        );
    }

    #[test]
    fn test_forwarded_suffix_prepends_proto_and_brackets_ipv6() {
        // The suffix form is what we append when an inbound `Forwarded`
        // header already exists. Same bracketing contract must hold.
        let peer = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443);
        let public_ip = IpAddr::V6("fe80::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(
            render_suffix("https", peer, public_ip),
            r#", proto=https;for="[::1]:443";by="[fe80::1]""#,
        );
    }

    // ── traceparent / opentelemetry helpers ─────────────────────────────

    #[cfg(feature = "opentelemetry")]
    mod otel {
        use super::super::*;
        use super::make_context;

        /// The access log of a request that Sōzu answers before it has read its head
        /// (a 400, a 408) gave the trace of the request before it on the connection.
        ///
        /// TO SEE THIS RED: delete `self.otel = None` in `HttpContext::reset`.
        #[test]
        fn reset_forgets_the_trace_of_the_previous_request() {
            let mut ctx = make_context();
            ctx.otel = Some(Default::default());

            ctx.reset(Ulid::generate());

            assert!(ctx.otel.is_none());
        }

        #[test]
        fn test_parse_hex_valid() {
            let (val, rest) = parse_hex::<4>(b"abcd1234").unwrap();
            assert_eq!(&val, b"abcd");
            assert_eq!(rest, b"1234");
        }

        #[test]
        fn test_parse_hex_exact_length() {
            let (val, rest) = parse_hex::<8>(b"01234567").unwrap();
            assert_eq!(&val, b"01234567");
            assert!(rest.is_empty());
        }

        #[test]
        fn test_parse_hex_too_short() {
            assert!(parse_hex::<4>(b"ab").is_none());
        }

        #[test]
        fn test_parse_hex_rejects_non_hex() {
            assert!(parse_hex::<4>(b"ghij").is_none());
        }

        #[test]
        fn test_parse_hex_rejects_uppercase_is_ok() {
            // Uppercase hex digits are valid
            let (val, _) = parse_hex::<4>(b"ABCD").unwrap();
            assert_eq!(&val, b"ABCD");
        }

        #[test]
        fn test_skip_separator_valid() {
            let rest = skip_separator(b"-hello").unwrap();
            assert_eq!(rest, b"hello");
        }

        #[test]
        fn test_skip_separator_wrong_char() {
            assert!(skip_separator(b"+hello").is_none());
        }

        #[test]
        fn test_skip_separator_empty() {
            assert!(skip_separator(b"").is_none());
        }

        #[test]
        fn test_build_traceparent_format() {
            let trace_id: [u8; 32] = *b"4bf92f3577b34da6a3ce929d0e0e4736";
            let parent_id: [u8; 16] = *b"00f067aa0ba902b7";

            let result = build_traceparent(&trace_id, &parent_id);
            assert_eq!(
                &result,
                b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
            );
        }

        #[test]
        fn test_build_traceparent_length() {
            let trace_id = [b'a'; 32];
            let parent_id = [b'b'; 16];
            let result = build_traceparent(&trace_id, &parent_id);
            // Format: "00-" (3) + trace_id (32) + "-" (1) + parent_id (16) + "-01" (3) = 55
            assert_eq!(result.len(), 55);
        }

        #[test]
        fn test_parse_traceparent_valid() {
            let input = b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
            let store = kawa::Store::Static(input);
            let (trace_id, parent_id) = parse_traceparent(&store, input).unwrap();
            assert_eq!(&trace_id, b"4bf92f3577b34da6a3ce929d0e0e4736");
            assert_eq!(&parent_id, b"00f067aa0ba902b7");
        }

        #[test]
        fn test_parse_traceparent_sampled_flag_zero() {
            let input = b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00";
            let store = kawa::Store::Static(input);
            let result = parse_traceparent(&store, input);
            assert!(result.is_some());
        }

        #[test]
        fn test_parse_traceparent_wrong_version() {
            let input = b"01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
            let store = kawa::Store::Static(input);
            assert!(parse_traceparent(&store, input).is_none());
        }

        #[test]
        fn test_parse_traceparent_too_short() {
            let input = b"00-4bf9";
            let store = kawa::Store::Static(input);
            assert!(parse_traceparent(&store, input).is_none());
        }

        #[test]
        fn test_parse_traceparent_trailing_data() {
            // Extra characters after the trace-flags should cause rejection
            let input = b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra";
            let store = kawa::Store::Static(input);
            assert!(parse_traceparent(&store, input).is_none());
        }

        #[test]
        fn test_parse_traceparent_missing_separator() {
            let input = b"004bf92f3577b34da6a3ce929d0e0e473600f067aa0ba902b701";
            let store = kawa::Store::Static(input);
            assert!(parse_traceparent(&store, input).is_none());
        }

        /// What Sōzu forwards of the tracing fields in `fields`, in order.
        fn forwarded(fields: &str) -> Vec<String> {
            let request = format!("GET / HTTP/1.1\r\nHost: example.com\r\n{fields}\r\n");
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, _) = super::parse_request(&mut pool, request.as_bytes());
            super::serialized_request(&mut kawa)
                .split("\r\n")
                .filter(|line| line.starts_with("trace"))
                .map(ToOwned::to_owned)
                .collect()
        }

        const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        /// The start of what Sōzu writes for [`PARENT`]: the same trace, and a span of its own.
        const CHILD: &str = "traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-";

        /// The `tracestate` of a client goes on beside its `traceparent` only. Without a
        /// valid one it belongs to no trace that a backend could know, and the trace that
        /// Sōzu starts then has no state yet.
        ///
        /// TO SEE THIS RED: drop the `tracestate.elide()` that
        /// `HttpContext::on_request_headers` makes when it has no trace to go on with.
        #[test]
        fn a_tracestate_without_a_valid_traceparent_is_not_forwarded() {
            let kept = forwarded(&format!("traceparent: {PARENT}\r\ntracestate: a=1\r\n"));
            assert_eq!(kept.len(), 2, "{kept:?}");
            assert!(kept[0].starts_with(CHILD), "{kept:?}");
            assert_eq!(kept[1], "tracestate: a=1");

            for fields in [
                "tracestate: a=1\r\n",
                "traceparent: 00-too-short\r\ntracestate: a=1\r\n",
                "tracestate: a=1\r\ntraceparent: 00-too-short\r\n",
            ] {
                let lines = forwarded(fields);
                assert_eq!(lines.len(), 1, "{fields:?}: {lines:?}");
                assert!(lines[0].starts_with("traceparent: 00-"), "{lines:?}");
                assert!(!lines[0].starts_with(CHILD), "{lines:?}");
            }
        }

        /// Of several `traceparent` lines, or `tracestate` ones, the last goes on alone.
        ///
        /// TO SEE THIS RED: in the walk of `HttpContext::on_request_headers`, drop one of
        /// the two `hdr.elide()` that remove the line before.
        #[test]
        fn only_the_last_traceparent_and_the_last_tracestate_are_forwarded() {
            const OTHER: &str = "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01";
            let lines = forwarded(&format!(
                "traceparent: {OTHER}\r\ntracestate: a=1\r\ntraceparent: {PARENT}\r\n\
                 tracestate: b=2\r\ntracestate: c=3\r\n"
            ));
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert!(lines[0].starts_with(CHILD), "{lines:?}");
            assert_eq!(lines[1], "tracestate: c=3");
        }

        #[test]
        fn test_parse_build_roundtrip() {
            let trace_id: [u8; 32] = *b"4bf92f3577b34da6a3ce929d0e0e4736";
            let parent_id: [u8; 16] = *b"00f067aa0ba902b7";

            // Build a traceparent from known IDs
            let built = build_traceparent(&trace_id, &parent_id);

            // Verify that the built value matches the expected static string,
            // then parse that static string back to confirm roundtrip.
            let expected: &[u8] = b"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
            assert_eq!(&built[..], expected);

            let store = kawa::Store::Static(expected);
            let (parsed_trace_id, parsed_parent_id) = parse_traceparent(&store, expected).unwrap();

            assert_eq!(parsed_trace_id, trace_id);
            assert_eq!(parsed_parent_id, parent_id);
        }
    }

    // ── Content-Length field value: 1*DIGIT ────────────────────────────

    /// Parse `bytes` as a `kind` message through the real parser, and so
    /// through `on_request_headers` / `on_response_headers`, on a fresh
    /// context — the way `ConnectionH1::handle_read` drives it.
    fn parse_framed(
        pool: &mut crate::pool::Pool,
        kind: kawa::Kind,
        bytes: &[u8],
    ) -> GenericHttpStream {
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kind,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
        kawa.storage.fill(bytes.len());
        kawa::h1::parse(&mut kawa, &mut make_context());
        kawa
    }

    /// RFC 9110 §8.6: `Content-Length = 1*DIGIT`, and a sender MUST NOT
    /// forward a message whose Content-Length does not match that grammar.
    /// kawa 0.7.1 read the value with `usize::from_str`, which also accepts
    /// one leading `+`: `Content-Length: +5` framed a 5-byte body and was
    /// forwarded verbatim, handing any backend that refuses or re-reads
    /// that spelling a body it would take for the next request (CWE-444).
    ///
    /// kawa >= 0.7.2 refuses every row here itself (`Invalid Content-Length
    /// field value`, CleverCloud/kawa#26) before `on_request_headers` runs;
    /// under kawa 0.7.1 the `+` rows reached it. The test pins the outcome —
    /// the request is refused — whichever layer refuses it, and that the
    /// Sōzu clause neither relaxes nor depends on kawa's refusal.
    ///
    /// TO SEE THIS RED: deleting the Content-Length clause of
    /// `on_request_headers` alone no longer turns it red, since kawa >= 0.7.2
    /// refuses every row first. Either see the clause's own predicate fail in
    /// `the_content_length_helper_judges_every_non_digit_value`, or pin
    /// kawa 0.7.1 (`kawa = { version = "=0.7.1", default-features = false }`
    /// in the root `Cargo.toml`, in place of the path dependency)
    /// and delete the clause: the `plus`, `plus-zero` and
    /// `plus-then-canonical` rows then parse clean. Under that pin the
    /// `canonical-then-plus` assertion fails even with the clause present:
    /// that refusal is kawa's alone, since kawa 0.7.1 elided the `+5` line.
    #[test]
    fn a_request_content_length_that_is_not_only_digits_is_rejected() {
        let cases: [(&str, &[u8]); 13] = [
            ("plus", b"+5"),
            ("plus-zero", b"+0"),
            ("minus-zero", b"-0"),
            ("plus-alone", b"+"),
            ("list-of-equal-values", b"5, 5"),
            ("list-without-space", b"5,5"),
            ("inner-space", b"5 5"),
            ("hexadecimal", b"0x5"),
            ("decimal-point", b"5.0"),
            ("overflow", b"99999999999999999999999"),
            ("arabic-indic-digit", "\u{0665}".as_bytes()),
            ("fullwidth-digit", "\u{FF15}".as_bytes()),
            ("empty", b""),
        ];
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (label, value) in cases {
            let request = [
                &b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Length: "[..],
                value,
                b"\r\n\r\nHello",
            ]
            .concat();
            let kawa = parse_framed(&mut pool, kawa::Kind::Request, &request);
            assert!(
                kawa.is_error(),
                "{label}: a Content-Length that is not 1*DIGIT must be refused, got {:?} with {:?}",
                kawa.parsing_phase,
                kawa.body_size
            );
        }

        // kawa elides a second Content-Length equal to the first, so the
        // FIRST line is the one that survives to be forwarded — and so the
        // one the guard judges.
        let request = b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Length: +5\r\nContent-Length: 5\r\n\r\nHello";
        let kawa = parse_framed(&mut pool, kawa::Kind::Request, request);
        assert!(
            kawa.is_error(),
            "plus-then-canonical: the surviving `+5` must be refused, got {:?}",
            kawa.parsing_phase
        );
        // Hand the pool's only buffer back for the next parse.
        drop(kawa);

        // The mirror order. kawa 0.7.1 parsed the second line as 5, elided
        // it as equal to the first and forwarded only `5`. kawa >= 0.7.2
        // judges every line against `1*DIGIT` before comparing it, so the
        // message carries an invalid Content-Length field line and is
        // refused (RFC 9112 §6.3 rule 5) — the same verdict as the order
        // above, no longer one that depends on which line comes first.
        let request = b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\nContent-Length: +5\r\n\r\nHello";
        let kawa = parse_framed(&mut pool, kawa::Kind::Request, request);
        assert!(
            kawa.is_error(),
            "canonical-then-plus: a `+5` field line must be refused, got {:?}",
            kawa.parsing_phase
        );
    }

    /// `has_non_digit_content_length` on its own, over hand-built header
    /// blocks. kawa refuses `-0`, `0x5`, `5 5` and the empty value before
    /// `on_request_headers` runs — and, since 0.7.2, `+5` too — so the
    /// parse-driven tests above prove kawa's refusal, not the helper's: a
    /// helper narrowed to a leading `+`, or not called at all, would still
    /// pass them. This test is the one that pins the helper's own `1*DIGIT`
    /// contract, and that an elided line is not judged.
    ///
    /// TO SEE THIS RED, narrow the helper's predicate to
    /// `val.first() == Some(&b'+')`: the `-0`, `0x5`, `5 5` and empty rows
    /// then read `false`.
    #[test]
    fn the_content_length_helper_judges_every_non_digit_value() {
        fn content_length(val: &'static [u8], elided: bool) -> GenericHttpStream {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let mut kawa: GenericHttpStream = kawa::Kawa::new(
                kawa::Kind::Request,
                kawa::Buffer::new(
                    pool.checkout()
                        .expect("the test pool must hand out a buffer"),
                ),
            );
            let mut pair = kawa::Pair {
                key: kawa::Store::Static(b"Content-Length"),
                val: kawa::Store::Static(val),
            };
            if elided {
                pair.elide();
            }
            kawa.push_block(kawa::Block::Header(pair));
            kawa
        }
        let cases: [(&str, &'static [u8], bool, bool); 7] = [
            ("minus-zero", b"-0", false, true),
            ("hexadecimal", b"0x5", false, true),
            ("inner-space", b"5 5", false, true),
            ("empty", b"", false, true),
            ("leading-zeros", b"005", false, false),
            ("zero", b"0", false, false),
            ("elided-plus", b"+5", true, false),
        ];
        for (label, val, elided, expected) in cases {
            assert_eq!(
                has_non_digit_content_length(&content_length(val, elided)),
                expected,
                "{label}"
            );
        }
    }

    /// Non-regression for the Content-Length clause of `on_request_headers`:
    /// it judges only the Content-Length that is forwarded.
    ///
    /// - `005` matches `1*DIGIT`: it is legal and forwarded as sent, exactly
    ///   as the H2 path (`write_regular_header`,
    ///   `crates/kawa/src/protocol/h2/headers.rs`) forwards it.
    /// - `+5` beside `Transfer-Encoding: chunked`: kawa elided the
    ///   Content-Length (RFC 9110 §6.3 — Transfer-Encoding overrides it)
    ///   without reading its value, so nothing non-canonical is forwarded.
    ///
    /// `5` then `+5` is no longer a row here: kawa 0.7.1 elided the second
    /// line as equal to the first and forwarded `5`, while kawa >= 0.7.2
    /// refuses the `+5` line itself, so that request is now pinned as
    /// refused in `a_request_content_length_that_is_not_only_digits_is_rejected`.
    #[test]
    fn a_forwarded_content_length_is_only_digits() {
        let cases: [(&str, &[u8], &str); 3] = [
            (
                "canonical",
                b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nHello",
                "Content-Length: 5\r\n",
            ),
            (
                "leading-zeros",
                b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Length: 005\r\n\r\nHello",
                "Content-Length: 005\r\n",
            ),
            (
                "plus-beside-chunked",
                b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Length: +5\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nHello\r\n0\r\n\r\n",
                "Transfer-Encoding: chunked\r\n",
            ),
        ];
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (label, request, expected) in cases {
            let mut kawa = parse_framed(&mut pool, kawa::Kind::Request, request);
            assert!(
                !kawa.is_error(),
                "{label}: must be accepted, got {:?}",
                kawa.parsing_phase
            );
            let forwarded = serialized_request(&mut kawa);
            assert!(
                forwarded.contains(expected),
                "{label}: expected {expected:?} in {forwarded:?}"
            );
            assert!(
                !forwarded.contains('+'),
                "{label}: a signed Content-Length must never be forwarded: {forwarded:?}"
            );
            assert_eq!(
                forwarded.matches("Content-Length").count(),
                usize::from(label != "plus-beside-chunked"),
                "{label}: exactly the framing Content-Length is forwarded: {forwarded:?}"
            );
        }
    }

    /// The response mirror: a backend's `Content-Length: +5` fails the
    /// response parse, which the mux answers with a 502 before any byte of
    /// it reaches the client (`shared::end_stream_decision`).
    ///
    /// kawa >= 0.7.2 already fails such a response itself
    /// (CleverCloud/kawa#26), before `on_response_headers` runs.
    ///
    /// TO SEE THIS RED: deleting the Content-Length clause of
    /// `on_response_headers` alone no longer turns it red. Pin
    /// kawa 0.7.1 (`kawa = { version = "=0.7.1", default-features = false }`
    /// in the root `Cargo.toml`, in place of the path dependency)
    /// and delete the clause; the helper's own predicate is pinned by
    /// `the_content_length_helper_judges_every_non_digit_value`.
    #[test]
    fn a_response_content_length_that_is_not_only_digits_is_rejected() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for status in ["200 OK", "204 No Content", "304 Not Modified"] {
            let response = format!("HTTP/1.1 {status}\r\nContent-Length: +5\r\n\r\nHello");
            let kawa = parse_framed(&mut pool, kawa::Kind::Response, response.as_bytes());
            assert!(
                kawa.is_error(),
                "{status}: a signed Content-Length must fail the response, got {:?}",
                kawa.parsing_phase
            );
        }
        let kawa = parse_framed(
            &mut pool,
            kawa::Kind::Response,
            b"HTTP/1.1 200 OK\r\nContent-Length: 005\r\n\r\nHello",
        );
        assert!(
            !kawa.is_error(),
            "a 1*DIGIT Content-Length must still be accepted, got {:?}",
            kawa.parsing_phase
        );
    }

    // ── Transfer-Encoding: chunked once, and only in HTTP/1.1 ──────────

    /// RFC 9112 §6.1: a sender MUST NOT apply the chunked coding more than
    /// once to a body. kawa frames `chunked, chunked` on its final coding and
    /// accepts it, so Sōzu forwarded the list as sent and left the backend to
    /// decide what the first coding stands for. The refusal is about the
    /// coding, not the word: a coding whose name only contains it is another
    /// coding, and an empty list element is none.
    ///
    /// TO SEE THIS RED, delete the `te_repeats_chunked` clause of
    /// `on_request_headers`: every refused row then parses clean.
    #[test]
    fn a_transfer_encoding_that_lists_chunked_twice_is_rejected() {
        let request = |value: &str| {
            format!(
                "POST /api HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: {value}\r\n\r\n5\r\nHello\r\n0\r\n\r\n"
            )
        };
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for value in [
            "chunked, chunked",
            "chunked,chunked",
            "Chunked\t, CHUNKED",
            "chunked, , chunked",
            "chunked, gzip, chunked",
            "chunked;level=1, chunked",
        ] {
            let kawa = parse_framed(&mut pool, kawa::Kind::Request, request(value).as_bytes());
            assert!(
                kawa.is_error(),
                "{value}: chunked applied twice must be refused, got {:?}",
                kawa.parsing_phase
            );
        }
        for value in [
            "chunked",
            "gzip, chunked",
            ", chunked",
            "x-chunked, chunked",
            "gzip;level=chunked, chunked",
        ] {
            let mut kawa = parse_framed(&mut pool, kawa::Kind::Request, request(value).as_bytes());
            assert!(
                kawa.is_terminated(),
                "{value}: must be accepted whole, got {:?}",
                kawa.parsing_phase
            );
            let forwarded = serialized_request(&mut kawa);
            assert!(
                forwarded.contains(&format!("Transfer-Encoding: {value}\r\n"))
                    && forwarded.ends_with("\r\n\r\n5\r\nHello\r\n0\r\n\r\n"),
                "{value}: must be forwarded as sent, got {forwarded:?}"
            );
        }
    }

    /// RFC 9112 §6.1: Transfer-Encoding came with HTTP/1.1, and the framing of
    /// an HTTP/1.0 message that carries it is faulty, even with a
    /// Content-Length beside it. kawa frames the body as chunked, and Sōzu
    /// forwarded the request as `HTTP/1.0` on a backend connection it keeps
    /// open: a backend that ignores Transfer-Encoding in HTTP/1.0 read an
    /// empty body and, under `Connection: keep-alive`, the chunks as its next
    /// request (CWE-444).
    ///
    /// TO SEE THIS RED, delete the `is_http10` clause of
    /// `on_request_headers`: every refused row then parses clean.
    #[test]
    fn an_http10_request_with_a_transfer_encoding_is_rejected() {
        const CHUNKED_BODY: &str = "\r\n5\r\nHello\r\n0\r\n\r\n";
        let request = |version: &str, fields: &str, body: &str| {
            format!("POST /api {version}\r\nHost: example.com\r\n{fields}{body}")
        };
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for fields in [
            "Transfer-Encoding: chunked\r\n",
            "Transfer-Encoding: gzip, chunked\r\n",
            "Content-Length: 5\r\nTransfer-Encoding: chunked\r\n",
            "Connection: keep-alive\r\nTransfer-Encoding: chunked\r\n",
        ] {
            let message = request("HTTP/1.0", fields, CHUNKED_BODY);
            let kawa = parse_framed(&mut pool, kawa::Kind::Request, message.as_bytes());
            assert!(
                kawa.is_error(),
                "{fields:?}: must be refused in HTTP/1.0, got {:?}",
                kawa.parsing_phase
            );
            drop(kawa);
            // The version is what is refused: the same fields pass in HTTP/1.1.
            let message = request("HTTP/1.1", fields, CHUNKED_BODY);
            let kawa = parse_framed(&mut pool, kawa::Kind::Request, message.as_bytes());
            assert!(
                kawa.is_terminated(),
                "{fields:?}: must be accepted in HTTP/1.1, got {:?}",
                kawa.parsing_phase
            );
        }
        // An HTTP/1.0 request frames its body with a Content-Length, or has none.
        for (fields, body) in [("Content-Length: 5\r\n", "\r\nHello"), ("", "\r\n")] {
            let message = request("HTTP/1.0", fields, body);
            let kawa = parse_framed(&mut pool, kawa::Kind::Request, message.as_bytes());
            assert!(
                kawa.is_terminated(),
                "{fields:?}: must be accepted in HTTP/1.0, got {:?}",
                kawa.parsing_phase
            );
        }
    }

    /// Each request refused for its `Transfer-Encoding` counts once in
    /// `http.frontend.transfer_encoding_smuggling`, whichever clause refuses it, and one
    /// that kawa and Sōzu read alike does not.
    ///
    /// TO SEE THIS RED: drop `incr!(names::http::FRONTEND_TE_SMUGGLING)` from
    /// `HttpContext::on_request_headers`.
    #[test]
    fn a_request_refused_for_its_transfer_encoding_is_counted() {
        let refused = || proxy_counter(names::http::FRONTEND_TE_SMUGGLING);
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (version, fields, counted) in [
            ("1.1", "Transfer-Encoding: chunked, chunked\r\n", 1),
            (
                "1.1",
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
                1,
            ),
            ("1.0", "Transfer-Encoding: chunked\r\n", 1),
            ("1.1", "Transfer-Encoding: chunked\r\n", 0),
            ("1.1", "Transfer-Encoding: gzip, chunked\r\n", 0),
        ] {
            let request = format!(
                "POST /api HTTP/{version}\r\nHost: example.com\r\n{fields}\r\n5\r\nHello\r\n0\r\n\r\n"
            );
            let before = refused();
            let kawa = parse_framed(&mut pool, kawa::Kind::Request, request.as_bytes());
            assert_eq!(kawa.is_error(), counted == 1, "HTTP/{version}, {fields:?}");
            assert_eq!(refused() - before, counted, "HTTP/{version}, {fields:?}");
        }
    }

    // ── request-target: no fragment ────────────────────────────────────

    /// RFC 9112 §3.2: a request-target has no fragment, so it never holds a
    /// `#`. kawa admits one in the request line and keeps it in the path the
    /// router matches raw: `GET /panel#` missed an `EQUALS`, an anchored
    /// `REGEX` or a `REGEX_PATH` rule for `/panel`, reached a broader
    /// frontend of the same host without its `required_auth` or deny, and
    /// was forwarded as sent to a backend that may drop the fragment and
    /// serve `/panel`. Every form of target carrying one is refused, the
    /// absolute form included, whether the `#` follows the path or the
    /// authority.
    ///
    /// kawa refuses none of these rows itself, so this test goes red on the
    /// clause alone. TO SEE THIS RED, delete the request-target clause of
    /// `on_request_headers`: every row then parses clean.
    #[test]
    fn a_request_target_carrying_a_fragment_is_rejected() {
        let cases: [(&str, &[u8]); 5] = [
            ("empty-fragment", b"/panel#"),
            ("fragment", b"/panel#x"),
            ("fragment-after-query", b"/panel?x=1#y"),
            ("absolute-form", b"http://example.com/panel#"),
            (
                "absolute-form-after-authority",
                b"http://example.com#/panel",
            ),
        ];
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (label, target) in cases {
            let request = [
                &b"GET "[..],
                target,
                b" HTTP/1.1\r\nHost: example.com\r\n\r\n",
            ]
            .concat();
            let kawa = parse_framed(&mut pool, kawa::Kind::Request, &request);
            assert!(
                kawa.is_error(),
                "{label}: a request-target carrying `#` must be refused, got {:?}",
                kawa.parsing_phase
            );
        }
    }

    /// Non-regression for the request-target clause of `on_request_headers`:
    /// it judges the request-target alone. A `#` in a header value or in the
    /// body, and a percent-encoded `%23`, which is not a fragment, are
    /// forwarded as sent.
    #[test]
    fn a_hash_outside_the_request_target_is_forwarded() {
        let cases: [(&str, &[u8], &[&str]); 5] = [
            (
                "path",
                b"GET /panel HTTP/1.1\r\nHost: example.com\r\n\r\n",
                &["GET /panel HTTP/1.1\r\n"],
            ),
            (
                "query",
                b"GET /panel?x=1 HTTP/1.1\r\nHost: example.com\r\n\r\n",
                &["GET /panel?x=1 HTTP/1.1\r\n"],
            ),
            (
                "percent-encoded",
                b"GET /open%23x HTTP/1.1\r\nHost: example.com\r\n\r\n",
                &["GET /open%23x HTTP/1.1\r\n"],
            ),
            (
                "header-value",
                b"GET /open HTTP/1.1\r\nHost: example.com\r\nX-Note: a#b\r\n\r\n",
                &["GET /open HTTP/1.1\r\n", "X-Note: a#b\r\n"],
            ),
            (
                "body",
                b"POST /open HTTP/1.1\r\nHost: example.com\r\nContent-Length: 3\r\n\r\na#b",
                &["POST /open HTTP/1.1\r\n", "\r\n\r\na#b"],
            ),
        ];
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (label, request, expected) in cases {
            let mut kawa = parse_framed(&mut pool, kawa::Kind::Request, request);
            assert!(
                !kawa.is_error(),
                "{label}: must be accepted, got {:?}",
                kawa.parsing_phase
            );
            let forwarded = serialized_request(&mut kawa);
            for want in expected {
                assert!(
                    forwarded.contains(want),
                    "{label}: expected {want:?} in {forwarded:?}"
                );
            }
        }
    }

    // ── method: no CONNECT ─────────────────────────────────────────────

    /// RFC 9110 §9.3.6: CONNECT asks the recipient for a tunnel to the
    /// authority in its target. Sōzu sets up none: it forwarded the request
    /// as any other, to the cluster its authority routed to, and relayed the
    /// backend's answer as a framed response. Every CONNECT is refused, in
    /// any case of the method, with or without a body, and counted in
    /// `http.frontend.connect_method`.
    ///
    /// kawa refuses none of these rows itself, so this test goes red on the
    /// clause alone. TO SEE THIS RED, delete the CONNECT clause of
    /// `on_request_headers`: every row then parses clean.
    #[test]
    fn a_connect_request_is_rejected() {
        let cases: [(&str, &[u8]); 5] = [
            (
                "authority-form",
                b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
            ),
            (
                "lowercase",
                b"connect example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
            ),
            (
                "mixed-case",
                b"Connect example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
            ),
            (
                "without-a-port",
                b"CONNECT example.com HTTP/1.1\r\nHost: example.com\r\n\r\n",
            ),
            (
                "with-a-body",
                b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\
                  Content-Length: 3\r\n\r\nabc",
            ),
        ];
        let counter = names::http::FRONTEND_CONNECT_METHOD;
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (label, request) in cases {
            let before = proxy_counter(counter);
            let kawa = parse_framed(&mut pool, kawa::Kind::Request, request);
            assert!(
                matches!(
                    kawa.parsing_phase,
                    kawa::ParsingPhase::Error {
                        kind: kawa::ParsingErrorKind::Processing {
                            message: "the CONNECT method is not supported"
                        },
                        ..
                    }
                ),
                "{label}: a CONNECT must be refused by the CONNECT clause, got {:?}",
                kawa.parsing_phase
            );
            assert_eq!(
                proxy_counter(counter) - before,
                1,
                "{label}: the refusal is counted once in {counter}"
            );
        }
    }

    /// Non-regression for the CONNECT clause of `on_request_headers`: it
    /// judges the whole method, and the method alone. A method that only
    /// starts with, ends with or is a prefix of `CONNECT` is a token like any
    /// other, and `CONNECT` in a path, a header value or a body is not a
    /// method. None of them is counted.
    #[test]
    fn a_method_that_is_not_connect_is_forwarded() {
        let cases: [(&str, &[u8], &str); 6] = [
            (
                "longer-method",
                b"CONNECTX /x HTTP/1.1\r\nHost: example.com\r\n\r\n",
                "CONNECTX /x HTTP/1.1\r\n",
            ),
            (
                "shorter-method",
                b"CONNEC /x HTTP/1.1\r\nHost: example.com\r\n\r\n",
                "CONNEC /x HTTP/1.1\r\n",
            ),
            (
                "suffix-method",
                b"XCONNECT /x HTTP/1.1\r\nHost: example.com\r\n\r\n",
                "XCONNECT /x HTTP/1.1\r\n",
            ),
            (
                "path",
                b"GET /CONNECT HTTP/1.1\r\nHost: example.com\r\n\r\n",
                "GET /CONNECT HTTP/1.1\r\n",
            ),
            (
                "header-value",
                b"GET /x HTTP/1.1\r\nHost: example.com\r\nX-Method: CONNECT\r\n\r\n",
                "X-Method: CONNECT\r\n",
            ),
            (
                "body",
                b"POST /x HTTP/1.1\r\nHost: example.com\r\nContent-Length: 7\r\n\r\nCONNECT",
                "\r\n\r\nCONNECT",
            ),
        ];
        let counter = names::http::FRONTEND_CONNECT_METHOD;
        let before = proxy_counter(counter);
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (label, request, expected) in cases {
            let mut kawa = parse_framed(&mut pool, kawa::Kind::Request, request);
            assert!(
                !kawa.is_error(),
                "{label}: must be accepted, got {:?}",
                kawa.parsing_phase
            );
            let forwarded = serialized_request(&mut kawa);
            assert!(
                forwarded.contains(expected),
                "{label}: expected {expected:?} in {forwarded:?}"
            );
        }
        assert_eq!(proxy_counter(counter), before, "nothing here is a CONNECT");
    }

    // ── header-editing allocations ─────────────────────────────────────

    /// A bare keep-alive request: no forwarding header, no `X-Request-Id`,
    /// no `User-Agent`, so every header the editor adds is synthesised.
    const BARE_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";

    /// Parse `request` through the real parser, and so through
    /// `on_request_headers`, into `kawa`, and return the heap allocations
    /// the parse made.
    ///
    /// `kawa` is cleared first, the way the H1 keep-alive path clears a
    /// stream's front kawa between two requests, so a caller that parses on
    /// the same kawa twice measures the second parse without the growth of
    /// kawa's own block queue.
    fn allocations_of_request_parse(
        ctx: &mut HttpContext,
        kawa: &mut GenericHttpStream,
        request: &[u8],
    ) -> usize {
        use crate::test_allocations::allocations;
        kawa.clear();
        kawa.storage.clear();
        kawa.storage.space()[..request.len()].copy_from_slice(request);
        kawa.storage.fill(request.len());
        let before = allocations();
        kawa::h1::parse(kawa, ctx);
        let parsed = allocations() - before;
        assert!(kawa.is_main_phase(), "premise: the request must parse");
        parsed
    }

    /// A kawa on its own pool buffer, its block queue warmed by one parse on
    /// a throwaway context so later measurements see only the editor.
    fn warm_request_kawa(pool: &mut crate::pool::Pool) -> GenericHttpStream {
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Request,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        allocations_of_request_parse(&mut make_context(), &mut kawa, BARE_REQUEST);
        kawa
    }

    /// The bytes `kawa` would send upstream, serialised the way
    /// `ConnectionH1::poll_write_target` serialises them.
    fn serialized_request(kawa: &mut GenericHttpStream) -> String {
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect::<Vec<u8>>();
        String::from_utf8(bytes).expect("the serialised request must be UTF-8")
    }

    /// The `traceparent` line `on_request_headers` synthesises for a request
    /// that carried none, rendered from the ids it recorded on `ctx.otel`;
    /// empty without the `opentelemetry` feature, which adds no header.
    fn synthesised_traceparent_line(ctx: &HttpContext) -> String {
        #[cfg(feature = "opentelemetry")]
        {
            let otel = ctx
                .otel
                .as_ref()
                .expect("on_request_headers records the trace context it forwards");
            let value = build_traceparent(&otel.trace_id, &otel.span_id);
            format!(
                "traceparent: {}\r\n",
                from_utf8(&value).expect("a traceparent is ASCII hex")
            )
        }
        #[cfg(not(feature = "opentelemetry"))]
        {
            let _ = ctx;
            String::new()
        }
    }

    /// Heap operations of the `traceparent` header `on_request_headers`
    /// synthesises under the `opentelemetry` feature: its value is built on
    /// the stack (`build_traceparent`) and copied once
    /// (`kawa::Store::from_slice`), the same one exact copy as every other
    /// synthesised header. Without the feature there is no such header.
    const SYNTHESISED_TRACEPARENT: usize = if cfg!(feature = "opentelemetry") {
        1
    } else {
        0
    };

    /// The first request of a connection: every forwarding header is
    /// synthesised from the connection's forwarding values, which one
    /// scratch renders and each copies out once; the request id is rendered
    /// once. The next requests reuse the values
    /// (`keep_alive_requests_reuse_the_connection_forwarding_hop`).
    ///
    /// The seven: `authority` and `path` captured for routing and the access
    /// log (2), the scratch (1), the `X-Forwarded-For` hop, the `Forwarded`
    /// element and the `X-Forwarded-Port` value (3), and the one rendering of
    /// the request id that `X-Request-Id`, the access log and the `Sozu-Id`
    /// value share (1). The default `Sozu-Id` name is a `'static` literal
    /// (0). Under the `opentelemetry` feature, the synthesised `traceparent`
    /// adds its one copy ([`SYNTHESISED_TRACEPARENT`]).
    ///
    /// TO SEE THIS RED, either of:
    /// - in `on_request_headers`, allocate a scratch for every request again
    ///   to extend the client chains in, as the recipe of
    ///   `a_client_chain_costs_one_exact_copy_per_extended_header` does.
    ///   Measured: `left: 8, right: 7`.
    /// - render the id per header again: `kawa::Store::from_string(
    ///   self.id.to_string())` for the `Sozu-Id` value, `from_string(
    ///   self.sozu_id_header.clone())` for its name, and a `self.id
    ///   .to_string()` copied for `X-Request-Id`. Measured: `left: 10,
    ///   right: 7`.
    #[test]
    fn a_bare_request_costs_one_scratch_and_one_copy_per_forwarding_header() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = make_context();

        let first = allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);

        assert_eq!(
            first,
            7 + SYNTHESISED_TRACEPARENT,
            "a bare request's header editing must cost one scratch, one exact \
             copy per synthesised forwarding header and one rendering of the \
             request id"
        );
    }

    /// Parse `response` through the real parser, and so through
    /// `on_response_headers`, into a warm response kawa; return the heap
    /// allocations the parse made and the serialised response.
    fn response_parse(ctx: &mut HttpContext, response: &[u8]) -> (usize, String) {
        use crate::test_allocations::allocations;
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Response,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        let mut measured = 0;
        // The first parse warms kawa's block queue on a throwaway context.
        for context in [&mut make_context(), ctx] {
            kawa.clear();
            kawa.storage.clear();
            kawa.storage.space()[..response.len()].copy_from_slice(response);
            kawa.storage.fill(response.len());
            let before = allocations();
            kawa::h1::parse(&mut kawa, context);
            measured = allocations() - before;
            assert!(kawa.is_main_phase(), "premise: the response must parse");
        }
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect::<Vec<u8>>();
        (
            measured,
            String::from_utf8(bytes).expect("the serialised response must be UTF-8"),
        )
    }

    /// The response's `Sozu-Id` shares the rendering the request generated
    /// for `X-Request-Id`, and still carries Sōzu's own id when the client
    /// chose its `X-Request-Id`.
    ///
    /// Nothing is left to allocate on the generated path: the standard `OK`
    /// reason is captured for the access log as a `'static` phrase
    /// (`standard_reason`).
    ///
    /// TO SEE THIS RED, either of:
    /// - in `on_response_headers`, push the correlation header as `key:
    ///   kawa::Store::from_string(self.sozu_id_header.clone())` and `val:
    ///   kawa::Store::from_string(self.id.to_string())`. Measured: `left: 2,
    ///   right: 0`.
    /// - capture every reason as a copy again, `.map(|reason|
    ///   Cow::Owned(reason.to_owned()))`. Measured: `left: 1, right: 0`.
    #[test]
    fn a_response_shares_the_request_id_rendering() {
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);

        let mut generated = make_context();
        allocations_of_request_parse(&mut generated, &mut kawa, BARE_REQUEST);
        let (allocations, response) = response_parse(&mut generated, RESPONSE);
        let id = generated.id.to_string();
        assert_eq!(
            response,
            format!("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nSozu-Id: {id}\r\n\r\n")
        );
        assert_eq!(
            allocations, 0,
            "the response must share the id rendering the request generated \
             and borrow its standard reason"
        );

        let mut client_chosen = make_context();
        allocations_of_request_parse(
            &mut client_chosen,
            &mut kawa,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Request-Id: client-chosen\r\n\r\n",
        );
        let (_, response) = response_parse(&mut client_chosen, RESPONSE);
        assert_eq!(
            response,
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nSozu-Id: {}\r\n\r\n",
                client_chosen.id
            ),
            "the correlation header carries Sōzu's id, not the client's"
        );
    }

    /// The reason of a response is captured for the access log as the
    /// `'static` phrase RFC 9110 §15 registers for its code when the backend
    /// sent exactly that phrase, and as a verbatim copy otherwise — a
    /// different phrase, a different case, an older name or an unregistered
    /// code. The forwarded bytes come from kawa's status line either way and
    /// stay byte-exact across the keep-alive requests of a connection.
    ///
    /// TO SEE THIS RED: capture every reason as a copy again, `.map(|reason|
    /// Cow::Owned(reason.to_owned()))` in `on_response_headers`. Measured:
    /// `left: 1, right: 0` on the first, standard, response.
    #[test]
    fn a_response_reason_is_borrowed_when_standard_and_copied_otherwise() {
        let cases: [(&[u8], &str, usize); 8] = [
            (b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", "OK", 0),
            (b"HTTP/1.1 200 Fine\r\nContent-Length: 0\r\n\r\n", "Fine", 1),
            (b"HTTP/1.1 200 ok\r\nContent-Length: 0\r\n\r\n", "ok", 1),
            (
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                "Not Found",
                0,
            ),
            (
                b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\n\r\n",
                "Payload Too Large",
                1,
            ),
            (
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                "Service Unavailable",
                0,
            ),
            (
                b"HTTP/1.1 599 Network Connect Timeout Error\r\nContent-Length: 0\r\n\r\n",
                "Network Connect Timeout Error",
                1,
            ),
            (
                b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\r\n",
                "Found",
                0,
            ),
        ];
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = make_context();

        for (response, reason, cost) in cases {
            allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
            let (allocations, serialized) = response_parse(&mut ctx, response);
            let raw = from_utf8(response).expect("the response literal is ASCII");
            let headers_end = raw.len() - "\r\n".len();
            assert_eq!(
                serialized,
                format!("{}Sozu-Id: {}\r\n\r\n", &raw[..headers_end], ctx.id),
                "the forwarded response of {raw:?} is byte-exact"
            );
            assert_eq!(
                ctx.reason.as_deref(),
                Some(reason),
                "the access log records the reason of {raw:?} verbatim"
            );
            assert_eq!(
                allocations, cost,
                "capturing the reason of {raw:?} costs {cost} allocation(s)"
            );
            ctx.reset(Ulid::generate());
        }
    }

    /// The access log records a value as it came when it is UTF-8, and with
    /// `%XX` for each octet that is not part of a character otherwise: alone,
    /// at the end of a value that cuts a character, in an overlong form or in
    /// a surrogate.
    ///
    /// TO SEE THIS RED: write `String::from_utf8_lossy(value)` instead. The
    /// first value that is not UTF-8 then reads `caf\u{fffd} 1.0`.
    #[test]
    fn a_logged_value_escapes_what_is_not_utf8_and_nothing_else() {
        let cases: [(&[u8], &str); 11] = [
            (b"", ""),
            (b"curl/8.18.0", "curl/8.18.0"),
            (b"100%25", "100%25"),
            ("caf\u{e9} \u{1f980}".as_bytes(), "caf\u{e9} \u{1f980}"),
            (b"caf\xe9 1.0", "caf%E9 1.0"),
            (b"\xff\xa0", "%FF%A0"),
            (b"a\xc3\xa9\xe9b", "a\u{e9}%E9b"),
            (b"cut \xe2\x82", "cut %E2%82"),
            (b"cut \xe2\x82, then more", "cut %E2%82, then more"),
            (b"\xc0\xaf", "%C0%AF"),
            (b"\xed\xa0\x80", "%ED%A0%80"),
        ];
        for (value, logged) in cases {
            assert_eq!(logged_value(value), logged, "{}", value.escape_ascii());
            assert_eq!(
                matches!(logged_value(value), Cow::Borrowed(_)),
                from_utf8(value).is_ok(),
                "a value that is UTF-8 is not copied, and no other is borrowed"
            );
        }
        for octet in 0x80..=0xffu8 {
            assert_eq!(logged_value(&[octet]), format!("%{octet:02X}"));
        }
    }

    /// A client can send a field value that is not UTF-8, over HTTP/2 or to
    /// the tolerant HTTP/1.1 parser. Sōzu forwards it unchanged, and the
    /// access log holds it.
    ///
    /// TO SEE THIS RED: in `on_request_headers`, record one of the three
    /// values with `.and_then(|data| from_utf8(data).ok())`. The user agent
    /// and the chain are then `None`, and an `X-Request-Id` fails the
    /// assertion that the forwarded one is recorded.
    #[test]
    fn a_client_value_that_is_not_utf8_is_forwarded_and_recorded() {
        const FIELDS: [(&[u8], &[u8]); 3] = [
            (b"user-agent", b"caf\xe9 1.0"),
            (b"x-request-id", b"\xff\xa0-17"),
            (b"x-forwarded-for", b"192.0.2.7, \xff"),
        ];
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut request: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Request,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        request.detached.status_line = kawa::StatusLine::Request {
            version: kawa::Version::V20,
            method: kawa::Store::Static(b"GET"),
            uri: kawa::Store::Static(b"/"),
            authority: kawa::Store::Static(b"example.com"),
            path: kawa::Store::Static(b"/"),
        };
        for (key, val) in FIELDS {
            request.push_block(kawa::Block::Header(kawa::Pair {
                key: kawa::Store::Static(key),
                val: kawa::Store::Static(val),
            }));
        }
        let mut ctx = make_context();

        kawa::h1::ParserCallbacks::on_headers(&mut ctx, &mut request);

        assert_eq!(ctx.user_agent.as_deref(), Some("caf%E9 1.0"));
        assert_eq!(ctx.x_request_id.as_deref(), Some("%FF%A0-17"));
        assert_eq!(ctx.xff_chain.as_deref(), Some("192.0.2.7, %FF"));
        let forwarded = |name: &[u8]| {
            let buf = request.storage.buffer();
            let mut values = request.blocks.iter().filter_map(|block| match block {
                kawa::Block::Header(pair) if compare_no_case(pair.key.data(buf), name) => {
                    Some(pair.val.data(buf).to_vec())
                }
                _ => None,
            });
            let value = values.next();
            assert_eq!(values.next(), None, "one line per name");
            value
        };
        assert_eq!(forwarded(b"user-agent").as_deref(), Some(FIELDS[0].1));
        assert_eq!(forwarded(b"x-request-id").as_deref(), Some(FIELDS[1].1));
        let extended = [FIELDS[2].1, b", 10.0.0.1"].concat();
        assert_eq!(
            forwarded(b"x-forwarded-for").as_deref(),
            Some(extended.as_slice()),
            "Sōzu adds its hop behind the octets of the client"
        );
    }

    /// A backend whose reason phrase is in Latin-1, which RFC 9112 §4 allows
    /// (obs-text) and the tolerant parser accepts: the access log holds the
    /// phrase.
    ///
    /// TO SEE THIS RED: in `on_response_headers`, record the reason with
    /// `.and_then(|data| from_utf8(data).ok())`. The assertion behind it
    /// fails, `None` against the phrase.
    #[test]
    fn a_reason_that_is_not_utf8_is_recorded() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut response: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Response,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        response.detached.status_line = kawa::StatusLine::Response {
            version: kawa::Version::V11,
            code: 404,
            status: kawa::Store::Static(b"404"),
            reason: kawa::Store::Static(b"Non trouv\xe9"),
        };
        let mut ctx = make_context();

        kawa::h1::ParserCallbacks::on_headers(&mut ctx, &mut response);

        assert_eq!(ctx.reason.as_deref(), Some("Non trouv%E9"));
    }

    /// `render_ulid` agrees with `Ulid`'s own `Display` at both ends of the
    /// 128-bit range and on generated ids.
    #[test]
    fn render_ulid_matches_the_display_rendering() {
        let ids = [
            Ulid::from(0u128),
            Ulid::from(u128::MAX),
            Ulid::from(1u128 << 127),
            Ulid::generate(),
            Ulid::generate(),
            Ulid::generate(),
        ];
        for id in ids {
            assert_eq!(
                from_utf8(&render_ulid(id)).expect("a rendered ULID is ASCII"),
                id.to_string()
            );
        }
        assert_eq!(render_ulid(Ulid::from(u128::MAX))[0], b'7');
    }

    /// Byte-exact output of the header editing, for the synthesised headers
    /// and for the chains a client supplied, on the first request of a
    /// connection and on the next ones after `reset`: each request carries
    /// its own id, never the one of the request before it.
    #[test]
    fn header_editing_output_is_byte_exact_across_keep_alive_requests() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = HttpContext::new(
            Ulid::generate(),
            Ulid::generate(),
            Protocol::HTTP,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080),
            Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                54321,
            )),
            "SERVERID".to_owned(),
            "X-Edge-Id".to_owned(),
            false,
            true,
        );
        let mut seen = Vec::new();

        for request in 0..3 {
            let id = ctx.id.to_string();
            assert!(
                !seen.contains(&id),
                "request {request} of the connection reuses the id of an earlier one: {id}"
            );
            seen.push(id.clone());
            allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
            let traceparent = synthesised_traceparent_line(&ctx);
            assert_eq!(
                serialized_request(&mut kawa),
                format!(
                    "GET / HTTP/1.1\r\nHost: example.com\r\n\
                     X-Forwarded-For: 10.0.0.1\r\n\
                     Forwarded: proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                     X-Real-IP: 10.0.0.1\r\n\
                     {traceparent}\
                     X-Forwarded-Port: 8080\r\n\
                     X-Forwarded-Proto: http\r\n\
                     X-Request-Id: {id}\r\n\
                     X-Edge-Id: {id}\r\n\r\n"
                ),
                "request {request} of the connection"
            );
            assert_eq!(ctx.x_request_id.as_deref(), Some(id.as_str()));
            ctx.reset(Ulid::generate());
        }

        let id = ctx.id.to_string();
        assert!(
            !seen.contains(&id),
            "the request with a client X-Request-Id reuses an earlier id: {id}"
        );
        allocations_of_request_parse(
            &mut ctx,
            &mut kawa,
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\
              X-Forwarded-For: 192.0.2.7\r\n\
              Forwarded: for=192.0.2.7\r\n\
              X-Request-Id: client-chosen\r\n\r\n",
        );
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            serialized_request(&mut kawa),
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 192.0.2.7, 10.0.0.1\r\n\
                 Forwarded: for=192.0.2.7, proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                 X-Request-Id: client-chosen\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 X-Forwarded-Port: 8080\r\n\
                 X-Forwarded-Proto: http\r\n\
                 X-Edge-Id: {id}\r\n\r\n"
            ),
            "client chains are extended, a client X-Request-Id is kept verbatim"
        );
        assert_eq!(ctx.x_request_id.as_deref(), Some("client-chosen"));
    }

    // ── connection-scoped forwarding hop ───────────────────────────────

    /// A context whose forwarding inputs the caller chooses, with the
    /// default correlation header name.
    fn forwarding_context(
        protocol: Protocol,
        public_address: SocketAddr,
        session_address: SocketAddr,
        send_x_real_ip: bool,
    ) -> HttpContext {
        HttpContext::new(
            Ulid::generate(),
            Ulid::generate(),
            protocol,
            public_address,
            Some(session_address),
            "SERVERID".to_owned(),
            "Sozu-Id".to_owned(),
            false,
            send_x_real_ip,
        )
    }

    /// The second and later requests of a keep-alive connection reuse the
    /// forwarding values the first one rendered: `X-Forwarded-For`,
    /// `Forwarded`, `X-Real-IP` and `X-Forwarded-Port` then cost no heap
    /// operation at all.
    ///
    /// The three left: `authority` and `path` captured for routing and the
    /// access log (2), and the one rendering of the request id (1). Under
    /// the `opentelemetry` feature, the synthesised `traceparent` adds its
    /// one copy ([`SYNTHESISED_TRACEPARENT`]).
    ///
    /// TO SEE THIS RED: in `HttpContext::forwarding_hop`, rebuild the hop on
    /// every call instead of returning the cached one whose inputs match.
    /// Measured: `left: 7, right: 3` (the scratch and the three values).
    #[test]
    fn keep_alive_requests_reuse_the_connection_forwarding_hop() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = forwarding_context(
            Protocol::HTTP,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 54321),
            true,
        );

        let first = allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
        assert_eq!(
            first,
            7 + SYNTHESISED_TRACEPARENT,
            "the first request renders the connection's forwarding values once, \
             X-Real-IP sharing the X-Forwarded-For rendering"
        );
        for request in 1..4 {
            ctx.reset(Ulid::generate());
            let later = allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
            assert_eq!(
                later,
                3 + SYNTHESISED_TRACEPARENT,
                "request {request} of the connection must reuse the forwarding values"
            );
        }
    }

    /// A client-supplied chain is extended with one exact-size copy per
    /// header, the appended hop coming from the connection's rendering.
    ///
    /// The six on a later request: `authority` and `path` (2), the
    /// `xff_chain` snapshot for the access log (1), the extended
    /// `X-Forwarded-For` and `Forwarded` (2), and the request id (1).
    ///
    /// TO SEE THIS RED: in `on_request_headers`, extend the client chains in
    /// a `Vec::with_capacity(128)` scratch shared by both again, each copied
    /// out with `kawa::Store::from_slice`. Measured: `left: 7, right: 6`, the
    /// scratch.
    #[test]
    fn a_client_chain_costs_one_exact_copy_per_extended_header() {
        const CLIENT_CHAINS: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\
              X-Forwarded-For: 192.0.2.7\r\n\
              Forwarded: for=192.0.2.7\r\n\r\n";
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = make_context();

        allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
        ctx.reset(Ulid::generate());
        let later = allocations_of_request_parse(&mut ctx, &mut kawa, CLIENT_CHAINS);
        assert_eq!(
            later,
            6 + SYNTHESISED_TRACEPARENT,
            "a client chain costs one exact copy per extended header"
        );
    }

    /// The bytes forwarded on a keep-alive connection that alternates bare
    /// requests with requests carrying their own chains: a client chain is
    /// extended, never kept for the next request, and the IPv6 literals
    /// keep their RFC 7239 §6 brackets and quotes.
    #[test]
    fn a_client_chain_never_leaks_into_the_next_request() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = forwarding_context(
            Protocol::HTTPS,
            SocketAddr::new(
                IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
                443,
            ),
            SocketAddr::new(
                IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 1, 2)),
                50000,
            ),
            true,
        );
        let bare = |id: &str, traceparent: &str| {
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 2001:db8::1:2\r\n\
                 Forwarded: proto=https;for=\"[2001:db8::1:2]:50000\";by=\"[2001:db8::1]\"\r\n\
                 X-Real-IP: 2001:db8::1:2\r\n\
                 {traceparent}\
                 X-Forwarded-Port: 443\r\n\
                 X-Forwarded-Proto: https\r\n\
                 X-Request-Id: {id}\r\n\
                 Sozu-Id: {id}\r\n\r\n"
            )
        };

        for round in 0..2 {
            let id = ctx.id.to_string();
            allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
            let traceparent = synthesised_traceparent_line(&ctx);
            assert_eq!(
                serialized_request(&mut kawa),
                bare(&id, &traceparent),
                "bare request of round {round}"
            );
            assert_eq!(ctx.xff_chain, None);
            ctx.reset(Ulid::generate());

            let id = ctx.id.to_string();
            allocations_of_request_parse(
                &mut ctx,
                &mut kawa,
                b"GET / HTTP/1.1\r\nHost: example.com\r\n\
                  X-Forwarded-For: 192.0.2.7, 198.51.100.3\r\n\
                  Forwarded: for=192.0.2.7;proto=http\r\n\r\n",
            );
            let traceparent = synthesised_traceparent_line(&ctx);
            assert_eq!(
                serialized_request(&mut kawa),
                format!(
                    "GET / HTTP/1.1\r\nHost: example.com\r\n\
                     X-Forwarded-For: 192.0.2.7, 198.51.100.3, 2001:db8::1:2\r\n\
                     Forwarded: for=192.0.2.7;proto=http, \
                     proto=https;for=\"[2001:db8::1:2]:50000\";by=\"[2001:db8::1]\"\r\n\
                     X-Real-IP: 2001:db8::1:2\r\n\
                     {traceparent}\
                     X-Forwarded-Port: 443\r\n\
                     X-Forwarded-Proto: https\r\n\
                     X-Request-Id: {id}\r\n\
                     Sozu-Id: {id}\r\n\r\n"
                ),
                "request with client chains of round {round}"
            );
            assert_eq!(ctx.xff_chain.as_deref(), Some("192.0.2.7, 198.51.100.3"));
            ctx.reset(Ulid::generate());
        }
    }

    /// Changing an input of the forwarding values between two requests —
    /// the peer, the public address or the protocol — renders them again:
    /// a value is reused only for the inputs it was rendered from.
    #[test]
    fn a_changed_forwarding_input_renders_the_hop_again() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = forwarding_context(
            Protocol::HTTP,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 54321),
            true,
        );
        let expected = |ctx: &HttpContext, peer: &str, forwarded: &str, port: u16, proto: &str| {
            let id = ctx.id.to_string();
            let traceparent = synthesised_traceparent_line(ctx);
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: {peer}\r\n\
                 Forwarded: {forwarded}\r\n\
                 X-Real-IP: {peer}\r\n\
                 {traceparent}\
                 X-Forwarded-Port: {port}\r\n\
                 X-Forwarded-Proto: {proto}\r\n\
                 X-Request-Id: {id}\r\n\
                 Sozu-Id: {id}\r\n\r\n"
            )
        };

        allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
        assert_eq!(
            serialized_request(&mut kawa),
            expected(
                &ctx,
                "10.0.0.1",
                "proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1",
                8080,
                "http"
            )
        );

        ctx.reset(Ulid::generate());
        ctx.session_address = Some(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            40000,
        ));
        allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
        assert_eq!(
            serialized_request(&mut kawa),
            expected(
                &ctx,
                "10.0.0.2",
                "proto=http;for=\"10.0.0.2:40000\";by=127.0.0.1",
                8080,
                "http"
            ),
            "a new peer is rendered"
        );

        ctx.reset(Ulid::generate());
        ctx.public_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 8443);
        allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
        assert_eq!(
            serialized_request(&mut kawa),
            expected(
                &ctx,
                "10.0.0.2",
                "proto=http;for=\"10.0.0.2:40000\";by=192.0.2.1",
                8443,
                "http"
            ),
            "a new public address is rendered"
        );

        // The protocol alone changes: the addresses are the ones the cached
        // values were rendered from, so only the protocol can invalidate
        // them — a stale `Forwarded` would still say `proto=http`.
        ctx.reset(Ulid::generate());
        ctx.protocol = Protocol::HTTPS;
        allocations_of_request_parse(&mut ctx, &mut kawa, BARE_REQUEST);
        assert_eq!(
            serialized_request(&mut kawa),
            expected(
                &ctx,
                "10.0.0.2",
                "proto=https;for=\"10.0.0.2:40000\";by=192.0.2.1",
                8443,
                "https"
            ),
            "a new protocol is rendered"
        );
    }

    // ── forwarding header family (`forwarded_headers`) ─────────────────

    /// A request carrying a client chain of every forwarding header the
    /// editor manages: two `X-Forwarded-For` lines, a `Forwarded` chain,
    /// `X-Forwarded-Proto`, `X-Forwarded-Port` and `X-Forwarded-Host`.
    const CLIENT_CHAIN_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\
        X-Forwarded-For: 198.51.100.1\r\n\
        X-Forwarded-For: 192.0.2.7\r\n\
        Forwarded: for=192.0.2.7\r\n\
        X-Forwarded-Proto: https\r\n\
        X-Forwarded-Port: 443\r\n\
        X-Forwarded-Host: public.example\r\n\
        X-Real-IP: 203.0.113.9\r\n\
        X-Request-Id: client-chosen\r\n\r\n";

    /// The request `on_request_headers` forwards for `request` on a
    /// connection from `10.0.0.1:54321` to `127.0.0.1:8080` whose listener
    /// has the forwarding header family `mode` and `send_x_real_ip` on,
    /// with the context left for the caller to inspect.
    fn forwarded_in_mode(mode: ForwardedHeaders, request: &[u8]) -> (String, HttpContext) {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = forwarding_context(
            Protocol::HTTP,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 54321),
            true,
        );
        ctx.forwarded_headers = mode;
        allocations_of_request_parse(&mut ctx, &mut kawa, request);
        (serialized_request(&mut kawa), ctx)
    }

    /// `both`, the default, is the historical behaviour, pinned byte for
    /// byte: a bare request gains the whole `X-Forwarded-*` family and a
    /// `Forwarded` element; a client chain is extended (the last
    /// `X-Forwarded-For` line and the last `Forwarded` line), and a client
    /// `X-Forwarded-Proto`, `-Port` or `-Host` is kept as sent.
    #[test]
    fn forwarded_headers_both_adds_both_families_and_extends_client_chains() {
        let (bare, ctx) = forwarded_in_mode(ForwardedHeaders::Both, BARE_REQUEST);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            bare,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 10.0.0.1\r\n\
                 Forwarded: proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 X-Forwarded-Port: 8080\r\n\
                 X-Forwarded-Proto: http\r\n\
                 X-Request-Id: {id}\r\n\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );

        let (chained, ctx) = forwarded_in_mode(ForwardedHeaders::Both, CLIENT_CHAIN_REQUEST);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            chained,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 198.51.100.1\r\n\
                 X-Forwarded-For: 192.0.2.7, 10.0.0.1\r\n\
                 Forwarded: for=192.0.2.7, proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                 X-Forwarded-Proto: https\r\n\
                 X-Forwarded-Port: 443\r\n\
                 X-Forwarded-Host: public.example\r\n\
                 X-Real-IP: 203.0.113.9\r\n\
                 X-Request-Id: client-chosen\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );
        assert_eq!(ctx.xff_chain.as_deref(), Some("192.0.2.7"));
    }

    /// `x_forwarded` handles the `X-Forwarded-*` family exactly as `both`
    /// does and adds no `Forwarded`: a client `Forwarded` chain passes
    /// through as sent, neither extended nor removed.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop the
    /// `emits_rfc7239` guard on the `Forwarded` extension and synthesis.
    #[test]
    fn forwarded_headers_x_forwarded_adds_only_the_x_forwarded_family() {
        let (bare, ctx) = forwarded_in_mode(ForwardedHeaders::XForwarded, BARE_REQUEST);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            bare,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 10.0.0.1\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 X-Forwarded-Port: 8080\r\n\
                 X-Forwarded-Proto: http\r\n\
                 X-Request-Id: {id}\r\n\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );

        let (chained, ctx) = forwarded_in_mode(ForwardedHeaders::XForwarded, CLIENT_CHAIN_REQUEST);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            chained,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 198.51.100.1\r\n\
                 X-Forwarded-For: 192.0.2.7, 10.0.0.1\r\n\
                 Forwarded: for=192.0.2.7\r\n\
                 X-Forwarded-Proto: https\r\n\
                 X-Forwarded-Port: 443\r\n\
                 X-Forwarded-Host: public.example\r\n\
                 X-Real-IP: 203.0.113.9\r\n\
                 X-Request-Id: client-chosen\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );
        assert_eq!(ctx.xff_chain.as_deref(), Some("192.0.2.7"));
    }

    /// `rfc7239` adds only `Forwarded`: its own element is appended to the
    /// last client `Forwarded` line (RFC 7239 §4) or synthesised, and every
    /// client `X-Forwarded-For`, `-Proto`, `-Port` and `-Host` line is
    /// removed, so the backend sees one forwarding family whose last element
    /// Sōzu wrote. The client `X-Forwarded-For` is still recorded for the
    /// access log, and `X-Real-IP` is untouched by the mode.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop the
    /// `strips_x_forwarded` branch that elides the client headers.
    #[test]
    fn forwarded_headers_rfc7239_adds_only_forwarded_and_strips_client_x_forwarded() {
        let (bare, ctx) = forwarded_in_mode(ForwardedHeaders::Rfc7239, BARE_REQUEST);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            bare,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 Forwarded: proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 X-Request-Id: {id}\r\n\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );

        let (chained, ctx) = forwarded_in_mode(ForwardedHeaders::Rfc7239, CLIENT_CHAIN_REQUEST);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            chained,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 Forwarded: for=192.0.2.7, proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                 X-Real-IP: 203.0.113.9\r\n\
                 X-Request-Id: client-chosen\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );
        assert_eq!(ctx.xff_chain.as_deref(), Some("192.0.2.7"));
    }

    /// `none` adds no forwarding header of either family and leaves every
    /// client one as sent, while `X-Real-IP` — governed by `send_x_real_ip`
    /// alone — is still injected.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop the
    /// `emits_x_forwarded` guard on the `X-Forwarded-*` synthesis.
    #[test]
    fn forwarded_headers_none_adds_nothing_and_passes_client_headers_through() {
        let (bare, ctx) = forwarded_in_mode(ForwardedHeaders::None, BARE_REQUEST);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            bare,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 X-Request-Id: {id}\r\n\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );

        let (chained, ctx) = forwarded_in_mode(ForwardedHeaders::None, CLIENT_CHAIN_REQUEST);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            chained,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 198.51.100.1\r\n\
                 X-Forwarded-For: 192.0.2.7\r\n\
                 Forwarded: for=192.0.2.7\r\n\
                 X-Forwarded-Proto: https\r\n\
                 X-Forwarded-Port: 443\r\n\
                 X-Forwarded-Host: public.example\r\n\
                 X-Real-IP: 203.0.113.9\r\n\
                 X-Request-Id: client-chosen\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );
        assert_eq!(ctx.xff_chain.as_deref(), Some("192.0.2.7"));
    }

    /// A client `Forwarded` value is only extended when it is a well-formed
    /// RFC 7239 §4 list. An unclosed quoted-string would otherwise swallow
    /// Sōzu's element into the client's value
    /// (`for="6.6.6.6, proto=http;for="10.0.0.1:54321";by=127.0.0.1`), and
    /// the backend would read neither the client's element nor Sōzu's.
    /// In `both` and `rfc7239` — the modes that extend the chain — a
    /// malformed line is elided (RFC 7239 §4 lets a proxy remove the field),
    /// so the element Sōzu writes is always well-formed and last; a
    /// well-formed earlier line is extended instead. `x_forwarded` and
    /// `none` do not touch `Forwarded`, so the line passes through as sent.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop the
    /// `is_valid_forwarded` check on the client `Forwarded` line.
    #[test]
    fn a_malformed_client_forwarded_is_elided_where_the_chain_is_extended() {
        const MALFORMED: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\
            Forwarded: for=\"6.6.6.6\r\n\r\n";
        const VALID_THEN_MALFORMED: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\
            Forwarded: for=192.0.2.7\r\n\
            Forwarded: for=\"6.6.6.6\r\n\r\n";
        let forwarded_lines = |out: &str| -> Vec<String> {
            out.split("\r\n")
                .filter_map(|line| line.strip_prefix("Forwarded: "))
                .map(ToOwned::to_owned)
                .collect()
        };
        let hop = "proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1";

        for mode in [ForwardedHeaders::Both, ForwardedHeaders::Rfc7239] {
            let (out, _) = forwarded_in_mode(mode, MALFORMED);
            assert_eq!(
                forwarded_lines(&out),
                vec![hop.to_owned()],
                "{mode:?}: {out}"
            );
            let (out, _) = forwarded_in_mode(mode, VALID_THEN_MALFORMED);
            let lines = forwarded_lines(&out);
            assert_eq!(
                lines,
                vec![format!("for=192.0.2.7, {hop}")],
                "{mode:?}: {out}"
            );
            assert!(
                lines.iter().all(|line| is_valid_forwarded(line.as_bytes())),
                "{mode:?}: the forwarded chain must be well-formed: {lines:?}"
            );
        }
        for mode in [ForwardedHeaders::XForwarded, ForwardedHeaders::None] {
            let (out, _) = forwarded_in_mode(mode, MALFORMED);
            assert_eq!(
                forwarded_lines(&out),
                vec!["for=\"6.6.6.6".to_owned()],
                "{mode:?} passes a client Forwarded through as sent: {out}"
            );
        }
    }

    /// Read a process-local counter by raw key, treating an absent key as 0.
    /// `dump_local_proxy_metrics` does not drain, and `METRICS` is
    /// thread-local, so a test reads its own increments only.
    fn proxy_counter(key: &str) -> i64 {
        use sozu_command::proto::command::filtered_metrics::Inner;
        crate::metrics::METRICS.with(|metrics| {
            metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(key)
                .and_then(|fm| fm.inner.as_ref())
                .and_then(|inner| match inner {
                    Inner::Count(v) => Some(*v),
                    _ => None,
                })
                .unwrap_or(0)
        })
    }

    /// Each client `Forwarded` line Sōzu removes as malformed is counted
    /// once in `http.forwarded_malformed_elided`, so an operator behind a
    /// non-conforming upstream load balancer sees the chain being dropped
    /// without enabling `debug` logs. A well-formed line, and every line in
    /// `x_forwarded` and `none` (which pass `Forwarded` through), counts
    /// nothing.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop the
    /// `incr!(names::http::FORWARDED_MALFORMED_ELIDED)` on the elision path.
    #[test]
    fn a_malformed_client_forwarded_elision_is_counted_once_per_line() {
        const MALFORMED: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\
            Forwarded: for=\"6.6.6.6\r\n\r\n";
        const TWO_MALFORMED_AROUND_VALID: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\
            Forwarded: for=1.2.3.4:80\r\n\
            Forwarded: for=192.0.2.7\r\n\
            Forwarded: for=2001:db8::1\r\n\r\n";
        let elided = || proxy_counter(names::http::FORWARDED_MALFORMED_ELIDED);

        for mode in [ForwardedHeaders::Both, ForwardedHeaders::Rfc7239] {
            let before = elided();
            forwarded_in_mode(mode, CLIENT_CHAIN_REQUEST);
            assert_eq!(elided(), before, "{mode:?}: a valid line is not counted");

            let before = elided();
            forwarded_in_mode(mode, MALFORMED);
            assert_eq!(elided(), before + 1, "{mode:?}: one malformed line");

            let before = elided();
            forwarded_in_mode(mode, TWO_MALFORMED_AROUND_VALID);
            assert_eq!(
                elided(),
                before + 2,
                "{mode:?}: each removed line counts once, the valid one not"
            );
        }
        for mode in [ForwardedHeaders::XForwarded, ForwardedHeaders::None] {
            let before = elided();
            forwarded_in_mode(mode, MALFORMED);
            forwarded_in_mode(mode, TWO_MALFORMED_AROUND_VALID);
            assert_eq!(
                elided(),
                before,
                "{mode:?} passes a client Forwarded through and counts nothing"
            );
        }
    }

    /// A client `X-Forwarded-Proto` or `X-Forwarded-Port` that Sōzu keeps, instead of
    /// adding its own, is counted, and once more under `.diff` when it differs from what
    /// the listener would say. One that `rfc7239` removes, or that `none` lets pass like
    /// any other field, is not.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop one of the four
    /// `TRUSTING_*` increments, or increment the `.diff` one whatever the value.
    #[test]
    fn a_client_scheme_or_port_that_is_kept_is_counted() {
        let counts = || {
            [
                names::http::TRUSTING_X_PROTO,
                names::http::TRUSTING_X_PROTO_DIFF,
                names::http::TRUSTING_X_PORT,
                names::http::TRUSTING_X_PORT_DIFF,
            ]
            .map(proxy_counter)
        };
        // The listener of `forwarded_in_mode` speaks HTTP on port 8080.
        for (fields, counted) in [
            (&[][..], [0, 0, 0, 0]),
            (&["X-Forwarded-Proto: http"], [1, 0, 0, 0]),
            (&["X-Forwarded-Proto: https"], [1, 1, 0, 0]),
            (&["X-Forwarded-Port: 8080"], [0, 0, 1, 0]),
            (&["X-Forwarded-Port: 443"], [0, 0, 1, 1]),
            (
                &["X-Forwarded-Proto: https", "X-Forwarded-Port: 443"],
                [1, 1, 1, 1],
            ),
        ] {
            let mut request = String::from("GET / HTTP/1.1\r\nHost: example.com\r\n");
            for field in fields {
                request.push_str(field);
                request.push_str("\r\n");
            }
            request.push_str("\r\n");
            for (mode, counts_them) in [
                (ForwardedHeaders::Both, true),
                (ForwardedHeaders::XForwarded, true),
                (ForwardedHeaders::Rfc7239, false),
                (ForwardedHeaders::None, false),
            ] {
                let before = counts();
                let (forwarded, _) = forwarded_in_mode(mode, request.as_bytes());
                let after = counts();
                let moved: [i64; 4] = std::array::from_fn(|i| after[i] - before[i]);
                let expected = if counts_them { counted } else { [0; 4] };
                assert_eq!(moved, expected, "{mode:?}, {fields:?}");
                for field in fields.iter().filter(|_| counts_them) {
                    assert!(forwarded.contains(field), "{mode:?}: {forwarded}");
                }
            }
        }
    }

    /// The `X-Request-Id` of a client counts as propagated, and one that Sōzu had to give
    /// as generated.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop either
    /// `X_REQUEST_ID_*` increment, or swap the two.
    #[test]
    fn a_request_id_is_counted_as_propagated_or_as_generated() {
        const NAMED: &[u8] =
            b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Request-Id: from-the-client\r\n\r\n";
        let counts = || {
            [
                names::http::X_REQUEST_ID_PROPAGATED,
                names::http::X_REQUEST_ID_GENERATED,
            ]
            .map(proxy_counter)
        };
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (request, counted) in [(NAMED, [1, 0]), (BARE_REQUEST, [0, 1])] {
            let before = counts();
            let (mut kawa, context) = parse_request(&mut pool, request);
            let after = counts();
            let forwarded = serialized_request(&mut kawa);
            assert_eq!(
                [after[0] - before[0], after[1] - before[1]],
                counted,
                "{forwarded}"
            );
            let id = context.x_request_id.expect("each request has an id");
            assert_eq!(&*id == "from-the-client", counted == [1, 0]);
            assert!(
                forwarded.contains(&format!("X-Request-Id: {id}\r\n")),
                "{forwarded}"
            );
        }
    }

    /// `is_valid_forwarded` accepts the RFC 7239 §4 grammar — a list of
    /// `;`-separated `token=value` pairs, `value` a token or a quoted-string
    /// (RFC 9110 §5.6.4) — and refuses anything that would make a parser
    /// misread the element appended after it.
    #[test]
    fn is_valid_forwarded_follows_the_rfc7239_grammar() {
        for valid in [
            &b""[..],
            b"for=192.0.2.7",
            b"For=\"[2001:db8:cafe::17]:4711\"",
            b"for=192.0.2.60;proto=http;by=203.0.113.43",
            b"for=192.0.2.43, for=198.51.100.17",
            b"for=192.0.2.43,for=\"[2001:db8:cafe::17]\",for=unknown",
            b"for=_gazonk",
            b"for=\"\\\"quoted\\\"\"",
            b"for=a;",
            b"for=a ; by=b",
            b"for=a, , for=b",
            b"proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1",
        ] {
            assert!(
                is_valid_forwarded(valid),
                "{:?} is valid",
                String::from_utf8_lossy(valid)
            );
        }
        for invalid in [
            &b"for=\"6.6.6.6"[..],
            b"for=\"6.6.6.6\\\"",
            b"for=",
            b"=192.0.2.7",
            b"for",
            b"for=a b",
            b"for=a\"b\"",
            b"for=\"a\"b",
            b"for = a",
            b"for=a\x01",
            b"for=\"a\x7f\"",
        ] {
            assert!(
                !is_valid_forwarded(invalid),
                "{:?} is invalid",
                String::from_utf8_lossy(invalid)
            );
        }
    }

    /// The mode is listener-scoped: `reset` carries it to the next request
    /// of a keep-alive connection.
    #[test]
    fn forwarded_headers_survives_reset() {
        let mut ctx = make_context();
        ctx.forwarded_headers = ForwardedHeaders::Rfc7239;
        ctx.reset(Ulid::generate());
        assert_eq!(ctx.forwarded_headers, ForwardedHeaders::Rfc7239);
    }

    // ── client forwarding headers (`elide_client_forwarding_headers`) ──

    /// Every header a client can send to pose as a proxy in front of Sōzu,
    /// in the spellings a CGI or WSGI backend folds together, beside the
    /// chains Sōzu extends, the `X-Request-Id` it keeps, and a forwarding
    /// header it does not manage.
    const CLIENT_CLAIMS_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\
        X-Forwarded-For: 192.0.2.7\r\n\
        Forwarded: for=192.0.2.7\r\n\
        X-Forwarded-Proto: https\r\n\
        X-Forwarded-Port: 443\r\n\
        X-Forwarded-Host: public.example\r\n\
        X-Real-IP: 203.0.113.9\r\n\
        Sozu-Id: client-chosen\r\n\
        X_Forwarded_Proto: https\r\n\
        x-forwarded_port: 443\r\n\
        X_FORWARDED_HOST: public.example\r\n\
        X_Real_IP: 203.0.113.9\r\n\
        sozu_id: client-chosen\r\n\
        X_Forwarded_For: 6.6.6.6\r\n\
        X-Request-Id: client-request\r\n\
        X-Forwarded-Prefix: /app\r\n\r\n";

    /// The request forwarded for [`CLIENT_CLAIMS_REQUEST`] by a listener in
    /// `mode` with `send_x_real_ip` on and `elide_client_forwarding_headers`
    /// set to `elide`.
    fn forwarded_eliding(mode: ForwardedHeaders, elide: bool) -> (String, HttpContext) {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = forwarding_context(
            Protocol::HTTP,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 54321),
            true,
        );
        ctx.forwarded_headers = mode;
        ctx.elide_client_forwarding_headers = elide;
        allocations_of_request_parse(&mut ctx, &mut kawa, CLIENT_CLAIMS_REQUEST);
        (serialized_request(&mut kawa), ctx)
    }

    /// With `elide_client_forwarding_headers`, nothing the backend reads as
    /// the scheme, port, host, client address or request id of Sōzu's hop
    /// comes from the client. In `both` the client `X-Forwarded-Proto`,
    /// `-Port`, `-Host`, `X-Real-IP` and `Sozu-Id` are removed, with their
    /// `_` spellings and an `X_Forwarded_For`; Sōzu writes its own
    /// `X-Forwarded-Proto`, `-Port`, `X-Real-IP` and `Sozu-Id`. The client
    /// `X-Forwarded-For` and `Forwarded` chains are extended as before, and
    /// `X-Request-Id` and `X-Forwarded-Prefix` pass through.
    ///
    /// Pair: the same request without the option keeps every client line,
    /// the historical behaviour a listener behind a load balancer relies on.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop the
    /// `elide_client_forwarding_headers` branch at the top of the header
    /// walk. The first assertion fails: every client line is forwarded, and
    /// Sōzu's `X-Forwarded-Port` and `X-Forwarded-Proto` are missing because
    /// it trusts the client's.
    #[test]
    fn elide_client_forwarding_headers_removes_what_the_client_claims() {
        let (forwarded, ctx) = forwarded_eliding(ForwardedHeaders::Both, true);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            forwarded,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 192.0.2.7, 10.0.0.1\r\n\
                 Forwarded: for=192.0.2.7, proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                 X-Request-Id: client-request\r\n\
                 X-Forwarded-Prefix: /app\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 X-Forwarded-Port: 8080\r\n\
                 X-Forwarded-Proto: http\r\n\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );
        assert_eq!(ctx.xff_chain.as_deref(), Some("192.0.2.7"));

        let (kept, ctx) = forwarded_eliding(ForwardedHeaders::Both, false);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            kept,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 192.0.2.7, 10.0.0.1\r\n\
                 Forwarded: for=192.0.2.7, proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                 X-Forwarded-Proto: https\r\n\
                 X-Forwarded-Port: 443\r\n\
                 X-Forwarded-Host: public.example\r\n\
                 X-Real-IP: 203.0.113.9\r\n\
                 Sozu-Id: client-chosen\r\n\
                 X_Forwarded_Proto: https\r\n\
                 x-forwarded_port: 443\r\n\
                 X_FORWARDED_HOST: public.example\r\n\
                 X_Real_IP: 203.0.113.9\r\n\
                 sozu_id: client-chosen\r\n\
                 X_Forwarded_For: 6.6.6.6\r\n\
                 X-Request-Id: client-request\r\n\
                 X-Forwarded-Prefix: /app\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 Sozu-Id: {id}\r\n\r\n"
            )
        );
    }

    /// The option removes the same client lines whatever `forwarded_headers`
    /// says, and Sōzu then adds what the mode adds: `x_forwarded` its own
    /// `X-Forwarded-*` family, `rfc7239` only `Forwarded` (the client
    /// `X-Forwarded-For` is removed by the mode itself), `none` nothing but
    /// the `X-Real-IP` of `send_x_real_ip` and the correlation header.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, guard the
    /// `elide_client_forwarding_headers` branch with `emits_x_forwarded`.
    /// The `rfc7239` assertion fails: the client `X-Real-IP`, `Sozu-Id` and
    /// every `_` spelling reach the backend.
    #[test]
    fn elide_client_forwarding_headers_applies_in_every_forwarding_mode() {
        let (x_forwarded, ctx) = forwarded_eliding(ForwardedHeaders::XForwarded, true);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            x_forwarded,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 192.0.2.7, 10.0.0.1\r\n\
                 Forwarded: for=192.0.2.7\r\n\
                 X-Request-Id: client-request\r\n\
                 X-Forwarded-Prefix: /app\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 X-Forwarded-Port: 8080\r\n\
                 X-Forwarded-Proto: http\r\n\
                 Sozu-Id: {id}\r\n\r\n"
            ),
            "x_forwarded"
        );

        let (rfc7239, ctx) = forwarded_eliding(ForwardedHeaders::Rfc7239, true);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            rfc7239,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 Forwarded: for=192.0.2.7, proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1\r\n\
                 X-Request-Id: client-request\r\n\
                 X-Forwarded-Prefix: /app\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 Sozu-Id: {id}\r\n\r\n"
            ),
            "rfc7239"
        );

        let (none, ctx) = forwarded_eliding(ForwardedHeaders::None, true);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            none,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 X-Forwarded-For: 192.0.2.7\r\n\
                 Forwarded: for=192.0.2.7\r\n\
                 X-Request-Id: client-request\r\n\
                 X-Forwarded-Prefix: /app\r\n\
                 X-Real-IP: 10.0.0.1\r\n\
                 {traceparent}\
                 Sozu-Id: {id}\r\n\r\n"
            ),
            "none"
        );
    }

    /// Each removed line is counted once in
    /// `http.client_forwarding_header_elided`, so an operator who turns the
    /// option on behind a load balancer that does send these headers sees it
    /// at once. Without the option nothing is counted.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop the
    /// `incr!(names::http::CLIENT_FORWARDING_HEADER_ELIDED)` on the removal
    /// path.
    #[test]
    fn a_removed_client_forwarding_header_is_counted_once_per_line() {
        let elided = || proxy_counter(names::http::CLIENT_FORWARDING_HEADER_ELIDED);

        let before = elided();
        forwarded_eliding(ForwardedHeaders::Both, false);
        assert_eq!(elided(), before, "nothing is removed without the option");

        let before = elided();
        forwarded_eliding(ForwardedHeaders::Both, true);
        // X-Forwarded-Proto, -Port, -Host, X-Real-IP, Sozu-Id, their five
        // `_` spellings, and X_Forwarded_For.
        assert_eq!(elided(), before + 11, "one increment per removed line");
    }

    /// The names the option removes: the managed headers in any case and
    /// with `_` for `-`, the correlation header under its configured name,
    /// and `X-Forwarded-For` only when spelled with a `_`. Pair: the chains,
    /// `X-Request-Id`, a longer or shorter name, and a name with the
    /// separators dropped are never matched, nor is `Sozu-Id` once the
    /// correlation header is renamed, nor a chain renamed into the
    /// correlation header.
    #[test]
    fn is_client_forwarding_header_matches_spellings_not_chains() {
        for name in [
            "X-Forwarded-Proto",
            "x-forwarded-proto",
            "X_Forwarded_Proto",
            "X-FORWARDED_PORT",
            "x-forwarded-host",
            "X_Real_IP",
            "x-real-ip",
            "Sozu-Id",
            "sozu_id",
            "X_Forwarded_For",
            "x-forwarded_for",
        ] {
            assert!(
                is_client_forwarding_header(name.as_bytes(), "Sozu-Id"),
                "{name} must be removed"
            );
        }
        for name in [
            "X-Forwarded-For",
            "x-forwarded-for",
            "Forwarded",
            "X-Request-Id",
            "X-Forwarded-Prefix",
            "X-Forwarded-Protocol",
            "X-Forwarded-Pro",
            "X-Real-IP2",
            "XForwardedProto",
            "X.Forwarded.Proto",
            "Host",
            "",
        ] {
            assert!(
                !is_client_forwarding_header(name.as_bytes(), "Sozu-Id"),
                "{name} must be kept"
            );
        }

        assert!(is_client_forwarding_header(b"x_edge_id", "X-Edge-Id"));
        assert!(!is_client_forwarding_header(b"Sozu-Id", "X-Edge-Id"));
        assert!(!is_client_forwarding_header(
            b"X-Forwarded-For",
            "X-Forwarded-For"
        ));
        assert!(!is_client_forwarding_header(b"forwarded", "Forwarded"));
    }

    /// The correlation header the option removes is the listener's, under
    /// its configured name: with `sozu_id_header = "X-Edge-Id"`, a client
    /// `X-Edge-Id` is removed and Sōzu's own is the only one forwarded, while
    /// a client `Sozu-Id`, no longer Sōzu's header, passes through.
    ///
    /// TO SEE THIS RED: in `HttpContext::on_request_headers`, pass `"Sozu-Id"`
    /// to `is_client_forwarding_header` instead of `self.sozu_id_header`.
    /// The client `X-Edge-Id` is forwarded beside Sōzu's, and the client
    /// `Sozu-Id` is removed.
    #[test]
    fn elide_client_forwarding_headers_follows_a_renamed_correlation_header() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = warm_request_kawa(&mut pool);
        let mut ctx = forwarding_context(
            Protocol::HTTP,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 54321),
            false,
        );
        ctx.forwarded_headers = ForwardedHeaders::None;
        ctx.sozu_id_header = "X-Edge-Id".to_owned();
        ctx.elide_client_forwarding_headers = true;
        allocations_of_request_parse(
            &mut ctx,
            &mut kawa,
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\
              X-Edge-Id: client-chosen\r\n\
              Sozu-Id: not-ours\r\n\
              X-Request-Id: client-request\r\n\r\n",
        );
        let forwarded = serialized_request(&mut kawa);
        let id = ctx.id.to_string();
        let traceparent = synthesised_traceparent_line(&ctx);
        assert_eq!(
            forwarded,
            format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n\
                 Sozu-Id: not-ours\r\n\
                 X-Request-Id: client-request\r\n\
                 {traceparent}\
                 X-Edge-Id: {id}\r\n\r\n"
            )
        );
    }

    #[test]
    fn elide_client_forwarding_headers_survives_reset() {
        let mut ctx = make_context();
        ctx.elide_client_forwarding_headers = true;
        ctx.reset(Ulid::generate());
        assert!(ctx.elide_client_forwarding_headers);
    }

    // ── request framing: no Content-Length, no Transfer-Encoding ───────

    /// Parse `bytes` as a `kind` message through the real parser and a fresh
    /// context, as `ConnectionH1::handle_read` does.
    fn parse_message(
        pool: &mut crate::pool::Pool,
        kind: kawa::Kind,
        bytes: &[u8],
    ) -> GenericHttpStream {
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kind,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
        kawa.storage.fill(bytes.len());
        kawa::h1::parse(&mut kawa, &mut make_context());
        kawa
    }

    /// The flag block kawa pushes right after the header callback, which
    /// every converter reads to decide whether the message ended.
    fn header_end_flags(kawa: &GenericHttpStream) -> kawa::Flags {
        kawa.blocks
            .iter()
            .find_map(|block| match block {
                kawa::Block::Flags(flags) if flags.end_header => Some(flags.clone()),
                _ => None,
            })
            .expect("a parsed message carries its end-of-headers flags")
    }

    /// RFC 9112 §6.3 rule 7: a request with neither `Content-Length` nor
    /// `Transfer-Encoding` has a zero-length body, whatever its method or
    /// version. kawa 0.7.1 read such a request as close-delimited
    /// (`ParsingPhase::Body` on `BodySize::Empty`, whose arm takes every
    /// byte left in the buffer), so without `on_request_headers` ending it,
    /// the request pipelined behind it became a `Block::Chunk` of its body
    /// and was forwarded raw to the first request's backend (CWE-444).
    /// kawa >= 0.7.2 ends it itself (CleverCloud/kawa#27); the test pins the
    /// outcome, whichever layer ends it.
    ///
    /// TO SEE THIS RED: deleting the `ParsingPhase::Body` +
    /// `BodySize::Empty` branch of `on_request_headers` alone no longer
    /// turns it red, since kawa >= 0.7.2 terminates the request before that
    /// branch is reached. Pin
    /// kawa 0.7.1 (`kawa = { version = "=0.7.1", default-features = false }`
    /// in the root `Cargo.toml`, in place of the path dependency)
    /// and delete the branch: every case then fails the first assertion,
    /// still in `Body`.
    #[test]
    fn a_request_without_length_ends_after_its_headers() {
        const NEXT: &[u8] = b"GET /next HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let heads: [&[u8]; 7] = [
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
            b"HEAD / HTTP/1.1\r\nHost: example.com\r\n\r\n",
            b"DELETE /item HTTP/1.1\r\nHost: example.com\r\n\r\n",
            b"POST /form HTTP/1.1\r\nHost: example.com\r\n\r\n",
            b"POST /form HTTP/1.0\r\nHost: example.com\r\n\r\n",
            b"PUT /item HTTP/1.1\r\nHost: example.com\r\nExpect: 100-continue\r\n\r\n",
            b"GET /chat HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        ];
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for head in heads {
            let label = String::from_utf8_lossy(head.split(|b| *b == b'\r').next().unwrap());
            let bytes = [head, NEXT].concat();
            let kawa = parse_message(&mut pool, kawa::Kind::Request, &bytes);
            assert!(
                kawa.is_terminated(),
                "{label}: must end after its headers, got {:?}",
                kawa.parsing_phase
            );
            let flags = header_end_flags(&kawa);
            assert!(
                flags.end_stream,
                "{label}: the end-of-headers flags must end the stream"
            );
            assert!(
                !kawa
                    .blocks
                    .iter()
                    .any(|block| matches!(block, kawa::Block::Chunk(_))),
                "{label}: no byte may be read as its body"
            );
            assert_eq!(
                kawa.storage.unparsed_data(),
                NEXT,
                "{label}: the pipelined request must stay unparsed for its own turn"
            );
        }
    }

    /// The guard reads a missing length, not a present one: a request that
    /// declares its body keeps it, and a close-delimited RESPONSE (RFC 9112
    /// §6.3 rule 8) keeps reading until the close.
    #[test]
    fn a_framed_request_and_an_unframed_response_keep_their_bodies() {
        let mut pool = crate::pool::Pool::with_capacity(1, 3, 4096);

        let length = parse_message(
            &mut pool,
            kawa::Kind::Request,
            b"POST / HTTP/1.1\r\nHost: example.com\r\nContent-Length: 10\r\n\r\nHello",
        );
        assert_eq!(length.parsing_phase, kawa::ParsingPhase::Body);
        assert_eq!(length.expects, 5, "half of the declared body is still due");

        let chunked = parse_message(
            &mut pool,
            kawa::Kind::Request,
            b"POST / HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nHello\r\n",
        );
        assert!(
            matches!(chunked.parsing_phase, kawa::ParsingPhase::Chunks { .. }),
            "a chunked request waits for its last chunk, got {:?}",
            chunked.parsing_phase
        );

        let response = parse_message(
            &mut pool,
            kawa::Kind::Response,
            b"HTTP/1.1 200 OK\r\n\r\nclose-delimited",
        );
        assert_eq!(
            response.parsing_phase,
            kawa::ParsingPhase::Body,
            "a response without length is delimited by the close"
        );
        assert!(!header_end_flags(&response).end_stream);
        assert!(
            response
                .blocks
                .iter()
                .any(|block| matches!(block, kawa::Block::Chunk(_))),
            "the close-delimited response body is still read"
        );
    }

    /// `kawa::h2::headers::decode_head` calls the same `on_headers` for an H2 request
    /// BEFORE it resolves the framing: `body_size` is still `Empty` there
    /// for a request whose DATA frames follow, and it upgrades that to
    /// chunked afterwards unless the callback terminated the message. The
    /// guard keys on the `ParsingPhase::Body` kawa's H1 parser set for a
    /// close-delimited request up to kawa 0.7.1, which the H2 path never
    /// sets before the callback, so an H2 request is left for pkawa to frame.
    /// This test calls the callback directly, so it is unaffected by
    /// kawa >= 0.7.2 ending an H1 request itself.
    ///
    /// TO SEE THIS RED, key the guard on `body_size == BodySize::Empty`
    /// alone: this request is then terminated.
    #[test]
    fn an_h2_request_is_left_for_pkawa_to_frame() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Request,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.detached.status_line = kawa::StatusLine::Request {
            version: kawa::Version::V20,
            method: kawa::Store::Static(b"POST"),
            uri: kawa::Store::Static(b"/upload"),
            authority: kawa::Store::Static(b"example.com"),
            path: kawa::Store::Static(b"/upload"),
        };
        let phase_before = kawa.parsing_phase;
        assert_eq!(kawa.body_size, kawa::BodySize::Empty, "premise");

        kawa::h1::ParserCallbacks::on_headers(&mut make_context(), &mut kawa);

        assert!(!kawa.is_terminated(), "an H2 request body may still follow");
        assert_eq!(kawa.parsing_phase, phase_before);
    }

    /// A backend response parsed by kawa's H1 parser on a context the test
    /// keeps, so it can read what `on_response_headers` recorded.
    fn parse_response(
        pool: &mut crate::pool::Pool,
        bytes: &[u8],
    ) -> (GenericHttpStream, HttpContext) {
        parse_response_on(pool, make_context(), bytes)
    }

    /// `parse_response` on `ctx`, which may already have edited the request
    /// the response answers.
    fn parse_response_on(
        pool: &mut crate::pool::Pool,
        mut ctx: HttpContext,
        bytes: &[u8],
    ) -> (GenericHttpStream, HttpContext) {
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Response,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
        kawa.storage.fill(bytes.len());
        kawa::h1::parse(&mut kawa, &mut ctx);
        assert!(!kawa.is_error(), "premise: the response must parse");
        (kawa, ctx)
    }

    /// RFC 9110 §6.2: Sōzu answers its client in its own HTTP version, not
    /// the backend's. An HTTP/1.0 response that asked to persist
    /// (`Connection: keep-alive`, RFC 9112 §9.3) with a `Content-Length` is
    /// forwarded as HTTP/1.1 and keeps both connections.
    ///
    /// TO SEE THIS RED, delete the `Version::V10` branch of
    /// `HttpContext::on_response_headers`: the status line keeps `HTTP/1.0`.
    #[test]
    fn an_http10_keep_alive_response_is_forwarded_as_http11() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_response(
            &mut pool,
            b"HTTP/1.0 200 OK\r\nContent-Length: 5\r\nConnection: keep-alive\r\n\r\nhello",
        );
        assert!(kawa.is_terminated(), "premise: the whole body was parsed");
        assert!(
            ctx.keep_alive_backend,
            "a keep-alive HTTP/1.0 response keeps the backend connection"
        );
        let wire = serialized_request(&mut kawa);
        assert!(
            wire.starts_with("HTTP/1.1 200 OK\r\n"),
            "the status line carries Sōzu's version, got {wire:?}"
        );
        assert!(
            !wire.contains("HTTP/1.0"),
            "the backend's version must not reach the client, got {wire:?}"
        );
        assert!(
            !wire.to_ascii_lowercase().contains("connection: close"),
            "a persistent response must not announce a close, got {wire:?}"
        );
        assert!(
            wire.ends_with("\r\n\r\nhello"),
            "the body follows, got {wire:?}"
        );
    }

    /// An HTTP/1.0 response without `Connection: keep-alive` is not
    /// persistent (RFC 9112 §9.3): the backend closes after it. Forwarded as
    /// HTTP/1.1, the client would take it for persistent, so the response
    /// carries `Connection: close` (RFC 9112 §9.6) and `keep_alive_backend`
    /// is cleared, which closes the client connection after the response
    /// (`ConnectionH1::handle_write`) and lets the backend EOF end a
    /// close-delimited body (`ConnectionH1::terminate_close_delimited`).
    ///
    /// TO SEE THIS RED, delete the `Version::V10` branch of
    /// `HttpContext::on_response_headers`: the status line keeps `HTTP/1.0`
    /// and `keep_alive_backend` stays set.
    #[test]
    fn an_http10_response_without_keep_alive_is_forwarded_as_http11_with_close() {
        let cases: [(&str, &[u8], &str); 3] = [
            ("close-delimited", b"HTTP/1.0 200 OK\r\n\r\nabcd", "abcd"),
            (
                "content-length",
                b"HTTP/1.0 200 OK\r\nContent-Length: 4\r\n\r\nabcd",
                "abcd",
            ),
            (
                // A close-delimited body ends only with the close (RFC 9112
                // §6.3 rule 8), whatever the backend claimed.
                "keep-alive but close-delimited",
                b"HTTP/1.0 200 OK\r\nConnection: keep-alive\r\n\r\nabcd",
                "abcd",
            ),
        ];
        for (label, bytes, body) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_response(&mut pool, bytes);
            assert!(
                !ctx.keep_alive_backend,
                "{label}: a non-persistent HTTP/1.0 response closes the backend"
            );
            let wire = serialized_request(&mut kawa);
            assert!(
                wire.starts_with("HTTP/1.1 200 OK\r\n"),
                "{label}: the status line carries Sōzu's version, got {wire:?}"
            );
            let (head, forwarded_body) = wire
                .split_once("\r\n\r\n")
                .expect("the response head ends with an empty line");
            let connection: Vec<&str> = head
                .split("\r\n")
                .filter(|line| line.to_ascii_lowercase().starts_with("connection:"))
                .collect();
            assert_eq!(
                connection,
                ["Connection: close"],
                "{label}: exactly one Connection: close announces the close, got {wire:?}"
            );
            assert_eq!(forwarded_body, body, "{label}: the body is forwarded");
        }
    }

    /// The `Connection` lines of a serialised response head.
    fn connection_lines(wire: &str) -> Vec<&str> {
        let (head, _) = wire
            .split_once("\r\n\r\n")
            .expect("the response head ends with an empty line");
        head.split("\r\n")
            .filter(|line| line.to_ascii_lowercase().starts_with("connection:"))
            .collect()
    }

    /// `close` is a connection option like any other (RFC 9110 §7.6.1): a
    /// list that carries it closes the backend connection, whatever else it
    /// lists and in whichever `Connection` line, for HTTP/1.1 as for HTTP/1.0.
    ///
    /// TO SEE THIS RED, compare the whole `Connection` value with `close` in
    /// `HttpContext::on_response_headers` instead of each of its options.
    #[test]
    fn a_close_option_in_a_connection_list_closes_the_backend() {
        let cases: [(&str, &[u8]); 3] = [
            (
                "HTTP/1.0 list",
                b"HTTP/1.0 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive, close\r\n\r\nabcd",
            ),
            (
                "HTTP/1.1 list",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive, Close \r\n\r\nabcd",
            ),
            (
                "HTTP/1.1 second line",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: x-custom\r\nConnection: close\r\n\r\nabcd",
            ),
        ];
        for (label, bytes) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_response(&mut pool, bytes);
            assert!(
                !ctx.keep_alive_backend,
                "{label}: a close option closes the backend"
            );
            let wire = serialized_request(&mut kawa);
            assert!(
                connection_lines(&wire)
                    .iter()
                    .any(|line| line.to_ascii_lowercase().contains("close")),
                "{label}: the close is still announced, got {wire:?}"
            );
        }
    }

    /// RFC 9112 §6.3 rule 8: an HTTP/1.1 final response with neither
    /// `Content-Length` nor a chunked `Transfer-Encoding` is delimited by the
    /// close of the backend connection, with or without a `Connection: close`
    /// of its own, so its backend connection is not kept and the response
    /// announces the close (RFC 9112 §9.6). Every response that has a length,
    /// or no body by definition (a 1xx, a 204, a 304, a response to HEAD),
    /// still keeps it, and is forwarded without a `Connection` line the
    /// backend did not send.
    ///
    /// TO SEE THIS RED, restrict the `close_delimited` clearing of
    /// `HttpContext::on_response_headers` to `is_http10`: the unframed
    /// HTTP/1.1 rows keep `keep_alive_backend`. Or drop `close_delimited`
    /// from its `ends_the_connection`: those without a `Connection: close` of
    /// their own no longer announce it. TO SEE THE OTHER SIDE, drop the
    /// `ParsingPhase::Body` test and the HEAD row loses its persistence, or
    /// the `BodySize::Empty` test and every framed row does.
    #[test]
    fn an_unframed_http11_response_is_close_delimited_and_a_framed_one_is_not() {
        // (label, response head and body, method, keeps the backend)
        let cases: [(&str, &[u8], Method, bool); 10] = [
            (
                "unframed",
                b"HTTP/1.1 200 OK\r\n\r\nabcd",
                Method::Get,
                false,
            ),
            (
                "unframed with Connection: close",
                b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabcd",
                Method::Get,
                false,
            ),
            (
                "non-chunked Transfer-Encoding",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\nabcd",
                Method::Get,
                false,
            ),
            (
                "Content-Length",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd",
                Method::Get,
                true,
            ),
            (
                "empty Content-Length",
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                Method::Get,
                true,
            ),
            (
                "chunked",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n0\r\n\r\n",
                Method::Get,
                true,
            ),
            (
                "204 without length",
                b"HTTP/1.1 204 No Content\r\n\r\n",
                Method::Get,
                true,
            ),
            (
                "304 without length",
                b"HTTP/1.1 304 Not Modified\r\n\r\n",
                Method::Get,
                true,
            ),
            (
                "1xx without length",
                b"HTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload\r\n\r\n",
                Method::Get,
                true,
            ),
            (
                "response to HEAD without length",
                b"HTTP/1.1 200 OK\r\n\r\n",
                Method::Head,
                true,
            ),
        ];
        for (label, bytes, method, keeps) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let mut ctx = make_context();
            ctx.method = Some(method);
            let mut kawa: GenericHttpStream = kawa::Kawa::new(
                kawa::Kind::Response,
                kawa::Buffer::new(
                    pool.checkout()
                        .expect("the test pool must hand out a buffer"),
                ),
            );
            kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
            kawa.storage.fill(bytes.len());
            kawa::h1::parse(&mut kawa, &mut ctx);
            assert!(
                !kawa.is_error(),
                "{label}: premise: the response must parse"
            );
            assert_eq!(ctx.keep_alive_backend, keeps, "{label}: keep_alive_backend");
            let sent: Vec<String> = connection_lines(&String::from_utf8_lossy(bytes))
                .iter()
                .map(|line| line.to_ascii_lowercase())
                .collect();
            let wire = serialized_request(&mut kawa);
            let forwarded: Vec<String> = connection_lines(&wire)
                .iter()
                .map(|line| line.to_ascii_lowercase())
                .collect();
            let announced = if keeps {
                sent
            } else {
                vec!["connection: close".to_owned()]
            };
            assert_eq!(
                forwarded, announced,
                "{label}: the close is announced, and any other Connection line is forwarded as \
                 sent, got {wire:?}"
            );
        }
    }

    /// An HTTP/1.1 response with neither `Content-Length` nor a chunked
    /// `Transfer-Encoding` ends with the connection, whatever its `Connection`
    /// field says. Varnish takes the `keep-alive` of one for an empty body and
    /// reuses the connection, so the option gives way to the close that Sōzu
    /// is about to make. It stays on every response that has a length.
    ///
    /// TO SEE THIS RED, drop `close_delimited` from `ends_the_connection` in
    /// `HttpContext::on_response_headers`.
    #[test]
    fn an_unframed_response_that_asks_for_keep_alive_announces_the_close() {
        // (response, `Connection` lines forwarded, keeps the backend)
        let cases: [(&str, &[&str], bool); 5] = [
            (
                "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n\r\nabcd",
                &["Connection: close"],
                false,
            ),
            (
                "HTTP/1.1 200 OK\r\nConnection: x-custom, Keep-Alive\r\n\r\nabcd",
                &["Connection: close"],
                false,
            ),
            (
                "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 4\r\n\r\nabcd",
                &["Connection: keep-alive"],
                true,
            ),
            (
                "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
                &["Connection: keep-alive"],
                true,
            ),
            (
                "HTTP/1.1 204 No Content\r\nConnection: keep-alive\r\n\r\n",
                &["Connection: keep-alive"],
                true,
            ),
        ];
        for (response, connection, keeps) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_response(&mut pool, response.as_bytes());
            assert_eq!(ctx.keep_alive_backend, keeps, "{response:?}: the backend");
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                connection,
                "{response:?}: forwarded as {wire:?}"
            );
        }
    }

    /// A `Transfer-Encoding` that does not end with `chunked` leaves the body
    /// to the close (RFC 9112 §6.3 rule 4), and some clients still end it at
    /// the last chunk when it names `chunked`: Varnish reads the first line
    /// only, curl takes `identity` for no coding at all, and nginx before 1.23
    /// looks for the seven letters wherever they are. Each one is told that the
    /// connection closes, so none sends its next request where this backend can
    /// still answer.
    ///
    /// TO SEE THIS RED, drop `close_delimited` from `ends_the_connection` in
    /// `HttpContext::on_response_headers`.
    #[test]
    fn a_response_that_names_chunked_without_being_chunked_announces_the_close() {
        const BODY: &str = "4\r\nabcd\r\n0\r\n\r\n";
        // (fields of the backend, `Connection` lines of the response)
        let cases: [(&str, &[&str]); 10] = [
            (
                "Transfer-Encoding: chunked, identity\r\n",
                &["Connection: close"],
            ),
            (
                "Transfer-Encoding: chunked, gzip\r\n",
                &["Connection: close"],
            ),
            ("Transfer-Encoding: CHUNKED;q=1\r\n", &["Connection: close"]),
            ("Transfer-Encoding: \"chunked\"\r\n", &["Connection: close"]),
            ("Transfer-Encoding: x-chunked\r\n", &["Connection: close"]),
            (
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n",
                &["Connection: close"],
            ),
            (
                "Transfer-Encoding: chunked, identity\r\nConnection: keep-alive\r\n",
                &["Connection: close"],
            ),
            ("Transfer-Encoding: gzip\r\n", &["Connection: close"]),
            // These end with their last chunk: nothing is added.
            ("Transfer-Encoding: chunked\r\n", &[]),
            ("Transfer-Encoding: gzip, chunked\r\n", &[]),
        ];
        for (fields, connection) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let bytes = format!("HTTP/1.1 200 OK\r\n{fields}\r\n{BODY}");
            let (mut kawa, ctx) = parse_response(&mut pool, bytes.as_bytes());
            let framed = kawa.body_size == kawa::BodySize::Chunked;
            assert_eq!(
                ctx.keep_alive_backend, framed,
                "{fields:?}: only a chunked body leaves the backend connection open"
            );
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                connection,
                "{fields:?}: the close is announced when it ends the body, got {wire:?}"
            );
            // The rest goes through as the backend sent it.
            for line in fields.split_inclusive("\r\n") {
                assert!(
                    line.starts_with("Connection") || wire.contains(line),
                    "{fields:?}: {line:?} is forwarded, got {wire:?}"
                );
            }
            assert!(
                wire.ends_with(&format!("\r\n\r\n{BODY}")),
                "{fields:?}: the body is forwarded, got {wire:?}"
            );
        }
    }

    /// Some clients end a response before Sōzu does: a 205 at its head, any
    /// other one at the length that its `Content-Range` names, and one that the
    /// close ends at its head too, or with its compressed content. They would
    /// read the rest as the answer to their next request, so the response says
    /// that the client's connection closes behind it, and it does. The response
    /// is otherwise forwarded as the backend framed it, and the backend's own
    /// connection is judged as before.
    ///
    /// TO SEE THIS RED, drop `has_another_end` or `close_delimited` from
    /// `ends_the_connection` in `HttpContext::on_response_headers`, or one of
    /// the conditions of the first, or leave `keep_alive_frontend` alone there.
    #[test]
    fn a_response_that_a_client_may_end_early_announces_the_close() {
        // (response head, content, keeps the backend connection)
        let closes = [
            // A 205 is taken for an empty response, and so is a 305 by Ruby.
            (
                "HTTP/1.1 205 Reset Content\r\nContent-Length: 5\r\n",
                "hello",
                true,
            ),
            (
                "HTTP/1.1 205 OK\r\nConnection: keep-alive\r\nContent-Length: 5\r\n",
                "hello",
                true,
            ),
            (
                "HTTP/1.1 205 OK\r\nTransfer-Encoding: chunked\r\n",
                "5\r\nhello\r\n0\r\n\r\n",
                true,
            ),
            (
                "HTTP/1.0 205 OK\r\nConnection: keep-alive\r\nContent-Length: 5\r\n",
                "hello",
                true,
            ),
            ("HTTP/1.1 205 OK\r\n", "hello", false),
            (
                "HTTP/1.1 305 Use Proxy\r\nContent-Length: 5\r\n",
                "hello",
                true,
            ),
            // The last chunk of an empty body is left on the connection.
            (
                "HTTP/1.1 205 OK\r\nTransfer-Encoding: chunked\r\n",
                "0\r\n\r\n",
                true,
            ),
            // The content is ended at the length that `Content-Range` names,
            // or at the complete length behind its `/`.
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Range: bytes 0-0/1\r\n",
                "hello",
                true,
            ),
            (
                "HTTP/1.1 206 OK\r\nContent-Range: bytes 0-5/*\r\nContent-Length: 5\r\n",
                "hello",
                true,
            ),
            (
                "HTTP/1.1 416 OK\r\nContent-Length: 5\r\ncontent-range: bytes */1\r\n",
                "hello",
                true,
            ),
            (
                "HTTP/1.1 206 OK\r\nContent-Length: 5\r\nContent-Range: bytes 0-4/5\r\nContent-Range: bytes 0-0/1\r\n",
                "hello",
                true,
            ),
            (
                "HTTP/1.1 206 OK\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 0-4/5\r\n",
                "5\r\nhello\r\n0\r\n\r\n",
                true,
            ),
            (
                "HTTP/1.1 206 OK\r\nContent-Range: bytes 0-4/5\r\n",
                "hello",
                false,
            ),
            // The close is not waited for.
            ("HTTP/1.1 302 Found\r\nLocation: /\r\n", "hello", false),
            ("HTTP/1.1 404 Not Found\r\n", "hello", false),
            (
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n",
                "hello",
                false,
            ),
            // No client is known to end these sooner.
            ("HTTP/1.1 200 OK\r\n", "hello", false),
            ("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n", "", false),
        ];
        // Every client reads these as Sōzu does.
        // (request method, response head, content)
        let kept = [
            (
                Method::Get,
                "HTTP/1.1 205 Reset Content\r\nContent-Length: 0\r\n",
                "",
            ),
            (
                Method::Get,
                "HTTP/1.1 205 OK\r\nConnection: keep-alive\r\nContent-Length: 0\r\n",
                "",
            ),
            (Method::Head, "HTTP/1.1 205 OK\r\nContent-Length: 5\r\n", ""),
            (
                Method::Get,
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Encoding: gzip\r\n",
                "hello",
            ),
            (
                Method::Get,
                "HTTP/1.1 206 OK\r\nContent-Length: 5\r\nContent-Range: bytes 0-4/5\r\n",
                "hello",
            ),
            (
                Method::Get,
                "HTTP/1.1 206 OK\r\nContent-Range: bytes 5-9/*\r\nContent-Length: 5\r\n",
                "hello",
            ),
            (
                Method::Get,
                "HTTP/1.1 206 OK\r\nTransfer-Encoding: chunked\r\n",
                "0\r\n\r\n",
            ),
            (
                Method::Head,
                "HTTP/1.1 206 OK\r\nContent-Length: 5\r\nContent-Range: bytes 0-0/1\r\n",
                "",
            ),
            (
                Method::Get,
                "HTTP/1.1 304 Not Modified\r\nContent-Range: bytes 0-0/1\r\n",
                "",
            ),
            (
                Method::Get,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 5\r\n",
                "hello",
            ),
            (
                Method::Get,
                "HTTP/1.1 416 OK\r\nContent-Length: 0\r\nContent-Range: bytes */5\r\n",
                "",
            ),
        ];
        let closes =
            closes.map(|(head, content, backend)| (Method::Get, head, content, false, backend));
        let kept = kept.map(|(method, head, content)| (method, head, content, true, true));
        for (method, head, content, keeps_client, keeps_backend) in closes.into_iter().chain(kept) {
            let sent = format!("{head}\r\n{content}");
            let label = format!("{sent:?} to {method:?}");
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let mut ctx = make_context();
            ctx.method = Some(method);
            let (mut kawa, ctx) = parse_response_on(&mut pool, ctx, sent.as_bytes());
            assert_eq!(
                ctx.keep_alive_backend, keeps_backend,
                "{label}: the backend"
            );
            assert_eq!(
                ctx.keep_alive_frontend && ctx.keep_alive_backend,
                keeps_client,
                "{label}: the client"
            );
            let wire = serialized_request(&mut kawa);
            let connection = if keeps_client {
                connection_lines(&sent)
            } else {
                vec!["Connection: close"]
            };
            assert_eq!(
                connection_lines(&wire),
                connection,
                "{label}: the close is announced when a client can end the response before it, got {wire:?}"
            );
            // The framing and the content go through as the backend sent them.
            for line in head.split_inclusive("\r\n").skip(1) {
                assert!(
                    line.starts_with("Connection") || wire.contains(line),
                    "{label}: {line:?} is forwarded, got {wire:?}"
                );
            }
            assert!(
                wire.ends_with(&format!("\r\n\r\n{content}")),
                "{label}: the content is forwarded, got {wire:?}"
            );
        }
    }

    /// The length of a `Content-Range` is compared with the length of the
    /// response, so a value that a client could read in another way than
    /// RFC 9110 §14.4 names none.
    #[test]
    fn a_content_range_names_the_length_of_a_valid_range_of_bytes() {
        for (value, length) in [
            ("bytes 0-0/1", 1),
            ("bytes 0-4/5", 5),
            ("bytes 5-9/100", 5),
            ("bytes 5-9/*", 5),
            ("Bytes 0-1023/1024", 1024),
        ] {
            assert_eq!(
                content_range_length(value.as_bytes()),
                Some(length),
                "{value:?}"
            );
        }
        for value in [
            "",
            "bytes",
            "bytes ",
            "bytes */5",
            "bytes 0-4",
            "bytes 0-4/",
            "bytes -4/5",
            "bytes 0-/5",
            "bytes 4-0/5",
            "bytes 0-4/4",
            "bytes +0-4/5",
            "bytes 0-4/+5",
            "bytes  0-4/5",
            "bytes: 0-4/5",
            "bytes=0-4/5",
            "items 0-4/5",
            "0-4/5",
            "bytes 0-4/5, bytes 0-0/1",
            "bytes 0-340282366920938463463374607431768211456/*",
        ] {
            assert_eq!(content_range_length(value.as_bytes()), None, "{value:?}");
        }
        let whole = format!("bytes 0-{}/*", usize::MAX);
        assert_eq!(content_range_length(whole.as_bytes()), None, "{whole:?}");
        assert_eq!(content_range_length(b"bytes 0-4/\xff"), None);
    }

    /// Behind a final `chunked`, the empty elements of a `Transfer-Encoding`
    /// do not count (RFC 9110 §5.6.1). kawa frames the body as chunked and
    /// leaves them out, so every client reads the response as Sōzu does: the
    /// backend connection is kept, and no close is announced.
    #[test]
    fn a_response_that_ends_with_empty_codings_is_chunked() {
        const BODY: &str = "4\r\nabcd\r\n0\r\n\r\n";
        for fields in [
            "Transfer-Encoding: chunked,\r\n",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: \r\n",
        ] {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let bytes = format!("HTTP/1.1 200 OK\r\n{fields}\r\n{BODY}");
            let (mut kawa, ctx) = parse_response(&mut pool, bytes.as_bytes());
            assert_eq!(kawa.body_size, kawa::BodySize::Chunked, "{fields:?}");
            assert!(ctx.keep_alive_backend, "{fields:?}: the backend is kept");
            let wire = serialized_request(&mut kawa);
            assert!(connection_lines(&wire).is_empty(), "{fields:?}: {wire:?}");
            let codings: Vec<&str> = wire
                .lines()
                .filter(|line| line.starts_with("Transfer-Encoding"))
                .collect();
            assert_eq!(codings, ["Transfer-Encoding: chunked"], "{fields:?}");
            assert!(wire.ends_with(&format!("\r\n\r\n{BODY}")), "{wire:?}");
        }
    }

    /// A request that carries both `Content-Length` and `Transfer-Encoding`
    /// goes to its backend with the second alone, and the client connection
    /// closes behind its response, which announces it whatever the backend
    /// says of its own (RFC 9112 §6.1). A proxy that read the request by its
    /// length takes what follows the last chunk for its body, so Sōzu must not
    /// take that for another request.
    ///
    /// TO SEE THIS RED, delete `HttpContext::on_content_length_overridden`:
    /// the client connection is kept, and no response announces the close.
    #[test]
    fn a_request_with_two_framings_closes_the_client_behind_its_response() {
        const CLOSE: &str = "Connection: close";
        // (the framing of the request, whether the client connection is kept)
        let requests = [
            (
                "Content-Length: 13\r\nTransfer-Encoding: chunked\r\n",
                false,
            ),
            (
                "Transfer-Encoding: chunked\r\nContent-Length: 13\r\n",
                false,
            ),
            // A length that says nothing is overridden like any other.
            ("content-length: x\r\ntransfer-encoding: Chunked\r\n", false),
            ("Transfer-Encoding: chunked\r\n", true),
            ("Content-Length: 13\r\n", true),
            ("Content-Length: 13\r\nContent-Length: 13\r\n", true),
        ];
        // (a response, its `Connection` lines behind a request that keeps the
        // client connection, and behind one that does not)
        let responses: [(&str, &[&str], &[&str]); 5] = [
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
                &[],
                &[CLOSE],
            ),
            (
                "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\nok",
                &["Connection: keep-alive"],
                &[CLOSE],
            ),
            (
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                &[CLOSE],
                &[CLOSE],
            ),
            // The close ends this one behind any request.
            ("HTTP/1.1 200 OK\r\n\r\nok", &[CLOSE], &[CLOSE]),
            // It answers nothing yet.
            ("HTTP/1.1 100 Continue\r\n\r\n", &[], &[]),
        ];
        for (fields, keeps) in requests {
            for (response, kept, closed) in responses {
                let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
                let request =
                    format!("POST / HTTP/1.1\r\nHost: a\r\n{fields}\r\n3\r\nabc\r\n0\r\n\r\n");
                let (mut kawa, ctx) = parse_request(&mut pool, request.as_bytes());
                assert_eq!(ctx.keep_alive_frontend, keeps, "{fields:?}: the client");
                assert!(ctx.keep_alive_backend, "{fields:?}: the backend is kept");
                let wire = serialized_request(&mut kawa).to_ascii_lowercase();
                let framings = ["\r\ncontent-length:", "\r\ntransfer-encoding:"]
                    .map(|name| wire.matches(name).count());
                assert_eq!(
                    framings.iter().sum::<usize>(),
                    1,
                    "{fields:?}: one framing is forwarded, got {wire:?}"
                );

                let (mut kawa, mut ctx) = parse_response_on(&mut pool, ctx, response.as_bytes());
                let wire = serialized_request(&mut kawa);
                assert_eq!(
                    connection_lines(&wire),
                    if keeps { kept } else { closed },
                    "{fields:?}, then {response:?}: got {wire:?}"
                );
                ctx.reset(Ulid::generate());
                assert!(ctx.keep_alive_frontend, "{fields:?}: and the next request");
            }
        }
    }

    /// The mirror for a response that carries both `Content-Length` and
    /// `Transfer-Encoding`: `ConnectionH1::end_stream` is told not to use its
    /// backend connection again. The client gets one framing, so nothing
    /// changes for its own connection.
    ///
    /// TO SEE THIS RED, delete `HttpContext::on_content_length_overridden`.
    #[test]
    fn a_response_with_two_framings_is_the_last_of_its_backend_connection() {
        for (fields, has_two) in [
            ("Content-Length: 14\r\nTransfer-Encoding: chunked\r\n", true),
            ("Transfer-Encoding: chunked\r\nContent-Length: 14\r\n", true),
            ("Transfer-Encoding: chunked\r\n", false),
            ("Content-Length: 14\r\n", false),
            ("Content-Length: 14\r\nContent-Length: 14\r\n", false),
        ] {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let response = format!("HTTP/1.1 200 OK\r\n{fields}\r\n4\r\nabcd\r\n0\r\n\r\n");
            let (mut kawa, mut ctx) = parse_response(&mut pool, response.as_bytes());
            assert_eq!(ctx.response_has_two_framings, has_two, "{fields:?}");
            assert!(ctx.keep_alive_frontend, "{fields:?}: the client is kept");
            assert!(ctx.keep_alive_backend, "{fields:?}: a cut body is an error");
            let wire = serialized_request(&mut kawa);
            assert!(connection_lines(&wire).is_empty(), "{fields:?}: {wire:?}");
            ctx.reset(Ulid::generate());
            assert!(!ctx.response_has_two_framings, "{fields:?}: the next one");
        }
    }

    /// The connection of an HTTP/1.0 client closes behind the response unless
    /// the client asked for `keep-alive` (RFC 9112 §9.3), and it can be kept
    /// only behind a response whose end shows without the close: by its length,
    /// or because it has no content. The response tells which of the two is
    /// done, and an interim one tells nothing. For an HTTP/1.1 client, the
    /// response says what its backend says, or the close that ends it.
    ///
    /// TO SEE THIS RED, leave `HttpContext::client_is_http10` `false`: every
    /// HTTP/1.0 client that lists no `close` is kept.
    #[test]
    fn an_http10_client_keeps_its_connection_only_when_it_asks() {
        // (the options of the client, whether they keep an HTTP/1.0 connection)
        let options = [
            ("", false),
            ("Connection: keep-alive\r\n", true),
            ("Connection: TE\r\nConnection: Keep-Alive\r\n", true),
            ("Connection: keep-alive, close\r\n", false),
            ("Connection: x-keep-alive\r\n", false),
        ];
        const CLOSE: &str = "Connection: close";
        const KEEP_ALIVE: &str = "Connection: keep-alive";
        // (the method, the response, whether its end shows without the close,
        // its `Connection` lines for an HTTP/1.1 client)
        let responses: [(&str, &str, bool, &[&str]); 8] = [
            (
                "GET",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
                true,
                &[],
            ),
            (
                "GET",
                "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\nok",
                true,
                &[KEEP_ALIVE],
            ),
            ("GET", "HTTP/1.1 204 No Content\r\n\r\n", true, &[]),
            ("GET", "HTTP/1.1 304 Not Modified\r\n\r\n", true, &[]),
            (
                "HEAD",
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
                true,
                &[],
            ),
            // The backend closes: no client is kept behind that.
            (
                "GET",
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                false,
                &[CLOSE],
            ),
            (
                "GET",
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
                false,
                &[],
            ),
            ("GET", "HTTP/1.1 200 OK\r\n\r\nok", false, &[CLOSE]),
        ];
        const INTERIM: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
        for (option, asks) in options {
            for (method, response, ends_by_itself, told) in responses {
                for (version, is_http10) in [("HTTP/1.0", true), ("HTTP/1.1", false)] {
                    let case = format!("{version}, {option:?}, {method}, {response:?}");
                    let mut pool = crate::pool::Pool::with_capacity(3, 3, 4096);
                    let request = format!("{method} / {version}\r\nHost: a\r\n{option}\r\n");
                    let (_, ctx) = parse_request(&mut pool, request.as_bytes());
                    let asked = ctx.keep_alive_frontend;
                    assert_eq!(
                        asked,
                        if is_http10 {
                            asks
                        } else {
                            !option.contains("close")
                        },
                        "{case}: what the client asks"
                    );

                    let (mut interim, ctx) = parse_response_on(&mut pool, ctx, INTERIM.as_bytes());
                    assert!(connection_lines(&serialized_request(&mut interim)).is_empty());
                    assert_eq!(ctx.keep_alive_frontend, asked, "{case}: behind an interim");

                    let (mut kawa, mut ctx) =
                        parse_response_on(&mut pool, ctx, response.as_bytes());
                    let wire = serialized_request(&mut kawa);
                    if is_http10 {
                        let is_kept = asks && ends_by_itself;
                        let said = [CLOSE, KEEP_ALIVE];
                        assert_eq!(ctx.keep_alive_frontend, is_kept, "{case}: the client");
                        assert_eq!(
                            connection_lines(&wire),
                            [said[usize::from(is_kept)]],
                            "{case}: got {wire:?}"
                        );
                    } else {
                        assert_eq!(ctx.keep_alive_frontend, asked, "{case}: the client");
                        assert_eq!(connection_lines(&wire), told, "{case}: got {wire:?}");
                    }
                    ctx.reset(Ulid::generate());
                    assert!(!ctx.client_is_http10, "{case}: the next request");
                }
            }
        }
    }

    /// A client request parsed by kawa's H1 parser on a context the test
    /// keeps, so it can read what `on_request_headers` recorded.
    fn parse_request(
        pool: &mut crate::pool::Pool,
        bytes: &[u8],
    ) -> (GenericHttpStream, HttpContext) {
        let mut ctx = make_context();
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Request,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
        kawa.storage.fill(bytes.len());
        kawa::h1::parse(&mut kawa, &mut ctx);
        assert!(!kawa.is_error(), "premise: the request must parse");
        (kawa, ctx)
    }

    /// `close` is a connection option of the request too (RFC 9110 §7.6.1),
    /// and a client that sends it asks for the connection to close after the
    /// response (RFC 9112 §9.6): a list that carries it clears
    /// `keep_alive_frontend`, whatever else it lists and in whichever
    /// `Connection` line, as `on_response_headers` already does for the
    /// backend. A token that merely starts with `close` is not the option.
    /// The forwarded `Connection` lines keep only the options Sōzu acts on
    /// itself (`strip_connection_nominated_fields`): `TE` and `closed` go.
    ///
    /// TO SEE THIS RED, compare the whole field value with `close` in
    /// `HttpContext::on_request_headers` instead of matching a list token:
    /// the three list cases keep the client connection.
    #[test]
    fn a_close_option_in_a_request_connection_list_closes_the_client() {
        let cases: [(&str, &[u8], bool, &[&str]); 7] = [
            (
                "single close",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
                false,
                &["connection:close"],
            ),
            (
                "keep-alive then close",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, close\r\n\r\n",
                false,
                &["connection:keep-alive,close"],
            ),
            (
                "close then TE",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close, TE\r\nTE: trailers\r\n\r\n",
                false,
                &["connection:close"],
            ),
            (
                "close listed in the second line",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\nConnection: TE, Close \r\nTE: trailers\r\n\r\n",
                false,
                &["connection:keep-alive", "connection:close"],
            ),
            (
                "closed is not close",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: closed\r\n\r\n",
                true,
                &[],
            ),
            (
                "keep-alive only",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\n\r\n",
                true,
                &["connection:keep-alive"],
            ),
            (
                "no Connection",
                b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
                true,
                &[],
            ),
        ];
        for (label, bytes, keeps, want) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_request(&mut pool, bytes);
            assert_eq!(
                ctx.keep_alive_frontend, keeps,
                "{label}: keep_alive_frontend"
            );
            assert!(
                ctx.keep_alive_backend,
                "{label}: the request never decides the backend's persistence"
            );
            let wire = serialized_request(&mut kawa);
            let forwarded: Vec<String> = connection_lines(&wire)
                .iter()
                .map(|line| line.to_ascii_lowercase().replace(' ', ""))
                .collect();
            assert_eq!(
                forwarded, want,
                "{label}: the Connection lines keep Sōzu's own options, got {wire:?}"
            );
        }
    }

    /// A non-persistent HTTP/1.0 response announces its close in one
    /// `Connection` line. The options Sōzu does not act on went with the
    /// fields they nominate (`strip_connection_nominated_fields`, RFC 9110
    /// §7.6.1), and `keep-alive`, which the close contradicts, is dropped.
    ///
    /// TO SEE THIS RED, skip `merge_connection_options_into_close` for a
    /// non-persistent HTTP/1.0 response in `HttpContext::on_response_headers`:
    /// no row announces the close.
    #[test]
    fn a_non_persistent_http10_response_announces_only_the_close() {
        let cases: [(&str, &[u8], &str); 3] = [
            (
                "nominated field",
                b"HTTP/1.0 200 OK\r\nConnection: x-custom\r\nX-Custom: 1\r\n\r\nabcd",
                "Connection: close",
            ),
            (
                "keep-alive dropped",
                b"HTTP/1.0 200 OK\r\nConnection: keep-alive, x-custom\r\n\r\nabcd",
                "Connection: close",
            ),
            (
                "two lines merged",
                b"HTTP/1.0 200 OK\r\nConnection: x-one\r\nConnection: x-two\r\n\r\nabcd",
                "Connection: close",
            ),
        ];
        for (label, bytes, want) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_response(&mut pool, bytes);
            assert!(!ctx.keep_alive_backend, "{label}: premise, not persistent");
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                [want],
                "{label}: one Connection line announces the close, got {wire:?}"
            );
        }
    }

    // ── connection-nominated fields (`strip_connection_nominated_fields`) ──

    /// Whether a lower-cased head line is the field `name`.
    fn has_field(lines: &[String], name: &str) -> bool {
        lines
            .iter()
            .any(|line| line.starts_with(&format!("{name}:")))
    }

    /// RFC 9110 §7.6.1: a field the client's `Connection` nominates is for
    /// this hop only, and `Connection` is forwarded with only the options
    /// Sōzu acts on itself, `close`, `keep-alive` and `upgrade`, whichever
    /// line lists them and however they are spelled. Forwarded verbatim, the
    /// client's list reads as Sōzu's own to the next hop, which then deletes
    /// what it names. A line whose options are all Sōzu's own keeps the
    /// client's spelling, one that loses an option is rewritten in place
    /// and one that loses them all is dropped.
    ///
    /// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call
    /// from `HttpContext::on_request_headers`: every row but the first
    /// forwards the client's list and the fields it names.
    #[test]
    fn a_field_the_client_connection_nominates_is_not_forwarded() {
        // (label, request, forwarded Connection lines, gone, kept)
        type Case = (
            &'static str,
            &'static [u8],
            &'static [&'static str],
            &'static [&'static str],
            &'static [&'static str],
        );
        let cases: [Case; 11] = [
            (
                "own options only, kept as spelled",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Keep-Alive \r\nX-Hop: 1\r\n\r\n",
                &["Connection: Keep-Alive"],
                &[],
                &["x-hop"],
            ),
            (
                "an HTTP/1.0 client keeps its keep-alive",
                b"GET / HTTP/1.0\r\nHost: example.com\r\nConnection: keep-alive, X-Hop\r\nX-Hop: 1\r\n\r\n",
                &["Connection: keep-alive"],
                &["x-hop"],
                &[],
            ),
            (
                "options over two lines",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, X-One\r\nConnection: x-two\r\nX-One: 1\r\nX-Two: 2\r\nX-Three: 3\r\n\r\n",
                &["Connection: keep-alive"],
                &["x-one", "x-two"],
                &["x-three"],
            ),
            (
                "mixed case",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: kEeP-aLiVe, x-HoP\r\nX-hOp: 1\r\n\r\n",
                &["Connection: kEeP-aLiVe"],
                &["x-hop"],
                &[],
            ),
            (
                "close and an unknown option",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close, X-Hop\r\nX-Hop: 1\r\n\r\n",
                &["Connection: close"],
                &["x-hop"],
                &[],
            ),
            (
                "unknown options only",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: X-Hop, X-Edge-Verified\r\nX-Hop: 1\r\nX-Edge-Verified: forged\r\n\r\n",
                &[],
                &["x-hop", "x-edge-verified"],
                &[],
            ),
            (
                "a field named twice, on two lines",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Hop: 1\r\nConnection: X-Hop\r\nX-Hop: 2\r\n\r\n",
                &[],
                &["x-hop"],
                &[],
            ),
            (
                "Connection naming itself",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close, Connection\r\n\r\n",
                &["Connection: close"],
                &[],
                &[],
            ),
            (
                "an empty line",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection:\r\nConnection: keep-alive\r\n\r\n",
                &["Connection: keep-alive"],
                &[],
                &[],
            ),
            (
                "TE, as RFC 9110 §10.1.4 asks a client to name it",
                b"POST / HTTP/1.1\r\nHost: example.com\r\nContent-Length: 0\r\nConnection: TE\r\nTE: trailers\r\n\r\n",
                &[],
                &["te"],
                &["content-length"],
            ),
            (
                "Authorization",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, Authorization\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n",
                &["Connection: keep-alive"],
                &["authorization"],
                &[],
            ),
        ];
        for (label, bytes, want, gone, kept) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, _ctx) = parse_request(&mut pool, bytes);
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                want,
                "{label}: only Sōzu's own options are forwarded, got {wire:?}"
            );
            let lines = head_lines(&wire);
            for name in gone {
                assert!(
                    !has_field(&lines, name),
                    "{label}: the nominated {name} is not forwarded, got {wire:?}"
                );
            }
            for name in kept {
                assert!(
                    has_field(&lines, name),
                    "{label}: the un-named {name} is forwarded, got {wire:?}"
                );
            }
        }
    }

    /// A request head that fills a `size`-byte buffer: `Connection:
    /// keep-alive` and the options `option` gives, up to half the buffer,
    /// then one empty field per name `field` gives, as many as fit. Half for
    /// each maximises options times fields. Returns the head and how many
    /// options and fields it carries.
    fn crowded_head(
        size: usize,
        option: impl Fn(usize) -> String,
        field: impl Fn(usize) -> String,
    ) -> (Vec<u8>, usize, usize) {
        let mut head = b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive".to_vec();
        let mut options = 0;
        while head.len() + 1 + option(options).len() < size / 2 {
            head.push(b',');
            head.extend_from_slice(option(options).as_bytes());
            options += 1;
        }
        head.extend_from_slice(b"\r\n");
        let mut fields = 0;
        while head.len() + field(fields).len() + b":\r\n\r\n".len() <= size {
            head.extend_from_slice(field(fields).as_bytes());
            head.extend_from_slice(b":\r\n");
            fields += 1;
        }
        head.extend_from_slice(b"\r\n");
        (head, options, fields)
    }

    /// A request head that fills a `size`-byte buffer with `Connection:
    /// close,<option>` lines, then one empty `<option>` field. Returns the
    /// head and how many `Connection` lines it carries.
    fn crowded_lines(size: usize, option: &str) -> (Vec<u8>, usize) {
        let mut head = b"GET / HTTP/1.1\r\nHost: example.com\r\n".to_vec();
        let line = format!("Connection: close,{option}\r\n");
        let tail = format!("{option}:\r\n\r\n");
        let mut lines = 0;
        while head.len() + line.len() + tail.len() <= size {
            head.extend_from_slice(line.as_bytes());
            lines += 1;
        }
        head.extend_from_slice(tail.as_bytes());
        (head, lines)
    }

    /// The prefixes of the `distinct` shape's names: upper case against the
    /// fields' lower case, and `^`, `_` and `` ` ``, which sort between `Z`
    /// and `a`, so a lookup that ordered names differently from the sort
    /// that built it would miss.
    const CROWDED_PREFIXES: [&str; 4] = ["O", "^", "_", "`"];

    /// The largest heads a client can send at the default buffer size and at
    /// 64 KiB, against the strip's cost: HTTP/1 caps the number of fields
    /// only through the buffer. Three shapes per size: thousands of
    /// one-letter options (the most options a head holds) over one-letter
    /// fields none names; distinct options, in mixed case and with the
    /// characters that sort between the cases, naming every other field;
    /// and as many `Connection: close,x` lines as fit. Each forwards only
    /// Sōzu's own options, no nominated field, every other field compared
    /// without case, and the forwarding headers Sōzu adds.
    ///
    /// The fastest of three parses of each head, which runs
    /// `HttpContext::on_request_headers`, is printed beside a control head
    /// of the same shape whose `Connection` names nothing, and the 64 KiB
    /// time is printed as a multiple of the default-size one: run with
    /// `--release --nocapture` to read the strip's own cost. Nothing here
    /// asserts a time.
    #[test]
    fn a_crowded_nomination_is_stripped_whatever_the_buffer_size() {
        const RUNS: usize = 3;
        let shapes = ["one-letter", "distinct", "lines"];
        let mut fastest = std::collections::HashMap::new();
        for size in [16_393, 64 * 1024] {
            for shape in shapes {
                let (head, control, named, fields, want, count) = match shape {
                    "one-letter" => {
                        let (head, options, fields) =
                            crowded_head(size, |_| "A".to_owned(), |_| "b".to_owned());
                        let (control, _, _) =
                            crowded_head(size, |_| "keep-alive".to_owned(), |_| "b".to_owned());
                        let named = std::collections::HashSet::from(["a".to_owned()]);
                        let fields = vec!["b".to_owned(); fields];
                        (
                            head,
                            control,
                            named,
                            fields,
                            vec!["Connection: keep-alive"; 1],
                            options,
                        )
                    }
                    "distinct" => {
                        let option =
                            |index: usize| format!("{}{index}", CROWDED_PREFIXES[index % 4]);
                        let field = |index: usize| {
                            let named = option(index / 2).to_ascii_lowercase();
                            if index.is_multiple_of(2) {
                                named
                            } else {
                                format!("{named}k")
                            }
                        };
                        let (head, options, fields) = crowded_head(size, option, field);
                        let (control, _, _) =
                            crowded_head(size, |_| "keep-alive".to_owned(), field);
                        let named = (0..options)
                            .map(|index| option(index).to_ascii_lowercase())
                            .collect();
                        let fields = (0..fields).map(field).collect();
                        (
                            head,
                            control,
                            named,
                            fields,
                            vec!["Connection: keep-alive"; 1],
                            options,
                        )
                    }
                    _ => {
                        let (head, lines) = crowded_lines(size, "X");
                        let (control, _) = crowded_lines(size, "close");
                        let named = std::collections::HashSet::from(["x".to_owned()]);
                        (
                            head,
                            control,
                            named,
                            vec!["x".to_owned()],
                            vec!["Connection: close"; lines],
                            lines,
                        )
                    }
                };
                let mut timings = [std::time::Duration::MAX; 2];
                for (index, bytes) in [&head, &control].into_iter().enumerate() {
                    for _ in 0..RUNS {
                        let mut pool = crate::pool::Pool::with_capacity(1, 1, size);
                        let start = std::time::Instant::now();
                        let (mut kawa, _ctx) = parse_request(&mut pool, bytes);
                        timings[index] = timings[index].min(start.elapsed());
                        if index > 0 {
                            continue;
                        }
                        let wire = serialized_request(&mut kawa);
                        assert_eq!(
                            connection_lines(&wire),
                            want,
                            "{shape} at {size}: only Sōzu's own options are forwarded"
                        );
                        let lines = head_lines(&wire);
                        let forwarded: std::collections::HashSet<&str> = lines
                            .iter()
                            .filter_map(|line| line.split_once(':'))
                            .map(|(name, _)| name)
                            .collect();
                        for name in &fields {
                            assert_eq!(
                                forwarded.contains(name.as_str()),
                                !named.contains(name),
                                "{shape} at {size}: {name} is forwarded exactly when un-named"
                            );
                        }
                        for own in [
                            "x-forwarded-for",
                            "forwarded",
                            "x-forwarded-proto",
                            "x-forwarded-port",
                            "x-request-id",
                            "sozu-id",
                        ] {
                            assert!(
                                forwarded.contains(own),
                                "{shape} at {size}: Sōzu's own {own} is forwarded"
                            );
                        }
                    }
                }
                println!(
                    "{shape} at {size} bytes, {count} options or lines, {} fields: {:?} \
                     (control without the nomination: {:?})",
                    fields.len(),
                    timings[0],
                    timings[1]
                );
                fastest.insert((shape, size), timings[0]);
            }
        }
        for shape in shapes {
            println!(
                "{shape}: 64 KiB takes {:.1} times the default size",
                fastest[&(shape, 64 * 1024)].as_secs_f64()
                    / fastest[&(shape, 16_393)].as_secs_f64()
            );
        }
    }

    /// Parse `head` on a fresh context and return the heap allocations the
    /// parse made on this thread, `HttpContext::on_request_headers`
    /// included. The first parse on a thread allocates once more than any
    /// later one, for state it sets up once, so `head` is parsed twice and
    /// the second parse is the one counted.
    fn allocations_of_parse(head: &[u8]) -> usize {
        let mut made = 0;
        for _ in 0..2 {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 64 * 1024);
            let mut ctx = make_context();
            let mut kawa: GenericHttpStream = kawa::Kawa::new(
                kawa::Kind::Request,
                kawa::Buffer::new(
                    pool.checkout()
                        .expect("the test pool must hand out a buffer"),
                ),
            );
            kawa.storage.space()[..head.len()].copy_from_slice(head);
            kawa.storage.fill(head.len());
            let before = crate::test_allocations::allocations();
            kawa::h1::parse(&mut kawa, &mut ctx);
            made = crate::test_allocations::allocations() - before;
            assert!(!kawa.is_error(), "premise: the request must parse");
        }
        made
    }

    /// The strip's allocations do not depend on how many options a client
    /// lists: the nominated names go to one arena and one index, sized
    /// before they are filled, so a `Connection` listing 4000 options costs
    /// what one listing 10 does. Copied one by one, a client controlled the
    /// number of allocations a single head cost.
    ///
    /// TO SEE THIS RED, push `option.to_owned()` into a `Vec<Vec<u8>>` for
    /// each nominated option in `strip_connection_nominated_fields`, as the
    /// strip first did: the long list allocates thousands of times more.
    #[test]
    fn a_long_nomination_list_allocates_what_a_short_one_does() {
        let head = |options: usize| {
            let mut head =
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive".to_vec();
            for index in 0..options {
                head.extend_from_slice(format!(",O{index}").as_bytes());
            }
            head.extend_from_slice(b"\r\no1:\r\nk1:\r\n\r\n");
            head
        };
        let (short, long) = (head(10), head(4000));
        assert_eq!(
            allocations_of_parse(&long),
            allocations_of_parse(&short),
            "a long nomination list allocates what a short one does"
        );
    }

    /// The common case pays nothing: a `Connection` that lists only Sōzu's
    /// own options adds no allocation to the parse, against a head of the
    /// same blocks whose line is not `Connection`.
    ///
    /// TO SEE THIS RED, collect the options of each `Connection` line into a
    /// `Vec` in the request walk of `HttpContext::on_request_headers`, as a
    /// strip run on every line would: the head with `Connection` allocates
    /// once more.
    #[test]
    fn a_connection_of_own_options_adds_no_allocation() {
        let with = allocations_of_parse(
            b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Keep-Alive, close\r\nX-One: 1\r\n\r\n",
        );
        let without = allocations_of_parse(
            b"GET / HTTP/1.1\r\nHost: example.com\r\nXonnection: Keep-Alive, close\r\nX-One: 1\r\n\r\n",
        );
        assert_eq!(
            with, without,
            "a Connection of own options adds no allocation"
        );
    }

    /// Basic auth reads the header blocks the strip has already elided
    /// (`extract_authorization_header`, `crates/proto/src/protocol/mux/auth.rs`), so
    /// a client that names `Authorization` presents no credentials: the
    /// router answers 401 where the frontend requires auth, never checking
    /// a header the backend would not receive.
    ///
    /// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call
    /// from `HttpContext::on_request_headers`: the credentials are read.
    #[test]
    fn a_nominated_authorization_is_gone_before_basic_auth_reads_it() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (kawa, _ctx) = parse_request(
            &mut pool,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Authorization\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n",
        );
        assert_eq!(
            crate::protocol::mux::auth::extract_authorization_header(&kawa),
            None,
            "Basic auth finds no credentials"
        );
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (kawa, _ctx) = parse_request(
            &mut pool,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n",
        );
        assert_eq!(
            crate::protocol::mux::auth::extract_authorization_header(&kawa).as_deref(),
            Some(&b"Basic dXNlcjpwYXNz"[..]),
            "control: un-named credentials are read"
        );
    }

    /// A `Connection` line that loses an option is rewritten where it was,
    /// not moved after the fields the client sent behind it.
    ///
    /// TO SEE THIS RED, elide the rewritten line in
    /// `strip_connection_nominated_fields` and push a new one at the end.
    #[test]
    fn a_rewritten_connection_line_keeps_its_place() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, _ctx) = parse_request(
            &mut pool,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, X-Hop\r\nX-Hop: 1\r\nAccept: */*\r\n\r\n",
        );
        let wire = serialized_request(&mut kawa);
        assert!(
            wire.starts_with(
                "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\nAccept: */*\r\n"
            ),
            "the line is rewritten in place, got {wire:?}"
        );
    }

    /// The attack: a client names the forwarding headers Sōzu adds, so that
    /// a next hop honouring the forwarded `Connection` deletes them and
    /// rebuilds `X-Forwarded-For` from Sōzu's address alone. The client's
    /// own fields go with their nomination, and Sōzu still adds its own,
    /// from the real peer, after them.
    ///
    /// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call
    /// from `HttpContext::on_request_headers`: the client's list is
    /// forwarded and `6.6.6.6` heads the chain. Move the call after the
    /// forwarding walk instead and Sōzu's own `X-Forwarded-For` is missing.
    #[test]
    fn a_nominated_forwarding_header_gives_way_to_sozus_own() {
        let (wire, ctx) = forwarded_in_mode(
            ForwardedHeaders::Both,
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\
              Connection: keep-alive, X-Forwarded-For, Forwarded, X-Real-IP, X-Forwarded-Proto, X-Forwarded-Port\r\n\
              X-Forwarded-For: 6.6.6.6\r\n\
              Forwarded: for=6.6.6.6\r\n\
              X-Real-IP: 6.6.6.6\r\n\
              X-Forwarded-Proto: https\r\n\
              X-Forwarded-Port: 443\r\n\r\n",
        );
        let lines = head_lines(&wire);
        let field = |name: &str| -> Vec<&str> {
            lines
                .iter()
                .filter(|line| line.starts_with(&format!("{name}:")))
                .map(String::as_str)
                .collect()
        };
        assert_eq!(field("connection"), ["connection: keep-alive"], "{wire:?}");
        assert_eq!(
            field("x-forwarded-for"),
            ["x-forwarded-for: 10.0.0.1"],
            "{wire:?}"
        );
        assert_eq!(
            field("forwarded"),
            ["forwarded: proto=http;for=\"10.0.0.1:54321\";by=127.0.0.1"],
            "{wire:?}"
        );
        assert_eq!(field("x-real-ip"), ["x-real-ip: 10.0.0.1"], "{wire:?}");
        assert_eq!(
            field("x-forwarded-proto"),
            ["x-forwarded-proto: http"],
            "{wire:?}"
        );
        assert_eq!(
            field("x-forwarded-port"),
            ["x-forwarded-port: 8080"],
            "{wire:?}"
        );
        assert!(
            !wire.contains("6.6.6.6"),
            "no client claim survives, got {wire:?}"
        );
        assert_eq!(
            ctx.xff_chain, None,
            "the access log records no chain the request no longer carries"
        );
    }

    /// `Host`, `Content-Length` and `Transfer-Encoding` carry the authority
    /// and the framing Sōzu already applied, so a client naming one in
    /// `Connection` loses the option, never the field: removing the field
    /// would forward a body without the framing Sōzu read it with.
    ///
    /// TO SEE THIS RED, drop the `survives_nomination` test from
    /// `strip_connection_nominated_fields`: the `Content-Length` and
    /// `Transfer-Encoding` rows lose their framing (and trip its
    /// postcondition in a debug build).
    #[test]
    fn host_and_the_framing_fields_survive_their_nomination() {
        // (label, request, forwarded Connection lines, kept lines)
        type Case = (
            &'static str,
            &'static [u8],
            &'static [&'static str],
            &'static [&'static str],
        );
        let cases: [Case; 3] = [
            (
                "Host",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Host, X-Hop\r\nX-Hop: 1\r\n\r\n",
                &[],
                &["host: example.com"],
            ),
            (
                "Content-Length",
                b"POST / HTTP/1.1\r\nHost: example.com\r\nContent-Length: 4\r\nConnection: keep-alive, Content-Length\r\n\r\nabcd",
                &["Connection: keep-alive"],
                &["content-length: 4"],
            ),
            (
                "Transfer-Encoding",
                b"POST / HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\nConnection: Transfer-Encoding, close\r\n\r\n4\r\nabcd\r\n0\r\n\r\n",
                &["Connection: close"],
                &["transfer-encoding: chunked"],
            ),
        ];
        for (label, bytes, want, kept) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_request(&mut pool, bytes);
            assert_eq!(ctx.authority.as_deref(), Some("example.com"), "{label}");
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                want,
                "{label}: the option goes, got {wire:?}"
            );
            let lines = head_lines(&wire);
            for line in kept {
                assert!(
                    lines.iter().any(|forwarded| forwarded == line),
                    "{label}: {line} is forwarded, got {wire:?}"
                );
            }
        }
    }

    /// The `upgrade` option is Sōzu's own: kept beside a dropped option, it
    /// still asks for the upgrade and still nominates `Upgrade`, which is
    /// forwarded.
    ///
    /// TO SEE THIS RED, drop `upgrade` from `is_own_connection_option`: the
    /// upgrade is no longer requested.
    #[test]
    fn an_upgrade_option_survives_beside_a_dropped_one() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_request(
            &mut pool,
            b"GET /chat HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade, X-Hop\r\nUpgrade: websocket\r\nX-Hop: 1\r\n\r\n",
        );
        assert!(ctx.upgrade_requested, "the WebSocket upgrade is requested");
        let wire = serialized_request(&mut kawa);
        assert_eq!(
            upgrade_lines(&wire),
            (
                vec!["upgrade: websocket".to_owned()],
                vec!["connection: upgrade".to_owned()],
                Vec::new()
            ),
            "the upgrade is forwarded without X-Hop's option, got {wire:?}"
        );
        assert!(
            !has_field(&head_lines(&wire), "x-hop"),
            "the nominated field is not forwarded, got {wire:?}"
        );
    }

    /// kawa keeps request cookies apart from the header blocks, in the
    /// cookie jar: a client naming `Cookie` loses every cookie, the sticky
    /// one included, rather than a bare `Cookie:` line.
    ///
    /// TO SEE THIS RED, drop the jar clearing from
    /// `strip_connection_nominated_fields`: the sticky session is found.
    #[test]
    fn a_nominated_cookie_takes_the_cookie_jar_with_it() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_request(
            &mut pool,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Cookie\r\nCookie: SERVERID=abc; a=b\r\n\r\n",
        );
        assert_eq!(ctx.sticky_session_found, None, "no sticky session is read");
        let wire = serialized_request(&mut kawa);
        assert!(
            !has_field(&head_lines(&wire), "cookie"),
            "no Cookie line is forwarded, got {wire:?}"
        );
        assert!(connection_lines(&wire).is_empty(), "got {wire:?}");
    }

    /// A client may carry no other cookie than the session cookie Sōzu gave
    /// it. That one leaves the jar, and the `Cookie` line goes with it: an
    /// HTTP/1 backend used to receive a `Cookie: ` with nothing behind it.
    ///
    /// TO SEE THIS RED, let the `Block::Cookies` arm of `H1BlockConverter`
    /// (`crates/kawa/src/protocol/h1/converter.rs`) write its line whether a
    /// crumb is left or not.
    #[test]
    fn a_lone_session_cookie_leaves_no_cookie_line() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_request(
            &mut pool,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nCookie: SERVERID=abc\r\n\r\n",
        );
        assert_eq!(
            ctx.sticky_session_found.as_deref(),
            Some("abc"),
            "the sticky session is read"
        );
        let wire = serialized_request(&mut kawa);
        assert!(
            !has_field(&head_lines(&wire), "cookie"),
            "no Cookie line is forwarded, got {wire:?}"
        );
    }

    /// The mirror on the response: a field the backend's `Connection`
    /// nominates is not forwarded and the line keeps only Sōzu's own
    /// options, so a proxy between Sōzu and the client cannot be told to
    /// delete the `Sozu-Id` Sōzu adds. `Content-Length` stays.
    ///
    /// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call
    /// from `HttpContext::on_response_headers`.
    #[test]
    fn a_field_the_backend_connection_nominates_is_not_forwarded() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_response(
            &mut pool,
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive, X-Frame-Options, Sozu-Id, X-Hop, Content-Length\r\nX-Frame-Options: SAMEORIGIN\r\nX-Hop: 1\r\n\r\nabcd",
        );
        assert!(ctx.keep_alive_backend, "the backend connection is kept");
        let wire = serialized_request(&mut kawa);
        assert_eq!(
            connection_lines(&wire),
            ["Connection: keep-alive"],
            "got {wire:?}"
        );
        let lines = head_lines(&wire);
        assert!(!has_field(&lines, "x-frame-options"), "got {wire:?}");
        assert!(!has_field(&lines, "x-hop"), "got {wire:?}");
        assert!(
            has_field(&lines, "sozu-id"),
            "Sōzu's own id is added, got {wire:?}"
        );
        assert!(
            lines.iter().any(|line| line == "content-length: 4"),
            "got {wire:?}"
        );
        assert!(
            wire.ends_with("\r\n\r\nabcd"),
            "the body follows, got {wire:?}"
        );
    }

    /// RFC 9112 §6.1: an HTTP/1.0 message with `Transfer-Encoding` has
    /// faulty framing and its connection closes after it, `keep-alive` or
    /// not.
    ///
    /// TO SEE THIS RED, drop the `Transfer-Encoding` clause from the HTTP/1.0
    /// persistence test of `HttpContext::on_response_headers`.
    #[test]
    fn a_chunked_http10_response_closes_the_backend() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_response(
            &mut pool,
            b"HTTP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n4\r\nabcd\r\n0\r\n\r\n",
        );
        assert!(kawa.is_terminated(), "premise: the chunked body ended");
        assert!(
            !ctx.keep_alive_backend,
            "a chunked HTTP/1.0 response closes the backend"
        );
        let wire = serialized_request(&mut kawa);
        assert_eq!(
            connection_lines(&wire),
            ["Connection: close"],
            "got {wire:?}"
        );
    }

    /// An interim response says nothing about the connection: a 101 from an
    /// HTTP/1.0 backend keeps its `Connection: Upgrade`, without which the
    /// client does not switch protocols (RFC 9110 §7.8).
    ///
    /// TO SEE THIS RED, apply the HTTP/1.0 persistence rewrite of
    /// `HttpContext::on_response_headers` to 1xx responses too.
    #[test]
    fn an_http10_101_keeps_its_connection_upgrade() {
        let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
        let (_request, ctx) = parse_request(&mut pool, UPGRADE_REQUEST);
        let (mut kawa, ctx) = parse_response_on(
            &mut pool,
            ctx,
            b"HTTP/1.0 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        );
        assert!(
            ctx.keep_alive_backend,
            "a 101 leaves keep_alive_backend alone"
        );
        let wire = serialized_request(&mut kawa);
        assert!(
            wire.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
            "got {wire:?}"
        );
        assert_eq!(
            connection_lines(&wire),
            ["Connection: Upgrade"],
            "the upgrade must survive, got {wire:?}"
        );
    }

    /// A 100 from an HTTP/1.0 backend leaves the persistence of the final
    /// response to that response: the backend context outlives the interim
    /// response, so a 100 that cleared `keep_alive_backend` would close a
    /// persistent final response.
    ///
    /// TO SEE THIS RED, apply the HTTP/1.0 persistence rewrite of
    /// `HttpContext::on_response_headers` to 1xx responses too.
    #[test]
    fn an_http10_100_leaves_persistence_to_the_final_response() {
        let mut pool = crate::pool::Pool::with_capacity(1, 2, 4096);
        let mut ctx = make_context();
        for (bytes, label) in [
            (&b"HTTP/1.0 100 Continue\r\n\r\n"[..], "100"),
            (
                &b"HTTP/1.0 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\nabcd"[..],
                "final",
            ),
        ] {
            let mut kawa: GenericHttpStream = kawa::Kawa::new(
                kawa::Kind::Response,
                kawa::Buffer::new(
                    pool.checkout()
                        .expect("the test pool must hand out a buffer"),
                ),
            );
            kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
            kawa.storage.fill(bytes.len());
            kawa::h1::parse(&mut kawa, &mut ctx);
            assert!(kawa.is_terminated(), "{label}: premise, parsed whole");
            assert!(
                ctx.keep_alive_backend,
                "{label}: a 100 then a keep-alive response keep the backend"
            );
            let wire = serialized_request(&mut kawa);
            assert!(
                connection_lines(&wire)
                    .iter()
                    .all(|line| !line.to_ascii_lowercase().contains("close")),
                "{label}: no close is announced, got {wire:?}"
            );
        }
    }

    /// A backend may write several interim responses, and list `close` in one of
    /// them. The next one is forwarded as it came, in HTTP/1.0 too, and the final
    /// response announces the close that the option asked for.
    ///
    /// TO SEE THIS RED, take `is_interim` out of the last `debug_assert!` of the
    /// HTTP/1.0 branch of `HttpContext::on_response_headers`: a backend could
    /// stop a worker that checks its assertions.
    #[test]
    fn an_http10_100_behind_an_interim_that_lists_close_is_forwarded() {
        let mut pool = crate::pool::Pool::with_capacity(3, 3, 4096);
        let mut ctx = make_context();
        for (response, expected) in [
            (
                "HTTP/1.1 103 Early Hints\r\nConnection: close\r\n\r\n",
                &["Connection: close"][..],
            ),
            ("HTTP/1.0 100 Continue\r\n\r\n", &[]),
            (
                "HTTP/1.0 200 OK\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\nok",
                &["Connection: close"],
            ),
        ] {
            let (mut kawa, next) = parse_response_on(&mut pool, ctx, response.as_bytes());
            ctx = next;
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                expected,
                "{response:?}: got {wire:?}"
            );
            assert!(!ctx.keep_alive_backend, "{response:?}: the option holds");
        }
    }

    /// A message parsed by kawa's H1 parser on a context that is shutting
    /// down (`HttpContext::closing`, set by `Mux::shutting_down_inner`,
    /// `crates/proto/src/protocol/mux/mod.rs`), which the test keeps.
    fn parse_closing(
        pool: &mut crate::pool::Pool,
        kind: kawa::Kind,
        bytes: &[u8],
    ) -> (GenericHttpStream, HttpContext) {
        let mut ctx = make_context();
        ctx.closing = true;
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kind,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
        kawa.storage.fill(bytes.len());
        kawa::h1::parse(&mut kawa, &mut ctx);
        assert!(!kawa.is_error(), "premise: the message must parse");
        (kawa, ctx)
    }

    /// The head of a serialised message, lower-cased, one entry per line.
    fn head_lines(wire: &str) -> Vec<String> {
        let (head, _) = wire
            .split_once("\r\n\r\n")
            .expect("the head ends with an empty line");
        head.split("\r\n")
            .map(|line| line.to_ascii_lowercase())
            .collect()
    }

    /// While Sōzu shuts down, the request it forwards announces the close
    /// (RFC 9112 §9.6) in one line ending in a single `close`. The options
    /// Sōzu does not act on went with the fields they nominate
    /// (`strip_connection_nominated_fields`, RFC 9110 §7.6.1), `keep-alive`
    /// is dropped as the close contradicts it, and a client `close` still
    /// clears `keep_alive_frontend`.
    ///
    /// TO SEE THIS RED, skip `merge_connection_options_into_close` under
    /// `self.closing` in `HttpContext::on_request_headers`: the rows without
    /// a client `close` announce none.
    #[test]
    fn a_shutting_down_request_announces_only_the_close() {
        let cases: [(&str, &[u8], &str, bool); 6] = [
            (
                "no Connection",
                b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
                "Connection: close",
                true,
            ),
            (
                "nominated field",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: x-custom\r\nX-Custom: 1\r\n\r\n",
                "Connection: close",
                true,
            ),
            (
                "keep-alive dropped",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, x-custom\r\n\r\n",
                "Connection: close",
                true,
            ),
            (
                "single close not duplicated",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
                "Connection: close",
                false,
            ),
            (
                "two lines merged",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: x-one\r\nConnection: TE, Close \r\nTE: trailers\r\n\r\n",
                "Connection: close",
                false,
            ),
            (
                "HTTP/1.0",
                b"GET / HTTP/1.0\r\nHost: example.com\r\nConnection: keep-alive, x-custom\r\n\r\n",
                "Connection: close",
                true,
            ),
        ];
        for (label, bytes, want, keeps) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_closing(&mut pool, kawa::Kind::Request, bytes);
            assert_eq!(
                ctx.keep_alive_frontend, keeps,
                "{label}: a client close is still recorded"
            );
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                [want],
                "{label}: one Connection line announces the close, got {wire:?}"
            );
        }
    }

    /// A shutting-down Sōzu refuses a protocol upgrade: the tunnel would begin
    /// in a worker that stops, which closes it at once or after what is left of
    /// the listener's `drain_timeout_seconds` (`SoftStopDrain::for_pipe`,
    /// `crates/proto/src/lib.rs`). The
    /// `upgrade` option is dropped with the `Upgrade` field it nominates
    /// (RFC 9110 §7.6.1), so the backend answers in HTTP/1.1, which it may
    /// always do (RFC 9110 §7.8), and the client retries the upgrade on a
    /// new connection. The options Sōzu does not act on went with the fields
    /// they nominate (`strip_connection_nominated_fields`).
    ///
    /// TO SEE THIS RED, keep the `upgrade` option or the `Upgrade` field in
    /// the shutdown merge of `HttpContext::on_request_headers`.
    #[test]
    fn a_shutting_down_request_does_not_upgrade() {
        let cases: [(&str, &[u8], &str); 2] = [
            (
                "websocket",
                b"GET /chat HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
                "Connection: close",
            ),
            (
                "upgrade among other options",
                b"GET /chat HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, Upgrade, x-custom\r\nUpgrade: websocket\r\nX-Custom: 1\r\n\r\n",
                "Connection: close",
            ),
        ];
        for (label, bytes, want) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, _ctx) = parse_closing(&mut pool, kawa::Kind::Request, bytes);
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                [want],
                "{label}: the upgrade is not requested, got {wire:?}"
            );
            assert!(
                !head_lines(&wire)
                    .iter()
                    .any(|line| line.starts_with("upgrade:")),
                "{label}: the Upgrade field is not forwarded, got {wire:?}"
            );
        }
    }

    /// While Sōzu shuts down, the final response it forwards announces the
    /// close (RFC 9112 §9.6), in HTTP/1.1 as in HTTP/1.0, in one line ending
    /// in a single `close`. The options Sōzu does not act on went with the
    /// fields they nominate (`strip_connection_nominated_fields`, RFC 9110
    /// §7.6.1), and the `keep-alive` the close contradicts is dropped. The
    /// backend's own `close` is still recorded in `keep_alive_backend`, so
    /// that connection is not pooled.
    ///
    /// TO SEE THIS RED, skip `merge_connection_options_into_close` under
    /// `self.closing` in `HttpContext::on_response_headers`: the HTTP/1.1
    /// rows without a backend `close` announce none.
    #[test]
    fn a_shutting_down_response_announces_only_the_close() {
        let cases: [(&str, &[u8], &str, bool); 6] = [
            (
                "no Connection",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd",
                "Connection: close",
                true,
            ),
            (
                "nominated field",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: x-custom\r\nX-Custom: 1\r\n\r\nabcd",
                "Connection: close",
                true,
            ),
            (
                "keep-alive dropped",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive, x-custom\r\n\r\nabcd",
                "Connection: close",
                true,
            ),
            (
                "single close not duplicated",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd",
                "Connection: close",
                false,
            ),
            (
                "two lines merged",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: x-one\r\nConnection: x-two, Close \r\n\r\nabcd",
                "Connection: close",
                false,
            ),
            (
                "persistent HTTP/1.0",
                b"HTTP/1.0 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive, x-custom\r\n\r\nabcd",
                "Connection: close",
                true,
            ),
        ];
        for (label, bytes, want, keeps) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_closing(&mut pool, kawa::Kind::Response, bytes);
            assert_eq!(
                ctx.keep_alive_backend, keeps,
                "{label}: the backend's close is still recorded"
            );
            let wire = serialized_request(&mut kawa);
            assert!(wire.starts_with("HTTP/1.1 200 OK\r\n"), "got {wire:?}");
            assert_eq!(
                connection_lines(&wire),
                [want],
                "{label}: one Connection line announces the close, got {wire:?}"
            );
        }
    }

    /// An interim response says nothing about the connection, shutdown or
    /// not: the final response carries the close, and a 101 keeps its
    /// `Connection: Upgrade` (RFC 9110 §7.8).
    ///
    /// TO SEE THIS RED, apply the shutdown merge of
    /// `HttpContext::on_response_headers` to 1xx responses too.
    #[test]
    fn a_shutting_down_interim_response_is_left_alone() {
        let cases: [(&str, &[u8], &[&str]); 2] = [
            (
                "101",
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
                &["Connection: Upgrade"],
            ),
            ("100", b"HTTP/1.1 100 Continue\r\n\r\n", &[]),
        ];
        for (label, bytes, want) in cases {
            let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
            // The shutdown starts once the upgrade request was forwarded: a
            // request edited while shutting down asks for no upgrade
            // (`a_shutting_down_request_does_not_upgrade`), and a 101 to it
            // would be refused before this editing.
            let (_request, mut ctx) = parse_request(&mut pool, UPGRADE_REQUEST);
            ctx.closing = true;
            let (mut kawa, ctx) = parse_response_on(&mut pool, ctx, bytes);
            assert!(
                ctx.keep_alive_backend,
                "{label}: an interim response leaves keep_alive_backend alone"
            );
            let wire = serialized_request(&mut kawa);
            assert_eq!(
                connection_lines(&wire),
                want,
                "{label}: the interim Connection lines are forwarded as sent, got {wire:?}"
            );
        }
    }

    // ── a 101 answers only a request that asked for it ─────────────────

    /// A WebSocket upgrade request, as a browser sends it.
    const UPGRADE_REQUEST: &[u8] = b"GET /chat HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";

    const SWITCHING_PROTOCOLS: &[u8] =
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";

    /// `request` parsed on a fresh context, then `response` parsed on that
    /// context, as the backend side of one H1 stream parses it.
    fn answer(
        pool: &mut crate::pool::Pool,
        request: &[u8],
        response: &[u8],
    ) -> (bool, GenericHttpStream, HttpContext) {
        let (_request, ctx) = parse_request(pool, request);
        let asked = ctx.upgrade_requested;
        let mut ctx = ctx;
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Response,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..response.len()].copy_from_slice(response);
        kawa.storage.fill(response.len());
        kawa::h1::parse(&mut kawa, &mut ctx);
        (asked, kawa, ctx)
    }

    /// RFC 9110 §7.8: a server sends 101 only to a request whose `Upgrade`
    /// field its `Connection` field nominates (§7.6.1), and ignores
    /// `Upgrade` in an HTTP/1.0 request. A 101 to any other request is an
    /// invalid response; forwarded, it would hand the rest of the client
    /// connection to that backend (`ConnectionH1::handle_write` answers it with
    /// `MuxResult::Upgrade`). It fails the parse, which the mux answers 502,
    /// and its status is never recorded.
    ///
    /// TO SEE THIS RED: delete the unsolicited-101 clause of
    /// `HttpContext::on_response_headers`; every row parses clean.
    #[test]
    fn a_101_to_a_request_that_did_not_ask_for_an_upgrade_is_refused() {
        let cases: [(&str, &[u8]); 7] = [
            ("plain GET", b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n"),
            (
                "Upgrade not nominated by Connection",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: keep-alive\r\n\r\n",
            ),
            (
                "Upgrade without Connection",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\n\r\n",
            ),
            (
                "Connection: upgrade without Upgrade",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\n\r\n",
            ),
            (
                "a token that only starts with upgrade",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: upgraded\r\n\r\n",
            ),
            (
                "an empty Upgrade field",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: \r\nConnection: Upgrade\r\n\r\n",
            ),
            (
                "HTTP/1.0",
                b"GET / HTTP/1.0\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            ),
        ];
        for (label, request) in cases {
            let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
            let (asked, kawa, ctx) = answer(&mut pool, request, SWITCHING_PROTOCOLS);
            assert!(!asked, "{label}: the request does not ask for an upgrade");
            assert!(
                kawa.is_error(),
                "{label}: the unsolicited 101 must fail the response, got {:?}",
                kawa.parsing_phase
            );
            assert_ne!(
                ctx.status,
                Some(101),
                "{label}: the refused 101 must not reach the access log"
            );
        }
    }

    /// The positive space of the same rule: an HTTP/1.1 request whose
    /// `Connection` lists `upgrade` — as a list token, in any case, with
    /// optional whitespace, on any of several lines — beside a non-empty
    /// `Upgrade` asks for the switch, and the 101 is forwarded with its
    /// status recorded.
    ///
    /// TO SEE THIS RED: compare each whole `Connection` value with
    /// `upgrade` in `requests_upgrade` instead of matching a list token.
    #[test]
    fn a_101_to_a_request_that_asked_for_an_upgrade_is_forwarded() {
        let cases: [(&str, &[u8]); 4] = [
            ("Connection: Upgrade", UPGRADE_REQUEST),
            (
                "a token list",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\n\r\n",
            ),
            (
                "case and whitespace",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: KEEP-ALIVE ,  upgrade\r\n\r\n",
            ),
            (
                "several Connection lines",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\nUpgrade: websocket\r\nConnection: upgrade\r\n\r\n",
            ),
        ];
        for (label, request) in cases {
            let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
            let (asked, kawa, ctx) = answer(&mut pool, request, SWITCHING_PROTOCOLS);
            assert!(asked, "{label}: the request asks for an upgrade");
            assert!(
                !kawa.is_error(),
                "{label}: the requested 101 must parse, got {:?}",
                kawa.parsing_phase
            );
            assert_eq!(ctx.status, Some(101), "{label}: the 101 is recorded");
        }
    }

    /// A shutting-down Sōzu withdraws the upgrade from the request it
    /// forwards (`a_shutting_down_request_does_not_upgrade`), so a backend
    /// that answers 101 anyway answers a request that did not ask.
    ///
    /// TO SEE THIS RED: read `requests_upgrade` before the shutdown merge
    /// of `HttpContext::on_request_headers`.
    #[test]
    fn a_101_to_a_request_forwarded_while_shutting_down_is_refused() {
        let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
        let (_request, ctx) = parse_closing(&mut pool, kawa::Kind::Request, UPGRADE_REQUEST);
        assert!(!ctx.upgrade_requested, "the shutdown withdrew the upgrade");
        let mut ctx = ctx;
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Response,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..SWITCHING_PROTOCOLS.len()].copy_from_slice(SWITCHING_PROTOCOLS);
        kawa.storage.fill(SWITCHING_PROTOCOLS.len());
        kawa::h1::parse(&mut kawa, &mut ctx);
        assert!(kawa.is_error(), "the 101 must be refused");
    }

    /// An H2 request reaches this editor too (`pkawa::handle_header`,
    /// `crates/proto/src/protocol/mux/pkawa.rs`) and can never ask for a 101: HTTP/2
    /// has none (RFC 9113 §8.6) and refuses `Upgrade` and `Connection`
    /// (§8.2.2). Its `Version::V20` alone answers `false`, even with both
    /// fields present.
    #[test]
    fn an_h2_request_never_asks_for_an_upgrade() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, _ctx) = parse_request(&mut pool, UPGRADE_REQUEST);
        assert!(requests_upgrade(&kawa), "premise: the H1 request asks");
        if let kawa::StatusLine::Request { version, .. } = &mut kawa.detached.status_line {
            *version = kawa::Version::V20;
        }
        assert!(!requests_upgrade(&kawa), "an H2 request never asks");
    }

    // ── the h2c upgrade is never forwarded ──────────────────────────────

    /// The `Upgrade`, `Connection` and `HTTP2-Settings` lines of a
    /// serialised head, lower-cased, in wire order.
    fn upgrade_lines(wire: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
        let lines = head_lines(wire);
        let named = |name: &str| {
            lines
                .iter()
                .filter(|line| line.starts_with(name))
                .cloned()
                .collect::<Vec<_>>()
        };
        (
            named("upgrade:"),
            named("connection:"),
            named("http2-settings:"),
        )
    }

    /// RFC 9113 §3.1 deprecates the `h2c` upgrade token, and Sōzu never
    /// answers it itself (`HttpListener`, `crates/proto/src/http.rs`). Forwarded, it
    /// let an h2c-capable backend switch the client connection to a raw
    /// tunnel speaking HTTP/2 straight to that backend, past routing, header
    /// edits and the access log (h2c smuggling). The forwarded request
    /// therefore loses the `h2c` protocol from `Upgrade` and every
    /// `HTTP2-Settings` field, whether or not `Connection` nominates them,
    /// and `Connection` loses `http2-settings` and, once no protocol is
    /// left, `upgrade`. Every other protocol and option survives, so the
    /// backend answers an h2c-only offer in HTTP/1.1, as RFC 9110 §7.8 lets
    /// it, and a WebSocket offered beside h2c still upgrades.
    ///
    /// TO SEE THIS RED: drop the `strip_h2c_upgrade` call from
    /// `HttpContext::on_request_headers`; the rows that offer h2c forward
    /// it.
    #[test]
    fn an_h2c_upgrade_is_stripped_from_the_forwarded_request() {
        type Case = (
            &'static str,
            &'static [u8],
            &'static [&'static str],
            &'static [&'static str],
            bool,
        );
        let cases: [Case; 13] = [
            (
                "the h2c upgrade",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c\r\nConnection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                &[],
                &[],
                false,
            ),
            (
                "H2C casing",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: H2C\r\nConnection: upgrade, http2-settings\r\nhttp2-settings: AAMAAABkAAQAAP__\r\n\r\n",
                &[],
                &[],
                false,
            ),
            (
                "OWS and tabs",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: \t h2c \t\r\nConnection: Upgrade ,\tHTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                &[],
                &[],
                false,
            ),
            (
                "another option survives",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c\r\nConnection: keep-alive, Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                &[],
                &["connection: keep-alive"],
                false,
            ),
            (
                "websocket offered beside h2c",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket, h2c\r\nConnection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                &["upgrade: websocket"],
                &["connection: upgrade"],
                true,
            ),
            (
                "two Upgrade lines",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                &["upgrade: websocket"],
                &["connection: upgrade"],
                true,
            ),
            (
                "Upgrade not nominated by Connection",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c\r\nConnection: keep-alive\r\n\r\n",
                &[],
                &["connection: keep-alive"],
                false,
            ),
            (
                "HTTP2-Settings without Upgrade",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                &[],
                &[],
                false,
            ),
            (
                "h2c with a protocol version",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c/1.0\r\nConnection: Upgrade\r\n\r\n",
                &[],
                &[],
                false,
            ),
            (
                "a protocol that only starts with h2c",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2cx\r\nConnection: Upgrade\r\n\r\n",
                &["upgrade: h2cx"],
                &["connection: upgrade"],
                true,
            ),
            (
                "HTTP/1.0",
                b"GET / HTTP/1.0\r\nHost: example.com\r\nUpgrade: h2c\r\nConnection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                &[],
                &[],
                false,
            ),
            (
                "an empty Upgrade line beside h2c",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade:\r\nUpgrade: h2c\r\nConnection: Upgrade\r\n\r\n",
                &[],
                &[],
                false,
            ),
            (
                "an empty Connection line beside http2-settings",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection:\r\nConnection: HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                &[],
                &[],
                false,
            ),
        ];
        for (label, bytes, upgrade, connection, asks) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, ctx) = parse_request(&mut pool, bytes);
            let wire = serialized_request(&mut kawa);
            let (got_upgrade, got_connection, got_settings) = upgrade_lines(&wire);
            assert_eq!(
                got_upgrade, upgrade,
                "{label}: the forwarded Upgrade lines, got {wire:?}"
            );
            assert_eq!(
                got_connection, connection,
                "{label}: the forwarded Connection lines, got {wire:?}"
            );
            assert!(
                got_settings.is_empty(),
                "{label}: HTTP2-Settings is never forwarded, got {wire:?}"
            );
            // An h2c protocol is a whole token of a field value, `h2c` or
            // `h2c/<version>`. Matched as text over the whole head, the check
            // also caught the request id Sōzu adds (`X-Request-Id`,
            // `Sozu-Id`), a random ULID that ends in `H2C` once in 32 768
            // requests.
            let h2c_tokens: Vec<String> = head_lines(&wire)
                .iter()
                .filter_map(|line| line.split_once(':'))
                .flat_map(|(_, value)| value.split(',').map(|token| token.trim().to_owned()))
                .filter(|token| token == "h2c" || token.starts_with("h2c/"))
                .collect();
            assert!(
                h2c_tokens.is_empty(),
                "{label}: no h2c protocol is forwarded, got {h2c_tokens:?} in {wire:?}"
            );
            assert_eq!(
                ctx.upgrade_requested, asks,
                "{label}: whether the forwarded request asks for an upgrade"
            );
        }
    }

    /// `strip_h2c_upgrade` drops the `http2-settings` option on its own,
    /// without `strip_connection_nominated_fields` running first. From
    /// `HttpContext::on_request_headers` that branch never fires, the
    /// nomination strip having dropped the option already; it stays as
    /// defence in depth, and this test calls the function directly on a
    /// request parsed with no callback, so it cannot rot unseen.
    ///
    /// TO SEE THIS RED: make `lists_http2_settings` always false in
    /// `strip_h2c_upgrade`; the option is forwarded and its debug
    /// postcondition fires.
    #[test]
    fn a_connection_http2_settings_option_is_dropped_by_the_h2c_strip_alone() {
        const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\
            Connection: keep-alive, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n";
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Request,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..REQUEST.len()].copy_from_slice(REQUEST);
        kawa.storage.fill(REQUEST.len());
        kawa::h1::parse(&mut kawa, &mut kawa::h1::NoCallbacks);
        assert!(
            !kawa.is_error()
                && lists_field(&kawa, b"connection", |val| {
                    has_connection_option(val, b"http2-settings")
                }),
            "premise: with no callback the option reaches the strip"
        );

        strip_h2c_upgrade(&mut kawa);
        // Read from the blocks, not the wire: with no callback the head was
        // already closed, so the rebuilt line is pushed after its end.
        let buf = kawa.storage.buffer();
        let connection = kawa
            .blocks
            .iter()
            .filter_map(|block| match block {
                kawa::Block::Header(header)
                    if !header.is_elided()
                        && compare_no_case(header.key.data(buf), b"connection") =>
                {
                    Some(String::from_utf8_lossy(header.val.data(buf)).into_owned())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            connection,
            ["keep-alive"],
            "only the http2-settings option goes"
        );
        assert!(
            !lists_field(&kawa, b"http2-settings", |_| true),
            "the HTTP2-Settings field goes too"
        );
    }

    /// The negative space of the strip: a request that offers no h2c and
    /// carries no `HTTP2-Settings` keeps its `Upgrade` and `Connection`
    /// lines byte for byte, in place.
    #[test]
    fn a_websocket_upgrade_is_forwarded_untouched() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_request(&mut pool, UPGRADE_REQUEST);
        let wire = serialized_request(&mut kawa);
        assert!(
            wire.starts_with(
                "GET /chat HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            ),
            "the WebSocket upgrade is forwarded as sent, got {wire:?}"
        );
        assert_eq!(
            upgrade_lines(&wire),
            (
                vec!["upgrade: websocket".to_owned()],
                vec!["connection: upgrade".to_owned()],
                Vec::new()
            ),
            "no line is added, got {wire:?}"
        );
        assert!(ctx.upgrade_requested, "the WebSocket upgrade is requested");
    }

    /// A request with both fields of an upgrade and a body announces the close
    /// to the backend, which keeps it from reading the body as another request
    /// (`HttpContext::record_upgrade_request`). The upgrade is still asked for,
    /// and the client connection is the client's to close.
    ///
    /// A row without the two fields, or without a body, is left as it was: a
    /// proxy in front of Sōzu may well write `Connection: upgrade` in every
    /// request. `Proxy-Connection` is never forwarded, since some servers read
    /// it as `Connection`.
    ///
    /// TO SEE THIS RED, in `HttpContext::record_upgrade_request`, skip the merge,
    /// or ask for it on `requests_upgrade` alone; or keep `Proxy-Connection` in
    /// `HttpContext::on_request_headers`.
    #[test]
    fn an_upgrade_request_with_a_body_announces_the_close() {
        const BODY: &str = "Content-Length: 5\r\n\r\nhello";
        const LAST_CHUNK: &str = "Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        const NO_BODY: &str = "\r\n";
        // (HTTP/1.x, fields, framing and body, `Connection` as forwarded,
        //  asks for an upgrade, announces the close, keeps the client)
        for (minor, fields, body, connection, asks, closes, keeps) in [
            (
                1,
                "Upgrade: a\r\nConnection: Upgrade\r\n",
                BODY,
                "upgrade, close",
                true,
                true,
                true,
            ),
            (
                1,
                "Upgrade: a\r\nConnection: Upgrade\r\n",
                LAST_CHUNK,
                "upgrade, close",
                true,
                true,
                true,
            ),
            (
                1,
                "Connection: keep-alive, X-A\r\nUpgrade: h2c, a\r\nConnection: Upgrade\r\n",
                BODY,
                "upgrade, close",
                true,
                true,
                true,
            ),
            (
                1,
                "Upgrade: a\r\nConnection: close, Upgrade\r\n",
                BODY,
                "upgrade, close",
                true,
                true,
                false,
            ),
            (
                1,
                "Upgrade: ,\r\nConnection: Upgrade\r\n",
                BODY,
                "upgrade, close",
                false,
                true,
                true,
            ),
            (
                0,
                "Upgrade: a\r\nConnection: Upgrade, keep-alive\r\n",
                BODY,
                "upgrade, close",
                false,
                true,
                true,
            ),
            (
                1,
                "Upgrade: a\r\nConnection: Upgrade\r\n",
                NO_BODY,
                "upgrade",
                true,
                false,
                true,
            ),
            (
                1,
                "Upgrade: a\r\nConnection: Upgrade\r\n",
                "Content-Length: 0\r\n\r\n",
                "upgrade",
                true,
                false,
                true,
            ),
            (
                1,
                "Connection: Upgrade\r\n",
                BODY,
                "upgrade",
                false,
                false,
                true,
            ),
            (
                1,
                "Upgrade:\r\nConnection: Upgrade\r\n",
                BODY,
                "upgrade",
                false,
                false,
                true,
            ),
            (
                1,
                "Upgrade: h2c\r\nConnection: Upgrade\r\n",
                BODY,
                "",
                false,
                false,
                true,
            ),
            (1, "Upgrade: a\r\n", BODY, "", false, false, true),
            (
                1,
                "Upgrade: a\r\nProxy-Connection: Upgrade\r\n",
                BODY,
                "",
                false,
                false,
                true,
            ),
        ] {
            let request = format!("POST / HTTP/1.{minor}\r\nHost: example.com\r\n{fields}{body}");
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, mut ctx) = parse_request(&mut pool, request.as_bytes());
            let wire = serialized_request(&mut kawa);
            let expected = match connection {
                "" => Vec::new(),
                options => vec![format!("connection: {options}")],
            };
            assert_eq!(upgrade_lines(&wire).1, expected, "{request:?}: {wire:?}");
            assert_eq!(
                (
                    ctx.upgrade_requested,
                    ctx.upgrade_closes_backend,
                    ctx.keep_alive_frontend
                ),
                (asks, closes, keeps),
                "{request:?}"
            );
            let is_forwarded = |name| head_lines(&wire).iter().any(|line| line.starts_with(name));
            assert!(!is_forwarded("proxy-connection:"), "{request:?}: {wire:?}");
            assert_eq!(
                is_forwarded("upgrade:"),
                !fields.contains("Upgrade: h2c\r\n") && fields.contains("Upgrade:"),
                "{request:?}: {wire:?}"
            );
            ctx.reset(Ulid::generate());
            assert!(!ctx.upgrade_closes_backend, "the next request");
        }
    }

    /// A backend closes behind a request that says `close`, or that is in HTTP/1.0
    /// and does not ask for `keep-alive`, and only should say so in its response
    /// (RFC 9112 §9.3, §9.6): `HttpContext::backend_may_close`. Sōzu writes that
    /// `close` itself when it stops, and behind an upgrade that has a body.
    ///
    /// TO SEE THIS RED, in `HttpContext::record_sent_request`, forget one of the three
    /// reasons; or take the field out of `HttpContext::reset`.
    #[test]
    fn what_lets_a_backend_close_is_known_from_the_request() {
        const UPGRADE: &str = "Upgrade: a\r\nConnection: upgrade\r\n";
        // (HTTP/1.x, a worker that stops, fields, the backend may close)
        for (minor, stops, fields, may_close) in [
            (1, false, "", false),
            (1, false, "Connection: keep-alive\r\n", false),
            (1, false, "Connection: X-Close\r\nClose: close\r\n", false),
            (1, false, UPGRADE, false),
            (1, false, "Connection: close\r\n", true),
            (1, false, "Connection: keep-alive, CLOSE\r\n", true),
            (
                1,
                false,
                "Connection: keep-alive\r\nConnection: Close\r\n",
                true,
            ),
            (1, true, "", true),
            (1, true, "Connection: keep-alive\r\n", true),
            (0, false, "", true),
            (0, false, "Connection: upgrade\r\n", true),
            (0, false, "Connection: Keep-Alive\r\n", false),
            (0, false, "Connection: keep-alive, close\r\n", true),
            (0, true, "Connection: keep-alive\r\n", true),
        ] {
            let request = format!("GET / HTTP/1.{minor}\r\nHost: example.com\r\n{fields}\r\n");
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (_, mut ctx) = if stops {
                parse_closing(&mut pool, kawa::Kind::Request, request.as_bytes())
            } else {
                parse_request(&mut pool, request.as_bytes())
            };
            assert_eq!(ctx.backend_may_close, may_close, "{stops} {request:?}");
            assert!(!ctx.upgrade_closes_backend, "premise: {request:?}");
            ctx.reset(Ulid::generate());
            assert!(!ctx.backend_may_close, "the next request");
        }
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let request = format!(
            "POST / HTTP/1.1\r\nHost: example.com\r\n{UPGRADE}Content-Length: 5\r\n\r\nhello"
        );
        let (_, ctx) = parse_request(&mut pool, request.as_bytes());
        assert!(ctx.upgrade_closes_backend && ctx.backend_may_close);
    }

    /// The credentials of `NTLM` and `Negotiate` authenticate the connection to the
    /// backend (`HttpContext::authenticates_connection`), which is known from the
    /// request alone, before any response. Every line counts, and only those of the
    /// fields that hold credentials.
    ///
    /// TO SEE THIS RED: in `SentFields::read`, keep the answer of the last line, or read
    /// `Authorization` alone; or take the field out of `HttpContext::reset`.
    #[test]
    fn credentials_that_authenticate_a_connection_are_known_from_the_request() {
        for (fields, binds) in [
            ("", false),
            ("Authorization: Basic dXNlcjpwYXNz\r\n", false),
            ("Authorization: Bearer NTLM\r\n", false),
            ("X-Authorization: NTLM abc\r\n", false),
            ("WWW-Authenticate: NTLM\r\n", false),
            ("Authorization: NTLM TlRMTVNTUAABAAAA\r\n", true),
            ("AUTHORIZATION: negotiate YIIJvwYGKwYB==\r\n", true),
            ("Proxy-Authorization: Ntlm TlRMTVNTUAABAAAA\r\n", true),
            (
                "Authorization: NTLM abc\r\nAuthorization: Basic abc\r\n",
                true,
            ),
            (
                "Authorization: Basic abc\r\nProxy-Authorization: Negotiate abc\r\n",
                true,
            ),
            ("Authorization: Digest username=\"NTLM\r\n", true),
        ] {
            let request = format!("GET / HTTP/1.1\r\nHost: example.com\r\n{fields}\r\n");
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (kawa, mut ctx) = parse_request(&mut pool, request.as_bytes());
            assert_eq!(ctx.authenticates_connection, binds, "{request:?}");
            assert_eq!(ctx.makes_connection_private(&kawa), binds, "{request:?}");
            ctx.reset(Ulid::generate());
            assert!(!ctx.authenticates_connection, "the next request");
        }
    }

    /// A response that asks for `NTLM` or `Negotiate`, or that ends their exchange,
    /// ties the connection too, whatever its status and whatever the request said.
    ///
    /// TO SEE THIS RED: in the walk of `HttpContext::on_response_headers`, assign the
    /// flag instead of adding to it, or read `WWW-Authenticate` alone.
    #[test]
    fn a_challenge_that_authenticates_a_connection_is_known_from_the_response() {
        for (status, fields, binds) in [
            ("200 OK", "", false),
            (
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"NTLM, Negotiate\"\r\n",
                false,
            ),
            ("401 Unauthorized", "WWW-Authenticate: NTLM\r\n", true),
            (
                "401 Unauthorized",
                "WWW-Authenticate: Negotiate\r\nWWW-Authenticate: Basic realm=\"a\"\r\n",
                true,
            ),
            (
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"a\", ntlm\r\n",
                true,
            ),
            (
                "407 Proxy Authentication Required",
                "Proxy-Authenticate: negotiate\r\n",
                true,
            ),
            (
                "200 OK",
                "WWW-Authenticate: Negotiate oYG2MIGzoAMK\r\n",
                true,
            ),
            (
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"a\r\n",
                true,
            ),
        ] {
            let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n{fields}\r\n");
            let mut ctx = make_context();
            edited_response(&mut ctx, response.as_bytes());
            assert_eq!(ctx.authenticates_connection, binds, "{response:?}");
        }
        let mut ctx = make_context();
        ctx.authenticates_connection = true;
        edited_response(
            &mut ctx,
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nWWW-Authenticate: Basic realm=\"a\"\r\n\r\n",
        );
        assert!(ctx.authenticates_connection, "the request said so");
    }

    /// Some servers answer a request without its body, and read it as the next request
    /// (CWE-444). A body has no meaning in a GET, a HEAD or a DELETE (RFC 9110 §9.3): the
    /// connection that carried one stays with the client
    /// (`HttpContext::makes_connection_private`).
    ///
    /// TO SEE THIS RED: take a method out of the list. A client in HTTP/2 has its own test,
    /// `the_body_of_a_get_in_http2_makes_its_connection_private`
    /// (`crates/proto/src/protocol/mux/pkawa.rs`).
    #[test]
    fn a_body_that_a_server_may_ignore_makes_its_connection_private() {
        const BODY: &str = "Content-Length: 5\r\n\r\nhello";
        const CHUNKED: &str = "Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        const EMPTY: &str = "Content-Length: 0\r\n\r\n";
        for (method, body, is_private) in [
            ("GET", BODY, true),
            ("HEAD", BODY, true),
            ("DELETE", BODY, true),
            ("GET", CHUNKED, true),
            ("GET", EMPTY, false),
            ("DELETE", "\r\n", false),
            ("POST", BODY, false),
            ("PUT", CHUNKED, false),
        ] {
            let request = format!("{method} / HTTP/1.1\r\nHost: example.com\r\n{body}");
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (kawa, ctx) = parse_request(&mut pool, request.as_bytes());
            assert_eq!(
                ctx.makes_connection_private(&kawa),
                is_private,
                "{request:?}"
            );
            assert!(!ctx.authenticates_connection, "{request:?}");
        }
    }

    /// What `HttpContext::record_sent_request` adds to a request costs no allocation, and
    /// one walk over its fields: every walk asks the storage of the request for its
    /// bytes, and this one counts them. The assertions of a debug build walk too. One
    /// that is added goes in the count here, and nothing else does.
    ///
    /// TO SEE THIS RED: call `has_upgrade_fields` or `says_close` out of an assertion.
    #[test]
    fn the_connection_facts_of_a_request_cost_one_walk_and_no_allocation() {
        struct Counted {
            bytes: Vec<u8>,
            readings: Cell<usize>,
        }
        impl kawa::AsBuffer for Counted {
            fn as_buffer(&self) -> &[u8] {
                self.readings.set(self.readings.get() + 1);
                &self.bytes
            }
            fn as_mut_buffer(&mut self) -> &mut [u8] {
                &mut self.bytes
            }
        }

        const HEAD: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\n\
            Accept: */*\r\nAuthorization: Digest username=\"a\", realm=\"b\"\r\nX-A: b\r\n\r\n";
        // `requests_upgrade` and `has_upgrade_fields` in `record_upgrade_request`,
        // `says_close` and `lists_field` in `record_sent_request`.
        const WALKS_OF_ASSERTIONS: usize = if cfg!(debug_assertions) { 4 } else { 0 };

        let mut kawa = kawa::Kawa::new(
            kawa::Kind::Request,
            kawa::Buffer::new(Counted {
                bytes: vec![0; 4096],
                readings: Cell::new(0),
            }),
        );
        kawa.storage.space()[..HEAD.len()].copy_from_slice(HEAD);
        kawa.storage.fill(HEAD.len());
        kawa::h1::parse(&mut kawa, &mut kawa::h1::NoCallbacks);
        assert!(!kawa.is_error() && kawa.blocks.len() >= 4, "premise");

        let mut ctx = make_context();
        kawa.storage.buffer.readings.set(0);
        let before = crate::test_allocations::allocations();
        ctx.record_sent_request(&mut kawa);
        let allocated = crate::test_allocations::allocations() - before;
        assert_eq!(allocated, 0);
        assert_eq!(
            kawa.storage.buffer.readings.get(),
            1 + WALKS_OF_ASSERTIONS,
            "a request is walked once"
        );
        assert!(!ctx.backend_may_close && !ctx.authenticates_connection);
    }

    /// One reading of the lines tells what each function of kawa that walks them tells.
    ///
    /// TO SEE THIS RED: in `SentFields::read`, take an empty `Upgrade` for one, or read
    /// one line of `Connection` alone.
    #[test]
    fn one_walk_reads_the_upgrade_as_kawa_does() {
        for fields in [
            "",
            "Upgrade: a\r\n",
            "Connection: upgrade\r\n",
            "Upgrade: a\r\nConnection: UPGRADE\r\n",
            "Upgrade:\r\nConnection: upgrade\r\n",
            "Upgrade: ,\r\nConnection: upgrade\r\n",
            "Connection: upgrade\r\nUpgrade: a\r\nConnection: keep-alive\r\n",
        ] {
            let request = format!("GET / HTTP/1.1\r\nHost: example.com\r\n{fields}\r\n");
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let kawa = parse_message(&mut pool, kawa::Kind::Request, request.as_bytes());
            let read = SentFields::read(kawa.header_lines());
            assert_eq!(
                read.has_upgrade && read.lists_upgrade,
                has_upgrade_fields(&kawa),
                "{request:?}"
            );
            assert_eq!(read.lists_close, says_close(&kawa), "{request:?}");
        }
    }

    /// A shutting-down Sōzu announces only the close on an h2c upgrade
    /// request: both strips run before the shutdown merge, so
    /// `http2-settings` does not survive as an option nominating a field
    /// that is no longer there.
    ///
    /// TO SEE THIS RED: drop both the `strip_h2c_upgrade` and the
    /// `strip_connection_nominated_fields` calls from
    /// `HttpContext::on_request_headers`; the merge keeps `HTTP2-Settings`.
    #[test]
    fn a_shutting_down_h2c_request_announces_only_the_close() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_closing(
            &mut pool,
            kawa::Kind::Request,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c\r\nConnection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
        );
        let wire = serialized_request(&mut kawa);
        assert_eq!(
            upgrade_lines(&wire),
            (Vec::new(), vec!["connection: close".to_owned()], Vec::new()),
            "only the close is announced, got {wire:?}"
        );
        assert!(!ctx.upgrade_requested, "nothing is asked");
    }

    /// The shutdown merge elides every `Upgrade` line, an empty one too.
    #[test]
    fn a_shutting_down_request_with_an_empty_upgrade_line_announces_only_the_close() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (mut kawa, ctx) = parse_closing(
            &mut pool,
            kawa::Kind::Request,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade:\r\nConnection: Upgrade\r\n\r\n",
        );
        let wire = serialized_request(&mut kawa);
        assert_eq!(
            upgrade_lines(&wire),
            (Vec::new(), vec!["connection: close".to_owned()], Vec::new()),
            "only the close is announced, got {wire:?}"
        );
        assert!(!ctx.upgrade_requested, "nothing is asked");
    }

    /// `requests_upgrade` holds on its own, without the strip: an `Upgrade`
    /// that offers only h2c asks for nothing, so a backend 101 is refused
    /// even when an operator request-header edit puts `Upgrade: h2c` back
    /// after the strip (`apply_request_rewrites_and_headers`,
    /// `crates/proto/src/protocol/mux/router.rs`, reads it again). The predicate is a
    /// denylist of h2c, not an allowlist: any other protocol still asks,
    /// including one listed beside h2c. That last row asks, so a backend
    /// that switches to h2c on an operator edit offering h2c beside another
    /// protocol is refused by the response side instead: a 101 naming h2c
    /// (`a_101_naming_h2c_is_refused_even_to_an_upgrade_request`).
    ///
    /// TO SEE THIS RED: let `requests_upgrade` accept any non-empty
    /// `Upgrade` again; the h2c-only rows ask.
    #[test]
    fn an_upgrade_offering_only_h2c_asks_for_nothing() {
        let cases: [(&str, &'static [u8], bool); 6] = [
            ("h2c", b"h2c", false),
            ("H2C with an empty element", b"H2C , ", false),
            ("h2c with a protocol version", b"h2c/1.0", false),
            ("websocket", b"websocket", true),
            ("a protocol that only starts with h2c", b"h2cx", true),
            ("websocket beside h2c", b"websocket, h2c", true),
        ];
        for (label, upgrade, asks) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (mut kawa, _ctx) = parse_request(
                &mut pool,
                b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\n\r\n",
            );
            assert!(!requests_upgrade(&kawa), "{label}: premise");
            kawa.push_block(kawa::Block::Header(kawa::Pair {
                key: kawa::Store::Static(b"Upgrade"),
                val: kawa::Store::Static(upgrade),
            }));
            assert_eq!(
                requests_upgrade(&kawa),
                asks,
                "{label}: whether `Upgrade: {}` asks for an upgrade",
                String::from_utf8_lossy(upgrade)
            );
        }
    }

    /// A 101 whose `Upgrade` lists h2c can only answer an h2c offer, and
    /// Sōzu never forwards one (`strip_h2c_upgrade`), so such a 101 is
    /// unsolicited by construction and refused even when the request does
    /// ask for an upgrade. `is_h2c_protocol` matches whole list elements,
    /// so a client's lenient spelling of h2c (`"h2c"`, `h2c;q=1`,
    /// `websocket h2c`) survives the strip and makes `requests_upgrade`
    /// answer `true`, and an operator edit can offer h2c beside another
    /// protocol: a lenient backend that switches to h2c would then have
    /// been tunnelled.
    ///
    /// TO SEE THIS RED: drop the h2c clause of the unsolicited-101 check of
    /// `HttpContext::on_response_headers`; every row parses clean.
    #[test]
    fn a_101_naming_h2c_is_refused_even_to_an_upgrade_request() {
        const H2C_101: &[u8] =
            b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n";
        let cases: [(&str, &[u8], &[u8]); 8] = [
            (
                "a quoted h2c offer",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: \"h2c\"\r\nConnection: Upgrade\r\n\r\n",
                H2C_101,
            ),
            (
                "an h2c offer with a parameter",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c;q=1\r\nConnection: Upgrade\r\n\r\n",
                H2C_101,
            ),
            (
                "a space-separated offer",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket h2c\r\nConnection: Upgrade\r\n\r\n",
                H2C_101,
            ),
            ("a WebSocket offer answered h2c", UPGRADE_REQUEST, H2C_101),
            (
                "an upper-case h2c answer",
                UPGRADE_REQUEST,
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: H2C\r\n\r\n",
            ),
            (
                "a versioned h2c answer",
                UPGRADE_REQUEST,
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: h2c/1.0\r\n\r\n",
            ),
            (
                "h2c listed beside websocket",
                UPGRADE_REQUEST,
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket, h2c\r\n\r\n",
            ),
            (
                "h2c on a second Upgrade line",
                UPGRADE_REQUEST,
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nUpgrade: h2c\r\n\r\n",
            ),
        ];
        for (label, request, response) in cases {
            let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
            let (asked, kawa, ctx) = answer(&mut pool, request, response);
            assert!(asked, "{label}: premise — the request asks for an upgrade");
            assert!(
                kawa.is_error(),
                "{label}: a 101 naming h2c must fail the response, got {:?}",
                kawa.parsing_phase
            );
            assert_ne!(
                ctx.status,
                Some(101),
                "{label}: the refused 101 must not reach the access log"
            );
        }
    }

    /// The negative space of the h2c clause: it reads whole elements of
    /// the response's `Upgrade`, so a 101 that names another protocol the
    /// request offered still answers it: the clause refuses a 101 that
    /// lists h2c, not every 101 to a request whose offer mentions it. A 101
    /// with no `Upgrade`, or echoing a lenient spelling of h2c that is not a
    /// token (`"h2c"`, `h2c;q=1`), names nothing the request offered and is
    /// refused (`a_101_switching_to_no_offered_protocol_is_refused`).
    #[test]
    fn a_101_not_naming_h2c_still_answers_an_upgrade_request() {
        let cases: [(&str, &[u8], &[u8]); 2] = [
            ("a WebSocket 101", UPGRADE_REQUEST, SWITCHING_PROTOCOLS),
            (
                "a protocol that only starts with h2c",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2cx\r\nConnection: Upgrade\r\n\r\n",
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: h2cx\r\n\r\n",
            ),
        ];
        for (label, request, response) in cases {
            let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
            let (asked, kawa, ctx) = answer(&mut pool, request, response);
            assert!(asked, "{label}: premise — the request asks for an upgrade");
            assert!(
                !kawa.is_error(),
                "{label}: the 101 must parse, got {:?}",
                kawa.parsing_phase
            );
            assert_eq!(ctx.status, Some(101), "{label}: the 101 is recorded");
        }
    }

    // ── a 101 switches only to a protocol the request offered ──────────

    /// A 101 head carrying `fields` (each line ending in CRLF).
    fn switching_protocols(fields: &str) -> Vec<u8> {
        format!("HTTP/1.1 101 Switching Protocols\r\n{fields}\r\n").into_bytes()
    }

    /// A WebSocket-style upgrade request whose `Upgrade` lines are
    /// `upgrade` (each line ending in CRLF).
    fn upgrade_request(upgrade: &str) -> Vec<u8> {
        format!("GET /chat HTTP/1.1\r\nHost: example.com\r\n{upgrade}Connection: Upgrade\r\n\r\n")
            .into_bytes()
    }

    /// RFC 9110 §7.8: a server that sends 101 sends an `Upgrade` field
    /// naming the protocol(s) it switches to, and must not switch to one
    /// the client did not indicate. A 101 to a request that asked must
    /// therefore name at least one protocol, and only protocols the
    /// forwarded request offered (`HttpContext::upgrade_offer`). Any other
    /// switches to nothing the client asked for: a backend that merely
    /// answers a client-chosen status keeps speaking HTTP/1.1, and the
    /// tunnel would carry the client's next requests to it unrouted, past
    /// `required_auth`. It fails the parse, as the unsolicited 101 does, and
    /// its status is never recorded.
    ///
    /// An element of the 101's `Upgrade` must also have the RFC 9110 §7.8
    /// form, `protocol-name ["/" protocol-version]` with both parts tokens
    /// (§5.6.2): a 101 echoing a lenient spelling the request offered
    /// (`"h2c"`, `h2c;q=1`, `websocket h2c`) names nothing Sōzu can tell
    /// apart from h2c, so it is refused like an unoffered protocol, while the
    /// offer itself is still forwarded as the client wrote it. RFC 2817's own
    /// example, a 101 naming `TLS/1.0, HTTP/1.1` to a `TLS/1.0` offer, names
    /// a protocol that was not offered. A protocol offered past the
    /// `MAX_UPGRADE_OFFER_NAMES` distinct names a request records is not
    /// recorded, so a 101 naming it is refused too.
    ///
    /// Every row is judged before the test fails, so one run lists each row
    /// that went wrong.
    ///
    /// TO SEE THIS RED: drop the offered-protocol clause of the 101 check of
    /// `HttpContext::on_response_headers`; every row parses clean.
    #[test]
    fn a_101_switching_to_no_offered_protocol_is_refused() {
        let websocket = upgrade_request("Upgrade: websocket\r\n");
        let quoted_h2c = upgrade_request("Upgrade: \"h2c\"\r\n");
        let past_the_bound =
            upgrade_request("Upgrade: p1, p2, p3, p4, p5, p6, p7, p8, websocket\r\n");
        let cases: [(&str, &[u8], &str); 22] = [
            ("a bare 101", &websocket, ""),
            (
                "Connection: Upgrade alone",
                &websocket,
                "Connection: Upgrade\r\n",
            ),
            (
                "an empty Upgrade",
                &websocket,
                "Upgrade: \r\nConnection: Upgrade\r\n",
            ),
            (
                "an Upgrade of empty elements",
                &websocket,
                "Upgrade: , ,\r\nConnection: Upgrade\r\n",
            ),
            (
                "another protocol",
                &websocket,
                "Upgrade: bar\r\nConnection: Upgrade\r\n",
            ),
            (
                "an offered protocol listed beside another",
                &websocket,
                "Upgrade: websocket, bar\r\nConnection: Upgrade\r\n",
            ),
            (
                "another protocol on a second Upgrade line",
                &websocket,
                "Upgrade: websocket\r\nUpgrade: bar\r\nConnection: Upgrade\r\n",
            ),
            (
                "a protocol that only starts with the offered one",
                &websocket,
                "Upgrade: websocketx\r\nConnection: Upgrade\r\n",
            ),
            (
                "a version with no protocol name",
                &websocket,
                "Upgrade: /13\r\nConnection: Upgrade\r\n",
            ),
            (
                "a quoted h2c answering a WebSocket offer",
                &websocket,
                "Upgrade: \"h2c\"\r\nConnection: Upgrade\r\n",
            ),
            ("a bare 101 to a quoted h2c offer", &quoted_h2c, ""),
            (
                "WebSocket answering a quoted h2c offer",
                &quoted_h2c,
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
            (
                "a 101 echoing a quoted h2c offer",
                &quoted_h2c,
                "Upgrade: \"h2c\"\r\nConnection: Upgrade\r\n",
            ),
            (
                "a 101 echoing an h2c offer carrying a parameter",
                &upgrade_request("Upgrade: h2c;q=1\r\n"),
                "Upgrade: h2c;q=1\r\nConnection: Upgrade\r\n",
            ),
            (
                "a 101 echoing a space-separated offer",
                &upgrade_request("Upgrade: websocket h2c\r\n"),
                "Upgrade: websocket h2c\r\nConnection: Upgrade\r\n",
            ),
            (
                "a 101 echoing a quoted offer of the offered protocol",
                &upgrade_request("Upgrade: \"websocket\"\r\n"),
                "Upgrade: \"websocket\"\r\nConnection: Upgrade\r\n",
            ),
            (
                "an offered protocol carrying a parameter",
                &websocket,
                "Upgrade: websocket;q=1\r\nConnection: Upgrade\r\n",
            ),
            (
                "an empty version",
                &websocket,
                "Upgrade: websocket/\r\nConnection: Upgrade\r\n",
            ),
            (
                "a version that is not a token",
                &websocket,
                "Upgrade: websocket/\"13\"\r\nConnection: Upgrade\r\n",
            ),
            (
                "two versions",
                &websocket,
                "Upgrade: websocket/13/8\r\nConnection: Upgrade\r\n",
            ),
            (
                "RFC 2817: TLS then HTTP/1.1 to a TLS offer",
                &upgrade_request("Upgrade: TLS/1.0\r\n"),
                "Upgrade: TLS/1.0, HTTP/1.1\r\nConnection: Upgrade\r\n",
            ),
            (
                "a protocol offered past the recorded bound",
                &past_the_bound,
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
        ];
        let mut failures = Vec::new();
        for (label, request, fields) in cases {
            let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
            let (asked, kawa, ctx) = answer(&mut pool, request, &switching_protocols(fields));
            assert!(asked, "{label}: premise — the request asks for an upgrade");
            if !kawa.is_error()
                || !format!("{:?}", kawa.parsing_phase).contains("the request did not offer")
                || ctx.status == Some(101)
            {
                failures.push(format!(
                    "{label}: must fail the response through the offered-protocol clause \
                     and record no 101, got {:?}, status {:?}",
                    kawa.parsing_phase, ctx.status
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "a 101 switching to no offered protocol was let through:\n{}",
            failures.join("\n")
        );
    }

    /// The positive space of the same rule: a 101 naming protocols the
    /// request offered is forwarded. Protocols are compared by name, the
    /// part before any `/version` (`upgrade_protocol_name`), without case,
    /// across comma lists and several lines on either side, so a WebSocket
    /// server answering `websocket` to a browser's `WebSocket` offer, or a
    /// 101 naming one protocol of a multi-protocol offer, still switches.
    /// A WebSocket offered beside an h2c that Sōzu strips is offered alone.
    /// The `MAX_UPGRADE_OFFER_NAMES` bound counts distinct names, so a
    /// protocol offered eighth is still recorded, and an offer that repeats
    /// a name spends one place on it.
    ///
    /// TO SEE THIS RED: compare whole elements, case-sensitively, in
    /// `switches_only_to_offered_protocols`.
    #[test]
    fn a_101_switching_to_an_offered_protocol_is_forwarded() {
        let cases: [(&str, Vec<u8>, &str); 13] = [
            (
                "the offered protocol",
                upgrade_request("Upgrade: websocket\r\n"),
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
            (
                "a WebSocket offer answered websocket",
                upgrade_request("Upgrade: WebSocket\r\n"),
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
            (
                "an upper-case answer",
                upgrade_request("Upgrade: websocket\r\n"),
                "Upgrade: WEBSOCKET\r\nConnection: Upgrade\r\n",
            ),
            (
                "a version on the answer",
                upgrade_request("Upgrade: websocket\r\n"),
                "Upgrade: websocket/13\r\nConnection: Upgrade\r\n",
            ),
            (
                "a version on the offer",
                upgrade_request("Upgrade: websocket/13\r\n"),
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
            (
                "one protocol of a multi-protocol offer",
                upgrade_request("Upgrade: websocket, chat\r\n"),
                "Upgrade: chat\r\nConnection: Upgrade\r\n",
            ),
            (
                "both offered protocols, in another order",
                upgrade_request("Upgrade: websocket, chat\r\n"),
                "Upgrade: chat, websocket\r\nConnection: Upgrade\r\n",
            ),
            (
                "an offer over two Upgrade lines",
                upgrade_request("Upgrade: chat\r\nUpgrade: websocket\r\n"),
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
            (
                "an answer over two Upgrade lines, with empty elements",
                upgrade_request("Upgrade: websocket, chat\r\n"),
                "Upgrade: , websocket ,\r\nUpgrade: chat\r\nConnection: Upgrade\r\n",
            ),
            (
                "WebSocket offered beside a stripped h2c",
                upgrade_request("Upgrade: h2c, websocket\r\n"),
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
            (
                "a versioned protocol answered with its version",
                upgrade_request("Upgrade: SPDY/3.1\r\n"),
                "Upgrade: SPDY/3.1\r\nConnection: Upgrade\r\n",
            ),
            (
                "the eighth distinct protocol offered",
                upgrade_request("Upgrade: p1, p2, p3, p4, p5, p6, p7, websocket\r\n"),
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
            (
                "an offer repeating a name counts it once",
                upgrade_request("Upgrade: p1, P1, p1/2, p2, p3, p4, p5, p6, p7, websocket\r\n"),
                "Upgrade: websocket\r\nConnection: Upgrade\r\n",
            ),
        ];
        for (label, request, fields) in cases {
            let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
            let (asked, kawa, ctx) = answer(&mut pool, &request, &switching_protocols(fields));
            assert!(asked, "{label}: premise — the request asks for an upgrade");
            assert!(
                !kawa.is_error(),
                "{label}: the 101 must parse, got {:?}",
                kawa.parsing_phase
            );
            assert_eq!(ctx.status, Some(101), "{label}: the 101 is recorded");
        }
    }

    /// The offer a 101 is judged against is the forwarded one, recorded
    /// only for a request that asks for an upgrade: any other request
    /// leaves it empty and unallocated. What is recorded is the distinct
    /// protocol names a 101 could name, at most `MAX_UPGRADE_OFFER_NAMES`
    /// of them in offer order: a name is kept once whatever its case or
    /// version, and a protocol Sōzu strips (h2c) or a name that is not a
    /// token (`"h2c"`) is not recorded, though the request still asks.
    ///
    /// Every row is judged before the test fails, so one run lists each row
    /// that went wrong.
    ///
    /// TO SEE THIS RED: fill `HttpContext::upgrade_offer` in
    /// `HttpContext::record_upgrade_request` whether or not the request asks,
    /// or drop its bound.
    #[test]
    fn only_an_upgrade_request_records_the_protocols_it_offers() {
        let past_the_bound =
            upgrade_request("Upgrade: p1, p2, p3, p4, p5, p6, p7, p8, p9, p10\r\n");
        let cases: [(&str, &[u8], bool, &[&str]); 8] = [
            (
                "a plain GET",
                b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
                false,
                &[],
            ),
            (
                "Upgrade not nominated by Connection",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\n\r\n",
                false,
                &[],
            ),
            (
                "an h2c offer, stripped",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c\r\nConnection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                false,
                &[],
            ),
            ("a WebSocket offer", UPGRADE_REQUEST, true, &["websocket"]),
            (
                "WebSocket and chat beside h2c, on two lines",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket, h2c\r\nUpgrade: chat/2\r\nConnection: Upgrade\r\n\r\n",
                true,
                &["websocket", "chat"],
            ),
            (
                "a quoted h2c offer asks but names no token",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: \"h2c\"\r\nConnection: Upgrade\r\n\r\n",
                true,
                &[],
            ),
            (
                "a name repeated in another case or version is recorded once",
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket, WebSocket\r\nUpgrade: websocket/13\r\nConnection: Upgrade\r\n\r\n",
                true,
                &["websocket"],
            ),
            (
                "ten distinct names record the first eight",
                &past_the_bound,
                true,
                &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8"],
            ),
        ];
        let mut failures = Vec::new();
        for (label, request, asks, offered) in cases {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let (_kawa, ctx) = parse_request(&mut pool, request);
            let recorded: Vec<String> = list_elements(&ctx.upgrade_offer)
                .map(|element| String::from_utf8_lossy(element).into_owned())
                .collect();
            if recorded != offered {
                failures.push(format!(
                    "{label}: recorded {recorded:?}, expected {offered:?}"
                ));
            }
            if ctx.upgrade_requested != asks {
                failures.push(format!(
                    "{label}: asks for an upgrade is {}, expected {asks}",
                    ctx.upgrade_requested
                ));
            }
            if !asks && ctx.upgrade_offer.capacity() != 0 {
                failures.push(format!(
                    "{label}: a request that asks for no upgrade allocated {} bytes for an offer",
                    ctx.upgrade_offer.capacity()
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "the recorded upgrade offer is wrong:\n{}",
            failures.join("\n")
        );
    }

    // ── chunked request trailers: elision and field bound ──────────────

    /// Filter the trailer fields of `kawa` appended after `first_new_block`
    /// with a fresh context, and return how many spoof vectors were elided.
    fn elide_spoof_vectors(kawa: &mut GenericHttpStream, first_new_block: usize) -> usize {
        make_context()
            .filter_request_trailers(kawa, first_new_block)
            .spoof_vectors
    }

    /// Head and body of a chunked request, up to and including the
    /// last-chunk line, so a test can send its trailer section separately.
    const CHUNKED_HEAD: &[u8] = b"POST /upload HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nHello\r\n0\r\n";

    /// A trailer section carrying every spoof-vector name, in mixed case,
    /// with the forged value `6.6.6.6`, plus one legitimate field.
    const SPOOF_TRAILERS: &[u8] = b"X-Forwarded-For: 6.6.6.6\r\nforwarded: for=6.6.6.6\r\nX-REAL-IP: 6.6.6.6\r\nX-Request-Id: 6.6.6.6\r\nX-Forwarded-Proto: 6.6.6.6\r\nx-forwarded-port: 6.6.6.6\r\nX-Forwarded-Host: 6.6.6.6\r\nGrpc-Status: 0\r\n\r\n";

    /// RFC 9110 §6.5.1, sozu-proxy/sozu#1689: an H1 chunked request cannot
    /// carry `X-Forwarded-For`, `Forwarded`, `X-Real-IP` or the rest of
    /// `TRAILER_SPOOF_VECTOR_HEADERS` in its trailer section, whatever the
    /// case of the name, while a legitimate trailer and the chunk framing
    /// survive: last-chunk, the surviving field, then the empty line.
    ///
    /// TO SEE THIS RED: make `HttpContext::filter_request_trailers` return
    /// before its walk.
    #[test]
    fn a_chunked_request_trailer_section_loses_its_spoof_vector_fields() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let bytes = [CHUNKED_HEAD, SPOOF_TRAILERS].concat();
        let mut kawa = parse_message(&mut pool, kawa::Kind::Request, &bytes);
        assert!(kawa.is_terminated(), "the trailer section ends the request");

        assert_eq!(
            elide_spoof_vectors(&mut kawa, 0),
            TRAILER_SPOOF_VECTOR_HEADERS.len(),
            "every spoof-vector trailer field is elided once"
        );
        assert_eq!(
            elide_spoof_vectors(&mut kawa, 0),
            0,
            "a second walk finds nothing left to elide"
        );
        let wire = serialized_request(&mut kawa);
        assert!(
            !wire.contains("6.6.6.6"),
            "no spoofed trailer may reach the backend, got {wire:?}"
        );
        assert!(
            wire.ends_with("\r\n\r\n5\r\nHello\r\n0\r\nGrpc-Status: 0\r\n\r\n"),
            "the legitimate trailer and the chunk framing survive, got {wire:?}"
        );
    }

    /// The trailer section may arrive after the last-chunk line was already
    /// forwarded, so the `end_body` marker is no longer in the block queue
    /// when the trailer fields are parsed. They must still be elided, and a
    /// request whose every trailer field is dropped still ends with the
    /// empty line that closes its (now empty) trailer section.
    #[test]
    fn a_trailer_section_parsed_after_the_last_chunk_was_forwarded_is_filtered() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = parse_message(&mut pool, kawa::Kind::Request, CHUNKED_HEAD);
        assert_eq!(kawa.parsing_phase, kawa::ParsingPhase::Trailers);
        assert_eq!(elide_spoof_vectors(&mut kawa, 0), 0);
        let head = serialized_request(&mut kawa);
        assert!(
            kawa.blocks.is_empty(),
            "the last-chunk marker was forwarded"
        );

        const ONLY_SPOOF: &[u8] = b"X-Forwarded-For: 6.6.6.6\r\nForwarded: for=6.6.6.6\r\n\r\n";
        kawa.storage.space()[..ONLY_SPOOF.len()].copy_from_slice(ONLY_SPOOF);
        kawa.storage.fill(ONLY_SPOOF.len());
        let before = kawa.blocks.len();
        kawa::h1::parse(&mut kawa, &mut make_context());
        assert!(kawa.is_terminated(), "the trailer section ends the request");
        assert_eq!(elide_spoof_vectors(&mut kawa, before), 2);
        let wire = serialized_request(&mut kawa);
        assert!(
            wire.starts_with(&head) && !wire.contains("6.6.6.6"),
            "no spoofed trailer may reach the backend, got {wire:?}"
        );
        assert!(
            wire.ends_with("0\r\n\r\n"),
            "the empty trailer section is still closed, got {wire:?}"
        );
    }

    /// The elision is confined to a chunked request's trailer section: the
    /// header block of a request, chunked or not, and a response trailer
    /// are left to their own paths, and the walk returns before touching a
    /// block.
    #[test]
    fn trailer_elision_leaves_headers_and_responses_alone() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let cases: [(kawa::Kind, &[u8]); 3] = [
            (
                kawa::Kind::Request,
                b"POST / HTTP/1.1\r\nHost: example.com\r\nX-Request-Id: keep\r\nContent-Length: 2\r\n\r\nok",
            ),
            (
                kawa::Kind::Request,
                b"POST / HTTP/1.1\r\nHost: example.com\r\nX-Request-Id: keep\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n",
            ),
            (
                kawa::Kind::Response,
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-Request-Id: keep\r\n\r\n",
            ),
        ];
        for (kind, bytes) in cases {
            let mut kawa = parse_message(&mut pool, kind, bytes);
            assert_eq!(
                elide_spoof_vectors(&mut kawa, 0),
                0,
                "{kind:?} {:?}: nothing to elide",
                kawa.parsing_phase
            );
            let wire = serialized_request(&mut kawa);
            assert!(
                wire.contains("X-Request-Id: keep\r\n"),
                "{kind:?}: the field survives, got {wire:?}"
            );
        }
    }

    /// Append `bytes` to `kawa`, parse them, and filter the trailer fields
    /// that parse appended with `context`, as `ConnectionH1::handle_read` does.
    fn feed_and_filter(
        context: &mut HttpContext,
        kawa: &mut GenericHttpStream,
        bytes: &[u8],
    ) -> TrailerFilterOutcome {
        kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
        kawa.storage.fill(bytes.len());
        let before = kawa.blocks.len();
        kawa::h1::parse(kawa, &mut make_context());
        context.filter_request_trailers(kawa, before)
    }

    /// [`feed_and_filter`] with a fresh context, returning how many spoof
    /// vectors were elided.
    fn feed_and_elide(kawa: &mut GenericHttpStream, bytes: &[u8]) -> usize {
        feed_and_filter(&mut make_context(), kawa, bytes).spoof_vectors
    }

    /// The trailer section itself may be split across reads, and the first
    /// part forwarded before the second arrives: `X-Forwarded-For` comes in
    /// one segment and is drained towards the backend, `Forwarded` in the
    /// next. Both must be elided, and the legitimate field and the closing
    /// empty line of the section survive.
    ///
    /// TO SEE THIS RED: make `HttpContext::filter_request_trailers` return
    /// before its walk.
    #[test]
    fn a_trailer_section_split_across_reads_is_filtered_in_each_part() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = parse_message(&mut pool, kawa::Kind::Request, CHUNKED_HEAD);
        assert_eq!(kawa.parsing_phase, kawa::ParsingPhase::Trailers);

        assert_eq!(
            feed_and_elide(&mut kawa, b"X-Forwarded-For: 6.6.6.6\r\n"),
            1,
            "the first trailer part is filtered on its own"
        );
        assert_eq!(kawa.parsing_phase, kawa::ParsingPhase::Trailers);
        let first = serialized_request(&mut kawa);
        assert!(kawa.blocks.is_empty(), "the first part was forwarded");

        assert_eq!(
            feed_and_elide(
                &mut kawa,
                b"Forwarded: for=6.6.6.6\r\nGrpc-Status: 0\r\n\r\n"
            ),
            1,
            "the second trailer part is filtered on its own"
        );
        assert!(kawa.is_terminated(), "the trailer section ends the request");
        let wire = serialized_request(&mut kawa);
        assert!(
            wire.starts_with(&first) && !wire.contains("6.6.6.6"),
            "no spoofed trailer may reach the backend, got {wire:?}"
        );
        assert!(
            wire.ends_with("0\r\nGrpc-Status: 0\r\n\r\n"),
            "the legitimate trailer and the closing empty line survive, got {wire:?}"
        );
    }

    /// Each call walks only the blocks the last parse appended, so a client
    /// trickling one trailer line per segment while the backend is not
    /// writable costs a linear walk in total, not a quadratic one. A field
    /// queued before the parse is left for the call that followed the parse
    /// which queued it: here it was deliberately never filtered, and the
    /// bounded walk must not reach it.
    ///
    /// TO SEE THIS RED: ignore `first_new_block` in
    /// `HttpContext::filter_request_trailers` and walk the whole queue
    /// (`range_mut(0..)`); the call then also elides the older field.
    #[test]
    fn a_trailer_walk_stops_at_the_blocks_queued_before_the_parse() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let head = [CHUNKED_HEAD, b"X-Forwarded-For: 6.6.6.6\r\n"].concat();
        let mut kawa = parse_message(&mut pool, kawa::Kind::Request, &head);
        assert_eq!(kawa.parsing_phase, kawa::ParsingPhase::Trailers);
        let queued = kawa.blocks.len();

        // Trickle the rest of the section one line per read, never
        // draining: each call must see exactly the one new field.
        for line in [
            &b"Forwarded: for=6.6.6.6\r\n"[..],
            b"X-Real-IP: 6.6.6.6\r\n",
            b"Grpc-Status: 0\r\n",
        ] {
            let spoofed = usize::from(!line.starts_with(b"Grpc"));
            assert_eq!(
                feed_and_elide(&mut kawa, line),
                spoofed,
                "only the field this read appended is examined"
            );
        }
        assert_eq!(feed_and_elide(&mut kawa, b"\r\n"), 0);
        assert!(kawa.is_terminated(), "the trailer section ends the request");

        let buf = kawa.storage.buffer();
        let older = kawa
            .blocks
            .range(..queued)
            .filter_map(|block| match block {
                kawa::Block::Header(pair) if !pair.is_elided() => Some(pair.key.data(buf)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            older
                .iter()
                .any(|key| key.eq_ignore_ascii_case(b"X-Forwarded-For")),
            "a block queued before the parse is outside the walk, got {older:?}"
        );
    }

    /// A trailer section carrying one field of each RFC 9110 §6.5.1
    /// category in mixed case, with the forged value `6.6.6.6`, plus two
    /// legitimate fields that must survive.
    const FORBIDDEN_TRAILERS: &[u8] = b"Content-Length: 6666\r\nTRANSFER-ENCODING: 6.6.6.6\r\nHost: 6.6.6.6\r\nExpect: 6.6.6.6\r\nIf-Match: 6.6.6.6\r\nauthorization: 6.6.6.6\r\nCookie: 6.6.6.6\r\nContent-Type: 6.6.6.6\r\nTrailer: 6.6.6.6\r\nConnection: 6.6.6.6\r\nGrpc-Status: 0\r\nX-Checksum: abc\r\n\r\n";

    /// RFC 9110 §6.5.1, sozu-proxy/sozu#1701: an H1 chunked request cannot
    /// carry a framing, routing, request-modifier, authentication, content
    /// processing or connection-specific field in its trailer section,
    /// whatever the case of the name; legitimate trailers and the chunk
    /// framing survive.
    ///
    /// TO SEE THIS RED: drop the `is_trailer_forbidden_field` branch of
    /// `HttpContext::filter_request_trailers`.
    #[test]
    fn a_chunked_request_trailer_section_loses_its_forbidden_fields() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let bytes = [CHUNKED_HEAD, FORBIDDEN_TRAILERS].concat();
        let mut kawa = parse_message(&mut pool, kawa::Kind::Request, &bytes);
        assert!(kawa.is_terminated(), "the trailer section ends the request");

        let mut context = make_context();
        let outcome = context.filter_request_trailers(&mut kawa, 0);
        assert_eq!(
            outcome,
            TrailerFilterOutcome {
                spoof_vectors: 0,
                forbidden: 10,
                over_limit: false,
            },
            "every forbidden trailer field is elided once"
        );
        assert_eq!(context.trailer_fields, 12, "every field is counted");
        assert!(!kawa.is_error(), "a section within the bound is admitted");
        let wire = serialized_request(&mut kawa);
        // The forged `Content-Length` is matched on its whole field line: a
        // bare `6666` also occurs in the random `traceparent` and request ids.
        assert!(
            !wire.contains("6.6.6.6")
                && !wire
                    .to_ascii_lowercase()
                    .contains("\r\ncontent-length: 6666\r\n"),
            "no forbidden trailer may reach the backend, got {wire:?}"
        );
        assert!(
            wire.ends_with("\r\n\r\n5\r\nHello\r\n0\r\nGrpc-Status: 0\r\nX-Checksum: abc\r\n\r\n"),
            "the legitimate trailers and the chunk framing survive, got {wire:?}"
        );
    }

    /// A trailer whose line reads as a request line stays out of a request,
    /// whatever its name: a backend that does not read the trailer section
    /// takes the line for the next request of the connection, which Sōzu has
    /// neither routed nor checked. The fields around it go through, and so do
    /// those of a response.
    ///
    /// TO SEE THIS RED: drop the `reads_as_request_line` check from
    /// `HttpContext::filter_request_trailers`.
    #[test]
    fn a_chunked_request_trailer_section_holds_no_request_line() {
        const REQUEST_LINES: &str = "GET: /hidden HTTP/1.1\r\nX-Note:/hidden\thttp/1.0\r\n";
        const OTHERS: &str = "X-User: admin\r\nX-Version: HTTP/1.1\r\n";
        const HEAD: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n";
        let trailers = format!("{REQUEST_LINES}{OTHERS}\r\n");
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let bytes = [CHUNKED_HEAD, trailers.as_bytes()].concat();
        let mut kawa = parse_message(&mut pool, kawa::Kind::Request, &bytes);
        let mut context = make_context();
        let outcome = context.filter_request_trailers(&mut kawa, 0);
        assert_eq!(
            outcome,
            TrailerFilterOutcome {
                spoof_vectors: 0,
                forbidden: 2,
                over_limit: false,
            },
            "every request line is elided once"
        );
        assert_eq!(context.trailer_fields, 4, "every field is counted");
        let wire = serialized_request(&mut kawa);
        assert!(
            wire.ends_with(&format!("\r\n\r\n5\r\nHello\r\n0\r\n{OTHERS}\r\n")),
            "only the other trailers follow the last chunk, got {wire:?}"
        );
        drop(kawa);

        let bytes = [HEAD.as_bytes(), trailers.as_bytes()].concat();
        let mut kawa = parse_message(&mut pool, kawa::Kind::Response, &bytes);
        let outcome = make_context().filter_request_trailers(&mut kawa, 0);
        assert_eq!(outcome, TrailerFilterOutcome::default());
        let wire = serialized_request(&mut kawa);
        assert!(
            wire.contains("\r\nGET: /hidden HTTP/1.1\r\n"),
            "a response keeps its trailers, got {wire:?}"
        );
    }

    /// Every name of `TRAILER_FORBIDDEN_FIELDS` is recognised in upper case
    /// too, and no spoof vector is double-listed in it, so each elided field
    /// lands in exactly one metric.
    #[test]
    fn trailer_forbidden_fields_are_matched_without_case_and_disjoint_from_spoof_vectors() {
        for name in TRAILER_FORBIDDEN_FIELDS {
            assert!(
                is_trailer_forbidden_field(&name.to_ascii_uppercase()),
                "{:?} is matched in upper case",
                String::from_utf8_lossy(name)
            );
            assert!(
                !is_trailer_spoof_vector(name),
                "{:?} is in both lists",
                String::from_utf8_lossy(name)
            );
        }
        for legit in [
            &b"grpc-status"[..],
            b"grpc-message",
            b"x-checksum",
            b"digest",
        ] {
            assert!(!is_trailer_forbidden_field(legit));
        }
    }

    /// Build a trailer section of `count` distinct legitimate fields.
    fn numbered_trailers(count: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for i in 0..count {
            bytes.extend_from_slice(format!("X-T{i}: {i}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");
        bytes
    }

    /// sozu-proxy/sozu#1701: a trailer section may carry up to
    /// `max_trailer_fields` fields, the bound `h2_max_header_fields` puts on
    /// an H2 trailer block; one more marks the request in error, so the
    /// caller answers 400 before any of it is forwarded. Elided fields count
    /// too, as they do on the H2 path.
    ///
    /// TO SEE THIS RED: drop the `max_trailer_fields` comparison of
    /// `HttpContext::filter_request_trailers`.
    #[test]
    fn a_trailer_section_over_the_field_bound_is_an_error() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (count, over) in [(4, false), (5, true)] {
            let bytes = [CHUNKED_HEAD, &numbered_trailers(count)].concat();
            let mut kawa = parse_message(&mut pool, kawa::Kind::Request, &bytes);
            assert!(kawa.is_terminated());
            let mut context = make_context();
            context.max_trailer_fields = 4;
            let outcome = context.filter_request_trailers(&mut kawa, 0);
            assert_eq!(
                outcome.over_limit, over,
                "{count} fields against a bound of 4"
            );
            assert_eq!(kawa.is_error(), over, "{count} fields against a bound of 4");
        }

        // An elided field still counts.
        let bytes = [
            CHUNKED_HEAD,
            b"Host: a\r\nHost: b\r\nX-Forwarded-For: c\r\n\r\n".as_slice(),
        ]
        .concat();
        let mut kawa = parse_message(&mut pool, kawa::Kind::Request, &bytes);
        let mut context = make_context();
        context.max_trailer_fields = 2;
        let outcome = context.filter_request_trailers(&mut kawa, 0);
        assert!(outcome.over_limit && kawa.is_error(), "elided fields count");
    }

    /// What `HttpContext::filter_request_trailers` does to the trailers of a request is
    /// counted: each field that it removes, under the reason why, and once each request
    /// that has too many.
    ///
    /// TO SEE THIS RED: drop one of its three increments, or swap the two of its walk.
    #[test]
    fn trailers_removed_or_over_the_bound_are_counted() {
        let counts = || {
            [
                names::http::TRAILER_SPOOF_VECTOR_ELIDED,
                names::http::TRAILER_FORBIDDEN_FIELD_ELIDED,
                names::http::TRAILER_FIELD_LIMIT_EXCEEDED,
            ]
            .map(proxy_counter)
        };
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for (trailers, counted) in [
            ("X-A: 1\r\nX-B: 2\r\n", [0, 0, 0]),
            (
                "X-Forwarded-For: a\r\nX-Real-IP: b\r\nX-A: 1\r\n",
                [2, 0, 0],
            ),
            ("Host: a\r\nX-A: 1\r\n", [0, 1, 0]),
            (
                "X-A: 1\r\nX-B: 2\r\nX-C: 3\r\nX-D: 4\r\nX-E: 5\r\n",
                [0, 0, 1],
            ),
            (
                "Forwarded: a\r\nHost: b\r\nHost: c\r\nX-A: 1\r\nX-B: 2\r\n",
                [1, 2, 1],
            ),
        ] {
            let bytes = [CHUNKED_HEAD, trailers.as_bytes(), b"\r\n"].concat();
            let mut kawa = parse_message(&mut pool, kawa::Kind::Request, &bytes);
            let mut context = make_context();
            context.max_trailer_fields = 4;
            let before = counts();
            context.filter_request_trailers(&mut kawa, 0);
            let after = counts();
            let moved: [i64; 3] = std::array::from_fn(|i| after[i] - before[i]);
            assert_eq!(moved, counted, "{trailers:?}");
        }
    }

    /// The bound covers the whole trailer section, not one read: a client
    /// trickling one field per segment, each forwarded before the next
    /// arrives, is still refused once the running count passes the bound,
    /// and `reset` gives the next pipelined request a budget of its own.
    ///
    /// TO SEE THIS RED: count only the fields of the current walk (compare
    /// `fields` instead of `self.trailer_fields` to the bound).
    #[test]
    fn the_trailer_field_bound_spans_reads_and_resets_per_request() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = parse_message(&mut pool, kawa::Kind::Request, CHUNKED_HEAD);
        let mut context = make_context();
        context.max_trailer_fields = 2;
        assert_eq!(
            context.filter_request_trailers(&mut kawa, 0),
            Default::default()
        );
        for (i, line) in [&b"X-A: 1\r\n"[..], b"X-B: 2\r\n"].into_iter().enumerate() {
            let outcome = feed_and_filter(&mut context, &mut kawa, line);
            assert!(!outcome.over_limit && !kawa.is_error(), "field {i} fits");
            serialized_request(&mut kawa);
            assert!(kawa.blocks.is_empty(), "field {i} was forwarded");
        }
        let outcome = feed_and_filter(&mut context, &mut kawa, b"X-C: 3\r\n");
        assert!(
            outcome.over_limit && kawa.is_error(),
            "the third field goes over"
        );

        context.reset(Ulid::generate());
        assert_eq!(context.trailer_fields, 0, "reset clears the running count");
        assert_eq!(context.max_trailer_fields, 2, "reset keeps the bound");
    }
}
