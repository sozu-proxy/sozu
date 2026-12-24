//! A random walk ([`moonpool_walk`]) over the HPACK codec of `kawa`
//! ([`kawa::h2::hpack`]), against a reader of whole field blocks
//! ([`sozu_sim::hpack`]).
//!
//! Two ends of an HTTP/2 connection write field blocks to each other: `kawa`,
//! and a peer that uses all that the format has. Some blocks are damaged on the
//! way, others never leave, and both ends change the size that the table of the
//! other may take.
//!
//! # What must hold
//!
//! 1. `kawa` reads in a block what the reader does. When something is wrong in
//!    it, both stop at the same field.
//! 2. The peer reads what `kawa` was given to write.
//! 3. The two tables of each direction hold the same fields after each block
//!    that arrives, whatever was written since the last one and did not.
//! 4. The table of an [`Encoder`] never has two fields of one name, when it only
//!    writes as Sōzu does.

use std::{convert::Infallible, sync::LazyLock};

use kawa::h2::hpack::{Decoder, DecoderError, DynamicTable, Encoder, HuffmanError, Representation};
use moonpool_walk::{Cx, Model, Phase, Rng, Walk, sometimes};
use sozu_sim::{
    Campaign, Text,
    hpack::{Field, Reader},
};

/// `SOZU_KAWA_HPACK_SIM_SEED`, `SOZU_KAWA_HPACK_SIM_SEEDS` and
/// `SOZU_KAWA_HPACK_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "KAWA_HPACK",
    seeds: 1024,
    steps: 200,
};

const ERRORS: [(DecoderError, &str); 10] = [
    (DecoderError::Truncated, "a block ends too soon"),
    (DecoderError::IntegerOverflow, "an integer is too long"),
    (DecoderError::InvalidIndex, "an index names no field"),
    (
        DecoderError::Huffman(HuffmanError::Eos),
        "a string holds its own end",
    ),
    (
        DecoderError::Huffman(HuffmanError::InvalidPadding),
        "a string ends inside a code",
    ),
    (
        DecoderError::Huffman(HuffmanError::PaddingTooLong),
        "a string ends with too many ones",
    ),
    (
        DecoderError::TableSizeTooLarge,
        "a peer chooses too large a table",
    ),
    (
        DecoderError::SizeUpdateNotAtStart,
        "a size update comes behind a field",
    ),
    (
        DecoderError::TooManySizeUpdates,
        "a block opens with three size updates",
    ),
    (
        DecoderError::SizeUpdateAtEnd,
        "a block ends with a size update",
    ),
];
const DAMAGED: &str = "a damaged block says something else";
const TWO_UPDATES: &str = "two size updates open a block of kawa";
const LOST: &str = "a block that inserts fields never leaves";
const EVICTED: &str = "a field makes room for another";
const TOO_LARGE: &str = "a field is larger than the table";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// The peer sends a block.
    Read,
    /// The same, damaged on its way.
    ReadDamaged,
    /// `kawa` sends one.
    Write,
    /// It drops one that it wrote, as when the stream is reset.
    Lose,
    /// It changes the size it allows the peer.
    Allow,
    /// The peer changes the one it allows `kawa`.
    Resize,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Connected { as_sozu: bool, table: usize },
    Read { block: Text, fields: Vec<Field> },
    Refused(DecoderError),
    Wrote { block: Text, fields: Vec<Field> },
    Lost(Vec<Field>),
    Allowed(usize),
    Resized(usize),
}

struct Connection {
    /// Whether `kawa` writes only as Sōzu does.
    as_sozu: bool,
    decoder: Decoder,
    reader: Reader,
    encoder: Encoder,
    /// What the next block has to signal, which is for the caller to keep.
    owed: Option<usize>,
    peer: Reader,
}

impl Connection {
    fn open(cx: &mut Cx<'_, Self>) -> Self {
        let as_sozu = cx.rng().chance(1, 2);
        let table = if as_sozu { 4096 } else { draw_size(cx.rng()) };
        cx.record(Event::Connected { as_sozu, table });
        let mut decoder = Decoder::new();
        decoder.set_max_allowed_table_size(table);
        let mut encoder = Encoder::new();
        if !as_sozu {
            decoder.set_max_table_size(table);
            encoder.set_max_table_size(table);
        }
        Connection {
            as_sozu,
            decoder,
            reader: Reader::new(table),
            encoder,
            owed: None,
            peer: Reader::new(table),
        }
    }

    fn read(&mut self, is_damaged: bool, cx: &mut Cx<'_, Self>) {
        let sent = draw_fields(cx.rng());
        let mut block = self.reader.write(&sent, cx.rng());
        if is_damaged {
            damage(&mut block, cx.rng());
        }
        let (fields, is_right) = self.reader.read(&block);
        let is_same = is_right && fields == sent;
        assert!(is_same || is_damaged, "the model reads what it writes");
        sometimes!(is_right && !is_same, DAMAGED);

        let mut decoded = Vec::new();
        let result = self.decoder.decode_with_cb(&block, |name, value| {
            decoded.push((Text(name.into_owned()), Text(value.into_owned())));
        });
        let block = Text(block);
        assert_eq!(decoded, fields, "what {block:?} says");
        assert_eq!(result.is_ok(), is_right, "{result:?} for {block:?}");
        cx.record(Event::Read { block, fields });
        if let Err(error) = result {
            for (refused, site) in ERRORS {
                sometimes!(error == refused, site);
            }
            // RFC 9113 §4.3: that is the end of the connection.
            cx.record(Event::Refused(error));
            *self = Self::open(cx);
        } else if cx.rng().chance(1, 8) {
            self.decoder.shrink_scratch(64);
        }
    }

    /// Write a block. Returns how many of its fields must never be indexed.
    fn encode(&mut self, fields: &[Field], rng: &mut Rng, block: &mut Vec<u8>) -> usize {
        if let Some(size) = self.owed.take_if(|_| !fields.is_empty()) {
            let updates = self.encoder.encode_size_updates_into(size, block);
            sometimes!(updates == 2, TWO_UPDATES);
        }
        if self.as_sozu {
            let lines = fields.iter().map(|(name, value)| (&name[..], &value[..]));
            self.encoder.encode_into(lines, block);
            return 0;
        }
        let mut secrets = 0;
        for (name, value) in fields {
            let representation = match rng.below(4) {
                0 => Representation::Proxy,
                1 => Representation::IncrementalIndexing,
                2 => Representation::WithoutIndexing,
                _ => Representation::NeverIndexed,
            };
            secrets += usize::from(representation == Representation::NeverIndexed);
            let table = self.encoder.table();
            let (len, limit) = (table.len(), table.max_size());
            self.encoder
                .encode_field(name, value, representation, rng.chance(1, 2), block);
            let left = self.encoder.table().len();
            sometimes!(len > 0 && left > 0 && left <= len, EVICTED);
            sometimes!(len > 0 && left == 0 && limit > 0, TOO_LARGE);
        }
        secrets
    }

    fn write(&mut self, cx: &mut Cx<'_, Self>) {
        let fields = draw_fields(cx.rng());
        let mut block = Vec::new();
        let secrets = self.peer.secrets() + self.encode(&fields, cx.rng(), &mut block);
        let (read, is_right) = self.peer.read(&block);
        let block = Text(block);
        assert_eq!(read, fields, "what {block:?} says");
        assert!(is_right, "nothing is wrong in {block:?}");
        assert_eq!(self.peer.secrets(), secrets, "never indexed in {block:?}");
        cx.record(Event::Wrote { block, fields });
        if self.as_sozu {
            let mut names: Vec<_> = self.peer.fields().map(|(name, _)| name).collect();
            names.sort_unstable();
            assert!(names.is_sorted_by(|a, b| a < b), "one name, two fields");
        }
    }

    fn lose(&mut self, cx: &mut Cx<'_, Self>) {
        let fields = draw_fields(cx.rng());
        let before = self.encoder.table().len();
        self.encode(&fields, cx.rng(), &mut Vec::new());
        sometimes!(self.encoder.table().len() > before, LOST);
        cx.record(Event::Lost(fields));
        self.owed = Some(self.encoder.reset_table());
    }

    fn allow(&mut self, cx: &mut Cx<'_, Self>) {
        let size = draw_size(cx.rng());
        cx.record(Event::Allowed(size));
        self.decoder.set_max_allowed_table_size(size);
        self.reader.allow(size);
    }

    fn resize(&mut self, cx: &mut Cx<'_, Self>) {
        let size = draw_size(cx.rng());
        cx.record(Event::Resized(size));
        self.encoder.change_max_table_size(size);
        self.owed = Some(size);
        self.peer.demand(size);
    }
}

fn draw_size(rng: &mut Rng) -> usize {
    match rng.below(4) {
        0 => *rng.pick(&[0, 31, 32, 33, 4096, 65536]).expect("not empty"),
        1 => rng.index(65537).unwrap_or_default(),
        _ => rng.index(300).unwrap_or_default(),
    }
}

/// Fields of which some are in a table already, whole or by their name.
fn draw_fields(rng: &mut Rng) -> Vec<Field> {
    const NAMES: [&str; 9] = [
        ":method",
        ":status",
        "accept-encoding",
        "cookie",
        "x-a",
        "x-b",
        "x-c",
        "x-d",
        "",
    ];
    const VALUES: [&str; 6] = ["GET", "204", "a", "b=c", "", "gzip, deflate"];
    let count = *rng.pick(&[0, 1, 1, 2, 2, 3, 4, 8]).expect("not empty");
    let mut text = |some: &[&str]| match rng.below(8) {
        0 => {
            let length = rng.below(100) * rng.below(4);
            let bits = |_| u8::try_from(rng.below(256)).expect("eight bits");
            Text((0..length).map(bits).collect())
        }
        _ => Text::from(*rng.pick(some).expect("not empty")),
    };
    (0..count).map(|_| (text(&NAMES), text(&VALUES))).collect()
}

/// Change a block in one place, often where it says how it is to be read.
fn damage(block: &mut Vec<u8>, rng: &mut Rng) {
    let at = rng.index(block.len() + 1).unwrap_or_default();
    match rng.below(6) {
        0 => block.truncate(at),
        1 | 2 if at < block.len() => block[at] ^= 1 << rng.below(8),
        3 if at < block.len() => {
            block.remove(at);
        }
        4 => {
            let ones = rng.index(7).unwrap_or_default();
            block.splice(at..at, vec![0xFF; ones]);
        }
        _ => {
            let octet = rng.pick(b"\x00\x20\x20\x3F\x40\x7F\x80\x81\xBE");
            block.insert(
                at.min(rng.index(at + 1).unwrap_or_default()),
                *octet.expect("not empty"),
            );
        }
    }
}

fn is_same(table: &DynamicTable, reader: &Reader) -> bool {
    let size: usize = table
        .iter()
        .map(|(name, value)| name.len() + value.len() + 32)
        .sum();
    assert_eq!((table.size(), table.iter().count()), (size, table.len()));
    assert_eq!(table.is_empty(), size == 0);
    table.iter().eq(reader.fields())
}

impl Model for Connection {
    type Msg = Infallible;
    type Node = Infallible;
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        Self::open(cx)
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Read,
            Action::ReadDamaged,
            Action::Write,
            Action::Lose,
            Action::Allow,
            Action::Resize,
        ]
    }

    fn weight(action: Action, _: Phase) -> u32 {
        match action {
            Action::Read | Action::Write => 6,
            Action::ReadDamaged | Action::Lose | Action::Allow | Action::Resize => 2,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        match action {
            Action::Read => self.read(false, cx),
            Action::ReadDamaged => self.read(true, cx),
            Action::Write => self.write(cx),
            Action::Lose => self.lose(cx),
            Action::Allow => self.allow(cx),
            Action::Resize => self.resize(cx),
        }
    }

    fn deliver(&mut self, message: Infallible, _: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        assert!(
            is_same(self.decoder.table(), &self.reader),
            "the table of the decoder is not that of the peer"
        );
        assert!(
            self.owed.is_some() || is_same(self.encoder.table(), &self.peer),
            "the table of the encoder is not that of the peer"
        );
    }

    fn converged(&self) -> Result<(), String> {
        Ok(())
    }

    fn sometimes_sites() -> &'static [&'static str] {
        static SITES: LazyLock<Vec<&str>> = LazyLock::new(|| {
            let mut sites = vec![DAMAGED, TWO_UPDATES, LOST, EVICTED, TOO_LARGE];
            sites.extend(ERRORS.map(|(_, site)| site));
            sites
        });
        &SITES
    }
}

fn walk() -> Walk<Connection> {
    // No message and nothing to crash: every step is one of the actions.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
}

#[test]
fn kawa_hpack_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn kawa_hpack_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
