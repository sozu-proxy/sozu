//! One side of a connection, in the clear or over TLS.

use std::{
    cell::RefCell,
    fmt,
    io::{self, ErrorKind},
    rc::Rc,
};

use futures::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use moonpool_core::{LocalNetworkProvider, LocalProviders};
use rustls::{AlertDescription, Error, ProtocolVersion};
use sozu_sim::tls::{TlsClient, TlsServer};

use super::{PAUSES, Side, Stream, World};
use crate::{
    certificates::Certificate,
    scenario::{Goodbye, Pace, Tls},
};

/// The first byte of a connection that begins with a ClientHello (RFC 8446 §5.1).
pub(super) const HANDSHAKE: u8 = 22;

/// What both halves of a connection know of its TLS, `None` in the clear.
type Session = Option<Rc<RefCell<Peer>>>;

/// One end of a session of TLS.
enum Peer {
    Client(TlsClient),
    /// A backend, for a client that the worker lets through or for a probe.
    Server(TlsServer),
}

impl Peer {
    fn client(&mut self) -> &mut TlsClient {
        match self {
            Peer::Client(client) => client,
            Peer::Server(_) => panic!("only a client does that"),
        }
    }

    fn is_ready(&self) -> bool {
        match self {
            Peer::Client(client) => client.is_ready(),
            Peer::Server(server) => server.is_ready(),
        }
    }

    fn say(&mut self, bytes: &[u8]) {
        match self {
            Peer::Client(client) => client.say(bytes),
            Peer::Server(server) => server.say(bytes),
        }
    }

    fn end(&mut self) {
        match self {
            Peer::Client(client) => client.end(),
            Peer::Server(server) => server.end(),
        }
    }

    fn take_outgoing(&mut self) -> Vec<u8> {
        match self {
            Peer::Client(client) => {
                let records = client.outgoing().to_vec();
                client.left(records.len());
                records
            }
            Peer::Server(server) => server.take_outgoing(),
        }
    }

    fn hear(&mut self, wire: &[u8]) -> Result<Vec<u8>, Error> {
        match self {
            Peer::Client(client) => client.hear(wire),
            Peer::Server(server) => server.hear(wire),
        }
    }

    fn is_told_the_end(&mut self) -> bool {
        match self {
            Peer::Client(client) => client.is_told_the_end(),
            Peer::Server(server) => server.is_told_the_end(),
        }
    }
}

/// Reads one side of a connection, with pauses.
pub(super) struct Ear<'a, P: LocalProviders> {
    pub world: &'a World<P>,
    pub pace: Pace,
    pub side: Side,
    half: ReadHalf<Stream<P>>,
    session: Session,
    since_pause: usize,
    pauses: usize,
    buffer: Vec<u8>,
    /// What the last records held.
    plain: Vec<u8>,
    /// The same, for those that came with the end of the handshake.
    early: Vec<u8>,
}

/// Writes the other one.
pub(super) struct Mouth<P: LocalProviders> {
    half: WriteHalf<Stream<P>>,
    session: Session,
    goodbye: Goodbye,
}

/// How the other side ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    End,
    /// The end of a stream of TLS that nobody announced with a `close_notify`.
    Cut,
    Reset,
    /// An alert of TLS that ends the connection.
    Alert(AlertDescription),
}

impl fmt::Display for Ending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ending::End => f.write_str("the end of the stream"),
            Ending::Cut => f.write_str("the end of the stream, that nobody announced"),
            Ending::Reset => f.write_str("a reset"),
            Ending::Alert(alert) => write!(f, "the alert {alert:?}"),
        }
    }
}

/// Both sides of `stream`, in the clear.
pub(super) fn open<P: LocalProviders>(
    world: &World<P>,
    side: Side,
    stream: Stream<P>,
    pace: Pace,
) -> (Ear<'_, P>, Mouth<P>) {
    let (read, write) = stream.split();
    let ear = Ear {
        world,
        pace,
        side,
        half: read,
        session: None,
        since_pause: 0,
        pauses: 0,
        buffer: vec![0; 16 * 1024],
        plain: Vec::new(),
        early: Vec::new(),
    };
    let mouth = Mouth {
        half: write,
        session: None,
        goodbye: Goodbye::Nothing,
    };
    (ear, mouth)
}

/// Connect a client to the worker. It says `first`, then it goes through the handshake of
/// `tls`. The log has why it gives nothing.
pub(super) async fn reach<'a, P: LocalProviders>(
    world: &'a World<P>,
    who: &str,
    pace: Pace,
    first: &[u8],
    tls: Option<&Tls>,
) -> Option<(Ear<'a, P>, Mouth<P>)> {
    let front = world.places.front.to_string();
    let stream = match world.providers.network().connect(&front).await {
        Ok(stream) => stream,
        Err(error) => {
            world.fail(who, format!("cannot connect: {:?}", error.kind()));
            return None;
        }
    };
    let (mut ear, mut mouth) = open(world, Side::Client, stream, pace);
    if !first.is_empty()
        && let Err(error) = mouth.say(world, first, pace).await
    {
        world.fail(who, format!("cannot write: {:?}", error.kind()));
        return None;
    }
    if let Some(tls) = tls {
        match ear.greet(&mut mouth, tls).await {
            Ok(agreed) => world.say(who, agreed),
            Err(refusal) => {
                world.fail(who, refusal.to_string());
                return None;
            }
        }
    }
    Some((ear, mouth))
}

/// Close both sides of a connection with a reset.
pub(super) fn reset<P: LocalProviders>(ear: Ear<'_, P>, mouth: Mouth<P>) {
    let stream = ear.half.reunite(mouth.half);
    (ear.world.reset)(stream.expect("the halves of one stream"));
}

impl<P: LocalProviders> Ear<'_, P> {
    /// Have a client go through the handshake of `tls`. It gives what both sides agreed on.
    pub async fn greet(&mut self, mouth: &mut Mouth<P>, tls: &Tls) -> Result<String, Refusal> {
        let client = Peer::Client(TlsClient::hello(&tls.offer));
        let session = Rc::new(RefCell::new(client));
        self.session = Some(Rc::clone(&session));
        mouth.session = Some(Rc::clone(&session));
        mouth.goodbye = tls.goodbye;
        loop {
            let is_ready = session.borrow_mut().client().is_ready();
            if !(is_ready && tls.is_eager) {
                let sent = mouth.send_records(self.world, self.pace).await;
                sent.map_err(|_| Refusal::Theirs(Ending::Reset))?;
            }
            if is_ready {
                break;
            }
            let size = self.read(usize::MAX).await.map_err(Refusal::Theirs)?;
            let heard = session.borrow_mut().hear(&self.buffer[..size]);
            match heard {
                Ok(bytes) => self.early.extend(bytes),
                Err(Error::AlertReceived(alert)) => {
                    return Err(Refusal::Theirs(Ending::Alert(alert)));
                }
                Err(error) => {
                    session.borrow_mut().client().give_up();
                    // The worker may have closed already.
                    let _ = mouth.send_records(self.world, self.pace).await;
                    return Err(Refusal::Mine(error));
                }
            }
        }
        let mut session = session.borrow_mut();
        let session = session.client();
        let version = match session.version() {
            Some(ProtocolVersion::TLSv1_2) => "TLS 1.2",
            Some(ProtocolVersion::TLSv1_3) => "TLS 1.3",
            other => return Ok(format!("no TLS: {other:?}")),
        };
        let protocol = session.protocol().map(String::from_utf8_lossy);
        let protocol = protocol.unwrap_or("no protocol".into());
        let group = session.group().expect("both sides brought a key");
        let certificate = Certificate::whose(session.certificate().expect("a server shows one"));
        Ok(format!(
            "{version}, {group:?}, {protocol}, the certificate of {certificate}"
        ))
    }

    /// Have a backend that shows `certificate` go through the handshake of a client that the
    /// worker lets through, or of a probe. `wire` came already. It gives the name that the
    /// other side asked for, or how the handshake ended.
    pub async fn serve(
        &mut self,
        mouth: &mut Mouth<P>,
        certificate: Certificate,
        goodbye: Goodbye,
        mut wire: Vec<u8>,
    ) -> Result<String, Ending> {
        let session = Rc::new(RefCell::new(Peer::Server(certificate.server())));
        self.session = Some(Rc::clone(&session));
        mouth.session = Some(Rc::clone(&session));
        mouth.goodbye = goodbye;
        loop {
            let heard = session.borrow_mut().hear(&wire);
            let sent = mouth.send_records(self.world, self.pace).await;
            match heard {
                Ok(bytes) => self.early.extend(bytes),
                Err(Error::AlertReceived(alert)) => return Err(Ending::Alert(alert)),
                Err(error) => panic!("a good handshake: {error}"),
            }
            sent.map_err(|_| Ending::Reset)?;
            if session.borrow().is_ready() {
                break;
            }
            let size = self.read(usize::MAX).await?;
            wire = self.buffer[..size].to_vec();
        }
        let session = session.borrow();
        let Peer::Server(server) = &*session else {
            unreachable!("it is one");
        };
        Ok(server.name().unwrap_or("nobody").to_owned())
    }

    /// The next bytes, or how the stream ended.
    pub async fn hear(&mut self) -> Result<&[u8], Ending> {
        self.hear_at_most(usize::MAX).await
    }

    /// The next bytes, `most` of them at the most, or the ones of a record that ends there.
    pub async fn hear_at_most(&mut self, most: usize) -> Result<&[u8], Ending> {
        let Some(session) = self.session.clone() else {
            let size = self.read(most).await?;
            self.count(size);
            return Ok(&self.buffer[..size]);
        };
        self.plain = std::mem::take(&mut self.early);
        while self.plain.is_empty() {
            let size = match self.read(most).await {
                Ok(size) => size,
                Err(Ending::End) if !session.borrow_mut().is_told_the_end() => {
                    return Err(Ending::Cut);
                }
                Err(end) => return Err(end),
            };
            let heard = session.borrow_mut().hear(&self.buffer[..size]);
            self.plain = match heard {
                Ok(bytes) => bytes,
                Err(Error::AlertReceived(alert)) => return Err(Ending::Alert(alert)),
                Err(error) => panic!("a right worker writes good records: {error}"),
            };
        }
        self.count(self.plain.len());
        Ok(&self.plain)
    }

    /// Read from the connection.
    async fn read(&mut self, most: usize) -> Result<usize, Ending> {
        if self.since_pause >= self.pace.reads && self.pauses < PAUSES {
            self.since_pause = 0;
            self.pauses += 1;
            self.world.sleep(self.pace.pause).await;
        }
        let pace = match self.pauses < PAUSES {
            true => self.pace.reads,
            false => usize::MAX,
        };
        let most = most.min(pace).min(self.buffer.len());
        match self.half.read(&mut self.buffer[..most]).await {
            Ok(0) => Err(Ending::End),
            Ok(size) => {
                self.since_pause += size;
                Ok(size)
            }
            Err(error) if error.kind() == ErrorKind::ConnectionReset => Err(Ending::Reset),
            Err(error) => panic!("a read cannot fail with {error:?}"),
        }
    }

    fn count(&self, size: usize) {
        let heard = match self.side {
            Side::Client => &self.world.heard.clients,
            Side::Backend => &self.world.heard.backends,
        };
        heard.set(heard.get() + size as i64);
    }

    /// Read until the end, which is all that should come.
    pub async fn hear_the_end(&mut self) -> String {
        let mut surplus = 0;
        loop {
            match self.hear().await {
                Ok(bytes) => surplus += bytes.len(),
                Err(end) if surplus == 0 => return format!("{end}"),
                Err(end) => return format!("{surplus} bytes too many, then {end}"),
            }
        }
    }
}

/// Who ended a handshake.
#[derive(Clone, Debug)]
pub(super) enum Refusal {
    /// The client, which told it to the worker.
    Mine(Error),
    Theirs(Ending),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Mine(error) => write!(f, "refuses the worker: {error}"),
            Refusal::Theirs(end) => write!(f, "is refused, with {end}"),
        }
    }
}

impl<P: LocalProviders> Mouth<P> {
    /// Write `bytes`, with pauses. Over TLS these may come inside a record.
    pub async fn say(&mut self, world: &World<P>, bytes: &[u8], pace: Pace) -> io::Result<()> {
        match self.session.clone() {
            None => self.write(world, bytes, pace).await,
            Some(session) => {
                // More than that finds no room in rustls.
                for bytes in bytes.chunks(16 * 1024) {
                    session.borrow_mut().say(bytes);
                }
                self.send_records(world, pace).await
            }
        }
    }

    /// Write what the session has to send.
    async fn send_records(&mut self, world: &World<P>, pace: Pace) -> io::Result<()> {
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        let records = session.borrow_mut().take_outgoing();
        self.write(world, &records, pace).await
    }

    /// Write `bytes` on the connection as they are.
    pub async fn write(&mut self, world: &World<P>, bytes: &[u8], pace: Pace) -> io::Result<()> {
        let mut left = bytes;
        for _ in 0..PAUSES {
            if left.len() <= pace.writes {
                break;
            }
            let (piece, rest) = left.split_at(pace.writes);
            self.half.write_all(piece).await?;
            left = rest;
            world.sleep(pace.pause).await;
        }
        self.half.write_all(left).await
    }

    /// Say that nothing comes behind (`close_notify`), and leave the connection open.
    pub async fn say_goodbye(&mut self, world: &World<P>) -> io::Result<()> {
        self.with_tls(Peer::end);
        self.goodbye = Goodbye::Nothing;
        self.send_records(world, Pace::QUICK).await
    }

    /// Write a record that nobody can open.
    pub async fn say_nonsense(&mut self, world: &World<P>) -> io::Result<()> {
        self.with_tls(|peer| peer.client().damage());
        self.goodbye = Goodbye::Nothing;
        self.send_records(world, Pace::QUICK).await
    }

    fn with_tls(&self, change: fn(&mut Peer)) {
        let session = self.session.as_ref().expect("a connection over TLS");
        change(&mut session.borrow_mut());
    }

    /// End its stream without a word.
    pub async fn end_at_once(&mut self) -> io::Result<()> {
        self.half.close().await
    }

    /// End its stream.
    pub async fn end(&mut self, world: &World<P>) -> io::Result<()> {
        let goodbye = self.goodbye;
        if goodbye != Goodbye::Nothing {
            self.say_goodbye(world).await?;
        }
        match goodbye {
            Goodbye::Alone => Ok(()),
            Goodbye::Nothing | Goodbye::WithTheEnd => self.end_at_once().await,
        }
    }
}
