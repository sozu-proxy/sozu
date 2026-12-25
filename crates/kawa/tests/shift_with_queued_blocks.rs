//! `Kawa::consume` may shift the Buffer while a converter still has blocks to take, and
//! everything that points into the Buffer has to follow the shift: `out`, but also the blocks
//! left in `blocks`, the crumbs left in the cookie jar and the fields of a status line that
//! was not popped yet.
//!
//! A converter stops before the end of `blocks` whenever it cannot write more: an HTTP/2
//! flow control window that closes in the middle of a body is the common case. What it wrote
//! before stopping is then consumed by a write that the socket may cut anywhere. When that
//! cut falls past half the Buffer, `consume` shifts it. Rebasing `out` alone left the queued
//! blocks pointing as many bytes too far as the Buffer had moved: the peer received a body
//! of the right length in which a run of bytes had been replaced by later bytes of the same
//! message.
//!
//! Every case serializes a message through a converter that stops early and through writes
//! that are cut short, and compares the bytes that left with the message. A silent
//! relocation bug fails as loudly as a panic does.

use kawa::{
    h1, AsBuffer, Block, BlockConverter, Buffer, Chunk, ChunkHeader, Flags, Kawa, Kind, OutBlock,
    Pair, SliceBuffer, StatusLine, Store,
};

/// The H1 converter, stopped after `blocks` blocks or `body` bytes of body, whichever comes
/// first: the way a flow control window stops an H2 converter in the middle of a chunk, and
/// the way a converter that waits for the end of a header block stops in the middle of a head.
struct Stalling {
    blocks: usize,
    body: usize,
}

impl<T: AsBuffer> BlockConverter<T> for Stalling {
    fn call(&mut self, block: Block, kawa: &mut Kawa<T>) -> bool {
        if self.blocks == 0 {
            kawa.blocks.push_front(block);
            return false;
        }
        self.blocks -= 1;
        match block {
            Block::Chunk(Chunk { data }) if data.len() > self.body => {
                // The window takes the start of the chunk and the rest goes back to
                // `blocks`, as a slice of the Buffer.
                if self.body > 0 {
                    let (before, after) = data.split(self.body);
                    self.body = 0;
                    kawa.push_out(before);
                    kawa.blocks.push_front(Block::Chunk(Chunk { data: after }));
                } else {
                    kawa.blocks.push_front(Block::Chunk(Chunk { data }));
                }
                false
            }
            block => {
                if let Block::Chunk(Chunk { data }) = &block {
                    self.body -= data.len();
                }
                h1::BlockConverter.call(block, kawa)
            }
        }
    }
}

/// The H1 converter, except that it takes the trailers all at once, when their end is there: the
/// way of an HTTP/2 converter, which writes them as one header block.
#[derive(Default)]
struct WholeTrailers {
    is_past_body: bool,
    /// Write the last chunk with them, and nothing for it until then: an HTTP/2 converter has
    /// nothing to write for it.
    with_last_chunk: bool,
}

impl<T: AsBuffer> BlockConverter<T> for WholeTrailers {
    fn call(&mut self, block: Block, kawa: &mut Kawa<T>) -> bool {
        let is_last_chunk = matches!(block, Block::Flags(Flags { end_body: true, .. }));
        self.is_past_body |= is_last_chunk;
        let is_whole = kawa.blocks.iter().any(|block| {
            matches!(
                block,
                Block::Flags(Flags {
                    end_header: true,
                    ..
                })
            )
        });
        let waits = matches!(block, Block::Header(_)) || self.with_last_chunk && is_last_chunk;
        if self.is_past_body && waits && !is_whole {
            kawa.blocks.push_front(block);
            return false;
        }
        h1::BlockConverter.call(block, kawa)
    }
}

/// A body that spells its own offsets: bytes `4k` to `4k + 3` are `k`, big-endian. A run moved
/// by any distance differs from what belongs there, and tells where it came from.
fn body(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i / 4) as u32).to_be_bytes()[i % 4])
        .collect()
}

/// A request whose head fills most of a small Buffer: the request line, padding fields, a
/// `Cookie` field (the jar) and a `Host` field (the authority of the request line) both
/// past half the Buffer, then a body.
fn request(body_len: usize) -> Vec<u8> {
    let mut message = b"POST /upload HTTP/1.1\r\n".to_vec();
    for i in 0..9 {
        message.extend_from_slice(format!("X-Pad-{i}: {}\r\n", "p".repeat(20 + i)).as_bytes());
    }
    message.extend_from_slice(b"Cookie: first=1; second=22; third=333\r\n");
    message.extend_from_slice(b"Host: lolcatho.st\r\n");
    message.extend_from_slice(b"X-After: the last field\r\n");
    message.extend_from_slice(format!("Content-Length: {body_len}\r\n\r\n").as_bytes());
    message.extend_from_slice(&body(body_len));
    message
}

/// A response with the same shape: status line, padding fields, a body.
fn response(body_len: usize) -> Vec<u8> {
    let mut message = b"HTTP/1.1 200 OK\r\n".to_vec();
    for i in 0..9 {
        message.extend_from_slice(format!("X-Pad-{i}: {}\r\n", "p".repeat(24 + i)).as_bytes());
    }
    message.extend_from_slice(b"X-After: the last field\r\n");
    message.extend_from_slice(format!("Content-Length: {body_len}\r\n\r\n").as_bytes());
    message.extend_from_slice(&body(body_len));
    message
}

/// A chunked response: `len` bytes of body in one chunk, then `trailers`.
fn chunked_response(len: usize, trailers: &str) -> Vec<u8> {
    let mut message = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    message.extend_from_slice(format!("{len:04x}\r\n").as_bytes());
    message.extend_from_slice(&body(len));
    message.extend_from_slice(b"\r\n0\r\n");
    message.extend_from_slice(trailers.as_bytes());
    message
}

/// Copy as much of `message[*fed..]` as `limit` and the Buffer allow, and parse it.
fn feed(kawa: &mut Kawa<SliceBuffer>, message: &[u8], fed: &mut usize, limit: usize) -> usize {
    let size = limit
        .min(message.len() - *fed)
        .min(kawa.storage.available_space());
    kawa.storage.space()[..size].copy_from_slice(&message[*fed..*fed + size]);
    kawa.storage.fill(size);
    *fed += size;
    h1::parse(kawa, &mut h1::NoCallbacks);
    assert!(!kawa.is_error(), "the message parses");
    size
}

/// Take at most `limit` bytes off `out`, as one write the socket cut there, and return them.
fn write(kawa: &mut Kawa<SliceBuffer>, limit: usize) -> Vec<u8> {
    let buffer = kawa.storage.buffer();
    let mut accepted = Vec::new();
    for block in kawa.out.iter() {
        if accepted.len() == limit {
            break;
        }
        if let OutBlock::Store(store) = block {
            let data = store.data(buffer);
            let size = data.len().min(limit - accepted.len());
            accepted.extend_from_slice(&data[..size]);
        }
    }
    kawa.consume(accepted.len());
    accepted
}

/// Relay `message` through a Buffer of `CAPACITY` bytes, as a caller does that reads `piece` bytes
/// at a time, makes room before each read, and writes when there is something to write. Returns
/// what left, and how many times a full Buffer got room before a read.
fn relay<const CAPACITY: usize>(
    message: &[u8],
    piece: usize,
    mut converter: WholeTrailers,
) -> (Vec<u8>, usize) {
    let mut backing = vec![0u8; CAPACITY];
    let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut backing)));
    let (mut fed, mut sent, mut made_room) = (0, Vec::new(), 0);
    while fed < message.len() {
        let was_full = kawa.storage.is_full();
        kawa.make_room();
        made_room += usize::from(was_full && !kawa.storage.is_full());
        assert!(
            feed(&mut kawa, message, &mut fed, piece) > 0,
            "no room for what follows the first {fed} bytes, read {piece} at a time"
        );
        if kawa.is_main_phase() {
            kawa.prepare(&mut converter);
        }
        if !kawa.out.is_empty() {
            sent.extend_from_slice(&write(&mut kawa, usize::MAX));
        }
    }
    assert!(kawa.is_terminated() && kawa.is_completed());
    (sent, made_room)
}

/// Where `store` starts in the Buffer, if it reads from the Buffer.
fn offset(store: &Store) -> Option<usize> {
    match store {
        Store::Slice(slice) | Store::Detached(slice) => Some(slice.start as usize),
        _ => None,
    }
}

/// Every Store that is not in `out` yet, with a name for the failure messages: the blocks a
/// converter left, the cookie jar, the status line.
fn queued_stores<'a>(kawa: &'a Kawa<SliceBuffer>) -> Vec<(&'static str, &'a Store)> {
    let mut stores = Vec::new();
    for block in &kawa.blocks {
        match block {
            Block::Header(Pair { key, val }) => {
                stores.extend([("header name", key), ("header value", val)]);
            }
            Block::ChunkHeader(ChunkHeader { length }) => stores.push(("chunk size", length)),
            Block::Chunk(Chunk { data }) => stores.push(("chunk", data)),
            Block::StatusLine | Block::Cookies | Block::Flags(_) => {}
        }
    }
    for Pair { key, val } in &kawa.detached.jar {
        stores.extend([("cookie name", key), ("cookie value", val)]);
    }
    match &kawa.detached.status_line {
        StatusLine::Request {
            method,
            authority,
            path,
            uri,
            ..
        } => stores.extend([
            ("method", method),
            ("authority", authority),
            ("path", path),
            ("uri", uri),
        ]),
        StatusLine::Response { status, reason, .. } => {
            stores.extend([("status", status), ("reason", reason)]);
        }
        StatusLine::Unknown => {}
    }
    stores
}

/// The lowest Buffer offset a Store that is not in `out` yet reads from.
fn lowest_queued_offset(kawa: &Kawa<SliceBuffer>) -> Option<usize> {
    queued_stores(kawa)
        .into_iter()
        .filter_map(|(_, store)| offset(store))
        .min()
}

/// What every queued Store that reads from the Buffer reads there, in order.
fn queued_bytes(kawa: &Kawa<SliceBuffer>) -> Vec<(&'static str, Vec<u8>)> {
    let buffer = kawa.storage.buffer();
    queued_stores(kawa)
        .into_iter()
        .filter(|(_, store)| offset(store).is_some())
        .map(|(name, store)| (name, store.data(buffer).to_vec()))
        .collect()
}

/// A small deterministic generator: the cases must replay.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
}

/// Serialize `message` through a Buffer of `capacity` bytes. With a generator, the message
/// arrives in pieces, the converter stops early and the writes are cut short, all at random;
/// without one, nothing is cut. Returns what left and the number of shifts that happened
/// while blocks, crumbs or a status line were still queued.
fn serialize(
    kind: Kind,
    message: &[u8],
    capacity: usize,
    mut random: Option<&mut Random>,
) -> (Vec<u8>, usize) {
    let mut backing = vec![0u8; capacity];
    let mut kawa = Kawa::new(kind, Buffer::new(SliceBuffer(&mut backing)));
    let mut fed = 0;
    let mut sent = Vec::new();
    let mut shifts_with_queued_stores = 0;
    let mut idle = 0;
    while fed < message.len() || !kawa.is_completed() {
        let (piece, blocks, window, cut) = match random.as_mut() {
            Some(random) => (
                random.below(capacity),
                random.below(8),
                random.below(capacity),
                random.below(capacity),
            ),
            None => (usize::MAX, usize::MAX, usize::MAX, usize::MAX),
        };
        let arrived = feed(&mut kawa, message, &mut fed, piece);
        // A head is converted once it is whole: the authority of a request line is only
        // known when its `Host` field is parsed.
        if kawa.is_main_phase() {
            kawa.prepare(&mut Stalling {
                blocks,
                body: window,
            });
        }
        let end_before = kawa.storage.end;
        let queued = lowest_queued_offset(&kawa).is_some();
        let accepted = write(&mut kawa, cut);
        // `Buffer::consume` leaves `end` alone: only a shift lowers it.
        if kawa.storage.end < end_before && queued {
            shifts_with_queued_stores += 1;
        }
        assert!(
            !lowest_queued_offset(&kawa).is_some_and(|lowest| lowest < kawa.storage.start),
            "the Buffer was released under a Store that is still queued"
        );
        idle = if arrived == 0 && accepted.is_empty() {
            idle + 1
        } else {
            0
        };
        assert!(idle < 10_000, "the message makes no progress");
        sent.extend_from_slice(&accepted);
    }
    assert!(kawa.is_terminated(), "the whole message was parsed");
    (sent, shifts_with_queued_stores)
}

/// The scenario as an HTTP/2 flow control window produces it, step by step, in a Buffer of
/// the size Sōzu uses.
///
/// TO SEE THIS RED: in `Kawa::push_left`, remove the loop over `self.blocks`. The 3 000 bytes
/// of body from offset 9 000 on are then the body's bytes from offset 17 542 on: the chunk that
/// was held back reads 8 542 bytes too far, as far as the Buffer shifted.
#[test]
fn a_chunk_held_back_by_a_window_follows_the_shift() {
    let expected = body(30_000);
    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 30000\r\n\r\n";
    let mut message = head.to_vec();
    message.extend_from_slice(&expected);

    let mut backing = vec![0u8; 16_393];
    let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut backing)));
    let mut fed = 0;
    feed(&mut kawa, &message, &mut fed, head.len() + 12_000);

    // The window takes the head and 9 000 bytes of body: 3 000 bytes stay in `blocks`.
    kawa.prepare(&mut Stalling {
        blocks: usize::MAX,
        body: 9_000,
    });
    assert_eq!(kawa.blocks.len(), 1, "the rest of the chunk is held back");

    // The socket takes everything but the last 500 bytes of what was prepared: the cut is
    // past half the Buffer, so the Buffer shifts.
    let end_before = kawa.storage.end;
    let mut sent = write(&mut kawa, head.len() + 8_500);
    assert_eq!(
        end_before - kawa.storage.end,
        head.len() + 8_500,
        "the Buffer shifted by what the socket took"
    );
    sent.extend_from_slice(&write(&mut kawa, usize::MAX));

    // The backend sends more, which lands in the room the shift made, and the window opens.
    feed(&mut kawa, &message, &mut fed, usize::MAX);
    loop {
        kawa.prepare(&mut h1::BlockConverter);
        sent.extend_from_slice(&write(&mut kawa, usize::MAX));
        if fed == message.len() && kawa.is_completed() {
            break;
        }
        feed(&mut kawa, &message, &mut fed, usize::MAX);
    }

    assert_eq!(sent.len(), message.len());
    let first_difference = sent
        .iter()
        .zip(&message)
        .position(|(sent, wanted)| sent != wanted);
    assert_eq!(
        first_difference, None,
        "the body differs from what was fed, from this offset of the message on"
    );
}

/// Requests and responses through every combination a seed draws: pieces of any size, a
/// converter stopped after any number of blocks or bytes, writes cut anywhere. The head of
/// the request holds what a shift must not lose: a status line that is not popped yet,
/// cookie crumbs in the jar, header blocks, then the body chunks.
///
/// TO SEE THIS RED: in `Kawa::push_left`, remove the loop over `self.blocks` or the loop over
/// `self.detached.jar`. The status line is not covered here: the H1 converter takes it first,
/// so no shift of these cases finds it in place. It has its own case below,
/// `push_left_moves_every_store_that_reads_from_the_buffer`.
#[test]
fn early_stops_and_short_writes_never_change_the_bytes() {
    let mut shifts = 0;
    for (kind, message) in [
        (Kind::Request, request(3_000)),
        (Kind::Response, response(3_000)),
    ] {
        let (expected, _) = serialize(kind, &message, 65_536, None);
        assert!(expected.ends_with(&body(3_000)), "the reference is whole");
        for capacity in [512, 600, 1_024] {
            for seed in 1..=400u64 {
                let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                let (sent, shifted) = serialize(kind, &message, capacity, Some(&mut random));
                assert!(
                    sent == expected,
                    "{kind:?}, capacity {capacity}, seed {seed}: the bytes that left differ \
                     from the message, from offset {:?} on",
                    sent.iter()
                        .zip(&expected)
                        .position(|(sent, wanted)| sent != wanted)
                );
                shifts += shifted;
            }
        }
    }
    // The cases must reach what they are about, or the comparison proves nothing.
    assert!(
        shifts >= 1_000,
        "only {shifts} shifts happened while blocks were still queued"
    );
}

/// `Kawa::leftmost_ref` is the lowest offset anything queued reads from: a block that was
/// not converted holds the Buffer as well as a Store of `out` does. Here the authority of
/// the request line is a slice of the `Host` field, which follows ten other fields: once the
/// request line is written up to it, the lowest Store of `out` is far beyond the header
/// blocks that are still queued.
///
/// TO SEE THIS RED: in `Kawa::leftmost_ref`, remove the minimum taken over `queued`.
#[test]
fn the_buffer_is_not_released_under_a_queued_block() {
    let message = request(100);
    let (expected, _) = serialize(Kind::Request, &message, 65_536, None);

    let mut backing = vec![0u8; 1_024];
    let mut kawa = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut backing)));
    let mut fed = 0;
    feed(&mut kawa, &message, &mut fed, usize::MAX);
    assert_eq!(fed, message.len());

    // Nothing converted: the request line starts the Buffer and nothing may be released.
    assert_eq!(kawa.leftmost_ref(), 0);
    kawa.consume(0);
    assert_eq!(kawa.storage.start, 0);

    // The request line alone is converted, and written up to the authority.
    kawa.prepare(&mut Stalling {
        blocks: 1,
        body: usize::MAX,
    });
    let mut sent = write(&mut kawa, b"POST /upload HTTP/1.1\r\nHost: ".len());
    let first_header = lowest_queued_offset(&kawa).expect("header blocks are queued");
    assert!(
        kawa.out.iter().any(|block| matches!(
            block,
            OutBlock::Store(store) if offset(store).is_some_and(|authority| authority > first_header)
        )),
        "the authority must be queued, and sit beyond the header blocks"
    );
    assert!(
        kawa.storage.start <= first_header,
        "the Buffer was released up to {}, under a block queued at {first_header}",
        kawa.storage.start
    );

    // The rest leaves unchanged.
    kawa.prepare(&mut h1::BlockConverter);
    sent.extend_from_slice(&write(&mut kawa, usize::MAX));
    assert!(sent == expected, "the serialized request changed");
}

/// The Buffer ends in the middle of the trailers, and the converter waits for their end. All that
/// could leave has left, so no other write makes room for that end: the last one has to.
///
/// The short trailers follow a body longer than half of the Buffer, which `consume` shifts once
/// it knows that the trailers it holds start behind that body. The long ones follow a shorter
/// body.
///
/// TO SEE THIS RED: in `Kawa::consume`, remove the call to `make_room`, and the long trailers have
/// no room. In `Kawa::leftmost_ref`, return `storage.start` when `out` is empty and `blocks` is
/// not, and neither have.
#[test]
fn trailers_cut_by_the_end_of_the_buffer_get_room() {
    const CAPACITY: usize = 1_024;
    for first in [1, 600] {
        let trailers = format!("X-First: {}\r\nX-Second: two\r\n\r\n", "1".repeat(first));
        for cut in 0..trailers.len() {
            let framing = chunked_response(0, "").len();
            let message = chunked_response(CAPACITY - framing - cut, &trailers);

            let mut backing = vec![0u8; CAPACITY];
            let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut backing)));
            let mut converter = WholeTrailers::default();
            let mut fed = 0;
            feed(&mut kawa, &message, &mut fed, usize::MAX);
            assert_eq!(fed, message.len() - trailers.len() + cut);
            assert!(kawa.storage.is_full());

            kawa.prepare(&mut converter);
            let mut sent = write(&mut kawa, usize::MAX);
            assert!(
                !kawa.storage.is_full(),
                "no room for what follows the first {cut} bytes of the trailers"
            );

            feed(&mut kawa, &message, &mut fed, usize::MAX);
            kawa.prepare(&mut converter);
            sent.extend_from_slice(&write(&mut kawa, usize::MAX));
            assert!(kawa.is_terminated() && kawa.is_completed());
            assert!(sent == message, "the response changed");
        }
    }
}

/// `consume` cannot see everything coming: the Buffer had room left when the last of the body
/// left, and the trailers fill it before their end. A caller that makes room before it reads
/// gets that end.
///
/// TO SEE THIS RED: make `Kawa::make_room` do nothing.
#[test]
fn trailers_that_fill_the_buffer_after_the_last_write_get_room() {
    const CAPACITY: usize = 1_024;
    let trailers = format!("X-First: 1\r\nX-Second: {}\r\n\r\n", "2".repeat(800));
    let message = chunked_response(300, &trailers);
    let mut made_room = 0;
    for piece in 1..=CAPACITY {
        let (sent, rooms) = relay::<CAPACITY>(&message, piece, WholeTrailers::default());
        assert!(sent == message, "the response changed");
        made_room += rooms;
    }
    // The case must reach what it is about.
    assert!(made_room > 0, "the trailers never filled the Buffer");
}

/// The last chunk may come after the last write, and stand in front of the trailers. Nothing names
/// its size, which may have any number of digits, and an HTTP/2 converter writes nothing for it
/// that would release it. Trailers that take the whole Buffer get that room too.
///
/// TO SEE THIS RED: in `Kawa::make_room`, remove the call to `release`.
#[test]
fn trailers_get_the_room_of_the_last_chunk() {
    const CAPACITY: usize = 1_024;
    let first = "X-First: 1\r\nX-Second: ";
    let second = "2".repeat(CAPACITY - first.len() - 4);
    let message = chunked_response(300, &format!("{first}{second}\r\n\r\n"));
    let size_at = message.len() - CAPACITY - b"0\r\n".len();
    for more_digits in [0, 1, 900] {
        let mut wire = message.clone();
        wire.splice(size_at..size_at, vec![b'0'; more_digits]);
        for piece in 1..=CAPACITY {
            let converter = WholeTrailers {
                with_last_chunk: true,
                ..Default::default()
            };
            let (sent, _) = relay::<CAPACITY>(&wire, piece, converter);
            assert!(sent == message, "the response changed");
        }
    }
}

/// `Kawa::push_left` is what follows a `Buffer::shift`, whoever shifts: every Store that reads
/// from the Buffer must read the same bytes after it as before.
///
/// The status line is the one Store holder `consume` cannot shift under with the converter of
/// this crate, which takes it before anything else. So this case shifts by hand, as a caller
/// of the two public methods would, on the one layout where a request line does not start the
/// Buffer: a second request parsed behind a first one (pipelining). Nothing of that second
/// head is converted, so its request line, its cookie crumbs and its header blocks are all
/// queued, none of them at offset zero.
///
/// TO SEE THIS RED: in `Kawa::push_left`, remove the rebase of the blocks, of the cookie jar
/// or of the status line. The first Store of that group then reads the bytes found 42 bytes
/// further.
#[test]
fn push_left_moves_every_store_that_reads_from_the_buffer() {
    let first = b"GET /first HTTP/1.1\r\nHost: lolcatho.st\r\n\r\n";
    let second = request(10);
    let (expected, _) = serialize(Kind::Request, &second, 65_536, None);
    let mut pipeline = first.to_vec();
    pipeline.extend_from_slice(&second);

    let mut backing = vec![0u8; 1_024];
    let mut kawa = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut backing)));
    let mut fed = 0;
    feed(&mut kawa, &pipeline, &mut fed, usize::MAX);
    assert_eq!(fed, pipeline.len(), "both requests fit in the Buffer");

    // The first request leaves. It is shorter than half the Buffer, so nothing shifts and
    // the second one stays where it arrived.
    assert!(
        kawa.is_terminated(),
        "the parser stops at the end of the first request"
    );
    kawa.prepare(&mut h1::BlockConverter);
    assert_eq!(write(&mut kawa, usize::MAX), first);
    assert_eq!(kawa.storage.start, first.len());
    kawa.clear();

    // The second head is parsed in place and nothing of it is converted.
    h1::parse(&mut kawa, &mut h1::NoCallbacks);
    assert!(
        kawa.is_terminated() && !kawa.is_error(),
        "the second request parses"
    );
    let before = queued_bytes(&kawa);
    for group in [
        "method",
        "path",
        "authority",
        "cookie value",
        "header value",
        "chunk",
    ] {
        assert!(
            before.iter().any(|(name, _)| *name == group),
            "the case must hold a queued {group}"
        );
    }
    assert_eq!(lowest_queued_offset(&kawa), Some(first.len()));

    let amount = kawa.storage.shift();
    assert_eq!(
        amount,
        first.len(),
        "the Buffer shifted by the first request"
    );
    kawa.push_left(amount as u32);

    let after = queued_bytes(&kawa);
    assert_eq!(before.len(), after.len());
    for ((name, before), (_, after)) in before.iter().zip(&after) {
        assert!(
            before == after,
            "a {name} read {:?} before the shift and reads {:?} after it",
            String::from_utf8_lossy(before),
            String::from_utf8_lossy(after)
        );
    }
    assert_eq!(lowest_queued_offset(&kawa), Some(0));

    // And the second request leaves as if it had been alone.
    kawa.prepare(&mut h1::BlockConverter);
    let sent = write(&mut kawa, usize::MAX);
    assert!(sent == expected, "the serialized request changed");
}
