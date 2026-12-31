//! The access log of a worker, which a test reads.

use std::{
    fs::File,
    io::{Read, Seek},
    sync::{Mutex, PoisonError},
};

use prost::Message;
use sozu_command_lib::{
    logging::{AccessLogFormat, Logger, setup_logging},
    proto::command::ProtobufAccessLog,
};
use tempfile::NamedTempFile;

/// The logger of a worker, whose access log a test reads.
///
/// What the worker says of anything but its requests goes nowhere, or to the standard output
/// as `RUST_LOG` says.
pub(crate) struct AccessLog {
    /// How its lines start.
    tag: &'static str,
    /// The one of the worker when it is at rest, else the one that its thread had.
    logger: Logger,
    /// What it wrote. This file has no name any more.
    file: File,
}

/// Those that no worker has. A logger prints two lines when it starts, and a sweep starts
/// thousands of workers.
static AT_REST: Mutex<Vec<AccessLog>> = Mutex::new(Vec::new());

fn at_rest<T>(does: impl FnOnce(&mut Vec<AccessLog>) -> T) -> T {
    does(&mut AT_REST.lock().unwrap_or_else(PoisonError::into_inner))
}

impl AccessLog {
    /// Have this thread log for a worker called `tag`.
    pub fn start(tag: &'static str) -> Self {
        let its = at_rest(|all| {
            let at = all.iter().position(|its| its.tag == tag);
            at.map(|at| all.swap_remove(at))
        });
        let mut its = its.unwrap_or_else(|| Self::new(tag));
        its.logger.swap_with_thread();
        its
    }

    fn new(tag: &'static str) -> Self {
        let named = NamedTempFile::new().expect("a file");
        let file = named.reopen().expect("the same file");
        let target = format!("file://{}", named.path().display());
        let others = match std::env::var_os("RUST_LOG") {
            Some(_) => "stdout",
            None => "file:///dev/null",
        };
        // Only the logger of a thread can be set up.
        let mut logger = Logger::new();
        logger.swap_with_thread();
        let format = Some(AccessLogFormat::Protobuf);
        setup_logging(others, false, Some(&target), format, None, "info", tag).expect("two files");
        logger.swap_with_thread();
        AccessLog { tag, logger, file }
    }

    /// What the worker wrote. It logs nothing from now on.
    pub fn end(mut self) -> Vec<ProtobufAccessLog> {
        self.logger.swap_with_thread();
        self.logger.flush();
        let mut bytes = Vec::new();
        self.file.read_to_end(&mut bytes).expect("a file");
        self.file.set_len(0).expect("a file");
        self.file.rewind().expect("a file");
        at_rest(|all| all.push(self));

        let mut logs = Vec::new();
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            let log = ProtobufAccessLog::decode_length_delimited(&mut rest);
            logs.push(log.expect("a record"));
            rest = rest.strip_prefix(&[0, 0]).expect("two bytes behind it");
        }
        logs
    }
}
