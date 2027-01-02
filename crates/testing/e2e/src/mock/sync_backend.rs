use std::{
    collections::{HashMap, HashSet},
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd},
    str::from_utf8,
    time::Instant,
};

use libc::setsockopt;

use crate::BUFFER_SIZE;
use crate::mock::{EVENT_BUDGET, retry_interrupted};
use crate::port_registry::bind_std_listener;

/// A mock backend whose actions are all synchronous (accepting, receiving, responding...)
/// this should help reproductibility by enforcing a strict order on those actions
///
/// A test names each connection after the client that it serves. But a proxy may send the
/// request of a client over a connection that served another one, and only it knows which
/// one. So [`Self::accept`] and [`Self::receive`] look for the next request, on a new
/// connection or on a known one, and name the one that has it. A test that is about the
/// connections themselves has a backend of its own, which knows them by their rank.
pub struct Backend {
    pub name: String,
    pub address: SocketAddr,
    pub listener: Option<TcpListener>,
    pub clients: HashMap<usize, TcpStream>,
    pub response: String,
    pub requests_received: usize,
    pub responses_sent: usize,
    /// The connections whose first request nobody has read yet.
    unread: HashSet<usize>,
}

/// The connection that brings the next request.
enum Brings {
    /// It waits to be accepted.
    New,
    Known(usize),
}

/// Whether what waits on `stream` is the start of an HTTP/1.1 request.
fn has_a_request(stream: &TcpStream) -> bool {
    let mut head = [0; 1024];
    let Ok(waiting) = retry_interrupted(|| stream.peek(&mut head)) else {
        return false;
    };
    let line = head[..waiting].split(|byte| *byte == b'\r').next();
    line.is_some_and(|line| {
        line.first().is_some_and(u8::is_ascii_uppercase)
            && line.windows(8).any(|window| window == b" HTTP/1.")
    })
}

/// Wait until something happens on one of `fds`, or until `deadline`. Returns those on
/// which something did.
fn wait_for_one_of(fds: &[RawFd], deadline: Instant) -> Vec<RawFd> {
    let mut polled: Vec<libc::pollfd> = (fds.iter())
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let ready = retry_interrupted(|| {
        let left = deadline.saturating_duration_since(Instant::now());
        // A wait that is rounded down to nothing would spin.
        let left = libc::c_int::try_from(left.as_millis() + 1).unwrap_or(libc::c_int::MAX);
        // SAFETY: `polled` is an array of `polled.len()` entries that lives through the
        // call, and poll(2) only writes their `revents`.
        match unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, left) } {
            -1 => Err(io::Error::last_os_error()),
            ready => Ok(ready),
        }
    });
    ready.expect("poll(2) takes these descriptors");
    let happened = polled.iter().filter(|polled| polled.revents != 0);
    happened.map(|polled| polled.fd).collect()
}

impl Backend {
    pub fn new<S1: Into<String>, S2: Into<String>>(
        name: S1,
        address: SocketAddr,
        response: S2,
    ) -> Self {
        let name = name.into();
        let response = response.into();
        Self {
            name,
            address,
            listener: None,
            clients: HashMap::new(),
            response,
            responses_sent: 0,
            requests_received: 0,
            unread: HashSet::new(),
        }
    }

    /// Binds itself to its address, stores the yielded TCP listener
    pub fn connect(&mut self) {
        let listener = bind_std_listener(self.address, "sync backend");
        let timeout = libc::timeval {
            tv_sec: EVENT_BUDGET.as_secs() as libc::time_t,
            tv_usec: EVENT_BUDGET.subsec_micros().into(),
        };
        let listener = unsafe {
            let fd = listener.into_raw_fd();
            setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                &timeout as *const libc::timeval as *const _,
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
            TcpListener::from_raw_fd(fd)
        };
        self.listener = Some(listener);
        self.clients = HashMap::new();
    }

    pub fn disconnect(&mut self) {
        self.listener = None;
        self.clients = HashMap::new();
    }

    pub fn is_connected(&self, client_id: usize) -> bool {
        match self.clients.get(&client_id) {
            None => false,
            Some(stream) => match stream.peek(&mut [0]) {
                Ok(1) => {
                    println!("{} still connected", self.name);
                    true
                }
                Ok(_) => {
                    println!("{} disconnected", self.name);
                    false
                }
                Err(e) => {
                    println!("{} check_connection: {e:?}", self.name);
                    true
                }
            },
        }
    }

    /// Wait for the connection that brings the next request, and name it `client_id`: a
    /// new one, or a known one that was at rest.
    pub fn accept(&mut self, client_id: usize) -> bool {
        let Some(listener) = self.listener.as_ref().map(AsRawFd::as_raw_fd) else {
            return false;
        };
        match self.wait_for_a_request(None, Some(listener)) {
            Some(Brings::New) => return self.accept_new(client_id),
            Some(Brings::Known(other)) => self.rename(other, client_id),
            None => {
                println!("{} got no request for {}", self.name, client_id);
                return false;
            }
        }
        true
    }

    /// Wait for the next request on a known connection, `own` included when it says more, or
    /// for a new connection to `listener`, for [`EVENT_BUDGET`] at most.
    ///
    /// Any other event of a known connection tells nothing, as the end of one that the proxy
    /// closed. It would end each wait at once, so that connection is watched no more.
    fn wait_for_a_request(&self, own: Option<usize>, listener: Option<RawFd>) -> Option<Brings> {
        let deadline = Instant::now() + EVENT_BUDGET;
        let mut watched: HashMap<RawFd, usize> = (self.clients.iter())
            .filter(|(id, _)| own == Some(**id) || !self.unread.contains(id))
            .map(|(id, stream)| (stream.as_raw_fd(), *id))
            .collect();
        loop {
            let fds: Vec<RawFd> = listener
                .into_iter()
                .chain(watched.keys().copied())
                .collect();
            let happened = match fds.is_empty() {
                true => return None,
                false => wait_for_one_of(&fds, deadline),
            };
            if happened.is_empty() {
                return None;
            }
            if listener.is_some_and(|listener| happened.contains(&listener)) {
                return Some(Brings::New);
            }
            let mut ids: Vec<usize> = (happened.iter())
                .map(|fd| watched.remove(fd).expect("it was watched"))
                .collect();
            // What `own` has to say goes first.
            ids.sort_by_key(|id| own != Some(*id));
            let brings_one = |id: &usize| match own == Some(*id) {
                true => matches!(self.clients[id].peek(&mut [0]), Ok(1)),
                false => has_a_request(&self.clients[id]),
            };
            if let Some(id) = ids.into_iter().find(brings_one) {
                return Some(Brings::Known(id));
            }
        }
    }

    /// Name the connection `from` after `to`, and the one that had this name, if any, after
    /// `from`.
    fn rename(&mut self, from: usize, to: usize) {
        println!("{} gets {} on connection {}", self.name, to, from);
        let (renamed, other) = (self.clients.remove(&from), self.clients.remove(&to));
        let (is_unread, other_is_unread) = (self.unread.remove(&from), self.unread.remove(&to));
        self.clients.extend(renamed.map(|stream| (to, stream)));
        self.clients.extend(other.map(|stream| (from, stream)));
        self.unread.extend(is_unread.then_some(to));
        self.unread.extend(other_is_unread.then_some(from));
    }

    /// The same as [`Self::accept`], for a new connection only.
    fn accept_new(&mut self, client_id: usize) -> bool {
        if let Some(listener) = &self.listener {
            let stream = listener.accept();
            match stream {
                Ok((stream, _)) => {
                    println!("{} accepted {}", self.name, client_id);
                    stream
                        .set_read_timeout(Some(EVENT_BUDGET))
                        .expect("could not set read timeout");
                    stream
                        .set_write_timeout(Some(EVENT_BUDGET))
                        .expect("could not set write timeout");
                    self.clients.insert(client_id, stream);
                    self.unread.insert(client_id);
                    return true;
                }
                Err(error) => {
                    println!("{} accept error: {:?}", self.name, error);
                }
            }
        }
        false
    }

    /// The connection of `client_id`, for a test that reads the request and answers it
    /// itself: [`Self::accept`] then looks for the next one there too.
    pub fn stream(&mut self, client_id: usize) -> Option<&mut TcpStream> {
        self.unread.remove(&client_id);
        self.clients.get_mut(&client_id)
    }

    /// Writes its own response as bytes on the TcpStream corresponding to a specific client,
    /// returns the number of bytes written
    pub fn send(&mut self, client_id: usize) -> Option<usize> {
        match self.clients.get_mut(&client_id) {
            Some(stream) => match retry_interrupted(|| stream.write(self.response.as_bytes())) {
                Ok(0) => {
                    println!("{} sent nothing", self.name);
                    return Some(0);
                }
                Ok(n) => {
                    println!("{} sent {} to {}", self.name, n, client_id);
                    self.responses_sent += 1;
                    return Some(n);
                }
                Err(error) => {
                    println!(
                        "{} could not respond to {}: {}",
                        self.name, client_id, error
                    );
                }
            },
            None => {
                println!("no client with id {} on backend {}", client_id, self.name);
            }
        }
        None
    }

    /// Have the connection `client_id` be the one that brings the next request of this
    /// client, when it comes on another one.
    fn find_next_request(&mut self, client_id: usize) {
        if !self.clients.contains_key(&client_id) {
            self.accept(client_id);
            return;
        }
        if let Some(Brings::Known(other)) = self.wait_for_a_request(Some(client_id), None)
            && other != client_id
        {
            self.rename(other, client_id);
        }
    }

    /// Read what a client sends, parse a UTF-8 string from it. It comes on the connection
    /// that has the name of the client, or on a known one that was at rest.
    pub fn receive(&mut self, client_id: usize) -> Option<String> {
        self.find_next_request(client_id);
        match self.clients.get_mut(&client_id) {
            Some(stream) => {
                let mut buf = [0u8; BUFFER_SIZE];
                match retry_interrupted(|| stream.read(&mut buf)) {
                    Ok(0) => {
                        println!("{} received nothing from {}", self.name, client_id);
                    }
                    Ok(n) => {
                        println!("{} received {} from {}", self.name, n, client_id);
                        self.requests_received += 1;
                        self.unread.remove(&client_id);
                        return Some(from_utf8(&buf[..n]).unwrap().to_string());
                    }
                    Err(error) => {
                        println!(
                            "{} could not receive for {}: {}",
                            self.name, client_id, error
                        );
                    }
                }
            }
            None => {
                println!("no client with id {} on backend {}", client_id, self.name);
            }
        }
        None
    }

    /// Shutdown the connection to a client
    pub fn close(&mut self, client_id: usize) -> bool {
        match self.clients.get_mut(&client_id) {
            Some(stream) => match stream.shutdown(std::net::Shutdown::Both) {
                Ok(()) => {
                    println!("{} closed connection with {}", self.name, client_id);
                    return true;
                }
                Err(error) => {
                    println!(
                        "{} could not close connection with {}: {}",
                        self.name, client_id, error
                    );
                }
            },
            None => {
                println!("no client with id {} on backend {}", client_id, self.name);
            }
        }
        false
    }

    pub fn set_response<S1: Into<String>>(&mut self, response: S1) {
        self.response = response.into();
    }
}

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use super::*;
    use crate::port_registry::provide_port;

    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";

    /// A backend that serves client 0 on its first connection, and the other end of it.
    fn serving_one() -> (Backend, TcpStream) {
        let address = SocketAddr::from(([127, 0, 0, 1], provide_port()));
        let mut backend = Backend::new("mock", address, "HTTP/1.1 204 No Content\r\n\r\n");
        backend.connect();
        let mut proxy = TcpStream::connect(address).expect("it listens");
        proxy.write_all(REQUEST).expect("it is sent");
        assert!(backend.accept(0));
        assert!(backend.receive(0).is_some());
        assert!(backend.send(0).is_some());
        (backend, proxy)
    }

    /// The next client comes over the connection of the first one, and later the first one
    /// comes back over it. Each time the connection takes the name of who it serves.
    #[test]
    fn a_connection_takes_the_name_of_the_client_that_it_serves() {
        let (mut backend, mut proxy) = serving_one();
        proxy.write_all(REQUEST).expect("it is sent");
        assert!(backend.accept(1));
        assert!(backend.receive(1).is_some());
        assert_eq!(backend.clients.len(), 1, "it is the same connection");
        assert!(!backend.is_connected(0), "client 0 has none any more");
        assert!(backend.send(1).is_some());

        proxy.write_all(REQUEST).expect("it is sent");
        assert!(backend.receive(0).is_some());
        assert_eq!(backend.clients.keys().collect::<Vec<_>>(), [&0]);
    }

    /// The proxy closed the connection of a client, whose next request comes late on that of
    /// another one. The end of the first one does not stop the search.
    ///
    /// TO SEE THIS RED: in `Backend::wait_for_a_request`, answer `None` when the first event
    /// brings no request.
    #[test]
    fn a_late_request_is_found_beside_a_connection_that_is_over() {
        let (mut backend, proxy) = serving_one();
        let mut second = TcpStream::connect(backend.address).expect("it listens");
        second.write_all(REQUEST).expect("it is sent");
        assert!(backend.accept(1));
        assert!(backend.receive(1).is_some());
        drop(proxy);
        let late = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            second.write_all(REQUEST).expect("it is sent");
            second
        });
        assert!(backend.receive(0).is_some(), "it comes on the other one");
        let _second = late.join().expect("it was sent");
    }

    /// The bytes of a request that goes on, or a first request that nobody read yet, are
    /// for the client whose connection it is. A test that wants a new connection gets none
    /// of the known ones.
    #[test]
    fn a_known_connection_is_for_a_new_request_only() {
        let (mut backend, mut proxy) = serving_one();
        proxy.write_all(b"the rest of a body").expect("it is sent");
        assert!(!backend.accept(1), "no request");
        assert!(backend.receive(0).is_some());

        proxy.write_all(REQUEST).expect("it is sent");
        assert!(!backend.accept_new(1), "no new connection");
        assert!(backend.receive(0).is_some());

        let mut second = TcpStream::connect(backend.address).expect("it listens");
        second.write_all(REQUEST).expect("it is sent");
        assert!(backend.accept(1));
        assert!(!backend.accept(2), "nobody read the request of client 1");
        assert!(backend.receive(1).is_some());
    }
}
