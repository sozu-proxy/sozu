use std::{
    io::{self, ErrorKind},
    time::Duration,
};

pub mod aggregator;
pub mod async_backend;
pub mod chunked_flush_h1_backend;
pub mod client;
pub mod h2_backend;
pub mod https_client;
pub mod raw_h2_response_backend;
pub mod raw_h2_stall_backend;
pub mod single_read_h1_backend;
pub mod sync_backend;
pub mod tls_backend;
pub mod udp_backend;
pub mod udp_client;

/// How long the blocking mocks (`client::Client`, `sync_backend::Backend`)
/// wait for one event: a connection, the next bytes, room to write.
///
/// An event returns at once, so this only sets how late the proxy may be, and
/// how long a test that expects nothing watches for it. It is not a bound on
/// the latency of the proxy: a test that needs one measures it. All the tests
/// share one process with their workers, where a thread can wait for more than
/// a tenth of a second, the former value, before it runs.
///
/// It is also how long a mock waits for a port that is still in use
/// (`bind_released_port`, `crates/testing/e2e/src/port_registry.rs`).
pub(crate) const EVENT_BUDGET: Duration = Duration::from_secs(1);

/// Make a blocking socket call again when a signal interrupted it.
///
/// A read or a write that has a time limit ends with `Interrupted` when a
/// signal wakes its thread, even one that no handler waits for. All the tests
/// share one process, so the `SIGCHLD` of a program that one of them spawns can
/// wake the thread of another.
pub(crate) fn retry_interrupted<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_interrupted_call_is_made_again() {
        let mut calls = 0;
        let read = retry_interrupted(|| {
            calls += 1;
            match calls {
                1 | 2 => Err(io::Error::from(ErrorKind::Interrupted)),
                _ => Ok(calls),
            }
        });
        assert_eq!(read.expect("the third call succeeds"), 3);

        let mut calls = 0;
        let timeout = retry_interrupted(|| -> io::Result<()> {
            calls += 1;
            Err(io::Error::from(ErrorKind::WouldBlock))
        });
        assert_eq!(
            timeout.expect_err("a time limit is an answer").kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(calls, 1);
    }
}
