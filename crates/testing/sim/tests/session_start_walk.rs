//! A random walk ([`moonpool_walk`]) over the beginning of HTTP and HTTPS sessions, from
//! the accept to the first answer: [`HttpProxy`], [`HttpsProxy`] and their sessions run as
//! in a worker, on a network held in memory ([`sozu_runtime_moonpool::net`]). The walk plays the
//! clients, their backend, the event loop and the clock.
//!
//! Before its first request a session may wait for a PROXY header, then for the handshake
//! of TLS, or for the first bytes that tell HTTP/2 from HTTP/1.1. Each of these stages
//! gives the next one its socket, its timer and what it knows of the client.
//!
//! # What must hold
//!
//! 1. **Stages.** Once no event is left, a session is in the stage that the bytes of its
//!    client call for, and it read all of them. It is never ahead of them. It is behind
//!    them in one case: it stays in the handshake as long as its client has no room for the
//!    end of it, and only then.
//! 2. **Nothing is lost on the way.** However its bytes are cut, a client gets the answer
//!    to its request. The backend is called once, after the head of the request, and it is
//!    told the addresses that the PROXY header gives.
//! 3. **A wrong beginning** closes the session, at the first byte that shows it, and never
//!    reaches the backend. The client is told why where its protocol has a word for it: an
//!    alert of TLS, or a page of HTTP/1.1. A TLS connection that breaks later, on a damaged
//!    record or on an alert of the client, closes the session as well, whatever was under
//!    way.
//! 4. **Time.** A client without a request has `request_timeout`. That time runs from the
//!    accept, or from the end of the handshake, whatever comes before the request. The
//!    handshake ends once Sōzu wrote all of it: until then the first of these times runs. The
//!    session stays longer only for its last word: a page that its client takes slowly, or
//!    what the client still sends behind that page.
//! 5. **A session closes for a reason**: a client that left, that was wrong or that was
//!    late, a connection that broke, a pool without buffers, or a worker that stops.
//! 6. **Accounts.** Buffers, tokens, connections and gauges follow the sessions after
//!    every call, and each counter tells what happened, once.
//! 7. **No work for nothing.** A session with nothing to do sleeps, and none turns without
//!    an end.
//!
//! # What is wanted, though a client may not like it
//!
//! A PROXY header that names nobody (`LOCAL`, or no address) closes an HTTP or HTTPS
//! session. A client that is told of its mistake by an alert is told once: Sōzu does not
//! wait for room. An idle client of HTTP/2 is closed at its time without a `GOAWAY`.
//!
//! With HTTP/1.1, Sōzu opens nothing that comes behind a request before it has answered it,
//! so it learns only then that the connection broke. A session that has ended its side
//! drops what its client still sends, whatever it is.
//!
//! A client of TLS 1.3 that has no room for its tickets waits for its answer until it makes
//! some. When its time ends before, it is closed without a word, though it asked in time.
//! The sockets of Linux always have room for them.
//!
//! # What it does not see
//!
//! What comes after the first answer. `websocket_pipe_walk` has the upgrade to WebSocket.

use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    fmt::{self, Write},
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    ops::RangeInclusive,
    rc::Rc,
    time::Duration,
};

use moonpool_walk::{Cx, Model, Phase as Part, Rng, Walk, sometimes};
use rustls::{
    AlertDescription, Error, NamedGroup, SupportedProtocolVersion,
    version::{TLS12, TLS13},
};
use sozu_command_lib::proto::command::{
    AddCertificate, CertificateAndKey, Cluster, HttpListenerConfig, HttpsListenerConfig, PathRule,
    RequestHttpFrontend, TlsVersion,
};
use sozu_proto::{
    AcceptError, Protocol, ProxyConfiguration, Token,
    backends::{Backend, BackendMap},
    clock,
    http::HttpProxy,
    https::HttpsProxy,
    metrics::names,
    pool::Pool,
    server::{ListenToken, SessionManager},
    turn::SharedSession,
};
use sozu_runtime_moonpool::net::{ConnectionId, Ending, Phase, SimNetwork};
use sozu_sim::{
    Campaign, Speech, Text,
    event_loop::{self, Cause, EventLoop},
    hpack,
    http1::{End, Kind},
    http2::{self, Content, Frame, Limits},
    message::{Message, Start},
    opening::{LOCAL, PROXY, client_hello, proxy_header, sized},
    tls::{Brings, CERTIFICATE, HOST, KEY, Offer, TlsClient},
};

/// `SOZU_SESSION_START_SIM_SEED`, `SOZU_SESSION_START_SIM_SEEDS` and
/// `SOZU_SESSION_START_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "SESSION_START",
    seeds: 1_000,
    steps: 300,
};

/// How many sessions may be open at once.
const SESSIONS: usize = 4;

/// The resolution of the timers of a worker.
const TICK: Duration = Duration::from_millis(100);

/// The other timeouts of a listener. They matter once a backend is called, and are longer
/// than anything before.
const LONG: Duration = Duration::from_secs(30);

/// How long Sōzu waits for a client of HTTP/2 to acknowledge its settings
/// (`SETTINGS_ACK_TIMEOUT`, `crates/proto/src/protocol/mux/h2.rs`).
const SETTINGS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long it has after that to read what already waits in the socket, where the
/// acknowledgement may be (`SETTINGS_ACK_READ_TIME`, same file).
const SETTINGS_READ_TIME: Duration = Duration::from_secs(1);

/// How long a client of HTTP/2 has to take its answer once the worker stops
/// (`h2_graceful_shutdown_deadline_seconds`).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How HTTP/2 begins (RFC 9113, section 3.4).
const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

const CLUSTER: &str = "cluster";
const BACKEND: (Ipv4Addr, u16) = (Ipv4Addr::new(10, 0, 0, 1), 80);

/// What the listeners of a seed offer in their TLS, by the names of `rustls` and of Sōzu.
const X25519: (NamedGroup, &str) = (NamedGroup::X25519, "X25519");
const P256: (NamedGroup, &str) = (NamedGroup::secp256r1, "P-256");
const P384: (NamedGroup, &str) = (NamedGroup::secp384r1, "P-384");

/// What a session waits for. It goes through these in order, without those that its
/// listener has no use for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    /// The PROXY header.
    Header,
    /// The end of the handshake of TLS.
    Handshake,
    /// Enough bytes to tell HTTP/2 from HTTP/1.1.
    Sniff,
    /// A request, then everything that comes behind.
    Http,
}

/// A listener.
struct Service {
    address: SocketAddr,
    listener: Token,
    /// Whether its clients begin with a PROXY header.
    header: bool,
    /// Whether it takes HTTP/2 in the clear beside HTTP/1.1.
    sniffs: bool,
    tls: Option<Tls>,
}

/// What a listener takes in a ClientHello.
#[derive(Debug)]
struct Tls {
    versions: Vec<&'static SupportedProtocolVersion>,
    groups: Vec<(NamedGroup, &'static str)>,
    protocols: Vec<&'static str>,
    only_http2: bool,
}

/// What comes of a ClientHello.
struct Verdict {
    /// Whether the listener first asks for another one, with the key that it wants.
    retries: bool,
    /// The protocol that both sides choose.
    protocol: Result<Option<&'static str>, Fault>,
}

impl Tls {
    fn judge(&self, offer: &Offer) -> Verdict {
        let refuse = |alert| Verdict {
            retries: false,
            protocol: Err(Fault::Offer(alert)),
        };
        let mut versions = [&TLS13, &TLS12].into_iter();
        let is_common =
            |version: &_| offer.versions.contains(version) && self.versions.contains(version);
        let Some(version) = versions.find(is_common) else {
            return refuse(AlertDescription::ProtocolVersion);
        };
        // The strongest curve, then the one that the client prefers.
        let groups = offer.groups.iter();
        let groups = groups.filter(|group| self.groups.iter().any(|(name, _)| name == *group));
        let Some(group) = groups.min_by_key(|group| **group != P384.0) else {
            return refuse(AlertDescription::HandshakeFailure);
        };
        let common = |protocol: &&&str| offer.protocols.contains(*protocol);
        let protocol = self.protocols.iter().find(common).copied();
        Verdict {
            retries: version == &TLS13 && *group != offer.groups[0],
            protocol: match protocol {
                None if !offer.protocols.is_empty() => {
                    Err(Fault::Offer(AlertDescription::NoApplicationProtocol))
                }
                _ if self.only_http2 && protocol != Some("h2") => Err(Fault::OnlyHttp2),
                _ => Ok(protocol),
            },
        }
    }
}

/// The first thing that a client does wrong.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// A PROXY header that is broken, or missing.
    Header,
    /// A PROXY header that names nobody.
    Nobody,
    /// Anything but TLS.
    NotTls,
    /// A ClientHello that has nothing in common with the listener.
    Offer(AlertDescription),
    /// A damaged end of its handshake.
    Finished,
    /// It does not trust the certificate, and says so.
    Distrust,
    /// No HTTP/2, where the listener takes nothing else.
    OnlyHttp2,
    /// Anything but the version of HTTP that both sides agreed on.
    NotHttp,
    /// A record that is damaged on its way, behind the handshake.
    Damage,
    /// An alert behind the handshake: it heard something that was damaged.
    Alarm,
}

/// What a client hears before its session closes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Told {
    Nothing,
    /// The alert that says why the handshake failed.
    Alert(AlertDescription),
    /// A page that Sōzu wrote.
    Page(u16),
    /// What the backend answers.
    Answer,
    /// Anything but an answer. HTTP/2 lets a proxy close without a word on a client that
    /// does not begin as it should (RFC 9113, section 3.4).
    NoAnswer,
    /// Whatever it is, the client does not listen any more.
    Anything,
}

impl Fault {
    /// The last stage that the session of such a client sees.
    fn stage(self) -> Stage {
        match self {
            Fault::Header | Fault::Nobody => Stage::Header,
            Fault::NotHttp | Fault::Damage | Fault::Alarm => Stage::Http,
            _ => Stage::Handshake,
        }
    }

    /// Whether it ends the connection at once, whatever was under way (RFC 8446,
    /// section 6.2).
    fn breaks(self) -> bool {
        matches!(self, Fault::Damage | Fault::Alarm)
    }

    fn told(self, http2: bool) -> Told {
        match self {
            Fault::Header | Fault::Nobody | Fault::Distrust | Fault::OnlyHttp2 => Told::Nothing,
            Fault::NotTls => Told::Alert(AlertDescription::DecodeError),
            Fault::Offer(alert) => Told::Alert(alert),
            Fault::Finished | Fault::Damage => Told::Alert(AlertDescription::BadRecordMac),
            Fault::Alarm => Told::Anything,
            Fault::NotHttp if http2 => Told::NoAnswer,
            Fault::NotHttp => Told::Page(400),
        }
    }

    /// The counters that tell of it.
    fn counters(self, secure: bool) -> &'static [&'static str] {
        match self {
            Fault::Header => &[names::proxy_protocol::ERRORS],
            Fault::Nobody if secure => &[names::https::UPGRADE_EXPECT_FAILED],
            Fault::Nobody => &[names::http::UPGRADE_EXPECT_FAILED],
            Fault::NotTls => &["tls.handshake.failed.invalid_message"],
            Fault::Offer(AlertDescription::NoApplicationProtocol) => {
                &["tls.handshake.failed.no_alpn"]
            }
            Fault::Offer(_) => &["tls.handshake.failed.peer_incompatible"],
            Fault::Finished | Fault::Damage => &["tls.handshake.failed.decrypt_error"],
            Fault::Distrust | Fault::Alarm => &["tls.handshake.failed.alert_received"],
            Fault::OnlyHttp2 => &[
                names::https::ALPN_REJECTED_HTTP11_DISABLED,
                names::https::UPGRADE_HANDSHAKE_FAILED,
            ],
            Fault::NotHttp => &[],
        }
    }
}

/// What a client says over HTTP, one after the other.
#[derive(Debug)]
enum Word {
    /// The preface of HTTP/2, and the settings of the client.
    Greeting,
    /// Something that the listener cannot take for the start of HTTP.
    Nonsense(Vec<u8>),
    Request,
    /// Its next word, whose end is damaged on its way.
    Damaged,
    /// The alert of a client that heard something damaged. It hears nothing any more.
    Alarm,
}

/// The backend, as the proxy called it for one client. It accepts, reads the request and
/// answers it.
#[derive(Debug)]
struct Dialed {
    id: ConnectionId,
    heard: Vec<u8>,
    answer: Vec<u8>,
    sent: usize,
}

struct Client {
    who: usize,
    id: ConnectionId,
    service: usize,
    /// The two ends of its connection, or those that its PROXY header names.
    source: SocketAddr,
    destination: SocketAddr,
    /// What it has to send in the clear: its PROXY header, and all the rest without TLS.
    clear: Vec<u8>,
    /// What it has to send behind it.
    tls: Option<TlsClient>,
    words: VecDeque<Word>,
    /// The first bytes that it says over HTTP in the clear.
    first: Vec<u8>,
    /// Whether the proxy speaks HTTP/2 with it.
    http2: bool,
    /// Whether it says everything as soon as it may. Another one says a word once
    /// everything before it left.
    eager: bool,
    /// Whether it waits for the settings of the proxy before its request.
    patient: bool,
    /// Whether it takes the certificate of the proxy.
    trusts: bool,
    /// Whether the end of its handshake is damaged on its way.
    spoils: bool,
    /// Whether it stopped in the middle of what it has to say, for some time.
    pauses: bool,
    /// The size of the bodies of its request and of the answer.
    bodies: (usize, usize),

    // Where something ends in all that it sends, once that is known.
    header: usize,
    handshake: Option<usize>,
    greeting: Option<usize>,
    settings: Option<usize>,
    head: Option<usize>,
    request: Option<usize>,
    /// All of these, and the other places where a piece may end.
    marks: Vec<usize>,

    /// What it does wrong. The proxy cannot know before it has as many bytes as the start
    /// of the range, and knows when it has as many as its end.
    fault: Option<(Fault, RangeInclusive<usize>)>,
    /// What the listener will hold against its last ClientHello, or against the protocol
    /// that both sides chose.
    pending: Option<Fault>,

    sent: usize,
    received: usize,
    heard: Vec<u8>,
    /// Why its TLS went no further.
    refusal: Option<Error>,
    ended: bool,
    reset: bool,
    backend: Option<Dialed>,
}

/// What came of HTTP to a client.
#[derive(Debug, Default)]
struct Heard {
    /// A status, what there is of the body, and whether it is whole.
    response: Option<(u16, Text, bool)>,
    settings: bool,
}

impl Heard {
    fn read(bytes: &[u8], http2: bool) -> Self {
        let mut heard = Heard::default();
        let message = match http2 {
            false => {
                let (message, _) = Message::of_http1(Kind::Response, bytes, false, false);
                message
            }
            true => {
                let limits = Limits {
                    size: 65_536,
                    fields: 100,
                };
                let mut reader = http2::Reader::new(Kind::Response, limits);
                let mut left = bytes;
                while let Some((frame, size)) = Frame::read(left) {
                    reader.take(&frame).expect("a frame that a client takes");
                    match frame.content().expect("a frame that a client reads") {
                        Content::Settings(_) if !frame.has(http2::ACK) => heard.settings = true,
                        _ => {}
                    }
                    left = &left[size..];
                }
                let stream = reader.streams.remove(&1);
                stream.map(|stream| stream.message).unwrap_or_default()
            }
        };
        heard.response = message.heads.last().map(|head| match head.start {
            Start::Response(status) => (status, message.body.clone(), message.is_whole),
            Start::Request { .. } => unreachable!("it reads responses"),
        });
        heard
    }
}

/// A client says and hears the same bytes in two runs of a seed, whatever TLS makes of
/// them: only their number goes to the log.
impl Client {
    fn new(
        (who, id): (usize, ConnectionId),
        (index, service): (usize, &Service),
        address: SocketAddr,
        rng: &mut Rng,
    ) -> Self {
        let mut size = || match rng.below(4) {
            0 => 0,
            1 => rng.below(10) as usize,
            2 => rng.below(3_000) as usize,
            // More than `rustls` reads at once in a handshake.
            _ => rng.below(16_000) as usize,
        };
        let bodies = (size(), size());
        let mut client = Client {
            who,
            id,
            service: index,
            source: address,
            destination: service.address,
            clear: Vec::new(),
            tls: None,
            words: VecDeque::new(),
            first: Vec::new(),
            http2: false,
            eager: rng.chance(1, 2),
            patient: rng.chance(1, 3),
            trusts: !rng.chance(1, 16),
            spoils: rng.chance(1, 16),
            pauses: false,
            bodies,
            header: 0,
            handshake: None,
            greeting: None,
            settings: None,
            head: None,
            request: None,
            marks: Vec::new(),
            fault: None,
            pending: None,
            sent: 0,
            received: 0,
            heard: Vec::new(),
            refusal: None,
            ended: false,
            reset: false,
            backend: None,
        };
        if service.header {
            client.introduce(rng);
        }
        client.header = client.clear.len();
        client.marks.push(client.header);
        if service.sniffs {
            client.marks.push(client.header + PREFACE.len());
        }

        let mut speaks_http2 = service.sniffs && rng.chance(1, 2);
        match &service.tls {
            Some(tls) if !rng.chance(1, 12) => client.negotiate(tls, rng),
            Some(_) => {
                // The header of a record is five bytes, and starts with its type.
                let shown = client.header + 1..=client.header + 5;
                client.fail(Fault::NotTls, shown);
                speaks_http2 = rng.chance(1, 2);
            }
            None => client.http2 = speaks_http2,
        }
        speaks_http2 |= client.http2;
        if rng.chance(1, 10) {
            client.words.push_back(client.nonsense(service, rng));
        }
        if speaks_http2 {
            client.words.push_back(Word::Greeting);
        }
        client.words.push_back(Word::Request);
        // What it sends without any preface is no HTTP/2 to a listener that looks for one.
        if service.sniffs && matches!(client.words[0], Word::Nonsense(_)) {
            client.http2 = false;
        }
        if client.tls.is_some() && rng.chance(1, 8) {
            let place = rng.below(client.words.len() as u64 + 1) as usize;
            let word = match rng.chance(2, 3) {
                true => Word::Damaged,
                false => Word::Alarm,
            };
            client.words.insert(place, word);
        }
        client.speak_early(rng);
        client
    }

    /// Begin with a PROXY header, a good one or not.
    fn introduce(&mut self, rng: &mut Rng) {
        let source = client_address(rng, self.source.is_ipv6());
        let destination = match self.destination.is_ipv6() {
            true => (Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 1), 443).into(),
            false => (Ipv4Addr::new(203, 0, 113, 1), 443).into(),
        };
        let addresses = if source.is_ipv6() { 36 } else { 12 };
        // One addition of the type `PP2_TYPE_NOOP`. Sōzu takes a header of 232 bytes.
        let additions = match rng.below(3) {
            0 => {
                let size = rng.below(232 - 16 - addresses - 3 + 1) as usize;
                [vec![4], sized(2, vec![0; size])].concat()
            }
            _ => Vec::new(),
        };
        let mut header = proxy_header(PROXY, source, destination, &additions);
        let whole = header.len();
        let fault = match rng.below(24) {
            0 | 1 => {
                header = proxy_header(LOCAL, source, destination, &additions);
                Some((Fault::Nobody, whole))
            }
            2 => {
                header[13] = 0;
                Some((Fault::Nobody, whole))
            }
            3 => {
                let index = rng.below(12) as usize;
                header[index] ^= 1 << rng.below(8);
                Some((Fault::Header, index + 1))
            }
            4 => {
                // Another version, or a command that nobody knows.
                header[12] = *rng.pick(&[0x11, 0x31, 0x22, 0x2f]).expect("not empty");
                Some((Fault::Header, 13))
            }
            5 => {
                // A Unix socket.
                header[13] = 0x31;
                Some((Fault::Header, whole))
            }
            6 => {
                // Shorter than its addresses.
                let size = rng.below(addresses) as usize;
                header = [&header[..14], &sized(2, vec![9; size])].concat();
                Some((Fault::Header, 16 + size))
            }
            7 => {
                // Longer than any header that Sōzu takes.
                let size = 232 - 16 + 1 + rng.below(1_000) as usize;
                header = [&header[..14], &sized(2, vec![9; size])].concat();
                Some((Fault::Header, 16))
            }
            8 => {
                header.clear();
                Some((Fault::Header, 1))
            }
            _ => None,
        };
        match fault {
            Some((fault, shown)) => self.fail(fault, shown..=shown),
            None => (self.source, self.destination) = (source, destination),
        }
        self.clear = header;
    }

    /// Send a ClientHello, most often one that the listener agrees with.
    fn negotiate(&mut self, tls: &Tls, rng: &mut Rng) {
        let (offer, verdict) = loop {
            let versions: &[&[_]] = &[&[&TLS13, &TLS12], &[&TLS13], &[&TLS12]];
            let groups: &[&[_]] = &[
                &[X25519.0, P256.0],
                &[P256.0, X25519.0, P384.0],
                &[P384.0, P256.0],
                &[X25519.0],
            ];
            let protocols: &[&[_]] = &[
                &["h2", "http/1.1"],
                &["h2"],
                &["http/1.1"],
                &[],
                &["h3", "http/1.1", "h2"],
                &["h3"],
            ];
            let offer = Offer {
                name: Some(HOST),
                versions: rng.pick(versions).expect("not empty").to_vec(),
                groups: rng.pick(groups).expect("not empty").to_vec(),
                protocols: rng.pick(protocols).expect("not empty").to_vec(),
                trusts: self.trusts,
                identity: None,
                most: *rng.pick(&[100, 1_000, 16_384]).expect("not empty"),
            };
            let verdict = tls.judge(&offer);
            if verdict.protocol.is_ok() || rng.chance(1, 4) {
                break (offer, verdict);
            }
        };
        self.http2 = verdict.protocol == Ok(Some("h2"));
        self.pending = verdict.protocol.err();
        self.tls = Some(TlsClient::hello(&offer));
        self.marks.push(self.end());
        if let (false, Some(fault @ Fault::Offer(_))) = (verdict.retries, self.pending) {
            self.fail(fault, self.end()..=self.end());
        }
    }

    /// What this listener cannot take for the start of HTTP. It is longer than the preface
    /// of HTTP/2, which the proxy may read whole before it looks at any of it.
    fn nonsense(&self, service: &Service, rng: &mut Rng) -> Word {
        let request = b"GET / HTTP/1.1\r\nHost: test.local\r\n\r\n".to_vec();
        let agreed_on_http2 = self.http2 && service.tls.is_some();
        Word::Nonsense(match rng.below(4) {
            0 if agreed_on_http2 => request,
            0 if !service.sniffs => [PREFACE, &request].concat(),
            // It is late for one that did not begin with it.
            1 if !service.header || self.header > 0 => {
                proxy_header(PROXY, self.source, self.destination, &[])
            }
            // An HTTPS listener takes it for the start of TLS, as it should.
            2 if service.tls.is_none() => client_hello(HOST),
            _ => {
                let mut preface = [PREFACE, &request].concat();
                preface[rng.below(PREFACE.len() as u64) as usize] ^= 0x80;
                preface
            }
        })
    }

    /// It does something wrong, unless it did before, and breaks TLS no more.
    fn fail(&mut self, fault: Fault, shown: RangeInclusive<usize>) {
        self.fault.get_or_insert((fault, shown));
        let breaks = |word: &Word| matches!(word, Word::Damaged | Word::Alarm);
        self.words.retain(|word| !breaks(word));
    }

    /// How many bytes it sent, or has ready to send.
    fn end(&self) -> usize {
        let tls = self.tls.as_ref().map_or(0, |tls| tls.outgoing().len());
        self.sent + self.clear.len() + tls
    }

    fn say(&mut self, bytes: &[u8]) {
        match &mut self.tls {
            Some(tls) => tls.say(bytes),
            None => {
                self.first.extend(bytes);
                self.clear.extend(bytes);
            }
        }
        self.marks.push(self.end());
    }

    /// Whether it has a word to say, and nothing keeps it from that.
    fn may_speak(&self) -> bool {
        let is_ready = self.tls.as_ref().is_none_or(TlsClient::is_ready);
        let waits = self.http2 && self.patient && self.settings.is_none();
        is_ready
            && !self.ended
            && self.refusal.is_none()
            && match self.words.front() {
                None => false,
                Some(Word::Request) => !waits,
                Some(_) => true,
            }
    }

    fn speak(&mut self, rng: &mut Rng) {
        match self.words.pop_front().expect("something to say") {
            Word::Greeting => {
                let mut greeting = PREFACE.to_vec();
                frame(http2::SETTINGS, 0, 0, Vec::new()).write(&mut greeting);
                self.say(&greeting);
                self.greeting = Some(self.end());
            }
            Word::Nonsense(bytes) => {
                let start = self.end();
                self.say(&bytes);
                self.fail(Fault::NotHttp, start + 1..=self.end());
            }
            Word::Request => {
                let (mut head, body) = self.request(rng);
                let wrong = !self.http2 && rng.chance(1, 4);
                let wrong = wrong.then(|| rng.below(head.len() as u64) as usize);
                if let Some(index) = wrong {
                    head[index] = 0;
                }
                let start = self.end();
                self.say(&head);
                self.head = Some(self.end());
                if let Some(index) = wrong {
                    // What comes before is a good beginning, and TLS brings a record whole.
                    let good = if self.tls.is_some() { 0 } else { index };
                    self.fail(Fault::NotHttp, start + good + 1..=self.end());
                }
                if !body.is_empty() {
                    self.say(&body);
                }
                self.request = Some(self.end());
            }
            Word::Damaged => {
                let is_last = self.words.is_empty();
                if !is_last {
                    self.speak(rng);
                }
                // Something else ends its connection otherwise.
                if self.fault.is_none() {
                    let tls = self.tls.as_mut().expect("it has one");
                    if is_last {
                        tls.damage()
                    } else {
                        tls.spoil()
                    }
                    self.fail(Fault::Damage, self.end()..=self.end());
                }
            }
            Word::Alarm => {
                let tls = self.tls.as_mut().expect("it has one");
                self.refusal = Some(tls.sound_the_alarm());
                self.fail(Fault::Alarm, self.end()..=self.end());
            }
        }
    }

    /// Say everything that it may, if it is one that does not wait.
    fn speak_early(&mut self, rng: &mut Rng) {
        while self.eager && self.may_speak() {
            self.speak(rng);
        }
    }

    /// The head of its request, and what comes behind.
    fn request(&self, rng: &mut Rng) -> (Vec<u8>, Vec<u8>) {
        let (path, body) = (format!("/{}", self.who), self.request_body());
        if !self.http2 {
            let length = body.len();
            let head = format!("POST {path} HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: {length}");
            return ([head.as_bytes(), b"\r\n\r\n"].concat(), body);
        }
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        let fields = [
            (":method", "POST"),
            (":scheme", scheme),
            (":authority", HOST),
            (":path", &path),
        ];
        let fields = fields.map(|(name, value)| (Text::from(name), Text::from(value)));
        let block = hpack::Reader::default().write(&fields, rng);
        let ends = if body.is_empty() {
            http2::END_STREAM
        } else {
            0
        };
        let (mut head, mut rest) = (Vec::new(), Vec::new());
        frame(http2::HEADERS, http2::END_HEADERS | ends, 1, block).write(&mut head);
        if !body.is_empty() {
            frame(http2::DATA, http2::END_STREAM, 1, body).write(&mut rest);
        }
        (head, rest)
    }

    fn request_body(&self) -> Vec<u8> {
        let speech = Speech {
            first: Vec::new(),
            who: 2 * self.who,
        };
        speech.bytes(0, self.bodies.0)
    }

    fn answer_body(&self) -> Vec<u8> {
        let speech = Speech {
            first: Vec::new(),
            who: 2 * self.who + 1,
        };
        speech.bytes(0, self.bodies.1)
    }
}

fn frame(kind: u8, flags: u8, stream: u32, payload: Vec<u8>) -> Frame {
    Frame {
        kind,
        flags,
        stream,
        payload: Text(payload),
    }
}

/// What it does on the network.
impl Client {
    fn can(&self, what: Move, network: &SimNetwork) -> bool {
        let view = network.connection(self.id);
        let is_open = view.phase == Phase::Established;
        match what {
            Move::Send => {
                let has_more = self.end() > self.sent || self.may_speak();
                is_open && !self.ended && !self.pauses && has_more
            }
            Move::Receive => view.unsent > 0,
            Move::End => is_open && !self.ended,
            Move::Reset => is_open,
        }
    }

    /// Send a piece of what it has to send.
    fn send_some(&mut self, network: &SimNetwork, rng: &mut Rng) -> usize {
        if self.end() == self.sent {
            self.speak(rng);
        }
        let ready = self.end() - self.sent;
        let next = self.marks.iter().filter(|mark| **mark > self.sent).min();
        let next = next.map_or(ready, |mark| mark - self.sent);
        let size = match rng.below(8) {
            0 => 1,
            1 => 1 + rng.below(20) as usize,
            2 => 1 + rng.below(ready as u64) as usize,
            3 | 4 => next,
            5 if next > 1 => next - 1,
            _ => ready,
        };
        let sent = self.send(size.min(ready), network);
        self.pauses = sent < ready && rng.chance(1, 2);
        sent
    }

    fn send(&mut self, size: usize, network: &SimNetwork) -> usize {
        let tls = self.tls.as_ref().map_or(&[][..], TlsClient::outgoing);
        let wire = [&self.clear, tls].concat();
        let taken = network.send(self.id, &wire[..size]);
        let clear = taken.min(self.clear.len());
        self.clear.drain(..clear);
        if let Some(tls) = &mut self.tls {
            tls.left(taken - clear);
        }
        self.sent += taken;
        taken
    }

    /// End its stream. It still reads.
    fn leave(&mut self, network: &SimNetwork) {
        self.ended = true;
        network.end(self.id);
    }

    fn receive(&mut self, most: usize, network: &SimNetwork, rng: &mut Rng) -> usize {
        let wire = network.receive(self.id, most);
        self.received += wire.len();
        match &mut self.tls {
            None => self.heard.extend(&wire),
            // It hears nothing after an error.
            Some(_) if self.refusal.is_some() => {}
            Some(tls) => {
                let before = tls.outgoing().len();
                match tls.hear(&wire) {
                    Ok(bytes) => {
                        self.heard.extend(bytes);
                        // It opens nothing behind the `close_notify` of the proxy, and has
                        // nothing to complain about.
                        if tls.is_told_the_end() {
                            self.words.retain(|word| !matches!(word, Word::Alarm));
                        }
                    }
                    Err(error) => {
                        if !matches!(error, Error::AlertReceived(_)) {
                            assert!(!self.trusts, "client {} hears {error}", self.who);
                            tls.give_up();
                        }
                        self.refusal = Some(error);
                    }
                }
                let speaks = tls.outgoing().len() > before;
                let brings = tls.brings_last();
                if let (true, Some(brings)) = (speaks, brings) {
                    self.go_on(brings);
                }
            }
        }
        self.acknowledge();
        self.speak_early(rng);
        wire.len()
    }

    /// The next step of its handshake is ready to leave.
    fn go_on(&mut self, brings: Brings) {
        let end = self.end();
        self.marks.push(end);
        let fault = match brings {
            Brings::Nothing => None,
            Brings::Hello => {
                sometimes!(true, ASKED_AGAIN);
                let is_offer = |fault: &Fault| matches!(fault, Fault::Offer(_));
                self.pending.filter(is_offer)
            }
            Brings::Alert => Some(Fault::Distrust),
            Brings::Finished => {
                self.handshake = Some(end);
                if self.spoils {
                    self.tls.as_mut().expect("it has one").spoil();
                }
                self.spoils.then_some(Fault::Finished).or(self.pending)
            }
            Brings::Bytes(_) | Brings::Keys | Brings::End | Brings::Damage => {
                unreachable!("a client hears no reason to say {brings:?}")
            }
        };
        if let Some(fault) = fault {
            self.fail(fault, end..=end);
        }
    }

    /// Acknowledge the settings of the proxy (RFC 9113, section 6.5.3).
    fn acknowledge(&mut self) {
        let has_greeted = self.http2 && self.greeting.is_some();
        if has_greeted && self.settings.is_none() && self.heard().settings {
            let mut acknowledgment = Vec::new();
            frame(http2::SETTINGS, http2::ACK, 0, Vec::new()).write(&mut acknowledgment);
            self.say(&acknowledgment);
            self.settings = Some(self.end());
        }
    }

    fn heard(&self) -> Heard {
        Heard::read(&self.heard, self.http2)
    }

    /// Whether it got the whole answer of the backend.
    fn is_answered(&self) -> bool {
        let answer = (200, Text(self.answer_body()), true);
        self.heard().response == Some(answer)
    }

    /// Whether it heard this, and nothing else.
    fn is_told(&self, what: Told) -> bool {
        match (what, &self.tls, &self.refusal) {
            // A client without TLS reads the alert in its record: its level, then its reason.
            (Told::Alert(alert), None, _) => {
                let (record, reason) = self.heard.split_at_checked(5).unwrap_or_default();
                record.first() == Some(&21) && reason == [2, u8::from(alert)]
            }
            (Told::Alert(alert), _, Some(Error::AlertReceived(heard))) => alert == *heard,
            (Told::Alert(_), ..) => false,
            (Told::Nothing, _, Some(Error::AlertReceived(_))) => false,
            (Told::Nothing, ..) => self.heard.is_empty(),
            (Told::Page(page), ..) => {
                let response = self.heard().response;
                response.is_some_and(|(status, _, is_whole)| status == page && is_whole)
            }
            (Told::Answer, ..) => self.is_answered(),
            (Told::NoAnswer, ..) => {
                let response = self.heard().response;
                response.is_none_or(|(status, ..)| status != 200)
            }
            (Told::Anything, ..) => true,
        }
    }

    /// The stage that a session is in when it has this many bytes.
    fn stage(&self, arrived: usize, service: &Service) -> Stage {
        let last = match self.shown(arrived) {
            Some(fault) => fault.stage(),
            None => Stage::Http,
        };
        let stage = if arrived < self.header || (service.header && self.header == 0) {
            Stage::Header
        } else if service.tls.is_some() && self.handshake.is_none_or(|end| arrived < end) {
            Stage::Handshake
        } else if service.sniffs {
            let first = &self.first[..(arrived - self.header).min(PREFACE.len())];
            match first.len() < PREFACE.len() && PREFACE.starts_with(first) {
                true => Stage::Sniff,
                false => Stage::Http,
            }
        } else {
            Stage::Http
        };
        stage.min(last)
    }

    /// What it did wrong, once the proxy has to know.
    fn shown(&self, arrived: usize) -> Option<Fault> {
        let (fault, shown) = self.fault.as_ref()?;
        (arrived >= *shown.end()).then_some(*fault)
    }

    /// The same, as soon as the proxy may know.
    fn hinted(&self, arrived: usize) -> Option<Fault> {
        let (fault, shown) = self.fault.as_ref()?;
        (arrived >= *shown.start()).then_some(*fault)
    }

    /// Let the backend do all that it can.
    fn serve(&mut self, service: &Service, network: &SimNetwork) {
        let Some(backend) = &self.backend else {
            return;
        };
        let id = backend.id;
        if network.connection(id).phase == Phase::Connecting {
            network.establish(id);
        }
        let heard = [&backend.heard[..], &network.receive(id, usize::MAX)].concat();
        let answer = match backend.answer.is_empty() {
            true => self.answer(&heard, service),
            false => backend.answer.clone(),
        };
        let sent = backend.sent + network.send(id, &answer[backend.sent..]);
        self.backend = Some(Dialed {
            id,
            heard,
            answer,
            sent,
        });
    }

    /// What the backend answers to what it heard: nothing before the request is whole.
    fn answer(&self, heard: &[u8], service: &Service) -> Vec<u8> {
        let (request, end) = Message::of_http1(Kind::Request, heard, false, false);
        if !request.is_whole {
            return Vec::new();
        }
        let who = self.who;
        assert_eq!(
            end,
            End::At(heard.len()),
            "behind the request of client {who}"
        );
        assert_eq!(
            request.body.0,
            self.request_body(),
            "the body of client {who}"
        );
        let [head] = &request.heads[..] else {
            panic!("client {who} sent one request: {request:?}");
        };
        let expected = Start::Request {
            method: Text::from("POST"),
            authority: Some(Text::from(HOST)),
            path: Text::from(&format!("/{who}")),
        };
        assert_eq!(head.start, expected, "the request of client {who}");
        // The client, and the address that it called (RFC 7239).
        let by = match self.destination.ip() {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("\"[{ip}]\""),
        };
        let proto = if service.tls.is_some() {
            "https"
        } else {
            "http"
        };
        let forwarded = format!("proto={proto};for=\"{}\";by={by}", self.source);
        let port = self.destination.port().to_string();
        for (name, value) in [("forwarded", &forwarded), ("x-forwarded-port", &port)] {
            let values = head.fields.iter().filter(|(of, _)| of.is(name));
            let values: Vec<&Text> = values.map(|(_, value)| value).collect();
            assert_eq!(values, [&Text::from(value)], "{name} of client {who}");
        }
        let length = self.bodies.1;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
        [head.as_bytes(), &self.answer_body()].concat()
    }
}

/// What a client can do.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Move {
    Send,
    Receive,
    End,
    Reset,
}

/// Everybody but the proxy. It also moves while the proxy works.
struct World {
    rng: Rng,
    services: Rc<Vec<Service>>,
    /// The clients whose session is open, by the order in which they came.
    clients: BTreeMap<usize, Client>,
    /// How many clients came, and how many connections there were.
    came: usize,
    connections: usize,
    /// The client whose session the worker serves now, and the calls that its session made
    /// since.
    serving: Option<usize>,
    calls: usize,
    /// The chance, in percent, that a client moves before a call of the proxy, and what it
    /// may do.
    restless: u64,
    moves: Vec<Move>,
    /// What happened since the last step of the walk ended.
    notes: Vec<Event>,
}

impl World {
    /// Meet the backends that the proxy called since the last time.
    fn discover(&mut self, network: &SimNetwork) {
        let connections = network.connections();
        for (id, view) in &connections[self.connections..] {
            self.connections += 1;
            if !view.dialed {
                continue;
            }
            let who = self.serving.expect("a backend is called for a session");
            let client = self.clients.get_mut(&who).expect("an open session");
            let read = network.connection(client.id).read;
            assert_eq!(view.peer, BACKEND.into(), "the backend of client {who}");
            assert!(
                client.head.is_some_and(|head| read >= head) && client.hinted(read).is_none(),
                "client {who} is sent to a backend before its request: {client:?}"
            );
            assert!(client.backend.is_none(), "client {who} is sent there twice");
            client.backend = Some(Dialed {
                id: *id,
                heard: Vec::new(),
                answer: Vec::new(),
                sent: 0,
            });
            self.notes.push(Event::Dialed { who });
        }
    }

    /// The backends do all that they can.
    fn answer(&mut self, network: &SimNetwork) {
        self.discover(network);
        for client in self.clients.values_mut() {
            client.serve(&self.services[client.service], network);
        }
    }

    /// Before a call of the proxy.
    fn meanwhile(&mut self, network: &SimNetwork) {
        self.calls += 1;
        assert!(self.calls < 10_000, "the session makes calls for ever");
        if self.rng.chance(self.restless, 100) {
            let what = *self.rng.pick(&self.moves).expect("someone moves");
            self.play(what, network);
        }
        if self.rng.chance(1, 4) {
            self.answer(network);
        }
    }

    /// Someone who can make this move makes it.
    fn play(&mut self, what: Move, network: &SimNetwork) {
        let able = self
            .clients
            .values()
            .filter(|client| client.can(what, network));
        let able: Vec<usize> = able.map(|client| client.who).collect();
        let Some(who) = self.rng.pick(&able).copied() else {
            return;
        };
        let client = self.clients.get_mut(&who).expect("just seen");
        let rng = &mut self.rng;
        let step = match what {
            Move::Send => {
                let size = client.send_some(network, rng);
                // The end of its stream may come with its last word.
                match client.end() == client.sent && rng.chance(1, 16) {
                    true => {
                        client.leave(network);
                        Step::SentAndEnded(size)
                    }
                    false => Step::Sent(size),
                }
            }
            Move::Receive => {
                let most = match rng.below(3) {
                    0 => 1 + rng.below(20) as usize,
                    _ => usize::MAX,
                };
                Step::Received(client.receive(most, network, rng))
            }
            // Most of those who leave have nothing left to say.
            Move::End if client.end() > client.sent && rng.chance(3, 4) => return,
            Move::End => {
                client.leave(network);
                Step::Ended
            }
            Move::Reset => {
                client.reset = true;
                network.reset(client.id);
                Step::Reset
            }
        };
        self.notes.push(Event::Client { who, step });
    }

    /// Everybody does all that they can. The answer says whether that was anything.
    fn hurry(&mut self, network: &SimNetwork) -> bool {
        let mut moved = 0;
        for client in self.clients.values_mut() {
            moved += client.receive(usize::MAX, network, &mut self.rng);
            client.pauses = false;
            while client.can(Move::Send, network) {
                if client.end() == client.sent {
                    client.speak(&mut self.rng);
                }
                match client.send(client.end() - client.sent, network) {
                    0 => break,
                    size => moved += size,
                }
            }
        }
        let backends = |world: &Self| -> usize {
            let backends = world
                .clients
                .values()
                .filter_map(|client| client.backend.as_ref());
            backends
                .map(|backend| backend.heard.len() + backend.sent)
                .sum()
        };
        let before = backends(self);
        self.answer(network);
        moved + backends(self) - before > 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// A client connects.
    Connect,
    Move(Move),
    /// The event loop takes the events that wait, and serves them.
    Turn,
    /// The event loop turns until nothing is left.
    Rest,
    /// Everybody does all that they can, as often as it takes.
    Settle,
    /// Time passes.
    Wait,
    /// The worker is told to close a session.
    Kill,
    /// The worker is told to stop once its sessions are done.
    Stop,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Config(String),
    Came(String),
    Refused {
        who: usize,
        because: AcceptError,
    },
    Dialed {
        who: usize,
    },
    Client {
        who: usize,
        step: Step,
    },
    Now(Duration),
    Serve {
        who: usize,
        cause: Cause,
        stage: Option<Stage>,
        counters: Vec<String>,
    },
    Closed {
        who: usize,
        because: &'static str,
    },
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Step {
    Sent(usize),
    SentAndEnded(usize),
    Received(usize),
    Ended,
    Reset,
}

/// What the walk knows of an open session.
#[derive(Debug)]
struct Session {
    token: Token,
    secure: bool,
    stage: Stage,
    /// From when its client has `request_timeout`.
    since: Duration,
    /// When it came to its last stage.
    began: Duration,
    /// When it sent its settings to a client of HTTP/2, which has to acknowledge them.
    settings: Option<Duration>,
    /// When it first found that acknowledgement late.
    overdue: Option<Duration>,
    /// When it was last given an event, or a timer that did not close it.
    served: Duration,
    /// When it last wrote to its client.
    spoke: Duration,
    /// How long it may stay after its time, to say its last word.
    until: Duration,
    /// When it called the backend.
    called: Option<Duration>,
    /// Why its client may wait for an answer in vain, and what it hears in its place.
    excuse: Option<(&'static str, Option<Told>)>,
}

impl Session {
    /// Which of [`GAUGES`] counts it.
    fn gauge(&self) -> usize {
        match self.stage {
            Stage::Header => 0,
            Stage::Handshake => 1,
            Stage::Sniff | Stage::Http if self.secure => 2,
            Stage::Sniff | Stage::Http => 3,
        }
    }
}

const GAUGES: [&str; 4] = [
    names::protocol::PROXY_EXPECT,
    names::protocol::TLS_HANDSHAKE,
    names::protocol::HTTPS,
    names::protocol::HTTP,
];

/// The counters of what happens before the first request.
const COUNTERS: [&str; 24] = [
    names::http::INFINITE_LOOP_ERROR,
    names::proxy_protocol::ERRORS,
    names::http::UPGRADE_EXPECT_FAILED,
    names::http::UPGRADE_H2C_FAILED,
    names::http::UPGRADE_MUX_FAILED,
    names::http::H2C_PRIOR_KNOWLEDGE,
    names::http::ALPN_H2,
    names::http::ALPN_HTTP11,
    names::https::UPGRADE_EXPECT_FAILED,
    names::https::UPGRADE_HANDSHAKE_FAILED,
    names::https::ALPN_REJECTED_HTTP11_DISABLED,
    names::https::ALPN_REJECTED_UNSUPPORTED,
    "tls.handshake.failed.alert_received",
    "tls.handshake.failed.decrypt_error",
    "tls.handshake.failed.inappropriate_handshake_message",
    "tls.handshake.failed.inappropriate_message",
    "tls.handshake.failed.invalid_certificate",
    "tls.handshake.failed.invalid_message",
    "tls.handshake.failed.no_alpn",
    "tls.handshake.failed.no_certificates_present",
    "tls.handshake.failed.other",
    "tls.handshake.failed.oversized_record",
    "tls.handshake.failed.peer_incompatible",
    "tls.handshake.failed.peer_misbehaved",
];

/// What the metrics of the proxy say.
#[derive(Debug)]
struct Numbers {
    gauges: [i64; 4],
    counters: BTreeMap<String, i64>,
}

impl Numbers {
    fn read() -> Self {
        let mut numbers = event_loop::metrics(&[&GAUGES[..], &COUNTERS].concat());
        Numbers {
            gauges: GAUGES.map(|name| numbers.remove(name).unwrap_or_default()),
            counters: numbers,
        }
    }

    /// The counters that went up since, each as often as it did.
    fn since(&self, before: &Numbers) -> Vec<String> {
        let mut news = Vec::new();
        for (name, count) in &self.counters {
            let more = count - before.counters.get(name).copied().unwrap_or_default();
            assert!(more >= 0, "{name} goes back by {more}");
            news.extend(std::iter::repeat_n(name.clone(), more as usize));
        }
        news
    }
}

/// How things were before the proxy served a session.
struct Before {
    stage: Stage,
    /// How many bytes of the client it had read, and how many it had written.
    read: usize,
    written: usize,
    numbers: Numbers,
    /// How many buffers the pool had left.
    free: usize,
    /// How many bytes the proxy could write to the client at once, whether it waits for
    /// more room than there was, and whether an event is on its way to the proxy.
    room: usize,
    waits: bool,
    news: bool,
}

struct Worker {
    network: SimNetwork,
    world: Rc<RefCell<World>>,
    services: Rc<Vec<Service>>,
    http: Rc<RefCell<HttpProxy<SimNetwork>>>,
    https: Rc<RefCell<HttpsProxy<SimNetwork>>>,
    pool: Rc<RefCell<Pool>>,
    backend: Rc<RefCell<Backend>>,
    live: BTreeMap<usize, Session>,
    /// The sessions that closed in this turn, and what their clients must have heard.
    closed: Vec<(usize, Option<Told>)>,

    buffers: usize,
    send_buffer: usize,
    request_timeout: Duration,
    /// The chance, in percent, that the event loop turns right after a step.
    prompt: u64,

    /// Last, so that everything above is dropped under its clock.
    event_loop: Rc<EventLoop>,
}

const JOINED: &str = "the bytes behind a PROXY header came with it";
const EARLY: &str = "a request came with the end of the handshake";
const ASKED_AGAIN: &str = "a proxy asked for a second ClientHello";
const UNFINISHED: &str = "a session waits for room to write the end of its handshake";
const PIECES: &str = "a session waits for the rest of an HTTP/2 preface";
const HURRIED: &str = "a client ended its stream with the end of its handshake";
const LEFT: &str = "a client that ended its stream got its answer";
const GONE: &str = "a client left before its request was whole";
const LATE: &str = "a client had no time left for its request";
const BEHIND: &str = "a client was late, and went on with something wrong";
const WRONG: &str = "a client was wrong";
const UNTOLD: &str = "a client that was wrong heard only a part of why";
const BROKEN: &str = "the connection of a client broke";
const DAMAGED: &str = "a record was damaged, and the backend had the head of the request";
const ALARMED: &str = "a client sent an alert, and the backend had the head of its request";
const CROWDED: &str = "there was no buffer left for a client";
const REFUSED: &str = "the kernel refused to watch a client";
const STOPPED: &str = "the worker stops, and a client had not asked for anything";
const STOPPED_LATER: &str = "the worker stops, and a client gets its answer first";

impl Worker {
    fn now(&self) -> Duration {
        self.event_loop.now()
    }

    fn free(&self) -> usize {
        self.buffers - self.pool.borrow().inner.used()
    }

    fn flush(&mut self, cx: &mut Cx<'_, Self>) {
        for note in std::mem::take(&mut self.world.borrow_mut().notes) {
            cx.record(note);
        }
    }

    /// A client connects, and the worker opens its session.
    fn open(&mut self, cx: &mut Cx<'_, Self>) {
        if self.live.len() == SESSIONS || self.event_loop.stops_since().is_some() {
            return;
        }
        let rng = cx.rng();
        let services = Rc::clone(&self.services);
        let index = rng.index(services.len()).expect("a service");
        let service = &services[index];
        let address = client_address(rng, service.address.is_ipv6());
        let (id, stream) = self.network.accept(address, service.address);
        let is_unwatched = rng.chance(1, 40);
        if is_unwatched {
            self.network.fail_next_registration(ErrorKind::OutOfMemory);
        }
        let free = self.free();
        let who = {
            let mut world = self.world.borrow_mut();
            let who = world.came;
            world.came += 1;
            let client = Client::new((who, id), (index, service), address, rng);
            cx.record(Event::Came(format!("{client:?}")));
            world.clients.insert(who, client);
            world.serving = Some(who);
            who
        };
        let listener = ListenToken(service.listener.0);
        let opened = match service.tls {
            None => {
                let proxy = Rc::clone(&self.http);
                let mut http = self.http.borrow_mut();
                http.create_session(stream, address, listener, Duration::ZERO, proxy)
            }
            Some(_) => {
                let proxy = Rc::clone(&self.https);
                let mut https = self.https.borrow_mut();
                https.create_session(stream, address, listener, Duration::ZERO, proxy)
            }
        };
        self.world.borrow_mut().serving = None;
        self.flush(cx);
        let stage = service.first_stage();
        if let Err(because) = opened {
            let is_crowded = stage == Stage::Http && free < 2;
            let is_expected = match because {
                AcceptError::RegisterError => is_unwatched,
                AcceptError::BufferCapacityReached => is_crowded,
                _ => false,
            };
            assert!(is_expected, "client {who} gets no session: {because:?}");
            sometimes!(is_unwatched, REFUSED);
            sometimes!(!is_unwatched, CROWDED);
            cx.record(Event::Refused { who, because });
            assert!(!self.network.connection(id).held, "client {who} is kept");
            self.world.borrow_mut().clients.remove(&who);
            return;
        }
        assert!(!is_unwatched, "the session of client {who} has no events");
        self.event_loop.opened();
        let token = self.network.connection(id).token;
        let now = self.now();
        let session = Session {
            token: token.expect("the proxy watches its client"),
            secure: service.tls.is_some(),
            stage,
            since: now,
            began: now,
            settings: None,
            overdue: None,
            served: now,
            spoke: now,
            until: Duration::ZERO,
            called: None,
            excuse: None,
        };
        self.live.insert(who, session);
    }

    /// One turn of the event loop. The answer says whether there was an event.
    fn turn(&mut self, cx: &mut Cx<'_, Self>) -> bool {
        let event_loop = Rc::clone(&self.event_loop);
        let some = event_loop.turn(|cause, session| self.serve(cause, session, cx));
        self.world.borrow_mut().answer(&self.network);
        self.bury();
        self.check_missed_timeouts();
        some
    }

    fn rest(&mut self, cx: &mut Cx<'_, Self>) {
        let mut turns = 0;
        while self.turn(cx) || !self.network.is_quiet() {
            turns += 1;
            assert!(turns < 10_000, "the proxy wakes itself up for ever");
        }
        self.check_sleep();
    }

    /// Nobody waits for anything but the proxy: it has to do all of its work.
    fn settle(&mut self, cx: &mut Cx<'_, Self>) {
        let mut rounds = 0;
        loop {
            self.rest(cx);
            let network = self.network.clone();
            if !self.world.borrow_mut().hurry(&network) {
                break;
            }
            rounds += 1;
            assert!(rounds < 10_000, "the proxy takes its time");
        }
        let mut world = self.world.borrow_mut();
        let World { clients, rng, .. } = &mut *world;
        for (who, session) in &self.live {
            let client = clients.get_mut(who).expect("an open session");
            if let Some((because, told)) = session.excuse {
                assert!(
                    told.is_none_or(|told| client.is_told(told)),
                    "client {who} waits to hear {told:?}, because {because}: {client:?}"
                );
                continue;
            }
            assert!(
                client.is_answered(),
                "client {who} waits for its answer: {client:?}, {session:?}"
            );
            // It has no reason to stay.
            if !client.ended && rng.chance(1, 2) {
                client.leave(&self.network);
            }
        }
    }
}

impl Worker {
    /// Call a session as the worker does, and judge what it did.
    fn serve(&mut self, cause: Cause, session: &SharedSession, cx: &mut Cx<'_, Self>) {
        let token = session.borrow().frontend_token();
        let mut live = self.live.iter();
        let live = live.find(|(_, session)| session.token == token);
        let (who, live) = live.expect("the worker serves the sessions that are open");
        let who = *who;
        let front = self.world.borrow().clients[&who].id;
        let front = self.network.connection(front);
        let before = Before {
            stage: live.stage,
            read: front.read,
            written: front.written,
            numbers: Numbers::read(),
            free: self.free(),
            room: self.send_buffer - front.unsent,
            waits: front.waits_for_room,
            news: !self.network.is_quiet(),
        };
        {
            let mut world = self.world.borrow_mut();
            (world.serving, world.calls) = (Some(who), 0);
        }
        let over = self.event_loop.call(cause, session);
        {
            let mut world = self.world.borrow_mut();
            world.discover(&self.network);
            world.serving = None;
        }
        let has_buffers = !over && session.borrow().pool_buffers() > 0;
        let numbers = Numbers::read();
        let stage = (!over).then(|| self.observe(who, has_buffers, &numbers));
        let counters = numbers.since(&before.numbers);
        self.flush(cx);
        cx.record(Event::Serve {
            who,
            cause,
            stage,
            counters: counters.clone(),
        });
        self.judge(who, cause, stage, &counters, &before, cx);
    }

    /// The stage of a session, as the gauges tell it: they count this one beside the
    /// others.
    fn observe(&self, who: usize, has_buffers: bool, numbers: &Numbers) -> Stage {
        let mut gauges = numbers.gauges;
        for (_, other) in self.live.iter().filter(|(other, _)| **other != who) {
            gauges[other.gauge()] -= 1;
        }
        let secure = self.live[&who].secure;
        match (gauges, has_buffers) {
            ([1, 0, 0, 0], false) => Stage::Header,
            ([0, 1, 0, 0], false) => Stage::Handshake,
            ([0, 0, 0, 1], false) if !secure => Stage::Sniff,
            ([0, 0, 0, 1], true) if !secure => Stage::Http,
            ([0, 0, 1, 0], true) if secure => Stage::Http,
            _ => panic!("client {who} is counted {gauges:?} by {GAUGES:?}, {has_buffers}"),
        }
    }

    /// Compare what a session just did with what its client did.
    fn judge(
        &mut self,
        who: usize,
        cause: Cause,
        stage: Option<Stage>,
        counters: &[String],
        before: &Before,
        cx: &mut Cx<'_, Self>,
    ) {
        let now = self.now();
        let mut session = self.live.remove(&who).expect("an open session");
        let world = self.world.borrow();
        let client = &world.clients[&who];
        let service = &self.services[client.service];
        let arrived = client.sent;
        let due = client.stage(arrived, service);
        let is_told_to = matches!(cause, Cause::Kill | Cause::Stop(_));
        let is_timer = matches!(cause, Cause::Timer(_));
        if !is_told_to {
            session.served = now;
        }
        if client.backend.is_some() {
            session.called.get_or_insert(now);
        }

        // The stage that it reached.
        let reached = match stage {
            Some(stage) => stage,
            None if is_told_to || is_timer => before.stage,
            None => due,
        };
        assert!(
            (before.stage..=due).contains(&reached),
            "client {who} goes from {:?} to {reached:?}, and its bytes call for {due:?}",
            before.stage
        );
        let view = self.network.connection(client.id);
        let came_with = |stage, end| {
            before.stage == stage && reached > stage && before.read < end && arrived > end
        };
        sometimes!(came_with(Stage::Header, client.header), JOINED);
        let handshake = client.handshake.unwrap_or(usize::MAX);
        sometimes!(came_with(Stage::Handshake, handshake), EARLY);
        let ends_its_handshake = before.stage == Stage::Handshake && reached > Stage::Handshake;
        sometimes!(ends_its_handshake && client.ended, HURRIED);
        let mut expected: Vec<&str> = Vec::new();
        let enters_http = before.stage < Stage::Http && reached == Stage::Http;
        if enters_http {
            session.began = now;
            if before.stage == Stage::Handshake {
                session.since = now;
            }
            match (&service.tls, client.http2) {
                (Some(_), true) => expected.push(names::http::ALPN_H2),
                (Some(_), false) => expected.push(names::http::ALPN_HTTP11),
                (None, true) => expected.push(names::http::H2C_PRIOR_KNOWLEDGE),
                (None, false) => {}
            }
        }
        session.stage = reached;

        // Its time.
        let mut deadline = match session.called {
            Some(called) => called + LONG,
            None => session.since + self.request_timeout,
        };
        let speaks_http2 = client.http2 && session.stage == Stage::Http;
        if speaks_http2 && client.greeting.is_some_and(|end| view.read >= end) {
            session.settings.get_or_insert(now);
        }
        let is_settled = client.settings.is_some_and(|end| before.read >= end);
        if let (true, false, Some(settings)) = (speaks_http2, is_settled, session.settings) {
            let settings = settings + SETTINGS_TIMEOUT;
            deadline = deadline.min(settings);
            // It reads what is in the socket before it judges, and has a time for that.
            if now >= settings {
                let overdue = *session.overdue.get_or_insert(now);
                if view.unread > 0 {
                    deadline = overdue + SETTINGS_READ_TIME;
                }
            }
            if settings < now + TICK {
                session.excuse.get_or_insert((LATE, None));
            }
        }
        // A client that heard a GOAWAY has this long to leave.
        if let (true, Some(stop)) = (speaks_http2, self.event_loop.stops_since()) {
            deadline = deadline.min(stop + self.request_timeout);
        }
        deadline = deadline.max(session.until);
        // The time of a page runs again from each piece that its client takes. One that was
        // both late and wrong gets a page too, either one.
        let gets_a_page = match session.excuse {
            Some((_, Some(told))) => matches!(told, Told::Page(_)),
            Some((_, None)) => session.stage == Stage::Http && !client.http2,
            None => false,
        };
        if gets_a_page {
            deadline = deadline.max(session.spoke + self.request_timeout);
        }
        let is_late = is_timer && now >= deadline;
        if is_timer {
            assert!(
                session.excuse.is_some() || deadline < now + TICK,
                "client {who} times out at {now:?}, and had until {deadline:?}"
            );
        }
        if is_late && stage.is_some() && session.called.is_none() {
            // After its time, a session stays to write what its client has no room for, or
            // makes room for at that very moment. It also stays to read what still comes
            // behind its last word. It has as long again.
            let had_more = before.waits || before.news;
            let is_slow = view.waits_for_room || (had_more && view.written > before.written);
            assert!(
                session.stage == Stage::Http && (is_slow || view.send_ended),
                "client {who} is there after its time: {session:?}, {view:?}"
            );
            session.until = now + self.request_timeout;
        }
        if view.written > before.written {
            session.spoke = now;
        }

        let fault = client.hinted(arrived);
        let is_broken = fault.is_some_and(Fault::breaks);
        // What comes with the end of the handshake is read with it, and may count as a part
        // of it.
        let of_handshake = fault.filter(|_| enters_http && is_broken && stage.is_none());
        let of_handshake = of_handshake.map(|fault| fault.counters(session.secure));
        let of_handshake = of_handshake.filter(|expected| counters == *expected);
        if let Some(counters) = of_handshake {
            expected = counters.to_vec();
        }
        let needed = if client.http2 { 1 } else { 2 };
        let is_crowded =
            enters_http && before.free < needed && !is_told_to && of_handshake.is_none();
        // An alert is written once. It is cut only when the room that there was is full.
        let is_filled = view.written - before.written >= before.room;
        let has_a_page = before.waits && matches!(session.excuse, Some((LATE, Some(_))));
        let went_on = view.read > before.read && client.hinted(view.read).is_some();
        sometimes!(has_a_page && went_on, BEHIND);
        // It left before the proxy had to know that it was wrong.
        let is_unsure = client.ended && client.shown(arrived) != fault;
        let is_whole = client.request.is_some_and(|end| arrived >= end);
        let is_stopping = self.event_loop.stops_since().is_some();
        let late = match (session.stage, client.http2, session.called) {
            (Stage::Http, false, None) if fault.is_none() => Some(Told::Page(408)),
            (Stage::Http, _, None) => None,
            (Stage::Http, _, Some(called)) => (now < called + LONG).then_some(Told::Answer),
            _ => Some(Told::Nothing),
        };

        if stage.is_some() {
            // In clear text, a head is refused as soon as it is wrong, before the rest of it
            // comes. Before it calls a backend, such a session writes nothing but this page.
            let is_page = !client.http2
                && !session.secure
                && session.called.is_none()
                && view.written > before.written;
            let wrong = match is_page {
                true => client.hinted(view.read),
                false => client.shown(view.read),
            };
            let excuse = if is_late {
                Some((LATE, late))
            } else if let (Stage::Http, Some(fault @ Fault::NotHttp)) = (session.stage, wrong) {
                Some((WRONG, Some(fault.told(client.http2))))
            } else if session.called.is_none() && is_stopping && client.http2 {
                Some((STOPPED, None))
            } else if session.stage == Stage::Http && client.http2 && before.free < 3 {
                Some((CROWDED, None))
            } else {
                None
            };
            session.excuse = session.excuse.or(excuse);
            assert_eq!(counters, expected, "what is counted of client {who}");
            self.live.insert(who, session);
            return;
        }

        // Its end.
        let (because, told) = if matches!(cause, Cause::Kill) {
            ("the worker was told to", None)
        } else if is_crowded {
            expected.push(match (session.secure, service.sniffs) {
                (true, _) => names::https::UPGRADE_HANDSHAKE_FAILED,
                (false, true) => names::http::UPGRADE_H2C_FAILED,
                (false, false) => names::http::UPGRADE_EXPECT_FAILED,
            });
            sometimes!(true, CROWDED);
            (CROWDED, Some(Told::Nothing))
        } else if let Some((because, told)) = session.excuse {
            // A client that takes nothing of what it is told is not waited for.
            let is_heard = !is_broken && (!is_timer || !before.waits);
            (because, told.filter(|_| is_heard))
        } else if is_timer {
            sometimes!(session.stage < Stage::Http, LATE);
            let has_room = before.room >= 400 || session.stage < Stage::Http;
            (LATE, late.filter(|_| has_room))
        } else if is_told_to {
            // What a client asked for before, it gets.
            let stop = self.event_loop.stops_since().unwrap_or(now);
            let is_slow = client.http2 && now >= stop + DRAIN_TIMEOUT;
            let is_answered = session.called.is_some() && !is_slow && !is_broken;
            sometimes!(session.called.is_none(), STOPPED);
            (STOPPED, is_answered.then_some(Told::Answer))
        } else if let (Some(fault), true) = (fault, is_broken) {
            let is_answering = session.called.is_some();
            sometimes!(is_answering && fault == Fault::Damage, DAMAGED);
            sometimes!(is_answering && fault == Fault::Alarm, ALARMED);
            (BROKEN, (!is_filled).then(|| fault.told(client.http2)))
        } else if let Some(fault) = fault.filter(|_| !is_unsure) {
            expected.extend(fault.counters(session.secure));
            let told = fault.told(client.http2);
            sometimes!(true, WRONG);
            let is_cut = is_filled && matches!(told, Told::Alert(_));
            (WRONG, (!is_cut).then_some(told))
        } else if client.reset {
            ("the client reset the connection", None)
        } else if client.ended && (!is_whole || is_unsure) {
            sometimes!(true, GONE);
            (GONE, None)
        } else if is_stopping && client.http2 && session.called.is_none() {
            // The GOAWAY tells the client to ask someone else.
            (STOPPED, Some(Told::NoAnswer))
        } else if speaks_http2 && before.free < 3 && session.called.is_none() {
            // Its request is refused, and it may ask again.
            (CROWDED, Some(Told::NoAnswer))
        } else if client.ended || is_stopping {
            sometimes!(client.ended, LEFT);
            sometimes!(is_stopping, STOPPED_LATER);
            (LEFT, Some(Told::Answer))
        } else {
            panic!("client {who} is closed on a good start: {client:?}, {session:?}")
        };
        match client.reset || is_unsure {
            // What it sent before may have been read, or not.
            true => assert!(
                counters.iter().all(|name| {
                    let is_header = session.stage == Stage::Header;
                    expected.contains(&&name[..])
                        || (is_header && name == names::proxy_protocol::ERRORS)
                        || fault.is_some_and(|fault| {
                            fault.counters(session.secure).contains(&&name[..])
                        })
                }),
                "{counters:?} are counted of client {who}, which left"
            ),
            false => assert_eq!(counters, expected, "what is counted of client {who}"),
        }
        cx.record(Event::Closed { who, because });
        drop(world);
        self.closed.push((who, told));
    }

    /// The sessions that closed are gone, with their connections: what they said arrives,
    /// unless a reset cuts it.
    fn bury(&mut self) {
        let mut world = self.world.borrow_mut();
        let World { clients, rng, .. } = &mut *world;
        for (who, told) in std::mem::take(&mut self.closed) {
            let mut client = clients.remove(&who).expect("a client");
            client.receive(usize::MAX, &self.network, rng);
            let view = self.network.connection(client.id);
            assert!(!view.held, "a session closed, and kept client {who}");
            let is_cut = view.ending == Some(Ending::Reset) && client.received < view.written;
            assert!(
                is_cut || client.reset || client.received == view.written,
                "client {who} received {} of {} bytes",
                client.received,
                view.written
            );
            // It opens nothing more behind its own alert.
            let is_deaf = matches!(client.fault, Some((Fault::Alarm, _)));
            if let Some(told) = told
                && !is_cut
                && !client.reset
                && !is_deaf
            {
                assert!(
                    client.is_told(told),
                    "client {who} must hear {told:?}: {client:?}"
                );
            }
            sometimes!(is_cut && told.is_some(), UNTOLD);
            if let Some(backend) = client.backend {
                let view = self.network.connection(backend.id);
                assert!(!view.held, "a session closed, and kept its backend");
            }
        }
    }

    /// Nothing is left to serve: each session waits for its client.
    fn check_sleep(&self) {
        let world = self.world.borrow();
        for (who, session) in &self.live {
            let client = &world.clients[who];
            let service = &self.services[client.service];
            let view = self.network.connection(client.id);
            let arrived = client.sent;
            let sleeps = format!("client {who} sleeps: {session:?}, {client:?}, {view:?}");
            let mut due = client.stage(arrived, service);
            // Its client said all of its handshake, and has no room for the end of the other
            // side. `Secured` checks that a session goes on only once that is written.
            let is_said = client.handshake.is_some_and(|end| arrived >= end);
            let is_unfinished = is_said && session.stage == Stage::Handshake && view.waits_for_room;
            if is_unfinished {
                due = Stage::Handshake;
                sometimes!(true, UNFINISHED);
            }
            assert_eq!(session.stage, due, "{sleeps}");
            let is_excused = session.excuse.is_some() || client.hinted(arrived).is_some();
            // The sniff looks at the bytes, and leaves them where they are. A flight of the
            // handshake, the settings of HTTP/2, a page or an answer leave before anything else
            // is read.
            let is_answering = session.called.is_some();
            let has_to_say = due == Stage::Handshake || client.http2 || is_answering || is_excused;
            let may_wait = due == Stage::Sniff || (has_to_say && view.waits_for_room);
            assert!(view.unread == 0 || may_wait, "{sleeps}");
            assert!(!client.reset, "{sleeps}, and it is gone");
            let shown = client.shown(arrived);
            // A session does not open what comes behind its own end, nor, with HTTP/1.1, what
            // comes behind a request before it answered. It refuses a protocol at the end of the
            // handshake.
            let is_busy = is_unfinished && client.shown(view.read).is_none()
                || !client.http2 && is_answering && view.waits_for_room;
            let is_closed_to = |fault: Fault| match fault {
                Fault::OnlyHttp2 => is_unfinished,
                _ => fault.breaks() && (view.send_ended || is_busy),
            };
            assert!(
                shown.is_none_or(|fault| fault == Fault::NotHttp || is_closed_to(fault)),
                "{sleeps}, and it is wrong"
            );
            let is_whole = client.request.is_some_and(|end| arrived >= end);
            assert!(
                !client.ended || is_whole || is_excused || view.waits_for_room,
                "{sleeps}, and it left"
            );
            let has_head = client.head.is_some_and(|end| view.read >= end);
            let has_asked = due == Stage::Http && has_head && shown.is_none();
            assert!(
                !has_asked || is_excused || session.called.is_some(),
                "{sleeps}, and no backend is called"
            );
            let held = self.event_loop.session(session.token);
            let held = held.expect("an open session");
            let is_silent = held.borrow().silent_since().is_some();
            assert!(
                is_excused || is_silent == (arrived == 0),
                "{sleeps}, {is_silent}"
            );

            let first = arrived.saturating_sub(client.header);
            sometimes!(due == Stage::Sniff && first > 0, PIECES);
        }
    }

    /// The timers that are due were served.
    fn check_missed_timeouts(&self) {
        let world = self.world.borrow();
        for (who, session) in &self.live {
            let client = &world.clients[who];
            // It hears a page as soon as the proxy knows enough, once it speaks HTTP.
            let is_told = session.excuse.is_some() || client.hinted(client.sent).is_some();
            let is_told = is_told && session.stage == Stage::Http;
            let deadline = match session.called {
                Some(_) => session.served + LONG,
                None if is_told => session.served + self.request_timeout.max(SETTINGS_TIMEOUT),
                // Too late already when it came to its last stage: its next timer ends it.
                None => (session.since + self.request_timeout).max(session.began),
            };
            assert!(
                self.now() < deadline + TICK,
                "client {who} is still there at {:?}, and had until {deadline:?}: {session:?}",
                self.now()
            );
        }
    }
}

impl Service {
    /// The stage in which a session of this listener begins.
    fn first_stage(&self) -> Stage {
        match (self.header, &self.tls, self.sniffs) {
            (true, ..) => Stage::Header,
            (_, Some(_), _) => Stage::Handshake,
            (_, _, true) => Stage::Sniff,
            _ => Stage::Http,
        }
    }
}

impl fmt::Debug for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header = if self.header { "a PROXY header, " } else { "" };
        let http = if self.sniffs {
            "HTTP or HTTP/2"
        } else {
            "HTTP"
        };
        write!(f, "{}: {header}{http}, {:?}", self.address, self.tls)
    }
}

/// Without the bytes: they are not the same in two runs of a seed, because of TLS.
impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "client {} of service {}, from {} to {}, HTTP/2 {}, eager {}, patient {}, {:?} to \
             say, bodies of {:?}, header {}, handshake {:?}, greeting {:?}, settings {:?}, head \
             {:?}, request {:?}, fault {:?}, sent {} of {}, received {}, heard {} bytes, refusal \
             {:?}, ended {}, reset {}, backend {:?}",
            self.who,
            self.service,
            self.source,
            self.destination,
            self.http2,
            self.eager,
            self.patient,
            self.words.len(),
            self.bodies,
            self.header,
            self.handshake,
            self.greeting,
            self.settings,
            self.head,
            self.request,
            self.fault,
            self.sent,
            self.end(),
            self.received,
            self.heard.len(),
            self.refusal,
            self.ended,
            self.reset,
            self.backend
                .as_ref()
                .map(|backend| (backend.heard.len(), backend.sent)),
        )
    }
}

fn client_address(rng: &mut Rng, v6: bool) -> SocketAddr {
    let host = 1 + rng.below(200) as u8;
    let port = 1024 + rng.below(50_000) as u16;
    match v6 {
        true => (
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, host.into()),
            port,
        )
            .into(),
        false => (Ipv4Addr::new(192, 0, 2, host), port).into(),
    }
}

impl Model for Worker {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let sizes = [64, 300, 2_000, 20_000, 20_000];
        let mut size = || *rng.pick(&sizes).expect("not empty");
        let (send_buffer, receive_buffer) = (size(), size());
        let network = SimNetwork::new(send_buffer, receive_buffer);
        let event_loop = EventLoop::new(&network);
        let sessions = Rc::clone(&event_loop.sessions);
        let buffers = *rng.pick(&[2, 3, 5, 20, 20, 20]).expect("not empty");
        let pool = Rc::new(RefCell::new(Pool::with_capacity(1, buffers, 16_393)));
        let mut backends = BackendMap::with_seed(rng.next_u64());
        let backend = Backend::new_at("backend", BACKEND.into(), None, None, None, clock::now());
        backends.add_backend(CLUSTER, backend);
        let backend = Rc::clone(&backends.backends[CLUSTER].backends()[0]);
        let backends = Rc::new(RefCell::new(backends));
        let mut http = HttpProxy::new(
            network.clone(),
            Rc::clone(&sessions),
            Rc::clone(&pool),
            Rc::clone(&backends),
        );
        let mut https = HttpsProxy::new(
            network.clone(),
            Rc::clone(&sessions),
            Rc::clone(&pool),
            Rc::clone(&backends),
        );
        let cluster = Cluster {
            cluster_id: CLUSTER.to_owned(),
            ..Default::default()
        };
        http.add_cluster(cluster.clone()).expect("a cluster");
        https.add_cluster(cluster).expect("a cluster");

        let request_timeout = 1 + rng.below(8) as u32;
        let services: Vec<Service> = (0..1 + rng.below(3) as u16)
            .map(|index| {
                let address: SocketAddr = match rng.chance(1, 4) {
                    true => (Ipv6Addr::LOCALHOST, 8_000 + index).into(),
                    false => (Ipv4Addr::LOCALHOST, 8_000 + index).into(),
                };
                let is_secure = rng.chance(1, 2);
                let mut service = Service {
                    address,
                    listener: Token(0),
                    header: rng.chance(1, 2),
                    sniffs: !is_secure && rng.chance(2, 3),
                    tls: is_secure.then(|| Tls::new(rng)),
                };
                service.listen(&mut http, &mut https, &sessions, request_timeout, rng);
                service
            })
            .collect();

        let every = [
            Move::Send,
            Move::Send,
            Move::Receive,
            Move::Receive,
            Move::End,
            Move::Reset,
        ];
        let mut moves: Vec<Move> = every.into_iter().filter(|_| rng.chance(2, 3)).collect();
        if moves.is_empty() {
            moves.push(Move::Send);
        }
        let services = Rc::new(services);
        let world = Rc::new(RefCell::new(World {
            rng: rng.fork(),
            services: Rc::clone(&services),
            clients: BTreeMap::new(),
            came: 0,
            connections: 0,
            serving: None,
            calls: 0,
            restless: *rng.pick(&[0, 5, 30]).expect("not empty"),
            moves,
            notes: Vec::new(),
        }));
        let others = Rc::clone(&world);
        network.meanwhile(move |network| others.borrow_mut().meanwhile(network));

        let prompt = *rng.pick(&[0, 30, 90]).expect("not empty");
        cx.record(Event::Config(format!(
            "{services:#?}, {send_buffer} bytes to send, {receive_buffer} to receive, {buffers} \
             buffers, {request_timeout} s for a request"
        )));
        Worker {
            network,
            world,
            services,
            http: Rc::new(RefCell::new(http)),
            https: Rc::new(RefCell::new(https)),
            pool,
            backend,
            live: BTreeMap::new(),
            closed: Vec::new(),
            buffers,
            send_buffer,
            request_timeout: Duration::from_secs(request_timeout.into()),
            prompt,
            event_loop,
        }
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Connect,
            Action::Move(Move::Send),
            Action::Move(Move::Receive),
            Action::Move(Move::End),
            Action::Move(Move::Reset),
            Action::Kill,
            Action::Stop,
            Action::Turn,
            Action::Wait,
            Action::Rest,
            Action::Settle,
        ]
    }

    fn weight(action: Action, phase: Part) -> u32 {
        match (action, phase) {
            (Action::Connect, Part::Chaos) => 12,
            (Action::Move(Move::Reset), Part::Chaos) => 2,
            (Action::Kill | Action::Stop, Part::Chaos) => 1,
            (Action::Connect | Action::Move(Move::Reset) | Action::Kill | Action::Stop, _) => 0,
            (Action::Move(Move::Send), _) => 30,
            (Action::Move(Move::Receive), _) => 18,
            (Action::Move(Move::End), _) => 3,
            (Action::Turn, _) => 25,
            (Action::Wait, _) => 5,
            (Action::Rest, _) => 8,
            (Action::Settle, _) => 3,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        match action {
            Action::Connect => self.open(cx),
            Action::Move(what) => self.world.borrow_mut().play(what, &self.network),
            Action::Kill => {
                if let Some(index) = cx.rng().index(self.live.len()) {
                    let token = self.live.values().nth(index).expect("in range").token;
                    let session = self.event_loop.session(token).expect("an open session");
                    self.serve(Cause::Kill, &session, cx);
                    drop(session);
                    self.bury();
                }
            }
            Action::Stop => {
                self.event_loop.stop();
                self.turn(cx);
            }
            Action::Turn => {
                self.turn(cx);
            }
            Action::Wait => {
                self.event_loop.sleep(cx.rng());
                cx.record(Event::Now(self.now()));
                self.turn(cx);
                for client in self.world.borrow_mut().clients.values_mut() {
                    client.pauses &= cx.rng().chance(1, 2);
                }
            }
            Action::Rest => self.rest(cx),
            Action::Settle => self.settle(cx),
        }
        self.flush(cx);
        if cx.rng().chance(self.prompt, 100) {
            self.turn(cx);
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        let live = self.live.len();
        let connections = self.network.connections();
        let held = |dialed: bool| {
            let held = connections.iter().filter(|(_, view)| view.held);
            held.filter(|(_, view)| view.dialed == dialed).count()
        };
        assert_eq!(held(false), live, "clients that the proxy holds");
        let sessions = self.event_loop.sessions.borrow();
        assert_eq!(sessions.nb_connections, live, "sessions that are counted");
        assert_eq!(
            sessions.slab.len(),
            self.services.len() + live + held(true),
            "tokens in use"
        );
        let buffers = |session: &Session| {
            let session = self.event_loop.session(session.token);
            let session = session.expect("an open session");
            let session = session.borrow();
            session.pool_buffers()
        };
        assert_eq!(
            self.pool.borrow().inner.used(),
            self.live.values().map(buffers).sum::<usize>(),
            "buffers in use"
        );
        assert_eq!(
            self.backend.borrow().active_connections,
            held(true),
            "connections to the backend"
        );
    }

    fn converged(&self) -> Result<(), String> {
        match self.live.is_empty() {
            true => Ok(()),
            false => Err(format!("open: {:?}", self.live.keys())),
        }
    }

    fn finish(&mut self) {
        assert_eq!(Numbers::read().gauges, [0; 4], "{GAUGES:?}");
        self.event_loop.check_timers();
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            JOINED,
            EARLY,
            ASKED_AGAIN,
            UNFINISHED,
            PIECES,
            HURRIED,
            LEFT,
            GONE,
            LATE,
            BEHIND,
            WRONG,
            UNTOLD,
            DAMAGED,
            ALARMED,
            CROWDED,
            REFUSED,
            STOPPED,
            STOPPED_LATER,
            event_loop::DROPPED,
        ]
    }

    fn describe(&self) -> String {
        let mut state = format!("at {:?}", self.now());
        let world = self.world.borrow();
        for (who, session) in &self.live {
            let client = &world.clients[who];
            let view = self.network.connection(client.id);
            write!(state, "\n{client:?}\n  {session:?}\n  {view:?}").expect("a string takes it");
        }
        state
    }
}

impl Tls {
    fn new(rng: &mut Rng) -> Self {
        let versions: &[&[_]] = &[&[&TLS13, &TLS12], &[&TLS13], &[&TLS12]];
        let groups: &[&[_]] = &[&[X25519, P256, P384], &[P256], &[X25519]];
        let protocols: &[&[_]] = &[&["h2", "http/1.1"], &["h2"], &["http/1.1"]];
        let protocols = rng.pick(protocols).expect("not empty").to_vec();
        Tls {
            versions: rng.pick(versions).expect("not empty").to_vec(),
            groups: rng.pick(groups).expect("not empty").to_vec(),
            only_http2: protocols[0] == "h2" && rng.chance(1, 3),
            protocols,
        }
    }
}

impl Service {
    /// Open the listener, with a way to the cluster.
    fn listen(
        &mut self,
        http: &mut HttpProxy<SimNetwork>,
        https: &mut HttpsProxy<SimNetwork>,
        sessions: &RefCell<SessionManager>,
        request_timeout: u32,
        rng: &mut Rng,
    ) {
        let long = LONG.as_secs() as u32;
        let frontend = RequestHttpFrontend {
            cluster_id: Some(CLUSTER.to_owned()),
            address: self.address.into(),
            hostname: HOST.to_owned(),
            path: PathRule::prefix("/".to_owned()),
            ..Default::default()
        };
        let mut sessions = sessions.borrow_mut();
        let Some(tls) = &self.tls else {
            let config = HttpListenerConfig {
                address: self.address.into(),
                expect_proxy: self.header,
                sticky_name: "sticky".to_owned(),
                front_timeout: long,
                back_timeout: long,
                connect_timeout: long,
                request_timeout,
                h2c_prior_knowledge: Some(self.sniffs),
                ..Default::default()
            };
            let listener = sessions.add_listener_slot(Protocol::HTTPListen, |token| {
                http.add_listener(config, token)
            });
            self.listener = listener.expect("a listener");
            http.add_http_frontend(frontend).expect("a frontend");
            return;
        };
        let versions = tls.versions.iter().map(|version| match *version == &TLS13 {
            true => TlsVersion::TlsV13.into(),
            false => TlsVersion::TlsV12.into(),
        });
        let config = HttpsListenerConfig {
            address: self.address.into(),
            expect_proxy: self.header,
            sticky_name: "sticky".to_owned(),
            front_timeout: long,
            back_timeout: long,
            connect_timeout: long,
            request_timeout,
            versions: versions.collect(),
            groups_list: tls
                .groups
                .iter()
                .map(|(_, name)| (*name).to_owned())
                .collect(),
            alpn_protocols: tls
                .protocols
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            disable_http11: Some(tls.only_http2),
            send_tls13_tickets: *rng.pick(&[0, 2, 4]).expect("not empty"),
            ..Default::default()
        };
        let listener = sessions.add_listener_slot(Protocol::HTTPSListen, |token| {
            https.add_listener(config, token)
        });
        self.listener = listener.expect("a listener");
        https.add_https_frontend(frontend).expect("a frontend");
        let certificate = CertificateAndKey {
            certificate: CERTIFICATE.to_owned(),
            key: KEY.to_owned(),
            ..Default::default()
        };
        https
            .add_certificate(AddCertificate {
                address: self.address.into(),
                certificate,
                expired_at: None,
            })
            .expect("a certificate");
    }
}

fn walk() -> Walk<Worker> {
    // No message and nothing to crash: every step is one of the actions.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(100)
        .settle_rounds(200)
}

#[test]
fn session_start_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn session_start_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
