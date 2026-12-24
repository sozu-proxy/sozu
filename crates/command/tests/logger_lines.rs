//! A message of the log takes one line, whatever it quotes.
//!
//! People and programs read a line of the log as a message that Sōzu wrote. A
//! cluster id, a tag or the answer of a worker can hold a line break, and the
//! rest of the value would then pass for the next message. The logger writes
//! that break as the two characters `\n`, whichever macro the message comes
//! from.
//!
//! The target is a datagram socket, so the reader gets one message at a time.
//!
//! To SEE THIS RED, in `crates/command/src/logging/logs.rs`, give
//! `LogLevel::Trace` to `InnerLogger::log` in `_log!` or in `CompatLogger`, or
//! remove `keep_one_line` from `LoggerBuffer::fmt`. For the trace, remove its
//! own arm in `InnerLogger::log`.

use std::{collections::BTreeMap, os::unix::net::UnixDatagram, time::Duration};

use rusty_ulid::Ulid;
use sozu_command_lib::{
    info, info_access,
    logging::{CachedTags, EndpointRecord, LogContext, Logger},
};
use tempfile::TempDir;

/// What a reader takes for the end of a line, then a line that Sōzu did not
/// write.
const QUOTED: &str = "a\n2026-12-24T00:00:00.000000Z\r\0b";
/// How the log shows it.
const SHOWN: &str = r"a\n2026-12-24T00:00:00.000000Z\r\0b";

/// The target of the logger of this thread.
struct Reader {
    socket: UnixDatagram,
    _directory: TempDir,
}

impl Reader {
    /// Start the logger of this thread, at `level`.
    fn new(level: &str) -> Self {
        let directory = tempfile::tempdir().expect("a directory for the socket");
        let path = directory.path().join("log.sock");
        let socket = UnixDatagram::bind(&path).expect("the socket of the reader");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a reader that gives up");
        let target = format!("unix://{}", path.display());
        Logger::init("LINES".to_owned(), level, &target, false, None, None, None)
            .expect("the logger starts");
        Self {
            socket,
            _directory: directory,
        }
    }

    /// The next message, without what comes before its first tabulation: the
    /// date, the process and the level.
    fn message(&self) -> String {
        let mut datagram = vec![0; 1 << 16];
        let length = self.socket.recv(&mut datagram).expect("a message");
        let message = String::from_utf8_lossy(&datagram[..length]);
        let (_, message) = message.split_once('\t').expect("a tabulation");
        message.to_owned()
    }
}

#[test]
fn a_message_takes_one_line() {
    let reader = Reader::new("info");

    info!("before {} after", QUOTED);
    assert_eq!(reader.message(), format!("before {SHOWN} after\n"));

    // A dependency of Sōzu logs through the `log` crate.
    log::info!("before {QUOTED} after");
    assert_eq!(reader.message(), format!("before {SHOWN} after\n"));
}

#[test]
fn an_access_log_takes_one_line() {
    let reader = Reader::new("info");
    let tags = CachedTags::new(BTreeMap::from([("owner".to_owned(), QUOTED.to_owned())]));

    info_access!(
        on_failure: { panic!("the access log could not be written") },
        message: None,
        context: LogContext {
            session_id: Ulid::generate(),
            request_id: None,
            cluster_id: Some(QUOTED),
            backend_id: Some(QUOTED),
        },
        session_address: None,
        backend_address: None,
        protocol: "TCP",
        endpoint: EndpointRecord::Tcp,
        tags: Some(&tags),
        client_rtt: None,
        server_rtt: None,
        user_agent: None,
        x_request_id: None,
        tls_version: None,
        tls_cipher: None,
        tls_sni: None,
        tls_alpn: None,
        xff_chain: None,
        service_time: Duration::ZERO,
        response_time: None,
        request_time: Duration::ZERO,
        start_time_ns: None,
        bytes_in: 0,
        bytes_out: 0,
        otel: None,
    );

    let line = reader.message();
    assert_eq!(line.find('\n'), Some(line.len() - 1), "{line:?}");
    assert_eq!(line.matches(SHOWN).count(), 3, "{line:?}");
}

/// The dumps of a debug build are read over several lines.
#[cfg(any(debug_assertions, feature = "logs-trace"))]
#[test]
fn a_trace_keeps_its_lines() {
    let reader = Reader::new("trace");

    sozu_command_lib::trace!("{:#?}", ["first", "second"]);
    let message = reader.message();
    let (_, dump) = message.split_once('\t').expect("the module, then the dump");
    assert_eq!(dump, "[\n    \"first\",\n    \"second\",\n]\n");
}
