//! Per-flow UDP state machine (sans-io).
//!
//! A [`UdpFlow`] is the per-admitted-flow half of the two-level split. It owns
//! the three-knob teardown counters (`responses` / `requests` / idle), the idle
//! and lifetime deadlines, PPv2-first-datagram bookkeeping, the real (pre-NAT)
//! client address, the chosen backend, and the forward/return decisions. A
//! stale wheel expiry cannot close a flow that has since seen traffic because
//! [`UdpManager::handle_timeout`](crate::protocol::udp::manager::UdpManager::handle_timeout)
//! revalidates each flow's `idle_deadline` against `now`; the `timer_gen`
//! counter every `touch` advances takes no part in that decision.
//!
//! No socket, no clock, no rand: every time-dependent method takes `now:
//! Instant`. The manager owns the slab; this type is the slot payload.

use std::{net::SocketAddr, time::Instant};

use crate::protocol::udp::{BackendId, ClusterConfig};

/// Why a flow reached teardown. The worker log names it in the line it writes
/// when the flow closes (`UdpManager::last_close_reason`,
/// `crates/proto/src/protocol/udp/manager.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// Idle timeout elapsed (no datagram in either direction).
    Idle,
    /// The configured `responses` count was reached (e.g. DNS = 1 reply).
    ResponsesReached,
    /// The configured `requests` count was reached.
    RequestsReached,
    /// The listener was removed or deactivated, or the worker stops: every
    /// flow was closed at once (`UdpManager::close_all`).
    Drain,
    /// The flow was aborted by the shell before it could serve traffic — the
    /// upstream `connect()` failed (EMFILE / refused) or no backend resolved.
    /// Distinct from `Idle` so the log shows that the flow never established,
    /// rather than implying that it timed out.
    Aborted,
    /// The flow table was full and this flow, which was not yet a
    /// conversation ([`UdpFlow::is_conversation`]), gave its slot to a new
    /// flow (`UdpManager::displaceable_flow`, `crates/proto/src/protocol/udp/manager.rs`).
    Displaced,
}

impl CloseReason {
    /// The reason as the log line of a closed flow writes it.
    pub const fn as_str(self) -> &'static str {
        match self {
            CloseReason::Idle => "idle",
            CloseReason::ResponsesReached => "responses reached",
            CloseReason::RequestsReached => "requests reached",
            CloseReason::Drain => "drain",
            CloseReason::Aborted => "aborted",
            CloseReason::Displaced => "displaced",
        }
    }
}

/// The lifecycle of a flow w.r.t. its backend. A flow is admitted already
/// [`Established`](FlowPhase::Established) — selection happens inside the
/// admitting call now, so there is no window in which a flow exists without a
/// backend — and is reaped on teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowPhase {
    /// Backend selected and `OpenUpstream` requested; datagrams flow both ways.
    Established,
    /// Marked for teardown; the manager will emit `CloseFlow` and free the slot.
    Closing,
}

/// Per-admitted-flow state. Slab slot payload owned by the manager.
#[derive(Clone, Debug)]
pub struct UdpFlow {
    /// Real (pre-NAT) client source address — the symmetric NAT return target
    /// and the PPv2 source address.
    pub client: SocketAddr,
    /// Backend id, set when the core selects the flow's backend at admission.
    pub backend_id: Option<String>,
    /// Backend address, set when the core selects the flow's backend at admission.
    pub backend_addr: Option<SocketAddr>,
    /// Lifecycle phase.
    pub phase: FlowPhase,
    /// Captured per-cluster knobs (responses/requests/timeouts/PPv2). Captured
    /// at admission so a mid-flow reconfig does not change a live flow's
    /// teardown contract (stable affinity).
    pub config: ClusterConfig,

    /// Client datagrams forwarded so far (counts toward `requests`).
    pub requests_seen: u32,
    /// Backend replies returned so far (counts toward `responses`).
    pub responses_seen: u32,
    /// Set once the client has sent a datagram AFTER a backend reply was
    /// returned to it: request, reply, and the client came back. Never
    /// cleared. Until then the flow is a datagram, or a datagram and its
    /// answer, and a full flow table may give its slot to a new flow; after,
    /// it is a conversation and keeps its slot. See
    /// [`is_conversation`](Self::is_conversation) for what this does and does
    /// not prove.
    pub conversation: bool,

    /// Absolute idle deadline; reset on every datagram in either direction.
    pub idle_deadline: Instant,
    /// Refresh counter. Incremented every time the idle deadline is pushed
    /// back. No expiry path reads it: a wheel expiry closes the flow only when
    /// `idle_deadline` is still `<= now` (deadline revalidation in
    /// `UdpManager::handle_timeout`), which is what keeps a stale expiry from
    /// closing a refreshed flow.
    pub timer_gen: u64,

    /// True until the first upstream datagram is sent; gates PPv2 prefixing
    /// when `proxy_protocol_every_datagram` is false (first-datagram-only).
    pub first_upstream_pending: bool,
}

impl UdpFlow {
    /// Create a flow for `client` on the backend admission just selected, with
    /// its idle deadline armed `front_timeout` from `now`.
    ///
    /// The backend arrives at construction because selection happens before
    /// the flow exists: a flow is never without one.
    pub fn new(
        client: SocketAddr,
        config: ClusterConfig,
        backend_id: BackendId,
        backend_addr: SocketAddr,
        now: Instant,
    ) -> Self {
        let idle_deadline = now + config.front_timeout;
        UdpFlow {
            client,
            backend_id: Some(backend_id),
            backend_addr: Some(backend_addr),
            phase: FlowPhase::Established,
            first_upstream_pending: config.send_proxy_protocol,
            config,
            requests_seen: 0,
            responses_seen: 0,
            conversation: false,
            idle_deadline,
            timer_gen: 0,
        }
    }

    /// Push the idle deadline back to `now + timeout` and advance `timer_gen`.
    /// The later deadline is what invalidates an in-flight wheel expiry for the
    /// old one: `UdpManager::handle_timeout` revalidates `idle_deadline <= now`
    /// before closing. Returns the new `timer_gen`; no caller consumes it.
    pub fn touch(&mut self, timeout: std::time::Duration, now: Instant) -> u64 {
        // A `touch` advances `timer_gen` as a refresh counter. Snapshot the old
        // value and pair-assert (positive: the new value is returned; negative:
        // it differs from the old, even across the wrapping boundary).
        // Not `#[cfg(debug_assertions)]`-gated: `debug_assert_ne!` compiles its
        // arguments in every profile (it only gates *execution*), so a snapshot
        // it reads must exist in release too. The read is dead code in release and
        // the optimizer drops the binding — zero cost, but it must still compile.
        let old_gen = self.timer_gen;
        self.idle_deadline = now + timeout;
        self.timer_gen = self.timer_gen.wrapping_add(1);
        debug_assert_ne!(
            self.timer_gen, old_gen,
            "touch must advance the timer_gen refresh counter"
        );
        self.timer_gen
    }

    /// Record that one client datagram was actually *forwarded* upstream: bump
    /// the `requests` counter and refresh the front idle deadline. Returns the
    /// new `timer_gen`. Call this only at a real forward site, so
    /// `requests` measures datagrams that actually reached a backend. Use
    /// [`touch`](Self::touch) for an idle refresh that is not a forward.
    pub fn on_client_datagram(&mut self, now: Instant) -> u64 {
        // A real forward is only ever recorded on an Established flow. A flow
        // is admitted Established, so the only way to fail this is a forward
        // on a flow already torn down.
        debug_assert_eq!(
            self.phase,
            FlowPhase::Established,
            "on_client_datagram (a real forward) requires an Established flow"
        );
        // `requests_seen` is monotonic non-decreasing (a forward only ever bumps
        // it) and saturates rather than wraps — so the count never silently
        // resets to a small value and re-arms an already-exhausted cap.
        // Always declared (not debug-gated): the `debug_assert!` below compiles
        // this read in release too; dead there, dropped by the optimizer.
        let before = self.requests_seen;
        self.requests_seen = self.requests_seen.saturating_add(1);
        debug_assert!(
            self.requests_seen >= before,
            "requests_seen must be monotonic non-decreasing"
        );
        // The client speaks again after being answered: a conversation from
        // now on. One-way latch, set here and nowhere else.
        if self.responses_seen > 0 {
            self.conversation = true;
        }
        // Pair: a conversation has a reply behind it and at least two client
        // datagrams (the one that was answered and this one); a flow the
        // backend never answered is not one, however much the client sent.
        debug_assert!(
            !self.conversation || (self.responses_seen >= 1 && self.requests_seen >= 2),
            "a conversation needs a reply and a client datagram after it (req {}, resp {})",
            self.requests_seen,
            self.responses_seen,
        );
        debug_assert!(
            self.responses_seen > 0 || !self.conversation,
            "a flow the backend never answered cannot be a conversation"
        );
        self.touch(self.config.front_timeout, now)
    }

    /// Record that one backend reply was returned; refresh the back idle
    /// deadline. Returns the new `timer_gen`.
    pub fn on_backend_datagram(&mut self, now: Instant) -> u64 {
        // A backend reply can only arrive on an Established flow: the upstream
        // socket is opened from the admitting call, and a reply on a flow
        // already torn down is the only way this can fail.
        debug_assert_eq!(
            self.phase,
            FlowPhase::Established,
            "on_backend_datagram requires an Established flow"
        );
        // `responses_seen` is monotonic non-decreasing and saturating.
        // Always declared (not debug-gated): the `debug_assert!` below compiles
        // this read in release too; dead there, dropped by the optimizer.
        let before = self.responses_seen;
        self.responses_seen = self.responses_seen.saturating_add(1);
        debug_assert!(
            self.responses_seen >= before,
            "responses_seen must be monotonic non-decreasing"
        );
        self.touch(self.config.back_timeout, now)
    }

    /// Transition the flow to `next`, asserting the move is legal. One edge
    /// remains: `Established → Closing`, a live flow torn down. A flow is
    /// admitted `Established`, so there is no forward edge left, and every
    /// other transition — including a self-loop — is a bug.
    ///
    /// The idempotent-close case does not reach here: `UdpManager::close_flow`
    /// returns early on a flow already `Closing` rather than re-setting it.
    ///
    /// Debug-only guard — the assignment itself is unconditional so release
    /// behavior is identical.
    pub fn set_phase(&mut self, next: FlowPhase) {
        #[cfg(debug_assertions)]
        {
            // One legal edge remains: a live flow is torn down exactly once.
            // A flow is admitted Established, so there is no forward edge left
            // to allow — anything else, including a self-loop, is a bug and
            // falls through to `false` rather than being listed as permitted.
            let legal = matches!(
                (self.phase, next),
                (FlowPhase::Established, FlowPhase::Closing)
            );
            debug_assert!(
                legal,
                "illegal flow phase transition {:?} -> {next:?}",
                self.phase,
            );
        }
        self.phase = next;
    }

    /// Whether this flow has become a conversation: the backend answered and
    /// the client then sent another datagram.
    ///
    /// This is what a full flow table reads to choose which flow may lose its
    /// slot to a new one. A flow that is not a conversation is one of: a
    /// datagram the backend has not answered (yet, or ever: a one-way protocol
    /// such as syslog), a request and its answer with nothing after (a DNS
    /// lookup), or a client that spoke once while the backend streams to it.
    /// Losing the slot costs the first a retry and the second nothing.
    ///
    /// It is a heuristic and not a proof that the client is real: UDP has no
    /// handshake, and a sender that forges its source address can send a
    /// second datagram after a guessed delay. It makes holding a slot cost a
    /// timed second datagram per source and an answering backend, where one
    /// datagram used to be enough.
    pub fn is_conversation(&self) -> bool {
        self.conversation
    }

    /// Whether the `requests` knob has been exhausted (`0` = unlimited).
    pub fn requests_exhausted(&self) -> bool {
        self.config.requests != 0 && self.requests_seen >= self.config.requests
    }

    /// Whether the `responses` knob has been exhausted (`0` = unlimited). A DNS
    /// flow with `responses = 1` closes after its single reply.
    pub fn responses_exhausted(&self) -> bool {
        self.config.responses != 0 && self.responses_seen >= self.config.responses
    }

    /// The teardown reason if any knob is exhausted, else `None`. Idle is
    /// handled separately by the manager via the timer wheel.
    pub fn teardown_reason(&self) -> Option<CloseReason> {
        let reason = if self.responses_exhausted() {
            Some(CloseReason::ResponsesReached)
        } else if self.requests_exhausted() {
            Some(CloseReason::RequestsReached)
        } else {
            None
        };
        // Pair-assert the boundary (positive + negative space): a teardown reason
        // is returned IFF at least one cap is truly exhausted, and `None` is
        // returned IFF neither cap is. A reason without an exhausted cap (or an
        // exhausted cap with no reason) is a silent correctness bug — the flow
        // would close early or never close on its cap.
        #[cfg(debug_assertions)]
        {
            let exhausted = self.responses_exhausted() || self.requests_exhausted();
            debug_assert_eq!(
                reason.is_some(),
                exhausted,
                "teardown_reason boundary: Some={} but exhausted={} (req {}/{}, resp {}/{})",
                reason.is_some(),
                exhausted,
                self.requests_seen,
                self.config.requests,
                self.responses_seen,
                self.config.responses,
            );
        }
        reason
    }

    /// Whether this upstream datagram should carry a PPv2 DGRAM prefix, given
    /// the cluster's first-datagram-only vs every-datagram policy. Marks the
    /// first-datagram bookkeeping as consumed.
    pub fn take_proxy_protocol(&mut self) -> bool {
        if !self.config.send_proxy_protocol {
            return false;
        }
        if self.config.proxy_protocol_every_datagram {
            return true;
        }
        // First-datagram-only: prefix exactly once.
        if self.first_upstream_pending {
            self.first_upstream_pending = false;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        time::Duration,
    };

    use super::*;

    fn flow(now: Instant) -> UdpFlow {
        let config = ClusterConfig {
            cluster: "c".into(),
            ..Default::default()
        };
        let client = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 4000);
        let backend = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)), 53);
        UdpFlow::new(client, config, "b1".to_owned(), backend, now)
    }

    /// A flow becomes a conversation when the client sends a datagram after
    /// a backend reply, and at no other moment: not while the backend has
    /// not answered, however much the client sends, and not on replies
    /// alone, however many the backend sends. Once set, it stays.
    ///
    /// To SEE THIS RED: in `UdpFlow::on_client_datagram`, set `conversation`
    /// unconditionally, or set it in `on_backend_datagram`.
    #[test]
    fn a_flow_is_a_conversation_once_the_client_speaks_after_a_reply() {
        let t0 = Instant::now();

        let mut one_way = flow(t0);
        for _ in 0..5 {
            one_way.on_client_datagram(t0);
        }
        assert!(
            !one_way.is_conversation(),
            "client datagrams the backend never answered"
        );

        let mut streamed = flow(t0);
        streamed.on_client_datagram(t0);
        for _ in 0..5 {
            streamed.on_backend_datagram(t0);
        }
        assert!(
            !streamed.is_conversation(),
            "replies alone: the client has not come back"
        );

        let mut exchange = flow(t0);
        assert!(!exchange.is_conversation(), "a new flow");
        exchange.on_client_datagram(t0);
        assert!(!exchange.is_conversation(), "a request");
        exchange.on_backend_datagram(t0);
        assert!(!exchange.is_conversation(), "a request and its answer");
        exchange.on_client_datagram(t0 + Duration::from_millis(20));
        assert!(exchange.is_conversation(), "the client came back");
        exchange.on_backend_datagram(t0);
        exchange.on_client_datagram(t0);
        assert!(exchange.is_conversation(), "and it stays one");
    }
}
