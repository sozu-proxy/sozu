//! What a peer of a simulated proxy says and hears, whichever version of HTTP it
//! speaks.
//!
//! An [`Endpoint`] is its side of one connection: [`Http1`](http1::Http1) or
//! [`Http2`](http2::Http2). It holds bytes and no socket, and it is as strict as
//! it can be with what it receives: a proxy has no excuse for a byte out of place.
//! Neither shares code with what Sōzu reads and writes, but for the HPACK tables.
//!
//! Each message has the number of its stream. HTTP/1.1 has no streams, so its
//! messages are numbered in order: the response `n` answers the request `n`.

pub mod http1;
pub mod http2;

use std::{collections::VecDeque, fmt, ops::Range};

/// The versions of HTTP that a peer can speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    Http1,
    Http2,
}

/// The first line and the fields of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    /// The three words of the first line of HTTP/1.1.
    pub start: [String; 3],
    /// In order. The names are in lower case, and `host` is there in both versions.
    pub fields: Vec<(String, String)>,
    /// How many bytes came before it on its connection.
    pub at: usize,
}

impl Head {
    /// The value of a field that the message must have at most once.
    pub fn field<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        let mut values = self.fields(name);
        let value = values.next();
        assert!(values.next().is_none(), "{name} is there twice in {self:?}");
        value
    }

    pub fn fields<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        let named = self.fields.iter().filter(move |(field, _)| field == name);
        named.map(|(_, value)| value.as_str())
    }

    /// The status of a response.
    pub fn status(&self) -> u16 {
        self.start[1].parse().expect("a status is a number")
    }
}

/// The pieces of a message, in order: a head, some of its body, and the end. An
/// interim response is a head alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Head(Head),
    Body(Vec<u8>),
    /// The message is whole. These are its trailers.
    End(Vec<(String, String)>),
}

/// What came from the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Part(u32, Part),
    /// It gave up on a stream, for this reason (`RST_STREAM`).
    Reset(u32, u32),
    /// It will not look at the streams above this one (`GOAWAY`).
    GoAway(u32, u32),
}

/// Why what came is not HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed(pub String);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// One side of one connection.
pub trait Endpoint {
    /// Write the head of a message. `end` says that nothing follows it. The answer is what
    /// [`Self::written`] was behind it: an HTTP/2 message may still end in a frame of its
    /// own.
    fn head(
        &mut self,
        stream: u32,
        start: [&str; 3],
        fields: &[(&str, String)],
        end: bool,
    ) -> usize;

    /// Write a piece of its body. `end` holds the trailers, behind the last one. HTTP/1.1
    /// sends the bytes as they are: the caller has made the chunks, and put the trailers
    /// there.
    fn body(&mut self, stream: u32, bytes: &[u8], end: Option<&[(&str, String)]>);

    /// The bytes that can leave, the first one in front.
    fn out(&mut self) -> &mut VecDeque<u8>;

    /// Whether some can.
    fn has_words(&self) -> bool;

    /// How many bytes ever entered [`Self::out`].
    fn written(&self) -> usize;

    /// What that number was behind the last byte of a message, once it is written.
    fn end_of(&self, stream: u32) -> Option<usize>;

    /// Write bytes that are out of place. Only HTTP/1.1 has a use for them: the answer
    /// says whether they were written.
    fn babble(&mut self, _bytes: &[u8]) -> bool {
        false
    }

    /// Take the bytes that arrived.
    fn receive(&mut self, bytes: &[u8]);

    /// What they say, one thing at a time, and `None` until more come. `bodiless` says
    /// of a response whether it ends with its head, whatever its fields say: only the
    /// client knows that it answers a HEAD request.
    fn next(&mut self, bodiless: &dyn Fn(u32, &Head) -> bool) -> Result<Option<Event>, Malformed>;

    /// Whether a message has started to come and is not whole.
    fn is_inside_a_message(&self) -> bool;

    /// The other side ended the connection. The answer says whether every message that it
    /// started is whole: a body that nothing else delimits ends here.
    fn close(&mut self) -> bool;

    /// Give up on a stream (`RST_STREAM`). What waits for its window never leaves.
    /// HTTP/1.1 cannot: the answer is `false`.
    fn reset(&mut self, _stream: u32, _code: u32) -> bool {
        false
    }

    /// Look at no stream above `last` (`GOAWAY`). HTTP/1.1 has no such thing.
    fn go_away(&mut self, _last: u32, _code: u32) {}

    /// Break a rule of a stream, or of the whole connection (stream 0): the other side has
    /// to give up on that one, and on nothing else. HTTP/1.1 cannot: the answer is
    /// `false`.
    fn misbehave(&mut self, _stream: u32) -> bool {
        false
    }

    /// Let the other side send at least `size` bytes more, on a stream or on the whole
    /// connection (stream 0).
    fn open_window(&mut self, _stream: u32, _size: u32) {}

    fn chat(&mut self, _words: Chat) {}

    /// Whether the other side acknowledged everything that it must.
    fn is_acknowledged(&self) -> bool {
        true
    }

    /// A stream that the other side gave up on before it read that this one did.
    fn crossed_reset(&mut self) -> Option<u32> {
        None
    }

    /// Whether the other side may send a request, as far as it knows: an HTTP/2 server may
    /// say that it takes none for now (`SETTINGS_MAX_CONCURRENT_STREAMS`).
    fn takes_requests(&self) -> bool {
        true
    }

    /// The frame that the other side is in the middle of once it has read `at` bytes: its
    /// stream, and how much of it is still to come. HTTP/1.1 has no frames.
    fn frame_at(&self, _at: usize) -> Option<(u32, usize)> {
        None
    }

    /// Whether the other side read a piece of a message of `stream` in those bytes: over
    /// HTTP/2, the end of a block of fields, or some of what a DATA frame holds. HTTP/1.1
    /// has no frames.
    fn moves(&self, _stream: u32, _read: Range<usize>) -> bool {
        false
    }

    /// How much the other side may still send, on a stream or on the whole connection
    /// (stream 0), once it has read `_read` bytes. HTTP/1.1 has no windows.
    fn window(&self, _stream: u32, _read: usize) -> usize {
        usize::MAX
    }

    /// What [`Self::written`] was once this side had acknowledged the first settings of
    /// the other one. HTTP/1.1 has none.
    fn settled_at(&self) -> Option<usize> {
        Some(0)
    }
}

/// What an HTTP/2 endpoint can say at any time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chat {
    Ping,
    /// `SETTINGS_INITIAL_WINDOW_SIZE`
    Window(u32),
    /// `SETTINGS_HEADER_TABLE_SIZE`
    TableSize(u32),
    /// `SETTINGS_MAX_CONCURRENT_STREAMS`
    Streams(u32),
}
