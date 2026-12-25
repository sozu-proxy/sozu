use std::{
    collections::{HashMap, HashSet},
    io::{self, ErrorKind},
    net::{SocketAddr, TcpListener},
    os::fd::{IntoRawFd, RawFd},
    sync::{Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::scm_socket::Listeners;
use sozu_lib::testing::reserve_port;

use crate::mock::EVENT_BUDGET;

// Keep test allocations in a high user-space range. Every port handed out is
// first held by `sozu_lib::testing::reserve_port` while the process reserves
// its next 255 ports. That keeps it away from the kernel's automatic TCP port
// selection and from other test processes that also reserve through
// `reserve_port`, even while the test has released its own listener (a
// deactivate before a re-activate). It does not stop a process that binds
// without reserving; see `reserve_port`.
const PORT_SEARCH_START: u16 = 20_000;
const PORT_SEARCH_END: u16 = 65_000;

/// Process-wide port allocator backing every e2e test.
///
/// Leak window: a test that panics between [`PortRegistry::reserve_listener_port`]
/// and the matching [`PortRegistry::take_listener`] (called via
/// [`bind_std_listener`] / [`bind_tokio_listener`]) leaves its
/// `pending_listener` open until the process exits. The 45 000-port
/// search range absorbs this for the typical e2e budget; converting
/// `provide_port` into a `Drop`-guarded reservation handle is tracked
/// for a follow-up that touches every call site at once.
struct PortRegistry {
    next_port: u16,
    issued_ports: HashSet<u16>,
    pending_listeners: HashMap<SocketAddr, TcpListener>,
}

impl PortRegistry {
    fn new() -> Self {
        Self {
            next_port: PORT_SEARCH_START,
            issued_ports: HashSet::new(),
            pending_listeners: HashMap::new(),
        }
    }

    fn reserve_listener_port(&mut self) -> u16 {
        let search_span = usize::from(PORT_SEARCH_END - PORT_SEARCH_START) + 1;

        for _ in 0..search_span {
            let candidate = self.next_port;
            self.advance_cursor();

            if self.issued_ports.contains(&candidate) {
                continue;
            }

            if !reserve_port(candidate) {
                continue;
            }
            let address = SocketAddr::from(([127, 0, 0, 1], candidate));
            let listener = match TcpListener::bind(address) {
                Ok(listener) => listener,
                Err(_) => continue,
            };

            self.pending_listeners.insert(address, listener);
            return candidate;
        }

        panic!(
            "could not allocate a free localhost port in range {PORT_SEARCH_START}..={PORT_SEARCH_END}"
        );
    }

    fn issue_unbound_port(&mut self) -> u16 {
        let search_span = usize::from(PORT_SEARCH_END - PORT_SEARCH_START) + 1;

        for _ in 0..search_span {
            let candidate = self.next_port;
            self.advance_cursor();

            if self.issued_ports.contains(&candidate) {
                continue;
            }

            if !reserve_port(candidate) {
                continue;
            }
            self.issued_ports.insert(candidate);
            return candidate;
        }

        panic!(
            "could not allocate a free localhost port in range {PORT_SEARCH_START}..={PORT_SEARCH_END}"
        );
    }

    fn take_listener(&mut self, address: SocketAddr) -> Option<TcpListener> {
        self.pending_listeners.remove(&address)
    }

    fn advance_cursor(&mut self) {
        self.next_port = if self.next_port >= PORT_SEARCH_END {
            PORT_SEARCH_START
        } else {
            self.next_port + 1
        };
    }
}

fn registry() -> &'static Mutex<PortRegistry> {
    static PORT_REGISTRY: OnceLock<Mutex<PortRegistry>> = OnceLock::new();

    PORT_REGISTRY.get_or_init(|| Mutex::new(PortRegistry::new()))
}

pub(crate) fn provide_port() -> u16 {
    registry()
        .lock()
        .expect("port registry lock poisoned")
        .reserve_listener_port()
}

pub(crate) fn provide_unbound_port() -> u16 {
    registry()
        .lock()
        .expect("port registry lock poisoned")
        .issue_unbound_port()
}

pub(crate) fn take_reserved_listener(address: SocketAddr) -> Option<TcpListener> {
    registry()
        .lock()
        .expect("port registry lock poisoned")
        .take_listener(address)
}

/// Bind a port that a mock may have just released, for example a backend that
/// a test stops and starts again.
///
/// Closing a socket does not always free its port at once. All the tests share
/// one process, and a program that one of them spawns (`h2spec`, `curl`) starts
/// with a copy of every descriptor of that process, sockets included, until its
/// `exec` closes them. The port stays in use for that long, a few milliseconds
/// on a loaded machine, so this waits for it.
pub(crate) fn bind_released_port<T>(bind: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let deadline = Instant::now() + EVENT_BUDGET;
    loop {
        match bind() {
            Err(error) if error.kind() == ErrorKind::AddrInUse && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            result => return result,
        }
    }
}

pub(crate) fn bind_std_listener(address: SocketAddr, context: &str) -> TcpListener {
    take_reserved_listener(address).unwrap_or_else(|| {
        bind_released_port(|| TcpListener::bind(address))
            .unwrap_or_else(|error| panic!("{context}: could not bind {address}: {error}"))
    })
}

pub(crate) fn bind_tokio_listener(address: SocketAddr, context: &str) -> tokio::net::TcpListener {
    if let Some(listener) = take_reserved_listener(address) {
        listener.set_nonblocking(true).unwrap_or_else(|error| {
            panic!("{context}: could not set nonblocking {address}: {error}")
        });
        tokio::net::TcpListener::from_std(listener).unwrap_or_else(|error| {
            panic!("{context}: could not adopt reserved listener {address}: {error}")
        })
    } else {
        let std_listener = bind_released_port(|| TcpListener::bind(address))
            .unwrap_or_else(|error| panic!("{context}: could not bind {address}: {error}"));
        std_listener.set_nonblocking(true).unwrap_or_else(|error| {
            panic!("{context}: could not set nonblocking {address}: {error}")
        });
        tokio::net::TcpListener::from_std(std_listener).unwrap_or_else(|error| {
            panic!("{context}: could not create tokio listener {address}: {error}")
        })
    }
}

pub(crate) fn attach_reserved_http_listener(listeners: &mut Listeners, address: SocketAddr) {
    listeners.http.push((
        address.into(),
        into_listener_fd(address, "http listener reservation"),
    ));
}

pub(crate) fn attach_reserved_https_listener(listeners: &mut Listeners, address: SocketAddr) {
    listeners.tls.push((
        address.into(),
        into_listener_fd(address, "https listener reservation"),
    ));
}

pub(crate) fn attach_reserved_tcp_listener(listeners: &mut Listeners, address: SocketAddr) {
    listeners.tcp.push((
        address.into(),
        into_listener_fd(address, "tcp listener reservation"),
    ));
}

fn into_listener_fd(address: SocketAddr, context: &str) -> RawFd {
    let listener = bind_std_listener(address, context);
    listener
        .set_nonblocking(true)
        .unwrap_or_else(|error| panic!("{context}: could not set nonblocking {address}: {error}"));
    listener.into_raw_fd()
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    use super::*;

    /// A second descriptor of the listener stands for the copy that a spawned
    /// program holds until its `exec`.
    #[test]
    fn a_port_still_held_by_a_copy_of_its_listener_is_bound_once_free() {
        let address = SocketAddr::from(([127, 0, 0, 1], provide_port()));
        let listener = bind_std_listener(address, "first listener");
        let copy = listener.try_clone().expect("could not copy the listener");
        drop(listener);
        assert_eq!(
            TcpListener::bind(address)
                .map_err(|error| error.kind())
                .err(),
            Some(ErrorKind::AddrInUse),
            "the copy alone must hold the port"
        );

        let exec = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(copy);
        });
        let again = bind_std_listener(address, "second listener");
        assert_eq!(again.local_addr().expect("no local address"), address);
        exec.join()
            .expect("the thread that holds the copy panicked");
    }

    #[test]
    fn a_udp_port_still_held_by_a_copy_of_its_socket_is_bound_once_free() {
        let address = SocketAddr::from(([127, 0, 0, 1], provide_unbound_port()));
        let socket = UdpSocket::bind(address).expect("could not bind the first socket");
        let copy = socket.try_clone().expect("could not copy the socket");
        drop(socket);
        assert_eq!(
            UdpSocket::bind(address).map_err(|error| error.kind()).err(),
            Some(ErrorKind::AddrInUse),
            "the copy alone must hold the port"
        );

        let exec = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(copy);
        });
        let again = bind_released_port(|| UdpSocket::bind(address))
            .expect("the port must be bound once the copy is closed");
        assert_eq!(again.local_addr().expect("no local address"), address);
        exec.join()
            .expect("the thread that holds the copy panicked");
    }

    #[test]
    fn a_port_that_is_never_released_is_still_an_error() {
        let address = SocketAddr::from(([127, 0, 0, 1], provide_port()));
        let listener = bind_std_listener(address, "first listener");

        let error =
            bind_released_port(|| TcpListener::bind(address)).expect_err("the port is in use");
        assert_eq!(error.kind(), ErrorKind::AddrInUse);
        drop(listener);
    }
}
