//! The sessions of a worker, the accept gate their number closes, and the
//! connections each source holds against the limits of a cluster.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, hash_map::Entry},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    rc::Rc,
    time::{Duration, Instant},
};

use slab::Slab;
use sozu_command::state::ClusterId;

use crate::{
    Protocol, ProxySession, Token, metrics::names, server::ListenSession,
    session_slab::SessionSlab, turn::SharedSession,
};

/// The pool buffers a frontend session holds before it can serve anything:
/// the request and response buffers of its first stream (`Stream::new`,
/// `crates/proto/src/protocol/mux/stream.rs`), or a TCP session's frontend and
/// backend buffers (`TcpProxy::create_session`, `crates/proto/src/tcp.rs`). A plain
/// HTTP or TCP session takes them when it is accepted; an HTTPS session, or
/// an HTTP one that expects a PROXY header or sniffs an h2c preface, takes
/// them when its first stage ends. `Worker::create_sessions` admits a
/// connection only while the pool can back one more session: a session the
/// pool cannot back serves nothing, before or after its TLS handshake. The
/// configuration refuses a pool that is too small for one of them.
pub const BUFFERS_PER_SESSION: usize = sozu_command::config::BUFFERS_PER_SESSION as usize;

/// The most that `ProxySession::buffers_to_serve` answers: an HTTP/2
/// connection's own buffer, the two of its first stream, and the own one of an
/// HTTP/2 backend connection.
pub const BUFFERS_PER_REQUEST: usize = 4;

/// How long the silence of a client that was just accepted tells nothing about
/// it, for `SessionManager::sessions_to_evict`. A client sends its first bytes
/// right behind the packet that opens its connection, so this leaves time for one
/// that is slow to, or whose packet comes late.
pub const TIME_TO_SPEAK: Duration = Duration::from_millis(100);

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ListenToken(pub usize);
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionToken(pub usize);

impl From<usize> for ListenToken {
    fn from(val: usize) -> ListenToken {
        ListenToken(val)
    }
}

impl From<ListenToken> for usize {
    fn from(val: ListenToken) -> usize {
        val.0
    }
}

impl From<usize> for SessionToken {
    fn from(val: usize) -> SessionToken {
        SessionToken(val)
    }
}

impl From<SessionToken> for usize {
    fn from(val: SessionToken) -> usize {
        val.0
    }
}

/// Mask `address` down to the network named by `prefix` bits.
///
/// `prefix` is validated at config-load time
/// (`ConfigError::InvalidSubnetPrefix` in `crates/command/src/config.rs`), but
/// this runs on the per-request hot path and does not assume that
/// happened: a prefix at or above the address width returns the address
/// unmasked.
///
/// Both ends are handled by an explicit branch rather than by the shift.
/// `u32::MAX << 32` is an overflowing shift — it panics under
/// `debug_assertions` and silently wraps to a no-op shift in release —
/// so a full-width prefix must never reach the shift. A zero prefix is
/// branched from the other end for the same reason.
pub(crate) fn mask_ipv4(address: Ipv4Addr, prefix: u32) -> Ipv4Addr {
    if prefix >= u32::BITS {
        return address;
    }
    if prefix == 0 {
        return Ipv4Addr::UNSPECIFIED;
    }
    // Only a strictly-interior prefix reaches the shift, which is what
    // makes `u32::BITS - prefix` a legal shift amount in 1..32.
    debug_assert!(
        prefix > 0 && prefix < u32::BITS,
        "both shift-overflowing ends must have returned before the shift"
    );
    let mask = u32::MAX << (u32::BITS - prefix);
    let masked = Ipv4Addr::from(u32::from(address) & mask);
    // Pair assertion, positive then negative space: the result keeps
    // every masked-in bit of the input, and holds none of the host bits
    // the prefix is supposed to erase.
    debug_assert_eq!(
        u32::from(masked),
        u32::from(address) & mask,
        "masking must keep exactly the network bits of the source address"
    );
    debug_assert_eq!(
        u32::from(masked) & !mask,
        0,
        "masking must clear every host bit below the prefix"
    );
    masked
}

/// IPv6 twin of [`mask_ipv4`]. The same two shift-overflowing ends are
/// branched explicitly: `u128::MAX << 128` is as ill-defined as its
/// 32-bit counterpart.
pub(crate) fn mask_ipv6(address: Ipv6Addr, prefix: u32) -> Ipv6Addr {
    if prefix >= u128::BITS {
        return address;
    }
    if prefix == 0 {
        return Ipv6Addr::UNSPECIFIED;
    }
    debug_assert!(
        prefix > 0 && prefix < u128::BITS,
        "both shift-overflowing ends must have returned before the shift"
    );
    let mask = u128::MAX << (u128::BITS - prefix);
    let masked = Ipv6Addr::from(u128::from(address) & mask);
    debug_assert_eq!(
        u128::from(masked),
        u128::from(address) & mask,
        "masking must keep exactly the network bits of the source address"
    );
    debug_assert_eq!(
        u128::from(masked) & !mask,
        0,
        "masking must clear every host bit below the prefix"
    );
    masked
}

/// Derive the per-(cluster, source-SUBNET) counter key for `address`.
///
/// An IPv4-mapped IPv6 address is canonicalised to its IPv4 form and
/// charged to `ipv4_prefix`. This matters: a dual-stack `[::]` listener
/// hands every IPv4 client back as `::ffff:a.b.c.d`, and masking those
/// with an IPv6 prefix would collapse the entire IPv4 internet into the
/// single `::/56` bucket — the subnet cap would then fire on unrelated
/// clients the moment it was switched on. The per-IP counter is NOT
/// canonicalised: it keeps charging the address exactly as it arrived,
/// which is part of what leaves its behaviour untouched by this feature.
pub fn subnet_key(address: &IpAddr, ipv4_prefix: u32, ipv6_prefix: u32) -> IpAddr {
    let canonical_v4 = match address {
        IpAddr::V4(v4) => Some(*v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped(),
    };
    let key = match (canonical_v4, address) {
        (Some(v4), _) => IpAddr::V4(mask_ipv4(v4, ipv4_prefix)),
        (None, IpAddr::V6(v6)) => IpAddr::V6(mask_ipv6(*v6, ipv6_prefix)),
        // Unreachable: `canonical_v4` is `Some` for every `IpAddr::V4`.
        (None, IpAddr::V4(v4)) => IpAddr::V4(mask_ipv4(*v4, ipv4_prefix)),
    };
    // Pair assertion: the key stays in the family it will be compared
    // against — a mapped source yields a V4 key (positive space), and a
    // genuine IPv6 source never yields one (negative space).
    debug_assert_eq!(
        key.is_ipv4(),
        canonical_v4.is_some(),
        "subnet key family must follow the canonicalised source family"
    );
    debug_assert_eq!(
        key.is_ipv6(),
        canonical_v4.is_none(),
        "a genuine IPv6 source must never produce an IPv4 subnet key"
    );
    key
}

/// Room for sessions, counted at each admission gate: what the worker lacks to
/// admit one more, or what closing sessions gives back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Room {
    /// Connections, against `max_connections`.
    pub(super) connections: usize,
    /// Slab slots, against [`SessionManager::accept_slab_threshold`].
    pub(super) slots: usize,
    /// Pool buffers, against [`BUFFERS_PER_SESSION`].
    pub(super) buffers: usize,
}

impl Room {
    /// Whether giving back `self` leaves nothing of `missing`.
    fn covers(&self, missing: &Room) -> bool {
        self.connections >= missing.connections
            && self.slots >= missing.slots
            && self.buffers >= missing.buffers
    }
}

impl std::ops::Add for Room {
    type Output = Room;

    fn add(self, other: Room) -> Room {
        Room {
            connections: self.connections + other.connections,
            slots: self.slots + other.slots,
            buffers: self.buffers + other.buffers,
        }
    }
}

/// The sessions evicted to make room for a connection, or for a request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Evictions {
    /// Sessions whose client had sent nothing since before this turn.
    pub(super) silent: usize,
    /// Least recently active sessions, taken only with `evict_on_queue_full`.
    pub(super) active: usize,
    /// Sessions that a soft stop had left open for one more HTTP/1.1 request.
    pub(super) idle: usize,
}

impl Evictions {
    pub(super) fn closed(&self) -> usize {
        self.silent + self.active + self.idle
    }

    /// Count the evictions, and log them with what they were for.
    pub fn report(&self, purpose: &str) {
        if self.closed() == 0 {
            return;
        }
        count!(names::sessions::EVICTED, self.closed() as i64);
        if self.silent > 0 {
            count!(names::sessions::EVICTED_SILENT, self.silent as i64);
        }
        warn!(
            "evicted {} sessions {}: {} whose client had sent nothing, {} least recently active, \
             {} left open between two requests by a soft stop",
            self.closed(),
            purpose,
            self.silent,
            self.active,
            self.idle
        );
    }
}

impl std::ops::AddAssign for Evictions {
    fn add_assign(&mut self, round: Evictions) {
        self.silent += round.silent;
        self.active += round.active;
        self.idle += round.idle;
    }
}

/// What [`SessionManager::sessions_to_evict`] found to close.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum EvictionRound {
    /// Close these sessions: they give back some of what is missing, and the
    /// ones left can give back the rest.
    Close(HashSet<Token>, Evictions),
    /// Nothing yet: it takes silent sessions accepted during this event-loop
    /// turn, this many of them, which may be closed on the next one.
    NextTurn(usize),
    /// Closing every session that may be closed would not make room.
    Nothing,
}

/// The sessions of a worker, and what it takes to admit one more.
pub struct SessionManager {
    pub max_connections: usize,
    pub nb_connections: usize,
    pub can_accept: bool,
    pub slab: SessionSlab,
    /// Slab slots held by listeners (HTTP, HTTPS, TCP and UDP), each from its
    /// `AddListener` to its `RemoveListener`: taken by
    /// [`Self::add_listener_slot`] / [`Self::insert_listener_slot`], released
    /// by [`Self::remove_listener_slot`]. A listener accepts connections and
    /// is not one, so these slots are charged neither to the accept gate
    /// ([`Self::at_capacity`]) nor to the capacity sized for connections
    /// ([`Self::session_capacity`]): they are reserved on top of it. A load
    /// balancer that routes every add-on as its own TCP listener holds more of
    /// them than the whole accept budget of a worker.
    listener_slots: usize,
    /// Slab slots held by UDP flows, each from the opening of its upstream
    /// socket to the end of the flow: taken by [`Self::insert_flow_slot`],
    /// released by [`Self::remove_flow_slot`]. They alias the session of the
    /// listener. `max_flows` bounds them, for each listener. They are not
    /// charged to the accept gate either: anyone can open flows, with source
    /// addresses that nothing proves, and would close it to the clients of
    /// every other listener.
    flow_slots: usize,
    /// Slab slots held by backend connections at rest, each from the end of one session's
    /// use to the beginning of another's or to its close: taken by
    /// [`Self::rest_backend_slot`], released by [`Self::resume_backend_slot`] and
    /// [`Self::remove_idle_slot`]. They are for the pool of `IdleBackends`
    /// (`crates/proto/src/protocol/mux/idle_backends.rs`). They are not charged to the
    /// accept gate: a client never waits for a connection that nobody uses.
    /// [`Self::idle_slots_in_excess`] says when some have to go.
    idle_slots: usize,
    /// Physical slab headroom reserved for listeners. It grows in powers of
    /// two and never shrinks, so add/remove churn reuses the same allocation.
    /// Keeping it separate also lets [`Self::insert_listener_slot`] preserve
    /// any larger capacity the slab acquired under session load.
    listener_capacity: usize,
    /// The slab capacity sized for connections, the slab's capacity when the
    /// manager was built (`ServerConfig::slab_capacity`,
    /// `10 + slab_entries_per_connection * max_connections`). Listener slots
    /// are reserved on top of it.
    session_capacity: usize,
    /// Default per-(cluster, source-IP) connection limit. `0` disables
    /// the feature; cluster-level overrides take precedence at check
    /// time.
    pub max_connections_per_ip: u64,
    /// Default `Retry-After` header value (seconds) for HTTP 429
    /// responses emitted on per-(cluster, source-IP) limit hit. `0`
    /// omits the header.
    pub retry_after: u32,
    /// Active **frontend connections** per `(cluster_id, source_ip)`.
    /// Each frontend session contributes AT MOST 1 to the count for any
    /// given `(cluster, ip)` pair, regardless of how many streams it
    /// multiplexes to that cluster (an H2 connection serving 100
    /// streams to cluster X from IP 1.2.3.4 still counts as 1). The
    /// counter is incremented the first time a session's
    /// `Router::plan_connect` resolves to a fresh `(cluster, ip)` pair, and
    /// decremented when the session closes. Empty when the feature is
    /// unused.
    ///
    /// ── Why nested maps instead of `HashMap<(String, IpAddr), usize>` ──
    ///
    /// The per-request hot path (`cluster_ip_at_limit`, called from
    /// `mux/router::plan_connect` for every cluster-resolving request) used
    /// to allocate a `String` to build the compound key on every
    /// lookup. Splitting the storage so the outer key is a [`ClusterId`]
    /// lets the lookup take `&str` — `HashMap::get(cluster_id)` on a
    /// `HashMap<ClusterId, _>` accepts a borrow via the `Borrow<str>`
    /// impl. The hot path no longer allocates, and `track_cluster_ip`
    /// keys the maps with the caller's reference-counted handle, so no
    /// key is ever a copy of the id. Memory footprint is unchanged
    /// in steady state — entries are still reaped to zero on session
    /// close.
    pub(crate) connections_per_cluster_ip: HashMap<ClusterId, HashMap<IpAddr, usize>>,
    /// Reverse index: per-token map of `cluster_id` → set of source IPs
    /// already counted against `connections_per_cluster_ip`. Used to
    /// make `track_cluster_ip` idempotent within a session (so H2
    /// streams to the same cluster from the same client only consume
    /// one slot in the limit) and to drain a session's contributions on
    /// close. Same nesting rationale as above.
    pub(crate) cluster_ip_tracks: HashMap<Token, HashMap<ClusterId, HashSet<IpAddr>>>,
    /// Default per-(cluster, source-SUBNET) connection limit. `0`
    /// disables the subnet limiter, which is the default; cluster-level
    /// overrides take precedence at check time.
    ///
    /// This is a SECOND, INDEPENDENT counter standing beside
    /// `max_connections_per_ip`, not a replacement for it. The per-IP
    /// cap serves the API-gateway case — one abusive client, one
    /// address. The per-subnet cap serves the denial-of-service case,
    /// where an attacker holding a routed prefix (an ordinary
    /// residential IPv6 `/64`) defeats a per-address counter outright
    /// by taking a fresh address for every connection
    /// (sozu-proxy/sozu#1270). Both gates are consulted and BOTH must
    /// admit, so "10 per IP AND 100 per /64" is expressible.
    pub max_connections_per_subnet: u64,
    /// IPv4 prefix length, in bits, defining a "subnet" for the counter
    /// above. Boot-time only: changing a mask would re-key every live
    /// counter, so there is no runtime setter for it. 32 masks nothing.
    pub subnet_ipv4_prefix: u32,
    /// IPv6 prefix length, in bits. Boot-time only, as above. 128 masks
    /// nothing.
    pub subnet_ipv6_prefix: u32,
    /// Active frontend connections per `(cluster_id, masked_source_ip)`.
    /// Exact mirror of `connections_per_cluster_ip`, keyed on the subnet
    /// key from `subnet_key` instead of the raw address; the same
    /// nesting rationale applies verbatim.
    ///
    /// Stays EMPTY while the subnet limiter is disabled: unlike the
    /// per-IP index, which is populated unconditionally, this one is
    /// only written when a positive limit resolves for the cluster (see
    /// `SessionManager::track_cluster_subnet`). That is what makes the
    /// default genuinely free rather than merely inert — no second
    /// allocation, no second hash, no second entry per session for an
    /// operator who never turns the feature on.
    pub(crate) connections_per_cluster_subnet: HashMap<ClusterId, HashMap<IpAddr, usize>>,
    /// Reverse index for `connections_per_cluster_subnet`, mirroring
    /// `cluster_ip_tracks`. Also empty while the limiter is disabled.
    pub(crate) cluster_subnet_tracks: HashMap<Token, HashMap<ClusterId, HashSet<IpAddr>>>,
    /// Default backend connection attempt budget of a request, the first
    /// attempt included: `ServerConfig::max_connection_attempts`, changed at
    /// runtime by `SetMaxConnectionAttempts`. A cluster's own
    /// `max_connection_attempts` takes precedence
    /// ([`Self::effective_max_connection_attempts`]). Validated, so between
    /// 1 and 255.
    pub max_connection_attempts: u32,
}

impl SessionManager {
    pub fn new(
        slab: Slab<Rc<RefCell<dyn ProxySession>>>,
        max_connections: usize,
        max_connections_per_ip: u64,
        retry_after: u32,
        max_connections_per_subnet: u64,
        subnet_ipv4_prefix: u32,
        subnet_ipv6_prefix: u32,
    ) -> Rc<RefCell<Self>> {
        let session_capacity = slab.capacity();
        Rc::new(RefCell::new(SessionManager {
            max_connections,
            nb_connections: 0,
            can_accept: true,
            slab: SessionSlab::from(slab),
            listener_slots: 0,
            flow_slots: 0,
            idle_slots: 0,
            listener_capacity: 0,
            session_capacity,
            max_connections_per_ip,
            retry_after,
            connections_per_cluster_ip: HashMap::new(),
            cluster_ip_tracks: HashMap::new(),
            max_connections_per_subnet,
            subnet_ipv4_prefix,
            subnet_ipv6_prefix,
            connections_per_cluster_subnet: HashMap::new(),
            cluster_subnet_tracks: HashMap::new(),
            max_connection_attempts: sozu_command::config::DEFAULT_MAX_CONNECTION_ATTEMPTS,
        }))
    }

    /// Resolve the backend connection attempt budget of a request routed to
    /// a cluster whose own setting is `override_value`: the cluster's value
    /// when it sets one, the global default otherwise (sozu-proxy/sozu#1800).
    pub fn effective_max_connection_attempts(&self, override_value: Option<u32>) -> u32 {
        override_value.unwrap_or(self.max_connection_attempts)
    }

    /// Resolve the effective per-(cluster, source-IP) limit. `override_value`
    /// is the cluster-level setting from the proto `Cluster` message:
    /// `None` inherits the global default, `Some(0)` is explicit
    /// "unlimited", `Some(n > 0)` overrides.
    pub fn effective_max_connections_per_ip(&self, override_value: Option<u64>) -> u64 {
        override_value.unwrap_or(self.max_connections_per_ip)
    }

    /// Resolve the effective `Retry-After` header value. `Some(0)` (or
    /// the global default of 0) signals "omit the header" — caller
    /// must skip emission rather than render `Retry-After: 0`.
    pub fn effective_retry_after(&self, override_value: Option<u32>) -> u32 {
        override_value.unwrap_or(self.retry_after)
    }

    /// Resolve the effective per-(cluster, source-SUBNET) limit. Same
    /// three-state contract as `effective_max_connections_per_ip`:
    /// `None` inherits the global default, `Some(0)` is explicit
    /// "unlimited", `Some(n > 0)` overrides.
    pub fn effective_max_connections_per_subnet(&self, override_value: Option<u64>) -> u64 {
        override_value.unwrap_or(self.max_connections_per_subnet)
    }

    /// Derive the subnet counter key for `ip` under this manager's
    /// configured prefixes. Allocation-free — `IpAddr` is `Copy`.
    pub fn subnet_key(&self, ip: &IpAddr) -> IpAddr {
        subnet_key(ip, self.subnet_ipv4_prefix, self.subnet_ipv6_prefix)
    }

    /// Returns `true` when admitting `token` to one more connection for
    /// `(cluster, subnet_of(ip))` would exceed the resolved subnet
    /// limit. Exact mirror of `cluster_ip_at_limit` on the subnet
    /// counter: `0` is unlimited, and a token already holding a slot
    /// for this `(cluster, subnet)` is never at the limit.
    ///
    /// The subnet key is derived only AFTER the `limit == 0` early
    /// return, so a deployment that never enables this feature pays no
    /// masking work on the hot path at all.
    pub fn cluster_subnet_at_limit(
        &self,
        token: Token,
        cluster_id: &str,
        ip: &IpAddr,
        override_value: Option<u64>,
    ) -> bool {
        let limit = self.effective_max_connections_per_subnet(override_value);
        if limit == 0 {
            return false;
        }
        debug_assert!(
            limit > 0,
            "limit==0 (unlimited) must have returned before reaching the bounded check"
        );
        let subnet = self.subnet_key(ip);
        let already_tracked = self
            .cluster_subnet_tracks
            .get(&token)
            .and_then(|by_cluster| by_cluster.get(cluster_id))
            .is_some_and(|subnets| subnets.contains(&subnet));
        if already_tracked {
            debug_assert!(
                self.connections_per_cluster_subnet
                    .get(cluster_id)
                    .and_then(|by_subnet| by_subnet.get(&subnet))
                    .is_some_and(|c| *c > 0),
                "a tracked (token, cluster, subnet) slot must have a positive forward count"
            );
            return false;
        }
        self.connections_per_cluster_subnet
            .get(cluster_id)
            .and_then(|by_subnet| by_subnet.get(&subnet))
            .is_some_and(|c| (*c as u64) >= limit)
    }

    /// THE gate. Returns `true` when EITHER the per-IP cap or the
    /// per-subnet cap would be exceeded by admitting `token` to one more
    /// connection for `cluster_id` from `ip`.
    ///
    /// Both enforcement points — the H1+H2 mux router and raw TCP — call
    /// this rather than the two halves, so the conjunction "admit only
    /// if BOTH caps allow it" is stated once and cannot drift between
    /// protocols. The per-IP half is evaluated first and is byte-for-byte
    /// the pre-existing check; the subnet half is the single line this
    /// feature adds to the admission path.
    pub fn cluster_connection_at_limit(
        &self,
        token: Token,
        cluster_id: &str,
        ip: &IpAddr,
        ip_override: Option<u64>,
        subnet_override: Option<u64>,
    ) -> bool {
        self.cluster_ip_at_limit(token, cluster_id, ip, ip_override)
            || self.cluster_subnet_at_limit(token, cluster_id, ip, subnet_override)
    }

    /// Returns `true` when admitting `token` to one more connection for
    /// `(cluster, ip)` would exceed the resolved limit. `0` is treated
    /// as unlimited. A token that already holds a slot for this
    /// `(cluster, ip)` is NEVER at the limit — H2 sessions multiplex
    /// many streams to the same cluster on a single connection, and
    /// the limit governs distinct frontend connections, not streams.
    ///
    /// Hot-path: called for every cluster-resolving request from
    /// `mux/router::plan_connect`. The nested-map storage lets both lookups
    /// borrow `cluster_id` and `ip`; no per-call allocation runs here
    /// in steady state.
    pub fn cluster_ip_at_limit(
        &self,
        token: Token,
        cluster_id: &str,
        ip: &IpAddr,
        override_value: Option<u64>,
    ) -> bool {
        let limit = self.effective_max_connections_per_ip(override_value);
        if limit == 0 {
            return false;
        }
        // Pure query: the limit==0 branch already returned, so any work below
        // runs only with a positive cap.
        debug_assert!(
            limit > 0,
            "limit==0 (unlimited) must have returned before reaching the bounded check"
        );
        let already_tracked = self
            .cluster_ip_tracks
            .get(&token)
            .and_then(|by_cluster| by_cluster.get(cluster_id))
            .is_some_and(|ips| ips.contains(ip));
        if already_tracked {
            // Reverse-index/forward-count coherence: if this token already
            // holds a slot for (cluster, ip), the forward count must be > 0
            // (decrement-to-zero reaps the inner entry in untrack_all).
            debug_assert!(
                self.connections_per_cluster_ip
                    .get(cluster_id)
                    .and_then(|by_ip| by_ip.get(ip))
                    .is_some_and(|c| *c > 0),
                "a tracked (token, cluster, ip) slot must have a positive forward count"
            );
            return false;
        }
        self.connections_per_cluster_ip
            .get(cluster_id)
            .and_then(|by_ip| by_ip.get(ip))
            .is_some_and(|c| (*c as u64) >= limit)
    }

    /// Account `token`'s active connection against `(cluster, ip)`.
    /// Idempotent within a token: a second call for the same
    /// `(cluster, ip)` is a no-op so H2 retries / multi-stream opens
    /// to the same cluster do not double-count.
    ///
    /// Copies no cluster id: `entry(cluster_id.clone())` only bumps the
    /// [`ClusterId`] count. A first `(token, cluster)` observation
    /// allocates the new slot's IP set; later IPs under it reuse the
    /// set, and a repeat call allocates nothing.
    ///
    /// ── A FAILED backend dial keeps the slot, and that is deliberate ──
    ///
    /// `Router::plan_connect` (`crates/proto/src/protocol/mux/router.rs`) claims
    /// here, after the `Self::cluster_ip_at_limit` gate but BEFORE
    /// backend selection and the dial. Six fallible exits follow the
    /// claim and none of them releases. Since sozu-proxy/sozu#1519 they
    /// sit in two functions rather than one: `Router::attach`
    /// keeps the two refusals of an open connection, and `Mux::dial_backend` with the
    /// `Mux::attach_dialed` it calls (`crates/proto/src/protocol/mux/mod.rs`) own the
    /// four on the fresh-dial
    /// path — backend selection, buffer-pool exhaustion, the new
    /// connection refusing the stream, and the `L7Proxy::register_socket`
    /// rollback, which restores its gauges and slab entry but not the
    /// slot. The split moved no ordering: the claim still precedes all
    /// six. `Self::untrack_all_cluster_ip` is the only release, and
    /// session teardown calls it — the
    /// `L7Proxy::remove_session` impls on `HttpProxy` / `HttpsProxy` for
    /// the mux, `TcpSession::close` for raw TCP — as does a soft stop, for the
    /// connections that it leaves idle (`Worker::shut_down_sessions`).
    /// An unpaired claim reads like an oversight; it is not one, and
    /// sozu-proxy/sozu#1521 is where the reasoning was measured rather
    /// than assumed. Do not pair a release with those exits as part of a
    /// refactor — it would LOOSEN a connection limit under exactly the
    /// conditions a client can induce.
    ///
    /// What makes the unpaired claim cheap on H1 is that a failed dial
    /// ENDS the frontend connection, so the slot returns with it:
    ///
    /// - `Mux::ready_inner` joins the plan and the dial into a single
    ///   `Result` with `and_then`, so every post-claim exit from either
    ///   function reaches the same `BackendConnectionError` arm of its
    ///   pending-link loop, which answers the stream from the template
    ///   registry instead of retrying. No arm there returns
    ///   `SessionResult::Close` of its own.
    /// - Every built-in template in
    ///   `crates/proto/src/protocol/kawa_h1/answers.rs` carries
    ///   `Connection: close`, so `set_default_answer_with_retry_after`
    ///   (`crates/proto/src/protocol/mux/answers.rs`) clears
    ///   `HttpContext::keep_alive_frontend`. On H1 that one bit is what
    ///   closes the connection; H2 does not read it.
    /// - H1: once the answer flushes, the response-complete branch of
    ///   `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`) takes
    ///   `H1Shell::defer_close_for_tls_flush` instead of the
    ///   keep-alive reset, so the session closes after that one flush.
    /// - H2: the answer ends its own stream only (RFC 9113 §8.2.2:
    ///   `Connection` is not an H2 field, sozu-proxy/sozu#1740). The
    ///   connection stays open, so the slot is held until the client
    ///   closes it or it times out.
    /// - TCP never reaches an answer at all: any error out of
    ///   `TcpSession::connect_to_backend` (`crates/proto/src/tcp.rs`) becomes
    ///   `SessionResult::Close` in the same event-loop pass.
    /// - A registered, `Normal` backend that is down may not fail on the
    ///   dial at all. The dial — `Mux::dial_backend`
    ///   (`crates/proto/src/protocol/mux/mod.rs`) for HTTP, `Backend::try_connect`
    ///   (`crates/proto/src/backends.rs`) for TCP — is non-blocking: a refusal the
    ///   kernel reports synchronously surfaces as
    ///   `BackendError::ConnectionFailures`, which the mux re-queues for
    ///   another backend, while an `EINPROGRESS` connect returns `Ok` and
    ///   its refusal (or its `connect_timeout`) arrives later as a backend
    ///   failure, so the stream retries through `EndStreamAction::Reconnect`.
    ///   The re-track is the no-op above, so one slot — not one per
    ///   attempt — is held for at most `max_connection_attempts` attempts
    ///   (sozu-proxy/sozu#1800).
    ///
    /// The window IS the connection's whole lifetime in two cases: any
    /// H2 connection, and an H1 connection answered by an operator
    /// template that keeps it open (the opt-out
    /// `doc/rate-limit-design.md` records for the 429 template). Either
    /// holds its one slot per (connection, cluster) until the client goes
    /// away, as a connection whose dial succeeded does.
    pub fn track_cluster_ip(&mut self, token: Token, cluster_id: ClusterId, ip: IpAddr) {
        // Snapshot the forward count for this (cluster, ip) before the insert
        // so we can pair-assert the delta. Ungated `let`: read only inside the
        // debug_assert! below → optimised out in release (no E0425).
        let count_before = self
            .connections_per_cluster_ip
            .get(&cluster_id)
            .and_then(|by_ip| by_ip.get(&ip))
            .copied()
            .unwrap_or(0);
        let inserted = self
            .cluster_ip_tracks
            .entry(token)
            .or_default()
            .entry(cluster_id.clone())
            .or_default()
            .insert(ip);
        if inserted {
            *self
                .connections_per_cluster_ip
                .entry(cluster_id.clone())
                .or_default()
                .entry(ip)
                .or_insert(0) += 1;
        }
        // Postconditions: the reverse index now records this (token, cluster,
        // ip), and the forward count advanced by exactly `inserted as usize`
        // (idempotent: a repeat call for the same triple is a no-op on both).
        debug_assert!(
            self.cluster_ip_tracks
                .get(&token)
                .and_then(|by_cluster| by_cluster.get(&cluster_id))
                .is_some_and(|ips| ips.contains(&ip)),
            "track must leave the (token, cluster, ip) recorded in the reverse index"
        );
        debug_assert_eq!(
            self.connections_per_cluster_ip
                .get(&cluster_id)
                .and_then(|by_ip| by_ip.get(&ip))
                .copied()
                .unwrap_or(0),
            count_before + inserted as usize,
            "forward count must advance by exactly 1 on first track, 0 on a repeat"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Account `token`'s active connection against
    /// `(cluster, subnet_of(ip))`. Mirror of `track_cluster_ip` on the
    /// subnet counter, with one deliberate difference: it is a NO-OP
    /// while the resolved subnet limit is `0`.
    ///
    /// That conditional is what keeps the default genuinely free. The
    /// per-IP index is populated unconditionally, so an operator who
    /// never enables the subnet cap would otherwise pay a second hash,
    /// a second allocation and a second per-session entry forever for a
    /// feature they do not use. The cost is that enabling the cap at
    /// runtime does not retroactively count sessions already in flight;
    /// the counter converges as those sessions close. The per-IP path has
    /// no such gap.
    pub fn track_cluster_subnet(
        &mut self,
        token: Token,
        cluster_id: ClusterId,
        ip: IpAddr,
        override_value: Option<u64>,
    ) {
        if self.effective_max_connections_per_subnet(override_value) == 0 {
            // No assertion that nothing is recorded for this token: that
            // is NOT an invariant. A cluster override can drop to
            // `Some(0)` after a session was tracked under a positive
            // limit, and so can the global limit: no order clears a counter.
            // The stale slot is harmless (a `0` limit never refuses) and is
            // released normally on session close.
            return;
        }
        let subnet = self.subnet_key(&ip);
        // Snapshot before the insert so the delta can be pair-asserted.
        // Ungated `let`: read only inside the debug_assert! below, so it
        // is optimised out in release (no E0425).
        let count_before = self
            .connections_per_cluster_subnet
            .get(&cluster_id)
            .and_then(|by_subnet| by_subnet.get(&subnet))
            .copied()
            .unwrap_or(0);
        let inserted = self
            .cluster_subnet_tracks
            .entry(token)
            .or_default()
            .entry(cluster_id.clone())
            .or_default()
            .insert(subnet);
        if inserted {
            *self
                .connections_per_cluster_subnet
                .entry(cluster_id.clone())
                .or_default()
                .entry(subnet)
                .or_insert(0) += 1;
        }
        debug_assert!(
            self.cluster_subnet_tracks
                .get(&token)
                .and_then(|by_cluster| by_cluster.get(&cluster_id))
                .is_some_and(|subnets| subnets.contains(&subnet)),
            "track must leave the (token, cluster, subnet) recorded in the reverse index"
        );
        debug_assert_eq!(
            self.connections_per_cluster_subnet
                .get(&cluster_id)
                .and_then(|by_subnet| by_subnet.get(&subnet))
                .copied()
                .unwrap_or(0),
            count_before + inserted as usize,
            "forward count must advance by exactly 1 on first track, 0 on a repeat"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Account `token`'s active connection against BOTH counters. The
    /// companion of `cluster_connection_at_limit`: the two enforcement
    /// points take the gate and the slot through one call each, so the
    /// per-IP and per-subnet bookkeeping can never fall out of step
    /// between the mux and raw TCP.
    pub fn track_cluster_connection(
        &mut self,
        token: Token,
        cluster_id: ClusterId,
        ip: IpAddr,
        subnet_override: Option<u64>,
    ) {
        self.track_cluster_ip(token, cluster_id.clone(), ip);
        self.track_cluster_subnet(token, cluster_id, ip, subnet_override);
    }

    /// Drain every slot held by `token` — per-IP AND per-subnet — and
    /// apply the matching decrements. Called on session teardown, and by a
    /// soft stop for a connection that it leaves idle: its next request takes
    /// a slot again. There is no per-stream untrack because the limit is
    /// per-connection, not per-stream. Removes empty inner maps so the
    /// outer `connections_per_cluster_ip` does not retain
    /// `(cluster_id, empty_map)` orphans across cluster lifetimes.
    ///
    /// The name is historical: this is the SINGLE release point every
    /// protocol already calls on close (`HttpSession`, `HttpsSession`,
    /// `TcpSession`), so the subnet counter is drained from here rather
    /// than from a second call each of those three sites would have to
    /// remember. A missed release leaks a slot until worker restart,
    /// which is exactly the failure a second entry point would invite.
    pub fn untrack_all_cluster_ip(&mut self, token: Token) {
        self.untrack_all_cluster_subnet(token);
        let Some(by_cluster) = self.cluster_ip_tracks.remove(&token) else {
            return;
        };
        // The reverse index for this token was just drained by `remove`; no
        // other code path re-inserts it within this call.
        debug_assert!(
            !self.cluster_ip_tracks.contains_key(&token),
            "untrack_all must evict the token from the reverse index"
        );
        for (cluster_id, ips) in by_cluster {
            let Entry::Occupied(mut outer) = self.connections_per_cluster_ip.entry(cluster_id)
            else {
                continue;
            };
            for ip in ips {
                if let Entry::Occupied(mut inner) = outer.get_mut().entry(ip) {
                    let count = inner.get_mut();
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        inner.remove();
                    }
                }
            }
            if outer.get().is_empty() {
                outer.remove();
            }
        }
        // No orphan bookkeeping survives: the forward map must not retain a
        // cluster with an empty inner ip-map, nor an ip whose count is zero.
        debug_assert!(
            self.connections_per_cluster_ip
                .values()
                .all(|by_ip| !by_ip.is_empty() && by_ip.values().all(|&c| c > 0)),
            "untrack_all must not leave empty inner maps or zero-count ips behind"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Drain every `(cluster, subnet)` slot held by `token`. Mirror of
    /// the per-IP drain in `untrack_all_cluster_ip`, which is its only
    /// caller. A no-op when the subnet limiter was never enabled, since
    /// nothing was tracked in the first place.
    fn untrack_all_cluster_subnet(&mut self, token: Token) {
        let Some(by_cluster) = self.cluster_subnet_tracks.remove(&token) else {
            return;
        };
        debug_assert!(
            !self.cluster_subnet_tracks.contains_key(&token),
            "untrack_all must evict the token from the subnet reverse index"
        );
        for (cluster_id, subnets) in by_cluster {
            let Entry::Occupied(mut outer) = self.connections_per_cluster_subnet.entry(cluster_id)
            else {
                continue;
            };
            for subnet in subnets {
                if let Entry::Occupied(mut inner) = outer.get_mut().entry(subnet) {
                    let count = inner.get_mut();
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        inner.remove();
                    }
                }
            }
            if outer.get().is_empty() {
                outer.remove();
            }
        }
        debug_assert!(
            self.connections_per_cluster_subnet
                .values()
                .all(|by_subnet| !by_subnet.is_empty() && by_subnet.values().all(|&c| c > 0)),
            "untrack_all must not leave empty inner maps or zero-count subnets behind"
        );
    }

    /// Whether both halves of the subnet accounting are empty.
    ///
    /// Exists so a test can assert that a DISABLED subnet limiter leaves
    /// no bookkeeping behind at all — "inert" and "free" are different
    /// claims, and only the second one is checkable from outside.
    pub fn subnet_tracking_is_empty(&self) -> bool {
        self.cluster_subnet_tracks.is_empty() && self.connections_per_cluster_subnet.is_empty()
    }

    /// The slab is at capacity once its session slots, those of listeners, of UDP
    /// flows and of backend connections at rest left out, reach the accept gate
    /// ([`Self::accept_slab_threshold`]).
    pub fn at_capacity(&self) -> bool {
        self.session_slots() >= self.accept_slab_threshold()
    }

    /// The slab slots charged to the accept gate: every slot but those of the
    /// listeners, of the UDP flows and of the backend connections at rest, so the
    /// sessions and the channel, timer and metrics slots the gate's `10` leaves
    /// room for.
    pub fn session_slots(&self) -> usize {
        // Each of these slots is a slab entry, so the subtraction cannot
        // underflow; saturate anyway rather than wrap to a full gate.
        let not_charged = self.listener_slots + self.flow_slots + self.idle_slots;
        debug_assert!(
            not_charged <= self.slab.len(),
            "{} listener slots, {} flow slots and {} idle slots cannot exceed the {} slab entries",
            self.listener_slots,
            self.flow_slots,
            self.idle_slots,
            self.slab.len()
        );
        self.slab.len().saturating_sub(not_charged)
    }

    /// The slab slots held by listeners, reported as `slab.listener_entries`.
    pub fn listener_slots(&self) -> usize {
        self.listener_slots
    }

    /// The slab slots held by UDP flows.
    pub fn flow_slots(&self) -> usize {
        self.flow_slots
    }

    /// The slab slots held by backend connections at rest.
    pub fn idle_slots(&self) -> usize {
        self.idle_slots
    }

    /// The slab entries that end with a session or with a listener: all of them but those
    /// of the backend connections at rest. A soft stop waits for the sessions among them.
    pub fn slots_besides_idle(&self) -> usize {
        debug_assert!(
            self.idle_slots <= self.slab.len(),
            "each idle slot is a slab entry"
        );
        self.slab.len().saturating_sub(self.idle_slots)
    }

    /// How many backend connections at rest have to close, so that every slab entry and the
    /// `waiting` connections, accepted ones that have none yet, are `2 * max_connections`
    /// at most. When the others need all of it, no connection is left at rest.
    ///
    /// Each of them holds a descriptor, whatever it is for: a session, a listener, a UDP
    /// flow. A worker may open that many at least, the main process does not start with
    /// less (`update_process_limits`, `crates/bin/src/command/mod.rs`). So connections at
    /// rest take none that a client needs. The few descriptors that have no slab entry, as
    /// the log files, are left to [`Network::make_room_with`].
    ///
    /// [`Network::make_room_with`]: crate::transport::Network::make_room_with
    pub fn idle_slots_in_excess(&self, waiting: usize) -> usize {
        let wanted = self.slab.len() + waiting;
        let excess = wanted
            .saturating_sub(2 * self.max_connections)
            .min(self.idle_slots);
        debug_assert!(excess <= self.idle_slots, "only those at rest can close");
        debug_assert!(
            excess == self.idle_slots
                || self.session_slots() + waiting + self.idle_slots - excess
                    <= self.accept_slab_threshold(),
            "what is left at rest keeps no client away from the accept gate"
        );
        excess
    }

    /// The slab capacity sized for connections, listener slots left out:
    /// the denominator of `slab.usage_percent`.
    pub fn session_capacity(&self) -> usize {
        self.session_capacity
    }

    /// The number of session slots at which `at_capacity` flips to true and
    /// the accept queue is flushed. The run loop's
    /// `slab.accept_threshold_percent` gauge charts [`Self::session_slots`]
    /// against it, distinct from `slab.usage_percent`.
    ///
    /// The constant `10 + 2 * max_connections` is the historical pre-knob
    /// budget; the capacity sized for connections is
    /// `10 + slab_entries_per_connection * max_connections` (see
    /// `crates/command/src/config.rs`) and can be larger, so `slab.usage_percent`
    /// (against [`Self::session_capacity`]) and
    /// `slab.accept_threshold_percent` (against this gate) are emitted as
    /// independent gauges. The slots of listeners and of UDP flows are charged
    /// to neither.
    pub fn accept_slab_threshold(&self) -> usize {
        let threshold = 10 + 2 * self.max_connections;
        // The gate must leave headroom above the connection cap so the system
        // slots (Channel, Metrics, Timer) are never starved by frontend
        // connections alone. The slots of listeners and of UDP flows are outside
        // the gate.
        debug_assert!(
            threshold > self.max_connections,
            "accept gate must sit strictly above max_connections to reserve system slots"
        );
        threshold
    }

    /// Give a listener its slab slot, for its whole `AddListener` ->
    /// `RemoveListener` lifetime (`Worker::reserve_listen_token`).
    ///
    /// `add` registers the listener with its proxy under the slab's next
    /// vacant key; the slot is taken only when `add` succeeds, so a refused
    /// listener leaves the slab as it found it. The four
    /// `Server::notify_add_*_listener` share this path, so a listener slot is
    /// taken, counted and sized the same way on every protocol. It is not
    /// refused on connection load: a listener slot is not charged to the
    /// accept gate, so a worker at its connection cap still takes a listener.
    pub fn add_listener_slot<E>(
        &mut self,
        protocol: Protocol,
        add: impl FnOnce(Token) -> Result<Token, E>,
    ) -> Result<Token, E> {
        let token = Token(self.slab.vacant_key());
        debug_assert!(
            !self.slab.contains(token.0),
            "the next vacant slab key must be free before insertion"
        );
        let added = add(token)?;
        debug_assert_eq!(
            added, token,
            "the proxy must register the listener under the token it was given"
        );
        let inserted = self.insert_listener_slot(protocol);
        debug_assert_eq!(
            inserted, token,
            "the listener must occupy the vacant key its proxy registered it under"
        );
        Ok(token)
    }

    /// Insert a listener slot and count it, keeping room for it on top of the
    /// capacity sized for connections. [`Self::add_listener_slot`] is the path
    /// a worker takes; this is the half that a caller registering its
    /// listener only afterwards (the `start_*_worker` helpers) calls directly.
    pub fn insert_listener_slot(&mut self, protocol: Protocol) -> Token {
        debug_assert!(
            matches!(
                protocol,
                Protocol::HTTPListen
                    | Protocol::HTTPSListen
                    | Protocol::TCPListen
                    | Protocol::UDPListen
            ),
            "only a listener takes a listener slot, not {protocol:?}"
        );
        let len_before = self.slab.len();
        let listener_slots_before = self.listener_slots;
        // Listener slots must not eat the room sized for connections, or the
        // slab would reallocate under connection load. Grow their own headroom
        // geometrically, and use `reserve_exact` so the first listener does
        // not double the whole session-sized allocation. Capacity above the
        // previous listener headroom was acquired under session load (or from
        // allocator rounding), so preserve that physical high-water mark too.
        let next_listener_slots = self.listener_slots.saturating_add(1);
        let next_listener_capacity = next_listener_slots
            .checked_next_power_of_two()
            .unwrap_or(usize::MAX)
            .max(self.listener_capacity);
        let physical_session_capacity = self
            .slab
            .capacity()
            .saturating_sub(self.listener_capacity)
            .max(self.session_capacity);
        let wanted = physical_session_capacity.saturating_add(next_listener_capacity);
        self.slab
            .reserve_exact(wanted.saturating_sub(self.slab.len()));

        let key = self
            .slab
            .insert(Rc::new(RefCell::new(ListenSession { protocol })));
        self.listener_slots += 1;
        self.listener_capacity = next_listener_capacity;

        debug_assert_eq!(
            self.slab.len(),
            len_before + 1,
            "adding a listener must occupy exactly one slab slot"
        );
        debug_assert_eq!(
            self.listener_slots,
            listener_slots_before + 1,
            "adding a listener must count exactly one listener slot"
        );
        debug_assert!(
            self.slab.capacity() >= self.session_capacity + self.listener_slots,
            "listener slots must be reserved on top of the capacity sized for connections"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        Token(key)
    }

    /// Release the slab slot of a removed listener (`RemoveListener` in
    /// `Worker::notify_proxys`, the sole release point). Returns whether the
    /// slot was there to release. The count saturates at zero: a test fixture
    /// that inserts its listener slot directly into the slab, bypassing
    /// [`Self::insert_listener_slot`], never had it counted.
    pub fn remove_listener_slot(&mut self, token: Token) -> bool {
        let listener_slots_before = self.listener_slots;
        let removed = self.slab.try_remove(token.0).is_some();
        if removed {
            self.listener_slots = self.listener_slots.saturating_sub(1);
        }
        // Pair: a release uncounts at most one slot, and none when nothing was
        // there to free.
        debug_assert!(
            listener_slots_before - self.listener_slots <= usize::from(removed),
            "releasing a listener slot must uncount at most the slot it freed"
        );
        debug_assert!(
            !self.slab.contains(token.0),
            "a released listener slot must be absent from the slab"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        removed
    }

    /// Give a UDP flow a slab slot for its upstream socket, under the session of
    /// `listener`, which reads that socket. Returns `None` when `listener` has no
    /// session any more.
    ///
    /// It is not refused on connection load, no more than a listener slot
    /// ([`Self::add_listener_slot`]): `max_flows` is what bounds the flows.
    pub fn insert_flow_slot(&mut self, listener: Token) -> Option<Token> {
        let session_slots_before = self.session_slots();
        let session = Rc::clone(self.slab.get(listener.0)?);
        let token = Token(self.slab.insert(session));
        self.flow_slots += 1;
        debug_assert_ne!(
            token, listener,
            "the socket of a flow has another token than its listener"
        );
        debug_assert_eq!(
            self.session_slots(),
            session_slots_before,
            "a flow must not be charged to the accept gate"
        );
        Some(token)
    }

    /// Release the slab slot of a UDP flow whose upstream socket closed. Returns
    /// whether the slot was there to release. The count saturates at zero, for
    /// the same reason as in [`Self::remove_listener_slot`].
    pub fn remove_flow_slot(&mut self, token: Token) -> bool {
        let removed = self.slab.try_remove(token.0).is_some();
        if removed {
            self.flow_slots = self.flow_slots.saturating_sub(1);
        }
        debug_assert!(
            !self.slab.contains(token.0),
            "a released flow slot must be absent from the slab"
        );
        removed
    }

    /// Give the slab slot of a backend connection, which comes to rest, to `pool`. Returns
    /// whether the connection had one.
    pub fn rest_backend_slot(&mut self, token: Token, pool: SharedSession) -> bool {
        let charged = self.session_slots();
        let is_there = self.slab.set_owner(token.0, pool);
        self.idle_slots += usize::from(is_there);
        debug_assert_eq!(
            self.session_slots() + usize::from(is_there),
            charged,
            "a connection at rest is not charged to the accept gate"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        is_there
    }

    /// Give the slab slot of a backend connection at rest to `session`, which uses it from
    /// now on. Returns whether the connection had one.
    pub fn resume_backend_slot(&mut self, token: Token, session: SharedSession) -> bool {
        let charged = self.session_slots();
        let is_there = self.slab.set_owner(token.0, session);
        debug_assert!(
            !is_there || self.idle_slots > 0,
            "only a connection at rest can be resumed"
        );
        self.idle_slots = self.idle_slots.saturating_sub(usize::from(is_there));
        debug_assert_eq!(
            self.session_slots(),
            charged + usize::from(is_there),
            "a connection in use is charged to the accept gate"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        is_there
    }

    /// Release the slab slot of a backend connection at rest, which closes. Returns whether
    /// the slot was there to release.
    pub fn remove_idle_slot(&mut self, token: Token) -> bool {
        let charged = self.session_slots();
        let removed = self.slab.try_remove(token.0).is_some();
        debug_assert!(
            !removed || self.idle_slots > 0,
            "the slot of a connection at rest was counted"
        );
        self.idle_slots = self.idle_slots.saturating_sub(usize::from(removed));
        debug_assert_eq!(
            self.session_slots(),
            charged,
            "nobody else gains or loses a slot"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        removed
    }

    /// Check the number of connections against max_connections, and the slab capacity.
    /// Returns false if limits are reached.
    pub fn check_limits(&mut self) -> bool {
        // Live-count invariant: the accounted connection count never exceeds
        // the configured cap (incr() enforces this, decr() never underflows).
        debug_assert!(
            self.nb_connections <= self.max_connections,
            "nb_connections must never exceed max_connections"
        );
        if self.nb_connections >= self.max_connections {
            error!("max number of session connection reached, flushing the accept queue");
            gauge!(names::accept_queue::BACKPRESSURE, 1);
            self.can_accept = false;
            // A negative result must have closed the accept gate.
            debug_assert!(
                !self.can_accept,
                "refusing at the cap must clear can_accept"
            );
            return false;
        }

        if self.at_capacity() {
            error!("not enough memory to accept another session, flushing the accept queue");
            error!(
                "nb_connections: {}, max_connections: {}, session slots: {} of {} (not charged: {} of listeners, {} of UDP flows, {} of idle backend connections)",
                self.nb_connections,
                self.max_connections,
                self.session_slots(),
                self.accept_slab_threshold(),
                self.listener_slots,
                self.flow_slots,
                self.idle_slots
            );
            gauge!(names::accept_queue::BACKPRESSURE, 1);
            self.can_accept = false;

            debug_assert!(
                !self.can_accept,
                "refusing at slab capacity must clear can_accept"
            );
            return false;
        }

        // A positive result means there is room under both gates.
        debug_assert!(
            self.nb_connections < self.max_connections && !self.at_capacity(),
            "check_limits returned room while a gate was actually saturated"
        );
        true
    }

    /// Refuse a connection because the buffer pool cannot back one more
    /// session: `available` buffers are left and a session needs
    /// [`BUFFERS_PER_SESSION`]. Closes the accept gate exactly as
    /// [`Self::check_limits`] does at the connection cap, so the listeners
    /// stop draining their backlog into the accept queue, and the gate is
    /// reopened the same ways: by [`Self::decr`] when a session closes and
    /// hands its buffers back, or by [`Self::reopen_stranded_accept_gate`]
    /// once no counted session is left. Buffers also come back from sessions
    /// that stay, which neither sees:
    /// [`Self::reopen_accept_gate_with_room`] reopens the gate then.
    ///
    /// The pool is a cap of its own, usually the lower one: it backs
    /// `max_buffers / BUFFERS_PER_SESSION` sessions, 500 at the default 1000
    /// against a `max_connections` of 10000. Before sozu-proxy/sozu#1960 only
    /// the TCP proxy closed the gate on it, and an HTTP worker whose pool ran
    /// dry kept accepting with nothing ever refused, counted or evicted.
    pub fn refuse_for_buffer_pool(&mut self, available: usize) {
        error!(
            "buffer pool exhausted: {} buffers free, a session needs {} (nb_connections: {}, \
             max_connections: {}), flushing the accept queue",
            available, BUFFERS_PER_SESSION, self.nb_connections, self.max_connections
        );
        gauge!(names::accept_queue::BACKPRESSURE, 1);
        self.can_accept = false;
        debug_assert!(
            !self.can_accept,
            "refusing for the buffer pool must clear can_accept"
        );
    }

    /// Reopen the accept gate after evicting silent sessions made room: as
    /// long as sessions whose client has sent nothing can be evicted, the
    /// worker can take new connections, so its listeners must keep being
    /// drained. Without it a gate closed at the connection cap would stay
    /// closed until [`Self::decr`] crossed 90 % of the cap, through sessions
    /// closing on their own, and a legitimate client would wait in the
    /// kernel backlog for the silent ones to time out.
    ///
    /// Called only once [`Self::check_limits`] has admitted after the
    /// eviction; the caller has checked the buffer pool too, which this
    /// manager does not see.
    pub fn reopen_accept_gate_after_eviction(&mut self) {
        debug_assert!(
            self.nb_connections < self.max_connections && !self.at_capacity(),
            "reopening the gate after an eviction that left a gate saturated"
        );
        if !self.can_accept {
            debug!(
                "evicting silent sessions made room (nb_connections: {}, max_connections: {}), \
                 accepting again",
                self.nb_connections, self.max_connections
            );
            self.open_accept_gate();
        }
        debug_assert!(
            self.can_accept,
            "the gate must be open once eviction made room"
        );
    }

    /// Reopen a closed gate because sessions may be closed to serve the
    /// connections that wait behind it (`Admission::look_behind_the_gate`).
    /// The worker may well be full: the next connection it accepts makes its
    /// own room.
    pub(super) fn reopen_accept_gate_to_evict(&mut self) {
        debug!(
            "connections wait and sessions may be closed for them (nb_connections: {}, \
             max_connections: {}), accepting again",
            self.nb_connections, self.max_connections
        );
        self.open_accept_gate();
        debug_assert!(self.can_accept, "reopening must leave the gate open");
    }

    pub fn to_session(token: Token) -> SessionToken {
        SessionToken(token.0)
    }

    pub fn incr(&mut self) {
        let before = self.nb_connections;
        self.nb_connections += 1;
        assert!(self.nb_connections <= self.max_connections);
        // The counter advances by exactly one per accepted session.
        debug_assert_eq!(
            self.nb_connections,
            before + 1,
            "incr must raise nb_connections by exactly one"
        );
        // `client.connections_max` and `client.connections_percent` are
        // emitted from the run loop alongside `process.uptime_seconds` /
        // `server.live` so all proxy gauges advance in lock-step. Keeping
        // `client.connections` per-event preserves the high-resolution
        // signal scrapers expect.
        gauge!(names::client::CONNECTIONS, self.nb_connections);
    }

    /// The number of live sessions under which a closed accept gate reopens:
    /// 90 % of `max_connections`, and never less than one.
    ///
    /// The integer division alone gives `0` for a cap of one, and a count can
    /// not be below `0`: the gate that `check_limits` closed with the one
    /// session alive would stay closed after that session closed, with nothing
    /// left that could ever reopen it. With the floor, an empty worker always
    /// reopens its gate.
    fn accept_reopen_threshold(&self) -> usize {
        let threshold = (self.max_connections * 90 / 100).max(1);
        // Pair: never zero, or an empty worker would not be under it, and never
        // above the cap, or a worker at the cap would be.
        debug_assert!(
            threshold >= 1,
            "an empty worker must be under the reopening threshold"
        );
        debug_assert!(
            threshold <= self.max_connections.max(1),
            "the reopening threshold {} must not exceed max_connections {}",
            threshold,
            self.max_connections
        );
        threshold
    }

    /// Reopens the accept gate and clears the backpressure gauge. Where a gate
    /// that `check_limits` (or the TCP proxy) closed is reopened: `decr` and
    /// `reopen_stranded_accept_gate` both come through here.
    fn open_accept_gate(&mut self) {
        debug_assert!(
            !self.can_accept,
            "only a closed gate is reopened, or the backpressure gauge is cleared twice"
        );
        gauge!(names::accept_queue::BACKPRESSURE, 0);
        self.can_accept = true;
    }

    /// Reopens a gate that no session close can reopen any more.
    ///
    /// [`Self::decr`] reopens the gate when a counted session closes, so a gate
    /// closed while no counted session is alive is never reopened by anything
    /// else. That is the state when the slab test of [`Self::check_limits`]
    /// closes the gate on entries that are not counted sessions, and when the
    /// buffer pool runs dry with no session left to hand buffers back. The run loop
    /// calls this every turn, before it re-drives the listeners that were
    /// parked behind the gate.
    ///
    /// It reopens only when `check_limits` would admit a connection (room under
    /// the cap and under the slab gate): with a counted session alive its
    /// `decr` is still to come, and reopening on the strength of the count
    /// alone would defeat the backpressure a dry buffer pool applies while
    /// sessions hold the buffers.
    pub fn reopen_stranded_accept_gate(&mut self) {
        if !self.can_accept
            && self.nb_connections == 0
            && self.max_connections > 0
            && !self.at_capacity()
        {
            debug!(
                "no counted session left and room under both gates, starting to accept again \
                 (session slots: {}, accept gate at {})",
                self.session_slots(),
                self.accept_slab_threshold()
            );
            // The gate reopens only where `check_limits` would admit.
            debug_assert!(
                self.nb_connections < self.max_connections && !self.at_capacity(),
                "reopened a gate that check_limits would close again at once"
            );
            self.open_accept_gate();
            debug_assert!(self.can_accept, "reopening must leave the gate open");
        }
    }

    /// Reopens a closed gate once there is room again under every admission
    /// gate, while counted sessions are still alive.
    ///
    /// [`Self::decr`] reopens the gate when a counted session closes, and
    /// [`Self::reopen_stranded_accept_gate`] when none is left. Neither sees
    /// room that comes back while the sessions stay: an HTTP/2 connection
    /// holds two pool buffers per stream slot and hands them back once its
    /// streams have ended (`Context::release_idle_slots`,
    /// `crates/proto/src/protocol/mux/mod.rs`), without closing. A few such
    /// connections can take the whole pool, close the gate through
    /// [`Self::refuse_for_buffer_pool`] and then give the buffers back: with
    /// nothing to reopen the gate, the worker would have room for hundreds of
    /// sessions and accept nobody until one of those connections closed.
    ///
    /// The caller has checked the buffer pool, which this manager does not
    /// see, and calls this only when the pool can back a session. The count is
    /// held to the threshold [`Self::decr`] reopens under, so a gate closed at
    /// the connection cap keeps its hysteresis.
    pub fn reopen_accept_gate_with_room(&mut self) {
        if !self.can_accept
            && self.max_connections > 0
            && self.nb_connections < self.accept_reopen_threshold()
            && !self.at_capacity()
        {
            debug!(
                "room is back under every admission gate (nb_connections: {}, max_connections: {}), \
                 starting to accept again",
                self.nb_connections, self.max_connections
            );
            // The gate reopens only where `check_limits` would admit.
            debug_assert!(
                self.nb_connections < self.max_connections,
                "reopened a gate that check_limits would close again at once"
            );
            self.open_accept_gate();
            debug_assert!(self.can_accept, "reopening must leave the gate open");
        }
    }

    /// Decrements the number of sessions, start accepting new connections
    /// if the capacity limit of 90% has not been reached.
    pub fn decr(&mut self) {
        assert!(self.nb_connections != 0);
        let before = self.nb_connections;
        self.nb_connections -= 1;
        // Mirror of incr: exactly one connection is released, no underflow.
        debug_assert_eq!(
            self.nb_connections,
            before - 1,
            "decr must lower nb_connections by exactly one"
        );
        gauge!(names::client::CONNECTIONS, self.nb_connections);

        // do not be ready to accept right away, wait until we get back to 10% capacity
        if !self.can_accept && self.nb_connections < self.accept_reopen_threshold() {
            debug!(
                "nb_connections = {}, max_connections = {}, starting to accept again",
                self.nb_connections, self.max_connections
            );
            self.open_accept_gate();
        }
    }

    /// Full cross-field invariant sweep for the session manager. Called as a
    /// `debug_assert!`-guarded postcondition from the mutating cluster-IP
    /// tracking methods. Asserts logic-bug conditions only — every clause
    /// holds on any well-formed manager regardless of traffic.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        // 1. Live connection count never exceeds the configured cap.
        debug_assert!(
            self.nb_connections <= self.max_connections,
            "nb_connections {} exceeds max_connections {}",
            self.nb_connections,
            self.max_connections
        );
        // 2. The forward count map never retains an empty inner ip-map or a
        //    zero count (both are reaped on the last untrack).
        debug_assert!(
            self.connections_per_cluster_ip
                .values()
                .all(|by_ip| !by_ip.is_empty() && by_ip.values().all(|&c| c > 0)),
            "connections_per_cluster_ip holds an empty inner map or a zero count"
        );
        // 3. Reverse-index → forward-count coherence: every (token, cluster,
        //    ip) recorded in the reverse index must have a positive forward
        //    count. The forward count is the sum of contributing tokens, so a
        //    tracked slot can never point at a missing/zero count.
        debug_assert!(
            self.cluster_ip_tracks.values().all(|by_cluster| {
                by_cluster.iter().all(|(cluster_id, ips)| {
                    ips.iter().all(|ip| {
                        self.connections_per_cluster_ip
                            .get(cluster_id)
                            .and_then(|by_ip| by_ip.get(ip))
                            .is_some_and(|&c| c > 0)
                    })
                })
            }),
            "a tracked (token, cluster, ip) slot has no positive forward count"
        );
        // 4. The reverse index never retains an empty inner structure.
        debug_assert!(
            self.cluster_ip_tracks.values().all(|by_cluster| {
                !by_cluster.is_empty() && by_cluster.values().all(|ips| !ips.is_empty())
            }),
            "cluster_ip_tracks retains an empty per-token or per-cluster entry"
        );
        // 5-7. The same three structural clauses, on the subnet mirror.
        debug_assert!(
            self.connections_per_cluster_subnet
                .values()
                .all(|by_subnet| !by_subnet.is_empty() && by_subnet.values().all(|&c| c > 0)),
            "connections_per_cluster_subnet holds an empty inner map or a zero count"
        );
        debug_assert!(
            self.cluster_subnet_tracks.values().all(|by_cluster| {
                by_cluster.iter().all(|(cluster_id, subnets)| {
                    subnets.iter().all(|subnet| {
                        self.connections_per_cluster_subnet
                            .get(cluster_id)
                            .and_then(|by_subnet| by_subnet.get(subnet))
                            .is_some_and(|&c| c > 0)
                    })
                })
            }),
            "a tracked (token, cluster, subnet) slot has no positive forward count"
        );
        debug_assert!(
            self.cluster_subnet_tracks.values().all(|by_cluster| {
                !by_cluster.is_empty() && by_cluster.values().all(|subnets| !subnets.is_empty())
            }),
            "cluster_subnet_tracks retains an empty per-token or per-cluster entry"
        );
        // 8. Every counted listener slot, flow slot and idle slot is a slab entry, so
        //    the session slots the accept gate is charged with are never negative.
        debug_assert!(
            self.listener_slots + self.flow_slots + self.idle_slots <= self.slab.len(),
            "{} listener slots, {} flow slots and {} idle slots exceed the {} slab entries",
            self.listener_slots,
            self.flow_slots,
            self.idle_slots,
            self.slab.len()
        );
    }
}

/// The room left for one more session, and which ones to close to make some.
impl SessionManager {
    /// Room for one more session under every admission gate: the connection
    /// cap and the slab, which [`Self::check_limits`] enforces, and the buffer
    /// pool, of which `free_buffers` are left ([`BUFFERS_PER_SESSION`]).
    ///
    /// A probe: it neither logs nor touches the accept gate, so a connection
    /// that eviction finds room for costs no refusal, and a flood that is
    /// served by evicting silent sessions does not log one error per
    /// connection. [`Self::refuse_a_session`] does both, once the worker has
    /// actually given up on the connection.
    pub(super) fn has_room_for_a_session(&self, free_buffers: usize) -> bool {
        self.nb_connections < self.max_connections
            && !self.at_capacity()
            && free_buffers >= BUFFERS_PER_SESSION
    }

    /// What one more session lacks at each admission gate, nothing when
    /// [`Self::has_room_for_a_session`].
    pub(super) fn missing_room(&self, free_buffers: usize) -> Room {
        let missing = Room {
            connections: (self.nb_connections + 1).saturating_sub(self.max_connections),
            slots: (self.session_slots() + 1).saturating_sub(self.accept_slab_threshold()),
            buffers: BUFFERS_PER_SESSION.saturating_sub(free_buffers),
        };
        debug_assert_eq!(
            missing == Room::default(),
            self.has_room_for_a_session(free_buffers),
            "the worker lacks {missing:?} and its admission gates say otherwise"
        );
        missing
    }

    /// Give up on the connection at the head of the accept queue for want of
    /// room, for now or for good: close the accept gate so the listeners stop
    /// feeding a queue nothing can drain, and log which gate is saturated.
    /// The cap and the slab go through [`Self::check_limits`], the buffer pool
    /// through [`Self::refuse_for_buffer_pool`].
    pub(super) fn refuse_a_session(&mut self, free_buffers: usize) {
        debug_assert!(
            !self.has_room_for_a_session(free_buffers),
            "refusing a connection there is room for"
        );
        if self.check_limits() {
            // The cap and the slab have room, so the pool is what is short.
            self.refuse_for_buffer_pool(free_buffers);
        }
        debug_assert!(!self.can_accept, "a refusal must close the accept gate");
    }

    /// Reopen a closed accept gate once there is room again under every
    /// admission gate, whatever brought it back. Called every turn by
    /// `Worker::handle_remaining_readiness`, before it re-drives the listeners
    /// parked behind the gate.
    ///
    /// [`Self::decr`] reopens the gate when a counted session closes. Two
    /// things bring room back without closing any, and only this notices them:
    /// a gate closed with no counted session alive
    /// ([`Self::reopen_stranded_accept_gate`]), and buffers returned by
    /// sessions that stay ([`Self::reopen_accept_gate_with_room`]).
    pub fn reopen_accept_gate(&mut self, free_buffers: usize) {
        self.reopen_stranded_accept_gate();
        if self.can_accept || !self.has_room_for_a_session(free_buffers) {
            return;
        }
        self.reopen_accept_gate_with_room();
        // Pair: a gate this reopened is one `Admission::next_step` admits
        // through, and a gate it left closed still has a saturated cap, the
        // reopening threshold of the connection count included.
        debug_assert!(
            !self.can_accept || self.has_room_for_a_session(free_buffers),
            "the accept gate was reopened with a gate saturated"
        );
    }

    /// The sessions the worker can hold: the lower of `max_connections` and the
    /// sessions the buffer pool backs, which is the pool at the default ratio
    /// (1000 buffers back 500 sessions against a cap of 10000).
    fn most_sessions(&self, pool_capacity: usize) -> usize {
        self.max_connections
            .min(pool_capacity / BUFFERS_PER_SESSION)
    }

    /// The sessions one eviction round closes at most: 1% of what the worker
    /// can hold ([`Self::most_sessions`]), and at least one. A batch sized on
    /// `max_connections` alone would evict a fifth of the 500 sessions of a
    /// worker with the default limits at once.
    ///
    /// Conservative ratio: large enough to make meaningful progress clearing
    /// the accept queue, small enough to limit collateral damage to active
    /// sessions. Decoupled from `slab_entries_per_connection` (which only
    /// sizes the slab, not `max_connections`).
    pub(crate) fn eviction_batch(&self, pool_capacity: usize) -> usize {
        let capacity = self.most_sessions(pool_capacity);
        let batch = (capacity / 100).max(1);
        debug_assert!(
            batch >= 1,
            "an eviction round must be able to close a session"
        );
        debug_assert!(
            batch <= capacity.max(1),
            "an eviction round of {batch} exceeds the {capacity} sessions the worker can hold"
        );
        batch
    }

    /// The most silent sessions that an active one is closed for, a tenth of
    /// what the worker can hold ([`Self::most_sessions`]): see
    /// [`Self::sessions_to_evict`]. A flood of silent connections therefore costs
    /// the clients of a worker one place in ten at most, and none on a worker
    /// that holds fewer than ten sessions.
    pub(crate) fn newcomers_spared(&self, pool_capacity: usize) -> usize {
        self.most_sessions(pool_capacity) / 10
    }

    /// Choose up to `count` sessions to close for a connection that finds
    /// `missing` room, without closing them. That connection is `spared` when it
    /// is a session already.
    ///
    /// Sessions whose client has sent nothing since before `cutoff` go
    /// first, oldest silence first ([`ProxySession::silent_since`]). A silent
    /// session accepted since is never chosen: it has not had a poll to deliver
    /// its first bytes, and a burst of legitimate connections accepted in one
    /// pass would otherwise evict one another before any of them was read. With
    /// `active_too`, the least recently active sessions that have
    /// spoken fill what is left of the round, and only when no silent session
    /// is left but the `newcomers` below, fresh ones included: while one is, the
    /// caller defers to the next turn, when it can be taken instead.
    ///
    /// Where closing sessions that have spoken is enough, up to `newcomers`
    /// silent ones accepted in the last [`TIME_TO_SPEAK`] keep their place, the
    /// youngest first. The last client a full worker accepted is often its only
    /// silent one: every newcomer would close the one before it, which had the
    /// time between two arrivals to speak, and a worker that may close its least
    /// recently active sessions for them would turn most of its new clients
    /// away. Their number is bounded, or connections that never speak would
    /// push out, one by one, every session that has.
    ///
    /// Only sessions that hold what is missing count, the silent ones
    /// included. Every session holds a connection and a slab slot, but a dry
    /// pool gets nothing from one in its TLS handshake, or waiting for a PROXY
    /// header ([`ProxySession::pool_buffers`]). Taking the oldest silent
    /// sessions whatever they held let a few silent TLS connections shield the
    /// silent plain HTTP ones that held the pool: the round closed the former,
    /// gained nothing, and the connection was refused.
    ///
    /// Uses `select_nth_unstable_by_key` (introselect, O(n) average) to
    /// partition the oldest candidates in place rather than an O(n log n)
    /// sort.
    pub(super) fn sessions_to_evict(
        &self,
        missing: Room,
        count: usize,
        active_too: bool,
        newcomers: usize,
        spared: Option<Token>,
        cutoff: Instant,
    ) -> EvictionRound {
        debug_assert!(count > 0, "an eviction round must have something to close");
        debug_assert!(
            missing != Room::default(),
            "looking for sessions to evict where there is room"
        );

        let mut silent: Vec<(Token, Instant)> = Vec::new();
        let mut active: Vec<(Token, Instant)> = Vec::new();
        // Of the silent ones, those accepted in the last `TIME_TO_SPEAK`, and
        // those that `silent` leaves out, accepted since `cutoff`.
        let mut young_silent = 0;
        let mut fresh_silent = 0;
        // What closing all the sessions of each kind would give back.
        let mut held_by_silent = Room::default();
        let mut held_by_fresh = Room::default();
        let mut held_by_active = Room::default();
        for (key, session) in self.slab.iter() {
            let session = session.borrow();
            if matches!(
                session.protocol(),
                Protocol::HTTPListen
                    | Protocol::HTTPSListen
                    | Protocol::TCPListen
                    | Protocol::UDPListen
                    | Protocol::Channel
                    | Protocol::Metrics
                    | Protocol::Timer
                    | Protocol::IdleBackends
            ) {
                continue;
            }
            let token = session.frontend_token();
            if spared == Some(token) {
                continue;
            }
            let silent_since = session.silent_since();
            let held = match silent_since {
                Some(since) if since < cutoff => &mut held_by_silent,
                Some(_) => &mut held_by_fresh,
                None => &mut held_by_active,
            };
            // A session sits in the slab under its frontend token and
            // under each backend token it dialled: count every slot, and
            // judge the session once, at its frontend slot, so a round
            // closes `count` distinct sessions.
            held.slots += 1;
            if token.0 != key {
                continue;
            }
            held.connections += 1;
            if missing.buffers > 0 {
                let buffers = session.pool_buffers();
                if buffers == 0 {
                    continue;
                }
                held.buffers += buffers;
            }
            match silent_since {
                Some(since) if since < cutoff => {
                    silent.push((token, since));
                    if cutoff.duration_since(since) < TIME_TO_SPEAK {
                        young_silent += 1;
                    }
                }
                Some(_) => fresh_silent += 1,
                None => active.push((token, session.last_event())),
            }
        }

        let newcomers = if active_too && held_by_active.covers(&missing) {
            newcomers.min(young_silent + fresh_silent)
        } else {
            0
        };
        // The youngest are those of this turn, which `silent` does not hold.
        let silent_to_take = silent.len() - newcomers.saturating_sub(fresh_silent);
        // A session that has spoken pays only once no other silent session is
        // left, not even one accepted during this turn: that one is judged on
        // the next turn (`Verdict::Defer`), and closing an active session in
        // its stead would drop a request in flight to spare a client that has
        // asked for nothing.
        let take_active = active_too && fresh_silent <= newcomers;
        let given_back = if take_active {
            held_by_silent + held_by_active
        } else {
            held_by_silent
        };
        if !given_back.covers(&missing) {
            let mut on_the_next_turn = held_by_silent + held_by_fresh;
            if active_too {
                on_the_next_turn = on_the_next_turn + held_by_active;
            }
            return if fresh_silent > 0 && on_the_next_turn.covers(&missing) {
                EvictionRound::NextTurn(fresh_silent)
            } else {
                EvictionRound::Nothing
            };
        }

        let silent_before = silent.len() + fresh_silent;
        let silent_taken = oldest_candidates(&mut silent, count.min(silent_to_take));
        let active_room = if take_active {
            count - silent_taken.len()
        } else {
            0
        };
        let active_taken = oldest_candidates(&mut active, active_room);
        let tokens: HashSet<Token> = silent_taken
            .iter()
            .chain(active_taken)
            .map(|&(token, _)| token)
            .collect();
        let evictions = Evictions {
            silent: silent_taken.len(),
            active: active_taken.len(),
            idle: 0,
        };
        // Pair: the round closes at least one session and at most `count`
        // distinct ones, and reaches past the silent ones only with
        // `active_too`.
        debug_assert!(
            tokens.len() == evictions.closed() && (1..=count).contains(&tokens.len()),
            "an eviction round must close one to {count} distinct sessions, not {}",
            tokens.len()
        );
        debug_assert!(
            active_too || evictions.active == 0,
            "a session that has spoken was evicted without evict_on_queue_full"
        );
        let silent_left = silent_before - evictions.silent;
        debug_assert!(
            evictions.active == 0 || silent_left <= newcomers,
            "a session that has spoken was evicted while {silent_left} silent sessions were left, \
             {newcomers} of them newcomers"
        );
        EvictionRound::Close(tokens, evictions)
    }

    /// All the connections that a soft stop left open for one more request
    /// ([`ProxySession::is_kept_idle`]) but that of `asking`, for a stopping worker
    /// that lacks room. Each is asked as at a pass of the stop that leaves it no time, and
    /// goes on if it has something to finish first ([`ProxySession::shutting_down`]).
    pub(super) fn kept_idle(&self, asking: Option<Token>) -> EvictionRound {
        let closes = |session: &RefCell<dyn ProxySession>| {
            let token = session.borrow().frontend_token();
            let closes = Some(token) != asking
                && session.borrow().is_kept_idle()
                && session.borrow_mut().shutting_down();
            closes.then_some(token)
        };
        let sessions = self.slab.iter();
        let tokens: HashSet<Token> = sessions
            .filter_map(|(_, session)| closes(session))
            .collect();
        let evictions = Evictions {
            idle: tokens.len(),
            ..Evictions::default()
        };
        match tokens.is_empty() {
            true => EvictionRound::Nothing,
            false => EvictionRound::Close(tokens, evictions),
        }
    }
}

/// The `count` entries of `candidates` with the earliest instants, in no
/// particular order, or all of them when there are fewer.
pub(crate) fn oldest_candidates(
    candidates: &mut [(Token, Instant)],
    count: usize,
) -> &[(Token, Instant)] {
    let taken = count.min(candidates.len());
    // Load-bearing: the pivot below is `taken - 1`, which underflows on 0.
    if taken == 0 {
        return &[];
    }
    candidates.select_nth_unstable_by_key(taken - 1, |&(_, at)| at);
    let (oldest, rest) = candidates.split_at(taken);
    debug_assert_eq!(
        oldest.len(),
        taken,
        "the oldest slice must hold what was taken"
    );
    debug_assert!(
        oldest
            .iter()
            .map(|&(_, at)| at)
            .max()
            .is_none_or(|newest_taken| rest.iter().all(|&(_, at)| newest_taken <= at)),
        "a candidate left behind is older than one taken"
    );
    oldest
}
