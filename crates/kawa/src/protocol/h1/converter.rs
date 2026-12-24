use crate::storage::{
    AsBuffer, Block, BlockConverter, Chunk, ChunkHeader, Flags, Kawa, OutBlock, Pair, StatusLine,
    Store, Version,
};

pub struct H1BlockConverter;

impl Version {
    fn as_store(&self) -> Store {
        match self {
            Version::V10 => Store::Static(b"HTTP/1.0"),
            Version::V11 | Version::V20 => Store::Static(b"HTTP/1.1"),
            Version::Unknown => unreachable!(),
        }
    }
}

impl<T: AsBuffer> BlockConverter<T> for H1BlockConverter {
    fn call(&mut self, block: Block, kawa: &mut Kawa<T>) -> bool {
        match block {
            Block::StatusLine => match kawa.detached.status_line.pop() {
                StatusLine::Request {
                    version,
                    method,
                    uri,
                    authority,
                    ..
                } => {
                    kawa.push_out(method);
                    kawa.push_out(Store::Static(b" "));
                    kawa.push_out(uri);
                    kawa.push_out(Store::Static(b" "));
                    kawa.push_out(version.as_store());
                    // The parser accepts a request that names no authority,
                    // in its target or in a Host line: HTTP/1.0 asks for none,
                    // and an HTTP/1.1 one is for its caller to refuse
                    // (RFC 9112 §3.2). It leaves without a Host line, as it
                    // came. An empty Host is written: it is a value.
                    if !authority.is_empty() {
                        kawa.push_out(Store::Static(b"\r\nHost: "));
                        kawa.push_out(authority);
                    }
                    kawa.push_out(Store::Static(b"\r\n"));
                }
                StatusLine::Response {
                    version,
                    status,
                    reason,
                    ..
                } => {
                    kawa.push_out(version.as_store());
                    kawa.push_out(Store::Static(b" "));
                    kawa.push_out(status);
                    kawa.push_out(Store::Static(b" "));
                    kawa.push_out(reason);
                    kawa.push_out(Store::Static(b"\r\n"));
                }
                StatusLine::Unknown => unreachable!(),
            },
            Block::Cookies => {
                let mut first = true;
                for cookie in kawa
                    .detached
                    .jar
                    .drain(..)
                    .filter(|cookie| !cookie.is_elided())
                {
                    let before: &[u8] = if first { b"Cookie: " } else { b"; " };
                    kawa.out.push_back(OutBlock::Store(Store::Static(before)));
                    first = false;
                    kawa.out.push_back(OutBlock::Store(cookie.key));
                    kawa.out.push_back(OutBlock::Store(Store::Static(b"=")));
                    kawa.out.push_back(OutBlock::Store(cookie.val));
                }
                // Without a crumb there is no line: a `Block::Cookies` that
                // finds the jar already drained by an earlier one, or whose
                // crumbs were all elided.
                if !first {
                    kawa.push_out(Store::Static(b"\r\n"));
                }
            }
            Block::Header(Pair {
                key: Store::Empty, ..
            }) => {
                // elided header
            }
            Block::Header(Pair { key, val }) => {
                kawa.push_out(key);
                kawa.push_out(Store::Static(b": "));
                kawa.push_out(val);
                kawa.push_out(Store::Static(b"\r\n"));
            }
            Block::ChunkHeader(ChunkHeader { length }) => {
                kawa.push_out(length);
                kawa.push_out(Store::Static(b"\r\n"));
            }
            Block::Chunk(Chunk { data }) => {
                kawa.push_out(data);
            }
            Block::Flags(Flags {
                end_body,
                end_chunk,
                end_header,
                ..
            }) => {
                if kawa.is_streaming() && end_body {
                    kawa.push_out(Store::Static(b"0\r\n"));
                }
                if end_header || end_chunk {
                    kawa.push_out(Store::Static(b"\r\n"));
                }
            }
        }
        true
    }
}
