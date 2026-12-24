//! A random walk ([`moonpool_walk`]) over [`Pool`], where a worker takes its
//! buffers, against a model of it: a stack of the values that came back.
//!
//! # What must hold
//!
//! 1. A value has one borrower at a time, and nobody else changes it, nor the
//!    extra bytes that come with it.
//! 2. The value that came back last is the next one lent, as its borrower left
//!    it, then reset. A new one is built only when none is free.
//! 3. A loan is refused when all the slots that have memory are lent, and only
//!    then.
//! 4. A growth that is refused, a growth to fewer slots, or a value that cannot
//!    be built, changes nothing.
//! 5. After every move, the counts of the pool are exact.
//! 6. A value is dropped once, when the pool and its last borrower are gone.
//!
//! # How it is driven
//!
//! Every move is made twice, and both must do what the model says:
//!
//! - on the bookkeeping of a pool alone, [`Slots`], over links that the walk
//!   holds. There the memory can run out, and other threads can act in the
//!   middle of a move: when a loan builds a value or reads a link, and when a
//!   return is about to write one;
//! - on a pool, over its memory map, where the content of the values is checked.
//!
//! One thread plays them all, so a memory ordering that is too weak is out of
//! reach here.

use std::{
    cell::{Cell, RefCell},
    convert::Infallible,
    mem::ManuallyDrop,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    rc::Rc,
};

use moonpool_walk::{Cx, Model, Phase, Walk, sometimes};
use poule::{
    Checkout, Pool, Reset,
    slots::{Links, Slots},
};
use sozu_sim::Campaign;

/// `SOZU_POOL_SIM_SEED`, `SOZU_POOL_SIM_SEEDS` and `SOZU_POOL_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "POOL",
    seeds: 256,
    steps: 400,
};

const FULL: &str = "a loan is refused";
const GROWN: &str = "the pool grows while all its slots are lent";
const NO_MEMORY: &str = "there is no memory to grow, and values are lent";
const FEWER: &str = "the pool is asked for fewer slots than are lent";
const NOT_BUILT: &str = "a value cannot be built while others are lent";
const BACK_DURING_BUILD: &str = "a value comes back while another one is built";
const BACK_DURING_LOAN: &str = "a value comes back while a free one is lent";
const BACK_DURING_RETURN: &str = "a value comes back while another one does";
const LENT_DURING_RETURN: &str = "a value is lent while another one comes back";
const SAME_FIRST: &str = "the first free slot is lent and back during a return";
const OUTLIVED: &str = "the pool is dropped while values are lent";

/// The largest pool. Half of them are far smaller, to be often empty or full.
const LARGEST: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Lend a value.
    Lend,
    /// Lend a value while other ones come back.
    LendDuringReturns,
    /// The same, but no value can be built if a new one is needed.
    LendWithoutValue,
    /// Write in a value that is lent.
    Write,
    /// Return a value.
    Return,
    /// Return a value while other ones are lent and come back.
    ReturnDuringOthers,
    /// Grow the pool, or ask it for no more than it has.
    Grow,
    /// Grow the pool past its maximum, then when there is no memory left.
    GrowInVain,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Pool {
        maximum: usize,
        capacity: usize,
        extra: usize,
    },
    Lent(Result<Option<Content>, NotBuilt>),
    Written(Content),
    Back(Content),
    Capacity(usize),
}

thread_local! {
    /// How many values of this seed were dropped.
    static DROPPED: Cell<usize> = const { Cell::new(0) };
}

/// What the pool lends. Its alignment makes the pool round the number of extra
/// bytes.
#[repr(align(64))]
struct Value {
    /// The last number that a borrower wrote.
    number: u64,
    resets: u32,
}

impl Reset for Value {
    fn reset(&mut self) {
        self.resets += 1;
    }
}

impl Drop for Value {
    fn drop(&mut self) {
        DROPPED.set(DROPPED.get() + 1);
    }
}

/// What a slot must hold: what its last borrower left there.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Content {
    slot: usize,
    number: u64,
    resets: u32,
    /// The value of all the extra bytes.
    fill: u8,
}

struct Loan {
    /// Never dropped by a seed that failed: a broken pool would panic again,
    /// and hide the seed.
    value: ManuallyDrop<Checkout<Value>>,
    content: Content,
}

impl Loan {
    fn check(&self) {
        let Content { slot, fill, .. } = self.content;
        assert_eq!(
            (self.value.number, self.value.resets),
            (self.content.number, self.content.resets),
            "the value in slot {slot} changed"
        );
        // Compared as slices, which is fast in a debug build too.
        let extra = self.value.extra();
        assert!(
            extra.is_empty() || (extra[0] == fill && extra[1..] == extra[..extra.len() - 1]),
            "the extra bytes of slot {slot} changed"
        );
    }

    /// Gives the value back to its pool.
    fn end(self) {
        drop(ManuallyDrop::into_inner(self.value));
    }
}

/// The bookkeeping of a pool alone, and the links of its free list.
struct Core {
    slots: Slots,
    links: Vec<Cell<usize>>,
}

impl Core {
    /// Lends a slot, while the `back` ones come back one by one.
    fn lend(&self, back: &[Loan], possible: bool) -> Result<Option<usize>, NotBuilt> {
        let back = RefCell::new(back.iter());
        let one_is_back = || {
            let loan = back.borrow_mut().next();
            loan.map(|loan| self.slots.checkin(loan.content.slot, self))
        };
        let links = Interrupted {
            core: self,
            at: At::Read,
            others: &|| {
                one_is_back();
            },
        };
        let slot = attempt(|| {
            self.slots.checkout(&links, |_| {
                one_is_back();
                build(possible);
            })
        });
        // Without a value to lend, it stops there: the rest comes back after it.
        while one_is_back().is_some() {}
        slot
    }

    /// Takes a slot back, while the `others` act.
    fn give_back(&self, slot: usize, others: &dyn Fn()) {
        let links = Interrupted {
            core: self,
            at: At::Write,
            others,
        };
        self.slots.checkin(slot, &links);
    }
}

impl Links for Core {
    fn next(&self, index: usize) -> usize {
        self.links[index].get()
    }

    fn set_next(&self, index: usize, next: usize) {
        self.links[index].set(next);
    }
}

/// When the other threads act, in the middle of a move.
#[derive(PartialEq)]
enum At {
    /// Right after it reads a link.
    Read,
    /// Right before it writes one.
    Write,
}

/// The links of the core, as the thread that makes a move sees them: the
/// `others` run each time that it reads one, or writes one.
struct Interrupted<'a> {
    core: &'a Core,
    at: At,
    others: &'a dyn Fn(),
}

impl Links for Interrupted<'_> {
    fn next(&self, index: usize) -> usize {
        let next = self.core.next(index);
        if self.at == At::Read {
            (self.others)();
        }
        next
    }

    fn set_next(&self, index: usize, next: usize) {
        if self.at == At::Write {
            (self.others)();
        }
        self.core.set_next(index, next);
    }
}

/// What unwinds out of the pool when a value cannot be built.
#[derive(Clone, Copy, Debug, PartialEq)]
struct NotBuilt;

fn build(possible: bool) {
    if !possible {
        // Unlike `panic!`, it prints nothing.
        resume_unwind(Box::new(NotBuilt));
    }
}

/// Runs a loan that may have no value to lend. Any other panic goes on.
fn attempt<T>(loan: impl FnOnce() -> T) -> Result<T, NotBuilt> {
    catch_unwind(AssertUnwindSafe(loan)).map_err(|panic| match panic.downcast() {
        Ok(not_built) => *not_built,
        Err(panic) => resume_unwind(panic),
    })
}

struct Lender {
    core: Rc<Core>,
    /// Gone at the end, before the last value is back or after it. Like a
    /// [`Loan`], a seed that failed does not drop it.
    pool: Option<ManuallyDrop<Pool<Value>>>,

    // The model.
    maximum: usize,
    capacity: usize,
    extra: usize,
    /// How many slots hold a value.
    built: usize,
    /// What the free slots hold. The one that came back last is at the end.
    free: Vec<Content>,
    lent: Vec<Loan>,
    /// The last number given to a value.
    number: u64,
}

impl Lender {
    /// Lends a value, while the `back` ones come back one by one. If a new one
    /// is needed, it is `possible` to build it or not.
    fn lend(&mut self, back: Vec<Loan>, possible: bool) -> Result<Option<Content>, NotBuilt> {
        let is_new = self.free.is_empty() && self.built < self.capacity;
        self.number += 1;
        let number = self.number;
        if is_new && possible {
            // The memory map starts with zeros.
            let (slot, resets, fill) = (self.built, 0, 0);
            self.free.push(Content {
                slot,
                number,
                resets,
                fill,
            });
            self.built += 1;
        }
        self.free.extend(back.iter().map(|loan| loan.content));
        let expected = if is_new && !possible {
            Err(NotBuilt)
        } else {
            Ok(self.free.pop())
        };

        sometimes!(is_new && !back.is_empty(), BACK_DURING_BUILD);
        sometimes!(!is_new && !back.is_empty(), BACK_DURING_LOAN);
        sometimes!(expected.is_err() && !self.lent.is_empty(), NOT_BUILT);

        let slot = expected.map(|content| content.map(|content| content.slot));
        assert_eq!(self.core.lend(&back, possible), slot, "the slot to lend");

        // Nothing can act while the pool reads a link: when it has a free value
        // to lend, the others are back before.
        let back = Cell::new(back);
        let all_are_back = || back.take().into_iter().for_each(Loan::end);
        if !is_new {
            all_are_back();
        }
        let pool = self.pool.as_mut().expect("the pool is still there");
        let value = attempt(|| {
            pool.checkout(|| {
                all_are_back();
                build(possible);
                Value { number, resets: 0 }
            })
        });
        match (value, expected) {
            (Ok(Some(value)), Ok(Some(mut content))) => {
                assert!(value.extra().len() >= self.extra, "too few extra bytes");
                content.resets += 1;
                let loan = Loan {
                    value: ManuallyDrop::new(value),
                    content,
                };
                loan.check();
                self.lent.push(loan);
            }
            (Ok(None), Ok(None)) | (Err(NotBuilt), Err(NotBuilt)) => {}
            (value, expected) => {
                let value = value.map(|value| value.map(|value| ManuallyDrop::new(value).number));
                panic!("the pool lends {value:?} and not {expected:?}");
            }
        }
        expected
    }

    /// Returns a value. The `others` act each time that it is about to be
    /// linked to the first free one.
    fn give_back(&mut self, loan: Loan, mut others: impl FnMut(&mut Self)) {
        loan.check();
        let core = self.core.clone();
        let others = RefCell::new(|| others(self));
        core.give_back(loan.content.slot, &|| (others.borrow_mut())());
        self.free.push(loan.content);
        loan.end();
    }

    /// Asks for `count` slots, when there is `memory` for more of them or not.
    fn grow(&mut self, count: usize, memory: bool) {
        let is_more = count > self.capacity;
        let is_refused = count > self.maximum || (is_more && !memory);
        let grown = self.core.slots.grow_to(count, || {
            assert!(count <= self.maximum, "memory is asked for {count} slots");
            if is_refused { Err("no memory") } else { Ok(()) }
        });
        assert_eq!(grown.is_err(), is_refused, "growing to {count}: {grown:?}");

        let lent = self.lent.len();
        sometimes!(
            is_more && lent > 0 && lent == self.capacity && !is_refused,
            GROWN
        );
        sometimes!(is_refused && lent > 0 && count <= self.maximum, NO_MEMORY);
        sometimes!(count < lent, FEWER);
        // The pool has real memory, which is never short here:
        // `test_growth_refused_by_the_system`
        // (`crates/poule/test/refused_growth.rs`) covers that.
        if memory {
            let pool = self.pool.as_mut().expect("the pool is still there");
            let grown = pool.try_grow_to(count);
            assert_eq!(grown.is_err(), is_refused, "growing to {count}: {grown:?}");
        }
        if !is_refused {
            self.capacity = self.capacity.max(count);
        }
    }

    /// One of the values that are lent, to return it.
    fn one(&mut self, cx: &mut Cx<'_, Self>) -> Option<Loan> {
        let index = cx.rng().index(self.lent.len())?;
        let loan = self.lent.swap_remove(index);
        cx.record(Event::Back(loan.content));
        Some(loan)
    }

    /// Up to three of them, to return them during a loan. None when it will be
    /// refused: nothing can happen in the middle of it.
    fn some(&mut self, cx: &mut Cx<'_, Self>) -> Vec<Loan> {
        let is_full = self.lent.len() == self.capacity;
        let count = if is_full { 0 } else { cx.rng().below(4) };
        (0..count).map_while(|_| self.one(cx)).collect()
    }

    fn drop_pool(&mut self) {
        drop(self.pool.take().map(ManuallyDrop::into_inner));
    }
}

impl Model for Lender {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let largest = if rng.chance(1, 2) { LARGEST } else { 5 };
        let maximum = 1 + rng.index(largest).expect("not empty");
        let capacity = rng.index(maximum + 1).expect("not empty");
        let extra = match rng.below(4) {
            0 => 0,
            1 => rng.index(5_000).expect("not empty"),
            _ => rng.index(200).expect("not empty"),
        };
        cx.record(Event::Pool {
            maximum,
            capacity,
            extra,
        });

        DROPPED.set(0);
        let core = Core {
            slots: Slots::new(maximum),
            links: vec![Cell::new(0); maximum],
        };
        let mut lender = Lender {
            core: Rc::new(core),
            pool: Some(ManuallyDrop::new(Pool::with_extra(maximum, extra))),
            maximum,
            capacity: 0,
            extra,
            built: 0,
            free: Vec::new(),
            lent: Vec::new(),
            number: 0,
        };
        lender.grow(capacity, true);
        lender
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Lend,
            Action::LendDuringReturns,
            Action::LendWithoutValue,
            Action::Write,
            Action::Return,
            Action::ReturnDuringOthers,
            Action::Grow,
            Action::GrowInVain,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (Action::Return, _) => 20,
            // Nothing new in the tail: all the values come back.
            (_, Phase::Quiet | Phase::Settle) => 0,
            (Action::Lend, _) => 20,
            (Action::LendDuringReturns | Action::ReturnDuringOthers, _) => 15,
            (Action::Write, _) => 15,
            (Action::LendWithoutValue, _) => 5,
            (Action::Grow | Action::GrowInVain, _) => 5,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        match action {
            Action::Lend => {
                let lent = self.lend(Vec::new(), true);
                sometimes!(lent == Ok(None), FULL);
                cx.record(Event::Lent(lent));
            }
            Action::LendDuringReturns | Action::LendWithoutValue => {
                let back = self.some(cx);
                let lent = self.lend(back, action != Action::LendWithoutValue);
                cx.record(Event::Lent(lent));
            }
            Action::Write => {
                let Some(index) = cx.rng().index(self.lent.len()) else {
                    return;
                };
                self.number += 1;
                let Loan { value, content } = &mut self.lent[index];
                content.number = self.number;
                content.fill = cx.rng().next_u64() as u8;
                value.number = content.number;
                value.extra_mut().fill(content.fill);
                cx.record(Event::Written(*content));
            }
            Action::Return => {
                if let Some(loan) = self.one(cx) {
                    self.give_back(loan, |_| ());
                }
            }
            Action::ReturnDuringOthers => {
                let Some(loan) = self.one(cx) else {
                    return;
                };
                let mut moves = 1 + cx.rng().below(4);
                self.give_back(loan, |lender| {
                    let first = lender.free.last().copied();
                    while moves > 0 && cx.rng().chance(2, 3) {
                        moves -= 1;
                        if cx.rng().chance(1, 2) {
                            let lent = lender.lend(Vec::new(), true);
                            sometimes!(matches!(lent, Ok(Some(_))), LENT_DURING_RETURN);
                            cx.record(Event::Lent(lent));
                        } else if let Some(other) = lender.one(cx) {
                            sometimes!(true, BACK_DURING_RETURN);
                            lender.give_back(other, |_| ());
                        }
                    }
                    // The return cannot see that anything happened.
                    let firsts = first.zip(lender.free.last().copied());
                    let is_same = firsts.is_some_and(|(a, b)| a.slot == b.slot && a != b);
                    sometimes!(is_same, SAME_FIRST);
                });
            }
            Action::Grow => {
                let any = cx.rng().index(self.maximum + 1).expect("not empty");
                let few_more = self.capacity + cx.rng().index(4).expect("not empty");
                let is_any = cx.rng().chance(1, 2);
                self.grow(
                    if is_any {
                        any
                    } else {
                        few_more.min(self.maximum)
                    },
                    true,
                );
                cx.record(Event::Capacity(self.capacity));
            }
            Action::GrowInVain => {
                let count = cx.rng().index(self.maximum + 1).expect("not empty");
                self.grow(self.maximum + 1 + count, true);
                self.grow(count, false);
            }
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    /// Half of the pools go before the values that they lent.
    fn calm(&mut self, cx: &mut Cx<'_, Self>) {
        if cx.rng().chance(1, 2) {
            sometimes!(!self.lent.is_empty(), OUTLIVED);
            self.drop_pool();
        }
    }

    fn check(&mut self) {
        for loan in &self.lent {
            loan.check();
        }

        let counts = [self.lent.len(), self.built, self.capacity, self.maximum];
        let slots = &self.core.slots;
        slots.check_invariants(&*self.core);
        assert_eq!(
            [
                slots.used(),
                slots.initialized(),
                slots.capacity(),
                slots.maximum_capacity()
            ],
            counts,
            "slots of the core: lent, with a value, with memory, possible"
        );
        if let Some(pool) = &self.pool {
            assert_eq!(
                [
                    pool.used(),
                    pool.len(),
                    pool.capacity(),
                    pool.maximum_capacity()
                ],
                counts,
                "slots of the pool: lent, with a value, with memory, possible"
            );
        }

        let is_gone = self.pool.is_none() && self.lent.is_empty();
        let dropped = if is_gone { self.built } else { 0 };
        assert_eq!(DROPPED.get(), dropped, "values dropped of {}", self.built);
    }

    fn converged(&self) -> Result<(), String> {
        if self.lent.is_empty() {
            return Ok(());
        }
        Err(format!("{} values are still lent", self.lent.len()))
    }

    fn finish(&mut self) {
        if self.pool.is_none() {
            return;
        }
        // All that came back can be lent again, and not one more.
        for _ in 0..=self.capacity {
            self.lend(Vec::new(), true).expect("it can be built");
        }
        assert_eq!(self.lent.len(), self.capacity, "a value was not lent again");
        while let Some(loan) = self.lent.pop() {
            self.give_back(loan, |_| ());
        }
        self.drop_pool();
        self.check();
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            FULL,
            GROWN,
            NO_MEMORY,
            FEWER,
            NOT_BUILT,
            BACK_DURING_BUILD,
            BACK_DURING_LOAN,
            BACK_DURING_RETURN,
            LENT_DURING_RETURN,
            SAME_FIRST,
            OUTLIVED,
        ]
    }

    fn describe(&self) -> String {
        let lent: Vec<_> = self.lent.iter().map(|loan| loan.content).collect();
        format!(
            "{} slots of {} have memory, {} a value\nfree: {:?}\nlent: {lent:?}",
            self.capacity, self.maximum, self.built, self.free
        )
    }
}

fn walk() -> Walk<Lender> {
    // No message and nothing to crash: every step is one of the actions. Each
    // settle round returns one value.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(u64::try_from(LARGEST).expect("a small pool"))
}

#[test]
fn pool_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn pool_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
