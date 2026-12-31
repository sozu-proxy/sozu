//! A message in the river. kawa reads it where it arrived, and says what it
//! would send: pieces of the same buffer, and the few bytes that were added.

use std::fmt::Write;

use kawa::{
    AsBuffer, Block, Buffer, Kawa, Kind, OutBlock, Pair, StatusLine, Store,
    edit::{insert_headers, remove_headers},
    h1,
    h2::{converter::H2ConverterPass, hpack::Encoder},
};

use crate::{answer, given};

/// The bytes of one buffer.
pub struct Water(Box<[u8]>);

impl AsBuffer for Water {
    fn as_buffer(&self) -> &[u8] {
        &self.0
    }
    fn as_mut_buffer(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

struct Nothing;
impl h1::ParserCallbacks<Water> for Nothing {}

impl Water {
    pub fn empty() -> Self {
        Self(Box::new([]))
    }
}

/// An empty request, whose buffer holds `size` bytes.
pub fn request(size: usize) -> Kawa<Water> {
    Kawa::new(Kind::Request, Buffer::new(Water(vec![0; size].into())))
}

/// Bytes arrive, and kawa reads as far as it can.
pub fn arrive(message: &mut Kawa<Water>, bytes: &[u8]) {
    message.storage.space()[..bytes.len()].copy_from_slice(bytes);
    message.storage.fill(bytes.len());
    h1::parse(message, &mut Nothing);
}

/// What the proxy changes in a request before it goes out: `:path` and
/// `:authority` rewrite its target, a name alone removes a header, and a name
/// with a value adds one.
fn edit(message: &mut Kawa<Water>, edits: &str) {
    let mut added = Vec::new();
    for line in edits.lines() {
        let store = |text: &str| Store::from_slice(text.trim().as_bytes());
        let (name, value) = match line.strip_prefix(':') {
            Some(rest) => {
                let Some((name, value)) = rest.split_once(':') else {
                    continue;
                };
                let StatusLine::Request {
                    authority,
                    path,
                    uri,
                    ..
                } = &mut message.detached.status_line
                else {
                    continue;
                };
                match name {
                    "path" => (*path, *uri) = (store(value), store(value)),
                    _ => *authority = store(value),
                }
                continue;
            }
            None => line.split_once(':').unwrap_or((line, "")),
        };
        if value.trim().is_empty() {
            let gone = name.trim().as_bytes();
            remove_headers(message, |key| key.eq_ignore_ascii_case(gone));
        } else {
            added.push(Pair {
                key: store(name),
                val: store(value),
            });
        }
    }
    insert_headers(message, added);
}

/// `[start, end]` of a store that still is where it arrived.
fn place(store: &Store) -> Option<(usize, usize)> {
    match store {
        Store::Slice(slice) | Store::Detached(slice) => {
            Some((slice.start as usize, (slice.start + slice.len) as usize))
        }
        _ => None,
    }
}

fn blocks(message: &Kawa<Water>, out: &mut String) {
    let mut first = true;
    let mut one = |kind: &str, stores: &[&Store]| {
        let _ = write!(out, "{}[\"{kind}\"", if first { "" } else { "," });
        first = false;
        for (start, end) in stores.iter().filter_map(|store| place(store)) {
            let _ = write!(out, ",{start},{end}");
        }
        out.push(']');
    };
    for block in &message.blocks {
        match block {
            Block::StatusLine => match &message.detached.status_line {
                StatusLine::Request { method, uri, .. } => one("line", &[method, uri]),
                _ => one("line", &[]),
            },
            // The parser reads `Host` into the request line, and leaves this.
            Block::Header(Pair {
                key: Store::Empty, ..
            }) => one("host", &[]),
            Block::Header(Pair { key, val }) => one("header", &[key, val]),
            Block::Cookies => {
                let jar: Vec<_> = message
                    .detached
                    .jar
                    .iter()
                    .flat_map(|c| [&c.key, &c.val])
                    .collect();
                one("cookies", &jar);
            }
            Block::ChunkHeader(header) => one("size", &[&header.length]),
            Block::Chunk(chunk) => one("body", &[&chunk.data]),
            Block::Flags(flags) => one(
                if flags.end_stream {
                    "end"
                } else if flags.end_header {
                    "endHeaders"
                } else {
                    "endPiece"
                },
                &[],
            ),
        }
    }
}

fn quoted(bytes: &[u8], out: &mut String) {
    out.push('"');
    for c in String::from_utf8_lossy(bytes).chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// What waits to be written: `[start, end]` for bytes of the buffer, a string
/// for bytes that were not there.
fn written(message: &Kawa<Water>, out: &mut String) {
    let buffer = message.storage.buffer();
    for (i, block) in message.out.iter().enumerate() {
        let OutBlock::Store(store) = block else {
            continue;
        };
        if i > 0 {
            out.push(',');
        }
        match place(store) {
            Some((start, end)) => {
                let _ = write!(out, "[{start},{end}]");
            }
            None => quoted(store.data(buffer), out),
        }
    }
}

/// `[type, stream, length]` of each HTTP/2 frame of `bytes`.
pub fn frames(bytes: &[u8]) -> impl Iterator<Item = (u8, u32, usize)> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        let head = bytes.get(at..at + 9)?;
        let length = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
        at += 9 + length;
        Some((
            head[3],
            u32::from_be_bytes([head[5], head[6], head[7], head[8]]),
            length,
        ))
    })
}

/// Read the `message` first bytes as an HTTP/1.1 request, then change it as the
/// `edits` bytes behind them say.
#[unsafe(no_mangle)]
pub extern "C" fn river_read(message: usize, edits: usize) -> usize {
    let bytes = given(message + edits);
    let (text, edits) = bytes.split_at(message.min(bytes.len()));
    let edits = std::str::from_utf8(edits).unwrap_or_default();
    let read = || {
        let mut message = request(text.len().max(1));
        arrive(&mut message, text);
        message
    };

    let mut h1 = read();
    let mut out = format!(
        "{{\"error\":{},\"head\":{},\"whole\":{},\"blocks\":[",
        h1.is_error(),
        h1.is_main_phase() || h1.is_terminated(),
        h1.is_terminated()
    );
    blocks(&h1, &mut out);
    out.push_str("],\"http1\":[");
    // Nothing leaves before the end of the headers.
    let leaves = !h1.is_error() && (h1.is_main_phase() || h1.is_terminated());
    if leaves {
        edit(&mut h1, edits);
        h1.prepare(&mut h1::BlockConverter);
        written(&h1, &mut out);
    }
    out.push_str("],\"http2\":[");
    if leaves {
        let mut h2 = read();
        edit(&mut h2, edits);
        let mut pass = H2ConverterPass::new(16_384, b"https", vec![], vec![], vec![], None);
        let mut encoder = Encoder::new();
        let mut converter = pass.converter(&mut encoder, 1, 65_535, false, 0);
        h2.prepare(&mut converter);
        pass.reclaim(converter, &mut vec![]);
        let sent: Vec<u8> = h2
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.to_vec())
            .collect();
        for (i, (kind, stream, length)) in frames(&sent).enumerate() {
            let _ = write!(
                out,
                "{}[{kind},{stream},{length}]",
                if i > 0 { "," } else { "" }
            );
        }
    }
    out.push_str("]}");
    answer(&out)
}
