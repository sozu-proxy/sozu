//! What a test needs to have a worker over real sockets.

pub use std::{cell::RefCell, os::fd::IntoRawFd, rc::Rc};

pub use anyhow::Context;
pub use mio::{Poll, net::UnixStream};
pub use slab::Slab;
pub use sozu_command_lib::{
    proto::command::{HttpListenerConfig, HttpsListenerConfig, ServerConfig, TcpListenerConfig},
    scm_socket::{Listeners, ScmSocket},
};
pub use sozu_proto::{
    Protocol, ProxySession, Token,
    backends::BackendMap,
    pool::Pool,
    server::{ListenSession, SessionManager},
};

pub use crate::{
    network::MioNetwork,
    over_mio::{HttpProxy, HttpsProxy, TcpProxy},
    server::{ProxyChannel, Server},
};

use std::{
    collections::VecDeque,
    net::{SocketAddr, UdpSocket},
    sync::{Mutex, PoisonError},
};

use socket2::{Domain, Socket, Type};
use sozu_command_lib::info;

/// Ports handed to lib tests, below Linux's default ephemeral range
/// (32768–60999) so no `127.0.0.1:0` client socket is auto-bound onto one
/// between allocation and use, and above the fixed 10000-based sequence
/// older revisions of this function used. The e2e suite draws from
/// 20000–65000 through its own registry (`crates/testing/e2e/src/port_registry.rs`),
/// which reserves through [`reserve_port`] too.
const TEST_PORT_FIRST: u16 = 12_000;
const TEST_PORT_LAST: u16 = 19_999;

/// Next candidate for [`provide_port`].
static NEXT_TEST_PORT: Mutex<u16> = Mutex::new(TEST_PORT_FIRST);

/// How many reservations [`reserve_port`] holds at once. Each one is a
/// descriptor: the full e2e suite reserves thousands of ports, which would
/// exceed a default soft `RLIMIT_NOFILE` of 1024 if every reservation
/// lived until the process exits. The oldest reservation is dropped to
/// make room, so a test that releases its listener and binds it again
/// only after this process has reserved this many further ports has lost
/// its reservation in between.
const MAX_HELD_RESERVATIONS: usize = 256;

/// The sockets [`reserve_port`] holds, oldest first.
static PORT_RESERVATIONS: Mutex<VecDeque<Socket>> = Mutex::new(VecDeque::new());

/// Reserve `127.0.0.1:port` against the other processes on this machine
/// that also reserve their ports through this function, until this
/// process has reserved 256 more ports. Returns `false`, reserving
/// nothing, when the port is already in use.
///
/// A port counter alone is unique within one test binary only: two
/// binaries running concurrently (several worktrees, parallel CI jobs,
/// pre-push hooks) walked the same sequence, and since `server_bind` and
/// `udp_bind` set `SO_REUSEPORT`, both processes bound the same address
/// without error and the kernel split connections and datagrams between
/// them. A port a test releases on purpose, for instance by deactivating
/// a listener before activating it again, could likewise be taken by
/// another process in between.
///
/// The port is reserved only when an exclusive TCP bind (no
/// `SO_REUSEADDR`, no `SO_REUSEPORT`) and an exclusive UDP bind on it both
/// succeed. The TCP socket is then kept, bound and not listening, with
/// `SO_REUSEADDR` and `SO_REUSEPORT` set so this process's own
/// `server_bind`, `std::net::TcpListener::bind` and their equivalents
/// still succeed on the port. Another process's exclusive TCP bind fails
/// on it, so a process reserving through this function skips it; the
/// reservation never listens, so it accepts no connection and a connect
/// to an otherwise unused reserved port is still refused.
///
/// Those same socket options mean the reservation does not stop a process
/// that binds without reserving first: a `server_bind` (`SO_REUSEPORT`)
/// from a test binary built before this function existed, or a
/// `std::net::TcpListener::bind` (`SO_REUSEADDR`) while nothing listens on
/// the port, still succeeds on it, including between a deactivate and the
/// re-activate of a test's listener. The guarantee holds only between
/// processes that all reserve their ports through this function, and only
/// while the reservation is held (see `MAX_HELD_RESERVATIONS`). The UDP
/// side is only probed, never held: a bound UDP socket sharing the port
/// through `SO_REUSEPORT` would receive a share of the datagrams.
pub fn reserve_port(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let reservation = Socket::new(Domain::IPV4, Type::STREAM, None)
        .expect("could not create a port reservation socket");
    if reservation.bind(&address.into()).is_err() || UdpSocket::bind(address).is_err() {
        return false;
    }
    reservation
        .set_reuse_address(true)
        .and_then(|()| reservation.set_reuse_port(true))
        .expect("could not share the port reservation with this process");
    let mut reservations = PORT_RESERVATIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if reservations.len() == MAX_HELD_RESERVATIONS {
        reservations.pop_front();
    }
    reservations.push_back(reservation);
    true
}

/// Get a localhost port for a test listener, held by [`reserve_port`]:
/// unique across concurrent processes that all allocate their ports
/// through [`reserve_port`], within that function's limits.
pub fn provide_port() -> u16 {
    let mut next_port = NEXT_TEST_PORT
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for _ in TEST_PORT_FIRST..=TEST_PORT_LAST {
        let candidate = *next_port;
        *next_port = if candidate == TEST_PORT_LAST {
            TEST_PORT_FIRST
        } else {
            candidate + 1
        };
        if reserve_port(candidate) {
            return candidate;
        }
    }
    panic!("no free localhost port left in {TEST_PORT_FIRST}..={TEST_PORT_LAST}");
}

/// Everything needed to create a Server
pub struct ServerParts {
    pub event_loop: Poll,
    pub registry: MioNetwork,
    pub sessions: Rc<RefCell<SessionManager>>,
    pub pool: Rc<RefCell<Pool>>,
    pub backends: Rc<RefCell<BackendMap>>,
    pub client_scm_socket: ScmSocket,
    pub server_scm_socket: ScmSocket,
    pub server_config: ServerConfig,
}

/// Setup a standalone server, for testing purposes
pub fn prebuild_server(
    max_buffers: usize,
    buffer_size: usize,
    send_scm: bool,
) -> anyhow::Result<ServerParts> {
    let event_loop = Poll::new().with_context(|| "Failed at creating event loop")?;
    let backends = Rc::new(RefCell::new(BackendMap::new()));
    let server_config = ServerConfig {
        max_connections: max_buffers as u64,
        ..Default::default()
    };

    let pool = Rc::new(RefCell::new(Pool::with_capacity(
        1,
        max_buffers,
        buffer_size,
    )));

    let mut sessions: Slab<Rc<RefCell<dyn ProxySession>>> = Slab::with_capacity(max_buffers);
    {
        let entry = sessions.vacant_entry();
        info!("taking token {:?} for channel", entry.key());
        entry.insert(Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::Channel,
        })));
    }
    {
        let entry = sessions.vacant_entry();
        info!("taking token {:?} for timer", entry.key());
        entry.insert(Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::Timer,
        })));
    }
    {
        let entry = sessions.vacant_entry();
        info!("taking token {:?} for metrics", entry.key());
        entry.insert(Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::Metrics,
        })));
    }
    // Test fixture: both limiters disabled (max_connections_per_ip
    // = 0, max_connections_per_subnet = 0) and the subnet prefixes
    // at their no-op widths.
    let sessions = SessionManager::new(sessions, max_buffers, 0, 0, 0, 32, 128);

    let registry = MioNetwork::of(&event_loop).with_context(|| "Failed at creating a registry")?;

    let (scm_server, scm_client) =
        UnixStream::pair().with_context(|| "Failed at creating scm unix stream")?;
    let client_scm_socket = ScmSocket::new(scm_client.into_raw_fd())
        .with_context(|| "Failed at creating the scm client socket")?;
    let server_scm_socket = ScmSocket::new(scm_server.into_raw_fd())
        .with_context(|| "Failed at creating the scm server socket")?;
    if send_scm {
        client_scm_socket
            .send_listeners(&Listeners::default())
            .with_context(|| "Failed at sending empty listeners")?;
    }

    Ok(ServerParts {
        event_loop,
        registry,
        sessions,
        pool,
        backends,
        client_scm_socket,
        server_scm_socket,
        server_config,
    })
}
