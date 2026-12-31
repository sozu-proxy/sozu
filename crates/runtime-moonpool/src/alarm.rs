//! What the futures of Moonpool wake.

use std::{
    mem,
    sync::{Arc, Mutex, PoisonError},
    task::{Wake, Waker},
};

/// One waker for every future that the network polls, whichever connection it is for. It
/// wakes the task that waits for the network, whoever polled the future: a harness that
/// looks at the network in between does not take the wake-up from the worker.
///
/// It only makes the network look again at what it carries. The worker stays asleep,
/// unless its own epoll has something to tell.
#[derive(Default)]
pub(crate) struct Alarm {
    sleeper: Mutex<Option<Waker>>,
}

impl Alarm {
    /// Wake `sleeper` the next time that it rings.
    pub(crate) fn set_sleeper(&self, sleeper: &Waker) {
        let mut slot = self.sleeper.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *slot {
            Some(waker) => waker.clone_from(sleeper),
            None => *slot = Some(sleeper.clone()),
        }
    }
}

impl Wake for Alarm {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let mut slot = self.sleeper.lock().unwrap_or_else(PoisonError::into_inner);
        let sleeper = mem::take(&mut *slot);
        drop(slot);
        if let Some(sleeper) = sleeper {
            sleeper.wake();
        }
    }
}
