//! What the tests of `sozu-proto` and those of this crate share, and the test of a refused bind.

use mio::net::TcpStream;

/// The current value of one proxy-level counter on this test thread,
/// absent counting as 0. `METRICS` is a `thread_local!` shared with every
/// test libtest runs on the same thread, so callers assert a DELTA
/// against a baseline, never an absolute value. Mirrors `proxy_metric`
/// in `crates/proto/src/protocol/mux/stream.rs`.
pub(crate) fn proxy_count(name: &str) -> i64 {
    use sozu_command_lib::proto::command::filtered_metrics::Inner;
    sozu_proto::metrics::METRICS.with(|metrics| {
        metrics
            .borrow_mut()
            .dump_local_proxy_metrics()
            .get(name)
            .and_then(|metric| match metric.inner {
                Some(Inner::Count(value)) => Some(value),
                _ => None,
            })
            .unwrap_or(0)
    })
}

/// A nonblocking loopback stream whose peer reset it: the accepted side
/// sets `SO_LINGER` to zero and closes, which makes the kernel send a
/// RST instead of a FIN.
///
/// Returns once `poll(2)` reports `POLLERR` on the stream, so the RST has
/// been processed and the next syscall is the one that answers
/// `ECONNRESET`. `poll` does not consume the pending socket error, a
/// blocking read would. Bounded: a RST that never arrives fails the test
/// instead of hanging it.
pub(crate) fn reset_stream() -> TcpStream {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("test listener must bind to a loopback port");
    let stream = std::net::TcpStream::connect(
        listener
            .local_addr()
            .expect("test listener must report its local address"),
    )
    .expect("loopback connect must complete");
    let (peer, _) = listener.accept().expect("loopback accept must complete");
    socket2::SockRef::from(&peer)
        .set_linger(Some(std::time::Duration::ZERO))
        .expect("SO_LINGER must accept a zero timeout");
    drop(peer);

    let mut pollfd = libc::pollfd {
        fd: std::os::unix::io::AsRawFd::as_raw_fd(&stream),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid `pollfd` borrowed for the duration of the call.
    let ready = unsafe { libc::poll(&mut pollfd, 1, 5_000) };
    assert_eq!(ready, 1, "the peer's RST must arrive within 5 s");
    assert_ne!(
        pollfd.revents & libc::POLLERR,
        0,
        "premise: the peer must have reset the connection, not closed it"
    );
    stream
        .set_nonblocking(true)
        .expect("mio requires a nonblocking stream");
    TcpStream::from_std(stream)
}

/// A listener that the system forbids says which address and what allows it. Any
/// other refusal keeps the text of the system.
#[test]
fn a_forbidden_listener_names_its_address_and_the_remedy() {
    let address = std::net::SocketAddr::from(([0, 0, 0, 0], 7774));
    let said = super::refused_bind(address, "udp", std::io::ErrorKind::PermissionDenied.into())
        .to_string();
    assert!(
        said.starts_with("could not bind udp 0.0.0.0:7774: "),
        "{said}"
    );
    assert!(said.contains("CAP_NET_BIND_SERVICE"), "{said}");
    let command = "`semanage port -a -t http_port_t -p udp 7774`";
    assert!(said.contains(command), "{said}");

    let said =
        super::refused_bind(address, "udp", std::io::ErrorKind::AddrInUse.into()).to_string();
    assert!(said.starts_with("could not set bind to socket: "), "{said}");
}
