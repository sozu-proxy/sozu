//! The fields of one connection: `Connection` and what it nominates
//! (RFC 9110 §7.6.1), and the `Upgrade` it announces (RFC 9110 §7.8).
//!
//! An intermediary acts on these fields and forwards its own. The functions
//! here edit a message whose head is parsed, from
//! [`crate::h1::ParserCallbacks::on_headers`] or later: they elide header lines
//! and add new ones at the end of the header section. None of them touches the
//! framing of the message: `Content-Length`, `Transfer-Encoding` and the
//! authority stay what the parser read.
//!
//! What the proxy itself does with a connection option, when it closes and
//! which requests it refuses are up to the caller.

use crate::{
    edit::end_of_headers_index,
    field::{
        cmp_no_case, compare_no_case, has_list_element, is_crlf_free, is_token, list_elements,
    },
    AsBuffer, Block, Kawa, Kind, Pair, StatusLine, Store, Version,
};

/// The name of `protocol`, one element of an `Upgrade` list
/// (`protocol-name ["/" protocol-version]`, RFC 9110 §7.8): what precedes
/// any `/`, optional whitespace trimmed. The one reading that every function
/// of this module compares.
pub fn upgrade_protocol_name(protocol: &[u8]) -> &[u8] {
    protocol
        .split(|byte| *byte == b'/')
        .next()
        .unwrap_or_default()
        .trim_ascii()
}

/// Whether `protocol`, one element of an `Upgrade` list, names h2c, in any
/// case and with any version: the cleartext HTTP/2 upgrade that RFC 9113 §3.1
/// deprecates, and that [`strip_h2c_upgrade`] removes.
pub fn is_h2c_protocol(protocol: &[u8]) -> bool {
    compare_no_case(upgrade_protocol_name(protocol), b"h2c")
}

/// Whether `protocol`, one trimmed element of an `Upgrade` list, has the form
/// `protocol-name ["/" protocol-version]` of RFC 9110 §7.8, both parts tokens.
/// `/` is not a `tchar`, so a second one fails the version.
fn is_upgrade_protocol(protocol: &[u8]) -> bool {
    match protocol.iter().position(|byte| *byte == b'/') {
        Some(slash) => is_token(&protocol[..slash]) && is_token(&protocol[slash + 1..]),
        None => is_token(protocol),
    }
}

/// Whether the value of an `Upgrade` field offers a protocol other than h2c.
/// The one predicate that both [`strip_h2c_upgrade`] and [`requests_upgrade`]
/// read, so they cannot disagree on case, whitespace, empty elements or
/// versions.
fn offers_upgrade_protocol(value: &[u8]) -> bool {
    list_elements(value).any(|protocol| !is_h2c_protocol(protocol))
}

/// Whether `request`, as it stands, asks its recipient to switch protocols: it
/// is HTTP/1.1, carries an `Upgrade` field that offers a protocol other than
/// h2c, and a `Connection` line lists the `upgrade` option.
///
/// RFC 9110 §7.8 lets a server answer 101 only to such a request: `Upgrade` is
/// meaningful only when `Connection` nominates it (§7.6.1), and a server MUST
/// ignore `Upgrade` in an HTTP/1.0 request. An HTTP/2 request carries neither
/// field (RFC 9113 §8.2.2), so it never asks. An offer of h2c alone asks for
/// nothing: a 101 to it would turn the connection of the client into a raw
/// HTTP/2 tunnel (h2c smuggling).
///
/// Only the lines that are not elided are read, the ones the converter writes:
/// ask again after an edit, and the answer describes the request the backend
/// receives.
pub fn requests_upgrade<T: AsBuffer>(request: &Kawa<T>) -> bool {
    debug_assert!(
        request.kind == Kind::Request,
        "only a request can ask for a protocol upgrade"
    );
    let is_http11 = matches!(
        request.detached.status_line,
        StatusLine::Request {
            version: Version::V11,
            ..
        }
    );
    if !is_http11 {
        return false;
    }
    let mut has_upgrade_field = false;
    let mut nominates_upgrade = false;
    for (key, val) in request.header_lines() {
        if compare_no_case(key, b"upgrade") {
            has_upgrade_field |= offers_upgrade_protocol(val);
        } else if compare_no_case(key, b"connection") {
            nominates_upgrade |= has_list_element(val, b"upgrade");
        }
    }
    has_upgrade_field && nominates_upgrade
}

/// Whether `request` has both fields of an upgrade: an `Upgrade` that is not
/// empty, and a `Connection` that lists `upgrade`. A server may look no further,
/// so this also holds for requests that ask for no upgrade ([`requests_upgrade`]):
/// those in HTTP/1.0, and those whose `Upgrade` names no protocol.
pub fn has_upgrade_fields<T: AsBuffer>(request: &Kawa<T>) -> bool {
    let mut has_upgrade_field = false;
    let mut nominates_upgrade = false;
    for (key, val) in request.header_lines() {
        if compare_no_case(key, b"upgrade") {
            has_upgrade_field |= !val.is_empty();
        } else if compare_no_case(key, b"connection") {
            nominates_upgrade |= has_list_element(val, b"upgrade");
        }
    }
    has_upgrade_field && nominates_upgrade
}

/// The most distinct protocol names that [`record_upgrade_offer`] keeps from
/// the `Upgrade` of one request, in the order of the offer.
///
/// [`switches_only_to_offered_protocols`] compares each element of the
/// `Upgrade` of a 101 with those names, and [`compare_no_case`] returns at once
/// on another length, so this bounds the work to eight comparisons per element,
/// however long either field is. Unbounded, a request and a 101 that each carry
/// 16 KiB of one-byte names would cost some 8k × 8k comparisons. Recording
/// leaves out the names it already has the same way, so the request side is
/// bounded by the same product. A protocol first named after the eighth
/// distinct name is not recorded, and a 101 that switches to it is refused;
/// real offers name one or two.
pub const MAX_UPGRADE_OFFER_NAMES: usize = 8;

/// Write in `offer` the names of the protocols that `request` offers, each one
/// followed by a comma, so that [`list_elements`] reads them as one list. What
/// `offer` held is lost.
///
/// Only the names a 101 could switch to are kept, once each and at most
/// [`MAX_UPGRADE_OFFER_NAMES`] of them: neither h2c nor a name that is not a
/// token, which [`switches_only_to_offered_protocols`] refuses whatever was
/// offered. The request is left as it is.
pub fn record_upgrade_offer<T: AsBuffer>(request: &Kawa<T>, offer: &mut Vec<u8>) {
    offer.clear();
    let mut recorded = 0;
    let names = request
        .header_lines()
        .filter(|(key, _)| compare_no_case(key, b"upgrade"))
        .flat_map(|(_, val)| list_elements(val))
        .map(upgrade_protocol_name);
    for name in names {
        if !is_token(name)
            || compare_no_case(name, b"h2c")
            || list_elements(offer).any(|known| compare_no_case(known, name))
        {
            continue;
        }
        if recorded == MAX_UPGRADE_OFFER_NAMES {
            break;
        }
        offer.extend_from_slice(name);
        offer.push(b',');
        recorded += 1;
    }
    debug_assert!(
        list_elements(offer).count() == recorded
            && list_elements(offer).all(|name| is_token(name) && !is_h2c_protocol(name)),
        "the recorded offer holds the token names it counted, none h2c"
    );
}

/// Whether the `Upgrade` lines of `response`, a 101, name at least one protocol
/// and only protocols that `offer` names, as [`record_upgrade_offer`] wrote it.
///
/// RFC 9110 §7.8 has a server that sends 101 send `Upgrade` with the protocols
/// it switches to, and never switch to one the client did not indicate. Each
/// element must have the `protocol-name ["/" protocol-version]` form with both
/// parts tokens, so a 101 that echoes a lenient spelling (`"h2c"`, `h2c;q=1`)
/// names nothing. Its name is then compared without case and without its
/// version, so a `websocket/13` answer matches a `WebSocket` offer. A 101 with
/// no `Upgrade` line, or only empty ones, names nothing and does not switch to
/// an offered protocol.
pub fn switches_only_to_offered_protocols<T: AsBuffer>(response: &Kawa<T>, offer: &[u8]) -> bool {
    debug_assert!(
        list_elements(offer).count() <= MAX_UPGRADE_OFFER_NAMES,
        "the offer holds at most MAX_UPGRADE_OFFER_NAMES names"
    );
    let mut names_a_protocol = false;
    for (key, val) in response.header_lines() {
        if !compare_no_case(key, b"upgrade") {
            continue;
        }
        for protocol in list_elements(val) {
            let offered = is_upgrade_protocol(protocol)
                && list_elements(offer)
                    .any(|offered| compare_no_case(offered, upgrade_protocol_name(protocol)));
            if !offered {
                return false;
            }
            names_a_protocol = true;
        }
    }
    // Post: a switch is only ever accepted to something the client offered.
    debug_assert!(
        !names_a_protocol || !offer.is_empty(),
        "a named protocol can only match a non-empty offer"
    );
    names_a_protocol
}

/// Whether a line of the field `name` in `message`, elided ones left out, has a
/// value that `holds` accepts.
pub fn lists_field<T: AsBuffer>(
    message: &Kawa<T>,
    name: &[u8],
    holds: impl Fn(&[u8]) -> bool,
) -> bool {
    message
        .header_lines()
        .any(|(key, val)| compare_no_case(key, name) && holds(val))
}

/// Elide every line of the list field `name` in the header section of `message`
/// and add one line in their place, at its end, with their elements in order,
/// minus the empty ones and those that `dropped` accepts, then `last` when given.
/// With no element left and no `last`, nothing is added: the field is gone.
/// Returns whether a line was added. Allocates only to join two or more elements,
/// or one beside `last`; a lone `last` is static.
fn rebuild_list_field<T: AsBuffer>(
    message: &mut Kawa<T>,
    name: &'static [u8],
    dropped: impl Fn(&[u8]) -> bool,
    last: Option<&'static [u8]>,
) -> bool {
    debug_assert!(
        !name.is_empty() && !last.is_some_and(|last| last.is_empty() || !is_crlf_free(last)),
        "a rebuilt list field needs a name, and a non-empty CR/LF-free last element"
    );
    // Behind the block that closes the section, a line is body or trailer.
    let end = end_of_headers_index(message).unwrap_or(message.blocks.len());
    let buf = message.storage.buffer();
    let mut elements = Vec::new();
    for block in message.blocks.iter_mut().take(end) {
        let Block::Header(header) = block else {
            continue;
        };
        if header.is_elided() || !compare_no_case(header.key.data(buf), name) {
            continue;
        }
        // An empty value may be stored empty: `data_opt` never panics.
        for element in list_elements(header.val.data_opt(buf).unwrap_or_default()) {
            if !dropped(element) {
                elements.extend_from_slice(element);
                elements.extend_from_slice(b", ");
            }
        }
        header.elide();
    }
    let val = match last {
        // A lone `last` needs no allocation: the common case of a closing
        // message that listed no other option.
        Some(last) if elements.is_empty() => Store::Static(last),
        Some(last) => {
            elements.extend_from_slice(last);
            Store::from_vec(elements)
        }
        None if elements.is_empty() => return false,
        None => {
            elements.truncate(elements.len() - b", ".len());
            Store::from_vec(elements)
        }
    };
    debug_assert!(
        is_crlf_free(val.data(message.storage.buffer())),
        "a rebuilt list field must be CR/LF-free (anti-injection)"
    );
    let line = Pair {
        key: Store::Static(name),
        val,
    };
    message.blocks.insert(end, Block::Header(line));
    // Post: exactly the one added line of `name` survives in the section.
    debug_assert_eq!(
        message
            .lines_among(message.blocks.iter().take(end + 1))
            .filter(|(key, _)| compare_no_case(key, name))
            .count(),
        1,
        "a rebuilt list field must leave exactly one line"
    );
    true
}

/// Whether the field `name` stays in a message whose `Connection` nominates it.
/// `Host`, `Content-Length` and `Transfer-Encoding` carry the authority and the
/// framing already read: removing one because the peer says so would forward a
/// message whose framing or authority is not the one that was read (the parser
/// has already moved `Host` into the authority, so only its option goes).
/// `Connection` is the field that [`strip_connection_nominated_fields`]
/// rewrites itself.
fn survives_nomination(name: &[u8]) -> bool {
    compare_no_case(name, b"host")
        || compare_no_case(name, b"content-length")
        || compare_no_case(name, b"transfer-encoding")
        || compare_no_case(name, b"connection")
}

/// Whether the value of a `Connection` line can be forwarded as the peer
/// spelled it: it lists at least one option, and `is_own` accepts them all.
/// [`strip_connection_nominated_fields`] rewrites every other line, an empty one
/// included. Test it inside a walk over the headers that is needed anyway, and
/// a message that needs no strip pays no pass for it.
pub fn keeps_connection_line(val: &[u8], is_own: impl Fn(&[u8]) -> bool) -> bool {
    let mut options = list_elements(val).peekable();
    options.peek().is_some() && options.all(is_own)
}

/// Act as the intermediary RFC 9110 §7.6.1 describes: remove every field that
/// the `Connection` lines of `message` nominate, and forward `Connection` with
/// only the options that `is_own` accepts, the ones the caller acts on itself.
///
/// Forwarded as it is, the `Connection` of a peer reads as that of the
/// intermediary to the next hop, which then deletes the fields it names: among
/// them, those that the intermediary adds.
///
/// Call it only for a message with a `Connection` line that
/// [`keeps_connection_line`] refuses. Each such line is rewritten in place with
/// the options `is_own` accepts, as the peer spelled them, or elided when none
/// remains, an empty line included; any other line is kept as sent. A field
/// named by a dropped option is elided wherever it lies, except `Host`,
/// `Content-Length`, `Transfer-Encoding` and `Connection`, and a nominated
/// `Cookie` empties the cookie jar, where the cookies of a request are kept
/// apart from the header blocks. The fields named by a kept option
/// (`Keep-Alive`, `Upgrade`) stay nominated for the next hop.
///
/// The peer chooses how many options and fields it sends, bounded only by the
/// buffer, so no work is their product: the names are copied into one arena
/// sized beforehand, sorted and de-duplicated without case ([`cmp_no_case`]),
/// and each header name is looked up by binary search. With k nominated
/// options, that is O((name bytes + header-name bytes) × log k) byte
/// comparisons, both byte counts bounded by the head. Whatever k, the strip
/// allocates the arena and its index, each only when a field is nominated, and
/// one buffer per rewritten line that keeps an option, sized before it is
/// filled.
pub fn strip_connection_nominated_fields<T: AsBuffer>(
    message: &mut Kawa<T>,
    is_own: impl Fn(&[u8]) -> bool,
) {
    let keeps_line = |val: &[u8]| keeps_connection_line(val, &is_own);
    debug_assert!(
        lists_field(message, b"connection", |val| !keeps_line(val)),
        "only a message with a Connection line to rewrite is stripped"
    );
    let buf = message.storage.buffer();
    // The forwarded `Host`, `Content-Length` and `Transfer-Encoding` lines.
    let framing_lines = |message: &Kawa<T>| {
        message
            .header_lines()
            .filter(|(key, _)| survives_nomination(key) && !compare_no_case(key, b"connection"))
            .count()
    };
    // Only read by the postcondition: no header walk in a release build.
    let framing_lines_at_entry = if cfg!(debug_assertions) {
        framing_lines(message)
    } else {
        0
    };
    // An option of a rewritten line that names a field to remove.
    let nominates_field = |option: &[u8]| !is_own(option) && !survives_nomination(option);

    // Sized first, so the arena and its index never grow.
    let (arena_len, names_len) = message
        .header_lines()
        .filter(|(key, val)| compare_no_case(key, b"connection") && !keeps_line(val))
        .flat_map(|(_, val)| list_elements(val))
        .filter(|option| nominates_field(option))
        .fold((0, 0), |(bytes, names), option| {
            (bytes + option.len(), names + 1)
        });
    // Copied, not borrowed: a value may live in its own store, which the
    // rewrite replaces.
    let mut arena = Vec::with_capacity(arena_len);
    let mut names: Vec<(usize, usize)> = Vec::with_capacity(names_len);
    for block in &mut message.blocks {
        let Block::Header(header) = block else {
            continue;
        };
        if header.is_elided() || !compare_no_case(header.key.data(buf), b"connection") {
            continue;
        }
        let val = header.val.data_opt(buf).unwrap_or_default();
        if keeps_line(val) {
            continue;
        }
        // The kept options joined by ", ", sized first: no allocation when none
        // is kept, exactly one otherwise.
        let kept_len = list_elements(val)
            .filter(|option| is_own(option))
            .map(|option| option.len() + b", ".len())
            .sum::<usize>()
            .saturating_sub(b", ".len());
        let mut kept = Vec::with_capacity(kept_len);
        for option in list_elements(val) {
            if is_own(option) {
                if !kept.is_empty() {
                    kept.extend_from_slice(b", ");
                }
                kept.extend_from_slice(option);
            } else if nominates_field(option) {
                names.push((arena.len(), option.len()));
                arena.extend_from_slice(option);
            }
        }
        debug_assert_eq!(
            kept.len(),
            kept_len,
            "a rewritten Connection line fills exactly the buffer sized for it"
        );
        if kept.is_empty() {
            header.elide();
        } else {
            // The kept options are elements of a value the parser accepted.
            debug_assert!(
                is_crlf_free(&kept),
                "a rewritten Connection line must be CR/LF-free (anti-injection)"
            );
            header.val = Store::from_vec(kept);
        }
    }
    // Exactly as sized: neither the arena nor its index reallocated.
    debug_assert!(
        arena.len() == arena_len && names.len() == names_len,
        "the nominated names fill the arena and the index sized for them"
    );
    let name = |&(start, len): &(usize, usize)| &arena[start..start + len];
    names.sort_unstable_by(|left, right| cmp_no_case(name(left), name(right)));
    names.dedup_by(|left, right| compare_no_case(name(left), name(right)));
    let nominates = |key: &[u8]| {
        names
            .binary_search_by(|named| cmp_no_case(name(named), key))
            .is_ok()
    };
    if !names.is_empty() {
        for block in &mut message.blocks {
            if let Block::Header(header) = block {
                if !header.is_elided() && nominates(header.key.data(buf)) {
                    header.elide();
                }
            }
        }
        if nominates(b"cookie") {
            message.detached.jar.clear();
        }
    }

    // Post: every `Connection` line left lists the caller's own options only...
    debug_assert!(
        !lists_field(message, b"connection", |val| !keeps_line(val)),
        "a forwarded Connection line lists only the options of the caller"
    );
    // ...the names are sorted and distinct, which the search relies on...
    debug_assert!(
        names
            .windows(2)
            .all(|pair| cmp_no_case(name(&pair[0]), name(&pair[1])).is_lt()),
        "the nominated names are sorted without case and de-duplicated"
    );
    // ...no field a dropped option named is forwarded...
    debug_assert!(
        !message.header_lines().any(|(key, _)| nominates(key))
            && (!nominates(b"cookie") || message.detached.jar.is_empty()),
        "a field nominated by a dropped connection option is never forwarded"
    );
    // ...and no framing field went with them.
    debug_assert_eq!(
        framing_lines(message),
        framing_lines_at_entry,
        "a connection option never removes Host, Content-Length or Transfer-Encoding"
    );
}

/// Announce that the connection closes after `message` (RFC 9112 §9.6).
///
/// Every `Connection` line is elided, and their options are merged into one new
/// line that ends in a single `close`; the `keep-alive` that the close
/// contradicts and a `close` already listed are dropped. With `refuse_upgrade`,
/// the `upgrade` option goes too, with every `Upgrade` field it nominates, so
/// that the message requests no protocol switch.
///
/// An option left in the list still nominates its field for the next hop: call
/// [`strip_connection_nominated_fields`] first.
pub fn merge_connection_options_into_close<T: AsBuffer>(
    message: &mut Kawa<T>,
    refuse_upgrade: bool,
) {
    if refuse_upgrade {
        // Every element dropped: the lines are elided and none is added.
        let added = rebuild_list_field(message, b"Upgrade", |_| true, None);
        debug_assert!(!added, "a refused upgrade leaves no Upgrade line");
    }
    let added = rebuild_list_field(
        message,
        b"Connection",
        |option| {
            compare_no_case(option, b"keep-alive")
                || compare_no_case(option, b"close")
                || (refuse_upgrade && compare_no_case(option, b"upgrade"))
        },
        Some(b"close"),
    );
    debug_assert!(added, "the close is always announced");
}

/// Remove the cleartext HTTP/2 upgrade from `request` (h2c smuggling).
///
/// RFC 9113 §3.1 deprecates the `h2c` upgrade token. Forwarded by a proxy, it
/// lets an h2c-capable backend answer 101 and turn the connection of the client
/// into a raw tunnel, over which the client speaks HTTP/2 straight to that
/// backend and reaches any of its routes, past the routing, the authentication
/// and the logs of the proxy.
///
/// The h2c protocol leaves every `Upgrade` line ([`is_h2c_protocol`]), the
/// others staying in order on one rebuilt line, every `HTTP2-Settings` field is
/// elided, and `Connection` loses `http2-settings` and, when no protocol is
/// left to switch to, `upgrade`. This holds whether or not `Connection`
/// nominates them, and for any version. The backend then answers in HTTP/1.1,
/// which RFC 9110 §7.8 lets it do and which is the fallback the h2c upgrade was
/// designed around, while a WebSocket offered beside h2c still upgrades. A
/// request that offers no h2c and carries no `HTTP2-Settings` is left byte for
/// byte.
pub fn strip_h2c_upgrade<T: AsBuffer>(request: &mut Kawa<T>) {
    debug_assert!(
        request.kind == Kind::Request,
        "only a request offers a protocol upgrade"
    );
    let buf = request.storage.buffer();
    let mut offers_h2c = false;
    let mut lists_http2_settings = false;
    let mut lists_upgrade = false;
    for block in &mut request.blocks {
        let Block::Header(header) = block else {
            continue;
        };
        if header.is_elided() {
            continue;
        }
        let key = header.key.data(buf);
        let val = header.val.data_opt(buf).unwrap_or_default();
        if compare_no_case(key, b"http2-settings") {
            header.elide();
        } else if compare_no_case(key, b"upgrade") {
            offers_h2c |= list_elements(val).any(is_h2c_protocol);
        } else if compare_no_case(key, b"connection") {
            // Never true after `strip_connection_nominated_fields`, which
            // drops this option too. This function states its own guarantee,
            // whatever ran before it.
            lists_http2_settings |= has_list_element(val, b"http2-settings");
            lists_upgrade |= has_list_element(val, b"upgrade");
        }
    }
    if offers_h2c {
        rebuild_list_field(request, b"Upgrade", is_h2c_protocol, None);
    }
    // Only read when h2c was offered: a request without it pays no extra header
    // scan, and `drops_upgrade` needs `offers_h2c` anyway.
    let protocol_left = offers_h2c && lists_field(request, b"upgrade", offers_upgrade_protocol);
    let drops_upgrade = offers_h2c && lists_upgrade && !protocol_left;
    if lists_http2_settings || drops_upgrade {
        rebuild_list_field(
            request,
            b"Connection",
            |option| {
                compare_no_case(option, b"http2-settings")
                    || (drops_upgrade && compare_no_case(option, b"upgrade"))
            },
            None,
        );
    }
    // Post: nothing of the h2c upgrade is forwarded...
    debug_assert!(
        !lists_field(request, b"http2-settings", |_| true)
            && !lists_field(request, b"upgrade", |val| {
                list_elements(val).any(is_h2c_protocol)
            })
            && !lists_field(request, b"connection", |val| {
                has_list_element(val, b"http2-settings")
            }),
        "no h2c protocol, HTTP2-Settings field or http2-settings option may be forwarded"
    );
    // ...and `Connection` nominates `upgrade` only beside a protocol left to
    // switch to, unless the client sent it without offering h2c.
    debug_assert!(
        !offers_h2c
            || protocol_left
            || !lists_field(request, b"connection", |val| {
                has_list_element(val, b"upgrade")
            }),
        "a withdrawn h2c upgrade must not leave the upgrade option behind"
    );
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::{
        h1::{self, ParserCallbacks},
        Buffer, OutBlock,
    };

    struct Storage(Vec<u8>);

    impl AsBuffer for Storage {
        fn as_buffer(&self) -> &[u8] {
            &self.0
        }
        fn as_mut_buffer(&mut self) -> &mut [u8] {
            &mut self.0
        }
    }

    type Message = Kawa<Storage>;

    /// Runs its function on each head, where a proxy edits it.
    struct OnHead<F>(F);

    impl<F: FnMut(&mut Message)> ParserCallbacks<Storage> for OnHead<F> {
        fn on_headers(&mut self, kawa: &mut Message) {
            (self.0)(kawa);
        }
    }

    /// Parse a head of `kind` made of `first` and `lines`, with `edit` run on it.
    fn edited(kind: Kind, first: &str, lines: &str, edit: impl FnMut(&mut Message)) -> Message {
        let wire = format!("{first}\r\n{lines}\r\n");
        let mut kawa = Kawa::new(kind, Buffer::new(Storage(vec![0; 1 << 16])));
        kawa.storage.write_all(wire.as_bytes()).unwrap();
        h1::parse(&mut kawa, &mut OnHead(edit));
        assert!(!kawa.is_error(), "{wire}");
        kawa
    }

    fn request(lines: &str, edit: impl FnMut(&mut Message)) -> Message {
        edited(Kind::Request, "GET / HTTP/1.1\r\nHost: a", lines, edit)
    }

    /// The lines that follow the first one of the head written for `kawa`.
    fn written(mut kawa: Message) -> String {
        kawa.prepare(&mut h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                OutBlock::Store(store) => store.data(buffer).to_vec(),
                OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        let head = String::from_utf8(bytes).unwrap();
        let head = head.strip_suffix("\r\n").expect("a head ends in CRLF");
        head.split_once("\r\n").unwrap().1.to_owned()
    }

    /// The options a proxy acts on itself, for these tests.
    fn own(option: &[u8]) -> bool {
        [&b"close"[..], b"keep-alive", b"upgrade"]
            .iter()
            .any(|own| compare_no_case(option, own))
    }

    #[test]
    fn a_line_is_kept_when_it_lists_own_options_only() {
        for (line, kept) in [
            ("close", true),
            ("Keep-Alive , UPGRADE", true),
            ("", false),
            (" , ", false),
            ("close, te", false),
            ("closed", false),
        ] {
            assert_eq!(keeps_connection_line(line.as_bytes(), own), kept, "{line}");
        }
        assert!(!keeps_connection_line(b"close", |_| false));
    }

    /// Each option the caller does not act on goes with the field it names, and
    /// every other line stays where it was.
    #[test]
    fn a_nominated_field_goes_with_its_option() {
        for (lines, expected) in [
            ("Connection: X-A\r\nX-A: 1\r\nX-B: 2\r\n", "X-B: 2\r\n"),
            // The field may come first, more than once, and in any case.
            (
                "x-a: 1\r\nConnection: close, X-A\r\nX-a: 2\r\n",
                "Connection: close\r\n",
            ),
            // Several lines: only the ones to rewrite are.
            (
                "Connection: Keep-Alive\r\nConnection: TE,upgrade ,, close\r\nTE: a\r\n",
                "Connection: Keep-Alive\r\nConnection: upgrade, close\r\n",
            ),
            // A line with nothing in it says nothing.
            ("Connection:\r\nX-A: 1\r\n", "X-A: 1\r\n"),
            // The option of a field that is absent goes too.
            ("Connection: X-A, x-a, X-B\r\nX-C: 1\r\n", "X-C: 1\r\n"),
            // A field named by an option that stays is for the next hop.
            (
                "Connection: keep-alive, X-A\r\nKeep-Alive: timeout=5\r\nX-A: 1\r\n",
                "Connection: keep-alive\r\nKeep-Alive: timeout=5\r\n",
            ),
        ] {
            let kawa = request(lines, |kawa| strip_connection_nominated_fields(kawa, own));
            assert_eq!(written(kawa), format!("Host: a\r\n{expected}"), "{lines}");
        }
    }

    /// The framing and the authority of a message are not the peer's to remove.
    #[test]
    fn a_nomination_never_removes_the_framing() {
        for framing in ["Content-Length: 3\r\n", "Transfer-Encoding: chunked\r\n"] {
            let lines = format!(
                "{framing}Connection: content-length, transfer-encoding, host, connection\r\n"
            );
            let kawa = request(&lines, |kawa| strip_connection_nominated_fields(kawa, own));
            assert_eq!(written(kawa), format!("Host: a\r\n{framing}"));
        }
    }

    /// `Connection` may list itself, as any field: that option goes, and the
    /// line stays with the others.
    #[test]
    fn a_connection_line_that_names_itself_keeps_its_other_options() {
        for (lines, expected) in [
            ("Connection: close, connection\r\n", "Connection: close\r\n"),
            (
                "Connection: Connection\r\nConnection: close\r\n",
                "Connection: close\r\n",
            ),
        ] {
            let kawa = request(lines, |kawa| strip_connection_nominated_fields(kawa, own));
            assert_eq!(written(kawa), format!("Host: a\r\n{expected}"), "{lines}");
        }
        for name in ["host", "Content-Length", "TRANSFER-ENCODING", "Connection"] {
            assert!(survives_nomination(name.as_bytes()), "{name}");
        }
        assert!(!survives_nomination(b"connections"));
    }

    /// Beside a line that is rewritten, one that lists own options only is
    /// written as it was sent, spaces and empty elements included.
    #[test]
    fn a_line_of_own_options_is_kept_as_sent() {
        let kept = "Connection: close ,, Upgrade\r\n";
        for lines in [
            format!("{kept}Connection: x-a\r\n"),
            format!("Connection: x-a\r\n{kept}"),
        ] {
            let kawa = request(&lines, |kawa| strip_connection_nominated_fields(kawa, own));
            assert_eq!(written(kawa), format!("Host: a\r\n{kept}"), "{lines}");
        }
    }

    /// The options of a connection are those that `Connection` lists. Another
    /// field with the same words in it asks for nothing, and does not have
    /// `Connection` rewritten.
    #[test]
    fn no_other_field_lists_a_connection_option() {
        let kawa = request("Upgrade: ws\r\nX-A: upgrade\r\n", |_| {});
        assert!(!requests_upgrade(&kawa));

        for kept in [
            "Connection: close ,x\r\nX-A: 1\r\n",
            "Connection: close ,x\r\nX-A: upgrade\r\n",
            "Connection: close ,x\r\nX-A: http2-settings\r\n",
        ] {
            let kawa = request(&format!("Upgrade: h2c\r\n{kept}"), strip_h2c_upgrade);
            assert_eq!(written(kawa), format!("Host: a\r\n{kept}"));
        }
    }

    /// The parser keeps the cookies of a request apart from its fields.
    #[test]
    fn a_nominated_cookie_empties_the_jar() {
        let lines = "Cookie: a=1; b=2\r\nConnection: cookie\r\n";
        let kawa = request(lines, |kawa| {
            assert_eq!(kawa.detached.jar.len(), 2);
            strip_connection_nominated_fields(kawa, own);
            assert!(kawa.detached.jar.is_empty());
        });
        assert_eq!(written(kawa), "Host: a\r\n");
    }

    /// One line is left, that ends in one `close`.
    #[test]
    fn a_close_replaces_what_it_contradicts() {
        for (lines, refuse_upgrade, expected) in [
            ("", false, "Connection: close\r\n"),
            ("Connection: keep-alive\r\n", false, "Connection: close\r\n"),
            (
                "Connection: Close, x\r\nConnection: Upgrade\r\nUpgrade: ws\r\n",
                false,
                "Upgrade: ws\r\nConnection: x, Upgrade, close\r\n",
            ),
            (
                "Connection: Upgrade\r\nUpgrade: ws\r\nupgrade:\r\n",
                true,
                "Connection: close\r\n",
            ),
        ] {
            let kawa = request(lines, |kawa| {
                merge_connection_options_into_close(kawa, refuse_upgrade)
            });
            assert_eq!(written(kawa), format!("Host: a\r\n{expected}"), "{lines}");
        }
    }

    /// In a message that waits to be sent, body and trailers included, the line is
    /// added to the header section, and says what that section said.
    #[test]
    fn a_close_is_announced_in_a_closed_head() {
        const HEAD: &str = "Upgrade: ws\r\nConnection: Upgrade\r\nTransfer-Encoding: chunked\r\n";
        const BODY: &str = "\r\n1\r\na\r\n0\r\nConnection: x\r\n";
        let lines = format!("{HEAD}{BODY}");
        let mut kawa = edited(Kind::Request, "POST / HTTP/1.1\r\nHost: a", &lines, |_| {});
        assert!(kawa.is_terminated(), "the message is whole");
        merge_connection_options_into_close(&mut kawa, false);
        let head = HEAD.replace("Connection: Upgrade\r\n", "") + "Connection: Upgrade, close\r\n";
        assert_eq!(written(kawa), format!("Host: a\r\n{head}{BODY}"));
    }

    #[test]
    fn an_h2c_upgrade_is_removed_and_no_other() {
        for (lines, expected) in [
            (
                "Upgrade: h2c\r\nConnection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AA\r\n",
                "",
            ),
            (
                "Upgrade: H2C/1, websocket\r\nConnection: upgrade, close\r\n",
                "Connection: upgrade, close\r\nUpgrade: websocket\r\n",
            ),
            (
                "Connection: upgrade, close\r\nUpgrade: h2c\r\nupgrade: h2c/2\r\n",
                "Connection: close\r\n",
            ),
            // Nominated or not.
            ("HTTP2-Settings: AA\r\nUpgrade: h2c\r\n", ""),
            // The option goes without its field too.
            (
                "Connection: http2-settings, close\r\n",
                "Connection: close\r\n",
            ),
            // Left byte for byte.
            (
                "Upgrade: h2cx,  ws\r\nConnection:  Upgrade\r\n",
                "Upgrade: h2cx,  ws\r\nConnection: Upgrade\r\n",
            ),
            (
                "Upgrade: \"h2c\"\r\nConnection: Upgrade\r\n",
                "Upgrade: \"h2c\"\r\nConnection: Upgrade\r\n",
            ),
        ] {
            let kawa = request(lines, strip_h2c_upgrade);
            assert_eq!(written(kawa), format!("Host: a\r\n{expected}"), "{lines}");
        }
    }

    #[test]
    fn an_upgrade_is_asked_for_by_both_fields_over_http11() {
        for (version, lines, asks) in [
            ("1.1", "Upgrade: ws\r\nConnection: Upgrade\r\n", true),
            ("1.0", "Upgrade: ws\r\nConnection: Upgrade\r\n", false),
            ("1.1", "Upgrade: ws\r\n", false),
            ("1.1", "Connection: Upgrade\r\n", false),
            ("1.1", "Upgrade: \r\nConnection: Upgrade\r\n", false),
            ("1.1", "Upgrade: h2c\r\nConnection: Upgrade\r\n", false),
            (
                "1.1",
                "Upgrade: h2c\r\nConnection: close\r\nUpgrade: ws\r\nConnection: x, upgrade\r\n",
                true,
            ),
            (
                "1.1",
                "Upgrade: ws\r\nConnection: x, upgrade\r\nUpgrade: h2c\r\nConnection: close\r\n",
                true,
            ),
        ] {
            let first = format!("GET / HTTP/{version}\r\nHost: a");
            let kawa = edited(Kind::Request, &first, lines, |_| {});
            assert_eq!(requests_upgrade(&kawa), asks, "HTTP/{version} {lines}");
        }
    }

    /// Both fields are there whatever they say, and whatever the version.
    #[test]
    fn both_fields_of_an_upgrade_are_found_even_when_it_asks_for_nothing() {
        for (version, lines, found) in [
            ("1.1", "Upgrade: ws\r\nConnection: Upgrade\r\n", true),
            ("1.0", "Upgrade: ws\r\nConnection: Upgrade\r\n", true),
            ("1.1", "Upgrade: ,\r\nConnection: Upgrade\r\n", true),
            ("1.1", "Upgrade: h2c\r\nConnection: Upgrade\r\n", true),
            (
                "1.1",
                "Connection: x, upgrade\r\nUpgrade: ws\r\nUpgrade:\r\nConnection: close\r\n",
                true,
            ),
            ("1.1", "Upgrade: ws\r\nConnection: x, close\r\n", false),
            ("1.1", "Upgrade: ws\r\n", false),
            ("1.1", "Upgrade: \r\nConnection: Upgrade\r\n", false),
            ("1.1", "Connection: Upgrade\r\n", false),
        ] {
            let first = format!("GET / HTTP/{version}\r\nHost: a");
            let kawa = edited(Kind::Request, &first, lines, |_| {});
            assert_eq!(has_upgrade_fields(&kawa), found, "HTTP/{version} {lines}");
            assert!(
                found || !requests_upgrade(&kawa),
                "a request without them asks for none: {lines}"
            );
        }
    }

    /// The offer that `lines` makes, as it is recorded.
    fn offer(lines: &str) -> String {
        let mut offer = b"left from the request before".to_vec();
        record_upgrade_offer(&request(lines, |_| {}), &mut offer);
        String::from_utf8(offer).unwrap()
    }

    #[test]
    fn an_offer_is_recorded_once_by_name_and_bounded() {
        for (lines, expected) in [
            ("X-A: ws\r\n", ""),
            (
                "Upgrade: ws/13, h2c, h2c/1, WS , \"q\", a b, irc/6\r\n",
                "ws,irc,",
            ),
            ("Upgrade: b\r\nUpgrade:\r\nupgrade: a, B\r\n", "b,a,"),
            // The ninth name is left out, and a name already there is no name
            // more.
            (
                "Upgrade: p1,p2,p3,p4,p5,p6,p7,p8,p1,p9\r\n",
                "p1,p2,p3,p4,p5,p6,p7,p8,",
            ),
        ] {
            assert_eq!(offer(lines), expected, "{lines}");
        }
    }

    /// RFC 9110 §7.8: `protocol-name ["/" protocol-version]`, both tokens, and a
    /// token has one octet at least.
    #[test]
    fn a_protocol_is_a_name_with_or_without_a_version() {
        for (protocol, holds) in [
            ("a", true),
            ("a/1", true),
            ("", false),
            ("a/", false),
            ("/1", false),
            ("/", false),
            ("a/1/2", false),
            ("a b", false),
            ("a/1 2", false),
        ] {
            assert_eq!(
                is_upgrade_protocol(protocol.as_bytes()),
                holds,
                "{protocol:?}"
            );
        }
    }

    #[test]
    fn a_switch_is_to_an_offered_protocol_and_to_no_other() {
        for (offered, lines, accepted) in [
            ("WebSocket,", "Upgrade: websocket/13\r\n", true),
            ("a,b,", "Upgrade: b, a\r\nUpgrade: A\r\n", true),
            ("a,", "Upgrade: a, b\r\n", false),
            ("a,", "Upgrade: a\r\nUpgrade: b\r\n", false),
            ("a,", "Upgrade: a/1/2\r\n", false),
            ("a,", "Upgrade: a;q=1\r\n", false),
            ("a,", "Upgrade: ,\r\n", false),
            ("a,", "Connection: a\r\n", false),
            ("", "Upgrade: a\r\n", false),
        ] {
            let kawa = edited(
                Kind::Response,
                "HTTP/1.1 101 Switching Protocols",
                lines,
                |_| {},
            );
            assert_eq!(
                switches_only_to_offered_protocols(&kawa, offered.as_bytes()),
                accepted,
                "{offered} then {lines}"
            );
        }
    }

    /// Whatever a peer lists, what the next hop reads has no field that the
    /// peer nominated and lost the option of, keeps its framing, and needs no
    /// second strip.
    #[test]
    fn a_stripped_head_nominates_only_own_options() {
        // A small generator (xorshift), so that each run checks the same heads.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        const NAMES: [&str; 12] = [
            "x-a",
            "X-A",
            "x-b",
            "te",
            "Keep-Alive",
            "close",
            "UPGRADE",
            "content-length",
            "Cookie",
            "connection",
            "",
            "x_a",
        ];
        for _ in 0..5_000 {
            let mut lines = String::from("Content-Length: 0\r\nCookie: c=1\r\n");
            for _ in 0..next(6) {
                if next(2) == 0 {
                    let options: Vec<_> = (0..next(5)).map(|_| NAMES[next(12)]).collect();
                    lines += &format!("Connection: {}\r\n", options.join(", "));
                } else {
                    lines += &format!("{}: v\r\n", ["x-a", "X-b", "TE", "x_a"][next(4)]);
                }
            }
            let mut dropped = Vec::new();
            let kawa = request(&lines, |kawa| {
                if !lists_field(kawa, b"connection", |val| !keeps_connection_line(val, own)) {
                    return;
                }
                for (key, val) in kawa.header_lines() {
                    if compare_no_case(key, b"connection") && !keeps_connection_line(val, own) {
                        let options = list_elements(val).filter(|option| !own(option));
                        dropped.extend(options.map(<[u8]>::to_vec));
                    }
                }
                strip_connection_nominated_fields(kawa, own);
            });
            let head = written(kawa);
            let read = request(head.strip_prefix("Host: a\r\n").unwrap(), |_| {});
            let names: Vec<_> = read.header_lines().map(|(key, _)| key).collect();
            for option in &dropped {
                let kept = survives_nomination(option);
                assert!(
                    kept || !names.iter().any(|name| compare_no_case(name, option)),
                    "{lines} gave {head}"
                );
            }
            assert_eq!(
                read.detached.jar.is_empty(),
                dropped.iter().any(|name| compare_no_case(name, b"cookie")),
                "{lines} gave {head}"
            );
            assert!(read.header(b"content-length").is_some());
            assert!(!lists_field(&read, b"connection", |val| {
                !keeps_connection_line(val, own)
            }));
        }
    }
}
