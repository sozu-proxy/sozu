//! Backend routing and connection reuse for the mux layer.
//!
//! [`Router`] owns the map of token -> backend [`Connection`] and centralises
//! the logic for finding the cluster of an incoming request, and an open
//! connection of the session that takes it. The H2 reuse strategy prefers the
//! least-loaded non-draining connection; H1 takes one that waits for a request.
//!
//! ## Determinism (nothing mandates a tie-break order; issue #1338 does)
//!
//! [`Router::backends`] used to be a `HashMap<Token, _>`, and
//! `Router::open_connection` scans it with a plain `for (token, connection) in
//! &self.backends` loop, in the map's iteration order — seeded per-`HashMap`
//! (`RandomState`), so **which backend served a request was non-deterministic
//! across process restarts**, for the identical set of backend connections and
//! the identical request. That is a strictly wider leak than the wire-order
//! ones `h2_flow_control` and `h2_stream_table` closed: it
//! does not reorder bytes on one connection, it sends them to a different
//! machine.
//!
//! Three separate decisions inside that one loop read the order, and they do
//! not read it the same way:
//!
//! - the H2 least-loaded arm compares with a strict `<`, so the FIRST
//!   connection at the minimum stream count wins — on a tie, map order alone
//!   picks the backend;
//! - the H2 `BackendStatus::Connecting` fallback assigns with neither a
//!   `break` nor an "already chosen" guard, so the LAST matching connecting
//!   connection wins;
//! - the H1 `BackendStatus::KeepAlive` arm assigns and breaks, so the FIRST
//!   matching keep-alive socket wins.
//!
//! The map is now a [`BackendConnections`] (a `BTreeMap` behind one inline
//! slot for the lowest token, #1610), so the scan is the total order on
//! `Token` — fixed, reproducible, and free (its iteration is already sorted;
//! no extra sort step, no injected seed to thread through construction and
//! tests). The three decisions above resolve to the lowest `Token`, the
//! highest `Token` and the lowest `Token` respectively. Pinning is all this
//! does: the last-wins shape of the connecting fallback is preserved, not
//! corrected, because changing which backend is preferred is a routing change
//! and not a determinism one.
//!
//! A `Token` is the slab index the proxy's session manager handed the backend
//! socket at dial time, and it carries no fairness or recency meaning of its
//! own: `slab::Slab::try_remove` pushes the freed index onto the head of its
//! vacant list (`self.next = key`) and `insert` pops that head, so a dial
//! reuses the most recently RELEASED index, not the lowest and not the
//! oldest. The total order is a stable arbitrary label. It does not need to
//! be more than that for the
//! least-loaded arm, and for the reason `h2_stream_table`'s doc had
//! to spell out and `h2_flow_control`'s could not: a tie there does
//! not persist across requests. Attaching the stream increments the winner's
//! `ConnectionH2::stream_count`, so the next request sees it above the minimum
//! and takes the next token — the load counter is itself the fairness cursor
//! `pending_window_updates` had to note the absence of. The connecting
//! fallback has no such counter, but every candidate it ranks is a connection
//! that cannot serve anything yet, and it concentrated every waiting stream on
//! one of them before this change too; the total order fixes WHICH one, it
//! does not change how many. What bounds how many is the capacity check the
//! `Connected` arm has and the fallback shares: a connecting connection that
//! already carries `peer_settings.settings_max_concurrent_streams` streams
//! (the default until the backend's SETTINGS arrive) is skipped, so the next
//! stream dials a second connection instead of being refused by
//! `ConnectionH2::start_stream` and answered 503.
//!
//! ## Complexity — UNMEASURED beyond the default configuration
//!
//! `n` here is the number of live backend connections on ONE frontend session,
//! not a worker-wide or cluster-wide count. An H2 frontend reaching an H2
//! cluster holds roughly one multiplex slot per cluster it touches. An H2
//! frontend reaching an H1 cluster cannot bundle streams, so it holds up to
//! one socket per concurrent stream — bounded by the `max_concurrent_streams`
//! this proxy advertises, `DEFAULT_MAX_CONCURRENT_STREAMS` (100) by default
//! and clamped by `H2ConnectionConfig::new` to `MAX_SAFE_CONCURRENT_STREAMS`
//! (10_000).
//!
//! What changes complexity class is the point lookup: `get` / `get_mut` /
//! `insert` / `remove` / `contains_key` go from `HashMap`'s amortized `O(1)`
//! to `BTreeMap`'s `O(log n)` (the inline slot adds one comparison), and
//! `Mux::ready` does one `get_mut`
//! per backend event through `EndpointClient`. Every iteration site —
//! `Router::open_connection`'s scan, `Mux::reschedule`, the two
//! `Mux::ready` sweeps — already walks all `n` and keeps its `O(n)`. At the
//! default ceiling (`n <= 100`) a lookup is ~7 `usize` comparisons against one
//! SipHash-1-3 of a `usize` plus a bucket probe, which is not expected to be
//! measurable; at a listener configured near `MAX_SAFE_CONCURRENT_STREAMS`
//! (`n` up to 10_000, ~14 comparisons) it stops being self-evidently
//! negligible. That expectation has **not been benchmarked**, neither before
//! nor after this change. Closing it requires a before/after run of this
//! repository's `Bombardier bench` CI job (or an equivalent local
//! `bombardier` run) against an H1 cluster behind an H2 frontend at or near
//! that ceiling; no such run has been produced.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    num::NonZeroU64,
    rc::Rc,
    time::Duration,
};

use kawa::{
    edit::{insert_headers, remove_headers},
    field::compare_no_case,
    target::{is_routable, origin_form_target},
};
use sozu_command::{
    logging::ansi_palette,
    proto::command::{
        Cluster, ListenerType, LoadBalancingAlgorithms, RedirectPolicy, RedirectScheme,
    },
    state::ClusterId,
};

#[cfg(debug_assertions)]
use super::DebugEvent;
use super::{
    BackendId, BackendStatus, Connection, Context, GenericHttpStream, GlobalStreamId, Position,
    StreamState, Tie,
};
use crate::{
    BackendConnectionError, FrontendFromRequestError, L7ListenerHandler, ListenerHandler,
    Readiness, RetrieveClusterError, Token,
    backends::BackendError,
    load_balancing::{affinity_key_from_ip, affinity_key_from_value},
    protocol::http::editor::{HeaderEditMode, HeaderEditSnapshot, HttpContext, emits_x_forwarded},
    router::{
        HeaderEdit, RequestHeaders, RewrittenHostRefusal, RouteResult, RouterError,
        check_rewritten_host,
    },
    transport,
};

use crate::metrics::names;

/// Module-level prefix used on every log line emitted from the router.
///
/// Two arms:
/// * `log_module_context!()` — zero-arg, legacy `MUX-ROUTER\t >>>` output.
///   Kept for sites without an `HttpContext` in scope. No call site in this
///   module currently uses this arm (every one has an `HttpContext` reachable
///   via [`Context::http_context`] or a direct `&mut HttpContext`
///   parameter), but the arm is retained so the macro name stays stable for
///   future sessionless callers.
/// * `log_module_context!($http_context)` — rich form. `$http_context` must be
///   `&HttpContext` (or coerce to one). Produces the same
///   `[session req cluster backend]` bracket as RUSTLS/PIPE/TCP followed by a
///   `Session(frontend=..., method=..., authority_bytes=...)` block, so router
///   lines are filterable by session ULID or request ULID. `cluster_id` is
///   already carried by the bracket's third slot — not duplicated inside
///   `Session(...)`.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-ROUTER{reset}\t >>>", open = open, reset = reset)
    }};
    ($http_context:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        let http_ctx: &HttpContext = &$http_context;
        let ctx = http_ctx.log_context();
        format!(
            "{gray}{ctx}{reset}\t{open}MUX-ROUTER{reset}\t{grey}Session{reset}({gray}frontend{reset}={white}{frontend:?}{reset}, {gray}method{reset}={white}{method:?}{reset}, {gray}authority_bytes{reset}={white}{authority_bytes:?}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ctx = ctx,
            frontend = http_ctx.session_address,
            method = http_ctx.method,
            authority_bytes = http_ctx.authority.as_ref().map(String::len),
        )
    }};
}

fn log_coalescing_accepted(context: &HttpContext, authority: &str, sni: &str, matched_name: &str) {
    debug!(
        "{} accepted coalesced authority (authority_bytes={}, sni_bytes={}, matched_san_kind={}, matched_san_bytes={})",
        log_module_context!(context),
        authority.len(),
        sni.len(),
        if matched_name.starts_with("*.") {
            "wildcard"
        } else {
            "exact"
        },
        matched_name.len(),
    );
}

/// Why [`check_rewritten_path`] refused the path a frontend's `rewrite_path`
/// template produced for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RewrittenPathRefusal {
    /// It does not begin with `/` once [`complete_empty_rewritten_path`] has
    /// given an empty path or a query alone its `/`: a relative or
    /// absolute-form reference whose first bytes came from a capture, or a
    /// fragment alone.
    NotAbsolute,
    /// Before its first `?`, a segment whose name is `.` or `..`, each dot
    /// written `.`, `%2e` or `%2E`, between two of the separators `/`, `\`,
    /// `%2f`, `%2F`, `%5c`, `%5C` or at the end of the path, the name being
    /// what precedes the segment's first `;`, `%3b`, `%3B` or `#`.
    DotSegment,
    /// It holds a CR, LF, NUL or SP byte, anywhere.
    ForbiddenByte,
}

impl RewrittenPathRefusal {
    /// The closed word logged and carried by
    /// `RetrieveClusterError::RewrittenPathRefused`; never request bytes.
    fn as_str(self) -> &'static str {
        match self {
            Self::NotAbsolute => "not_absolute",
            Self::DotSegment => "dot_segment",
            Self::ForbiddenByte => "forbidden_byte",
        }
    }
}

/// Length of the segment separator `rest` starts with, 0 when it starts with
/// none: `/` and `\` are one byte, `%2f`, `%2F`, `%5c` and `%5C` three. A
/// backslash or an encoded slash counts because common backends resolve
/// them as `/` before they resolve dot segments.
fn separator_len(rest: &[u8]) -> usize {
    match rest {
        [b'/' | b'\\', ..] => 1,
        [b'%', b'2', b'f' | b'F', ..] | [b'%', b'5', b'c' | b'C', ..] => 3,
        _ => 0,
    }
}

/// The name of `segment`: its bytes before the first `;`, `%3b`, `%3B` or
/// `#`, or the whole segment when it holds none.
///
/// Servlet containers split path parameters off at `;` and then resolve the
/// name, so `..;x=1` is `..` to them. The encoded `;` is cut too: a backend
/// that decodes before it splits parameters reads it as one, and a segment
/// named `.` or `..` followed by an encoded `;` has no other use. `#` ends a
/// name because a template can write it (a `#` the request carries is
/// refused before routing, by `HttpContext::on_request_headers`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`) and `pkawa::handle_header`
/// (`crates/proto/src/protocol/mux/pkawa.rs`)): a backend that strips it reads
/// `x/..#f` as `x/..`, and one that keeps it reads `..#f` as one name, so the
/// name before it is what both resolve.
fn segment_name(segment: &[u8]) -> &[u8] {
    let mut index = 0;
    while index < segment.len() {
        match &segment[index..] {
            [b';' | b'#', ..] | [b'%', b'3', b'b' | b'B', ..] => break,
            _ => index += 1,
        }
    }
    debug_assert!(index <= segment.len(), "a name never runs past its segment");
    &segment[..index]
}

/// Whether `segment` is a dot segment once `%2e` / `%2E` are read as `.`:
/// a [`segment_name`] of exactly one or two dot tokens. `..b`, `b..`,
/// `.hidden` and `...` are ordinary names, and so is the empty name of `;x`.
fn is_dot_segment(segment: &[u8]) -> bool {
    let mut rest = segment_name(segment);
    let mut dots = 0usize;
    while !rest.is_empty() {
        rest = match rest {
            [b'.', tail @ ..] => tail,
            [b'%', b'2', b'e' | b'E', tail @ ..] => tail,
            _ => return false,
        };
        dots += 1;
        if dots > 2 {
            return false;
        }
    }
    dots > 0
}

/// Check the path a frontend's `rewrite_path` template produced before it
/// becomes a redirect `Location` or the request target sent to the backend.
///
/// Refused, in this order: a path that does not start with `/`; a path
/// holding a CR, LF, NUL or SP byte anywhere, query included; a path whose
/// part before the first `?` contains a dot segment as [`is_dot_segment`]
/// and [`separator_len`] define it — a `#` does not end that part, since an
/// HTTP/1.1 backend may keep what follows it in the path. Nothing is decoded
/// but `%2e` / `%2E` inside a segment, the encoded separators and the
/// encoded `;`, so `%252e%252e` is an ordinary name; a dot segment after `?`
/// is query.
fn check_rewritten_path(path: &str) -> Result<(), RewrittenPathRefusal> {
    let bytes = path.as_bytes();
    if bytes.first() != Some(&b'/') {
        return Err(RewrittenPathRefusal::NotAbsolute);
    }
    if bytes
        .iter()
        .any(|byte| matches!(byte, b'\r' | b'\n' | b'\0' | b' '))
    {
        return Err(RewrittenPathRefusal::ForbiddenByte);
    }
    let end = bytes
        .iter()
        .position(|byte| *byte == b'?')
        .unwrap_or(bytes.len());
    let target = &bytes[..end];
    // The leading `/` is a separator: the first segment starts after it.
    let mut segment_start = 1;
    let mut index = 1;
    while index < target.len() {
        let separator = separator_len(&target[index..]);
        if separator == 0 {
            index += 1;
            continue;
        }
        if is_dot_segment(&target[segment_start..index]) {
            return Err(RewrittenPathRefusal::DotSegment);
        }
        index += separator;
        segment_start = index;
    }
    debug_assert!(
        segment_start <= target.len(),
        "a separator never runs past the end of the path part",
    );
    if is_dot_segment(&target[segment_start..]) {
        return Err(RewrittenPathRefusal::DotSegment);
    }
    Ok(())
}

/// Give a rewritten path that is empty, or a query alone, the `/` an empty
/// path is sent as (RFC 9112 §3.2.1), and leave every other path as it is.
///
/// A strip-prefix template (`rewrite_path = "$PATH[1]"` on `path = "/old"`)
/// produces the empty path for `/old` and `?x=1` for `/old?x=1`; completed,
/// they redirect to `http://host/` and `http://host/?x=1` and forward as
/// `GET /` and `GET /?x=1`. Any other path that does not start with `/` —
/// `x` for `/oldx`, which would redirect to `http://hostx` — is left for
/// [`check_rewritten_path`] to refuse.
fn complete_empty_rewritten_path(mut path: String) -> String {
    let completes = path.is_empty() || path.starts_with('?');
    if completes {
        path.insert(0, '/');
    }
    debug_assert!(
        !path.is_empty() && !path.starts_with('?'),
        "a completed rewritten path is neither empty nor a query alone",
    );
    debug_assert!(
        !completes || path.starts_with('/'),
        "a completed rewritten path starts with `/`",
    );
    path
}

/// Log a refused rewritten path by its length and the refusal's closed word;
/// the bytes themselves are request-controlled and stay out of the log.
fn log_rewritten_path_refused(context: &HttpContext, path: &str, refusal: RewrittenPathRefusal) {
    warn!(
        "{} rejecting request: the frontend's rewrite_path produced a path that is not forwarded (reason={}, rewritten_path_bytes={})",
        log_module_context!(context),
        refusal.as_str(),
        path.len(),
    );
}

/// Log a refused rewritten host by its length and the refusal's closed word;
/// the bytes themselves are request-controlled and stay out of the log.
fn log_rewritten_host_refused(context: &HttpContext, host: &str, refusal: RewrittenHostRefusal) {
    warn!(
        "{} rejecting request: the frontend's rewrite_host produced a host that is not forwarded (reason={}, rewritten_host_bytes={})",
        log_module_context!(context),
        refusal.as_str(),
        host.len(),
    );
}

fn log_sni_authority_mismatch(
    context: &HttpContext,
    authority: &str,
    sni: &str,
    certificate_names: Option<&[String]>,
) {
    let certificate_sans_count = certificate_names.map_or(0, <[String]>::len);
    let certificate_sans_bytes = certificate_names
        .into_iter()
        .flatten()
        .map(String::len)
        .fold(0usize, usize::saturating_add);
    warn!(
        "{} rejecting request: TLS cert SANs do not cover authority (authority_bytes={}, sni_bytes={}, certificate_sans_count={}, certificate_sans_bytes={})",
        log_module_context!(context),
        authority.len(),
        sni.len(),
        certificate_sans_count,
        certificate_sans_bytes,
    );
}

/// A request refused because its path does not start with `/`, or because a
/// reading of it (a canonical form, or a partial normalization) selects
/// another frontend than the path as received. Lengths only: the path is
/// client-chosen and may carry a credential in its query.
fn log_path_divergence(context: &HttpContext, authority: &str, path: &str) {
    warn!(
        "{} rejecting request: the path does not start with `/`, or a reading of it selects another frontend (authority_bytes={}, path_bytes={})",
        log_module_context!(context),
        authority.len(),
        path.len(),
    );
}

/// The cluster-side configuration the routing decision reads, borrowed from
/// the embedder for the length of one decision.
///
/// Question 6 of [#1340](https://github.com/sozu-proxy/sozu/issues/1340) puts
/// routing inside the core; this is how the data that routing needs gets
/// there without the core holding the handle it used to reach through.
/// `L7Proxy::clusters` and `L7Proxy::kind` were two of the three reads
/// `Router::plan_connect` made against `Rc<RefCell<dyn L7Proxy>>`, and both
/// are pure. They arrive as this instead.
///
/// The mechanism is Question 12's, applied a second time rather than
/// reinvented: a view in with a defined staleness, a result out. The
/// staleness here is **one routing decision** — the view is built once per
/// `Router::plan_connect` call and every read inside that call sees the same
/// cluster map.
///
/// That is marginally *stronger* than what it replaces, and deliberately so:
/// the two sites used to take separate `proxy.borrow()`s, one in
/// `Router::plan_connect` and one in `Router::route_from_request`, so a
/// cluster update landing between them would have been half-observed. No
/// such update can interleave — `clusters()` is owned by the worker's
/// command loop and a stream is drained from `pending_links` inside the very
/// `ready()` pass that queued it — so this closes a window that was never
/// open rather than changing a behaviour that was.
///
/// A simulator can build one of these from whatever cluster map it likes,
/// which is what Q6's determinism argument wants and what an
/// `Rc<RefCell<dyn L7Proxy>>` could never give it.
pub(super) struct RoutingView<'a> {
    clusters: &'a HashMap<ClusterId, Cluster>,
    listener_kind: ListenerType,
    /// Whether the backend a pooled connection was dialled to has left the
    /// configuration. `None` treats every backend as current.
    backend_retired: Option<&'a dyn Fn(&BackendId) -> bool>,
    /// The worker's backend connection attempt budget, for a cluster that
    /// sets no `max_connection_attempts` of its own.
    max_connection_attempts: u32,
    /// The worker's random numbers, for a frontend whose requests several
    /// clusters share.
    draw_below: Option<&'a dyn Fn(NonZeroU64) -> u64>,
}

impl<'a> RoutingView<'a> {
    pub(super) fn new(
        clusters: &'a HashMap<ClusterId, Cluster>,
        listener_kind: ListenerType,
    ) -> Self {
        Self {
            clusters,
            listener_kind,
            backend_retired: None,
            max_connection_attempts: sozu_command::config::DEFAULT_MAX_CONNECTION_ATTEMPTS,
            draw_below: None,
        }
    }

    /// Draw the cluster of a request with `below`, which gives a number under
    /// the one it is given, each as likely as the others: the worker's generator
    /// (`BackendMap::draw_below` in `crates/proto/src/backends.rs`), so that a
    /// seed replays the clusters that a simulation drew
    /// (sozu-proxy/sozu#2009).
    pub(super) fn with_draw(mut self, below: &'a dyn Fn(NonZeroU64) -> u64) -> Self {
        self.draw_below = Some(below);
        self
    }

    /// A number under `total`. A view that routes has a generator: without one,
    /// the first target takes every request.
    fn draw_below(&self, total: NonZeroU64) -> u64 {
        debug_assert!(
            self.draw_below.is_some(),
            "a view that routes a request to one of several clusters draws"
        );
        self.draw_below.map_or(0, |below| below(total))
    }

    /// Use `attempts` as the backend connection attempt budget of a request
    /// whose cluster sets none: the worker's global value,
    /// `SessionManager::max_connection_attempts`
    /// (`crates/proto/src/admission/sessions.rs`).
    pub(super) fn with_max_connection_attempts(mut self, attempts: u32) -> Self {
        self.max_connection_attempts = attempts;
        self
    }

    /// The backend connection attempt budget of a request routed to
    /// `cluster_id`: the cluster's own `max_connection_attempts` when it sets
    /// one, the worker's otherwise (sozu-proxy/sozu#1800).
    pub(super) fn max_connection_attempts(&self, cluster_id: Option<&str>) -> u32 {
        cluster_id
            .and_then(|cluster_id| self.cluster(cluster_id))
            .and_then(|cluster| cluster.max_connection_attempts)
            .unwrap_or(self.max_connection_attempts)
    }

    /// Answer the question of `Router::decide_after_gate` "is this connection's backend
    /// still configured?" with `retired`.
    ///
    /// A backend connection names its cluster by id, and a cluster id outlives
    /// a `RemoveCluster` followed by an `AddCluster` of the same id, as it
    /// outlives a `RemoveBackend`. Only the embedder can tell whether the
    /// backend behind a [`BackendId`] is still part of the configuration, so
    /// the decision asks it here and never reuses a connection whose backend
    /// is retired: that connection drains the streams it carries and takes no
    /// new one.
    pub(super) fn with_backend_retired(mut self, retired: &'a dyn Fn(&BackendId) -> bool) -> Self {
        self.backend_retired = Some(retired);
        self
    }

    /// Whether `backend` has left the configuration since a connection was
    /// dialled to it.
    fn is_retired(&self, backend: &BackendId) -> bool {
        self.backend_retired.is_some_and(|retired| retired(backend))
    }

    /// The cluster `cluster_id` names, if the worker still holds one.
    #[inline]
    fn cluster(&self, cluster_id: &str) -> Option<&Cluster> {
        self.clusters.get(cluster_id)
    }

    /// Whether this listener is plaintext HTTP, which is what both legacy
    /// `https_redirect` sites gate on.
    fn is_http_listener(&self) -> bool {
        matches!(self.listener_kind, ListenerType::Http)
    }
}

/// What [`Router::plan_connect`] answers: either a finished decision, or a
/// step it needs the embedder to perform before it can finish.
///
/// The per-`(cluster, source-IP)` limit gate is the reason this exists. It is
/// not a read — it consults `SessionManager::cluster_ip_at_limit` **and**
/// calls `SessionManager::track_cluster_ip`, which mutates
/// `connections_per_cluster_ip`, worker-global state keyed on
/// `(cluster, ip)` across every session and read again by `crates/proto/src/tcp.rs`'s
/// own gate. A read-only view cannot carry a mutation, so the gate becomes a
/// returned step instead: the core resolves the cluster, hands the embedder
/// what to ask, and the embedder answers.
#[derive(Debug)]
pub(super) enum ConnectStep {
    /// No gate consultation was needed — the stream carries no source IP —
    /// so this is already the decision.
    Decided(ConnectPlan),
    /// The core resolved a cluster and needs the limit consulted, and
    /// updated, before it can go on. Answer with
    /// [`Router::plan_connect_resume`].
    CheckIpLimit(ConnectResume),
}

/// The phase-one results the core needs handed back to finish deciding, plus
/// what the embedder needs to consult the gate.
///
/// Opaque on purpose: the embedder reads the gate inputs through accessors
/// and cannot reach — or forge — the routing results the core parked here.
/// The cluster the gate is keyed on is not among them: `plan_connect` has
/// already stored it in the stream's `HttpContext`, and the embedder borrows
/// it from there rather than the resume carrying a copy of its own (#1583).
/// [`Router::plan_connect_resume`] takes it **by value**, so a resume cannot
/// be replayed; that is `H2Shell::settled` taking its parked target, applied
/// to this seam.
#[derive(Debug)]
pub(super) struct ConnectResume {
    h2: bool,
    frontend_should_stick: bool,
    ip: IpAddr,
    max_connections_per_ip: Option<u64>,
    cluster_retry_after: Option<u32>,
    max_connections_per_subnet: Option<u64>,
}

impl ConnectResume {
    /// The source IP the gate is keyed on — proxy-protocol-aware when
    /// present, falling back to `peer_addr`.
    pub(super) fn ip(&self) -> IpAddr {
        self.ip
    }
    /// The cluster's per-IP connection limit override, if it set one.
    pub(super) fn max_connections_per_ip(&self) -> Option<u64> {
        self.max_connections_per_ip
    }
    /// The cluster's `Retry-After` override, if it set one.
    pub(super) fn cluster_retry_after(&self) -> Option<u32> {
        self.cluster_retry_after
    }
    /// The cluster's per-SUBNET connection limit override, if it set
    /// one. Independent of `max_connections_per_ip`: the embedder
    /// consults both caps and admits only when both allow it.
    pub(super) fn max_connections_per_subnet(&self) -> Option<u64> {
        self.max_connections_per_subnet
    }
}

/// The embedder's answer to [`ConnectStep::CheckIpLimit`].
///
/// `Admitted` carries no payload on purpose: it means the embedder has
/// already *performed* the track, so there is nothing left for the core to
/// decide about it and no binding a later edit could reuse to ask a question
/// this variant has answered — the discipline
/// `H2WritableStateTarget::Flush` set by carrying no `bool`.
#[derive(Debug)]
pub(super) enum IpGateVerdict {
    /// Under the limit, and the embedder has tracked this `(cluster, ip)`.
    Admitted,
    /// At the limit. Carries the resolved `Retry-After` the core stashes on
    /// the stream for the 429 mapping to render or elide.
    AtLimit { retry_after: u32 },
}

/// What [`Router::plan_connect`] decided, for the embedder to fulfil.
///
/// Question 6 of [#1340](https://github.com/sozu-proxy/sozu/issues/1340): the
/// core decides and the embedder performs. This is the "returned request"
/// half of that, in the shape the socket-boundary extraction used four times
/// (`finalize_write` / `H2FinalizeTarget`, `flush_pending_control_frames` /
/// `H2ControlFlushTarget`, `dispatch_writable_state` / `H2WritableStateTarget`,
/// and `force_disconnect`'s inversion): the core answers a step, the caller
/// performs the effect, the caller calls back with the answer —
/// [`Router::commit_dialed`] here.
#[derive(Debug)]
pub(super) enum ConnectPlan {
    /// The stream was attached to the connection that is tied to its client, and
    /// nothing is left to perform. Carries no token on purpose: the
    /// attach is complete, so there is no binding a later edit could reuse to
    /// ask a question this variant has already answered — the discipline
    /// `H2WritableStateTarget::Flush` set by carrying no `bool`.
    Attached,
    /// The embedder must select a backend, and put the request on a connection to
    /// it: one that is open ([`Router::attach`]), or else a new one, which it dials,
    /// builds, registers and hands back to [`Router::commit_dialed`].
    Dial {
        /// The cluster routing resolved for this stream.
        cluster_id: ClusterId,
        /// Whether that cluster's backends speak HTTP/2.
        h2: bool,
        /// Whether the frontend asked for sticky-session affinity.
        frontend_should_stick: bool,
    },
}

/// The backend connections of one session, keyed and iterated by [`Token`].
///
/// A session almost always holds exactly one backend connection, and a
/// `BTreeMap` stores its values inline in 11-slot leaves: the first insertion
/// into one allocates eleven connections to hold that single one (#1610). The
/// lowest-token connection therefore lives inline in `first`, and only the others reach
/// the `BTreeMap`: one backend costs no allocation at all, and every point
/// operation stays `O(log n)` for the multi-backend sessions the module
/// header sizes.
///
/// Invariant: `first` is `None` only when `rest` is empty, and its token is
/// below every token in `rest`. Iteration is `first` then `rest`, which is the
/// total order on `Token` #1338 requires.
///
/// HAProxy needs no container here because a stream has one server
/// connection, reached by pointer (`include/haproxy/stream-t.h`, `scb`); a
/// mux session can hold several, hence the overflow map.
pub struct BackendConnections<Back: transport::Transport> {
    first: Option<(Token, Connection<Back>)>,
    rest: BTreeMap<Token, Connection<Back>>,
}

impl<Back: transport::Transport> BackendConnections<Back> {
    pub const fn new() -> Self {
        Self {
            first: None,
            rest: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        usize::from(self.first.is_some()) + self.rest.len()
    }

    pub fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    pub fn contains_key(&self, token: &Token) -> bool {
        self.get(token).is_some()
    }

    pub fn get(&self, token: &Token) -> Option<&Connection<Back>> {
        match &self.first {
            Some((first, connection)) if first == token => Some(connection),
            _ => self.rest.get(token),
        }
    }

    pub fn get_mut(&mut self, token: &Token) -> Option<&mut Connection<Back>> {
        match &mut self.first {
            Some((first, connection)) if first == token => Some(connection),
            _ => self.rest.get_mut(token),
        }
    }

    /// Insert `connection` under `token`, returning the one it replaces.
    pub fn insert(
        &mut self,
        token: Token,
        connection: Connection<Back>,
    ) -> Option<Connection<Back>> {
        match &mut self.first {
            None => {
                self.first = Some((token, connection));
                None
            }
            Some((first, held)) if *first == token => Some(std::mem::replace(held, connection)),
            Some((first, held)) if token < *first => {
                let displaced_token = std::mem::replace(first, token);
                let displaced = std::mem::replace(held, connection);
                self.rest.insert(displaced_token, displaced)
            }
            Some(_) => self.rest.insert(token, connection),
        }
    }

    /// Remove and return the connection under `token`.
    pub fn remove(&mut self, token: &Token) -> Option<Connection<Back>> {
        match &self.first {
            Some((first, _)) if first == token => {
                let removed = self.first.take();
                // Most often there is no other one, and no reason to copy one.
                if !self.rest.is_empty() {
                    self.first = self.rest.pop_first();
                }
                removed.map(|(_, connection)| connection)
            }
            _ => self.rest.remove(token),
        }
    }

    /// The connections in ascending `Token` order.
    pub fn iter(&self) -> BackendConnectionsIter<'_, Back> {
        let split: fn(&BackendEntry<Back>) -> (&Token, &Connection<Back>) =
            |(token, connection)| (token, connection);
        self.first.iter().map(split).chain(self.rest.iter())
    }

    /// The connections in ascending `Token` order, mutably.
    pub fn iter_mut(&mut self) -> BackendConnectionsIterMut<'_, Back> {
        let split: fn(&mut BackendEntry<Back>) -> (&Token, &mut Connection<Back>) =
            |(token, connection)| (&*token, connection);
        self.first.iter_mut().map(split).chain(self.rest.iter_mut())
    }

    pub fn keys(&self) -> impl Iterator<Item = &Token> {
        self.iter().map(|(token, _)| token)
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Connection<Back>> {
        self.iter_mut().map(|(_, connection)| connection)
    }
}

type BackendEntry<Back> = (Token, Connection<Back>);

/// [`BackendConnections::iter`]: the inline connection, then the overflow map.
pub type BackendConnectionsIter<'a, Back> = std::iter::Chain<
    std::iter::Map<
        std::option::Iter<'a, BackendEntry<Back>>,
        fn(&'a BackendEntry<Back>) -> (&'a Token, &'a Connection<Back>),
    >,
    std::collections::btree_map::Iter<'a, Token, Connection<Back>>,
>;

/// [`BackendConnections::iter_mut`]: the inline connection, then the overflow map.
pub type BackendConnectionsIterMut<'a, Back> = std::iter::Chain<
    std::iter::Map<
        std::option::IterMut<'a, BackendEntry<Back>>,
        fn(&'a mut BackendEntry<Back>) -> (&'a Token, &'a mut Connection<Back>),
    >,
    std::collections::btree_map::IterMut<'a, Token, Connection<Back>>,
>;

impl<'a, Back: transport::Transport> IntoIterator for &'a BackendConnections<Back> {
    type Item = (&'a Token, &'a Connection<Back>);
    type IntoIter = BackendConnectionsIter<'a, Back>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, Back: transport::Transport> IntoIterator for &'a mut BackendConnections<Back> {
    type Item = (&'a Token, &'a mut Connection<Back>);
    type IntoIter = BackendConnectionsIterMut<'a, Back>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<Back: transport::Transport> Default for BackendConnections<Back> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Back: transport::Transport + std::fmt::Debug> std::fmt::Debug for BackendConnections<Back> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

#[derive(Debug)]
pub struct Router<Back: transport::Transport> {
    pub backends: BackendConnections<Back>,
    pub configured_backend_timeout: Duration,
    pub configured_connect_timeout: Duration,
    /// Fallback readiness used when a backend token is missing from the map.
    /// This prevents panicking in the Endpoint trait methods that return references.
    pub(super) fallback_readiness: Readiness,
    /// Tokens of the backend connections a `Mux::ready` pass found dead,
    /// awaiting their removal from [`Self::backends`] later in that pass.
    ///
    /// Emptied at the start of every sweep and kept for its capacity, so a
    /// session whose backends close one after another allocates it once
    /// rather than once per pass that closes one (#1610).
    pub(super) dead_backends: Vec<Token>,
}

impl<Back: transport::Transport + std::fmt::Debug> Router<Back> {
    pub fn new(configured_backend_timeout: Duration, configured_connect_timeout: Duration) -> Self {
        Self::with_timeouts(configured_backend_timeout, configured_connect_timeout)
    }

    /// [`Router::new`], under the name that it had for the connections of another runtime.
    pub fn with_timeouts(
        configured_backend_timeout: Duration,
        configured_connect_timeout: Duration,
    ) -> Self {
        Self {
            backends: BackendConnections::new(),
            configured_backend_timeout,
            configured_connect_timeout,
            fallback_readiness: Readiness::new(),
            dead_backends: Vec::new(),
        }
    }

    /// Decide what this stream needs, without performing any of it.
    ///
    /// Routing, the cluster gate, the per-(cluster, source-IP) limit and the
    /// connection that is tied to its client all happen here. The selection of
    /// a backend, the other open connections, dialling, the slab session and the
    /// epoll registration do not: those are the embedder's, and this answers
    /// a [`ConnectPlan`] asking for them instead of reaching a
    /// `Rc<RefCell<dyn ProxySession>>` to do them itself.
    ///
    /// `session` is gone from this signature entirely — its single use was
    /// `L7Proxy::add_session`, which now happens in `Mux::ready_inner`.
    /// `proxy` remains for the three reads this still makes (`clusters`,
    /// `kind`, `sessions`) and for backend selection, both of which Question
    /// 6's borrowed-view step takes next.
    pub(super) fn plan_connect<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        stream_id: GlobalStreamId,
        context: &mut Context<L>,
        // The cluster-side configuration this decision reads, borrowed from
        // the embedder for the length of the call.
        view: &RoutingView<'_>,
    ) -> Result<ConnectStep, BackendConnectionError> {
        let stream = &mut context.streams[stream_id];
        // when reused, a stream should be detached from its old connection, if not we could end
        // with concurrent connections on a single endpoint
        if !matches!(stream.state, StreamState::Link) {
            error!(
                "{} stream {} expected to be in Link state, got {:?}",
                log_module_context!(stream.context),
                stream_id,
                stream.state
            );
            return Err(BackendConnectionError::MaxSessionsMemory);
        }
        #[cfg(debug_assertions)]
        context
            .debug
            .push(DebugEvent::Str(stream.context.get_route()));
        // The budget is resolved from the cluster the previous attempt routed
        // to. The first attempt has none yet, and needs none: every budget
        // allows at least one attempt.
        let max_attempts = view.max_connection_attempts(stream.context.cluster_id.as_deref());
        if u32::from(stream.attempts) >= max_attempts {
            incr!(
                names::backend::CONNECT_RETRIES_EXHAUSTED,
                stream.context.cluster_id.as_deref(),
                stream.context.backend_id.as_deref(),
                stream.context.cluster_metrics_incarnation()
            );
            return Err(BackendConnectionError::MaxConnectionRetries(
                stream.context.cluster_id.clone(),
            ));
        }
        // Whether an earlier attempt of THIS request already ran, read before
        // the increment below. `attempts` is zero when a request starts
        // (`Context::create_stream` for a new or recycled slot, the keep-alive
        // reset in `ConnectionH1::handle_write`), and a stream only comes back to
        // `Link` after an attempt that routed it: every routing error ends in
        // a default answer (`Mux::ready_inner`), and a failed `connect(2)`
        // fails after routing. An attempt that stopped for want of a buffer is
        // not counted (`Context::dial_lacks_buffer`), but it leaves the cluster
        // it was routed to, which no request starts with either.
        let retried = stream.attempts > 0 || stream.context.cluster_id.is_some();
        stream.attempts += 1;
        // A copy of the request belongs to the attempt that armed it
        // (`ConnectionH1::start_stream`). A pooled connection lost before it
        // took a byte leaves its copy armed and empty, and a dialled one
        // copies nothing: past this point
        // `Stream::can_replay_on_fresh_upstream` would take that copy for the
        // bytes the dialled connection was sent, and replay an empty request.
        // A replay has already taken its copy
        // (`Stream::queue_upstream_replay`).
        stream.forget_upstream_replay();

        // Borrow front mutably (so route_from_request can rewrite the request
        // line authority/path and inject request-side header edits before we
        // forward to the backend) plus context mutably (so it can stash
        // redirect_location / www_authenticate / original_authority /
        // headers_response). We split-borrow manually to keep the rest of
        // `connect` working with `stream_context` aliasing `stream.context`.
        //
        // A RETRY or a REPLAY skips routing entirely: routing runs once per
        // request, on its first attempt. Every decision it made (cluster,
        // legacy HTTPS redirect, SNI/authority binding, authentication,
        // request-side header edits) is baked into the front kawa, and the
        // stream's `HttpContext` keeps the rest (cluster, affinity key,
        // access-log tags, response edits).
        //
        // A retry re-links an untouched request after a dial that was refused,
        // timed out or failed (`EndStreamAction::Reconnect`, the failed
        // `connect(2)` re-queue, the re-link after a backend GOAWAY). Its
        // front kawa is intact, but it is the EDITED one, and routing is not
        // idempotent on it: an operator request header edit with a value is
        // inserted once more per attempt, and an edit that deleted a header
        // has run, so the Basic-auth check and the header predicates of the
        // frontend lookup no longer see it and could answer 401 or pick
        // another frontend.
        //
        // A replay is told apart by `front.consumed`, which is true only once
        // request bytes have left the front kawa: precisely the
        // `EndStreamAction::ReplayOnFreshBackend` case. Re-running routing
        // against a front kawa whose blocks are drained cannot reproduce its
        // decisions: the request line and headers it rewrites are no longer in
        // `front.blocks`, and `kawa::edit::insert_headers` has no anchor to place
        // injected headers at. Whatever the next `prepare` did emit would land
        // BEHIND the replayed bytes, because `Kawa::prepare` appends to `out`
        // while `Stream::queue_upstream_replay` prepends — a second, partial
        // copy of the request trailing the first on the same connection. A
        // replay whose dial then failed is a retry, over a front kawa as
        // drained as that.
        //
        // So a retry or a replay whose routing decision did not survive is
        // refused outright rather than re-routed: 502 is what the stream
        // would have received before the replay existed.
        //
        // The routed id, a handle on the route table's `ClusterId` and not a
        // copy, moves into `HttpContext::cluster_id`; everything after this
        // borrows or re-counts it, the embedder's gate included (#1583).
        let replaying = stream.front.consumed;
        let mut cluster = None;
        if !replaying && !retried {
            let (front_ref, stream_context_ref) = {
                let stream_split = &mut *stream;
                (&mut stream_split.front, &mut stream_split.context)
            };
            let routed = self
                .route_from_request(stream_context_ref, front_ref, &context.listener, view)
                .map_err(BackendConnectionError::RetrieveClusterError)?;
            // Derived here, where the routed cluster and the request's header
            // blocks are both in hand, and stored beside the cluster id: a
            // retry or a replay does not route again and reuses this key, as
            // it reuses the cluster.
            let context = &stream.context;
            cluster = view.cluster(&routed);
            let key = cluster.and_then(|cluster| {
                affinity_key(
                    cluster,
                    &stream.front,
                    context.session_address,
                    StickyCookie {
                        name: &context.sticky_name,
                        value: context.sticky_session_found.as_deref(),
                    },
                )
            });
            stream.context.affinity_key = key;
            stream.context.set_cluster_metrics_incarnation(
                crate::metrics::capture_cluster_metrics(routed.as_ref()),
            );
            stream.context.cluster_id = Some(routed);
        }
        let stream_context = &stream.context;
        // Only a retry or a replay can find it unset: routing has just stored
        // it otherwise.
        let Some(cluster_id) = stream_context.cluster_id.as_deref() else {
            return Err(BackendConnectionError::ReplayRefused(
                "no cluster_id survived the first attempt",
            ));
        };

        let (
            frontend_should_stick,
            frontend_should_redirect_https,
            h2,
            cluster_max_connections_per_ip,
            cluster_retry_after,
            cluster_max_connections_per_subnet,
        ) = cluster
            .or_else(|| view.cluster(cluster_id))
            .map(|cluster| {
                (
                    cluster.sticky_session,
                    cluster.https_redirect,
                    cluster.http2.unwrap_or(false),
                    cluster.max_connections_per_ip,
                    cluster.retry_after,
                    cluster.max_connections_per_subnet,
                )
            })
            .unwrap_or((false, false, false, None, None, None));

        // A request that went through an H1 backend connection carries H1 wire
        // bytes in `front.out`: a replay all of it (the H1 write path is the
        // only one that captures), a retry whatever that connection had
        // serialized and not sent. Its cluster must still resolve to H1 or the
        // H2 converter would frame raw H1 text as a DATA payload. A replay
        // that comes straight from its stale upstream is drained from
        // `pending_links` inside the very `ready()` pass that queued it, but
        // one whose dial then failed waited for that dial, and `clusters()`
        // may have changed since. Refuse it and let the caller answer 502:
        // the alternative is silent protocol corruption on the wire. A first
        // attempt has nothing in `front.out`, which only a backend connection
        // fills.
        if h2 && !stream.front.out.is_empty() {
            return Err(BackendConnectionError::ReplayRefused(
                "the cluster switched to HTTP/2 between attempts",
            ));
        }
        // No byte of this attempt has left: what a replay sends is whole again
        // in `front.out` (`Stream::queue_upstream_replay`). Left set, the flag
        // told `end_stream_decision` that the backend being dialled had the
        // request, and a refused connection answered 502 where any other
        // request goes to the next backend.
        stream.front.consumed = false;

        // ── Legacy `cluster.https_redirect` short-circuit ──
        //
        // Resolve the legacy HTTP→HTTPS redirect BEFORE per-(cluster,
        // source-IP) accounting so a redirect-only request never
        // consumes an IP slot. Otherwise a same-IP client iterating an
        // HTTP→HTTPS hop could trip 429 ahead of the 301 even though no
        // backend would have been opened. A duplicate guard that lived
        // here previously (rebase artefact — two identical
        // `if frontend_should_redirect_https && …` blocks back-to-back)
        // is folded into this single early-return.
        // A redirect policy of the frontend already returns
        // from `route_from_request` with the same error, so this only
        // handles the legacy cluster-level path that doesn't surface
        // from `route_from_request`.
        if frontend_should_redirect_https && view.is_http_listener() {
            return Err(BackendConnectionError::RetrieveClusterError(
                RetrieveClusterError::HttpsRedirect,
            ));
        }

        // Per-(cluster, source-IP) connection limit gate. Runs AFTER cluster
        // resolution AND legacy redirect emission (so a 401/421/redirect
        // frontend never trips the limit) and BEFORE any backend selection
        // (so a rejection consumes neither a backend pool slot nor a retry
        // budget). The check uses the source IP from the per-stream
        // `HttpContext.session_address`, which is the proxy-protocol-aware
        // client address when present, falling back to `peer_addr`. The
        // limit governs distinct **frontend connections** per
        // `(cluster, ip)`: an H2 session multiplexing N streams to the same
        // cluster from the same IP still consumes a single slot.
        // This is where phase one ends. The gate needs `SessionManager`, which
        // the core does not hold and cannot be handed as a read-only view
        // because consulting it is only half of what happens here — the other
        // half is `track_cluster_ip`, a mutation of worker-global state. So
        // the core stops, says what to ask, and resumes on the answer.
        //
        // A stream with no source address skips the gate entirely, exactly as
        // before, and is decided outright.
        let Some(ip) = stream_context.session_address.map(|sa| sa.ip()) else {
            return self
                .decide_after_gate(stream_id, context, view, h2, frontend_should_stick)
                .map(ConnectStep::Decided);
        };
        Ok(ConnectStep::CheckIpLimit(ConnectResume {
            h2,
            frontend_should_stick,
            ip,
            max_connections_per_ip: cluster_max_connections_per_ip,
            cluster_retry_after,
            max_connections_per_subnet: cluster_max_connections_per_subnet,
        }))
    }

    /// Finish a decision the embedder paused at
    /// [`ConnectStep::CheckIpLimit`].
    ///
    /// Takes `resume` **by value**, so a parked decision cannot be resumed
    /// twice. The return type is [`ConnectPlan`], not [`ConnectStep`], so a
    /// second gate consultation is not merely wrong but unrepresentable.
    pub(super) fn plan_connect_resume<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        stream_id: GlobalStreamId,
        context: &mut Context<L>,
        view: &RoutingView<'_>,
        resume: ConnectResume,
        verdict: IpGateVerdict,
    ) -> Result<ConnectPlan, BackendConnectionError> {
        if let IpGateVerdict::AtLimit { retry_after } = verdict {
            // Stash the resolved retry value on the stream so the mux's
            // `BackendConnectionError` -> 429 mapping can render (or elide)
            // the `Retry-After` header without re-deriving the override
            // chain. The embedder resolved it; the core only records it.
            context.streams[stream_id].context.retry_after_seconds =
                Some(retry_after).filter(|v| *v > 0);
            return Err(BackendConnectionError::TooManyConnectionsPerIp {
                cluster_id: context.streams[stream_id]
                    .context
                    .cluster_id
                    .clone()
                    .unwrap_or_default(),
            });
        }
        self.decide_after_gate(
            stream_id,
            context,
            view,
            resume.h2,
            resume.frontend_should_stick,
        )
    }

    /// Everything the decision does once the gate has answered: put the request on the
    /// connection that is for this client alone, or ask for a backend.
    ///
    /// One body shared by both the gated and the ungated entry, so the two
    /// cannot drift — the thing a split like this most easily gets wrong.
    ///
    /// The cluster is read from the stream's `HttpContext`, where
    /// `plan_connect` stored the routed id, rather than handed in as a copy.
    ///
    /// A connection that is tied to its client ([`Tie::Client`]) serves that client before
    /// anything is selected: the backend knows him there, and on no other one. Any other
    /// request gets its backend first and its connection after, wherever that one comes from
    /// (`Mux::connect_to_backend`), and so does one that failed on such a connection
    /// ([`Stream::wants_new_connection`]).
    fn decide_after_gate<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        stream_id: GlobalStreamId,
        context: &mut Context<L>,
        view: &RoutingView<'_>,
        h2: bool,
        frontend_should_stick: bool,
    ) -> Result<ConnectPlan, BackendConnectionError> {
        let stream_context = &context.streams[stream_id].context;
        let Some(cluster_id) = stream_context.cluster_id.as_ref() else {
            error!(
                "{} stream {} reached the backend decision without a routed cluster",
                log_module_context!(stream_context),
                stream_id
            );
            return Err(BackendConnectionError::MaxSessionsMemory);
        };
        // A connection whose backend has left the configuration is never reused, even
        // when a cluster of the same id is configured again.
        let is_private = |its_cluster: &ClusterId, backend: &BackendId| {
            let is_known_there = backend.tie == Tie::Client;
            is_known_there && its_cluster == cluster_id && !view.is_retired(backend)
        };
        let private = if context.streams[stream_id].wants_new_connection(h2) {
            None
        } else {
            self.open_connection(h2, is_private)
        };
        trace!(
            "{} connect: (stick={}, h2={}) -> (private={:?})",
            log_module_context!(stream_context),
            frontend_should_stick,
            h2,
            private
        );
        if let Some(token) = private {
            self.attach(stream_id, context, token)?;
            return Ok(ConnectPlan::Attached);
        }
        // The plan carries a handle on the routed id, which the connection of this request
        // names if it is a new one.
        Ok(ConnectPlan::Dial {
            cluster_id: cluster_id.clone(),
            h2,
            frontend_should_stick,
        })
    }

    /// The connection of this session, among those to a backend that `leads_there`
    /// accepts, that takes one more request now: HTTP/2 when `h2` says so, HTTP/1.1
    /// otherwise.
    ///
    /// - HTTP/2: of the established connections, the one with the fewest streams, and the
    ///   lowest token on a tie. Without any, one that is being dialled, with room for
    ///   one more stream.
    /// - HTTP/1.1: the first one that waits for a request and has no unexamined input.
    pub(super) fn open_connection(
        &self,
        h2: bool,
        leads_there: impl Fn(&ClusterId, &BackendId) -> bool,
    ) -> Option<Token> {
        let mut found = None;
        let mut fewest_streams = usize::MAX;
        for (token, connection) in &self.backends {
            let Position::Client(cluster_id, backend, status) = connection.position() else {
                error!(
                    "{} Backend connection unexpectedly behaves like a server",
                    log_module_context!()
                );
                continue;
            };
            if !leads_there(cluster_id, backend) {
                continue;
            }
            match (connection, status) {
                // An idle connection with an input edge recorded is passed
                // over: what the edge announces was sent before this request,
                // so it is not its response (RFC 9112 §9.2). The dead-backend
                // sweep of `Mux::ready_inner`
                // (`crates/proto/src/protocol/mux/mod.rs`) examines the edge
                // later in this pass and closes the connection or clears it.
                (Connection::H1(_), BackendStatus::KeepAlive)
                    if !h2 && !connection.has_unexamined_input() =>
                {
                    return Some(*token);
                }
                (Connection::H2(h2c), BackendStatus::Connected | BackendStatus::Connecting(_))
                    if h2 =>
                {
                    let streams = h2c.core.stream_count();
                    // Those of a connection that is being dialled count against the
                    // default limit until the SETTINGS of the backend arrive, and
                    // `ConnectionH2::start_stream` refuses the one past it.
                    let limit = h2c.core.peer_settings.settings_max_concurrent_streams as usize;
                    let is_established = matches!(status, BackendStatus::Connected);
                    // One whose backend has closed its side stays only to deliver
                    // what it had sent (`Connection::has_buffer_pressure`).
                    let is_ending = connection.is_draining() || connection.peer_closed();
                    if streams >= limit || is_established && is_ending {
                        continue;
                    }
                    if is_established && streams < fewest_streams {
                        fewest_streams = streams;
                        found = Some(*token);
                    } else if !is_established && fewest_streams == usize::MAX {
                        found = Some(*token);
                    }
                }
                _ => {}
            }
        }
        debug_assert!(
            found.is_none_or(|token| self.backends.contains_key(&token)),
            "a request goes on a connection that the session has"
        );
        found
    }

    /// Put the request of `stream_id` on `token`, a connection of this session that is open
    /// already ([`Self::open_connection`], or one that was at rest in the worker).
    ///
    /// It counts `backend.pool.hit`. `backend.pool.miss` counts the requests that find
    /// none (`Mux::connect_to_backend`, `crates/proto/src/protocol/mux/mod.rs`).
    pub(super) fn attach<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        stream_id: GlobalStreamId,
        context: &mut Context<L>,
        token: Token,
    ) -> Result<(), BackendConnectionError> {
        incr!(names::backend::POOL_HIT);
        let Some(connection) = self.backends.get_mut(&token) else {
            error!(
                "{} reused backend token {:?} missing from backends map",
                log_module_context!(context.http_context(stream_id)),
                token
            );
            return Err(BackendConnectionError::MaxSessionsMemory);
        };
        trace!(
            "{} reused backend: {:#?}",
            log_module_context!(context.http_context(stream_id)),
            connection
        );
        // Before any per-stream state is committed.
        if !connection.start_stream(stream_id, context) {
            error!(
                "{} Backend rejected stream start (max concurrent streams reached)",
                log_module_context!(context.http_context(stream_id))
            );
            return Err(BackendConnectionError::MaxSessionsMemory);
        }
        // Both values are read off the connection's own `BackendId`; the id
        // is an `Rc` clone, not a heap copy (#1579). They are identity,
        // immutable for the life of the registry entry: the answer the
        // registry borrow used to give, without the core holding the handle.
        if let Position::Client(_, backend, _) = connection.position() {
            let stream = &mut context.streams[stream_id];
            stream.context.backend_id = Some(Rc::clone(&backend.backend_id));
            stream.context.backend_address = Some(backend.address);
            stream.metrics.backend_id = Some(Rc::clone(&backend.backend_id));
            stream.metrics.backend_start();
            stream.metrics.backend_connected();
        }
        context.link_stream(stream_id, token);
        Ok(())
    }

    /// Take ownership of a backend connection the embedder dialled, built and
    /// registered, and attach `stream_id` to it.
    ///
    /// The reply half of [`ConnectPlan::Dial`]. By the time this runs the
    /// embedder has already proved the connection usable — `start_stream`
    /// returned true and the epoll registration succeeded — so this performs
    /// the two steps that are the router's own: taking the connection into
    /// the backend map under its token, and linking the stream to it.
    ///
    /// Deliberately infallible. Every way the dial could fail is decided
    /// before the caller reaches here, which is what keeps the CWE-400
    /// rollback discipline in one place instead of split across the seam.
    pub(super) fn commit_dialed<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        stream_id: GlobalStreamId,
        context: &mut Context<L>,
        token: Token,
        connection: Connection<Back>,
    ) {
        // No timer arming here: the connection arms its own connect-timeout
        // DEADLINE at construction and the `Mux` adapter reflects it onto the
        // wheel when `ready()` reschedules, which is the same pass this runs
        // in. Until that reschedule no wheel entry exists — which is what the
        // caller's rollback paths want, since they drop the connection
        // without ever reaching here.
        self.backends.insert(token, connection);
        context.link_stream(stream_id, token);
    }

    fn route_from_request<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        context: &mut HttpContext,
        front: &mut super::GenericHttpStream,
        listener: &Rc<RefCell<L>>,
        view: &RoutingView<'_>,
    ) -> Result<ClusterId, RetrieveClusterError> {
        let (host, uri, method) = match context.extract_route() {
            Ok(tuple) => tuple,
            Err(cluster_error) => {
                // The HPACK decoder accepts an HTTP/2 `:path` or `:authority`
                // that is not UTF-8, and `HttpContext::on_request_headers`
                // (`crates/proto/src/protocol/kawa_h1/editor.rs`) leaves such a field
                // unset. The client sent it, so the caller answers 400
                // (`RetrieveClusterError::NoPath` and its siblings, in
                // `crates/proto/src/protocol/mux/mod.rs`) and this is logged at
                // `debug` only: an `error` line per request would let any
                // client fill the log.
                debug!(
                    "{} cannot route a request whose method, authority or path is unreadable: {}",
                    log_module_context!(context),
                    cluster_error
                );
                return Err(cluster_error);
            }
        };
        // ── TLS cert SAN ↔ HTTP :authority binding ────────────────────────
        // Reject any request whose `:authority` is not covered by a SAN of
        // the certificate Sōzu actually served at the TLS handshake, with
        // RFC 6125 §6.4.3 wildcard handling. Without this binding, an
        // attacker holding a valid certificate for tenant A could open TLS
        // with SNI=A then send an H2 stream with `:authority=tenantB.…` and
        // reach tenant B's backend, crossing the TLS trust boundary
        // (CWE-346 / CWE-444). The H2 spec explicitly allows browsers to
        // coalesce streams onto a connection whenever the server is
        // authoritative for the new origin (RFC 7540 §9.1.1 / RFC 9113
        // §9.1.1), which "authoritative" means "covered by a SAN of the
        // served cert"; rejecting coalesced streams as 421 caused the
        // user-visible bug this predicate fixes (RFC 9110 §15.5.20).
        //
        // Plaintext listeners bypass the check (SNI is always `None`).
        // A connection whose SNI no certificate covers was served the generated
        // one and carries no SAN snapshot (`tls_cert_names` is `None`): the
        // authority must then be the SNI itself (`authority_matches_sni`). A
        // TLS connection without SNI skips the check like a plaintext one, but
        // the certificate resolver refuses such a handshake, so it never gets
        // here.
        // Operators may opt out per-listener via
        // `HttpsListenerConfig::strict_sni_binding = false`.
        if let Some(sni) = context
            .tls_server_name
            .as_deref()
            .filter(|_| context.strict_sni_binding)
        {
            let matched: Option<&str> = match context.tls_cert_names.as_deref() {
                Some(cert_names) => authority_matched_cert_name(host, cert_names),
                None => {
                    if authority_matches_sni(host, sni) {
                        Some(sni)
                    } else {
                        None
                    }
                }
            };
            match matched {
                Some(matched_name) => {
                    // Real coalescing = matched SAN differs from the SNI's
                    // value after the matcher's port-strip + ASCII case
                    // folding. Same-name requests are the common
                    // non-coalesced path; do not pollute the counter or
                    // logs with them. The ALPN=`h2` gate leaves out the
                    // requests of an HTTP/1.1 connection, which are routed
                    // here too: a second `Host:` on a keep-alive connection
                    // is not coalescing.
                    if !authority_matches_sni(host, sni) && context.tls_alpn == Some("h2") {
                        incr!(names::h2::COALESCING_ACCEPTED);
                        log_coalescing_accepted(context, host, sni, matched_name);
                    }
                }
                None => {
                    incr!(names::http::SNI_AUTHORITY_MISMATCH);
                    log_sni_authority_mismatch(
                        context,
                        host,
                        sni,
                        context.tls_cert_names.as_deref().map(Vec::as_slice),
                    );
                    return Err(RetrieveClusterError::SniAuthorityMismatch {
                        sni: sni.to_owned(),
                        authority: host.to_owned(),
                    });
                }
            }
        }

        // A path that does not start with `/` (other than an empty path, a
        // bare query and the `*` of `OPTIONS *`) is what kawa leaves when it
        // ends an absolute-form authority at `#`, or above 0x9F under
        // `tolerant-http1-parser`. No reading applies to it and a frontend
        // whose `path` is omitted matches it, so it gets the divergence
        // refusal, counted and logged below, before any lookup. An HTTP/1.1
        // target holding `#` is refused earlier, by
        // `HttpContext::on_request_headers`, so for it this is a second line.
        let route_result = if is_routable(uri.as_bytes(), method) {
            listener
                .borrow()
                .frontend_from_request(host, uri, method, &FrontRequestHeaders(front))
        } else {
            Err(FrontendFromRequestError::PathDivergence(
                RouterError::PathDivergence {
                    method: method.to_owned(),
                    host_bytes: host.len(),
                    path_bytes: uri.len(),
                },
            ))
        };

        let route = match route_result {
            Ok(route) => route,
            Err(frontend_error) => {
                if let FrontendFromRequestError::PathDivergence(_) = frontend_error {
                    incr!(names::http::PATH_DIVERGENCE);
                    log_path_divergence(context, host, uri);
                } else {
                    trace!("{} {}", log_module_context!(context), frontend_error);
                }
                return Err(RetrieveClusterError::RetrieveFrontend(frontend_error));
            }
        };

        // ── Resolve the routing decision ──────────────────────────────────
        // Snapshot the policy fields we need before consuming `route`, then
        // map each policy outcome to either an early-error variant (which
        // the caller turns into a default answer) or a cluster_id (which
        // proceeds to backend connect).
        let RouteResult {
            cluster_id,
            weighted_clusters,
            redirect,
            redirect_scheme,
            redirect_template,
            rewritten_host,
            rewritten_path,
            rewritten_port,
            headers_request,
            headers_response,
            required_auth: frontend_required_auth,
            tags,
            answer_status,
        } = route;

        // The matched frontend rule is the only correct owner of the
        // access-log tags, so stash them here — before every early return
        // below, so a redirect, a 401 and a backend-connect failure log
        // them too. The listener's `BTreeMap<String, CachedTags>` cannot
        // do this job: it is written under the frontend rule's hostname
        // and read under the request's authority, two spellings that only
        // coincide for an exact literal frontend (sozu#1379).
        //
        // No `..` in the destructure above, deliberately: that wildcard is
        // exactly how `tags` was dropped on the floor for as long as the
        // bug lived. A future `RouteResult` field now has to be routed
        // here explicitly or the build breaks.
        context.tags = tags;

        // ── Weighted clusters ─────────────────────────────────────────────
        // Several clusters share the requests of this frontend
        // (sozu-proxy/sozu#2009): draw the one of this request. From here on it
        // is an ordinary request of that cluster, so everything below reads the
        // policies of the drawn cluster. Drawn here and not by the lookup, which
        // reads the path several times, and once per request: a retry or a replay
        // does not come back here (`Router::plan_connect`), so it stays on this
        // cluster, and a cluster without an available backend answers its share
        // 503.
        let cluster_id = match weighted_clusters.as_deref() {
            None => cluster_id,
            Some(clusters) => {
                debug_assert!(
                    cluster_id.is_none() && redirect == RedirectPolicy::Forward,
                    "weighted clusters stand in for the cluster of a frontend that forwards"
                );
                Some(clusters.draw(|total| view.draw_below(total)).clone())
            }
        };

        // ── 0. Explicit `RedirectPolicy::SILENT_CLOSE` ────────────────────
        // nginx `return 444` parity (sozu-proxy/sozu#767): the request is
        // refused without writing a single response byte. Resolved before
        // every other policy, and before the cluster lookup it does not need,
        // so it holds whether or not a cluster is bound; the caller resets the
        // H2 stream or closes the H1 connection.
        if matches!(redirect, RedirectPolicy::SilentClose) {
            trace!("{} RouteResult::silent_close", log_module_context!(context));
            return Err(RetrieveClusterError::SilentClose);
        }

        // ── HSTS (RFC 6797) snapshot hoist for HTTPS ──────────────────────
        // The response snapshot is built in two passes so HSTS reaches
        // every HTTPS response code (RFC 6797 §8.1 — including
        // proxy-generated 3xx / 401 / 5xx default answers) WITHOUT
        // changing the pre-PR scope of operator-defined `Append`
        // response headers (which only apply on the regular forward
        // path).
        //
        // Pass 1 (here, before any early return): for HTTPS only, copy
        // ONLY the HSTS-class typed edits (`SetIfAbsent | Set`). These
        // need to land on default answers — `set_default_answer_with_retry_after`
        // bypasses the post-forward copy below.
        //
        // Pass 2 (post-forward, end of function): copy EVERY edit
        // (including operator `Append` headers). Runs only on the
        // regular forward path because the early returns short-circuit
        // before reaching it.
        //
        // Plain-HTTP listeners are skipped here per RFC 6797 §7.2 (no
        // STS over plaintext) — defense in depth on top of the
        // TOML-time `ConfigError::HstsOnPlainHttp` and the worker IPC
        // `ProxyError::HstsOnPlainHttp` rejects.
        if matches!(context.protocol, crate::Protocol::HTTPS) {
            snapshot_response_edits(&mut context.headers_response, &headers_response, |e| {
                matches!(e.mode, HeaderEditMode::SetIfAbsent | HeaderEditMode::Set)
            });
        }

        // ── Explicit `RedirectPolicy::ANSWER` ─────────────────────────────
        // HAProxy `http-request deny deny_status <code>` parity
        // (sozu-proxy/sozu#1962): the worker answers the configured status
        // itself and never contacts a backend. After the HSTS hoist, so the
        // answer carries the HSTS edits on HTTPS like every default answer;
        // after the silent close, which has no response at all; before the
        // rewritten path and host checks, whose output this answer never
        // reads (`RouteResult::from_frontend` builds none for it); before the
        // clusterless deny, so it holds with or without a cluster, and before
        // `required_auth`, so it is never a 401. The frontend's ordinary
        // response header edits are left out, as for a redirect or a 401.
        // `HttpContext::cluster_id` stays unset, as on every early return
        // here, so the listener's `answers` template applies, never a
        // cluster's.
        if let Some(status) = answer_status {
            debug_assert!(
                matches!(redirect, RedirectPolicy::Answer),
                "only an Answer frontend carries an answer status"
            );
            debug_assert!(
                sozu_command::config::FRONTEND_ANSWER_STATUSES.contains(&status),
                "the router stores only a supported answer status"
            );
            trace!(
                "{} RouteResult::answer {}",
                log_module_context!(context),
                status
            );
            return Err(RetrieveClusterError::FrontendAnswer(status));
        }
        debug_assert!(
            !matches!(redirect, RedirectPolicy::Answer),
            "an Answer frontend always carries its status"
        );

        // ── Rewritten path shape ──────────────────────────────────────────
        // `rewritten_path` is the template's output with request bytes
        // copied into it raw. It has exactly two readers below — the
        // `Location` of an explicit 3xx and the request target sent to the
        // backend — and both are reached only through here, so one check
        // covers them. A path that does not start with `/` lands right after
        // the authority (`$PATH[1]` = `@evil.example/x` gives
        // `http://host@evil.example/x`) or goes out as an absolute-form
        // target; a dot segment escapes the prefix the template wrote
        // (`/tenant-a/../tenant-b/secret`). The one completion is the empty
        // path, or a query alone, which is given its `/`; anything else is
        // used exactly as the template built it, or the request is answered
        // 400. After the HSTS hoist, so the 400 carries the HSTS edits on
        // HTTPS; after the silent close, which the documentation says wins
        // over every rewrite; before the `required_auth` check, so such a
        // request is a 400, never a 401.
        let rewritten_path = rewritten_path.map(complete_empty_rewritten_path);
        if let Some(path) = rewritten_path.as_deref()
            && let Err(refusal) = check_rewritten_path(path)
        {
            incr!(names::http::REWRITTEN_PATH_REFUSED);
            log_rewritten_path_refused(context, path, refusal);
            return Err(RetrieveClusterError::RewrittenPathRefused(refusal.as_str()));
        }

        // ── Rewritten host shape ──────────────────────────────────────────
        // `rewritten_host` is `Some` only for a frontend that sets
        // `rewrite_host`, and its `$PATH[n]` captures carry request bytes raw.
        // Its two readers are the same as the path's: the authority of an
        // explicit 3xx `Location` and the authority sent to the backend.
        // Anything but `host[:port]` moves the authority: `$PATH[1].internal`
        // with `$PATH[1]` = `a@evil.example/x` redirects to `evil.example`, and
        // `evil.example?` sends `Host: evil.example?.internal`. Same placement
        // as the path check, for the same reasons. `rewritten_port` is read
        // by the redirect alone, whose `build_redirect_location` drops a
        // digits-only `:port` of this host before it appends its own, so a
        // `host:1` here and a `rewrite_port` never make `host:1:2`.
        if let Some(host) = rewritten_host.as_deref()
            && let Err(refusal) = check_rewritten_host(host)
        {
            incr!(names::http::REWRITTEN_HOST_REFUSED);
            log_rewritten_host_refused(context, host, refusal);
            return Err(RetrieveClusterError::RewrittenHostRefused(refusal.as_str()));
        }

        // Look up cluster-side policy knobs once. The values we need are:
        //  - `https_redirect` (legacy) and `https_redirect_port` for the 301 location URL
        //  - `authorized_hashes` and `www_authenticate` for the 401 path
        let (legacy_https_redirect, https_redirect_port, authorized_hashes, www_authenticate) =
            match cluster_id.as_deref() {
                Some(id) => view
                    .cluster(id)
                    .map(|c| {
                        (
                            c.https_redirect,
                            c.https_redirect_port,
                            c.authorized_hashes.clone(),
                            c.www_authenticate.clone(),
                        )
                    })
                    .unwrap_or((false, None, Vec::new(), None)),
                None => (false, None, Vec::new(), None),
            };

        // ── 1. Explicit redirect policies ──────────────────────────────
        // Resolved BEFORE the clusterless-deny branch so a frontend that
        // declares `redirect = permanent | found | see_other |
        // temporary_redirect | permanent_redirect` emits the matching 3xx
        // even when no cluster is bound. This is the canonical "moved" shape
        // from the original proposal in #1161 and is the only way to express
        // "this hostname has moved" without standing up a dummy cluster. The block does not read
        // `cluster_id`; per-cluster values (`https_redirect_port`,
        // `www_authenticate`, …) default to safe sentinels at the cluster
        // lookup above when `cluster_id` is `None`, so the reorder is
        // data-flow-safe.
        //
        // Status code mapping (#1009, #2010):
        //   Permanent          → 301 (RFC 9110 §15.4.2)
        //   Found              → 302 (RFC 9110 §15.4.3) — UA may rewrite POST→GET
        //   SeeOther           → 303 (RFC 9110 §15.4.4) — followed with a GET
        //   TemporaryRedirect  → 307 (RFC 9110 §15.4.8) — method MUST be preserved
        //   PermanentRedirect  → 308 (RFC 9110 §15.4.9) — method MUST be preserved
        let redirect_status = match redirect {
            RedirectPolicy::Permanent => Some(301u16),
            RedirectPolicy::Found => Some(302u16),
            RedirectPolicy::SeeOther => Some(303u16),
            RedirectPolicy::TemporaryRedirect => Some(307u16),
            RedirectPolicy::PermanentRedirect => Some(308u16),
            // Forward / Unauthorized are handled by other branches
            // below; keeping them named here forces an exhaustive
            // match so a future RedirectPolicy variant doesn't
            // silently fall through to `None`.
            RedirectPolicy::Forward
            | RedirectPolicy::Unauthorized
            | RedirectPolicy::SilentClose
            | RedirectPolicy::Answer => None,
        };
        if let Some(status_code) = redirect_status {
            let scheme = resolve_redirect_scheme(redirect_scheme, context);
            let port = rewritten_port.map(|p| p as u32).or(https_redirect_port);
            // Feed the rewritten host AND path into the `Location` URL
            // when the frontend's RewriteParts populated them. Without
            // this, a `redirect = permanent` frontend with
            // `rewrite_host = "new.example.com"` would serve clients
            // back to the original `Host:` header, defeating the
            // documented `old → new` shape.
            // The host_override path also keeps `:port` stripping
            // intact: `build_redirect_location` removes any `:port` on
            // the override before reapplying `port_suffix`.
            context.redirect_location = Some(build_redirect_location(
                scheme,
                context,
                port,
                rewritten_host.as_deref(),
                rewritten_path.as_deref(),
            ));
            // Stash the frontend's `redirect_template` (when set) so the
            // 3xx default-answer path can render it via
            // `HttpAnswers::render_inline_redirect` instead of the
            // listener / cluster default. Without this stash the field
            // flows into `RouteResult` only to be dropped by the
            // wildcard destructure below, so the operator-supplied
            // template has no observable effect on the rendered
            // redirect.
            context.frontend_redirect_template = redirect_template;
            // Stash the resolved status so the answer engine picks the
            // matching default template and `http.<status>.redirection`
            // counter.
            context.redirect_status = Some(status_code);
            return Err(RetrieveClusterError::HttpsRedirect);
        }

        // ── 2. Explicit `RedirectPolicy::UNAUTHORIZED` or clusterless deny ─
        // Reached when the frontend either explicitly asks for 401 or has
        // no backing cluster and no `Permanent` redirect to honour. The
        // `Forward + cluster_id == None` combination collapses here so
        // legacy clusterless frontends still emit 401 by default.
        if matches!(redirect, RedirectPolicy::Unauthorized) || cluster_id.is_none() {
            context.www_authenticate = www_authenticate.clone();
            trace!("{} RouteResult::deny", log_module_context!(context));
            return Err(RetrieveClusterError::UnauthorizedRoute);
        }

        let Some(cluster_id) = cluster_id else {
            // Guarded by the clusterless-deny branch immediately above;
            // the `is_none()` arm has already returned `UnauthorizedRoute`
            // by the time control reaches here.
            unreachable!("cluster_id was checked Some above")
        };

        // ── 3. Legacy `cluster.https_redirect` (HTTP-only listeners) ───────
        // The caller (`Router::plan_connect`) emits the actual 301 only on
        // `ListenerType::Http`; gate the URL stash on the same predicate
        // so an HTTPS listener never carries a stale `redirect_location`
        // into a downstream default-answer path.
        if legacy_https_redirect && view.is_http_listener() {
            let port = https_redirect_port;
            context.redirect_location =
                Some(build_redirect_location("https", context, port, None, None));
        }

        // ── 4. Basic auth check (only when `required_auth` was set) ────────
        // The check iterates the full hash list in constant time (see
        // `crate::protocol::mux::auth::check_basic`) so the time spent
        // does not leak which hash matched, or whether any did at all.
        // On failure, stash the cluster's `www_authenticate` realm so the
        // 401 default-answer can render the matching `WWW-Authenticate`
        // header. An empty realm causes the template engine to elide the
        // header entirely (`or_elide_header = true`).
        if frontend_required_auth
            && !crate::protocol::mux::auth::check_basic(front, &authorized_hashes)
        {
            context.www_authenticate = www_authenticate.clone();
            trace!(
                "{} basic-auth check failed; emitting 401",
                log_module_context!(context)
            );
            return Err(RetrieveClusterError::UnauthorizedRoute);
        }

        // ── 5. Request-side mutations on the front kawa ────────────────────
        // From here on the route is a Forward — apply the frontend's
        // rewrite + header policy to the request kawa so the backend
        // wire carries the operator-configured shape.
        apply_request_rewrites_and_headers(
            front,
            context,
            rewritten_host.as_deref(),
            rewritten_path.as_deref(),
            &headers_request,
        );

        // Pass 2 of the response-snapshot copy (see the HSTS hoist
        // above). Runs unconditionally on the regular forward path
        // (the early returns above bypass this site, which keeps the
        // default-answer scope as HSTS-only). Copies EVERY edit so
        // operator-defined `Append` response headers reach
        // backend-served responses on both HTTP and HTTPS listeners,
        // preserving their pre-PR scope.
        snapshot_response_edits(&mut context.headers_response, &headers_response, |_| true);

        Ok(cluster_id)
    }

    /// Pick the backend for an already-routed request and stamp its identity
    /// onto the request's [`HttpContext`].
    ///
    /// Takes no listener handle: every listener-derived value this needs —
    /// `sticky_name` above all — is already on the `HttpContext` that
    /// `Context::create_stream` filled when the request arrived, and reading
    /// the listener again here would be exactly the mid-request reload leak
    /// `LIFECYCLE.md` §2.5 rules out.
    ///
    /// Takes no proxy handle either: the backend set arrives as `selector`, a
    /// capability borrowed for this one call (see [`BackendSelector`]).
    ///
    /// Returns the chosen backend. Nothing is dialled: the caller puts the request on a
    /// connection that is open, or connects to [`BackendId::address`] (#1684).
    pub fn backend_from_request(
        &self,
        cluster_id: &str,
        frontend_should_stick: bool,
        context: &mut HttpContext,
        selector: &mut dyn BackendSelector,
    ) -> Result<BackendId, BackendConnectionError> {
        // Spelled out rather than folded into the selector's signature: a
        // cookie the client sent to a frontend that does not stick is
        // ignored, exactly as the `(false, Some(_))` arm of the match this
        // replaced ignored it.
        let affinity = if frontend_should_stick {
            Affinity::Sticky(context.sticky_session_found.as_deref())
        } else {
            Affinity::Unpinned
        };
        let selected = selector
            .select(cluster_id, affinity, context.affinity_key)
            .map_err(|backend_error| {
                trace!("{} {}", log_module_context!(context), backend_error);
                BackendConnectionError::Backend(backend_error)
            })?;
        debug_assert_eq!(
            selected.sticky_session.is_some(),
            frontend_should_stick,
            "a selector resolves a sticky cookie exactly when the frontend sticks"
        );

        // `context.sticky_name` is the name `Context::create_stream` captured
        // when this request arrived, and it stays that name to the end of the
        // request. Re-reading the listener here used to hand an in-flight
        // request a cookie name an operator installed after it started — the
        // request would then have been matched on the old name and answered
        // with a `Set-Cookie` under the new one. A reload applies from the
        // next request (`LIFECYCLE.md` §2.5).
        if let Some(sticky_session) = selected.sticky_session {
            context.sticky_session = Some(sticky_session);
        }

        context.backend_id = Some(Rc::clone(&selected.backend.backend_id));
        context.backend_address = Some(selected.backend.address);

        Ok(selected.backend)
    }
}

/// The worker's backend set, as the one capability
/// [`Router::backend_from_request`] needs from it: pick a backend.
///
/// Question 12 of [#1340](https://github.com/sozu-proxy/sozu/issues/1340)
/// asked for a borrowed view of backend load state, "the same shape"
/// `RoutingView` gave cluster configuration. That shape cannot select.
/// `RoutingView` is an immutable borrow of immutable data, and selection
/// mutates: the round-robin cursor, the fail-open latch, `PeakEWMA` under
/// `LoadMetric::ConnectionTime`, the Maglev table and the cluster
/// availability latch. A snapshot of the load counters cannot be taken
/// without allocating either — each backend sits behind its own `RefCell`, so
/// lending the core N of them at once needs a container of N `Ref`s. The shape
/// that fits is the UDP core's `BackendSource` (`crates/proto/src/protocol/udp/mod.rs`),
/// a `&mut dyn` the core calls and the embedder implements.
///
/// # A dial reserves, a failed dial releases
///
/// The selector returns a backend and no socket: the embedder puts the request on
/// an open connection to it, or dials [`BackendId::address`] itself, which is
/// what lets a selector exist without an OS socket type (#1684). What keeps the
/// load balancer honest is that the embedder takes its decision before the next
/// selection: a connection at rest is in use from then on
/// (`Backend::resume_connection`), and a dial is **reserved** before it begins: it
/// raises `active_connections` of the chosen backend (`BackendMap::reserve_chosen`),
/// so the second stream linking in the same pass weighs the first one's
/// connection before it has been dialled. A `connect(2)` that fails releases the
/// reservation through the ledger (`BackendChange::DialFailed`), and LIFECYCLE §9 invariant 14's
/// drain before each selection applies it before anything reads the counters
/// again. A dial that connects but is abandoned before its connection is
/// registered — no buffer for an H2 client, a refused stream start, a failed
/// `register_socket` — releases it through `BackendChange::ConnectionClosed`,
/// recording no failure (#1713). A dial that succeeds keeps the reservation
/// as its connection's count, and the connection's close releases it.
///
/// # Why a trait and not `&mut BackendMap`
///
/// A bare `&mut BackendMap` would be smaller, and it would still leave
/// [`Router::backend_from_request`] handing back an `Rc<RefCell<Backend>>`,
/// because turning that handle into the opaque [`BackendId`] takes the
/// session's `BackendRegistry` (`crates/proto/src/protocol/mux/mod.rs`) as well. The
/// embedder's implementation holds both, so no registry handle reaches this
/// file at all. It is also what lets a simulator stand in for the backend set:
/// such a selector mints its ids with [`BackendId::new`] and needs no socket.
///
/// `Router` has no lifetime parameter, so it cannot keep the `&mut` it is
/// lent; the `Rc<RefCell<dyn L7Proxy>>` this replaced was `'static` and
/// `Clone`, and nothing stopped it being stored.
pub trait BackendSelector {
    /// Select a backend of `cluster_id` for one request.
    ///
    /// Under [`Affinity::Sticky`] the result carries the cookie value to
    /// answer with, read from the chosen backend under the same borrow as the
    /// selection. It is resolved here rather than carried on [`BackendId`]
    /// because `Backend::sticky_id` is not immutable: `BackendList::add_backend`
    /// (`crates/proto/src/backends.rs`) rewrites it in place on the live registry entry
    /// when an existing backend is re-added, and `BackendId` carries only what
    /// cannot change for the life of an entry.
    ///
    /// `key` is the client affinity key `affinity_key` in this module derived
    /// for the request, `None` unless the cluster selects with `HRW` or
    /// `MAGLEV`. It decides where the load balancer sends a request the sticky
    /// cookie did not pin, and nothing else: a cookie naming a live backend
    /// still wins.
    fn select(
        &mut self,
        cluster_id: &str,
        affinity: Affinity<'_>,
        key: Option<u64>,
    ) -> Result<SelectedBackend, BackendError>;
}

/// Whether selection for `cluster` reads a client affinity key: its policy
/// is `HRW` or `MAGLEV`, or it shards (`shard_percent`), which ranks each
/// client's shard by the key under any policy (sozu-proxy/sozu#524). Every
/// other cluster derives no key and pays nothing.
pub(crate) fn cluster_reads_affinity_key(cluster: &Cluster) -> bool {
    cluster.shard_percent.is_some()
        || matches!(
            cluster.load_balancing(),
            LoadBalancingAlgorithms::Hrw | LoadBalancingAlgorithms::Maglev
        )
}

/// The client affinity key of a request routed to `cluster`, for the `HRW`
/// and `MAGLEV` policies to pin the client with and for shuffle sharding to
/// rank its shard by; `None` for every other cluster, which would ignore it
/// ([`cluster_reads_affinity_key`]).
///
/// The key is the hash of the cluster's `affinity_header` value (first
/// occurrence, name matched case-insensitively) or `affinity_cookie` value
/// (name matched case-sensitively, RFC 6265), and, when the request does not
/// carry that header or cookie, or carries it empty, of the client's source
/// IP — `session_address`, the PROXY-protocol source when the listener
/// expects one. With no source address either, there is no key, and the
/// policies fall back to round-robin as they always did. A trailer field is
/// not a header, and keys nothing.
///
/// A cookie named like the listener's sticky-session cookie is read from the
/// value `HttpContext::on_request_headers` captured, since that cookie is
/// elided from the jar before routing. Values are hashed as stored: as sent,
/// but for the spaces and tabs around a header value, which HTTP/1.1 and
/// HTTP/2 both remove (`write_regular_header`, `crates/proto/src/protocol/mux/pkawa.rs`),
/// so a value made only of them counts as empty. A quoted cookie value and its
/// unquoted spelling are two different keys.
///
/// It reads the header blocks and cookie jar where they lie in the request
/// buffer and hashes the bytes in place: no copy, no allocation. The hash is
/// the seeded FNV of `crate::load_balancing`, so every worker and every
/// restart derives the same key for the same client.
///
/// A header or cookie value is chosen by the client, so a client can choose
/// its backend under this option — exactly as it can with a sticky-session
/// cookie. It spreads clients; it does not isolate them from one another.
pub(super) fn affinity_key(
    cluster: &Cluster,
    front: &GenericHttpStream,
    session_address: Option<SocketAddr>,
    sticky: StickyCookie<'_>,
) -> Option<u64> {
    if !cluster_reads_affinity_key(cluster) {
        return None;
    }
    // `validate_affinity_key` (`crates/command/src/config.rs`) refuses a cluster
    // naming both on every `AddCluster` the master accepts; the header is
    // read first should a worker ever receive both.
    let buf = front.storage.buffer();
    let value = if let Some(name) = cluster.affinity_header.as_deref() {
        front.header(name.as_bytes())
    } else if let Some(name) = cluster.affinity_cookie.as_deref() {
        if name == sticky.name {
            // `HttpContext::on_request_headers` has already elided this
            // cookie from the jar (Sōzu's own session cookie never reaches a
            // backend) and captured its value, so the key reads the capture.
            sticky.value.map(str::as_bytes)
        } else {
            front.detached.jar.iter().find_map(|cookie| {
                (!cookie.is_elided() && cookie.key.data(buf) == name.as_bytes())
                    .then(|| cookie.val.data(buf))
            })
        }
    } else {
        None
    };
    // Pre: a request value is read only for a cluster that names one.
    debug_assert!(
        value.is_none() || cluster.affinity_header.is_some() || cluster.affinity_cookie.is_some(),
        "a header or cookie value keys only a cluster that configured its name"
    );
    let key = match value.filter(|value| !value.is_empty()) {
        Some(value) => Some(affinity_key_from_value(value)),
        None => session_address.map(|address| affinity_key_from_ip(address.ip())),
    };
    // Post: under a keyed policy the only request left without a key is one
    // that carries no usable value AND has no source address.
    debug_assert!(
        key.is_some() || session_address.is_none(),
        "a request with a source address must always be keyed"
    );
    key
}

/// The request headers of a front stream, as a router lookup reads them to
/// evaluate a frontend's header predicates (sozu-proxy/sozu#1253).
///
/// Same idiom as [`affinity_key`]: the header blocks are read where they
/// lie in the request buffer, an elided block is skipped, names compare
/// case-insensitively, and the first occurrence answers as it was stored:
/// without the leading and trailing SP / HTAB that kawa's HTTP/1.1 parser
/// and `write_regular_header` (`crates/proto/src/protocol/mux/pkawa.rs`) strip, so
/// both protocols present a predicate the same value, otherwise unaltered. No
/// copy, no allocation — and nothing at all for a lookup that meets no
/// predicate, which never calls it. Pseudo-headers and cookies are not
/// header blocks, which is why `validate_header_predicate`
/// (`crates/command/src/config.rs`) refuses `Host` and `Cookie`. A trailer
/// field is one, but it is not a header: it satisfies no predicate, even when
/// it is already queued behind the body.
struct FrontRequestHeaders<'a>(&'a GenericHttpStream);

impl RequestHeaders for FrontRequestHeaders<'_> {
    fn header(&self, name: &[u8]) -> Option<&[u8]> {
        self.0.header(name)
    }
}

/// The listener's sticky-session cookie as the request arrived with it: its
/// name, and the value `HttpContext::on_request_headers` captured before
/// eliding it from the cookie jar. [`affinity_key`] reads it when a cluster's
/// `affinity_cookie` names that same cookie.
#[derive(Clone, Copy, Debug)]
pub(super) struct StickyCookie<'a> {
    pub(super) name: &'a str,
    pub(super) value: Option<&'a str>,
}

/// Whether a request is pinned to a backend by its sticky-session cookie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Affinity<'a> {
    /// The frontend does not stick: any cookie the client sent is ignored.
    Unpinned,
    /// The frontend sticks. `Some` is the cookie the request carried, tried
    /// first; `None`, or a cookie naming no live backend, falls back to the
    /// cluster's load balancer. Either way the answer carries a cookie.
    Sticky(Option<&'a str>),
}

/// What [`BackendSelector::select`] answers: the chosen backend, whose
/// [`BackendId::address`] the caller dials, and — only under
/// [`Affinity::Sticky`] — the cookie value that pins the client to it.
#[derive(Debug)]
pub struct SelectedBackend {
    pub backend: BackendId,
    pub sticky_session: Option<String>,
}

/// Apply the frontend's request-side rewrite + header policy to the
/// request kawa. Mutations land before backend connect so the backend
/// wire carries the rewritten shape:
///
/// 1. If `rewritten_host` is set, replace the request-line authority
///    with the rewritten value, drop any existing `Host` request header
///    block, and inject `X-Forwarded-Host` carrying the pre-rewrite
///    authority. The X-Forwarded-Host injection ONLY fires
///    when `rewritten_host` is set — without a rewrite there is no host
///    swap to disclose, and HAProxy's `option forwardfor` style
///    headers (`X-Forwarded-For`, `X-Forwarded-Proto`) still flow from
///    the kawa parser. The pre-rewrite authority is read from
///    `context.authority`, which no rewrite touches, and recorded in
///    `context.original_authority` only here, so a request without a
///    host rewrite copies no authority. `X-Forwarded-Host` belongs to the
///    `X-Forwarded-*` family, so it is injected (and a client one
///    replaced) only when the listener's `forwarded_headers` mode emits
///    that family (`both`, `x_forwarded`); `rfc7239` and `none` convey no
///    pre-rewrite authority, and under `none` a client `X-Forwarded-Host`
///    passes through as sent.
///    Host rule: the authority is the only carrier of the backend `Host`.
///    The H1 converter (`kawa::protocol::h1::converter`) writes
///    `Host: <authority>` right after the request line and the H2
///    converter (`H2BlockConverter`, `crates/kawa/src/protocol/h2/converter.rs`)
///    writes it as `:authority` and filters every `host` block, so a
///    `Host` header block is never added here: on an H1 backend it would
///    be a second `Host` line (sozu-proxy/sozu#1908).
/// 2. If `rewritten_path` is set, replace both the abstract path
///    (consumed by H2 `:path`) and the request-line URI (consumed by
///    the H1 converter) so cardinality H1↔H1, H1↔H2, H2↔H1, H2↔H2 all
///    propagate the rewritten target.
/// 3. A `headers_request` set-edit named `Host` replaces the authority
///    (the last one wins) unless `rewritten_host` is set, which takes
///    precedence; it adds no header block, for the reason above. A `Host`
///    delete-edit drops header blocks only: the authority itself always
///    reaches the backend.
/// 4. When step 1 or 3 replaced the authority and step 2 left the target
///    alone, an HTTP/1.1 absolute-form request-line URI
///    (`GET http://client.example/x`) becomes its origin form (`GET /x`),
///    see [`origin_form_target`]. The H1 converter writes the URI
///    verbatim, and RFC 9112 §3.2.2 has the backend take the authority of
///    an absolute-form target over `Host`, so keeping it would let the
///    client, not the rewrite, pick the backend's virtual host. The
///    abstract path is unchanged, and so is a URI when no authority is
///    rewritten.
/// 5. For every other `headers_request` edit:
///    - empty `val` → remove every existing header with the matching
///      name from `kawa.blocks` (HAProxy `del-header` parity);
///    - non-empty `val` → append the header before the `end_header`
///      flag block. Set/replace semantics: callers that want to replace
///      a header pass two edits (one delete with empty val, one set
///      with the new value).
fn apply_request_rewrites_and_headers(
    kawa: &mut super::GenericHttpStream,
    context: &mut HttpContext,
    rewritten_host: Option<&str>,
    rewritten_path: Option<&str>,
    headers_request: &[HeaderEdit],
) {
    use kawa::{Pair, Store};

    if rewritten_host.is_none() && rewritten_path.is_none() && headers_request.is_empty() {
        return;
    }

    // `context.authority` is the authority the client sent: the rewrites
    // below mutate the kawa status line and headers, never the context. It
    // is copied only when the host is rewritten, for the X-Forwarded-Host
    // injection, and the copy then moves into `context.original_authority`.
    let original_authority: Option<String> = if rewritten_host.is_some() {
        context.authority.clone()
    } else {
        None
    };

    // ── status-line authority / path rewrites ─────────────────────────
    // The kawa request status line carries both `path` and `uri` —
    // `path` is the abstract path (consumed by the H2 converter to
    // emit `:path`) while `uri` is the request-line URI (consumed by
    // the H1 converter at `kawa::protocol::h1::converter`). Both must
    // be mutated so an H1 frontend forwarding to an H1 backend AND an
    // H2 frontend forwarding to an H1 backend (or vice versa) see the
    // rewritten target on the wire.
    // An operator `Host` set-edit names the backend authority; the last
    // one wins, and `rewrite_host` wins over all of them.
    let operator_host: Option<&[u8]> = headers_request
        .iter()
        .rev()
        .find(|edit| !edit.val.is_empty() && edit.key.eq_ignore_ascii_case(b"host"))
        .map(|edit| &edit.val[..]);
    let new_authority: Option<&[u8]> = rewritten_host.map(str::as_bytes).or(operator_host);

    if (new_authority.is_some() || rewritten_path.is_some())
        && let kawa::StatusLine::Request {
            method,
            authority,
            path,
            uri,
            ..
        } = &mut kawa.detached.status_line
    {
        if let Some(new_authority) = new_authority {
            *authority = Store::from_slice(new_authority);
        }
        if let Some(new_path) = rewritten_path {
            *path = Store::from_string(new_path.to_owned());
            *uri = Store::from_string(new_path.to_owned());
        } else if new_authority.is_some()
            && let Some(target) = origin_form_target(kawa.storage.buffer(), method, uri, path)
        {
            // An HTTP/1.1 absolute-form target names its own authority, and
            // RFC 9112 §3.2.2 has the backend take that one over `Host`: the
            // H1 converter writes `uri` verbatim, so a kept target would
            // undo the rewrite above.
            *uri = target;
        }
    }

    // ── single-pass split: deletes vs. sets ───────────────────────────
    // Walk `headers_request` once and separate each edit into either the
    // delete list (empty val) or the insert list (non-empty val). Two
    // passes was wasteful when an operator stacks many `--header` flags;
    // one pass keeps the allocation profile flat.
    const HOST: &[u8] = b"host";
    const X_FORWARDED_HOST: &[u8] = b"x-forwarded-host";
    let rewriting_host = rewritten_host.is_some();
    // X-Forwarded-Host discloses the rewrite only in a mode that emits the
    // X-Forwarded-* family; `rfc7239` already elided a client one in
    // `HttpContext::on_request_headers`, and `none` leaves it as sent.
    let synthesises_xfh = rewriting_host && emits_x_forwarded(context.forwarded_headers);
    let mut keys_to_drop: Vec<&[u8]> = Vec::with_capacity(headers_request.len() + 2);
    let mut to_insert: Vec<Pair> = Vec::with_capacity(headers_request.len() + 2);
    // Track whether any operator-supplied edit names Host or
    // X-Forwarded-Host so the existing header blocks of that name are
    // dropped. A `Host` set-edit already moved into the authority above
    // and is never inserted as a block: the converters emit the authority
    // as the one `Host`, so a block would land a second, different `Host`
    // line on an H1 backend — a request-smuggling primitive on backends
    // that pick the last one (CWE-444 cousin, sozu-proxy/sozu#1908).
    let mut operator_overrides_host = false;
    let mut operator_overrides_xfh = false;
    for edit in headers_request {
        let key_is_host = edit.key.eq_ignore_ascii_case(HOST);
        let key_is_xfh = edit.key.eq_ignore_ascii_case(X_FORWARDED_HOST);
        operator_overrides_host |= key_is_host;
        operator_overrides_xfh |= key_is_xfh;
        if edit.val.is_empty() {
            keys_to_drop.push(&edit.key);
        } else if !key_is_host {
            to_insert.push(Pair {
                key: Store::from_slice(&edit.key),
                val: Store::from_slice(&edit.val),
            });
        }
    }
    if rewriting_host || operator_overrides_host {
        keys_to_drop.push(HOST);
    }
    if synthesises_xfh || operator_overrides_xfh {
        keys_to_drop.push(X_FORWARDED_HOST);
    }

    // ── delete pass on existing headers ───────────────────────────────
    if !keys_to_drop.is_empty() {
        remove_headers(kawa, |name| {
            keys_to_drop.iter().any(|key| compare_no_case(key, name))
        });
    }

    // ── insertion before the end-of-headers flag ──────────────────────
    // Every header we add (X-Forwarded-Host, operator-supplied set/append
    // edits) must land in the header section so the converter emits them as
    // part of the request header block. A synthetic X-Forwarded-Host comes
    // first (it describes the rewrite, not an operator policy).
    if rewriting_host {
        if synthesises_xfh && let Some(orig) = original_authority.as_deref() {
            to_insert.insert(
                0,
                Pair {
                    key: Store::Static(b"X-Forwarded-Host"),
                    val: Store::from_string(orig.to_owned()),
                },
            );
        }
        context.original_authority = original_authority;
    }
    insert_headers(kawa, to_insert);

    // An operator edit may add or delete `Upgrade` or `Connection`, or
    // replace the protocols `Upgrade` offers, so the fact
    // `HttpContext::on_request_headers` recorded may no longer describe the
    // request the backend receives. Record it again from the edited kawa:
    // `HttpContext::on_response_headers` accepts a backend 101 only when the
    // request asks, and only when the 101 names protocols it offers (RFC
    // 9110 §7.8).
    context.record_sent_request(kawa);
}

/// Copy a per-frontend response-edit slice into the per-stream
/// `HttpContext.headers_response` snapshot, applying `filter` to each
/// edit. The snapshot is cleared before the copy so a second pass on
/// the same context (the HSTS hoist + post-forward pattern in
/// `route_from_request`) overrides any earlier partial copy.
fn snapshot_response_edits<F>(target: &mut Vec<HeaderEditSnapshot>, src: &[HeaderEdit], filter: F)
where
    F: Fn(&HeaderEdit) -> bool,
{
    target.clear();
    for edit in src.iter().filter(|e| filter(e)) {
        target.push(HeaderEditSnapshot {
            key: edit.key.to_vec(),
            val: edit.val.to_vec(),
            mode: edit.mode,
        });
    }
}

/// Resolve the protocol scheme to use when emitting a redirect's `Location`
/// header. Maps the proto enum onto `"http"` / `"https"`, with `USE_SAME`
/// preserving the request's scheme (HTTPS for TLS listeners, HTTP otherwise).
fn resolve_redirect_scheme(scheme: RedirectScheme, context: &HttpContext) -> &'static str {
    match scheme {
        RedirectScheme::UseHttps => "https",
        RedirectScheme::UseHttp => "http",
        RedirectScheme::UseSame => {
            if context.tls_server_name.is_some() {
                "https"
            } else {
                "http"
            }
        }
    }
}

/// Build the `Location` URL for a redirect response. Defaults the port
/// suffix only when the operator provided one or when scheme defaults
/// would mismatch (port 80 on https / 443 on http stays implicit).
///
/// `host_override` and `path_override` carry the frontend's
/// `RewriteParts::run` output for its redirect policy (301, 302, 303, 307
/// or 308) so the `Location` reflects `rewrite_host` / `rewrite_path` instead
/// of the original `:authority` / `:path`. The legacy
/// `cluster.https_redirect` path passes `None` for both — it has no
/// per-frontend rewrite knobs.
fn build_redirect_location(
    scheme: &str,
    context: &HttpContext,
    port: Option<u32>,
    host_override: Option<&str>,
    path_override: Option<&str>,
) -> String {
    let authority = host_override
        .or(context.authority.as_deref())
        .unwrap_or_default();
    let path = path_override.or(context.path.as_deref()).unwrap_or("/");
    // Strip an existing `:port` from the authority — operators typically
    // configure `https_redirect_port` precisely because the listener's
    // port differs from the redirect target. Bracketed IPv6 literals
    // like `[::1]` survive intact: `rsplit_once(':')` only triggers when
    // the suffix after the final `:` is entirely ASCII digits.
    let host_only = match authority.rsplit_once(':') {
        Some((host, port_part))
            if !port_part.is_empty() && port_part.bytes().all(|b| b.is_ascii_digit()) =>
        {
            host
        }
        _ => authority,
    };
    let port_suffix = match port {
        Some(80) if scheme == "http" => String::new(),
        Some(443) if scheme == "https" => String::new(),
        Some(p) => format!(":{p}"),
        None => String::new(),
    };
    format!("{scheme}://{host_only}{port_suffix}{path}")
}

/// Exact-match test between an HTTP `:authority` / `Host` value and a TLS SNI.
///
/// Matching rules:
///   * The authority is stripped of its optional `:port` suffix. RFC 6066 §3
///     forbids a port in the SNI extension, so the SNI is compared against
///     the host component only.
///   * The comparison is case-insensitive (RFC 9110 §4.2.3 — hosts are
///     case-insensitive). The SNI is assumed to be already lowercased by
///     the caller (see `https.rs::upgrade_handshake`); only the authority
///     side needs on-the-fly `to_ascii_lowercase`.
///   * No wildcard logic: if the operator serves a wildcard certificate,
///     the SNI negotiated by the client is still the specific name that
///     client sent, and the request `:authority` must equal that specific
///     name exactly. This is the tightest possible TLS trust boundary.
///
/// The `:port` suffix is only stripped when the suffix is non-empty and
/// entirely ASCII digits. This keeps bracketed IPv6 literals like `[::1]`
/// intact: `rsplit_once(':')` would otherwise mis-split them.
#[inline]
pub(crate) fn authority_matches_sni(authority: &str, sni_lowercased: &str) -> bool {
    let host = strip_authority_port(authority);
    if host.len() != sni_lowercased.len() {
        return false;
    }
    host.as_bytes()
        .iter()
        .zip(sni_lowercased.as_bytes())
        .all(|(a, b)| a.to_ascii_lowercase() == *b)
}

/// Strip the optional `:port` suffix from an authority value. Bracketed
/// IPv6 literals (`[::1]`, `[::1]:8443`) keep their inner colons intact:
/// the suffix is only stripped when the tail after the last `:` is
/// non-empty and entirely ASCII digits.
#[inline]
fn strip_authority_port(authority: &str) -> &str {
    match authority.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => authority,
    }
}

/// RFC 6125 §6.4.3 wildcard-aware match of `:authority` against a SAN set
/// snapshot taken at TLS handshake.
///
/// Returns the matched SAN entry on success so the caller can log it.
///
/// Matching rules:
///   * Port suffix on the authority is stripped (same logic as
///     [`authority_matches_sni`], IPv6-bracket safe).
///   * Compare is ASCII case-insensitive (`:authority` is ASCII per
///     RFC 9113 §8.3.1; SAN entries are stored pre-lowercased by
///     `https.rs::upgrade_handshake`).
///   * `*.suffix` matches exactly one DNS label at the leftmost position
///     and only when that label is non-empty: it does NOT match the apex,
///     does NOT cross dots, and embedded wildcards (`foo.*.example.com`,
///     `*foo.example.com`) are forbidden.
///   * Empty `names` ⇒ `None`. No connection carries an empty snapshot:
///     `HttpsSession::upgrade_handshake` (`crates/proto/src/https.rs`) stores
///     `None` instead, and the caller then compares with the SNI.
pub(crate) fn authority_matched_cert_name<'a>(
    authority: &str,
    names: &'a [String],
) -> Option<&'a str> {
    let mut host = strip_authority_port(authority);
    // RFC 1034 §3.1 absolute-form: `example.com.` and `example.com` name
    // the same host. The SAN snapshot already strips trailing dots at
    // `https.rs::upgrade_handshake`, and the SNI side strips them at the
    // same site; strip on the authority side so a client emitting
    // absolute-form `:authority` (or H1 `Host`) does not get a false 421.
    // Only one trailing dot is removed because RFC 1034 forbids multiple
    // trailing dots on a domain literal.
    if let Some(trimmed) = host.strip_suffix('.') {
        host = trimmed;
    }
    if host.is_empty() {
        return None;
    }
    for entry in names {
        if let Some(suffix) = entry.strip_prefix("*.") {
            // RFC 6125 §6.4.3: the wildcard label is the *entire* left-most
            // label. Embedded wildcards (`f*.example.com`, `*f.example.com`)
            // are rejected because we reach this branch only when the entry
            // starts with the exact two bytes `*.`. We still must reject
            // wildcards anywhere else in the entry by requiring no further
            // `*` in `suffix`.
            if suffix.contains('*') {
                continue;
            }
            // Authority has the form `<left-most-label>.<rest>`; the
            // wildcard substitutes for exactly that left-most label, which
            // must be non-empty and contain no dot.
            let Some((leftmost, rest)) = host.split_once('.') else {
                continue;
            };
            if leftmost.is_empty() {
                continue;
            }
            if rest.eq_ignore_ascii_case(suffix) {
                return Some(entry);
            }
            continue;
        }
        if entry.contains('*') {
            // Internal wildcards (`foo.*.example.com`) are not RFC 6125-
            // valid. Skip rather than mis-match.
            continue;
        }
        if host.eq_ignore_ascii_case(entry) {
            return Some(entry);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::{BTreeMap, HashMap},
        rc::Rc,
        time::Duration,
    };

    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            Cluster, ForwardedHeaders, HstsConfig, ListenerType, PathRule, RedirectPolicy,
            RedirectScheme, RequestHttpFrontend, RulePosition, SocketAddress,
        },
    };

    use super::{
        RewrittenPathRefusal, RoutingView, authority_matches_sni, check_rewritten_path,
        complete_empty_rewritten_path,
    };
    use crate::{
        L7Proxy, Token,
        over_mio::{HttpProxy, Router},
        protocol::{
            http::{editor::HttpContext, parser::Method},
            mux::{buffer_source::PoolBufferSource, stream::Stream},
        },
        socket::SessionTcpStream,
    };

    /// A frontend declared as `*.example.com` and carrying `--tags` must put
    /// those tags on the access-log line of a request whose authority is
    /// `foo.example.com` (sozu#1379).
    ///
    /// The bug this pins: the tag cache was WRITTEN under the frontend
    /// RULE's hostname (`listener.set_tags(front.hostname, …)` in
    /// `crates/proto/src/http.rs` / `crates/proto/src/https.rs`) and READ back under the
    /// REQUEST's authority (`listener.get_tags(hostname)` in
    /// `crates/proto/src/protocol/mux/stream.rs`), against a `BTreeMap<String,
    /// CachedTags>` that does exact-key lookup only. `*.example.com` is a
    /// key `foo.example.com` can never produce, so every access-log line of
    /// every wildcard, regex, ported or differently-cased frontend lost its
    /// tags silently. The fix resolves the tags through the router, which
    /// already knows which frontend rule matched.
    ///
    /// The test drives the production add path (`HttpProxy::add_http_frontend`),
    /// the production routing path (`Router::route_from_request`) and the
    /// production emit path (`Stream::generate_access_log`), and asserts on
    /// the rendered access-log line rather than on any intermediate field,
    /// so it stays valid whatever the resolution mechanism becomes.
    ///
    /// To SEE THIS RED: in `Router::route_from_request`
    /// (`crates/proto/src/protocol/mux/router.rs`), replace the
    /// `context.tags = tags;` stash that follows the `RouteResult`
    /// destructure with `let _ = tags;`. The access log then falls back to
    /// the authority-keyed listener map, which holds only the
    /// `*.example.com` key, and the line is emitted with an empty `[]` tag
    /// field. Dropping `|| front.tags.is_some()` from `has_policy` in
    /// `Router::add_http_front_with_hsts_origin`
    /// (`crates/proto/src/router/mod.rs`) reddens it the same way, one step
    /// earlier: the frontend is then stored as a tagless
    /// `Route::ClusterId` and there is nothing left for the stash to
    /// carry.
    #[test]
    fn a_wildcard_frontends_tags_reach_the_access_log_of_a_concrete_authority() {
        const TAG: &str = "owner=team-wildcard-1379";

        let output = crate::capture_test_logs(|| {
            let port = crate::testing::provide_port();
            let address = SocketAddress::new_v4(127, 0, 0, 1, port);
            let config = ListenerBuilder::new_http(address)
                .to_http(None)
                .expect("test http listener config must build");
            let parts = crate::testing::prebuild_server(10, 16_384, false)
                .expect("test server parts must build");
            let pool = parts.pool.clone();
            let mut proxy =
                HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
            let token = Token(0);
            proxy
                .add_listener(config, token)
                .expect("test listener must register");
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some("cluster-1379".to_owned()),
                    address,
                    hostname: "*.example.com".to_owned(),
                    path: PathRule::prefix("/".to_owned()),
                    position: RulePosition::Tree.into(),
                    tags: BTreeMap::from([("owner".to_owned(), "team-wildcard-1379".to_owned())]),
                    ..Default::default()
                })
                .expect("the wildcard frontend must register");
            let listener = proxy
                .get_listener(&token)
                .expect("the registered listener must be reachable");
            let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));

            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                Some(
                    "127.0.0.1:12345"
                        .parse()
                        .expect("test session address must parse"),
                ),
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some("foo.example.com".to_owned());
            context.path = Some("/".to_owned());
            context.method = Some(Method::Get);

            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            let (front, stream_context) = {
                let split = &mut stream;
                (&mut split.front, &mut split.context)
            };
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            router
                .route_from_request(stream_context, front, &listener, &view)
                .expect("the wildcard frontend must route foo.example.com");
            drop(proxy_ref);

            // This test asserts on the access log, not on metrics.
            let _ = stream.generate_access_log(false, None, listener, None, None);
        });

        assert!(
            output.contains(TAG),
            "the access log of a request routed by `*.example.com` must carry that frontend's tags, got: {output}"
        );
    }

    const TWIN_TAG_GONE: &str = "owner=team-removed-twin";
    const TWIN_TAG_KEPT: &str = "owner=team-kept-twin";

    /// An HTTP proxy holding `kept` (tagged `TWIN_TAG_KEPT` when
    /// `kept_tagged`) after `removed` (tagged `TWIN_TAG_GONE`) was added
    /// beside it and removed again: the two spellings of one host.
    fn proxy_after_removing_a_twin(
        kept: &str,
        removed: &str,
        kept_tagged: bool,
    ) -> (
        HttpProxy,
        Rc<RefCell<crate::http::HttpListener>>,
        Rc<RefCell<crate::pool::Pool>>,
    ) {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        let front = |hostname: &str, tag: Option<&str>| RequestHttpFrontend {
            cluster_id: Some("cluster-twin".to_owned()),
            address,
            hostname: hostname.to_owned(),
            path: PathRule::prefix("/app".to_owned()),
            position: RulePosition::Tree.into(),
            tags: tag
                .map(|tag| {
                    let (key, value) = tag.split_once('=').expect("a key=value tag");
                    BTreeMap::from([(key.to_owned(), value.to_owned())])
                })
                .unwrap_or_default(),
            ..Default::default()
        };
        proxy
            .add_http_frontend(front(kept, kept_tagged.then_some(TWIN_TAG_KEPT)))
            .expect("the kept twin must register");
        proxy
            .add_http_frontend(front(removed, Some(TWIN_TAG_GONE)))
            .expect("the removed twin must register");
        proxy
            .remove_http_frontend(front(removed, Some(TWIN_TAG_GONE)))
            .expect("the removed twin must unregister");
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        (proxy, listener, pool)
    }

    /// The access log of one `GET path` for `authority`, through the
    /// production routing path of [`proxy_after_removing_a_twin`]'s proxy.
    /// A request no frontend serves is logged too, as it is in production.
    fn access_log_after_removing_a_twin(
        kept: &'static str,
        removed: &'static str,
        kept_tagged: bool,
        authority: &'static str,
        path: &'static str,
    ) -> String {
        crate::capture_test_logs(move || {
            let (proxy, listener, pool) = proxy_after_removing_a_twin(kept, removed, kept_tagged);
            let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                Some(
                    "127.0.0.1:12345"
                        .parse()
                        .expect("test session address must parse"),
                ),
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some(authority.to_owned());
            context.path = Some(path.to_owned());
            context.method = Some(Method::Get);
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            let (front, stream_context) = {
                let split = &mut stream;
                (&mut split.front, &mut split.context)
            };
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            let routed = router
                .route_from_request(stream_context, front, &listener, &view)
                .is_ok();
            assert_eq!(routed, path == "/app", "{authority} {path}");
            drop(proxy_ref);
            let _ = stream.generate_access_log(!routed, None, listener, None, None);
        })
    }

    /// A host declared in both spellings, `x.example.net` and
    /// `x.example.net.`, is two frontends whose tags the listener caches
    /// under two keys. Removing one of them must drop its key even though
    /// the other, which now routes both spellings, stays: otherwise a
    /// request of the removed spelling that no frontend serves is logged
    /// with the removed frontend's tags, through the authority-keyed
    /// fallback of `Stream::generate_access_log`
    /// (`crates/proto/src/protocol/mux/stream.rs`). A request the kept twin serves
    /// carries the kept twin's tags, whichever spelling it uses.
    ///
    /// To SEE THIS RED: drop the comparison of `form` from
    /// `Router::has_hostname` (`crates/proto/src/router/mod.rs`). The removed
    /// spelling then still counts as installed, its key survives, and the
    /// unrouted rows of that spelling log `owner=team-removed-twin`.
    #[test]
    fn removing_one_twin_drops_its_tags_for_both_spellings() {
        use crate::ListenerHandler;

        for (kept, removed) in [
            ("x.example.net", "x.example.net."),
            ("x.example.net.", "x.example.net"),
        ] {
            for kept_tagged in [false, true] {
                let case = format!("kept {kept}, removed {removed}, kept tagged: {kept_tagged}");
                let (_proxy, listener, _pool) =
                    proxy_after_removing_a_twin(kept, removed, kept_tagged);
                assert!(
                    listener.borrow().get_tags(removed).is_none(),
                    "{case}: the removed spelling's cached tags must go"
                );
                assert!(
                    listener.borrow().get_tags(kept).is_some(),
                    "{case}: the kept spelling's cached tags must stay"
                );
                for authority in ["x.example.net", "x.example.net."] {
                    for path in ["/app", "/elsewhere"] {
                        let output = access_log_after_removing_a_twin(
                            kept,
                            removed,
                            kept_tagged,
                            authority,
                            path,
                        );
                        assert!(
                            !output.contains(TWIN_TAG_GONE),
                            "{case}: {authority}{path} must not carry the removed frontend's tags, got: {output}"
                        );
                        if path == "/app" {
                            assert_eq!(
                                output.contains(TWIN_TAG_KEPT),
                                kept_tagged,
                                "{case}: {authority}{path} is served by the kept twin, got: {output}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A redirect `Location` is built from the authority the client sent,
    /// so a request in absolute form is sent back in absolute form, dot
    /// included, while a `rewrite_host` override replaces the host whole.
    /// The override carries no dot when it is filled from `$HOST[n]`,
    /// whose captures come from the routing key
    /// (`a_pre_wildcard_capture_ignores_the_absolute_form_dot` in
    /// `crates/proto/src/router/mod.rs`).
    #[test]
    fn a_redirect_location_keeps_the_request_spelling_of_the_absolute_form() {
        let mut context = HttpContext::new(
            rusty_ulid::Ulid::generate(),
            rusty_ulid::Ulid::generate(),
            crate::Protocol::HTTP,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
            None,
            "SOZUBALANCEID".to_owned(),
            "Sozu-Id".to_owned(),
            false,
            false,
        );
        context.authority = Some("admin.example.com.:8080".to_owned());
        context.path = Some("/users".to_owned());

        assert_eq!(
            super::build_redirect_location("https", &context, None, None, None),
            "https://admin.example.com./users"
        );
        assert_eq!(
            super::build_redirect_location("https", &context, None, Some("admin.internal"), None),
            "https://admin.internal/users"
        );
    }

    /// The scheme of a redirect is the one that its frontend asks for, and its port is
    /// left out when that scheme has it by default.
    ///
    /// TO SEE THIS RED: in `resolve_redirect_scheme`, answer `"https"` for `UseHttp`; in
    /// `build_redirect_location`, drop either arm that leaves the port out, or its guard.
    #[test]
    fn a_redirect_goes_to_the_scheme_asked_for_and_names_no_default_port() {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        let cases = [
            (RedirectScheme::UseHttp, None, "http://HOST/"),
            (RedirectScheme::UseHttp, Some(80), "http://HOST/"),
            (RedirectScheme::UseHttp, Some(443), "http://HOST:443/"),
            (RedirectScheme::UseHttp, Some(8080), "http://HOST:8080/"),
            (RedirectScheme::UseHttps, None, "https://HOST/"),
            (RedirectScheme::UseHttps, Some(443), "https://HOST/"),
            (RedirectScheme::UseHttps, Some(80), "https://HOST:80/"),
            (RedirectScheme::UseHttps, Some(8443), "https://HOST:8443/"),
        ];
        let hostname = |case: usize| format!("case-{case}.example.com");
        for (case, (scheme, rewrite_port, _)) in cases.into_iter().enumerate() {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    address,
                    hostname: hostname(case),
                    path: PathRule::prefix("/".to_owned()),
                    position: RulePosition::Tree.into(),
                    redirect: Some(RedirectPolicy::Permanent.into()),
                    redirect_scheme: Some(scheme.into()),
                    rewrite_port,
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{}: {error}", hostname(case)));
        }
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let view = RoutingView::new(proxy.clusters(), proxy.kind());
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        for (case, (scheme, rewrite_port, location)) in cases.into_iter().enumerate() {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            // The client named the port that it called.
            context.authority = Some(format!("{}:{port}", hostname(case)));
            context.path = Some("/".to_owned());
            context.method = Some(Method::Get);
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let split = &mut stream;
            let result =
                router.route_from_request(&mut split.context, &mut split.front, &listener, &view);
            assert!(
                matches!(result, Err(crate::RetrieveClusterError::HttpsRedirect)),
                "{scheme:?} to port {rewrite_port:?}: {result:?}"
            );
            assert_eq!(
                stream.context.redirect_location,
                Some(location.replace("HOST", &hostname(case))),
                "{scheme:?} to port {rewrite_port:?}"
            );
        }
    }

    /// `HttpContext::original_authority` records the authority the client
    /// sent only when the frontend rewrites the host, the one case where it
    /// is sent on as `X-Forwarded-Host`; a request without a host rewrite
    /// leaves it `None` instead of paying a copy of the authority (#1589).
    ///
    /// To SEE THIS RED: stamp `context.original_authority` with a copy of
    /// `host` in `Router::route_from_request` before the frontend lookup,
    /// as it was before #1589. The plain request then carries
    /// `Some("plain.example.com")`.
    #[test]
    fn only_a_host_rewrite_records_the_original_authority() {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        for (hostname, rewrite_host) in [
            ("rewrite.example.com", Some("internal.example.com")),
            ("plain.example.com", None),
        ] {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some("cluster-1589".to_owned()),
                    address,
                    hostname: hostname.to_owned(),
                    path: PathRule::prefix("/".to_owned()),
                    position: RulePosition::Tree.into(),
                    rewrite_host: rewrite_host.map(str::to_owned),
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{hostname} must register: {error}"));
        }
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        for (authority, expected) in [
            ("rewrite.example.com", Some("rewrite.example.com")),
            ("plain.example.com", None),
        ] {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some(authority.to_owned());
            context.path = Some("/".to_owned());
            context.method = Some(Method::Get);
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let split = &mut stream;
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            router
                .route_from_request(&mut split.context, &mut split.front, &listener, &view)
                .unwrap_or_else(|error| panic!("{authority} must route: {error}"));

            assert_eq!(
                split.context.original_authority.as_deref(),
                expected,
                "{authority}: original_authority is recorded exactly when the host is rewritten",
            );
            let forwarded_host = split.front.blocks.iter().find_map(|block| match block {
                kawa::Block::Header(pair)
                    if pair.key.data(split.front.storage.buffer()) == b"X-Forwarded-Host" =>
                {
                    Some(pair.val.data(split.front.storage.buffer()).to_vec())
                }
                _ => None,
            });
            assert_eq!(
                forwarded_host.as_deref(),
                expected.map(str::as_bytes),
                "{authority}: X-Forwarded-Host carries the authority the client sent, on a rewrite only",
            );
        }
    }

    /// A frontend whose policy is `RedirectPolicy::SilentClose` refuses the
    /// request with `RetrieveClusterError::SilentClose` whether or not it is
    /// bound to a cluster, before any redirect or 401 decision, so the caller
    /// writes no response at all (sozu-proxy/sozu#767).
    ///
    /// To SEE THIS RED: delete the `RedirectPolicy::SilentClose` early return
    /// that opens the policy steps of `Router::route_from_request`
    /// (`crates/proto/src/protocol/mux/router.rs`). The bound frontend then forwards
    /// (`Ok`) and the clusterless one answers `UnauthorizedRoute`.
    #[test]
    fn a_silent_close_frontend_refuses_without_an_answer_bound_or_clusterless() {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        for (hostname, cluster_id) in [
            ("bound.example.com", Some("cluster-767")),
            ("clusterless.example.com", None),
        ] {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: cluster_id.map(str::to_owned),
                    address,
                    hostname: hostname.to_owned(),
                    path: PathRule::prefix("/".to_owned()),
                    position: RulePosition::Tree.into(),
                    redirect: Some(RedirectPolicy::SilentClose as i32),
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{hostname} must register: {error}"));
        }
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        for authority in ["bound.example.com", "clusterless.example.com"] {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some(authority.to_owned());
            context.path = Some("/".to_owned());
            context.method = Some(Method::Get);
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let split = &mut stream;
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            let result =
                router.route_from_request(&mut split.context, &mut split.front, &listener, &view);

            assert!(
                matches!(result, Err(crate::RetrieveClusterError::SilentClose)),
                "{authority}: a silent-close frontend must refuse with SilentClose, got {result:?}",
            );
            assert_eq!(
                split.context.redirect_status, None,
                "{authority}: a silent close must not stage a redirect answer",
            );
        }
    }

    /// A frontend whose policy is `RedirectPolicy::Answer` refuses the request
    /// with `RetrieveClusterError::FrontendAnswer` carrying its status, bound
    /// or clusterless, before the `required_auth` check and before the
    /// rewritten-path check its answer never reads, while a broader frontend
    /// of the same hostname keeps forwarding (sozu-proxy/sozu#1962).
    ///
    /// To SEE THIS RED: delete the `RedirectPolicy::Answer` early return in
    /// `Router::route_from_request` (`crates/proto/src/protocol/mux/router.rs`). The
    /// bound frontend then forwards (`Ok`), the clusterless one answers
    /// `UnauthorizedRoute`, and the authenticated one answers 401.
    #[test]
    fn an_answer_frontend_answers_its_status_bound_or_clusterless() {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        /// (hostname, path, cluster, status, required_auth, rewrite_path)
        type AnswerCase = (
            &'static str,
            &'static str,
            Option<&'static str>,
            u32,
            bool,
            Option<&'static str>,
        );
        let answers: [AnswerCase; 5] = [
            (
                "bound.example.com",
                "/",
                Some("cluster-1962"),
                500,
                false,
                None,
            ),
            ("clusterless.example.com", "/", None, 503, false, None),
            (
                "auth.example.com",
                "/",
                Some("cluster-1962"),
                403,
                true,
                None,
            ),
            // A rewrite that `check_rewritten_path` would refuse with a 400.
            (
                "rewrite.example.com",
                "/",
                Some("cluster-1962"),
                404,
                false,
                Some("relative"),
            ),
            (
                "shared.example.com",
                "/broken",
                Some("cluster-1962"),
                500,
                false,
                None,
            ),
        ];
        for (hostname, path, cluster_id, status, required_auth, rewrite_path) in answers {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: cluster_id.map(str::to_owned),
                    address,
                    hostname: hostname.to_owned(),
                    path: PathRule::prefix(path.to_owned()),
                    position: RulePosition::Tree.into(),
                    redirect: Some(RedirectPolicy::Answer as i32),
                    answer_status: Some(status),
                    required_auth: required_auth.then_some(true),
                    rewrite_path: rewrite_path.map(str::to_owned),
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{hostname} must register: {error}"));
        }
        // The broader frontend of the shared hostname forwards.
        proxy
            .add_http_frontend(RequestHttpFrontend {
                cluster_id: Some("cluster-forward".to_owned()),
                address,
                hostname: "shared.example.com".to_owned(),
                path: PathRule::prefix("/".to_owned()),
                position: RulePosition::Tree.into(),
                ..Default::default()
            })
            .expect("the broader frontend must register");
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        let route = |router: &mut Router, authority: &str, path: &str| {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some(authority.to_owned());
            context.path = Some(path.to_owned());
            context.method = Some(Method::Get);
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let split = &mut stream;
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            let result =
                router.route_from_request(&mut split.context, &mut split.front, &listener, &view);
            (
                result,
                split.context.redirect_status,
                split.context.cluster_id.clone(),
                split.context.headers_response.len(),
            )
        };

        for (authority, path, expected) in [
            ("bound.example.com", "/", 500u16),
            ("clusterless.example.com", "/", 503),
            ("auth.example.com", "/", 403),
            ("rewrite.example.com", "/x", 404),
            ("shared.example.com", "/broken/x", 500),
        ] {
            let (result, redirect_status, cluster_id, response_edits) =
                route(&mut router, authority, path);
            assert!(
                matches!(result, Err(crate::RetrieveClusterError::FrontendAnswer(status)) if status == expected),
                "{authority}{path}: an answer frontend must answer {expected}, got {result:?}",
            );
            assert_eq!(
                redirect_status, None,
                "{authority}: an answer must not stage a redirect"
            );
            assert_eq!(
                cluster_id, None,
                "{authority}: an answer leaves the cluster unset, so the listener template applies"
            );
            assert_eq!(
                response_edits, 0,
                "{authority}: an answer on HTTP carries no response edit"
            );
        }

        // Positive space: the broader frontend of the same hostname forwards.
        let (result, _, _, _) = route(&mut router, "shared.example.com", "/ok");
        assert!(
            matches!(result.as_deref(), Ok("cluster-forward")),
            "the broader frontend must keep forwarding, got {result:?}",
        );
    }

    /// A request path that does not start with `/` is refused with
    /// `FrontendFromRequestError::PathDivergence`, before the lookup, unless it
    /// is empty, a bare query or the `*` of `OPTIONS *`. kawa ends an
    /// absolute-form authority at `#`, so `GET http://lolcatho.st#/../admin/x`
    /// leaves `#/../admin/x`, which a frontend whose `path` is omitted matches
    /// beside a protected `/admin`; the target is forwarded as sent.
    /// `HttpContext::on_request_headers` refuses that target before routing
    /// for its `#`, and this test calls the router directly, so it holds the
    /// refusal that stays behind it.
    ///
    /// To SEE THIS RED: delete the `is_routable` refusal in
    /// `Router::route_from_request` (`crates/proto/src/protocol/mux/router.rs`). The
    /// refused rows then route to the open frontend.
    #[test]
    fn a_path_without_a_leading_slash_is_refused_before_the_lookup() {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        for (path, cluster_id) in [("/admin", "cluster-protected"), ("", "cluster-open")] {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some(cluster_id.to_owned()),
                    address,
                    hostname: "lolcatho.st".to_owned(),
                    path: PathRule::prefix(path.to_owned()),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{path:?} must register: {error}"));
        }
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        for (method, path, routed) in [
            (Method::Get, "#/../admin/secret.txt", None),
            (Method::Options, "#/../admin/secret.txt", None),
            (Method::Get, "~/../admin/secret.txt", None),
            (Method::Get, "\u{e1}/../admin/secret.txt", None),
            (Method::Get, "*", None),
            (Method::Options, "*", Some("cluster-open")),
            (Method::Get, "?/../admin/secret.txt", Some("cluster-open")),
            (Method::Get, "", Some("cluster-open")),
            (Method::Get, "/", Some("cluster-open")),
            (Method::Get, "/admin/secret.txt", Some("cluster-protected")),
        ] {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some("lolcatho.st".to_owned());
            context.path = Some(path.to_owned());
            context.method = Some(method.to_owned());
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let split = &mut stream;
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            let result =
                router.route_from_request(&mut split.context, &mut split.front, &listener, &view);

            match routed {
                Some(cluster_id) => assert_eq!(
                    result.as_deref().ok(),
                    Some(cluster_id),
                    "{method:?} {path:?} must route, got {result:?}",
                ),
                None => assert!(
                    matches!(
                        result,
                        Err(crate::RetrieveClusterError::RetrieveFrontend(
                            crate::FrontendFromRequestError::PathDivergence(_)
                        ))
                    ),
                    "{method:?} {path:?} must be refused as a path divergence, got {result:?}",
                ),
            }
        }
    }

    /// The shape a rewritten path must have: absolute, no dot segment before
    /// its first `?` in any of the refused spellings — a `#` included, and a
    /// segment named `.` or `..` before a `;`, `%3b`, `%3B` or `#` included —
    /// no CR, LF, NUL or SP. Each refused spelling is listed on its own, and
    /// so is each near-miss that must stay accepted, among them a `..`
    /// followed by an encoded byte other than `;` (`..%00`, `..%3f`, `..%23`).
    ///
    /// To SEE THIS RED: make `check_rewritten_path` return `Ok(())` at once.
    /// Ending the dot-segment scan at `#` again reddens the `#` rows, and
    /// making `segment_name` return the whole segment reddens the `;` rows.
    #[test]
    fn a_rewritten_path_must_be_absolute_with_no_dot_segment_and_no_forbidden_byte() {
        use RewrittenPathRefusal::{DotSegment, ForbiddenByte, NotAbsolute};
        for (path, refusal) in [
            // Not starting with `/`. Routing never hands this function an
            // empty path or a query alone: `complete_empty_rewritten_path`
            // gives those their `/` first.
            ("", NotAbsolute),
            ("?q", NotAbsolute),
            ("#frag", NotAbsolute),
            ("x", NotAbsolute),
            (".evil/x", NotAbsolute),
            ("@evil.example/x", NotAbsolute),
            ("evil.example/x", NotAbsolute),
            ("http://internal.example/x", NotAbsolute),
            ("\\\\evil.example/x", NotAbsolute),
            ("%2fevil.example/x", NotAbsolute),
            // Dot segments, raw.
            ("/tenant-a/../tenant-b/secret", DotSegment),
            ("/tenant-a/./secret", DotSegment),
            ("/tenant-a/..", DotSegment),
            ("/tenant-a/.", DotSegment),
            ("/..", DotSegment),
            ("/../x", DotSegment),
            // Dot segments, `%2e`-encoded in either case and mixed.
            ("/tenant-a/%2e%2e/tenant-b/secret", DotSegment),
            ("/tenant-a/%2E%2E/tenant-b/secret", DotSegment),
            ("/tenant-a/%2e%2E/tenant-b/secret", DotSegment),
            ("/tenant-a/.%2e/tenant-b/secret", DotSegment),
            ("/tenant-a/%2e./tenant-b/secret", DotSegment),
            ("/tenant-a/%2e/secret", DotSegment),
            ("/tenant-a/%2E", DotSegment),
            // Followed by an encoded slash or a backslash.
            ("/tenant-a/..%2ftenant-b/secret", DotSegment),
            ("/tenant-a/..%2Ftenant-b/secret", DotSegment),
            ("/tenant-a/..\\tenant-b/secret", DotSegment),
            ("/tenant-a/..%5ctenant-b/secret", DotSegment),
            ("/tenant-a/..%5Ctenant-b/secret", DotSegment),
            ("/tenant-a/%2e%2e%2ftenant-b/secret", DotSegment),
            // Preceded by an encoded slash or a backslash too.
            ("/tenant-a/x%2f..%2fsecret", DotSegment),
            ("/tenant-a/x\\..\\secret", DotSegment),
            ("/tenant-a/x%5C..", DotSegment),
            // Before the first `?`, and on either side of a `#`, which a
            // template can write and a backend may keep.
            ("/tenant-a/..?x=1", DotSegment),
            ("/tenant-a/x/..#frag", DotSegment),
            ("/tenant-a/x#/../../tenant-b/secret", DotSegment),
            ("/a#/../b", DotSegment),
            ("/a/.#x", DotSegment),
            // Named `.` or `..` before a path parameter: `;` raw, or
            // `%3b` / `%3B`, the dots raw or `%2e`-encoded.
            ("/..;/x", DotSegment),
            ("/a/..;/b", DotSegment),
            ("/a/..;x=1/b", DotSegment),
            ("/a/.;/b", DotSegment),
            ("/a/..;", DotSegment),
            ("/a/%2e%2e;/b", DotSegment),
            ("/a/.%2e;x/b", DotSegment),
            ("/a/..%3b/b", DotSegment),
            ("/a/..%3Bx=1/b", DotSegment),
            ("/a/%2e%3b/b", DotSegment),
            // CR, LF, NUL, SP — anywhere, the query included.
            ("/a b", ForbiddenByte),
            ("/a\rb", ForbiddenByte),
            ("/a\nb", ForbiddenByte),
            ("/a\0b", ForbiddenByte),
            ("/a?q= ", ForbiddenByte),
            ("/a?q=\r\nx: y", ForbiddenByte),
        ] {
            assert_eq!(
                check_rewritten_path(path),
                Err(refusal),
                "{path:?} must be refused as {refusal:?}",
            );
        }
        for path in [
            "/",
            "/tenant-a/report.txt",
            "/a/..b",
            "/a/b..",
            "/a/b../c",
            "/a/.hidden",
            "/a/...",
            "/a/%2e%2e%2e",
            "/a/%2e%2e%2e/x",
            "/a/%252e%252e/x",
            "/a/.%2",
            "/a/%2e%2",
            "/a/..%2",
            "/a//b",
            "//x",
            "/a?next=/../b",
            "/a?x=%2e%2e%2f",
            "/a?x#/../b",
            "/docs#section",
            "/a#/b",
            "/a/x#..",
            "/a/..b;c/",
            "/a/x;..",
            "/a/;../b",
            "/a/%3b../b",
            "/a/..%3",
            "/a/..%3c/b",
            // `..` followed by an encoded control byte or delimiter other
            // than `;`: only a backend that truncates at, or strips, the
            // decoded byte reads `..`, and the check does not guess one.
            "/a/..%00/b",
            "/a/..%09/b",
            "/a/..%20/b",
            "/a/..%3f/b",
            "/a/..%23/b",
            // Names that hold dots without being `.` or `..`, and a dot
            // segment in the query alone.
            "/.well-known/x",
            "/a..b",
            "/x;v=1.0/y",
            "/...",
            "/..foo",
            "/%2efoo",
            "/a?x=/../y",
            "/v2/users?id=7",
            "/x?",
        ] {
            assert_eq!(
                check_rewritten_path(path),
                Ok(()),
                "{path:?} must be accepted",
            );
        }
    }

    /// An empty rewritten path, or a query alone, is given its `/` (RFC 9112
    /// §3.2.1); every other path, `/`-less or not, is left as it is.
    ///
    /// To SEE THIS RED: make `complete_empty_rewritten_path` return its
    /// argument unchanged.
    #[test]
    fn an_empty_or_query_only_rewritten_path_is_given_its_slash() {
        for (path, completed) in [
            ("", "/"),
            ("?x=1", "/?x=1"),
            ("?", "/?"),
            ("/", "/"),
            ("/a?b", "/a?b"),
            ("//x", "//x"),
            ("x", "x"),
            ("#frag", "#frag"),
            ("@evil.example/x", "@evil.example/x"),
        ] {
            assert_eq!(
                complete_empty_rewritten_path(path.to_owned()),
                completed,
                "{path:?}",
            );
        }
    }

    /// What `Router::route_from_request` must make of one request.
    #[derive(Debug, Clone, Copy)]
    enum Expect {
        /// `RewrittenPathRefused`: no `Location`, no redirect status.
        Refused,
        /// The divergence check's refusal, from the lookup, before any
        /// frontend's policy or rewrite is read: no `Location`, no redirect
        /// status.
        Diverged,
        /// Forwarded with this request target in both the `path` (HTTP/2
        /// `:path`) and the `uri` (HTTP/1.1 request line) of the status line.
        Forwarded(&'static str),
        /// A 3xx to this `Location`.
        Redirected(&'static str),
        /// A 401: the `required_auth` one, or a deny frontend's.
        Unauthorized,
        /// Routed to `cluster-legacy` with the legacy `https_redirect`
        /// location staged for the HTTP listener's 301.
        LegacyHttpsRedirect(&'static str),
    }

    /// `Router::route_from_request` completes an empty or query-only
    /// rewritten path with `/`, then refuses one that fails
    /// `check_rewritten_path` before either of its readers and before the
    /// `required_auth` check: no redirect `Location` is staged for a
    /// `redirect = permanent` frontend nor for a cluster's legacy
    /// `https_redirect` on this HTTP listener, a forwarding frontend never reaches
    /// the request rewrite, and a `required_auth` frontend answers 400 where
    /// a good path gets its 401. A deny frontend carries no rewrite, so the
    /// same refused path still gets its 401 there. The paths a template
    /// legitimately produces still route, with the exact target asserted,
    /// including the strip-prefix recipe the documentation gives and the `//x`
    /// its naive spelling makes.
    ///
    /// The divergence check runs first, in the lookup: a `..` or `%2e%2e`
    /// that takes the request out of its frontend under a reading is refused
    /// there and never reaches the rewrite, on every frontend alike, and so is
    /// a `..` followed by `%2f` or `\`, which a reading decodes or reads as
    /// `/`. The `..;` spelling, an ordinary name to every reading, selects the
    /// same frontend and is refused by the rewrite check, so each frontend
    /// that pins the order of the rewrite check against its own policy
    /// carries both spellings. A `..` that every reading resolves back into
    /// the same frontend (`/files/../files/x`, `/files/..%2ffiles/x`,
    /// `/files/..\files/x`, `/go/../go/x`, any `..` on a host whose only
    /// frontend is a catch-all) reaches the rewrite check too, in each of its
    /// spellings.
    ///
    /// To SEE THIS RED: delete the rewritten-path check that follows the
    /// HSTS hoist in `Router::route_from_request`. The forwarding bypasses
    /// then answer `Ok`, the redirect ones stage
    /// `http://go.example.com@evil.example/x` and the like, and the
    /// `required_auth` one answers `UnauthorizedRoute`. Deleting the
    /// `complete_empty_rewritten_path` call instead reddens `/strip`,
    /// `/strip?q`, `/old` and `/old?x=1`, which are then refused. Making
    /// `Router::refuse_divergent_path` (`crates/proto/src/router/canonical_path.rs`)
    /// return `Ok(())` at once reddens every `Diverged` row: the rewrite
    /// check then refuses them, or a deny frontend answers its 401. Making
    /// `Decoding::writes` keep `%2F` and `%5C` encoded, `Decoding::reads_backslash`
    /// answer `false` and `stage_reads` answer `stage == Stage::AsSent` (all
    /// in `crates/kawa/src/protocol/path.rs`) reddens the `/files/..%2f` and
    /// `/files/..\` rows that leave `/files/`, which the rewrite check then
    /// refuses instead. Making `separator_len` count `/` alone reddens the
    /// `/files/..%2ffiles/x` and `/files/..\files/x` rows, which are then
    /// forwarded.
    #[test]
    fn a_rewritten_path_that_leaves_its_template_is_refused_before_redirect_or_forward() {
        use Expect::{Diverged, Forwarded, LegacyHttpsRedirect, Redirected, Refused, Unauthorized};

        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        for (hostname, path, rewrite, redirect, position, required_auth) in [
            (
                "files.example.com",
                PathRule::prefix("/files/".to_owned()),
                "/tenant-a/$PATH[1]",
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            (
                "strip.example.com",
                PathRule::regex("/strip(.*)".to_owned()),
                "$PATH[1]",
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            (
                "go.example.com",
                PathRule::regex("/go(.*)".to_owned()),
                "$PATH[1]",
                RedirectPolicy::Permanent,
                RulePosition::Tree,
                false,
            ),
            (
                "old.example.com",
                PathRule::prefix("/old".to_owned()),
                "$PATH[1]",
                RedirectPolicy::Permanent,
                RulePosition::Tree,
                false,
            ),
            // The documented strip-prefix recipe: `/api/…` through a prefix
            // that keeps the slash, bare `/api` through a `REGEX_PATH` rule
            // that leaves the query to be carried over.
            (
                "api.example.com",
                PathRule::prefix("/api/".to_owned()),
                "/$PATH[1]",
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            (
                "api.example.com",
                PathRule::regex_path("/api".to_owned()),
                "/",
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            // Its naive spelling, which doubles the slash.
            (
                "naive.example.com",
                PathRule::prefix("/api".to_owned()),
                "/$PATH[1]",
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            // A `..` that comes from a hostname capture, not from the path.
            (
                "/(.*)/.cap.example.com",
                PathRule::prefix("/".to_owned()),
                "/tenant-a/$HOST[1]/x",
                RedirectPolicy::Forward,
                RulePosition::Pre,
                false,
            ),
            (
                "auth.example.com",
                PathRule::prefix("/files/".to_owned()),
                "/tenant-a/$PATH[1]",
                RedirectPolicy::Forward,
                RulePosition::Tree,
                true,
            ),
            // The only frontend of its host, a catch-all: every reading of a
            // path selects it, so the divergence check never refuses there.
            (
                "root.example.com",
                PathRule::prefix("/".to_owned()),
                "/tenant-a/$PATH[1]",
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
        ] {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some("cluster-a91".to_owned()),
                    address,
                    hostname: hostname.to_owned(),
                    path,
                    position: position.into(),
                    rewrite_path: Some(rewrite.to_owned()),
                    redirect: Some(redirect as i32),
                    required_auth: Some(required_auth),
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{hostname} must register: {error}"));
        }
        // Two deny frontends with the same rewrite: an `unauthorized` one, and
        // a clusterless forwarding one that `Frontend::new` turns into one.
        // Both drop their rewrite when they load, so the path that the
        // `files.example.com` frontend refuses still gets their 401.
        for (hostname, cluster_id, redirect) in [
            (
                "deny.example.com",
                Some("cluster-a91"),
                RedirectPolicy::Unauthorized,
            ),
            ("clusterless.example.com", None, RedirectPolicy::Forward),
        ] {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: cluster_id.map(ToOwned::to_owned),
                    address,
                    hostname: hostname.to_owned(),
                    path: PathRule::prefix("/files/".to_owned()),
                    position: RulePosition::Tree.into(),
                    rewrite_path: Some("/tenant-a/$PATH[1]".to_owned()),
                    redirect: Some(redirect as i32),
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{hostname} must register: {error}"));
        }
        // A cluster with the legacy `https_redirect`, whose 301 an HTTP
        // listener answers after routing: a refused rewritten path is a 400
        // before it, so no `https://` location is staged.
        proxy
            .add_cluster(Cluster {
                cluster_id: "cluster-legacy".to_owned(),
                https_redirect: true,
                ..Default::default()
            })
            .expect("the legacy https_redirect cluster must register");
        proxy
            .add_http_frontend(RequestHttpFrontend {
                cluster_id: Some("cluster-legacy".to_owned()),
                address,
                hostname: "legacy.example.com".to_owned(),
                path: PathRule::prefix("/files/".to_owned()),
                position: RulePosition::Tree.into(),
                rewrite_path: Some("/tenant-a/$PATH[1]".to_owned()),
                ..Default::default()
            })
            .expect("the legacy https_redirect frontend must register");
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        for (authority, path, expected) in [
            ("files.example.com", "/files/../tenant-b/secret", Diverged),
            (
                "files.example.com",
                "/files/%2e%2e/tenant-b/secret",
                Diverged,
            ),
            // `%2f` and `\` are separators to a reading too, so these leave
            // `/files/` there and never reach the rewrite.
            ("files.example.com", "/files/..%2ftenant-b/secret", Diverged),
            ("files.example.com", "/files/..\\tenant-b/secret", Diverged),
            ("files.example.com", "/files/./secret", Refused),
            (
                "files.example.com",
                "/files/x#/../../tenant-b/secret",
                Refused,
            ),
            ("files.example.com", "/files/..;/tenant-b/secret", Refused),
            (
                "files.example.com",
                "/files/..;x=1/tenant-b/secret",
                Refused,
            ),
            ("files.example.com", "/files/..%3b/tenant-b/secret", Refused),
            // A `..` that leaves `/files/` and comes back, or stays inside it:
            // every reading selects `/files/` again, so only the rewrite
            // check sees the `/tenant-a/../files/x` or `/tenant-a/x/..` it
            // builds.
            ("files.example.com", "/files/../files/x", Refused),
            ("files.example.com", "/files/%2E%2E/files/x", Refused),
            ("files.example.com", "/files/.%2e/files/x", Refused),
            ("files.example.com", "/files/%2e./files/x", Refused),
            ("files.example.com", "/files/%2e%2e/files/x", Refused),
            ("files.example.com", "/files/..%2ffiles/x", Refused),
            ("files.example.com", "/files/..\\files/x", Refused),
            ("files.example.com", "/files/x/..?x=1", Refused),
            ("strip.example.com", "/strip.evil/x", Refused),
            ("strip.example.com", "/strip@evil/x", Refused),
            (
                "strip.example.com",
                "/striphttp://internal.example/x",
                Refused,
            ),
            ("go.example.com", "/go.evil.example/", Refused),
            ("go.example.com", "/go@evil.example/x", Refused),
            ("go.example.com", "/go/../admin", Diverged),
            ("go.example.com", "/go/../go/x", Refused),
            ("old.example.com", "/oldx", Refused),
            ("...cap.example.com", "/", Refused),
            ("root.example.com", "/../tenant-b/secret", Refused),
            ("auth.example.com", "/files/../tenant-b/secret", Diverged),
            ("auth.example.com", "/files/..;/tenant-b/secret", Refused),
            (
                "files.example.com",
                "/files/report.txt",
                Forwarded("/tenant-a/report.txt"),
            ),
            (
                "files.example.com",
                "/files/a/..b",
                Forwarded("/tenant-a/a/..b"),
            ),
            (
                "files.example.com",
                "/files/x?next=/../y",
                Forwarded("/tenant-a/x?next=/../y"),
            ),
            (
                "files.example.com",
                "/files/a/..b;c/x",
                Forwarded("/tenant-a/a/..b;c/x"),
            ),
            (
                "files.example.com",
                "/files/x;..",
                Forwarded("/tenant-a/x;.."),
            ),
            ("strip.example.com", "/strip/x", Forwarded("/x")),
            ("strip.example.com", "/strip", Forwarded("/")),
            ("strip.example.com", "/strip?q", Forwarded("/?q")),
            ("api.example.com", "/api/x", Forwarded("/x")),
            ("api.example.com", "/api/", Forwarded("/")),
            ("api.example.com", "/api", Forwarded("/")),
            ("api.example.com", "/api?x=1", Forwarded("/?x=1")),
            ("naive.example.com", "/api/x", Forwarded("//x")),
            ("t.cap.example.com", "/", Forwarded("/tenant-a/t/x")),
            (
                "go.example.com",
                "/go/page",
                Redirected("http://go.example.com/page"),
            ),
            (
                "old.example.com",
                "/old",
                Redirected("http://old.example.com/"),
            ),
            (
                "old.example.com",
                "/old?x=1",
                Redirected("http://old.example.com/?x=1"),
            ),
            ("auth.example.com", "/files/x", Unauthorized),
            ("legacy.example.com", "/files/../tenant-b/secret", Diverged),
            ("legacy.example.com", "/files/..;/tenant-b/secret", Refused),
            (
                "legacy.example.com",
                "/files/x",
                LegacyHttpsRedirect("https://legacy.example.com/files/x"),
            ),
            ("deny.example.com", "/files/../tenant-b/secret", Diverged),
            (
                "deny.example.com",
                "/files/..;/tenant-b/secret",
                Unauthorized,
            ),
            (
                "clusterless.example.com",
                "/files/../tenant-b/secret",
                Diverged,
            ),
            (
                "clusterless.example.com",
                "/files/..;/tenant-b/secret",
                Unauthorized,
            ),
        ] {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some(authority.to_owned());
            context.path = Some(path.to_owned());
            context.method = Some(Method::Get);
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let split = &mut stream;
            // A parsed request carries a request status line; the rewrite
            // writes the new target into it.
            split.front.detached.status_line = kawa::StatusLine::Request {
                version: kawa::Version::V11,
                method: kawa::Store::Static(b"GET"),
                authority: kawa::Store::Empty,
                path: kawa::Store::Empty,
                uri: kawa::Store::Empty,
            };
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            let result =
                router.route_from_request(&mut split.context, &mut split.front, &listener, &view);

            match expected {
                Refused => {
                    assert!(
                        matches!(
                            result,
                            Err(crate::RetrieveClusterError::RewrittenPathRefused(_))
                        ),
                        "{authority}{path}: must be refused, got {result:?}",
                    );
                    assert_eq!(
                        split.context.redirect_location, None,
                        "{authority}{path}: a refused rewrite must not stage a Location",
                    );
                    assert_eq!(
                        split.context.redirect_status, None,
                        "{authority}{path}: a refused rewrite must not stage a redirect",
                    );
                }
                Diverged => {
                    assert!(
                        matches!(
                            result,
                            Err(crate::RetrieveClusterError::RetrieveFrontend(
                                crate::FrontendFromRequestError::PathDivergence(_)
                            ))
                        ),
                        "{authority}{path}: must be refused by the lookup, got {result:?}",
                    );
                    assert_eq!(
                        split.context.redirect_location, None,
                        "{authority}{path}: a divergence must not stage a Location",
                    );
                    assert_eq!(
                        split.context.redirect_status, None,
                        "{authority}{path}: a divergence must not stage a redirect",
                    );
                }
                Forwarded(target) => {
                    assert!(
                        matches!(result.as_deref(), Ok("cluster-a91")),
                        "{authority}{path}: must forward, got {result:?}",
                    );
                    let kawa::StatusLine::Request {
                        path: sent, uri, ..
                    } = &split.front.detached.status_line
                    else {
                        panic!("{authority}{path}: the status line must stay a request");
                    };
                    let buffer = split.front.storage.buffer();
                    assert_eq!(
                        (sent.data(buffer), uri.data(buffer)),
                        (target.as_bytes(), target.as_bytes()),
                        "{authority}{path}: `path` and `uri` must both carry {target:?}",
                    );
                }
                Redirected(location) => {
                    assert!(
                        matches!(result, Err(crate::RetrieveClusterError::HttpsRedirect)),
                        "{authority}{path}: must redirect, got {result:?}",
                    );
                    assert_eq!(
                        split.context.redirect_location.as_deref(),
                        Some(location),
                        "{authority}{path}: the Location follows the rewrite",
                    );
                }
                Unauthorized => assert!(
                    matches!(result, Err(crate::RetrieveClusterError::UnauthorizedRoute)),
                    "{authority}{path}: must answer the required_auth 401, got {result:?}",
                ),
                LegacyHttpsRedirect(location) => {
                    assert!(
                        matches!(result.as_deref(), Ok("cluster-legacy")),
                        "{authority}{path}: must route to the legacy cluster, got {result:?}",
                    );
                    assert_eq!(
                        split.context.redirect_location.as_deref(),
                        Some(location),
                        "{authority}{path}: the legacy https_redirect location is staged",
                    );
                }
            }
        }
    }

    /// A refusal on an HTTPS listener leaves the frontend's HSTS edit in the
    /// response snapshot, so the 400 default answer carries
    /// `Strict-Transport-Security` (RFC 6797 §8.1) as the 3xx and 401 do.
    /// The request spells its dot segment `..;`, which selects `/files/`
    /// under every reading: a raw `..` that leaves `/files/` is refused by the
    /// divergence check in the lookup, before any frontend edit is read.
    ///
    /// To SEE THIS RED: move the rewritten-path check above the HSTS hoist
    /// in `Router::route_from_request`. The refusal then leaves
    /// `headers_response` empty.
    #[test]
    fn a_refused_rewritten_path_on_https_keeps_the_hsts_edit_for_its_400() {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_https(address)
            .to_tls(None)
            .expect("test https listener config must build");
        let mut listener = crate::https::HttpsListener::try_new(config, Token(0))
            .expect("test https listener must build");
        listener
            .add_https_front(
                RequestHttpFrontend {
                    cluster_id: Some("cluster-a91".to_owned()),
                    address,
                    hostname: "secure.example.com".to_owned(),
                    path: PathRule::prefix("/files/".to_owned()),
                    position: RulePosition::Tree.into(),
                    rewrite_path: Some("/tenant-a/$PATH[1]".to_owned()),
                    hsts: Some(HstsConfig {
                        enabled: Some(true),
                        max_age: Some(31_536_000),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
                .to_frontend()
                .expect("the HSTS frontend must convert"),
            )
            .expect("the HSTS frontend must register");
        let listener = Rc::new(RefCell::new(listener));
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let clusters = HashMap::new();
        let view = RoutingView::new(&clusters, ListenerType::Https);
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        let mut context = HttpContext::new(
            rusty_ulid::Ulid::generate(),
            rusty_ulid::Ulid::generate(),
            crate::Protocol::HTTPS,
            "127.0.0.1:443"
                .parse()
                .expect("test public address must parse"),
            None,
            "SOZUBALANCEID".to_owned(),
            "Sozu-Id".to_owned(),
            false,
            false,
        );
        context.authority = Some("secure.example.com".to_owned());
        context.path = Some("/files/..;/tenant-b/secret".to_owned());
        context.method = Some(Method::Get);
        let mut stream = Stream::new(
            &mut PoolBufferSource::new(Rc::downgrade(&parts.pool)),
            context,
            crate::protocol::mux::test_support::test_answers(),
            65_535,
        )
        .expect("test stream must check out its buffers");
        let split = &mut stream;
        let result =
            router.route_from_request(&mut split.context, &mut split.front, &listener, &view);

        assert!(
            matches!(
                result,
                Err(crate::RetrieveClusterError::RewrittenPathRefused(_))
            ),
            "the dotted request must be refused, got {result:?}",
        );
        assert!(
            split
                .context
                .headers_response
                .iter()
                .any(|edit| edit.key.eq_ignore_ascii_case(b"strict-transport-security")),
            "the refusal must keep the HSTS edit for its 400",
        );
    }

    /// One rewriting frontend, one dot segment spelled for each check. The
    /// raw `..` takes `/files/../tenant-b/secret` out of `/files/` under a
    /// reading, so the divergence check refuses it in the lookup and the
    /// rewrite never runs. `..;` is an ordinary name to every reading, so
    /// `/files/..;/tenant-b/secret` selects `/files/` and its rewritten
    /// `/tenant-a/..;/tenant-b/secret` is refused by the rewrite check. Each
    /// 400 bumps its own counter and logs its own line, and leaves the
    /// other's alone.
    ///
    /// To SEE THIS RED: make `Router::refuse_divergent_path`
    /// (`crates/proto/src/router/canonical_path.rs`) return `Ok(())` at once. The raw
    /// `..` then reaches the rewrite check, which counts and logs it.
    #[test]
    fn each_path_refusal_keeps_its_own_counter_and_log_line() {
        use std::sync::mpsc;

        use sozu_command::proto::command::filtered_metrics::Inner;

        use crate::metrics::names;

        /// The calling thread's value of the counter `name`, 0 when absent.
        fn local_count(name: &str) -> i64 {
            crate::metrics::METRICS.with(|metrics| {
                match metrics
                    .borrow_mut()
                    .dump_local_proxy_metrics()
                    .get(name)
                    .and_then(|metric| metric.inner.as_ref())
                {
                    Some(Inner::Count(count)) => *count,
                    _ => 0,
                }
            })
        }

        const DIVERGED: &str = "/files/../tenant-b/secret";
        const REFUSED: &str = "/files/..;/tenant-b/secret";

        let (sender, receiver) = mpsc::channel();
        let output = crate::capture_test_logs(move || {
            let port = crate::testing::provide_port();
            let address = SocketAddress::new_v4(127, 0, 0, 1, port);
            let config = ListenerBuilder::new_http(address)
                .to_http(None)
                .expect("test http listener config must build");
            let parts = crate::testing::prebuild_server(10, 16_384, false)
                .expect("test server parts must build");
            let pool = parts.pool.clone();
            let mut proxy =
                HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
            let token = Token(0);
            proxy
                .add_listener(config, token)
                .expect("test listener must register");
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some("cluster-a91".to_owned()),
                    address,
                    hostname: "files.example.com".to_owned(),
                    path: PathRule::prefix("/files/".to_owned()),
                    position: RulePosition::Tree.into(),
                    rewrite_path: Some("/tenant-a/$PATH[1]".to_owned()),
                    ..Default::default()
                })
                .expect("the rewriting frontend must register");
            let listener = proxy
                .get_listener(&token)
                .expect("the registered listener must be reachable");
            let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

            for path in [DIVERGED, REFUSED] {
                let divergences = local_count(names::http::PATH_DIVERGENCE);
                let refusals = local_count(names::http::REWRITTEN_PATH_REFUSED);
                let mut context = HttpContext::new(
                    rusty_ulid::Ulid::generate(),
                    rusty_ulid::Ulid::generate(),
                    crate::Protocol::HTTP,
                    "127.0.0.1:80"
                        .parse()
                        .expect("test public address must parse"),
                    None,
                    "SOZUBALANCEID".to_owned(),
                    "Sozu-Id".to_owned(),
                    false,
                    false,
                );
                context.authority = Some("files.example.com".to_owned());
                context.path = Some(path.to_owned());
                context.method = Some(Method::Get);
                let mut stream = Stream::new(
                    &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                    context,
                    crate::protocol::mux::test_support::test_answers(),
                    65_535,
                )
                .expect("test stream must check out its buffers");
                let split = &mut stream;
                let proxy_ref = proxy.borrow();
                let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
                let result = router.route_from_request(
                    &mut split.context,
                    &mut split.front,
                    &listener,
                    &view,
                );
                let refused_by = match result {
                    Err(crate::RetrieveClusterError::RetrieveFrontend(
                        crate::FrontendFromRequestError::PathDivergence(_),
                    )) => "divergence",
                    Err(crate::RetrieveClusterError::RewrittenPathRefused(_)) => "rewrite",
                    _ => "neither",
                };
                sender
                    .send((
                        path,
                        refused_by,
                        local_count(names::http::PATH_DIVERGENCE) - divergences,
                        local_count(names::http::REWRITTEN_PATH_REFUSED) - refusals,
                    ))
                    .expect("the test thread must still be listening");
            }
        });

        assert_eq!(
            receiver.try_iter().collect::<Vec<_>>(),
            vec![(DIVERGED, "divergence", 1, 0), (REFUSED, "rewrite", 0, 1)],
            "each spelling must be refused by its own check and bump its counter alone",
        );
        for line in [
            "a reading of it selects another frontend",
            "the frontend's rewrite_path produced a path that is not forwarded (reason=dot_segment",
        ] {
            assert_eq!(
                output.matches(line).count(),
                1,
                "{line:?} must be logged exactly once: {output}",
            );
        }
    }

    /// `Router::route_from_request` refuses a rewritten host that is not
    /// `host[:port]` before either of its readers and before the
    /// `required_auth` check: no `Location` is staged for a
    /// `redirect = permanent` frontend, a forwarding frontend never reaches the
    /// request rewrite, and a `required_auth` frontend answers 400 where a
    /// good host gets its 401. The hosts a template legitimately produces still
    /// route, with the exact authority asserted: a one-label `$PATH[1]` capture
    /// on the unanchored rule, an anchored capture, a `$HOST[1]` capture, a
    /// frontend without `rewrite_host`. `rewrite_port` is read by the redirect
    /// alone, which replaces the `:port` of the rewritten host with it, so
    /// `a:1` with `rewrite_port = 2` redirects to `a:2` and is forwarded as
    /// `a:1`; `a:1:2` is refused. `$HOST[n]` is taken from the host routing
    /// looked up, without the trailing dot of its absolute form
    /// (`normalize_hostname`, `crates/proto/src/router/mod.rs`), so
    /// `$HOST[0].internal` makes `abs.example.com.internal` of
    /// `Host: abs.example.com.`, as of `Host: abs.example.com`, on a frontend
    /// declared only as `abs.example.com.`, the same on `dot.example.com.`
    /// beside its relative twin, and `empty..example.com.internal`, an empty
    /// label, of `Host: empty..example.com`, which a regex segment that accepts
    /// the empty string takes; that one is refused. A literal
    /// `rewrite_host = "a b"` on `/l/` registers and is refused, not served by
    /// the `/` frontend beside it.
    ///
    /// To SEE THIS RED: delete the rewritten-host check that follows the
    /// rewritten-path check in `Router::route_from_request`. The redirect
    /// bypasses then stage `http://a@evil.example/x.internal/t/…` and the
    /// like, the forwarding ones answer `Ok`, and the `required_auth` one
    /// answers `UnauthorizedRoute`. Refusing the literal in `Frontend::new`
    /// (`crates/proto/src/router/mod.rs`) instead fails its registration here. Handing
    /// `RouteResult` the raw host instead of the normalised one in
    /// `Router::lookup` (`crates/proto/src/router/mod.rs`) makes
    /// `abs.example.com..internal` of `Host: abs.example.com.`, which is
    /// refused.
    #[test]
    fn a_rewritten_host_that_is_not_a_host_is_refused_before_redirect_or_forward() {
        /// What `Router::route_from_request` must make of one request.
        #[derive(Debug, Clone, Copy)]
        enum Host {
            /// `RewrittenHostRefused`: no `Location`, no redirect status.
            Refused,
            /// Forwarded with this request-line authority.
            Forwarded(&'static str),
            /// A 3xx to this `Location`.
            Redirected(&'static str),
            /// The `required_auth` 401.
            Unauthorized,
        }
        use Host::{Forwarded, Redirected, Refused, Unauthorized};

        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        for (hostname, path, rewrite_host, rewrite_port, redirect, position, required_auth) in [
            (
                "t.example.com",
                PathRule::regex("/t/(.*)".to_owned()),
                Some("$PATH[1].internal"),
                None,
                RedirectPolicy::Permanent,
                RulePosition::Tree,
                false,
            ),
            (
                "f.example.com",
                PathRule::regex("/f/(.*)".to_owned()),
                Some("$PATH[1].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            (
                "p.example.com",
                PathRule::prefix("/p/".to_owned()),
                Some("$PATH[1].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            (
                "rp.example.com",
                PathRule::prefix("/rp/".to_owned()),
                Some("$PATH[1].internal"),
                None,
                RedirectPolicy::Permanent,
                RulePosition::Tree,
                false,
            ),
            // The anchored capture the documentation advises.
            (
                "a.example.com",
                PathRule::regex("/t/([a-z0-9-]+)/.*".to_owned()),
                Some("$PATH[1].internal"),
                None,
                RedirectPolicy::Permanent,
                RulePosition::Tree,
                false,
            ),
            (
                "a.example.com",
                PathRule::regex("/f/([a-z0-9-]+)/.*".to_owned()),
                Some("$PATH[1].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            // A host capture.
            (
                "/([a-z0-9-]+)/.h.example.com",
                PathRule::prefix("/".to_owned()),
                Some("$HOST[1].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Pre,
                false,
            ),
            // A whole capture as the host, with and without `rewrite_port`.
            (
                "port.example.com",
                PathRule::regex("/r/(.*)".to_owned()),
                Some("$PATH[1]"),
                Some(2),
                RedirectPolicy::Permanent,
                RulePosition::Tree,
                false,
            ),
            (
                "port.example.com",
                PathRule::regex("/f/(.*)".to_owned()),
                Some("$PATH[1]"),
                Some(2),
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            (
                "auth.example.com",
                PathRule::regex("/f/(.*)".to_owned()),
                Some("$PATH[1].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                true,
            ),
            (
                "plain.example.com",
                PathRule::prefix("/".to_owned()),
                None,
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            // The same template on a frontend declared only in the absolute
            // form, which answers both spellings.
            (
                "abs.example.com.",
                PathRule::prefix("/".to_owned()),
                Some("$HOST[0].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            // The same template on a frontend declared in the absolute form
            // and on its relative twin: the twin answers both spellings, and
            // `$HOST[0]` carries no trailing dot.
            (
                "dot.example.com.",
                PathRule::prefix("/".to_owned()),
                Some("$HOST[0].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            (
                "dot.example.com",
                PathRule::prefix("/".to_owned()),
                Some("$HOST[0].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            // A regex segment that accepts the empty string takes a host with
            // an empty label, which `$HOST[0]` keeps.
            (
                "empty./[a-z]*/.example.com",
                PathRule::prefix("/".to_owned()),
                Some("$HOST[0].internal"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            // A literal that is not a host, beside a broader frontend.
            (
                "l.example.com",
                PathRule::prefix("/l/".to_owned()),
                Some("a b"),
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
            (
                "l.example.com",
                PathRule::prefix("/".to_owned()),
                None,
                None,
                RedirectPolicy::Forward,
                RulePosition::Tree,
                false,
            ),
        ] {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some("cluster-a92".to_owned()),
                    address,
                    hostname: hostname.to_owned(),
                    path,
                    position: position.into(),
                    rewrite_host: rewrite_host.map(ToOwned::to_owned),
                    rewrite_port,
                    redirect: Some(redirect as i32),
                    required_auth: Some(required_auth),
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{hostname} must register: {error}"));
        }
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        for (authority, path, expected) in [
            ("t.example.com", "/t/a@evil.example/x", Refused),
            ("t.example.com", "/t/evil.example/", Refused),
            ("t.example.com", "/t/evil.example?", Refused),
            ("t.example.com", "/t/evil.example#", Refused),
            ("t.example.com", "/t/tenant1/x", Refused),
            ("t.example.com", "/t/", Refused),
            (
                "t.example.com",
                "/t/tenant1",
                Redirected("http://tenant1.internal/t/tenant1"),
            ),
            ("f.example.com", "/f/a@evil.example/x", Refused),
            ("f.example.com", "/f/evil.example?", Refused),
            ("f.example.com", "/f/a%2Fb", Refused),
            ("f.example.com", "/f/a..b", Refused),
            ("f.example.com", "/f/evil.example:443", Refused),
            ("f.example.com", "/f/tenant1", Forwarded("tenant1.internal")),
            ("p.example.com", "/p/evil.example?", Refused),
            ("p.example.com", "/p/a@evil.example/x", Refused),
            ("p.example.com", "/p/tenant1", Forwarded("tenant1.internal")),
            ("rp.example.com", "/rp/evil.example?", Refused),
            (
                "rp.example.com",
                "/rp/tenant1",
                Redirected("http://tenant1.internal/rp/tenant1"),
            ),
            (
                "a.example.com",
                "/t/tenant1/x",
                Redirected("http://tenant1.internal/t/tenant1/x"),
            ),
            (
                "a.example.com",
                "/f/tenant1/x",
                Forwarded("tenant1.internal"),
            ),
            ("tenant1.h.example.com", "/x", Forwarded("tenant1.internal")),
            ("port.example.com", "/r/a:1", Redirected("http://a:2/r/a:1")),
            ("port.example.com", "/r/a:1:2", Refused),
            ("port.example.com", "/r/a:0", Refused),
            ("port.example.com", "/f/a:1", Forwarded("a:1")),
            ("port.example.com", "/f/[::1]:8080", Forwarded("[::1]:8080")),
            ("port.example.com", "/f/a:1:2", Refused),
            ("auth.example.com", "/f/evil.example?", Refused),
            ("auth.example.com", "/f/tenant1", Unauthorized),
            ("plain.example.com", "/x", Forwarded("client.example")),
            (
                "abs.example.com.",
                "/x",
                Forwarded("abs.example.com.internal"),
            ),
            (
                "abs.example.com",
                "/x",
                Forwarded("abs.example.com.internal"),
            ),
            (
                "dot.example.com.",
                "/x",
                Forwarded("dot.example.com.internal"),
            ),
            (
                "dot.example.com",
                "/x",
                Forwarded("dot.example.com.internal"),
            ),
            ("empty..example.com", "/x", Refused),
            ("l.example.com", "/l/x", Refused),
            ("l.example.com", "/x", Forwarded("client.example")),
        ] {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some(authority.to_owned());
            context.path = Some(path.to_owned());
            context.method = Some(Method::Get);
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let split = &mut stream;
            // The authority a parsed request carries; a host rewrite replaces
            // it, and a frontend without one leaves it as it is.
            split.front.detached.status_line = kawa::StatusLine::Request {
                version: kawa::Version::V11,
                method: kawa::Store::Static(b"GET"),
                authority: kawa::Store::Static(b"client.example"),
                path: kawa::Store::Empty,
                uri: kawa::Store::Empty,
            };
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            let result =
                router.route_from_request(&mut split.context, &mut split.front, &listener, &view);

            match expected {
                Refused => {
                    assert!(
                        matches!(
                            result,
                            Err(crate::RetrieveClusterError::RewrittenHostRefused(_))
                        ),
                        "{authority}{path}: must be refused, got {result:?}",
                    );
                    assert_eq!(
                        split.context.redirect_location, None,
                        "{authority}{path}: a refused rewrite must not stage a Location",
                    );
                    assert_eq!(
                        split.context.redirect_status, None,
                        "{authority}{path}: a refused rewrite must not stage a redirect",
                    );
                }
                Forwarded(sent) => {
                    assert!(
                        matches!(result.as_deref(), Ok("cluster-a92")),
                        "{authority}{path}: must forward, got {result:?}",
                    );
                    let kawa::StatusLine::Request {
                        authority: forwarded,
                        ..
                    } = &split.front.detached.status_line
                    else {
                        panic!("{authority}{path}: the status line must stay a request");
                    };
                    assert_eq!(
                        forwarded.data(split.front.storage.buffer()),
                        sent.as_bytes(),
                        "{authority}{path}: the backend authority must be {sent:?}",
                    );
                }
                Redirected(location) => {
                    assert!(
                        matches!(result, Err(crate::RetrieveClusterError::HttpsRedirect)),
                        "{authority}{path}: must redirect, got {result:?}",
                    );
                    assert_eq!(
                        split.context.redirect_location.as_deref(),
                        Some(location),
                        "{authority}{path}: the Location follows the rewrite",
                    );
                }
                Unauthorized => assert!(
                    matches!(result, Err(crate::RetrieveClusterError::UnauthorizedRoute)),
                    "{authority}{path}: must answer the required_auth 401, got {result:?}",
                ),
            }
        }
    }

    /// The three refusals of a request path run in one order: the divergence
    /// check inside the lookup, then the rewritten-path check, then the
    /// rewritten-host check. One frontend rewrites both, from the same
    /// capture, so each refused spelling below also fails every check that
    /// runs after the one that refuses it: `/files/../tenant-b/secret` would
    /// make `/tenant-a/../tenant-b/secret` and `../tenant-b/secret.internal`,
    /// and `/files/..;/tenant-b/secret` would make `..;/tenant-b/secret.internal`.
    /// Whichever check runs first refuses, bumps its own counter and logs its
    /// own line, and the others see nothing; `/files/a@b` passes both earlier
    /// checks and only its host `a@b.internal` is refused, and `/files/tenant1`
    /// passes all three.
    ///
    /// To SEE THIS RED: make `Router::refuse_divergent_path`
    /// (`crates/proto/src/router/canonical_path.rs`) return `Ok(())` at once, and the
    /// raw `..` is counted by the rewritten-path check; or move the
    /// rewritten-host check above the rewritten-path check in
    /// `Router::route_from_request`, and `..;` is counted by the host check.
    #[test]
    fn divergence_then_rewritten_path_then_rewritten_host_each_with_its_own_counter() {
        use std::sync::mpsc;

        use sozu_command::proto::command::filtered_metrics::Inner;

        use crate::metrics::names;

        /// The calling thread's value of the counter `name`, 0 when absent.
        fn local_count(name: &str) -> i64 {
            crate::metrics::METRICS.with(|metrics| {
                match metrics
                    .borrow_mut()
                    .dump_local_proxy_metrics()
                    .get(name)
                    .and_then(|metric| metric.inner.as_ref())
                {
                    Some(Inner::Count(count)) => *count,
                    _ => 0,
                }
            })
        }

        const DIVERGED: &str = "/files/../tenant-b/secret";
        const PATH_REFUSED: &str = "/files/..;/tenant-b/secret";
        const HOST_REFUSED: &str = "/files/a@b";
        const FORWARDED: &str = "/files/tenant1";
        const COUNTERS: [&str; 3] = [
            names::http::PATH_DIVERGENCE,
            names::http::REWRITTEN_PATH_REFUSED,
            names::http::REWRITTEN_HOST_REFUSED,
        ];

        let (sender, receiver) = mpsc::channel();
        let output = crate::capture_test_logs(move || {
            let port = crate::testing::provide_port();
            let address = SocketAddress::new_v4(127, 0, 0, 1, port);
            let config = ListenerBuilder::new_http(address)
                .to_http(None)
                .expect("test http listener config must build");
            let parts = crate::testing::prebuild_server(10, 16_384, false)
                .expect("test server parts must build");
            let pool = parts.pool.clone();
            let mut proxy =
                HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
            let token = Token(0);
            proxy
                .add_listener(config, token)
                .expect("test listener must register");
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some("cluster-a92".to_owned()),
                    address,
                    hostname: "files.example.com".to_owned(),
                    path: PathRule::prefix("/files/".to_owned()),
                    position: RulePosition::Tree.into(),
                    rewrite_host: Some("$PATH[1].internal".to_owned()),
                    rewrite_path: Some("/tenant-a/$PATH[1]".to_owned()),
                    ..Default::default()
                })
                .expect("the rewriting frontend must register");
            let listener = proxy
                .get_listener(&token)
                .expect("the registered listener must be reachable");
            let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

            for path in [DIVERGED, PATH_REFUSED, HOST_REFUSED, FORWARDED] {
                let before = COUNTERS.map(local_count);
                let mut context = HttpContext::new(
                    rusty_ulid::Ulid::generate(),
                    rusty_ulid::Ulid::generate(),
                    crate::Protocol::HTTP,
                    "127.0.0.1:80"
                        .parse()
                        .expect("test public address must parse"),
                    None,
                    "SOZUBALANCEID".to_owned(),
                    "Sozu-Id".to_owned(),
                    false,
                    false,
                );
                context.authority = Some("files.example.com".to_owned());
                context.path = Some(path.to_owned());
                context.method = Some(Method::Get);
                let mut stream = Stream::new(
                    &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                    context,
                    crate::protocol::mux::test_support::test_answers(),
                    65_535,
                )
                .expect("test stream must check out its buffers");
                let split = &mut stream;
                let proxy_ref = proxy.borrow();
                let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
                let result = router.route_from_request(
                    &mut split.context,
                    &mut split.front,
                    &listener,
                    &view,
                );
                let answered_by = match result.as_deref() {
                    Err(crate::RetrieveClusterError::RetrieveFrontend(
                        crate::FrontendFromRequestError::PathDivergence(_),
                    )) => "divergence",
                    Err(crate::RetrieveClusterError::RewrittenPathRefused(_)) => "path",
                    Err(crate::RetrieveClusterError::RewrittenHostRefused(_)) => "host",
                    Ok("cluster-a92") => "forwarded",
                    _ => "other",
                };
                let after = COUNTERS.map(local_count);
                sender
                    .send((path, answered_by, [0, 1, 2].map(|i| after[i] - before[i])))
                    .expect("the test thread must still be listening");
            }
        });

        assert_eq!(
            receiver.try_iter().collect::<Vec<_>>(),
            vec![
                (DIVERGED, "divergence", [1, 0, 0]),
                (PATH_REFUSED, "path", [0, 1, 0]),
                (HOST_REFUSED, "host", [0, 0, 1]),
                (FORWARDED, "forwarded", [0, 0, 0]),
            ],
            "each spelling must be answered by the first check that refuses it, \
             which alone bumps its counter",
        );
        for line in [
            "a reading of it selects another frontend",
            "the frontend's rewrite_path produced a path that is not forwarded (reason=dot_segment",
            "the frontend's rewrite_host produced a host that is not forwarded (reason=not_a_hostname",
        ] {
            assert_eq!(
                output.matches(line).count(),
                1,
                "{line:?} must be logged exactly once: {output}",
            );
        }
    }

    /// On a host rewrite, `X-Forwarded-Host` follows the listener's
    /// `forwarded_headers` mode: `both` and `x_forwarded` replace a client
    /// one with the authority the client sent, `rfc7239` and `none` inject
    /// none, and `none` leaves a client one as sent. (`rfc7239` elided the
    /// client one earlier, in `HttpContext::on_request_headers`.)
    ///
    /// To SEE THIS RED: in `apply_request_rewrites_and_headers`, set
    /// `synthesises_xfh` to `rewriting_host` alone. `rfc7239` and `none` then
    /// carry `X-Forwarded-Host: rewrite.example.com`.
    #[test]
    fn a_host_rewrite_discloses_x_forwarded_host_only_in_x_forwarded_modes() {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        proxy
            .add_http_frontend(RequestHttpFrontend {
                cluster_id: Some("cluster-322".to_owned()),
                address,
                hostname: "rewrite.example.com".to_owned(),
                path: PathRule::prefix("/".to_owned()),
                position: RulePosition::Tree.into(),
                rewrite_host: Some("internal.example.com".to_owned()),
                ..Default::default()
            })
            .expect("the rewriting frontend must register");
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        for (mode, client_xfh, expected) in [
            (
                ForwardedHeaders::Both,
                true,
                vec![b"rewrite.example.com".to_vec()],
            ),
            (
                ForwardedHeaders::XForwarded,
                true,
                vec![b"rewrite.example.com".to_vec()],
            ),
            (ForwardedHeaders::Rfc7239, false, vec![]),
            (
                ForwardedHeaders::None,
                true,
                vec![b"client.example".to_vec()],
            ),
        ] {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.forwarded_headers = mode;
            context.authority = Some("rewrite.example.com".to_owned());
            context.path = Some("/".to_owned());
            context.method = Some(Method::Get);
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            if client_xfh {
                stream.front.push_block(kawa::Block::Header(kawa::Pair {
                    key: kawa::Store::Static(b"X-Forwarded-Host"),
                    val: kawa::Store::Static(b"client.example"),
                }));
            }
            let split = &mut stream;
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            router
                .route_from_request(&mut split.context, &mut split.front, &listener, &view)
                .unwrap_or_else(|error| panic!("{mode:?} must route: {error}"));

            let buffer = split.front.storage.buffer();
            let forwarded_hosts: Vec<Vec<u8>> = split
                .front
                .blocks
                .iter()
                .filter_map(|block| match block {
                    kawa::Block::Header(pair)
                        if !pair.is_elided()
                            && pair
                                .key
                                .data(buffer)
                                .eq_ignore_ascii_case(b"X-Forwarded-Host") =>
                    {
                        Some(pair.val.data(buffer).to_vec())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                forwarded_hosts, expected,
                "{mode:?}: X-Forwarded-Host after a host rewrite"
            );
        }
    }

    /// What `strict_sni_binding` compares the authority with: the names of the
    /// certificate the connection was served, or the SNI itself when no
    /// certificate covered it (`tls_cert_names` is `None`, see
    /// `HttpsSession::upgrade_handshake` in `crates/proto/src/https.rs`).
    ///
    /// To SEE THIS RED: in `Router::route_from_request`, make the `None` arm of
    /// the match on `tls_cert_names` answer `None`. The request for the SNI
    /// itself is then refused.
    #[test]
    fn the_authority_is_held_to_the_certificate_or_else_to_the_sni() {
        const SNI: &str = "a.example.com";
        const OTHER: &str = "b.example.com";
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts = crate::testing::prebuild_server(10, 16_384, false)
            .expect("test server parts must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let token = Token(0);
        proxy
            .add_listener(config, token)
            .expect("test listener must register");
        for hostname in [SNI, OTHER] {
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some("cluster-sni".to_owned()),
                    address,
                    hostname: hostname.to_owned(),
                    path: PathRule::prefix("/".to_owned()),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .unwrap_or_else(|error| panic!("{hostname} must register: {error}"));
        }
        let listener = proxy
            .get_listener(&token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        for (certificate_names, authority, routed) in [
            (None, SNI, true),
            (None, OTHER, false),
            (Some(vec!["*.example.com".to_owned()]), OTHER, true),
            (Some(vec![SNI.to_owned()]), OTHER, false),
        ] {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTPS,
                "127.0.0.1:443"
                    .parse()
                    .expect("test public address must parse"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            context.authority = Some(authority.to_owned());
            context.path = Some("/".to_owned());
            context.method = Some(Method::Get);
            context.tls_server_name = Some(SNI.to_owned());
            context.tls_cert_names = certificate_names.clone().map(std::sync::Arc::new);
            assert!(
                context.strict_sni_binding,
                "the binding is on unless the listener turns it off"
            );
            let mut stream = Stream::new(
                &mut PoolBufferSource::new(Rc::downgrade(&pool)),
                context,
                crate::protocol::mux::test_support::test_answers(),
                65_535,
            )
            .expect("test stream must check out its buffers");
            let split = &mut stream;
            let proxy_ref = proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            let result =
                router.route_from_request(&mut split.context, &mut split.front, &listener, &view);
            let case = format!("SNI {SNI}, certificate {certificate_names:?}, host {authority}");
            if routed {
                assert!(result.is_ok(), "{case}: must route, got {result:?}");
            } else {
                assert!(
                    matches!(
                        result,
                        Err(crate::RetrieveClusterError::SniAuthorityMismatch { .. })
                    ),
                    "{case}: must be refused, got {result:?}"
                );
            }
        }
    }

    // Asserts on `debug!` output: gate on the same condition that compiles it in.
    #[cfg(any(debug_assertions, feature = "logs-debug", feature = "logs-trace"))]
    #[test]
    fn routing_runtime_logs_bound_method_authority_sni_and_certificate_names() {
        use super::{log_coalescing_accepted, log_sni_authority_mismatch};

        const METHOD_SECRET: &str = "MUX_ROUTE_METHOD_SECRET_SENTINEL";
        const AUTHORITY_SECRET: &str = "MUX_ROUTE_AUTHORITY_SECRET_SENTINEL";
        const SNI_SECRET: &str = "MUX_ROUTE_SNI_SECRET_SENTINEL";
        const SAN_SECRET: &str = "MUX_ROUTE_SAN_SECRET_SENTINEL";

        let long_value = |marker: &str| format!("{marker}{}", "x".repeat(4096));
        let method = long_value(METHOD_SECRET);
        let authority = long_value(AUTHORITY_SECRET);
        let sni = long_value(SNI_SECRET);
        let san = long_value(SAN_SECRET);
        let method_len = method.len();
        let authority_len = authority.len();
        let sni_len = sni.len();
        let san_len = san.len();

        let output = crate::capture_test_logs_at_level("debug", move || {
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTPS,
                "127.0.0.1:443"
                    .parse()
                    .expect("test public address must parse"),
                Some(
                    "127.0.0.1:12345"
                        .parse()
                        .expect("test session address must parse"),
                ),
                String::new(),
                String::new(),
                false,
                false,
            );
            context.method = Some(crate::protocol::http::parser::Method::Custom(method));
            context.authority = Some(authority.clone());
            context.tls_cert_names = Some(std::sync::Arc::new(vec![san.clone()]));

            log_coalescing_accepted(&context, &authority, &sni, &san);
            log_sni_authority_mismatch(
                &context,
                &authority,
                &sni,
                context.tls_cert_names.as_deref().map(Vec::as_slice),
            );
        });

        for secret in [METHOD_SECRET, AUTHORITY_SECRET, SNI_SECRET, SAN_SECRET] {
            assert!(
                !output.contains(secret),
                "mux routing runtime log leaked {secret}: {output}"
            );
        }
        for metadata in [
            format!("bytes={method_len}"),
            format!("authority_bytes=Some({authority_len})"),
            format!("authority_bytes={authority_len}"),
            format!("sni_bytes={sni_len}"),
            format!("matched_san_bytes={san_len}"),
            "certificate_sans_count=1".to_owned(),
            format!("certificate_sans_bytes={san_len}"),
        ] {
            assert!(
                output.contains(&metadata),
                "mux routing runtime log omitted {metadata}: {output}"
            );
        }
        assert!(
            output.len() <= 2048,
            "mux routing runtime capture is not bounded: {} bytes",
            output.len()
        );
    }

    /// A refused rewritten host is logged by its reason and its length, never
    /// its bytes, which a `$PATH[n]` capture copied from the client.
    ///
    /// To SEE THIS RED: log `host` itself in `log_rewritten_host_refused`.
    #[test]
    fn a_refused_rewritten_host_is_logged_by_its_length_not_its_bytes() {
        use super::log_rewritten_host_refused;
        use crate::router::RewrittenHostRefusal;

        const HOST_SECRET: &str = "MUX_REWRITTEN_HOST_SECRET_SENTINEL";

        let host = format!("a@{HOST_SECRET}{}/x.internal", "x".repeat(4096));
        let host_len = host.len();
        let output = crate::capture_test_logs(move || {
            let context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTP,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
                None,
                String::new(),
                String::new(),
                false,
                false,
            );
            log_rewritten_host_refused(&context, &host, RewrittenHostRefusal::NotAHostname);
        });

        assert!(
            !output.contains(HOST_SECRET),
            "the rewritten-host refusal leaked the host: {output}"
        );
        for metadata in [
            "reason=not_a_hostname".to_owned(),
            format!("rewritten_host_bytes={host_len}"),
        ] {
            assert!(
                output.contains(&metadata),
                "the rewritten-host refusal omitted {metadata}: {output}"
            );
        }
        assert!(
            output.len() <= 1024,
            "the rewritten-host refusal capture is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn match_exact() {
        assert!(authority_matches_sni("example.com", "example.com"));
    }

    #[test]
    fn match_different_case() {
        assert!(authority_matches_sni("Example.COM", "example.com"));
    }

    #[test]
    fn match_authority_with_port() {
        assert!(authority_matches_sni("example.com:8443", "example.com"));
    }

    #[test]
    fn reject_different_host() {
        assert!(!authority_matches_sni(
            "tenant-b.example.com",
            "tenant-a.example.com"
        ));
    }

    #[test]
    fn reject_substring_attack() {
        // Length check guards against an authority that is a prefix or
        // suffix of the SNI (or vice versa).
        assert!(!authority_matches_sni("example.co", "example.com"));
        assert!(!authority_matches_sni("example.commons", "example.com"));
    }

    #[test]
    fn reject_wildcard_not_expanded() {
        // Wildcard cert selection happens at the cert-resolver layer; the SNI
        // we see here is the concrete name the client sent. Do not silently
        // accept `*.example.com` as matching `foo.example.com`.
        assert!(!authority_matches_sni("foo.example.com", "*.example.com"));
    }

    #[test]
    fn ipv6_bracketed_literal_with_port() {
        // `[::1]:8443` must still match the SNI `[::1]`; only the trailing
        // `:8443` is a port (all digits → stripped).
        assert!(authority_matches_sni("[::1]:8443", "[::1]"));
    }

    #[test]
    fn ipv6_bracketed_without_port() {
        // The `:` characters inside the brackets must not be mistaken for a
        // port separator: the tail after the last `:` is `1]`, not all
        // digits, so it is NOT stripped and the whole string compares.
        assert!(authority_matches_sni("[::1]", "[::1]"));
    }
}

#[cfg(test)]
mod authority_matched_cert_name_tests {
    use super::authority_matched_cert_name;

    #[test]
    fn cert_name_match_exact_single_san() {
        let names = vec!["example.com".to_owned()];
        assert_eq!(
            authority_matched_cert_name("example.com", &names),
            Some("example.com"),
        );
    }

    #[test]
    fn cert_name_match_wildcard_left_most() {
        let names = vec!["*.cleverapps.io".to_owned()];
        assert_eq!(
            authority_matched_cert_name("staging-3.cleverapps.io", &names),
            Some("*.cleverapps.io"),
        );
    }

    #[test]
    fn cert_name_reject_wildcard_apex() {
        // RFC 6125 §6.4.3: `*.example.com` does NOT cover the apex
        // `example.com` — the wildcard label must consume exactly one
        // non-empty label.
        let names = vec!["*.example.com".to_owned()];
        assert_eq!(authority_matched_cert_name("example.com", &names), None);
    }

    #[test]
    fn cert_name_reject_wildcard_two_labels() {
        // `*.example.com` cannot cross dots: `a.b.example.com` has two
        // labels before `example.com` and must be rejected.
        let names = vec!["*.example.com".to_owned()];
        assert_eq!(authority_matched_cert_name("a.b.example.com", &names), None,);
    }

    #[test]
    fn cert_name_reject_wildcard_not_left_most() {
        // Embedded wildcards (`foo.*.example.com`) are not RFC 6125-valid
        // and must be skipped, not mis-matched.
        let names = vec!["foo.*.example.com".to_owned()];
        assert_eq!(
            authority_matched_cert_name("foo.bar.example.com", &names),
            None,
        );
    }

    #[test]
    fn cert_name_match_case_insensitive() {
        // ASCII case folding only — `:authority` is ASCII per RFC 9113
        // §8.3.1 and the snapshot is pre-lowercased at handshake.
        let names = vec!["EXAMPLE.com".to_owned()];
        assert!(authority_matched_cert_name("Example.COM", &names).is_some());
    }

    #[test]
    fn cert_name_match_with_port() {
        // The port suffix on `:authority` must be stripped before the
        // SAN compare.
        let names = vec!["example.com".to_owned()];
        assert!(authority_matched_cert_name("example.com:8443", &names).is_some());
    }

    #[test]
    fn cert_name_match_absolute_form_trailing_dot() {
        // RFC 1034 §3.1: an absolute-form domain literal carries one
        // trailing dot (`example.com.`) and resolves to the same host as
        // the relative form. The SAN snapshot stores the relative form
        // (https.rs strips the trailing dot at handshake), so the matcher
        // must strip it on the authority side too — otherwise a client
        // emitting an absolute-form `:authority` gets a false 421.
        let names = vec!["example.com".to_owned()];
        assert!(authority_matched_cert_name("example.com.", &names).is_some());
        // And with both port and trailing dot.
        assert!(authority_matched_cert_name("example.com.:8443", &names).is_some());
        // The wildcard branch must also accept the absolute form.
        let wildcard = vec!["*.example.com".to_owned()];
        assert!(authority_matched_cert_name("foo.example.com.", &wildcard).is_some());
    }

    #[test]
    fn cert_name_match_idn_a_label() {
        // IDNA A-labels (xn--…) are ASCII and compare byte-for-byte once
        // the snapshot is lowercased.
        let names = vec!["xn--bcher-kva.example.com".to_owned()];
        assert!(authority_matched_cert_name("xn--bcher-kva.example.com", &names).is_some());
    }

    #[test]
    fn cert_name_reject_empty_names() {
        // No connection carries an empty snapshot (a handshake that matched
        // no certificate stores `None`). Refused all the same: an empty list
        // covers no name.
        assert_eq!(authority_matched_cert_name("example.com", &[]), None);
    }

    #[test]
    fn cert_name_match_multi_san_one_hit() {
        let names = vec!["foo.com".to_owned(), "*.example.org".to_owned()];
        assert_eq!(
            authority_matched_cert_name("bar.example.org", &names),
            Some("*.example.org"),
        );
    }

    #[test]
    fn cert_name_reject_substring_attack() {
        // `*.example.com` must not match `example.commons` — the suffix
        // after the first label is `commons`, not `example.com`.
        let names = vec!["*.example.com".to_owned()];
        assert_eq!(authority_matched_cert_name("example.commons", &names), None,);
    }

    #[test]
    fn cert_name_ipv6_bracketed_literal_with_port() {
        // The `:` characters inside the brackets must not be mistaken for
        // a port separator: only the trailing `:8443` is stripped, and
        // `[::1]` compares equal to `[::1]`.
        let names = vec!["[::1]".to_owned()];
        assert!(authority_matched_cert_name("[::1]:8443", &names).is_some());
    }
}

/// Backend-selection order: `Router::plan_connect` must resolve a tie the same way
/// on every process, for the identical set of backend connections and the
/// identical request (issue #1338).
///
/// **Why these assert a SPECIFIC token rather than "the same one twice".**
/// `RandomState` is seeded per `HashMap`, not per iteration: two walks of one
/// live `HashMap` agree, so a test that runs the selection twice inside one
/// process and compares passes against a `HashMap` by construction. What does
/// NOT agree is two SEPARATELY CONSTRUCTED maps — `RandomState::default()`
/// bumps a thread-local key on every instantiation — so each round below
/// builds a fresh [`Router`], and therefore a fresh hasher, and asserts the
/// token the total order on `Token` picks.
///
/// That makes the red statistical rather than structural, and the bound is
/// stated so it can be checked rather than trusted: with `n` staged backends
/// and `r` rounds a `HashMap` survives with probability about `n.pow(-r)`,
/// which is `4^-24` here — about one run in 2.8e14. A `BTreeMap` survives
/// with probability 1. Measured on the pre-image, with the three production
/// lines reverted and these guards untouched: three consecutive runs failed
/// all three at round 0 or round 1. The least-loaded guard was handed
/// `Token(23)` and `Token(13)` where the total order gives `Token(7)`, and
/// the last-wins fallback `Token(7)` where it gives `Token(41)`.
///
/// **To SEE THESE RED:** in this module, put `Router::backends` back to
/// `HashMap<Token, Connection<SessionTcpStream>>`, `Router::new`'s initialiser
/// back to `HashMap::new()` and the import back to `collections::HashMap`
/// (the `BackendConnections` type then has no user left; delete it).
/// Reverting the file wholesale deletes these tests instead of reddening them.
#[cfg(test)]
mod backend_selection_order_tests {
    use std::{
        cell::{Cell, RefCell},
        collections::HashMap,
        net::SocketAddr,
        num::NonZeroU64,
        rc::Rc,
        time::Duration,
    };

    use crate::Token;
    use rusty_ulid::Ulid;
    use sozu_command::{
        config::{DEFAULT_MAX_CONNECTION_ATTEMPTS, ListenerBuilder},
        proto::command::{
            Cluster, ListenerType, PathRule, RequestHttpFrontend, RulePosition, SocketAddress,
            WeightedCluster,
        },
        ready::Ready,
        state::ClusterId,
    };

    use crate::{
        BackendConnectionError, L7Proxy, ListenerHandler, Protocol, ProxySession,
        RetrieveClusterError, SessionMetrics, SessionResult,
        backends::{Backend, max_connections_tests::cluster_count},
        http::{HttpListener, HttpProxy},
        metrics::names,
        over_mio::Router,
        pool::Pool,
        protocol::{
            SessionState,
            http::parser::Method,
            mux::{
                BackendId, BackendRegistry, BackendStatus, Connection, Context, MuxSetup, Position,
                StreamState, Tie,
                buffer_source::PoolBufferSource,
                h2::{self, H2ConnectionConfig},
                h2_flood_detector::H2FloodConfig,
                own_connection,
                router::{
                    BackendConnections, ConnectPlan, ConnectStep, IpGateVerdict, RoutingView,
                },
                shared::{EndStreamAction, end_stream_decision},
            },
        },
        server::ListenSession,
        socket::SessionTcpStream,
        timer::TimeoutContainer,
        transport::MemoryTransport,
    };

    /// A whole session whose client is held in memory, and whose backends are sockets.
    type MemoryMux = crate::protocol::mux::Mux<MemoryTransport, HttpListener, SessionTcpStream>;

    /// Unwrap a step these fixtures can only produce one way.
    ///
    /// Every `Context` here is built with `session_address: None`, so the
    /// per-(cluster, source-IP) gate is skipped and `Router::plan_connect`
    /// must decide outright. A `CheckIpLimit` would mean the gate fired
    /// without a source IP, which is its own bug.
    fn decided(step: ConnectStep) -> ConnectPlan {
        match step {
            ConnectStep::Decided(plan) => plan,
            ConnectStep::CheckIpLimit(_) => panic!(
                "a stream with no session address must not reach the \
                 per-(cluster, source-IP) gate"
            ),
        }
    }

    /// The one backend of a cluster, which every connection that is staged for a session
    /// leads to ([`staged_backend`]), and the registry of that session.
    struct OneBackend {
        backend: Rc<RefCell<Backend>>,
        registry: BackendRegistry,
    }

    impl Default for OneBackend {
        fn default() -> Self {
            let address = "127.0.0.1:2".parse().expect("backend address must parse");
            let backend = Backend::new("test-backend", address, None, None, None);
            OneBackend {
                backend: Rc::new(RefCell::new(backend)),
                registry: BackendRegistry::default(),
            }
        }
    }

    /// What a request gets from the connections that its session holds: the plan, then,
    /// once the backend is selected, the first step of `Mux::connect_to_backend`.
    fn planned(
        router: &mut Router,
        stream_id: crate::protocol::mux::GlobalStreamId,
        context: &mut Context<HttpListener>,
        view: &RoutingView<'_>,
        known: &OneBackend,
    ) -> Result<ConnectPlan, BackendConnectionError> {
        let plan = router.plan_connect(stream_id, context, view).map(decided)?;
        on_an_open_connection(router, stream_id, context, known, plan)
    }

    /// [`planned`], once the router has decided.
    fn on_an_open_connection(
        router: &mut Router,
        stream_id: crate::protocol::mux::GlobalStreamId,
        context: &mut Context<HttpListener>,
        known: &OneBackend,
        plan: ConnectPlan,
    ) -> Result<ConnectPlan, BackendConnectionError> {
        let ConnectPlan::Dial { h2, .. } = &plan else {
            return Ok(plan);
        };
        let Some(token) = own_connection(router, &known.registry, *h2, &known.backend) else {
            return Ok(plan);
        };
        router.attach(stream_id, context, token)?;
        Ok(ConnectPlan::Attached)
    }

    /// Staged deliberately out of order and non-contiguous, so a green run
    /// cannot be an artefact of insertion order or of a dense key space.
    const STAGED_TOKENS: [usize; 4] = [23, 7, 41, 13];
    const LOWEST_TOKEN: usize = 7;
    const HIGHEST_TOKEN: usize = 41;
    /// See the module-level note for the `n.pow(-r)` bound this feeds.
    const ROUNDS: usize = 24;

    const H2_CLUSTER: &str = "cluster-1338-h2";
    const H1_CLUSTER: &str = "cluster-1338-h1";
    const H2_AUTHORITY: &str = "h2.backend-order.example.com";
    const H1_AUTHORITY: &str = "h1.backend-order.example.com";

    /// Which arm of `Router::open_connection` the staged backends land in.
    enum Staged {
        /// `Position::Client(_, _, BackendStatus::Connected)` on an H2
        /// connection — the least-loaded arm, strict `<`, first-at-minimum.
        ConnectedH2,
        /// `BackendStatus::Connecting` on an H2 connection — the fallback
        /// arm, assigned with no `break` and no "already chosen" guard.
        ConnectingH2,
        /// `BackendStatus::KeepAlive` on an H1 connection — assigned with a
        /// `break`, so first-seen.
        KeepAliveH1,
    }

    impl Staged {
        fn cluster(&self) -> &'static str {
            match self {
                Staged::ConnectedH2 | Staged::ConnectingH2 => H2_CLUSTER,
                Staged::KeepAliveH1 => H1_CLUSTER,
            }
        }

        fn authority(&self) -> &'static str {
            match self {
                Staged::ConnectedH2 | Staged::ConnectingH2 => H2_AUTHORITY,
                Staged::KeepAliveH1 => H1_AUTHORITY,
            }
        }
    }

    /// The proxy, listener, clusters, frontends and buffer pool
    /// `Router::plan_connect` needs. Built once and shared by every round:
    /// the order under test belongs to `Router::backends`, which each round
    /// rebuilds from scratch.
    struct RoutingFixture {
        proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>>,
        /// The map `proxy` was built over, which a `Mux` receives at
        /// construction.
        backends: Rc<RefCell<crate::backends::BackendMap>>,
        listener: Rc<RefCell<HttpListener>>,
        pool: Rc<RefCell<Pool>>,
    }

    fn routing_fixture() -> RoutingFixture {
        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts =
            crate::testing::prebuild_server(32, 65_536, false).expect("test server must build");
        let pool = parts.pool.clone();
        let backends = Rc::clone(&parts.backends);
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let listener_token = Token(0);
        proxy
            .add_listener(config, listener_token)
            .expect("test listener must register");
        for (cluster_id, authority, http2) in [
            (H2_CLUSTER, H2_AUTHORITY, Some(true)),
            (H1_CLUSTER, H1_AUTHORITY, None),
        ] {
            proxy
                .add_cluster(Cluster {
                    cluster_id: cluster_id.to_owned(),
                    http2,
                    ..Default::default()
                })
                .expect("the test cluster must register");
            proxy
                .add_http_frontend(RequestHttpFrontend {
                    cluster_id: Some(cluster_id.to_owned()),
                    address,
                    hostname: authority.to_owned(),
                    path: PathRule::prefix("/".to_owned()),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .expect("the test frontend must register");
        }
        let listener = proxy
            .get_listener(&listener_token)
            .expect("the registered listener must be reachable");
        RoutingFixture {
            proxy: Rc::new(RefCell::new(proxy)),
            backends,
            listener,
            pool,
        }
    }

    /// One backend connection in the requested arm, plus the accepted peer the
    /// caller must keep alive for the length of the round.
    fn staged_backend(
        pool: &Rc<RefCell<Pool>>,
        staged: &Staged,
        known: &mut OneBackend,
    ) -> (Connection<SessionTcpStream>, std::net::TcpStream) {
        let (socket, peer) = super::super::test_support::connected_socket();
        // Through the embedder's table, exactly as a real dial does: the
        // handle stops here and the connection carries the opaque id.
        let backend = known.registry.id_for(&known.backend);
        let backend_address = backend.address;
        let session_ulid = Ulid::generate();
        let socket = SessionTcpStream::new(socket, session_ulid, Some(backend_address));
        let mut connection = match staged {
            Staged::ConnectedH2 | Staged::ConnectingH2 => Connection::new_h2_client(
                session_ulid,
                socket,
                staged.cluster().into(),
                backend,
                &mut PoolBufferSource::new(Rc::downgrade(pool)),
                Duration::from_secs(30),
                H2FloodConfig::default(),
                H2ConnectionConfig::default(),
                Duration::from_secs(30),
                None,
            )
            .expect("the test pool must hand out a buffer for the H2 backend"),
            Staged::KeepAliveH1 => Connection::new_h1_client(
                session_ulid,
                socket,
                staged.cluster().into(),
                backend,
                Duration::from_secs(30),
            ),
        };
        // `new_h*_client` opens in `Connecting`; the other two arms are
        // reached by moving the status the way a completed dial does.
        if let Position::Client(_, _, status) = connection.position_mut() {
            match staged {
                Staged::ConnectedH2 => *status = BackendStatus::Connected,
                Staged::ConnectingH2 => {}
                Staged::KeepAliveH1 => *status = BackendStatus::KeepAlive,
            }
        }
        (connection, peer)
    }

    /// A session that gives one of its connections away keeps the others, in the order
    /// of their tokens.
    ///
    /// TO SEE THIS RED: in `BackendConnections::remove`, leave `first` empty.
    #[test]
    fn the_connections_of_a_session_stay_in_order_when_one_leaves() {
        let fixture = routing_fixture();
        let mut known = OneBackend::default();
        let mut connections = BackendConnections::new();
        let mut peers = Vec::new();
        for token in [9, 7, 8, 6] {
            let staged = staged_backend(&fixture.pool, &Staged::KeepAliveH1, &mut known);
            assert!(connections.insert(Token(token), staged.0).is_none());
            peers.push(staged.1);
        }
        let mut left = vec![6, 7, 8, 9];
        for leaves in [6, 8, 7, 9] {
            assert!(connections.remove(&Token(leaves)).is_some(), "{leaves}");
            assert!(connections.remove(&Token(leaves)).is_none(), "{leaves}");
            left.retain(|token| *token != leaves);
            let tokens: Vec<usize> = connections.keys().map(|token| token.0).collect();
            assert_eq!(tokens, left, "without {leaves}");
            assert_eq!(connections.is_empty(), left.is_empty());
        }
    }

    /// Stage [`STAGED_TOKENS`] into a FRESH [`Router`] — a fresh `RandomState`
    /// in the pre-image — drive one `Router::plan_connect`, and report the token it
    /// attached the stream to.
    fn selected_backend_token(fixture: &RoutingFixture, staged: &Staged) -> Token {
        let pool = &fixture.pool;
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(pool),
            fixture.listener.clone(),
            // No session address: the per-(cluster, source-IP) gate is
            // skipped, so this never reaches the proxy's session manager.
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        {
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(staged.authority().to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
        }

        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut known = OneBackend::default();
        let mut peers = Vec::with_capacity(STAGED_TOKENS.len());
        for token in STAGED_TOKENS {
            let (connection, peer) = staged_backend(pool, staged, &mut known);
            peers.push(peer);
            router.backends.insert(Token(token), connection);
        }

        // Every staged backend is reusable, so the plan must be `Attached`. A
        // `Dial` here would mean that `Router::open_connection` missed, which is
        // the failure this harness exists to catch.
        let proxy_ref = fixture.proxy.borrow();
        let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
        let plan = planned(&mut router, stream_id, &mut context, &view, &known)
            .expect("the router must reuse one of the staged backends");
        assert!(
            matches!(plan, ConnectPlan::Attached),
            "the staged backends are all reusable, so no dial may be requested: got {plan:?}"
        );

        match context.streams[stream_id].state {
            StreamState::Linked(token) => token,
            other => panic!("connect must link the stream to a backend, got {other:?}"),
        }
    }

    /// Drive one `Router::plan_connect` against a single staged connection of
    /// the `staged` arm, whose backend is retired when `retired` is set, and
    /// return the plan. `prepare` is applied to the connection before the router sees it.
    fn plan_against_one_prepared(
        fixture: &RoutingFixture,
        staged: &Staged,
        retired: bool,
        prepare: impl FnOnce(&mut Connection<SessionTcpStream>),
    ) -> (ConnectPlan, StreamState) {
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&fixture.pool),
            fixture.listener.clone(),
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        {
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(staged.authority().to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
        }
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut known = OneBackend::default();
        let (mut connection, _peer) = staged_backend(&fixture.pool, staged, &mut known);
        prepare(&mut connection);
        if retired {
            // What `BackendList::remove_backend` and `BackendMap::remove_cluster`
            // do to the handle the session's registry still holds.
            known.backend.borrow_mut().set_closing();
        }
        router.backends.insert(Token(LOWEST_TOKEN), connection);
        let is_retired = |backend: &BackendId| known.registry.is_retired(backend);
        let proxy_ref = fixture.proxy.borrow();
        let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind())
            .with_backend_retired(&is_retired);
        let plan = planned(&mut router, stream_id, &mut context, &view, &known)
            .expect("routing must resolve the staged cluster");
        (plan, context.streams[stream_id].state)
    }

    /// What ties `connection` to the session that holds it.
    fn tie(connection: &mut Connection<SessionTcpStream>) -> &mut Tie {
        match connection.position_mut() {
            Position::Client(_, backend, _) => &mut backend.tie,
            Position::Server => unreachable!("a staged backend is a client connection"),
        }
    }

    /// A connection whose backend has left the configuration takes no request, in each of
    /// the three reusable arms of `Router::open_connection`: H2 `Connected`, H2
    /// `Connecting` and H1 `KeepAlive`. Nor does one that is tied to its client, whom that
    /// backend alone knows. The same connection with a live
    /// backend is reused, so a `Dial` here is the skip and not a scan that
    /// would have missed anyway.
    ///
    /// TO SEE THIS RED: drop `!registry.is_retired(held)` in `own_connection`
    /// (`crates/proto/src/protocol/mux/mod.rs`). Or, for the one that is tied to its
    /// client, `!view.is_retired(backend)` in `Router::decide_after_gate`.
    #[test]
    fn a_retired_backend_connection_is_never_reused() {
        let fixture = routing_fixture();
        let arms = [
            (Staged::ConnectedH2, "H2 Connected"),
            (Staged::ConnectingH2, "H2 Connecting"),
            (Staged::KeepAliveH1, "H1 KeepAlive"),
        ];
        let arms = arms.iter();
        for ((staged, arm), its_tie) in arms.flat_map(|it| [(it, Tie::None), (it, Tie::Client)]) {
            let prepare = |connection: &mut Connection<_>| *tie(connection) = its_tie;
            let (plan, state) = plan_against_one_prepared(&fixture, staged, false, prepare);
            assert!(
                matches!(plan, ConnectPlan::Attached),
                "premise, {arm}, {its_tie:?}: a connection to a live backend is reused, got {plan:?}"
            );
            assert_eq!(state, StreamState::Linked(Token(LOWEST_TOKEN)));

            let (plan, state) = plan_against_one_prepared(&fixture, staged, true, prepare);
            assert!(
                matches!(&plan, ConnectPlan::Dial { cluster_id, .. } if &**cluster_id == staged.cluster()),
                "{arm}, {its_tie:?}: a connection to a retired backend must not be reused, got {plan:?}"
            );
            assert_eq!(
                state,
                StreamState::Link,
                "{arm}, {its_tie:?}: the stream must not be linked to the retired connection"
            );
        }
    }

    /// Only the connection where a backend knows the client gets his request before any
    /// selection. One whose backend left a request without an answer is as any other that
    /// the session holds: the request goes there when its backend is selected.
    ///
    /// TO SEE THIS RED: in `Router::decide_after_gate`, take `Tie::Unheard` for
    /// `Tie::Client`. All the requests of a client go to the backend that left him without
    /// an answer.
    #[test]
    fn only_a_connection_that_knows_the_client_comes_before_the_selection() {
        let fixture = routing_fixture();
        for staged in [Staged::ConnectedH2, Staged::KeepAliveH1] {
            for (its_tie, comes_first) in [
                (Tie::None, false),
                (Tie::Unheard, false),
                (Tie::Client, true),
            ] {
                let mut context = Context::new(
                    Ulid::generate(),
                    Rc::downgrade(&fixture.pool),
                    fixture.listener.clone(),
                    None,
                    "127.0.0.1:80".parse().expect("an address"),
                );
                let stream_id = linkable_stream(&mut context, &staged);
                let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
                let mut known = OneBackend::default();
                let (mut connection, _peer) = staged_backend(&fixture.pool, &staged, &mut known);
                *tie(&mut connection) = its_tie;
                router.backends.insert(Token(LOWEST_TOKEN), connection);
                let proxy = fixture.proxy.borrow();
                let view = RoutingView::new(proxy.clusters(), proxy.kind());

                let step = router.plan_connect(stream_id, &mut context, &view);
                let plan = step.map(decided).expect("the cluster is known");
                assert_eq!(
                    matches!(plan, ConnectPlan::Attached),
                    comes_first,
                    "{its_tie:?}: {plan:?}"
                );
                let plan =
                    on_an_open_connection(&mut router, stream_id, &mut context, &known, plan);
                assert!(
                    matches!(plan, Ok(ConnectPlan::Attached)),
                    "{its_tie:?}: its backend is selected, {plan:?}"
                );
                let state = context.streams[stream_id].state;
                assert_eq!(state, StreamState::Linked(Token(LOWEST_TOKEN)));
            }
        }
    }

    /// RFC 9112 §9.2: `Router::open_connection` passes over an idle H1 connection
    /// that has an input edge recorded. Whatever the edge announces reached
    /// the socket before the request that is being placed, so it cannot be
    /// that request's response; attached, the request would read it as one.
    /// The dead-backend sweep of `Mux::ready_inner` examines the edge later
    /// in the same pass; until then the request is dialled a connection of
    /// its own.
    ///
    /// The same connection with no edge recorded is reused, so the `Dial` is
    /// the skip and not a scan that would have missed anyway. An H2
    /// connection is unaffected: it reads what an idle peer sends (SETTINGS,
    /// PING), and a recorded READABLE says nothing against it.
    ///
    /// TO SEE THIS RED: drop `&& !connection.has_unexamined_input()` from the
    /// H1 `KeepAlive` arm of `Router::open_connection`. The stream is then
    /// `Attached` to the connection whose input nobody examined.
    #[test]
    fn a_pooled_connection_with_unexamined_input_is_never_reused() {
        let fixture = routing_fixture();
        let record_readable = |connection: &mut Connection<SessionTcpStream>| {
            connection
                .readiness_mut()
                .event
                .insert(sozu_command::ready::Ready::READABLE);
        };

        let (plan, state) =
            plan_against_one_prepared(&fixture, &Staged::KeepAliveH1, false, |_| {});
        assert!(
            matches!(plan, ConnectPlan::Attached),
            "premise: an idle H1 connection with no edge recorded is reused, got {plan:?}"
        );
        assert_eq!(state, StreamState::Linked(Token(LOWEST_TOKEN)));

        let (plan, state) =
            plan_against_one_prepared(&fixture, &Staged::KeepAliveH1, false, record_readable);
        assert!(
            matches!(&plan, ConnectPlan::Dial { cluster_id, .. } if &**cluster_id == H1_CLUSTER),
            "an idle H1 connection with unexamined input must not be reused, got {plan:?}"
        );
        assert_eq!(
            state,
            StreamState::Link,
            "the stream must not be linked to the connection with unexamined input"
        );

        let (plan, state) =
            plan_against_one_prepared(&fixture, &Staged::ConnectedH2, false, record_readable);
        assert!(
            matches!(plan, ConnectPlan::Attached),
            "an H2 connection with READABLE recorded is still reused, got {plan:?}"
        );
        assert_eq!(state, StreamState::Linked(Token(LOWEST_TOKEN)));
    }

    /// An HTTP/2 backend that closed its side takes no new request. Its
    /// connection may stay for a while to deliver what it had sent
    /// (`Connection::has_buffer_pressure`), and nothing is written to it any more.
    ///
    /// TO SEE THIS RED: drop `|| connection.peer_closed()` from
    /// `Router::open_connection`.
    #[test]
    fn a_connection_whose_h2_backend_closed_is_never_reused() {
        let fixture = routing_fixture();
        let (plan, state) =
            plan_against_one_prepared(&fixture, &Staged::ConnectedH2, false, |connection| {
                connection
                    .readiness_mut()
                    .event
                    .insert(sozu_command::ready::Ready::HUP);
            });
        assert!(
            matches!(&plan, ConnectPlan::Dial { cluster_id, .. }
                if &**cluster_id == Staged::ConnectedH2.cluster()),
            "a request needs a backend that still reads, got {plan:?}"
        );
        assert_eq!(state, StreamState::Link);
    }

    /// `Mux::ready_inner` closes a retired connection only once it is idle:
    /// an H1 keep-alive, or a connected H2 connection with no stream. A dial
    /// still in progress is left to its own connect path.
    #[test]
    fn idle_pooled_backend_names_only_streamless_pooled_connections() {
        let fixture = routing_fixture();
        for (staged, arm, idle) in [
            (Staged::ConnectedH2, "H2 Connected", true),
            (Staged::ConnectingH2, "H2 Connecting", false),
            (Staged::KeepAliveH1, "H1 KeepAlive", true),
        ] {
            let mut known = OneBackend::default();
            let (connection, _peer) = staged_backend(&fixture.pool, &staged, &mut known);
            assert_eq!(
                connection.idle_pooled_backend().is_some(),
                idle,
                "{arm}: idle_pooled_backend must answer {idle}"
            );
        }
    }

    /// A new stream whose `Context` is shaped for `staged`'s cluster, in the
    /// `Link` state the router decides on.
    fn linkable_stream(
        context: &mut Context<HttpListener>,
        staged: &Staged,
    ) -> crate::protocol::mux::GlobalStreamId {
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        let stream = &mut context.streams[stream_id];
        stream.state = StreamState::Link;
        stream.context.authority = Some(staged.authority().to_owned());
        stream.context.path = Some("/".to_owned());
        stream.context.method = Some(Method::Get);
        stream_id
    }

    /// A frontend whose requests several clusters share, on the listener of
    /// `fixture`: H2 twice as often as H1, and never `off`.
    fn share_requests(fixture: &RoutingFixture, required_auth: bool) {
        let front = RequestHttpFrontend {
            address: SocketAddress::from(*fixture.listener.borrow().get_addr()),
            hostname: SHARED_AUTHORITY.to_owned(),
            path: PathRule::prefix("/".to_owned()),
            position: RulePosition::Tree.into(),
            required_auth: required_auth.then_some(true),
            weighted_clusters: vec![
                WeightedCluster::new(H2_CLUSTER, 2),
                WeightedCluster::new("off", 0),
                WeightedCluster::new(H1_CLUSTER, 1),
            ],
            ..Default::default()
        };
        fixture
            .listener
            .borrow_mut()
            .add_http_front(front.to_frontend().expect("the frontend converts"))
            .expect("the frontend registers");
    }

    const SHARED_AUTHORITY: &str = "shared.example.com";

    /// Each request draws once, under the sum of the weights, and is then a
    /// request of the cluster it drew, which asks for credentials or redirects
    /// to HTTPS as it does for its own frontends (sozu-proxy/sozu#2009).
    ///
    /// TO SEE THIS RED: in `Router::route_from_request`, draw after the lookup of
    /// the cluster's policies: no realm is named.
    #[test]
    fn a_request_is_of_the_cluster_that_it_draws() {
        let cluster = |cluster_id: &str, https_redirect| {
            let cluster = Cluster {
                cluster_id: cluster_id.to_owned(),
                www_authenticate: Some(format!("realm of {cluster_id}")),
                https_redirect,
                ..Default::default()
            };
            (ClusterId::from(cluster_id), cluster)
        };
        let clusters = HashMap::from([cluster(H2_CLUSTER, false), cluster(H1_CLUSTER, true)]);
        for required_auth in [false, true] {
            let fixture = routing_fixture();
            share_requests(&fixture, required_auth);
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            for number in 0..3 {
                let draws = Cell::new(0);
                let draw = |total: NonZeroU64| {
                    assert_eq!(total.get(), 3, "the sum of the weights");
                    draws.set(draws.get() + 1);
                    number
                };
                let view = RoutingView::new(&clusters, ListenerType::Http).with_draw(&draw);
                let mut context = Context::new(
                    Ulid::generate(),
                    Rc::downgrade(&fixture.pool),
                    fixture.listener.clone(),
                    None,
                    "127.0.0.1:80".parse().expect("a public address"),
                );
                let stream_id = linkable_stream(&mut context, &Staged::KeepAliveH1);
                let stream = &mut context.streams[stream_id];
                stream.context.authority = Some(SHARED_AUTHORITY.to_owned());
                let result = router.route_from_request(
                    &mut stream.context,
                    &mut stream.front,
                    &context.listener,
                    &view,
                );

                assert_eq!(draws.get(), 1, "one draw per request");
                let location = stream.context.redirect_location.as_deref();
                match (number, required_auth) {
                    (0 | 1, false) => {
                        assert!(matches!(result.as_deref(), Ok(H2_CLUSTER)), "{result:?}");
                        assert_eq!(location, None);
                    }
                    (2, false) => {
                        assert!(matches!(result.as_deref(), Ok(H1_CLUSTER)), "{result:?}");
                        assert_eq!(location, Some("https://shared.example.com/"));
                    }
                    // The request carries no credentials.
                    _ => {
                        assert!(
                            matches!(result, Err(crate::RetrieveClusterError::UnauthorizedRoute)),
                            "{result:?}"
                        );
                        let drawn = if number < 2 { H2_CLUSTER } else { H1_CLUSTER };
                        assert_eq!(
                            stream.context.www_authenticate,
                            Some(format!("realm of {drawn}"))
                        );
                    }
                }
            }
        }
    }

    /// A retry stays on the cluster that the request drew: it neither draws
    /// again nor moves to another cluster, which would add to the share of that
    /// one the failures of the first (sozu-proxy/sozu#2009).
    ///
    /// TO SEE THIS RED: in `Router::plan_connect`, route a retried request again.
    #[test]
    fn a_retry_stays_on_the_drawn_cluster() {
        let fixture = routing_fixture();
        share_requests(&fixture, false);
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&fixture.pool),
            fixture.listener.clone(),
            None,
            "127.0.0.1:80".parse().expect("a public address"),
        );
        let stream_id = linkable_stream(&mut context, &Staged::KeepAliveH1);
        context.streams[stream_id].context.authority = Some(SHARED_AUTHORITY.to_owned());
        let draws = Cell::new(0);
        // H1_CLUSTER first, then H2_CLUSTER if anything asked again.
        let draw = |_| {
            draws.set(draws.get() + 1);
            if draws.get() == 1 { 2 } else { 0 }
        };
        let proxy_ref = fixture.proxy.borrow();
        let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind()).with_draw(&draw);
        for attempt in 1..=3 {
            let plan = router
                .plan_connect(stream_id, &mut context, &view)
                .map(decided);
            assert!(
                matches!(
                    &plan,
                    Ok(ConnectPlan::Dial { cluster_id, .. }) if &**cluster_id == H1_CLUSTER
                ),
                "attempt {attempt}: {plan:?}"
            );
            assert_eq!(context.streams[stream_id].attempts, attempt);
        }
        assert_eq!(draws.get(), 1);
    }

    /// Among the open HTTP/2 connections to its cluster, a request takes the one with
    /// the fewest requests, whatever the order in which they were opened.
    ///
    /// TO SEE THIS RED: in `Router::open_connection`, drop `streams < fewest_streams`: the
    /// last connection takes every request. Or turn it round: the busiest one does.
    #[test]
    fn a_request_takes_the_least_loaded_h2_connection() {
        let staged = Staged::ConnectedH2;
        let fixture = routing_fixture();
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&fixture.pool),
            fixture.listener.clone(),
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut known = OneBackend::default();
        let mut peers = Vec::new();
        for (token, requests) in [(7, 3), (13, 2), (23, 0), (41, 1)] {
            let (mut connection, peer) = staged_backend(&fixture.pool, &staged, &mut known);
            for _ in 0..requests {
                let stream_id = linkable_stream(&mut context, &staged);
                assert!(connection.start_stream(stream_id, &mut context));
                context.link_stream(stream_id, Token(token));
            }
            peers.push(peer);
            router.backends.insert(Token(token), connection);
        }

        let proxy_ref = fixture.proxy.borrow();
        let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
        let taken = [(); 7].map(|()| {
            let stream_id = linkable_stream(&mut context, &staged);
            let plan = planned(&mut router, stream_id, &mut context, &view, &known);
            let plan = plan.expect("every connection has room");
            assert!(matches!(plan, ConnectPlan::Attached), "got {plan:?}");
            match context.streams[stream_id].state {
                StreamState::Linked(token) => token.0,
                state => panic!("an attached request is linked, not {state:?}"),
            }
        });
        // 3, 2, 0 and 1 requests at first. The lowest token comes first among equals.
        assert_eq!(taken, [23, 23, 41, 13, 23, 41, 7]);
    }

    /// A pooled H2 backend connection that already carries as many streams as
    /// the peer is assumed to allow is not reused, whether the connection is
    /// `Connected` or still `Connecting`.
    ///
    /// Without that check, every further stream of the cluster goes on the
    /// connection until `ConnectionH2::start_stream` refuses it, which the
    /// router turns into `MaxSessionsMemory` and the caller into a 503. The
    /// limit of a connection still `Connecting` is the default, because the
    /// backend's SETTINGS have not arrived (`H2Settings::default()` in the
    /// `ConnectionH2` core constructor).
    ///
    /// The limit is lowered to one here so that a single attached stream fills
    /// the connection, which is the state 100 attached streams reach with the
    /// default.
    ///
    /// To SEE THIS RED: in `Router::open_connection`, ask for `is_established` beside
    /// `streams >= limit`. The `H2 Connecting` round then fails with "a connection
    /// at its stream limit must not be reused, a second connection must be
    /// dialed, got Err(MaxSessionsMemory)".
    #[test]
    fn a_full_pooled_h2_connection_is_not_reused_connected_or_connecting() {
        let fixture = routing_fixture();
        for (staged, arm) in [
            (Staged::ConnectedH2, "H2 Connected"),
            (Staged::ConnectingH2, "H2 Connecting"),
        ] {
            let mut context = Context::new(
                Ulid::generate(),
                Rc::downgrade(&fixture.pool),
                fixture.listener.clone(),
                None,
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
            );
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            let mut known = OneBackend::default();
            let (mut connection, _peer) = staged_backend(&fixture.pool, &staged, &mut known);
            let Connection::H2(h2c) = &mut connection else {
                unreachable!("an H2 arm stages an H2 connection")
            };
            h2c.core.peer_settings.settings_max_concurrent_streams = 1;
            router.backends.insert(Token(LOWEST_TOKEN), connection);

            let proxy_ref = fixture.proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());

            // Premise: with room left, the connection is reused.
            let first = linkable_stream(&mut context, &staged);
            let plan = planned(&mut router, first, &mut context, &view, &known)
                .expect("routing must resolve the staged cluster");
            assert!(
                matches!(plan, ConnectPlan::Attached),
                "premise, {arm}: a connection below its stream limit is reused, got {plan:?}"
            );
            assert_eq!(
                context.streams[first].state,
                StreamState::Linked(Token(LOWEST_TOKEN))
            );

            // The connection now holds one stream, the limit it is assumed to
            // allow: the next stream needs another connection.
            let second = linkable_stream(&mut context, &staged);
            let plan = planned(&mut router, second, &mut context, &view, &known);
            assert!(
                matches!(
                    &plan,
                    Ok(ConnectPlan::Dial { cluster_id, .. }) if &**cluster_id == staged.cluster()
                ),
                "{arm}: a connection at its stream limit must not be reused, a second \
                 connection must be dialed, got {plan:?}"
            );
        }
    }

    /// An admitted stream must have been **counted** before the decision
    /// resumes — the ordering the gate-as-a-step split has to preserve.
    ///
    /// `SessionManager::track_cluster_ip` mutates
    /// `connections_per_cluster_ip`, which is keyed on `(cluster, ip)`
    /// **across every session on the worker** and read again by
    /// `crates/proto/src/tcp.rs`'s own gate. So an `IpGateVerdict::Admitted` is an
    /// assertion that the slot has already been taken. Resume as `Admitted`
    /// without having tracked and the stream goes through uncounted, and the
    /// next session from the same IP finds a slot that should be gone.
    ///
    /// The test drives the real production sequence — `Router::plan_connect`
    /// → `super::consult_ip_gate` → `Router::plan_connect_resume` — for two
    /// DIFFERENT frontend tokens from the SAME source IP, against a limit of
    /// one. Two tokens, not one: the gate is deliberately idempotent within a
    /// token (an H2 session multiplexing many streams to one cluster holds a
    /// single slot), so a second stream on the same token could never trip
    /// the limit and would prove nothing.
    ///
    /// To SEE THIS RED: delete the `track_cluster_ip` call from
    /// `super::consult_ip_gate`, leaving it to return
    /// `IpGateVerdict::Admitted` without counting. The second token is then
    /// admitted too and the `AtLimit` assertion below fires.
    #[test]
    fn an_admitted_stream_is_counted_before_the_decision_resumes() {
        let fixture = routing_fixture();
        let sessions = fixture.proxy.borrow().sessions();
        let source: SocketAddr = "203.0.113.7:51000"
            .parse()
            .expect("test source address must parse");

        // One connection per (cluster, ip).
        let mut clusters = HashMap::new();
        clusters.insert(
            H2_CLUSTER.into(),
            Cluster {
                cluster_id: H2_CLUSTER.to_owned(),
                max_connections_per_ip: Some(1),
                ..Default::default()
            },
        );
        let view = RoutingView::new(&clusters, ListenerType::Http);

        // Drive one stream all the way through the three-step sequence and
        // report what the gate said and what the decision became.
        let run = |token: Token| {
            let mut context = Context::new(
                Ulid::generate(),
                Rc::downgrade(&fixture.pool),
                fixture.listener.clone(),
                Some(source),
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
            );
            let stream_id = context
                .create_stream(Ulid::generate(), 65_535)
                .expect("the test pool must hand out a stream");
            {
                let stream = &mut context.streams[stream_id];
                stream.state = StreamState::Link;
                stream.context.authority = Some(H2_AUTHORITY.to_owned());
                stream.context.path = Some("/".to_owned());
                stream.context.method = Some(Method::Get);
            }
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            let step = router
                .plan_connect(stream_id, &mut context, &view)
                .expect("routing must resolve the staged cluster");
            let ConnectStep::CheckIpLimit(resume) = step else {
                panic!("a stream WITH a session address must reach the per-IP gate")
            };
            let verdict = super::super::consult_ip_gate(
                &sessions,
                token,
                context
                    .http_context(stream_id)
                    .cluster_id
                    .as_ref()
                    .expect("plan_connect stamps the routed cluster"),
                &resume,
            );
            let admitted = matches!(verdict, IpGateVerdict::Admitted);
            let outcome =
                router.plan_connect_resume(stream_id, &mut context, &view, resume, verdict);
            let retry_after = context.streams[stream_id].context.retry_after_seconds;
            (admitted, outcome, retry_after)
        };

        let (admitted, outcome, _) = run(Token(1));
        assert!(
            admitted,
            "premise: the first token must be under the limit, or the second proves nothing"
        );
        assert!(
            matches!(outcome, Ok(ConnectPlan::Dial { .. })),
            "an admitted stream must go on to request a dial, got {outcome:?}"
        );

        let (admitted, outcome, retry_after) = run(Token(2));
        assert!(
            !admitted,
            "a SECOND token from the same source IP must find the slot already counted — \
             an Admitted verdict here means the first stream resumed without being tracked"
        );
        assert!(
            matches!(
                outcome,
                Err(BackendConnectionError::TooManyConnectionsPerIp { .. })
            ),
            "the refused stream must surface TooManyConnectionsPerIp, got {outcome:?}"
        );
        assert_eq!(
            retry_after, None,
            "with no cluster or global override the resolved Retry-After is 0, which is \
             stashed as None so the 429 mapping elides the header rather than sending 0"
        );
    }

    /// A request that is only sent to HTTPS never asks for one of the connections that its
    /// cluster gives to an address: it opens none to a backend. A client that comes back
    /// over TLS finds them all, and one at its limit still gets the redirect, not a 429.
    ///
    /// TO SEE THIS RED: in `Router::plan_connect`, answer the redirect of the cluster
    /// behind the limit instead of before it.
    #[test]
    fn a_redirect_to_https_takes_no_connection_of_the_limit_per_address() {
        let fixture = routing_fixture();
        let sessions = fixture.proxy.borrow().sessions();
        let source: SocketAddr = "203.0.113.7:51000"
            .parse()
            .expect("test source address must parse");
        let cluster = |https_redirect| {
            HashMap::from([(
                H1_CLUSTER.into(),
                Cluster {
                    cluster_id: H1_CLUSTER.to_owned(),
                    https_redirect,
                    max_connections_per_ip: Some(1),
                    ..Default::default()
                },
            )])
        };
        let plan = |https_redirect| {
            let mut context = Context::new(
                Ulid::generate(),
                Rc::downgrade(&fixture.pool),
                fixture.listener.clone(),
                Some(source),
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
            );
            let stream_id = context
                .create_stream(Ulid::generate(), 65_535)
                .expect("the test pool must hand out a stream");
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(H1_AUTHORITY.to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
            Router::new(Duration::from_secs(10), Duration::from_secs(10)).plan_connect(
                stream_id,
                &mut context,
                &RoutingView::new(&cluster(https_redirect), ListenerType::Http),
            )
        };
        let gate = |token, step| match step {
            Ok(ConnectStep::CheckIpLimit(resume)) => {
                super::super::consult_ip_gate(&sessions, token, &H1_CLUSTER.into(), &resume)
            }
            step => panic!("a request to forward asks for a connection, got {step:?}"),
        };

        // The only connection of the address is free, then taken.
        for taken in [false, true] {
            for _ in 0..3 {
                let step = plan(true);
                assert!(
                    matches!(
                        step,
                        Err(BackendConnectionError::RetrieveClusterError(
                            RetrieveClusterError::HttpsRedirect
                        ))
                    ),
                    "taken: {taken}, {step:?}"
                );
            }
            let verdict = gate(Token(1 + usize::from(taken)), plan(false));
            assert_eq!(
                matches!(verdict, IpGateVerdict::Admitted),
                !taken,
                "taken: {taken}"
            );
        }
    }

    /// A source holding a whole subnet defeats the per-(cluster, source-IP)
    /// cap outright: it takes a fresh address for every connection, so the
    /// per-address counter never reaches 2. The per-(cluster,
    /// source-SUBNET) cap is the answer, and this pins that it fires on
    /// DISTINCT addresses drawn from one masked network
    /// (sozu-proxy/sozu#1270).
    ///
    /// Three tokens, three different `203.0.113.x` addresses — every one a
    /// distinct `/32`, all inside `203.0.113.0/24`. The per-IP cap is set
    /// to 10, comfortably above the 1 connection each address holds, so it
    /// cannot be what refuses the fourth: only the subnet counter can.
    /// That is the whole point of the two caps being independent.
    ///
    /// To SEE THIS RED: delete the `|| self.cluster_subnet_at_limit(...)`
    /// disjunct from `SessionManager::cluster_connection_at_limit` in
    /// `crates/proto/src/admission/sessions.rs`, leaving every other piece of the feature —
    /// config keys, proto fields, masking, tracking — in place. The fourth
    /// address is then admitted and the `AtLimit` assertion below fires.
    #[test]
    fn a_subnet_cap_refuses_a_fresh_address_from_an_already_counted_subnet() {
        let fixture = routing_fixture();
        let sessions = fixture.proxy.borrow().sessions();
        {
            let mut manager = sessions.borrow_mut();
            // /24, so 203.0.113.* all mask to one key.
            manager.subnet_ipv4_prefix = 24;
            manager.max_connections_per_subnet = 3;
            // Deliberately far above what any single address will hold.
            manager.max_connections_per_ip = 10;
        }

        let mut clusters = HashMap::new();
        clusters.insert(
            H2_CLUSTER.into(),
            Cluster {
                cluster_id: H2_CLUSTER.to_owned(),
                ..Default::default()
            },
        );
        let view = RoutingView::new(&clusters, ListenerType::Http);

        // Drive one stream, from its own source address on its own token,
        // through the real three-step production sequence.
        let run = |token: Token, source: SocketAddr| {
            let mut context = Context::new(
                Ulid::generate(),
                Rc::downgrade(&fixture.pool),
                fixture.listener.clone(),
                Some(source),
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
            );
            let stream_id = context
                .create_stream(Ulid::generate(), 65_535)
                .expect("the test pool must hand out a stream");
            {
                let stream = &mut context.streams[stream_id];
                stream.state = StreamState::Link;
                stream.context.authority = Some(H2_AUTHORITY.to_owned());
                stream.context.path = Some("/".to_owned());
                stream.context.method = Some(Method::Get);
            }
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            let step = router
                .plan_connect(stream_id, &mut context, &view)
                .expect("routing must resolve the staged cluster");
            let ConnectStep::CheckIpLimit(resume) = step else {
                panic!("a stream WITH a session address must reach the connection gate")
            };
            let verdict = super::super::consult_ip_gate(
                &sessions,
                token,
                context
                    .http_context(stream_id)
                    .cluster_id
                    .as_ref()
                    .expect("plan_connect stamps the routed cluster"),
                &resume,
            );
            let admitted = matches!(verdict, IpGateVerdict::Admitted);
            let outcome =
                router.plan_connect_resume(stream_id, &mut context, &view, resume, verdict);
            (admitted, outcome)
        };

        let address = |host: u8| -> SocketAddr {
            format!("203.0.113.{host}:51000")
                .parse()
                .expect("test source address must parse")
        };

        // Premise: three DISTINCT addresses inside one /24 fill the cap.
        for (index, host) in [1u8, 2, 3].into_iter().enumerate() {
            let (admitted, outcome) = run(Token(index + 1), address(host));
            assert!(
                admitted,
                "premise: 203.0.113.{host} is the {} of 3 allowed in the subnet and must be \
                 admitted, or the refusal below proves nothing",
                index + 1
            );
            assert!(
                matches!(outcome, Ok(ConnectPlan::Dial { .. })),
                "an admitted stream must go on to request a dial, got {outcome:?}"
            );
        }

        // Premise: no single address is anywhere near the per-IP cap, so
        // the per-IP counter cannot be what refuses the next one.
        {
            let manager = sessions.borrow();
            for host in [1u8, 2, 3] {
                let ip = address(host).ip();
                assert!(
                    !manager.cluster_ip_at_limit(Token(99), H2_CLUSTER, &ip, None),
                    "premise: 203.0.113.{host} holds 1 of 10 per-IP slots and must be under \
                     its own cap — otherwise the refusal below is the per-IP cap, not the subnet"
                );
            }
        }

        // A FOURTH, never-seen address in the same /24 is refused.
        let (admitted, outcome) = run(Token(4), address(4));
        assert!(
            !admitted,
            "a fresh address from an already-counted /24 must be refused — an Admitted \
             verdict here is the #1270 bypass: a new address per connection defeats the cap"
        );
        assert!(
            matches!(
                outcome,
                Err(BackendConnectionError::TooManyConnectionsPerIp { .. })
            ),
            "the refused stream must surface the too-many-connections error, got {outcome:?}"
        );

        // Negative space: the same fourth address in a DIFFERENT /24 is
        // admitted, so the refusal above is the subnet key and not a
        // blanket cap on new addresses.
        let (admitted, _) = run(
            Token(5),
            "198.51.100.4:51000"
                .parse()
                .expect("test source address must parse"),
        );
        assert!(
            admitted,
            "an address in an UNCOUNTED subnet must still be admitted — otherwise the cap \
             is refusing on something other than the subnet key"
        );
    }

    /// The default must change nothing. With `max_connections_per_subnet`
    /// left at its `0` default, the admission path must behave exactly as
    /// it did before this feature existed — and, because the subnet
    /// tracking is skipped outright rather than merely ignored, it must
    /// also leave no bookkeeping behind.
    ///
    /// The same four addresses in one /24 that the test above refuses are
    /// all admitted here, and the per-IP cap still fires on its own terms
    /// when a single address exceeds it.
    #[test]
    fn an_unset_subnet_cap_leaves_the_admission_path_untouched() {
        let fixture = routing_fixture();
        let sessions = fixture.proxy.borrow().sessions();
        {
            let mut manager = sessions.borrow_mut();
            // A /24 prefix is configured but the cap is OFF: the prefix
            // alone must not gate anything.
            manager.subnet_ipv4_prefix = 24;
            manager.max_connections_per_subnet = 0;
            manager.max_connections_per_ip = 1;
        }

        let mut clusters = HashMap::new();
        clusters.insert(
            H2_CLUSTER.into(),
            Cluster {
                cluster_id: H2_CLUSTER.to_owned(),
                ..Default::default()
            },
        );
        let view = RoutingView::new(&clusters, ListenerType::Http);

        let run = |token: Token, source: SocketAddr| {
            let mut context = Context::new(
                Ulid::generate(),
                Rc::downgrade(&fixture.pool),
                fixture.listener.clone(),
                Some(source),
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
            );
            let stream_id = context
                .create_stream(Ulid::generate(), 65_535)
                .expect("the test pool must hand out a stream");
            {
                let stream = &mut context.streams[stream_id];
                stream.state = StreamState::Link;
                stream.context.authority = Some(H2_AUTHORITY.to_owned());
                stream.context.path = Some("/".to_owned());
                stream.context.method = Some(Method::Get);
            }
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            let step = router
                .plan_connect(stream_id, &mut context, &view)
                .expect("routing must resolve the staged cluster");
            let ConnectStep::CheckIpLimit(resume) = step else {
                panic!("a stream WITH a session address must reach the connection gate")
            };
            let verdict = super::super::consult_ip_gate(
                &sessions,
                token,
                context
                    .http_context(stream_id)
                    .cluster_id
                    .as_ref()
                    .expect("plan_connect stamps the routed cluster"),
                &resume,
            );
            matches!(verdict, IpGateVerdict::Admitted)
        };

        // Four distinct addresses in one /24 — the exact traffic the test
        // above refuses — are all admitted while the cap is off.
        for (index, host) in [1u8, 2, 3, 4].into_iter().enumerate() {
            let source: SocketAddr = format!("203.0.113.{host}:51000")
                .parse()
                .expect("test source address must parse");
            assert!(
                run(Token(index + 1), source),
                "with max_connections_per_subnet = 0, 203.0.113.{host} must be admitted — \
                 the default must not gate traffic the previous release allowed"
            );
        }

        // The subnet accounting must be genuinely untouched, not merely
        // consulted-and-ignored: a disabled limiter allocates nothing.
        assert!(
            sessions.borrow().subnet_tracking_is_empty(),
            "a disabled subnet limiter must leave both subnet maps empty — a populated one \
             means every deployment that never enables this feature pays for it anyway"
        );

        // And the pre-existing per-IP cap still fires on its own terms:
        // a SECOND token from an address already counted once is refused
        // at a per-IP limit of 1.
        let repeat: SocketAddr = "203.0.113.1:51000"
            .parse()
            .expect("test source address must parse");
        assert!(
            !run(Token(90), repeat),
            "the per-IP cap must still refuse a second connection from the same address — \
             this feature must not have relaxed the limiter that already existed"
        );
    }

    /// The routing decision reads cluster configuration from the view it was
    /// handed, not from the `L7Proxy` handle it still carries.
    ///
    /// Question 6 of [#1340](https://github.com/sozu-proxy/sozu/issues/1340)
    /// puts routing inside the core, and the only thing that makes that worth
    /// anything is that the data routing reads is supplied rather than
    /// fetched — otherwise a simulator still cannot drive the decision. This
    /// hands `Router::plan_connect` a view that DISAGREES with the proxy
    /// about the one cluster knob the plan surfaces, and asserts the plan
    /// follows the view.
    ///
    /// The fixture registers `H2_CLUSTER` with `http2: Some(true)`. The view
    /// below says `Some(false)` for the same cluster id. A `Dial { h2: true }`
    /// would mean the decision went back to `L7Proxy::clusters` behind the
    /// view's back.
    ///
    /// To SEE THIS RED: restore either cluster read to the handle — in
    /// `Router::plan_connect` write `proxy.borrow().clusters().get(&cluster_id)`
    /// in place of `view.cluster(&cluster_id)` — and the assertion below
    /// reports `h2: true`.
    #[test]
    fn the_routing_decision_reads_cluster_config_from_the_view() {
        let fixture = routing_fixture();
        let pool = &fixture.pool;
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(pool),
            fixture.listener.clone(),
            // No session address: the per-(cluster, source-IP) gate — the one
            // read still taken through the handle — is skipped, so this test
            // isolates the reads that moved.
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        {
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(H2_AUTHORITY.to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
        }

        // A cluster map that is NOT the proxy's, disagreeing on `http2`.
        let mut clusters = HashMap::new();
        clusters.insert(
            H2_CLUSTER.into(),
            Cluster {
                cluster_id: H2_CLUSTER.to_owned(),
                http2: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(
            fixture
                .proxy
                .borrow()
                .clusters()
                .get(H2_CLUSTER)
                .and_then(|c| c.http2),
            Some(true),
            "premise: the proxy and the view must disagree, or this proves nothing"
        );
        let view = RoutingView::new(&clusters, ListenerType::Http);

        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let plan = router
            .plan_connect(stream_id, &mut context, &view)
            .map(decided)
            .expect("routing must resolve the staged cluster");

        match plan {
            ConnectPlan::Dial {
                ref cluster_id, h2, ..
            } => {
                assert_eq!(
                    &**cluster_id, H2_CLUSTER,
                    "premise: routing resolved a cluster"
                );
                assert!(
                    !h2,
                    "the plan must carry the view's `http2`, not the proxy's — \
                     `h2: true` means the decision read `L7Proxy::clusters` behind the view"
                );
            }
            ConnectPlan::Attached => {
                panic!("premise: an empty router has nothing to reuse, so it must ask for a dial")
            }
        }
    }

    /// A plan is a decision, not a deed: `ConnectPlan::Dial` must leave the
    /// router and the stream exactly as it found them.
    ///
    /// This is the property Question 6 of
    /// [#1340](https://github.com/sozu-proxy/sozu/issues/1340) is actually
    /// about — the core decides and the embedder performs — and it is the one
    /// a later edit is most likely to erode, by "just" doing one small effect
    /// inline because the data is right there. Asserting on the return value
    /// alone would not catch that: a `Dial` that had already dialled is still
    /// a `Dial`. So this asserts on the state the router and the stream are
    /// left in.
    ///
    /// To SEE THIS RED: perform any effect in `Router::plan_connect`'s
    /// new-backend path before it returns — inserting into `self.backends`,
    /// or calling `context.link_stream(stream_id, token)` — and the
    /// corresponding assertion below fires.
    ///
    /// SCOPE, because the name would otherwise over-read.
    /// `Router::plan_connect` is NOT pure yet. It still performs one registry
    /// mutation: `SessionManager::track_cluster_ip`, reached through
    /// `L7Proxy::sessions` in the per-(cluster, source-IP) limit gate. That is
    /// the mutation sitting *between* cluster resolution and backend
    /// selection that #1340 recorded as Question 6's first wrinkle, and it is
    /// deliberately unchanged here — it moves when the borrowed view lands,
    /// as either a second returned step or part of that view.
    ///
    /// This `Context` is therefore built with `session_address: None`, which
    /// skips the gate entirely, and the assertions below cover the router's
    /// backend map, the stream's link state, the backend-stream reverse index
    /// and the accounting ledger — NOT the session manager. Read the
    /// assertion list rather than the test name.
    #[test]
    fn a_dial_plan_performs_no_effect_of_its_own() {
        let fixture = routing_fixture();
        let pool = &fixture.pool;
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(pool),
            fixture.listener.clone(),
            // No session address, so the per-(cluster, source-IP) gate is
            // skipped and this never reaches the proxy's session manager.
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        {
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(H2_AUTHORITY.to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
        }

        // An EMPTY router: nothing to reuse, so routing must fall through to
        // the new-backend path and ask the embedder for a dial.
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let proxy_ref = fixture.proxy.borrow();
        let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
        let plan = router
            .plan_connect(stream_id, &mut context, &view)
            .map(decided)
            .expect("routing must resolve the staged cluster");

        match &plan {
            ConnectPlan::Dial { cluster_id, .. } => assert_eq!(
                &**cluster_id, H2_CLUSTER,
                "the dial request must name the cluster routing resolved"
            ),
            ConnectPlan::Attached => {
                panic!("premise: an empty router has nothing to reuse, so it must ask for a dial")
            }
        }

        assert!(
            router.backends.is_empty(),
            "a plan must not have taken a backend connection into the router: {:?}",
            router.backends.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            context.streams[stream_id].state,
            StreamState::Link,
            "a plan must not have linked the stream — the embedder has not dialled yet"
        );
        assert!(
            context.backend_streams.is_empty(),
            "a plan must not have touched the backend-stream reverse index"
        );
        assert!(
            context.backend_deltas.is_empty(),
            "a plan must not have charged any backend accounting: {:?}",
            context.backend_deltas
        );
    }

    /// The leak with the most user-visible consequence: the H2 least-loaded
    /// arm compares stream counts with a strict `<`, so every staged backend
    /// sitting at the same count leaves the choice entirely to iteration
    /// order — hash order decided which machine served the request.
    #[test]
    fn an_h2_stream_count_tie_always_picks_the_lowest_backend_token() {
        let fixture = routing_fixture();
        for round in 0..ROUNDS {
            let chosen = selected_backend_token(&fixture, &Staged::ConnectedH2);
            assert_eq!(
                chosen,
                Token(LOWEST_TOKEN),
                "round {round}: a stream-count tie must resolve to the lowest token, \
                 not to whatever the map iterated first"
            );
        }
    }

    /// The same scan's fallback arm, and it does NOT bias the same way:
    /// it assigns with neither a `break` nor an "already chosen" guard, so
    /// the LAST matching connecting backend wins. The total order pins that
    /// to the highest token — asserting the lowest here would be red against
    /// both containers.
    #[test]
    fn an_all_connecting_h2_fallback_always_picks_the_highest_backend_token() {
        let fixture = routing_fixture();
        for round in 0..ROUNDS {
            let chosen = selected_backend_token(&fixture, &Staged::ConnectingH2);
            assert_eq!(
                chosen,
                Token(HIGHEST_TOKEN),
                "round {round}: the connecting-backend fallback assigns last-wins, \
                 so the total order must land on the highest token"
            );
        }
    }

    /// The H1 keep-alive arm carries the same first-seen bias as the H2
    /// least-loaded one — `reuse_token = Some(*token); break;` — and it is
    /// live wherever an H2 frontend fans several concurrent streams onto an
    /// H1 cluster: each stream dials its own socket, every socket parks
    /// `KeepAlive` for the same cluster, and the next request picks among
    /// them by map order.
    #[test]
    fn an_h1_keep_alive_reuse_always_picks_the_lowest_backend_token() {
        let fixture = routing_fixture();
        for round in 0..ROUNDS {
            let chosen = selected_backend_token(&fixture, &Staged::KeepAliveH1);
            assert_eq!(
                chosen,
                Token(LOWEST_TOKEN),
                "round {round}: the first matching keep-alive socket wins, so the total \
                 order must land on the lowest token"
            );
        }
    }

    /// #1579: the routing decision for a request that reuses a pooled
    /// backend connection allocates nothing of its own, in steady state.
    ///
    /// `Router::attach` stamps the stream's
    /// `HttpContext` and `SessionMetrics` with the id the connection's
    /// `BackendId` carries. That id is an `Rc<str>`, so the stamp is a
    /// reference-count increment; a `String` copy there costs one heap
    /// allocation per field and per request.
    ///
    /// Measured against a control that performs the same mux bookkeeping the
    /// branch triggers — `Connection::start_stream` then
    /// `Context::link_stream` on the same keep-alive socket — and nothing
    /// else. Each request is released the way production releases it
    /// (`Context::unlink_stream`, then the ledger drained through
    /// `BackendRegistry::apply_all` as a Mux pass drains it), so the control
    /// carries exactly the bookkeeping's costs and the difference is what the
    /// decision adds.
    ///
    /// Both are also held at zero outright (#1583): the reverse-index entry
    /// keeps its emptied `Vec` for the next `link_stream`, and the ledger is
    /// drained in place, so the bookkeeping itself allocates nothing either.
    ///
    /// TO SEE THIS RED: stamp either field with
    /// `Some(backend.backend_id.to_string().into())` instead of the `Rc`
    /// clone; the difference is then two allocations per request per field
    /// (the `String`, then the `Rc<str>` built from it). For the absolute
    /// half, make `remove_backend_stream` drop the emptied entry again, or
    /// make `BackendRegistry::apply_all` iterate `mem::take(deltas)`: each
    /// costs one allocation per request in both measurements.
    #[test]
    fn a_request_on_a_reused_backend_connection_allocates_nothing() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        const REQUESTS: usize = 64;
        let backend_token = Token(LOWEST_TOKEN);

        let fixture = routing_fixture();
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&fixture.pool),
            fixture.listener.clone(),
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        context.streams[stream_id].context.method = Some(Method::Get);
        // What `Router::plan_connect` leaves for the decision to read: the request
        // that waits for a connection, its cluster and its attempt.
        context.streams[stream_id].state = StreamState::Link;
        context.streams[stream_id].context.cluster_id = Some(H1_CLUSTER.into());
        context.streams[stream_id].attempts = 1;

        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut known = OneBackend::default();
        let (connection, _peer) = staged_backend(&fixture.pool, &Staged::KeepAliveH1, &mut known);
        router.backends.insert(backend_token, connection);

        // Released as `ConnectionH1::end_stream` releases a terminated
        // response on a keep-alive backend, then the ledger drained as the
        // next Mux pass drains it.
        let known = &known;
        let release = |router: &mut Router, context: &mut Context<HttpListener>| {
            assert_eq!(
                context.streams[stream_id].state,
                StreamState::Linked(backend_token)
            );
            context.unlink_stream(stream_id);
            known
                .registry
                .apply_all(&mut context.backend_deltas, &fixture.backends);
            context.streams[stream_id].forget_upstream_replay();
            context.streams[stream_id].awaited = Default::default();
            context.streams[stream_id].state = StreamState::Link;
            let Some(Connection::H1(h1)) = router.backends.get_mut(&backend_token) else {
                unreachable!("the staged backend is an H1 connection")
            };
            h1.stream = None;
            if let Position::Client(_, _, status) = &mut h1.position {
                *status = BackendStatus::KeepAlive;
            }
        };
        // The worker's retired-backend check rides the decision, so it is
        // measured with it.
        let clusters = HashMap::new();
        let retired = |backend: &super::BackendId| known.registry.is_retired(backend);
        let view = RoutingView::new(&clusters, ListenerType::Http).with_backend_retired(&retired);
        // One request through the routing decision.
        let decision = |router: &mut Router, context: &mut Context<HttpListener>| -> usize {
            let before = allocations();
            let plan = router
                .decide_after_gate(stream_id, black_box(&mut *context), &view, false, false)
                .and_then(|plan| on_an_open_connection(router, stream_id, context, known, plan));
            let allocated = allocations() - before;
            assert!(
                matches!(plan, Ok(ConnectPlan::Attached)),
                "the keep-alive socket must be reused, got {plan:?}"
            );
            release(router, context);
            allocated
        };
        // The same socket attached by hand: only the mux bookkeeping.
        let control = |router: &mut Router, context: &mut Context<HttpListener>| -> usize {
            let before = allocations();
            let started = router
                .backends
                .get_mut(&backend_token)
                .expect("the staged backend is registered")
                .start_stream(stream_id, black_box(&mut *context));
            context.link_stream(stream_id, backend_token);
            let allocated = allocations() - before;
            assert!(started, "the keep-alive socket must accept the stream");
            release(router, context);
            allocated
        };

        // Warm-up: metric keys and tables are sized by the first request.
        decision(&mut router, &mut context);
        control(&mut router, &mut context);
        let (mut decided, mut controlled) = (0, 0);
        for _ in 0..REQUESTS {
            decided += decision(&mut router, &mut context);
            controlled += control(&mut router, &mut context);
        }

        decision(&mut router, &mut context);
        let stream = &context.streams[stream_id];
        assert_eq!(stream.context.backend_id.as_deref(), Some("test-backend"));
        assert_eq!(stream.metrics.backend_id.as_deref(), Some("test-backend"));
        assert_eq!(
            decided.saturating_sub(controlled),
            0,
            "{REQUESTS} requests on a reused keep-alive backend made {decided} \
             heap allocations in the routing decision against {controlled} for \
             the mux bookkeeping alone, expected no difference"
        );
        assert_eq!(
            (decided, controlled),
            (0, 0),
            "{REQUESTS} requests on a reused keep-alive backend must allocate \
             nothing in the decision nor in the mux bookkeeping it triggers"
        );
    }

    /// #1583: the whole reuse branch copies no cluster id, gated or not.
    ///
    /// `ClusterId` is a reference-counted `Arc<str>` in sozu-command-lib:
    /// `route_from_request` hands `Router::plan_connect` a handle on the
    /// route table's own id, `plan_connect` moves it into the stream's
    /// `HttpContext`, and every later reader borrows it from there or bumps
    /// its count — the per-(cluster, source-IP) gate's `SessionManager`
    /// bookkeeping included, whose maps are keyed by the same handle. With
    /// the reverse-index entry and the delta ledger keeping their capacity,
    /// the branch allocates nothing at all past the debug build's history.
    ///
    /// Measured end to end — `plan_connect`, then on the gated path
    /// `consult_ip_gate` with its `SessionManager::track_cluster_connection`
    /// and `plan_connect_resume`, then the production release — against a
    /// control made of the one cost this branch does not own and which runs
    /// inside `plan_connect`: the debug-build `DebugEvent::Str` history push,
    /// absent from a release build, where the control is zero. The rest of
    /// `route_from_request` is measured, not controlled: it copies no
    /// authority and the route lookup records its trie segments on the stack
    /// (#1589). Both paths run, because production traffic always carries a
    /// source address and so always takes the gated one, while the fixtures
    /// above never do.
    ///
    /// TO SEE THIS RED: stamp `stream_context.cluster_id` in `plan_connect`
    /// with a copy (`Some(ClusterId::from(&*cluster_id))`) instead of moving
    /// the routed handle in: one allocation per request, on both paths. Hand
    /// `SessionManager::track_cluster_connection` such a copy in
    /// `consult_ip_gate` and the gated path alone pays one more. The same
    /// count comes back if `route_from_request` stamps
    /// `HttpContext::original_authority` with a copy of the authority on a
    /// request without a host rewrite, or if `Router::lookup` hands the trie
    /// a `Vec::with_capacity(16)` again.
    #[test]
    fn a_routed_request_on_a_reused_backend_connection_copies_no_cluster_id() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        const REQUESTS: usize = 64;
        let backend_token = Token(LOWEST_TOKEN);
        let fixture = routing_fixture();
        let sessions = fixture.proxy.borrow().sessions();

        for gated in [false, true] {
            let mut context = Context::new(
                Ulid::generate(),
                Rc::downgrade(&fixture.pool),
                fixture.listener.clone(),
                gated.then(|| {
                    "127.0.0.1:4242"
                        .parse()
                        .expect("test session address must parse")
                }),
                "127.0.0.1:80"
                    .parse()
                    .expect("test public address must parse"),
            );
            let stream_id = context
                .create_stream(Ulid::generate(), 65_535)
                .expect("the test pool must hand out a stream");
            {
                let stream = &mut context.streams[stream_id];
                stream.state = StreamState::Link;
                stream.context.authority = Some(H1_AUTHORITY.to_owned());
                stream.context.path = Some("/".to_owned());
                stream.context.method = Some(Method::Get);
            }
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            let mut known = OneBackend::default();
            let (connection, _peer) =
                staged_backend(&fixture.pool, &Staged::KeepAliveH1, &mut known);
            router.backends.insert(backend_token, connection);
            let proxy_ref = fixture.proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());

            // One request through the whole branch, the gate's bookkeeping
            // included, then released as production releases it.
            let branch = |router: &mut Router, context: &mut Context<HttpListener>| -> usize {
                let before = allocations();
                let step = router
                    .plan_connect(stream_id, black_box(&mut *context), &view)
                    .expect("the reused request must be planned");
                let mut allocated = allocations() - before;
                let plan = match step {
                    ConnectStep::Decided(plan) => {
                        assert!(!gated, "a stream with a source address must be gated");
                        plan
                    }
                    ConnectStep::CheckIpLimit(resume) => {
                        assert!(gated, "a stream without a source address must not be gated");
                        let before = allocations();
                        let verdict = super::super::consult_ip_gate(
                            &sessions,
                            Token(0),
                            context
                                .http_context(stream_id)
                                .cluster_id
                                .as_ref()
                                .expect("plan_connect stamps the routed cluster"),
                            &resume,
                        );
                        let plan = router.plan_connect_resume(
                            stream_id,
                            &mut *context,
                            &view,
                            resume,
                            verdict,
                        );
                        allocated += allocations() - before;
                        plan.expect("the gate is unlimited, so the stream is admitted")
                    }
                };
                let before = allocations();
                let plan = on_an_open_connection(router, stream_id, context, &known, plan)
                    .expect("the keep-alive socket takes the request");
                allocated += allocations() - before;
                assert!(
                    matches!(plan, ConnectPlan::Attached),
                    "the keep-alive socket must be reused, got {plan:?}"
                );
                let before = allocations();
                context.unlink_stream(stream_id);
                known
                    .registry
                    .apply_all(&mut context.backend_deltas, &fixture.backends);
                allocated += allocations() - before;
                let stream = &mut context.streams[stream_id];
                stream.forget_upstream_replay();
                stream.state = StreamState::Link;
                stream.attempts = 0;
                stream.awaited = Default::default();
                let Some(Connection::H1(h1)) = router.backends.get_mut(&backend_token) else {
                    unreachable!("the staged backend is an H1 connection")
                };
                h1.stream = None;
                if let Position::Client(_, _, status) = &mut h1.position {
                    *status = BackendStatus::KeepAlive;
                }
                allocated
            };
            // The one cost `plan_connect` carries that is not this branch's:
            // the debug history push. Routing hands over a handle on the
            // route table's cluster id, so nothing else may allocate.
            let control = |context: &mut Context<HttpListener>| -> usize {
                let before = allocations();
                #[cfg(debug_assertions)]
                {
                    use crate::protocol::mux::DebugEvent;

                    let route = context.streams[stream_id].context.get_route();
                    context.debug.push(DebugEvent::Str(route));
                }
                #[cfg(not(debug_assertions))]
                let _ = &context;
                allocations() - before
            };

            // Warm-up: metric keys, the reverse index and the ledger are
            // sized by the first request.
            branch(&mut router, &mut context);
            control(&mut context);
            let (mut branched, mut controlled) = (0, 0);
            for _ in 0..REQUESTS {
                branched += branch(&mut router, &mut context);
                controlled += control(&mut context);
            }

            assert_eq!(
                context.http_context(stream_id).cluster_id.as_deref(),
                Some(H1_CLUSTER)
            );
            assert_eq!(
                branched, controlled,
                "gated={gated}: {REQUESTS} requests on a reused keep-alive backend \
                 made {branched} heap allocations through the reuse branch against \
                 {controlled} for the debug history, expected no difference"
            );
        }
    }

    /// #1583: a dial copies no cluster id: the new connection shares the
    /// routed one.
    ///
    /// `ClusterId` is a reference-counted `Arc<str>` in sozu-command-lib, so
    /// the route table, the stream's `HttpContext::cluster_id`, the
    /// `ConnectPlan::Dial` and the new connection's `Position::Client` all
    /// point at the one allocation the route table made when the frontend was
    /// added. `Mux::attach_dialed` moves the plan's handle into the connection.
    ///
    /// TO SEE THIS RED: build the connection in `Mux::attach_dialed` from
    /// `ClusterId::from(&*cluster_id)`, or stamp the plan in
    /// `Router::decide_after_gate` with one; the connection then owns a
    /// second copy at another address.
    #[test]
    fn a_dial_moves_the_planned_cluster_id_into_the_backend_connection() {
        use crate::{Protocol, ProxySession, over_mio::Mux, server::ListenSession};

        let fixture = routing_fixture();
        let upstream =
            std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback listener must bind");
        fixture.backends.borrow_mut().add_backend(
            H1_CLUSTER,
            Backend::new(
                "dial-backend",
                upstream
                    .local_addr()
                    .expect("a bound listener has an address"),
                None,
                None,
                None,
            ),
        );
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&fixture.pool),
            fixture.listener.clone(),
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        {
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(H1_AUTHORITY.to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
        }
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut backend_registry = BackendRegistry::default();

        let plan = {
            let proxy_ref = fixture.proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            router
                .plan_connect(stream_id, &mut context, &view)
                .map(decided)
                .expect("an empty router must ask for a dial")
        };
        let ConnectPlan::Dial {
            cluster_id,
            h2,
            frontend_should_stick,
        } = plan
        else {
            panic!("premise: an empty router has nothing to reuse, so it must ask for a dial")
        };
        let planned = cluster_id.as_ptr();

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::HTTPListen,
        }));
        Mux::<mio::net::TcpStream, HttpListener>::connect_to_backend(
            &mut router,
            &mut backend_registry,
            &fixture.backends,
            stream_id,
            &mut context,
            &session,
            &fixture.proxy,
            cluster_id,
            h2,
            frontend_should_stick,
        )
        .expect("the loopback backend must dial");

        let token = match context.streams[stream_id].state {
            StreamState::Linked(token) => token,
            other => panic!("the dial must link the stream, got {other:?}"),
        };
        let Some(Position::Client(owned, _, _)) =
            router.backends.get(&token).map(Connection::position)
        else {
            panic!("the dialled connection must be a client")
        };
        assert_eq!(&**owned, H1_CLUSTER);
        assert_eq!(
            context.http_context(stream_id).cluster_id.as_deref(),
            Some(H1_CLUSTER)
        );
        assert!(
            std::ptr::eq(owned.as_ptr(), planned),
            "the connection must own the id the plan carried, not a copy of it"
        );
        let routed = context
            .http_context(stream_id)
            .cluster_id
            .as_ref()
            .expect("plan_connect stamps the routed cluster");
        assert!(
            std::ptr::eq(owned.as_ptr(), routed.as_ptr()),
            "the connection must share the stream's routed id, not a copy of it"
        );
    }

    /// Dial one fresh stream of `H1_CLUSTER` through `Mux::dial_backend`
    /// against a single backend at `address`, then drain the ledger as the
    /// next pass would. Returns the dial's result and the backend.
    fn dial_one(
        address: std::net::SocketAddr,
    ) -> (Result<(), BackendConnectionError>, Rc<RefCell<Backend>>) {
        dial_with(address, DialFault::None)
    }

    /// A local failure `dial_with` stages between the plan and the dial, each
    /// reaching one exit of `Mux::attach_dialed`, past a successful `connect(2)`.
    enum DialFault {
        /// No fault: the dial runs as it does in production.
        None,
        /// Every buffer of the pool is checked out, so
        /// `Connection::new_h2_client` returns `None`. Dials `H2_CLUSTER`.
        PoolExhausted,
        /// The request already holds output encoded for another connection,
        /// so `ConnectionH2::start_stream` refuses it (#1632). Dials
        /// `H2_CLUSTER`.
        StartRefused,
        /// `L7Proxy::register_socket` fails, as it does under fd pressure.
        /// Dials `H1_CLUSTER`.
        RegisterRefused,
    }

    /// The fixture's proxy, except that registering a socket fails.
    ///
    /// Everything `Mux::dial_backend` calls besides `register_socket` goes to
    /// the real proxy, so the slab session it adds is removed from it again.
    struct RegisterRefuses(Rc<RefCell<dyn L7Proxy<SessionTcpStream>>>);

    impl L7Proxy<SessionTcpStream> for RegisterRefuses {
        fn kind(&self) -> ListenerType {
            self.0.borrow().kind()
        }
        fn dial(
            &self,
            session: Ulid,
            address: SocketAddr,
            unix_path: Option<&str>,
        ) -> Result<SessionTcpStream, std::io::Error> {
            self.0.borrow().dial(session, address, unix_path)
        }
        fn register_socket(
            &self,
            _socket: &mut SessionTcpStream,
            _token: Token,
            _interest: crate::Interest,
        ) -> Result<(), std::io::Error> {
            Err(std::io::Error::from_raw_os_error(24)) // EMFILE
        }
        fn add_session(&self, session: Rc<RefCell<dyn crate::ProxySession>>) -> Token {
            self.0.borrow().add_session(session)
        }
        fn remove_session(&self, token: Token) -> bool {
            self.0.borrow().remove_session(token)
        }
        fn clusters(&self) -> &HashMap<sozu_command::state::ClusterId, Cluster> {
            unreachable!("Mux::dial_backend never reads the cluster table")
        }
        fn sessions(&self) -> Rc<RefCell<crate::server::SessionManager>> {
            self.0.borrow().sessions()
        }
    }

    /// [`dial_one`] with `fault` staged before the dial.
    fn dial_with(
        address: std::net::SocketAddr,
        fault: DialFault,
    ) -> (Result<(), BackendConnectionError>, Rc<RefCell<Backend>>) {
        use crate::{Protocol, ProxySession, over_mio::Mux, server::ListenSession};

        let (cluster, authority) = match fault {
            DialFault::PoolExhausted | DialFault::StartRefused => (H2_CLUSTER, H2_AUTHORITY),
            DialFault::None | DialFault::RegisterRefused => (H1_CLUSTER, H1_AUTHORITY),
        };
        let fixture = routing_fixture();
        fixture.backends.borrow_mut().add_backend(
            cluster,
            Backend::new("dial-once", address, None, None, None),
        );
        let backend = fixture
            .backends
            .borrow_mut()
            .backends
            .get_mut(cluster)
            .and_then(|list| list.find_backend(&address).cloned())
            .expect("the backend was just added");
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&fixture.pool),
            fixture.listener.clone(),
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        {
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(authority.to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
        }
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut backend_registry = BackendRegistry::default();
        let plan = {
            let proxy_ref = fixture.proxy.borrow();
            let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());
            router
                .plan_connect(stream_id, &mut context, &view)
                .map(decided)
                .expect("an empty router must ask for a dial")
        };
        let ConnectPlan::Dial {
            cluster_id,
            h2,
            frontend_should_stick,
        } = plan
        else {
            panic!("premise: an empty router has nothing to reuse, so it must ask for a dial")
        };
        assert_eq!(
            h2,
            cluster == H2_CLUSTER,
            "premise: the plan must dial the protocol the cluster declares"
        );
        // Held until the dial returns: dropping a checkout gives it back.
        let mut exhausted = Vec::new();
        let mut proxy = fixture.proxy.clone();
        match fault {
            DialFault::None => {}
            DialFault::PoolExhausted => {
                while let Some(buffer) = fixture.pool.borrow_mut().checkout() {
                    exhausted.push(buffer);
                }
            }
            DialFault::StartRefused => {
                context.streams[stream_id]
                    .front
                    .out
                    .push_back(kawa::OutBlock::Store(kawa::Store::Static(b"encoded")));
            }
            DialFault::RegisterRefused => {
                proxy = Rc::new(RefCell::new(RegisterRefuses(fixture.proxy.clone())));
            }
        }
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::HTTPListen,
        }));
        let dialed = Mux::<mio::net::TcpStream, HttpListener>::connect_to_backend(
            &mut router,
            &mut backend_registry,
            &fixture.backends,
            stream_id,
            &mut context,
            &session,
            &proxy,
            cluster_id,
            h2,
            frontend_should_stick,
        );
        drop(exhausted);
        assert!(
            dialed.is_ok() || router.backends.is_empty(),
            "a dial that failed must keep no backend connection, got {dialed:?}"
        );
        backend_registry.apply_all(&mut context.backend_deltas, &fixture.backends);
        (dialed, backend)
    }

    /// #1684: a dial that connects counts its connection once. Selection
    /// reserved it, and the dial keeps that reservation as the connection's
    /// count rather than taking a second one.
    ///
    /// TO SEE THIS RED: call `inc_connections` on the dialled backend in
    /// `Mux::dial_backend` after the connect succeeds, as
    /// `Backend::try_connect` does for the TCP proxy; the backend then holds
    /// two connections for one dial.
    #[test]
    fn a_successful_dial_counts_its_connection_once() {
        let upstream =
            std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback listener must bind");
        let (dialed, backend) = dial_one(
            upstream
                .local_addr()
                .expect("a bound listener has an address"),
        );
        dialed.expect("the loopback backend must dial");
        let backend = backend.borrow();
        assert_eq!(
            backend.active_connections, 1,
            "one dial must hold exactly one connection on its backend"
        );
        assert_eq!(backend.failures, 0, "a successful dial records no failure");
    }

    /// #1684: a `connect(2)` that fails synchronously releases the reservation
    /// selection took and records the failure, once the ledger is drained. It is
    /// counted in `backend.connections.error`, as a connect refused later is.
    ///
    /// `255.255.255.255` is the limited broadcast address: connecting a TCP
    /// socket to it fails before any packet leaves (`ENETUNREACH`, or
    /// `EACCES` where a default route exists). The dial is asserted to fail,
    /// so a host where it somehow connected fails this test loudly instead of
    /// passing it vacuously.
    ///
    /// TO SEE THIS RED: return the error from `Mux::dial_backend` without
    /// pushing the `BackendChange::DialFailed` delta; the reservation then
    /// outlives the failed dial. Or delete the `incr!` beside it.
    #[test]
    fn a_synchronously_failed_dial_releases_its_reservation() {
        let count = || cluster_count(H1_CLUSTER, names::backend::CONNECTIONS_ERROR);
        let counted_before = count();
        let (dialed, backend) = dial_one("255.255.255.255:80".parse().expect("a literal address"));
        assert!(
            matches!(
                dialed,
                Err(BackendConnectionError::Backend(
                    crate::backends::BackendError::ConnectionFailures { failures: 1, .. }
                ))
            ),
            "a connect to the broadcast address must fail synchronously, got {dialed:?}"
        );
        let backend = backend.borrow();
        assert_eq!(
            backend.active_connections, 0,
            "the failed dial must release the reservation selection took"
        );
        assert_eq!(
            backend.failures, 1,
            "the failed dial must count one failure"
        );
        assert_eq!(
            count() - counted_before,
            1,
            "the metric must count it once too"
        );
    }

    /// #1713: dial one stream with `fault` staged against a listening
    /// backend, and assert the dial failed with `expected` and left the
    /// backend exactly as it found it: the reservation selection took is
    /// released, and no failure is recorded, because the backend did not fail.
    fn assert_a_local_failure_releases_the_reservation(
        fault: DialFault,
        expected: fn(&BackendConnectionError) -> bool,
    ) {
        use crate::retry::{RetryAction, RetryPolicy};

        let upstream =
            std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback listener must bind");
        let (dialed, backend) = dial_with(
            upstream
                .local_addr()
                .expect("a bound listener has an address"),
            fault,
        );
        assert!(
            dialed.as_ref().is_err_and(expected),
            "premise: the staged fault must fail the dial at its exit, got {dialed:?}"
        );
        let backend = backend.borrow();
        assert_eq!(
            backend.active_connections, 0,
            "a dial abandoned after its connect must release the reservation \
             selection took"
        );
        assert_eq!(
            backend.failures, 0,
            "a local failure must not count against the backend"
        );
        assert_eq!(
            backend.retry_policy.can_try(std::time::Instant::now()),
            Some(RetryAction::OKAY),
            "a local failure must not arm the backend's backoff"
        );
    }

    /// #1713: `Connection::new_h2_client` returning `None` (buffer pool
    /// exhausted) releases the reservation.
    ///
    /// TO SEE THIS RED: in `Mux::dial_backend`, return the error of
    /// `Mux::attach_dialed` without pushing the `BackendChange::ConnectionClosed`
    /// delta; the backend then keeps `active_connections == 1`.
    #[test]
    fn an_h2_client_the_pool_cannot_build_releases_its_reservation() {
        assert_a_local_failure_releases_the_reservation(DialFault::PoolExhausted, |error| {
            matches!(error, BackendConnectionError::MaxBuffers)
        });
    }

    /// #1713: a refused `Connection::start_stream` releases the reservation.
    ///
    /// TO SEE THIS RED: as for
    /// [`an_h2_client_the_pool_cannot_build_releases_its_reservation`].
    #[test]
    fn a_refused_stream_start_releases_its_reservation() {
        assert_a_local_failure_releases_the_reservation(DialFault::StartRefused, |error| {
            matches!(error, BackendConnectionError::MaxSessionsMemory)
        });
    }

    /// #1713: the `register_socket` rollback releases the reservation, not
    /// only the gauges, `active_requests` and the slab session.
    ///
    /// TO SEE THIS RED: as for
    /// [`an_h2_client_the_pool_cannot_build_releases_its_reservation`].
    #[test]
    fn a_socket_the_poller_refuses_releases_its_reservation() {
        assert_a_local_failure_releases_the_reservation(DialFault::RegisterRefused, |error| {
            matches!(error, BackendConnectionError::MaxSessionsMemory)
        });
    }

    /// #1610: a session's first backend connection is stored without a heap
    /// allocation, and the connections still iterate in `Token` order however
    /// they were inserted and removed.
    ///
    /// `Router::backends` was a `BTreeMap`, whose first insertion allocates an
    /// 11-slot leaf of ~1.7 KiB connections, ~18.8 KiB, for the one backend a
    /// session almost always has.
    ///
    /// TO SEE THIS RED: in `BackendConnections::insert`, send the `None` arm
    /// to `self.rest.insert(token, connection)` instead of filling `first`
    /// (and let `remove` and `is_empty` read `rest` alone). The first
    /// insertion then makes one allocation.
    #[test]
    fn the_first_backend_connection_of_a_session_allocates_nothing() {
        use crate::test_allocations::allocations;

        let fixture = routing_fixture();
        let mut known = OneBackend::default();
        let mut staged = |router: &mut Router, token: usize| {
            let (connection, peer) =
                staged_backend(&fixture.pool, &Staged::KeepAliveH1, &mut known);
            let before = allocations();
            let replaced = router.backends.insert(Token(token), connection);
            let allocated = allocations() - before;
            assert!(replaced.is_none(), "Token({token}) was not held yet");
            (allocated, peer)
        };

        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let (first, _first_peer) = staged(&mut router, LOWEST_TOKEN + 2);
        assert_eq!(
            first, 0,
            "the first backend connection of a session must not allocate"
        );

        // A lower token takes the inline slot, a higher one goes to the map.
        let (_, _lower_peer) = staged(&mut router, LOWEST_TOKEN);
        let (_, _higher_peer) = staged(&mut router, LOWEST_TOKEN + 5);
        let order = |router: &Router| router.backends.keys().map(|t| t.0).collect::<Vec<_>>();
        assert_eq!(
            order(&router),
            [LOWEST_TOKEN, LOWEST_TOKEN + 2, LOWEST_TOKEN + 5]
        );
        assert_eq!(router.backends.len(), 3);

        // Removing the inline connection promotes the lowest remaining one.
        assert!(router.backends.remove(&Token(LOWEST_TOKEN)).is_some());
        assert_eq!(order(&router), [LOWEST_TOKEN + 2, LOWEST_TOKEN + 5]);
        assert!(router.backends.contains_key(&Token(LOWEST_TOKEN + 2)));
        assert!(!router.backends.contains_key(&Token(LOWEST_TOKEN)));
        assert!(router.backends.remove(&Token(LOWEST_TOKEN + 5)).is_some());
        assert!(router.backends.remove(&Token(LOWEST_TOKEN + 2)).is_some());
        assert!(router.backends.is_empty());
    }

    /// A request whose first backend dial failed before any byte was written
    /// is planned again on the very front kawa the first attempt already
    /// edited: `front.consumed` is false, so `Router::plan_connect` does not
    /// take the replay shortcut and routes the request a second time. An
    /// operator `Request` header edit with a value is an insertion, and the
    /// insertion keeps no record of having run, so the retried request would
    /// carry the header once per attempt.
    ///
    /// The stream stays in `StreamState::Link` after a `ConnectPlan::Dial`,
    /// which is the state `EndStreamAction::Reconnect` puts it back in after a
    /// failed dial, so calling `plan_connect` twice on it is the retry.
    ///
    /// To SEE THIS RED: in `Router::plan_connect`, replace
    /// `if !replaying && !retried {` with `if !replaying {`, so that a retried
    /// dial routes the request again, as before the fix. The second attempt
    /// then fails with "attempt 2: the operator's `X-Trace` request header
    /// must reach the backend once", two copies of the value being found.
    #[test]
    fn a_retried_dial_inserts_an_operator_request_header_once() {
        const CLUSTER: &str = "cluster-retry-header";
        const AUTHORITY: &str = "retry-header.example.com";
        const KEY: &str = "X-Trace";
        const VALUE: &str = "operator-edit";

        let port = crate::testing::provide_port();
        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test http listener config must build");
        let parts =
            crate::testing::prebuild_server(32, 65_536, false).expect("test server must build");
        let pool = parts.pool.clone();
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        let listener_token = Token(0);
        proxy
            .add_listener(config, listener_token)
            .expect("test listener must register");
        proxy
            .add_cluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                ..Default::default()
            })
            .expect("the test cluster must register");
        proxy
            .add_http_frontend(RequestHttpFrontend {
                cluster_id: Some(CLUSTER.to_owned()),
                address,
                hostname: AUTHORITY.to_owned(),
                path: PathRule::prefix("/".to_owned()),
                position: RulePosition::Tree.into(),
                headers: vec![sozu_command::proto::command::Header {
                    position: sozu_command::proto::command::HeaderPosition::Request as i32,
                    key: KEY.to_owned(),
                    val: VALUE.to_owned(),
                }],
                ..Default::default()
            })
            .expect("the header-editing frontend must register");
        let listener = proxy
            .get_listener(&listener_token)
            .expect("the registered listener must be reachable");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(proxy));

        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&pool),
            listener,
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        {
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(AUTHORITY.to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
            stream.front.push_block(kawa::Block::Flags(kawa::Flags {
                end_body: false,
                end_chunk: false,
                end_header: true,
                end_stream: true,
            }));
        }

        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let proxy_ref = proxy.borrow();
        let view = RoutingView::new(proxy_ref.clusters(), proxy_ref.kind());

        for attempt in 1..=2 {
            let plan = router
                .plan_connect(stream_id, &mut context, &view)
                .map(decided)
                .expect("routing must resolve the header-editing cluster");
            assert!(
                matches!(plan, ConnectPlan::Dial { .. }),
                "attempt {attempt}: no backend connection is pooled, so the plan is a dial: got {plan:?}"
            );
            let stream = &context.streams[stream_id];
            assert!(
                !stream.front.consumed,
                "attempt {attempt}: no request byte has been written, so a retry is not a replay"
            );
            assert!(
                matches!(stream.state, StreamState::Link),
                "attempt {attempt}: a dial plan leaves the stream in Link, where a failed dial puts it back"
            );
            let buffer = stream.front.storage.buffer();
            let inserted: Vec<Vec<u8>> = stream
                .front
                .blocks
                .iter()
                .filter_map(|block| match block {
                    kawa::Block::Header(pair)
                        if !pair.is_elided()
                            && pair.key.data(buffer).eq_ignore_ascii_case(KEY.as_bytes()) =>
                    {
                        Some(pair.val.data(buffer).to_vec())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                inserted,
                vec![VALUE.as_bytes().to_vec()],
                "attempt {attempt}: the operator's `{KEY}` request header must reach the backend once"
            );
        }
    }

    /// A request on its first attempt, attached to the one pooled HTTP/1.1 connection of
    /// the router ([`planned`]).
    fn attached_to_a_pooled_connection(
        fixture: &RoutingFixture,
    ) -> (Router, Context<HttpListener>, usize, std::net::TcpStream) {
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&fixture.pool),
            fixture.listener.clone(),
            None,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
        );
        let stream_id = context
            .create_stream(Ulid::generate(), 65_535)
            .expect("the test pool must hand out a stream");
        {
            let stream = &mut context.streams[stream_id];
            stream.state = StreamState::Link;
            stream.context.authority = Some(H1_AUTHORITY.to_owned());
            stream.context.path = Some("/".to_owned());
            stream.context.method = Some(Method::Get);
        }
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut known = OneBackend::default();
        let (connection, peer) = staged_backend(&fixture.pool, &Staged::KeepAliveH1, &mut known);
        router.backends.insert(Token(LOWEST_TOKEN), connection);
        let proxy = fixture.proxy.borrow();
        let view = RoutingView::new(proxy.clusters(), proxy.kind());
        let plan = planned(&mut router, stream_id, &mut context, &view, &known)
            .expect("the first attempt must be planned");
        assert!(
            matches!(plan, ConnectPlan::Attached),
            "premise: the pooled connection must be reused, got {plan:?}"
        );
        assert!(
            context.streams[stream_id].retry_buffer.is_some(),
            "premise: a request on a pooled connection is copied for a replay"
        );
        (router, context, stream_id, peer)
    }

    /// Plan one more attempt for `stream_id`, under the clusters of the proxy, in a session
    /// that has no connection left.
    fn plan_again(
        router: &mut Router,
        context: &mut Context<HttpListener>,
        stream_id: usize,
        fixture: &RoutingFixture,
    ) -> Result<ConnectPlan, BackendConnectionError> {
        let proxy = fixture.proxy.borrow();
        let view = RoutingView::new(proxy.clusters(), proxy.kind());
        planned(router, stream_id, context, &view, &OneBackend::default())
    }

    /// The pooled connection of [`attached_to_a_pooled_connection`] closes
    /// without a response: put the stream back in `Link`, as
    /// `ConnectionH1::end_stream` does, and return what it decided. The bytes
    /// the connection took, `sent`, were copied before
    /// (`ConnectionH1::capture_request`).
    fn lose_the_pooled_connection(
        router: &mut Router,
        context: &mut Context<HttpListener>,
        stream_id: usize,
        sent: &[u8],
    ) -> EndStreamAction {
        assert!(router.backends.remove(&Token(LOWEST_TOKEN)).is_some());
        context.unlink_stream(stream_id);
        let stream = &mut context.streams[stream_id];
        if !sent.is_empty() {
            stream
                .retry_buffer
                .as_mut()
                .expect("the pooled connection copies what it takes")
                .extend_from_slice(sent);
            stream.front.consumed = true;
        }
        let action = end_stream_decision(stream);
        if action == EndStreamAction::ReplayOnFreshBackend {
            assert_eq!(stream.queue_upstream_replay(), Some(sent.len()));
        }
        stream.state = StreamState::Link;
        action
    }

    /// The copy of a request that a pooled connection keeps belongs to that
    /// attempt. When the connection is lost before it took a byte, the copy is
    /// empty and the request, untouched, is dialled elsewhere; a dialled
    /// connection copies nothing (`ConnectionH1::capture_request`).
    ///
    /// The dialled backend then takes the request and closes without a
    /// response: this is a `502`. The copy of the first attempt, still there,
    /// made it a replay of that empty copy: a third backend was sent nothing,
    /// and the client waited for its response until a timeout.
    ///
    /// To SEE THIS RED: remove `stream.forget_upstream_replay()` from
    /// `Router::plan_connect`.
    #[test]
    fn a_copy_kept_for_a_replay_does_not_outlive_its_attempt() {
        let fixture = routing_fixture();
        let (mut router, mut context, stream_id, _peer) = attached_to_a_pooled_connection(&fixture);
        assert_eq!(
            lose_the_pooled_connection(&mut router, &mut context, stream_id, b""),
            EndStreamAction::Reconnect,
            "premise: a request that no backend took is linked to another one"
        );

        let plan = plan_again(&mut router, &mut context, stream_id, &fixture);
        assert!(
            matches!(plan, Ok(ConnectPlan::Dial { h2: false, .. })),
            "premise: no connection is pooled any more, got {plan:?}"
        );
        let stream = &mut context.streams[stream_id];
        assert!(
            stream.retry_buffer.is_none(),
            "a dialled connection copies nothing: no copy may be left from the attempt before"
        );

        // The dialled backend takes the request, then closes.
        stream.front.consumed = true;
        assert_eq!(
            end_stream_decision(stream),
            EndStreamAction::SendDefault(502),
            "a request lost on a dialled connection is not replayed"
        );
    }

    /// A request that goes on a connection already open counts in `backend.pool.hit`, and
    /// one that needs a new connection in `backend.pool.miss`.
    ///
    /// TO SEE THIS RED: drop the increment of `Router::attach` or that of
    /// `Mux::connect_to_backend`, or swap the two.
    #[test]
    fn a_reused_connection_counts_as_a_hit_and_a_new_one_as_a_miss() {
        let counts =
            || [names::backend::POOL_HIT, names::backend::POOL_MISS].map(h2::tests::proxy_counter);
        let start = counts();
        let moved = || {
            let now = counts();
            [now[0] - start[0], now[1] - start[1]]
        };
        let fixture = routing_fixture();
        let (mut router, mut context, stream_id, _peer) = attached_to_a_pooled_connection(&fixture);
        assert_eq!(moved(), [1, 0]);

        lose_the_pooled_connection(&mut router, &mut context, stream_id, b"");
        let plan = plan_again(&mut router, &mut context, stream_id, &fixture);
        assert!(
            matches!(plan, Ok(ConnectPlan::Dial { .. })),
            "premise: no connection is pooled any more, got {plan:?}"
        );
        // The cluster has no backend, so that nothing is dialled: the request still
        // found no connection.
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::HTTPListen,
        }));
        let connected = MemoryMux::connect_to_backend(
            &mut router,
            &mut BackendRegistry::default(),
            &fixture.backends,
            stream_id,
            &mut context,
            &session,
            &fixture.proxy,
            H1_CLUSTER.into(),
            false,
            false,
        );
        assert!(connected.is_err(), "premise: {connected:?}");
        assert_eq!(moved(), [1, 1]);
    }

    /// A request is given up once it used all its attempts, and then counts once in
    /// `backend.connect.retries_exhausted`, for its cluster.
    ///
    /// TO SEE THIS RED: drop `incr!(names::backend::CONNECT_RETRIES_EXHAUSTED, …)` from
    /// `Router::plan_connect`.
    #[test]
    fn a_request_that_used_all_its_attempts_is_counted_once() {
        let given_up = || cluster_count(H1_CLUSTER, names::backend::CONNECT_RETRIES_EXHAUSTED);
        let fixture = routing_fixture();
        let (mut router, mut context, stream_id, _peer) = attached_to_a_pooled_connection(&fixture);
        lose_the_pooled_connection(&mut router, &mut context, stream_id, b"");
        // Its first attempt was on the pooled connection.
        for attempt in 2..=DEFAULT_MAX_CONNECTION_ATTEMPTS {
            let plan = plan_again(&mut router, &mut context, stream_id, &fixture);
            assert!(
                matches!(plan, Ok(ConnectPlan::Dial { .. })),
                "attempt {attempt}: {plan:?}"
            );
            assert_eq!(given_up(), 0, "attempt {attempt}");
        }
        let plan = plan_again(&mut router, &mut context, stream_id, &fixture);
        assert!(
            matches!(plan, Err(BackendConnectionError::MaxConnectionRetries(_))),
            "{plan:?}"
        );
        assert_eq!(given_up(), 1);
    }

    /// The whole session of an HTTP/1.1 client that already sent a request for `host`, in
    /// front of the frontends of `fixture`. `accept` sets what the session knows of its
    /// connection before it creates its stream.
    fn session_of_a_client(
        fixture: &RoutingFixture,
        host: &str,
        accept: impl FnOnce(&mut Context<HttpListener>),
    ) -> MemoryMux {
        let timeout = Duration::from_secs(10);
        let mut context = Context::new(
            Ulid::generate(),
            Rc::downgrade(&fixture.pool),
            fixture.listener.clone(),
            None,
            "127.0.0.1:80".parse().expect("test address must parse"),
        );
        accept(&mut context);
        let setup = MuxSetup {
            frontend_token: Token(0),
            context,
            timeout: TimeoutContainer::new_empty(timeout),
            backends: fixture.backends.clone(),
            configured_frontend_timeout: timeout,
            configured_backend_timeout: timeout,
            configured_connect_timeout: timeout,
        };
        let client = MemoryTransport {
            arrived: format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes(),
            room: usize::MAX,
            ..Default::default()
        };
        setup
            .http1(client, Ulid::generate())
            .expect("the test pool must hand out a stream")
    }

    /// Give `mux` its events, turn after turn, until its client has an answer or the session
    /// closes.
    fn answer_of(fixture: &RoutingFixture, mut mux: MemoryMux) -> String {
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::HTTPListen,
        }));
        for _ in 0..100 {
            let dialled: Vec<Token> = mux
                .router
                .backends
                .iter()
                .map(|(token, _)| *token)
                .collect();
            for token in dialled {
                mux.update_readiness(token, Ready::WRITABLE | Ready::ERROR | Ready::HUP);
            }
            mux.update_readiness(Token(0), Ready::READABLE | Ready::WRITABLE);
            let metrics = &mut SessionMetrics::new(None);
            let result = mux.ready(session.clone(), fixture.proxy.clone(), metrics);
            let sent = &mux.frontend.socket_handler_mut().sent;
            if result != SessionResult::Continue || !sent.is_empty() {
                break;
            }
        }
        String::from_utf8_lossy(&mux.frontend.socket_handler_mut().sent).into_owned()
    }

    /// A request whose backend refuses every connection is answered 503, and that is no
    /// error of the session: it does not count in `http.errors`, however many times the
    /// dial was tried.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`
    /// (`crates/proto/src/protocol/mux/h1.rs`), log the request that ends there
    /// (`H1::Complete`) as an error.
    #[test]
    fn a_backend_that_refuses_connections_does_not_count_in_the_http_errors() {
        // Bound, so that nobody takes the port, and not listening.
        let refusing = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
            .expect("a socket must open");
        let any_port: SocketAddr = "127.0.0.1:0".parse().expect("test address must parse");
        refusing
            .bind(&any_port.into())
            .expect("a loopback port must be free");
        let address = refusing
            .local_addr()
            .ok()
            .and_then(|address| address.as_socket())
            .expect("a bound socket has an address");
        let fixture = routing_fixture();
        fixture.backends.borrow_mut().add_backend(
            H1_CLUSTER,
            Backend::new("refusing", address, None, None, None),
        );

        let sent = answer_of(
            &fixture,
            session_of_a_client(&fixture, H1_AUTHORITY, |_| ()),
        );
        assert!(sent.starts_with("HTTP/1.1 503 "), "{sent:?}");
        let count = |name| cluster_count(H1_CLUSTER, name);
        assert!(
            count(names::backend::CONNECTIONS_ERROR) > 0,
            "premise: the backend refused a connection"
        );
        assert_eq!(count(names::http::STATUS_5XX), 1, "premise: it is logged");
        assert_eq!(count(names::http::ERRORS), 0);
    }

    /// Over TLS, an HTTP/1.1 client is held to the names of the certificate that it was
    /// served, like an HTTP/2 one: a request for another `Host` is answered 421, although a
    /// frontend serves that host.
    ///
    /// TO SEE THIS RED: in `Router::route_from_request`, ask for the match only when
    /// `tls_alpn` is `h2`.
    #[test]
    fn an_http1_request_for_a_host_outside_the_certificate_is_answered_421() {
        for (certificate, status) in [(H1_AUTHORITY, 503), (H2_AUTHORITY, 421)] {
            let fixture = routing_fixture();
            let mux = session_of_a_client(&fixture, H1_AUTHORITY, |context| {
                context.tls_server_name = Some(certificate.to_owned());
                context.tls_cert_names = Some(vec![certificate.to_owned()].into());
                context.tls_alpn = Some("http/1.1");
            });
            // No backend serves the host: the request that is let through is answered 503.
            let sent = answer_of(&fixture, mux);
            assert!(
                sent.starts_with(&format!("HTTP/1.1 {status} ")),
                "{certificate}: {sent:?}"
            );
        }
    }

    /// The bytes the tests below replay.
    const REPLAYED: &[u8] = b"GET / HTTP/1.1\r\nHost: h1.backend-order.example.com\r\n\r\n";

    /// A replay is a request that no backend has taken: when the backend it is
    /// dialled to refuses the connection, it goes to the next one, like any
    /// other request, and not to a `502`.
    ///
    /// To SEE THIS RED: remove `stream.front.consumed = false;` from
    /// `Router::plan_connect`. The replay still counts as sent, to a backend
    /// that never accepted a connection.
    #[test]
    fn a_replay_whose_dial_is_refused_goes_to_the_next_backend() {
        let fixture = routing_fixture();
        let (mut router, mut context, stream_id, _peer) = attached_to_a_pooled_connection(&fixture);
        assert_eq!(
            lose_the_pooled_connection(&mut router, &mut context, stream_id, REPLAYED),
            EndStreamAction::ReplayOnFreshBackend,
            "premise: a request lost on a pooled connection is replayed"
        );

        for refused in 1..=2 {
            let plan = plan_again(&mut router, &mut context, stream_id, &fixture);
            assert!(
                matches!(plan, Ok(ConnectPlan::Dial { h2: false, .. })),
                "premise: no connection is pooled any more, got {plan:?}"
            );
            // The dial fails: the stream is where the plan left it, `Link`,
            // and its request where the replay queued it.
            let stream = &context.streams[stream_id];
            assert_eq!(
                end_stream_decision(stream),
                EndStreamAction::Reconnect,
                "refused dial {refused}: a replay that no backend took must go to another one"
            );
            assert!(
                stream.front.blocks.is_empty(),
                "refused dial {refused}: a request already serialized must not be routed again"
            );
            let buffer = stream.front.storage.buffer();
            let queued: Vec<u8> = stream
                .front
                .out
                .iter()
                .flat_map(|block| match block {
                    kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                    kawa::OutBlock::Delimiter => Vec::new(),
                })
                .collect();
            assert_eq!(
                queued, REPLAYED,
                "refused dial {refused}: the next backend must be sent the request, once"
            );
        }

        // The third backend takes the replay and closes without a response.
        let stream = &mut context.streams[stream_id];
        stream.front.consumed = true;
        assert_eq!(
            end_stream_decision(stream),
            EndStreamAction::SendDefault(502),
            "a replay lost on a dialled connection is not replayed again"
        );
    }

    /// A replay is HTTP/1.1 on the wire already. A cluster that became
    /// HTTP/2 since cannot be sent it, whether the replay is on its way from
    /// its stale upstream or waited for a dial that failed meanwhile.
    ///
    /// To SEE THIS RED: in `Router::plan_connect`, replace the condition
    /// `h2 && !stream.front.out.is_empty()` with `h2 && replaying`: the replay
    /// whose dial failed is then dialled over HTTP/2.
    #[test]
    fn a_replay_is_refused_when_its_cluster_became_http2() {
        for dial_failed in [false, true] {
            let fixture = routing_fixture();
            let (mut router, mut context, stream_id, _peer) =
                attached_to_a_pooled_connection(&fixture);
            assert_eq!(
                lose_the_pooled_connection(&mut router, &mut context, stream_id, REPLAYED),
                EndStreamAction::ReplayOnFreshBackend,
                "premise: a request lost on a pooled connection is replayed"
            );
            if dial_failed {
                let plan = plan_again(&mut router, &mut context, stream_id, &fixture);
                assert!(
                    matches!(plan, Ok(ConnectPlan::Dial { h2: false, .. })),
                    "premise: the cluster speaks HTTP/1.1 at first, got {plan:?}"
                );
            }

            let mut clusters = HashMap::new();
            clusters.insert(
                H1_CLUSTER.into(),
                Cluster {
                    cluster_id: H1_CLUSTER.to_owned(),
                    http2: Some(true),
                    ..Default::default()
                },
            );
            let view = RoutingView::new(&clusters, ListenerType::Http);
            let plan = router
                .plan_connect(stream_id, &mut context, &view)
                .map(decided);
            assert!(
                matches!(plan, Err(BackendConnectionError::ReplayRefused(_))),
                "dial_failed={dial_failed}: HTTP/1.1 bytes must not go to an HTTP/2 backend, \
                 got {plan:?}"
            );
        }
    }
}

/// [`Router::backend_from_request`] against the embedder's real selector.
///
/// Question 12 of [#1340](https://github.com/sozu-proxy/sozu/issues/1340)
/// replaced the proxy handle this function took with a backend-set capability,
/// now a [`BackendSelector`] (#1684); it had no test before that change. Each
/// fixture owns its own `BackendMap` and `BackendRegistry`, so nothing here
/// depends on a proxy, a listener or a session — and, since selection no
/// longer dials, on any socket.
#[cfg(test)]
mod backend_selector_tests {
    use std::{
        cell::RefCell,
        net::SocketAddr,
        time::{Duration, Instant},
    };

    use sozu_command::proto::command::{LoadBalancingAlgorithms, LoadMetric};

    use crate::{
        backends::{Backend, BackendMap},
        over_mio::Router,
        protocol::{
            http::editor::HttpContext,
            mux::{BackendChange, BackendDelta, BackendId, BackendRegistry, RegistrySelector},
        },
        retry::{RetryAction, RetryPolicy},
    };

    const CLUSTER: &str = "cluster-1340-q12";
    const STICKY_B: &str = "sticky-b";

    /// Two backends under `policy` on connections. The addresses are never
    /// dialled: a caller of the selector reserves, and connects.
    /// `LeastLoaded` is the default because round-robin would alternate
    /// whatever the counters said, and a test that passes without reading the
    /// load observes nothing.
    struct Fixture {
        backends: RefCell<BackendMap>,
        registry: BackendRegistry,
        router: Router,
        now: Instant,
    }

    fn fixture_with(policy: LoadBalancingAlgorithms) -> Fixture {
        let now = Instant::now();
        let address = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let mut backends = BackendMap::with_seed(0x1684);
        backends.set_load_balancing_policy_for_cluster(
            CLUSTER,
            policy,
            Some(LoadMetric::Connections),
        );
        backends.add_backend(
            CLUSTER,
            Backend::new_at("backend-a", address(9501), None, None, None, now),
        );
        backends.add_backend(
            CLUSTER,
            Backend::new_at(
                "backend-b",
                address(9502),
                Some(STICKY_B.to_owned()),
                None,
                None,
                now,
            ),
        );
        Fixture {
            backends: RefCell::new(backends),
            registry: BackendRegistry::default(),
            router: Router::new(Duration::from_secs(10), Duration::from_secs(10)),
            now,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(LoadBalancingAlgorithms::LeastLoaded)
    }

    fn request(cookie: Option<&str>) -> HttpContext {
        let mut context = HttpContext::new(
            rusty_ulid::Ulid::generate(),
            rusty_ulid::Ulid::generate(),
            crate::Protocol::HTTP,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
            None,
            "SOZUBALANCEID".to_owned(),
            "Sozu-Id".to_owned(),
            false,
            false,
        );
        context.sticky_session_found = cookie.map(ToOwned::to_owned);
        context
    }

    impl Fixture {
        fn select(&mut self, should_stick: bool, context: &mut HttpContext) -> BackendId {
            let mut backends = self.backends.borrow_mut();
            let mut selector = RegistrySelector {
                backends: &mut backends,
                registry: &mut self.registry,
                router: &self.router,
                h2: false,
                now: self.now,
                exclude: &[],
            };
            let backend = self
                .router
                .backend_from_request(CLUSTER, should_stick, context, &mut selector)
                .expect("a cluster with two available backends must select");
            assert_eq!(
                context.backend_id.as_deref(),
                Some(&*backend.backend_id),
                "the request must be stamped with the backend it was reserved on"
            );
            // No connection is open here, so the request needs a new one.
            let chosen = self.registry.handle(&backend);
            let chosen = chosen.expect("an id this fixture minted must resolve");
            backends
                .reserve_chosen(CLUSTER, chosen)
                .expect("a backend that was chosen takes a connection");
            backend
        }

        fn backend(&self, id: &BackendId) -> std::cell::Ref<'_, Backend> {
            self.registry
                .handle(id)
                .expect("an id this fixture minted must resolve")
                .borrow()
        }

        fn active_connections(&self, backend: &BackendId) -> usize {
            self.backend(backend).active_connections
        }
    }

    /// Two streams linking in one pass must spread under `LeastLoaded`, and
    /// no dial happens in between.
    ///
    /// The second selection reads `active_connections`, which only the
    /// reservation behind the first one can have raised: nothing here connects, and no
    /// delta drain runs. So this holds only if a request that opens a connection
    /// reserves it before the next selection (`Mux::connect_to_backend`, #1684).
    /// Counting the connection once it is dialled would send both streams to
    /// `backend-a`.
    ///
    /// TO SEE THIS RED: make `Backend::reserve_connection` return `Ok(())`
    /// without calling `inc_connections`.
    #[test]
    fn a_second_selection_observes_the_first_selections_reservation() {
        let mut fixture = fixture();

        let first = fixture.select(false, &mut request(None));
        let second = fixture.select(false, &mut request(None));

        assert_eq!(
            &*first.backend_id, "backend-a",
            "with both backends idle the first minimum wins"
        );
        assert_ne!(
            first.backend_id,
            second.backend_id,
            "the second selection landed on the first one's backend: the first \
             selection did not reserve its connection \
             (first={} active={}, second={} active={})",
            first.backend_id,
            fixture.active_connections(&first),
            second.backend_id,
            fixture.active_connections(&second),
        );
        assert_eq!(
            (
                fixture.active_connections(&first),
                fixture.active_connections(&second)
            ),
            (1, 1),
            "each selection must reserve exactly one connection on the backend it chose"
        );
    }

    /// #1684: power-of-two-choices weighs every reservation too.
    ///
    /// With two backends the sample is the whole set, so each selection must
    /// take the one with fewer reserved connections, and a tie resolves by
    /// coin flip. Over any run of selections the two counts therefore never
    /// drift more than one apart, and together they count every selection.
    ///
    /// TO SEE THIS RED: make `Backend::reserve_connection` return `Ok(())`
    /// without calling `inc_connections`; nothing is reserved and the total
    /// stays at zero.
    #[test]
    fn power_of_two_weighs_every_reservation() {
        const SELECTIONS: usize = 64;
        let mut fixture = fixture_with(LoadBalancingAlgorithms::PowerOfTwo);
        let first = fixture.select(false, &mut request(None));
        let mut ids = vec![first];
        for selections in 2..=SELECTIONS {
            let before: Vec<usize> = ids
                .iter()
                .map(|id| fixture.active_connections(id))
                .collect();
            let picked = fixture.select(false, &mut request(None));
            if !ids.iter().any(|id| id.backend_id == picked.backend_id) {
                ids.push(picked.clone());
            }
            let loads: Vec<usize> = ids
                .iter()
                .map(|id| fixture.active_connections(id))
                .collect();
            assert_eq!(
                loads.iter().sum::<usize>(),
                selections,
                "{selections} selections must hold {selections} reservations, got {loads:?}"
            );
            if ids.len() == 2 {
                let (low, high) = (loads[0].min(loads[1]), loads[0].max(loads[1]));
                assert!(
                    high - low <= 1,
                    "power-of-two let the reservations drift apart: {loads:?} (before {before:?})"
                );
            }
        }
        assert_eq!(ids.len(), 2, "both backends must be used");
    }

    /// #1684: a dial whose `connect(2)` fails releases its reservation and
    /// records the failure, once the ledger is drained.
    ///
    /// TO SEE THIS RED: drop `self.dec_connections()` from
    /// `Backend::release_failed_dial`; the reservation then outlives the
    /// failed dial.
    #[test]
    fn a_failed_dial_releases_its_reservation_and_records_the_failure() {
        let mut fixture = fixture();
        let backend = fixture.select(false, &mut request(None));
        assert_eq!(
            fixture.active_connections(&backend),
            1,
            "selection reserves"
        );

        let mut deltas = vec![BackendDelta {
            slot: backend.slot(),
            change: BackendChange::DialFailed(fixture.now),
        }];
        fixture.registry.apply_all(&mut deltas, &fixture.backends);

        assert!(deltas.is_empty(), "the drain empties the ledger");
        let released = fixture.backend(&backend);
        assert_eq!(
            released.active_connections, 0,
            "a failed dial must release the reservation selection took"
        );
        assert_eq!(released.failures, 1, "a failed dial must count one failure");
        assert_eq!(
            released.retry_policy.can_try(fixture.now),
            Some(RetryAction::WAIT),
            "a failed dial must arm the backoff at the instant it failed"
        );
    }

    /// A cookie pins the request only when its frontend sticks.
    ///
    /// The call this replaced matched on `(frontend_should_stick, cookie)`
    /// and sent `(false, Some(_))` to the load balancer; the selector now takes
    /// an [`super::Affinity`] built by the caller, so that arm is the one a
    /// signature change could flip without a compile error.
    #[test]
    fn a_cookie_pins_only_a_frontend_that_sticks() {
        let mut unpinned = fixture();
        let mut context = request(Some(STICKY_B));
        let backend = unpinned.select(false, &mut context);
        assert_eq!(
            &*backend.backend_id, "backend-a",
            "a frontend that does not stick must ignore the client's cookie"
        );
        assert_eq!(
            context.sticky_session, None,
            "a frontend that does not stick must not answer with a cookie"
        );

        let mut pinned = fixture();
        let mut context = request(Some(STICKY_B));
        let backend = pinned.select(true, &mut context);
        assert_eq!(
            &*backend.backend_id, "backend-b",
            "a sticky frontend must follow the cookie to its backend"
        );
        assert_eq!(context.sticky_session.as_deref(), Some(STICKY_B));
        assert_eq!(
            pinned.active_connections(&backend),
            1,
            "a sticky selection reserves like any other"
        );

        let mut fallback = fixture();
        let mut context = request(None);
        let backend = fallback.select(true, &mut context);
        assert_eq!(
            context.sticky_session.as_deref(),
            Some(&*backend.backend_id),
            "a sticky frontend with no cookie answers with the chosen \
             backend's id when it has no sticky id of its own"
        );
    }

    /// The cookie a sticky frontend answers with brings the client back to
    /// the backend that got its first request, whether that backend has a
    /// sticky id of its own or is named by its backend id.
    ///
    /// TO SEE THIS RED: compare the cookie with `sticky_id` alone in
    /// `BackendList::find_sticky` (`crates/proto/src/backends.rs`).
    #[test]
    fn the_cookie_of_a_response_brings_the_client_back_to_its_backend() {
        let mut fixture = fixture_with(LoadBalancingAlgorithms::RoundRobin);
        let mut seen = Vec::new();
        for _ in 0..2 {
            let mut first = request(None);
            let chosen = fixture.select(true, &mut first);
            let cookie = first
                .sticky_session
                .expect("a sticky frontend answers with a cookie");
            // One selection more would move round-robin to the other backend.
            for _ in 0..3 {
                let mut next = request(Some(&cookie));
                let again = fixture.select(true, &mut next);
                assert_eq!(again.backend_id, chosen.backend_id, "cookie {cookie:?}");
                assert_eq!(next.sticky_session.as_deref(), Some(cookie.as_str()));
            }
            seen.push(cookie);
        }
        seen.sort();
        assert_eq!(
            seen,
            ["backend-a", STICKY_B],
            "premise: one backend of each kind was chosen"
        );
    }

    /// [`fixture`] under `HRW`, the policy that reads the affinity key.
    fn hrw_fixture() -> Fixture {
        fixture_with(LoadBalancingAlgorithms::Hrw)
    }

    /// A request whose `plan_connect` derived `key`.
    fn keyed_request(cookie: Option<&str>, key: u64) -> HttpContext {
        let mut context = request(cookie);
        context.affinity_key = Some(key);
        context
    }

    /// #524: the key a request carries reaches the load balancer, so `HRW`
    /// sends one key to one backend selection after selection.
    ///
    /// TO SEE THIS RED: pass `None` instead of `context.affinity_key` to
    /// `BackendSelector::select` in `Router::backend_from_request`;
    /// `HRW` then round-robins and the second selection of each key lands on
    /// the other backend.
    #[test]
    fn a_keyed_request_stays_on_one_backend_under_hrw() {
        let mut fixture = hrw_fixture();
        for key in 0..16u64 {
            let first = fixture.select(false, &mut keyed_request(None, key));
            for _ in 0..3 {
                let again = fixture.select(false, &mut keyed_request(None, key));
                assert_eq!(
                    again.backend_id, first.backend_id,
                    "key {key} must stay on one backend under HRW"
                );
            }
        }
    }

    /// #524: a sticky cookie naming a live backend wins over the key; the key
    /// only decides where a request the cookie did not pin lands.
    #[test]
    fn a_sticky_cookie_wins_over_the_affinity_key() {
        let mut fixture = hrw_fixture();
        let key = (0..64u64)
            .find(|&key| {
                &*fixture
                    .select(false, &mut keyed_request(None, key))
                    .backend_id
                    == "backend-a"
            })
            .expect("HRW sends some of 64 keys to each of two backends");

        let mut context = keyed_request(Some(STICKY_B), key);
        let backend = fixture.select(true, &mut context);
        assert_eq!(
            &*backend.backend_id, "backend-b",
            "the cookie must pin the request whatever its key says"
        );

        let mut context = keyed_request(None, key);
        let backend = fixture.select(true, &mut context);
        assert_eq!(
            &*backend.backend_id, "backend-a",
            "without a cookie a sticky frontend follows the key"
        );
    }

    /// #1579: stamping a selected backend onto the request allocates nothing.
    ///
    /// `Router::backend_from_request` runs once per backend dial and writes
    /// the chosen backend's id into `HttpContext::backend_id`. The id arrives
    /// as the `Rc<str>` of the selected `BackendId`, so the stamp is a
    /// reference-count increment. The selector is a stub that always answers
    /// one id, so the count covers the router's own work and not the load
    /// balancer. It needs no socket: a selector does not dial (#1684).
    ///
    /// TO SEE THIS RED: stamp `Some(selected.backend.backend_id.to_string().into())`
    /// instead of the `Rc` clone; the assertion then reports two allocations
    /// per dial.
    #[test]
    fn stamping_a_dialled_backend_allocates_nothing() {
        use std::hint::black_box;

        use super::{Affinity, BackendSelector, SelectedBackend};
        use crate::{backends::BackendError, test_allocations::allocations};

        const DIALS: usize = 64;

        /// Always answers `backend`, minted as a simulator would mint it.
        struct StubSelector {
            backend: BackendId,
        }

        impl BackendSelector for StubSelector {
            fn select(
                &mut self,
                _cluster_id: &str,
                _affinity: Affinity<'_>,
                _key: Option<u64>,
            ) -> Result<SelectedBackend, BackendError> {
                Ok(SelectedBackend {
                    backend: self.backend.clone(),
                    sticky_session: None,
                })
            }
        }

        let mut selector = StubSelector {
            backend: BackendId::new(
                0,
                std::rc::Rc::from("stamped-backend"),
                SocketAddr::from(([127, 0, 0, 1], 9503)),
            ),
        };
        let router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let mut context = request(None);

        // Warm-up: the first stamp fills the slot the later ones overwrite.
        drop(
            router
                .backend_from_request(CLUSTER, false, &mut context, &mut selector)
                .expect("the stub selector always selects"),
        );
        let mut allocated = 0;
        for _ in 0..DIALS {
            let before = allocations();
            let selected = router.backend_from_request(
                black_box(CLUSTER),
                false,
                black_box(&mut context),
                &mut selector,
            );
            allocated += allocations() - before;
            drop(selected.expect("the stub selector always selects"));
        }

        assert_eq!(context.backend_id.as_deref(), Some("stamped-backend"));
        assert_eq!(
            allocated, 0,
            "{DIALS} dials made {allocated} heap allocations stamping the \
             backend onto the request, expected none"
        );
    }
}

/// [`affinity_key`]: which request bytes key `HRW` and `MAGLEV`, and that
/// deriving the key costs no allocation (#524).
#[cfg(test)]
mod affinity_key_tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use sozu_command::proto::command::{Cluster, LoadBalancingAlgorithms};

    use super::{StickyCookie, affinity_key};
    use crate::{
        load_balancing::{affinity_key_from_ip, affinity_key_from_value},
        pool::Pool,
        protocol::mux::GenericHttpStream,
    };

    /// A listener sticky cookie the requests below do not carry.
    const NO_STICKY: StickyCookie<'static> = StickyCookie {
        name: "SOZUBALANCEID",
        value: None,
    };

    const CLIENT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 40_000);

    /// A request kawa parsed from `request`, on its own pool buffer.
    fn parsed(pool: &mut Pool, request: &[u8]) -> GenericHttpStream {
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Request,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..request.len()].copy_from_slice(request);
        kawa.storage.fill(request.len());
        kawa::h1::parse(&mut kawa, &mut kawa::h1::NoCallbacks);
        assert!(kawa.is_main_phase(), "premise: the request must parse");
        kawa
    }

    fn cluster(
        policy: LoadBalancingAlgorithms,
        header: Option<&str>,
        cookie: Option<&str>,
    ) -> Cluster {
        Cluster {
            cluster_id: "affinity".to_owned(),
            load_balancing: policy as i32,
            affinity_header: header.map(ToOwned::to_owned),
            affinity_cookie: cookie.map(ToOwned::to_owned),
            ..Default::default()
        }
    }

    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\nx-tenant: acme\r\n\
        Cookie: theme=dark; tenant=globex\r\nX-Empty: \r\n\r\n";

    /// Only `HRW`, `MAGLEV` and a sharded cluster read a key; every other
    /// cluster gets `None`, pays nothing and selects exactly as before.
    ///
    /// TO SEE THIS RED: drop the `shard_percent` arm of
    /// `cluster_reads_affinity_key`; the sharded round-robin cluster then
    /// derives no key and is silently not sharded.
    #[test]
    fn only_hrw_maglev_and_sharded_clusters_derive_a_key() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let front = parsed(&mut pool, REQUEST);
        for policy in [
            LoadBalancingAlgorithms::RoundRobin,
            LoadBalancingAlgorithms::Random,
            LoadBalancingAlgorithms::LeastLoaded,
            LoadBalancingAlgorithms::PowerOfTwo,
        ] {
            assert_eq!(
                affinity_key(
                    &cluster(policy, Some("X-Tenant"), None),
                    &front,
                    Some(CLIENT),
                    NO_STICKY
                ),
                None,
                "{policy:?} does not read a key"
            );
        }
        // #524: a sharded cluster reads the key under any policy, to rank
        // the client's shard by.
        let sharded_round_robin = Cluster {
            shard_percent: Some(25),
            ..cluster(LoadBalancingAlgorithms::RoundRobin, None, None)
        };
        assert_eq!(
            affinity_key(&sharded_round_robin, &front, Some(CLIENT), NO_STICKY),
            Some(affinity_key_from_ip(CLIENT.ip())),
            "a sharded cluster derives a key whatever its policy"
        );
        for policy in [
            LoadBalancingAlgorithms::Hrw,
            LoadBalancingAlgorithms::Maglev,
        ] {
            assert_eq!(
                affinity_key(
                    &cluster(policy, None, None),
                    &front,
                    Some(CLIENT),
                    NO_STICKY
                ),
                Some(affinity_key_from_ip(CLIENT.ip())),
                "{policy:?} keys on the source IP by default"
            );
        }
    }

    /// The configured header keys the request, its name matched without
    /// regard to case; a header the request lacks, or carries empty, falls
    /// back to the source IP; with no source address either there is no key.
    #[test]
    fn a_configured_header_keys_the_request_and_the_source_ip_is_the_fallback() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let front = parsed(&mut pool, REQUEST);
        let hrw = LoadBalancingAlgorithms::Hrw;
        assert_eq!(
            affinity_key(
                &cluster(hrw, Some("X-Tenant"), None),
                &front,
                Some(CLIENT),
                NO_STICKY
            ),
            Some(affinity_key_from_value(b"acme"))
        );
        assert_eq!(
            affinity_key(
                &cluster(hrw, Some("X-Absent"), None),
                &front,
                Some(CLIENT),
                NO_STICKY
            ),
            Some(affinity_key_from_ip(CLIENT.ip()))
        );
        assert_eq!(
            affinity_key(
                &cluster(hrw, Some("X-Empty"), None),
                &front,
                Some(CLIENT),
                NO_STICKY
            ),
            Some(affinity_key_from_ip(CLIENT.ip())),
            "an empty value keys nothing and falls back to the source IP"
        );
        assert_eq!(
            affinity_key(
                &cluster(hrw, Some("X-Absent"), None),
                &front,
                None,
                NO_STICKY
            ),
            None,
            "no header and no source address: no key, and the policy round-robins"
        );
    }

    /// A trailer field keys nothing, even when the whole request is in the
    /// buffer: the client would otherwise move between two backends with the
    /// way its bytes are split (RFC 9110 §6.5.1).
    ///
    /// TO SEE THIS RED: have `Kawa::header`
    /// (`crates/kawa/src/storage/repr.rs`) look at every block.
    #[test]
    fn a_trailer_field_does_not_key_the_request() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let front = parsed(
            &mut pool,
            b"POST / HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n\
            1\r\na\r\n0\r\nX-Tenant: acme\r\n\r\n",
        );
        assert!(front.is_terminated(), "premise: the trailers are there too");
        assert_eq!(
            affinity_key(
                &cluster(LoadBalancingAlgorithms::Hrw, Some("X-Tenant"), None),
                &front,
                Some(CLIENT),
                NO_STICKY
            ),
            Some(affinity_key_from_ip(CLIENT.ip()))
        );
    }

    /// The configured cookie keys the request, its name matched exactly
    /// (RFC 6265 cookie names are case-sensitive).
    #[test]
    fn a_configured_cookie_keys_the_request() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let front = parsed(&mut pool, REQUEST);
        let maglev = LoadBalancingAlgorithms::Maglev;
        assert_eq!(
            affinity_key(
                &cluster(maglev, None, Some("tenant")),
                &front,
                Some(CLIENT),
                NO_STICKY
            ),
            Some(affinity_key_from_value(b"globex"))
        );
        assert_eq!(
            affinity_key(
                &cluster(maglev, None, Some("Tenant")),
                &front,
                Some(CLIENT),
                NO_STICKY
            ),
            Some(affinity_key_from_ip(CLIENT.ip())),
            "a cookie name differing in case is another cookie"
        );
    }

    /// #524: deriving the key allocates nothing: the header blocks and the
    /// cookie jar are read where they lie and hashed in place.
    ///
    /// TO SEE THIS RED: copy the value out before hashing it in
    /// `affinity_key`, e.g. `affinity_key_from_value(&value.to_vec())`; each
    /// derivation then makes one allocation.
    #[test]
    fn deriving_an_affinity_key_allocates_nothing() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        const DERIVATIONS: usize = 64;
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let front = parsed(&mut pool, REQUEST);
        let clusters = [
            cluster(LoadBalancingAlgorithms::Hrw, None, None),
            cluster(LoadBalancingAlgorithms::Hrw, Some("X-Tenant"), None),
            cluster(LoadBalancingAlgorithms::Maglev, None, Some("tenant")),
            cluster(LoadBalancingAlgorithms::Maglev, Some("X-Absent"), None),
        ];
        let mut allocated = 0;
        for cluster in &clusters {
            for _ in 0..DERIVATIONS {
                let before = allocations();
                let key = affinity_key(
                    black_box(cluster),
                    black_box(&front),
                    Some(CLIENT),
                    NO_STICKY,
                );
                allocated += allocations() - before;
                assert!(key.is_some());
            }
        }
        assert_eq!(
            allocated,
            0,
            "{} derivations made {allocated} heap allocations, expected none",
            DERIVATIONS * clusters.len()
        );
    }

    /// A cluster keying on the listener's own sticky-session cookie reads the
    /// value captured before that cookie was elided from the jar; without the
    /// capture it would never find the cookie and always fall back to the
    /// source IP.
    ///
    /// TO SEE THIS RED: drop the sticky-name arm of `affinity_key`, so the
    /// lookup reads only the jar.
    #[test]
    fn an_affinity_cookie_named_like_the_sticky_cookie_reads_its_captured_value() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        // The sticky cookie is already gone from the jar, as
        // `on_request_headers` leaves it.
        let front = parsed(&mut pool, REQUEST);
        let hrw = cluster(LoadBalancingAlgorithms::Hrw, None, Some("SOZUBALANCEID"));
        assert_eq!(
            affinity_key(
                &hrw,
                &front,
                Some(CLIENT),
                StickyCookie {
                    name: "SOZUBALANCEID",
                    value: Some("backend-7"),
                },
            ),
            Some(affinity_key_from_value(b"backend-7"))
        );
        assert_eq!(
            affinity_key(&hrw, &front, Some(CLIENT), NO_STICKY),
            Some(affinity_key_from_ip(CLIENT.ip())),
            "no sticky cookie on the request: the source IP keys it"
        );
    }
}

#[cfg(test)]
mod upgrade_request_tests {
    use std::rc::Rc;

    use super::{FrontRequestHeaders, apply_request_rewrites_and_headers};
    use crate::{
        Protocol,
        pool::Pool,
        protocol::{
            http::editor::{HeaderEditMode, HttpContext},
            mux::GenericHttpStream,
        },
        router::{HeaderEdit, RequestHeaders},
    };

    const UPGRADE_REQUEST: &[u8] =
        b"GET /ws HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
    const PLAIN_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";

    /// `request` parsed through `HttpContext::on_request_headers`, as the
    /// H1 frontend parses it, with the context that recorded it.
    pub(super) fn parsed(pool: &mut Pool, request: &[u8]) -> (GenericHttpStream, HttpContext) {
        let (kawa, context) = parse(pool, request);
        assert!(kawa.is_main_phase(), "premise: the request must parse");
        (kawa, context)
    }

    /// `request` run through `kawa::h1::parse` and so through
    /// `HttpContext::on_request_headers`, as the H1 frontend runs it,
    /// whether the request parses or is refused.
    pub(super) fn parse(pool: &mut Pool, request: &[u8]) -> (GenericHttpStream, HttpContext) {
        let mut context = HttpContext::new(
            rusty_ulid::Ulid::generate(),
            rusty_ulid::Ulid::generate(),
            Protocol::HTTP,
            "127.0.0.1:80"
                .parse()
                .expect("test public address must parse"),
            None,
            "SOZUBALANCEID".to_owned(),
            "Sozu-Id".to_owned(),
            false,
            false,
        );
        let mut kawa: GenericHttpStream = kawa::Kawa::new(
            kawa::Kind::Request,
            kawa::Buffer::new(
                pool.checkout()
                    .expect("the test pool must hand out a buffer"),
            ),
        );
        kawa.storage.space()[..request.len()].copy_from_slice(request);
        kawa.storage.fill(request.len());
        kawa::h1::parse(&mut kawa, &mut context);
        (kawa, context)
    }

    pub(super) fn edit(key: &str, val: &str) -> HeaderEdit {
        HeaderEdit {
            key: Rc::from(key.as_bytes()),
            val: Rc::from(val.as_bytes()),
            mode: HeaderEditMode::Append,
        }
    }

    /// The head lines of `kawa`, lower-cased, serialised the way
    /// `ConnectionH1::poll_write_target` (`crates/proto/src/protocol/mux/h1.rs`) sends them.
    fn forwarded_lines(kawa: &mut GenericHttpStream) -> Vec<String> {
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        let wire = String::from_utf8(bytes).expect("the serialised request must be UTF-8");
        let (head, _) = wire
            .split_once("\r\n\r\n")
            .expect("the head ends with an empty line");
        head.split("\r\n").map(str::to_ascii_lowercase).collect()
    }

    /// The forwarded lines of the field `name`.
    fn field<'a>(lines: &'a [String], name: &str) -> Vec<&'a str> {
        lines
            .iter()
            .filter(|line| line.starts_with(&format!("{name}:")))
            .map(String::as_str)
            .collect()
    }

    /// A client that names an operator's request edit in `Connection` cannot
    /// have the next hop delete it: its own field goes with the nomination
    /// in `HttpContext::on_request_headers`
    /// (`crates/proto/src/protocol/kawa_h1/editor.rs`), the edit is added after it,
    /// and the forwarded `Connection` no longer names it (RFC 9110 §7.6.1).
    ///
    /// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call
    /// from `HttpContext::on_request_headers`: the client's value and its
    /// nomination are forwarded beside the edit.
    #[test]
    fn an_operator_request_edit_named_by_the_client_is_still_forwarded() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let (mut kawa, mut context) = parsed(
            &mut pool,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive, X-Edge-Verified\r\nX-Edge-Verified: forged\r\n\r\n",
        );
        apply_request_rewrites_and_headers(
            &mut kawa,
            &mut context,
            None,
            None,
            &[edit("X-Edge-Verified", "sozu-edge")],
        );
        let lines = forwarded_lines(&mut kawa);
        assert_eq!(
            field(&lines, "x-edge-verified"),
            ["x-edge-verified: sozu-edge"],
            "only the operator's value is forwarded, got {lines:?}"
        );
        assert_eq!(
            field(&lines, "connection"),
            ["connection: keep-alive"],
            "the forwarded Connection names no field, got {lines:?}"
        );
    }

    /// The router evaluates a frontend's header predicates on the request
    /// the backend receives (`FrontRequestHeaders`): the client's
    /// nominations are removed before routing, so a field the backend never
    /// sees cannot choose its frontend either.
    ///
    /// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call
    /// from `HttpContext::on_request_headers`: the predicate reads
    /// `X-Canary`.
    #[test]
    fn a_header_predicate_reads_the_fields_the_backend_receives() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let (mut kawa, _context) = parsed(
            &mut pool,
            b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: X-Canary\r\nX-Canary: 1\r\nX-Tenant: acme\r\n\r\n",
        );
        let routed = FrontRequestHeaders(&kawa);
        let seen_by_router = (
            routed.header(b"X-Canary").is_some(),
            routed.header(b"X-Tenant").map(<[u8]>::to_vec),
        );
        let lines = forwarded_lines(&mut kawa);
        let seen_by_backend = (
            !field(&lines, "x-canary").is_empty(),
            field(&lines, "x-tenant")
                .first()
                .map(|line| line.as_bytes()["x-tenant: ".len()..].to_vec()),
        );
        assert_eq!(seen_by_router, (false, Some(b"acme".to_vec())));
        assert_eq!(seen_by_router, seen_by_backend, "got {lines:?}");
    }

    /// A header predicate reads the head alone: a trailer field satisfies
    /// none, whether it is still to come or already queued behind the body. A
    /// proxy in front of Sōzu that removes `X-Canary` from its clients'
    /// headers may forward it in their trailers (RFC 9110 §6.5.1).
    ///
    /// TO SEE THIS RED: have `Kawa::header`
    /// (`crates/kawa/src/storage/repr.rs`) look at every block; the request
    /// that came in one read then carries `X-Canary`.
    #[test]
    fn a_header_predicate_does_not_read_the_trailers() {
        const HEAD: &str = "POST / HTTP/1.1\r\nHost: example.com\r\n\
            Transfer-Encoding: chunked\r\nX-Tenant: acme\r\n\r\n1\r\na\r\n";
        const TRAILERS: &str = "0\r\nX-Canary: 1\r\nX-Tenant: globex\r\n\r\n";
        for (label, request) in [
            ("before the trailers", HEAD.to_owned()),
            ("with the trailers", format!("{HEAD}{TRAILERS}")),
        ] {
            let mut pool = Pool::with_capacity(1, 1, 4096);
            let (kawa, _context) = parsed(&mut pool, request.as_bytes());
            let routed = FrontRequestHeaders(&kawa);
            assert_eq!(routed.header(b"X-Canary"), None, "{label}");
            assert_eq!(
                routed.header(b"X-Tenant"),
                Some(b"acme".as_slice()),
                "{label}"
            );
        }
    }

    /// The upgrade fact a backend 101 is judged against describes the
    /// request the backend receives, operator request-header edits
    /// included: an edit that deletes `Upgrade` or `Connection` withdraws
    /// the upgrade, and edits that add both ask for one.
    ///
    /// TO SEE THIS RED: drop the `HttpContext::record_sent_request`
    /// re-read at the end of `apply_request_rewrites_and_headers`; the
    /// deletions keep the callback's `true` and the additions its `false`.
    #[test]
    fn operator_request_edits_decide_whether_an_upgrade_was_requested() {
        for (label, deleted) in [
            ("Upgrade deleted", "Upgrade"),
            ("Connection deleted", "connection"),
        ] {
            let mut pool = Pool::with_capacity(1, 1, 4096);
            let (mut kawa, mut context) = parsed(&mut pool, UPGRADE_REQUEST);
            assert!(context.upgrade_requested, "{label}: premise");
            apply_request_rewrites_and_headers(
                &mut kawa,
                &mut context,
                None,
                None,
                &[edit(deleted, "")],
            );
            assert!(
                !context.upgrade_requested,
                "{label}: the forwarded request no longer asks for an upgrade"
            );
        }

        let mut pool = Pool::with_capacity(1, 1, 4096);
        let (mut kawa, mut context) = parsed(&mut pool, PLAIN_REQUEST);
        assert!(!context.upgrade_requested, "premise");
        apply_request_rewrites_and_headers(
            &mut kawa,
            &mut context,
            None,
            None,
            &[edit("Upgrade", "websocket"), edit("Connection", "upgrade")],
        );
        assert!(
            context.upgrade_requested,
            "the forwarded request asks for the upgrade the operator added"
        );

        // An edit that touches neither field leaves the fact alone.
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let (mut kawa, mut context) = parsed(&mut pool, UPGRADE_REQUEST);
        apply_request_rewrites_and_headers(
            &mut kawa,
            &mut context,
            None,
            None,
            &[edit("X-Tenant", "acme")],
        );
        assert!(
            context.upgrade_requested,
            "an unrelated edit keeps the upgrade"
        );
    }

    /// The close behind an upgrade that has a body
    /// (`HttpContext::upgrade_closes_backend`) follows the edits of the operator
    /// too, and is announced in the head, which is closed by then. The backend
    /// connection closes when, and only when, the request that leaves says so.
    ///
    /// TO SEE THIS RED: drop the `HttpContext::record_sent_request`
    /// re-read at the end of `apply_request_rewrites_and_headers`; have
    /// `record_upgrade_request` forget the close it announced, or keep it
    /// whatever the edits left; or have
    /// `kawa::h1::connection::merge_connection_options_into_close` push its line
    /// behind the last block.
    #[test]
    fn operator_request_edits_decide_whether_an_upgrade_closes_the_backend() {
        const POST: &str = "POST / HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n";
        const UPGRADE: &str = "Upgrade: websocket\r\nConnection: Upgrade\r\n";
        for (fields, edits, connection) in [
            (UPGRADE, vec![edit("X-Tenant", "acme")], "upgrade, close"),
            (
                UPGRADE,
                vec![edit("Connection", ""), edit("Connection", "upgrade")],
                "upgrade, close",
            ),
            (
                "",
                vec![edit("Upgrade", "websocket"), edit("Connection", "upgrade")],
                "upgrade, close",
            ),
            // The close was announced before the edit, and still is.
            (UPGRADE, vec![edit("Upgrade", "")], "upgrade, close"),
            (UPGRADE, vec![edit("Connection", "")], ""),
        ] {
            let mut pool = Pool::with_capacity(1, 1, 4096);
            let request = format!("{POST}{fields}\r\nhello");
            let (mut kawa, mut context) = parsed(&mut pool, request.as_bytes());
            assert_eq!(
                context.upgrade_closes_backend,
                !fields.is_empty(),
                "premise"
            );
            apply_request_rewrites_and_headers(&mut kawa, &mut context, None, None, &edits);
            let closes = !connection.is_empty();
            assert_eq!(
                context.upgrade_closes_backend, closes,
                "{fields:?} {edits:?}"
            );
            let expected = closes.then(|| format!("connection: {connection}"));
            let lines = forwarded_lines(&mut kawa);
            assert_eq!(
                field(&lines, "connection"),
                expected.iter().collect::<Vec<_>>(),
                "{fields:?} {edits:?}: {lines:?}"
            );
        }
    }

    /// What lets the backend close, and what authenticates its connection, is what the
    /// backend is sent, after the edits of the operator.
    ///
    /// TO SEE THIS RED: drop the `HttpContext::record_sent_request` re-read at the end
    /// of `apply_request_rewrites_and_headers`, or have it add to what it recorded
    /// before the edits.
    #[test]
    fn operator_request_edits_decide_what_ties_or_closes_the_backend_connection() {
        const NTLM: &str = "Authorization: NTLM abc\r\n";
        const CLOSE: &str = "Connection: close\r\n";
        // (fields, edits, the backend may close, the connection is authenticated)
        for (fields, edits, may_close, authenticates) in [
            ("", vec![edit("X-Tenant", "acme")], false, false),
            (NTLM, vec![edit("X-Tenant", "acme")], false, true),
            (NTLM, vec![edit("Authorization", "")], false, false),
            (
                NTLM,
                vec![
                    edit("Authorization", ""),
                    edit("Authorization", "Basic abc"),
                ],
                false,
                false,
            ),
            (
                "",
                vec![edit("Authorization", "Negotiate abc")],
                false,
                true,
            ),
            (CLOSE, vec![edit("X-Tenant", "acme")], true, false),
            (CLOSE, vec![edit("Connection", "")], false, false),
            ("", vec![edit("Connection", "close")], true, false),
        ] {
            let mut pool = Pool::with_capacity(1, 1, 4096);
            let request = format!("GET / HTTP/1.1\r\nHost: example.com\r\n{fields}\r\n");
            let (mut kawa, mut context) = parsed(&mut pool, request.as_bytes());
            assert_eq!(
                (context.backend_may_close, context.authenticates_connection),
                (fields == CLOSE, fields == NTLM),
                "premise"
            );
            apply_request_rewrites_and_headers(&mut kawa, &mut context, None, None, &edits);
            assert_eq!(
                (context.backend_may_close, context.authenticates_connection),
                (may_close, authenticates),
                "{fields:?} {edits:?}"
            );
        }
    }

    /// An operator edit that replaces the protocols `Upgrade` offers also
    /// replaces the offer a backend 101 is judged against
    /// (`HttpContext::upgrade_offer`): the 101 must name what the backend
    /// was offered, not what the client sent (RFC 9110 §7.8).
    ///
    /// TO SEE THIS RED: set only `HttpContext::upgrade_requested` in the
    /// re-read at the end of `apply_request_rewrites_and_headers`, keeping
    /// the client's offer; both rows flip.
    #[test]
    fn an_operator_edit_that_replaces_the_offer_decides_which_101_is_forwarded() {
        for (label, answered, forwarded) in [
            ("the protocol the edit offers", "chat", true),
            ("the protocol the edit withdrew", "websocket", false),
        ] {
            let mut pool = Pool::with_capacity(2, 2, 4096);
            let (mut kawa, mut context) = parsed(&mut pool, UPGRADE_REQUEST);
            apply_request_rewrites_and_headers(
                &mut kawa,
                &mut context,
                None,
                None,
                &[edit("Upgrade", ""), edit("Upgrade", "chat")],
            );
            assert!(
                context.upgrade_requested,
                "{label}: premise — the edited request still asks for an upgrade"
            );
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: {answered}\r\nConnection: Upgrade\r\n\r\n"
            );
            let mut back: GenericHttpStream = kawa::Kawa::new(
                kawa::Kind::Response,
                kawa::Buffer::new(
                    pool.checkout()
                        .expect("the test pool must hand out a buffer"),
                ),
            );
            back.storage.space()[..response.len()].copy_from_slice(response.as_bytes());
            back.storage.fill(response.len());
            kawa::h1::parse(&mut back, &mut context);
            assert_eq!(
                !back.is_error(),
                forwarded,
                "{label}: whether a 101 naming {answered:?} is forwarded, got {:?}",
                back.parsing_phase
            );
        }
    }

    /// `HttpContext::on_request_headers` strips the client's h2c upgrade,
    /// but an operator edit runs after it and may put `Upgrade: h2c` back
    /// (an empty value deletes the client's `Upgrade` lines first). The
    /// re-read must still answer that the forwarded request asks for
    /// nothing, so a backend 101 to it is refused rather than tunnelled
    /// (h2c smuggling, RFC 9113 §3.1).
    ///
    /// TO SEE THIS RED: let `requests_upgrade`
    /// (`crates/kawa/src/protocol/h1/connection.rs`) accept any non-empty
    /// `Upgrade` again.
    #[test]
    fn an_operator_edit_that_adds_an_h2c_upgrade_does_not_ask_for_one() {
        for request in [PLAIN_REQUEST, UPGRADE_REQUEST] {
            let mut pool = Pool::with_capacity(1, 1, 4096);
            let (mut kawa, mut context) = parsed(&mut pool, request);
            apply_request_rewrites_and_headers(
                &mut kawa,
                &mut context,
                None,
                None,
                &[
                    edit("Upgrade", ""),
                    edit("Upgrade", "h2c"),
                    edit("Connection", "upgrade"),
                ],
            );
            assert!(
                !context.upgrade_requested,
                "an Upgrade the operator set to h2c asks for nothing, from {:?}",
                String::from_utf8_lossy(request)
            );
        }
    }
}

#[cfg(test)]
mod request_target_rewrite_tests {
    use super::{
        apply_request_rewrites_and_headers,
        upgrade_request_tests::{edit, parse, parsed},
    };
    use crate::{
        pool::Pool,
        protocol::mux::{
            GenericHttpStream,
            converter::H2ConverterPass,
            hpack::{Decoder, Encoder},
            parser::FRAME_HEADER_SIZE,
        },
        router::HeaderEdit,
    };

    /// The abstract path, which the H2 converter sends as `:path`, and the
    /// request line plus `Host` line the H1 converter writes to a backend,
    /// after the frontend's rewrites.
    fn forwarded(
        request: &[u8],
        rewritten_host: Option<&str>,
        rewritten_path: Option<&str>,
        headers_request: &[HeaderEdit],
    ) -> (String, String) {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let (mut kawa, mut context) = parsed(&mut pool, request);
        apply_request_rewrites_and_headers(
            &mut kawa,
            &mut context,
            rewritten_host,
            rewritten_path,
            headers_request,
        );
        let path = match &kawa.detached.status_line {
            kawa::StatusLine::Request { path, .. } => String::from_utf8_lossy(
                path.data_opt(kawa.storage.buffer())
                    .expect("a parsed request line has a path"),
            )
            .into_owned(),
            other => panic!("premise: a request status line, got {other:?}"),
        };
        (path, request_head(&mut kawa))
    }

    /// The request line and the `Host` line, serialised the way
    /// `ConnectionH1::poll_write_target` serialises them.
    fn request_head(kawa: &mut GenericHttpStream) -> String {
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect::<Vec<u8>>();
        let text = String::from_utf8(bytes).expect("the serialised request must be UTF-8");
        text.split("\r\n").take(2).collect::<Vec<_>>().join("\r\n")
    }

    /// When the frontend rewrites the authority, with `rewrite_host` or a
    /// `Host` request header edit, an HTTP/1.1 absolute-form target reaches
    /// the backend in origin form, so the request line names no authority
    /// that contradicts `Host` (RFC 9112 §3.2.2 has the backend take the
    /// target's). What follows the authority gets a `/` in front when it
    /// does not start with one (a query), the port and any
    /// userinfo leave with the authority, and `OPTIONS http://host` becomes
    /// `OPTIONS *` (RFC 9112 §3.2.4). The abstract path, which an H2 backend
    /// receives as `:path`, is the one kawa parsed and is not changed.
    ///
    /// TO SEE THIS RED: drop the `origin_form_target` branch of
    /// `apply_request_rewrites_and_headers`; the backend then receives
    /// `GET http://admin.c.test/x HTTP/1.1` beside `Host: pinned.internal`.
    #[test]
    fn an_authority_rewrite_forwards_an_absolute_form_target_in_origin_form() {
        let host_edit = [edit("Host", "pinned.internal")];
        for (label, request, rewritten_host, edits, expected_head, expected_path) in [
            (
                "rewrite_host",
                &b"GET http://admin.c.test/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n"[..],
                Some("pinned.internal"),
                &[][..],
                "GET /x HTTP/1.1\r\nHost: pinned.internal",
                "/x",
            ),
            (
                "Host set-edit",
                b"GET http://admin.c.test/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
                None,
                &host_edit,
                "GET /x HTTP/1.1\r\nHost: pinned.internal",
                "/x",
            ),
            (
                "query-only target",
                b"GET http://admin.c.test?k=v HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
                Some("pinned.internal"),
                &[],
                "GET /?k=v HTTP/1.1\r\nHost: pinned.internal",
                "?k=v",
            ),
            (
                "no path",
                b"GET http://admin.c.test HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
                Some("pinned.internal"),
                &[],
                "GET / HTTP/1.1\r\nHost: pinned.internal",
                "/",
            ),
            (
                "https scheme, userinfo and a Host naming another authority",
                b"GET https://u:p@admin.c.test/x?k=v HTTP/1.1\r\nHost: public.c.test\r\n\r\n",
                Some("pinned.internal"),
                &[],
                "GET /x?k=v HTTP/1.1\r\nHost: pinned.internal",
                "/x?k=v",
            ),
            (
                "OPTIONS absolute form",
                b"OPTIONS http://admin.c.test HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
                Some("pinned.internal"),
                &[],
                "OPTIONS * HTTP/1.1\r\nHost: pinned.internal",
                "*",
            ),
            (
                // `~` is an authority byte to kawa, so the authority is
                // `admin.c.test~` and the path `/x`.
                "a `~` before the path",
                b"GET http://admin.c.test~/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
                Some("pinned.internal"),
                &[],
                "GET /x HTTP/1.1\r\nHost: pinned.internal",
                "/x",
            ),
            (
                "a port, dropped with the authority",
                b"GET http://admin.c.test:8080/x HTTP/1.1\r\nHost: admin.c.test:8080\r\n\r\n",
                Some("pinned.internal"),
                &[],
                "GET /x HTTP/1.1\r\nHost: pinned.internal",
                "/x",
            ),
            (
                "userinfo without a password, dropped by kawa",
                b"GET http://user@admin.c.test/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
                Some("pinned.internal"),
                &[],
                "GET /x HTTP/1.1\r\nHost: pinned.internal",
                "/x",
            ),
            (
                "https scheme",
                b"GET https://admin.c.test/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
                None,
                &host_edit,
                "GET /x HTTP/1.1\r\nHost: pinned.internal",
                "/x",
            ),
        ] {
            let (path, head) = forwarded(request, rewritten_host, None, edits);
            assert_eq!(head, expected_head, "{label}: the backend request line");
            assert_eq!(path, expected_path, "{label}: the abstract path is kawa's");
        }
    }

    /// A fragment right after the authority (`http://admin.c.test#f`) is
    /// forwarded in no form: `HttpContext::on_request_headers`
    /// (`crates/proto/src/protocol/kawa_h1/editor.rs`) refuses an HTTP/1.1
    /// request-target holding `#`, which the H1 frontend answers 400 before
    /// routing, so the request never reaches
    /// `apply_request_rewrites_and_headers`. The refusal is that clause's,
    /// with its message, and is counted once in
    /// `http.frontend.request_target_fragment`.
    ///
    /// TO SEE THIS RED: drop the request-target fragment clause of
    /// `HttpContext::on_request_headers`; the request then parses.
    #[test]
    fn an_absolute_form_target_with_a_fragment_is_refused_before_the_rewrite() {
        /// The process-local value of the counter `name`, 0 when absent.
        /// `METRICS` is a `thread_local!` and libtest gives each test its own
        /// thread, so this reads only what the test itself emitted.
        fn local_count(name: &str) -> i64 {
            use sozu_command::proto::command::filtered_metrics::Inner;
            crate::metrics::METRICS.with(|metrics| {
                metrics
                    .borrow_mut()
                    .dump_local_proxy_metrics()
                    .get(name)
                    .and_then(|metric| metric.inner.as_ref())
                    .and_then(|inner| match inner {
                        Inner::Count(count) => Some(*count),
                        _ => None,
                    })
                    .unwrap_or(0)
            })
        }

        let counter = crate::metrics::names::http::FRONTEND_REQUEST_TARGET_FRAGMENT;
        let before = local_count(counter);
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let (kawa, _) = parse(
            &mut pool,
            b"GET http://admin.c.test#f HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
        );
        assert!(
            matches!(
                kawa.parsing_phase,
                kawa::ParsingPhase::Error {
                    kind: kawa::ParsingErrorKind::Processing {
                        message: "request-target carries a fragment"
                    },
                    ..
                }
            ),
            "a fragment right after the authority is refused by the request-target clause, \
             got {:?}",
            kawa.parsing_phase
        );
        assert_eq!(
            local_count(counter) - before,
            1,
            "the refusal is counted once in {counter}"
        );
    }

    /// Without an authority rewrite the target is forwarded as the client
    /// sent it, absolute form included: an unrelated edit, and a `Host`
    /// delete-edit, which drops header blocks but never the authority,
    /// leave the request line alone.
    #[test]
    fn a_target_without_an_authority_rewrite_is_forwarded_as_sent() {
        const ABSOLUTE: &[u8] = b"GET http://admin.c.test/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n";
        for (label, edits) in [
            ("no edit", vec![]),
            ("an unrelated edit", vec![edit("X-Tenant", "acme")]),
            ("a Host delete-edit", vec![edit("Host", "")]),
        ] {
            let (path, head) = forwarded(ABSOLUTE, None, None, &edits);
            assert_eq!(
                head, "GET http://admin.c.test/x HTTP/1.1\r\nHost: admin.c.test",
                "{label}: the absolute-form target is forwarded unchanged"
            );
            assert_eq!(path, "/x", "{label}");
        }
    }

    /// A target that is not in absolute form is forwarded as sent when the
    /// authority is rewritten: the origin form and the asterisk form of
    /// `OPTIONS`, which name no authority. The authority form of `CONNECT`
    /// has no row: `HttpContext::on_request_headers` refuses the method, so
    /// such a request never reaches the rewrite (see
    /// `a_connect_target_is_never_rewritten_as_a_path`).
    #[test]
    fn an_authority_rewrite_keeps_a_target_that_is_not_in_absolute_form() {
        for (request, expected_head) in [
            (
                &b"GET /x?k=v HTTP/1.1\r\nHost: admin.c.test\r\n\r\n"[..],
                "GET /x?k=v HTTP/1.1\r\nHost: pinned.internal",
            ),
            (
                b"OPTIONS * HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
                "OPTIONS * HTTP/1.1\r\nHost: pinned.internal",
            ),
        ] {
            let (_, head) = forwarded(request, Some("pinned.internal"), None, &[]);
            assert_eq!(
                head,
                expected_head,
                "from {:?}",
                String::from_utf8_lossy(request)
            );
        }
    }

    /// The authority form of `CONNECT` (`host:port`) names an authority and
    /// no path: kawa parses it into the authority and the placeholder path
    /// `/`. `origin_form_target` leaves it alone, in any case of the method,
    /// where the same target under another method is an absolute form and
    /// gets its path. `HttpContext::on_request_headers` refuses `CONNECT`
    /// before routing, so the function is called here directly, with what
    /// kawa's `parse_url` yields for these request lines.
    ///
    /// TO SEE THIS RED: drop `|| is_connect` from `origin_form_target`. The
    /// two `CONNECT` rows then fail with `left: Some("/")`, `right: None`.
    #[test]
    fn a_connect_target_is_never_rewritten_as_a_path() {
        const TARGET: &[u8] = b"admin.c.test:443";
        let rewritten = |method: &'static [u8]| {
            super::origin_form_target(
                &[],
                &kawa::Store::Static(method),
                &kawa::Store::Static(TARGET),
                &kawa::Store::Static(b"/"),
            )
            .map(|target| {
                String::from_utf8_lossy(target.data_opt(&[]).expect("a static store has data"))
                    .into_owned()
            })
        };
        assert_eq!(rewritten(b"CONNECT"), None);
        assert_eq!(rewritten(b"connect"), None);
        assert_eq!(
            rewritten(b"GET").as_deref(),
            Some("/"),
            "control: under another method the same target is an absolute form"
        );
    }

    /// A `rewrite_path` on the same frontend still replaces the whole
    /// target, absolute form included, with or without a host rewrite.
    #[test]
    fn a_path_rewrite_still_replaces_an_absolute_form_target() {
        const ABSOLUTE: &[u8] = b"GET http://admin.c.test/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n";
        for (rewritten_host, expected_head) in [
            (
                Some("pinned.internal"),
                "GET /rewritten HTTP/1.1\r\nHost: pinned.internal",
            ),
            (None, "GET /rewritten HTTP/1.1\r\nHost: admin.c.test"),
        ] {
            let (path, head) = forwarded(ABSOLUTE, rewritten_host, Some("/rewritten"), &[]);
            assert_eq!(head, expected_head, "rewrite_host {rewritten_host:?}");
            assert_eq!(path, "/rewritten", "rewrite_host {rewritten_host:?}");
        }
    }

    /// The fields of the HEADERS frame an HTTP/2 backend receives for
    /// `request`, encoded by `H2BlockConverter`
    /// (`crates/kawa/src/protocol/h2/converter.rs`) after the frontend's rewrites
    /// and decoded as the backend decodes them.
    fn forwarded_to_h2(
        request: &[u8],
        rewritten_host: Option<&str>,
        headers_request: &[HeaderEdit],
    ) -> Vec<(String, String)> {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let (mut kawa, mut context) = parsed(&mut pool, request);
        apply_request_rewrites_and_headers(
            &mut kawa,
            &mut context,
            rewritten_host,
            None,
            headers_request,
        );
        let mut encoder = Encoder::new();
        let mut pass = H2ConverterPass::new(
            16384,
            b"http",
            true,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        );
        let mut converter = pass.converter(&mut encoder, 1, 65535, false, 0);
        kawa.prepare(&mut converter);
        pass.reclaim(converter, &mut Vec::new());

        let buffer = kawa.storage.buffer();
        let wire = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect::<Vec<u8>>();
        assert!(
            wire.len() >= FRAME_HEADER_SIZE && wire[3] == 0x1,
            "premise: the request opens with a HEADERS frame"
        );
        let length = usize::from(wire[0]) << 16 | usize::from(wire[1]) << 8 | usize::from(wire[2]);
        let mut fields = Vec::new();
        Decoder::new()
            .decode_with_cb(
                &wire[FRAME_HEADER_SIZE..FRAME_HEADER_SIZE + length],
                |name, value| {
                    fields.push((
                        String::from_utf8_lossy(&name).into_owned(),
                        String::from_utf8_lossy(&value).into_owned(),
                    ));
                },
            )
            .expect("the backend decodes the field block");
        fields
    }

    /// Toward an HTTP/2 backend the rewritten authority already held before
    /// `origin_form_target`: the converter builds `:authority` from the
    /// rewritten authority and `:path` from the path, never from the
    /// request target, and drops `Host`. So an HTTP/1.1 client's
    /// absolute-form target leaves no trace of the client's name, except
    /// in the `X-Forwarded-Host` that `rewrite_host` adds on purpose.
    ///
    /// This case does not turn red without the `origin_form_target` branch,
    /// and is not meant to: it pins the H2 side the fix leaves alone.
    #[test]
    fn an_h2_backend_receives_the_rewritten_authority_and_the_path() {
        const ABSOLUTE: &[u8] = b"GET http://admin.c.test/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n";
        let host_edit = [edit("Host", "pinned.internal")];
        for (label, rewritten_host, edits, carriers) in [
            ("Host set-edit", None, &host_edit[..], &[][..]),
            (
                "rewrite_host",
                Some("pinned.internal"),
                &[][..],
                &["x-forwarded-host"][..],
            ),
        ] {
            let fields = forwarded_to_h2(ABSOLUTE, rewritten_host, edits);
            let field = |wanted: &str| {
                fields
                    .iter()
                    .filter(|(name, _)| name == wanted)
                    .map(|(_, value)| value.as_str())
                    .collect::<Vec<_>>()
            };
            assert_eq!(field(":authority"), ["pinned.internal"], "{label}");
            assert_eq!(field(":path"), ["/x"], "{label}");
            assert_eq!(field(":method"), ["GET"], "{label}");
            assert!(field("host").is_empty(), "{label}: no Host field");
            let naming_the_client = fields
                .iter()
                .filter(|(name, value)| {
                    value.contains("admin.c.test") || name.contains("admin.c.test")
                })
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                naming_the_client, carriers,
                "{label}: the fields that carry the client's name, in {fields:?}"
            );
        }
    }
}
