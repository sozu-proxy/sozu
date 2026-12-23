//! Which peers a listener accepts a PROXY protocol header from.
//!
//! A PROXY protocol header is not authenticated: the peer that sends one
//! chooses the client address the access log, `X-Forwarded-For`, `Forwarded`,
//! the per-address limits and the backend are given. The PROXY protocol
//! specification leaves the control to the receiver: "The receiver SHOULD
//! ensure proper access filtering so that only trusted proxies are allowed
//! to use this protocol".
//!
//! [`ProxySourceGate`] is that filter, held by each TCP, HTTP and HTTPS
//! listener and asked once per accepted connection, before a session, a
//! buffer or a timer exists for it. It is built from the listener's
//! `proxy_protocol_trusted_sources` (`sozu_command::trusted_sources`). An
//! empty list admits every peer, which is what a listener did before the key
//! existed.

use std::{cell::Cell, net::SocketAddr};

use mio::net::TcpStream;
use sozu_command::{logging::ansi_palette, trusted_sources::TrustedSources};

use crate::metrics::names;

/// Module-level prefix of the log lines of this module: the refusal is the
/// expect role declining a peer, so it carries the `PROXY-EXPECT` tag.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!(
            "{open}PROXY-EXPECT{reset}\t >>>",
            open = open,
            reset = reset
        )
    }};
}

/// The accept-time filter of one listener.
#[derive(Debug, Default)]
pub struct ProxySourceGate {
    sources: TrustedSources,
    /// Whether a refusal was logged at `warn` since this gate was built. The
    /// peer chooses how often it is refused, so only the first refusal is
    /// worth a line an operator reads; the counter carries the rest. A
    /// listener patch builds a new gate, which warns once again.
    warned: Cell<bool>,
}

impl ProxySourceGate {
    /// The gate of a listener whose `proxy_protocol_trusted_sources` parsed
    /// to `sources`.
    pub fn new(sources: TrustedSources) -> Self {
        ProxySourceGate {
            sources,
            warned: Cell::new(false),
        }
    }

    /// The list this gate enforces.
    pub fn sources(&self) -> &TrustedSources {
        &self.sources
    }

    /// Whether the listener keeps a connection it accepted from `peer`.
    pub fn admits(&self, peer: &SocketAddr) -> bool {
        self.sources.trusts(peer.ip())
    }

    /// Close `socket`, accepted on `listener` from a `peer` that
    /// [`Self::admits`] refused, and account for it: one
    /// `proxy_protocol.untrusted_source`, and one log line, at `warn` for
    /// the first refusal of this gate and at `debug` afterwards.
    ///
    /// The socket is dropped as it is. Nothing was read from it, so a peer
    /// that already sent bytes gets a reset and one that did not gets an
    /// orderly close; neither learns more than that the port is open.
    pub fn refuse(&self, socket: TcpStream, peer: &SocketAddr, listener: &SocketAddr) {
        debug_assert!(
            !self.admits(peer),
            "only a peer the gate does not admit may be refused"
        );
        debug_assert!(
            !self.sources.is_empty(),
            "a gate with no list admits every peer, so it refuses none"
        );
        incr!(names::proxy_protocol::UNTRUSTED_SOURCE);
        if self.warned.replace(true) {
            debug!(
                "{} listener {} closed a connection from {}: not in proxy_protocol_trusted_sources",
                log_module_context!(),
                listener,
                peer
            );
        } else {
            warn!(
                "{} listener {} closed a connection from {}: the address is not in its \
                 proxy_protocol_trusted_sources. Further refusals on this listener are counted \
                 in proxy_protocol.untrusted_source and logged at debug level",
                log_module_context!(),
                listener,
                peer
            );
        }
        drop(socket);
    }
}

/// What the accept tests of the three listener kinds share: each of
/// `HttpProxy::accept`, `HttpsProxy::accept` and `TcpProxy::accept` carries
/// its own copy of the loop, so each is driven through the same scenario.
#[cfg(test)]
pub(crate) mod testing {
    use std::{
        io::{ErrorKind, Read, Write},
        net::{Ipv4Addr, SocketAddr, TcpStream as StdTcpStream},
        time::Duration,
    };

    use mio::net::TcpStream;
    use socket2::{Domain, Socket, Type};

    use crate::{AcceptError, metrics::names};

    /// The one address the listener under test must list:
    /// [`assert_only_listed_peers_are_accepted`] connects from it and from
    /// two other loopback addresses.
    pub(crate) const LISTED_PEER: &str = "127.0.0.2";

    /// The current process-local `proxy_protocol.untrusted_source` counter,
    /// an absent key read as 0. The metrics are thread-local, so tests do
    /// not see each other's increments.
    pub(crate) fn untrusted_source_count() -> i64 {
        use sozu_command::proto::command::filtered_metrics::Inner;
        crate::metrics::METRICS.with(|metrics| {
            metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(names::proxy_protocol::UNTRUSTED_SOURCE)
                .and_then(|fm| fm.inner.as_ref())
                .and_then(|inner| match inner {
                    Inner::Count(v) => Some(*v),
                    _ => None,
                })
                .unwrap_or(0)
        })
    }

    /// A blocking client connected to `listener` from the loopback address
    /// `source`. Every `127.0.0.0/8` address is local on Linux, which is how
    /// one host plays several peers.
    pub(crate) fn connect_from(source: Ipv4Addr, listener: SocketAddr) -> StdTcpStream {
        let socket =
            Socket::new(Domain::IPV4, Type::STREAM, None).expect("create the client socket");
        socket
            .bind(&SocketAddr::from((source, 0)).into())
            .expect("bind the client to its loopback source address");
        socket
            .connect(&listener.into())
            .expect("connect the client to the listener");
        socket.into()
    }

    /// Whether the peer closed `client`: an end of stream or a reset, within
    /// ten seconds.
    pub(crate) fn is_closed_by_peer(client: &mut StdTcpStream) -> bool {
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set a read timeout");
        let mut byte = [0u8; 1];
        match client.read(&mut byte) {
            Ok(0) => true,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => true,
            _ => false,
        }
    }

    /// Drive `accept`, the accept path of a live listener bound at
    /// `listener` whose `proxy_protocol_trusted_sources` is exactly
    /// [`LISTED_PEER`], through three queued connections: one from an
    /// unlisted peer, one from the listed peer, one more from an unlisted
    /// peer.
    ///
    /// The listed one must come out of the first call, although it is
    /// second in the backlog; the two others must be closed, counted, and
    /// never handed over; and the drain must still end on `WouldBlock`, or
    /// an edge-triggered listener would stop accepting.
    pub(crate) fn assert_only_listed_peers_are_accepted(
        listener: SocketAddr,
        mut accept: impl FnMut() -> Result<(TcpStream, SocketAddr), AcceptError>,
    ) {
        assert!(
            matches!(accept(), Err(AcceptError::WouldBlock)),
            "precondition: nothing is queued on a freshly bound listener"
        );
        let refused_before = untrusted_source_count();

        // A blocking `connect` returns once the handshake is complete, so
        // the backlog holds the three connections in this order.
        let mut unlisted_first = connect_from(Ipv4Addr::new(127, 0, 0, 1), listener);
        let mut listed = connect_from(
            LISTED_PEER.parse().expect("LISTED_PEER is an IPv4 address"),
            listener,
        );
        let mut unlisted_last = connect_from(Ipv4Addr::new(127, 0, 0, 3), listener);

        let (mut accepted, peer) =
            accept().expect("the connection of the listed peer must be accepted");
        assert_eq!(
            peer,
            listed.local_addr().expect("the client has an address"),
            "the connection handed over must be the listed peer's, not one queued before it"
        );
        assert!(
            matches!(accept(), Err(AcceptError::WouldBlock)),
            "the unlisted connection queued last must be closed, and the drain must end on WouldBlock"
        );
        assert_eq!(
            untrusted_source_count() - refused_before,
            2,
            "each refused connection counts once in proxy_protocol.untrusted_source"
        );
        assert!(
            is_closed_by_peer(&mut unlisted_first),
            "the unlisted connection queued first must be closed"
        );
        assert!(
            is_closed_by_peer(&mut unlisted_last),
            "the unlisted connection queued last must be closed"
        );

        // The listed peer's connection is the live one.
        accepted
            .write_all(b"k")
            .expect("the accepted socket must be writable");
        listed
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set a read timeout");
        let mut byte = [0u8; 1];
        listed
            .read_exact(&mut byte)
            .expect("the listed peer must read what the listener side wrote");
        assert_eq!(&byte, b"k");
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener as StdTcpListener;

    use super::{
        testing::{connect_from, is_closed_by_peer, untrusted_source_count},
        *,
    };

    fn gate(entries: &[&str]) -> ProxySourceGate {
        ProxySourceGate::new(TrustedSources::parse(entries).expect("the test list must parse"))
    }

    fn peer(address: &str) -> SocketAddr {
        address.parse().expect("a test address must parse")
    }

    /// A gate with no list admits every peer; a gate with one admits the
    /// peers inside its networks, whatever their port, and no other. An
    /// IPv4 peer reported by a dual-stack socket as `::ffff:a.b.c.d` is the
    /// IPv4 peer it is.
    #[test]
    fn a_gate_admits_the_listed_peers_and_everyone_when_it_has_no_list() {
        let open = ProxySourceGate::default();
        assert!(open.sources().is_empty());
        for address in ["192.0.2.7:1", "203.0.113.9:65535", "[2001:db8::1]:443"] {
            assert!(open.admits(&peer(address)), "{address}");
        }

        let listed = gate(&["192.0.2.7", "10.0.0.0/8", "fd00::/8"]);
        for address in [
            "192.0.2.7:1",
            "192.0.2.7:65535",
            "10.255.0.1:4000",
            "[fd12::1]:4000",
            "[::ffff:10.1.2.3]:4000",
        ] {
            assert!(listed.admits(&peer(address)), "{address} is listed");
        }
        for address in [
            "192.0.2.8:1",
            "11.0.0.1:4000",
            "127.0.0.1:4000",
            "[fe80::1]:4000",
            "[::1]:4000",
            "[::ffff:192.0.2.8]:4000",
        ] {
            assert!(!listed.admits(&peer(address)), "{address} is not listed");
        }
    }

    /// A refused connection is closed and counted once, each time.
    ///
    /// TO SEE THIS RED: drop the `incr!` of `ProxySourceGate::refuse` (the
    /// counter stays where it was), or `mem::forget` the socket instead of
    /// dropping it (the client read times out instead of seeing the close).
    #[test]
    fn a_refused_connection_is_closed_and_counted() {
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
        let address = listener.local_addr().expect("the listener has an address");
        let listed = gate(&["192.0.2.7"]);

        let before = untrusted_source_count();
        for refusal in 1..=3 {
            let mut client = connect_from([127, 0, 0, 1].into(), address);
            let (accepted, peer) = listener.accept().expect("accept the connection");
            assert!(
                !listed.admits(&peer),
                "precondition: a loopback peer is not in the list"
            );
            accepted
                .set_nonblocking(true)
                .expect("mio sockets are non-blocking");
            listed.refuse(TcpStream::from_std(accepted), &peer, &address);
            assert_eq!(
                untrusted_source_count() - before,
                refusal,
                "each refusal must count exactly once"
            );
            assert!(
                is_closed_by_peer(&mut client),
                "a refused connection must be closed"
            );
        }
    }
}
