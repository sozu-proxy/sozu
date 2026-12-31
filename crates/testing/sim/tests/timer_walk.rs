//! A random walk ([`moonpool_walk`]) over [`Timer`], the wheel that holds every
//! timeout of a worker, against a model of it: a plain list of deadlines.
//!
//! # What must hold
//!
//! The wheel counts time in ticks (100 ms in a worker) and rounds a deadline to
//! the nearest one, so a timeout may be a little early or late. The model says
//! by how much; the rest is exact.
//!
//! 1. A timeout is delivered once, never after it was cancelled or moved, and
//!    less than a tick before its deadline.
//! 2. A drained wheel holds nothing overdue: what is left expires later, or
//!    was armed less than two ticks ago.
//! 3. The date at which a drained wheel asks to be polled again
//!    ([`Timer::next_poll_date`]) is still ahead, and no later than what the
//!    first timeout needs. The event loop sleeps until then.
//! 4. The handle of a timeout that was delivered cancels nothing.
//! 5. An event loop that only wakes up at those dates delivers everything.
//!
//! # How it is driven
//!
//! Through the methods a worker calls, in the form that takes the time as an
//! argument, which the others delegate to. Between two deliveries of one drain
//! the walk arms, moves and cancels timeouts, as the sessions that expire do.
//! Half of the seeds use the wheel of a worker; the others a smaller one, where
//! timeouts share a slot far more often.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    fmt::Write,
    time::{Duration, Instant},
};

use moonpool_walk::{Cx, Model, Phase, Rng, Walk, sometimes};
use sozu_proto::timer::{Builder, Timeout, Timer};
use sozu_sim::Campaign;

/// `SOZU_TIMER_SIM_SEED`, `SOZU_TIMER_SIM_SEEDS` and `SOZU_TIMER_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "TIMER",
    seeds: 256,
    steps: 600,
};

const EARLY: &str = "a timeout is delivered before its deadline";
const LONG: &str = "a timeout waits for more than a turn of the wheel";
const NESTED: &str = "a timeout is armed between two deliveries of a drain";
const LAST_OF_NEXT_TICK: &str = "the only timeout of the next tick is cancelled";
const STALE: &str = "a delivered timeout is cancelled while others are armed";

/// The longest delay is under this many turns of the wheel.
const TURNS: u64 = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Arm a timeout.
    Arm,
    /// Move a timeout that is armed.
    Move,
    /// Cancel a timeout that is armed.
    Cancel,
    /// Cancel a timeout that was delivered.
    CancelLate,
    /// Let time pass while the event loop is busy.
    Work,
    /// Take one expired timeout, if there is one.
    Poll,
    /// Sleep until the wheel asks to be polled, then drain it.
    Sleep,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Wheel { tick: Duration, slots: usize },
    Now(Duration),
    Armed { id: u64, deadline: Duration },
    Delivered(u64),
    Cancelled(u64),
    Drained,
}

/// Times are counted from tick 0 of the wheel.
#[derive(Debug)]
struct Armed {
    handle: Timeout,
    at: Duration,
    deadline: Duration,
}

struct Wheel {
    timer: Timer<u64>,
    start: Instant,
    tick: Duration,
    slots: u32,
    now: Duration,
    /// When a poll last found nothing more to deliver.
    drained_at: Duration,
    /// Whether that was the last poll.
    drained: bool,
    armed: BTreeMap<u64, Armed>,
    delivered: Vec<Timeout>,
    next_id: u64,
}

impl Wheel {
    /// From when the wheel must have delivered a timeout. A timeout is never
    /// put in the tick that is under way nor in the next one, so a short delay
    /// may take two ticks.
    fn due(&self, armed: &Armed) -> Duration {
        armed.deadline.max(armed.at + 2 * self.tick)
    }

    fn next_poll_date(&self) -> Duration {
        let date = self.timer.next_poll_date();
        date.expect("the wheel always gives a date") - self.start
    }

    fn arm(&mut self, handle: Timeout, id: u64, delay: Duration, cx: &mut Cx<'_, Self>) {
        let deadline = self.now + delay;
        cx.record(Event::Armed { id, deadline });
        sometimes!(!self.drained, NESTED);
        let armed = Armed {
            handle,
            at: self.now,
            deadline,
        };
        self.armed.insert(id, armed);
    }

    /// Take a timeout that is armed out of the model, to cancel it.
    fn disarm(&mut self, cx: &mut Cx<'_, Self>) -> Option<(u64, Armed)> {
        let index = cx.rng().index(self.armed.len())?;
        let id = *self.armed.keys().nth(index)?;
        let armed = self.armed.remove(&id)?;
        cx.record(Event::Cancelled(id));
        let next_tick = self.drained_at + 3 * self.tick / 2;
        let is_next = |armed: &Armed| armed.deadline < next_tick;
        sometimes!(
            self.drained && is_next(&armed) && !self.armed.values().any(is_next),
            LAST_OF_NEXT_TICK
        );
        Some((id, armed))
    }

    /// Take one expired timeout. `false` when there is none.
    fn poll(&mut self, cx: &mut Cx<'_, Self>) -> bool {
        let Some(id) = self.timer.poll_at(self.start + self.now) else {
            self.drained = true;
            self.drained_at = self.now;
            cx.record(Event::Drained);
            for (id, armed) in &self.armed {
                assert!(
                    self.now < self.due(armed),
                    "timeout {id} is overdue: {armed:?} is still there at {:?}",
                    self.now
                );
            }
            return false;
        };
        self.drained = false;
        cx.record(Event::Delivered(id));
        let armed = self.armed.remove(&id).unwrap_or_else(|| {
            panic!("timeout {id} is delivered twice, or after it was cancelled")
        });
        assert!(
            armed.deadline < self.now + self.tick,
            "timeout {id} is delivered at {:?}, too early for {armed:?}",
            self.now
        );
        sometimes!(self.now < armed.deadline, EARLY);
        sometimes!(armed.deadline - armed.at > self.slots * self.tick, LONG);
        self.delivered.push(armed.handle);
        true
    }

    /// From nothing to a few turns of the wheel, mostly a few ticks.
    fn delay(&self, rng: &mut Rng) -> Duration {
        let tick = u64::try_from(self.tick.as_micros()).expect("a tick is short");
        let turn = tick * u64::from(self.slots);
        Duration::from_micros(match rng.below(8) {
            0 => 0,
            1 | 2 => rng.below(2 * tick),
            3..=5 => rng.below(20 * tick),
            6 => rng.below(turn),
            _ => turn * rng.below(TURNS) + rng.below(2 * tick),
        })
    }

    fn pass(&mut self, time: Duration, cx: &mut Cx<'_, Self>) {
        self.now += time;
        cx.record(Event::Now(self.now));
    }
}

impl Model for Wheel {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let (tick, slots) = if rng.chance(1, 2) {
            (100, 256)
        } else {
            let ticks = [1, 7, 100, 1_000];
            let slots = [1, 2, 4, 16];
            (
                *rng.pick(&ticks).expect("not empty"),
                *rng.pick(&slots).expect("not empty"),
            )
        };
        let tick = Duration::from_millis(tick);
        cx.record(Event::Wheel { tick, slots });
        let start = Instant::now();
        Wheel {
            timer: Builder::default()
                .tick_duration(tick)
                .num_slots(slots)
                .capacity(64)
                .build_at(start),
            start,
            tick,
            slots: u32::try_from(slots).expect("a small wheel"),
            now: Duration::ZERO,
            drained_at: Duration::ZERO,
            drained: true,
            armed: BTreeMap::new(),
            delivered: Vec::new(),
            next_id: 0,
        }
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Arm,
            Action::Move,
            Action::Cancel,
            Action::CancelLate,
            Action::Work,
            Action::Poll,
            Action::Sleep,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (Action::Sleep, _) => 15,
            // Nothing new in the tail: what is armed must come out of it.
            (_, Phase::Quiet | Phase::Settle) => 0,
            (Action::Arm, _) => 25,
            (Action::Move, _) => 15,
            (Action::Cancel, _) => 10,
            (Action::CancelLate, _) => 5,
            (Action::Work | Action::Poll, _) => 15,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        let now = self.start + self.now;
        match action {
            Action::Arm => {
                let (id, delay) = (self.next_id, self.delay(cx.rng()));
                self.next_id += 1;
                let handle = self.timer.set_timeout_from(now, delay, id);
                self.arm(handle, id, delay, cx);
            }
            Action::Move => {
                if let Some((id, armed)) = self.disarm(cx) {
                    let delay = self.delay(cx.rng());
                    let handle = self.timer.reset_timeout_from(now, &armed.handle, delay);
                    let handle = handle.expect("a timeout that is armed can be moved");
                    self.arm(handle, id, delay, cx);
                }
            }
            Action::Cancel => {
                if let Some((id, armed)) = self.disarm(cx) {
                    let cancelled = self.timer.cancel_timeout(&armed.handle);
                    assert_eq!(cancelled, Some(id), "cancelling {armed:?}");
                }
            }
            Action::CancelLate => {
                if let Some(handle) = cx.rng().pick(&self.delivered) {
                    sometimes!(!self.armed.is_empty(), STALE);
                    let cancelled = self.timer.cancel_timeout(handle);
                    assert_eq!(cancelled, None, "{handle:?} cancelled another timeout");
                }
            }
            Action::Work => {
                let time = self.delay(cx.rng());
                self.pass(time, cx);
            }
            Action::Poll => {
                self.poll(cx);
            }
            Action::Sleep => {
                while self.poll(cx) {}
                if !self.armed.is_empty() {
                    let sleep = self.next_poll_date().saturating_sub(self.now);
                    self.pass(sleep, cx);
                    while self.poll(cx) {}
                }
            }
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        // Half drained, the wheel does not know its next date, and nobody asks.
        if !self.drained {
            return;
        }
        let date = self.next_poll_date();
        assert!(
            date > self.drained_at,
            "drained at {:?}, the wheel asks to be polled at {date:?}, which is past",
            self.drained_at
        );
        for (id, armed) in &self.armed {
            assert!(
                date <= self.due(armed) + self.tick / 2,
                "polled at {date:?}, the wheel would be late for timeout {id}, {armed:?}"
            );
        }
    }

    fn converged(&self) -> Result<(), String> {
        if self.armed.is_empty() {
            return Ok(());
        }
        Err(format!("still armed: {:?}", self.armed))
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[EARLY, LONG, NESTED, LAST_OF_NEXT_TICK, STALE]
    }

    fn describe(&self) -> String {
        let mut state = format!(
            "at {:?}, drained at {:?}, next poll at {:?}",
            self.now,
            self.drained_at,
            self.next_poll_date()
        );
        for (id, armed) in &self.armed {
            write!(state, "\n{id}: {armed:?}").expect("a string takes it");
        }
        state
    }
}

fn walk() -> Walk<Wheel> {
    // No message and nothing to crash: every step is one of the actions. Each
    // settle round sleeps for a tick at least, so this many reach every
    // deadline.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(TURNS * 256)
}

#[test]
fn timer_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn timer_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
