//! The socket of the kernel that the statsd lines leave on.
//!
//! What a line says, and which packet it leaves in, is decided in
//! `crates/lib/src/metrics/`, over any [`StatsdSocket`].

use std::{
    io::{self, IoSlice, Write},
    net::SocketAddr,
};
#[cfg(target_os = "linux")]
use std::{
    mem::MaybeUninit,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
};

use mio::net::UdpSocket;
use sozu_command::config::MetricDetailLevel;

use crate::metrics::{METRICS, MetricError, StatsdSocket};

/// Send the metrics of this thread to the statsd collector at `metrics_host`, under the
/// name `origin`.
pub fn setup<O: Into<String>>(
    metrics_host: &SocketAddr,
    origin: O,
    use_tagged_metrics: bool,
    prefix: Option<String>,
    detail: MetricDetailLevel,
) -> Result<(), MetricError> {
    let metrics_socket = udp_bind()?;

    debug!(
        "setting up metrics: local address = {:?}",
        metrics_socket.local_addr()
    );

    METRICS.with(|metrics| {
        if let Some(p) = prefix {
            (*metrics.borrow_mut()).set_up_prefix(p);
        }
        (*metrics.borrow_mut())
            .set_up_remote(MetricSocket::connect_to(metrics_socket, *metrics_host));
        (*metrics.borrow_mut()).set_up_origin(origin.into());
        (*metrics.borrow_mut()).set_up_tagged_metrics(use_tagged_metrics);
        (*metrics.borrow_mut()).set_up_detail(detail);
    });
    Ok(())
}

pub struct MetricSocket {
    pub addr: SocketAddr,
    pub socket: UdpSocket,
}

impl MetricSocket {
    /// `socket`, connected to the collector at `addr`: `sendmmsg(2)` names no address.
    pub(crate) fn connect_to(socket: UdpSocket, addr: SocketAddr) -> MetricSocket {
        socket.connect(addr).unwrap();
        MetricSocket { addr, socket }
    }
}

impl Write for MetricSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.send_to(buf, self.addr)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl StatsdSocket for MetricSocket {
    #[cfg(target_os = "linux")]
    fn send_packets(&mut self, packets: &[IoSlice<'_>]) -> io::Result<usize> {
        send_packets(self.socket.as_fd(), packets)
    }

    #[cfg(not(target_os = "linux"))]
    fn send_packets(&mut self, packets: &[IoSlice<'_>]) -> io::Result<usize> {
        for (sent, packet) in packets.iter().enumerate() {
            match self.write(packet) {
                Ok(_) => {}
                // The caller hears of the error when it sends the rest.
                Err(_) if sent > 0 => return Ok(sent),
                Err(e) => return Err(e),
            }
        }
        Ok(packets.len())
    }
}

/// One `sendmmsg(2)` on `socket`, which is connected: how many of `packets` left, counted
/// from the first.
#[cfg(target_os = "linux")]
pub(crate) fn send_packets(socket: BorrowedFd<'_>, packets: &[IoSlice<'_>]) -> io::Result<usize> {
    let mut messages: Vec<libc::mmsghdr> = packets.iter().map(message_for).collect();
    let count = libc::c_uint::try_from(messages.len()).unwrap_or(libc::c_uint::MAX);
    // SAFETY: the pointer and the count come from one live vector. Each of its headers
    // points to one slice of `packets`, which is borrowed until this returns. The kernel
    // writes `msg_len` in place and returns the number of messages sent, or -1.
    let sent = unsafe { libc::sendmmsg(socket.as_raw_fd(), messages.as_mut_ptr(), count, 0) };
    if sent < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(sent as usize)
    }
}

/// The `sendmmsg(2)` header of one packet: a payload, and neither an address nor control
/// data.
#[cfg(target_os = "linux")]
fn message_for(packet: &IoSlice<'_>) -> libc::mmsghdr {
    // Musl's `msghdr` has private padding fields, so struct literal syntax cannot write it.
    // SAFETY: `mmsghdr` is a C POD of pointers, lengths and flags, for which zero is the
    // valid null or empty representation, so zero-init satisfies `assume_init`'s invariant.
    let mut message: libc::mmsghdr = unsafe { MaybeUninit::zeroed().assume_init() };
    // `IoSlice` has the layout of `iovec` on Unix: its documentation guarantees it.
    message.msg_hdr.msg_iov = std::ptr::from_ref(packet).cast::<libc::iovec>().cast_mut();
    message.msg_hdr.msg_iovlen = 1;
    message
}

pub fn udp_bind() -> Result<UdpSocket, MetricError> {
    let address = "0.0.0.0:0";

    let udp_address =
        address
            .parse::<SocketAddr>()
            .map_err(|parse_error| MetricError::WrongUdpAddress {
                address: address.to_owned(),
                error: parse_error.to_string(),
            })?;

    UdpSocket::bind(udp_address).map_err(|parse_error| MetricError::UdpBind {
        address: udp_address.to_string(),
        error: parse_error.to_string(),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{net::UdpSocket as StdUdpSocket, time::Duration};

    use super::*;

    /// The kernel stops at the first packet it refuses, here one that is longer than a
    /// datagram can be: those before it left, and the next call is told why.
    ///
    /// TO SEE THIS RED: in `send_packets`, answer `packets.len()` when the call succeeds.
    /// The packets behind the one that was refused are then lost.
    #[test]
    fn a_refused_packet_stops_the_ones_behind_it() {
        let collector = StdUdpSocket::bind("127.0.0.1:0").expect("bind a collector");
        collector
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a read timeout");
        let address = collector.local_addr().expect("local_addr");
        let mut socket = MetricSocket::connect_to(udp_bind().expect("bind a socket"), address);

        let too_long = vec![b'x'; 70_000];
        let packets = [&b"one"[..], b"two", &too_long, b"four"].map(IoSlice::new);
        let sent = socket
            .send_packets(&packets)
            .expect("the first packets leave");
        assert_eq!(sent, 2);
        let refused = socket
            .send_packets(&packets[sent..])
            .map_err(|e| e.raw_os_error());
        assert_eq!(refused, Err(Some(libc::EMSGSIZE)));
        assert_eq!(socket.send_packets(&packets[3..]).ok(), Some(1));

        let mut datagram = [0; 16];
        for packet in ["one", "two", "four"] {
            let length = collector.recv(&mut datagram).expect("a datagram");
            assert_eq!(&datagram[..length], packet.as_bytes());
        }
    }
}
