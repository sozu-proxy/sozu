#![no_main]
//! Fuzz target for the vector scans of `kawa`'s HTTP/1.1 parser (issue #2057).
//!
//! `kawa` finds the end of a token 16 bytes at a time, with SSE4.2 or NEON, on a
//! processor that has one of them, and byte by byte on any other. A message
//! must read the same on both. This target runs the two and compares them.
//!
//! Grammar of the input:
//! 1. one byte, whose lowest bit says a request (`Q`) or a response (`R`);
//! 2. two bytes, big-endian: where the message is cut between two reads, modulo
//!    its length plus one;
//! 3. the message.
//!
//! Invariants asserted beyond "never panic":
//! - for each of the six classes of characters, `take_while_fast` returns what
//!   `take_while` does, and `take_while_complete_fast` what
//!   `take_while_complete` does;
//! - `parse` and `parse_scalar` leave the same message behind after each read:
//!   phase, body, blocks, detached parts and marks of the buffer;
//! - the scalar side scans no block of 16 bytes at once, and the other one does
//!   when it has one to scan. Otherwise the target would compare one scan with
//!   itself, so it stops at once on a processor without a vector scan.
//!
//! TO SEE THIS RED: write `lookup.len - 2` in place of `lookup.len` in the scan of
//! `Sse42` (`crates/kawa/src/protocol/h1/parser/scanner.rs`), which leaves out the
//! last range of each class. Measured on 2026-12-28, within seconds:
//! `assertion `left == right` failed`, the vector scan ends the message, and the
//! scalar one refuses it.
//!
//! Corpus + run instructions live in `crates/testing/fuzz/README.md`.

use std::io::Write;

use kawa::{
    h1::{self, parser::primitives, vector_blocks, NoCallbacks},
    Buffer, Kawa, Kind, SliceBuffer,
};
use libfuzzer_sys::fuzz_target;

/// What one block holds. A shorter input is scanned byte by byte everywhere.
const BLOCK: usize = 16;

/// Runs `scan`. Returns what it does and how many blocks it scanned at once.
fn counted<R>(scan: impl FnOnce() -> R) -> (R, usize) {
    let before = vector_blocks();
    let result = scan();
    (result, vector_blocks() - before)
}

macro_rules! compare {
    ($input:ident: $($class:ident)*) => {$(
        compare!($input, $class, take_while, take_while_fast);
        compare!($input, $class, take_while_complete, take_while_complete_fast);
    )*};
    ($input:ident, $class:ident, $table:ident, $fast:ident) => {{
        let name = concat!(stringify!($class), "::", stringify!($fast));
        let (expected, by_table) = counted(|| primitives::$class::$table($input));
        let (found, at_once) = counted(|| primitives::$class::$fast($input));
        assert_eq!(found, expected, "{name}");
        assert_eq!(by_table, 0, "the table of {name} scans blocks");
        assert_eq!(at_once > 0, $input.len() >= BLOCK, "{name} scans {at_once} blocks");
    }};
}

/// Parses `message` in two reads. Returns all that the parser says after each of
/// them, and how many blocks it scanned at once.
fn parse_in_two<'a>(
    parse: fn(&mut Kawa<SliceBuffer<'a>>, &mut NoCallbacks),
    buffer: &'a mut [u8],
    kind: Kind,
    message: &[u8],
    split: usize,
) -> [(String, usize); 2] {
    let mut kawa = Kawa::new(kind, Buffer::new(SliceBuffer(buffer)));
    [&message[..split], &message[split..]].map(|read| {
        kawa.storage
            .write_all(read)
            .expect("the buffer has room for the message");
        let ((), blocks) = counted(|| parse(&mut kawa, &mut NoCallbacks));
        let state = format!(
            "{:?} {:?} {:?} expects {} parsed {}..{}..{} {:?}",
            kawa.parsing_phase,
            kawa.body_size,
            kawa.blocks,
            kawa.expects,
            kawa.storage.start,
            kawa.storage.head,
            kawa.storage.end,
            kawa.detached,
        );
        (state, blocks)
    })
}

fuzz_target!(
    init: assert_ne!(
        h1::selected_scanner(),
        "scalar",
        "this processor has no vector scan (SSE4.2 or NEON): there is nothing to compare"
    ),
    |data: &[u8]| {
        let [kind, high, low, message @ ..] = data else {
            return;
        };
        compare!(message: tchar name_char vchar ck_char cv_char achar);

        let kind = match kind & 1 {
            1 => Kind::Request,
            _ => Kind::Response,
        };
        let split = usize::from(u16::from_be_bytes([*high, *low])) % (message.len() + 1);
        let (mut a, mut b) = (vec![0; message.len()], vec![0; message.len()]);
        let selected = parse_in_two(h1::parse, &mut a, kind, message, split);
        let scalar = parse_in_two(h1::parse_scalar, &mut b, kind, message, split);
        for ((selected, _), (scalar, by_table)) in selected.iter().zip(&scalar) {
            assert_eq!(selected, scalar);
            assert_eq!(*by_table, 0, "the scalar parser scans blocks");
        }
        // The first thing that is read of a request is a method: a scan of all that
        // came in the first read, if anything did.
        let first = if split == 0 { 1 } else { 0 };
        let came = if split == 0 { message.len() } else { split };
        if kind == Kind::Request && came >= BLOCK {
            assert!(selected[first].1 > 0, "the parser scans no block");
        }
    }
);
