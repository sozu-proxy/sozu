//! Which connections a worker serves, and which it closes to serve others: the
//! decisions of `Worker` (`crates/proto/src/server.rs`), without its sockets.
//!
//! A worker accepts connections and queues them. It then gives each one a
//! session if there is room under every cap (connections, slab, buffer pool),
//! makes room by closing sessions, keeps the connection for the next turn, or
//! drops it. A connection there is no room for closes the accept gate, so the
//! listeners stop feeding the queue, and the gate has to open again on its own
//! once there is room.
//!
//! This module takes those decisions from what it is told: the time, the
//! sessions, the buffers the pool can lend, the outcome of an `accept(2)`. It
//! owns no descriptor and reads no clock. `Worker` does the I/O and applies
//! what it answers, so a simulator can stand in for it and drive the same
//! decisions through any sequence of events.
//!
//! * [`SessionManager`] counts the sessions, holds the accept gate and the
//!   connections each source has open against the limits of a cluster, and
//!   chooses the sessions to evict.
//! * [`Admission`] holds the connections that wait for a session and the
//!   listeners that wait for the gate.

use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    net::SocketAddr,
    time::{Duration, Instant},
};

use crate::{AcceptError, Protocol, ProxySession, Token, metrics::names};

mod sessions;

pub use sessions::{
    BUFFERS_PER_REQUEST, BUFFERS_PER_SESSION, Evictions, ListenToken, SessionManager, SessionToken,
    TIME_TO_SPEAK, subnet_key,
};
use sessions::{EvictionRound, Room};
#[cfg(test)]
pub(crate) use sessions::{mask_ipv4, mask_ipv6, oldest_candidates};

/// Pause between two deferred accept passes after an `accept(2)` failed on a
/// live listener (descriptor exhaustion, a connection aborted before it was
/// accepted). [`Admission::accept_failed`] keeps such a listener armed and
/// [`Admission::parked_listeners`] hands it back on a later turn, since the
/// listener is edge-triggered and the connections the kernel already completed
/// raise no further event. The pause bounds the retry, and the two `error!`
/// lines each failure writes, to a few per second however fast the loop turns.
pub const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Pause between two looks at the sessions of a full worker while connections
/// wait behind its closed accept gate ([`Admission::look_behind_the_gate`]).
/// A look walks the whole slab, so the pause bounds its cost to a few walks per
/// second however fast the loop turns, and it bounds how long a connection that
/// could be served waits.
pub const GATE_LOOK_DELAY: Duration = Duration::from_millis(250);

/// What only the worker sees and a decision depends on, read again before each
/// one.
#[derive(Clone, Copy, Debug)]
pub struct WorkerFacts {
    /// When this turn's `epoll_wait` returned. A session accepted before it has
    /// had that poll to show its first bytes, one accepted since has not.
    pub turn_start: Instant,
    /// The buffers the pool can still lend.
    pub free_buffers: usize,
    /// The buffers the pool lends at most.
    pub pool_capacity: usize,
    /// Whether a request may open an HTTP/2 connection to a backend, which
    /// takes a buffer.
    pub http2_backends: bool,
    /// Whether a soft stop is under way.
    pub shutting_down: bool,
}

/// A connection taken from the accept queue. `S` is its socket.
#[derive(Debug)]
pub struct Connection<S> {
    pub socket: S,
    /// The address `accept(2)` returned with the socket.
    pub peer: SocketAddr,
    /// The listener that accepted it, and the protocol of that listener.
    pub listener: ListenToken,
    pub protocol: Protocol,
    pub accepted_at: Instant,
    /// How long it waited in the queue.
    pub wait: Duration,
}

/// What the worker must do next with its accept queue
/// ([`Admission::next_step`]).
#[derive(Debug)]
pub enum Step<S> {
    /// Drop a connection that waited longer than `accept_queue_timeout`.
    Expire(Connection<S>),
    /// Close the sessions whose frontends have these tokens, to make room for
    /// the connection being admitted. The next step says what becomes of it.
    Evict(HashSet<Token>),
    /// Build the session of this connection, then report the outcome with
    /// [`Admission::session_created`].
    Create(Connection<S>),
    /// Drop a connection there is no room for.
    Refuse(Connection<S>),
}

/// What [`Admission::make_room_for_a_session`] decided for the connection at
/// the head of the accept queue.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Room under every gate, there already or made by eviction.
    Admit,
    /// No room, but closing these sessions gives back some of what is missing.
    Evict {
        tokens: HashSet<Token>,
        round: Evictions,
        missing: Room,
    },
    /// No room yet, and the only sessions that could make some are silent
    /// ones accepted during this event-loop turn, which have not had a poll
    /// to show their first bytes: keep the connection queued and decide on
    /// the next turn, when they will have.
    Defer,
    /// No room, and none to make: the connection is dropped.
    Refuse,
}

/// The connection that [`Step::Evict`] makes room for, out of the queue until
/// the next step decides on it.
struct InHand<S> {
    connection: Connection<S>,
    /// The sessions closed for it so far.
    evictions: Evictions,
    /// What was missing before the last round.
    missing: Room,
}

/// What a stopping worker does with the HTTP/1.1 connections that are between two
/// requests, which it may leave open for one more (`SoftStopDrain::for_http1` in
/// `crates/proto/src/lib.rs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdleGrace {
    /// It keeps none.
    #[default]
    None,
    /// It keeps some, which hold this many buffers of the pool.
    Holds(usize),
    /// A client lacked room while it kept some: it closed them all, and keeps none until
    /// it is gone.
    Over,
}

/// The connections that wait for a session, and the listeners that wait for
/// the accept gate. `S` is the socket of a connection.
pub struct Admission<S> {
    pub(crate) accept_queue_timeout: Duration,
    /// Tuple layout: `(socket, listen token, protocol, accept time, peer
    /// address)`. The peer is the address `accept(2)` returned with the
    /// socket: it attributes the `client.connect.per_source.*` counter at
    /// accept time and is handed to `create_session`, so no one has to read it
    /// back with `getpeername(2)` (sozu-proxy/sozu#1586). Unlike that lookup,
    /// which fails once the peer has reset, `accept(2)` always reports it.
    pub(crate) accept_queue: VecDeque<(S, ListenToken, Protocol, Instant, SocketAddr)>,
    /// When the accept queue saturates and `check_limits` refuses, evict the
    /// oldest non-listener sessions to make room. Default off — see
    /// `command::config::DEFAULT_EVICT_ON_QUEUE_FULL` for the rationale.
    pub(crate) evict_on_queue_full: bool,
    /// The listeners known to have connections to accept.
    pub(crate) accept_ready: BTreeSet<ListenToken>,
    /// Earliest instant at which [`Self::parked_listeners`] may hand
    /// `accept_ready` over again after an `accept(2)` failed on a live listener
    /// (see [`ACCEPT_RETRY_DELAY`]). `None` while no such failure is pending.
    pub(crate) accept_retry_at: Option<Instant>,
    /// Set when the connection at the head of the accept queue was kept for the
    /// next turn (`Verdict::Defer`), cleared by the next pass.
    pub(crate) deferred: bool,
    /// Earliest instant of the next [`Self::look_behind_the_gate`], set by one
    /// that found nothing to close (see [`GATE_LOOK_DELAY`]). `None` when the
    /// next turn may look, and while no listener is parked.
    pub(crate) gate_look_at: Option<Instant>,
    /// Whether no silent session holds a buffer: a look found none, and no
    /// session was created since. Spares a worker whose pool is short with no
    /// one to blame a walk of its slab at each event.
    pub(crate) no_silent_holder: bool,
    idle_grace: IdleGrace,
    /// Whether a connection is between two requests that the last pass of the stop did not
    /// count, or that the worker spared when it closed them all
    /// ([`Self::left_idle_by_a_run`]).
    idle_since: bool,
    in_hand: Option<InHand<S>>,
    /// Whether this pass has met a connection it could not serve: the others
    /// wait for the next one.
    pass_is_over: bool,
}

impl<S> Admission<S> {
    pub fn new(accept_queue_timeout: Duration, evict_on_queue_full: bool) -> Self {
        Admission {
            accept_queue_timeout,
            accept_queue: VecDeque::new(),
            evict_on_queue_full,
            accept_ready: BTreeSet::new(),
            accept_retry_at: None,
            deferred: false,
            gate_look_at: None,
            no_silent_holder: false,
            idle_grace: IdleGrace::None,
            idle_since: false,
            in_hand: None,
            pass_is_over: false,
        }
    }

    /// The accepted connections that have no session yet.
    pub fn queued(&self) -> usize {
        self.accept_queue.len()
    }

    /// `listener` has connections to accept. Returns whether to accept them
    /// now: behind a closed gate they stay in the kernel backlog, and the
    /// listener is parked until [`Self::parked_listeners`] hands it over.
    pub fn listener_ready(&mut self, listener: ListenToken, sessions: &SessionManager) -> bool {
        self.accept_ready.insert(listener);
        sessions.can_accept
    }

    /// Queue a connection that `listener` accepted at `now`.
    pub fn accepted(
        &mut self,
        socket: S,
        listener: ListenToken,
        protocol: Protocol,
        now: Instant,
        peer: SocketAddr,
    ) {
        let queue_before = self.accept_queue.len();
        self.accept_queue
            .push_back((socket, listener, protocol, now, peer));
        // One accepted socket enqueues exactly one entry.
        debug_assert_eq!(
            self.accept_queue.len(),
            queue_before + 1,
            "each accepted socket must enqueue exactly one entry"
        );
    }

    /// An `accept(2)` failed at `now` on a live socket (descriptor exhaustion,
    /// a connection aborted before it was accepted). The listener is
    /// edge-triggered: the connections the kernel already completed raise no
    /// further event, so letting the token go here would strand them until a
    /// NEW connection produced an edge, for ever on a quiet listener. Keep it
    /// armed instead, for the deferred pass of a later turn, paused for
    /// [`ACCEPT_RETRY_DELAY`] so a failure that persists cannot spin the loop
    /// or flood the log.
    pub fn accept_failed(&mut self, listener: ListenToken, now: Instant) {
        self.accept_ready.insert(listener);
        // `get_or_insert`: a failure that lands while a pause is pending must
        // not push its end back, or arrivals failing faster than the pause
        // would keep the deferred pass from ever running for a listener whose
        // clients are all queued in the backlog.
        self.accept_retry_at.get_or_insert(now + ACCEPT_RETRY_DELAY);
        debug_assert!(
            self.accept_ready.contains(&listener) && self.accept_retry_at.is_some(),
            "a failed accept(2) must leave the listener armed and the retry paused"
        );
    }

    /// `listener` has nothing left to accept, or no socket to accept on: it
    /// leaves the deferred pass until it is ready again.
    pub fn unpark(&mut self, listener: ListenToken) {
        self.accept_ready.remove(&listener);
        if self.accept_ready.is_empty() {
            self.gate_look_at = None;
        }
    }

    /// `listener` is gone for good, and its slab key with it: forget it and
    /// drop the connections it accepted that have no session yet.
    ///
    /// Queued connections carry only the listen token of the listener that
    /// accepted them, and creating a session resolves it in the protocol's
    /// current listener map. The slab hands the key just freed to the next
    /// `AddListener`, so an entry left here would be served by that unrelated
    /// listener, with its configuration, instead of failing the lookup. The
    /// clients see the connection close, which is also what an entry that
    /// failed the lookup would have got.
    pub fn listener_removed(&mut self, listener: ListenToken) {
        self.unpark(listener);
        self.accept_queue
            .retain(|(_, queued_token, ..)| *queued_token != listener);
    }

    /// Whether a listener has connections to accept that the closed accept
    /// gate keeps in the kernel backlog.
    fn connections_wait_behind_the_gate(&self, sessions: &SessionManager) -> bool {
        !self.accept_ready.is_empty() && !sessions.can_accept
    }

    /// How long the next poll may block at most, `None` when nothing here needs
    /// another turn. `accepting` is false while the listeners are paused for a
    /// hot upgrade, and during a soft stop, when nothing is evicted.
    ///
    /// A deferred connection waits on sessions the next turn judges, and its
    /// listener is parked behind the closed accept gate: that turn has to come
    /// now, not a `poll_timeout` later. And while connections wait behind the
    /// gate, no event may come to have it looked at again: the worker wakes up
    /// for the next look.
    pub fn poll_timeout(
        &self,
        now: Instant,
        accepting: bool,
        sessions: &SessionManager,
    ) -> Option<Duration> {
        if self.deferred {
            return Some(Duration::ZERO);
        }
        (accepting && self.connections_wait_behind_the_gate(sessions)).then(|| {
            self.gate_look_at
                .map_or(Duration::ZERO, |at| at.saturating_duration_since(now))
        })
    }

    /// Reopen the closed accept gate for the connections that wait behind it, if
    /// closing sessions can make room for one. The worker calls it on each turn
    /// that has a listener parked, before it accepts from it.
    ///
    /// [`Self::next_step`] evicts for the connections of the accept queue, and a
    /// closed gate keeps that queue empty: once the gate was closed, by a
    /// refusal or by a deferral alone, nothing was evicted any more, and a
    /// connection waited for a tenth of the sessions to close on their own
    /// although silent sessions held the worker, or `evict_on_queue_full`
    /// allowed closing any. A client could shut the others out that way.
    ///
    /// The look asks the question [`Self::next_step`] asks, so the connection
    /// accepted next is served. Where there is room already, under the
    /// threshold that holds the gate closed until a tenth of the sessions are
    /// gone, it still takes one session to close: a worker full of sessions it
    /// may not close keeps that hysteresis.
    pub fn look_behind_the_gate(
        &mut self,
        now: Instant,
        worker: WorkerFacts,
        sessions: &mut SessionManager,
    ) {
        if worker.shutting_down || !self.connections_wait_behind_the_gate(sessions) {
            self.gate_look_at = None;
            return;
        }
        if self.gate_look_at.is_some_and(|look_at| now < look_at) {
            return;
        }

        let mut missing = sessions.missing_room(worker.free_buffers);
        missing.connections = missing.connections.max(1);
        let round = sessions.sessions_to_evict(
            missing,
            1,
            self.evict_on_queue_full,
            sessions.newcomers_spared(worker.pool_capacity),
            None,
            worker.turn_start,
        );
        self.gate_look_at = match round {
            EvictionRound::Close(..) => {
                sessions.reopen_accept_gate_to_evict();
                None
            }
            EvictionRound::NextTurn(_) => None,
            EvictionRound::Nothing => Some(now + GATE_LOOK_DELAY),
        };
        // Pair: a gate left closed is looked at again, on the next turn or
        // once the pause has elapsed.
        debug_assert!(
            self.gate_look_at.is_none() || !sessions.can_accept,
            "a look that reopened the gate must not pause the next one"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Whether [`Self::parked_listeners`] has anything to look at.
    pub fn has_parked_listeners(&self) -> bool {
        !self.accept_ready.is_empty() || self.accept_retry_at.is_some()
    }

    /// The listeners to accept from at the end of a turn, when its events have
    /// all been handled and may have released a few sessions. In no promised
    /// order: [`Self::next_parked_listener`] takes them one by one.
    ///
    /// After an `accept(2)` that failed on a live listener, the listener stays
    /// armed and is handed over once the pause [`Self::accept_failed`] set has
    /// elapsed. The pause holds the whole deferred pass, so a healthy listener
    /// parked behind the gate waits it out too, and then the next turn, up to a
    /// `poll_timeout` later since the pause arms no timer; a readiness event is
    /// not delayed by it.
    pub fn parked_listeners(
        &mut self,
        now: Instant,
        sessions: &SessionManager,
    ) -> Vec<ListenToken> {
        if let Some(retry_at) = self.accept_retry_at {
            if now < retry_at {
                return Vec::new();
            }
            self.accept_retry_at = None;
        }
        if !sessions.can_accept {
            return Vec::new();
        }
        self.accept_ready.iter().copied().collect()
    }

    /// The next of the `parked` listeners to accept from, and its protocol.
    /// `None` once each was handed over, or once the accept gate closed again.
    ///
    /// One pass visits each parked listener once. A failed `accept(2)` keeps
    /// its listener armed, so walking `accept_ready` until it is empty would
    /// hand back that same listener for ever; one that is armed again is next
    /// tried by a later pass.
    pub fn next_parked_listener(
        &mut self,
        parked: &mut Vec<ListenToken>,
        sessions: &SessionManager,
    ) -> Option<(ListenToken, Protocol)> {
        while sessions.can_accept
            && let Some(listener) = parked.pop()
        {
            // A listen token parked while the gate was closed can outlive its
            // slab entry. Deactivating a listener does not free that entry (it
            // re-arms the slot with an inert placeholder, see
            // `Worker::reserve_listen_token`), so the lookup below still
            // succeeds and it is `unpark` that keeps a socket-less listener out
            // of this pass. `RemoveListener` is the sole release point of the
            // slot, and it forgets the token too, so a token with no slab entry
            // means those purges were bypassed. Indexing the slab with it
            // panicked the worker, hence the fallible `get`. Purging it HERE as
            // well keeps a stale token from being parked for ever: nothing else
            // would ever take it out of `accept_ready`.
            let protocol = sessions
                .slab
                .get(listener.0)
                .map(|session| session.borrow().protocol());
            let Some(protocol) = protocol else {
                error!(
                    "accept_ready holds listen token {:?}, which no longer has a session; dropping it",
                    listener
                );
                self.unpark(listener);
                continue;
            };
            return Some((listener, protocol));
        }
        None
    }

    /// Start giving sessions to the queued connections, once per turn:
    /// [`Self::next_step`] then says what to do until it returns `None`.
    pub fn start_pass(&mut self) {
        debug_assert!(
            self.in_hand.is_none(),
            "the previous pass left a connection without a decision"
        );
        self.deferred = false;
        self.pass_is_over = false;
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Whether [`Self::next_step`] has nothing more to say in this pass.
    pub fn pass_is_over(&self) -> bool {
        self.in_hand.is_none() && (self.pass_is_over || self.accept_queue.is_empty())
    }

    /// The next thing to do with the accept queue, `None` once this pass has
    /// nothing left to decide.
    ///
    /// The youngest connection goes first. The pass goes on until the queue is
    /// empty or a connection finds no room; the others then wait for the next
    /// pass or time out. `listener.connection_capped` counts a socket dropped
    /// here unserved, once. A socket served after eviction made room is not a
    /// refusal, and a deferred one is not dropped.
    pub fn next_step(
        &mut self,
        now: Instant,
        worker: WorkerFacts,
        sessions: &mut SessionManager,
    ) -> Option<Step<S>> {
        let (connection, mut evictions, missing_before) = match self.in_hand.take() {
            // The sessions that `Step::Evict` named are closed.
            Some(in_hand) => (in_hand.connection, in_hand.evictions, Some(in_hand.missing)),
            None => {
                if self.pass_is_over {
                    return None;
                }
                let connection = self.take_connection(now)?;
                if connection.wait > self.accept_queue_timeout {
                    incr!(names::accept_queue::TIMEOUT);
                    return Some(Step::Expire(connection));
                }
                (connection, Evictions::default(), None)
            }
        };

        // A stopping worker gives a TCP connection no session (`Worker::create_sessions`):
        // it makes no room for it either.
        let verdict = if worker.shutting_down
            && connection.protocol == Protocol::TCPListen
            && !sessions.has_room_for_a_session(worker.free_buffers)
        {
            Verdict::Refuse
        } else {
            self.make_room_for_a_session(missing_before, worker, sessions)
        };
        if let Verdict::Evict {
            tokens,
            round,
            missing,
        } = verdict
        {
            evictions += round;
            self.in_hand = Some(InHand {
                connection,
                evictions,
                missing,
            });
            #[cfg(debug_assertions)]
            self.check_invariants();
            return Some(Step::Evict(tokens));
        }

        evictions.report("to make room for a new connection");
        if verdict != Verdict::Admit {
            sessions.refuse_a_session(worker.free_buffers);
        } else if evictions.silent > 0 {
            sessions.reopen_accept_gate_after_eviction();
        }
        // Pair: an admitted connection has room under every gate, and one that
        // is not admitted left the accept gate closed, so the listeners stop
        // feeding a queue nothing can drain.
        debug_assert!(
            verdict != Verdict::Admit
                || (sessions.nb_connections < sessions.max_connections
                    && !sessions.at_capacity()
                    && worker.free_buffers >= BUFFERS_PER_SESSION),
            "a connection was admitted with a gate saturated"
        );
        debug_assert!(
            verdict == Verdict::Admit || !sessions.can_accept,
            "a connection refused or deferred ({verdict:?}) left the accept gate open"
        );
        let step = match verdict {
            Verdict::Admit => Some(Step::Create(connection)),
            Verdict::Defer => {
                self.put_back(connection);
                self.deferred = true;
                self.pass_is_over = true;
                None
            }
            Verdict::Refuse => {
                incr!(names::listener::CONNECTION_CAPPED);
                self.pass_is_over = true;
                Some(Step::Refuse(connection))
            }
            Verdict::Evict { .. } => unreachable!("an eviction round was returned above"),
        };
        #[cfg(debug_assertions)]
        self.check_invariants();
        step
    }

    /// The outcome of the session [`Step::Create`] asked for, with the buffers
    /// left once it was built, or once it failed.
    pub fn session_created(
        &mut self,
        outcome: Result<(), AcceptError>,
        free_buffers: usize,
        sessions: &mut SessionManager,
    ) {
        match outcome {
            Ok(()) => {
                self.no_silent_holder = false;
                let nb_before = sessions.nb_connections;
                sessions.incr();
                // A successfully created session bumps the live count by one.
                debug_assert_eq!(
                    sessions.nb_connections,
                    nb_before + 1,
                    "a created session must account exactly one new connection"
                );
            }
            Err(AcceptError::BufferCapacityReached) => {
                // `make_room_for_a_session` saw room in the pool, so only a pool
                // that the system refuses to grow, or a proxy needing more than
                // `BUFFERS_PER_SESSION` at accept, comes here. The socket went
                // down with the session that could not be built: refuse and
                // count it like any pool refusal, whatever the protocol.
                sessions.refuse_for_buffer_pool(free_buffers);
                incr!(names::listener::CONNECTION_CAPPED);
                self.pass_is_over = true;
            }
            // `epoll` refused the socket: the worker lacks something that the
            // next connection needs too, so the others wait for a later pass
            // rather than be closed one after the other.
            Err(AcceptError::RegisterError) => self.pass_is_over = true,
            // Its listener cannot serve this connection: a TCP listener that
            // has no cluster (`TcpProxy::create_session`), or one that cannot
            // set a session up. The connection is closed, which says nothing
            // of the next ones, from any listener. Ending the pass here would
            // cost them one turn of the event loop for each connection that
            // fails, and a client can open more of those than the worker has
            // turns.
            Err(_) => {}
        }
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Take the last accepted connection out of the queue.
    fn take_connection(&mut self, now: Instant) -> Option<Connection<S>> {
        let (socket, listener, protocol, accepted_at, peer) = self.accept_queue.pop_back()?;
        let wait = now - accepted_at;
        time!(names::accept_queue::WAIT_TIME, wait.as_millis());
        Some(Connection {
            socket,
            peer,
            listener,
            protocol,
            accepted_at,
            wait,
        })
    }

    /// Put a connection back where [`Self::take_connection`] took it from, so
    /// the next pass tries it first. Its accept instant travels with it, so
    /// `accept_queue_timeout` still bounds its wait.
    fn put_back(&mut self, connection: Connection<S>) {
        let queued_before = self.accept_queue.len();
        self.accept_queue.push_back((
            connection.socket,
            connection.listener,
            connection.protocol,
            connection.accepted_at,
            connection.peer,
        ));
        debug_assert_eq!(
            self.accept_queue.len(),
            queued_before + 1,
            "a deferred socket must go back to the accept queue"
        );
    }

    /// Decide on the connection at the head of the accept queue, evicting when
    /// no gate has room. `missing_before` is what was missing before the last
    /// round of evictions made for it, if any was.
    ///
    /// Sessions whose client has sent nothing are evicted whatever
    /// `evict_on_queue_full` says: they have asked for nothing, so closing one
    /// loses no request, and leaving them be is what let silent connections
    /// lock a worker out (sozu-proxy/sozu#1960). Sessions that have spoken are
    /// evicted only with `evict_on_queue_full`, least recently active first,
    /// and only once no silent one can make room, not even one accepted during
    /// this turn, save a few new clients that keep their session
    /// ([`SessionManager::newcomers_spared`]). None of them is evicted during a
    /// soft stop: it defeats the shutting-down semantics and is wasted work on a
    /// worker that is winding down. Only the connections that the stop left open
    /// for one more request are closed then, all of them: see [`IdleGrace`].
    ///
    /// The eligibility cutoff is [`WorkerFacts::turn_start`]: a session
    /// accepted before it has had that poll to show its first bytes, one
    /// accepted since has not.
    ///
    /// No session is closed for nothing: [`SessionManager::sessions_to_evict`]
    /// chooses among those that hold what is missing, and chooses none when
    /// closing them all would not do. One round is enough for the connection
    /// cap and for the pool; the slab can be further over its gate than one
    /// round covers, since backend connections take slots without asking.
    fn make_room_for_a_session(
        &mut self,
        missing_before: Option<Room>,
        worker: WorkerFacts,
        sessions: &SessionManager,
    ) -> Verdict {
        let missing = sessions.missing_room(worker.free_buffers);
        if missing == Room::default() {
            return Verdict::Admit;
        }
        // Each session chosen gives something back. Should one not, closing
        // others would not help either.
        let gave_back = missing_before != Some(missing);
        debug_assert!(gave_back, "sessions were closed for nothing");
        if !gave_back {
            return Verdict::Refuse;
        }

        let round = match worker.shutting_down {
            true => self.end_the_idle_grace(None, sessions),
            false => sessions.sessions_to_evict(
                missing,
                sessions.eviction_batch(worker.pool_capacity),
                self.evict_on_queue_full,
                sessions.newcomers_spared(worker.pool_capacity),
                None,
                worker.turn_start,
            ),
        };
        match round {
            EvictionRound::Close(tokens, round) => Verdict::Evict {
                tokens,
                round,
                missing,
            },
            EvictionRound::NextTurn(fresh_silent) => {
                debug!(
                    "no room for a new connection; {} silent sessions accepted during this turn \
                     are judged on the next one",
                    fresh_silent
                );
                Verdict::Defer
            }
            EvictionRound::Nothing => {
                if self.evict_on_queue_full && !worker.shutting_down {
                    // Informational, not an invariant break: the worker may be
                    // at boot, or every session is a system protocol
                    // (Channel/Metrics/Timer/listeners) and is ineligible.
                    // Stay at warn so operators see it in info-level
                    // production logs.
                    warn!("evict_on_queue_full enabled but no candidate sessions to evict");
                }
                Verdict::Refuse
            }
        }
    }

    /// Whether serving the client of `session` may take buffers that the pool
    /// lacks, while sessions that may be closed for it hold some.
    /// [`Self::evictions_to_serve`] names the ones to close.
    ///
    /// The accept gate makes room for the two buffers a session takes when it
    /// is accepted. An HTTPS one takes them when its handshake ends, an HTTP/2
    /// one takes two more for each stream, and a request takes one more when
    /// it opens an HTTP/2 connection to a backend. By then, silent connections
    /// accepted meanwhile could hold the whole pool: the session was closed,
    /// or its request refused, for clients that had asked for nothing.
    ///
    /// A stopping worker has the connections that it left open between two requests
    /// to close, and no other one ([`IdleGrace`]).
    pub fn may_lack_buffers(&self, session: &dyn ProxySession, worker: WorkerFacts) -> bool {
        let buffers = session.buffers_to_serve(worker.http2_backends);
        debug_assert!(
            buffers <= BUFFERS_PER_REQUEST,
            "a session may take {buffers} buffers at once"
        );
        worker.free_buffers < buffers
            && session.silent_since().is_none()
            && match worker.shutting_down {
                true => self.may_close_idle_ones(),
                false => !self.no_silent_holder || self.evicts_active_sessions_for(session),
            }
    }

    pub fn idle_grace(&self) -> IdleGrace {
        self.idle_grace
    }

    /// A pass of a stop left connections open between two requests, and they hold
    /// `buffers` of the pool. It leaves none once [`IdleGrace::Over`].
    pub fn left_idle(&mut self, buffers: usize) {
        self.idle_since = false;
        if self.idle_grace != IdleGrace::Over {
            self.idle_grace = match buffers {
                0 => IdleGrace::None,
                _ => IdleGrace::Holds(buffers),
            };
        }
    }

    /// A session that ran during a stop is between two requests now
    /// ([`ProxySession::is_kept_idle`]): its answer ended, or its client sent half a request
    /// only. Whoever lacks room has it closed, as those that a pass of the stop left open.
    pub fn left_idle_by_a_run(&mut self) {
        self.idle_since = true;
    }

    /// Whether a stopping worker may have connections to close for one that lacks room.
    fn may_close_idle_ones(&self) -> bool {
        self.idle_since || matches!(self.idle_grace, IdleGrace::Holds(_))
    }

    /// Close what the stop left open between two requests, if it does, and leave none
    /// open from now on. The client `asking` has sent a request, or a part of one, and
    /// stays: [`Self::left_idle_by_a_run`] says so if it is still between two requests
    /// once it ran.
    fn end_the_idle_grace(
        &mut self,
        asking: Option<Token>,
        sessions: &SessionManager,
    ) -> EvictionRound {
        if !self.may_close_idle_ones() {
            return EvictionRound::Nothing;
        }
        self.idle_grace = IdleGrace::Over;
        self.idle_since = false;
        sessions.kept_idle(asking)
    }

    /// The buffers that a request can have: those that are `free`, and the ones of the
    /// connections that a stopping worker closes for it.
    pub(crate) fn buffers_to_lend(&self, free: usize) -> usize {
        match self.idle_grace {
            IdleGrace::Holds(buffers) => free + buffers,
            IdleGrace::None | IdleGrace::Over => free,
        }
    }

    /// Whether active sessions may be closed for `session`. With
    /// `evict_on_queue_full` they are for a new connection, so also for a
    /// session that holds no more buffers than one: its client would get as
    /// much by connecting again.
    fn evicts_active_sessions_for(&self, session: &dyn ProxySession) -> bool {
        self.evict_on_queue_full && session.pool_buffers() <= BUFFERS_PER_SESSION
    }

    /// One round of sessions to close, so that the pool has the buffers that
    /// serving the client of `session` may take: the silent ones, then, with
    /// `evict_on_queue_full` and for a session that holds no more buffers than a
    /// new one, the least recently active ones; or all that [`IdleGrace`] is about.
    /// `None` once the pool has them, or once no one is left to close.
    pub fn evictions_to_serve(
        &mut self,
        session: &dyn ProxySession,
        worker: WorkerFacts,
        sessions: &SessionManager,
    ) -> Option<(HashSet<Token>, Evictions)> {
        if !self.may_lack_buffers(session, worker) {
            return None;
        }
        // Any session that holds a buffer helps: what this client may need is
        // the most it can take, and it may do with less.
        let missing = Room {
            buffers: 1,
            ..Room::default()
        };
        let token = session.frontend_token();
        let round = match worker.shutting_down {
            true => self.end_the_idle_grace(Some(token), sessions),
            false => sessions.sessions_to_evict(
                missing,
                sessions.eviction_batch(worker.pool_capacity),
                self.evicts_active_sessions_for(session),
                // This client has spoken: it goes before any that has not.
                0,
                Some(token),
                worker.turn_start,
            ),
        };
        match round {
            EvictionRound::Close(tokens, round) => {
                debug_assert!(
                    !tokens.contains(&token),
                    "a session must not be closed to make room for itself"
                );
                Some((tokens, round))
            }
            EvictionRound::NextTurn(_) => None,
            EvictionRound::Nothing => {
                self.no_silent_holder = true;
                None
            }
        }
    }

    /// What a pass over the queue never breaks, whatever the connections and
    /// the sessions did. Run at the end of each call that moves it forward.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        debug_assert!(
            !self.deferred || self.pass_is_over,
            "a connection was kept for the next turn and the pass goes on"
        );
        debug_assert!(
            self.in_hand.is_none() || !self.pass_is_over,
            "the pass ended without a decision on the connection in hand"
        );
        debug_assert!(
            self.in_hand
                .as_ref()
                .is_none_or(|in_hand| in_hand.evictions.closed() > 0),
            "a connection waits for an eviction round that closes nothing"
        );
        debug_assert!(
            self.gate_look_at.is_none() || !self.accept_ready.is_empty(),
            "a pause is kept for a gate no connection waits behind"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use slab::Slab;
    use sozu_command::ready::Ready;

    use super::*;
    use crate::{SessionIsToBeClosed, turn};

    const LISTENER: ListenToken = ListenToken(1_000);

    /// A session reduced to what an admission decision reads of it.
    struct Client {
        token: Token,
        silent_since: Option<Instant>,
        last_event: Instant,
        pool_buffers: usize,
        buffers_to_serve: usize,
    }

    impl ProxySession for Client {
        fn protocol(&self) -> Protocol {
            Protocol::TCP
        }

        fn frontend_token(&self) -> Token {
            self.token
        }

        fn silent_since(&self) -> Option<Instant> {
            self.silent_since
        }

        fn last_event(&self) -> Instant {
            self.last_event
        }

        fn pool_buffers(&self) -> usize {
            self.pool_buffers
        }

        fn buffers_to_serve(&self, _http2_backends: bool) -> usize {
            self.buffers_to_serve
        }

        fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            unreachable!("an admission decision runs no session")
        }

        fn update_readiness(&mut self, _token: Token, _events: Ready) {}

        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            unreachable!("an admission decision runs no session")
        }

        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }

        fn close(&mut self) {}

        fn print_session(&self) {}
    }

    /// What `Worker` does around the decisions, without a socket: a connection
    /// is a number.
    struct Worker {
        admission: Admission<u32>,
        sessions: Rc<RefCell<SessionManager>>,
        now: Instant,
        free_buffers: usize,
    }

    impl Worker {
        fn new(max_connections: usize, evict_on_queue_full: bool) -> Self {
            Worker {
                admission: Admission::new(Duration::from_secs(60), evict_on_queue_full),
                sessions: SessionManager::new(
                    Slab::with_capacity(10 + 4 * max_connections),
                    max_connections,
                    0,
                    0,
                    0,
                    32,
                    64,
                ),
                now: Instant::now(),
                free_buffers: 100,
            }
        }

        fn queue(&mut self, connection: u32) {
            let peer = SocketAddr::from(([192, 0, 2, 1], 40_000));
            self.admission
                .accepted(connection, LISTENER, Protocol::TCPListen, self.now, peer);
        }

        fn open_silent_session(&mut self) -> Token {
            self.open_session(Some(self.now), BUFFERS_PER_SESSION, 0)
        }

        /// A session whose client has sent something, and may need this many
        /// more buffers for it.
        fn open_active_session(&mut self, buffers_to_serve: usize) -> Token {
            self.open_session(None, BUFFERS_PER_SESSION, buffers_to_serve)
        }

        fn open_session(
            &mut self,
            silent_since: Option<Instant>,
            pool_buffers: usize,
            buffers_to_serve: usize,
        ) -> Token {
            let mut sessions = self.sessions.borrow_mut();
            let entry = sessions.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(Client {
                token,
                silent_since,
                last_event: self.now,
                pool_buffers,
                buffers_to_serve,
            })));
            sessions.incr();
            token
        }

        /// The session opens `count` connections to backends, each of which
        /// takes a slab slot.
        fn dial_backends(&mut self, session: Token, count: usize) {
            let mut sessions = self.sessions.borrow_mut();
            let session = sessions.slab[session.0].clone();
            for _ in 0..count {
                sessions.slab.insert(session.clone());
            }
        }

        fn close(&mut self, tokens: &HashSet<Token>) {
            for token in tokens {
                let session = self.sessions.borrow().slab[token.0].clone();
                self.free_buffers += session.borrow().pool_buffers();
            }
            turn::close(&self.sessions, tokens);
        }

        fn facts(&self) -> WorkerFacts {
            WorkerFacts {
                turn_start: self.now,
                free_buffers: self.free_buffers,
                pool_capacity: 100,
                http2_backends: false,
                shutting_down: false,
            }
        }

        /// One second passes, and a new turn of the event loop starts.
        fn next_turn(&mut self) {
            self.now += Duration::from_secs(1);
            self.admission.start_pass();
        }

        fn next_step(&mut self) -> Option<Step<u32>> {
            let worker = self.facts();
            self.admission
                .next_step(self.now, worker, &mut self.sessions.borrow_mut())
        }

        fn poll_timeout(&self) -> Option<Duration> {
            self.admission
                .poll_timeout(self.now, true, &self.sessions.borrow())
        }

        /// A connection comes during this turn, and finds no room: the session
        /// that is closed for it. The room stays free.
        fn closed_for_a_connection(&mut self) -> Token {
            self.queue(0);
            self.admission.start_pass();
            let tokens = match self.next_step() {
                Some(Step::Evict(tokens)) => tokens,
                step => panic!("a session must be closed, got {step:?}"),
            };
            self.close(&tokens);
            assert!(
                matches!(self.next_step(), Some(Step::Create(_))),
                "one session is enough"
            );
            assert_eq!(tokens.len(), 1);
            tokens.into_iter().next().expect("one session was closed")
        }
    }

    /// The step that follows an eviction is about the connection the room was
    /// made for, not about the next one of the queue.
    #[test]
    fn an_eviction_is_followed_by_the_decision_on_the_same_connection() {
        let mut worker = Worker::new(1, false);
        let silent = HashSet::from([worker.open_silent_session()]);
        worker.queue(1);
        worker.queue(2);
        worker.next_turn();

        match worker.next_step() {
            Some(Step::Evict(tokens)) => assert_eq!(tokens, silent),
            step => panic!("the silent session must make room, got {step:?}"),
        }
        assert!(
            !worker.admission.pass_is_over(),
            "the connection in hand has no decision yet"
        );
        worker.close(&silent);

        match worker.next_step() {
            Some(Step::Create(connection)) => assert_eq!(connection.socket, 2),
            step => panic!("there is room for the connection in hand, got {step:?}"),
        }
        assert_eq!(worker.admission.queued(), 1);
    }

    /// With `evict_on_queue_full`, a client accepted a moment ago keeps its
    /// place, and the least recently active session goes. A worker of twenty
    /// sessions does that for two clients: past that number, or past
    /// [`TIME_TO_SPEAK`], the oldest silent session goes first.
    #[test]
    fn a_new_client_has_the_time_to_speak_while_active_sessions_can_make_room() {
        let mut worker = Worker::new(20, true);
        let least_active = worker.open_active_session(0);
        worker.now += Duration::from_secs(1);
        for _ in 0..17 {
            worker.open_active_session(0);
        }
        let first = worker.open_silent_session();
        worker.now += Duration::from_millis(1);
        let second = worker.open_silent_session();

        assert_eq!(worker.closed_for_a_connection(), least_active);
        worker.now += Duration::from_millis(1);
        worker.open_silent_session();
        assert_eq!(
            worker.closed_for_a_connection(),
            first,
            "the third new client is one too many"
        );
        worker.open_active_session(0);
        worker.now += TIME_TO_SPEAK;
        assert_eq!(
            worker.closed_for_a_connection(),
            second,
            "a client that had the time to speak and did not goes first"
        );
    }

    /// More new clients than the worker spares, all accepted during this turn:
    /// one of them is closed on the next turn, not a session that has spoken on
    /// this one.
    #[test]
    fn new_clients_past_those_spared_are_judged_on_the_next_turn() {
        let mut worker = Worker::new(20, true);
        for _ in 0..17 {
            worker.open_active_session(0);
        }
        worker.next_turn();
        let new: Vec<Token> = (0..3).map(|_| worker.open_silent_session()).collect();
        worker.queue(1);

        assert!(worker.next_step().is_none());
        assert_eq!(worker.poll_timeout(), Some(Duration::ZERO));
        assert_eq!(worker.sessions.borrow().nb_connections, 20);

        worker.now += Duration::from_millis(1);
        assert!(new.contains(&worker.closed_for_a_connection()));
    }

    /// A new client keeps its place only if the sessions that have spoken can
    /// give back what is missing: those in their TLS handshake hold no buffer.
    #[test]
    fn a_new_client_goes_where_active_sessions_make_no_room() {
        let mut worker = Worker::new(20, true);
        for _ in 0..10 {
            worker.open_session(None, 0, 0);
        }
        let new = worker.open_silent_session();
        worker.free_buffers = 0;
        worker.now += Duration::from_millis(1);

        assert_eq!(worker.closed_for_a_connection(), new);
    }

    /// Without `evict_on_queue_full`, no session that has spoken makes room: the
    /// new client does, from the turn after the one it came on.
    #[test]
    fn a_new_client_goes_first_without_the_knob() {
        let mut worker = Worker::new(20, false);
        for _ in 0..19 {
            worker.open_active_session(0);
        }
        let new = worker.open_silent_session();
        worker.now += Duration::from_millis(1);

        assert_eq!(worker.closed_for_a_connection(), new);
    }

    /// The time to speak is only kept from the next connections. A client that
    /// has spoken, and lacks buffers, takes those of one that has not.
    #[test]
    fn a_client_that_has_spoken_goes_before_a_new_one() {
        let mut worker = Worker::new(20, true);
        for _ in 0..18 {
            worker.open_active_session(0);
        }
        let speaks = worker.open_session(None, 0, BUFFERS_PER_SESSION);
        let new = worker.open_silent_session();
        worker.free_buffers = 0;
        worker.now += Duration::from_millis(1);

        let session = worker.sessions.borrow().slab[speaks.0].clone();
        let facts = worker.facts();
        let (tokens, _) = worker
            .admission
            .evictions_to_serve(&*session.borrow(), facts, &worker.sessions.borrow())
            .expect("other sessions hold the buffers it lacks");
        assert_eq!(tokens, HashSet::from([new]));
    }

    /// The look behind the gate spares the new clients that the next eviction
    /// spares: the gate opens on this turn, and does not wait for the next one
    /// to judge a client that keeps its place anyway.
    #[test]
    fn a_new_client_of_this_turn_does_not_keep_the_gate_closed() {
        let mut worker = Worker::new(20, true);
        for _ in 0..19 {
            worker.open_active_session(0);
        }
        worker.open_silent_session();
        worker.sessions.borrow_mut().can_accept = false;
        let accept_now = worker
            .admission
            .listener_ready(LISTENER, &worker.sessions.borrow());
        assert!(!accept_now, "the gate is closed");

        let facts = worker.facts();
        worker
            .admission
            .look_behind_the_gate(worker.now, facts, &mut worker.sessions.borrow_mut());
        assert!(worker.sessions.borrow().can_accept);
    }

    /// The slab can be further over its gate than one round of evictions
    /// covers, since backend connections take slots without asking. The
    /// connection then gets another round, and a decision only once there is
    /// room.
    #[test]
    fn a_connection_gets_as_many_rounds_of_evictions_as_it_takes() {
        let mut worker = Worker::new(4, false);
        let active = worker.open_active_session(0);
        let oldest = worker.open_silent_session();
        worker.now += Duration::from_secs(1);
        let youngest = worker.open_silent_session();
        let threshold = worker.sessions.borrow().accept_slab_threshold();
        worker.dial_backends(active, threshold - 2);
        assert_eq!(
            worker.sessions.borrow().session_slots(),
            threshold + 1,
            "two slots too many for one more session"
        );
        worker.queue(1);
        worker.next_turn();

        for silent in [oldest, youngest].map(|token| HashSet::from([token])) {
            match worker.next_step() {
                Some(Step::Evict(tokens)) => assert_eq!(tokens, silent),
                step => panic!("a silent session gives a slot back, got {step:?}"),
            }
            worker.close(&silent);
        }
        match worker.next_step() {
            Some(Step::Create(connection)) => assert_eq!(connection.socket, 1),
            step => panic!("there is room for the connection, got {step:?}"),
        }
    }

    /// A refusal ends the pass: the other connections keep their place and
    /// wait for room.
    #[test]
    fn a_refusal_leaves_the_other_connections_in_the_queue() {
        let mut worker = Worker::new(1, false);
        worker.open_active_session(0);
        worker.queue(1);
        worker.queue(2);
        worker.next_turn();

        match worker.next_step() {
            Some(Step::Refuse(connection)) => assert_eq!(connection.socket, 2),
            step => panic!("no session can make room, got {step:?}"),
        }
        assert!(worker.next_step().is_none());
        assert_eq!(worker.admission.queued(), 1);
    }

    /// A connection that waited too long is dropped, and the pass goes on with
    /// the others.
    #[test]
    fn an_expired_connection_does_not_end_the_pass() {
        let mut worker = Worker::new(2, false);
        worker.queue(1);
        worker.next_turn();
        worker.now += Duration::from_secs(60);
        worker.queue(2);

        match worker.next_step() {
            Some(Step::Create(connection)) => assert_eq!(connection.socket, 2),
            step => panic!("the last connection just came in, got {step:?}"),
        }
        worker
            .admission
            .session_created(Ok(()), 100, &mut worker.sessions.borrow_mut());
        match worker.next_step() {
            Some(Step::Expire(connection)) => assert_eq!(connection.socket, 1),
            step => panic!("the first connection waited 61 seconds, got {step:?}"),
        }
        assert!(worker.next_step().is_none());
    }

    /// A look behind the gate that finds no one to close pauses the next one,
    /// for the listener it was made for: once that one has nothing more to
    /// accept, the pause goes with it.
    #[test]
    fn the_pause_between_two_looks_ends_with_the_last_parked_listener() {
        let mut worker = Worker::new(1, false);
        worker.open_active_session(0);
        worker.queue(1);
        worker.next_turn();
        assert!(matches!(worker.next_step(), Some(Step::Refuse(_))));

        let accept_now = worker
            .admission
            .listener_ready(LISTENER, &worker.sessions.borrow());
        assert!(!accept_now, "the gate is closed");
        assert_eq!(
            worker.poll_timeout(),
            Some(Duration::ZERO),
            "a connection waits: the worker looks for room on the next turn"
        );
        let facts = worker.facts();
        worker
            .admission
            .look_behind_the_gate(worker.now, facts, &mut worker.sessions.borrow_mut());
        assert_eq!(worker.poll_timeout(), Some(GATE_LOOK_DELAY));
        assert_eq!(
            worker
                .admission
                .poll_timeout(worker.now, false, &worker.sessions.borrow()),
            None,
            "a worker that accepts nothing does not wake up for who waits"
        );

        worker.admission.unpark(LISTENER);
        assert_eq!(worker.poll_timeout(), None);
        worker
            .admission
            .listener_ready(LISTENER, &worker.sessions.borrow());
        assert_eq!(worker.poll_timeout(), Some(Duration::ZERO));
    }

    /// A client that needs more buffers than the pool has left gets one round
    /// of silent sessions after another, until it has them.
    #[test]
    fn a_client_gets_rounds_of_evictions_until_it_has_its_buffers() {
        let mut worker = Worker::new(10, false);
        let speaks = worker.open_active_session(BUFFERS_PER_REQUEST);
        let mut silent = Vec::new();
        for _ in 0..3 {
            silent.push(worker.open_silent_session());
            worker.now += Duration::from_secs(1);
        }
        worker.free_buffers = 0;

        let session = worker.sessions.borrow().slab[speaks.0].clone();
        let mut closed = Vec::new();
        loop {
            let facts = worker.facts();
            let round = worker.admission.evictions_to_serve(
                &*session.borrow(),
                facts,
                &worker.sessions.borrow(),
            );
            let Some((tokens, round)) = round else {
                break;
            };
            assert_eq!(
                round,
                Evictions {
                    silent: 1,
                    active: 0,
                    idle: 0
                }
            );
            worker.close(&tokens);
            closed.extend(tokens);
        }
        assert_eq!(closed, silent[..2], "the two it takes, oldest first");
        assert_eq!(worker.free_buffers, BUFFERS_PER_REQUEST);
    }

    /// Sessions closed together go in the order of their slots, and so do the listeners
    /// that a turn accepts from. The order of a hash set changes from one process to the
    /// next, and what a worker did could not be played again.
    ///
    /// TO SEE THIS RED: take the sort out of `close` (`crates/proto/src/turn.rs`), or make
    /// `Admission::accept_ready` a `HashSet`.
    #[test]
    fn a_worker_goes_through_its_sessions_and_its_listeners_in_the_same_order_every_time() {
        let mut worker = Worker::new(20, false);
        let sessions: Vec<Token> = (0..16).map(|_| worker.open_silent_session()).collect();
        worker.close(&sessions.iter().copied().collect());
        // The slab gives the slot that was freed last first.
        let slots: Vec<Token> = (0..16).map(|_| worker.open_silent_session()).collect();
        assert!(slots.iter().eq(sessions.iter().rev()));

        let listeners = (0..16).map(ListenToken);
        for listener in listeners.clone() {
            let sessions = worker.sessions.borrow();
            worker.admission.listener_ready(listener, &sessions);
        }
        let sessions = worker.sessions.borrow();
        let parked = worker.admission.parked_listeners(worker.now, &sessions);
        assert!(parked.into_iter().eq(listeners));
    }
}
