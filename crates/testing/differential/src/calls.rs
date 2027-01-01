//! Traffic where one side of the worker speaks HTTP/2 at least, and how a seed draws it.
//!
//! What [`Scenario`](crate::Scenario) says of races holds here too. Many exchanges share a
//! connection, which adds these rules:
//!
//! - calls come in waves. A wave starts once the one before is over, and no backend answers
//!   a call before each call of the wave is there. So the worker needs as many streams, or
//!   connections, as the wave has calls;
//! - who gives up on a call waits until nothing of it is on its way;
//! - a client of HTTP/1.1 goes on once the worker knows that the stream of its backend is
//!   over, which may come behind the last byte of the answer;
//! - who tells the worker that a connection takes no more streams does it before the end of
//!   the last answer.

use std::time::Duration;

use moonpool_walk::Rng;
use sozu_sim::{
    http1::Kind,
    peer::{
        Endpoint,
        http1::Http1,
        http2::{Http2, Settings, Style},
    },
};

use crate::scenario::{Goodbye, Header, Host, Mood, Paces, Tls, paces, padding, size, tls};

/// Why a peer gives up on a stream (RFC 9113 §7).
const INTERNAL_ERROR: u32 = 2;
const REFUSED_STREAM: u32 = 7;
const CANCEL: u32 = 8;

/// What clients call, and how the backends of the host `served` speak.
#[derive(Clone, Debug)]
pub struct Calls {
    pub callers: Vec<Caller>,
    pub served: Speaks,
}

/// Which HTTP a peer speaks.
#[derive(Clone, Copy, Debug)]
pub enum Speaks {
    Http1,
    Http2(Habits),
}

/// What a peer that speaks HTTP/2 is free to choose.
#[derive(Clone, Copy, Debug)]
pub struct Habits {
    pub settings: Settings,
    pub style: Style,
    /// It opens the window of a stream up to there.
    pub opens: u32,
    /// The same, for the one of the connection.
    pub opens_all: u32,
    /// It waits until a window is closed, and not only half of it.
    pub waits_for_the_last_byte: bool,
}

/// One client, on one connection.
#[derive(Clone, Debug)]
pub struct Caller {
    /// How long after the others it comes.
    pub late: Duration,
    pub speaks: Speaks,
    /// `None` without a proxy in front. All the clients of a listener have one, or none.
    pub header: Option<Header>,
    /// `None` in the clear.
    pub tls: Option<Tls>,
    /// A wave has one call over HTTP/1.1.
    pub waves: Vec<Vec<Call>>,
    pub parts: Parts,
    pub paces: Paces,
}

/// How a client ends its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parts {
    /// It ends its stream.
    Ends,
    /// It says that it takes no more streams (`GOAWAY`), then ends its own.
    GoesAway,
    Resets,
    /// It says nothing more, and waits until the worker has enough.
    Waits,
}

/// One request, and what its backend answers.
#[derive(Clone, Debug)]
pub struct Call {
    pub method: &'static str,
    pub host: Host,
    /// How long a field of the request is, that says nothing.
    pub padding: usize,
    pub body: Option<Content>,
    pub reply: Reply,
    pub mishap: Option<Mishap>,
}

#[derive(Clone, Debug)]
pub struct Reply {
    /// A `103 Early Hints` comes first.
    pub hints: bool,
    pub status: u16,
    /// As [`Call::padding`].
    pub padding: usize,
    pub body: Content,
}

/// The body of a message.
#[derive(Clone, Copy, Debug)]
pub struct Content {
    pub size: usize,
    /// A field says how long it is.
    pub is_measured: bool,
    /// The size of a chunk, over HTTP/1.1.
    pub chunk: usize,
    /// A field comes behind it. Such a body is not measured.
    pub has_trailers: bool,
}

/// What goes wrong with a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mishap {
    /// The client gives up once its backend was asked, and it does not answer.
    ClientLeaves(u32),
    /// The same, once half of the answer came. No more was sent.
    ClientLeavesInside(u32),
    /// The backend gives up on the stream instead of an answer, or ends the connection over
    /// HTTP/1.1.
    BackendLeaves(u32),
    /// The same, once the client has half of the answer.
    BackendLeavesInside(u32),
    /// The backend never answers.
    Silence,
    /// The backend stops in the middle of the answer.
    SilenceInside,
    /// The backend says that its connection takes no more requests.
    BackendIsDone,
    /// The backend ends the connection behind the last byte of its answer. The client goes
    /// on once the worker saw that.
    BackendHangsUp,
}

impl Speaks {
    pub fn is_http2(self) -> bool {
        matches!(self, Speaks::Http2(_))
    }

    /// Its side of a connection, where it receives `kind`.
    pub(crate) fn endpoint(self, kind: Kind, is_secure: bool) -> Box<dyn Endpoint> {
        match self {
            Speaks::Http1 => Box::new(Http1::new(kind)),
            Speaks::Http2(habits) => {
                let endpoint = Http2::new(kind, habits.settings, habits.style);
                Box::new(if is_secure {
                    endpoint.over_tls()
                } else {
                    endpoint
                })
            }
        }
    }

    /// The stream of its `n`th message.
    pub(crate) fn stream(self, n: usize) -> u32 {
        let n = u32::try_from(n).expect("a few calls");
        match self {
            Speaks::Http1 => n,
            Speaks::Http2(_) => 2 * n + 1,
        }
    }

    /// The opposite.
    pub(crate) fn number(self, stream: u32) -> usize {
        match self {
            Speaks::Http1 => stream as usize,
            Speaks::Http2(_) => (stream / 2) as usize,
        }
    }
}

impl Caller {
    pub(crate) fn calls(&self) -> impl Iterator<Item = &Call> {
        self.waves.iter().flatten()
    }

    /// The call `n`, how many calls of its wave ask a backend, and the number of the wave.
    pub(crate) fn call(&self, n: usize) -> (&Call, usize, usize) {
        let mut first = 0;
        for (number, wave) in self.waves.iter().enumerate() {
            if let Some(call) = wave.get(n - first) {
                let served = wave.iter().filter(|call| call.host == Host::Served);
                return (call, served.count(), number);
            }
            first += wave.len();
        }
        unreachable!("no call has the number {n}")
    }

    /// The other calls of the wave of `n`.
    pub(crate) fn beside(&self, n: usize) -> impl Iterator<Item = usize> + Clone {
        let mut first = 0;
        let wave = self.waves.iter().map(|wave| {
            first += wave.len();
            first - wave.len()..first
        });
        let wave = { wave }
            .find(|wave| wave.contains(&n))
            .expect("a wave of it");
        wave.filter(move |other| *other != n)
    }

    /// Whether the worker closes the connection behind the last answer, on its own.
    pub(crate) fn is_left_by_the_worker(&self) -> bool {
        let last = self.calls().last().expect("at least one");
        // The worker counts the goodbye of a client that went away, when it finds it.
        let has_a_last_word = self.parts == Parts::GoesAway && self.tls.is_some();
        self.parts == Parts::Waits
            || has_a_last_word && self.speaks.is_http2()
            || !self.speaks.is_http2()
                && (last.host != Host::Served || last.mishap.is_some_and(Mishap::ends_http1))
    }
}

impl Mishap {
    /// Whether the worker closes the connection of a client of HTTP/1.1 behind it.
    fn ends_http1(self) -> bool {
        !matches!(self, Mishap::BackendIsDone | Mishap::BackendHangsUp)
    }

    /// Whether the answer stops at its half.
    fn is_inside(self) -> bool {
        matches!(
            self,
            Mishap::ClientLeavesInside(_) | Mishap::BackendLeavesInside(_) | Mishap::SilenceInside
        )
    }
}

impl Call {
    /// Whether its answer ends with its head. A call that no backend answers has none.
    pub(crate) fn has_a_bare_answer(&self) -> bool {
        let is_bare = self.method == "HEAD" || matches!(self.reply.status, 204 | 304);
        let has_none = matches!(
            self.mishap,
            Some(Mishap::ClientLeaves(_) | Mishap::BackendLeaves(_) | Mishap::Silence)
        );
        is_bare && self.host == Host::Served && !has_none
    }

    /// Whether a client of HTTP/1.1 may have all of its answer before a backend of HTTP/2
    /// ends the stream: the head says how long the answer is.
    pub(crate) fn may_be_whole_early(&self) -> bool {
        let is_whole = !self.mishap.is_some_and(Mishap::ends_http1);
        let is_measured = self.reply.body.is_measured && self.host == Host::Served && is_whole;
        is_measured || self.has_a_bare_answer()
    }

    /// Whether its backend stops at the half of the answer.
    pub(crate) fn is_cut_inside(&self) -> bool {
        self.mishap.is_some_and(Mishap::is_inside)
    }
}

/// Clients and backends of which one speaks HTTP/2 at least.
pub(crate) fn draw(rng: &mut Rng, mood: Mood, is_secure: bool) -> Calls {
    let served = match rng.below(2) {
        0 => Speaks::Http1,
        _ => Speaks::Http2(habits(rng)),
    };
    let callers = 1 + rng.below(3);
    let callers = (0..callers).map(|_| {
        let speaks = match rng.below(4) {
            0 if served.is_http2() => Speaks::Http1,
            _ => Speaks::Http2(habits(rng)),
        };
        caller(rng, mood, speaks, is_secure)
    });
    Calls {
        callers: callers.collect(),
        served,
    }
}

fn habits(rng: &mut Rng) -> Habits {
    let window = [1, 1_000, 20_000, 65_535, 1 << 20][rng.below(5) as usize];
    Habits {
        settings: Settings {
            header_table_size: [0, 100, 4_096][rng.below(3) as usize],
            max_concurrent_streams: 100,
            initial_window: window,
            max_frame_size: [16_384, 100_000][rng.below(2) as usize],
        },
        style: Style {
            piece: [500, 5_000, 16_384, 100_000][rng.below(4) as usize],
            ends_alone: rng.chance(1, 3),
            starts_alone: rng.chance(1, 5),
            pauses: rng.chance(1, 5),
            padding: [None, None, None, Some(0), Some(3), Some(255)][rng.below(6) as usize],
        },
        opens: window.max([5_000, 65_535, 1 << 20][rng.below(3) as usize]),
        opens_all: [65_535, 1 << 20][rng.below(2) as usize],
        waits_for_the_last_byte: rng.chance(1, 2),
    }
}

fn caller(rng: &mut Rng, mood: Mood, speaks: Speaks, is_secure: bool) -> Caller {
    let waves = 1 + rng.below(3);
    let most = if speaks.is_http2() { 5 } else { 1 };
    let mut waves: Vec<Vec<Call>> = (0..waves)
        .map(|_| (0..1 + rng.below(most)).map(|_| call(rng)).collect())
        .collect();
    let mut parts = [Parts::Ends, Parts::GoesAway, Parts::Resets][rng.below(3) as usize];
    if mood == Mood::Silent && rng.chance(1, 2) {
        parts = Parts::Waits;
    }
    // One call at the most goes wrong, over HTTP/1.1 the last one.
    let wave = match speaks {
        Speaks::Http1 => waves.len() - 1,
        Speaks::Http2(_) => rng.below(waves.len() as u64) as usize,
    };
    let wave = &mut waves[wave];
    let number = rng.below(wave.len() as u64) as usize;
    let unlucky = &mut wave[number];
    match rng.below(if mood == Mood::Silent { 12 } else { 10 }) {
        0 => unlucky.without_body(Host::Refused),
        1 => unlucky.without_body(Host::Unknown),
        2 | 3 if speaks.is_http2() => {
            let code = [CANCEL, INTERNAL_ERROR][rng.below(2) as usize];
            unlucky.goes_wrong(match rng.chance(1, 2) {
                true => Mishap::ClientLeaves(code),
                false => Mishap::ClientLeavesInside(code),
            });
        }
        4 | 5 => {
            let code = [CANCEL, INTERNAL_ERROR, REFUSED_STREAM][rng.below(3) as usize];
            unlucky.goes_wrong(match rng.chance(1, 2) {
                true => Mishap::BackendLeaves(code),
                false => Mishap::BackendLeavesInside(code),
            });
        }
        6 => unlucky.goes_wrong(Mishap::BackendIsDone),
        7 => unlucky.goes_wrong(Mishap::BackendHangsUp),
        10 => unlucky.goes_wrong(Mishap::Silence),
        11 => unlucky.goes_wrong(Mishap::SilenceInside),
        _ => {}
    }
    let tls = is_secure.then(|| {
        let mut tls = tls(rng);
        tls.offer.protocols = match speaks {
            Speaks::Http1 => tls.offer.protocols,
            Speaks::Http2(_) => vec!["h2", "http/1.1"],
        };
        if parts == Parts::Waits {
            tls.goodbye = Goodbye::Nothing;
        }
        tls
    });
    Caller {
        late: Duration::from_micros(rng.below(3_000)),
        speaks,
        header: None,
        tls,
        waves,
        parts,
        paces: paces(rng),
    }
}

fn call(rng: &mut Rng) -> Call {
    let methods = ["GET", "GET", "POST", "POST", "PUT", "HEAD", "DELETE"];
    let method = *rng.pick(&methods).expect("some");
    let statuses = [200, 200, 200, 201, 204, 304, 404, 500];
    let status = *rng.pick(&statuses).expect("some");
    Call {
        method,
        host: Host::Served,
        padding: padding(rng),
        body: matches!(method, "POST" | "PUT").then(|| content(rng)),
        reply: Reply {
            hints: rng.chance(1, 6),
            status,
            padding: padding(rng),
            body: content(rng),
        },
        mishap: None,
    }
}

fn content(rng: &mut Rng) -> Content {
    let has_trailers = rng.chance(1, 5);
    Content {
        size: size(rng),
        is_measured: !has_trailers && rng.chance(1, 2),
        chunk: 1 + rng.below(40_000) as usize,
        has_trailers,
    }
}

impl Call {
    fn without_body(&mut self, host: Host) {
        self.host = host;
        self.method = "GET";
        self.body = None;
    }

    fn goes_wrong(&mut self, mishap: Mishap) {
        if mishap.is_inside() {
            self.method = "GET";
            self.body = None;
            self.reply.status = 200;
            self.reply.body.size += 2;
        }
        self.mishap = Some(mishap);
    }
}
