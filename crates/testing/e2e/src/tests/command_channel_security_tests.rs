//! End-to-end regression tests for the command-channel hardening
//! against malformed IPC framing.
//!
//! Two pre-fix bugs in `sozu-command-lib` panicked the receiver on
//! attacker-controlled input — both reachable across the master / worker
//! trust boundary, and one of them externally reachable through the
//! admin unix socket:
//!
//! 1. `Channel::try_read_delimited_message` (`crates/command/src/channel.rs`)
//!    — `&buffer[delimiter_size()..message_len]` panicked when the peer
//!    declared `message_len < delimiter_size()` (e.g. 5 on a 64-bit
//!    host). One malformed packet would crash the master command loop.
//!
//! 2. `ScmSocket::receive_listeners` (`crates/command/src/scm_socket.rs`)
//!    — `received_fds[index..index + len]` panicked when a peer-supplied
//!    `ListenersCount` declared more entries than `MAX_FDS_OUT` (200)
//!    or more than the FDs that actually arrived.
//!
//! These tests reproduce the panic and prove the fix by driving the
//! production code paths (a live worker thread for #1; the real
//! `Server::try_new_from_config` constructor for #2).

use std::{
    io::{IoSlice, Write},
    os::unix::io::{AsRawFd, IntoRawFd},
    thread,
    time::{Duration, Instant},
};

use mio::net::UnixStream;
use nix::sys::socket::{MsgFlags, sendmsg};
use prost::Message;
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        InitialState, ListenersCount, ServerConfig, Status, WorkerRequest, WorkerResponse,
        request::RequestType,
    },
    scm_socket::{ScmSocket, ScmSocketError},
};
use sozu_lib::server::{Server, ServerError};

use crate::sozu::worker::Worker;

/// Reproduces the `channel.rs` slice-OOB DoS: a peer that writes a
/// length delimiter declaring `message_len < delimiter_size()` used to
/// panic the worker on `&buffer[delimiter_size()..message_len]`.
///
/// Post-fix: the worker rejects the frame with
/// `MessageLengthUnderDelimiter`, drops the bogus delimiter from the
/// front buffer so the channel can re-sync, and continues processing
/// the next valid `WorkerRequest`. A follow-up `SoftStop` therefore
/// reaches the worker, exits the event loop cleanly, and
/// `wait_for_server_stop()` returns `true` without the thread having
/// panicked.
///
/// A regression shows in one of two ways:
/// - the worker thread panics on the bogus delimiter, its channel closes and
///   the read of the answer to `Status` fails, or
/// - the worker leaves the `Status` behind the bogus delimiter unread, and
///   that read waits for ever.
#[test]
fn channel_short_delimiter_does_not_panic_worker() {
    let (config, listeners, state) = Worker::empty_config();
    let mut worker = Worker::start_new_worker("CHANNEL-PANIC-REPRO", config, &listeners, state);

    // Craft a delimiter that declares `message_len = 5`. On a 64-bit
    // host `delimiter_size() == 8`, so the receiver — pre-fix — would
    // panic on `&buffer[8..5]` (slice-end-before-start).
    let bogus_len: usize = 5;
    let bogus = bogus_len.to_le_bytes();
    Write::write_all(&mut worker.command_channel.sock, &bogus)
        .expect("raw write of the bogus delimiter must succeed at the syscall layer");

    // The answer to an order behind the bad prefix proves that the worker read
    // the prefix, dropped its `delimiter_size()` bytes and lives on, whether
    // the two reach it in one read or in two.
    worker.send_proxy_request_type(RequestType::Status(Status {}));
    worker.read_to_last();

    assert!(
        !worker.server_job.is_finished(),
        "worker thread terminated after a bogus 5-byte length prefix — \
         the slice-OOB hardening in crates/command/src/channel.rs has regressed",
    );

    // Re-sync test: send a real SoftStop. If the bad delimiter was
    // dropped correctly, the worker will decode this cleanly and exit
    // its event loop; otherwise it would loop forever on the stale
    // bogus header.
    worker.soft_stop();

    assert!(
        worker.wait_for_server_stop(),
        "worker did not exit cleanly after a SoftStop following the bogus frame — \
         the channel did not re-sync after rejecting MessageLengthUnderDelimiter",
    );
}

/// A worker whose command channel the main process closes while the
/// worker's answer is still unread must leave its event loop
/// (sozu-proxy/sozu#1912).
///
/// The main end is closed with the worker's answer still in its receive
/// queue, so the kernel resets the connection and the worker sees an
/// error on the channel (`EPOLLERR`) rather than a plain hang-up. The
/// error branch of `Server::run` (`crates/proto/src/server.rs`) used to log and
/// continue; with the channel registered edge-triggered no further event
/// came, so the worker thread ran forever and a join on it never returned.
#[test]
fn worker_exits_when_command_channel_errors() {
    let (config, listeners, state) = Worker::empty_config();
    let mut worker = Worker::start_new_worker("CHANNEL-ERROR-EXIT", config, &listeners, state);

    worker.send_proxy_request_type(RequestType::Status(Status {}));
    worker.read_to_last();

    // A second Status whose answer is never read: it lands in the main
    // end's receive queue, so closing that end resets the connection.
    worker.send_proxy_request_type(RequestType::Status(Status {}));
    thread::sleep(Duration::from_millis(300));

    let Worker {
        command_channel,
        server_job,
        ..
    } = worker;
    drop(command_channel);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !server_job.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        server_job.is_finished(),
        "worker still running 5 s after an error on its command channel",
    );
    assert!(
        server_job.join().is_ok(),
        "worker thread panicked after an error on its command channel",
    );
}

/// A worker that gets a frame longer than its channel can take leaves its event
/// loop. It cannot read past that frame, so it would serve on with a
/// configuration that nothing can change, and answer no order.
#[test]
fn worker_exits_when_a_frame_is_over_the_ceiling() {
    let (config, listeners, state) = Worker::empty_config();
    let mut worker = Worker::start_new_worker("CHANNEL-OVERSIZED", config, &listeners, state);

    worker.send_proxy_request_type(RequestType::Status(Status {}));
    worker.read_to_last();

    let too_long = worker.command_channel.max_buffer_size() + 1;
    Write::write_all(&mut worker.command_channel.sock, &too_long.to_le_bytes())
        .expect("the socket has room");

    let Worker {
        command_channel,
        server_job,
        ..
    } = worker;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server_job.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        server_job.is_finished(),
        "worker still running 5 s after a frame that it cannot read past",
    );
    assert!(server_job.join().is_ok(), "the worker thread panicked");
    // Open until now, so that its close is not what ended the worker.
    drop(command_channel);
}

/// Reproduces the `scm_socket.rs` slice-OOB DoS at the
/// `Server::try_new_from_config` boundary. The constructor calls
/// `ScmSocket::receive_listeners()` synchronously; pre-fix, a peer
/// `ListenersCount` declaring more http/tls/tcp entries than the FDs
/// actually shipped would panic the worker on
/// `received_fds[index..index + len]`.
///
/// Post-fix, the constructor surfaces the error cleanly as
/// `ServerError::ScmSocket { scm_err: ListenersCountInconsistent, .. }`
/// instead of unwinding from an indexing panic deep in the FD-passing
/// path.
#[test]
fn scm_inconsistent_listeners_count_does_not_panic_server_constructor() {
    // Build the master ↔ worker socket pairs by hand so we can ship a
    // forged manifest before the Server constructor runs.
    let (sender_unix, receiver_unix) =
        UnixStream::pair().expect("could not create scm unix stream pair");

    // The Server constructor expects the SCM fd to outlive the mio
    // UnixStream that opened it; clear FD_CLOEXEC so the helper-spawned
    // path does not invalidate the descriptor at the next `fork+execve`
    // checkpoint. Mirrors `sozu::worker::set_no_close_exec`.
    unsafe { clear_fd_cloexec(sender_unix.as_raw_fd()) };
    unsafe { clear_fd_cloexec(receiver_unix.as_raw_fd()) };

    let sender_fd = sender_unix.into_raw_fd();
    let receiver_fd = receiver_unix.into_raw_fd();

    let sender = ScmSocket::new(sender_fd).expect("master-side scm socket");
    let receiver = ScmSocket::new(receiver_fd).expect("worker-side scm socket");

    // Forge a manifest that declares three HTTP listeners and zero
    // FDs. Pre-fix, the receiver would zip the three addresses against
    // `received_fds[0..3]` — but only 0 FDs arrived so the slice would
    // run past `file_descriptor_length` and panic. Post-fix, the
    // length check fires before any indexing.
    let forged = ListenersCount {
        http: vec![
            "127.0.0.1:80".to_string(),
            "127.0.0.2:80".to_string(),
            "127.0.0.3:80".to_string(),
        ],
        tls: vec![],
        tcp: vec![],
        udp: vec![],
    };
    let payload = forged.encode_length_delimited_to_vec();
    // Bypass `ScmSocket::send_listeners` (which keeps addresses + FDs
    // in sync by construction) and call the underlying `sendmsg`
    // directly so we can ship zero FDs alongside a non-empty manifest.
    send_raw_scm_payload(&sender, &payload).expect("raw scm send must succeed");

    // Build the matching command-channel pair so the Server constructor
    // has a `ProxyChannel` to register. `Channel::<Tx, Rx>::generate`
    // returns `(Channel<Tx, Rx>, Channel<Rx, Tx>)`; the worker side
    // matches `ProxyChannel = Channel<WorkerResponse, WorkerRequest>`,
    // so we instantiate the generator with the *main* side's parameters
    // and consume the second tuple slot. The constructor does not read
    // anything from this channel before the SCM step, which is where
    // the panic used to fire.
    let (_main_side_cmd, worker_side_cmd) =
        Channel::<WorkerRequest, WorkerResponse>::generate(1024, 16384)
            .expect("command channel pair");

    let config = ServerConfig::default();
    let result = Server::try_new_from_config(
        worker_side_cmd,
        receiver,
        config,
        InitialState::default(),
        false,
    );

    match result {
        Err(ServerError::ScmSocket {
            scm_err:
                ScmSocketError::ListenersCountInconsistent {
                    http,
                    tls,
                    tcp,
                    total,
                    fds_received,
                    max_fds: _,
                },
            ..
        }) => {
            assert_eq!(http, 3);
            assert_eq!(tls, 0);
            assert_eq!(tcp, 0);
            assert_eq!(total, 3);
            assert_eq!(fds_received, 0);
        }
        Err(other) => {
            panic!("expected ServerError::ScmSocket(ListenersCountInconsistent), got {other:?}",)
        }
        Ok(_) => panic!(
            "Server::try_new_from_config accepted a forged ListenersCount with no FDs — \
             the SCM bounds check in crates/command/src/scm_socket.rs has regressed",
        ),
    }
}

/// Drop FD_CLOEXEC on `fd`. SAFETY: `fd` must be a valid open file
/// descriptor borrowed for the duration of this call.
unsafe fn clear_fd_cloexec(fd: i32) {
    // SAFETY: `fd` is the caller's invariant; `fcntl` with `F_GETFD` /
    // `F_SETFD` is thread-safe and side-effect-free beyond the
    // descriptor's own flag word.
    unsafe {
        let f = libc::fcntl(fd, libc::F_GETFD);
        libc::fcntl(fd, libc::F_SETFD, f & !libc::FD_CLOEXEC);
    }
}

/// Mirrors the private `ScmSocket::send_msg_and_fds` helper but always
/// ships zero file descriptors — the malformed scenario we want to
/// reproduce. We invoke the `sendmsg` syscall directly to keep the
/// test independent of crate-private helpers.
fn send_raw_scm_payload(socket: &ScmSocket, payload: &[u8]) -> Result<(), std::io::Error> {
    let iov = [IoSlice::new(payload)];
    sendmsg::<()>(socket.fd, &iov, &[], MsgFlags::empty(), None)
        .map(|_| ())
        .map_err(|e| std::io::Error::other(e.to_string()))
}
