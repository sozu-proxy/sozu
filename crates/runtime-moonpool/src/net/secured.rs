//! The TLS of a client over a connection held in memory.

use std::{
    io::{self, IoSlice},
    net::{Shutdown, SocketAddr},
};

use rustls::ProtocolVersion;
use sozu_proto::{
    socket::{FrontRustls, SocketResult, TransportProtocol},
    transport::{HttpsStream, Transport},
};

use super::SimStream;

/// What carries the TLS of a client to the session of a proxy. [`FrontRustls`] is a
/// [`Transport`] only over a socket of the kernel, which its log lines name. This one runs
/// the same code, and logs nothing.
#[derive(Debug)]
pub struct Secured(FrontRustls<SimStream>);

impl HttpsStream for SimStream {
    type Secured = Secured;
}

impl From<FrontRustls<SimStream>> for Secured {
    /// # Panics
    ///
    /// When the session leaves the handshake while `rustls` still holds the end of it, which
    /// would then wait for the next thing that the proxy says.
    fn from(front: FrontRustls<SimStream>) -> Self {
        let is_written = !front.holds_records();
        assert!(
            is_written,
            "a session leaves its handshake before it wrote the end of it"
        );
        Secured(front)
    }
}

impl AsRef<FrontRustls<SimStream>> for Secured {
    fn as_ref(&self) -> &FrontRustls<SimStream> {
        &self.0
    }
}

impl AsMut<FrontRustls<SimStream>> for Secured {
    fn as_mut(&mut self) -> &mut FrontRustls<SimStream> {
        &mut self.0
    }
}

impl Transport for Secured {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        let (size, result, _) = self.0.read_plaintext(buf);
        (size, result)
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result, _) = self.0.write_plaintext(buf);
        (size, result)
    }

    fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
        let (size, result, _) = self.0.write_plaintext_vectored(bufs);
        (size, result)
    }

    fn socket_write_then_close(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result, _) = self.0.write_plaintext_then_close(buf);
        (size, result)
    }

    fn socket_wants_write(&self) -> bool {
        self.0.holds_records()
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.0.bytes_sent)
    }

    fn forget_empty_socket(&mut self) {
        self.0.recv_memory.forget_empty_socket();
    }

    fn discard_pending(&mut self) {
        self.0.peer_reset = true;
    }

    fn socket_close(&mut self) {
        self.0.session.send_close_notify();
    }

    fn protocol(&self) -> TransportProtocol {
        match self.0.session.protocol_version() {
            Some(ProtocolVersion::TLSv1_2) => TransportProtocol::Tls1_2,
            _ => TransportProtocol::Tls1_3,
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.0.configured_peer
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.0.stream.local_addr()
    }

    fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.stream.raw_read(buf)
    }

    fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.stream.raw_write(buf)
    }

    fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.stream.peek(buf)
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.stream.shutdown(how)
    }

    fn connect_outcome(&self) -> io::Result<bool> {
        self.0.stream.connect_outcome()
    }

    fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.0.stream.set_nodelay(nodelay)
    }
}
