//! What the logger does with a target that no longer takes its records.
//!
//! A worker writes its logs from its event loop, so a target must never hold it. Only
//! a `tcp://` one can: a collector that stops reading fills the connection, and one
//! whose machine is gone does not answer a new one. A record therefore waits
//! [`SEND_TIMEOUT`] at most for some room. Past that, or once the connection is lost,
//! the logger drops its records and dials again, without waiting for the answer.

use std::{
    io::{Error as IoError, ErrorKind as IoErrorKind},
    net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};

use mio::net::TcpStream as Dial;

use crate::logging::{
    LogError, LoggerBackend,
    logs::{LogTarget, eprint_line, parse_target, print_line, target_to_backend},
};

/// How long the connection of a `tcp://` target may stay without room for a record.
/// The kernel holds megabytes of them first, so a collector that reads is never cut.
const SEND_TIMEOUT: Duration = Duration::from_millis(200);

/// How long each address of a `tcp://` target has to answer when the logger starts:
/// the process serves nothing yet, and a target that does not answer is told then.
const FIRST_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// The least time between two connections to one target, but for the first after a
/// failure. A collector that takes connections and reads nothing would otherwise hold
/// each of them for [`SEND_TIMEOUT`].
const DIAL_INTERVAL: Duration = Duration::from_secs(10);

/// Connect to a `tcp://` target and wait for its answer: when the logger starts.
pub(super) fn first_dial(target: &str, address: &str) -> Result<TcpStream, LogError> {
    let connect = || {
        let mut refusal = IoError::from(IoErrorKind::AddrNotAvailable);
        for address in address.to_socket_addrs()? {
            match TcpStream::connect_timeout(&address, FIRST_DIAL_TIMEOUT) {
                Ok(stream) => return bounded(stream),
                Err(error) => refusal = error,
            }
        }
        Err(refusal)
    };
    connect().map_err(|e| LogError::TcpConnect(target.to_owned(), e))
}

/// The connection, once no write on it can wait for longer than [`SEND_TIMEOUT`].
fn bounded(stream: TcpStream) -> Result<TcpStream, IoError> {
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(SEND_TIMEOUT))?;
    Ok(stream)
}

/// Whether a dial is answered. An error is a refusal.
fn is_answered(dial: &Dial) -> Result<bool, IoError> {
    if let Some(refusal) = dial.take_error()? {
        return Err(refusal);
    }
    match dial.peer_addr() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == IoErrorKind::NotConnected => Ok(false),
        Err(error) => Err(error),
    }
}

/// The state of a target between a record that it did not take and the next that it does.
#[derive(Default)]
pub(super) struct Outage {
    /// Whether the connection is lost: no record leaves until another one is up.
    disconnected: bool,
    /// When the last dial began.
    dialed_at: Option<Instant>,
    /// The connection that waits for the answer of the target.
    dial: Option<Dial>,
    /// The addresses of the target that this round has not tried yet.
    untried: Vec<SocketAddr>,
    /// The records dropped since the connection was lost.
    dropped: u64,
}

impl Outage {
    /// Whether the logger waits for another connection to its target.
    pub(super) fn is_on(&self) -> bool {
        self.disconnected
    }

    /// `target` did not take a record. Anything but a `tcp://` target is opened again
    /// at once, which waits for nothing.
    pub(super) fn begin(&mut self, backend: &mut LoggerBackend, target: &str, now: Instant) {
        let LoggerBackend::Tcp(stream) = backend else {
            match target_to_backend(target) {
                Ok(opened) => *backend = opened,
                Err(e) => eprint_line(format_args!("could not revive logger backend: {e}")),
            }
            return;
        };
        // The collector may hold the beginning of that record: nothing can follow it.
        let _ = stream.shutdown(Shutdown::Both);
        self.disconnected = true;
        self.dropped = 1;
        self.dial = None;
        self.untried.clear();
        self.reconnect(backend, target, now);
        if self.disconnected {
            print_line(format_args!(
                "Dropping what goes to {target} until it takes another connection"
            ));
        }
    }

    /// Whether `target` takes records again. If not, the record at hand is dropped.
    pub(super) fn is_over(
        &mut self,
        backend: &mut LoggerBackend,
        target: &str,
        now: Instant,
    ) -> bool {
        self.reconnect(backend, target, now);
        self.dropped += u64::from(self.disconnected);
        !self.disconnected
    }

    /// Take the connection that is up, or dial when it is time to. Waits for nothing but
    /// the resolver, for a target that names its host.
    fn reconnect(&mut self, backend: &mut LoggerBackend, target: &str, now: Instant) {
        let is_early = |dialed_at: Option<Instant>| {
            dialed_at.is_some_and(|at| now.saturating_duration_since(at) < DIAL_INTERVAL)
        };
        loop {
            if let Some(dial) = self.dial.take() {
                match is_answered(&dial) {
                    Ok(true) => {
                        if let Ok(stream) = bounded(dial.into()) {
                            *backend = LoggerBackend::Tcp(stream);
                            self.disconnected = false;
                            print_line(format_args!(
                                "Connected to {target} again, after dropping {} log record(s)",
                                self.dropped
                            ));
                            return;
                        }
                    }
                    Ok(false) if is_early(self.dialed_at) => {
                        self.dial = Some(dial);
                        return;
                    }
                    Ok(false) | Err(_) => {}
                }
            }
            if self.untried.is_empty() {
                if is_early(self.dialed_at) {
                    return;
                }
                if let Ok(LogTarget::Tcp(address)) = parse_target(target) {
                    self.untried = address.to_socket_addrs().into_iter().flatten().collect();
                    self.untried.reverse();
                }
            }
            self.dialed_at = Some(now);
            let Some(address) = self.untried.pop() else {
                return;
            };
            self.dial = Dial::connect(address).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, TcpListener, TcpStream},
        time::{Duration, Instant},
    };

    use nix::sys::socket::{Backlog, listen};

    use super::{DIAL_INTERVAL, Outage};
    use crate::logging::{LoggerBackend, target_to_backend};

    fn collector() -> (TcpListener, String) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a collector");
        let target = format!("tcp://{}", listener.local_addr().expect("its address"));
        (listener, target)
    }

    /// A collector that restarts gets the next record. One that fails again right after
    /// is left alone for the interval, and the records of that time are dropped.
    ///
    /// TO SEE THIS RED: in `Outage::reconnect`, dial whatever `dialed_at` says, or never
    /// dial before the interval.
    #[test]
    fn a_target_is_dialed_at_once_after_a_failure_then_once_an_interval() {
        let (listener, target) = collector();
        let mut backend = target_to_backend(&target).expect("the collector listens");
        let mut outage = Outage::default();
        assert!(!outage.is_on());

        let start = Instant::now();
        outage.begin(&mut backend, &target, start);
        assert!(outage.is_over(&mut backend, &target, start));

        outage.begin(&mut backend, &target, start + Duration::from_secs(1));
        for wait in [Duration::from_secs(2), DIAL_INTERVAL / 2] {
            assert!(!outage.is_over(&mut backend, &target, start + wait));
            assert!(outage.is_on());
        }
        assert_eq!(outage.dropped, 3, "the record that failed, then two");
        assert!(outage.is_over(&mut backend, &target, start + DIAL_INTERVAL));
        assert!(!outage.is_on());

        // One connection when the logger started, one for each end of an outage.
        listener.set_nonblocking(true).expect("nonblocking");
        assert_eq!(listener.incoming().map_while(Result::ok).count(), 3);
    }

    /// A target that names a host with several addresses is served by the first one that
    /// answers, within one round.
    #[test]
    fn a_refused_address_gives_its_turn_to_the_next_one() {
        let (_listener, target) = collector();
        let (refused, _) = collector();
        let refused = refused.local_addr().expect("an address nobody listens on");
        let mut backend = target_to_backend(&target).expect("the collector listens");
        let mut outage = Outage {
            disconnected: true,
            dialed_at: Some(Instant::now()),
            untried: vec![
                target["tcp://".len()..].parse().expect("an address"),
                refused,
            ],
            ..Outage::default()
        };
        assert!(outage.is_over(&mut backend, &target, Instant::now()));
        assert!(matches!(backend, LoggerBackend::Tcp(_)));
    }

    /// The machine of the collector is gone: nothing answers the dial. No record waits
    /// for it.
    ///
    /// TO SEE THIS RED: in `Outage::reconnect`, dial with `std::net::TcpStream::connect`.
    #[test]
    fn a_dial_that_nothing_answers_holds_no_record() {
        // A listener whose queue is full drops the next connections, as an address that
        // nobody has.
        let (full, _) = collector();
        listen(&full, Backlog::new(0).expect("a backlog")).expect("a shorter queue");
        let address = full.local_addr().expect("its address");
        let connect = || TcpStream::connect_timeout(&address, Duration::from_millis(100));
        let queued: Vec<TcpStream> = std::iter::from_fn(|| connect().ok()).take(16).collect();
        assert!(queued.len() < 16, "premise: the queue is full");

        let (_listener, target) = collector();
        let mut backend = target_to_backend(&target).expect("the collector listens");
        let mut outage = Outage::default();
        let start = Instant::now();
        let target = format!("tcp://{address}");
        outage.begin(&mut backend, &target, start);
        assert!(!outage.is_over(&mut backend, &target, start));
        assert!(!outage.is_over(&mut backend, &target, start + DIAL_INTERVAL));
        assert!(outage.dial.is_some(), "premise: the dial has no answer");
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
