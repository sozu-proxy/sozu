//! # A store of reusable values.
//!
//! A value is built by the first loan that needs it, then reused.
//!
//! Values can be checked out when needed, operated on, and will automatically
//! be returned to the pool when they go out of scope. It can be used when
//! handling values that are expensive to create. Based on the [object pool
//! pattern](http://en.wikipedia.org/wiki/Object_pool_pattern).
//!
//! Example:
//!
//! ```
//! use poule::{Pool, Dirty};
//! use std::thread;
//!
//! let mut pool = Pool::with_capacity(20);
//! pool.grow_to(10);
//!
//! let mut vec = pool.checkout(|| Dirty(Vec::with_capacity(16_384))).unwrap();
//!
//! // Do some work with the value, this can happen in another thread
//! thread::spawn(move || {
//!     for i in 0..10_000 {
//!         vec.push(i);
//!     }
//!
//!     assert_eq!(10_000, vec.len());
//! }).join();
//!
//! // The vec will have been returned to the pool by now
//! let vec = pool.checkout(|| Dirty(Vec::with_capacity(16_384))).unwrap();
//!
//! // The pool operates LIFO, so this vec will be the same value that was used
//! // in the thread above. The value will also be left as it was when it was
//! // returned to the pool, this may or may not be desirable depending on the
//! // use case.
//! assert_eq!(10_000, vec.len());
//!
//! ```
//!
//! ## Threading
//!
//! Checking out values from the pool requires a mutable reference to the pool
//! so cannot happen concurrently across threads, but returning values to the
//! pool is thread safe and lock free, so if the value being pooled is `Sync`
//! then `Checkout<T>` is `Sync` as well.
//!
//! The easiest way to have a single pool shared across many threads would be
//! to wrap `Pool` in a mutex.
pub use reset::{Dirty, Reset};
use slots::{Links, Slots};
use std::cell::UnsafeCell;
use std::sync::Arc;
use std::{mem, ops, ptr, slice, thread};

mod mmap;
mod reset;
pub mod slots;

/// A pool of reusable values
pub struct Pool<T: Reset> {
    inner: Arc<PoolInner<T>>,
}

impl<T: Reset> Pool<T> {
    /// Creates a new pool that can contain up to `maximum` entries.
    pub fn with_capacity(maximum: usize) -> Pool<T> {
        Self::with_extra(maximum, 0)
    }

    /// Creates a new pool that can contain up to `maximum` entries.
    /// each entry can have `extra` additional bytes to store data
    ///
    /// # Panics
    ///
    /// When the entries do not fit in memory, or need to be more aligned than a
    /// memory page.
    pub fn with_extra(maximum: usize, extra: usize) -> Pool<T> {
        Pool {
            inner: Arc::new(PoolInner::with_capacity(maximum, extra)),
        }
    }

    /// Raises the capacity of the pool to `count` values. It is never lowered:
    /// nothing changes when the pool already has that many.
    ///
    /// # Panics
    ///
    /// When `count` is more than [`maximum_capacity`](Self::maximum_capacity),
    /// or when the system refuses the memory.
    pub fn grow_to(&mut self, count: usize) {
        self.try_grow_to(count).expect("could not grow pool");
    }

    /// Like [`grow_to`](Self::grow_to), but tells why the pool cannot grow
    /// instead of panicking. The pool is then as it was.
    pub fn try_grow_to(&mut self, count: usize) -> Result<(), &'static str> {
        // SAFETY: `&mut self` is the only handle on the pool, and nothing else
        // grows it.
        unsafe { self.inner.grow_to(count) }
    }

    /// Checkout a value from the pool. Returns `None` if the pool is currently
    /// at capacity.
    ///
    /// `init` builds the value when none is free and the capacity allows one
    /// more. New or reused, the value is then reset with [`Reset::reset`]: a
    /// [`Dirty`] one keeps the state that its last borrower left.
    pub fn checkout<F>(&mut self, init: F) -> Option<Checkout<T>>
    where
        F: Fn() -> T,
    {
        // SAFETY: `&mut self` is the only handle on the pool, and nothing else
        // takes values out of it.
        let entry = unsafe { self.inner.checkout(init) }?;
        let mut checkout = Checkout {
            entry,
            inner: self.inner.clone(),
        };
        checkout.reset();
        Some(checkout)
    }

    pub fn capacity(&self) -> usize {
        self.inner.slots.capacity()
    }

    pub fn maximum_capacity(&self) -> usize {
        self.inner.slots.maximum_capacity()
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.inner.slots.initialized()
    }

    pub fn memory_size(&self) -> usize {
        self.capacity() * self.inner.entries.entry_size
    }

    pub fn used(&self) -> usize {
        self.inner.slots.used()
    }
}

unsafe impl<T: Send + Reset> Send for Pool<T> {}

/// A handle to a checked out value. When dropped out of scope, the value will
/// be returned to the pool.
pub struct Checkout<T> {
    entry: *mut Entry<T>,
    inner: Arc<PoolInner<T>>,
}

impl<T> Checkout<T> {
    /// Read access to the raw bytes
    pub fn extra(&self) -> &[u8] {
        // SAFETY: the entry is followed by that many bytes of the memory map,
        // which belong to this handle like the entry itself.
        unsafe { slice::from_raw_parts(self.extra_ptr(), self.entry().extra) }
    }

    /// Write access to the extra bytes
    pub fn extra_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `extra`, and `&mut self` is the only way to them.
        unsafe { slice::from_raw_parts_mut(self.extra_ptr(), self.entry().extra) }
    }

    fn extra_ptr(&self) -> *mut u8 {
        // SAFETY: the extra bytes start at the end of the entry, inside the
        // memory map or, when there are none, one past its end at most.
        unsafe { self.entry.add(1).cast() }
    }

    fn entry(&self) -> &Entry<T> {
        // SAFETY: an entry is initialized before it is lent, stays in place
        // while `inner` keeps the memory map, and belongs to this handle.
        unsafe { &*self.entry }
    }

    fn entry_mut(&mut self) -> &mut Entry<T> {
        // SAFETY: as in `entry`, and `&mut self` is the only way to it.
        unsafe { &mut *self.entry }
    }
}

impl<T> ops::Deref for Checkout<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.entry().data
    }
}

impl<T> ops::DerefMut for Checkout<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.entry_mut().data
    }
}

impl<T> Drop for Checkout<T> {
    fn drop(&mut self) {
        // SAFETY: the pool lent this entry, which is not used after this.
        unsafe { self.inner.checkin(self.entry) }
    }
}

unsafe impl<T: Send> Send for Checkout<T> {}
unsafe impl<T: Sync> Sync for Checkout<T> {}

/// What the pool and the values it lent share: the bookkeeping of the entries,
/// and the memory they live in.
struct PoolInner<T> {
    slots: Slots,
    entries: Entries<T>,
    memory: UnsafeCell<mmap::GrowableMemoryMap>, // Ownership of raw memory
}

// Max size of the pool
const MAX: usize = usize::MAX >> 1;

impl<T> PoolInner<T> {
    fn with_capacity(count: usize, extra: usize) -> PoolInner<T> {
        // The required alignment for the entry. The start of the entry must
        // align with this number
        let align = mem::align_of::<Entry<T>>();

        // Check that the capacity is not too large
        assert!(count < MAX, "requested pool size too big");
        assert!(
            align > 0,
            "something weird is up with the requested alignment"
        );
        // The memory map starts on a page, and on nothing larger for sure.
        assert!(align <= mmap::PAGE_SIZE, "requested alignment too big");

        let mask = align - 1;

        // Calculate the size of each entry. The extra bytes are immediately
        // after the entry, and there are enough of them for the next entry to
        // be aligned. A size that wrapped around would be smaller than the
        // entry, and the entries would overlap.
        let entry_size = extra
            .checked_next_multiple_of(align)
            .and_then(|extra| extra.checked_add(mem::size_of::<Entry<T>>()))
            .expect("requested pool capacity too big");

        // This should always be true, but let's check it anyway
        assert!(entry_size & mask == 0, "entry size is not aligned");

        // Ensure that the total memory needed is possible. It must be
        // representable by an `isize` value in order for pointer offset to
        // work.
        assert!(
            entry_size.checked_mul(count).is_some(),
            "requested pool capacity too big"
        );
        assert!(entry_size * count < MAX, "requested pool capacity too big");

        let size = count * entry_size;

        // Allocate the memory
        let memory = mmap::GrowableMemoryMap::new(size).expect("could not generate memory map");

        PoolInner {
            slots: Slots::new(count),
            entries: Entries {
                ptr: memory.ptr().cast(),
                entry_size,
            },
            memory: UnsafeCell::new(memory),
        }
    }

    /// # Safety
    ///
    /// One thread at a time can grow the pool or take values out of it.
    unsafe fn grow_to(&self, count: usize) -> Result<(), &'static str> {
        self.slots.grow_to(count, || {
            // SAFETY: nothing else reaches the map: the entries are read and
            // written through their own pointer.
            let memory = unsafe { &mut *self.memory.get() };
            memory.grow_to(count * self.entries.entry_size)
        })
    }

    /// # Safety
    ///
    /// One thread at a time can grow the pool or take values out of it.
    unsafe fn checkout<F>(&self, initializer: F) -> Option<*mut Entry<T>>
    where
        F: Fn() -> T,
    {
        let index = self.slots.checkout(&self.entries, |index| {
            let entry = Entry {
                data: initializer(),
                next: 0, // `slots` writes the link
                extra: self.entries.entry_size - mem::size_of::<Entry<T>>(),
            };
            // SAFETY: `slots` has memory for this entry, that nobody uses yet.
            unsafe { self.entries.get(index).write(entry) }
        })?;
        Some(self.entries.get(index))
    }

    /// # Safety
    ///
    /// `entry` was lent by this pool, and its borrower does not use it any more.
    unsafe fn checkin(&self, entry: *mut Entry<T>) {
        self.slots
            .checkin(self.entries.index_of(entry), &self.entries);
    }
}

impl<T> Drop for PoolInner<T> {
    fn drop(&mut self) {
        // Skipped while a panic unwinds, when a failed check would abort.
        if cfg!(debug_assertions) && !thread::panicking() {
            self.slots.check_invariants(&self.entries);
            assert_eq!(self.slots.used(), 0, "every value is back in the pool");
        }

        for index in 0..self.slots.initialized() {
            // SAFETY: this entry is initialized, and nobody uses it any more.
            unsafe { ptr::drop_in_place(self.entries.get(index)) }
        }
    }
}

/// The memory map, seen as an array of entries.
struct Entries<T> {
    ptr: *mut Entry<T>, // Pointer to first entry
    entry_size: usize,  // Byte size of each entry
}

impl<T> Entries<T> {
    fn get(&self, index: usize) -> *mut Entry<T> {
        // SAFETY: the memory map is as large as the maximum number of entries,
        // and `Slots` stays below it.
        unsafe { self.ptr.byte_add(index * self.entry_size) }
    }

    fn index_of(&self, entry: *mut Entry<T>) -> usize {
        (entry.addr() - self.ptr.addr()) / self.entry_size
    }
}

/// The link of an entry is in the entry itself. [`Slots`] only asks for the one
/// of an initialized entry that is free, or that is being lent or returned: no
/// borrower uses it.
impl<T> Links for Entries<T> {
    fn next(&self, index: usize) -> usize {
        // SAFETY: the entry is initialized, and nobody is writing to it.
        unsafe { (*self.get(index)).next }
    }

    fn set_next(&self, index: usize, next: usize) {
        // SAFETY: the entry is initialized, and nobody else is using it.
        unsafe { (*self.get(index)).next = next }
    }
}

struct Entry<T> {
    data: T,      // Keep first
    next: usize,  // Index of next available entry
    extra: usize, // Number of extra byts available
}
