use kawa::{
    AsBuffer, Block, BlockConverter, Chunk, Flags, Kawa, OutBlock, Pair, StatusLine, Store,
};

/// Writes a message as text, split by delimiters where an HTTP/2 converter would split it in
/// frames. Its output is not HTTP/2: it is a second converter, unlike the H1 one, to run the
/// tests with.
pub struct TextConverter;

impl<T: AsBuffer> BlockConverter<T> for TextConverter {
    fn call(&mut self, block: Block, kawa: &mut Kawa<T>) -> bool {
        match block {
            Block::StatusLine => match kawa.detached.status_line.pop() {
                StatusLine::Request {
                    method,
                    authority,
                    path,
                    ..
                } => {
                    kawa.push_out(Store::Static(b"------------ PSEUDO HEADER\n"));
                    kawa.push_out(Store::Static(b":method: "));
                    kawa.push_out(method);
                    kawa.push_out(Store::Static(b"\n:authority: "));
                    kawa.push_out(authority);
                    kawa.push_out(Store::Static(b"\n:path: "));
                    kawa.push_out(path);
                    kawa.push_out(Store::Static(b"\n:scheme: http\n"));
                }
                StatusLine::Response { status, .. } => {
                    kawa.push_out(Store::Static(b"------------ PSEUDO HEADER\n"));
                    kawa.push_out(Store::Static(b":status: "));
                    kawa.push_out(status);
                    kawa.push_out(Store::Static(b"\n"));
                }
                StatusLine::Unknown => unreachable!(),
            },
            Block::Cookies => {
                if kawa.detached.jar.is_empty() {
                    return true;
                }
                kawa.push_out(Store::Static(b"------------ HEADER"));
                for cookie in kawa
                    .detached
                    .jar
                    .drain(..)
                    .filter(|cookie| !cookie.is_elided())
                {
                    kawa.out
                        .push_back(OutBlock::Store(Store::Static(b"\nCookie: ")));
                    kawa.out.push_back(OutBlock::Store(cookie.key));
                    kawa.out.push_back(OutBlock::Store(Store::Static(b"=")));
                    kawa.out.push_back(OutBlock::Store(cookie.val));
                }
                kawa.push_out(Store::Static(b"\n"));
            }
            Block::Header(Pair {
                key: Store::Empty, ..
            }) => {
                // elided header
            }
            Block::Header(Pair { key, val }) => {
                {
                    let key = key.data(kawa.storage.buffer());
                    let val = val.data(kawa.storage.buffer());
                    if key.eq_ignore_ascii_case(b"connection")
                        || key.eq_ignore_ascii_case(b"host")
                        || key.eq_ignore_ascii_case(b"http2-settings")
                        || key.eq_ignore_ascii_case(b"keep-alive")
                        || key.eq_ignore_ascii_case(b"proxy-connection")
                        || key.eq_ignore_ascii_case(b"te") && !val.eq_ignore_ascii_case(b"trailers")
                        || key.eq_ignore_ascii_case(b"trailer")
                        || key.eq_ignore_ascii_case(b"transfer-encoding")
                        || key.eq_ignore_ascii_case(b"upgrade")
                    {
                        return true;
                    }
                }
                kawa.push_out(Store::Static(b"------------ HEADER\n"));
                kawa.push_out(key);
                kawa.push_out(Store::Static(b": "));
                kawa.push_out(val);
                kawa.push_out(Store::Static(b"\n"));
            }
            Block::ChunkHeader(_) => {
                // this converter doesn't align H1 chunks on H2 data frames
            }
            Block::Chunk(Chunk { data }) => {
                kawa.push_out(Store::Static(b"------------ DATA\n"));
                kawa.push_out(data);
                kawa.push_out(Store::Static(b"\n"));
                kawa.push_delimiter()
            }
            Block::Flags(Flags {
                end_header,
                end_stream,
                ..
            }) => {
                if end_header {
                    kawa.push_out(Store::Static(b"------------ END HEADER\n"));
                }
                if end_stream {
                    kawa.push_out(Store::Static(b"------------ END STREAM\n"));
                }
                if end_header || end_stream {
                    kawa.push_delimiter()
                }
            }
        }
        true
    }
}
