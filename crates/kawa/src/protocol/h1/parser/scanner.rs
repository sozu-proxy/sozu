//! Finds where a token ends: at the first byte outside a class of characters.
//!
//! [`super::parse`] chooses its scanner once, and the parsers of
//! [`super::primitives`] are compiled for each of them.

#[cfg(all(
    feature = "simd",
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
pub(crate) use neon::Neon as Baseline;
#[cfg(all(feature = "simd", target_arch = "x86_64"))]
pub(crate) use sse42::Sse42;
#[cfg(not(all(
    feature = "simd",
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
)))]
pub(crate) use Table as Baseline;

use nom::{Err as NomError, IResult, Needed};

use super::primitives::CharLookup;

/// A class of characters as a type, for a scan to be compiled with its ranges.
pub(crate) trait CharClass {
    const LOOKUP: CharLookup;
}

/// A way to scan. A value of it proves that the processor can: scanning is safe.
///
/// `#[inline(always)]`, here and on what takes a scanner, puts the scans in the
/// function that enables the instructions they need.
pub(crate) trait Scanner: Copy {
    const NAME: &'static str;

    /// The index of the first byte outside the class, or the length of the input.
    fn scan<C: CharClass>(self, input: &[u8]) -> usize;

    /// Returns the rest of the input, and the longest string that fits the rule
    ///
    /// Will return a Err::Incomplete(Needed::Unknown) if the pattern reaches the end of the input.
    #[inline(always)]
    fn take_while<C: CharClass>(self, input: &[u8]) -> IResult<&[u8], &[u8]> {
        let end = self.scan::<C>(input);
        if end == input.len() {
            return Err(NomError::Incomplete(Needed::Unknown));
        }
        let (taken, rest) = input.split_at(end);
        Ok((rest, taken))
    }

    /// [`Self::take_while`] for an input that is whole: the pattern may reach its end.
    #[inline(always)]
    fn take_while_complete<C: CharClass>(self, input: &[u8]) -> IResult<&[u8], &[u8]> {
        let (taken, rest) = input.split_at(self.scan::<C>(input));
        Ok((rest, taken))
    }
}

/// Byte by byte, in the table of the class.
#[derive(Clone, Copy)]
pub(crate) struct Table;

impl Scanner for Table {
    const NAME: &'static str = "scalar";

    #[inline(always)]
    fn scan<C: CharClass>(self, input: &[u8]) -> usize {
        let table = const { &C::LOOKUP.table };
        let mut end = 0;
        while end < input.len() && table[input[end] as usize] {
            end += 1;
        }
        end
    }
}

/// The best scanner of this processor, chosen again at each scan: for a caller
/// that did not choose one.
#[derive(Clone, Copy)]
pub(crate) struct Detected;

impl Scanner for Detected {
    const NAME: &'static str = "detected";

    #[inline(always)]
    fn scan<C: CharClass>(self, input: &[u8]) -> usize {
        #[cfg(all(feature = "simd", target_arch = "x86_64"))]
        if let Some(scanner) = Sse42::detect() {
            return scanner.scan::<C>(input);
        }
        Baseline.scan::<C>(input)
    }
}

/// How [`super::parse`] scans a head on this processor: `sse4.2`, `neon`, or
/// `scalar`, byte by byte.
pub fn selected_scanner() -> &'static str {
    #[cfg(all(feature = "simd", target_arch = "x86_64"))]
    if Sse42::detect().is_some() {
        return Sse42::NAME;
    }
    Baseline::NAME
}

#[cfg(any(test, fuzzing))]
thread_local! {
    static VECTOR_BLOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many blocks of 16 bytes the calling thread has scanned at once so far,
/// to tell which scanner ran.
#[cfg(any(test, fuzzing))]
pub fn vector_blocks() -> usize {
    VECTOR_BLOCKS.with(std::cell::Cell::get)
}

#[cfg(all(feature = "simd", target_arch = "x86_64"))]
mod sse42 {
    use std::arch::x86_64::{
        _mm_cmpestri, _mm_loadu_si128, _SIDD_CMP_RANGES, _SIDD_LEAST_SIGNIFICANT, _SIDD_UBYTE_OPS,
    };

    use super::{CharClass, Scanner, Table};

    /// 16 bytes at a time, with an instruction of SSE4.2 that compares them with
    /// up to 8 ranges. Only [`Sse42::detect`] makes one.
    #[derive(Clone, Copy)]
    pub(crate) struct Sse42(());

    impl Sse42 {
        #[inline]
        pub(crate) fn detect() -> Option<Self> {
            std::is_x86_feature_detected!("sse4.2").then_some(Self(()))
        }
    }

    impl Scanner for Sse42 {
        const NAME: &'static str = "sse4.2";

        #[inline(always)]
        fn scan<C: CharClass>(self, input: &[u8]) -> usize {
            // SAFETY: a `Sse42` only exists on a processor that has SSE4.2.
            unsafe { scan::<C>(input) }
        }
    }

    /// # Safety
    ///
    /// The processor has SSE4.2.
    #[inline]
    #[target_feature(enable = "sse4.2")]
    unsafe fn scan<C: CharClass>(input: &[u8]) -> usize {
        let lookup = const { &C::LOOKUP };
        let mut start = 0;
        while let Some(block) = input[start..].first_chunk::<16>() {
            #[cfg(any(test, fuzzing))]
            super::VECTOR_BLOCKS.with(|blocks| blocks.set(blocks.get() + 1));
            // SAFETY: both loads read 16 bytes that a reference covers, at any
            // alignment, and the caller has SSE4.2.
            let index = unsafe {
                _mm_cmpestri(
                    _mm_loadu_si128(lookup.ranges.as_ptr().cast()),
                    lookup.len,
                    _mm_loadu_si128(block.as_ptr().cast()),
                    16,
                    _SIDD_LEAST_SIGNIFICANT | _SIDD_CMP_RANGES | _SIDD_UBYTE_OPS,
                )
            };
            if index != 16 {
                return start + index as usize;
            }
            start += 16;
        }
        start + Table.scan::<C>(&input[start..])
    }
}

#[cfg(all(
    feature = "simd",
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
mod neon {
    use std::arch::aarch64::{
        vcleq_u8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vorrq_u8, vreinterpret_u64_u8,
        vreinterpretq_u16_u8, vshrn_n_u16, vsubq_u8,
    };

    use super::{CharClass, Scanner, Table};

    /// 16 bytes at a time, compared with one range after the other. Every
    /// processor of the target has NEON: there is nothing to detect.
    #[derive(Clone, Copy)]
    pub(crate) struct Neon;

    impl Scanner for Neon {
        const NAME: &'static str = "neon";

        #[inline(always)]
        fn scan<C: CharClass>(self, input: &[u8]) -> usize {
            let lookup = const { &C::LOOKUP };
            let mut start = 0;
            while let Some(block) = input[start..].first_chunk::<16>() {
                #[cfg(any(test, fuzzing))]
                super::VECTOR_BLOCKS.with(|blocks| blocks.set(blocks.get() + 1));
                // SAFETY: the load reads the 16 bytes of `block`, and this module
                // is only compiled for a target that has NEON.
                let outside = unsafe {
                    let bytes = vld1q_u8(block.as_ptr());
                    let mut outside = vdupq_n_u8(0);
                    for range in lookup.ranges[..lookup.len as usize].chunks_exact(2) {
                        let (first, last) = (range[0], range[1]);
                        // A byte below `first` wraps around, above every width.
                        let offset = vsubq_u8(bytes, vdupq_n_u8(first));
                        let in_range = vcleq_u8(offset, vdupq_n_u8(last - first));
                        outside = vorrq_u8(outside, in_range);
                    }
                    // Four bits per byte, as NEON cannot take one bit of each.
                    let mask = vshrn_n_u16::<4>(vreinterpretq_u16_u8(outside));
                    vget_lane_u64::<0>(vreinterpret_u64_u8(mask))
                };
                if outside != 0 {
                    return start + outside.trailing_zeros() as usize / 4;
                }
                start += 16;
            }
            start + Table.scan::<C>(&input[start..])
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;

    use super::*;
    use crate::{
        h1::{
            parse, parse_scalar,
            parser::primitives::{
                achar, ck_char, cv_char, name_char, parse_single_crumb, tchar, vchar,
            },
            NoCallbacks,
        },
        Buffer, Kawa, Kind, SliceBuffer,
    };

    /// Whether the scans should read 16 bytes at a time here, found without the
    /// code under test. CI sets `KAWA_REQUIRE_SIMD` where they must.
    pub(crate) fn expects_vector_scan() -> bool {
        #[cfg(target_arch = "x86_64")]
        let expected = cfg!(feature = "simd") && std::is_x86_feature_detected!("sse4.2");
        #[cfg(not(target_arch = "x86_64"))]
        let expected = cfg!(all(
            feature = "simd",
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ));
        if !expected {
            assert!(
                std::env::var_os("KAWA_REQUIRE_SIMD").is_none(),
                "KAWA_REQUIRE_SIMD is set, and there is no vector scan here"
            );
            println!("no vector scan here: the table is compared with itself");
        }
        expected
    }

    /// The blocks that `run` scans at once.
    fn blocks_of(run: impl FnOnce()) -> usize {
        let before = vector_blocks();
        run();
        vector_blocks() - before
    }

    /// Parses `message` in two reads. Returns all that the parser says after each
    /// of them.
    fn parse_in_two<'a>(
        parse: fn(&mut Kawa<SliceBuffer<'a>>, &mut NoCallbacks),
        buffer: &'a mut [u8],
        kind: Kind,
        message: &[u8],
        split: usize,
    ) -> [String; 2] {
        let mut kawa = Kawa::new(kind, Buffer::new(SliceBuffer(buffer)));
        [&message[..split], &message[split..]].map(|read| {
            kawa.storage.write_all(read).unwrap();
            parse(&mut kawa, &mut NoCallbacks);
            format!(
                "{:?} {:?} {:?} expects {} parsed {}..{}..{} {:?}",
                kawa.parsing_phase,
                kawa.body_size,
                kawa.blocks,
                kawa.expects,
                kawa.storage.start,
                kawa.storage.head,
                kawa.storage.end,
                kawa.detached,
            )
        })
    }

    fn corpus() -> Vec<(Kind, Vec<u8>)> {
        let requests = [
            &b"GET /organisations/orga_3547a882/applications?limit=50&sort=name HTTP/1.1\r\n\
               Host: bench.sozu.io\r\nUser-Agent: Mozilla/5.0 (X11; Linux x86_64) Gecko/20100101\r\n\
               Accept:text/html,application/xhtml+xml;q=0.9,*/*;q=0.8  \r\nX-Empty:\r\n\
               Cookie: theme=dark; foo; ==bar=; session=0123456789abcdef0123456789abcdef; last=\r\n\
               Cookie: alone\r\nX-A-Header-With-A-Long-Name: \t v \t\r\n\r\n"[..],
            b"POST http://user@www.example.org:8001/upload?k=v HTTP/1.1\r\nContent-Length: 5\r\n\r\nhelloGET /",
            b"POST /chunks HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\nTrailer: X-Checksum\r\n\r\n\
              5\r\nhello\r\n1a\r\nabcdefghijklmnopqrstuvwxyz\r\n0\r\nX-Checksum: 0123456789abcdef\r\n\
              Cookie: a=b\r\n\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\nz\r\n",
            b" / HTTP/1.1\r\nHost: an-empty-method\r\n\r\n",
            b"GET  HTTP/1.1\r\nHost: an-empty-target\r\n\r\n",
            b"GET / HTTP/2.0\r\nHost: another-version\r\n\r\n",
            b"GET / HTTP/1.1\nHost: a-line-feed-alone\n\n",
            b"GET / HTTP/1.1\r\n: a-field-without-a-name\r\n\r\n",
            b"GET / HTTP/1.1\r\nNo colon in this field\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\nHost: two-of-them\r\n\r\n",
            b"GET / HTTP/1.1\r\nCookie: a=1;; b=2\r\nCookie:\r\n\r\n",
            b"GET / HTTP/1.1\r\nCookie: a=1; b\x00c=2\r\n\r\n",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked, identity\r\n\r\n",
        ];
        let responses = [
            &b"HTTP/1.1 200 OK\r\nServer: nginx\r\nContent-Type: text/html; charset=utf-8\r\n\
               Content-Length: 13\r\nSet-Cookie: session=0123456789abcdef; Path=/; HttpOnly\r\n\r\n\
               Hello, World!"[..],
            b"HTTP/1.1 200 A reason that is longer than one block\r\nTransfer-Encoding: chunked\r\n\r\n\
              3\r\nabc\r\n0\r\nX-Trailer: value\r\n\r\n",
            b"HTTP/1.0 200 \r\nServer: closes-the-connection\r\n\r\nuntil the end",
            b"HTTP/1.1 304 Not Modified\r\nETag: \"5f3a-18c2b0e7d40\"\r\n\r\n",
            b"HTTP/1.1 +20 OK\r\nServer: a-malformed-status\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nBad Name: value-of-a-malformed-field\r\n\r\n",
        ];
        let mut corpus = Vec::new();
        corpus.extend(requests.map(|message| (Kind::Request, message.to_vec())));
        corpus.extend(responses.map(|message| (Kind::Response, message.to_vec())));

        // Each kind of token ends around the end of a block, at each byte next to
        // the end of a range.
        for len in [15, 16, 17, 33] {
            for byte in [0x1F, b' ', 0x7F, 0x80, 0x9F, 0xA0, 0xFF] {
                let token = [&vec![b'a'; len][..], &[byte], b"bc"].concat();
                for (kind, before, after) in [
                    (Kind::Request, &b""[..], &b" / HTTP/1.1\r\n\r\n"[..]),
                    (Kind::Request, b"GET /", b" HTTP/1.1\r\n\r\n"),
                    (Kind::Request, b"GET / HTTP/1.1\r\n", b": v\r\n\r\n"),
                    (Kind::Request, b"GET / HTTP/1.1\r\nK: ", b"\r\n\r\n"),
                    (Kind::Request, b"GET / HTTP/1.1\r\nCookie: ", b"=v\r\n\r\n"),
                    (
                        Kind::Request,
                        b"GET / HTTP/1.1\r\nCookie: k=",
                        b"; k\r\n\r\n",
                    ),
                    (Kind::Response, b"HTTP/1.1 200 ", b"\r\n\r\n"),
                ] {
                    corpus.push((kind, [before, &token, after].concat()));
                }
            }
        }
        corpus
    }

    /// The parser says the same thing of a message whatever it scans with, and
    /// wherever the message is cut between two reads.
    ///
    /// TO SEE THIS RED: in `scan` of the `sse42` module, take
    /// `_SIDD_MOST_SIGNIFICANT` for `_SIDD_LEAST_SIGNIFICANT`, or return `start`
    /// without the scan of what is left behind the last block. Verified 2026-12-28.
    #[test]
    fn every_scanner_parses_a_message_the_same_way() {
        let corpus = corpus();
        let (mut a, mut b) = ([0; 1024], [0; 1024]);
        let mut blocks = 0;
        for (kind, message) in &corpus {
            for split in 0..=message.len() {
                let (mut selected, mut scalar) = Default::default();
                blocks +=
                    blocks_of(|| selected = parse_in_two(parse, &mut a, *kind, message, split));
                let by_table = blocks_of(|| {
                    scalar = parse_in_two(parse_scalar, &mut b, *kind, message, split);
                });
                assert_eq!(by_table, 0, "the scalar parser scans 16 bytes at once");
                assert_eq!(
                    selected,
                    scalar,
                    "{:?} cut at {split}",
                    message.escape_ascii().to_string()
                );
            }
        }
        assert_eq!(blocks > 0, expects_vector_scan());
    }

    /// TO SEE THIS RED: in `parse` (`crates/kawa/src/protocol/h1/parser/mod.rs`) or
    /// in `Detected::scan`, scan with `Table` on every processor. Verified
    /// 2026-12-28.
    #[test]
    fn the_vector_scan_runs_wherever_the_processor_has_it() {
        println!("this processor scans with: {}", selected_scanner());
        let vector = expects_vector_scan();
        assert_eq!(selected_scanner() != "scalar", vector);

        let request = b"GET /a-target-longer-than-a-block HTTP/1.1\r\n\r\n";
        let end = request.len();
        let parsed = blocks_of(|| {
            parse_in_two(parse, &mut [0; 64], Kind::Request, request, end);
        });
        assert_eq!(parsed > 0, vector, "parse");
        let scanned = blocks_of(|| {
            vchar::take_while_fast(&request[4..]).unwrap();
        });
        // Two blocks, as the target ends in the second.
        assert_eq!(scanned, if vector { 2 } else { 0 }, "take_while_fast");
    }

    /// What every scanner shares, that comparing them does not show.
    ///
    /// TO SEE THIS RED: in `Scanner::take_while`, leave out the return of
    /// `Incomplete`. Verified 2026-12-28.
    #[test]
    fn a_token_that_reaches_the_end_of_the_input_may_go_on() {
        let incomplete = Err(NomError::Incomplete(Needed::Unknown));
        for len in [0, 1, 15, 16, 17, 32] {
            let token = &vec![b'a'; len][..];
            assert_eq!(tchar::take_while(token), incomplete);
            assert_eq!(tchar::take_while_fast(token), incomplete);
            let whole = Ok((&b""[..], token));
            assert_eq!(tchar::take_while_complete(token), whole);
            assert_eq!(tchar::take_while_complete_fast(token), whole);
        }

        let crumb = |i| parse_single_crumb(i, true);
        for unfinished in [&b"k"[..], b"k=", b"k=v"] {
            assert!(matches!(crumb(unfinished), Err(NomError::Incomplete(_))));
        }
        assert_eq!(crumb(b"k=v;"), Ok((&b";"[..], (&b"k"[..], &b"v"[..]))));
        assert_eq!(crumb(b"k=\r"), Ok((&b"\r"[..], (&b"k"[..], &b""[..]))));
        assert_eq!(crumb(b"k;"), Ok((&b";"[..], (&b""[..], &b"k"[..]))));
        assert_eq!(crumb(b"==v=;"), Ok((&b";"[..], (&b""[..], &b"=v="[..]))));
        let second = parse_single_crumb(b"; k=v\r", false);
        assert_eq!(second, Ok((&b"\r"[..], (&b"k"[..], &b"v"[..]))));
    }

    /// The first of two bytes that end a token in one block is the one that counts.
    ///
    /// TO SEE THIS RED: in `scan` of the `sse42` module, take
    /// `_SIDD_MOST_SIGNIFICANT` for `_SIDD_LEAST_SIGNIFICANT`. Verified 2026-12-28.
    #[test]
    fn a_token_ends_at_the_first_byte_outside_its_class() {
        expects_vector_scan();
        macro_rules! check {
            ($($class:ident)*) => {$(
                for first in 0..32 {
                    for second in first + 1..32 {
                        let mut input = [b'a'; 32];
                        input[first] = 0x7F;
                        input[second] = 0x00;
                        let (rest, taken) = $class::take_while_fast(&input).unwrap();
                        assert_eq!(
                            (taken.len(), rest.len()),
                            (first, 32 - first),
                            "{}: 0x7f at {first}, 0x00 at {second}",
                            stringify!($class)
                        );
                    }
                }
            )*};
        }
        check!(tchar name_char vchar ck_char cv_char achar);
    }
}
