//! PROXY-v2 send state.
//!
//! Synthesises a PROXY-v2 header (`HeaderV2`) describing the original
//! client and emits it on a freshly opened backend connection before the
//! TCP/TLS payload begins. Used when the configured backend expects PROXY-v2
//! metadata and there is no received header to relay.

use std::{cell::RefCell, io::ErrorKind, net::SocketAddr, rc::Rc};

use rusty_ulid::Ulid;
use sozu_command::logging::ansi_palette;

use crate::metrics::names;
use crate::{
    BackendConnectionStatus, Protocol, Readiness, SessionMetrics, SessionResult, Token,
    pool::Checkout,
    protocol::{
        pipe::{Pipe, WebSocketContext},
        proxy_protocol::header::{Command, HeaderV2, ProxyProtocolHeader, announced_destination},
    },
    sozu_command::ready::Ready,
    tcp::TcpListener,
    transport::Transport,
};

/// Module-level prefix used on every log line emitted from this module when
/// no per-session state is in scope. Produces a bold bright-white
/// `PROXY-SEND` label (uniform across every protocol) when the logger is in
/// colored mode.
#[allow(unused_macros)]
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}PROXY-SEND{reset}\t >>>", open = open, reset = reset)
    }};
}

/// Per-session prefix for log lines emitted with a [`SendProxyProtocol`] in
/// scope. Renders the canonical `\tPROXY-SEND\tSession(...)\t >>>` envelope.
/// The send-side state has no `request_id`-keyed [`LogContext`] yet; the
/// bracket carries the front/back tokens instead.
macro_rules! log_context {
    ($self:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        format!(
            "{open}PROXY-SEND{reset}\t{grey}Session{reset}({gray}frontend{reset}={white}{frontend}{reset}, {gray}backend{reset}={white}{backend}{reset}, {gray}front_readiness{reset}={white}{front_readiness}{reset}, {gray}back_readiness{reset}={white}{back_readiness}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            frontend = $self.frontend_token.0,
            backend = $self.backend_token.map(|t| t.0.to_string()).unwrap_or_else(|| "<none>".to_string()),
            front_readiness = $self.frontend_readiness,
            back_readiness = $self.backend_readiness,
        )
    }};
}

/// `S` is the connection of a TCP session, the same on both sides. See
/// [`Transport`].
pub struct SendProxyProtocol<S: Transport> {
    cursor_header: usize,
    pub backend_readiness: Readiness,
    pub backend_token: Option<Token>,
    pub backend: Option<S>,
    pub frontend_readiness: Readiness,
    pub frontend_token: Token,
    pub frontend: S,
    pub header: Option<Vec<u8>>,
    pub request_id: Ulid,
    /// The client that the header announces and that the access log names: see
    /// [`Self::with_addresses`].
    client: Option<SocketAddr>,
    /// The address that this client connected to: see [`Self::with_addresses`].
    contacted: Option<SocketAddr>,
    /// The `public_address` of the listener, which the header names as its
    /// destination instead of `contacted` ([`announced_destination`]).
    public_address: Option<SocketAddr>,
}

impl<S: Transport> SendProxyProtocol<S> {
    /// Instantiate a new SendProxyProtocol SessionState with:
    /// - frontend_interest: HUP | ERROR
    /// - frontend_event: EMPTY
    /// - backend_interest: HUP | ERROR
    /// - backend_event: EMPTY
    pub fn new(frontend: S, frontend_token: Token, request_id: Ulid, backend: Option<S>) -> Self {
        SendProxyProtocol {
            header: None,
            frontend,
            request_id,
            backend,
            frontend_token,
            backend_token: None,
            frontend_readiness: Readiness {
                interest: Ready::HUP | Ready::ERROR,
                event: Ready::EMPTY,
            },
            backend_readiness: Readiness {
                interest: Ready::HUP | Ready::ERROR,
                event: Ready::EMPTY,
            },
            cursor_header: 0,
            client: None,
            contacted: None,
            public_address: None,
        }
    }

    /// This state, announcing `client`, which connected to `contacted`.
    ///
    /// The two ends of the frontend connection stand for the addresses that are left out.
    /// They are not always the right ones: behind a proxy that sends its own PROXY header,
    /// they are this proxy and Sōzu. And a connection that was reset has no peer any more.
    pub fn with_addresses(
        mut self,
        client: Option<SocketAddr>,
        contacted: Option<SocketAddr>,
    ) -> Self {
        self.client = client;
        self.contacted = contacted;
        self
    }

    /// This state, announcing `public_address` as the address the client
    /// connected to.
    pub fn with_public_address(mut self, public_address: Option<SocketAddr>) -> Self {
        self.public_address = public_address;
        self
    }

    // The header is send immediately at once upon the connection is establish
    // and prepended before any data.
    pub fn back_writable(&mut self, metrics: &mut SessionMetrics) -> SessionResult {
        debug!(
            "{} trying to write proxy protocol header",
            log_context!(self)
        );

        // Generate the proxy protocol header if not already exist.
        if self.header.is_none()
            && let Some(contacted) = self.contacted.or_else(|| self.frontend.local_addr())
        {
            let Some(client) = self.client() else {
                return SessionResult::Close;
            };
            let destination = announced_destination(client, self.public_address, contacted);
            let v2 = HeaderV2::new(Command::Proxy, client, destination);
            let declared_len = v2.len();
            let serialized = ProxyProtocolHeader::V2(v2).into_bytes();
            // Send postcondition: the byte vector we will stream out is
            // exactly the length the header model declared. The cursor
            // logic below relies on `header.len()` being this serialized
            // size to detect completion.
            debug_assert_eq!(
                serialized.len(),
                declared_len,
                "serialized send header length must match HeaderV2::len()"
            );
            debug_assert!(
                serialized.len() >= 16,
                "a v2 send header is at least its 16-byte fixed prefix"
            );
            self.header = Some(serialized);
        };

        if let Some(ref mut socket) = self.backend
            && let Some(ref mut header) = self.header
        {
            loop {
                // The cursor never overruns the serialized header: it only
                // advances by reported write sizes and stops at `len()`.
                debug_assert!(
                    self.cursor_header <= header.len(),
                    "send cursor must stay within the serialized header"
                );
                let remaining = header.len() - self.cursor_header;
                match socket.raw_write(&header[self.cursor_header..]) {
                    Ok(sz) => {
                        debug_assert!(
                            sz <= remaining,
                            "raw_write cannot send more than the unsent header tail"
                        );
                        let cursor_before = self.cursor_header;
                        self.cursor_header += sz;
                        // Strictly monotonic: the cursor tracks exactly the
                        // bytes emitted and never passes the header length.
                        debug_assert_eq!(
                            self.cursor_header,
                            cursor_before + sz,
                            "send cursor advances by exactly the bytes written"
                        );
                        debug_assert!(
                            self.cursor_header <= header.len(),
                            "send cursor must not pass the header length"
                        );
                        count!(names::backend::BACK_BYTES_OUT, sz as i64);
                        metrics.backend_bout += sz;

                        if self.cursor_header == header.len() {
                            debug!("{} proxy protocol sent, upgrading", log_context!(self));
                            return SessionResult::Upgrade;
                        }
                    }
                    Err(e) => match e.kind() {
                        ErrorKind::WouldBlock => {
                            self.backend_readiness.event.remove(Ready::WRITABLE);
                            return SessionResult::Continue;
                        }
                        e => {
                            incr!(names::proxy_protocol::ERRORS);
                            debug!("{} write error: {:?}", log_context!(self), e);
                            return SessionResult::Close;
                        }
                    },
                }
            }
        }

        error!(
            "{} started send proxy protocol with no header or backend socket",
            log_context!(self)
        );
        SessionResult::Close
    }

    /// The client that this state announces.
    pub fn client(&self) -> Option<SocketAddr> {
        self.client.or_else(|| self.frontend.peer_addr())
    }

    pub fn back_socket(&self) -> Option<&S> {
        self.backend.as_ref()
    }

    pub fn back_socket_mut(&mut self) -> Option<&mut S> {
        self.backend.as_mut()
    }

    pub fn set_back_socket(&mut self, socket: S) {
        self.backend = Some(socket);
    }

    pub fn back_token(&self) -> Option<Token> {
        self.backend_token
    }

    pub fn set_back_token(&mut self, token: Token) {
        self.backend_token = Some(token);
    }

    pub fn set_back_connected(&mut self, status: BackendConnectionStatus) {
        if status == BackendConnectionStatus::Connected {
            self.backend_readiness.interest.insert(Ready::WRITABLE);
        }
    }

    pub fn into_pipe(
        mut self,
        front_buf: Checkout,
        back_buf: Checkout,
        listener: Rc<RefCell<TcpListener>>,
    ) -> Pipe<S, TcpListener, S> {
        let backend_socket = self.backend.take().unwrap();
        let addr = self.client();

        let mut pipe = Pipe::new(
            back_buf,
            None,
            Some(backend_socket),
            None,
            None,
            None,
            None,
            front_buf,
            self.frontend_token,
            self.frontend,
            listener,
            Protocol::TCP,
            self.request_id,
            self.request_id,
            addr,
            WebSocketContext::Tcp,
        );

        pipe.frontend_readiness = self.frontend_readiness;
        pipe.backend_readiness = self.backend_readiness;

        pipe.frontend_readiness.interest.insert(Ready::READABLE);
        pipe.backend_readiness.interest.insert(Ready::READABLE);

        if let Some(back_token) = self.backend_token {
            pipe.set_back_token(back_token);
        }

        pipe
    }
}

#[cfg(test)]
mod send_test {
    use std::{
        io::Read,
        net::{SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream},
        os::unix::io::{FromRawFd, IntoRawFd},
        sync::{Arc, Barrier},
        thread::{self, JoinHandle},
    };

    use mio::net::{TcpListener, TcpStream};
    use rusty_ulid::Ulid;

    use super::{
        super::parser::parse_v2_header, BackendConnectionStatus, Command, ErrorKind, HeaderV2,
        SendProxyProtocol, SessionMetrics, SessionResult, Token,
    };
    use crate::transport::MemoryTransport;

    /// No socket is needed to announce a client: the addresses come from the
    /// connection, and the header goes out once, whole, however little room each
    /// write finds.
    #[test]
    fn a_connection_held_in_memory_is_announced_in_small_writes() {
        setup_test_logger!();
        let client: SocketAddr = "192.0.2.1:4321".parse().expect("an address");
        let listener: SocketAddr = "198.51.100.7:443".parse().expect("an address");
        let mut send_pp = SendProxyProtocol::new(
            MemoryTransport {
                peer: Some(client),
                local: Some(listener),
                ..Default::default()
            },
            Token(0),
            Ulid::generate(),
            Some(MemoryTransport::default()),
        );
        send_pp.set_back_connected(BackendConnectionStatus::Connected);

        let header = HeaderV2::new(Command::Proxy, client, listener).into_bytes();
        let mut metrics = SessionMetrics::new(None);
        let mut writes = 0;
        loop {
            send_pp.back_socket_mut().expect("a backend").room = 3;
            let result = send_pp.back_writable(&mut metrics);
            writes += 1;
            if result == SessionResult::Upgrade {
                break;
            }
            assert_eq!(result, SessionResult::Continue);
            assert!(writes <= header.len(), "the header never ends");
        }
        assert_eq!(writes, header.len().div_ceil(3));
        assert_eq!(send_pp.back_socket().expect("a backend").sent, header);
    }

    /// The header a session between `client` and `local` sends to its backend
    /// when its listener has `public_address`.
    fn header_sent(client: &str, local: &str, public_address: Option<&str>) -> HeaderV2 {
        let parse = |address: &str| -> SocketAddr { address.parse().expect("an address") };
        let mut send_pp = SendProxyProtocol::new(
            MemoryTransport {
                peer: Some(parse(client)),
                local: Some(parse(local)),
                ..Default::default()
            },
            Token(0),
            Ulid::generate(),
            Some(MemoryTransport {
                room: 1024,
                ..Default::default()
            }),
        )
        .with_public_address(public_address.map(parse));
        send_pp.set_back_connected(BackendConnectionStatus::Connected);
        assert_eq!(
            send_pp.back_writable(&mut SessionMetrics::new(None)),
            SessionResult::Upgrade
        );
        let sent = &send_pp.back_socket().expect("a backend").sent;
        let (rest, header) = parse_v2_header(sent).expect("a whole header");
        assert!(rest.is_empty(), "nothing follows the header");
        header
    }

    /// TO SEE THIS RED: pass `local_addr` to `HeaderV2::new` in
    /// `SendProxyProtocol::back_writable`.
    #[test]
    fn a_public_address_is_the_destination_of_the_header() {
        let header = header_sent("192.0.2.1:4321", "10.0.0.7:8443", Some("203.0.113.10:443"));
        assert_eq!(header.command, Command::Proxy);
        assert_eq!(
            header.addr.source(),
            Some("192.0.2.1:4321".parse().unwrap()),
            "the source stays the client"
        );
        assert_eq!(
            header.addr.destination(),
            Some("203.0.113.10:443".parse().unwrap())
        );
    }

    #[test]
    fn a_public_address_of_the_other_family_does_not_cost_the_client_address() {
        let header = header_sent("192.0.2.1:4321", "10.0.0.7:8443", Some("[2001:db8::a]:443"));
        assert_eq!(
            header.addr.source(),
            Some("192.0.2.1:4321".parse().unwrap())
        );
        assert_eq!(
            header.addr.destination(),
            Some("10.0.0.7:8443".parse().unwrap())
        );
    }

    /// A session knows its client from `accept(2)`, or from the PROXY header that another
    /// proxy sent. Its socket names this other proxy, or nobody once the client reset.
    ///
    /// To SEE THIS RED: return `self.frontend.peer_addr()` from
    /// `SendProxyProtocol::client`.
    #[test]
    fn the_client_that_the_session_knows_is_announced_whatever_its_socket_says() {
        let parse = |address: &str| -> SocketAddr { address.parse().expect("an address") };
        let client = parse("[2001:db8::7]:51234");
        let contacted = parse("[2001:db8::a]:443");
        for ends in [None, Some(["192.0.2.1:4321", "10.0.0.7:8443"])] {
            let [peer, local] = ends.map_or([None; 2], |ends| ends.map(parse).map(Some));
            let mut send_pp = SendProxyProtocol::new(
                MemoryTransport {
                    peer,
                    local,
                    ..Default::default()
                },
                Token(0),
                Ulid::generate(),
                Some(MemoryTransport {
                    room: 1024,
                    ..Default::default()
                }),
            )
            .with_addresses(Some(client), Some(contacted));
            assert_eq!(send_pp.client(), Some(client));
            assert_eq!(
                send_pp.back_writable(&mut SessionMetrics::new(None)),
                SessionResult::Upgrade
            );
            assert_eq!(
                send_pp.back_socket().expect("a backend").sent,
                HeaderV2::new(Command::Proxy, client, contacted).into_bytes()
            );
        }
    }

    #[test]
    fn it_should_send_a_proxy_protocol_header_to_the_upstream_backend() {
        setup_test_logger!();
        let addr_client = SocketAddr::from(([127, 0, 0, 1], crate::testing::provide_port()));
        let addr_backend = SocketAddr::from(([127, 0, 0, 1], crate::testing::provide_port()));
        let barrier = Arc::new(Barrier::new(3));
        let end_barrier = Arc::new(Barrier::new(2));

        start_client(addr_client, barrier.clone(), end_barrier.clone());
        let backend = start_backend(addr_backend, barrier.clone(), end_barrier);
        start_middleware(addr_client, addr_backend, barrier);

        backend
            .join()
            .expect("Couldn't join on the associated backend");
    }

    // Get connection from the session and connect to the backend
    // When connections are establish we send the proxy protocol header
    fn start_middleware(addr_client: SocketAddr, addr_backend: SocketAddr, barrier: Arc<Barrier>) {
        let listener = TcpListener::bind(addr_client).expect("could not accept session connection");

        let client_stream;
        barrier.wait();

        loop {
            if let Ok((stream, _addr)) = listener.accept() {
                client_stream = stream;
                break;
            }
        }

        // connect in blocking first, then convert to a mio socket
        let backend_stream =
            StdTcpStream::connect(addr_backend).expect("could not connect to the backend");
        let fd = backend_stream.into_raw_fd();
        // SAFETY: `fd` was just released by `into_raw_fd` from the blocking
        // `StdTcpStream` so it is a valid open descriptor with no other owner.
        // Ownership transfers to the mio `TcpStream`, whose `Drop` closes it.
        let backend_stream = unsafe { TcpStream::from_raw_fd(fd) };

        let mut send_pp = SendProxyProtocol::new(
            client_stream,
            Token(0),
            Ulid::generate(),
            Some(backend_stream),
        );
        let mut session_metrics = SessionMetrics::new(None);

        send_pp.set_back_connected(BackendConnectionStatus::Connected);

        loop {
            let result = send_pp.back_writable(&mut session_metrics);
            if result == SessionResult::Upgrade {
                break;
            }

            if result != SessionResult::Continue {
                panic!("state machine error: result = {result:?}");
            }
        }
    }

    // Only connect to the middleware
    fn start_client(addr: SocketAddr, barrier: Arc<Barrier>, end_barrier: Arc<Barrier>) {
        thread::spawn(move || {
            barrier.wait();

            let _stream = StdTcpStream::connect(addr).unwrap();

            end_barrier.wait();
        });
    }

    // Get connection from the middleware read on the socket stream.
    // We check if we receive a valid proxy protocol header
    fn start_backend(
        addr: SocketAddr,
        barrier: Arc<Barrier>,
        end_barrier: Arc<Barrier>,
    ) -> JoinHandle<()> {
        let listener = StdTcpListener::bind(addr).expect("could not start backend");

        thread::spawn(move || {
            barrier.wait();

            let mut buf: [u8; 28] = [0; 28];
            let (mut conn, _) = listener
                .accept()
                .expect("could not accept connection from light middleware");
            println!("backend got a connection from the middleware");

            let mut index = 0usize;
            loop {
                if index >= 28 {
                    break;
                }

                match conn.read(&mut buf[index..]) {
                    Err(e) => match e.kind() {
                        ErrorKind::WouldBlock => continue,
                        e => {
                            end_barrier.wait();
                            panic!("read error: {e:?}");
                        }
                    },
                    Ok(sz) => {
                        println!("backend read {sz} bytes");
                        index += sz;
                    }
                }
            }

            match parse_v2_header(&buf) {
                Ok((_, _)) => println!("complete header received"),
                err => {
                    end_barrier.wait();
                    panic!("incorrect proxy protocol header received: {err:?}");
                }
            };

            end_barrier.wait();
        })
    }
}
