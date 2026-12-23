//! Regression guard for a worker panic that kawa 0.7.3 fixes
//! (CleverCloud/kawa#29): a request whose two `Cookie` header fields left for
//! the backend through partial writes made `kawa::Kawa::consume` release the
//! buffer under stores that were still queued, and the worker panicked. The
//! out queue (`kawa.out`) is not ordered by buffer offset, so `consume` must
//! release the buffer only up to the lowest offset any queued store still
//! points at.
//!
//! No Sōzu type is involved: this is the sequence `ConnectionH1::writable`
//! (`crates/lib/src/protocol/mux/h1.rs`) runs, reduced to the kawa calls, with the
//! socket replaced by a closure that says how many bytes one write accepted.
//! Every case compares the bytes that left through partial writes with the
//! bytes one uncut write produces, so a silent relocation bug fails as loudly
//! as a panic does.
//!
//! TO SEE THIS RED: build against kawa 0.7.2 from crates.io (`kawa = {
//! version = "=0.7.2", default-features = false }` in the root `Cargo.toml`, in
//! place of the path dependency). Every case but `single_cookie_field_control` then panics inside kawa, in `Kawa::consume`
//! or in `Store::push_left`.

use kawa::{Buffer, Kawa, Kind, OutBlock, SliceBuffer, h1::NoCallbacks};

/// What `std`'s `write_vectored` hands the kernel at most (`IOV_MAX`).
const IOV_MAX: usize = 1024;

fn parsed<'a>(backing: &'a mut [u8], request: &[u8]) -> Kawa<SliceBuffer<'a>> {
    let mut kawa = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(backing)));
    kawa.storage.space()[..request.len()].copy_from_slice(request);
    kawa.storage.fill(request.len());
    kawa::h1::parse(&mut kawa, &mut NoCallbacks);
    assert!(kawa.is_main_phase(), "the head parses");
    kawa.prepare(&mut kawa::h1::BlockConverter);
    kawa
}

/// The bytes of the first `blocks` queued blocks, cut at `bytes`.
fn offered(kawa: &Kawa<SliceBuffer>, blocks: usize, bytes: usize) -> Vec<u8> {
    let buffer = kawa.storage.buffer();
    let mut out = Vec::new();
    for block in kawa.out.iter().take(blocks) {
        if let OutBlock::Store(store) = block {
            // `push_out_blocks` (`crates/lib/src/protocol/mux/h2_transmit.rs`) calls
            // exactly this.
            let data = store.data(buffer);
            let left = bytes - out.len();
            out.extend_from_slice(&data[..data.len().min(left)]);
            if out.len() == bytes {
                break;
            }
        }
    }
    out
}

/// Serialize `request` through writes that each accept at most `blocks`
/// descriptors and `bytes` bytes, and check the result against one uncut
/// write.
fn check(request: &[u8], blocks: usize, bytes: usize) {
    let mut reference_backing = vec![0u8; 16_393];
    let reference = parsed(&mut reference_backing, request);
    let expected = offered(&reference, usize::MAX, usize::MAX);
    assert!(!expected.is_empty(), "the converter queued something");

    let mut backing = vec![0u8; 16_393];
    let mut kawa = parsed(&mut backing, request);
    let mut sent = Vec::new();
    while !kawa.out.is_empty() {
        let accepted = offered(&kawa, blocks, bytes);
        kawa.consume(accepted.len());
        sent.extend_from_slice(&accepted);
        if accepted.is_empty() {
            // Only delimiters were left in reach: nothing more to write.
            break;
        }
    }
    assert!(
        sent == expected,
        "partial writes ({blocks} blocks, {bytes} bytes) changed the serialized head"
    );
}

fn two_cookie_head(pad_headers: usize, pad_len: usize, crumbs: usize) -> Vec<u8> {
    let mut head =
        b"GET http://lolcatho.st/ HTTP/1.1\r\nHost: lolcatho.st\r\nCookie: a=b\r\n".to_vec();
    for _ in 0..pad_headers {
        head.extend_from_slice(b"x: ");
        head.extend(std::iter::repeat_n(b'p', pad_len));
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"Cookie: ");
    for crumb in 0..crumbs {
        if crumb > 0 {
            head.extend_from_slice(b"; ");
        }
        head.extend_from_slice(b"c=d");
    }
    head.extend_from_slice(b"\r\n\r\n");
    head
}

/// Second `Cookie` field past half the buffer: the first consume shifts.
/// With kawa 0.7.2 this panicked on `Store::push_left`.
#[test]
fn two_cookie_fields_cut_by_iov_max_past_half_the_buffer() {
    check(&two_cookie_head(9, 1000, 300), IOV_MAX, usize::MAX);
}

/// A 3.4 kB head that queues more than `2 * IOV_MAX` blocks: the request that
/// made a worker panic over the network. With kawa 0.7.2 this panicked in
/// `Kawa::consume`.
#[test]
fn two_cookie_fields_cut_by_iov_max_small_head() {
    check(&two_cookie_head(300, 1, 300), IOV_MAX, usize::MAX);
}

/// The same heads under short writes of fixed sizes, the cut a slow backend
/// produces without any descriptor cap.
#[test]
fn two_cookie_fields_under_short_writes() {
    for bytes in [1, 7, 64, 1000, 4096] {
        check(&two_cookie_head(9, 1000, 300), usize::MAX, bytes);
        check(&two_cookie_head(300, 1, 300), usize::MAX, bytes);
    }
}

/// One `Cookie` field, same sizes: in buffer order already.
#[test]
fn single_cookie_field_control() {
    let mut request = b"GET http://lolcatho.st/ HTTP/1.1\r\nHost: lolcatho.st\r\n".to_vec();
    for _ in 0..300 {
        request.extend_from_slice(b"x: p\r\n");
    }
    request.extend_from_slice(b"Cookie: a=b");
    for _ in 0..300 {
        request.extend_from_slice(b"; c=d");
    }
    request.extend_from_slice(b"\r\n\r\n");
    check(&request, IOV_MAX, usize::MAX);
}

/// The disorder exists without cookies: the request-line authority is a slice
/// of the `Host` field, queued before the headers that precede that field.
/// Every write size from one byte up must serialize the same head.
#[test]
fn host_after_other_headers_every_write_size() {
    let request = b"GET / HTTP/1.1\r\nX-First: 1\r\nX-Second: 2\r\nHost: lolcatho.st\r\n\r\n";
    let mut backing = vec![0u8; 16_393];
    let kawa = parsed(&mut backing, request);
    let starts: Vec<u32> = kawa
        .out
        .iter()
        .filter_map(|block| match block {
            OutBlock::Store(kawa::Store::Slice(slice)) => Some(slice.start),
            _ => None,
        })
        .collect();
    assert!(
        !starts.is_sorted(),
        "this case is meant to queue slices out of buffer order: {starts:?}"
    );
    for bytes in 1..=request.len() + 64 {
        check(request, usize::MAX, bytes);
    }
}

/// Two short `Cookie` fields around one header, every write size.
#[test]
fn two_cookie_fields_every_write_size() {
    let request = b"GET / HTTP/1.1\r\nHost: lolcatho.st\r\nCookie: a=b\r\nX-Mid: 1\r\nCookie: c=d; e=f\r\n\r\n";
    for bytes in 1..=request.len() + 64 {
        check(request, usize::MAX, bytes);
    }
}
