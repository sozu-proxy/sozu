//! The socket of the kernel that the statsd lines leave on.
//!
//! What a line says, and which packet it leaves in, is decided in
//! `crates/proto/src/metrics/`, over any [`StatsdSocket`].

use std::{
    io::{self, IoSlice, Write},
    net::{Ipv6Addr, SocketAddr},
};
#[cfg(target_os = "linux")]
use std::{
    mem::MaybeUninit,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
};

use mio::net::UdpSocket;
use sozu_command_lib::{config::MetricDetailLevel, debug, warn};
use sozu_proto::metrics::{METRICS, MetricError, StatsdSocket};

/// Send the metrics of this thread to the statsd collector at `metrics_host`, under the
/// name `origin`.
///
/// A collector that cannot be reached yet is no error: see [`MetricSocket`].
pub fn setup<O: Into<String>>(
    metrics_host: &SocketAddr,
    origin: O,
    use_tagged_metrics: bool,
    prefix: Option<String>,
    detail: MetricDetailLevel,
) -> Result<(), MetricError> {
    let metrics_socket = MetricSocket::connect_to(bind_towards(metrics_host)?, *metrics_host);

    debug!(
        "setting up metrics: local address = {:?}",
        metrics_socket.socket.local_addr()
    );

    METRICS.with(|metrics| {
        if let Some(p) = prefix {
            (*metrics.borrow_mut()).set_up_prefix(p);
        }
        (*metrics.borrow_mut()).set_up_remote(metrics_socket);
        (*metrics.borrow_mut()).set_up_origin(origin.into());
        (*metrics.borrow_mut()).set_up_tagged_metrics(use_tagged_metrics);
        (*metrics.borrow_mut()).set_up_detail(detail);
    });
    Ok(())
}

/// The socket of the kernel, connected to the collector at `addr`.
///
/// Sōzu serves its clients whether or not somebody takes its metrics. When no route leads to
/// the collector, because the network of the machine is not up yet or lost its gateway, the
/// socket is connected later, once a route does.
pub struct MetricSocket {
    pub addr: SocketAddr,
    pub socket: UdpSocket,
    /// No route led to the collector so far: the socket is still to connect.
    pub(crate) out_of_reach: bool,
}

impl MetricSocket {
    /// `socket`, connected to the collector at `addr`, now or as soon as a route leads there.
    pub fn connect_to(socket: UdpSocket, addr: SocketAddr) -> MetricSocket {
        let mut metric_socket = MetricSocket {
            addr,
            socket,
            out_of_reach: true,
        };
        if let Err(error) = metric_socket.reach() {
            warn!(
                "the metrics wait until the statsd collector {} can be reached: {}",
                addr, error
            );
        }
        metric_socket
    }

    /// Connect the socket, unless it is: a packet names no address when it leaves.
    fn reach(&mut self) -> io::Result<()> {
        if self.out_of_reach {
            self.socket.connect(self.addr)?;
            self.out_of_reach = false;
        }
        Ok(())
    }
}

impl Write for MetricSocket {
    /// One datagram. It names no address: some systems refuse one on a connected socket.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.reach()?;
        self.socket.send(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl StatsdSocket for MetricSocket {
    #[cfg(target_os = "linux")]
    fn send_packets(&mut self, packets: &[IoSlice<'_>]) -> io::Result<usize> {
        self.reach()?;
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

/// A socket that can be connected to `collector`: one of IPv4 cannot go to an address of
/// IPv6.
fn bind_towards(collector: &SocketAddr) -> Result<UdpSocket, MetricError> {
    if collector.is_ipv4() {
        return udp_bind();
    }
    let address = SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0));
    UdpSocket::bind(address).map_err(|error| MetricError::UdpBind {
        address: address.to_string(),
        error: error.to_string(),
    })
}

/// A socket for a collector on IPv4.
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

    fn collector(address: &str) -> io::Result<StdUdpSocket> {
        let collector = StdUdpSocket::bind(address)?;
        collector.set_read_timeout(Some(Duration::from_secs(5)))?;
        Ok(collector)
    }

    /// The network of a machine can come up after its proxy, and a monitoring network can be
    /// down when a worker is replaced. Neither keeps Sōzu from serving, and the metrics leave
    /// once the collector can be reached.
    ///
    /// An address of the other family stands for a collector without a route: the kernel
    /// refuses to connect the socket to it, on any machine.
    ///
    /// TO SEE THIS RED: in `MetricSocket::connect_to`, unwrap the connection, or in
    /// `MetricSocket::send_packets`, remove the call to `reach`.
    #[test]
    fn a_collector_out_of_reach_gets_the_lines_later() {
        let collector = collector("127.0.0.1:0").expect("bind a collector");
        let out_of_reach = SocketAddr::from((Ipv6Addr::LOCALHOST, 8125));
        let mut socket = MetricSocket::connect_to(udp_bind().expect("bind a socket"), out_of_reach);
        let packets = [IoSlice::new(b"one")];
        for _ in 0..2 {
            let refused = socket.send_packets(&packets).map_err(|e| e.raw_os_error());
            assert_eq!(refused, Err(Some(libc::EAFNOSUPPORT)));
        }

        socket.addr = collector.local_addr().expect("local_addr");
        assert_eq!(socket.send_packets(&packets).ok(), Some(1));
        assert_eq!(socket.write(b"two").ok(), Some(3));
        for expected in [b"one", b"two"] {
            let mut datagram = [0; 16];
            let length = collector.recv(&mut datagram).expect("a datagram");
            assert_eq!(&datagram[..length], expected);
        }
    }

    /// The machines of the CI have IPv6. Many containers do not, and then the error of
    /// `setup`, which keeps Sōzu from starting, names what could not be opened.
    ///
    /// TO SEE THIS RED: in `setup`, open the socket with `udp_bind`, for any collector.
    #[test]
    fn a_collector_on_ipv6_gets_the_lines() {
        let collector = collector("[::1]:0");
        let address = match &collector {
            Ok(collector) => collector.local_addr().expect("local_addr"),
            Err(_) => SocketAddr::from((Ipv6Addr::LOCALHOST, 8125)),
        };
        let opened = setup(&address, "WRK-00", false, None, MetricDetailLevel::Process);
        let Ok(collector) = collector else {
            let error = opened.expect_err("no socket on IPv6 opens").to_string();
            assert!(error.contains("[::]:0"), "{error}");
            return;
        };
        opened.expect("the statsd socket opens");
        METRICS.with(|metrics| {
            let mut metrics = metrics.borrow_mut();
            metrics.count_add("on_ipv6", 1);
            metrics.send_and_flush_last();
        });

        let mut datagram = [0; 1024];
        let length = collector.recv(&mut datagram).expect("a datagram");
        let lines = String::from_utf8_lossy(&datagram[..length]);
        assert_eq!(lines, "sozu.WRK-00.on_ipv6:1|c");
    }

    /// The kernel stops at the first packet it refuses, here one that is longer than a
    /// datagram can be: those before it left, and the next call is told why.
    ///
    /// TO SEE THIS RED: in `send_packets`, answer `packets.len()` when the call succeeds.
    /// The packets behind the one that was refused are then lost.
    #[test]
    fn a_refused_packet_stops_the_ones_behind_it() {
        let collector = collector("127.0.0.1:0").expect("bind a collector");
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
