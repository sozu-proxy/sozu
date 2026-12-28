//! The bookkeeping of a pool, without its memory.
//!
//! [`Slots`] decides which slot is lent, takes it back, and never lends more
//! slots than there is room for. It knows a slot by its number only: it owns no
//! memory and makes no system call. Whoever drives it writes the values, grows
//! the memory, and says where the links of the free list live ([`Links`]):
//! [`Pool`](crate::Pool) drives it over its memory map, a simulation over a
//! `Vec`.

use std::sync::atomic::{self, AtomicUsize, Ordering};

/// Where the free list keeps its links, one per slot.
///
/// [`Pool`](crate::Pool) keeps the link of a slot beside its value, so that
/// lending a slot only reads memory that the borrower is about to use.
pub trait Links {
    /// Reads the link of a slot.
    fn next(&self, index: usize) -> usize;

    /// Writes the link of a slot.
    fn set_next(&self, index: usize, next: usize);
}

/// The link of a lent slot. Only debug builds write it.
const LENT: usize = usize::MAX;

/// The slots of a pool: which ones are free or lent, and how many there can be.
///
/// Slots are numbered from 0. The first [`initialized`](Self::initialized) ones
/// hold a value, and each of them is either lent or in the free list. The next
/// ones, up to [`capacity`](Self::capacity), have memory but no value yet. The
/// last ones, up to [`maximum_capacity`](Self::maximum_capacity), have no
/// memory.
///
/// The free list starts with the slot that was returned last, and ends with a
/// link to the first slot that holds no value. Giving a value to that slot and
/// counting it is therefore enough to make it free.
///
/// # Threads
///
/// Any thread can return a slot, at any time and without a lock:
/// [`checkin`](Self::checkin). All the rest is for one thread at a time: two
/// threads that lend would run into the ABA problem, and could lend the same
/// slot twice. [`Pool`](crate::Pool) asks for `&mut self` where this matters.
pub struct Slots {
    /// First slot of the free list, or `init` when the list is empty.
    head: AtomicUsize,
    /// Slots that hold a value.
    init: AtomicUsize,
    /// Slots that have memory.
    count: AtomicUsize,
    /// Slots that the pool can ever have.
    maximum: usize,
    /// Slots currently lent.
    used: AtomicUsize,
}

impl Slots {
    /// The slots of a pool that has no memory yet, and can grow to `maximum`.
    pub fn new(maximum: usize) -> Slots {
        debug_assert!(maximum < LENT, "{maximum} slots cannot be told apart");
        Slots {
            head: AtomicUsize::new(0),
            init: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
            maximum,
            used: AtomicUsize::new(0),
        }
    }

    /// How many slots hold a value, lent or free.
    #[inline]
    pub fn initialized(&self) -> usize {
        self.init.load(Ordering::Relaxed)
    }

    /// How many slots have memory.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// How many slots the pool can ever have.
    #[inline]
    pub fn maximum_capacity(&self) -> usize {
        self.maximum
    }

    /// How many slots are lent.
    #[inline]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// Raises the capacity to `count` slots, for which `grow` gets the memory.
    /// Nothing changes when there are already that many, when `count` is more
    /// than the maximum, or when `grow` fails.
    pub fn grow_to(
        &self,
        count: usize,
        grow: impl FnOnce() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        if count > self.maximum {
            return Err("cannot grow larger than the maximum number of entries");
        }

        let before = self.capacity();

        // Slots above a lower capacity would still hold values, lent or free.
        if count > self.capacity() {
            grow()?;
            self.count.store(count, Ordering::Relaxed);
        }

        debug_assert_eq!(
            self.capacity(),
            before.max(count),
            "a growth from {before} to {count} slots gives the larger of the two"
        );
        debug_assert!(
            self.initialized() <= self.capacity(),
            "{} slots hold a value, but only {} have memory",
            self.initialized(),
            self.capacity()
        );
        Ok(())
    }

    /// Lends the slot that was returned last. When no slot is free, `write`
    /// gives a value to one that never had any, which is lent instead. Returns
    /// `None` when all the slots that have memory are lent.
    ///
    /// Nothing changes when `write` panics. It must not lend from these slots:
    /// debug builds panic when it does.
    pub fn checkout(&self, links: &impl Links, write: impl FnOnce(usize)) -> Option<usize> {
        let mut lent = self.pop(links);
        if lent.is_none() && self.initialize(links, write) {
            lent = self.pop(links);
            debug_assert!(lent.is_some(), "a slot that was just written is free");
        }

        if cfg!(debug_assertions) {
            self.check_invariants(links);
        }
        lent
    }

    /// Takes back a lent slot, which becomes the next one to lend.
    pub fn checkin(&self, index: usize, links: &impl Links) {
        debug_assert!(
            index < self.capacity(),
            "slot {index} is returned to a pool of {}",
            self.capacity()
        );
        debug_assert_eq!(
            links.next(index),
            LENT,
            "slot {index} is returned, but it is not lent"
        );

        let mut next = self.head.load(Ordering::Relaxed);
        loop {
            // The link comes before the exchange, after which the slot can be
            // lent again.
            links.set_next(index, next);

            match self
                .head
                .compare_exchange(next, index, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => next = actual,
            }
        }

        // `check_invariants` reads this count, then the list: a return that it
        // finds counted has to be in the list.
        let counted = if cfg!(debug_assertions) {
            Ordering::Release
        } else {
            Ordering::Relaxed
        };
        let used = self.used.fetch_sub(1, counted);
        debug_assert!(used > 0, "more slots are returned than were lent");
    }

    /// Takes the first slot out of the free list, and counts it as lent.
    fn pop(&self, links: &impl Links) -> Option<usize> {
        let end = self.initialized();
        let mut index = self.head.load(Ordering::Acquire);
        loop {
            debug_assert!(index <= end, "the free list holds slot {index} of {end}");
            if index == end {
                return None;
            }

            let next = links.next(index);
            debug_assert!(next <= end, "slot {index} of {end} is linked to {next}");

            match self
                .head
                .compare_exchange(index, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => {
                    // A slot was returned meanwhile: re-acquire the memory
                    // before trying again with that one.
                    atomic::fence(Ordering::Acquire);
                    index = actual;
                }
            }
        }

        if cfg!(debug_assertions) {
            links.set_next(index, LENT);
        }
        self.used.fetch_add(1, Ordering::Relaxed);
        Some(index)
    }

    /// Gives a value to the first slot that holds none, which makes it free.
    /// Returns `false` when all the slots that have memory hold a value.
    fn initialize(&self, links: &impl Links, write: impl FnOnce(usize)) -> bool {
        let index = self.initialized();
        if index >= self.capacity() {
            return false;
        }

        // The slot is counted last, so that a `write` that panics changes
        // nothing.
        write(index);
        debug_assert_eq!(
            self.initialized(),
            index,
            "a slot was given a value while slot {index} was being written"
        );
        links.set_next(index, index + 1);
        self.init.store(index + 1, Ordering::Relaxed);
        true
    }

    /// Follows the free list, and panics unless every slot that holds a value
    /// is either free or lent.
    ///
    /// It is for the thread that lends: the others can only add slots to the
    /// list meanwhile. Debug builds run it at the end of
    /// [`checkout`](Self::checkout), but not of [`checkin`](Self::checkin),
    /// which any thread can call.
    pub fn check_invariants(&self, links: &impl Links) {
        let (init, count, maximum) = (self.initialized(), self.capacity(), self.maximum);
        assert!(
            init <= count && count <= maximum,
            "{init} slots hold a value, {count} have memory, {maximum} is the maximum"
        );

        // Read before the list: a slot returned in between is counted twice,
        // never forgotten.
        let used = self.used.load(Ordering::Acquire);

        let mut free = 0;
        let mut index = self.head.load(Ordering::Acquire);
        while index != init {
            assert!(index < init, "the free list holds slot {index} of {init}");
            free += 1;
            assert!(free <= init, "the free list has a cycle");

            let next = links.next(index);
            assert_ne!(next, LENT, "slot {index} is both free and lent");
            index = next;
        }
        assert!(
            used + free >= init,
            "{init} slots hold a value, but only {used} are lent and {free} free"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    type Table = [Cell<usize>; 4];

    impl Links for Table {
        fn next(&self, index: usize) -> usize {
            self[index].get()
        }

        fn set_next(&self, index: usize, next: usize) {
            self[index].set(next);
        }
    }

    /// Links that let another thread run once in the middle of an operation:
    /// right after it reads a link, or right before it writes one.
    struct Interrupted<'a, F> {
        table: &'a Table,
        at_a_read: Cell<bool>,
        at_a_write: Cell<bool>,
        other_thread: F,
    }

    fn at_a_read<F: Fn()>(table: &Table, other_thread: F) -> Interrupted<'_, F> {
        Interrupted {
            table,
            at_a_read: Cell::new(true),
            at_a_write: Cell::new(false),
            other_thread,
        }
    }

    fn at_a_write<F: Fn()>(table: &Table, other_thread: F) -> Interrupted<'_, F> {
        Interrupted {
            table,
            at_a_read: Cell::new(false),
            at_a_write: Cell::new(true),
            other_thread,
        }
    }

    impl<F: Fn()> Links for Interrupted<'_, F> {
        fn next(&self, index: usize) -> usize {
            let next = self.table.next(index);
            if self.at_a_read.take() {
                (self.other_thread)();
            }
            next
        }

        fn set_next(&self, index: usize, next: usize) {
            if self.at_a_write.take() {
                (self.other_thread)();
            }
            self.table.set_next(index, next);
        }
    }

    /// Four slots, the first three of which are lent.
    fn three_lent() -> (Slots, Table) {
        let (slots, table) = (Slots::new(4), Table::default());
        slots.grow_to(4, || Ok(())).expect("four is the maximum");
        for index in 0..3 {
            assert_eq!(slots.checkout(&table, |_| ()), Some(index));
        }
        (slots, table)
    }

    /// Lends slots until there are none left.
    fn lend_all(slots: &Slots, table: &Table) -> Vec<usize> {
        std::iter::from_fn(|| slots.checkout(table, |_| ())).collect()
    }

    #[test]
    fn a_growth_to_less_changes_nothing() {
        let (slots, table) = three_lent();
        for count in [4, 2, 0] {
            let grown = slots.grow_to(count, || panic!("no memory is needed"));
            assert_eq!((grown, slots.capacity()), (Ok(()), 4));
        }
        assert_eq!(lend_all(&slots, &table), [3]);
    }

    #[test]
    fn a_growth_without_memory_changes_nothing() {
        let (slots, table) = (Slots::new(4), Table::default());
        slots.grow_to(1, || Ok(())).expect("below the maximum");

        assert_eq!(slots.grow_to(3, || Err("no memory")), Err("no memory"));
        assert_eq!((slots.capacity(), slots.maximum_capacity()), (1, 4));
        assert_eq!(lend_all(&slots, &table), [0]);
    }

    #[test]
    fn a_slot_returned_during_another_return_is_kept() {
        let (slots, table) = three_lent();
        slots.checkin(0, &at_a_write(&table, || slots.checkin(2, &table)));

        assert_eq!(slots.used(), 1);
        assert_eq!(lend_all(&slots, &table), [0, 2, 3]);
    }

    #[test]
    fn a_slot_returned_during_a_loan_is_the_one_lent() {
        let (slots, table) = three_lent();
        slots.checkin(0, &table);
        let interrupted = at_a_read(&table, || slots.checkin(2, &table));

        assert_eq!(slots.checkout(&interrupted, |_| ()), Some(2));
        assert_eq!(lend_all(&slots, &table), [0, 3]);
    }

    #[test]
    fn a_slot_lent_during_a_return_is_not_free_after_it() {
        let (slots, table) = three_lent();
        slots.checkin(0, &table);
        let interrupted = at_a_write(&table, || {
            assert_eq!(slots.checkout(&table, |_| ()), Some(0));
        });

        slots.checkin(2, &interrupted);
        assert_eq!(slots.used(), 2);
        assert_eq!(lend_all(&slots, &table), [2, 3]);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a slot was given a value while slot 3 was being written")]
    fn a_loan_while_a_slot_is_written_is_refused() {
        let (slots, table) = three_lent();
        slots.checkout(&table, |_| {
            slots.checkout(&table, |_| ());
        });
    }
}
