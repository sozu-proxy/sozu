# Kawa

Agnostic representation of HTTP/1.1 and HTTP/2.0 for parsing, generating and translating HTTP
messages, with zero-copy, made for Sōzu.

Kawa ships the parser and the converter of HTTP/1.1, and what an intermediary does with `Connection`,
`Upgrade` and the trailers of a message (`kawa::h1`). For HTTP/2 it ships the converter, reads and
writes the frames and the HPACK field blocks, and reads the head, the body and the trailers of a
message (`kawa::h2`). The state of an HTTP/2 connection and of its streams is part of Sōzu, in
[`crates/proto/src/protocol/mux`](https://github.com/sozu-proxy/sozu/tree/main/crates/proto/src/protocol/mux).

## Example

[`examples/forward_request.rs`](examples/forward_request.rs) reads a request from a socket, looks at
its method and path, adds a header, and forwards it with a body larger than the buffer:

```txt
cargo run -p kawa --example forward_request
```

Kawa is a building block for proxies, which forward a message as they receive it. To write a client
or a server, a crate like `hyper` is a better fit.

## Features

Every feature is on by default. To choose, depend on kawa with `default-features = false`.

| Feature | Effect | Turn it off to |
|---------|--------|----------------|
| `simd` | Scans the head of a message 16 bytes at a time: with SSE4.2 on an `x86_64` processor that has it, which `kawa::h1::parse` finds out when it runs, and with NEON on `aarch64`. On the request of `bench_long` (`tests/bench.rs`), the parser runs about 55% fewer instructions with SSE4.2. Anything else uses the scalar parser, which accepts the same messages. `kawa::h1::selected_scanner` tells which one runs. | Use the scalar parser everywhere |
| `tolerant-parsing` | Accepts the bytes `0xA0` to `0xFF` in methods, URIs, header values, cookies and reason phrases. Without it, a message with such a byte is an error. With it, a parsed value is not always valid UTF-8, so check it with `str::from_utf8`. A header name is ASCII in both cases. | Refuse these bytes, as Sōzu does by default |
| `rc-alloc` | Adds `Store::Shared`, an `Rc<[u8]>` that puts the same allocated value in several messages without copying it. | Get a `Kawa` that is `Send`, for instance to hold it across an `.await` in a task of a multi-threaded runtime |

## Reading fields

`kawa::field` compares field names without case, with the function the HTTP/1.1 parser uses, and
reads comma-separated lists of tokens such as `Connection`. Do not read `Transfer-Encoding` with it to
find the framing of a message: `Kawa::body_size` holds what the parser decided. `Kawa::header_lines`
and `Kawa::header` give the header lines of a parsed message:

```rs
let closes = request
    .header_lines()
    .filter(|(name, _)| kawa::field::compare_no_case(name, b"connection"))
    .any(|(_, value)| kawa::field::has_list_element(value, b"close"));
```

## Editing a head and ending a response

`kawa::edit` removes, sets and appends header lines in a parsed head, before `Kawa::prepare`.

`kawa::response` tells an interim response (1xx) from the final one: `Kawa::is_terminated` holds for
both, `holds_whole_response` for the final one only. `kawa::h1::framing::end_at_close` tells whether
the close of a connection ends a response or truncates it. The rest of that module leaves out what
HTTP/1.1 cannot carry in a message received over HTTP/2, the `Transfer-Encoding` of a response whose
status says that it has no content, and the chunks that a client of HTTP/1.0 does not know.

## Reading a request target

`kawa::target::origin_form_target` gives the target to forward once the authority of an absolute-form
request was rewritten. `kawa::method::Method` reads a method, with its case (RFC 9110 §9.1), and tells
whether the request may be sent twice.

A backend may decode, merge and resolve a path before it serves it, each its own way: `/%61dmin`,
`//admin` and `/x/../admin` are `/admin` to some. `kawa::path` gives the paths it may read, for a
proxy that applies a policy to some of them:

```rs
use kawa::path::{read_at, url_form, Decoding, Reading};

let is_admin = |path: &[u8]| {
    path.starts_with(b"/admin")
        || Decoding::ALL.iter().any(|&decoding| {
            Reading::ALL
                .iter()
                .any(|&reading| read_at(path, decoding, reading).starts_with(b"/admin"))
        })
};
let protected = is_admin(path) || (path.starts_with(b"/") && is_admin(&url_form(path)));
```

The second half is for a backend that hands the target to a URL parser first: it reads `\` as a
separator and removes the dot segments before any `%2F` is decoded, so that `/a%2Fa/..\admin` is
`/admin` to it, and to it alone.

# Principles

Consider the following HTTP/1.1 response stored in a `Buffer`:

```txt
HTTP/1.1 200 OK
Transfer-Encoding: chunked     // the body of the response is streamed
Connection: Keep-Alive
User-Agent: curl/7.43.0
Trailer: Foo                   // declares a trailer header named "Foo"

4                              // declares one chunk of 4 bytes
Wiki
5                              // declares one chunk of 5 bytes
pedia
0                              // declares one chunk of 0 byte (the last chunk)
Foo: bar                       // trailer header "Foo"

```

## HTTP generic representation

It can be parsed in place, extracting the essential content (header names, values...)
and stored as a vector of HTTP generic blocks. Kawa is an intermediary, protocol agnostic,
representation of HTTP:

```rs
kawa_blocks: [
    StatusLine::Response(V11, Slice("200"), Slice("OK")),
    Header(Slice("Transfer-Encoding"), Slice("chunked")),
    Header(Slice("Connection"), Slice("Keep-Alive")),
    Header(Slice("User-Agent"), Slice("curl/7.43.0")),
    Header(Slice("Trailer"), Slice("Foo")),
    Flags(END_HEADER),
    ChunkHeader(Slice("4")),
    Chunk(Slice("Wiki")),
    Flags(END_CHUNK),
    ChunkHeader(Slice("5")),
    Chunk(Slice("pedia")),
    Flags(END_CHUNK),
    Flags(END_BODY),
    Header(Slice("Foo"), Slice("bar")),
    Flags(END_HEADER | END_STREAM),
]
```

> note: `ChunkHeader` is the only protocol specific `Block`. It holds the chunk size present in
> an HTTP/1.1 chunk header. They can safely be ignored by an HTTP/2 converter. The `Flags` blocks
> holds context dependant information, allowing converters to be stateless.

Importantly, `Chunk` blocks don't necessarily hold an entire chunk. They may only contain a
fraction of a bigger chunk. Meaning these two representation are strictly identical:
```rs
kawa_full_chunk: [
    ChunkHeader(Slice("4")),
    Chunk(Slice("Wiki")),
    Flags(END_CHUNK),
]
kawa_fragmented_chunk: [
    ChunkHeader(Slice("4")),
    Chunk(Slice("Wi")),
    Chunk(Slice("k")),
    Chunk(Slice("i")),
    Flags(END_CHUNK),
]
```

> note: this is done in order to advance the parsing head without having to wait for potentially
> very big chunk to arrive entirely. This scheme allows more efficient streaming and prevent the
> parsers from soft locking on chunks to big to fit in their buffer.

## Reference buffer content with Slices

Note that `Blocks` never copy data. They reference parts of the request using `Store::Slices`
which only holds a start index and a length. The `Buffer` can be viewed as followed, marking
the referenced data in braces:

```txt
HTTP/1.1 [200] [OK]
[Transfer-Encoding]: [chunked]
[Connection]: [Keep-Alive]
[User-Agent]: [curl/7.43.0]
[Trailer]: [Foo]

[4]
[Wiki]
[5]
[pedia]
0
[Foo]: [bar]

```

> note: technically everything out of the braces is useless and will never be used

## Kawa use cases

Say we want to:
- remove the "User-Agent" header,
- add a "Sozu-id" header,
- change header "Connection" to "close",
- change trailer "Foo" to "bazz",

All this can be accomplished regardless of the underlying protocol (HTTP/1 or HTTP/2)
using the generic Kawa representation:

```rs
    kawa_blocks.remove(3); // remove "User-Agent" header
    kawa_blocks.insert(3, Header(Static("Sozu-id"), Vec(sozu_id.as_bytes().to_vec())));
    kawa_blocks[2].val.modify("close");
    kawa_blocks[13].val.modify("bazz");
```

> note: `modify` should only be used with dynamic values that will be dropped to give then a proper lifetime.
> For static values (like "close") use a `Store::Static` instead, this is only for the example.
> `kawa_blocks[2].val = Static("close")` would be more efficient.

```rs
kawa_blocks: [
    StatusLine::Response(V11, Slice("200"), Slice("OK")),
    Header(Slice("Transfer-Encoding"), Slice("chunked")),
    // "close" is shorter than "Keep-Alive" so it was written in place and kept as a Slice
    Header(Slice("Connection"), Slice("close")),
    Header(Static("Sozu-id"), Vec("SOZUBALANCEID")),
    Header(Slice("Trailer"), Slice("Foo")),
    Flags(END_HEADER),
    ChunkHeader(Slice("4")),
    Chunk(Slice("Wiki")),
    Flags(END_CHUNK),
    ChunkHeader(Slice("5")),
    Chunk(Slice("pedia")),
    Flags(END_CHUNK),
    Flags(END_BODY),
    // "bazz" is longer than "bar" so it was dynamically allocated, this may change in the future
    Header(Slice("Foo"), Vec("bazz"))
    Flags(END_HEADER | END_STREAM),
]
```

This is what the buffer looks like now:

```txt
HTTP/1.1 [200] [OK]
[Transfer-Encoding]: [chunked]
[Connection]: [close]Alive     // "close" written in place and Slice adjusted
User-Agent: curl/7.43.0        // no references to this line
[Trailer]: [Foo]

[4]
[Wiki]
[5]
[pedia]
0
[Foo]: bar                     // no reference to "bar"

```

Now that the response was successfully edited we can convert it back to a specific protocol.
For simplicity's sake, let's convert it back to HTTP/1:

```rs
kawa_blocks: [] // Blocks are consumed
out: [
    // StatusLine::Request
    Static("HTTP/1.1"),
    Static(" "),
    Slice("200"),
    Static(" "),
    Slice("OK")
    Static("\r\n"),

    // Header
    Slice("Transfer-Encoding"),
    Static(": "),
    Slice("chunked"),
    Static("\r\n"),

    // Header
    Slice("Connection"),
    Static(": "),
    Slice("close"),
    Static("\r\n"),

    // Header
    Static("Sozu-id"),
    Static(": "),
    Vec("SOZUBALANCEID"),
    Static("\r\n"),

    // Header
    Slice("Trailer"),
    Static(": "),
    Slice("Foo"),
    Static("\r\n"),

    // Flags(END_HEADER)
    Static("\r\n"),

    // ChunkHeader
    Slice("4")
    Static("\r\n")
    // Chunk
    Slice("Wiki")
    // Flags(END_CHUNK)
    Static("\r\n")

    // ChunkHeader
    Slice("5")
    Static("\r\n")
    // Chunk
    Slice("pedia")
    // Flags(END_CHUNK)
    Static("\r\n")

    // Flags(END_BODY),
    Static("0\r\n")

    // Header
    Slice("Foo"),
    Static(": "),
    Vec("bazz"),
    Static("\r\n"),

    // Flags(END_HEADER | END_STREAM)
    Static("\r\n"),
]
```

Every element holds data as a slice of `u8` either static, dynamic or from the response buffer.
A vector of `IoSlice` can be built from this representation and efficiently sent on a socket.
This yields the final response:

```txt
HTTP/1.1 200 OK
Transfer-Encoding: chunked
Connection: close
Sozu-id: SOZUBALANCEID
Trailer: Foo

4
Wiki
5
pedia
0
Foo: bazz

```

## Memory management

Say the socket only wrote up to "Wi" of "Wikipedia" (109 bytes).
After each write, `Kawa::consume` should be called with the number of bytes written.
This signals Kawa to free unecessary `Stores` from its `out` vector and reclaim space in its `Buffer` if possible.
In our case, Walking and discarding the `Stores` from `out` it remains:

```rs
out: [
    // <-- previous Stores were completely written so they were removed
    Slice("ki"),    // Slice was partially written and updated accordingly
    Static("\r\n"),
    Slice("5"),
    Static("\r\n"),
    Slice("pedia"),
    Static("\r\n"),
    Static("0\r\n"),
    Slice("Foo"),
    Static(": "),
    Vec("bazz"),
    Static("\r\n"),
    Static("\r\n"),
]
```

Most of the data in the request buffer is not referenced anymore, and is useless now:

```txt
HTTP/1.1 200 OK
Transfer-Encoding: chunked
Connection: closeAlive
User-Agent: curl/7.43.0
Trailer: Foo

4
Wi[ki]
[5]
[pedia]
0
[Foo]: bar

```

This can be measured with `Kawa::leftmost_ref` which returns the start of the leftmost `Store::Slice`,
indicating that everything before that point in the `Buffer` is unused. Here it would return 115.
`Buffer::consume` will be called with this value. In case the `Buffer` considers that it should
shift its data to free this space (`Buffer::should_shift`), `Buffer::shift` is called memmoving
the data back to the start of the buffer. The buffer would look like:

```txt
ki
5
pedia
0
Foo: bar

```

> note: this is the only instance of copying data in this module and is necessary to not run out of
> memory unless we change the data structure of `Buffer` (with a real ring buffer for example).
> Nevertheless this should be negligeable with most shifts copying 0 or very few bytes.

As a result, the remaining `Store::Slices` in the out vector reference data that has been moved.

```rs
out: [
    Slice("ki"),    // references data starting at index 115
    Static("\r\n"),
    Slice("5"),     // references data starting at index 119
    Static("\r\n"),
    Slice("pedia"), // references...
    Static("\r\n"),
    Static("0\r\n"),
    Slice("Foo"),
    Static(": "),
    Vec("bazz"),
    Static("\r\n"),
    Static("\r\n"),
]
```

In order to synchronize the `Store::Slices` with the new buffer, `Kawa::push_left` is called with the
amount of bytes discarded to realigned the data:

```rs
out: [
    Slice("ki"),    // references data starting at index 0
    Static("\r\n"),
    Slice("5"),     // references data starting at index 4
    Static("\r\n"),
    Slice("pedia"), // references...
    Static("\r\n"),
    Static("0\r\n"),
    Slice("Foo"),
    Static(": "),
    Vec("bazz"),
    Static("\r\n"),
    Static("\r\n"),
]
```

```txt
[ki]
[5]
[pedia]
0
[Foo]: bar

```

`out` is not the only place that references the `Buffer`. A converter may stop before the end of
`blocks`, for instance when an HTTP/2 flow control window closes in the middle of a body. The
`Blocks` it left reference the `Buffer` too, and so do the crumbs of the cookie jar and the status
line until a converter takes them. `Kawa::leftmost_ref` counts them, so the `Buffer` is never
released under them, and `Kawa::push_left` realigns them with the rest. `Kawa::consume` can
therefore be called while `blocks` is not empty.

A `Buffer` is shifted once more than half of it is unused, or all of it: until then, the next writes
free more. A full `Buffer` with nothing left in `out` has no write to wait for. It holds a message
head that is not whole, or blocks whose converter waits for the ones that follow, and these cannot be
read without room. `Kawa::consume` then shifts it at once, by calling `Kawa::make_room`. Call that
method before you read as well: your last read may have filled the `Buffer` after the last write. It
also frees what was parsed since that write and is of no more use, as the size of the last chunk in
front of the trailers.
