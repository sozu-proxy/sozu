//! Socket statistics

use std::{os::fd::AsRawFd, time::Duration};

use internal::{OPT_LEVEL, OPT_NAME, TcpInfo};

/// Point-in-time snapshot of kernel TCP bookkeeping for a socket. Populated
/// from a single `getsockopt(TCP_INFO)` syscall so callers that want both
/// the smoothed RTT and the FSM state don't pay for two trips into the
/// kernel. Field set is deliberately narrow — extend with more `tcp_info`
/// members if the log prefix grows.
#[derive(Clone, Debug)]
pub struct TcpSnapshot {
    pub rtt: Duration,
    pub state: &'static str,
}

/// Round trip time for a TCP socket. Kept for existing metric callers;
/// log-prefix callers should prefer [`socket_snapshot`] which returns the
/// RTT **and** the TCP FSM state from a single syscall.
pub fn socket_rtt<A: AsRawFd>(socket: &A) -> Option<Duration> {
    socket_info(socket.as_raw_fd()).map(|info| Duration::from_micros(info.rtt() as u64))
}

/// Smoothed RTT + human-readable TCP state (`"ESTABLISHED"`, `"SYN_SENT"`,
/// `"CLOSE_WAIT"`, …) pulled from a single `getsockopt(TCP_INFO)` call.
/// Returns `None` when the kernel refuses the call — e.g. the socket has
/// been closed, or the FSM is in a state where `TCP_INFO` is not usable.
/// Safe on dying/refused sockets: the inner syscall's `status != 0`
/// branch is the only failure mode and it degrades to `None`.
pub fn socket_snapshot<A: AsRawFd>(socket: &A) -> Option<TcpSnapshot> {
    socket_info(socket.as_raw_fd()).map(|info| TcpSnapshot {
        rtt: Duration::from_micros(info.rtt() as u64),
        state: info.state(),
    })
}

#[cfg(unix)]
pub fn socket_info(fd: libc::c_int) -> Option<TcpInfo> {
    // SAFETY: `TcpInfo` is a C POD whose every byte pattern is a legal
    // representation; zero-init satisfies `assume_init`'s invariant
    // (and `std::mem::zeroed` is the canonical idiom for that).
    let mut tcp_info: TcpInfo = unsafe { std::mem::zeroed() };
    let struct_len = std::mem::size_of::<TcpInfo>() as libc::socklen_t;
    let mut len = struct_len;
    // SAFETY: `tcp_info` and `len` are fully initialised above; libc
    // reads only `len` bytes through the pointer and writes back the
    // resulting length. We check the return value (`status != 0`) to
    // distinguish success from validation failure.
    let status = unsafe {
        libc::getsockopt(
            fd,
            OPT_LEVEL,
            OPT_NAME,
            &mut tcp_info as *mut _ as *mut _,
            &mut len,
        )
    };
    if status != 0 {
        None
    } else {
        // The kernel writes back the number of bytes it populated. It must
        // never claim to have written more than the buffer we handed it —
        // that would mean it overran `tcp_info`, an out-of-bounds write we
        // could not have detected by the return code alone.
        debug_assert!(
            len <= struct_len,
            "getsockopt(TCP_INFO) wrote back len {len} > struct size {struct_len} (buffer overrun)"
        );
        Some(tcp_info)
    }
}
#[cfg(not(unix))]
pub fn socketinfo(fd: libc::c_int) -> Option<TcpInfo> {
    None
}

#[cfg(unix)]
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
mod internal {
    #[cfg(target_os = "linux")]
    pub const OPT_LEVEL: libc::c_int = libc::SOL_TCP;

    #[cfg(any(
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    pub const OPT_LEVEL: libc::c_int = libc::IPPROTO_TCP;

    pub const OPT_NAME: libc::c_int = libc::TCP_INFO;

    #[derive(Clone, Debug)]
    #[repr(C)]
    pub struct TcpInfo {
        // State
        tcpi_state: u8,
        tcpi_ca_state: u8,
        tcpi_retransmits: u8,
        tcpi_probes: u8,
        tcpi_backoff: u8,
        tcpi_options: u8,
        tcpi_snd_rcv_wscale: u8, // 4bits|4bits

        tcpi_rto: u32,
        tcpi_ato: u32,
        tcpi_snd_mss: u32,
        tcpi_rcv_mss: u32,

        tcpi_unacked: u32,
        tcpi_sacked: u32,
        tcpi_lost: u32,
        tcpi_retrans: u32,
        tcpi_fackets: u32,

        // Times
        tcpi_last_data_sent: u32,
        tcpi_last_ack_sent: u32, // Not remembered
        tcpi_last_data_recv: u32,
        tcpi_last_ack_recv: u32,

        // Metrics
        tcpi_pmtu: u32,
        tcpi_rcv_ssthresh: u32,
        tcpi_rtt: u32,
        tcpi_rttvar: u32,
        tcpi_snd_ssthresh: u32,
        tcpi_snd_cwnd: u32,
        tcpi_advmss: u32,
        tcpi_reordering: u32,
    }
    impl TcpInfo {
        pub fn rtt(&self) -> u32 {
            self.tcpi_rtt
        }

        /// Human-readable Linux TCP FSM state. Values follow
        /// `include/net/tcp_states.h` (`TCP_ESTABLISHED = 1`,
        /// `TCP_SYN_SENT = 2`, …). Anything unexpected falls back to
        /// `"UNKNOWN"` rather than panicking — the log prefix is a
        /// best-effort diagnostic and must not add failure modes.
        pub fn state(&self) -> &'static str {
            match self.tcpi_state {
                1 => "ESTABLISHED",
                2 => "SYN_SENT",
                3 => "SYN_RECV",
                4 => "FIN_WAIT1",
                5 => "FIN_WAIT2",
                6 => "TIME_WAIT",
                7 => "CLOSE",
                8 => "CLOSE_WAIT",
                9 => "LAST_ACK",
                10 => "LISTEN",
                11 => "CLOSING",
                12 => "NEW_SYN_RECV",
                _ => "UNKNOWN",
            }
        }
    }
}

#[cfg(unix)]
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod internal {
    pub const OPT_LEVEL: libc::c_int = libc::IPPROTO_TCP;
    pub const OPT_NAME: libc::c_int = 0x106;

    #[derive(Clone, Debug)]
    #[repr(C)]
    pub struct TcpInfo {
        tcpi_state: u8,
        tcpi_snd_wscale: u8,
        tcpi_rcv_wscale: u8,
        __pad1: u8,
        tcpi_options: u32,
        tcpi_flags: u32,
        tcpi_rto: u32,
        tcpi_maxseg: u32,
        tcpi_snd_ssthresh: u32,
        tcpi_snd_cwnd: u32,
        tcpi_snd_wnd: u32,
        tcpi_snd_sbbytes: u32,
        tcpi_rcv_wnd: u32,
        tcpi_rttcur: u32,
        tcpi_srtt: u32,
        tcpi_rttvar: u32,
        tcpi_tfo: u32,
        tcpi_txpackets: u64,
        tcpi_txbytes: u64,
        tcpi_txretransmitbytes: u64,
        tcpi_rxpackets: u64,
        tcpi_rxbytes: u64,
        tcpi_rxoutoforderbytes: u64,
        tcpi_txretransmitpackets: u64,
    }
    impl TcpInfo {
        pub fn rtt(&self) -> u32 {
            // tcpi_srtt is in milliseconds not microseconds
            self.tcpi_srtt * 1000
        }

        /// Human-readable Darwin TCP FSM state. Values follow
        /// `netinet/tcp_fsm.h` (`TCPS_CLOSED = 0`, `TCPS_LISTEN = 1`,
        /// `TCPS_SYN_SENT = 2`, …). Differs from Linux numbering —
        /// macOS counts from 0, Linux from 1.
        pub fn state(&self) -> &'static str {
            match self.tcpi_state {
                0 => "CLOSED",
                1 => "LISTEN",
                2 => "SYN_SENT",
                3 => "SYN_RECEIVED",
                4 => "ESTABLISHED",
                5 => "CLOSE_WAIT",
                6 => "FIN_WAIT_1",
                7 => "CLOSING",
                8 => "LAST_ACK",
                9 => "FIN_WAIT_2",
                10 => "TIME_WAIT",
                _ => "UNKNOWN",
            }
        }
    }
}

#[cfg(not(unix))]
#[derive(Clone, Debug)]
struct TcpInfo {}

#[test]
#[serial_test::serial]
fn test_rtt() {
    let sock = std::net::TcpStream::connect("google.com:80").unwrap();
    let fd = sock.as_raw_fd();
    let info = socket_info(fd);
    assert!(info.is_some());
    println!("{info:#?}");
    println!(
        "rtt: {}",
        sozu_command_lib::logging::LogDuration(socket_rtt(&sock))
    );
}
