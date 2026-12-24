//! How much of the audit trail the refused requests may take.
//!
//! `command_allowed_uids` refuses a request before its dispatch, and nothing
//! slows down the peer that sent it: it can ask again as fast as the main
//! process answers. A line of the audit trail per refusal would let it fill the
//! disk, so the refusals of one actor for one order share a line per
//! [`LINE_PERIOD`]. The first refusal writes it at once, and the first one after
//! the period says how many the next line stands for: itself, and those that
//! wrote nothing.
//!
//! The ledger is not part of an upgrade snapshot: a new main process starts its
//! periods anew, which costs one more line per actor and order.

use std::{
    collections::HashMap,
    mem::{Discriminant, take},
    time::{Duration, Instant},
};

use sozu_command_lib::proto::command::request::RequestType;

/// How long the refusals of one actor for one order share a line.
const LINE_PERIOD: Duration = Duration::from_secs(60);

/// How many periods the ledger follows actor by actor. Beyond, all the actors
/// share one period per order: a peer that holds many UIDs, as the owner of a
/// user namespace does, gains no more lines from them.
const ACTOR_PERIODS: usize = 1024;

#[derive(Debug)]
struct Period {
    ends: Instant,
    /// Refusals that no line has told yet.
    untold: u64,
}

/// The refusals that the audit trail has told, and those it has yet to tell.
#[derive(Debug, Default)]
pub(crate) struct RefusalLedger {
    /// Per UID, `None` when the actors share the period, and per order.
    periods: HashMap<(Option<u32>, Discriminant<RequestType>), Period>,
}

impl RefusalLedger {
    /// Account for one more refusal. Returns how many refusals the line to
    /// write now stands for, or `None` when this one has to wait for the next
    /// line.
    pub(crate) fn refuse(
        &mut self,
        uid: Option<u32>,
        order: Discriminant<RequestType>,
        now: Instant,
    ) -> Option<u64> {
        let mut key = (uid, order);
        if !self.periods.contains_key(&key) && self.periods.len() >= ACTOR_PERIODS {
            self.periods.retain(|_, period| now < period.ends);
            if self.periods.len() >= ACTOR_PERIODS {
                key.0 = None;
            }
        }
        let period = self.periods.entry(key).or_insert(Period {
            ends: now,
            untold: 0,
        });
        period.untold += 1;
        let told = (period.ends <= now).then(|| take(&mut period.untold));
        if told.is_some() {
            period.ends = now + LINE_PERIOD;
        }
        debug_assert!(told != Some(0), "a line stands for one refusal at least");
        debug_assert!(
            now < period.ends && period.ends <= now + LINE_PERIOD,
            "a refusal is always within a period"
        );
        self.check_invariants();
        told
    }

    fn check_invariants(&self) {
        debug_assert!(
            self.periods.keys().filter(|(uid, _)| uid.is_some()).count() <= ACTOR_PERIODS,
            "the periods of the actors stay bounded"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::mem::discriminant;

    use sozu_command_lib::proto::command::{ListWorkers, Status};

    use super::*;

    fn status() -> Discriminant<RequestType> {
        discriminant(&RequestType::Status(Status {}))
    }

    fn list_workers() -> Discriminant<RequestType> {
        discriminant(&RequestType::ListWorkers(ListWorkers {}))
    }

    #[test]
    fn a_line_stands_for_the_refusals_since_the_last_one() {
        let mut ledger = RefusalLedger::default();
        let start = Instant::now();
        let just_before = start + LINE_PERIOD - Duration::from_nanos(1);
        assert_eq!(ledger.refuse(Some(1000), status(), start), Some(1));
        for _ in 0..500 {
            assert_eq!(ledger.refuse(Some(1000), status(), start), None);
        }
        assert_eq!(ledger.refuse(Some(1000), status(), just_before), None);
        let next = start + LINE_PERIOD;
        assert_eq!(ledger.refuse(Some(1000), status(), next), Some(502));
        assert_eq!(ledger.refuse(Some(1000), status(), next), None);
        let much_later = next + 100 * LINE_PERIOD;
        assert_eq!(ledger.refuse(Some(1000), status(), much_later), Some(2));
    }

    #[test]
    fn every_actor_has_a_line_for_every_order() {
        let mut ledger = RefusalLedger::default();
        let now = Instant::now();
        for uid in [None, Some(0), Some(1000), Some(1001)] {
            for order in [status(), list_workers()] {
                assert_eq!(ledger.refuse(uid, order, now), Some(1), "{uid:?}");
                assert_eq!(ledger.refuse(uid, order, now), None, "{uid:?}");
            }
        }
    }

    #[test]
    fn many_uids_write_no_more_than_the_lines_they_share() {
        let mut ledger = RefusalLedger::default();
        let start = Instant::now();
        let uids = 0..10 * ACTOR_PERIODS as u32;
        let refuse_all = |ledger: &mut RefusalLedger, now: Instant| -> Vec<u64> {
            uids.to_owned()
                .filter_map(|uid| ledger.refuse(Some(uid), status(), now))
                .collect()
        };
        assert_eq!(refuse_all(&mut ledger, start), [1; ACTOR_PERIODS + 1]);
        assert!(refuse_all(&mut ledger, start).is_empty());
        assert_eq!(ledger.periods.len(), ACTOR_PERIODS + 1);

        // An actor without a period of its own gets one as soon as others end.
        let next = start + LINE_PERIOD;
        let late = uids.end - 1;
        assert_eq!(ledger.refuse(Some(late), status(), next), Some(1));
        assert_eq!(ledger.refuse(Some(late), status(), next), None);
        assert_eq!(ledger.periods.len(), 1);
    }
}
