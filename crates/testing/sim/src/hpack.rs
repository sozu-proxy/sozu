//! A reader of HPACK field blocks (RFC 7541), to hold a codec to. It can also
//! write the blocks it reads, in any of the ways there are.
//!
//! It copies all it finds. Its dynamic table is a list of fields, and it reads a
//! Huffman string bit by bit.
//!
//! # Where it follows `kawa` rather than the RFC
//!
//! So that a simulation of `kawa` fails on any other difference. `kawa` refuses:
//!
//! - an integer of more than five octets, a limit that §5.1 leaves to it;
//! - a block that ends with a size update, though a trailer section may be empty.
//!
//! `kawa` lets through a block without the size update that a smaller
//! `SETTINGS_HEADER_TABLE_SIZE` calls for (RFC 9113 §4.3.1). Ask a [`Reader`]
//! for it with [`Reader::demand`].

use std::collections::VecDeque;

use moonpool_walk::Rng;

use crate::Text;

/// A name and its value.
pub type Field = (Text, Text);

type Line<'a> = (&'a [u8], &'a [u8]);

/// Appendix A.
const STATIC_TABLE: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// Appendix B: the octets whose code has this many bits. The code is canonical:
/// each one is the one before plus one, with zeros behind it when it is longer.
/// The last one, 30 ones, stands for the end of a string and is in no string.
const HUFFMAN_CODE: [(u32, &[u8]); 21] = [
    (5, b"012aceiost"),
    (6, b" %-./3456789=A_bdfghlmnpru"),
    (7, b":BCDEFGHIJKLMNOPQRSTUVWYjkqvwxyz"),
    (8, b"&*,;XZ"),
    (10, b"!\"()?"),
    (11, b"'+|"),
    (12, b"#>"),
    (13, b"\x00$@[]~"),
    (14, b"^}"),
    (15, b"<`{"),
    (19, b"\\\xC3\xD0"),
    (20, b"\x80\x82\x83\xA2\xB8\xC2\xE0\xE2"),
    (21, b"\x99\xA1\xA7\xAC\xB0\xB1\xB3\xD1\xD8\xD9\xE3\xE5\xE6"),
    (
        22,
        b"\x81\x84\x85\x86\x88\x92\x9A\x9C\xA0\xA3\xA4\xA9\xAA\xAD\xB2\xB5\xB9\xBA\xBB\xBD\xBE\
          \xC4\xC6\xE4\xE8\xE9",
    ),
    (
        23,
        b"\x01\x87\x89\x8A\x8B\x8C\x8D\x8F\x93\x95\x96\x97\x98\x9B\x9D\x9E\xA5\xA6\xA8\xAE\xAF\
          \xB4\xB6\xB7\xBC\xBF\xC5\xE7\xEF",
    ),
    (24, b"\x09\x8E\x90\x91\x94\x9F\xAB\xCE\xD7\xE1\xEC\xED"),
    (25, b"\xC7\xCF\xEA\xEB"),
    (
        26,
        b"\xC0\xC1\xC8\xC9\xCA\xCD\xD2\xD5\xDA\xDB\xEE\xF0\xF2\xF3\xFF",
    ),
    (
        27,
        b"\xCB\xCC\xD3\xD4\xD6\xDD\xDE\xDF\xF1\xF4\xF5\xF6\xF7\xF8\xFA\xFB\xFC\xFD\xFE",
    ),
    (
        28,
        b"\x02\x03\x04\x05\x06\x07\x08\x0B\x0C\x0E\x0F\x10\x11\x12\x13\x14\x15\x17\x18\x19\x1A\
          \x1B\x1C\x1D\x1E\x1F\x7F\xDC\xF9",
    ),
    (30, b"\x0A\x0D\x16"),
];

/// What one end of a connection knows of the field blocks it reads.
#[derive(Clone, Debug)]
pub struct Reader {
    /// The dynamic table (§2.3.2), the newest field first.
    fields: VecDeque<Field>,
    /// The size they may take together, which the writer chooses (§4.2).
    limit: usize,
    /// The largest one it may choose: the `SETTINGS_HEADER_TABLE_SIZE` of this
    /// end, once the other one acknowledged it.
    allowed: usize,
    /// The next block has to open with a size update to this or less.
    demanded: Option<usize>,
    /// How many fields came with the order never to index them (§6.2.3).
    secrets: usize,
}

impl Default for Reader {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl Reader {
    /// The reader of a connection whose table may take `limit` octets at first.
    pub fn new(limit: usize) -> Self {
        Reader {
            fields: VecDeque::new(),
            limit,
            allowed: limit,
            demanded: None,
            secrets: 0,
        }
    }

    /// The dynamic table, the newest field first.
    pub fn fields(&self) -> impl Iterator<Item = Line<'_>> {
        self.fields
            .iter()
            .map(|(name, value)| (&name[..], &value[..]))
    }

    /// How many of the fields read so far must never be indexed (§6.2.3).
    pub fn secrets(&self) -> usize {
        self.secrets
    }

    /// The other end acknowledged this `SETTINGS_HEADER_TABLE_SIZE`.
    pub fn allow(&mut self, size: usize) {
        self.allowed = size;
    }

    /// [`allow`](Self::allow), and hold the other end to RFC 9113 §4.3.1: when
    /// its table may be larger than that, its next block opens with a size
    /// update.
    pub fn demand(&mut self, size: usize) {
        self.allow(size);
        if size < self.limit {
            self.demanded = Some(self.demanded.map_or(size, |demanded| demanded.min(size)));
        }
    }

    /// The fields of `block`, and whether nothing is wrong in it. If something
    /// is, they are those that come before.
    pub fn read(&mut self, block: &[u8]) -> (Vec<Field>, bool) {
        let mut fields = Vec::new();
        let is_right = self.lines(&mut Octets(block), &mut fields).is_some();
        (fields, is_right)
    }

    fn lines(&mut self, block: &mut Octets<'_>, fields: &mut Vec<Field>) -> Option<()> {
        let mut updates = 0;
        while let Some(first) = block.0.first() {
            // §6.3. §4.2 wants them first, and two at most.
            if first & 0xE0 == 0x20 {
                let size = block.integer(5)?;
                updates += 1;
                if !fields.is_empty() || updates > 2 || size > self.allowed || block.0.is_empty() {
                    return None;
                }
                self.demanded = self.demanded.filter(|demanded| size > *demanded);
                self.resize(size);
                continue;
            }
            if self.demanded.is_some() {
                return None;
            }
            fields.push(match first {
                // §6.1.
                0x80.. => self.at(block.integer(7)?)?,
                // §6.2.1.
                0x40.. => {
                    let field = self.literal(block, 6)?;
                    self.insert(field.clone());
                    field
                }
                // §6.2.2 and §6.2.3.
                _ => {
                    self.secrets += usize::from(first & 0x10 != 0);
                    self.literal(block, 4)?
                }
            });
        }
        Some(())
    }

    fn literal(&self, block: &mut Octets<'_>, prefix: u32) -> Option<Field> {
        let name = match block.integer(prefix)? {
            0 => block.string()?,
            index => self.at(index)?.0,
        };
        Some((name, block.string()?))
    }

    /// Both tables, one behind the other (§2.3.3).
    fn both(&self) -> impl Iterator<Item = Line<'_>> {
        let fixed = STATIC_TABLE
            .iter()
            .map(|(name, value)| (name.as_bytes(), value.as_bytes()));
        fixed.chain(self.fields())
    }

    fn at(&self, index: usize) -> Option<Field> {
        let (name, value) = self.both().nth(index.checked_sub(1)?)?;
        Some((name.into(), value.into()))
    }

    fn resize(&mut self, limit: usize) {
        self.limit = limit;
        // §4.1: a field costs 32 octets more than what it holds.
        let size = |(name, value): &Field| name.len() + value.len() + 32;
        while self.fields.iter().map(size).sum::<usize>() > limit {
            self.fields.pop_back();
        }
    }

    /// §4.4: a field larger than the table empties it.
    fn insert(&mut self, field: Field) {
        self.fields.push_front(field);
        self.resize(self.limit);
    }

    /// A block that this reader reads as `fields`.
    pub fn write(&self, fields: &[Field], rng: &mut Rng) -> Vec<u8> {
        let mut block = Vec::new();
        let mut reader = self.clone();
        let updates = rng.below(6).saturating_sub(3);
        for _ in 0..if fields.is_empty() { 0 } else { updates } {
            let size = match rng.below(4) {
                0 => 0,
                1 => self.allowed,
                _ => rng.index(self.allowed + 1).unwrap_or_default(),
            };
            integer(size, 5, 0x20, rng, &mut block);
            reader.resize(size);
        }
        for field in fields {
            reader.write_line(field, rng, &mut block);
        }
        block
    }

    fn write_line(&mut self, field: &Field, rng: &mut Rng, block: &mut Vec<u8>) {
        let (name, value) = field;
        let find = |is: &dyn Fn(Line<'_>) -> bool| -> Vec<usize> {
            let both = self.both().zip(1..);
            both.filter_map(|(line, index)| is(line).then_some(index))
                .collect()
        };
        let same = find(&|line| line == (&name[..], &value[..]));
        let named = find(&|line| line.0 == &name[..]);
        let way = rng.below(8);
        if let (0..=3, Some(index)) = (way, rng.pick(&same)) {
            return integer(*index, 7, 0x80, rng, block);
        }
        let (prefix, flags) = match way {
            0..=5 => (6, 0x40),
            6 => (4, 0x00),
            _ => (4, 0x10),
        };
        match rng.pick(&named) {
            Some(index) if rng.chance(3, 4) => integer(*index, prefix, flags, rng, block),
            _ => {
                block.push(flags);
                string(name, rng, block);
            }
        }
        string(value, rng, block);
        if prefix == 6 {
            self.insert(field.clone());
        }
    }
}

/// What is left to read of a block.
struct Octets<'a>(&'a [u8]);

impl<'a> Octets<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let (taken, left) = self.0.split_at_checked(length)?;
        self.0 = left;
        Some(taken)
    }

    /// §5.1.
    fn integer(&mut self, prefix: u32) -> Option<usize> {
        let mask = (1 << prefix) - 1;
        let mut value = usize::from(self.take(1)?[0]) & mask;
        if value < mask {
            return Some(value);
        }
        for shift in [0, 7, 14, 21] {
            let octet = usize::from(self.take(1)?[0]);
            value += (octet & 0x7F) << shift;
            if octet < 0x80 {
                return Some(value);
            }
        }
        None
    }

    /// §5.2.
    fn string(&mut self) -> Option<Text> {
        let is_huffman = *self.0.first()? >= 0x80;
        let length = self.integer(7)?;
        let octets = self.take(length)?;
        if is_huffman {
            unpack(octets)
        } else {
            Some(octets.into())
        }
    }
}

/// Write an integer behind `flags`, with more octets than it needs at times.
fn integer(value: usize, prefix: u32, flags: u8, rng: &mut Rng, block: &mut Vec<u8>) {
    let low = |value: usize| u8::try_from(value & 0xFF).expect("eight bits");
    let mask = (1 << prefix) - 1;
    block.push(flags | low(value.min(mask)));
    let Some(mut rest) = value.checked_sub(mask) else {
        return;
    };
    let needed = rest.checked_ilog(128).map_or(1, |power| power as usize + 1);
    assert!(needed <= 4, "{value} takes more than five octets");
    let octets = match rng.below(8) {
        0 => needed + rng.index(5 - needed).unwrap_or_default(),
        _ => needed,
    };
    for left in (0..octets).rev() {
        let more = if left > 0 { 0x80 } else { 0 };
        block.push(low(rest & 0x7F) | more);
        rest >>= 7;
    }
}

fn string(text: &[u8], rng: &mut Rng, block: &mut Vec<u8>) {
    if rng.chance(1, 2) {
        integer(text.len(), 7, 0x00, rng, block);
        block.extend_from_slice(text);
    } else {
        let packed = pack(text);
        integer(packed.len(), 7, 0x80, rng, block);
        block.extend(packed);
    }
}

/// Each row of the code: how many bits it has, its first code and its octets.
fn rows() -> impl Iterator<Item = (u32, u32, &'static [u8])> {
    let mut next = 0u32;
    let mut before = 0;
    HUFFMAN_CODE.iter().map(move |(bits, octets)| {
        let first = next << (bits - before);
        before = *bits;
        next = first + u32::try_from(octets.len()).expect("256 octets at most");
        (*bits, first, *octets)
    })
}

fn pack(text: &[u8]) -> Vec<u8> {
    let code = |octet: &u8| {
        rows()
            .find_map(|(bits, first, octets)| {
                let at = octets.iter().position(|other| other == octet)?;
                Some((bits, first + u32::try_from(at).expect("256 octets at most")))
            })
            .expect("every octet has a code")
    };
    let ones: Vec<bool> = text
        .iter()
        .map(code)
        .flat_map(|(bits, code)| (0..bits).rev().map(move |bit| code >> bit & 1 == 1))
        .collect();
    let octet = |ones: &[bool]| {
        (0..8).fold(0, |octet, at| {
            octet << 1 | u8::from(*ones.get(at).unwrap_or(&true))
        })
    };
    ones.chunks(8).map(octet).collect()
}

fn unpack(octets: &[u8]) -> Option<Text> {
    let mut ones = octets
        .iter()
        .flat_map(|octet| (0..8).rev().map(move |bit| octet >> bit & 1));
    let mut text = Vec::new();
    'text: loop {
        let (mut length, mut code) = (0, 0);
        for (bits, first, octets) in rows() {
            while length < bits {
                let Some(one) = ones.next() else {
                    // What is left is ones, and less than an octet.
                    return (length < 8 && code == (1 << length) - 1).then_some(Text(text));
                };
                code = code << 1 | u32::from(one);
                length += 1;
            }
            let at = usize::try_from(code - first).expect("a code has 30 bits");
            if let Some(octet) = octets.get(at) {
                text.push(*octet);
                continue 'text;
            }
        }
        // The end of a string is in no string.
        return None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn octets(hex: &str) -> Vec<u8> {
        let digits: Vec<u32> = hex.chars().filter_map(|digit| digit.to_digit(16)).collect();
        let octet = |pair: &[u32]| u8::try_from(pair[0] << 4 | pair[1]).expect("two digits");
        digits.chunks(2).map(octet).collect()
    }

    fn field((name, value): (&str, &str)) -> Field {
        (name.into(), value.into())
    }

    /// Appendix C.6: three responses, with a table of 256 octets.
    #[test]
    fn the_examples_of_the_rfc() {
        let mut reader = Reader::new(256);
        let old = ("date", "Mon, 21 Oct 2013 20:13:21 GMT");
        let new = ("date", "Mon, 21 Oct 2013 20:13:22 GMT");
        let private = ("cache-control", "private");
        let location = ("location", "https://www.example.com");
        let gzip = ("content-encoding", "gzip");
        let cookie = "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1";
        let cookie = ("set-cookie", cookie);
        for (block, fields, table) in [
            (
                "4882 6402 5885 aec3 771a 4b61 96d0 7abe 9410 54d4 44a8 2005 9504 0b81 66e0 82a6 \
                 2d1b ff6e 919d 29ad 1718 63c7 8f0b 97c8 e9ae 82ae 43d3",
                &[(":status", "302"), private, old, location][..],
                &[location, old, private, (":status", "302")][..],
            ),
            (
                "4883 640e ffc1 c0bf",
                &[(":status", "307"), private, old, location],
                &[(":status", "307"), location, old, private],
            ),
            (
                "88c1 6196 d07a be94 1054 d444 a820 0595 040b 8166 e084 a62d 1bff c05a 839b d9ab \
                 77ad 94e7 821d d7f2 e6c7 b335 dfdf cd5b 3960 d5af 2708 7f36 72c1 ab27 0fb5 291f \
                 9587 3160 65c0 03ed 4ee5 b106 3d50 07",
                &[(":status", "200"), private, new, location, gzip, cookie],
                &[cookie, gzip, new],
            ),
        ] {
            let fields: Vec<_> = fields.iter().copied().map(field).collect();
            assert_eq!(reader.read(&octets(block)), (fields, true));
            assert!(
                reader
                    .fields
                    .iter()
                    .eq(&table.iter().copied().map(field).collect::<Vec<_>>())
            );
        }
    }

    #[test]
    fn every_octet_has_a_code() {
        for octet in 0..=u8::MAX {
            assert_eq!(
                unpack(&pack(&[octet, b'0'])),
                Some(Text(vec![octet, b'0'])),
                "{octet:#x}"
            );
        }
        assert_eq!(
            rows()
                .last()
                .map(|(_, first, octets)| (first, octets.len())),
            Some((0x3FFF_FFFC, 3))
        );
    }

    #[test]
    fn what_is_wrong_in_a_block() {
        let a = [field(("a", ""))];
        for (block, fields, is_right) in [
            ("", &[][..], true),
            ("00 01 61 00", &a, true),
            ("10 01 61 00", &a, true),
            // Index 0, and one past both tables.
            ("80", &[], false),
            ("be", &[], false),
            (
                "40 01 61 00 be",
                &[field(("a", "")), field(("a", ""))],
                true,
            ),
            // An integer or a string without its end, or an integer too long.
            ("ff", &[], false),
            ("ff 80 80 80 80", &[], false),
            ("ff 80 80 80 80 00", &[], false),
            ("00 02 61", &[], false),
            // Size updates: two, three, too large, behind a field, at the end.
            ("20 3f e1 1f 00 01 61 00", &a, true),
            ("20 20 20 00 01 61 00", &[], false),
            ("3f e2 1f 00 01 61 00", &[], false),
            ("00 01 61 00 20", &a, false),
            ("20", &[], false),
            // Huffman: padding of zeros, of eight ones, and EOS.
            ("00 81 1f 00", &a, true),
            ("00 81 18 00", &[], false),
            ("00 82 1f ff 00", &[], false),
            ("00 84 ff ff ff ff 00", &[], false),
        ] {
            let mut reader = Reader::default();
            assert_eq!(
                reader.read(&octets(block)),
                (fields.to_vec(), is_right),
                "{block}"
            );
        }
    }

    #[test]
    fn a_smaller_setting_calls_for_a_size_update() {
        for (sizes, block, is_right) in [
            (&[4096][..], "82", true),
            (&[100], "82", false),
            (&[100], "3f 45 82", true),
            (&[100, 4096], "3f e1 1f 82", false),
            (&[100, 4096], "3f 45 3f e1 1f 82", true),
        ] {
            let mut reader = Reader::default();
            for size in sizes {
                reader.demand(*size);
            }
            assert_eq!(reader.read(&octets(block)).1, is_right, "{sizes:?} {block}");
        }
    }
}
