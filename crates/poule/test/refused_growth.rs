//! The limit is the one of the whole process, so this test is alone in its file.
#![cfg(target_os = "linux")]

use poule::{Dirty, Pool};
use std::fs;

const MARGIN: usize = 16 << 20;

fn set_data_limit(limit: &libc::rlimit) {
    let code = unsafe { libc::setrlimit(libc::RLIMIT_DATA, limit) };
    assert_eq!(code, 0, "setrlimit(RLIMIT_DATA)");
}

/// The bytes that count against `RLIMIT_DATA`.
fn data_size() -> usize {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let kibibytes: usize = status
        .lines()
        .find_map(|line| line.strip_prefix("VmData:")?.strip_suffix(" kB"))
        .and_then(|size| size.trim().parse().ok())
        .unwrap();
    kibibytes * 1024
}

#[test]
pub fn test_growth_refused_by_the_system() {
    let mut pool: Pool<Dirty<i32>> = Pool::with_extra(3, 2 * MARGIN);
    pool.grow_to(1);
    let val = pool.checkout(|| Dirty(1)).unwrap();

    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let code = unsafe { libc::getrlimit(libc::RLIMIT_DATA, &mut limit) };
    assert_eq!(code, 0, "getrlimit(RLIMIT_DATA)");
    set_data_limit(&libc::rlimit {
        rlim_cur: (data_size() + MARGIN) as _,
        ..limit
    });
    assert!(pool.try_grow_to(2).is_err());
    assert_eq!(pool.capacity(), 1);
    assert!(pool.checkout(|| Dirty(2)).is_none());

    set_data_limit(&limit);
    assert_eq!(pool.try_grow_to(2), Ok(()));
    let mut second = pool.checkout(|| Dirty(2)).unwrap();
    second.extra_mut()[2 * MARGIN - 1] = 3;
    assert_eq!((**val, **second), (1, 2));

    assert!(pool.try_grow_to(4).is_err(), "more than the maximum");
    assert_eq!(pool.capacity(), 2);
}
