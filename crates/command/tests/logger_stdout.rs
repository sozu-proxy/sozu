//! The processes of one Sōzu share their standard output, so a line or a
//! protobuf record must reach it in one `write(2)`, however long it is:
//! between two of them, one of another process may come.
//!
//! The logger gets a datagram socket for its standard output: what one
//! `write(2)` holds is one datagram, and the reader sees where each one ends.
//!
//! To SEE THIS RED, change `crates/command/src/logging/logs.rs`. For the lines,
//! give `args` to `Stdout` again in `log_arguments`: `stdout.write_fmt(args)`.
//! It holds 1024 bytes, so every line but the first comes in pieces. For the
//! records, use `stdout.write_all(record)` in `write_stdout_record`: each one
//! comes without its end.
//!
//! It has a binary of its own, because it replaces the standard output of the
//! whole process.

use std::{
    io::{self, ErrorKind},
    os::unix::net::UnixDatagram,
    thread,
    time::Duration,
};

use nix::unistd::{dup, dup2_stdout};
use prost::Message;
use rusty_ulid::Ulid;
use sozu_command_lib::{
    config::DEFAULT_LOG_TARGET,
    info, info_access,
    logging::{AccessLogFormat, EndpointRecord, LogContext, Logger},
    proto::command::ProtobufAccessLog,
};

/// How long the value that a client chose is, in each record.
const LENGTHS: [usize; 5] = [10, 1_000, 1_100, 5_000, 60_000];

/// What waits on the socket, one item per `write(2)`.
fn received(reader: &UnixDatagram) -> Vec<Vec<u8>> {
    let mut writes = Vec::new();
    let mut datagram = vec![0; 1 << 17];
    loop {
        match reader.recv(&mut datagram) {
            Ok(len) => writes.push(datagram[..len].to_vec()),
            Err(error) if error.kind() == ErrorKind::WouldBlock => return writes,
            Err(error) => panic!("could not read what the logger wrote: {error}"),
        }
    }
}

/// Start a logger on the standard output, then `log` a value of each length,
/// and return what the logger wrote for each. The logger belongs to its
/// thread, so each format has a thread.
fn writes_of(
    format: AccessLogFormat,
    reader: &UnixDatagram,
    log: fn(&str),
) -> [Vec<Vec<u8>>; LENGTHS.len()] {
    thread::scope(|scope| {
        let logging = scope.spawn(|| {
            Logger::init(
                "STDOUT".to_owned(),
                "info",
                DEFAULT_LOG_TARGET,
                false,
                None,
                Some(format),
                None,
            )
            .expect("the logger starts");
            received(reader);
            LENGTHS.map(|length| {
                log(&"a".repeat(length));
                received(reader)
            })
        });
        logging.join().expect("the thread of the logger ends")
    })
}

fn log_access(path: &str) {
    info_access!(
        on_failure: { panic!("the access record could not be written") },
        message: None,
        context: LogContext {
            session_id: Ulid::generate(),
            request_id: None,
            cluster_id: None,
            backend_id: None,
        },
        session_address: None,
        backend_address: None,
        protocol: "HTTP",
        endpoint: EndpointRecord::Http {
            method: Some("GET"),
            authority: Some("localhost"),
            path: Some(path),
            status: Some(200),
            reason: None,
        },
        tags: None,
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
        bytes_in: path.len(),
        bytes_out: 0,
        otel: None,
    );
}

#[test]
fn a_record_reaches_the_standard_output_in_one_write() {
    let (reader, writer) = UnixDatagram::pair().expect("a pair of sockets");
    reader
        .set_nonblocking(true)
        .expect("a reader that never waits");

    let saved = dup(io::stdout()).expect("keep the standard output");
    dup2_stdout(&writer).expect("write to the socket instead");
    let lines = writes_of(AccessLogFormat::Ascii, &reader, |value| {
        info!("before {} after", value);
    });
    let records = writes_of(AccessLogFormat::Protobuf, &reader, log_access);
    dup2_stdout(&saved).expect("put the standard output back");

    for (length, writes) in LENGTHS.into_iter().zip(lines) {
        let [line] = writes.as_slice() else {
            panic!("a value of {length} bytes: {} writes", writes.len());
        };
        let line = String::from_utf8_lossy(line);
        assert!(
            line.starts_with("20")
                && line.ends_with(&format!("before {} after\n", "a".repeat(length))),
            "a value of {length} bytes: {line}"
        );
    }
    for (length, writes) in LENGTHS.into_iter().zip(records) {
        let [record] = writes.as_slice() else {
            panic!("a path of {length} bytes: {} writes", writes.len());
        };
        let mut rest = record.as_slice();
        let decoded = ProtobufAccessLog::decode_length_delimited(&mut rest)
            .unwrap_or_else(|error| panic!("a path of {length} bytes: {error}"));
        assert_eq!(decoded.bytes_in, length as u64);
        assert_eq!(rest, [0, 0], "nothing but the end of the record follows it");
    }
}
