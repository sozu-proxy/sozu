//! What a peer of a [`Conversation`](crate::Conversation) hears and says over HTTP/2.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use moonpool_core::LocalProviders;
use sozu_sim::{
    http1::Kind,
    peer::{
        Chat, Endpoint, Event, Head, Part,
        http2::{Http2, Settings, Style},
    },
};

use super::{
    Mouth, Side, World,
    http::words,
    written::{BETWEEN_PIECES, Failure, Listens},
};
use crate::{conversation::Act, scenario::Pace};

/// The connection of such a peer.
pub(super) struct Frames {
    endpoint: Http2,
    /// What came on each stream, and that no step heard.
    came: BTreeMap<u32, VecDeque<Event>>,
    /// The streams of its `HEAD` requests.
    asks_for_heads: BTreeSet<u32>,
    /// How it writes.
    pace: Pace,
}

impl Frames {
    pub fn new(side: Side, is_secure: bool, settings: Settings, style: Style) -> Self {
        let kind = match side {
            Side::Client => Kind::Response,
            Side::Backend => Kind::Request,
        };
        let endpoint = Http2::new(kind, settings, style);
        Frames {
            endpoint: match is_secure {
                true => endpoint.over_tls(),
                false => endpoint,
            },
            came: BTreeMap::new(),
            asks_for_heads: BTreeSet::new(),
            pace: Pace::QUICK,
        }
    }

    /// Take what `held` has.
    pub fn receive(&mut self, held: &mut Vec<u8>) -> Result<(), Failure> {
        self.endpoint.receive(held);
        held.clear();
        let asks_for_heads = &self.asks_for_heads;
        let is_bare = |stream: u32, head: &Head| {
            asks_for_heads.contains(&stream) || matches!(head.status(), 204 | 304)
        };
        while let Some(event) = self
            .endpoint
            .next(&is_bare)
            .map_err(|why| format!("hears no HTTP/2: {why}"))?
        {
            let stream = match event {
                Event::Part(stream, _) | Event::Reset(stream, _) => stream,
                Event::GoAway(..) => 0,
            };
            self.came.entry(stream).or_default().push_back(event);
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.came.values().all(VecDeque::is_empty)
    }

    /// What came and no step heard, but for a goodbye, which is put in words.
    pub fn is_left(&mut self) -> (String, Vec<String>) {
        let mut goodbyes = String::new();
        let mut left = Vec::new();
        for event in std::mem::take(&mut self.came).into_values().flatten() {
            match event {
                Event::GoAway(last, 0) => goodbyes += &format!("GOAWAY behind {last}, "),
                other => left.push(format!("{other:?}")),
            }
        }
        (goodbyes, left)
    }

    fn next(&mut self, stream: u32) -> Option<Event> {
        self.came.get_mut(&stream)?.pop_front()
    }
}

impl<P: LocalProviders> Listens<'_, P> {
    /// Do what `act` says on `stream`, acknowledge what came, and put it in words.
    pub async fn act(
        &mut self,
        mouth: &mut Mouth<P>,
        stream: u32,
        act: &Act,
    ) -> Result<Option<String>, Failure> {
        let heard = self.hear_or_say(mouth, stream, act).await?;
        let said = self.say_frames(mouth).await;
        // The other side may have closed behind what this one heard.
        match heard {
            Some(_) => Ok(heard),
            None => said.map(|()| None),
        }
    }

    async fn hear_or_say(
        &mut self,
        mouth: &mut Mouth<P>,
        stream: u32,
        act: &Act,
    ) -> Result<Option<String>, Failure> {
        let frames = self.frames.as_mut().expect("a peer that speaks HTTP/2");
        let endpoint = &mut frames.endpoint;
        match act {
            Act::Speaks(..) => {}
            Act::Dribbles(size) => {
                frames.pace = Pace {
                    writes: *size,
                    pause: BETWEEN_PIECES,
                    ..Pace::QUICK
                };
            }
            Act::Head(start, fields, is_all) => {
                if start[0] == "HEAD" {
                    frames.asks_for_heads.insert(stream);
                }
                endpoint.head(stream, *start, fields, *is_all);
            }
            Act::AsksAtOnce(requests) => {
                for (stream, host) in requests {
                    let fields = [("host", (*host).to_owned())];
                    endpoint.head(*stream, ["GET", "/", "HTTP/1.1"], &fields, true);
                }
            }
            Act::Body(bytes, end) => {
                endpoint.body(stream, bytes, end.as_deref());
                while self.has_more_to_say(mouth, stream).await? {
                    self.more().await?;
                }
            }
            Act::BodyUntilAClose(bytes) => {
                endpoint.body(stream, bytes, None);
                while let Ok(true) = self.has_more_to_say(mouth, stream).await
                    && self.more().await.is_ok()
                {}
            }
            Act::Resets(code) => _ = endpoint.reset(stream, *code),
            Act::GoesAway(last, code) => endpoint.go_away(*last, *code),
            Act::Opens(size) => endpoint.open_window(stream, *size),
            Act::Chats(words) => endpoint.chat(*words),
            Act::IsRead => {
                endpoint.chat(Chat::Ping);
                loop {
                    self.say_frames(mouth).await?;
                    if self.frames().endpoint.is_acknowledged() {
                        break;
                    }
                    self.more().await?;
                }
            }
            Act::HearsBody(bytes) => {
                self.hear_body(mouth, stream, bytes).await?;
                return Ok(Some(format!(
                    "{stream}: {} bytes, as expected",
                    bytes.len()
                )));
            }
            Act::HearsAtMost(bytes) => {
                let mut left = &bytes[..];
                while !left.is_empty() {
                    let event = self.hear_event(mouth, stream).await?;
                    let next = match &event {
                        Event::Part(_, Part::Body(piece)) => left.strip_prefix(&piece[..]),
                        Event::Reset(..) => {
                            let came = self.frames().came.get_mut(&stream);
                            came.expect("it had this one").push_front(event);
                            break;
                        }
                        _ => None,
                    };
                    left = next.ok_or_else(|| format!("hears {event:?} before a reset"))?;
                }
            }
            Act::HearsAPage => {
                let mut page = Vec::new();
                loop {
                    match self.hear_event(mouth, stream).await? {
                        Event::Part(_, Part::Body(bytes)) => page.extend(bytes),
                        Event::Part(_, Part::End(_)) => break,
                        other => return Err(format!("hears {other:?} inside a page")),
                    }
                }
                let page = String::from_utf8_lossy(&page).into_owned();
                return Ok(Some(format!("{stream}: {page:?}")));
            }
            Act::HearsHead(_)
            | Act::HearsTheEnd(_)
            | Act::HearsAReset(_)
            | Act::HearsGoAway(..) => {
                let event = self.hear_event(mouth, stream).await?;
                return act.check(&event, self.ear.world).map(|()| {
                    Some(match event {
                        Event::Part(_, Part::Head(head)) => format!("{stream}: {}", words(&head)),
                        Event::Part(_, _) => format!("{stream}: the end"),
                        Event::Reset(_, code) => format!("{stream}: a reset with {code}"),
                        Event::GoAway(last, code) => format!("GOAWAY behind {last} with {code}"),
                    })
                });
            }
        }
        Ok(None)
    }

    fn frames(&mut self) -> &mut Frames {
        self.frames.as_mut().expect("a peer that speaks HTTP/2")
    }

    /// Write the frames that are ready.
    async fn say_frames(&mut self, mouth: &mut Mouth<P>) -> Result<(), Failure> {
        let world = self.ear.world;
        let pace = self.frames().pace;
        let words: Vec<u8> = self.frames().endpoint.out().drain(..).collect();
        if words.is_empty() {
            return Ok(());
        }
        let said = mouth.say(world, &words, pace).await;
        said.map_err(|error| format!("cannot write: {:?}", error.kind()))
    }

    /// The same, and whether a window holds back some of what this peer says on `stream`.
    async fn has_more_to_say(
        &mut self,
        mouth: &mut Mouth<P>,
        stream: u32,
    ) -> Result<bool, Failure> {
        self.say_frames(mouth).await?;
        Ok(self.frames().endpoint.is_held_back(stream))
    }

    async fn hear_event(&mut self, mouth: &mut Mouth<P>, stream: u32) -> Result<Event, Failure> {
        loop {
            if let Some(event) = self.frames().next(stream) {
                return Ok(event);
            }
            self.say_frames(mouth).await?;
            self.more().await?;
        }
    }

    /// Hear `bytes`, and no more of the body than that.
    async fn hear_body(
        &mut self,
        mouth: &mut Mouth<P>,
        stream: u32,
        bytes: &[u8],
    ) -> Result<(), Failure> {
        let mut at = 0;
        while at < bytes.len() {
            let frames = self.frames();
            let next = frames.next(stream);
            let Some(event) = next else {
                for id in [0, stream] {
                    if frames.endpoint.window(id, usize::MAX) == 0 {
                        frames.endpoint.open_window(id, WINDOW);
                    }
                }
                self.say_frames(mouth).await?;
                self.more().await?;
                continue;
            };
            let Event::Part(_, Part::Body(mut piece)) = event else {
                return Err(format!("hears {event:?} at the byte {at}"));
            };
            let rest = piece.split_off(piece.len().min(bytes.len() - at));
            if piece != bytes[at..at + piece.len()] {
                return Err(format!("hears other bytes, behind {at}"));
            }
            at += piece.len();
            if !rest.is_empty() {
                let rest = Event::Part(stream, Part::Body(rest));
                let came = self.frames().came.get_mut(&stream);
                came.expect("it had this one").push_front(rest);
            }
        }
        Ok(())
    }
}

/// How much a peer lets in once its window is used up.
const WINDOW: u32 = 65_535;

impl Act {
    /// Whether `event` is what this one waits for.
    fn check<P: LocalProviders>(&self, event: &Event, world: &World<P>) -> Result<(), Failure> {
        let is_it = match (self, event) {
            (Act::HearsHead(expected), Event::Part(_, Part::Head(head))) => {
                return expected.check(&world.plain_head(&lines(head)));
            }
            (Act::HearsTheEnd(its), Event::Part(_, Part::End(trailers))) => {
                let mine = its.iter().map(|(name, value)| (*name, *value));
                mine.eq(trailers.iter().map(|(name, value)| (&**name, &**value)))
            }
            (Act::HearsAReset(its), Event::Reset(_, code)) => its == code,
            (Act::HearsGoAway(last, code), Event::GoAway(its, why)) => (last, code) == (its, why),
            _ => false,
        };
        match is_it {
            true => Ok(()),
            false => Err(format!("hears {event:?}")),
        }
    }
}

/// A head as [`Expected`](crate::conversation::Expected) reads the ones of HTTP/1.1.
fn lines(head: &Head) -> String {
    let fields = head.fields.iter();
    let fields = fields.map(|(name, value)| format!("\r\n{name}: {value}"));
    let start = head.start.iter().filter(|word| !word.is_empty());
    let start: Vec<&str> = start.map(String::as_str).collect();
    start.join(" ") + &fields.collect::<String>()
}
