//! A buffer pool that the system refuses to grow does with the buffers it has.
//!
//! The memory of the pool becomes writable as the pool grows. The system says
//! no when the process would then have more of it than `RLIMIT_DATA`, or than
//! what a strict overcommit policy leaves. The pool used to panic there, in the
//! middle of the event loop, and a worker lost all its sessions for one that it
//! could not serve.
//!
//! `RLIMIT_DATA` is lowered for the whole process, so this test is alone in its
//! file, as `crates/lib/tests/udp_health_descriptor_exhaustion.rs` is.
#![cfg(target_os = "linux")]

use std::{fs, io::Write};

use sozu_lib::pool::{Checkout, Pool};

/// What the process may still allocate under the lowered limit. The test needs
/// little of it, and a buffer is larger.
const MARGIN: usize = 16 << 20;

fn data_limit() -> libc::rlimit {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable `rlimit`, which is only written to.
    let code = unsafe { libc::getrlimit(libc::RLIMIT_DATA, &mut limit) };
    assert_eq!(code, 0, "getrlimit(RLIMIT_DATA)");
    limit
}

fn set_data_limit(limit: &libc::rlimit) {
    // SAFETY: `limit` is a valid `rlimit`, which is only read.
    let code = unsafe { libc::setrlimit(libc::RLIMIT_DATA, limit) };
    assert_eq!(code, 0, "setrlimit(RLIMIT_DATA)");
}

/// The bytes that count against `RLIMIT_DATA`.
fn data_size() -> usize {
    let status = fs::read_to_string("/proc/self/status").expect("the status of this process");
    let kibibytes: usize = status
        .lines()
        .find_map(|line| line.strip_prefix("VmData:")?.strip_suffix(" kB"))
        .and_then(|size| size.trim().parse().ok())
        .expect("the size of its data");
    kibibytes * 1024
}

/// Asks the pool for a buffer that the system has no memory for.
fn checkout_without_memory(pool: &mut Pool) -> Option<Checkout> {
    let initial = data_limit();
    let lowered = u64::try_from(data_size() + MARGIN).expect("a limit");
    set_data_limit(&libc::rlimit {
        rlim_cur: lowered,
        ..initial
    });
    let answer = pool.checkout();
    set_data_limit(&initial);
    answer
}

#[test]
fn a_pool_that_cannot_grow_does_with_the_buffers_it_has() {
    let mut pool = Pool::with_capacity(2, 5, 2 * MARGIN);
    let mut first = pool.checkout().expect("a preallocated buffer");
    first.write_all(b"in flight").expect("there is room");
    let second = pool.checkout().expect("a preallocated buffer");
    assert_eq!(pool.available(), 3);

    assert!(checkout_without_memory(&mut pool).is_none());
    assert_eq!((pool.used(), pool.capacity()), (2, 2));
    assert_eq!(pool.available(), 0, "the accept gate closes on this");
    assert_eq!(first.data(), b"in flight");

    // There is memory again, and the pool asks for it after two loans.
    assert!(pool.checkout().is_none());
    drop(second);
    let second = pool.checkout().expect("the buffer that came back");
    assert!(pool.checkout().is_none());
    drop(second);
    let second = pool.checkout().expect("the buffer that came back");
    let third = pool.checkout().expect("there is memory for it");
    assert_eq!((pool.used(), pool.capacity()), (3, 4));
    assert_eq!(pool.available(), 2);
    drop((first, second, third));

    // A pool of one buffer cannot wait for a loan: a session needs two.
    let mut pool = Pool::with_capacity(1, 5, 2 * MARGIN);
    let only = pool.checkout().expect("the preallocated buffer");
    assert!(checkout_without_memory(&mut pool).is_none());
    assert_eq!(pool.available(), 0);
    drop(only);
    assert_eq!(pool.available(), 5, "or the accept gate would never open");
    assert!(pool.checkout().is_some());

    // Nor can a pool that preallocates nothing.
    let mut pool = Pool::with_capacity(0, 5, 2 * MARGIN);
    assert!(checkout_without_memory(&mut pool).is_none());
    assert_eq!(pool.available(), 5);
    assert!(pool.checkout().is_some());
}
