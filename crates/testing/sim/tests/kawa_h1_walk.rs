//! A random walk ([`moonpool_walk`]) over the HTTP/1.1 of `kawa`: its parser,
//! its converter, and the [`Buffer`] they share, against a reader of whole
//! messages ([`sozu_sim::http1`]).
//!
//! A peer sends a few messages, one behind the other, and a proxy forwards
//! them. It reads them into its buffer, edits their heads and writes them out,
//! in pieces of any size and in any order.
//!
//! # What must hold
//!
//! 1. What was parsed is what the reader finds in the bytes that came, however
//!    they were cut. A message ends, or is refused, at the same byte.
//! 2. What was written, with what waits to be, is what `kawa` writes of the
//!    same bytes when they come at once and nothing moves in the buffer. So
//!    every [`Store`] still names the bytes it was made for.
//! 3. A message that was written reads back as the one that came, edited. It
//!    does too when the proxy stops parsing in its body, and forwards what is
//!    left as it is: a server may agree to an upgrade before it has the whole
//!    request (RFC 9110 §7.8).
//! 4. A message stops for good in one case only: one of its elements is larger
//!    than the buffer.
//! 5. The buffer keeps what a [`Store`] names and what is not parsed yet. It
//!    moves that to the front when more than half of it is free, or all of it,
//!    or when it is full and nothing waits to leave.
//! 6. The proxy forwards nothing of the connection that a message came on, and
//!    never offers h2c (RFC 9110 §7.6.1, RFC 9113 §3.1). It knows whether a
//!    request asks for another protocol, and whether a `101` agrees to one that
//!    was offered (RFC 9110 §7.8).
//! 7. A response that has no content because of its status is written without a
//!    `Transfer-Encoding` (RFC 9112 §6.1), and any other keeps its own.
//!
//! # How it is driven
//!
//! As a caller drives it: [`Kawa::make_room`], a read and [`h1::parse`], then
//! [`Kawa::prepare`] once the head is complete, then [`Kawa::consume`], and
//! [`Kawa::clear`] between two messages. The converter is
//! [`h1::BlockConverter`], stopped anywhere, as one that waits for a flow
//! control window is, and what it wrote is fragmented, as frames are. The next
//! message may start while the end of the one before it waits to leave, as
//! after an interim response, and the connection may become a tunnel.

use std::{
    collections::BTreeSet,
    convert::Infallible,
    io::{Read as _, Write as _},
    mem,
    ops::Range,
    rc::Rc,
    sync::LazyLock,
};

use kawa::{
    AsBuffer, Block, BlockConverter, BodySize, Buffer, Chunk, Flags, Kawa, OutBlock, Pair,
    ParsingPhase, StatusLine, Store, Version,
    h1::{
        self, ParserCallbacks,
        connection::{
            MAX_UPGRADE_OFFER_NAMES, keeps_connection_line, lists_field,
            merge_connection_options_into_close, record_upgrade_offer, requests_upgrade,
            strip_connection_nominated_fields, strip_h2c_upgrade,
            switches_only_to_offered_protocols,
        },
        framing::drop_bodiless_transfer_encoding,
    },
};
use moonpool_walk::{Cx, Model, Phase, Rng, Walk, sometimes};
use sozu_sim::{
    Campaign, Text,
    http1::{self, Body, End, Kind, Message, StartLine, Why},
};

/// `SOZU_KAWA_H1_SIM_SEED`, `SOZU_KAWA_H1_SIM_SEEDS` and
/// `SOZU_KAWA_H1_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "KAWA_H1",
    seeds: 1024,
    steps: 600,
};

/// Whether the parser takes the bytes 0xA0 to 0xFF. That is chosen when `kawa`
/// is compiled, and what else the command builds has a say in it: ask the
/// parser.
static TOLERANT: LazyLock<bool> = LazyLock::new(|| {
    let mut kawa = empty(Kind::Request, 32);
    fill(&mut kawa, b"GET /\xFF HTTP/1.1\r\n\r\n");
    h1::parse(&mut kawa, &mut h1::NoCallbacks);
    kawa.is_terminated()
});

const PARKED: &str = "blocks that no converter took move in the buffer";
const HALF_WRITTEN: &str = "a half-written store moves in the buffer";
const OUT_OF_ORDER: &str = "a store leaves before one that precedes it";
const PIPELINED: &str = "a message starts behind another in the buffer";
const BEHIND: &str = "a message is parsed while the one before it leaves";
const TUNNEL: &str = "a tunnel starts with bytes in the buffer";
const FRAGMENT: &str = "a store is cut in two fragments";
const WAITS: &str = "trailers wait for the last of them";
const ANSWERED: &str = "a message is dropped before all of it left";
const TOO_LARGE: &str = "an element is larger than the buffer";
const CUT: &str = "a block of data is converted in two times";
const CLOSED: &str = "a message ends with the connection";
const TRAILERS: &str = "a message ends with trailers";
const NO_HOST: &str = "a request without a Host is forwarded";
const TWO_FRAMINGS: &str = "a Transfer-Encoding overrides a Content-Length";
const EMPTY_CODING: &str = "the empty codings of a response are left out";
const NO_CONTENT: &str = "a response without content loses its Transfer-Encoding";
const NAMED: &str = "a field goes with the option that names it";
const FRAMING_NAMED: &str = "an option names the framing, which stays";
const COOKIES_NAMED: &str = "an option names the cookies";
const H2C: &str = "an upgrade to h2c is withdrawn";
const NOT_H2C: &str = "another protocol stays without h2c";
const ASKED: &str = "a request asks for another protocol";
const MANY: &str = "a request offers more protocols than are kept";
const AGREED: &str = "a response agrees to a protocol that was offered";
const NOT_OFFERED: &str = "a response names a protocol that was not offered";
const MISSPELT: &str = "a response names an offered protocol in no form of one";
const REFUSALS: [(Why, &str); 13] = [
    (Why::Method, "a method is refused"),
    (Why::Target, "a target is refused"),
    (Why::Version, "a version is refused"),
    (Why::Status, "a status is refused"),
    (Why::Reason, "a reason is refused"),
    (Why::Name, "the name of a field is refused"),
    (Why::Value, "the value of a field is refused"),
    (Why::Cookie, "a cookie is refused"),
    (Why::Hosts, "a second Host is refused"),
    (Why::Length, "a Content-Length is refused"),
    (Why::Coding, "a Transfer-Encoding is refused"),
    (Why::Size, "the size of a chunk is refused"),
    (Why::ChunkEnd, "the end of a chunk is refused"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Read one byte, a few, or all that there is room for, and parse.
    ReadOne,
    ReadSome,
    ReadAll,
    /// Convert one block, a few of which the last may be cut in two, or all.
    ConvertOne,
    ConvertSome,
    ConvertAll,
    /// Write one byte, a few, or all that is ready.
    WriteOne,
    WriteSome,
    WriteAll,
    /// Move what waits to the front of the buffer.
    Shift,
    /// Once a message has left, go on with the one behind it.
    Next,
    /// The same without waiting for it to leave, as a proxy that answers a
    /// request itself.
    Answer,
    /// The same once it is converted: what waits to leave still does.
    Behind,
    /// Once a message has left, forward what comes behind it as it is.
    Tunnel,
    /// Once the peer has sent everything, it closes the connection.
    Close,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Connected {
        kind: Kind,
        wire: Text,
        capacity: usize,
        waits: bool,
    },
    Edits(Vec<Edit>),
    Read(usize),
    Converted(usize),
    Fragmented(usize),
    Wrote(usize),
    Shifted(usize),
    Next(usize),
    Tunnel,
    Closed,
}

/// What one [`Block`] says. Two blocks of data in a row say the same as one.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Request {
        method: Text,
        target: Text,
        host: Option<Text>,
        path: Text,
        minor: u8,
    },
    Response {
        minor: u8,
        code: u16,
        status: Text,
        reason: Text,
    },
    Field(Text, Text),
    /// All the cookies of a head, in the place of the first ones.
    Cookies(Vec<(Text, Text)>),
    ChunkSize(Text),
    Data(Text),
    EndHead {
        last: bool,
    },
    EndChunk,
    EndBody {
        last: bool,
    },
}

fn push(parts: &mut Vec<Part>, part: Part) {
    match (parts.last_mut(), part) {
        (Some(Part::Data(data)), Part::Data(more)) => data.0.extend(more.0),
        (_, part) => parts.push(part),
    }
}

/// What the proxy does to a head before it forwards it.
#[derive(Clone, Debug)]
enum Edit {
    /// Remove the fields of this name.
    Drop(&'static str),
    /// Change their value.
    Set(&'static str, &'static str),
    /// Add a field, whose value `kawa` keeps in one of three kinds of `Store`.
    Add(&'static str, &'static str, u64),
    /// Remove the cookies of this name.
    Forget(&'static str),
    /// Copy them out of the buffer.
    Capture(&'static str),
    /// Add a field that names the bytes of another store: the `Host` of a
    /// request, or the status of a response.
    Quote(&'static str),
    /// Remove what the options of `Connection` name, but [`OWN`].
    Strip,
    /// Remove the offer of h2c from a request.
    Withdraw,
    /// Say that the connection closes, and that it keeps its protocol or not.
    Close { refuses_upgrade: bool },
}

/// The connection options that the proxy acts on itself.
const OWN: [&str; 3] = ["close", "keep-alive", "upgrade"];

/// What the proxy offered, for a response to agree to.
const OFFER: &str = "websocket,b,";

impl Edit {
    fn draw(rng: &mut Rng) -> Vec<Self> {
        let names = ["X-A", "Via", "Accept"];
        let values = ["", "z", "a value that is longer than the one it replaces"];
        let name = |rng: &mut Rng| *rng.pick(&names).expect("not empty");
        let value = |rng: &mut Rng| *rng.pick(&values).expect("not empty");
        let edits = rng.below(4);
        (0..edits)
            .map(|_| match rng.below(12) {
                0 => Edit::Drop(name(rng)),
                1 => Edit::Set(name(rng), value(rng)),
                2 => Edit::Add(name(rng), value(rng), rng.below(3)),
                3 => Edit::Forget(rng.pick(&["a", "b", ""]).expect("not empty")),
                4 => Edit::Capture(name(rng)),
                5 | 6 => Edit::Strip,
                7 | 8 => Edit::Withdraw,
                9 | 10 => Edit::Close {
                    refuses_upgrade: rng.chance(1, 2),
                },
                // Not one of `names`: to change a quote would change what it
                // quotes.
                _ => Edit::Quote("X-Quote"),
            })
            .collect()
    }

    /// The same edit on what the reader found.
    fn apply(&self, head: &mut Vec<Part>) {
        match self {
            Edit::Drop(dropped) => {
                head.retain(|part| !matches!(part, Part::Field(name, _) if name.is(dropped)));
            }
            Edit::Set(set, new) => {
                for part in head {
                    if let Part::Field(name, value) = part
                        && name.is(set)
                    {
                        *value = (*new).into();
                    }
                }
            }
            Edit::Add(name, value, _) => {
                head.push(Part::Field((*name).into(), (*value).into()));
            }
            Edit::Forget(forgotten) => {
                for part in head.iter_mut() {
                    if let Part::Cookies(cookies) = part {
                        cookies.retain(|(name, _)| name.0 != forgotten.as_bytes());
                    }
                }
                head.retain(|part| *part != Part::Cookies(Vec::new()));
            }
            Edit::Capture(_) => {}
            Edit::Quote(name) => {
                let quoted = match &head[0] {
                    Part::Request { host, .. } => host.clone(),
                    Part::Response { status, .. } => Some(status.clone()),
                    part => panic!("a head starts with {part:?}"),
                };
                head.extend(quoted.map(|value| Part::Field((*name).into(), value)));
            }
            Edit::Strip => strip(head),
            // A response offers nothing.
            Edit::Withdraw if matches!(head[0], Part::Response { .. }) => {}
            Edit::Withdraw => {
                head.retain(|part| !is_field(part, "http2-settings"));
                let had_h2c = listed(head, "upgrade").any(|protocol| name_of(protocol).is("h2c"));
                if had_h2c {
                    let is_kept = |protocol: &[u8]| !name_of(protocol).is("h2c");
                    replace(head, "Upgrade", is_kept, None);
                }
                // Nothing is left to ask for: neither is the option that asks.
                let is_over = had_h2c && listed(head, "upgrade").next().is_none();
                sometimes!(is_over, H2C);
                sometimes!(had_h2c && !is_over, NOT_H2C);
                let is_kept = |option: &[u8]| {
                    let option = Text::from(option);
                    !option.is("http2-settings") && !(is_over && option.is("upgrade"))
                };
                if !listed(head, "connection").all(is_kept) {
                    replace(head, "Connection", is_kept, None);
                }
            }
            Edit::Close { refuses_upgrade } => {
                if *refuses_upgrade {
                    head.retain(|part| !is_field(part, "upgrade"));
                }
                let is_kept = |option: &[u8]| {
                    let option = Text::from(option);
                    let is_told = option.is("keep-alive") || option.is("close");
                    !is_told && !(*refuses_upgrade && option.is("upgrade"))
                };
                replace(head, "Connection", is_kept, Some("close"));
            }
        }
    }
}

fn is_field(part: &Part, name: &str) -> bool {
    matches!(part, Part::Field(other, _) if other.is(name))
}

/// The elements of a list (RFC 9110 §5.6.1).
fn elements(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    let elements = list.split(|byte| *byte == b',').map(<[u8]>::trim_ascii);
    elements.filter(|element| !element.is_empty())
}

/// The elements of all the fields of this name.
fn listed<'a>(head: &'a [Part], name: &'a str) -> impl Iterator<Item = &'a [u8]> {
    let lists = head.iter().filter_map(move |part| match part {
        Part::Field(other, list) if other.is(name) => Some(elements(list)),
        _ => None,
    });
    lists.flatten()
}

/// Put one field in the place of all those of this name, with the elements to
/// keep and a last one, or none if there is nothing to say.
fn replace(head: &mut Vec<Part>, name: &str, is_kept: impl Fn(&[u8]) -> bool, last: Option<&str>) {
    let kept = listed(head, name).filter(|element| is_kept(element));
    let kept: Vec<_> = kept.chain(last.map(str::as_bytes)).collect();
    let list = Text(kept.join(&b", "[..]));
    head.retain(|part| !is_field(part, name));
    if !list.is_empty() {
        head.push(Part::Field(name.into(), list));
    }
}

/// RFC 9110 §7.6.1: an intermediary removes the fields that `Connection` names,
/// and `Connection` itself, or replaces it with its own options. Those that
/// frame the message are not for a peer to remove.
fn strip(head: &mut Vec<Part>) {
    let is_own = |option: &&[u8]| OWN.iter().any(|own| Text::from(*option).is(own));
    let mut named = Vec::new();
    head.retain_mut(|part| match part {
        Part::Field(name, list) if name.is("connection") => {
            let (own, others): (Vec<_>, Vec<_>) = elements(list).partition(is_own);
            let is_kept = !own.is_empty();
            if !others.is_empty() {
                named.extend(others.into_iter().map(|name| name.to_ascii_lowercase()));
                *list = Text(own.join(&b", "[..]));
            }
            is_kept
        }
        _ => true,
    });
    let is_named = |name: &Text| named.contains(&name.to_ascii_lowercase());
    let frames = |name: &Text| name.is("content-length") || name.is("transfer-encoding");
    head.retain(|part| match part {
        Part::Field(name, _) if frames(name) => {
            sometimes!(is_named(name), FRAMING_NAMED);
            true
        }
        Part::Field(name, _) if name.is("connection") => true,
        Part::Field(name, _) => {
            sometimes!(is_named(name), NAMED);
            !is_named(name)
        }
        Part::Cookies(_) => {
            sometimes!(is_named(&"cookie".into()), COOKIES_NAMED);
            !is_named(&"cookie".into())
        }
        _ => true,
    });
}

/// RFC 9110 §7.8: `protocol = protocol-name [ "/" protocol-version ]`.
fn name_of(protocol: &[u8]) -> Text {
    let name = protocol.split(|byte| *byte == b'/').next();
    name.unwrap_or_default().trim_ascii().into()
}

/// RFC 9110 §5.6.2.
fn is_token(text: &[u8]) -> bool {
    let is_tchar = |byte: &u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(byte);
    !text.is_empty() && text.iter().all(is_tchar)
}

/// What a head says of another protocol (RFC 9110 §7.8).
#[derive(Debug, PartialEq)]
enum Upgrade {
    /// Whether a request asks for one, and which ones it names, whether it does
    /// or not.
    Request { asks: bool, offer: Text },
    /// Whether a response names one, and none but those of [`OFFER`].
    Response { agrees: bool },
}

impl Upgrade {
    fn of(head: &[Part]) -> Self {
        if let Part::Response { .. } = head[0] {
            let is_offered = |name: Text| {
                let mut offered = elements(OFFER.as_bytes());
                offered.any(|offered| offered.eq_ignore_ascii_case(&name))
            };
            let is_protocol =
                |protocol: &[u8]| protocol.splitn(2, |byte| *byte == b'/').all(is_token);
            let named: Vec<_> = listed(head, "upgrade").collect();
            let are_offered = named.iter().all(|named| is_offered(name_of(named)));
            let are_protocols = named.iter().all(|named| is_protocol(named));
            let agrees = !named.is_empty() && are_offered && are_protocols;
            sometimes!(agrees, AGREED);
            sometimes!(!are_offered, NOT_OFFERED);
            sometimes!(are_offered && !are_protocols, MISSPELT);
            return Upgrade::Response { agrees };
        }
        let mut offer: Vec<Text> = Vec::new();
        let mut is_other = false;
        for name in listed(head, "upgrade").map(name_of) {
            is_other |= !name.is("h2c");
            let is_known = |known: &Text| known.0.eq_ignore_ascii_case(&name);
            if is_token(&name) && !name.is("h2c") && !offer.iter().any(is_known) {
                offer.push(name);
            }
        }
        sometimes!(offer.len() > MAX_UPGRADE_OFFER_NAMES, MANY);
        offer.truncate(MAX_UPGRADE_OFFER_NAMES);
        let is_named = listed(head, "connection").any(|option| Text::from(option).is("upgrade"));
        let is_new = matches!(head[0], Part::Request { minor: 1, .. });
        let asks = is_new && is_other && is_named;
        sometimes!(asks, ASKED);
        let offer = offer.into_iter().flat_map(|name| [name.0, b",".to_vec()]);
        Upgrade::Request {
            asks,
            offer: Text(offer.flatten().collect()),
        }
    }

    /// The same, as `kawa` answers it.
    fn read(head: &Kawa<Memory>) -> Self {
        if head.kind == kawa::Kind::Response {
            let agrees = switches_only_to_offered_protocols(head, OFFER.as_bytes());
            return Upgrade::Response { agrees };
        }
        let mut offer = b"what an older request offered".to_vec();
        record_upgrade_offer(head, &mut offer);
        Upgrade::Request {
            asks: requests_upgrade(head),
            offer: Text(offer),
        }
    }
}

/// The edits, as a caller of `kawa` makes them.
struct Editor<'a> {
    edits: &'a [Edit],
    /// Whether `kawa` said that the head had two framings.
    is_overridden: bool,
    /// What the edited head says of another protocol.
    upgrade: Option<Upgrade>,
}

impl<'a> Editor<'a> {
    fn new(edits: &'a [Edit]) -> Self {
        Editor {
            edits,
            is_overridden: false,
            upgrade: None,
        }
    }
}

impl ParserCallbacks<Memory> for Editor<'_> {
    fn on_content_length_overridden(&mut self, _kawa: &Kawa<Memory>) {
        assert!(!self.is_overridden, "said once");
        assert_eq!(self.upgrade, None, "said before the head is edited");
        self.is_overridden = true;
    }

    fn on_headers(&mut self, kawa: &mut Kawa<Memory>) {
        for edit in self.edits {
            let buffer = kawa.storage.mut_buffer();
            match edit {
                Edit::Strip => {
                    let is_own = |option: &[u8]| OWN.iter().any(|own| Text::from(option).is(own));
                    let is_foreign = |options: &[u8]| !keeps_connection_line(options, is_own);
                    if lists_field(kawa, b"connection", is_foreign) {
                        strip_connection_nominated_fields(kawa, is_own);
                    }
                }
                Edit::Withdraw if kawa.kind == kawa::Kind::Response => {}
                Edit::Withdraw => strip_h2c_upgrade(kawa),
                Edit::Close { refuses_upgrade } => {
                    merge_connection_options_into_close(kawa, *refuses_upgrade);
                }
                Edit::Drop(name) | Edit::Set(name, _) | Edit::Capture(name) => {
                    for block in &mut kawa.blocks {
                        let Block::Header(header) = block else {
                            continue;
                        };
                        let key = header.key.data_opt(buffer).unwrap_or_default();
                        if !key.eq_ignore_ascii_case(name.as_bytes()) {
                            continue;
                        }
                        match edit {
                            Edit::Set(_, value) => {
                                let fits = value.len() <= header.val.len();
                                let is_named = |store: &Store| store.buffer_offset().is_some();
                                let is_kept = is_named(&header.val) && fits;
                                header.val.modify(buffer, value.as_bytes());
                                assert_eq!(is_named(&header.val), is_kept, "a value is replaced");
                            }
                            Edit::Capture(_) => {
                                for store in [&mut header.key, &mut header.val] {
                                    *store = mem::replace(store, Store::Empty).capture(buffer);
                                    assert_eq!(store.buffer_offset(), None, "a captured store");
                                }
                            }
                            _ => header.elide(),
                        }
                    }
                }
                Edit::Quote(name) => {
                    let quoted = match &kawa.detached.status_line {
                        StatusLine::Request { authority, .. } => authority,
                        StatusLine::Response { status, .. } => status,
                        StatusLine::Unknown => panic!("a head without a start line"),
                    };
                    if let Store::Slice(slice) = quoted {
                        let val = Store::Detached(slice.clone());
                        let key = Store::Static(name.as_bytes());
                        kawa.push_block(Block::Header(Pair { key, val }));
                    }
                }
                Edit::Add(name, value, kept) => kawa.push_block(Block::Header(Pair {
                    key: Store::Static(name.as_bytes()),
                    val: match kept {
                        0 => Store::Static(value.as_bytes()),
                        1 => Store::from_slice(value.as_bytes()),
                        _ => Store::Shared(Rc::from(value.as_bytes()), 0),
                    },
                })),
                Edit::Forget(name) => {
                    for cookie in &mut kawa.detached.jar {
                        if cookie.key.data_opt(buffer) == Some(name.as_bytes()) {
                            cookie.elide();
                        }
                    }
                }
            }
        }
        drop_bodiless_transfer_encoding(kawa);
        self.upgrade = Some(Upgrade::read(kawa));
    }
}

/// A buffer that can be cloned, to look at what a [`Kawa`] holds without
/// touching it.
#[derive(Clone)]
struct Memory(Vec<u8>);

impl AsBuffer for Memory {
    fn as_buffer(&self) -> &[u8] {
        &self.0
    }
    fn as_mut_buffer(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

fn empty(kind: Kind, capacity: usize) -> Kawa<Memory> {
    let kind = match kind {
        Kind::Request => kawa::Kind::Request,
        Kind::Response => kawa::Kind::Response,
    };
    Kawa::new(kind, Buffer::new(Memory(vec![b'~'; capacity])))
}

fn fill(kawa: &mut Kawa<Memory>, bytes: &[u8]) {
    kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
    kawa.storage.fill(bytes.len());
}

/// End a body that ends with the connection, as Sōzu does.
fn close(kawa: &mut Kawa<Memory>) {
    kawa.push_block(Block::Flags(Flags {
        end_body: true,
        end_chunk: false,
        end_header: false,
        end_stream: true,
    }));
    kawa.parsing_phase = ParsingPhase::Terminated;
}

/// What `kawa` converted, and has yet to write.
fn converted(kawa: &Kawa<Memory>) -> Vec<u8> {
    let mut converted = Vec::new();
    for block in &kawa.out {
        if let OutBlock::Store(store) = block {
            let data = store.data(kawa.storage.buffer());
            assert_eq!(store.len(), data.len(), "the length of {store:?}");
            if let Store::Slice(slice) | Store::Detached(slice) = store {
                assert_eq!(slice.is_empty(), data.is_empty(), "{slice:?}");
            }
            converted.extend_from_slice(data);
        }
    }
    converted
}

/// All that `kawa` has yet to write.
fn rest(mut kawa: Kawa<Memory>) -> Vec<u8> {
    kawa.prepare(&mut h1::BlockConverter);
    converted(&kawa)
}

fn minor_of(version: &Version) -> u8 {
    match version {
        Version::V10 => 0,
        Version::V11 => 1,
        version => panic!("{version:?} is not HTTP/1"),
    }
}

/// What a block of `kawa` says, if it says anything.
fn part(block: &Block, kawa: &Kawa<Memory>) -> Option<Part> {
    let buffer = kawa.storage.buffer();
    let text = |store: &Store| Text::from(store.data(buffer));
    Some(match block {
        Block::StatusLine => match &kawa.detached.status_line {
            StatusLine::Request {
                version,
                method,
                uri,
                authority,
                path,
            } => Part::Request {
                method: text(method),
                target: text(uri),
                host: (!authority.is_empty()).then(|| text(authority)),
                path: text(path),
                minor: minor_of(version),
            },
            StatusLine::Response {
                version,
                code,
                status,
                reason,
            } => Part::Response {
                minor: minor_of(version),
                code: *code,
                status: text(status),
                reason: text(reason),
            },
            StatusLine::Unknown => panic!("a start line is parsed, and there is none"),
        },
        Block::Header(header) if header.is_elided() => return None,
        Block::Header(header) => Part::Field(text(&header.key), text(&header.val)),
        Block::Cookies => {
            let kept = kawa
                .detached
                .jar
                .iter()
                .filter(|cookie| !cookie.is_elided());
            let cookies: Vec<_> = kept
                .map(|cookie| (text(&cookie.key), text(&cookie.val)))
                .collect();
            if cookies.is_empty() {
                return None;
            }
            Part::Cookies(cookies)
        }
        Block::ChunkHeader(header) => Part::ChunkSize(text(&header.length)),
        Block::Chunk(chunk) => Part::Data(text(&chunk.data)),
        Block::Flags(flags) => match (flags.end_header, flags.end_chunk, flags.end_body) {
            (true, false, false) => Part::EndHead {
                last: flags.end_stream,
            },
            (false, true, false) if !flags.end_stream => Part::EndChunk,
            (false, false, true) => Part::EndBody {
                last: flags.end_stream,
            },
            _ => panic!("{flags:?} does not say what ends"),
        },
    })
}

/// What the head of `message` says. `wire` is what it was read from.
fn head_of(message: &Message, wire: &[u8]) -> Vec<Part> {
    let text = |range: &Range<usize>| Text::from(&wire[range.clone()]);
    let mut host = None;
    let mut parts = Vec::new();
    for field in &message.fields {
        let (name, value) = (text(&field.name), text(&field.value));
        if name.is("host") {
            host.get_or_insert(value);
        } else if name.is("cookie") {
            let jar = parts.iter_mut().find_map(|part| match part {
                Part::Cookies(jar) => Some(jar),
                _ => None,
            });
            match jar {
                Some(jar) => jar.extend(cookies(&value)),
                None => parts.push(Part::Cookies(cookies(&value).collect())),
            }
        } else {
            parts.push(Part::Field(name, value));
        }
    }
    let start_line = match &message.start_line {
        StartLine::Request {
            method,
            target,
            authority,
            path,
            minor,
        } => {
            let method = text(method);
            let root = if method.is("OPTIONS") { "*" } else { "/" };
            Part::Request {
                target: text(target),
                // RFC 9112 §3.2.2: the target has precedence over the field.
                host: authority.as_ref().map(text).or(host),
                path: path.as_ref().map_or(root.into(), text),
                minor: *minor,
                method,
            }
        }
        // A response has no use for a `Host`: it is left out.
        StartLine::Response {
            minor,
            status,
            reason,
        } => Part::Response {
            minor: *minor,
            code: wire[status.clone()]
                .iter()
                .fold(0, |code, digit| 10 * code + u16::from(digit - b'0')),
            status: text(status),
            reason: text(reason),
        },
    };
    parts.insert(0, start_line);
    parts
}

/// What a proxy forwards of a head.
fn forward(head: &mut Vec<Part>, edits: &[Edit]) {
    // RFC 9112 §6.3: a `Transfer-Encoding` removes the `Content-Length`, and
    // one line stands for several that agree.
    let is = |part: &Part, other| matches!(part, Part::Field(name, _) if name.is(other));
    let mut framed = head.iter().any(|part| is(part, "transfer-encoding"));
    sometimes!(
        framed && head.iter().any(|part| is(part, "content-length")),
        TWO_FRAMINGS
    );
    head.retain(|part| !is(part, "content-length") || !mem::replace(&mut framed, true));
    // RFC 9110 §5.6.1: a sender writes no empty element. `kawa` leaves out those
    // that follow the final coding of a response.
    if let Part::Response { .. } = head[0] {
        head.retain_mut(|part| match part {
            Part::Field(name, Text(codings)) if name.is("transfer-encoding") => {
                let is_coding = |byte: &u8| !b", \t".contains(byte);
                let length = codings
                    .iter()
                    .rposition(is_coding)
                    .map_or(0, |last| last + 1);
                sometimes!(length < codings.len(), EMPTY_CODING);
                codings.truncate(length);
                length > 0
            }
            _ => true,
        });
    }
    for edit in edits {
        edit.apply(head);
    }
    // RFC 9112 §6.1: a sender says no coding of a content that cannot come.
    if let Part::Response {
        code: 100..=199 | 204 | 304,
        ..
    } = head[0]
    {
        let fields = head.len();
        head.retain(|part| !is(part, "transfer-encoding"));
        sometimes!(head.len() < fields, NO_CONTENT);
    }
}

/// What follows the fields of the head.
fn body_of(message: &Message, end: End, closed: bool, wire: &[u8]) -> Vec<Part> {
    let text = |range: &Range<usize>| Text::from(&wire[range.start..range.end.min(wire.len())]);
    let last = matches!(message.body, Body::Length(0));
    let mut parts = vec![Part::EndHead { last }];
    // Returns whether all of it came.
    let data = |parts: &mut Vec<Part>, data: Range<usize>| {
        if data.start < wire.len() {
            parts.push(Part::Data(text(&data)));
        }
        data.end <= wire.len()
    };
    let start = message.body_at;
    match &message.body {
        Body::Length(0) => {}
        Body::Length(length) => {
            if data(&mut parts, start..start.saturating_add(*length)) {
                parts.push(Part::EndBody { last: true });
            }
        }
        Body::Close => {
            data(&mut parts, start..wire.len());
            if closed {
                parts.push(Part::EndBody { last: true });
            }
        }
        Body::Chunked {
            chunks,
            last,
            trailers,
        } => {
            for chunk in chunks {
                parts.push(Part::ChunkSize(text(&chunk.size)));
                data(&mut parts, chunk.data.clone());
                if chunk.is_ended {
                    parts.push(Part::EndChunk);
                }
            }
            if *last {
                parts.push(Part::EndBody { last: false });
            }
            for trailer in trailers {
                parts.push(Part::Field(text(&trailer.name), text(&trailer.value)));
            }
            if let End::At(_) = end {
                parts.push(Part::EndHead { last: true });
            }
        }
    }
    parts
}

/// The same end, with places counted from the end of `wire`.
fn from_the_end(end: End, wire: &[u8]) -> End {
    let left = |at| wire.len() - at;
    match end {
        End::At(at) => End::At(left(at)),
        End::Close => End::Close,
        End::Later { element } => End::Later {
            element: left(element),
        },
        End::Refused { element, why } => End::Refused {
            element: left(element),
            why,
        },
    }
}

/// How `kawa` says that the body of `message` ends, and how many bytes it waits
/// for: those of the body, or those of the chunk that is not whole.
fn framing(message: &Message, wire: &[u8]) -> (BodySize, usize) {
    match &message.body {
        Body::Length(length) => {
            let is_length = |field: &http1::Field| {
                wire[field.name.clone()].eq_ignore_ascii_case(b"content-length")
            };
            let size = match message.start_line {
                // RFC 9112 §6.3 rule 7: no field says that there is no body.
                StartLine::Request { .. } if !message.fields.iter().any(is_length) => {
                    BodySize::Empty
                }
                _ => BodySize::Length(*length),
            };
            let came = wire.len() - message.body_at;
            (size, length.saturating_sub(came))
        }
        // There may always be one more.
        Body::Close => (BodySize::Empty, 1),
        Body::Chunked { chunks, .. } => {
            let end = chunks.last().map_or(0, |chunk| chunk.data.end);
            (BodySize::Chunked, end.saturating_sub(wire.len()))
        }
    }
}

/// A cookie without a `=` is a value without a name.
fn cookies(line: &Text) -> impl Iterator<Item = (Text, Text)> {
    line.0.split(|byte| *byte == b';').map(|cookie| {
        let cookie = cookie.trim_ascii_start();
        match cookie.iter().position(|byte| *byte == b'=') {
            Some(at) => (cookie[..at].into(), cookie[at + 1..].into()),
            None => (Text(Vec::new()), cookie.into()),
        }
    })
}

/// [`h1::BlockConverter`], that takes a few blocks and stops.
struct Stopping<'a> {
    blocks: usize,
    /// Whether it waits for the end of a head or of trailers before it takes
    /// one of their fields, as an HTTP/2 converter does.
    waits: bool,
    /// Where to cut the data of the block it stops at, modulo its length.
    cut: Option<usize>,
    taken: &'a mut Vec<Part>,
}

impl BlockConverter<Memory> for Stopping<'_> {
    fn call(&mut self, block: Block, kawa: &mut Kawa<Memory>) -> bool {
        let is_end = |block: &Block| matches!(block, Block::Flags(flags) if flags.end_header);
        let waits = self.waits
            && matches!(block, Block::Header(_) | Block::Cookies)
            && !kawa.blocks.iter().any(is_end);
        sometimes!(waits, WAITS);
        let goes_on = self.blocks > 0;
        let block = match (block, self.cut) {
            (block, _) if waits => {
                kawa.blocks.push_front(block);
                return false;
            }
            (block, _) if goes_on => block,
            (Block::Chunk(Chunk { data }), Some(cut)) if data.len() > 1 => {
                let at = 1 + cut % (data.len() - 1);
                let (now, later) = data.split(at);
                kawa.blocks.push_front(Block::Chunk(Chunk { data: later }));
                sometimes!(true, CUT);
                Block::Chunk(Chunk { data: now })
            }
            (block, _) => {
                kawa.blocks.push_front(block);
                return false;
            }
        };
        self.blocks = self.blocks.saturating_sub(1);
        if let Some(part) = part(&block, kawa) {
            push(self.taken, part);
        }
        h1::BlockConverter.call(block, kawa) && goes_on
    }
}

/// What a message must have become, for the bytes of it that came.
struct Answer {
    end: End,
    /// Where its trailers start, if it has some.
    trailers: Option<usize>,
    /// Nothing before its head is complete.
    head: Option<Head>,
}

struct Head {
    /// Whether its two framings close the connection (RFC 9112 §6.1).
    is_overridden: bool,
    parts: Vec<Part>,
    output: Text,
    /// How the body ends, and how many bytes of its data are still to come: a
    /// caller reads both.
    body_size: BodySize,
    expects: usize,
}

struct Proxy {
    kind: Kind,
    kawa: Kawa<Memory>,
    /// All that the peer sends.
    wire: Vec<u8>,
    /// Where the message that `kawa` holds starts in it, and where what was
    /// read ends.
    from: usize,
    to: usize,
    closed: bool,
    /// Whether trailers are converted all at once.
    waits: bool,
    edits: Vec<Edit>,
    answer: Answer,
    /// What the converter took.
    taken: Vec<Part>,
    /// What waited to leave of the messages before this one, when it started.
    before: Vec<u8>,
    /// What left since then.
    written: Vec<u8>,
    /// Where delimiters stand in what leaves, counted from the same byte.
    fences: BTreeSet<usize>,
    /// Once the connection is a tunnel, how much of `wire` left.
    tunnel: Option<usize>,
}

impl Proxy {
    fn connect(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let kind = if rng.chance(1, 2) {
            Kind::Request
        } else {
            Kind::Response
        };
        let wire = Peer::send(kind, rng);
        // A buffer has to hold a head as a whole, and little more.
        let largest = largest_head(kind, &wire);
        let capacity = match rng.below(8) {
            0 => 1 + rng.index(largest).unwrap_or_default(),
            1..=3 => largest,
            4 | 5 => largest + rng.index(20).unwrap_or_default(),
            _ => 2 * largest + rng.index(200).unwrap_or_default(),
        };
        let waits = rng.chance(1, 2);
        let edits = Edit::draw(rng);
        cx.record(Event::Connected {
            kind,
            wire: wire.as_slice().into(),
            capacity,
            waits,
        });
        cx.record(Event::Edits(edits.clone()));
        Proxy {
            kind,
            kawa: empty(kind, capacity),
            wire,
            from: 0,
            to: 0,
            closed: false,
            waits,
            edits,
            answer: Answer {
                end: End::Later { element: 0 },
                trailers: None,
                head: None,
            },
            taken: Vec::new(),
            before: Vec::new(),
            written: Vec::new(),
            fences: BTreeSet::new(),
            tunnel: None,
        }
    }

    /// Ask what must have become of the message, now that other bytes came.
    fn ask(&mut self) {
        let came = &self.wire[self.from..self.to];
        let (message, end) = http1::read(self.kind, came, *TOLERANT);
        if let End::Refused { why, .. } = end {
            for (refused, site) in REFUSALS {
                sometimes!(why == refused, site);
            }
        }
        let trailers = message.as_ref().and_then(|message| match &message.body {
            Body::Chunked { trailers, .. } => Some(trailers.first()?.name.start),
            _ => None,
        });
        let head = message.map(|message| {
            let has = |name| {
                let mut names = message.fields.iter().map(|field| field.name.clone());
                names.any(|range| Text::from(&came[range]).is(name))
            };
            let is_overridden = has("transfer-encoding") && has("content-length");
            let mut parts = head_of(&message, came);
            forward(&mut parts, &self.edits);
            let upgrade = Upgrade::of(&parts);
            sometimes!(
                matches!(parts[0], Part::Request { host: None, .. }),
                NO_HOST
            );
            parts.extend(body_of(&message, end, self.closed, came));
            if let (End::At(_), Body::Chunked { trailers, .. }) = (end, &message.body) {
                sometimes!(!trailers.is_empty(), TRAILERS);
            }

            let mut kawa = empty(self.kind, came.len());
            fill(&mut kawa, came);
            let mut editor = Editor::new(&self.edits);
            h1::parse(&mut kawa, &mut editor);
            assert_eq!(editor.upgrade, Some(upgrade), "another protocol");
            assert_eq!(editor.is_overridden, is_overridden, "two framings");
            if self.closed {
                close(&mut kawa);
            }
            let (body_size, expects) = framing(&message, came);
            let waiting = kawa.storage.unparsed_data().len();
            let output = rest(kawa);

            let (copy, copy_end) = http1::read(self.kind, &output, *TOLERANT);
            let copy = copy.expect("a message is written with its whole head");
            let mut copied = head_of(&copy, &output);
            copied.extend(body_of(&copy, copy_end, self.closed, &output));
            assert_eq!(
                copied, parts,
                "what is written does not read as the message"
            );
            let is_end = match end {
                End::At(_) => copy_end == End::At(output.len()),
                End::Close => copy_end == End::Close,
                End::Later { .. } | End::Refused { .. } => matches!(copy_end, End::Later { .. }),
            };
            assert!(is_end, "{end:?} is written as {copy_end:?}");
            self.hand_over(&output, waiting);

            Head {
                is_overridden,
                parts,
                output: Text(output),
                body_size,
                expects,
            }
        });
        self.answer = Answer {
            end,
            trailers,
            head,
        };
    }

    /// Stop parsing here: `output` was written, and the `waiting` bytes that are
    /// not parsed leave as they are, with those that did not come yet.
    fn hand_over(&self, output: &[u8], waiting: usize) {
        let whole = &self.wire[self.from..];
        let handed = [output, &self.wire[self.to - waiting..]].concat();
        let [sent, got] = [whole, &handed].map(|wire| {
            let (message, end) = http1::read(self.kind, wire, *TOLERANT);
            let message = message.expect("a message with its whole head");
            let body = body_of(&message, end, self.closed, wire);
            (head_of(&message, wire), body, from_the_end(end, wire))
        });
        let (mut head, body, end) = sent;
        forward(&mut head, &self.edits);
        assert_eq!(
            got,
            (head, body, end),
            "a message whose end is forwarded as it is"
        );
    }

    fn read(&mut self, most: usize, cx: &mut Cx<'_, Self>) {
        let end = self.kawa.storage.end;
        self.kawa.make_room();
        self.moved_in_time(end - self.kawa.storage.end, cx);
        let storage = &mut self.kawa.storage;
        let coming = &self.wire[self.to..];
        let coming = &coming[..most.min(coming.len())];
        let room = storage.available_space();
        assert_eq!(storage.is_full(), room == 0, "whether the buffer is full");
        let count = storage.write(coming).expect("a buffer is written to");
        assert_eq!(count, room.min(coming.len()), "what the buffer takes");
        self.to += count;
        cx.record(Event::Read(count));
        if self.tunnel.is_none() {
            let had_head = self.answer.head.is_some();
            let mut editor = Editor::new(&self.edits);
            h1::parse(&mut self.kawa, &mut editor);
            let is_overridden = editor.is_overridden;
            self.ask();
            let head = self.answer.head.as_ref().filter(|_| !had_head);
            assert_eq!(
                is_overridden,
                head.is_some_and(|head| head.is_overridden),
                "two framings are said by the read that completes the head"
            );
        }
    }

    fn convert(&mut self, blocks: usize, cut: Option<usize>, cx: &mut Cx<'_, Self>) {
        // Nothing may leave before the head is complete.
        if self.answer.head.is_none() {
            return;
        }
        cx.record(Event::Converted(blocks.min(self.kawa.blocks.len())));
        self.kawa.prepare(&mut Stopping {
            blocks,
            waits: self.waits,
            cut,
            taken: &mut self.taken,
        });
    }

    /// Put a delimiter behind all that waits to leave.
    fn fence(&mut self) {
        self.kawa.push_delimiter();
        let waiting = converted(&self.kawa).len();
        self.fences.insert(self.written.len() + waiting);
    }

    /// Cut a store that waits to leave in two, and put a delimiter there.
    fn fragment(&mut self, cx: &mut Cx<'_, Self>) {
        let out = &mut self.kawa.out;
        let Some(at) = cx.rng().index(out.len()) else {
            return;
        };
        let len_of = |block: &OutBlock| match block {
            OutBlock::Store(store) => store.len(),
            OutBlock::Delimiter => 0,
        };
        let Some(cut) = cx.rng().index(len_of(&out[at]).saturating_sub(1)) else {
            return;
        };
        let cut = cut + 1;
        cx.record(Event::Fragmented(cut));
        sometimes!(true, FRAGMENT);
        let fence = out.range(..at).map(len_of).sum::<usize>() + cut;
        self.fences.insert(self.written.len() + fence);
        let Some(OutBlock::Store(store)) = out.remove(at) else {
            unreachable!("a delimiter has no length");
        };
        let (now, later) = store.split(cut);
        out.insert(at, OutBlock::Store(later));
        out.insert(at, OutBlock::Delimiter);
        out.insert(at, OutBlock::Store(now));
    }

    fn write(&mut self, most: usize, cx: &mut Cx<'_, Self>) {
        let ready = self.kawa.as_io_slice();
        let sizes: Vec<_> = ready.iter().map(|slice| slice.len()).collect();
        let ready: Vec<_> = ready.iter().flat_map(|slice| slice.iter()).collect();
        let went = self.written.len();
        let waiting = match self.fences.first() {
            Some(fence) => fence - went,
            None => converted(&self.kawa).len(),
        };
        assert_eq!(ready.len(), waiting, "what can be written at once");
        let count = most.min(ready.len());
        self.written.extend(ready.into_iter().take(count));
        cx.record(Event::Wrote(count));

        let end = self.kawa.storage.end;
        self.consume(count, cx);
        let mut left = count;
        for size in sizes {
            if left < size {
                sometimes!(left > 0 && self.kawa.storage.end < end, HALF_WRITTEN);
                break;
            }
            left -= size;
        }
        let first = self.kawa.out.iter().find_map(|block| match block {
            OutBlock::Store(store) => store.buffer_offset(),
            OutBlock::Delimiter => None,
        });
        sometimes!(
            count > 0 && first.is_some_and(|first| first > self.kawa.leftmost_ref()),
            OUT_OF_ORDER
        );
    }

    fn consume(&mut self, count: usize, cx: &mut Cx<'_, Self>) {
        let end = self.kawa.storage.end;
        self.kawa.consume(count);
        let went = self.written.len();
        self.fences.retain(|fence| *fence > went);
        let storage = &self.kawa.storage;
        assert!(
            storage.start == storage.head || !self.kawa.is_completed(),
            "the buffer keeps bytes that nothing names"
        );
        self.moved_in_time(end - storage.end, cx);
    }

    /// Whether the buffer moves its bytes when it has to, and only then: each
    /// move copies all of them.
    fn moved_in_time(&self, by: usize, cx: &mut Cx<'_, Self>) {
        self.moved(by, cx);
        let storage = &self.kawa.storage;
        let is_due = |start, end| {
            let is_blocked = end == storage.capacity() && self.kawa.out.is_empty();
            start > storage.capacity() / 2 || start > 0 && (start == end || is_blocked)
        };
        assert!(
            by == 0 || is_due(by, storage.end + by),
            "{by} bytes are freed too soon"
        );
        assert!(
            !is_due(storage.start, storage.end),
            "bytes are not freed in time"
        );
    }

    fn moved(&self, by: usize, cx: &mut Cx<'_, Self>) {
        if by > 0 {
            cx.record(Event::Shifted(by));
            let mut parked = self.kawa.blocks.iter().filter_map(Block::leftmost_ref);
            sometimes!(parked.next().is_some(), PARKED);
        }
    }

    /// Go on with the message behind this one. What waits to leave does so
    /// before it, or never does.
    fn next(&mut self, is_kept: bool, cx: &mut Cx<'_, Self>) {
        sometimes!(self.closed, CLOSED);
        let length = self.length();
        self.from += length;
        self.closed = false;
        self.taken.clear();
        self.edits = Edit::draw(cx.rng());
        cx.record(Event::Next(length));
        cx.record(Event::Edits(self.edits.clone()));
        sometimes!(self.from < self.to, PIPELINED);
        let went = self.written.len();
        self.written.clear();
        self.fences = mem::take(&mut self.fences)
            .into_iter()
            .filter(|_| is_kept)
            .map(|fence| fence - went)
            .collect();
        let head = self.answer.head.take();
        if is_kept {
            self.before
                .extend(head.expect("a message that ended").output.0);
            self.before.drain(..went);
        } else {
            self.before.clear();
        }

        let out = mem::take(&mut self.kawa.out);
        self.kawa.clear();
        if is_kept {
            self.kawa.out = out;
        }
        if !is_kept && self.from == self.to && cx.rng().chance(1, 2) {
            let storage = &mut self.kawa.storage;
            storage.clear();
            assert_eq!(storage.available_space(), storage.capacity(), "a clear");
        }
        // The buffer lets go of what will not leave.
        self.consume(0, cx);
        self.read(0, cx);
    }

    /// How many bytes the message takes, once it ended.
    fn length(&self) -> usize {
        match self.answer.end {
            End::At(length) => length,
            _ => self.to - self.from,
        }
    }

    /// Forward bytes that are not parsed.
    fn pass(&mut self, at: usize, most: usize, cx: &mut Cx<'_, Self>) {
        let storage = &mut self.kawa.storage;
        let mut bytes = vec![0; most.min(storage.capacity())];
        let count = storage.read(&mut bytes).expect("a buffer is read from");
        assert_eq!(count, most.min(self.to - at), "what the buffer gives");
        let passed = Text::from(&bytes[..count]);
        assert_eq!(passed, Text::from(&self.wire[at..at + count]), "a tunnel");
        cx.record(Event::Wrote(count));
        self.tunnel = Some(at + count);
        if self.kawa.storage.should_shift() {
            self.shift(cx);
        }
    }

    fn shift(&mut self, cx: &mut Cx<'_, Self>) {
        let by = self.kawa.storage.shift();
        self.kawa
            .push_left(u32::try_from(by).expect("a small buffer"));
        self.moved(by, cx);
    }

    /// Whether nothing more can come out of the connection.
    fn is_over(&self) -> bool {
        if let Some(at) = self.tunnel {
            return at == self.wire.len();
        }
        let came = self.to - self.from;
        let is_field = |block: &Block| matches!(block, Block::Header(_) | Block::Cookies);
        let mut blocks = self.kawa.blocks.iter();
        let is_converted = match self.waits {
            // Fields that nothing ends are trailers, and wait for the others.
            true => blocks.all(is_field),
            false => blocks.next().is_none(),
        };
        let went = (is_converted || self.answer.head.is_none()) && self.kawa.out.is_empty();
        went && match self.answer.end {
            End::At(_) | End::Close => false,
            End::Refused { .. } => true,
            End::Later { element } => {
                let trailers = self.answer.trailers.filter(|_| self.waits);
                let element = trailers.unwrap_or(element);
                let too_large = came - element >= self.kawa.storage.capacity();
                sometimes!(too_large, TOO_LARGE);
                too_large || self.to == self.wire.len()
            }
        }
    }
}

impl Model for Proxy {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        Self::connect(cx)
    }

    fn actions() -> &'static [Action] {
        &[
            Action::ReadOne,
            Action::ReadSome,
            Action::ReadAll,
            Action::ConvertOne,
            Action::ConvertSome,
            Action::ConvertAll,
            Action::WriteOne,
            Action::WriteSome,
            Action::WriteAll,
            Action::Shift,
            Action::Next,
            Action::Answer,
            Action::Behind,
            Action::Tunnel,
            Action::Close,
        ]
    }

    fn weight(action: Action, _phase: Phase) -> u32 {
        match action {
            Action::ReadOne | Action::ConvertOne | Action::WriteOne => 5,
            Action::ReadAll | Action::ConvertAll | Action::WriteAll | Action::Shift => 5,
            Action::ReadSome | Action::ConvertSome | Action::WriteSome => 15,
            Action::Next | Action::Close => 10,
            Action::Behind => 3,
            Action::Answer | Action::Tunnel => 1,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        if self.is_over() {
            if cx.phase() == Phase::Chaos {
                *self = Self::connect(cx);
            }
            return;
        }
        let some = |rng: &mut Rng, most| 1 + rng.index(most).unwrap_or_default();
        let most = match action {
            Action::ReadOne | Action::ConvertOne | Action::WriteOne => 1,
            Action::ReadSome | Action::WriteSome => some(cx.rng(), 60),
            Action::ConvertSome => some(cx.rng(), 8),
            _ => usize::MAX,
        };
        let is_ended = self.kawa.is_terminated() && self.tunnel.is_none();
        let is_converted = is_ended && self.kawa.blocks.is_empty();
        let left = is_ended && self.kawa.is_completed();
        match (action, self.tunnel) {
            (Action::ReadOne | Action::ReadSome | Action::ReadAll, _) => self.read(most, cx),
            (Action::WriteOne | Action::WriteSome | Action::WriteAll, Some(at)) => {
                self.pass(at, most, cx);
            }
            (Action::WriteOne | Action::WriteSome | Action::WriteAll, None) => {
                self.write(most, cx);
            }
            // Nothing should have to wait for one.
            (Action::Shift, _) if cx.phase() == Phase::Chaos => self.shift(cx),
            (Action::Shift, _) | (_, Some(_)) => {}
            (Action::ConvertOne | Action::ConvertAll, None) => self.convert(most, None, cx),
            (Action::ConvertSome, None) => {
                let cut = some(cx.rng(), 100);
                self.convert(most, Some(cut), cx);
                match cx.rng().below(4) {
                    0 => self.fence(),
                    1 => self.fragment(cx),
                    _ => {}
                }
            }
            (Action::Next, None) if left => self.next(false, cx),
            (Action::Answer, None) if is_ended => {
                sometimes!(!left, ANSWERED);
                self.next(false, cx);
            }
            (Action::Behind, None) if is_converted => {
                sometimes!(!left, BEHIND);
                self.next(true, cx);
            }
            (Action::Tunnel, None) if left => {
                cx.record(Event::Tunnel);
                let at = self.from + self.length();
                sometimes!(at < self.to, TUNNEL);
                self.tunnel = Some(at);
            }
            (Action::Close, None) => {
                let all = self.to == self.wire.len();
                if all && !self.closed && self.answer.end == End::Close {
                    cx.record(Event::Closed);
                    close(&mut self.kawa);
                    self.closed = true;
                    self.ask();
                }
            }
            (Action::Next | Action::Answer | Action::Behind | Action::Tunnel, None) => {}
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        let (kawa, end) = (&self.kawa, self.answer.end);
        let storage = &kawa.storage;
        let waiting = storage.unparsed_data();
        assert_eq!(storage.available_data(), storage.data().len());
        assert_eq!(storage.is_empty(), storage.data().is_empty());
        assert!(storage.used().ends_with(storage.data()));
        assert!(
            storage.data().ends_with(waiting),
            "bytes that left the buffer wait to be parsed"
        );
        if let Some(at) = self.tunnel {
            let came = Text::from(&self.wire[at..self.to]);
            assert_eq!(Text::from(storage.data()), came, "what is in the tunnel");
            return;
        }
        let came = &self.wire[self.from..self.to];
        assert!(
            came.ends_with(waiting),
            "what waits to be parsed is not the end of what came"
        );
        let parsed = came.len() - waiting.len();
        let phase = kawa.parsing_phase;
        let is_phase = match end {
            End::At(_) => kawa.is_terminated(),
            End::Close => kawa.is_terminated() == self.closed && kawa.is_main_phase(),
            End::Refused { .. } => kawa.is_error(),
            End::Later { .. } => {
                let in_body = self.answer.head.is_some();
                !kawa.is_terminated() && !kawa.is_error() && kawa.is_main_phase() == in_body
            }
        };
        assert!(is_phase, "{phase:?} for a message that ends {end:?}");
        assert_eq!(kawa.consumed, !self.written.is_empty(), "`Kawa::consumed`");
        let is_initial = parsed == 0 && !kawa.is_error();
        assert_eq!(kawa.is_initial(), is_initial, "whether a message started");

        let mut output = self.written.clone();
        let mut expected = self.before.clone();
        let Some(head) = &self.answer.head else {
            // A line is parsed as soon as it is whole.
            let line = waiting.windows(2).any(|bytes| bytes == b"\r\n");
            assert!(!line || kawa.is_error(), "a whole line waits in {phase:?}");
            output.extend(converted(kawa));
            assert_eq!(Text(output), Text(expected), "what is written before");
            return;
        };
        let stopped = match end {
            End::At(length) => length,
            End::Close => came.len(),
            End::Later { element } | End::Refused { element, .. } => element,
        };
        assert_eq!(parsed, stopped, "how far the message is parsed");
        assert_eq!(kawa.body_size, head.body_size, "how the body ends");
        let is_chunked = head.body_size == BodySize::Chunked;
        assert_eq!(kawa.is_streaming(), is_chunked, "whether it has chunks");
        assert_eq!(
            kawa.expects, head.expects,
            "how much of the body is missing"
        );

        // These stay for the caller once the converter took the rest of the line.
        match (&kawa.detached.status_line, &head.parts[0]) {
            (StatusLine::Request { version, .. }, Part::Request { minor, .. }) => {
                assert_eq!(minor_of(version), *minor);
            }
            (
                StatusLine::Response { version, code, .. },
                Part::Response {
                    minor, code: read, ..
                },
            ) => assert_eq!((minor_of(version), code), (*minor, read)),
            (line, _) => panic!("{line:?} for a {:?}", self.kind),
        }

        let mut found = self.taken.clone();
        let mut jar = false;
        for block in &kawa.blocks {
            let again = matches!(block, Block::Cookies) && mem::replace(&mut jar, true);
            if let (false, Some(part)) = (again, part(block, kawa)) {
                push(&mut found, part);
            }
        }
        assert_eq!(found, head.parts, "what was parsed");

        output.extend(rest(kawa.clone()));
        expected.extend(&head.output.0);
        assert_eq!(Text(output), Text(expected), "what is written");
    }

    fn converged(&self) -> Result<(), String> {
        if self.is_over() {
            return Ok(());
        }
        Err("a message is stuck".to_owned())
    }

    fn sometimes_sites() -> &'static [&'static str] {
        static SITES: LazyLock<Vec<&str>> = LazyLock::new(|| {
            let mut sites = vec![
                PARKED,
                HALF_WRITTEN,
                OUT_OF_ORDER,
                PIPELINED,
                BEHIND,
                TUNNEL,
                FRAGMENT,
                WAITS,
                ANSWERED,
                TOO_LARGE,
                CUT,
                CLOSED,
                TRAILERS,
                NO_HOST,
                TWO_FRAMINGS,
                EMPTY_CODING,
                NO_CONTENT,
                NAMED,
                FRAMING_NAMED,
                COOKIES_NAMED,
                H2C,
                NOT_H2C,
                ASKED,
                MANY,
                AGREED,
                NOT_OFFERED,
                MISSPELT,
            ];
            sites.extend(REFUSALS.map(|(_, site)| site));
            sites
        });
        &SITES
    }

    fn describe(&self) -> String {
        let storage = &self.kawa.storage;
        let parser = http1::parser(*TOLERANT, h1::selected_scanner());
        format!(
            "{parser}\n\
            bytes {}..{} of {:?}\n{:?}, in a buffer of {} bytes: {}, {}, {}\n\
            {:?}\nblocks {:?}\nout {:?}\nwritten {:?}",
            self.from,
            self.to,
            Text(self.wire.clone()),
            self.kawa.parsing_phase,
            storage.capacity(),
            storage.start,
            storage.head,
            storage.end,
            self.answer.end,
            self.kawa.blocks,
            self.kawa.out,
            Text(self.written.clone()),
        )
    }
}

/// Writes what a peer sends. A piece "longer than a block" is one that a vector scan
/// reads in several blocks of 16 bytes, and a byte that ends it stands behind the
/// first of them.
struct Peer<'a> {
    rng: &'a mut Rng,
    kind: Kind,
    odd: Odd,
    /// Where the piece that comes next goes.
    place: Place,
    wire: Vec<u8>,
}

/// Which pieces are ones that nobody should write.
enum Odd {
    Never,
    /// One in a message, behind this many others of the same place. What comes
    /// after a piece that is refused is not read, so one says more than two.
    Once(Place, u64),
    /// One in ten.
    Often,
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    StartLine,
    /// The value of a `Content-Length` or of a `Transfer-Encoding`.
    Framing,
    Fields,
    Body,
    /// No piece: a byte of the head, or of the whole message.
    Byte,
}

impl Odd {
    fn once(rng: &mut Rng) -> Self {
        let pieces = [
            (Place::StartLine, 5),
            (Place::Framing, 2),
            (Place::Fields, 16),
            (Place::Body, 8),
            (Place::Byte, 2),
        ];
        let (place, most) = *rng.pick(&pieces).expect("not empty");
        Odd::Once(place, rng.below(most))
    }
}

impl Peer<'_> {
    /// One to four messages, one behind the other.
    fn send(kind: Kind, rng: &mut Rng) -> Vec<u8> {
        let mood = rng.below(4);
        let mut peer = Peer {
            odd: if mood == 0 { Odd::Never } else { Odd::Often },
            rng,
            kind,
            place: Place::StartLine,
            wire: Vec::new(),
        };
        for _ in 0..=peer.rng.below(4) {
            if mood > 1 {
                peer.odd = Odd::once(peer.rng);
            }
            let from = peer.wire.len();
            peer.head();
            peer.bend(from);
            let is_last = !peer.body(from);
            peer.bend(from);
            if is_last {
                break;
            }
        }
        if peer.rng.chance(1, 8) {
            let sent = peer.rng.index(peer.wire.len());
            peer.wire.truncate(sent.unwrap_or_default());
        }
        peer.wire
    }

    fn is_odd(&mut self) -> bool {
        match &mut self.odd {
            Odd::Never => false,
            Odd::Once(place, _) if *place != self.place => false,
            Odd::Once(_, before) => match before.checked_sub(1) {
                Some(fewer) => {
                    *before = fewer;
                    false
                }
                None => {
                    self.odd = Odd::Never;
                    true
                }
            },
            Odd::Often => self.rng.chance(1, 10),
        }
    }

    fn pick<'a>(&mut self, usual: &[&'a str], odd: &[&'a str]) -> &'a str {
        let pieces = if self.is_odd() { odd } else { usual };
        self.rng.pick(pieces).expect("not empty")
    }

    fn put(&mut self, usual: &[&str], odd: &[&str]) {
        let piece = self.pick(usual, odd);
        self.wire.extend_from_slice(piece.as_bytes());
    }

    fn end_line(&mut self) {
        self.put(&["\r\n"], &["", "\n", "\r", " \r\n", "\r\r\n"]);
    }

    /// Mostly nothing or a few bytes, sometimes more than a buffer holds.
    fn size(&mut self) -> usize {
        let most = self.rng.pick(&[1, 20, 20, 300]).expect("not empty");
        self.rng.index(*most).unwrap_or_default()
    }

    fn head(&mut self) {
        self.place = Place::StartLine;
        let version = self.pick(
            &["HTTP/1.1", "HTTP/1.1", "HTTP/1.0"],
            &["HTTP/1.2", "HTTP/2", "http/1.1", "HTTP/1.", "HTTP/1.10"],
        );
        match self.kind {
            Kind::Request => {
                self.put(
                    &[
                        "GET /",
                        "POST /a?b=c#d",
                        "PUT http://a?b",
                        "GET http://u:p@a:80/b",
                        "GET http:///b",
                        "M-SEARCH ://a",
                        "OPTIONS *",
                        "options http://a",
                        "CONNECT a:443",
                        "connect /",
                        "BASELINE-CONTROL /a/target/longer/than/a/block",
                    ],
                    &[
                        " /",
                        "GET ",
                        "GET  /",
                        "G(T /",
                        "GET\t/",
                        "GET *",
                        "GET a",
                        "GET http:/a",
                        "GÉT /é",
                        "GET /\u{7f}",
                        "GET /a/target/longer/than/a/block\u{7f}",
                        "A-METHOD-LONGER-THAN-A-BLOCK( /",
                    ],
                );
                self.put(&[" "], &["", "  ", "\t"]);
                self.put(&[version], &[""]);
            }
            Kind::Response => {
                self.put(&[version], &[""]);
                self.put(&[" "], &["", "  ", "\t"]);
                self.put(
                    &[
                        "200 OK",
                        "200 OK",
                        "404 Not\tFound",
                        "999 ",
                        "099 x",
                        "100 Continue",
                        "204 ",
                        "304 x",
                        "200 A reason longer than a block",
                    ],
                    &[
                        "200",
                        "20 OK",
                        "2000 OK",
                        "+20 OK",
                        "2é",
                        "200 é",
                        "200 \u{7f}",
                        "200 A reason longer than a block\u{7f}",
                    ],
                );
            }
        }
        self.end_line();
        self.place = Place::Fields;
        for (name, value) in self.fields() {
            self.field(name, &value);
        }
        self.end_line();
    }

    fn fields(&mut self) -> Vec<(&'static str, String)> {
        let mut fields = Vec::new();
        let hosts = match self.rng.below(16) {
            0 | 1 => 0,
            2 | 3 if !matches!(self.odd, Odd::Never) => 2,
            _ => 1,
        };
        for _ in 0..hosts {
            let host = self.pick(&["a", "a:80", "", "[::1]"], &["é", "a b"]);
            fields.push(("Host", host.to_owned()));
        }
        self.place = Place::Framing;
        if self.rng.chance(1, 2) {
            let length = self.size();
            let odd = [
                "",
                "+5",
                "5,5",
                "5 5",
                "0x5",
                "-1",
                "5é",
                "18446744073709551615",
                "18446744073709551616",
            ];
            for _ in 0..=usize::from(self.rng.chance(1, 4)) {
                let usual = [length.to_string(), format!("{length:04}")];
                let value = self.pick(&[&usual[0], &usual[1]], &odd);
                fields.push(("Content-Length", value.to_owned()));
            }
        }
        if self.rng.chance(1, 2) {
            if self.rng.chance(1, 4) {
                let coding = self.pick(&["gzip", ""], &["chunked", ","]);
                fields.push(("transfer-encoding", coding.to_owned()));
            }
            let coding = self.pick(
                &[
                    "chunked",
                    "chunked",
                    "gzip, chunked",
                    "CHUNKED",
                    ",chunked",
                    "chunked\t,chunked",
                ],
                &[
                    "",
                    "chunked,",
                    "chunked, ,",
                    "gzip",
                    "chunked;a",
                    "xchunked",
                    "chunke",
                ],
            );
            fields.push(("Transfer-Encoding", coding.to_owned()));
        }
        self.place = Place::Fields;
        for _ in 0..self.rng.below(3) {
            let mut line = String::new();
            for _ in 0..=self.rng.below(3) {
                line += self.pick(
                    &[
                        "a=1",
                        "a=1",
                        "b=2 3",
                        "c",
                        "=d",
                        "e==",
                        "",
                        "a=\"f\"",
                        "a-name-longer-than-a-block=a value longer than a block",
                    ],
                    &[
                        "a\t",
                        "é=é",
                        "\u{7f}",
                        "a\r",
                        "a-name-longer-than-a-block\t=1",
                        "a=a value longer than a block\u{7f}",
                    ],
                );
                line += self.pick(&["; ", ";", ";\t ", ""], &[" ", "\t"]);
            }
            fields.push(("Cookie", line));
        }
        for _ in 0..self.rng.below(4) {
            let name = self.pick(
                &["X-A", "x-a", "Via", "\"/\"", "X-A-Name-Longer-Than-A-Block"],
                &["", "X A", "X@", "é", "X-A-Name-Longer-Than-A-Block@"],
            );
            let value = self.pick(
                &[
                    "",
                    "g",
                    "h, i",
                    "j\tk  l",
                    "a long value, to widen the head",
                ],
                &[
                    "é",
                    "\u{7f}",
                    "m\rn",
                    "o\np",
                    "a value longer than a block\u{7f}",
                ],
            );
            fields.push((name, value.to_owned()));
        }
        if self.rng.chance(1, 4) {
            self.upgrade(&mut fields);
        }
        for last in (1..fields.len()).rev() {
            let other = self.rng.index(last + 1).expect("not empty");
            fields.swap(last, other);
        }
        fields
    }

    /// What says how the connection goes on.
    fn upgrade(&mut self, fields: &mut Vec<(&'static str, String)>) {
        const OPTIONS: [&str; 12] = [
            "Upgrade",
            "upgrade",
            "close",
            "Keep-Alive",
            "HTTP2-Settings",
            "x-a",
            "VIA",
            "cookie",
            "Content-Length",
            "transfer-encoding",
            "host",
            "",
        ];
        const PROTOCOLS: [&str; 11] = [
            "websocket",
            "WebSocket/13",
            "b/",
            "b/1/2",
            "h2c",
            "H2C/1 ",
            "h2c-14",
            "TLS/1.0, b",
            "",
            "c,d,e,f,g,h",
            "i /1",
        ];
        let lists = [
            (
                "Connection",
                &OPTIONS[..],
                &["a b", "connection", "\"x-a\""][..],
            ),
            (
                "Upgrade",
                &PROTOCOLS[..],
                &["\"h2c\"", "h2c;q=1", "/1", "é"][..],
            ),
        ];
        // One line with one element, more often than not.
        let lines = [0, 1, 1, 1, 2];
        let sizes = [0, 1, 1, 1, 1, 2, 3, 4];
        for (name, usual, odd) in lists {
            for _ in 0..*self.rng.pick(&lines).expect("not empty") {
                let mut list = String::new();
                for _ in 0..*self.rng.pick(&sizes).expect("not empty") {
                    list += self.pick(usual, odd);
                    list += self.pick(&[",", ", ", " ,\t"], &[" "]);
                }
                fields.push((name, list));
            }
        }
        if self.rng.chance(1, 4) {
            fields.push(("HTTP2-Settings", "AAMAAABkAARAAAAAAAIAAAAA".to_owned()));
        }
    }

    fn field(&mut self, name: &str, value: &str) {
        self.wire.extend_from_slice(name.as_bytes());
        self.put(&[":"], &["", " :", "::", ";"]);
        self.put(&[" ", " ", "", "\t  "], &["\r\n ", "\0"]);
        self.wire.extend_from_slice(value.as_bytes());
        self.put(&["", "", "", " \t"], &["\u{7f}"]);
        self.end_line();
    }

    /// The body that the head announces. Returns whether another message can
    /// come behind it.
    fn body(&mut self, from: usize) -> bool {
        self.place = Place::Body;
        let head = &self.wire[from..];
        let (message, _) = http1::read(self.kind, head, *TOLERANT);
        match message.map(|message| message.body) {
            Some(Body::Length(length)) => {
                self.data(length.min(400));
                true
            }
            Some(Body::Chunked { .. }) => {
                self.chunks();
                true
            }
            Some(Body::Close) | None => {
                let size = self.size();
                self.data(size);
                false
            }
        }
    }

    fn chunks(&mut self) {
        for _ in 0..self.rng.below(5) {
            let size = 1 + self.size();
            let usual = [
                format!("{size:x}"),
                format!("{size:X}"),
                format!("{size:03x}"),
            ];
            self.put(
                &[&usual[0], &usual[1], &usual[2]],
                &["", "g", "-1", "10000000000000000"],
            );
            self.put(&["\r\n"], &["", "\n", " \r\n", ";a=b\r\n"]);
            self.data(size);
            self.put(&["\r\n"], &["", "\n", "a\r\n"]);
        }
        self.put(&["0", "0", "000"], &["", "0;a", "00x"]);
        self.end_line();
        for _ in 0..self.rng.below(3) {
            let name = self.pick(&["X-A", "Cookie", "Content-Length"], &["", "X A"]);
            let value = self.pick(&["", "a", "a=1; b=2 "], &["é", "\u{7f}"]);
            self.field(name, value);
        }
        self.end_line();
    }

    /// Bytes that name their place, and some that a parser stops at.
    fn data(&mut self, size: usize) {
        for at in 0..size {
            let byte = match self.rng.below(16) {
                0 => *self.rng.pick(b"\r\n\0\xFF").expect("not empty"),
                _ => b'a' + (at % 26) as u8,
            };
            self.wire.push(byte);
        }
    }

    /// Maybe change, add or remove one byte of what was written since `from`.
    fn bend(&mut self, from: usize) {
        self.place = Place::Byte;
        if !self.is_odd() {
            return;
        }
        let Some(at) = self.rng.index(self.wire.len() - from) else {
            return;
        };
        let at = from + at;
        let byte = self.rng.pick(b"\r\n\0 \t:;,=/@0a\x7F\x9F\xA0\xFF");
        let byte = *byte.expect("not empty");
        match self.rng.below(3) {
            0 => self.wire[at] = byte,
            1 => self.wire.insert(at, byte),
            _ => {
                self.wire.remove(at);
            }
        }
    }
}

fn largest_head(kind: Kind, wire: &[u8]) -> usize {
    let (mut largest, mut from) = (1, 0);
    loop {
        let (message, end) = http1::read(kind, &wire[from..], *TOLERANT);
        largest = largest.max(message.map_or(0, |message| message.body_at));
        match end {
            End::At(length) => from += length,
            _ => return largest,
        }
    }
}

fn walk() -> Walk<Proxy> {
    // No message and nothing to crash: every step is one of the actions. A
    // settle round reads, converts and writes at least once, so this many are
    // enough for the longest wire in the smallest buffer.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(5_000)
}

#[test]
fn kawa_h1_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn kawa_h1_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}

/// The feature of this crate reaches the parser, whatever else is built.
#[test]
fn the_parser_is_as_tolerant_as_asked() {
    if cfg!(feature = "tolerant-http1-parser") {
        assert!(*TOLERANT, "the parser refuses the bytes 0xA0 to 0xFF");
    }
}

/// So does the other one. A processor without SSE4.2 walks the scalar scan twice,
/// which `KAWA_REQUIRE_SIMD` refuses: CI sets it, as for the tests of `kawa`.
///
/// TO SEE THIS RED: empty the list of the feature `simd` in the `Cargo.toml` of this
/// crate, on a processor with SSE4.2. Measured on 2026-12-28: `left: false`,
/// `right: true`.
#[cfg(all(feature = "simd", target_arch = "x86_64"))]
#[test]
fn the_parser_scans_as_asked() {
    let has_sse42 = std::is_x86_feature_detected!("sse4.2");
    assert_eq!(h1::selected_scanner() == "sse4.2", has_sse42);
    assert!(
        has_sse42 || std::env::var_os("KAWA_REQUIRE_SIMD").is_none(),
        "KAWA_REQUIRE_SIMD is set, and there is no vector scan here"
    );
}
