//! Several responses in one HTTP/2 connection. The scheduler of Sōzu gives the
//! order of the streams, and kawa writes their frames.

use std::fmt::Write;

use kawa::{
    Block, Buffer, Chunk, Flags, Kawa, Kind, Pair, StatusLine, Store, Version,
    h2::{converter::H2ConverterPass, hpack::Encoder, parser},
};

use crate::{
    answer, given,
    river::{Water, frames},
};

/// The scheduler, from the file the proxy is built from.
#[allow(dead_code, unused_imports)]
#[path = "../../../crates/proto/src/protocol/mux/h2_scheduler.rs"]
mod h2_scheduler;

// What that file takes from the module it is in.
type StreamId = u32;
type GlobalStreamId = usize;

/// One DATA frame, the largest that a client takes unless it says otherwise.
const FRAME: usize = 16_384;
static BODY: [u8; FRAME] = [b'~'; FRAME];

struct Response {
    id: StreamId,
    message: Kawa<Water>,
    /// The frames of its body that its backend still has to give.
    left: u32,
}

impl Response {
    fn new(id: StreamId, left: u32) -> Self {
        let mut message = Kawa::new(Kind::Response, Buffer::new(Water::empty()));
        message.detached.status_line = StatusLine::Response {
            version: Version::V20,
            code: 200,
            status: Store::Static(b"200"),
            reason: Store::Static(b"OK"),
        };
        message.push_block(Block::StatusLine);
        message.push_block(Block::Header(Pair {
            key: Store::Static(b"content-length"),
            val: Store::from_string((left as usize * FRAME).to_string()),
        }));
        message.push_block(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));
        Self { id, message, left }
    }

    /// The backend fills the buffer again as soon as it is empty.
    fn refill(&mut self) {
        if self.left == 0 || !self.message.blocks.is_empty() && self.message.blocks.len() > 3 {
            return;
        }
        if self
            .message
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Chunk(_)))
        {
            return;
        }
        self.left -= 1;
        self.message.push_block(Block::Chunk(Chunk {
            data: Store::Static(&BODY),
        }));
        if self.left == 0 {
            self.message.push_block(Block::Flags(Flags {
                end_body: true,
                end_chunk: false,
                end_header: false,
                end_stream: true,
            }));
        }
    }

    fn done(&self) -> bool {
        self.left == 0 && self.message.blocks.is_empty()
    }
}

/// Send `count` responses to a client that takes one DATA frame at a time.
/// Three bytes describe each: its urgency, whether it is incremental, and the
/// frames of its body.
#[unsafe(no_mangle)]
pub extern "C" fn river_weave(count: usize) -> usize {
    let mut scheduler = h2_scheduler::H2Scheduler::default();
    let mut responses: Vec<Response> = given(count * 3)
        .as_chunks()
        .0
        .iter()
        .enumerate()
        .map(|(i, &[urgency, incremental, frames])| {
            let id = i as StreamId * 2 + 1;
            scheduler.push_priority(
                id,
                parser::PriorityPart::Rfc9218 {
                    urgency,
                    incremental: incremental != 0,
                },
            );
            Response::new(id, u32::from(frames))
        })
        .collect();

    let mut encoder = Encoder::new();
    let mut out = String::from("[");
    while responses.iter().any(|r| !r.done()) {
        responses.iter_mut().for_each(Response::refill);
        let waiting: Vec<StreamId> = responses
            .iter()
            .filter(|r| !r.done())
            .map(|r| r.id)
            .collect();
        let (order, mut census) = scheduler.begin_pass(waiting, |_| true);
        let mut pass = H2ConverterPass::new(FRAME, b"https", vec![], vec![], vec![], None);
        for id in &order {
            let (urgency, incremental) = scheduler.priority(id);
            let peers = census.incremental_peer_count(urgency);
            let window = FRAME as i32;
            let message = &mut responses[(id / 2) as usize].message;
            let mut converter = pass.converter(&mut encoder, *id, window, incremental, peers);
            message.prepare(&mut converter);
            let consumed = window - pass.reclaim(converter, &mut vec![]);
            census.note_fired(urgency, *id, incremental, consumed);
            let sent: Vec<u8> = message
                .as_io_slice()
                .iter()
                .flat_map(|slice| slice.to_vec())
                .collect();
            message.consume(sent.len());
            for (kind, stream, length) in frames(&sent) {
                let comma = if out.len() > 1 { "," } else { "" };
                let _ = write!(out, "{comma}[{kind},{stream},{length}]");
            }
            // The client has what it can take: the next pass starts again.
            if consumed > 0 {
                break;
            }
        }
        scheduler.end_pass(order, census);
    }
    out.push(']');
    answer(&out)
}
