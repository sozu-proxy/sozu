//! Datagrams on any runtime. `moonpool-core` 0.9 has streams only, so each runtime gives
//! these beside its providers.

use std::net::SocketAddr;

/// The largest payload of a datagram over IPv4.
const LARGEST: usize = 65_507;

/// Where a peer opens its sockets.
pub trait Udp {
    type Socket: Datagrams;

    /// # Panics
    ///
    /// When somebody has `address`.
    fn open(&self, address: SocketAddr) -> Self::Socket;
}

/// A socket of a peer, which hears everybody.
pub trait Datagrams {
    /// # Panics
    ///
    /// When the socket takes no more.
    fn send(&self, payload: &[u8], to: SocketAddr);

    /// The next datagram that is there, and who sent it.
    fn take(&self, buffer: &mut [u8]) -> Option<(usize, SocketAddr)>;

    /// The same, once there is one.
    fn wait(&self, buffer: &mut [u8]) -> impl Future<Output = (usize, SocketAddr)>;

    /// The next datagram that is there, whole.
    fn hear(&self) -> Option<Heard> {
        let mut payload = vec![0; LARGEST];
        let (size, from) = self.take(&mut payload)?;
        payload.truncate(size);
        Some(Heard { payload, from })
    }

    /// The same, once there is one.
    async fn hear_the_next(&self) -> Heard {
        let mut payload = vec![0; LARGEST];
        let (size, from) = self.wait(&mut payload).await;
        payload.truncate(size);
        Heard { payload, from }
    }
}

/// A datagram that came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heard {
    pub payload: Vec<u8>,
    pub from: SocketAddr,
}
