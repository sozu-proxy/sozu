//! A worker that gets its first HTTPS listener does not generate a key on its event loop.
//!
//! The certificates it serves to a name that no certificate covers have a key each, and the
//! RSA one takes hundreds of milliseconds, without a bound. The worker served nothing
//! meanwhile (sozu-proxy/sozu#2228).
//!
//! A process generates them once, and the CPU time below is that of the whole process, so
//! this test is alone in its file.
//!
//! TO SEE THIS RED: in `Mio::run_aside` (`crates/runtime-mio/src/server.rs`), call `work`
//! instead of giving it to a thread, or call `prepare_default_certificate` in
//! `HttpsListener::try_new` (`crates/proto/src/https.rs`).
#![cfg(target_os = "linux")]
// *ring* generates no RSA key, and its other key costs less than the listener.
#![cfg(any(feature = "fips", not(feature = "crypto-ring")))]

use std::time::Duration;

use sozu_command_lib::{
    channel::Channel,
    config::ListenerBuilder,
    proto::command::{InitialState, SocketAddress, WorkerRequest, request::RequestType},
};
use sozu_lib::{
    server::Server,
    testing::{ServerParts, prebuild_server, provide_port},
    tls::prepare_default_certificate,
};

fn cpu_time(clock: libc::clockid_t) -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid, writable `timespec`, which is only written to.
    let code = unsafe { libc::clock_gettime(clock, &mut time) };
    assert_eq!(code, 0, "clock_gettime({clock})");
    let seconds = u64::try_from(time.tv_sec).expect("a CPU time is positive");
    let nanoseconds = u32::try_from(time.tv_nsec).expect("less than a second");
    Duration::new(seconds, nanoseconds)
}

#[test]
fn a_worker_adds_its_first_https_listener_without_generating_a_key() {
    let ServerParts {
        event_loop,
        sessions,
        pool,
        backends,
        server_scm_socket,
        server_config,
        ..
    } = prebuild_server(16, 16384, true).expect("the parts of a worker");
    let (_main_process, proxy_channel) = Channel::generate(1000, 10000).expect("a channel");
    let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
    let listener = ListenerBuilder::new_https(address)
        .to_tls(None)
        .expect("an HTTPS listener");
    let state = InitialState {
        requests: vec![WorkerRequest {
            id: "add".to_owned(),
            content: RequestType::AddHttpsListener(listener).into(),
        }],
    };

    let process = cpu_time(libc::CLOCK_PROCESS_CPUTIME_ID);
    let event_loop_thread = cpu_time(libc::CLOCK_THREAD_CPUTIME_ID);
    let _worker = Server::new(
        event_loop,
        proxy_channel,
        server_scm_socket,
        sessions,
        pool,
        backends,
        None,
        None,
        None,
        server_config,
        Some(state),
        false,
    )
    .expect("a worker with an HTTPS listener");
    let adding = cpu_time(libc::CLOCK_THREAD_CPUTIME_ID) - event_loop_thread;

    // Waits until the keys are there, whoever generates them.
    assert!(prepare_default_certificate(), "the default certificates");
    let all = cpu_time(libc::CLOCK_PROCESS_CPUTIME_ID) - process;
    assert!(
        adding * 2 < all,
        "the event loop computed for {adding:?} of the {all:?} that its listener and the keys took"
    );
}
