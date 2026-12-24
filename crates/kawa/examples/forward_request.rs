//! Forwards one HTTP/1.1 request from a socket to another, as a proxy does: reads its method and
//! path, adds a header, and streams a body larger than the buffer.
//!
//! ```txt
//! cargo run -p kawa --example forward_request
//! ```
//!
//! kawa does no I/O. `forward` below uses blocking sockets; with tokio or mio, only its `read` and
//! its `write_vectored` change. A `Kawa` is not `Send` while the `rc-alloc` feature is on, which
//! is the default: turn it off to move one across threads.

use std::{
    io::{self, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
};

use kawa::{h1, AsBuffer, Block, Buffer, Kawa, Kind, Pair, StatusLine, Store};

/// The memory kawa parses in. It never grows, and the head of a request has to fit in it.
struct Storage(Box<[u8]>);

impl AsBuffer for Storage {
    fn as_buffer(&self) -> &[u8] {
        &self.0
    }
    fn as_mut_buffer(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

/// What this program keeps of a request.
#[derive(Debug, Default)]
struct RequestInfo {
    method: String,
    path: String,
}

impl h1::ParserCallbacks<Storage> for RequestInfo {
    /// Called once, when the parser has read every header: the place to read and edit the head.
    fn on_headers(&mut self, request: &mut Kawa<Storage>) {
        // The parsed values are slices of the buffer, so reading one takes the buffer too.
        let buffer = request.storage.buffer();
        if let StatusLine::Request { method, path, .. } = &request.detached.status_line {
            let read = |store: &Store| {
                String::from_utf8_lossy(store.data_opt(buffer).unwrap_or_default()).into_owned()
            };
            self.method = read(method);
            self.path = read(path);
        }
        request.push_block(Block::Header(Pair {
            key: Store::Static(b"Via"),
            val: Store::Static(b"1.1 kawa"),
        }));
    }
}

fn forward(client: &mut impl Read, backend: &mut impl Write) -> io::Result<RequestInfo> {
    let mut info = RequestInfo::default();
    let storage = Storage(vec![0; 4096].into_boxed_slice());
    let mut request = Kawa::new(Kind::Request, Buffer::new(storage));

    while !request.is_terminated() {
        // Everything whole has left the buffer. A full one holds the start of an element: make
        // room for the rest. If there is none to make, the element is too large for the buffer:
        // the head of the request, most of the time.
        request.make_room();
        if request.storage.is_full() {
            return Err(io::Error::new(ErrorKind::InvalidData, "head too large"));
        }
        let read = client.read(request.storage.space())?;
        if read == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        request.storage.fill(read);

        h1::parse(&mut request, &mut info);
        if request.is_error() {
            let message = format!("invalid request: {:?}", request.parsing_phase);
            return Err(io::Error::new(ErrorKind::InvalidData, message));
        }
        // Until the head is complete, `on_headers` was not called and nothing may leave.
        if !request.is_main_phase() {
            continue;
        }

        // Turn the blocks into HTTP/1.1, then write them. `consume` frees the part of the buffer
        // that was written, which makes room for the next read.
        request.prepare(&mut h1::BlockConverter);
        while !request.is_completed() {
            let written = backend.write_vectored(&request.as_io_slice())?;
            if written == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            request.consume(written);
        }
    }
    Ok(info)
}

fn main() -> io::Result<()> {
    let proxy = TcpListener::bind("127.0.0.1:0")?;
    let backend = TcpListener::bind("127.0.0.1:0")?;
    let proxy_address = proxy.local_addr()?;
    let backend_address = backend.local_addr()?;

    let client = thread::spawn(move || -> io::Result<()> {
        let body = [b'a'; 20_000];
        let mut socket = TcpStream::connect(proxy_address)?;
        write!(
            socket,
            "POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )?;
        socket.write_all(&body)
    });
    let backend = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut received = Vec::new();
        backend.accept()?.0.read_to_end(&mut received)?;
        Ok(received)
    });

    let info = {
        let (mut from_client, _) = proxy.accept()?;
        let mut to_backend = TcpStream::connect(backend_address)?;
        forward(&mut from_client, &mut to_backend)?
    };
    client.join().expect("the client panicked")?;
    let received = backend.join().expect("the backend panicked")?;

    let head_end = received
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("the backend received no complete head");
    println!("forwarded {} {}", info.method, info.path);
    println!("{}", String::from_utf8_lossy(&received[..head_end]));
    println!("and a body of {} bytes", received.len() - head_end - 4);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_larger_than_the_buffer_is_forwarded_whole() {
        let body = "0123456789".repeat(2_000);
        let request = format!(
            "POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut forwarded = Vec::new();
        let info = forward(&mut request.as_bytes(), &mut forwarded).expect("forward");

        assert_eq!(
            (info.method.as_str(), info.path.as_str()),
            ("POST", "/upload")
        );
        let forwarded = String::from_utf8(forwarded).expect("the request is ASCII");
        let (head, forwarded_body) = forwarded.split_once("\r\n\r\n").expect("a complete head");
        assert!(head.contains("\r\nVia: 1.1 kawa"), "{head}");
        assert_eq!(forwarded_body, body);
    }

    #[test]
    fn a_trailer_that_fits_only_at_the_front_of_the_buffer_is_forwarded() {
        let trailer = format!("X-Long: {}\r\n\r\n", "x".repeat(3_500));
        let request = format!(
            "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n3e8\r\n{}\r\n0\r\n{trailer}",
            "0123456789".repeat(100)
        );
        let mut forwarded = Vec::new();
        forward(&mut request.as_bytes(), &mut forwarded).expect("forward");
        assert!(forwarded.ends_with(trailer.as_bytes()));
    }

    #[test]
    fn a_head_larger_than_the_buffer_is_an_error() {
        let request = format!(
            "GET / HTTP/1.1\r\nHost: a\r\nX-Long: {}\r\n\r\n",
            "x".repeat(5_000)
        );
        let mut forwarded = Vec::new();
        let error = forward(&mut request.as_bytes(), &mut forwarded).expect_err("too large");
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(forwarded.is_empty());
    }
}
