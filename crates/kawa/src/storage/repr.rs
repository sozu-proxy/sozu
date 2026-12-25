#[cfg(feature = "rc-alloc")]
use std::rc::Rc;
use std::{collections::VecDeque, io::IoSlice};

use log::warn;

use crate::field::compare_no_case;
use crate::storage::{AsBuffer, BlockConverter, Buffer};

/// Intermediate representation for both H1 and H2 protocols
///
/// /!\ note: the blocks and out fields should always contains "exclusive" data. More specifically
/// out should always contain "older" data than blocks. This is an invariant of the prepare method.
pub struct Kawa<T: AsBuffer> {
    pub storage: Buffer<T>,
    /// Protocol independant representation of the parsed data in the Buffer
    pub blocks: VecDeque<Block>,
    /// Protocol dependant representation generated from the Kawa representation in blocks
    pub out: VecDeque<OutBlock>,

    /// Store the content of specific Blocks away from the "main flow".
    pub detached: DetachedBlocks,

    // Those 4 last fields are set and used by external parsers,
    // Kawa doesn't use them directly.
    pub kind: Kind,
    pub expects: usize,
    pub parsing_phase: ParsingPhase,
    pub body_size: BodySize,

    /// The "consumed" field is not directly used by Kawa, it is intended for proxies, mainly to
    /// easily know if a request started to be transfered. Kawa is responsible for setting it.
    pub consumed: bool,
}

impl<T: AsBuffer> Kawa<T> {
    /// Create a new Kawa struct around a given storage.
    ///
    /// note: the storage is moved into Kawa and shouldn't be directly accessed after that point.
    /// You can retrieve it right before dropping Kawa.
    pub fn new(kind: Kind, storage: Buffer<T>) -> Self {
        Self {
            kind,
            blocks: VecDeque::new(),
            out: VecDeque::new(),
            expects: 0,
            parsing_phase: ParsingPhase::StatusLine,
            body_size: BodySize::Empty,
            storage,
            detached: DetachedBlocks {
                status_line: StatusLine::Unknown,
                jar: VecDeque::new(),
            },
            consumed: false,
        }
    }

    /// Every Store that reads from the Buffer reads bytes that it holds: none that was
    /// released, and none that is still to come. Checked after every change, and compiled out in
    /// release.
    #[cfg(debug_assertions)]
    pub(crate) fn check_invariants(&self) {
        let (from, to) = (self.storage.start, self.storage.end);
        let check = |store: &Store| {
            if let Store::Slice(slice) | Store::Detached(slice) = store {
                let start = slice.start as usize;
                let end = start + slice.len();
                debug_assert!(
                    from <= start && end <= to,
                    "a Store reads bytes {start}..{end} of a Buffer that holds {from}..{to}"
                );
            }
        };
        for block in &self.out {
            if let OutBlock::Store(store) = block {
                check(store);
            }
        }
        for block in &self.blocks {
            match block {
                Block::Header(Pair { key, val }) => [key, val].into_iter().for_each(check),
                Block::ChunkHeader(ChunkHeader { length }) => check(length),
                Block::Chunk(Chunk { data }) => check(data),
                Block::StatusLine | Block::Cookies | Block::Flags(_) => {}
            }
        }
        for Pair { key, val } in &self.detached.jar {
            [key, val].into_iter().for_each(check);
        }
        match &self.detached.status_line {
            StatusLine::Request {
                method,
                authority,
                path,
                uri,
                ..
            } => [method, authority, path, uri].into_iter().for_each(check),
            StatusLine::Response { status, reason, .. } => {
                [status, reason].into_iter().for_each(check)
            }
            StatusLine::Unknown => {}
        }
    }

    /// Synchronize back every Store that reads from the Buffer with its underlying data.
    /// This is necessary after a Buffer::shift.
    ///
    /// The Stores of out are not the only ones that point into the Buffer: so do the blocks a
    /// converter has not taken yet, the crumbs left in the cookie jar and the fields of a status
    /// line that was not popped. A shift moves the bytes of all of them, so all of them are
    /// moved here. Rebasing out alone left the others pointing `amount` bytes too far, at
    /// whatever the Buffer holds there: later bytes of the same message.
    pub fn push_left(&mut self, amount: u32) {
        for block in &mut self.out {
            block.push_left(amount);
        }
        for block in &mut self.blocks {
            block.push_left(amount);
        }
        for crumb in &mut self.detached.jar {
            crumb.push_left(amount);
        }
        self.detached.status_line.push_left(amount);
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Convert Kawa representation from Blocks to a protocol specific representation in out.
    /// BlockConverter takes blocks one by one and should push Stores in the out vector using
    /// dedicated push_out method or push_back on the out field. BlockConverter allows the
    /// implementation of stateful behaviors.
    ///
    /// /!\ note: the interface can seem restrictive, but it enforces some invariants, some that
    /// might not be appearant at first.
    ///
    /// note 2: converters can push delimiters in the out vector (via push_delimiter) to fragment
    /// the "stream". This can be used to split H2 frames.
    pub fn prepare<C: BlockConverter<T>>(&mut self, converter: &mut C) {
        converter.initialize(self);
        while let Some(block) = self.blocks.pop_front() {
            if !converter.call(block, self) {
                break;
            }
        }
        converter.finalize(self);
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// The header lines still in blocks, in order, as name and value. Elided lines are left out,
    /// since no converter writes them, and the fields of a trailer section are included: header,
    /// which looks one line up by its name, leaves them out.
    ///
    /// The H1 parser keeps the authority and the crumbs of a request apart from its header lines
    /// (see DetachedBlocks): the `Host` and `Cookie` of a header section are not found here. In a
    /// trailer section they are fields like any other, and they are.
    pub fn header_lines(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.lines_among(self.blocks.iter())
    }

    /// The value of the first line of the header section named `name`, in any case, among
    /// header_lines.
    ///
    /// The fields of a trailer section never answer, since they are not headers (RFC 9110 §6.5.1).
    /// A decision taken on one would change with the way the bytes of the message were split, and
    /// with what a proxy in front left in the trailers when it filtered the headers. Ask before the
    /// header section is converted: nothing in blocks tells the trailers from it afterwards.
    pub fn header(&self, name: &[u8]) -> Option<&[u8]> {
        let head = self
            .blocks
            .iter()
            .take_while(|block| !matches!(block, Block::Flags(flags) if flags.end_header));
        self.lines_among(head)
            .find(|(key, _)| compare_no_case(key, name))
            .map(|(_, value)| value)
    }

    /// The header lines among `blocks`, taken from this message, without the elided ones.
    pub(crate) fn lines_among<'a>(
        &'a self,
        blocks: impl Iterator<Item = &'a Block>,
    ) -> impl Iterator<Item = (&'a [u8], &'a [u8])> {
        let buffer = self.storage.buffer();
        blocks.filter_map(move |block| match block {
            Block::Header(header) if !header.is_elided() => Some((
                header.key.data(buffer),
                header.val.data_opt(buffer).unwrap_or_default(),
            )),
            _ => None,
        })
    }

    /// Return a vector of IoSlices collecting every bytes from the out vector up to its end or a
    /// delimiter: OutBlock::Delimiter. This can be used to split H2 frames.
    ///
    /// note: until you drop the resulting vector, Rust will prevent mutably borrowing Kawa as the
    /// IoSlices keep a reference in the out vector. As always, nothing is copied.
    pub fn as_io_slice(&self) -> Vec<IoSlice<'_>> {
        self.out
            .iter()
            .take_while(|block| match block {
                OutBlock::Delimiter => false,
                OutBlock::Store(_) => true,
            })
            .map(|block| match block {
                OutBlock::Delimiter => unreachable!(), // due to previous take_while
                OutBlock::Store(store) => IoSlice::new(store.data(self.storage.buffer())),
            })
            .collect()
    }

    /// Given an amount of bytes consumed, this method removes the relevant OutBlocks from the out
    /// vector and truncates any partially consumed block. It manages the underlying Buffer,
    /// shifting and synchronizing the data if it deems appropriate.
    ///
    /// note: blocks does not have to be empty. A converter may stop before the end of the blocks
    /// (a flow control window that closes in the middle of a body, a header block that waits for
    /// its end) and what it wrote before stopping still has to be consumed. The blocks it left,
    /// the cookie jar and the status line are kept in sync with the Buffer like out is.
    pub fn consume(&mut self, mut amount: usize) {
        if amount > 0 {
            self.consumed = true;
        }
        while let Some(store) = self.out.pop_front() {
            let (remaining, store) = store.consume(amount);
            amount = remaining;
            if let Some(store) = store {
                self.out.push_front(OutBlock::Store(store));
                break;
            }
        }
        assert!(amount == 0);

        self.release();
        self.make_room();
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Release the front of the Buffer, up to the first byte that is still of use.
    fn release(&mut self) {
        // `leftmost_ref` is the lowest offset any queued Store still points at, so the
        // Buffer can be released up to there and no further. A queued Store below
        // `storage.start` would be a broken invariant: saturate instead of wrapping, which
        // used to release the whole Buffer under the Stores still queued.
        let leftmost = self.leftmost_ref();
        debug_assert!(
            leftmost >= self.storage.start,
            "a queued Store points below the start of the Buffer"
        );
        let can_consume = leftmost.saturating_sub(self.storage.start);
        self.storage.consume(can_consume);
    }

    /// Make room in a full Buffer, unless the next write is about to. `consume` does it, and a
    /// caller should before it reads, since its read may have filled the Buffer, and once it
    /// dropped what it had read, which may leave the Buffer empty far from its start.
    ///
    /// Past half of the Buffer, or once it is empty, this shifts it anyway. Short of that it
    /// counts on the next write to release more, and there is none when nothing waits in out:
    /// the Buffer then holds a head that is not whole, or blocks whose converter waits for what
    /// follows them, as an HTTP/2 converter does for the last of the trailers. Without room for
    /// it, what they wait for never comes. What was parsed since the last write may stand in front
    /// of them and be of no more use, as the size of the last chunk: it goes too.
    pub fn make_room(&mut self) {
        let is_stuck = self.out.is_empty() && self.storage.is_full();
        if is_stuck {
            self.release();
        }
        if is_stuck || self.storage.should_shift() {
            self.shift();
        }
    }

    fn shift(&mut self) {
        let amount = self.storage.shift() as u32;
        self.push_left(amount);
    }

    /// Returns how much leading bytes from the Buffer are useless, meaning not referenced by
    /// any Store. It measures how much memory could be saved by shifting the Buffer. It can
    /// be used for monitoring, but it's intended use is internal only.
    pub fn leftmost_ref(&self) -> usize {
        // The out vector is NOT ordered by Buffer offset: the H1 converter drains the whole
        // cookie jar at the first Block::Cookies, so the crumbs of a later Cookie header are
        // queued before the headers that precede it in the Buffer, and the authority of the
        // request line may come from a Host header that follows other headers. The leftmost
        // reference is therefore the lowest offset over every Store left in out, not the
        // offset of the first one.
        let out = self.out.iter().filter_map(|block| match block {
            OutBlock::Store(store) => store.buffer_offset(),
            OutBlock::Delimiter => None,
        });
        // So do the Stores that are not in out yet: the blocks a converter left, the crumbs of
        // the cookie jar and the fields of the status line. They are newer than out and usually
        // sit further in the Buffer, but nothing guarantees it, and `push_left` rebases them
        // with the rest: none of them may be left below the amount the Buffer is shifted by.
        let queued = self
            .blocks
            .iter()
            .filter_map(Block::leftmost_ref)
            .chain(self.detached.jar.iter().filter_map(Pair::leftmost_ref))
            .chain(self.detached.status_line.leftmost_ref());
        // Nothing references what is not parsed yet, and it is not useless.
        out.chain(queued).fold(self.storage.head, usize::min)
    }

    pub fn push_block(&mut self, block: Block) {
        self.blocks.push_back(block)
    }
    pub fn push_out(&mut self, store: Store) {
        self.out.push_back(OutBlock::Store(store))
    }
    pub fn push_delimiter(&mut self) {
        self.out.push_back(OutBlock::Delimiter)
    }

    pub fn is_initial(&self) -> bool {
        self.parsing_phase == ParsingPhase::StatusLine
    }

    pub fn is_streaming(&self) -> bool {
        self.body_size == BodySize::Chunked
    }

    pub fn is_main_phase(&self) -> bool {
        match self.parsing_phase {
            ParsingPhase::Body
            | ParsingPhase::Chunks { .. }
            | ParsingPhase::Trailers
            | ParsingPhase::Terminated => true,
            ParsingPhase::StatusLine
            | ParsingPhase::Headers
            | ParsingPhase::Cookies { .. }
            | ParsingPhase::Error { .. } => false,
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self.parsing_phase, ParsingPhase::Error { .. })
    }

    pub fn is_terminated(&self) -> bool {
        self.parsing_phase == ParsingPhase::Terminated
    }

    pub fn is_completed(&self) -> bool {
        self.blocks.is_empty() && self.out.is_empty()
    }

    /// Completely reset the Kawa state, for the next message.
    ///
    /// The storage is kept, because it may already hold the start of that message. It also keeps
    /// the bytes of the message dropped here, until the next call to [`Kawa::consume`], if only
    /// with 0.
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.out.clear();
        self.detached.jar.clear();
        self.detached.status_line = StatusLine::Unknown;
        self.expects = 0;
        self.consumed = false;
        self.parsing_phase = ParsingPhase::StatusLine;
        self.body_size = BodySize::Empty;
    }
}

impl<T: AsBuffer + Clone> Clone for Kawa<T> {
    fn clone(&self) -> Self {
        Self {
            storage: self.storage.clone(),
            blocks: self.blocks.clone(),
            out: self.out.clone(),
            detached: self.detached.clone(),
            kind: self.kind,
            expects: self.expects,
            parsing_phase: self.parsing_phase,
            body_size: self.body_size,
            consumed: self.consumed,
        }
    }
}

/// Separate the content of the StatusLine and the crumbs from all the cookies from the stream of
/// Blocks. It allows better indexing, persistance and reordering of data. However it is a double
/// edge sword as it currently enables some unwanted/unsafe behavior such as Slice desync and over
/// consuming.
#[derive(Debug, Clone)]
pub struct DetachedBlocks {
    pub status_line: StatusLine,
    pub jar: VecDeque<Pair>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Request,
    Response,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsingPhaseMarker {
    StatusLine,
    Headers,
    Cookies,
    Body,
    Chunks,
    Trailers,
    Terminated,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsingErrorKind {
    Consuming { index: u32 },
    Processing { message: &'static str },
}

impl From<&'static str> for ParsingErrorKind {
    fn from(message: &'static str) -> Self {
        Self::Processing { message }
    }
}
impl From<u32> for ParsingErrorKind {
    fn from(index: u32) -> Self {
        ParsingErrorKind::Consuming { index }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsingPhase {
    StatusLine,
    Headers,
    Cookies {
        first: bool,
    },
    Body,
    /// The "first" field is not directly used by Kawa, it is intended for parsers. The H1 parser
    /// clears it once it has the header of a chunk, and sets it again once it has the line end
    /// behind the data: the header of a chunk comes next, be it the first one or not.
    Chunks {
        first: bool,
    },
    Trailers,
    Terminated,
    Error {
        marker: ParsingPhaseMarker,
        kind: ParsingErrorKind,
    },
}

impl ParsingPhase {
    pub fn marker(&self) -> ParsingPhaseMarker {
        match self {
            ParsingPhase::StatusLine => ParsingPhaseMarker::StatusLine,
            ParsingPhase::Headers => ParsingPhaseMarker::Headers,
            ParsingPhase::Cookies { .. } => ParsingPhaseMarker::Cookies,
            ParsingPhase::Body => ParsingPhaseMarker::Body,
            ParsingPhase::Chunks { .. } => ParsingPhaseMarker::Chunks,
            ParsingPhase::Trailers => ParsingPhaseMarker::Trailers,
            ParsingPhase::Terminated => ParsingPhaseMarker::Terminated,
            ParsingPhase::Error { .. } => ParsingPhaseMarker::Error,
        }
    }
    pub fn error(&mut self, kind: ParsingErrorKind) {
        *self = ParsingPhase::Error {
            marker: self.marker(),
            kind,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodySize {
    Empty,
    Chunked,
    Length(usize),
}

#[derive(Debug, Clone)]
pub enum Block {
    StatusLine,
    Header(Pair),
    Cookies,
    ChunkHeader(ChunkHeader),
    Chunk(Chunk),
    Flags(Flags),
}

impl Block {
    pub fn push_left(&mut self, amount: u32) {
        match self {
            Block::Header(header) => header.push_left(amount),
            Block::ChunkHeader(header) => {
                header.length.push_left(amount);
            }
            Block::Chunk(chunk) => {
                chunk.data.push_left(amount);
            }
            Block::StatusLine | Block::Cookies | Block::Flags(_) => {}
        }
    }

    /// The lowest Buffer offset this Block reads from, if it reads from the Buffer at all.
    pub fn leftmost_ref(&self) -> Option<usize> {
        match self {
            Block::Header(header) => header.leftmost_ref(),
            Block::ChunkHeader(header) => header.length.buffer_offset(),
            Block::Chunk(chunk) => chunk.data.buffer_offset(),
            Block::StatusLine | Block::Cookies | Block::Flags(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum StatusLine {
    Unknown,
    Request {
        version: Version,
        method: Store,
        authority: Store,
        path: Store,
        uri: Store,
    },
    Response {
        version: Version,
        code: u16,
        status: Store,
        reason: Store,
    },
}

impl StatusLine {
    /// Synchronize back the fields that read from the Buffer after a Buffer::shift.
    pub fn push_left(&mut self, amount: u32) {
        match self {
            StatusLine::Request {
                method,
                authority,
                path,
                uri,
                ..
            } => {
                method.push_left(amount);
                authority.push_left(amount);
                path.push_left(amount);
                uri.push_left(amount);
            }
            StatusLine::Response { status, reason, .. } => {
                status.push_left(amount);
                reason.push_left(amount);
            }
            StatusLine::Unknown => {}
        }
    }

    /// The lowest Buffer offset a field of this StatusLine reads from, if any does.
    pub fn leftmost_ref(&self) -> Option<usize> {
        match self {
            StatusLine::Request {
                method,
                authority,
                path,
                uri,
                ..
            } => [method, authority, path, uri]
                .into_iter()
                .filter_map(Store::buffer_offset)
                .min(),
            StatusLine::Response { status, reason, .. } => [status, reason]
                .into_iter()
                .filter_map(Store::buffer_offset)
                .min(),
            StatusLine::Unknown => None,
        }
    }

    pub fn pop(&mut self) -> StatusLine {
        match self {
            StatusLine::Request { version, .. } => {
                let mut owned = StatusLine::Request {
                    version: *version,
                    method: Store::Empty,
                    authority: Store::Empty,
                    path: Store::Empty,
                    uri: Store::Empty,
                };
                std::mem::swap(self, &mut owned);
                owned
            }
            StatusLine::Response { version, code, .. } => {
                let mut owned = StatusLine::Response {
                    version: *version,
                    code: *code,
                    status: Store::Empty,
                    reason: Store::Empty,
                };
                std::mem::swap(self, &mut owned);
                owned
            }
            StatusLine::Unknown => StatusLine::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Pair {
    pub key: Store,
    pub val: Store,
}

impl Pair {
    /// Synchronize back the key and the value after a Buffer::shift.
    pub fn push_left(&mut self, amount: u32) {
        self.key.push_left(amount);
        self.val.push_left(amount);
    }

    /// The lowest Buffer offset the key or the value reads from, if either does.
    pub fn leftmost_ref(&self) -> Option<usize> {
        match (self.key.buffer_offset(), self.val.buffer_offset()) {
            (Some(key), Some(val)) => Some(key.min(val)),
            (key, val) => key.or(val),
        }
    }

    pub fn elide(&mut self) {
        self.key = Store::Empty;
    }

    pub fn is_elided(&self) -> bool {
        self.key.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct ChunkHeader {
    pub length: Store,
}

#[derive(Debug, Clone)]
pub struct Chunk {
    pub data: Store,
}

#[derive(Debug, Clone)]
pub struct Flags {
    pub end_body: bool,
    pub end_chunk: bool,
    pub end_header: bool,
    pub end_stream: bool,
}

#[derive(Debug, Clone)]
pub enum OutBlock {
    Delimiter,
    Store(Store),
}

impl OutBlock {
    pub fn push_left(&mut self, amount: u32) {
        match self {
            OutBlock::Store(store) => store.push_left(amount),
            OutBlock::Delimiter => {}
        }
    }

    pub fn consume(self, amount: usize) -> (usize, Option<Store>) {
        match self {
            OutBlock::Store(store) => store.consume(amount),
            OutBlock::Delimiter => (amount, None),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Store {
    Empty,
    Slice(Slice),
    Detached(Slice),
    Static(&'static [u8]),
    Alloc(Box<[u8]>, u32),
    #[cfg(feature = "rc-alloc")]
    Shared(Rc<[u8]>, u32),
}

impl Store {
    pub fn new_slice(buffer: &[u8], data: &[u8]) -> Store {
        Store::Slice(Slice::new(buffer, data))
    }

    pub fn new_detached(buffer: &[u8], data: &[u8]) -> Store {
        Store::Detached(Slice::new(buffer, data))
    }

    pub fn from_vec(data: Vec<u8>) -> Store {
        Store::Alloc(data.into_boxed_slice(), 0)
    }

    pub fn from_slice(data: &[u8]) -> Store {
        Store::Alloc(data.to_vec().into_boxed_slice(), 0)
    }

    pub fn from_string(data: String) -> Store {
        Store::Alloc(data.into_bytes().into_boxed_slice(), 0)
    }

    pub fn push_left(&mut self, amount: u32) {
        match self {
            Store::Slice(slice) => {
                slice.start -= amount;
            }
            Store::Detached(slice) => {
                slice.start -= amount;
            }
            _ => {}
        }
    }

    /// Where this Store starts in the Buffer, if it reads from the Buffer: the Stores
    /// `push_left` moves, and no other.
    pub fn buffer_offset(&self) -> Option<usize> {
        match self {
            Store::Slice(slice) | Store::Detached(slice) => Some(slice.start as usize),
            _ => None,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Store::Empty => 0,
            Store::Slice(s) | Store::Detached(s) => s.len(),
            Store::Static(s) => s.len(),
            Store::Alloc(s, i) => s.len() - *i as usize,
            #[cfg(feature = "rc-alloc")]
            Store::Shared(s, i) => s.len() - *i as usize,
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Store::Empty)
    }

    pub fn data<'a>(&'a self, buf: &'a [u8]) -> &'a [u8] {
        match self {
            Store::Empty => unreachable!(),
            Store::Slice(slice) | Store::Detached(slice) => slice.data(buf),
            Store::Static(data) => data,
            Store::Alloc(data, index) => &data[*index as usize..],
            #[cfg(feature = "rc-alloc")]
            Store::Shared(data, index) => &data[*index as usize..],
        }
    }
    pub fn data_opt<'a>(&'a self, buf: &'a [u8]) -> Option<&'a [u8]> {
        match self {
            Store::Empty => None,
            Store::Slice(slice) | Store::Detached(slice) => slice.data_opt(buf),
            Store::Static(data) => Some(data),
            Store::Alloc(data, index) => Some(&data[*index as usize..]),
            #[cfg(feature = "rc-alloc")]
            Store::Shared(data, index) => Some(&data[*index as usize..]),
        }
    }

    pub fn capture(self, buf: &[u8]) -> Store {
        match self {
            Store::Slice(slice) | Store::Detached(slice) => Store::from_slice(slice.data(buf)),
            _ => self,
        }
    }

    pub fn modify(&mut self, buf: &mut [u8], new_value: &[u8]) {
        match self {
            Store::Slice(slice) | Store::Detached(slice) => {
                let new_len = new_value.len();
                if slice.len() >= new_len {
                    let start = slice.start as usize;
                    let end = start + new_len;
                    buf[start..end].copy_from_slice(new_value);
                    slice.len = new_len as u32;
                } else {
                    *self = Store::from_slice(new_value)
                }
            }
            _ => {
                warn!("modification is not expected on: {self:?}");
                *self = Store::from_slice(new_value)
            }
        }
    }

    pub fn split(self, at: usize) -> (Store, Store) {
        let at32 = at as u32;
        match self {
            Store::Empty => (Store::Empty, Store::Empty),
            Store::Slice(Slice { start, len }) => (
                Store::Slice(Slice { start, len: at32 }),
                Store::Slice(Slice {
                    start: start + at32,
                    len: len - at32,
                }),
            ),
            Store::Detached(Slice { start, len }) => (
                Store::Detached(Slice { start, len: at32 }),
                Store::Detached(Slice {
                    start: start + at32,
                    len: len - at32,
                }),
            ),
            Store::Static(s) => (Store::Static(&s[..at]), Store::Static(&s[at..])),
            Store::Alloc(s, i) => (
                Store::from_slice(&s[i as usize..i as usize + at]),
                Store::Alloc(s, i + at32),
            ),
            #[cfg(feature = "rc-alloc")]
            Store::Shared(s, i) => (
                Store::from_slice(&s[i as usize..i as usize + at]),
                Store::Shared(s, i + at32),
            ),
        }
    }

    fn consume(self, amount: usize) -> (usize, Option<Store>) {
        match self {
            Store::Empty => (amount, None),
            Store::Slice(slice) => {
                let (remaining, opt) = slice.consume(amount);
                (remaining, opt.map(Store::Slice))
            }
            Store::Detached(slice) => {
                let (remaining, opt) = slice.consume(amount);
                (remaining, opt.map(Store::Slice))
            }
            Store::Static(data) => {
                if amount >= data.len() {
                    (amount - data.len(), None)
                } else {
                    (0, Some(Store::Static(&data[amount..])))
                }
            }
            Store::Alloc(data, index) => {
                let left = data.len() - index as usize;
                if amount >= left {
                    (amount - left, None)
                } else {
                    (0, Some(Store::Alloc(data, index + amount as u32)))
                }
            }
            #[cfg(feature = "rc-alloc")]
            Store::Shared(data, index) => {
                let left = data.len() - index as usize;
                if amount >= left {
                    (amount - left, None)
                } else {
                    (0, Some(Store::Shared(data, index + amount as u32)))
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Slice {
    pub start: u32,
    pub len: u32,
}

impl Slice {
    /// data MUST be a subset of buffer
    pub fn new(buffer: &[u8], data: &[u8]) -> Slice {
        let offset = data.as_ptr() as usize - buffer.as_ptr() as usize;
        // assert!(
        //     offset <= u32::MAX as usize,
        //     "slices should not start at more than 4GB from its beginning"
        // );
        // assert!(
        //     data.len() <= u16::MAX as usize,
        //     "slices should not be larger than 65536 bytes"
        // );
        Slice {
            start: offset as u32,
            len: data.len() as u32,
        }
    }

    pub fn data<'a>(&self, buffer: &'a [u8]) -> &'a [u8] {
        let start = self.start as usize;
        let end = start + self.len();
        &buffer[start..end]
    }

    pub fn data_opt<'a>(&self, buffer: &'a [u8]) -> Option<&'a [u8]> {
        let start = self.start as usize;
        let end = start + self.len();

        if start <= buffer.len() && end <= buffer.len() {
            Some(&buffer[start..end])
        } else {
            None
        }
    }

    fn consume(self, amount: usize) -> (usize, Option<Slice>) {
        if amount >= self.len() {
            (amount - self.len(), None)
        } else {
            let Slice { start, len } = self;
            (
                0,
                Some(Slice {
                    start: start + (amount as u32),
                    len: len - (amount as u32),
                }),
            )
        }
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Version {
    Unknown,
    V10,
    V11,
    V20,
}

#[cfg(test)]
mod tests {
    use super::*;

    const OCTETS: &[u8] = b"0123456789";

    /// `234567`, held by each kind of store that can hold it.
    fn stores() -> Vec<Store> {
        let held = &OCTETS[2..8];
        vec![
            Store::new_slice(OCTETS, held),
            Store::new_detached(OCTETS, held),
            Store::Static(held),
            Store::Alloc(OCTETS[..8].into(), 2),
            #[cfg(feature = "rc-alloc")]
            Store::Shared(OCTETS[..8].into(), 2),
        ]
    }

    #[test]
    fn every_kind_of_store_reads_and_cuts_its_octets_alike() {
        assert_eq!(Store::Empty.len(), 0);
        for store in stores() {
            assert_eq!(store.len(), 6);
            assert_eq!(store.data(OCTETS), b"234567");
            assert_eq!(store.data_opt(OCTETS), Some(&b"234567"[..]));
            assert_eq!(
                store.clone().capture(OCTETS).data(b""),
                b"234567",
                "a captured store needs no buffer"
            );
            for at in 0..=6 {
                let (before, after) = store.clone().split(at);
                assert_eq!(before.data(OCTETS), &OCTETS[2..2 + at]);
                assert_eq!(after.data(OCTETS), &OCTETS[2 + at..8]);
                assert_eq!((before.len(), after.len()), (at, 6 - at));
            }
            for amount in 0..=8 {
                let (left, rest) = store.clone().consume(amount);
                assert_eq!(left, amount.saturating_sub(6));
                assert_eq!(rest.is_none(), amount >= 6);
                if let Some(rest) = rest {
                    assert_eq!(rest.data(OCTETS), &OCTETS[2 + amount..8]);
                }
            }
        }
    }

    /// A new value takes the place of the old one in the buffer when it fits there, and never
    /// touches what is around it.
    #[test]
    fn every_kind_of_store_takes_a_new_value() {
        for mut store in stores() {
            for value in [&b"ABCDEF"[..], b"abc", b"longer than that"] {
                let mut buffer = OCTETS.to_vec();
                store.modify(&mut buffer, value);
                assert_eq!(store.data(&buffer), value);
                assert_eq!((&buffer[..2], &buffer[8..]), (&b"01"[..], &b"89"[..]));
            }
        }
    }

    /// A slice reads nothing from a buffer that does not hold it whole.
    #[test]
    fn a_slice_past_the_end_of_a_buffer_reads_nothing() {
        let slice = Slice::new(OCTETS, &OCTETS[2..8]);
        assert_eq!(slice.data_opt(&OCTETS[..8]), Some(&b"234567"[..]));
        for end in 0..8 {
            assert_eq!(slice.data_opt(&OCTETS[..end]), None);
        }
    }
}
