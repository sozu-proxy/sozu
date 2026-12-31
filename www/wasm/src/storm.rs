//! The moon basin: a small garden in the water, and a storm that a seed draws.
//!
//! moonpool-walk, from the Moonpool project, draws what happens: bytes come in
//! pieces of any size, and lanterns go out at any moment. kawa reads, the round
//! robin of Sōzu chooses. The rest is a model written for the garden, in two
//! versions: one that is right, and one that is wrong on purpose. Each request
//! is a `PUT`, which may be sent twice.

use std::fmt::Write;

use kawa::{Kawa, h1};
use moonpool_walk::{Cx, Harness, Model};

use crate::{
    answer,
    clearing::Clearing,
    river::{Water, arrive, request},
};

const REQUESTS: usize = 4;
const LANTERNS: usize = 4;
/// The storm lasts this many steps, then the garden has this many to recover.
const STORM: u32 = 110;
const CALM: u32 = 600;

fn text(i: usize) -> String {
    let body = ["a stone", "a lantern", "a bamboo", "a carp"][i];
    let length = body.len();
    format!(
        "PUT /garden/{i} HTTP/1.1\r\nHost: example.com\r\nContent-Length: {length}\r\n\r\n{body}"
    )
}

/// What `i` looks like once kawa wrote it whole.
fn forwarded(i: usize) -> Vec<u8> {
    let mut message = request(256);
    arrive(&mut message, text(i).as_bytes());
    drain(&mut message)
}

/// Take what is ready to go.
fn drain(message: &mut Kawa<Water>) -> Vec<u8> {
    message.prepare(&mut h1::BlockConverter);
    let bytes: Vec<u8> = message
        .as_io_slice()
        .iter()
        .flat_map(|slice| slice.to_vec())
        .collect();
    message.consume(bytes.len());
    bytes
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Arrive,
    Send,
    Answer,
}

/// What the garden shows, in the order it happened.
#[derive(Debug)]
enum Event {
    /// So many bytes of the request arrived.
    Arrived(usize),
    /// kawa has read the headers.
    Read,
    Chosen(usize),
    /// No lantern is lit.
    Nobody,
    Sent(usize, usize),
    Out(usize),
    Lit(usize),
    /// The lantern in use went out: so many bytes are lost with it.
    Lost(usize, usize),
    Answered(usize),
    Wrong(usize),
}

struct Garden {
    broken: bool,
    clearing: Clearing,
    lit: [bool; LANTERNS],
    /// The request in progress, and how much of it arrived.
    current: usize,
    arrived: usize,
    message: Kawa<Water>,
    /// What kawa gave to send, kept until the answer, and how much of it went
    /// to the lantern in use.
    ready: Vec<u8>,
    sent: usize,
    lantern: Option<usize>,
    /// The request was sent again already.
    again: bool,
    /// What that lantern got.
    got: Vec<u8>,
    wrong: bool,
}

impl Garden {
    fn new(broken: bool) -> Self {
        Self {
            broken,
            clearing: Clearing::new(0, &[100; LANTERNS], 0),
            lit: [true; LANTERNS],
            current: 0,
            arrived: 0,
            message: request(256),
            ready: vec![],
            sent: 0,
            lantern: None,
            again: false,
            got: vec![],
            wrong: false,
        }
    }

    fn over(&self) -> bool {
        self.current == REQUESTS || self.wrong
    }

    fn send(&mut self, cx: &mut Cx<'_, Self>) {
        // Nothing leaves before the end of the headers.
        if !self.message.is_main_phase() && !self.message.is_terminated() {
            return;
        }
        let more = drain(&mut self.message);
        self.ready.extend(more);
        let lantern = match self.lantern {
            Some(lantern) => lantern,
            None => {
                let lit = self.lit;
                let Some(chosen) = self.clearing.pick(|i| lit[i], None) else {
                    return cx.record(Event::Nobody);
                };
                self.lantern = Some(chosen);
                self.got.clear();
                cx.record(Event::Chosen(chosen));
                chosen
            }
        };
        let left = self.ready.len() - self.sent;
        // The oracle: a lantern reads the request from its first byte.
        let misses = self.got.len() != self.sent;
        if left > 0 {
            let n = 1 + cx.rng().below(left.min(48) as u64) as usize;
            self.got.extend(&self.ready[self.sent..self.sent + n]);
            self.sent += n;
            cx.record(Event::Sent(lantern, n));
        }
        if misses || !forwarded(self.current).starts_with(&self.got) {
            self.wrong = true;
            cx.record(Event::Wrong(lantern));
        }
    }
}

impl Model for Garden {
    type Msg = ();
    type Node = usize;
    type Action = Action;
    type Event = Event;

    fn new(_: &mut Cx<'_, Self>) -> Self {
        Garden::new(false)
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        if self.over() {
            return;
        }
        let whole = text(self.current);
        match action {
            Action::Arrive => {
                let left = &whole.as_bytes()[self.arrived..];
                if left.is_empty() {
                    return;
                }
                let n = 1 + cx.rng().below(left.len().min(40) as u64) as usize;
                let read = self.message.is_main_phase();
                arrive(&mut self.message, &left[..n]);
                self.arrived += n;
                cx.record(Event::Arrived(n));
                if !read && (self.message.is_main_phase() || self.message.is_terminated()) {
                    cx.record(Event::Read);
                }
            }
            Action::Send => self.send(cx),
            Action::Answer => {
                let Some(lantern) = self.lantern else { return };
                if self.arrived < whole.len() || self.got != forwarded(self.current) {
                    return;
                }
                cx.record(Event::Answered(lantern));
                self.current += 1;
                self.arrived = 0;
                self.message = request(256);
                self.ready.clear();
                self.sent = 0;
                self.lantern = None;
                self.again = false;
            }
        }
    }

    fn deliver(&mut self, (): (), _: &mut Cx<'_, Self>) {}

    fn nodes(&self) -> Vec<usize> {
        (0..LANTERNS).collect()
    }
    fn is_up(&self, node: &usize) -> bool {
        self.lit[*node]
    }

    fn crash(&mut self, &node: &usize, cx: &mut Cx<'_, Self>) {
        self.lit[node] = false;
        cx.record(Event::Out(node));
        if self.lantern == Some(node) {
            cx.record(Event::Lost(node, self.sent));
            self.lantern = None;
            // The next lantern has read nothing: everything starts again. The
            // version that is wrong on purpose does it once for a request. The
            // second time, it goes on from where it was.
            if !(self.broken && self.again) {
                self.sent = 0;
            }
            self.again = true;
        }
    }
    fn restart(&mut self, &node: &usize, cx: &mut Cx<'_, Self>) {
        self.lit[node] = true;
        cx.record(Event::Lit(node));
    }
}

/// Run the storm of `seed` to its end.
fn run(seed: u64, broken: bool) -> Harness<Garden> {
    let mut walk = Harness::build(seed, 1, |_| Garden::new(broken));
    for step in 0..STORM + CALM {
        if walk.model().over() {
            break;
        }
        if step == STORM {
            walk.calm();
        }
        let storm = step < STORM;
        let (lit, out): (Vec<_>, Vec<_>) = (0..LANTERNS).partition(|&i| walk.model().lit[i]);
        let chances = [
            40,
            36,
            16,
            if storm && !lit.is_empty() { 3 } else { 0 },
            if out.is_empty() { 0 } else { 8 },
        ];
        match walk.rng().weighted(&chances) {
            Some(0) => walk.act(Action::Arrive),
            Some(1) => walk.act(Action::Send),
            Some(2) => walk.act(Action::Answer),
            Some(3) => {
                if let Some(&node) = walk.rng().pick(&lit) {
                    walk.crash(&node);
                }
            }
            _ => {
                if let Some(&node) = walk.rng().pick(&out) {
                    walk.restart(&node);
                }
            }
        }
    }
    walk
}

/// The storm of `seed`: `right`, and one `[what, lantern, bytes]` for each
/// event.
#[unsafe(no_mangle)]
pub extern "C" fn storm(seed: u64, broken: u32) -> usize {
    let walk = run(seed, broken != 0);
    let right = !walk.model().wrong && walk.model().current == REQUESTS;
    let mut out = format!("{{\"right\":{right},\"events\":[");
    for (i, event) in walk.into_run().events().enumerate() {
        let (what, lantern, bytes) = match event {
            Event::Arrived(n) => ("arrived", 0, *n),
            Event::Read => ("read", 0, 0),
            Event::Chosen(l) => ("chosen", *l, 0),
            Event::Nobody => ("nobody", 0, 0),
            Event::Sent(l, n) => ("sent", *l, *n),
            Event::Out(l) => ("out", *l, 0),
            Event::Lit(l) => ("lit", *l, 0),
            Event::Lost(l, n) => ("lost", *l, *n),
            Event::Answered(l) => ("answered", *l, 0),
            Event::Wrong(l) => ("wrong", *l, 0),
        };
        let comma = if i > 0 { "," } else { "" };
        let _ = write!(out, "{comma}[\"{what}\",{lantern},{bytes}]");
    }
    out.push_str("]}");
    answer(&out)
}

/// Run `count` storms from the seed `from`. Returns how far the first one that
/// goes wrong is, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn storms(from: u64, count: u32, broken: u32) -> i32 {
    let wrong = |seed| {
        let walk = run(seed, broken != 0);
        walk.model().wrong || walk.model().current < REQUESTS
    };
    (0..count)
        .find(|&i| wrong(from.wrapping_add(u64::from(i))))
        .map_or(-1, |i| i as i32)
}
