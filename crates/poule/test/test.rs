use poule::{Dirty, Pool};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread;

#[test]
pub fn test_checkout_checkin() {
    let mut pool: Pool<Dirty<i32>> = Pool::with_capacity(10);
    pool.grow_to(10);

    let mut val = pool.checkout(|| Dirty(0)).unwrap();
    assert_eq!(**val, 0);

    // Update the value & return to the pool
    *val = Dirty(1);
    drop(val);

    let val = pool.checkout(|| Dirty(0)).unwrap();
    assert_eq!(**val, 1);
}

#[test]
pub fn test_multiple_checkouts() {
    let mut pool: Pool<i32> = Pool::with_capacity(10);
    pool.grow_to(10);

    // Use this to hold on to the checkouts
    let mut vec = vec![];

    for _ in 0..10 {
        let mut i = pool.checkout(|| 0).unwrap();
        assert_eq!(*i, 0);
        *i = 1;
        vec.push(i);
    }
}

#[test]
pub fn test_depleting_pool() {
    let mut pool: Pool<i32> = Pool::with_capacity(5);
    pool.grow_to(5);

    let mut vec = vec![];

    for _ in 0..5 {
        vec.push(
            pool.checkout(|| {
                println!("initializing element A");
                0
            })
            .unwrap(),
        );
    }

    assert!(
        pool.checkout(|| {
            println!("initializing element B");
            0
        })
        .is_none()
    );
    drop(vec);
    println!("dropped vec");
    assert!(
        pool.checkout(|| {
            println!("initializing element C");
            0
        })
        .is_some()
    );
}

#[test]
pub fn test_resetting_pool() {
    let mut pool: Pool<Vec<i32>> = Pool::with_capacity(1);
    pool.grow_to(1);
    {
        let mut val = pool.checkout(Vec::new).unwrap();
        val.push(5);
        val.push(6);
    }
    {
        let val = pool.checkout(Vec::new).unwrap();
        assert!(val.is_empty());
    }
}

#[test]
pub fn test_growing() {
    let mut pool: Pool<i32> = Pool::with_capacity(10);

    assert!(pool.checkout(|| 0).is_none());

    pool.grow_to(5);

    // Use this to hold on to the checkouts
    let mut vec = vec![];

    for _ in 0..5 {
        let mut i = pool.checkout(|| 0).unwrap();
        assert_eq!(*i, 0);
        *i = 1;
        vec.push(i);
    }

    assert!(pool.checkout(|| 0).is_none());
    pool.grow_to(10);

    for _ in 0..5 {
        let mut i = pool.checkout(|| 0).unwrap();
        assert_eq!(*i, 0);
        *i = 1;
        vec.push(i);
    }

    assert!(pool.checkout(|| 0).is_none());
    //pool.grow_to(20, || 0);
    //assert!(pool.checkout().is_none());
}

#[derive(Clone, Default)]
struct Zomg;

impl Drop for Zomg {
    fn drop(&mut self) {
        println!("Dropping");
    }
}

#[test]
pub fn test_works_with_drop_types() {
    let mut pool: poule::Pool<Zomg> = poule::Pool::with_capacity(1);
    pool.grow_to(1);
}

#[test]
#[should_panic]
pub fn test_safe_when_init_panics() {
    let mut p = poule::Pool::<Zomg>::with_capacity(1);
    p.grow_to(1);
    let _ = p.checkout(|| panic!("oops"));
}

#[test]
pub fn test_failed_init_changes_nothing() {
    let mut pool: Pool<Dirty<i32>> = Pool::with_capacity(1);
    pool.grow_to(1);

    assert!(catch_unwind(AssertUnwindSafe(|| pool.checkout(|| panic!("oops")))).is_err());
    assert_eq!((pool.len(), pool.used()), (0, 0));

    let val = pool.checkout(|| Dirty(1)).unwrap();
    assert_eq!(**val, 1);
    assert_eq!((pool.len(), pool.used()), (1, 1));
}

#[test]
pub fn test_refused_growth_changes_nothing() {
    let mut pool: Pool<Dirty<i32>> = Pool::with_capacity(2);
    pool.grow_to(1);
    let val = pool.checkout(|| Dirty(1)).unwrap();

    assert!(catch_unwind(AssertUnwindSafe(|| pool.grow_to(3))).is_err());
    assert_eq!((pool.capacity(), pool.maximum_capacity()), (1, 2));
    assert!(pool.checkout(|| Dirty(2)).is_none());
    assert_eq!(**val, 1);

    pool.grow_to(2);
    assert_eq!(**pool.checkout(|| Dirty(2)).unwrap(), 2);
}

#[test]
#[should_panic(expected = "requested pool capacity too big")]
pub fn test_extra_bytes_that_cannot_be_rounded_up() {
    Pool::<Dirty<usize>>::with_extra(2, usize::MAX);
}

#[test]
#[should_panic(expected = "requested pool capacity too big")]
pub fn test_extra_bytes_that_leave_no_room_for_the_value() {
    Pool::<Dirty<usize>>::with_extra(2, usize::MAX - 7);
}

#[test]
#[should_panic(expected = "requested alignment too big")]
pub fn test_value_more_aligned_than_a_page() {
    #[repr(align(8192))]
    struct Aligned;
    Pool::<Dirty<Aligned>>::with_capacity(1);
}

#[test]
pub fn test_growing_to_less_changes_nothing() {
    let mut pool: Pool<Dirty<i32>> = Pool::with_capacity(6);
    pool.grow_to(5);
    let vals: Vec<_> = (0..5).map_while(|i| pool.checkout(|| Dirty(i))).collect();
    assert_eq!(vals.len(), 5);

    pool.grow_to(2);
    assert_eq!((pool.capacity(), pool.len(), pool.used()), (5, 5, 5));

    drop(vals);
    let vals: Vec<_> = (0..6).map_while(|i| pool.checkout(|| Dirty(i))).collect();
    assert_eq!(vals.len(), pool.capacity());
}

#[test]
pub fn test_value_outlives_pool() {
    let mut pool: Pool<Dirty<Vec<i32>>> = Pool::with_extra(2, 16);
    pool.grow_to(2);
    let mut val = pool.checkout(|| Dirty(vec![1])).unwrap();
    drop(pool);

    val.push(2);
    val.extra_mut().fill(3);
    assert_eq!(**val, [1, 2]);
    assert_eq!(val.extra(), [3; 16]);
}

#[test]
pub fn test_returns_from_other_threads() {
    let mut pool: Pool<Dirty<i32>> = Pool::with_capacity(4);
    pool.grow_to(4);

    let threads: Vec<_> = (0..32)
        .map(|i| {
            // The pool lends a value as soon as a thread gives one back.
            let mut val = loop {
                match pool.checkout(|| Dirty(0)) {
                    Some(val) => break val,
                    None => thread::yield_now(),
                }
            };
            thread::spawn(move || {
                **val = i;
                thread::yield_now();
                assert_eq!(**val, i);
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }

    assert_eq!(pool.used(), 0);
    let vals: Vec<_> = (0..5).map_while(|_| pool.checkout(|| Dirty(0))).collect();
    assert_eq!(vals.len(), 4);
}
