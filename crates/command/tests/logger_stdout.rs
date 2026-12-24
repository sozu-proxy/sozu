//! The processes of one Sōzu share their standard output, so a line must reach
//! it in one `write(2)`, however long it is: between two of them, a line of
//! another process may come.
//!
//! The logger gets a datagram socket for its standard output: what one
//! `write(2)` holds is one datagram, and the reader sees where each one ends.
//!
//! To SEE THIS RED, give `args` to `Stdout` again in `log_arguments`
//! (`crates/command/src/logging/logs.rs`): `stdout.write_fmt(args)`. It holds
//! 1024 bytes, so every line but the first comes in pieces.
//!
//! It has a binary of its own, because it replaces the standard output of the
//! whole process.

use std::{
    io::{self, ErrorKind},
    os::unix::net::UnixDatagram,
};

use nix::unistd::{dup, dup2_stdout};
use sozu_command_lib::{info, logging::Logger};

/// How long the value that a client chose is, in each line.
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

#[test]
fn a_line_reaches_the_standard_output_in_one_write() {
    let (reader, writer) = UnixDatagram::pair().expect("a pair of sockets");
    reader
        .set_nonblocking(true)
        .expect("a reader that never waits");

    let saved = dup(io::stdout()).expect("keep the standard output");
    dup2_stdout(&writer).expect("write to the socket instead");
    let started = Logger::init(
        "STDOUT".to_owned(),
        "info",
        "stdout",
        false,
        None,
        None,
        None,
    );
    received(&reader);
    let lines = LENGTHS.map(|length| {
        info!("before {} after", "a".repeat(length));
        received(&reader)
    });
    dup2_stdout(&saved).expect("put the standard output back");

    started.expect("the logger starts");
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
}
