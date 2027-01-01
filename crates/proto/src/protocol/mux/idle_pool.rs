//! The backend connections of a worker that no session holds, ready for the
//! next request to their backend (sozu-proxy/sozu#124).
//!
//! [`IdlePool`] decides which of them serves a request, and which one closes and
//! when. It knows neither what a connection is, nor the time: its caller gives
//! it both, closes what the pool hands back, and keeps the counts of a
//! [`Backend`] ([`Backend::rest_connection`], [`Backend::resume_connection`]).
//!
//! - A connection has one owner. It moves into the pool and out of it, by value.
//! - The connection that came back last serves the next request of its backend, so
//!   those that the traffic does not need stay at rest, and expire.
//! - The connection that came back first is the first one to close, in the whole
//!   pool or for one backend.
//!
//! Every connection is in two lists, in the order they came back: that of the
//! pool and that of its backend. Each move costs the same whatever the pool
//! holds, but for [`IdlePool::expire`], and allocates nothing once the pool has
//! held as many connections. No decision depends on the order of a hash map, so
//! that a simulation replays.

use std::{
    cell::RefCell,
    collections::{HashMap, hash_map},
    hash::{BuildHasherDefault, Hasher},
    mem,
    rc::Rc,
    time::{Duration, Instant},
};

use slab::Slab;

use crate::{Token, backends::Backend};

/// How long after its time a connection may still be at rest, and the time between two
/// looks at all of them ([`IdlePool::expire`]).
///
/// A burst of requests leaves as many connections, each with its own deadline a moment
/// after the one before. A look at all of them for each of these would cost the square of
/// the burst.
pub const PRECISION: Duration = Duration::from_secs(1);

/// Which backend a connection leads to: the [`Backend`] itself, not its name. A
/// backend that is removed, then added again under the same name, is another one,
/// and has none of the connections of the first.
///
/// It is an address, so whoever gives a connection to the pool keeps the backend
/// alive with it. Otherwise another backend could come at the same address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BackendKey(usize);

impl BackendKey {
    pub fn of(backend: &Rc<RefCell<Backend>>) -> Self {
        BackendKey(Rc::as_ptr(backend).addr())
    }
}

/// Hashes the two keys of the pool, a [`Token`] and a [`BackendKey`]: one integer each,
/// which no client chooses. Two lookups at least come with each request, and another one
/// with each event of the worker.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_usize(usize::from(*byte));
        }
    }

    /// An odd factor moves the low bits up, and the rotation brings the best ones back
    /// down: a map reads both ends.
    fn write_usize(&mut self, key: usize) {
        const FACTOR: u64 = 0x9e37_79b9_7f4a_7c15;
        let mixed = (self.0 ^ key as u64).wrapping_mul(FACTOR);
        self.0 = mixed.rotate_left(26);
    }
}

type KeyMap<K, V> = HashMap<K, V, BuildHasherDefault<KeyHasher>>;

/// What the pool holds.
pub trait Reusable {
    /// Whether any other session can write its request on this connection:
    /// nothing is left there of the exchange before, nothing ties it to a client,
    /// and it leads where a new connection to its backend would.
    fn is_reusable(&self) -> bool;
}

/// One of the two lists that every connection of the pool is in.
#[derive(Clone, Copy, Debug)]
enum Order {
    /// All the connections of the pool.
    Pool,
    /// Those to one backend.
    Backend,
}

/// The neighbours of a connection in a list: slots of [`IdlePool::entries`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Links {
    /// The one that came back just before.
    older: Option<usize>,
    /// The one that came back just after.
    newer: Option<usize>,
}

struct Entry<C> {
    backend: BackendKey,
    token: Token,
    expires: Instant,
    /// One for each [`Order`].
    links: [Links; 2],
    connection: C,
}

/// Connections in the order they came back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct List {
    oldest: Option<usize>,
    newest: Option<usize>,
    length: usize,
}

impl List {
    /// Put the connection of `slot` behind all the others.
    fn push<C>(&mut self, entries: &mut Slab<Entry<C>>, order: Order, slot: usize) {
        let older = self.newest.replace(slot);
        debug_assert_ne!(older, Some(slot), "a connection is in a list once");
        entries[slot].links[order as usize] = Links { older, newer: None };
        match older {
            Some(older) => entries[older].links[order as usize].newer = Some(slot),
            None => self.oldest = Some(slot),
        }
        self.length += 1;
        debug_assert!(
            self.oldest.is_some(),
            "a list with a connection has a first"
        );
    }

    /// Take the connection of `slot` out, wherever it is in this list.
    fn unlink<C>(&mut self, entries: &mut Slab<Entry<C>>, order: Order, slot: usize) {
        debug_assert!(self.length > 0, "an empty list has nothing to take out");
        let Links { older, newer } = mem::take(&mut entries[slot].links[order as usize]);
        match older {
            Some(older) => entries[older].links[order as usize].newer = newer,
            None => self.oldest = newer,
        }
        match newer {
            Some(newer) => entries[newer].links[order as usize].older = older,
            None => self.newest = older,
        }
        self.length = self.length.saturating_sub(1);
        debug_assert_eq!(
            self.length == 0,
            self.oldest.is_none() && self.newest.is_none(),
            "a list has a first and a last until it is empty"
        );
    }
}

/// The connections at rest of a worker: see the [module](self).
pub struct IdlePool<C> {
    entries: Slab<Entry<C>>,
    /// The slot of each connection in `entries`.
    slots: KeyMap<Token, usize>,
    /// Every connection.
    all: List,
    /// The connections to each backend that has some. A backend without any is
    /// not there, so a removed one leaves nothing behind.
    backends: KeyMap<BackendKey, List>,
    /// No connection expires before.
    next_deadline: Option<Instant>,
    /// When [`Self::expire`] may look at the connections again.
    next_look: Option<Instant>,
    /// How many connections [`Self::expire`] has looked at.
    #[cfg(test)]
    looked_at: usize,
}

impl<C> Default for IdlePool<C> {
    fn default() -> Self {
        IdlePool {
            entries: Slab::new(),
            slots: KeyMap::default(),
            all: List::default(),
            backends: KeyMap::default(),
            next_deadline: None,
            next_look: None,
            #[cfg(test)]
            looked_at: 0,
        }
    }
}

impl<C: Reusable> IdlePool<C> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep `connection`, registered as `token`, for the next request to
    /// `backend`, until `expires`.
    ///
    /// The pool takes a [`Reusable`] connection that it does not hold yet, which
    /// its caller has checked. It is checked again here, because one client would
    /// read the answer of another: a connection that fails is given back, and its
    /// caller must close it.
    pub fn check_in(
        &mut self,
        backend: BackendKey,
        token: Token,
        expires: Instant,
        connection: C,
    ) -> Result<(), C> {
        let is_reusable = connection.is_reusable();
        debug_assert!(
            is_reusable,
            "{token:?} comes to rest, and no other session may use it"
        );
        if !is_reusable {
            return Err(connection);
        }
        let hash_map::Entry::Vacant(vacant) = self.slots.entry(token) else {
            debug_assert!(false, "{token:?} comes to rest twice");
            return Err(connection);
        };
        let slot = self.entries.insert(Entry {
            backend,
            token,
            expires,
            links: [Links::default(); 2],
            connection,
        });
        vacant.insert(slot);
        self.all.push(&mut self.entries, Order::Pool, slot);
        let same_backend = self.backends.entry(backend).or_default();
        same_backend.push(&mut self.entries, Order::Backend, slot);
        let next_deadline = self.next_deadline;
        self.next_deadline = Some(next_deadline.map_or(expires, |next| next.min(expires)));

        #[cfg(debug_assertions)]
        self.check_invariants();
        Ok(())
    }

    /// Take the connection to `backend` that came back last, for a request.
    pub fn check_out(&mut self, backend: BackendKey) -> Option<(Token, C)> {
        let slot = self.backends.get(&backend)?.newest?;
        let (token, connection) = self.remove(slot);

        #[cfg(debug_assertions)]
        self.check_invariants();
        Some((token, connection))
    }

    /// Take the connection registered as `token`, if it is at rest.
    pub fn take(&mut self, token: Token) -> Option<C> {
        let slot = *self.slots.get(&token)?;
        let (taken, connection) = self.remove(slot);
        debug_assert_eq!(taken, token, "a token finds its own connection");

        #[cfg(debug_assertions)]
        self.check_invariants();
        Some(connection)
    }

    /// The connection registered as `token`, if it is at rest. It stays there: an
    /// HTTP/2 backend may send frames that need no session.
    pub fn get_mut(&mut self, token: Token) -> Option<&mut C> {
        let slot = *self.slots.get(&token)?;
        let entry = self.entries.get_mut(slot);
        debug_assert!(
            entry.as_ref().is_some_and(|entry| entry.token == token),
            "a token finds its own connection"
        );
        entry.map(|entry| &mut entry.connection)
    }

    /// The connection that came back first: the one that [`Self::evict_oldest`] takes.
    pub fn oldest(&self) -> Option<&C> {
        let entry = self.entries.get(self.all.oldest?);
        debug_assert!(entry.is_some(), "the oldest one is there");
        entry.map(|entry| &entry.connection)
    }

    /// The connection to `backend` that came back first: the one that
    /// [`Self::evict_oldest_of`] takes.
    pub fn oldest_of(&self, backend: BackendKey) -> Option<&C> {
        let slot = self.backends.get(&backend)?.oldest?;
        let entry = self.entries.get(slot);
        debug_assert!(
            entry.is_some_and(|entry| entry.backend == backend),
            "a backend lists its own connections"
        );
        entry.map(|entry| &entry.connection)
    }

    /// Every connection at rest with its token, the first one back first.
    pub fn iter(&self) -> impl Iterator<Item = (Token, &C)> {
        let mut next = self.all.oldest;
        std::iter::from_fn(move || {
            let entry = &self.entries[next?];
            next = entry.links[Order::Pool as usize].newer;
            Some((entry.token, &entry.connection))
        })
    }

    /// Take the connection that came back first, to close it.
    pub fn evict_oldest(&mut self) -> Option<(Token, C)> {
        let slot = self.all.oldest?;
        let evicted = self.remove(slot);

        #[cfg(debug_assertions)]
        self.check_invariants();
        Some(evicted)
    }

    /// Take the connection to `backend` that came back first, to close it.
    pub fn evict_oldest_of(&mut self, backend: BackendKey) -> Option<(Token, C)> {
        let slot = self.backends.get(&backend)?.oldest?;
        let evicted = self.remove(slot);

        #[cfg(debug_assertions)]
        self.check_invariants();
        Some(evicted)
    }

    /// Move the connections whose time is over at `now` to the end of `expired`,
    /// in the order they came back, to close them. When [`Self::next_deadline`] is
    /// later than `now`, it looks at none. Otherwise it looks at each one once, which
    /// it does once in [`PRECISION`] at most.
    pub fn expire(&mut self, now: Instant, expired: &mut Vec<(Token, C)>) {
        if self.next_deadline().is_none_or(|deadline| deadline > now) {
            debug_assert!(
                (self.entries.iter()).all(|(_, entry)| entry.expires + PRECISION > now),
                "a connection stays at rest long after its time"
            );
            return;
        }
        let mut next_deadline: Option<Instant> = None;
        let mut next = self.all.oldest;
        while let Some(slot) = next {
            #[cfg(test)]
            {
                self.looked_at += 1;
            }
            let entry = &self.entries[slot];
            let expires = entry.expires;
            next = entry.links[Order::Pool as usize].newer;
            if expires <= now {
                expired.push(self.remove(slot));
            } else {
                next_deadline = Some(next_deadline.map_or(expires, |next| next.min(expires)));
            }
        }
        self.next_deadline = next_deadline;
        self.next_look = Some(now + PRECISION);
        debug_assert!(
            next_deadline.is_none_or(|deadline| deadline > now),
            "what has expired left"
        );

        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// When [`Self::expire`] has to be called next, or none while the pool is
    /// empty: no connection expires before that, or less than [`PRECISION`] before. It
    /// may be too early, because a
    /// connection that leaves does not change it: a client that takes its
    /// connection back at each request would move a timer each time.
    pub fn next_deadline(&self) -> Option<Instant> {
        debug_assert_eq!(
            self.next_deadline.is_none(),
            self.is_empty(),
            "the pool has a deadline when it holds a connection, and only then"
        );
        let deadline = self.next_deadline?;
        Some(self.next_look.map_or(deadline, |look| deadline.max(look)))
    }

    pub fn len(&self) -> usize {
        debug_assert_eq!(self.entries.len(), self.all.length);
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many connections to `backend` are at rest.
    pub fn len_of(&self, backend: BackendKey) -> usize {
        let length = self.backends.get(&backend).map_or(0, |list| list.length);
        debug_assert!(length <= self.len(), "they are among all of them");
        length
    }

    /// Take the connection of `slot` out of the pool.
    fn remove(&mut self, slot: usize) -> (Token, C) {
        self.all.unlink(&mut self.entries, Order::Pool, slot);
        let backend = self.entries[slot].backend;
        if let hash_map::Entry::Occupied(mut same_backend) = self.backends.entry(backend) {
            let list = same_backend.get_mut();
            list.unlink(&mut self.entries, Order::Backend, slot);
            if list.length == 0 {
                same_backend.remove();
            }
        } else {
            debug_assert!(false, "the backend of a connection at rest has a list");
        }
        let Entry {
            token, connection, ..
        } = self.entries.remove(slot);
        let removed = self.slots.remove(&token);
        debug_assert_eq!(removed, Some(slot), "a connection has one token");
        if self.entries.is_empty() {
            self.next_deadline = None;
        }
        (token, connection)
    }

    /// Everything that holds between two calls. It only reads.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let length = self.entries.len();
        debug_assert_eq!(self.all.length, length, "the pool lists each connection");
        debug_assert_eq!(self.slots.len(), length, "each one has a token");
        debug_assert_eq!(self.next_deadline.is_none(), length == 0);
        for slot in self.walk(&self.all, Order::Pool) {
            let entry = &self.entries[slot];
            debug_assert_eq!(
                self.slots.get(&entry.token),
                Some(&slot),
                "the token of a connection finds it"
            );
            debug_assert!(
                self.next_deadline
                    .is_some_and(|deadline| deadline <= entry.expires),
                "{:?} expires before the next deadline",
                entry.token
            );
        }

        let mut listed = 0;
        for (backend, list) in &self.backends {
            debug_assert!(list.length > 0, "{backend:?} has a list for nothing");
            let expected = self
                .walk(&self.all, Order::Pool)
                .filter(|slot| self.entries[*slot].backend == *backend);
            debug_assert!(
                expected.eq(self.walk(list, Order::Backend)),
                "a backend lists its own connections, in the order of the pool"
            );
            listed += list.length;
        }
        debug_assert_eq!(listed, length, "each one is with its backend");
    }

    /// The connections of `list`, from its first to its last. The links back
    /// must agree, so none comes twice.
    #[cfg(debug_assertions)]
    fn walk(&self, list: &List, order: Order) -> impl Iterator<Item = usize> {
        let mut older = None;
        let mut next = list.oldest;
        let mut left = list.length;
        std::iter::from_fn(move || {
            let Some(slot) = next else {
                debug_assert_eq!(left, 0, "a list is shorter than it says");
                debug_assert_eq!(older, list.newest, "a list ends with its last one");
                return None;
            };
            debug_assert!(left > 0, "a list is longer than it says");
            left -= 1;
            let links = self.entries[slot].links[order as usize];
            debug_assert_eq!(links.older, older, "the way back is another one");
            older = Some(slot);
            next = links.newer;
            Some(slot)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, hash::Hash, net::SocketAddr, time::Duration};

    use super::*;
    use crate::test_allocations::allocations;

    /// A connection that another session can use, or not.
    #[derive(Debug, PartialEq)]
    struct Fake {
        is_reusable: bool,
    }

    impl Reusable for Fake {
        fn is_reusable(&self) -> bool {
            self.is_reusable
        }
    }

    fn fake() -> Fake {
        Fake { is_reusable: true }
    }

    fn backend() -> Rc<RefCell<Backend>> {
        let address = SocketAddr::from(([127, 0, 0, 1], 1026));
        let backend = Backend::new("backend", address, None, None, None);
        Rc::new(RefCell::new(backend))
    }

    fn tokens(connections: &[(Token, Fake)]) -> Vec<usize> {
        connections.iter().map(|(token, _)| token.0).collect()
    }

    /// The last connection back is the first one to serve, and the first one
    /// back is the first one to close.
    #[test]
    fn a_connection_serves_its_backend_only() {
        let (one, other) = (backend(), backend());
        let (one, other) = (BackendKey::of(&one), BackendKey::of(&other));
        assert_ne!(one, other, "two backends of the same name are two backends");
        let expires = Instant::now();
        let mut pool = IdlePool::new();
        for (token, backend) in [(1, one), (2, other), (3, one), (4, one)] {
            let kept = pool.check_in(backend, Token(token), expires, fake());
            assert_eq!(kept, Ok(()));
        }
        assert_eq!(
            (pool.len(), pool.len_of(one), pool.len_of(other)),
            (4, 3, 1)
        );

        assert_eq!(pool.check_out(one), Some((Token(4), fake())));
        assert_eq!(pool.evict_oldest_of(one), Some((Token(1), fake())));
        assert_eq!(pool.evict_oldest(), Some((Token(2), fake())));
        assert_eq!(pool.check_out(other), None, "its only one was closed");
        assert_eq!(pool.take(Token(3)), Some(fake()));
        assert_eq!(pool.take(Token(3)), None, "it left already");
        assert!(pool.is_empty());
        assert_eq!(pool.next_deadline(), None);
    }

    /// Two listeners do not keep a connection for the same time, so the first
    /// one back is not always the first one to expire.
    #[test]
    fn a_connection_expires_at_its_own_time() {
        let backend = backend();
        let key = BackendKey::of(&backend);
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut pool = IdlePool::new();
        for (token, seconds) in [(1, 60), (2, 30), (3, 30), (4, 31)] {
            let kept = pool.check_in(key, Token(token), after(seconds), fake());
            assert_eq!(kept, Ok(()));
        }

        let mut expired = Vec::new();
        pool.expire(after(29), &mut expired);
        assert!(expired.is_empty());
        assert_eq!(pool.next_deadline(), Some(after(30)));
        pool.expire(after(30), &mut expired);
        assert_eq!(tokens(&expired), [2, 3], "those of 30 seconds, in order");
        assert_eq!(pool.next_deadline(), Some(after(31)));

        // The deadline stays that of a connection that left, until it passes.
        assert_eq!(pool.check_out(key), Some((Token(4), fake())));
        assert_eq!(pool.next_deadline(), Some(after(31)));
        expired.clear();
        pool.expire(after(31), &mut expired);
        assert!(expired.is_empty());
        assert_eq!(pool.next_deadline(), Some(after(60)));
    }

    /// A burst of requests leaves many connections, and the time of each one is over a
    /// moment after that of the one before.
    ///
    /// TO SEE THIS RED: in [`IdlePool::next_deadline`], leave out the next look.
    #[test]
    fn a_burst_is_looked_at_once_a_second() {
        const BURST: u32 = 1_000;
        const SPREAD: Duration = Duration::from_secs(3);
        let backend = backend();
        let key = BackendKey::of(&backend);
        let start = Instant::now();
        let over = |number: u32| start + SPREAD * number / BURST;
        let mut pool = IdlePool::new();
        for number in 0..BURST {
            let kept = pool.check_in(key, Token(number as usize), over(number), fake());
            assert_eq!(kept, Ok(()));
        }

        // A busy worker takes a turn for each of them, and more.
        let mut expired = Vec::new();
        for turn in 0..2 * BURST {
            let now = over(turn);
            expired.clear();
            pool.expire(now, &mut expired);
            for (token, _) in &expired {
                let late = now - over(u32::try_from(token.0).expect("a small burst"));
                assert!(late <= PRECISION, "{token:?} closes {late:?} late");
            }
        }
        assert!(pool.is_empty(), "the time of each one is over");
        // The seconds of the spread, and the one behind.
        let looks = 1 + SPREAD.as_secs() as usize;
        assert!(
            pool.looked_at <= looks * BURST as usize,
            "{} looks at {BURST} connections",
            pool.looked_at
        );
    }

    /// A debug build says which rule its caller broke.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "no other session may use it")]
    fn a_connection_that_is_not_reusable_is_a_bug() {
        let backend = backend();
        let connection = Fake { is_reusable: false };
        let _ = IdlePool::new().check_in(
            BackendKey::of(&backend),
            Token(1),
            Instant::now(),
            connection,
        );
    }

    /// A release build gives the connection back, and the pool stays as it was.
    #[test]
    #[cfg(not(debug_assertions))]
    fn a_connection_that_is_not_reusable_never_enters_the_pool() {
        let backend = backend();
        let (key, expires) = (BackendKey::of(&backend), Instant::now());
        let mut pool = IdlePool::new();
        let private = Fake { is_reusable: false };
        assert_eq!(
            pool.check_in(key, Token(1), expires, private),
            Err(Fake { is_reusable: false })
        );
        assert_eq!((pool.len(), pool.check_out(key)), (0, None));

        assert_eq!(pool.check_in(key, Token(1), expires, fake()), Ok(()));
        let twice = pool.check_in(key, Token(1), expires, fake());
        assert_eq!(twice, Err(fake()), "a token has one connection");
        assert_eq!(pool.len(), 1);
    }

    /// Tokens follow one another and backends are as far apart as their allocations. A map
    /// picks a place with the low bits of a hash, and tells the keys of one place apart
    /// with its seven high bits.
    ///
    /// TO SEE THIS RED: in `KeyHasher::write_usize`, leave out the rotation.
    #[test]
    fn the_keys_of_the_pool_spread_over_a_map() {
        for step in [1, 16, 64, 112, 4096] {
            let hash = |key: usize| {
                let mut hasher = KeyHasher::default();
                BackendKey(key * step).hash(&mut hasher);
                hasher.finish()
            };
            let hashes: Vec<u64> = (1..=1024).map(hash).collect();
            let places: HashSet<u64> = hashes.iter().map(|hash| hash & 1023).collect();
            let tags: HashSet<u64> = hashes.iter().map(|hash| hash >> 57).collect();
            // A random hash gives about 650 places.
            assert!(places.len() > 500, "{step} apart: {} places", places.len());
            assert!(tags.len() > 100, "{step} apart: {} tags", tags.len());
        }
    }

    /// A client that keeps its connection returns its backend's after each
    /// request, and takes it back for the next one.
    #[test]
    fn a_warm_pool_allocates_nothing() {
        let backend = backend();
        let (key, expires) = (BackendKey::of(&backend), Instant::now());
        let mut pool = IdlePool::new();
        let mut allocated = 0;
        for turn in 0..1_000 {
            let before = allocations();
            let kept = pool.check_in(key, Token(turn % 3), expires, fake());
            let taken = pool.check_out(key);
            if turn > 0 {
                allocated += allocations() - before;
            }
            assert_eq!((kept, taken), (Ok(()), Some((Token(turn % 3), fake()))));
        }
        assert_eq!(allocated, 0);
    }
}
