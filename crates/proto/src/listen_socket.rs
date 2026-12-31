//! The sockets that the listeners of one protocol take connections on.
//!
//! A listener says what is served on an address: its frontends, its answers, its
//! timeouts. Each session that came in on it keeps the listener for as long as it
//! lives, a WebSocket or a TCP tunnel for hours. The socket is not in the listener but
//! here, with the proxy: what closes it does not depend on what the sessions hold.
//!
//! A listener has no socket until it is activated, and none any more once its socket
//! went to another worker. In between, the socket is in one of two states ([`State`]).

use std::{
    collections::BTreeMap,
    fmt,
    io::{self, ErrorKind},
    net::SocketAddr,
};

use sozu_command::{listener_key::ListenerKey, logging::ansi_palette};

use crate::{
    AcceptError, ListenerError, Token,
    protocol::proxy_protocol::source::ProxySourceGate,
    socket::ServerBindError,
    transport::{Network, Transport},
};

/// Module-level prefix of the log lines of this module, which carry the tag of the
/// protocol of the listener: `HTTP`, `HTTPS` or `TCP`.
macro_rules! log_module_context {
    ($protocol:expr) => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}{}{reset}\t >>>", $protocol)
    }};
}

/// The socket of one listener: `L` on the network of its worker.
struct ListenSocket<L> {
    socket: L,
    /// The listener it belongs to, by its address and its interface. Neither changes
    /// for as long as the listener exists.
    listener: ListenerKey,
    state: State,
}

/// What a listening socket is good for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Registered: its connections raise events, and [`ListenSockets::accept`] takes
    /// them. The listener is active, and its socket can go to another worker.
    Serving {
        /// Set by the activation, cleared by the first `accept` that finds nothing
        /// left: while it is set, each accepted connection is told `TCP_NODELAY`.
        ///
        /// The activation sets the flag on the listening socket, and the kernel copies
        /// it to every socket whose handshake completes afterwards, so a steady-state
        /// accept needs no `setsockopt(2)` of its own (sozu-proxy/sozu#1586). A
        /// connection that completed its handshake before does not get it: the flag is
        /// copied when the handshake completes, not when the socket is accepted. That
        /// is the backlog of a socket inherited from a worker that never set the flag,
        /// and whatever a fresh socket queued between `listen(2)` and the activation.
        /// The first accept drain takes exactly that backlog.
        nodelay_backlog: bool,
    },
    /// Bound and listening, but the network refused to report its connections.
    ///
    /// The activation that failed keeps the socket for the next one, instead of closing
    /// a descriptor that `Listeners::get_*` has already removed from the SCM table
    /// (sozu#1342). Nobody else may take it for a socket in service: it is not handed
    /// to another worker as an active one, and there is nothing to deregister. A soft
    /// stop that tried was answered `ENOENT`, and failed.
    Parked,
}

/// Why a listener could not be given a socket.
pub(crate) enum OpenError {
    /// No socket could be bound to its address.
    Bind(ServerBindError),
    /// The network does not report the connections of its socket.
    Register(io::Error),
}

impl OpenError {
    /// What the HTTP and HTTPS proxies say of it, for a listener at `address`.
    pub(crate) fn into_listener_error(self, address: SocketAddr) -> ListenerError {
        match self {
            OpenError::Bind(error) => ListenerError::Activation {
                address,
                error: error.to_string(),
            },
            OpenError::Register(error) => ListenerError::SocketRegistration(error),
        }
    }
}

/// The listening sockets of a proxy, each under the token of its listener.
pub(crate) struct ListenSockets<L> {
    /// The protocol, as the log lines name it.
    protocol: &'static str,
    sockets: BTreeMap<Token, ListenSocket<L>>,
}

impl<L: fmt::Debug> ListenSockets<L> {
    pub(crate) fn new(protocol: &'static str) -> Self {
        ListenSockets {
            protocol,
            sockets: BTreeMap::new(),
        }
    }

    /// Whether the listener of `token` is active: it takes connections.
    pub(crate) fn is_serving(&self, token: Token) -> bool {
        self.sockets
            .get(&token)
            .is_some_and(|held| held.state != State::Parked)
    }

    /// The sockets of the active listeners.
    pub(crate) fn serving(&self) -> impl Iterator<Item = (&ListenerKey, &L)> {
        self.sockets
            .values()
            .filter(|held| held.state != State::Parked)
            .map(|held| (&held.listener, &held.socket))
    }

    /// Activate `listener`, whose token is `token`: take connections on the `inherited`
    /// socket if there is one, else on the one that a failed activation left, else on a
    /// new one. Nothing changes for a listener that is active, and an `inherited`
    /// socket is closed then.
    pub(crate) fn open<N: Network<Listener = L>>(
        &mut self,
        network: &N,
        token: Token,
        listener: ListenerKey,
        inherited: Option<L>,
    ) -> Result<(), OpenError> {
        if self.is_serving(token) {
            return Ok(());
        }

        // Reuse a socket a previous attempt parked here after a failed
        // registration, rather than binding a second one. Taking it
        // unconditionally is what keeps the two from coexisting: if the caller
        // ALSO handed one over, the parked socket is disposed of deliberately
        // below instead of being silently overwritten.
        let parked = self.sockets.remove(&token).map(|held| held.socket);
        let mut socket = match (inherited, parked) {
            (Some(inherited), Some(parked)) => {
                // Not reachable while `Listeners::get_*` removes the entry it
                // hands over and `scm_listeners` is written once: a parked
                // socket means this address's entry was already consumed, so
                // the caller cannot have another. Neither of those is enforced
                // here, so dispose of the loser explicitly and loudly rather
                // than letting an assignment close it — that silent close is
                // sozu#1342 itself.
                warn!(
                    "{} closing the socket parked on the {} listener for {}: an \
                     inherited socket arrived for the same address and is the one being \
                     activated",
                    log_module_context!(self.protocol),
                    self.protocol,
                    listener.address
                );
                drop(parked);
                inherited
            }
            (Some(inherited), None) => inherited,
            (None, Some(parked)) => parked,
            (None, None) => network
                .listen(listener.address, listener.interface.as_deref())
                .map_err(OpenError::Bind)?,
        };

        // Once per listener, on whichever socket won above — freshly bound,
        // inherited over SCM_RIGHTS from a worker that may never have set it,
        // or parked by a failed registration. Every connection accepted from now
        // on inherits it; see `nodelay_backlog` for the ones already queued.
        if let Err(error) = network.set_listener_nodelay(&socket) {
            error!(
                "{} error setting nodelay on listen socket({:?}): {:?}",
                log_module_context!(self.protocol),
                socket,
                error
            );
        }

        // A socket that could not be registered is parked instead of dropped, which
        // would close it. The registration can fail (EEXIST for a descriptor still
        // registered because `notify_deactivate_listener` only logs a failed
        // deregister, EBADF, ENOMEM), and for an SCM-inherited socket the close is the
        // one of sozu#1342 in a second place: `Listeners::get_*` has already removed the
        // entry, so nothing else owns the descriptor.
        let registered = network.register_listener(&mut socket, token);
        let state = match registered {
            Ok(()) => State::Serving {
                nodelay_backlog: true,
            },
            Err(_) => State::Parked,
        };
        let replaced = self.sockets.insert(
            token,
            ListenSocket {
                socket,
                listener,
                state,
            },
        );
        debug_assert!(replaced.is_none(), "a listener has one socket at most");
        debug_assert_eq!(
            self.is_serving(token),
            registered.is_ok(),
            "a listener is active when its socket is registered, and only then"
        );
        registered.map_err(OpenError::Register)
    }

    /// Take the socket of an active listener, which is not active any more: a later
    /// [`Self::open`] binds again. The socket is still registered. A parked one stays.
    pub(crate) fn give_back(&mut self, token: Token) -> Option<L> {
        if !self.is_serving(token) {
            return None;
        }
        self.sockets.remove(&token).map(|held| held.socket)
    }

    /// [`Self::give_back`] for every active listener.
    pub(crate) fn give_back_all(&mut self) -> Vec<(ListenerKey, L)> {
        let given: Vec<(ListenerKey, L)> = self
            .sockets
            .extract_if(.., |_, held| held.state != State::Parked)
            .map(|(_, held)| (held.listener, held.socket))
            .collect();
        debug_assert_eq!(self.serving().count(), 0, "no listener is active any more");
        given
    }

    /// Close the socket of the listener of `token`, which goes away.
    ///
    /// This is what keeps an address from being answered by nobody: a socket left open
    /// would stay registered under a token that `RemoveListener` has just freed, and
    /// complete handshakes into a backlog that nobody accepts. The parked socket of a
    /// failed activation is bound and listening too, so it goes as well.
    pub(crate) fn close<N: Network<Listener = L>>(&mut self, network: &N, token: Token) {
        let is_registered = self.is_serving(token);
        if let Some(ListenSocket { mut socket, .. }) = self.sockets.remove(&token)
            && is_registered
            && let Err(error) = network.deregister_listener(&mut socket)
        {
            error!(
                "{} error deregistering {} listen socket {:?}: {:?}",
                log_module_context!(self.protocol),
                self.protocol,
                socket,
                error
            );
        }
    }

    /// Close every socket: the worker stops. The answer has a line for each one that the
    /// network failed to deregister, and which is closed all the same.
    pub(crate) fn close_all<N: Network<Listener = L>>(&mut self, network: &N) -> Vec<String> {
        // The parked ones first: they are only to be closed.
        self.sockets.retain(|_, held| held.state != State::Parked);
        let mut errors = Vec::new();
        for ListenSocket { mut socket, .. } in std::mem::take(&mut self.sockets).into_values() {
            debug!(
                "{} deregistering socket {:?}",
                log_module_context!(self.protocol),
                socket
            );
            if let Err(error) = network.deregister_listener(&mut socket) {
                errors.push(format!("socket {socket:?}: {error:?}"));
            }
        }
        errors
    }

    /// Accept the next connection that the listener of `token` keeps.
    ///
    /// A connection from a peer that `sources` does not admit is closed here and the
    /// next one is taken, so the caller never sees it: no session, buffer or timer is
    /// spent on it, and the edge-triggered drain of `Worker::accept`
    /// (`crates/proto/src/server.rs`) still runs until `WouldBlock`.
    pub(crate) fn accept<N: Network<Listener = L>>(
        &mut self,
        network: &N,
        token: Token,
        sources: &ProxySourceGate,
    ) -> Result<(N::Stream, SocketAddr), AcceptError> {
        let Some(ListenSocket {
            socket,
            listener,
            state: State::Serving { nodelay_backlog },
        }) = self.sockets.get_mut(&token)
        else {
            error!(
                "{} cannot accept connections, no listening socket available",
                log_module_context!(self.protocol)
            );
            return Err(AcceptError::NoListenSocket);
        };
        loop {
            match network.accept(socket) {
                Ok((stream, peer)) => {
                    if !sources.admits(&peer) {
                        sources.refuse(stream, &peer, &listener.address);
                        continue;
                    }
                    if *nodelay_backlog && let Err(error) = stream.set_nodelay(true) {
                        error!(
                            "{} error setting nodelay on front socket({:?}): {:?}",
                            log_module_context!(self.protocol),
                            stream,
                            error
                        );
                    }
                    return Ok((stream, peer));
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    // The backlog queued before the activation is drained.
                    *nodelay_backlog = false;
                    return Err(AcceptError::WouldBlock);
                }
                Err(error) => {
                    error!(
                        "{} accept() IO error: {:?}",
                        log_module_context!(self.protocol),
                        error
                    );
                    return Err(AcceptError::IoError);
                }
            }
        }
    }
}

/// Sockets without a kernel: what the network was asked, and what is still open. The
/// tests of `crates/proto/src/server.rs` hold the same rules on real ones.
#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque, rc::Rc};

    use sozu_command::trusted_sources::TrustedSources;

    use super::*;
    use crate::{Interest, transport::MemoryTransport};

    const TOKEN: Token = Token(3);
    const PEER: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 5);

    /// Every socket of the test, by its number.
    #[derive(Default)]
    struct Kernel {
        sockets: Vec<Known>,
        fails_to_register: bool,
        waiting: VecDeque<SocketAddr>,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    struct Known {
        closed: bool,
        registered: Option<Token>,
        nodelay: bool,
    }

    #[derive(Clone, Default)]
    struct Net(Rc<RefCell<Kernel>>);

    #[derive(Debug)]
    struct Socket {
        net: Net,
        number: usize,
    }

    impl fmt::Debug for Net {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Net")
        }
    }

    impl Drop for Socket {
        fn drop(&mut self) {
            let mut kernel = self.net.0.borrow_mut();
            kernel.sockets[self.number].closed = true;
        }
    }

    impl Net {
        fn socket(&self) -> Socket {
            let mut kernel = self.0.borrow_mut();
            kernel.sockets.push(Known::default());
            Socket {
                net: self.clone(),
                number: kernel.sockets.len() - 1,
            }
        }

        fn known(&self, number: usize) -> Known {
            self.0.borrow().sockets[number]
        }

        /// The sockets that listen, whoever holds them.
        fn open(&self) -> Vec<usize> {
            let kernel = self.0.borrow();
            let open = kernel.sockets.iter().enumerate();
            open.filter(|(_, known)| !known.closed)
                .map(|(number, _)| number)
                .collect()
        }

        fn refuse_registrations(&self, refuse: bool) {
            self.0.borrow_mut().fails_to_register = refuse;
        }
    }

    impl Network for Net {
        type Stream = MemoryTransport;
        type Listener = Socket;

        fn dial(&self, _: SocketAddr, _: Option<&str>) -> io::Result<MemoryTransport> {
            Err(ErrorKind::Unsupported.into())
        }

        fn register(&self, _: &mut MemoryTransport, _: Token, _: Interest) -> io::Result<()> {
            Err(ErrorKind::Unsupported.into())
        }

        fn deregister(&self, _: &mut MemoryTransport) -> io::Result<()> {
            Err(ErrorKind::Unsupported.into())
        }

        fn listen(&self, _: SocketAddr, _: Option<&str>) -> Result<Socket, ServerBindError> {
            Ok(self.socket())
        }

        fn set_listener_nodelay(&self, socket: &Socket) -> io::Result<()> {
            self.0.borrow_mut().sockets[socket.number].nodelay = true;
            Ok(())
        }

        fn register_listener(&self, socket: &mut Socket, token: Token) -> io::Result<()> {
            let mut kernel = self.0.borrow_mut();
            if kernel.fails_to_register {
                return Err(ErrorKind::AlreadyExists.into());
            }
            kernel.sockets[socket.number].registered = Some(token);
            Ok(())
        }

        fn deregister_listener(&self, socket: &mut Socket) -> io::Result<()> {
            let mut kernel = self.0.borrow_mut();
            match kernel.sockets[socket.number].registered.take() {
                Some(_) => Ok(()),
                None => Err(ErrorKind::NotFound.into()),
            }
        }

        fn accept(&self, _: &Socket) -> io::Result<(MemoryTransport, SocketAddr)> {
            let peer = self.0.borrow_mut().waiting.pop_front();
            let peer = peer.ok_or(ErrorKind::WouldBlock)?;
            Ok((MemoryTransport::default(), peer))
        }
    }

    fn key() -> ListenerKey {
        SocketAddr::from(([127, 0, 0, 1], 80)).into()
    }

    /// A proxy whose listener failed to be activated once: it holds socket 0, parked.
    fn parked() -> (Net, ListenSockets<Socket>) {
        let net = Net::default();
        let mut sockets = ListenSockets::new("TEST");
        net.refuse_registrations(true);
        let opened = sockets.open(&net, TOKEN, key(), None);
        assert!(matches!(opened, Err(OpenError::Register(_))));
        net.refuse_registrations(false);
        (net, sockets)
    }

    /// A socket that could not be registered is kept, for its descriptor may be the only
    /// one left, but serves nobody: it is not active, not accepted on, not handed to
    /// another worker, and nothing is to be deregistered when the worker stops.
    ///
    /// To SEE THIS RED: in `ListenSockets::open`, give the socket of a failed
    /// registration the state `Serving`.
    #[test]
    fn a_parked_socket_is_kept_and_serves_nobody() {
        let (net, mut sockets) = parked();
        assert_eq!(net.open(), [0]);
        assert!(!sockets.is_serving(TOKEN));
        assert_eq!(sockets.serving().count(), 0);
        assert!(sockets.give_back(TOKEN).is_none());
        assert!(sockets.give_back_all().is_empty());
        let accepted = sockets.accept(&net, TOKEN, &ProxySourceGate::default());
        assert!(matches!(accepted, Err(AcceptError::NoListenSocket)));
        assert_eq!(net.open(), [0], "nobody closed it on the way");

        assert_eq!(sockets.close_all(&net), Vec::<String>::new());
        assert!(
            net.open().is_empty(),
            "a worker that stops keeps no address"
        );
    }

    /// The next activation takes the parked socket rather than bind a second one, and
    /// closes it when another worker hands its own over.
    ///
    /// To SEE THIS RED: in `ListenSockets::open`, bind without looking at `parked`, or
    /// put `parked` before `inherited`.
    #[test]
    fn the_next_activation_takes_the_parked_socket_or_closes_it() {
        let (net, mut sockets) = parked();
        assert!(sockets.open(&net, TOKEN, key(), None).is_ok());
        assert_eq!(net.open(), [0]);
        assert_eq!(net.known(0).registered, Some(TOKEN));

        let (net, mut sockets) = parked();
        let inherited = net.socket();
        assert!(sockets.open(&net, TOKEN, key(), Some(inherited)).is_ok());
        assert_eq!(net.open(), [1]);
        assert_eq!(net.known(1).registered, Some(TOKEN));
        assert!(
            net.known(1).nodelay,
            "the worker before may not have set it"
        );
    }

    /// A listener has one socket. A second activation changes nothing, a socket that is
    /// given back is not closed, and the activation after it binds again.
    ///
    /// To SEE THIS RED: in `ListenSockets::open`, drop the return for an active listener,
    /// or in `ListenSockets::give_back` leave the socket in the map.
    #[test]
    fn a_listener_has_one_socket_until_it_gives_it_back() {
        let net = Net::default();
        let mut sockets = ListenSockets::new("TEST");
        assert!(sockets.open(&net, TOKEN, key(), None).is_ok());
        let late = net.socket();
        assert!(sockets.open(&net, TOKEN, key(), Some(late)).is_ok());
        assert_eq!(net.open(), [0], "the socket that came too late is closed");

        let given = sockets.give_back(TOKEN).expect("an active listener");
        assert_eq!(given.number, 0);
        assert!(!net.known(0).closed && net.known(0).registered.is_some());
        assert!(!sockets.is_serving(TOKEN) && sockets.give_back(TOKEN).is_none());

        assert!(sockets.open(&net, TOKEN, key(), None).is_ok());
        assert_eq!(net.open(), [0, 2]);
        let given_back = sockets.give_back_all();
        let given_back: Vec<_> = given_back
            .iter()
            .map(|(key, it)| (key, it.number))
            .collect();
        assert_eq!(given_back, [(&key(), 2)]);
    }

    /// A stop closes every socket and says which one could not be deregistered.
    ///
    /// To SEE THIS RED: in `ListenSockets::close_all`, return at the first error.
    #[test]
    fn a_stop_closes_what_it_cannot_deregister() {
        let net = Net::default();
        let mut sockets = ListenSockets::new("TEST");
        for token in [1, 2, 3].map(Token) {
            assert!(sockets.open(&net, token, key(), None).is_ok());
        }
        net.0.borrow_mut().sockets[1].registered = None;
        let errors = sockets.close_all(&net);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("number: 1"), "{errors:?}");
        assert!(net.open().is_empty());
        assert_eq!(net.known(2).registered, None, "the third was not forgotten");
    }

    /// Only what was queued before the activation needs its own `TCP_NODELAY`, and a
    /// peer that the listener does not admit never comes out.
    ///
    /// To SEE THIS RED: never clear `nodelay_backlog`, or return the refused connection.
    #[test]
    fn the_first_drain_ends_the_backlog_and_skips_strangers() {
        let net = Net::default();
        let mut sockets = ListenSockets::new("TEST");
        assert!(sockets.open(&net, TOKEN, key(), None).is_ok());
        let stranger = SocketAddr::from(([192, 0, 2, 1], 5));
        net.0
            .borrow_mut()
            .waiting
            .extend([stranger, PEER, stranger]);
        let listed = TrustedSources::parse(&["127.0.0.1"]).expect("a list");
        let gate = ProxySourceGate::new(listed);
        let backlog = |sockets: &ListenSockets<Socket>| sockets.sockets[&TOKEN].state;

        let accepted = sockets.accept(&net, TOKEN, &gate);
        assert!(matches!(accepted, Ok((_, peer)) if peer == PEER));
        assert_eq!(
            backlog(&sockets),
            State::Serving {
                nodelay_backlog: true
            }
        );
        let drained = sockets.accept(&net, TOKEN, &gate);
        assert!(matches!(drained, Err(AcceptError::WouldBlock)));
        assert_eq!(
            backlog(&sockets),
            State::Serving {
                nodelay_backlog: false
            }
        );
    }
}
