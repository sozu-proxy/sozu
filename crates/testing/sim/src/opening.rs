//! What a client sends before its own bytes: the header of the PROXY protocol, and the
//! ClientHello of TLS. Both are written by hand from their specifications, so that a
//! harness can also write a wrong one.

use std::net::{IpAddr, SocketAddr};

/// A length on `width` bytes, then what it counts.
pub fn sized(width: usize, body: Vec<u8>) -> Vec<u8> {
    let length = body.len().to_be_bytes();
    [&length[length.len() - width..], &body].concat()
}

/// The proxy in front speaks for itself, and the addresses say nothing.
pub const LOCAL: u8 = 0;
/// The proxy in front speaks for the client of the header.
pub const PROXY: u8 = 1;

/// A header of the PROXY protocol, version 2 (section 2.2 of its specification).
///
/// # Panics
///
/// When the two addresses are not of one family.
pub fn proxy_header(
    command: u8,
    source: SocketAddr,
    destination: SocketAddr,
    additions: &[u8],
) -> Vec<u8> {
    let (family, addresses) = match (source.ip(), destination.ip()) {
        (IpAddr::V4(source), IpAddr::V4(destination)) => {
            (0x11, [source.octets(), destination.octets()].concat())
        }
        (IpAddr::V6(source), IpAddr::V6(destination)) => {
            (0x21, [source.octets(), destination.octets()].concat())
        }
        _ => unreachable!("a client and its listener have addresses of one family"),
    };
    let ports = [
        source.port().to_be_bytes(),
        destination.port().to_be_bytes(),
    ]
    .concat();
    let body = [&addresses, &ports, additions].concat();
    let start = [&b"\r\n\r\n\0\r\nQUIT\n"[..], &[0x20 | command, family]].concat();
    [start, sized(2, body)].concat()
}

/// A TLS ClientHello that asks for `host`, in one record (RFC 8446, sections 4.1.2
/// and 5.1). It has too little for a server to answer it.
pub fn client_hello(host: &str) -> Vec<u8> {
    let name = [vec![0], sized(2, host.into())].concat();
    let server_name = [vec![0, 0], sized(2, sized(2, name))].concat();
    let body = [
        vec![3, 3],
        vec![7; 32],
        vec![0],
        sized(2, vec![0x13, 0x01]),
        sized(1, vec![0]),
        sized(2, server_name),
    ];
    let handshake = [vec![1], sized(3, body.concat())].concat();
    [vec![22, 3, 1], sized(2, handshake)].concat()
}
