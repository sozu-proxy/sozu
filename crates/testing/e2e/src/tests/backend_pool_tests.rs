//! The clients of a worker share its idle backend connections (#124): once a
//! backend answered, its connection waits for the next request to that backend,
//! whoever sends it.
//!
//! Each test says which connection a request comes on, by its rank among those
//! that the backend accepted, and what the client reads. What one client sent or
//! received must never reach another, so the backend of these tests names the
//! path of a request in its answer.
//!
//! HTTP/2 is spoken in clear on both sides, by prior knowledge in front. The
//! test then writes and reads each frame itself.

use std::{
    fmt,
    io::{ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    os::fd::AsRawFd,
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddBackend, CloseSessions, Cluster, ListenerType,
        LoadBalancingAlgorithms, LoadBalancingParams, ObserveMode, RemoveBackend, ServerConfig,
        Status, request::RequestType, response_content::ContentType,
    },
};
use sozu_lib::{metrics::names::backend::PASSIVE_ERRORS_LAYER7, protocol::mux::hpack::Decoder};

use super::{
    h2_security_sni::read_counter,
    h2_utils::{
        H2_CLIENT_PREFACE, H2_ERROR_NO_ERROR, H2_FLAG_ACK, H2_FLAG_END_STREAM, H2_FRAME_DATA,
        H2_FRAME_GOAWAY, H2_FRAME_HEADERS, H2_FRAME_PING, H2_FRAME_RST_STREAM, H2_FRAME_SETTINGS,
        H2Frame, advance_one_frame, push_literal_new_name,
    },
    metrics_lifecycle_tests::wait_for_proxy_gauge,
    passive_detection_tests::cluster_counts,
    tests::create_local_address,
};
use crate::{port_registry::bind_std_listener, sozu::worker::Worker};

mod balancing;

/// How long something that has to happen may take.
const BUDGET: Duration = Duration::from_secs(5);
/// Long enough to see that Sōzu does not do something.
const SETTLE: Duration = Duration::from_millis(200);
const PAUSE: Duration = Duration::from_millis(2);

/// The body of a POST.
const BODY: &str = "a=1";

/// The error code of a request that its client gives up (RFC 9113 §7).
const CANCEL: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Http {
    One,
    Two,
}

/// The versions in front and behind.
const PAIRS: [[Http; 2]; 4] = [
    [Http::One, Http::One],
    [Http::One, Http::Two],
    [Http::Two, Http::One],
    [Http::Two, Http::Two],
];

/// A message that a peer received: a request, or a response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Message {
    /// 1 in HTTP/1.1.
    stream: u32,
    /// The method and the path, or the status.
    start: String,
    body: String,
}

/// The test's end of a connection with Sōzu.
struct Peer {
    socket: TcpStream,
    http: Http,
    received: Vec<u8>,
    decoder: Decoder,
    /// The HTTP/2 messages whose end has not come.
    partial: Vec<Message>,
    /// The next stream that this peer opens, when it is the client.
    next_stream: u32,
    /// What the other side said on the connection itself.
    pings_answered: usize,
    /// The HTTP/2 streams that the other side gave up.
    resets: usize,
    is_over: bool,
}

impl Peer {
    fn new(socket: TcpStream, http: Http) -> Self {
        socket.set_nonblocking(true).expect("a nonblocking socket");
        socket.set_nodelay(true).expect("no delay");
        let mut peer = Self {
            socket,
            http,
            received: Vec::new(),
            decoder: Decoder::new(),
            partial: Vec::new(),
            next_stream: 1,
            pings_answered: 0,
            resets: 0,
            is_over: false,
        };
        if http == Http::Two {
            peer.write(&H2Frame::settings(&[]).encode());
        }
        peer
    }

    /// Write all of it, or as much as a peer that left lets through.
    fn write(&mut self, mut bytes: &[u8]) {
        let deadline = Instant::now() + BUDGET;
        while !bytes.is_empty() && Instant::now() < deadline {
            match self.socket.write(bytes) {
                Ok(written) => bytes = &bytes[written..],
                Err(error) if error.kind() == ErrorKind::WouldBlock => thread::sleep(PAUSE),
                Err(_) => return,
            }
        }
    }

    /// Read what came, without waiting, and return the next whole message.
    fn read(&mut self) -> Option<Message> {
        let mut buffer = [0; 16 * 1024];
        loop {
            match self.socket.read(&mut buffer) {
                Ok(0) => self.is_over = true,
                Ok(read) => {
                    self.received.extend_from_slice(&buffer[..read]);
                    continue;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => self.is_over = true,
            }
            break;
        }
        match self.http {
            Http::One => self.next_http1(),
            Http::Two => self.next_http2(),
        }
    }

    /// The HTTP/1.1 message that begins what came, without its body, and where that begins.
    fn http1_head(&self) -> Option<(Message, usize)> {
        let mut windows = self.received.windows(4);
        let end = windows.position(|end| end == b"\r\n\r\n")? + 4;
        let head = String::from_utf8_lossy(&self.received[..end]);
        let words: Vec<&str> = head.split(' ').collect();
        let start = match words[0].starts_with("HTTP/") {
            true => words[1].to_owned(),
            false => format!("{} {}", words[0], words[1]),
        };
        let message = Message {
            stream: 1,
            start,
            body: String::new(),
        };
        Some((message, end))
    }

    fn next_http1(&mut self) -> Option<Message> {
        let (mut message, end) = self.http1_head()?;
        let head = String::from_utf8_lossy(&self.received[..end]);
        let length = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            (name.eq_ignore_ascii_case("content-length")).then(|| value.trim().parse().ok())?
        });
        let whole = end + length.unwrap_or(0);
        message.body = String::from_utf8_lossy(self.received.get(end..whole)?).into_owned();
        self.received.drain(..whole);
        Some(message)
    }

    fn next_http2(&mut self) -> Option<Message> {
        if self.received.starts_with(H2_CLIENT_PREFACE) {
            self.received.drain(..H2_CLIENT_PREFACE.len());
        }
        while let Some((kind, flags, stream, payload)) = advance_one_frame(&mut self.received) {
            let is_ack = flags & H2_FLAG_ACK != 0;
            match kind {
                H2_FRAME_SETTINGS if !is_ack => self.write(&H2Frame::settings_ack().encode()),
                H2_FRAME_PING if is_ack => self.pings_answered += 1,
                H2_FRAME_HEADERS => {
                    let mut start = [const { String::new() }; 3];
                    let names: [&[u8]; 3] = [b":status", b":method", b":path"];
                    let decoded = self.decoder.decode_with_cb(&payload, |name, value| {
                        if let Some(index) = names.iter().position(|known| *known == name.as_ref())
                        {
                            start[index] = String::from_utf8_lossy(&value).into_owned();
                        }
                    });
                    decoded.expect("Sōzu writes valid HPACK");
                    let start = start.join(" ").trim().to_owned();
                    self.partial.push(Message {
                        stream,
                        start,
                        body: String::new(),
                    });
                }
                H2_FRAME_DATA => {
                    let partial = self.partial.iter_mut().find(|one| one.stream == stream);
                    let partial = partial.expect("a body comes behind its head");
                    partial.body.push_str(&String::from_utf8_lossy(&payload));
                }
                H2_FRAME_RST_STREAM => {
                    self.resets += 1;
                    self.partial.retain(|one| one.stream != stream);
                }
                H2_FRAME_GOAWAY => {}
                _ => {}
            }
            if matches!(kind, H2_FRAME_HEADERS | H2_FRAME_DATA) && flags & H2_FLAG_END_STREAM != 0 {
                let index = self.partial.iter().position(|one| one.stream == stream)?;
                return Some(self.partial.remove(index));
            }
        }
        None
    }

    /// Wait for the next message, for [`BUDGET`] at most.
    fn message(&mut self) -> Option<Message> {
        let deadline = Instant::now() + BUDGET;
        while Instant::now() < deadline {
            let message = self.read();
            if message.is_some() || self.is_over {
                return message;
            }
            thread::sleep(PAUSE);
        }
        None
    }

    /// Wait for the head of a message whose end does not come.
    fn head(&mut self) -> Option<Message> {
        let deadline = Instant::now() + BUDGET;
        while Instant::now() < deadline {
            assert_eq!(self.read(), None, "it has no end yet");
            let head = match self.http {
                Http::One => self.http1_head().map(|(head, _)| head),
                Http::Two => self.partial.first().cloned(),
            };
            if head.is_some() {
                return head;
            }
            thread::sleep(PAUSE);
        }
        None
    }

    /// Whether the other side ends the connection within `budget`.
    fn hears_the_end(&mut self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while !self.is_over && Instant::now() < deadline {
            let message = self.read();
            assert_eq!(message, None, "nothing was asked");
            thread::sleep(PAUSE);
        }
        self.is_over
    }

    /// The fields of a message as HPACK literals, `:` first.
    fn block(fields: &[(&str, &str)]) -> Vec<u8> {
        let mut block = Vec::new();
        for (name, value) in fields {
            push_literal_new_name(&mut block, name.to_lowercase().as_bytes(), value.as_bytes());
        }
        block
    }
}

/// A client of Sōzu.
struct Client(Peer);

impl Client {
    fn ask(&mut self, request: &str) {
        self.ask_with(request, &[]);
    }

    /// Send `request`, a method and a path. A POST has a body.
    fn ask_with(&mut self, request: &str, fields: &[(&str, &str)]) {
        self.begin(request, fields, 0);
    }

    /// The same, but for the last `left` bytes of the body, which [`Self::finish`] sends.
    fn begin(&mut self, request: &str, fields: &[(&str, &str)], left: usize) {
        let (method, path) = request.split_once(' ').expect("a method and a path");
        let body = if method == "POST" { BODY } else { "" };
        let sent = &body[..body.len() - left];
        let peer = &mut self.0;
        match peer.http {
            Http::One => {
                let mut head = format!("{request} HTTP/1.1\r\nHost: localhost\r\n");
                for (name, value) in fields {
                    head += &format!("{name}: {value}\r\n");
                }
                if method == "POST" {
                    head += &format!("Content-Length: {}\r\n", body.len());
                }
                peer.write(format!("{head}\r\n{sent}").as_bytes());
            }
            Http::Two => {
                let stream = peer.next_stream;
                peer.next_stream += 2;
                let length = body.len().to_string();
                let own = [
                    (":method", method),
                    (":scheme", "http"),
                    (":authority", "localhost"),
                    (":path", path),
                    ("content-length", &length),
                ];
                let own = &own[..if body.is_empty() { 4 } else { 5 }];
                let block = Peer::block(&[own, fields].concat());
                let mut bytes = H2Frame::headers(stream, block, true, body.is_empty()).encode();
                if !body.is_empty() {
                    bytes.extend(H2Frame::data(stream, sent.into(), left == 0).encode());
                }
                peer.write(&bytes);
            }
        }
    }

    /// Send the last `left` bytes of the body of the last request.
    fn finish(&mut self, left: usize) {
        let rest = &BODY[BODY.len() - left..];
        match self.0.http {
            Http::One => self.0.write(rest.as_bytes()),
            Http::Two => {
                let last = self.0.next_stream - 2;
                let frame = H2Frame::data(last, rest.into(), true);
                self.0.write(&frame.encode());
            }
        }
    }

    /// Give up the last request, in HTTP/2.
    fn cancel(&mut self) {
        let last = self.0.next_stream - 2;
        self.0.partial.retain(|message| message.stream != last);
        self.0.write(&H2Frame::rst_stream(last, CANCEL).encode());
    }

    /// Reset the connection, where dropping it only ends what the client sends:
    /// Sōzu then still reads the answer.
    fn reset(self) {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let size = std::mem::size_of::<libc::linger>() as libc::socklen_t;
        let fd = self.0.socket.as_raw_fd();
        let linger = (&raw const linger).cast();
        // SAFETY: `linger` points to a `libc::linger` of `size` bytes, and the
        // socket owns `fd`, for the duration of the call.
        let set = unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_LINGER, linger, size) };
        assert_eq!(set, 0, "SO_LINGER");
    }

    /// The status and the body that the client gets.
    fn answer(&mut self) -> Option<(String, String)> {
        self.0.message().map(|answer| (answer.start, answer.body))
    }
}

/// A request that the backend received.
#[derive(Clone, Debug)]
struct Asked {
    connection: usize,
    stream: u32,
    request: String,
}

/// The backend, and every connection that Sōzu opened to it.
struct Backend {
    listener: TcpListener,
    http: Http,
    connections: Vec<Peer>,
}

impl Backend {
    fn new(address: SocketAddr, http: Http) -> Self {
        let listener = bind_std_listener(address, "backend of a pool");
        listener.set_nonblocking(true).expect("nonblocking");
        Self {
            listener,
            http,
            connections: Vec::new(),
        }
    }

    fn accept(&mut self) {
        while let Ok((socket, _)) = self.listener.accept() {
            self.connections.push(Peer::new(socket, self.http));
        }
    }

    /// The next request, whatever the connection that it comes on.
    fn asked(&mut self) -> Option<Asked> {
        self.asked_within(BUDGET)
    }

    fn asked_within(&mut self, budget: Duration) -> Option<Asked> {
        let deadline = Instant::now() + budget;
        loop {
            self.accept();
            for (connection, peer) in self.connections.iter_mut().enumerate() {
                if let Some(message) = peer.read() {
                    return Some(Asked {
                        connection,
                        stream: message.stream,
                        request: message.start,
                    });
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(PAUSE);
        }
    }

    /// What a response to `asked` is made of: its head, and a body that names
    /// the request, in two halves.
    fn response(&self, asked: &Asked, status: &str, fields: &[(&str, &str)]) -> [Vec<u8>; 3] {
        let body = body_for(&asked.request);
        let (start, end) = body.split_at(body.len() / 2);
        let length = body.len().to_string();
        match self.http {
            Http::One => {
                let mut head = format!("HTTP/1.1 {status} x\r\nContent-Length: {length}\r\n");
                for (name, value) in fields {
                    head += &format!("{name}: {value}\r\n");
                }
                [(head + "\r\n").into(), start.into(), end.into()]
            }
            Http::Two => {
                let own = [(":status", status), ("content-length", &*length)];
                let block = Peer::block(&[&own, fields].concat());
                [
                    H2Frame::headers(asked.stream, block, true, false).encode(),
                    H2Frame::data(asked.stream, start.into(), false).encode(),
                    H2Frame::data(asked.stream, end.into(), true).encode(),
                ]
            }
        }
    }

    fn write(&mut self, connection: usize, bytes: &[u8]) {
        self.connections[connection].write(bytes);
    }

    fn answer(&mut self, asked: &Asked) {
        self.answer_with(asked, "200", &[]);
    }

    fn answer_with(&mut self, asked: &Asked, status: &str, fields: &[(&str, &str)]) {
        let response = self.response(asked, status, fields).concat();
        self.write(asked.connection, &response);
    }

    /// A response that nobody asked for, on a connection where `asked` was the
    /// last request.
    fn answer_to_nobody(&self, asked: &Asked) -> Vec<u8> {
        let asked = Asked {
            stream: asked.stream + 2,
            request: "GET /nothing".to_owned(),
            ..*asked
        };
        self.response(&asked, "200", &[]).concat()
    }

    /// End `connection`, as a backend that stops.
    fn end(&mut self, connection: usize) {
        let socket = &self.connections[connection].socket;
        socket.shutdown(Shutdown::Both).expect("an open connection");
    }

    fn hears_the_end(&mut self, connection: usize) -> bool {
        self.connections[connection].hears_the_end(BUDGET)
    }

    /// Whether Sōzu gives up, in HTTP/2, the one request that it sent on `connection`.
    fn hears_a_reset(&mut self, connection: usize) -> bool {
        let deadline = Instant::now() + BUDGET;
        let peer = &mut self.connections[connection];
        while peer.resets == 0 && Instant::now() < deadline {
            assert_eq!(peer.read(), None, "nothing more was asked");
            thread::sleep(PAUSE);
        }
        peer.resets == 1
    }

    /// Whether every connection of `range` is still open, once Sōzu had time to
    /// end it.
    fn keeps(&mut self, connections: impl IntoIterator<Item = usize>) -> bool {
        thread::sleep(SETTLE);
        let mut connections = connections.into_iter();
        connections.all(|one| !self.connections[one].hears_the_end(PAUSE))
    }
}

/// The body of the answer to `request`: no other answer has it.
fn body_for(request: &str) -> String {
    format!("the answer to {request}")
}

/// A worker with one cluster and one backend, that the test plays.
struct Stage {
    worker: Worker,
    front: SocketAddr,
    http: [Http; 2],
    backend: Backend,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [front, behind] = self.http;
        write!(f, "HTTP/{front:?} in front, HTTP/{behind:?} behind")
    }
}

const CLUSTER: &str = "cluster_0";
const BACKEND: &str = "cluster_0-0";

fn cluster(http: Http) -> Cluster {
    Cluster {
        http2: Some(http == Http::Two),
        ..Worker::default_cluster(CLUSTER)
    }
}

fn frontend(front: SocketAddr) -> RequestType {
    RequestType::AddHttpFrontend(Worker::default_http_frontend(CLUSTER, front))
}

fn backend_at(address: SocketAddr, max_connections: Option<u32>) -> RequestType {
    RequestType::AddBackend(AddBackend {
        max_connections,
        ..Worker::default_backend(CLUSTER, BACKEND, address, None)
    })
}

impl Stage {
    fn new(name: &str, http: [Http; 2]) -> Self {
        Self::with(name, http, 30)
    }

    fn with(name: &str, http: [Http; 2], back_timeout: u32) -> Self {
        Self::tuned(name, http, back_timeout, |_| ())
    }

    fn tuned(
        name: &str,
        http: [Http; 2],
        back_timeout: u32,
        tune: impl FnOnce(&mut ServerConfig),
    ) -> Self {
        let front = create_local_address();
        let (mut config, listeners, state) = Worker::empty_http_config(front);
        tune(&mut config);
        let worker = Worker::start_new_worker_owned(name, config, listeners, state);
        let back = create_local_address();
        let mut stage = Self {
            worker,
            front,
            http,
            backend: Backend::new(back, http[1]),
        };
        let listener = ListenerBuilder::new_http(front.into())
            .with_h2c_prior_knowledge(true)
            .with_back_timeout(Some(back_timeout))
            .to_http(None)
            .expect("a valid listener");
        stage.order(RequestType::AddHttpListener(listener));
        stage.order(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front.into(),
            proxy: ListenerType::Http.into(),
            from_scm: false,
        }));
        stage.order(RequestType::AddCluster(cluster(http[1])));
        stage.order(frontend(front));
        stage.order(backend_at(back, None));
        stage
    }

    /// Send an order and wait until the worker carried it out.
    fn order(&mut self, order: RequestType) -> Option<ContentType> {
        self.worker.send_proxy_request_type(order);
        loop {
            let response = self.worker.read_proxy_response().expect("a response");
            if response.id == self.worker.command_id.last {
                assert_eq!(response.status, 0, "{}", response.message);
                return response.content.and_then(|content| content.content_type);
            }
        }
    }

    fn client(&self) -> Client {
        let mut socket = TcpStream::connect(self.front).expect("a client connects");
        if self.http[0] == Http::Two {
            socket.write_all(H2_CLIENT_PREFACE).expect("the preface");
        }
        Client(Peer::new(socket, self.http[0]))
    }

    /// The request whose head comes first on a new connection, and not its end.
    #[track_caller]
    fn begun(&mut self) -> Asked {
        let connection = self.backend.connections.len();
        let deadline = Instant::now() + BUDGET;
        while self.backend.connections.len() == connection && Instant::now() < deadline {
            self.backend.accept();
            thread::sleep(PAUSE);
        }
        let peer = self.backend.connections.get_mut(connection);
        let Some(head) = peer.and_then(Peer::head) else {
            panic!("{self}: no request began");
        };
        Asked {
            connection,
            stream: head.stream,
            request: head.start,
        }
    }

    /// The next request that the backend gets.
    #[track_caller]
    fn asked(&mut self) -> Asked {
        let asked = self.backend.asked();
        let Some(asked) = asked else {
            panic!("{self}: the backend got no request");
        };
        asked
    }

    /// Give the cluster a second backend, which is returned, and `policy` to choose between
    /// the two, of weights `weights`.
    fn beside(&mut self, policy: LoadBalancingAlgorithms, weights: [i32; 2]) -> Backend {
        let first = self.backend.listener.local_addr().expect("an address");
        let second = create_local_address();
        let beside = Backend::new(second, self.http[1]);
        self.order(RequestType::AddCluster(Cluster {
            load_balancing: policy as i32,
            ..cluster(self.http[1])
        }));
        for (id, address, weight) in [
            (BACKEND, first, weights[0]),
            ("cluster_0-1", second, weights[1]),
        ] {
            self.order(RequestType::AddBackend(AddBackend {
                load_balancing_parameters: Some(LoadBalancingParams { weight }),
                ..Worker::default_backend(CLUSTER, id, address, None)
            }));
        }
        beside
    }

    /// The next request that either backend gets, and the rank of this backend.
    #[track_caller]
    fn asked_of(&mut self, beside: &mut Backend) -> (usize, Asked) {
        let deadline = Instant::now() + BUDGET;
        loop {
            for (rank, backend) in [&mut self.backend, &mut *beside].into_iter().enumerate() {
                if let Some(asked) = backend.asked_within(Duration::ZERO) {
                    return (rank, asked);
                }
            }
            assert!(Instant::now() < deadline, "{self}: nobody got a request");
        }
    }

    /// Answer `asked`, and have `client` read this answer and nothing else.
    #[track_caller]
    fn answer(&mut self, asked: &Asked, client: &mut Client) {
        self.backend.answer(asked);
        let wanted = ("200".to_owned(), body_for(&asked.request));
        assert_eq!(client.answer(), Some(wanted), "{self}");
    }

    /// Serve `request` to `client`. Returns the connection that it came on.
    #[track_caller]
    fn serve(&mut self, client: &mut Client, request: &str) -> usize {
        client.ask(request);
        let asked = self.asked();
        assert_eq!(asked.request, request, "{self}");
        self.answer(&asked, client);
        asked.connection
    }

    /// Have `client` read an answer whose status is `status`.
    #[track_caller]
    fn expect_status(&self, client: &mut Client, status: &str) {
        let answer = client.answer();
        let got = answer.as_ref().map(|(status, _)| status.as_str());
        assert_eq!(got, Some(status), "{self}: {answer:?}");
    }

    /// Wait until the worker counts `count` in `gauge`.
    #[track_caller]
    fn expect_gauge(&mut self, gauge: &str, count: u64) {
        let counted = wait_for_proxy_gauge(&mut self.worker, gauge, count);
        assert_eq!(counted, Some(count), "{self}: {gauge}");
    }

    /// Wait until the worker has `count` connections at rest.
    #[track_caller]
    fn expect_at_rest(&mut self, count: u64) {
        self.expect_gauge("backend.pool.idle", count);
    }

    /// Leave `count` connections at rest, and no client.
    fn fill(&mut self, count: usize) {
        let known = self.backend.connections.len();
        let mut clients: Vec<Client> = (0..count).map(|_| self.client()).collect();
        for client in &mut clients {
            client.ask("GET /fill");
        }
        let asked: Vec<Asked> = (0..count).map(|_| self.asked()).collect();
        for asked in &asked {
            self.backend.answer(asked);
        }
        for client in &mut clients {
            let answer = client.answer().map(|(status, _)| status);
            assert_eq!(answer.as_deref(), Some("200"), "{self}");
        }
        assert_eq!(self.backend.connections.len(), known + count, "{self}");
    }

    /// Have the worker close the sessions of the backend. Returns how many it closed, and
    /// how many it lets finish.
    #[track_caller]
    fn close_sessions(&mut self) -> [u64; 2] {
        let answer = self.order(RequestType::CloseSessions(CloseSessions {
            cluster_id: CLUSTER.to_owned(),
            backend_id: Some(BACKEND.to_owned()),
            ..Default::default()
        }));
        let Some(ContentType::ClosedSessions(closed)) = answer else {
            panic!("{self}: not the answer to CloseSessions");
        };
        [closed.closed, closed.draining]
    }

    /// Have the worker act on all that its peers did until now. That reached its sockets at
    /// once, and the worker hears of it in the turn that carries out the next order at the
    /// latest. It then reads what a new client wrote in the turn behind the one that accepts
    /// it, and the last order is for a turn behind both.
    fn catch_up(&mut self) {
        for _ in 0..3 {
            self.order(RequestType::Status(Status {}));
        }
    }

    /// Have the backend end `connections`, which are at rest. The worker first ends the
    /// turn in which it sent the last answer. Until then a client may have its answer and
    /// ask again, and the worker reads its request before it could hear that a connection
    /// ended.
    fn end_at_rest(&mut self, connections: impl IntoIterator<Item = usize>) {
        self.catch_up();
        for connection in connections {
            self.backend.end(connection);
        }
    }

    /// How many connections closed at rest: in all, and for `reason`.
    fn evicted(&mut self, reason: &str) -> [i64; 2] {
        let one = format!("backend.pool.evicted.{reason}");
        ["backend.pool.evicted", &one].map(|name| read_counter(&mut self.worker, name))
    }

    fn stop(mut self) {
        self.worker.hard_stop();
        assert!(self.worker.wait_for_server_stop());
    }
}

/// A client that asks once and says so leaves the connection to the next one: it ends
/// its side behind its request, or asks Sōzu to close. Sōzu then ends the session in the
/// pass that hands over the end of the answer.
///
/// TO SEE THIS RED: in `Mux::close` (`crates/proto/src/protocol/mux/mod.rs`), leave out
/// the call of `hear_out`. Each client that asks Sōzu to close comes on a connection of
/// its own.
#[test]
fn a_client_that_asks_once_leaves_the_connection() {
    for http in PAIRS {
        for ends_its_side in [true, false] {
            // Sōzu asks an HTTP/1.1 backend to close as well, and HTTP/2 has no such field.
            if !ends_its_side && http != [Http::One, Http::Two] {
                continue;
            }
            let mut stage = Stage::new("POOL-ONCE", http);
            for _ in 0..3 {
                let mut client = stage.client();
                let fields = [("Connection", "close")];
                client.ask_with("GET /once", if ends_its_side { &[] } else { &fields });
                if ends_its_side {
                    let ended = client.0.socket.shutdown(Shutdown::Write);
                    ended.expect("an open connection");
                }
                let asked = stage.asked();
                assert_eq!(
                    asked.connection, 0,
                    "{stage}, ends its side: {ends_its_side}"
                );
                stage.answer(&asked, &mut client);
                assert!(client.0.hears_the_end(BUDGET), "{stage}");
            }
            stage.stop();
        }
    }
}

/// A client gets the connection that another one gave back, while that one is
/// still there and once it left, and reads the answer to its own request.
///
/// TO SEE THIS RED: have `Mux::rest_backends`
/// (`crates/proto/src/protocol/mux/mod.rs`) return at once. The second client
/// comes on connection 1.
#[test]
fn a_client_gets_the_connection_that_another_one_gave_back() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-SHARED", http);
        let (mut first, mut second) = (stage.client(), stage.client());
        assert_eq!(stage.serve(&mut first, "GET /first"), 0);
        assert_eq!(stage.serve(&mut second, "GET /second"), 0, "{stage}");
        assert_eq!(stage.serve(&mut first, "POST /again"), 0, "{stage}");
        drop((first, second));
        let mut third = stage.client();
        assert_eq!(stage.serve(&mut third, "GET /third"), 0, "{stage}");
        let counts = ["backend.pool.hit", "backend.pool.miss"];
        let counts = counts.map(|name| read_counter(&mut stage.worker, name));
        assert_eq!(counts, [3, 1], "{stage}");
        // It is open and no client holds it.
        stage.expect_at_rest(1);
        stage.expect_gauge("backend.connections", 1);
        stage.stop();
    }
}

/// Two clients that wait for an answer have a connection each, whatever the
/// order of the answers, also when the backend speaks HTTP/2. Then both
/// connections are at rest, and the last one back serves first.
///
/// TO SEE THIS RED: have `IdlePool::check_out`
/// (`crates/proto/src/protocol/mux/idle_pool.rs`) take the first one back. The
/// last request comes on connection 1.
#[test]
fn two_clients_at_once_have_a_connection_each() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-TWO-CLIENTS", http);
        let (mut slow, mut fast) = (stage.client(), stage.client());
        slow.ask("GET /slow");
        let slow_one = stage.asked();
        fast.ask("GET /fast");
        let fast_one = stage.asked();
        assert_eq!([slow_one.connection, fast_one.connection], [0, 1]);
        stage.answer(&fast_one, &mut fast);
        stage.answer(&slow_one, &mut slow);
        assert_eq!(stage.serve(&mut fast, "GET /next"), 0, "{stage}");
        stage.stop();
    }
}

/// A client leaves in the middle of its answer. The rest of this answer comes
/// all the same, and the next client reads none of it. Sōzu still reads what a
/// client that ended its side waits for, and gives its session up at a reset.
///
/// TO SEE THIS RED: have `ConnectionH1::is_at_rest`
/// (`crates/proto/src/protocol/mux/h1.rs`) answer yes while a request is on the
/// connection.
#[test]
fn a_client_that_leaves_in_the_middle_of_an_answer_leaves_none_of_it() {
    for http in PAIRS {
        for resets in [false, true] {
            let mut stage = Stage::new("POOL-HALF-ANSWER", http);
            let mut first = stage.client();
            first.ask("GET /first");
            let asked = stage.asked();
            let [head, start, end] = stage.backend.response(&asked, "200", &[]);
            stage.backend.write(0, &[head, start].concat());
            assert!(first.0.head().is_some(), "{stage}: half of an answer");
            match resets {
                true => first.reset(),
                false => drop(first),
            }
            stage.catch_up();
            stage.backend.write(0, &end);
            let mut second = stage.client();
            let connection = stage.serve(&mut second, "GET /second");
            // An HTTP/1.1 connection cannot tell what is left of an answer.
            let is_new = connection == 1;
            assert!(is_new || !resets || http[1] == Http::Two, "{stage}");
            stage.stop();
        }
    }
}

/// A backend lets a request wait until `back_timeout` is over, and the client has its
/// 504. The next client does not ask on this connection, where the backend may be gone
/// without a word. Then the answer comes. Nobody reads it, but the backend is there: over
/// HTTP/2 the connection serves anybody again. Over HTTP/1.1 it was closed, and so it was
/// with the session of an HTTP/1.1 client, which a 504 ends.
///
/// TO SEE THIS RED: in `ConnectionH1::end_stream`
/// (`crates/proto/src/protocol/mux/h1.rs`), keep a backend connection that
/// never answered. In HTTP/2, have `Position::keep_unanswered`
/// (`crates/proto/src/protocol/mux/mod.rs`) return at once: the second client
/// comes on connection 0. Or have `Position::hear_backend` return at once: connection 0 never
/// comes to rest.
#[test]
fn an_answer_that_comes_behind_a_504_reaches_nobody() {
    for http in PAIRS {
        let mut stage = Stage::with("POOL-LATE-ANSWER", http, 1);
        let mut first = stage.client();
        assert_eq!(stage.serve(&mut first, "GET /first"), 0, "{stage}");
        first.ask("GET /late");
        let asked = stage.asked();
        assert_eq!(asked.connection, 0, "{stage}");
        stage.expect_status(&mut first, "504");
        let mut second = stage.client();
        assert_eq!(stage.serve(&mut second, "GET /second"), 1, "{stage}");

        let is_open = http == [Http::Two, Http::Two];
        let late = stage.backend.response(&asked, "200", &[]).concat();
        stage.backend.write(0, &late);
        stage.expect_at_rest(1 + u64::from(is_open));
        let mut third = stage.client();
        let connection = stage.serve(&mut third, "GET /third");
        assert_eq!(connection, usize::from(!is_open), "{stage}");
        if is_open {
            assert_eq!(stage.serve(&mut first, "GET /again"), 0, "{stage}");
        }
        stage.stop();
    }
}

/// An HTTP/2 client cancels a request. When its answer had begun, the backend is
/// there, and the next client gets the connection. When nothing had come, it
/// gets a new one, until the backend says something.
///
/// TO SEE THIS RED: have `Position::keep_unanswered`
/// (`crates/proto/src/protocol/mux/mod.rs`) return at once. The next client
/// comes on connection 0 after a request that had no answer. Or have
/// `Position::hear_backend` return at once: connection 0 never comes to rest.
#[test]
fn a_request_that_is_cancelled_before_its_answer_keeps_its_connection() {
    for is_answered in [true, false] {
        let mut stage = Stage::new("POOL-CANCEL", [Http::Two, Http::Two]);
        let (mut first, mut second) = (stage.client(), stage.client());
        assert_eq!(stage.serve(&mut first, "GET /first"), 0, "{stage}");
        first.ask("GET /cancelled");
        let asked = stage.asked();
        assert_eq!(asked.connection, 0, "{stage}");
        let [head, start, end] = stage.backend.response(&asked, "200", &[]);
        if is_answered {
            stage.backend.write(0, &head);
            assert!(first.0.head().is_some(), "{stage}");
        }
        first.cancel();
        assert!(stage.backend.hears_a_reset(0), "{stage}");
        stage.expect_at_rest(u64::from(is_answered));
        let connection = stage.serve(&mut second, "GET /second");
        assert_eq!(connection, usize::from(!is_answered), "{stage}");

        // What the backend had already sent when it heard of it.
        let rest = match is_answered {
            true => [start, end].concat(),
            false => [head, start, end].concat(),
        };
        stage.backend.write(0, &rest);
        stage.expect_at_rest(1 + u64::from(!is_answered));
        let mut third = stage.client();
        assert_eq!(stage.serve(&mut third, "GET /third"), 0, "{stage}");
        assert_eq!(stage.serve(&mut first, "GET /again"), 0, "{stage}");
        stage.stop();
    }
}

/// A backend answers a POST before the end of its body, and the client reads this answer.
/// As long as the rest of the body may come, the connection serves nobody else: the backend
/// would read the next request as the end of this body. Over HTTP/2 in front the client may
/// still send it, and the connection is for everybody once it did. Over HTTP/1.1 the session
/// ends with the answer. It gives up the stream of an HTTP/2 backend, whose connection goes
/// back, and closes that of an HTTP/1.1 backend.
///
/// TO SEE THIS RED: have `ConnectionH1::is_at_rest`
/// (`crates/proto/src/protocol/mux/h1.rs`) answer yes while a request is on the
/// connection.
#[test]
fn a_connection_whose_request_has_no_end_serves_no_other() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-EARLY-ANSWER", http);
        let (mut first, mut second) = (stage.client(), stage.client());
        first.begin("POST /early", &[], 1);
        let asked = stage.begun();
        assert_eq!((asked.connection, &*asked.request), (0, "POST /early"));
        stage.answer(&asked, &mut first);
        let may_end = http[0] == Http::Two;
        if !may_end {
            assert!(first.0.hears_the_end(BUDGET), "{stage}");
        }
        let is_back = http == [Http::One, Http::Two];
        stage.expect_at_rest(u64::from(is_back));
        let connection = stage.serve(&mut second, "GET /second");
        assert_eq!(connection, usize::from(!is_back), "{stage}");

        if may_end {
            first.finish(1);
            let whole = stage.backend.connections[0].message();
            let whole = whole.map(|message| (message.start, message.body));
            let wanted = ("POST /early".to_owned(), BODY.to_owned());
            assert_eq!(whole, Some(wanted), "{stage}");
            stage.expect_at_rest(2);
            assert_eq!(stage.serve(&mut second, "GET /third"), 0, "{stage}");
        } else if http[1] == Http::One {
            assert!(stage.backend.connections[0].is_over, "{stage}");
        }
        stage.stop();
    }
}

/// One of two backends says nothing to a request, which its client cancels, or for which it
/// gets a 504. The policy of the cluster chooses a backend for each of the next requests of
/// this client all the same, as for those of anybody: with `ROUND_ROBIN`, the one that
/// says nothing gets every other one of them, not all.
///
/// TO SEE THIS RED: in `Router::decide_after_gate`
/// (`crates/proto/src/protocol/mux/router.rs`), take `Tie::Unheard` for `Tie::Client`. The
/// silent backend gets the four requests.
#[test]
fn a_client_that_had_no_answer_is_balanced_as_any_other() {
    for cancels in [true, false] {
        let http = [Http::Two, Http::Two];
        let mut stage = Stage::with("POOL-UNANSWERED", http, if cancels { 30 } else { 1 });
        let mut beside = stage.beside(LoadBalancingAlgorithms::RoundRobin, [1, 1]);
        let mut client = stage.client();
        client.ask("GET /lost");
        let (silent, _) = stage.asked_of(&mut beside);
        match cancels {
            true => {
                client.cancel();
                let backend = [&mut stage.backend, &mut beside].into_iter().nth(silent);
                assert!(backend.is_some_and(|it| it.hears_a_reset(0)));
            }
            false => stage.expect_status(&mut client, "504"),
        }
        let mut reached = [0; 2];
        for number in 0..4 {
            client.ask(&format!("GET /{number}"));
            let (rank, asked) = stage.asked_of(&mut beside);
            assert_eq!(asked.request, format!("GET /{number}"), "{stage}");
            reached[rank] += 1;
        }
        assert_eq!(reached, [2, 2], "cancels: {cancels}, {silent} is silent");
        stage.stop();
    }
}

/// When what the backend sends for nobody comes.
#[derive(Clone, Copy, Debug)]
enum Extra {
    /// In one write with an answer.
    BehindTheAnswer,
    /// While the connection is at rest.
    AtRest,
    /// Just before the next request.
    BeforeTheRequest,
}

/// A backend sends one answer more than it was asked. Nobody reads it: the
/// connection ends, and the next request gets a new one.
///
/// TO SEE THIS RED: have `IdleBackends::look_at`
/// (`crates/proto/src/protocol/mux/idle_backends.rs`) keep a connection where
/// something came. The next client reads "the answer to GET /nothing".
#[test]
fn an_answer_that_nobody_asked_for_ends_the_connection() {
    for http in PAIRS {
        for extra in [
            Extra::BehindTheAnswer,
            Extra::AtRest,
            Extra::BeforeTheRequest,
        ] {
            let mut stage = Stage::new("POOL-ONE-ANSWER-MORE", http);
            let (mut first, mut second) = (stage.client(), stage.client());
            first.ask("GET /first");
            let asked = stage.asked();
            let more = stage.backend.answer_to_nobody(&asked);
            if let Extra::BehindTheAnswer = extra {
                let answer = stage.backend.response(&asked, "200", &[]).concat();
                stage.backend.write(0, &[answer, more].concat());
                let answer = first.answer().map(|(_, body)| body);
                assert_eq!(answer, Some(body_for("GET /first")), "{stage} {extra:?}");
            } else {
                stage.answer(&asked, &mut first);
                stage.expect_at_rest(1);
                stage.backend.write(0, &more);
            }
            if let Extra::AtRest = extra {
                assert!(stage.backend.hears_the_end(0), "{stage} {extra:?}");
                let counts = cluster_counts(&mut stage.worker, &["backend.unsolicited_data"]);
                assert_eq!(counts, [i64::from(http[1] == Http::One)], "{stage}");
            }
            let connection = stage.serve(&mut second, "POST /second");
            assert_eq!(connection, 1, "{stage} {extra:?}");
            stage.stop();
        }
    }
}

/// The errors that a backend answers on a connection of somebody else count for its
/// cluster, as those on a new connection do. The session never opened one itself.
///
/// TO SEE THIS RED: in `Mux::connect_to_backend`
/// (`crates/proto/src/protocol/mux/mod.rs`), name the cluster of the backend
/// (`BackendRegistry::bind_cluster`) only before `Mux::dial_backend`. Or have
/// `RegistrySelector::select` leave out what the cluster observes.
#[test]
fn an_error_on_a_connection_at_rest_counts_for_the_cluster() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-PASSIVE", http);
        stage.order(RequestType::AddCluster(Cluster {
            observe: Some(ObserveMode::Layer7 as i32),
            ..cluster(http[1])
        }));
        stage.fill(1);
        let mut client = stage.client();
        client.ask("GET /fails");
        let asked = stage.asked();
        assert_eq!(asked.connection, 0, "{stage}");
        stage.backend.answer_with(&asked, "500", &[]);
        stage.expect_status(&mut client, "500");
        let counts = cluster_counts(&mut stage.worker, &[PASSIVE_ERRORS_LAYER7]);
        assert_eq!(counts, [1], "{stage}");
        stage.stop();
    }
}

/// NTLM and Negotiate prove who the client is once, for the connection: the
/// backend then takes all that comes on it for this client. So the connection
/// never serves another one, whether the client named the scheme or the backend
/// asked for it, and ends with its client. With Basic each request has its own
/// proof, and the connection is for everybody.
///
/// TO SEE THIS RED: in `Mux::rest_backends`
/// (`crates/proto/src/protocol/mux/mod.rs`), return the connections that are
/// private too. The second client comes on connection 0.
#[test]
fn a_connection_that_a_client_authenticated_serves_no_other() {
    type Fields = &'static [(&'static str, &'static str)];
    let cases: [(Fields, &str, Fields, bool); 5] = [
        (&[("Authorization", "NTLM TlRM")], "200", &[], true),
        (&[("Authorization", "negotiate YIIK")], "200", &[], true),
        (&[], "401", &[("WWW-Authenticate", "NTLM")], true),
        (
            &[],
            "401",
            &[("WWW-Authenticate", "Basic realm=\"x\", NEGOTIATE")],
            true,
        ),
        (
            &[("Authorization", "Basic dTpw")],
            "401",
            &[("WWW-Authenticate", "Basic realm=\"ntlm\"")],
            false,
        ),
    ];
    for http in PAIRS {
        for (sent, status, received, is_private) in cases {
            let mut stage = Stage::new("POOL-AUTHENTICATED", http);
            let (mut first, mut second) = (stage.client(), stage.client());
            first.ask_with("GET /first", sent);
            let asked = stage.asked();
            stage.backend.answer_with(&asked, status, received);
            stage.expect_status(&mut first, status);
            let connection = stage.serve(&mut second, "GET /second");
            let wanted = usize::from(is_private);
            assert_eq!(connection, wanted, "{stage}: {sent:?} {received:?}");
            assert_eq!(stage.serve(&mut first, "GET /again"), 0, "{stage}");
            drop(first);
            if is_private {
                assert!(stage.backend.hears_the_end(0), "{stage}: {sent:?}");
            } else {
                assert!(stage.backend.keeps([0]), "{stage}");
            }
            stage.stop();
        }
    }
}

/// A backend ends a connection at rest, and a request comes at the same time.
/// The worker hears both in one turn, or the end first: the request goes on
/// another connection, so even a POST is served. It has no way to know of an end
/// that it did not hear yet, as in the turn that served the last answer: a
/// request that comes that soon may be lost with its connection.
///
/// TO SEE THIS RED: have `IdleBackends::look_at`
/// (`crates/proto/src/protocol/mux/idle_backends.rs`) keep a connection whose
/// backend hung up.
#[test]
fn a_request_that_comes_with_the_end_of_a_connection_at_rest_is_served() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-END-AND-REQUEST", http);
        let mut client = stage.client();
        for round in 0..20 {
            assert_eq!(stage.serve(&mut client, "GET /before"), round, "{stage}");
            stage.end_at_rest([round]);
            assert_eq!(stage.serve(&mut client, "POST /with"), round + 1, "{stage}");
        }
        stage.stop();
    }
}

/// The backend restarts while 25 connections to it are at rest. The next
/// request gets a new connection at once.
///
/// TO SEE THIS RED: have `IdleBackends::look_at`
/// (`crates/proto/src/protocol/mux/idle_backends.rs`) keep a connection whose
/// backend hung up.
#[test]
fn a_backend_that_restarts_leaves_no_dead_connection() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-RESTART", http);
        stage.fill(25);
        stage.end_at_rest(0..25);
        let mut client = stage.client();
        assert_eq!(stage.serve(&mut client, "POST /after"), 25, "{stage}");
        assert_eq!(read_counter(&mut stage.worker, "backend.pool.hit"), 0);
        assert!((0..25).all(|one| stage.backend.hears_the_end(one)));
        stage.stop();
    }
}

/// 25 connections at rest end as soon as a request comes on them, all that the
/// backend may have. A GET fails on one of them, then goes on a new connection,
/// not on the next one at rest. A POST that fails is answered 502, and the
/// backend never sees it twice. Over HTTP/2, Sōzu sends no request twice, unless
/// a GOAWAY says that the backend did not take it.
///
/// TO SEE THIS RED: in `Mux::connect_to_backend`
/// (`crates/proto/src/protocol/mux/mod.rs`), take a connection at rest at each
/// attempt.
#[test]
fn a_request_fails_on_one_connection_at_rest_at_most() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-DEAD", http);
        let address = stage.backend.listener.local_addr().expect("an address");
        stage.order(backend_at(address, Some(25)));
        stage.fill(25);

        let mut client = stage.client();
        client.ask("GET /get");
        let died = stage.asked();
        assert!(died.connection < 25, "{stage}");
        stage.backend.end(died.connection);
        if http[1] == Http::One {
            let again = stage.asked();
            assert_eq!(again.request, "GET /get", "{stage}");
            assert_eq!(again.connection, 25, "{stage}: a new connection");
            stage.answer(&again, &mut client);
        } else {
            stage.expect_status(&mut client, "502");
        }

        // A 502 ends the connection of its client.
        let mut client = stage.client();
        client.ask("POST /post");
        let died = stage.asked();
        assert_eq!(died.request, "POST /post", "{stage}");
        stage.backend.end(died.connection);
        stage.expect_status(&mut client, "502");
        let again = stage.backend.asked_within(SETTLE);
        assert!(again.is_none(), "{stage}: {again:?}");
        stage.stop();
    }
}

/// The same for the connections that a client keeps for itself, as an HTTP/2 client can
/// have several: a GET that fails on one goes on a new connection, not on another one of
/// his. He takes another one of them only when the backend may have no more.
///
/// TO SEE THIS RED: in `Router::decide_after_gate`
/// (`crates/proto/src/protocol/mux/router.rs`), look at the connections of the client at
/// each attempt.
#[test]
fn a_request_fails_on_one_connection_of_its_client_at_most() {
    for cap in [None, Some(2)] {
        let mut stage = Stage::new("POOL-OWN-DEAD", [Http::Two, Http::One]);
        let mut client = stage.client();
        let credentials = [("authorization", "NTLM TlRMTVNTUAAB")];
        for _ in 0..3 {
            client.ask_with("GET /own", &credentials);
        }
        let asked: Vec<Asked> = (0..3).map(|_| stage.asked()).collect();
        for asked in &asked {
            stage.answer(asked, &mut client);
        }
        if cap.is_some() {
            let address = stage.backend.listener.local_addr().expect("an address");
            stage.order(backend_at(address, cap));
        }

        client.ask("GET /again");
        let died = stage.asked();
        assert!(died.connection < 3, "{stage}: one of his");
        stage.backend.end(died.connection);
        let again = stage.asked();
        assert_eq!(again.request, "GET /again", "{stage}");
        assert_ne!(again.connection, died.connection, "{stage}");
        assert_eq!(again.connection < 3, cap.is_some(), "{stage}: {again:?}");
        stage.answer(&again, &mut client);
        stage.stop();
    }
}

/// A backend may have one connection. While it is at rest the next client gets
/// it, and while it serves the next client gets a 503. A cap that an order
/// lowers under the number of connections at rest refuses nobody either: they
/// make room for it.
///
/// TO SEE THIS RED: have `Backend::has_request_room`
/// (`crates/proto/src/backends.rs`) count the connections at rest. The second
/// client gets a 503.
#[test]
fn connections_at_rest_do_not_fill_a_cap() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-CAP", http);
        let address = stage.backend.listener.local_addr().expect("an address");
        stage.order(backend_at(address, Some(1)));
        let (mut first, mut second) = (stage.client(), stage.client());
        assert_eq!(stage.serve(&mut first, "GET /first"), 0);
        second.ask("GET /second");
        let asked = stage.asked();
        assert_eq!(asked.connection, 0, "{stage}");
        first.ask("GET /too-many");
        stage.expect_status(&mut first, "503");
        stage.answer(&asked, &mut second);

        stage.order(backend_at(address, Some(4)));
        drop((first, second));
        let mut client = stage.client();
        client.ask("GET /held");
        let held = stage.asked();
        stage.fill(3);
        stage.answer(&held, &mut client);
        stage.order(backend_at(address, Some(1)));
        let served = stage.serve(&mut client, "GET /under-the-new-cap");
        assert_eq!(served, 0, "{stage}: the last one back");
        for connection in 1..4 {
            assert!(stage.backend.hears_the_end(connection), "{stage}");
        }
        assert_eq!(stage.evicted("over_cap"), [3, 3], "{stage}");
        assert!(stage.backend.keeps([0]), "{stage}");
        stage.stop();
    }
}

/// An order lowers the cap of a backend while it serves two clients. Both get their
/// answer. The first connection to come back closes, since the other one fills the cap,
/// and that one stays.
///
/// TO SEE THIS RED: in `Mux::rest_backends` (`crates/proto/src/protocol/mux/mod.rs`),
/// give no limit to the pool.
#[test]
fn a_connection_that_comes_back_above_a_lowered_cap_closes() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-LOWERED-CAP", http);
        let address = stage.backend.listener.local_addr().expect("an address");
        let (mut first, mut second) = (stage.client(), stage.client());
        first.ask("GET /first");
        let of_first = stage.asked();
        second.ask("GET /second");
        let of_second = stage.asked();
        assert_eq!([of_first.connection, of_second.connection], [0, 1]);
        stage.order(backend_at(address, Some(1)));
        stage.answer(&of_first, &mut first);
        assert!(stage.backend.hears_the_end(0), "{stage}");
        stage.answer(&of_second, &mut second);
        assert!(stage.backend.keeps([1]), "{stage}");
        assert_eq!(stage.serve(&mut first, "GET /again"), 1, "{stage}");
        stage.stop();
    }
}

/// How the backend of a connection at rest goes away.
#[derive(Clone, Copy, Debug)]
enum Gone {
    Removed,
    /// Removed and added again, at the same address.
    AddedAgain,
    /// Another address for the same name.
    Moved,
    /// The cluster is removed, then added again with its backend.
    ClusterAddedAgain,
    /// An operator closes the sessions of the backend.
    SessionsClosed,
}

/// A connection at rest ends with the place of its backend in the
/// configuration, and the next request gets a connection to what is there now.
///
/// TO SEE THIS RED: drop the calls of `IdleBackends::tend` and
/// `IdleBackends::close_targets` from `crates/proto/src/server.rs`.
#[test]
fn a_connection_at_rest_ends_when_an_order_removes_its_backend() {
    for http in PAIRS {
        for gone in [
            Gone::Removed,
            Gone::AddedAgain,
            Gone::Moved,
            Gone::ClusterAddedAgain,
            Gone::SessionsClosed,
        ] {
            let mut stage = Stage::new("POOL-REMOVED", http);
            stage.fill(3);
            let address = stage.backend.listener.local_addr().expect("an address");
            let elsewhere = create_local_address();
            let removal = RequestType::RemoveBackend(RemoveBackend {
                cluster_id: CLUSTER.to_owned(),
                backend_id: BACKEND.to_owned(),
                address: address.into(),
            });
            match gone {
                Gone::Removed => {
                    stage.order(removal);
                }
                Gone::AddedAgain => {
                    stage.order(removal);
                    stage.order(backend_at(address, None));
                }
                Gone::Moved => {
                    stage.order(backend_at(elsewhere, None));
                    stage.order(removal);
                }
                Gone::ClusterAddedAgain => {
                    stage.order(RequestType::RemoveCluster(CLUSTER.to_owned()));
                    stage.order(removal);
                    stage.order(RequestType::AddCluster(cluster(http[1])));
                    stage.order(frontend(stage.front));
                    stage.order(backend_at(address, None));
                }
                Gone::SessionsClosed => {
                    // They are connections of no session.
                    assert_eq!(stage.close_sessions(), [0, 0], "{stage}");
                }
            }
            for connection in 0..3 {
                let heard = stage.backend.hears_the_end(connection);
                assert!(heard, "{stage} {gone:?}: connection {connection}");
            }
            let reason = match gone {
                Gone::SessionsClosed => "ordered",
                _ => "removed",
            };
            assert_eq!(stage.evicted(reason), [3, 3], "{stage} {gone:?}");
            let mut client = stage.client();
            match gone {
                Gone::Removed => {
                    client.ask("GET /nowhere");
                    stage.expect_status(&mut client, "503");
                }
                Gone::Moved => {
                    stage.backend = Backend::new(elsewhere, http[1]);
                    assert_eq!(stage.serve(&mut client, "GET /moved"), 0, "{stage}");
                }
                _ => assert_eq!(stage.serve(&mut client, "GET /again"), 3, "{stage}"),
            }
            stage.stop();
        }
    }
}

/// An operator closes the sessions of the backend while one waits for its answer. It gets
/// it, and its connection ends with it: whoever empties the backend wants to see it gone.
///
/// TO SEE THIS RED: in `Mux::shutting_down` (`crates/proto/src/protocol/mux/mod.rs`), do
/// not set `BackendRegistry::keeps_connections`.
#[test]
fn a_session_that_is_ordered_to_end_takes_its_connection_along() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-ORDERED-TO-END", http);
        let mut client = stage.client();
        client.ask("GET /last");
        let asked = stage.asked();
        assert_eq!(stage.close_sessions(), [0, 1], "{stage}");
        stage.answer(&asked, &mut client);
        // An HTTP/2 session lasts a while longer, for a client that stays.
        drop(client);
        assert!(stage.backend.hears_the_end(asked.connection), "{stage}");
        let mut next = stage.client();
        assert_eq!(stage.serve(&mut next, "GET /next"), 1, "{stage}");
        stage.stop();
    }
}

/// A connection stays at rest for `back_timeout`, a second here, then ends.
///
/// TO SEE THIS RED: drop the call of `IdleBackends::tend` from
/// `crates/proto/src/server.rs`.
#[test]
fn a_connection_at_rest_ends_after_back_timeout() {
    for http in PAIRS {
        let mut stage = Stage::with("POOL-EXPIRY", http, 1);
        let mut client = stage.client();
        stage.serve(&mut client, "GET /first");
        let started = Instant::now();
        assert!(stage.backend.hears_the_end(0), "{stage}");
        let rested = started.elapsed();
        let expected = Duration::from_millis(800)..Duration::from_secs(3);
        assert!(expected.contains(&rested), "{stage}: {rested:?}");
        assert_eq!(stage.serve(&mut client, "GET /second"), 1, "{stage}");
        stage.stop();
    }
}

/// An HTTP/2 backend speaks on a connection that serves nobody. Its PING is
/// answered, and the connection still serves. Once it says goodbye, the
/// connection ends, and the next request gets another.
///
/// TO SEE THIS RED: have `IdleBackends::look_at`
/// (`crates/proto/src/protocol/mux/idle_backends.rs`) close an HTTP/2 connection
/// where something came, or leave what came unread.
#[test]
fn an_http2_backend_that_speaks_to_nobody_is_heard() {
    for front in [Http::One, Http::Two] {
        let mut stage = Stage::new("POOL-HTTP2-AT-REST", [front, Http::Two]);
        stage.fill(1);
        stage.backend.write(0, &H2Frame::ping([7; 8]).encode());
        let deadline = Instant::now() + BUDGET;
        while stage.backend.connections[0].pings_answered == 0 && Instant::now() < deadline {
            assert!(stage.backend.asked_within(PAUSE).is_none());
        }
        assert_eq!(stage.backend.connections[0].pings_answered, 1, "{stage}");
        let mut client = stage.client();
        assert_eq!(stage.serve(&mut client, "GET /first"), 0, "{stage}");
        let goodbye = H2Frame::goaway(3, H2_ERROR_NO_ERROR).encode();
        stage.backend.write(0, &goodbye);
        assert!(stage.backend.hears_the_end(0), "{stage}");
        assert_eq!(stage.serve(&mut client, "POST /second"), 1, "{stage}");
        stage.stop();
    }
}

/// A worker stops while ten connections are at rest and a client waits for its
/// answer. The client gets it, the worker does not wait for the connections, and
/// ends them.
///
/// TO SEE THIS RED: count `Protocol::IdleBackends` among the sessions that
/// `Worker::shut_down_sessions` (`crates/proto/src/server.rs`) waits for.
#[test]
fn a_soft_stop_ends_the_connections_at_rest() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-SOFT-STOP", http);
        let mut client = stage.client();
        client.ask("GET /held");
        let held = stage.asked();
        stage.fill(10);
        stage.worker.soft_stop();
        stage.catch_up();
        stage.answer(&held, &mut client);
        // One that speaks HTTP/2 and stays has five seconds to leave.
        drop(client);
        let started = Instant::now();
        let mut backend = stage.backend;
        assert!(stage.worker.wait_for_server_stop());
        assert!(started.elapsed() < BUDGET, "{:?}", started.elapsed());
        assert!((0..11).all(|connection| backend.hears_the_end(connection)));
    }
}

/// Two clients began to speak before a soft stop, and neither asked anything whole. While
/// they may, the connections at rest stay: one asks, and its request comes on one of them.
/// The other one, over HTTP/1.1, says no more, and the worker leaves without it after two
/// seconds (`Worker::first_request_by`, `crates/proto/src/server.rs`), with every
/// connection.
///
/// TO SEE THIS RED: in `Worker::shut_down_sessions` (`crates/proto/src/server.rs`), close
/// the connections at rest in each pass.
#[test]
fn a_first_request_during_a_soft_stop_gets_a_connection_at_rest() {
    /// The two seconds, and some passes of the soft stop.
    const LATEST: Duration = Duration::from_secs(3);
    for http in PAIRS {
        let mut stage = Stage::new("POOL-SOFT-STOP-FIRST", http);
        stage.fill(3);
        let mut client = stage.client();
        let mut mute = TcpStream::connect(stage.front).expect("a client connects");
        // A client of HTTP/2 has sent its preface.
        let (begins, asks) = match http[0] {
            Http::One => ("GET", " /first"),
            Http::Two => ("", "GET /first"),
        };
        client.0.write(begins.as_bytes());
        mute.write_all(b"GET").expect("it is sent");
        stage.catch_up();
        stage.worker.soft_stop();
        let started = Instant::now();
        assert!(stage.backend.keeps(0..3), "{stage}: somebody may ask");
        client.ask(asks);
        let asked = stage.asked();
        assert!(asked.connection < 3, "{stage}: a connection at rest");
        stage.answer(&asked, &mut client);
        drop(client);

        let mut backend = stage.backend;
        assert!(stage.worker.wait_for_server_stop(), "{http:?}");
        let took = started.elapsed();
        assert!(took < LATEST, "{http:?}: {took:?}");
        assert!((0..3).all(|connection| backend.hears_the_end(connection)));
    }
}

/// An upgrade gives the clients to a new worker while ten connections of the old
/// one are at rest. The old one ends them and stops, and the new one opens its
/// own.
#[test]
fn an_upgrade_ends_the_connections_at_rest_of_the_old_worker() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-UPGRADE", http);
        stage.fill(10);
        let new = stage.worker.upgrade("POOL-UPGRADE-NEW");
        let old = std::mem::replace(&mut stage.worker, new);
        let mut client = stage.client();
        assert_eq!(stage.serve(&mut client, "GET /upgraded"), 10, "{stage}");
        assert!(old.wait_for_server_stop(), "{stage}");
        assert!((0..10).all(|connection| stage.backend.hears_the_end(connection)));
        assert_eq!(stage.serve(&mut client, "GET /again"), 10, "{stage}");
        stage.stop();
    }
}

/// Connections at rest hold no buffer, and the gauges still count them as
/// connections to the backend.
///
/// TO SEE THIS RED: in `ConnectionH2::release_buffer`
/// (`crates/proto/src/protocol/mux/h2.rs`), keep the buffer.
#[test]
fn a_connection_at_rest_holds_no_buffer() {
    for http in PAIRS {
        let mut stage = Stage::new("POOL-BUFFERS", http);
        stage.fill(10);
        for (gauge, wanted) in [("backend.connections", 10), ("buffer.in_use", 0)] {
            let value = wait_for_proxy_gauge(&mut stage.worker, gauge, wanted);
            assert_eq!(value, Some(wanted), "{stage}: {gauge}");
        }
        assert!(stage.backend.keeps(0..10), "{stage}");
        stage.stop();
    }
}

/// A worker has the buffers of one exchange with an HTTP/2 backend, and no more. The one
/// that the connection to the backend reads into is free again once the exchange is over,
/// whether the connection is a new one or was at rest.
///
/// TO SEE THIS RED: in `Mux::connect_to_backend` (`crates/proto/src/protocol/mux/mod.rs`),
/// drop `buffer` behind the dial.
#[test]
fn the_last_buffer_serves_a_connection_to_an_http2_backend() {
    // Two for the exchange, one for the connection behind, and one for the client when it
    // speaks HTTP/2 too.
    for (http, buffers) in [([Http::One, Http::Two], 3), ([Http::Two, Http::Two], 4)] {
        let mut stage = Stage::tuned("POOL-LAST-BUFFER", http, 30, |config| {
            config.min_buffers = buffers;
            config.max_buffers = buffers;
        });
        for request in ["GET /dialed", "GET /at-rest", "POST /at-rest"] {
            let mut client = stage.client();
            assert_eq!(stage.serve(&mut client, request), 0, "{stage}: {request}");
            drop(client);
            let in_use = wait_for_proxy_gauge(&mut stage.worker, "buffer.in_use", 0);
            assert_eq!(in_use, Some(0), "{stage}: {request}");
        }
        stage.stop();
    }
}

/// What a client that keeps its connection sends, one request after the other.
const REQUESTS: usize = 400;

/// How many of [`REQUESTS`] of one client reach each of two backends, whose
/// weights are 70 and 30, and how many connections each of them accepted.
fn share_of_each(name: &str, http: [Http; 2], policy: LoadBalancingAlgorithms) -> [[usize; 2]; 2] {
    let mut stage = Stage::new(name, http);
    let mut beside = stage.beside(policy, [70, 30]);
    let mut client = stage.client();
    let mut reached = [0; 2];
    for number in 0..REQUESTS {
        let request = format!("GET /{number}");
        client.ask(&request);
        let (chosen, asked) = stage.asked_of(&mut beside);
        assert_eq!(asked.request, request, "{stage}");
        [&mut stage.backend, &mut beside][chosen].answer(&asked);
        let wanted = ("200".to_owned(), body_for(&request));
        assert_eq!(client.answer(), Some(wanted), "{stage}");
        reached[chosen] += 1;
    }
    let opened = [&stage.backend, &beside].map(|backend| backend.connections.len());
    println!("{policy:?}, {stage}: {reached:?} requests, on {opened:?} connections");
    stage.stop();
    [reached, opened]
}

/// The policy of the cluster chooses a backend for each request, also for those of
/// a client that keeps its connection: `ROUND_ROBIN` gives two backends of weight
/// 70 and 30 their exact share of each hundred. The worker has one connection to
/// each, since the requests come one after the other.
///
/// TO SEE THIS RED: give back no connection (`Mux::rest_backends`,
/// `crates/proto/src/protocol/mux/mod.rs`) and take each one for a private one
/// (`Router::decide_after_gate`, `crates/proto/src/protocol/mux/router.rs`). As
/// before the pool, all 400 requests reach one backend.
#[test]
fn round_robin_shares_the_requests_of_one_connection() {
    for http in PAIRS {
        let policy = LoadBalancingAlgorithms::RoundRobin;
        let [reached, opened] = share_of_each("POOL-ROUND-ROBIN", http, policy);
        assert_eq!(reached, [280, 120], "{http:?}");
        assert_eq!(opened, [1, 1], "{http:?}");
    }
}

/// The same with `RANDOM`, which draws the backend of each request on its own. The
/// one of weight 30 then gets 120 requests of 400 on average, and more than half of
/// that. It gets less than the other one. Each bound fails for fewer than one client
/// in 10^10 (Chernoff's bound), when a client that stays on one backend always fails
/// one of them.
#[test]
fn random_shares_the_requests_of_one_connection() {
    for http in PAIRS {
        let policy = LoadBalancingAlgorithms::Random;
        let [reached, opened] = share_of_each("POOL-RANDOM", http, policy);
        let [more, less] = reached;
        assert!(60 < less && less < more, "{http:?}: {reached:?}");
        assert_eq!(opened, [1, 1], "{http:?}");
    }
}
