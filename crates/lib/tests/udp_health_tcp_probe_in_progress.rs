//! `UdpHealthChecker` must keep in-progress TCP probes in flight when
//! `Transport::connect_outcome` returns `Ok(false)`.
//!
//! `Transport::connect_outcome` has a three-state contract: `Ok(true)` when
//! connected, `Ok(false)` while the non-blocking connect is still in progress
//! on an early/spurious readiness event, and `Err(_)` when it failed. Unlike
//! the HTTP/TLS health checkers (`crates/proto/src/health_check.rs`,
//! `crates/proto/src/health_check/tls.rs`) and its own sibling `ProbeSocket::Udp`
//! arm, `UdpHealthChecker::progress` collapsed `Ok(false)` into failure,
//! deregistering the socket and counting a false failure against `fall`.
//!
//! TO SEE THIS RED: replace the `match stream.connect_outcome()` in
//! `UdpHealthChecker::progress` (`crates/proto/src/udp/health.rs`) with
//! `matches!(stream.connect_outcome(), Ok(true))`.

use std::{
    cell::RefCell,
    collections::HashMap,
    io::{self, ErrorKind, IoSlice},
    net::{Shutdown, SocketAddr},
    rc::Rc,
    time::{Duration, Instant},
};

use sozu_command_lib::proto::command::{UdpHealthConfig, UdpHealthMode};
use sozu_lib::{
    Interest, Token,
    backends::{Backend, BackendMap},
    socket::{SocketResult, TransportProtocol},
    transport::{Network, Transport},
    udp::{UdpHealthChecker, UdpHealthSettings, UdpProbeNetwork},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    InProgress,
    Connected,
    Refused,
}

#[derive(Default, Debug)]
struct FakeNetState {
    outcomes: HashMap<SocketAddr, Outcome>,
    tokens: HashMap<SocketAddr, Token>,
    active: Vec<SocketAddr>,
    deregistered: Vec<SocketAddr>,
}

#[derive(Debug)]
struct FakeStream {
    addr: SocketAddr,
    state: Rc<RefCell<FakeNetState>>,
}

impl Transport for FakeStream {
    fn socket_read(&mut self, _buf: &mut [u8]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }
    fn socket_write(&mut self, _buf: &[u8]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }
    fn socket_write_vectored(&mut self, _buf: &[IoSlice<'_>]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }
    fn protocol(&self) -> TransportProtocol {
        TransportProtocol::Tcp
    }
    fn peer_addr(&self) -> Option<SocketAddr> {
        Some(self.addr)
    }
    fn local_addr(&self) -> Option<SocketAddr> {
        None
    }
    fn raw_read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }
    fn raw_write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }
    fn peek(&self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }
    fn shutdown(&self, _how: Shutdown) -> io::Result<()> {
        Ok(())
    }
    fn connect_outcome(&self) -> io::Result<bool> {
        match self.state.borrow().outcomes[&self.addr] {
            Outcome::InProgress => Ok(false),
            Outcome::Connected => Ok(true),
            Outcome::Refused => Err(ErrorKind::ConnectionRefused.into()),
        }
    }
    fn set_nodelay(&self, _nodelay: bool) -> io::Result<()> {
        Ok(())
    }
}

struct FakeNet {
    state: Rc<RefCell<FakeNetState>>,
}

impl Network for FakeNet {
    type Stream = FakeStream;
    type Listener = std::convert::Infallible;

    fn dial(&self, address: SocketAddr, _unix_path: Option<&str>) -> io::Result<FakeStream> {
        self.state.borrow_mut().active.push(address);
        Ok(FakeStream {
            addr: address,
            state: Rc::clone(&self.state),
        })
    }

    fn register(
        &self,
        stream: &mut FakeStream,
        token: Token,
        _interest: Interest,
    ) -> io::Result<()> {
        self.state.borrow_mut().tokens.insert(stream.addr, token);
        Ok(())
    }

    fn deregister(&self, stream: &mut FakeStream) -> io::Result<()> {
        let mut st = self.state.borrow_mut();
        st.deregistered.push(stream.addr);
        st.active.retain(|a| *a != stream.addr);
        Ok(())
    }
}

impl UdpProbeNetwork for FakeNet {
    type Datagram = ();

    fn connect_datagram(&self, _address: SocketAddr) -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }
    fn register_datagram(&self, _socket: &mut (), _token: Token) -> io::Result<()> {
        Ok(())
    }
    fn deregister_datagram(&self, _socket: &mut ()) -> io::Result<()> {
        Ok(())
    }
    fn send(&self, _socket: &(), _payload: &[u8]) -> io::Result<usize> {
        Err(ErrorKind::Unsupported.into())
    }
    fn recv(&self, _socket: &(), _buffer: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }
}

fn is_healthy(backends: &Rc<RefCell<BackendMap>>, cluster: &str, id: &str) -> bool {
    backends.borrow().backends[cluster]
        .backends()
        .iter()
        .find(|b| b.borrow().backend_id == id)
        .expect("backend must exist")
        .borrow()
        .health
        .is_healthy()
}

#[test]
fn in_progress_tcp_connect_stays_in_flight_until_resolved_or_timed_out() {
    let cluster = "dns";
    let addr_1: SocketAddr = ([127, 0, 0, 1], 5351).into();
    let addr_2: SocketAddr = ([127, 0, 0, 1], 5352).into();

    let backends = Rc::new(RefCell::new(BackendMap::new()));
    backends
        .borrow_mut()
        .add_backend(cluster, Backend::new("b1", addr_1, None, None, None));
    backends
        .borrow_mut()
        .add_backend(cluster, Backend::new("b2", addr_2, None, None, None));
    backends.borrow_mut().set_udp_health_prober(cluster, true);

    // Mark b1 initially DOWN so a subsequent Ok(true) must actively recover it (rise=1).
    backends.borrow().backends[cluster].backends()[0]
        .borrow_mut()
        .health
        .record_failure(1);
    assert!(!is_healthy(&backends, cluster, "b1"));
    assert!(is_healthy(&backends, cluster, "b2"));

    let net = FakeNet {
        state: Rc::new(RefCell::new(FakeNetState::default())),
    };
    net.state
        .borrow_mut()
        .outcomes
        .insert(addr_1, Outcome::InProgress);
    net.state
        .borrow_mut()
        .outcomes
        .insert(addr_2, Outcome::Refused);

    let mut checker = UdpHealthChecker::<FakeNet>::new();
    let settings = UdpHealthSettings::from_proto(&UdpHealthConfig {
        mode: Some(UdpHealthMode::TcpProbe as i32),
        rise: Some(1),
        fall: Some(1),
        probe_interval_seconds: Some(10),
        probe_timeout_seconds: Some(2),
        ..Default::default()
    });
    checker.set_cluster(cluster, Some(settings), &net);

    let start = Instant::now();
    checker.poll(&backends, &net, start);
    assert_eq!(net.state.borrow().active, vec![addr_1, addr_2]);

    // First readiness turn: b1 is still connecting (Ok(false)), while b2 is refused (Err).
    // b1 must stay in flight (not deregistered), and the loop must continue to process b2.
    let tok_1 = net.state.borrow().tokens[&addr_1];
    let tok_2 = net.state.borrow().tokens[&addr_2];
    checker.ready(tok_1);
    checker.ready(tok_2);
    checker.poll(&backends, &net, start + Duration::from_secs(1));

    assert_eq!(
        net.state.borrow().active,
        vec![addr_1],
        "b1 must remain in flight on Ok(false) while b2 completes"
    );
    assert_eq!(net.state.borrow().deregistered, vec![addr_2]);
    assert!(
        !is_healthy(&backends, cluster, "b2"),
        "b2 refused connect must record failure"
    );

    // Second readiness turn: b1 finishes connecting (Ok(true)) within timeout and recovers UP.
    net.state
        .borrow_mut()
        .outcomes
        .insert(addr_1, Outcome::Connected);
    checker.ready(tok_1);
    checker.poll(&backends, &net, start + Duration::from_millis(1500));

    assert!(net.state.borrow().active.is_empty());
    assert_eq!(net.state.borrow().deregistered, vec![addr_2, addr_1]);
    assert!(
        is_healthy(&backends, cluster, "b1"),
        "b1 must recover UP once its in-flight connect finishes with Ok(true)"
    );

    // Next cycle: a probe that stays Ok(false) past timeout must still fail on timeout.
    net.state
        .borrow_mut()
        .outcomes
        .insert(addr_1, Outcome::InProgress);
    let cycle_2 = start + Duration::from_secs(12);
    checker.poll(&backends, &net, cycle_2);
    let tok_1_c2 = net.state.borrow().tokens[&addr_1];
    checker.ready(tok_1_c2);
    checker.poll(&backends, &net, cycle_2 + Duration::from_secs(1));
    assert!(
        is_healthy(&backends, cluster, "b1"),
        "early Ok(false) must not mark healthy b1 DOWN before timeout"
    );
    checker.poll(&backends, &net, cycle_2 + Duration::from_secs(3));
    assert!(
        !is_healthy(&backends, cluster, "b1"),
        "connect that remains Ok(false) past timeout must fail"
    );
    assert!(
        net.state.borrow().active.is_empty(),
        "a probe that timed out must be deregistered"
    );
}
