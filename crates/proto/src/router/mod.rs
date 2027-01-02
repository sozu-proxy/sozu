mod canonical_path;
pub mod pattern_trie;
pub mod weighted;

use std::{
    borrow::Cow,
    fmt::{self, Debug, Write},
    rc::Rc,
    str::from_utf8,
};

use kawa::path::{Decoding, Reading, Stage, is_stable};
use regex::bytes::Regex;
use sozu_command::{
    config::{validate_answer_policy, validate_header_predicate},
    logging::CachedTags,
    proto::command::{
        HeaderMatchKind, HeaderPosition, HeaderPredicate, HstsConfig, PathRule as CommandPathRule,
        PathRuleKind, RedirectPolicy, RedirectScheme, RulePosition,
    },
    response::HttpFrontend,
    state::ClusterId,
};

use crate::metrics::names;
use crate::{
    clock,
    protocol::{http::editor::HeaderEditMode, http::parser::Method},
    router::pattern_trie::{InlineTrieMatches, InsertResult, TrieNode, TrieSubMatch},
    sozu_command::logging::ansi_palette,
};
use canonical_path::{PatternCensus, PatternForms};
use weighted::WeightedClusters;

/// Module-level prefix tag for `crates/proto/src/router/`. Honours the runtime
/// colored-output flag via [`ansi_palette`]; consumed by the single
/// `warn!` site in `Frontend::new` (and any future emitter without an
/// `HttpContext` in scope) so static log-layout regression checks
/// (`crates/proto/tests/log_layout.rs`) keep router log lines on the canonical
/// `[ROUTER] >>>` envelope.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}ROUTER{reset}\t >>>", open = open, reset = reset)
    }};
}

/// Upper bound (in bytes) on a frontend hostname accepted by the router,
/// checked by [`Router::add_http_front_with_hsts_origin`] and
/// [`Router::remove_http_front`] before anything parses the hostname.
///
/// RFC 1035 caps a domain name at 255 octets; Sōzu's regex-segment
/// grammar (`/re/.example.com`) can legitimately exceed that, so this is
/// a deliberately generous safety net rather than a strict RFC bound. It
/// exists because the route-table trie recurses once per label — a
/// hostname with ~100k labels aborts the worker with an uncatchable
/// stack overflow — and because the regex compilation a `/`-segment
/// triggers costs time linear in the pattern size (a 2 MiB hostname
/// stalls the single-threaded worker for ~855 ms before the regex size
/// limit rejects it).
pub const MAX_HOSTNAME_LENGTH: usize = 4096;

/// The length of an `EQUALS` value that guards its path without covering the
/// same path followed by a query string, `None` for any other rule.
///
/// An `EQUALS` rule compares the whole request-target. On a frontend that
/// refuses what it matches or asks it for credentials (`redirect =
/// "unauthorized"`, `"silent_close"` or `"answer"`, `required_auth`, or no
/// cluster and no redirect, which `Frontend::new` stores as unauthorized),
/// `/admin` therefore leaves `/admin?x` to the other rules of the hostname,
/// while every backend serves that request under the path `/admin`.
/// `EQUALS_PATH` is the kind written for that. A value that holds a `?` was
/// written with the query in mind and is left alone, and so is a rule that
/// forwards or redirects without restricting, with or without a cluster:
/// there a miss changes which backend answers, not whether one may.
fn restricting_equals_rule(path: &PathRule, route: &Route) -> Option<usize> {
    let PathRule::Equals(value) = path else {
        return None;
    };
    let restricts = match route {
        Route::Deny => true,
        Route::ClusterId(_) => false,
        Route::Frontend(frontend) => {
            // The stored policy, not the one that was sent: `Frontend::new`
            // has already turned a clusterless forward into `Unauthorized`.
            frontend.required_auth
                || matches!(
                    frontend.redirect,
                    RedirectPolicy::Unauthorized
                        | RedirectPolicy::SilentClose
                        | RedirectPolicy::Answer
                )
        }
    };
    (restricts && !value.contains('?')).then_some(value.len())
}

/// Warn when `path` and `route` are what [`restricting_equals_rule`] describes.
/// Said once per added rule, in the main process (which probes the frontend
/// through [`Router::add_http_front`]) and in each worker, and once per
/// replacement, which can give such a rule a route that restricts.
fn warn_restricting_equals_rule(path: &PathRule, route: &Route) {
    if let Some(path_bytes) = restricting_equals_rule(path, route) {
        // The length of the value only, never its bytes.
        warn!(
            "{} Frontend[path_kind=equals, path_bytes={}]: this frontend refuses the requests it matches or asks them for credentials, and an EQUALS rule compares the path together with its query string: the same path followed by `?` and a query does not match it and is routed by the other rules of the hostname. Use path_type EQUALS_PATH to match the path alone",
            log_module_context!(),
            path_bytes,
        );
    }
}

/// Count a rule being added in `census`, and warn when a reading rewrites its
/// pattern: from then on every request of the listener runs the divergence
/// check (`crates/proto/src/router/canonical_path.rs`), canonical targets included, and
/// leaves the one-scan fast path. The kind and length of the pattern only,
/// never its bytes.
fn count_added_pattern(census: &mut PatternCensus, path: &PathRule, forms: &PatternForms) {
    if forms.is_rewritten() {
        let (path_kind, path_bytes) = match path {
            PathRule::Prefix(value) => ("prefix", value.len()),
            PathRule::Equals(value) => ("equals", value.len()),
            PathRule::Regex(value) => ("regex", value.as_str().len()),
            PathRule::RegexPath(value) => ("regex_path", value.as_str().len()),
            PathRule::EqualsPath(value) => ("equals_path", value.len()),
        };
        warn!(
            "{} a reading rewrites the path pattern of an added rule (path_kind={}, path_bytes={}): every request of this listener now runs the path divergence check",
            log_module_context!(),
            path_kind,
            path_bytes,
        );
    }
    census.add(forms);
}

#[derive(thiserror::Error, PartialEq)]
pub enum RouterError {
    #[error("Could not parse rule from frontend path, path_bytes={}", .0.len())]
    InvalidPathRule(String),
    #[error("parsing hostname failed, hostname_bytes={}", .hostname.len())]
    InvalidDomain { hostname: String },
    #[error("Could not parse host rewrite, rewrite_host_bytes={}", .0.len())]
    InvalidHostRewrite(String),
    #[error("Could not parse path rewrite, rewrite_path_bytes={}", .0.len())]
    InvalidPathRewrite(String),
    #[error("Could not add route, route_bytes={}", .0.len())]
    AddRoute(String),
    /// A frontend header predicate is not a usable routing condition
    /// (sozu-proxy/sozu#1253). Carries the predicate's position and a fixed
    /// reason, never the operator's name or value.
    #[error("invalid header predicate at index {index}: {reason}")]
    InvalidHeaderPredicate { index: usize, reason: &'static str },
    /// A frontend's `redirect` policy and `answer_status` disagree
    /// (sozu-proxy/sozu#1962). Carries the fixed reason
    /// `validate_answer_policy` (`crates/command/src/config.rs`) gives.
    #[error("invalid answer policy: {0}")]
    InvalidAnswerPolicy(&'static str),
    /// The clusters that share the requests of a frontend cannot
    /// (sozu-proxy/sozu#2009). Carries the fixed reason
    /// `validate_weighted_clusters` (`crates/command/src/config.rs`) gives.
    #[error("invalid weighted clusters: {0}")]
    InvalidWeightedClusters(&'static str),
    #[error("Could not remove route, route_bytes={}", .0.len())]
    RemoveRoute(String),
    /// No rule in place has the identity of the replacement
    /// (sozu-proxy/sozu#2181).
    #[error("Could not replace route, route_bytes={}", .0.len())]
    ReplaceRoute(String),
    #[error("route_not_found method={method:?} host_bytes={} path_bytes={}", .host.len(), .path.len())]
    RouteNotFound {
        host: String,
        path: String,
        method: Method,
    },
    /// A reading of the request path (a canonical form, or a partial
    /// normalization, after one of the decodings of its escapes, of the path
    /// as sent or as a WHATWG URL parser leaves it) selects another rule
    /// than the path as received, so the frontend a normalizing backend
    /// serves the request for is not the one the router would apply (see
    /// `crates/proto/src/router/canonical_path.rs`). The mux refuses with it too a
    /// path that does not start with `/`, other than an empty path, a bare
    /// query and `OPTIONS *`, before the lookup (`is_routable` in
    /// `crates/kawa/src/protocol/target.rs`). Answered 400. Carries lengths
    /// only, never the path.
    #[error("path_divergence method={method:?} host_bytes={host_bytes} path_bytes={path_bytes}")]
    PathDivergence {
        method: Method,
        host_bytes: usize,
        path_bytes: usize,
    },
}

impl fmt::Debug for RouterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// One rule of a [`Router`] trie leaf. Its identity is the path, method,
/// header predicates and form: the readings follow from the path, and two rules
/// that differ only by their priority or their route are one rule, added once.
#[derive(Clone, Debug)]
pub struct TreeRule {
    pub path: PathRule,
    pub method: MethodRule,
    pub headers: HeaderRules,
    pub route: Route,
    /// The readings of the path pattern
    /// (`crates/proto/src/router/canonical_path.rs`).
    pub forms: PatternForms,
    /// How the hostname was spelled when the rule was declared.
    pub form: HostnameForm,
    /// The rules of a leaf are sorted by it, the highest first
    /// (`insert_by_priority`): see [`Router::tree`].
    pub priority: i32,
}

impl TreeRule {
    fn has_identity(
        &self,
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
        form: HostnameForm,
    ) -> bool {
        self.path == *path
            && self.method == *method
            && self.headers == *headers
            && self.form == form
    }
}

/// One rule of the `PRE` or `POST` list of a [`Router`]. Its identity is the
/// domain, path, method and header predicates, never its priority, as for a
/// [`TreeRule`].
#[derive(Clone, Debug)]
struct ListedRule {
    domain: DomainRule,
    path: PathRule,
    method: MethodRule,
    headers: HeaderRules,
    route: Route,
    /// The readings of the path pattern
    /// (`crates/proto/src/router/canonical_path.rs`).
    forms: PatternForms,
    /// Each list is sorted by it, the highest first ([`insert_by_priority`]).
    priority: i32,
}

impl ListedRule {
    fn has_identity(
        &self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
    ) -> bool {
        self.domain == *domain
            && self.path == *path
            && self.method == *method
            && self.headers == *headers
    }
}

/// A rule of a list that [`insert_by_priority`] keeps sorted and
/// [`select_by_priority`] reads: a trie leaf, or the `PRE` or `POST` list.
trait Prioritized {
    fn priority(&self) -> i32;
    /// Change what the rule does and its priority, never its identity nor the
    /// readings of its path.
    fn set_route(&mut self, route: Route, priority: i32);
}

impl Prioritized for TreeRule {
    #[inline]
    fn priority(&self) -> i32 {
        self.priority
    }

    fn set_route(&mut self, route: Route, priority: i32) {
        self.route = route;
        self.priority = priority;
    }
}

impl Prioritized for ListedRule {
    #[inline]
    fn priority(&self) -> i32 {
        self.priority
    }

    fn set_route(&mut self, route: Route, priority: i32) {
        self.route = route;
        self.priority = priority;
    }
}

/// Insert `rule` after the rules of its priority and of the higher ones, which
/// keeps `rules` sorted from the highest priority to the lowest and, within one
/// priority, in the order the rules were added.
fn insert_by_priority<T: Prioritized>(rules: &mut Vec<T>, rule: T) {
    let at = rules.partition_point(|held| held.priority() >= rule.priority());
    rules.insert(at, rule);
    debug_assert!(
        is_sorted_by_priority(rules),
        "a rule must be inserted before every rule of a lower priority and after the others",
    );
}

/// Give the rule `is_replaced` designates another `route` and `priority`. The
/// rule keeps its place when its priority does not change, and otherwise goes
/// where [`insert_by_priority`] puts a new rule of that priority. `None` when
/// `rules` does not hold it, and nothing changes.
fn replace_rule<T: Prioritized>(
    rules: &mut Vec<T>,
    is_replaced: impl Fn(&T) -> bool,
    route: Route,
    priority: i32,
) -> Option<()> {
    let before = rules.len();
    let at = rules.iter().position(&is_replaced)?;
    if rules[at].priority() == priority {
        rules[at].set_route(route, priority);
    } else {
        let mut rule = rules.remove(at);
        rule.set_route(route, priority);
        insert_by_priority(rules, rule);
    }
    debug_assert_eq!(rules.len(), before, "a replacement adds and drops no rule");
    debug_assert_eq!(
        rules.iter().filter(|rule| is_replaced(rule)).count(),
        1,
        "the replaced rule must be present once",
    );
    debug_assert!(
        is_sorted_by_priority(rules),
        "a replacement must keep the rules sorted by priority",
    );
    Some(())
}

/// Whether [`select_by_priority`] can read `rules`.
fn is_sorted_by_priority<T: Prioritized>(rules: &[T]) -> bool {
    rules.is_sorted_by(|held, next| held.priority() >= next.priority())
}

/// Hand `select` the rules of the highest priority, then those of the next one
/// while it selects none. What `select` weighs (the path, the method, the header
/// predicates, the spelling of the hostname, the order of addition) therefore
/// only decides between rules of one priority.
///
/// `rules` is sorted ([`insert_by_priority`]), so its two ends tell whether it
/// holds one priority only. A list that no frontend gave a priority to costs
/// that one comparison and is read whole, as it always was.
#[inline]
fn select_by_priority<'a, T: Prioritized, S>(
    rules: &'a [T],
    mut select: impl FnMut(&'a [T]) -> Option<S>,
) -> Option<S> {
    debug_assert!(
        is_sorted_by_priority(rules),
        "a list must be sorted by priority, the highest first",
    );
    let (first, last) = (rules.first()?, rules.last()?);
    if first.priority() == last.priority() {
        return select(rules);
    }
    rules
        .chunk_by(|held, next| held.priority() == next.priority())
        .find_map(select)
}

/// A frontend checked and parsed, before anything of a [`Router`] changes.
struct BuiltFront {
    domain: DomainRule,
    path: PathRule,
    method: MethodRule,
    headers: HeaderRules,
    route: Route,
    priority: i32,
}

/// A replacement that [`Router::prepare_replacement`] accepted, for
/// [`Router::commit_replacement`] on the same router.
#[must_use = "a prepared replacement changes nothing until it is committed"]
pub struct PreparedReplacement {
    place: ReplacedPlace,
    front: BuiltFront,
}

/// The list that holds the rule to replace.
enum ReplacedPlace {
    Pre,
    /// The trie leaf under this key, as [`tree_rule_key`] gives it.
    Tree(String, HostnameForm),
    Post,
}

/// `Clone` lets a listener added next to a sibling on the same address take
/// over its routes (`HttpProxy::add_listener`, `crates/proto/src/http.rs`).
///
/// A trie leaf is keyed by the hostname with its absolute-form trailing dot
/// removed (`split_absolute_form`), so `x.example.net` and
/// `x.example.net.` share one node; each rule on it records the
/// [`HostnameForm`] it was declared with, which keeps the two spellings two
/// rules that are added and removed independently.
#[derive(Clone)]
pub struct Router {
    /// Sorted like a leaf of [`Self::tree`], and so is `post`. Each rule
    /// carries the readings of its pattern, computed when it is added
    /// (`crates/proto/src/router/canonical_path.rs`).
    pre: Vec<ListedRule>,
    /// The rules of a leaf are sorted by `TreeRule::priority`, the highest
    /// first, and rules of one priority stay in the order they were added. A
    /// lookup relies on it: it selects among the rules of the highest priority
    /// first, and reads those of the next one only when they have nothing for the
    /// request. The add methods and [`Self::commit_replacement`] keep the order; a
    /// leaf that is changed in place must keep it too.
    pub tree: TrieNode<Vec<TreeRule>>,
    post: Vec<ListedRule>,
    /// What the installed patterns ask of the divergence check: while one of
    /// them is rewritten by a reading, every lookup runs it. Kept by the add
    /// and remove methods; a rule pushed into `tree` directly is not counted.
    patterns: PatternCensus,
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

/// How a lookup reads `PREFIX` and `EQUALS` patterns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Patterns {
    /// The configured bytes: the raw lookup, and every lookup of a router
    /// without a non-canonical pattern.
    AsConfigured,
    /// Their form under this reading after this decoding at this stage,
    /// precomputed when the rule was added: the lookups of the divergence
    /// check.
    Read(Stage, Decoding, Reading),
}

/// The rule a lookup selected, borrowed from the router.
enum Selected<'r> {
    /// A pre or post rule.
    Listed(&'r ListedRule),
    /// A rule of the trie leaf serving the hostname.
    Tree(&'r PathRule, &'r Route),
}

impl<'r> Selected<'r> {
    /// The selected rule's `PathRule`, whose address identifies the rule: each
    /// rule owns its own.
    fn rule(&self) -> &'r PathRule {
        match self {
            Selected::Listed(rule) => &rule.path,
            Selected::Tree(path_rule, _) => path_rule,
        }
    }
}

impl Router {
    pub fn new() -> Router {
        Router {
            pre: Vec::new(),
            tree: TrieNode::root(),
            post: Vec::new(),
            patterns: PatternCensus::default(),
        }
    }

    /// Resolve a request to a [`RouteResult`].
    ///
    /// Looks up `(hostname, path, method)` against the pre, tree, and post
    /// rule lists. The matched [`Route`] is converted into a [`RouteResult`]:
    /// legacy variants ([`Route::ClusterId`], [`Route::Deny`]) synthesize a
    /// minimal `RouteResult` so existing call sites keep working, while
    /// [`Route::Frontend`] runs the full Frontend → RouteResult pipeline,
    /// substituting host/path captures into [`RewriteParts`] templates.
    ///
    /// A request looked up here carries no header, so a rule with header
    /// predicates never matches it; see [`Self::lookup_with_headers`].
    pub fn lookup(
        &self,
        hostname: &str,
        path: &str,
        method: &Method,
    ) -> Result<RouteResult, RouterError> {
        self.lookup_with_headers(hostname, path, method, &NoHeaders)
    }

    /// [`Self::lookup`], with the request's headers for the frontends that
    /// carry header predicates (sozu-proxy/sozu#1253).
    ///
    /// Within each of the pre list, one trie leaf and the post list, the
    /// matching rule of the highest priority answers
    /// (sozu-proxy/sozu#1963), and a frontend without a priority has the
    /// priority 0. Everything below only decides between rules of one
    /// priority, and a priority never crosses from one of these lists to
    /// another, nor from one hostname of the trie to another.
    ///
    /// A rule whose predicates all hold outranks every rule without
    /// predicates; among rules of one class the historical precedence applies
    /// unchanged — declaration order for pre/post, the path/method order of
    /// the private `select_tree_rule` for the tree. A rule whose predicates do not all
    /// hold is skipped, exactly like a rule whose method does not match. A
    /// route table without predicates nor priorities therefore resolves every
    /// request as it did before, and without predicates `headers` is never
    /// read.
    pub fn lookup_with_headers(
        &self,
        hostname: &str,
        path: &str,
        method: &Method,
        headers: &dyn RequestHeaders,
    ) -> Result<RouteResult, RouterError> {
        // The route table stores every hostname LABEL ASCII-lowercased
        // (`add_tree_rule` via `tree_hostname_to_ascii`, and
        // `DomainRule::from_str` via `idna::domain_to_ascii`; a regex
        // segment keeps the operator's bytes on both paths and is
        // compiled case-insensitively instead — see
        // `tree_hostname_to_ascii`), so the lookup key is normalised the
        // same way — otherwise the byte-exact trie walk and the
        // byte-exact `Exact`/`Wildcard` comparisons below can never match
        // an uppercase `Host:` header. The key also loses the single
        // trailing dot of the absolute form, so `admin.example.com.`
        // reaches the `admin.example.com` frontend and its policy. What a
        // rule keeps differs by position: the trie is keyed without the dot
        // and each leaf records the declared form, while a `PRE`/`POST`
        // `Exact` or `Wildcard` rule keeps the declared spelling and drops
        // the dot when it compares (`DomainRule::matches`). See
        // [`normalize_hostname`] for why this is a scan and not an
        // allocation on the common path.
        //
        // The captures handed to `RouteResult` are taken from this
        // normalised key, so `$HOST[n]` rewrite templates see the
        // normalised host; the raw bytes the client sent stay on
        // `HttpContext.authority`, which feeds the access log,
        // `X-Forwarded-Host` and the redirect `Location:` and is not
        // touched here. `RouteNotFound` below deliberately reports the
        // ORIGINAL spelling, because that is the diagnostic an operator
        // needs.
        let normalized_hostname = normalize_hostname(hostname);
        let hostname_b = normalized_hostname.as_bytes();
        // The empty path of `http://h?x`, which kawa hands over as `?x`, is
        // `/` (RFC 3986 §6.2.3; kawa hands over `/` itself when there is no
        // query), so the route, its captures and the divergence check read
        // `/?x`, which a frontend whose `path` is omitted no longer takes
        // from a protected `/`. Only the lookup reads `/`: without a
        // rewrite, the bytes forwarded are unchanged. `RouteNotFound` keeps
        // the path as sent.
        let rooted = if path.starts_with('?') {
            Cow::Owned(format!("/{path}"))
        } else {
            Cow::Borrowed(path)
        };
        let path_b = rooted.as_bytes();
        let mut trie_matches = InlineTrieMatches::new();
        let selected = self.select(
            hostname_b,
            path_b,
            method,
            headers,
            Patterns::AsConfigured,
            &mut trie_matches,
        );

        // Routing stays on the bytes received. A target some reading would
        // change is looked up again under each reading of it, and refused when
        // one of them selects another rule (`crates/proto/src/router/canonical_path.rs`).
        // A reading is one of five shapes of the segments (the two canonical
        // forms, slashes merged and dot segments removed in either order, and
        // three partial ones: nothing more; slashes merged; dot segments
        // removed) after one of four decodings of the escapes (unreserved
        // characters only, as the canonical form does; every escape but `%2F`
        // and `%5C`; `%2F` as `/` too; `%5C` and a raw `\` as `/` too), so a
        // backend that decodes and normalizes in one of those ways does not
        // serve a request under a frontend the router did not apply. A target
        // holding a raw `\`, or a dot segment beside an escaped `/` or `\`,
        // is also read as a WHATWG URL parser leaves it (`\` read as `/` and
        // dot segments removed before any escape is decoded). `%00`, `%25`,
        // `%3F` and `%23` stay encoded under every decoding; a backend that
        // reads `;` as a separator, truncates at `%00`, decodes twice, folds
        // case, reads two leading separators as an authority (`//a/admin/x`
        // as `/admin/x`) or decodes before it parses (`/%2Fa/admin/x`) is not
        // covered. For a stable target on a router whose patterns no reading
        // rewrites, this is one scan of the path and no allocation. Every
        // reading is looked up under the same normalised key as the raw
        // target, so `admin.example.com.` is compared against the frontends of
        // `admin.example.com` it was routed to, never against a catch-all its
        // dot used to reach.
        //
        // A target that selects no rule is never forwarded: it is answered 404
        // whatever its readings select, so the check would only change that
        // answer to a 400. It is skipped, which keeps a request for a host
        // the listener does not serve, or for a path no frontend covers, from
        // paying up to `MAX_CHECK_LOOKUPS` lookups of a long target that one
        // HTTP/2 client can resend for a few bytes through its HPACK table.
        if let Some(raw) = selected.as_ref().map(Selected::rule)
            && (self.patterns.any_rewritten() || !is_stable(path_b))
        {
            self.refuse_divergent_path(hostname_b, path_b, method, headers, raw)?;
        }

        match selected {
            Some(Selected::Listed(rule)) => Ok(RouteResult::new_no_trie(
                hostname_b,
                &rule.domain,
                path_b,
                &rule.path,
                &rule.route,
            )),
            Some(Selected::Tree(path_rule, route)) => Ok(RouteResult::new_with_trie(
                hostname_b,
                &trie_matches,
                path_b,
                path_rule,
                route,
            )),
            None => Err(RouterError::RouteNotFound {
                host: hostname.to_owned(),
                path: path.to_owned(),
                method: method.to_owned(),
            }),
        }
    }

    /// The rule serving `(hostname, path, method, headers)`, with `PREFIX` and
    /// `EQUALS` patterns read as `patterns` says: the pre list, then the trie,
    /// then the post list, each list and each trie leaf from its highest priority
    /// to its lowest ([`select_by_priority`]). `hostname` is already
    /// normalised; `trie_matches` receives the segments the trie walk matched.
    fn select<'r, 'h>(
        &'r self,
        hostname: &'h [u8],
        path: &[u8],
        method: &Method,
        headers: &dyn RequestHeaders,
        patterns: Patterns,
        trie_matches: &mut InlineTrieMatches<'h, 'r>,
    ) -> Option<Selected<'r>> {
        let select_listed = |rules: &'r [ListedRule]| {
            select_by_priority(rules, |rules| {
                select_listed_rule(rules, hostname, path, method, headers, patterns)
            })
            .map(Selected::Listed)
        };
        if let Some(selected) = select_listed(&self.pre) {
            return Some(selected);
        }

        // The hostname candidates the trie holds are tried
        // most-specific-first — exact name, then regex segments in
        // declaration order, then the `*` wildcard — and `select_leaf_rule`
        // is what decides whether a candidate serves THIS request. Handing
        // it to the trie as the acceptance predicate is what makes the
        // order a search rather than a filter: a hostname whose rules all
        // reject this (path, method) hands the request to the next
        // candidate instead of ending the lookup (sozu#1351).
        //
        // The segments the walk matched are recorded on the stack, so a
        // lookup allocates nothing of its own; see `InlineTrieMatches`.
        if let Some((_, path_rules)) =
            self.tree
                .lookup_with_inline_path(hostname, true, trie_matches, &mut |(_, path_rules)| {
                    select_leaf_rule(path_rules, path, method, headers, patterns).is_some()
                })
            && let Some((path_rule, route)) =
                select_leaf_rule(path_rules, path, method, headers, patterns)
        {
            // The second call cannot disagree with the predicate: same
            // pure function, same leaf, same request. Re-running it is how
            // the winning rule is carried out of a closure that may only
            // answer yes or no.
            //
            // It costs a second scan of the winning leaf's rule list, so
            // the common single-candidate hit now scans twice where it
            // scanned once. The list is the rules of ONE hostname and the
            // scan is a `PathRule::matches` per entry; carrying the
            // selection out of the closure instead would need `accept` to
            // borrow for the trie's own `'b`, which ties the predicate to
            // the tree borrow for a saving of one pass over a short Vec.
            // Revisit if a leaf ever holds enough rules to matter.
            return Some(Selected::Tree(path_rule, route));
        }

        select_listed(&self.post)
    }

    /// Add an HTTP/HTTPS frontend whose `hsts` field (if any) came from
    /// the per-frontend configuration directly. Equivalent to
    /// [`Self::add_http_front_with_hsts_origin`] called with
    /// [`HstsOrigin::Explicit`]. The default for callers that don't
    /// know about listener-default inheritance — e.g. plain HTTP
    /// listeners (`HttpListenerConfig` has no HSTS field) and tests.
    pub fn add_http_front(&mut self, front: &HttpFrontend) -> Result<(), RouterError> {
        self.add_http_front_with_hsts_origin(front, HstsOrigin::Explicit)
    }

    /// Add an HTTP/HTTPS frontend, recording whether the resolved
    /// `front.hsts` was inherited from the listener default. The
    /// inheritance bit is preserved on the resulting [`Frontend`] so a
    /// later `UpdateHttpsListenerConfig.hsts` patch can reflow the new
    /// default onto inheriting entries without disturbing explicit
    /// per-frontend overrides.
    ///
    /// The rule takes `front.priority`, 0 when it is absent. The priority is
    /// not part of the rule's identity: a frontend that differs from one in
    /// place by its priority alone is refused like any other duplicate.
    pub fn add_http_front_with_hsts_origin(
        &mut self,
        front: &HttpFrontend,
        hsts_origin: HstsOrigin,
    ) -> Result<(), RouterError> {
        let BuiltFront {
            domain,
            path: path_rule,
            method: method_rule,
            headers: header_rules,
            route,
            priority,
        } = Self::build_http_front(front, hsts_origin)?;

        let success = match front.position {
            RulePosition::Pre => self.add_pre_rule_with_priority(
                &domain,
                &path_rule,
                &method_rule,
                &header_rules,
                &route,
                priority,
            ),
            RulePosition::Post => self.add_post_rule_with_priority(
                &domain,
                &path_rule,
                &method_rule,
                &header_rules,
                &route,
                priority,
            ),
            RulePosition::Tree => self.add_tree_rule_with_priority(
                front.hostname.as_bytes(),
                &path_rule,
                &method_rule,
                &header_rules,
                &route,
                priority,
            ),
        };
        if !success {
            return Err(RouterError::AddRoute(format!("{front:?}")));
        }
        warn_restricting_equals_rule(&path_rule, &route);
        Ok(())
    }

    /// Check and parse `front` without touching any router: all that can
    /// refuse it, but for the rules in place and the hostnames the trie
    /// rejects.
    fn build_http_front(
        front: &HttpFrontend,
        hsts_origin: HstsOrigin,
    ) -> Result<BuiltFront, RouterError> {
        // Bounded BEFORE any parse: the `DomainRule` parse below compiles
        // control-plane-supplied regex segments, and the trie recurses
        // once per label (see `MAX_HOSTNAME_LENGTH`).
        if front.hostname.len() > MAX_HOSTNAME_LENGTH {
            return Err(RouterError::InvalidDomain {
                hostname: front.hostname.clone(),
            });
        }

        let path_rule = PathRule::from_config(front.path.clone())
            .ok_or(RouterError::InvalidPathRule(front.path.to_string()))?;

        let method_rule = MethodRule::new(front.method.clone());

        let header_rules = HeaderRules::from_config(&front.header_predicates)?;

        // Before anything is stored: the main process runs this same probe
        // (`validate_frontend_request` in `crates/bin/src/command/requests.rs`), so
        // the main process and every worker refuse the same frontends.
        let answer_status = validate_answer_policy(front.redirect, front.answer_status)
            .map_err(RouterError::InvalidAnswerPolicy)?;

        // Decide between the legacy `Route::ClusterId`/`Route::Deny` shape
        // and the rich `Route::Frontend(Rc<Frontend>)` shape: any non-
        // default policy field flips us onto the rich path so the mux
        // can honour redirect/rewrite/headers/auth at request time.
        //
        // `tags` counts as such a field. The legacy shapes carry no tags
        // (`RouteResult::forward` / `::deny` both set `tags: None`), so a
        // tagged frontend stored as `Route::ClusterId` would hand the mux
        // a tagless routing decision and its access logs would have to
        // fall back to the authority-keyed listener map — the exact
        // spelling mismatch of sozu#1379. Only tagged frontends pay the
        // `Rc<Frontend>`; an untagged one keeps the lightweight shape.
        //
        // So do weighted clusters, which the legacy shapes have no room for:
        // `Frontend::new` checks them and keeps the shares.
        let has_policy = front.redirect.is_some()
            || front.redirect_scheme.is_some()
            || front.redirect_template.is_some()
            || front.rewrite_host.is_some()
            || front.rewrite_path.is_some()
            || front.rewrite_port.is_some()
            || front.required_auth.unwrap_or(false)
            || !front.headers.is_empty()
            || front.hsts.is_some()
            || front.tags.is_some()
            || !front.weighted_clusters.is_empty()
            || answer_status.is_some();

        let domain =
            front
                .hostname
                .parse::<DomainRule>()
                .map_err(|_| RouterError::InvalidDomain {
                    hostname: front.hostname.clone(),
                })?;

        let route = if has_policy {
            let redirect = front
                .redirect
                .and_then(|r| RedirectPolicy::try_from(r).ok())
                .unwrap_or(RedirectPolicy::Forward);
            let redirect_scheme = front
                .redirect_scheme
                .and_then(|s| RedirectScheme::try_from(s).ok())
                .unwrap_or(RedirectScheme::UseSame);
            let frontend = Frontend::new(
                &domain,
                &path_rule,
                front,
                redirect,
                redirect_scheme,
                front.redirect_template.clone(),
                front.rewrite_host.clone(),
                front.rewrite_path.clone(),
                front.rewrite_port.and_then(|p| u16::try_from(p).ok()),
                &front.headers,
                front.required_auth.unwrap_or(false),
                hsts_origin,
            )?;
            debug_assert_eq!(
                frontend.answer_status, answer_status,
                "a validated answer status reaches the stored frontend unchanged"
            );
            Route::Frontend(Rc::new(frontend))
        } else {
            match &front.cluster_id {
                Some(cluster_id) => Route::ClusterId(cluster_id.clone()),
                None => Route::Deny,
            }
        };

        Ok(BuiltFront {
            domain,
            path: path_rule,
            method: method_rule,
            headers: header_rules,
            route,
            priority: front.priority.unwrap_or(0),
        })
    }

    /// Check that `front` can replace the rule that has its identity: its
    /// hostname, path, method, header predicates and position. The router does
    /// not change, on success or on error; [`Self::commit_replacement`]
    /// installs the result, so a caller can prepare one on each listener of an
    /// address before it commits any. `hsts_origin` is that of
    /// [`Self::add_http_front_with_hsts_origin`].
    ///
    /// Takes `&mut self` because only [`TrieNode::domain_lookup_mut`] finds a
    /// leaf by the hostname as declared, wildcard and regex segments included.
    pub fn prepare_replacement(
        &mut self,
        front: &HttpFrontend,
        hsts_origin: HstsOrigin,
    ) -> Result<PreparedReplacement, RouterError> {
        let built = Self::build_http_front(front, hsts_origin)?;
        let is_replaced = |rule: &ListedRule| {
            rule.has_identity(&built.domain, &built.path, &built.method, &built.headers)
        };
        let place = match front.position {
            RulePosition::Pre => self
                .pre
                .iter()
                .any(is_replaced)
                .then_some(ReplacedPlace::Pre),
            RulePosition::Post => self
                .post
                .iter()
                .any(is_replaced)
                .then_some(ReplacedPlace::Post),
            RulePosition::Tree => tree_rule_key(&front.hostname).and_then(|(key, form)| {
                let (_, rules) = self.tree.domain_lookup_mut(key.as_bytes(), false)?;
                rules
                    .iter()
                    .any(|rule| rule.has_identity(&built.path, &built.method, &built.headers, form))
                    .then_some(ReplacedPlace::Tree(key, form))
            }),
        };
        match place {
            Some(place) => Ok(PreparedReplacement {
                place,
                front: built,
            }),
            None => Err(RouterError::ReplaceRoute(format!("{front:?}"))),
        }
    }

    /// Install a replacement prepared on this router, which nothing may have
    /// changed since. It cannot fail.
    ///
    /// The rule keeps its place among those of its priority, or goes last of
    /// its new priority. Its leaf stays, so a regex segment of the hostname
    /// keeps its rank among its siblings even when this is its only rule, and
    /// the pattern census does not change, since the path is the same.
    pub fn commit_replacement(&mut self, replacement: PreparedReplacement) {
        let PreparedReplacement { place, front } = replacement;
        let BuiltFront {
            domain,
            path,
            method,
            headers,
            route,
            priority,
        } = front;
        warn_restricting_equals_rule(&path, &route);
        let is_replaced = |rule: &ListedRule| rule.has_identity(&domain, &path, &method, &headers);
        let replaced = match place {
            ReplacedPlace::Pre => replace_rule(&mut self.pre, is_replaced, route, priority),
            ReplacedPlace::Post => replace_rule(&mut self.post, is_replaced, route, priority),
            ReplacedPlace::Tree(key, form) => self
                .tree
                .domain_lookup_mut(key.as_bytes(), false)
                .and_then(|(_, rules)| {
                    replace_rule(
                        rules,
                        |rule| rule.has_identity(&path, &method, &headers, form),
                        route,
                        priority,
                    )
                }),
        };
        debug_assert!(
            replaced.is_some(),
            "a prepared replacement must find its rule: the router changed in between",
        );
    }

    pub fn remove_http_front(&mut self, front: &HttpFrontend) -> Result<(), RouterError> {
        // Same bound as `add_http_front_with_hsts_origin`: the Pre/Post
        // arms below re-parse the hostname into a `DomainRule`.
        if front.hostname.len() > MAX_HOSTNAME_LENGTH {
            return Err(RouterError::InvalidDomain {
                hostname: front.hostname.clone(),
            });
        }

        let path_rule = PathRule::from_config(front.path.clone())
            .ok_or(RouterError::InvalidPathRule(front.path.to_string()))?;

        let method_rule = MethodRule::new(front.method.clone());

        let header_rules = HeaderRules::from_config(&front.header_predicates)?;

        let remove_success = match front.position {
            RulePosition::Pre => {
                let domain = front.hostname.parse::<DomainRule>().map_err(|_| {
                    RouterError::InvalidDomain {
                        hostname: front.hostname.clone(),
                    }
                })?;

                self.remove_pre_rule_with_headers(&domain, &path_rule, &method_rule, &header_rules)
            }
            RulePosition::Post => {
                let domain = front.hostname.parse::<DomainRule>().map_err(|_| {
                    RouterError::InvalidDomain {
                        hostname: front.hostname.clone(),
                    }
                })?;

                self.remove_post_rule_with_headers(&domain, &path_rule, &method_rule, &header_rules)
            }
            RulePosition::Tree => self.remove_tree_rule_with_headers(
                front.hostname.as_bytes(),
                &path_rule,
                &method_rule,
                &header_rules,
            ),
        };
        if !remove_success {
            return Err(RouterError::RemoveRoute(format!("{front:?}")));
        }
        Ok(())
    }

    /// [`Self::add_tree_rule_with_headers`] for a rule without header
    /// predicates.
    pub fn add_tree_rule(
        &mut self,
        hostname: &[u8],
        path: &PathRule,
        method: &MethodRule,
        cluster: &Route,
    ) -> bool {
        self.add_tree_rule_with_headers(hostname, path, method, &HeaderRules::default(), cluster)
    }

    /// Add a tree rule of priority 0. Its identity in the leaf is `(path,
    /// method, headers, form)`: rules that differ only by their header
    /// predicates coexist, and so do `x.example.net` and `x.example.net.` —
    /// one node, keyed by the hostname without its absolute-form trailing dot
    /// (`tree_rule_key`), holding one rule per spelling.
    pub fn add_tree_rule_with_headers(
        &mut self,
        hostname: &[u8],
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
        cluster: &Route,
    ) -> bool {
        self.add_tree_rule_with_priority(hostname, path, method, headers, cluster, 0)
    }

    /// [`Self::add_tree_rule_with_headers`] for a rule of any `priority`,
    /// which is not part of its identity.
    fn add_tree_rule_with_priority(
        &mut self,
        hostname: &[u8],
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
        cluster: &Route,
        priority: i32,
    ) -> bool {
        let hostname = match from_utf8(hostname) {
            Err(_) => return false,
            Ok(h) => h,
        };
        match tree_rule_key(hostname) {
            Some((hostname, form)) => {
                //FIXME: necessary ti build on stable rust (1.35), can be removed once 1.36 is there
                let mut empty = true;
                if let Some((_, paths)) = self.tree.domain_lookup_mut(hostname.as_bytes(), false) {
                    empty = false;
                    let before = paths.len();
                    if !paths
                        .iter()
                        .any(|rule| rule.has_identity(path, method, headers, form))
                    {
                        // The other spelling's twin is another rule, counted
                        // on its own: removing one twin uncounts only it.
                        let forms = PatternForms::of(path);
                        count_added_pattern(&mut self.patterns, path, &forms);
                        insert_by_priority(
                            paths,
                            TreeRule {
                                path: path.to_owned(),
                                method: method.to_owned(),
                                headers: headers.to_owned(),
                                route: cluster.to_owned(),
                                forms,
                                form,
                                priority,
                            },
                        );
                        // The insertion must add exactly one rule to the
                        // leaf, and that rule must now be present.
                        debug_assert_eq!(
                            paths.len(),
                            before + 1,
                            "inserting a tree rule must grow the leaf's rule list by exactly one",
                        );
                        debug_assert!(
                            paths
                                .iter()
                                .any(|rule| rule.has_identity(path, method, headers, form)),
                            "the freshly inserted (path, method, headers, form) rule must be present after insert",
                        );
                        return true;
                    }
                }

                if empty {
                    // Snapshot the ASCII host bytes before the move so the
                    // post-insert reachability check can re-look-up the
                    // domain. Ungated `let` (read only inside the gated
                    // assert) → dropped by the optimizer in release.
                    let inserted_host = hostname.clone().into_bytes();
                    let forms = PatternForms::of(path);
                    let counted = forms.clone();
                    let insert_result = self.tree.domain_insert(
                        hostname.into_bytes(),
                        vec![TreeRule {
                            path: path.to_owned(),
                            method: method.to_owned(),
                            headers: headers.to_owned(),
                            route: cluster.to_owned(),
                            forms,
                            form,
                            priority,
                        }],
                    );
                    // A malformed hostname reaches us straight from the
                    // control plane (`AddHttpFrontend` over the command
                    // socket, or a `LoadState` replay), so the route table
                    // rejecting it is an expected outcome, not a Sozu bug:
                    // report the failure and let the caller answer the
                    // request with an error. Shapes the trie rejects
                    // include a host ending in `/` with no openable regex
                    // segment (`example.com/`), a regex segment that is not
                    // `.`-anchored (`abc/[0-9]+/.example.com`), a segment
                    // that is not a valid regex (`/[/.example.com`), and an
                    // empty label (`.example.com`).
                    if insert_result == InsertResult::Failed {
                        // Redacted like every other router log site: the
                        // shape is what matters here. `RouterError::AddRoute`
                        // is redacting too (`route_bytes=<len>`), so the
                        // hostname itself is only visible where the main
                        // process audit-logs the request it fanned out
                        // (`crates/bin/src/command/requests.rs`) -- correlate by
                        // timestamp to identify the offending frontend.
                        error!(
                            "{} the route table rejected a malformed hostname, hostname_bytes={}",
                            log_module_context!(),
                            inserted_host.len(),
                        );
                        return false;
                    }
                    // A fresh domain must now be reachable, carrying the
                    // single rule just inserted. Use `domain_lookup_mut`
                    // (not the immutable `domain_lookup`): only the `_mut`
                    // resolver handles a literal wildcard key (`*.sozu.io`)
                    // via its `partial_key == b"*"` segment case, which is
                    // exactly the resolution the append branch above relies
                    // on. The immutable `lookup` lacks that case and would
                    // miss wildcard entries.
                    debug_assert!(
                        self.tree
                            .domain_lookup_mut(&inserted_host, false)
                            .is_some_and(|(_, paths)| paths
                                .iter()
                                .any(|rule| rule.has_identity(path, method, headers, form))),
                        "a freshly inserted tree domain must resolve to its inserted rule",
                    );
                    // `Existing` stored nothing, so there is nothing to count.
                    if insert_result == InsertResult::Ok {
                        count_added_pattern(&mut self.patterns, path, &counted);
                    }
                    return true;
                }

                false
            }
            None => false,
        }
    }

    /// [`Self::remove_tree_rule_with_headers`] for a rule without header
    /// predicates.
    pub fn remove_tree_rule(
        &mut self,
        hostname: &[u8],
        path: &PathRule,
        method: &MethodRule,
        // _cluster: &Route,
    ) -> bool {
        self.remove_tree_rule_with_headers(hostname, path, method, &HeaderRules::default())
    }

    /// Remove the tree rule whose identity is `(path, method, headers,
    /// form)`; a rule that differs only by its header predicates stays, and
    /// so does the rule of the other spelling of the same hostname
    /// (`x.example.net` against `x.example.net.`).
    pub fn remove_tree_rule_with_headers(
        &mut self,
        hostname: &[u8],
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
    ) -> bool {
        let hostname = match from_utf8(hostname) {
            Err(_) => return false,
            Ok(h) => h,
        };
        match tree_rule_key(hostname) {
            Some((hostname, form)) => {
                let should_delete = {
                    let paths_opt = self.tree.domain_lookup_mut(hostname.as_bytes(), false);

                    if let Some((_, paths)) = paths_opt {
                        // Only the evicted rule is uncounted: the twin of the
                        // other spelling stays, and so does its count.
                        let census = &mut self.patterns;
                        paths.retain(|rule| {
                            let kept = !rule.has_identity(path, method, headers, form);
                            if !kept {
                                census.remove(&rule.forms);
                            }
                            kept
                        });
                        // `retain` evicts every matching (path, method,
                        // headers, form) rule; none may survive the filter.
                        debug_assert!(
                            !paths
                                .iter()
                                .any(|rule| rule.has_identity(path, method, headers, form)),
                            "remove must evict every matching (path, method, headers, form) rule from the leaf",
                        );
                    }

                    paths_opt
                        .as_ref()
                        .map(|(_, paths)| paths.is_empty())
                        .unwrap_or(false)
                };

                if should_delete {
                    let removed_host = hostname.clone().into_bytes();
                    self.tree.domain_remove(&hostname.into_bytes());
                    // Dropping the last rule must make the whole domain
                    // unreachable — no stranded empty leaf left behind.
                    // `domain_lookup_mut` resolves literal wildcard keys
                    // (`*.sozu.io`), so this genuinely verifies wildcard
                    // entries are gone too (the immutable `lookup` lacks
                    // the `partial_key == b"*"` case and would always read
                    // None for a wildcard host, weakening the check).
                    debug_assert!(
                        self.tree.domain_lookup_mut(&removed_host, false).is_none(),
                        "a domain whose last rule was removed must be unreachable",
                    );
                }

                true
            }
            None => false,
        }
    }

    /// Walk every route and re-materialise the response-side HSTS edit
    /// on frontends that inherited from the listener default. Operator
    /// per-frontend HSTS overrides (`inherits_listener_hsts == false`)
    /// are left untouched.
    ///
    /// Called from `crates/proto/src/https.rs::HttpsListener::update_config` when
    /// an `UpdateHttpsListenerConfig.hsts` patch is applied, and from
    /// `HttpsProxy::add_listener` (`crates/proto/src/https.rs`) when a listener copies the routes of a
    /// sibling on the same address, so each listener resolves inheritance
    /// against its own default.
    ///
    /// Two refresh paths:
    ///
    /// 1. **`Route::Frontend(rc)` with `inherits_listener_hsts == true`**:
    ///    rebuild `headers_response` by dropping any existing
    ///    `Strict-Transport-Security` entry and appending a freshly
    ///    rendered one when `new_hsts` resolves to an enabled value
    ///    (`enabled = Some(true)`). The existing operator
    ///    `Append`/`Set` response headers stay in place. An inheriting
    ///    frontend added while the listener had no default holds no
    ///    `Strict-Transport-Security` entry yet and gains one here.
    ///
    /// 2. **`Route::ClusterId(id)` and `Route::Deny`** (lightweight
    ///    "no policy" shapes): when `new_hsts` resolves to enabled,
    ///    promote in place to a minimal `Route::Frontend(rc)` carrying
    ///    just the HSTS edit on `headers_response` (and
    ///    `inherits_listener_hsts == true` so subsequent patches keep
    ///    refreshing the entry). Routing semantics are preserved — the
    ///    promoted Frontend forwards / denies identically to the
    ///    original variant — and the promoted entry now participates
    ///    in path 1 on every later patch. When `new_hsts` resolves to
    ///    "no HSTS" (None / disabled), lightweight routes are left
    ///    untouched (no allocation is created just to hold an empty
    ///    HSTS edit).
    ///
    /// Path 2 fixes the case where a frontend was added without any
    /// per-frontend policy field (the routing fast path stores it as
    /// `Route::ClusterId` / `Route::Deny`, NOT `Route::Frontend`). Before
    /// this two-path walk, listener-default HSTS patches silently
    /// skipped every such "no-policy" frontend — which on a typical
    /// Clever Cloud `cleverapps.io` shared listener was 99 % of the
    /// frontends.
    ///
    /// Returns the number of frontends touched. For path 1, refreshed
    /// frontends where the new policy resolves to "no HSTS" are still
    /// counted (the existing HSTS edit is stripped). For path 2, only
    /// frontends actually promoted (i.e. `new_hsts` enabled) are
    /// counted, since "no HSTS" is a no-op on the lightweight shape.
    pub fn refresh_inheriting_hsts(&mut self, new_hsts: Option<&HstsConfig>) -> usize {
        let mut refreshed = 0usize;
        // Pre-compute the listener-default HSTS edit ONCE so every
        // visited frontend in this patch shares the same `Rc`-backed
        // key / val allocation. `Some(_)` doubles as the "promote
        // lightweight routes" gate — there is no point allocating a
        // promoted Frontend just to hold an empty headers_response.
        // See `build_listener_hsts_edit`'s rustdoc for the
        // ~1.5 M-allocation-per-worker savings on cleverapps.io.
        let new_edit = build_listener_hsts_edit(new_hsts);
        let new_edit_ref = new_edit.as_ref();
        let promote_lightweight = new_edit_ref.is_some();
        let mut visit = |route: &mut Route| match route {
            Route::Frontend(rc) => {
                if rc.inherits_listener_hsts {
                    let new_frontend = rebuild_with_listener_hsts(rc, new_edit_ref);
                    *rc = Rc::new(new_frontend);
                    refreshed += 1;
                }
            }
            Route::ClusterId(id) => {
                if promote_lightweight {
                    let promoted = rebuild_with_listener_hsts(
                        &Frontend::minimal_forward(id.clone()),
                        new_edit_ref,
                    );
                    *route = Route::Frontend(Rc::new(promoted));
                    refreshed += 1;
                }
            }
            Route::Deny => {
                if promote_lightweight {
                    let promoted =
                        rebuild_with_listener_hsts(&Frontend::minimal_deny(), new_edit_ref);
                    *route = Route::Frontend(Rc::new(promoted));
                    refreshed += 1;
                }
            }
        };

        for rule in self.pre.iter_mut() {
            visit(&mut rule.route);
        }
        self.tree.for_each_value_mut(&mut |paths| {
            for rule in paths.iter_mut() {
                visit(&mut rule.route);
            }
        });
        for rule in self.post.iter_mut() {
            visit(&mut rule.route);
        }
        refreshed
    }

    /// [`Self::add_pre_rule_with_headers`] for a rule without header
    /// predicates.
    pub fn add_pre_rule(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        cluster_id: &Route,
    ) -> bool {
        self.add_pre_rule_with_headers(domain, path, method, &HeaderRules::default(), cluster_id)
    }

    /// Add a pre-rule of priority 0. Its identity is `(domain, path, method,
    /// headers)`: rules that differ only by their header predicates coexist.
    pub fn add_pre_rule_with_headers(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
        cluster_id: &Route,
    ) -> bool {
        self.add_pre_rule_with_priority(domain, path, method, headers, cluster_id, 0)
    }

    /// [`Self::add_pre_rule_with_headers`] for a rule of any `priority`,
    /// which is not part of its identity.
    fn add_pre_rule_with_priority(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
        cluster_id: &Route,
        priority: i32,
    ) -> bool {
        let before = self.pre.len();
        if !self
            .pre
            .iter()
            .any(|rule| rule.has_identity(domain, path, method, headers))
        {
            let forms = PatternForms::of(path);
            count_added_pattern(&mut self.patterns, path, &forms);
            insert_by_priority(
                &mut self.pre,
                ListedRule {
                    domain: domain.to_owned(),
                    path: path.to_owned(),
                    method: method.to_owned(),
                    headers: headers.to_owned(),
                    route: cluster_id.to_owned(),
                    forms,
                    priority,
                },
            );
            // A new pre-rule grows the list by exactly one and is now
            // present (dedup of the same triple is the caller's `false`
            // path, not this one).
            debug_assert_eq!(
                self.pre.len(),
                before + 1,
                "adding a unique pre-rule must insert exactly one entry",
            );
            debug_assert!(
                self.pre
                    .iter()
                    .any(|rule| rule.has_identity(domain, path, method, headers)),
                "the freshly added pre-rule must be present",
            );
            true
        } else {
            debug_assert_eq!(
                self.pre.len(),
                before,
                "a duplicate pre-rule must not change the list length",
            );
            false
        }
    }

    /// [`Self::add_post_rule_with_headers`] for a rule without header
    /// predicates.
    pub fn add_post_rule(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        cluster_id: &Route,
    ) -> bool {
        self.add_post_rule_with_headers(domain, path, method, &HeaderRules::default(), cluster_id)
    }

    /// Add a post-rule of priority 0. Its identity is `(domain, path, method,
    /// headers)`: rules that differ only by their header predicates coexist.
    pub fn add_post_rule_with_headers(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
        cluster_id: &Route,
    ) -> bool {
        self.add_post_rule_with_priority(domain, path, method, headers, cluster_id, 0)
    }

    /// [`Self::add_post_rule_with_headers`] for a rule of any `priority`,
    /// which is not part of its identity.
    fn add_post_rule_with_priority(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
        cluster_id: &Route,
        priority: i32,
    ) -> bool {
        let before = self.post.len();
        if !self
            .post
            .iter()
            .any(|rule| rule.has_identity(domain, path, method, headers))
        {
            let forms = PatternForms::of(path);
            count_added_pattern(&mut self.patterns, path, &forms);
            insert_by_priority(
                &mut self.post,
                ListedRule {
                    domain: domain.to_owned(),
                    path: path.to_owned(),
                    method: method.to_owned(),
                    headers: headers.to_owned(),
                    route: cluster_id.to_owned(),
                    forms,
                    priority,
                },
            );
            debug_assert_eq!(
                self.post.len(),
                before + 1,
                "adding a unique post-rule must insert exactly one entry",
            );
            debug_assert!(
                self.post
                    .iter()
                    .any(|rule| rule.has_identity(domain, path, method, headers)),
                "the freshly added post-rule must be present",
            );
            true
        } else {
            debug_assert_eq!(
                self.post.len(),
                before,
                "a duplicate post-rule must not change the list length",
            );
            false
        }
    }

    /// [`Self::remove_pre_rule_with_headers`] for a rule without header
    /// predicates.
    pub fn remove_pre_rule(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
    ) -> bool {
        self.remove_pre_rule_with_headers(domain, path, method, &HeaderRules::default())
    }

    /// Remove the pre-rule whose identity is `(domain, path, method,
    /// headers)`; a rule that differs only by its header predicates stays.
    pub fn remove_pre_rule_with_headers(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
    ) -> bool {
        let before = self.pre.len();
        match self
            .pre
            .iter()
            .position(|rule| rule.has_identity(domain, path, method, headers))
        {
            None => {
                debug_assert_eq!(
                    self.pre.len(),
                    before,
                    "a no-op pre-rule removal must not change the list length",
                );
                false
            }
            Some(index) => {
                debug_assert!(index < self.pre.len(), "found index must be in bounds");
                let removed = self.pre.remove(index);
                self.patterns.remove(&removed.forms);
                // Exactly one entry left, and the triple is now gone.
                debug_assert_eq!(
                    self.pre.len() + 1,
                    before,
                    "removing a pre-rule must drop exactly one entry",
                );
                debug_assert!(
                    !self
                        .pre
                        .iter()
                        .any(|rule| rule.has_identity(domain, path, method, headers)),
                    "the removed pre-rule must no longer be present",
                );
                true
            }
        }
    }

    /// [`Self::remove_post_rule_with_headers`] for a rule without header
    /// predicates.
    pub fn remove_post_rule(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
    ) -> bool {
        self.remove_post_rule_with_headers(domain, path, method, &HeaderRules::default())
    }

    /// Remove the post-rule whose identity is `(domain, path, method,
    /// headers)`; a rule that differs only by its header predicates stays.
    pub fn remove_post_rule_with_headers(
        &mut self,
        domain: &DomainRule,
        path: &PathRule,
        method: &MethodRule,
        headers: &HeaderRules,
    ) -> bool {
        let before = self.post.len();
        match self
            .post
            .iter()
            .position(|rule| rule.has_identity(domain, path, method, headers))
        {
            None => {
                debug_assert_eq!(
                    self.post.len(),
                    before,
                    "a no-op post-rule removal must not change the list length",
                );
                false
            }
            Some(index) => {
                debug_assert!(index < self.post.len(), "found index must be in bounds");
                let removed = self.post.remove(index);
                self.patterns.remove(&removed.forms);
                debug_assert_eq!(
                    self.post.len() + 1,
                    before,
                    "removing a post-rule must drop exactly one entry",
                );
                debug_assert!(
                    !self
                        .post
                        .iter()
                        .any(|rule| rule.has_identity(domain, path, method, headers)),
                    "the removed post-rule must no longer be present",
                );
                true
            }
        }
    }

    /// Returns true if any route (pre, tree, or post) is declared with the given
    /// hostname, in the same spelling: with the absolute-form trailing dot when
    /// `hostname` has it, without it when it has not.
    ///
    /// This is used after removing a frontend to decide whether the hostname's
    /// tags should be cleaned up. Tags must only be removed when no routes remain.
    /// The listener caches tags under the declared hostname, so
    /// `x.example.net` and `x.example.net.` are two entries: removing one
    /// spelling must drop its entry even while the other spelling, which
    /// routes the same requests, stays installed. So must removing a hostname
    /// that `*`, a wildcard or a regex still serves: each has its own entry.
    pub fn has_hostname(&self, hostname: &str) -> bool {
        // Tree rules (exact match only, no wildcard resolution), under the key
        // and form the add path derived. Lowercasing first keeps what this arm
        // always looked up for a hostname whose regex segment carries uppercase.
        if let Some((key, form)) = tree_rule_key(&hostname.to_ascii_lowercase())
            && self
                .tree
                .domain_lookup(key.as_bytes(), false)
                .is_some_and(|(_, rules)| rules.iter().any(|rule| rule.form == form))
        {
            return true;
        }
        if self.pre.is_empty() && self.post.is_empty() {
            return false;
        }
        // Pre and post rules, compared with the rule that the add path makes of
        // this hostname, under the same bound.
        hostname.len() <= MAX_HOSTNAME_LENGTH
            && hostname.parse::<DomainRule>().is_ok_and(|domain| {
                self.pre
                    .iter()
                    .chain(&self.post)
                    .any(|rule| rule.domain == domain)
            })
    }
}

/// Pick the rule a trie leaf serves `path`, `method` and `headers` with, or
/// `None` when the leaf carries nothing for this request: the one
/// [`select_tree_rule`] picks among the rules of the highest priority that has
/// one.
///
/// A function of its own so that [`Router::select`] can call it twice, as the
/// acceptance predicate of the trie walk and to take the rule of the leaf that
/// was accepted: a hostname candidate that selects nothing must not end the
/// lookup (sozu#1351). Two copies of this would drift, and the drift would be a
/// route that the trie accepted and the router then refused to serve.
#[inline]
fn select_leaf_rule<'a>(
    path_rules: &'a [TreeRule],
    path: &[u8],
    method: &Method,
    headers: &dyn RequestHeaders,
    patterns: Patterns,
) -> Option<(&'a PathRule, &'a Route)> {
    select_by_priority(path_rules, |path_rules| {
        select_tree_rule(path_rules, path, method, headers, patterns)
    })
}

/// Pick the rule that serves `path`, `method` and `headers` among
/// `path_rules`, the rules of one trie leaf within one priority
/// ([`select_by_priority`]), or `None` when they carry nothing for this
/// request.
///
/// An `EQUALS`/`REGEX`/`REGEX_PATH` rule whose `method` matches exactly wins
/// immediately; otherwise the longest matching `PREFIX` wins, with a
/// method-less rule competing on equal footing. Rules whose `method` is
/// set and does not match are skipped entirely — which is why a longer
/// prefix can lose to a shorter one (`doc/configure.md`, "Path matching
/// precedence within a frontend").
///
/// Header predicates (sozu-proxy/sozu#1253) split the rules of one priority
/// into two classes, each selected by the rule above: a rule whose predicates
/// all hold outranks every rule without predicates, and a rule whose
/// predicates do not all hold is skipped like a rule whose method does not
/// match. Rules without predicates select exactly as they always did, and
/// declaration order never decides between a canary and its base.
///
/// The two spellings of a hostname share one leaf, `x.example.net` and
/// `x.example.net.` naming one host. Within one priority, the rules declared
/// without the dot are selected first, by the rule above; the rules declared
/// with it only answer a request that none of them matches. A request the
/// relative spelling has a rule for is therefore answered by that rule,
/// unless a rule of the absolute spelling has a higher priority, and the
/// answer does not depend on the order the two spellings
/// were added in, which a state replay does not keep (it replays the two
/// spellings as two hostnames, in key order, where `x.example.net.;` sorts
/// before `x.example.net;`). The leaf as a whole now answers both
/// spellings, so a leaf holding only dotted rules outranks a wildcard or
/// regex leaf that used to answer the spelling without the dot
/// (`doc/configure.md`, "Hostname case").
fn select_tree_rule<'a>(
    path_rules: &'a [TreeRule],
    path: &[u8],
    method: &Method,
    headers: &dyn RequestHeaders,
    patterns: Patterns,
) -> Option<(&'a PathRule, &'a Route)> {
    let relative = select_tree_rule_of_form(
        path_rules,
        HostnameForm::Relative,
        path,
        method,
        headers,
        patterns,
    );
    let selected = relative.or_else(|| {
        select_tree_rule_of_form(
            path_rules,
            HostnameForm::Absolute,
            path,
            method,
            headers,
            patterns,
        )
    });
    // Pair: the selected rule is one of those given, declared in the
    // relative form whenever a relative rule answered, in the absolute
    // form otherwise.
    debug_assert!(
        selected.is_none_or(|(selected_rule, _)| path_rules.iter().any(|rule| {
            std::ptr::eq(&rule.path, selected_rule)
                && rule.form
                    == if relative.is_some() {
                        HostnameForm::Relative
                    } else {
                        HostnameForm::Absolute
                    }
        })),
        "within one priority, a rule declared with the dot must never answer a request a rule declared without it matches",
    );
    debug_assert!(
        relative.is_none() || selected == relative,
        "within one priority, a relative-form answer must never be replaced",
    );
    selected
}

/// [`select_tree_rule`] over the rules declared in `wanted` form only.
fn select_tree_rule_of_form<'a>(
    path_rules: &'a [TreeRule],
    wanted: HostnameForm,
    path: &[u8],
    method: &Method,
    headers: &dyn RequestHeaders,
    patterns: Patterns,
) -> Option<(&'a PathRule, &'a Route)> {
    let mut predicated = TreeSelection::default();
    let mut unpredicated = TreeSelection::default();

    for TreeRule {
        path: rule,
        method: method_rule,
        headers: header_rules,
        route,
        forms,
        form,
        priority: _,
    } in path_rules
    {
        if *form != wanted {
            continue;
        }
        let class = if header_rules.is_empty() {
            &mut unpredicated
        } else {
            &mut predicated
        };
        // A class that already holds an exact winner takes no other rule:
        // this is the historical early return, per class.
        if class.exact {
            continue;
        }
        let path_result = rule.matches_as(forms, path, patterns);
        if path_result == PathRuleResult::None {
            continue;
        }
        let method_result = method_rule.matches(method);
        if method_result == MethodRuleResult::None {
            continue;
        }
        // Headers are read last, and only for a rule that could otherwise
        // serve this request.
        if !header_rules.is_empty() && !header_rules.matches(headers) {
            continue;
        }
        class.offer(path_result, method_result, path.len(), rule, route);
        if predicated.exact {
            // Nothing outranks an exact match among satisfied predicates.
            break;
        }
    }

    // A predicate-free rule may only be served when no satisfied
    // predicated rule exists: the pair below is the class precedence.
    debug_assert!(
        !predicated.exact || predicated.matched.is_some(),
        "an exact selection must carry its rule",
    );
    predicated.matched.or(unpredicated.matched)
}

/// One class of [`select_tree_rule`]'s scan: the historical
/// longest-prefix / exact-method selection, run over the rules of that
/// class only.
#[derive(Default)]
struct TreeSelection<'a> {
    prefix_length: usize,
    matched: Option<(&'a PathRule, &'a Route)>,
    /// An `EQUALS`/`REGEX`/`REGEX_PATH` rule with an exactly matching method was taken:
    /// the class is decided.
    exact: bool,
}

impl<'a> TreeSelection<'a> {
    fn offer(
        &mut self,
        path_result: PathRuleResult,
        method_result: MethodRuleResult,
        path_len: usize,
        rule: &'a PathRule,
        route: &'a Route,
    ) {
        debug_assert!(!self.exact, "a decided class must not take another rule");
        debug_assert!(
            path_result != PathRuleResult::None && method_result != MethodRuleResult::None,
            "only a rule that matches path and method is offered",
        );
        match path_result {
            PathRuleResult::Regex | PathRuleResult::Equals => match method_result {
                MethodRuleResult::Equals => {
                    self.matched = Some((rule, route));
                    self.exact = true;
                }
                MethodRuleResult::All => {
                    self.prefix_length = path_len;
                    self.matched = Some((rule, route));
                }
                MethodRuleResult::None => {}
            },
            PathRuleResult::Prefix(size) => {
                if size >= self.prefix_length {
                    // FIXME: the rule order will be important here
                    // Longest-prefix wins: the selected length is
                    // monotonically non-decreasing across the candidate
                    // scan.
                    debug_assert!(
                        size >= self.prefix_length,
                        "longest-prefix selection must never shrink the match length",
                    );
                    self.prefix_length = size;
                    self.matched = Some((rule, route));
                }
            }
            PathRuleResult::None => {}
        }
    }
}

/// Pick the rule that serves the request among `rules`, the rules of the pre
/// or post list within one priority ([`select_by_priority`]), or `None` when
/// none of them matches it.
///
/// The first rule in declaration order whose domain, path and method match
/// wins — except that a rule whose header predicates all hold outranks
/// every rule without predicates (sozu-proxy/sozu#1253), the same class
/// precedence [`select_tree_rule`] applies to a trie leaf. A rule whose
/// predicates do not all hold is skipped, and so is a rule whose domain is
/// declared in absolute form (`x.example.net.`) when a rule of the same
/// priority declared in relative form for the same domain (`x.example.net`)
/// matches the request too, as [`select_tree_rule`] does: within one
/// priority, the relative spelling answers wherever it has a rule, whatever
/// the order of the two in the list.
fn select_listed_rule<'a>(
    rules: &'a [ListedRule],
    hostname: &[u8],
    path: &[u8],
    method: &Method,
    headers: &dyn RequestHeaders,
    patterns: Patterns,
) -> Option<&'a ListedRule> {
    let mut unpredicated = None;
    for entry in rules {
        let ListedRule {
            domain: domain_rule,
            path: path_rule,
            method: method_rule,
            headers: header_rules,
            forms,
            ..
        } = entry;
        // Once a predicate-free rule is held, only a predicated one can
        // still change the answer.
        if unpredicated.is_some() && header_rules.is_empty() {
            continue;
        }
        if !(domain_rule.matches(hostname)
            && path_rule.matches_as(forms, path, patterns) != PathRuleResult::None
            && method_rule.matches(method) != MethodRuleResult::None)
        {
            continue;
        }
        if domain_rule.yields_to_relative_twin(path, method, headers, rules, patterns) {
            continue;
        }
        if header_rules.is_empty() {
            unpredicated = Some(entry);
        } else if header_rules.matches(headers) {
            return Some(entry);
        }
    }
    debug_assert!(
        unpredicated.is_none_or(|rule: &ListedRule| rule.headers.is_empty()),
        "the fallback of a listed selection must be a predicate-free rule",
    );
    unpredicated
}

/// The request headers a [`Router`] lookup may read to evaluate header
/// predicates (sozu-proxy/sozu#1253).
pub trait RequestHeaders {
    /// The value of the FIRST occurrence of the header `name`, compared
    /// ASCII-case-insensitively (RFC 9110 §5.1), as the request carried it
    /// but for the leading and trailing SP / HTAB that HTTP/1.1 and HTTP/2
    /// both strip (`write_regular_header`, `crates/proto/src/protocol/mux/pkawa.rs`);
    /// `None` when the request does not carry it.
    fn header(&self, name: &[u8]) -> Option<&[u8]>;
}

/// A request without any header, for lookups that have none to offer.
pub struct NoHeaders;

impl RequestHeaders for NoHeaders {
    fn header(&self, _name: &[u8]) -> Option<&[u8]> {
        None
    }
}

/// How one [`HeaderRule`] tests the value of its header.
#[derive(Clone, Debug)]
enum HeaderMatch {
    Exact(Vec<u8>),
    /// Anchored at both ends, like a `REGEX` path rule ([`anchored_regex`]).
    Regex(Regex),
    Present,
}

impl PartialEq for HeaderMatch {
    /// `Regex` carries no `PartialEq`: patterns compare by source, as
    /// [`PathRule`]'s do.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (HeaderMatch::Exact(a), HeaderMatch::Exact(b)) => a == b,
            (HeaderMatch::Regex(a), HeaderMatch::Regex(b)) => a.as_str() == b.as_str(),
            (HeaderMatch::Present, HeaderMatch::Present) => true,
            _ => false,
        }
    }
}

/// One compiled header predicate: a lowercased header name and its test.
#[derive(Clone, Debug, PartialEq)]
struct HeaderRule {
    name: Vec<u8>,
    matcher: HeaderMatch,
}

impl HeaderRule {
    fn matches(&self, headers: &dyn RequestHeaders) -> bool {
        let Some(value) = headers.header(&self.name) else {
            return false;
        };
        match &self.matcher {
            HeaderMatch::Exact(expected) => value == expected.as_slice(),
            HeaderMatch::Regex(regex) => {
                let start = clock::now();
                let is_a_match = regex.is_match(value);
                time!(
                    names::event_loop::REGEX_MATCHING_TIME,
                    (clock::now() - start).as_millis()
                );
                is_a_match
            }
            HeaderMatch::Present => true,
        }
    }

    /// The canonical sort key of a rule within a [`HeaderRules`].
    fn sort_key(&self) -> (&[u8], u8, &[u8]) {
        match &self.matcher {
            HeaderMatch::Exact(value) => (&self.name, 0, value),
            HeaderMatch::Regex(regex) => (&self.name, 1, regex.as_str().as_bytes()),
            HeaderMatch::Present => (&self.name, 2, b""),
        }
    }
}

/// The header predicates of one route-table rule (sozu-proxy/sozu#1253):
/// a conjunction, empty for a rule without predicates.
///
/// It is part of the rule's identity: [`Router`]'s add and remove paths
/// compare it alongside the path and method, so a canary rule that differs
/// from its base only by a predicate coexists with it, and removing one
/// leaves the other. The rules are kept in a canonical order, so two
/// spellings of one conjunction (other declaration order, other name case)
/// are one rule — the same canonicalisation the `ConfigState` key applies
/// (`RequestHttpFrontend`'s `Display` in `crates/command/src/request.rs`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeaderRules(Vec<HeaderRule>);

impl HeaderRules {
    /// Compile a frontend's predicates, held to
    /// [`validate_header_predicate`] first. A `regex` value is compiled
    /// anchored, refused when it does not compile exactly like a `REGEX`
    /// path rule (the private `anchored_regex` helper compiles both).
    pub fn from_config(predicates: &[HeaderPredicate]) -> Result<Self, RouterError> {
        let mut rules = Vec::with_capacity(predicates.len());
        for (index, predicate) in predicates.iter().enumerate() {
            validate_header_predicate(predicate)
                .map_err(|reason| RouterError::InvalidHeaderPredicate { index, reason })?;
            let value = predicate.value.as_deref().unwrap_or_default();
            let matcher = match HeaderMatchKind::try_from(predicate.kind) {
                Ok(HeaderMatchKind::Exact) => HeaderMatch::Exact(value.as_bytes().to_owned()),
                Ok(HeaderMatchKind::Regex) => HeaderMatch::Regex(anchored_regex(value).ok_or(
                    RouterError::InvalidHeaderPredicate {
                        index,
                        reason: "the regex value does not compile",
                    },
                )?),
                Ok(HeaderMatchKind::Present) => HeaderMatch::Present,
                Err(_) => {
                    return Err(RouterError::InvalidHeaderPredicate {
                        index,
                        reason: "unknown match kind",
                    });
                }
            };
            rules.push(HeaderRule {
                name: predicate.name.as_bytes().to_ascii_lowercase(),
                matcher,
            });
        }
        rules.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        rules.dedup();
        debug_assert!(
            rules.len() <= predicates.len(),
            "compiling predicates never adds a rule",
        );
        debug_assert!(
            rules.is_empty() == predicates.is_empty(),
            "a frontend has predicates exactly when its rule does",
        );
        Ok(HeaderRules(rules))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether every predicate holds for `headers`. True for an empty
    /// conjunction, which never reads `headers`.
    pub fn matches(&self, headers: &dyn RequestHeaders) -> bool {
        self.0.iter().all(|rule| rule.matches(headers))
    }
}

/// ASCII-lowercase a hostname for routing and drop the single trailing dot
/// of its absolute form ([`split_absolute_form`]), borrowing it when it
/// needs no lowercasing.
///
/// RFC 9110 §4.2.3 makes the host case-insensitive, and every configured
/// hostname LABEL is lowercased on the way into the route table:
/// [`Router::add_tree_rule`] runs it through [`tree_hostname_to_ascii`]
/// and [`DomainRule::from_str`] through `idna::domain_to_ascii`. (A
/// `/`-delimited regex segment is exempt on both paths and is folded at
/// compile time instead; see [`tree_hostname_to_ascii`].) The lookup key
/// has to be normalised
/// the same way, or [`Router::lookup`]'s byte-exact trie walk and the
/// byte-exact `DomainRule::Exact` / `DomainRule::Wildcard` comparisons
/// can never match an uppercase `Host:` header — and no configuration
/// fixes it, because declaring the frontend in uppercase gets lowercased
/// too.
///
/// The scan is the whole cost on the common path: a host that is already
/// lowercase — every host a conforming client sends — is borrowed, so
/// the datapath allocates only for the requests that actually carry
/// uppercase. This runs once per request, so the distinction is not
/// academic.
///
/// Deliberately ASCII-only and deliberately NOT a full
/// `idna::domain_to_ascii` round trip: `hostname_and_port`
/// (`crates/proto/src/protocol/kawa_h1/parser.rs`) only admits bytes matching
/// `is_hostname_char`, all of which are ASCII, so there is no non-ASCII
/// host to punycode here, and a per-request IDNA pass would be a real
/// datapath cost for a case that cannot occur.
///
/// The trailing dot goes for the same reason the case does: no rule
/// compares with it (the trie is keyed without it, each leaf recording the
/// declared form, and a `PRE`/`POST` `Exact` or `Wildcard` rule keeps the
/// declared spelling but drops the dot in `DomainRule::matches`), so
/// `Host: admin.example.com.` must reach the
/// `admin.example.com` frontend — and run its Basic auth or deny policy —
/// instead of falling through to whatever `POST` rule admits the dotted
/// spelling. The TLS side already treats the two spellings as one host
/// (`authority_matched_cert_name` in `crates/proto/src/protocol/mux/router.rs`), so
/// routing them apart contradicted the SNI binding. Removing a slice
/// suffix borrows like the lowercase case does.
fn normalize_hostname(hostname: &str) -> Cow<'_, str> {
    let (relative, _) = split_absolute_form(hostname);
    let normalized = if relative.as_bytes().iter().any(u8::is_ascii_uppercase) {
        Cow::Owned(relative.to_ascii_lowercase())
    } else {
        Cow::Borrowed(relative)
    };
    debug_assert!(
        !normalized.as_bytes().iter().any(u8::is_ascii_uppercase),
        "a normalised host carries no uppercase byte",
    );
    debug_assert_eq!(
        split_absolute_form(&normalized).1,
        HostnameForm::Relative,
        "a normalised host carries no absolute-form trailing dot",
    );
    normalized
}

/// How a configured hostname was spelled: with or without the single
/// trailing dot of the DNS absolute form (RFC 1034 §3.1). The router
/// treats both spellings as one host; a rule records which one it was
/// declared with so that `x.example.net` and `x.example.net.` stay two
/// rules, added and removed independently, as they are two frontends in
/// the configuration state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostnameForm {
    /// No trailing dot: `admin.example.com`.
    Relative,
    /// One trailing dot after a non-empty label: `admin.example.com.`.
    Absolute,
}

/// Split the absolute-form trailing dot off `hostname`: `admin.example.com.`
/// is `(admin.example.com, Absolute)`, `admin.example.com` is
/// `(admin.example.com, Relative)`.
///
/// Exactly one dot, and only after a label: the byte before it must be
/// neither `.` nor `/`. `admin.example.com..` (two dots) and a bare `.`
/// therefore stay as they are, and so do `/a/.` and `x./y/.`, where the
/// dot follows a regex segment and starts an empty label that adding a
/// frontend refuses. An empty inner label (`admin..example.com`) is not a trailing
/// dot and is never touched. Every hostname that enters the router or is
/// compared by it goes through this one function: the lookup key in
/// [`normalize_hostname`], a tree rule's key in [`tree_rule_key`] (before
/// and after its IDNA conversion), a pre/post `Exact` or `Wildcard` pattern
/// in [`DomainRule::matches`] and its wildcard capture.
fn split_absolute_form(hostname: &str) -> (&str, HostnameForm) {
    let bytes = hostname.as_bytes();
    let (relative, form) = match bytes {
        [.., last, b'.'] if *last != b'.' && *last != b'/' => {
            // The removed byte is the ASCII `.`, so the cut is on a char
            // boundary.
            (&hostname[..hostname.len() - 1], HostnameForm::Absolute)
        }
        _ => (hostname, HostnameForm::Relative),
    };
    debug_assert!(
        match form {
            HostnameForm::Absolute =>
                relative.len() + 1 == hostname.len() && !relative.ends_with('.'),
            HostnameForm::Relative => relative.len() == hostname.len(),
        },
        "the absolute form removes exactly one trailing dot and nothing else",
    );
    debug_assert!(
        hostname.starts_with(relative),
        "the relative spelling is a prefix of the configured one",
    );
    (relative, form)
}

/// The trie key and the form of a `RulePosition::Tree` hostname: the one
/// derivation [`Router::add_tree_rule_with_headers`],
/// [`Router::remove_tree_rule_with_headers`] and [`Router::has_hostname`]
/// share, so a rule is removed, and its tags kept, under the key it was
/// added with.
///
/// The ASCII trailing dot is split first, because the regex grammar of
/// [`tree_hostname_to_ascii`] has no label after a trailing dot. A
/// trailing U+3002, U+FF0E or U+FF61 is not that dot, so
/// [`split_absolute_form`] leaves it, but IDNA maps it to `.` in the
/// conversion: the converted key then ends in the absolute-form dot, which
/// no lookup key carries ([`normalize_hostname`] removes it). That dot is
/// split there instead, so `x.example。` is `(x.example, Absolute)`, as
/// [`DomainRule::form`] decides for the same `PRE`/`POST` hostname. Two
/// trailing dots once converted (`x.example。.`) are not the absolute form,
/// as `x.example..` is not, so that hostname is converted whole and kept
/// as it is, again as a `PRE`/`POST` rule keeps it.
fn tree_rule_key(hostname: &str) -> Option<(String, HostnameForm)> {
    let (declared, declared_form) = split_absolute_form(hostname);
    let converted = tree_hostname_to_ascii(declared)?;
    let converted_form = split_absolute_form(&converted).1;
    let (key, form) = match (declared_form, converted_form) {
        (form, HostnameForm::Relative) => (converted, form),
        (HostnameForm::Relative, HostnameForm::Absolute) => (
            split_absolute_form(&converted).0.to_owned(),
            HostnameForm::Absolute,
        ),
        (HostnameForm::Absolute, HostnameForm::Absolute) => {
            (tree_hostname_to_ascii(hostname)?, HostnameForm::Relative)
        }
    };
    debug_assert_eq!(
        split_absolute_form(&key).1,
        HostnameForm::Relative,
        "a trie key never ends in the absolute-form dot",
    );
    debug_assert_eq!(
        form == HostnameForm::Absolute,
        (declared_form == HostnameForm::Absolute) != (converted_form == HostnameForm::Absolute),
        "a tree rule is absolute when exactly one trailing dot was split, before or after the conversion",
    );
    Some((key, form))
}

/// Normalise a `RulePosition::Tree` hostname for the route table,
/// applying IDNA to its literal labels ONLY.
///
/// `idna::domain_to_ascii` ASCII-lowercases everything it is handed, and
/// a tree hostname is not all domain labels: a `/`-delimited segment is
/// regex SOURCE, where case is meaning. Folding it inverts every
/// uppercase escape — measured, `"/\D+/.example.com"` normalises to
/// `"/\d+/.example.com"` and `"/[^\D]/.example.com"` to
/// `"/[^\d]/.example.com"`, turning "not a digit" into "a digit", so the
/// installed rule matched the exact COMPLEMENT of what the operator
/// wrote while `sozu frontend list` still echoed the original spelling
/// (sozu#1377). `\W`/`\w` and `\S`/`\s` invert the same way.
///
/// The split is the one [`convert_regex_domain_rule`] already makes for
/// `Pre`/`Post` and the one `pattern_trie`'s `insert_recursive`
/// addresses a `regexps` entry by: a label the operator wrapped in
/// slashes is a regex segment and is copied BYTE FOR BYTE, delimiters
/// included; every other label is a domain label and goes through
/// `idna::domain_to_ascii` exactly as before. Per-label and whole-domain
/// IDNA agree on a label — measured, `"MÜNCHEN"` maps to
/// `"xn--mnchen-3ya"` either way — so a genuine unicode label is still
/// punycoded in the very same hostname whose regex segment is left
/// alone.
///
/// Leaving the source unfolded means an uppercase LITERAL inside a
/// segment (`/API[0-9]/`) no longer meets an ASCII-lowercased lookup key
/// by accident. `pattern_trie`'s `compiled_segment` compiles the stored
/// segment case-insensitively instead, which is what
/// [`DomainRule::from_str`] already does for `Pre`/`Post`: the two
/// positions now treat a hostname regex identically rather than by
/// opposite mechanisms.
///
/// Two inputs deliberately keep the historical whole-string call, both
/// byte-for-byte:
///
/// - a hostname with no `/` at all, which is every ordinary hostname —
///   so every whole-string behaviour is untouched (the absolute-form
///   trailing dot never reaches this function: [`split_absolute_form`]
///   removes it first, see
///   `an_absolute_form_host_reaches_its_relative_frontend`);
/// - a hostname carrying a `/` that does NOT parse as this grammar, such
///   as `abc/[0-9]+/.example.com` (a segment that is not `.`-anchored) or
///   `example.com/`. Neither the split nor the trie sees a regex segment
///   there — it is one literal label to both — so there is nothing to
///   protect, and the trie accepts or rejects it exactly as it did
///   before.
fn tree_hostname_to_ascii(hostname: &str) -> Option<String> {
    /// The `/…/`-aware walk. `None` means "not this grammar", never
    /// "invalid": validating the segment is `anchored_segment`'s job at
    /// insert time, and this function must not start rejecting hostnames
    /// the trie has always answered for itself.
    fn split_labels(hostname: &str) -> Option<String> {
        let mut result = String::with_capacity(hostname.len());
        let s = hostname.as_bytes();
        let mut index = 0;

        loop {
            // A bare trailing `.` leaves `index` one past the end; the
            // grammar requires a label after every `.`, so this is not
            // the shape — fall back rather than index out of bounds.
            if index >= s.len() {
                return None;
            }

            if s[index] == b'/' {
                let close = (index + 1..s.len()).find(|&i| s[i] == b'/')?;
                // Regex source, copied verbatim. Both delimiters are
                // ASCII `/`, so the slice is on char boundaries.
                result.push_str(std::str::from_utf8(&s[index..=close]).ok()?);
                index = close + 1;
            } else {
                let end = (index..s.len()).find(|&i| s[i] == b'.').unwrap_or(s.len());
                let label = std::str::from_utf8(&s[index..end]).ok()?;
                result.push_str(&::idna::domain_to_ascii(label).ok()?);
                index = end;
            }

            if index == s.len() {
                return Some(result);
            }
            if s[index] != b'.' {
                return None;
            }
            result.push('.');
            index += 1;
        }
    }

    if hostname.contains('/')
        && let Some(normalized) = split_labels(hostname)
    {
        return Some(normalized);
    }
    ::idna::domain_to_ascii(hostname).ok()
}

#[derive(Clone, Debug)]
pub enum DomainRule {
    Any,
    Exact(String),
    /// Matches when `hostname` ends with `s[1..]` (the wildcard pattern with
    /// the leading `*` stripped) and the remaining leftmost prefix is
    /// non-empty and contains no `.`. Comparison is byte-exact and no
    /// IDN/punycode normalisation is performed here: the pattern was
    /// already lowercased by `DomainRule::from_str`'s
    /// `idna::domain_to_ascii`, and the hostname it is handed has been
    /// through `normalize_hostname` in [`Router::lookup`], so both
    /// sides are ASCII-lowercase by the time they meet. Stored with the
    /// leading `*`.
    Wildcard(String),
    /// Anchored full-host regex built by `convert_regex_domain_rule`.
    /// Unlike the other variants its source is NOT lowercased — it is
    /// compiled case-insensitively instead, so an uppercase literal
    /// still matches the normalised key. See `DomainRule::from_str`
    /// for why that folding is Unicode-aware while the hostnames it is
    /// ever handed are ASCII.
    Regex(Regex),
}

/// Build the whole-host regex for a `hostname` carrying one or more
/// slash-delimited regex segments (`/cdn[0-9]+/.example.com`). Each regex
/// segment is emitted as a non-capturing group, each literal label is
/// emitted through [`regex::escape`], the `.` separators are escaped, and the
/// result is anchored at both ends.
///
/// The anchors and the groups answer two different failures and both are
/// required:
///
/// - `\A` … `\z` because `Regex::is_match` is a substring search. Without
///   them `/example\.com/` matches any hostname CONTAINING `example.com`
///   (e.g. `attacker.example.com.evil.org`), letting an attacker-controlled
///   domain reach a frontend that should only serve `example.com`.
/// - `(?:` … `)` around each regex segment because `|` binds looser than
///   concatenation, so an ungrouped segment splits the anchors between its
///   branches: `\Aa|b\.example\.com\z` parses as
///   `(\Aa)|(b\.example\.com\z)`. Measured, that matches
///   `axx.example.com` and `xxb.example.com`; with three branches the middle
///   one keeps NEITHER anchor and matches anywhere at all. The group is
///   non-capturing, so `captures_len` — and therefore every `$HOST[n]`
///   rewrite index, read from `caps.iter().skip(1)` in
///   `RouteResult::new_no_trie` — is unchanged. A literal label carrying a
///   `|` split the anchors the same way and is closed by the escaping
///   below: `/a/.x|y.com` assembled to `\A(?:a)\.x|y\.com\z`, which
///   matched `a.xZZZ` and `ZZZy.com`.
///
/// A label the operator did NOT wrap in slashes is a literal. One that is not
/// ASCII goes through IDNA as in [`tree_hostname_to_ascii`]: a host comes in
/// ASCII, and `bücher` as it is written would match none. An ASCII label stays
/// as it is written, even `xn--a`, which IDNA refuses and a host can hold.
///
/// The two arms must not be confused: grouping a literal would confine an
/// alternation but leave `+`, `?`, `*`, `^` and `$` live inside it, so `b+c`
/// would still match `bbbc`. [`regex::escape`] is the treatment that matches the
/// grammar. It is a no-op in matching behaviour for every label a real
/// hostname can carry — an LDH label is `[A-Za-z0-9-]`, of which `escape`
/// touches only `-`, and `\-` is `-` outside a character class. Two
/// deliberate behaviour changes fall out of it for labels that are NOT
/// valid hostname labels, both narrowing and both measured:
/// `*./x/.example.com` assembled to `\A*\.(?:x)\.example\.com\z`, whose
/// `\A*` is a repetition of a zero-width assertion and therefore matches
/// empty anywhere — it took `evil.attacker.x.example.com`, and now requires
/// the literal label `*`; and `/a/.b(c.example.com` was REJECTED because the
/// assembly did not compile, and is now accepted, matching exactly the
/// literal host the operator typed and nothing else.
///
/// The `*` change is scoped to what this function feeds, which is `Pre` and
/// `Post` matching only. A trie-routed frontend never reaches here for
/// matching: `TrieNode` splits the hostname on `.` and keeps a `*` label in
/// its own `wildcard` slot, so the same configured hostname now answers
/// differently by position. `doc/configure.md` § "Regex hostname segments"
/// carries the table and
/// `a_star_label_is_a_wildcard_on_the_trie_and_a_literal_on_pre_and_post`
/// asserts it.
///
/// Each regex segment is compiled ON ITS OWN before it is wrapped. The
/// wrapper supplies one `(` and one `)`, so an unbalanced segment can be
/// balanced BY the wrapping: `a)(b` is rejected by `Regex::new`, yet
/// `\A(?:a)(b)\.example\.com\z` compiles and matches `ab.example.com`.
/// Without that first compile, grouping would silently promote a hostname the
/// router rejects today into a live rule. This closes
/// invalid-becomes-valid only; the converse is not closed, exactly as on the
/// path side — see [`PathRule::anchored_regex`], which carries the same shape
/// and the same measurements for a whole path value.
fn convert_regex_domain_rule(hostname: &str) -> Option<String> {
    let mut result = String::from("\\A");

    let s = hostname.as_bytes();
    let mut index = 0;
    loop {
        // A bare trailing `.` after a completed segment (`/a/.`, `x./y/.`)
        // leaves `index` one past the end through the `index += 1` in the
        // loop tail; indexing `s[index]` here would then panic (slice
        // bounds checks never compile out of release). The grammar
        // requires a label after every `.`, so reject instead.
        if index >= s.len() {
            return None;
        }
        if s[index] == b'/' {
            let mut found = false;
            for i in index + 1..s.len() {
                if s[i] == b'/' {
                    match std::str::from_utf8(&s[index + 1..i]) {
                        Ok(r) => {
                            // Reject a segment that is not a regex on its own,
                            // then group it. See this function's doc comment.
                            Regex::new(r).ok()?;
                            result.push_str("(?:");
                            result.push_str(r);
                            result.push(')');
                        }
                        Err(_) => return None,
                    }
                    index = i + 1;
                    found = true;
                    break;
                }
            }

            if !found {
                return None;
            }
        } else {
            let start = index;
            index = (start..s.len()).find(|&i| s[i] == b'.').unwrap_or(s.len());
            let label = std::str::from_utf8(&s[start..index]).ok()?;
            let label = match label.is_ascii() {
                true => Cow::Borrowed(label),
                false => Cow::Owned(::idna::domain_to_ascii(label).ok()?),
            };
            // A LITERAL label is not a pattern: escape it so it matches
            // itself. See this function's doc comment.
            result.push_str(&regex::escape(&label));
        }

        if index == s.len() {
            result.push_str("\\z");
            return Some(result);
        } else if s[index] == b'.' {
            result.push_str("\\.");
            index += 1;
        } else {
            return None;
        }
    }
}

impl DomainRule {
    /// Whether `hostname`, already through `normalize_hostname`, matches.
    ///
    /// An `Exact` or `Wildcard` pattern keeps the spelling it was declared
    /// with, so `x.example.net.` and `x.example.net` stay two distinct
    /// rules; both are compared without their absolute-form trailing dot
    /// (`split_absolute_form`), like the hostname, so either spelling
    /// matches either. `*.` is the wildcard `*`, matching one label; it
    /// never becomes [`DomainRule::Any`].
    pub fn matches(&self, hostname: &[u8]) -> bool {
        match self {
            DomainRule::Any => true,
            DomainRule::Wildcard(s) => {
                // A stored wildcard always keeps its leading `*`, so the
                // suffix (pattern minus `*`) is a strict sub-slice and the
                // bare `*` (Any) never reaches this arm.
                debug_assert_eq!(
                    s.as_bytes().first(),
                    Some(&b'*'),
                    "a Wildcard rule must retain its leading '*'",
                );
                let suffix = &split_absolute_form(s).0.as_bytes()[1..];
                let matched = hostname
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| !prefix.is_empty() && !prefix.contains(&b'.'));
                // A wildcard never matches a hostname no longer than its
                // own suffix — there is no room left for the mandatory
                // single non-empty leftmost label.
                debug_assert!(
                    !matched || hostname.len() > suffix.len(),
                    "a wildcard match requires a non-empty leftmost label before the suffix",
                );
                matched
            }
            DomainRule::Exact(s) => split_absolute_form(s).0.as_bytes() == hostname,
            DomainRule::Regex(r) => {
                let start = clock::now();
                let is_a_match = r.is_match(hostname);
                let now = clock::now();
                time!(
                    names::event_loop::REGEX_MATCHING_TIME,
                    (now - start).as_millis()
                );
                is_a_match
            }
        }
    }

    /// Whether this rule, declared in absolute form, must leave the request
    /// to a rule of `rules`, those of its own priority, declared in relative
    /// form for the same domain
    /// that matches it as well: its `path` and `method`, and its header
    /// predicates when it has any. [`select_listed_rule`] then skips it, so
    /// within one priority the relative spelling answers wherever it has a
    /// rule, whatever the declaration or replay order. A relative rule of a
    /// lower priority is not in `rules` and does not hold the request back.
    /// Always false for a relative-form rule,
    /// [`DomainRule::Any`] and [`DomainRule::Regex`].
    ///
    /// The twin's path pattern is read as `patterns` says, as the twin's own
    /// selection reads it: under a reading of the divergence check
    /// (`crates/proto/src/router/canonical_path.rs`), the dotted rule yields exactly
    /// where the twin it yields to is a candidate.
    fn yields_to_relative_twin(
        &self,
        path: &[u8],
        method: &Method,
        headers: &dyn RequestHeaders,
        rules: &[ListedRule],
        patterns: Patterns,
    ) -> bool {
        let absolute = match self {
            DomainRule::Exact(s) | DomainRule::Wildcard(s) => s,
            DomainRule::Any | DomainRule::Regex(_) => return false,
        };
        let (host, HostnameForm::Absolute) = split_absolute_form(absolute) else {
            return false;
        };
        let yields = rules.iter().any(|rule| {
            let relative = match (self, &rule.domain) {
                (DomainRule::Exact(_), DomainRule::Exact(r))
                | (DomainRule::Wildcard(_), DomainRule::Wildcard(r)) => r,
                _ => return false,
            };
            relative == host
                && rule.path.matches_as(&rule.forms, path, patterns) != PathRuleResult::None
                && rule.method.matches(method) != MethodRuleResult::None
                && (rule.headers.is_empty() || rule.headers.matches(headers))
        });
        debug_assert!(
            absolute.ends_with('.') && !host.ends_with('.'),
            "only a rule declared in absolute form can yield to a relative twin of its priority",
        );
        debug_assert_eq!(
            host.len() + 1,
            absolute.len(),
            "the twin is looked up under the spelling without the trailing dot",
        );
        yields
    }
}

impl std::cmp::PartialEq for DomainRule {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (DomainRule::Any, DomainRule::Any) => true,
            (DomainRule::Wildcard(s1), DomainRule::Wildcard(s2)) => s1 == s2,
            (DomainRule::Exact(s1), DomainRule::Exact(s2)) => s1 == s2,
            (DomainRule::Regex(r1), DomainRule::Regex(r2)) => r1.as_str() == r2.as_str(),
            _ => false,
        }
    }
}

impl std::str::FromStr for DomainRule {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(if s == "*" {
            DomainRule::Any
        } else if s.contains('/') {
            match convert_regex_domain_rule(s) {
                // Case-insensitive, because `Router::lookup`
                // normalises the host it matches against and a hostname
                // is case-insensitive anyway (RFC 9110 §4.2.3). Without
                // it an operator's `/API[0-9]/` would compile
                // case-sensitively and match nothing at all — it used to
                // match `API7.…` only, never the canonical `api7.…`.
                //
                // Set on the builder rather than by lowercasing the
                // source, which would rewrite `\D` into `\d`. The trie
                // does exactly the same since sozu#1377:
                // `tree_hostname_to_ascii` leaves a segment's bytes alone
                // and `pattern_trie::compiled_segment` folds at compile
                // time, so the two rule positions now treat a hostname
                // regex by the same mechanism. Up to and including 2.2.1
                // `RulePosition::Tree` instead ran the WHOLE hostname,
                // regex source included, through `idna::domain_to_ascii`
                // — which is precisely the escape-inverting fold this
                // comment refuses.
                //
                // The folding is the crate default, i.e. Unicode simple
                // case folding, NOT ASCII-only: `.unicode(false)` is
                // deliberately left unset. It would make the fold
                // ASCII-only, but it also rejects patterns that compile
                // and work today — measured, `\p{L}` and `\pL` fail to
                // build with it, so `/\p{L}+/.example.com`, which
                // matches ASCII letters perfectly well right now, would
                // start being refused at add time — pinned by
                // `a_unicode_class_hostname_regex_still_compiles_and_routes`.
                // The distinction is
                // unobservable on the haystack side regardless: the only
                // hostnames that reach `matches` come through
                // `hostname_and_port`
                // (`crates/proto/src/protocol/kawa_h1/parser.rs`), whose
                // `is_hostname_char` admits nothing outside ASCII, and
                // whose own `if !i.is_empty()` guard then refuses the
                // whole authority rather than truncating it — see
                // `is_hostname_char_admits_only_ascii`. It IS observable
                // on the PATTERN side: a pattern spelling `\u{212A}`
                // folds onto `k`. Hence "case-insensitive" here, not
                // "ASCII-case-insensitive".
                Some(s) => match regex::bytes::RegexBuilder::new(&s)
                    .case_insensitive(true)
                    .build()
                {
                    Ok(r) => DomainRule::Regex(r),
                    Err(_) => return Err(()),
                },
                None => return Err(()),
            }
        } else if s.contains('*') {
            if s.starts_with('*') {
                match ::idna::domain_to_ascii(s) {
                    Ok(r) => DomainRule::Wildcard(r),
                    Err(_) => return Err(()),
                }
            } else {
                return Err(());
            }
        } else {
            match ::idna::domain_to_ascii(s) {
                Ok(r) => DomainRule::Exact(r),
                Err(_) => return Err(()),
            }
        })
    }
}

#[derive(Clone, Debug)]
pub enum PathRule {
    Prefix(String),
    Regex(Regex),
    Equals(String),
    /// `REGEX_PATH` (sozu-proxy/sozu#1909): the same anchored regex as
    /// [`PathRule::Regex`], tested against the request path up to its first
    /// `?` only (`split_query`), the Gateway API `RegularExpression` path
    /// match. It shares `Regex`'s precedence class ([`PathRuleResult::Regex`]).
    RegexPath(Regex),
    /// `EQUALS_PATH`: the same byte-for-byte comparison as
    /// [`PathRule::Equals`], made with the request path up to its first `?`
    /// only (`split_query`). `Equals` compares the whole request-target, so a
    /// query string defeats it: beside a broader rule, `Equals("/admin")`
    /// leaves `/admin?x` to that rule, and this one does not. The value
    /// holds no `?` ([`PathRule::from_config`]). It shares `Equals`'s
    /// precedence class ([`PathRuleResult::Equals`]).
    EqualsPath(String),
}

/// Split a request-target into its path and its query: everything before
/// the first `?`, and the rest INCLUDING that `?` (empty when the target
/// carries none). `?` is ASCII, so both halves stay on UTF-8 boundaries of
/// a `&str` the bytes came from.
fn split_query(target: &[u8]) -> (&[u8], &[u8]) {
    let (path, query) = match target.iter().position(|&b| b == b'?') {
        Some(at) => target.split_at(at),
        None => (target, &target[target.len()..]),
    };
    debug_assert_eq!(
        path.len() + query.len(),
        target.len(),
        "the path and query halves must cover the request-target exactly",
    );
    debug_assert!(
        !path.contains(&b'?') && (query.is_empty() || query[0] == b'?'),
        "the path half holds no `?` and a non-empty query half starts with one",
    );
    (path, query)
}

#[derive(PartialEq, Eq)]
pub enum PathRuleResult {
    Regex,
    Prefix(usize),
    Equals,
    None,
}

/// How a `PREFIX` pattern matches a request target: byte for byte, at its
/// start. Shared by [`PathRule::matches`] and the canonical lookups of
/// `crates/proto/src/router/canonical_path.rs`, which hand it a canonical pattern.
fn match_prefix(prefix: &[u8], path: &[u8]) -> PathRuleResult {
    if path.starts_with(prefix) {
        // The reported prefix length is the matched-byte count
        // the router uses for longest-prefix tie-breaking; it
        // must equal the prefix and never exceed the path.
        debug_assert!(
            prefix.len() <= path.len(),
            "a matching prefix cannot be longer than the path it matched",
        );
        PathRuleResult::Prefix(prefix.len())
    } else {
        PathRuleResult::None
    }
}

/// How an `EQUALS` pattern matches a request target: the whole target, byte
/// for byte. Shared like [`match_prefix`].
fn match_equals(pattern: &[u8], path: &[u8]) -> PathRuleResult {
    if path == pattern {
        PathRuleResult::Equals
    } else {
        PathRuleResult::None
    }
}

impl PathRule {
    /// [`Self::matches`] with `PREFIX` and `EQUALS` patterns read as
    /// `patterns` says: as configured, or under one reading, through the
    /// rule's precomputed `forms` (`crates/proto/src/router/canonical_path.rs`).
    fn matches_as(&self, forms: &PatternForms, path: &[u8], patterns: Patterns) -> PathRuleResult {
        match patterns {
            Patterns::AsConfigured => self.matches(path),
            Patterns::Read(stage, decoding, reading) => {
                self.matches_read(forms, path, stage, decoding, reading)
            }
        }
    }

    pub fn matches(&self, path: &[u8]) -> PathRuleResult {
        match self {
            PathRule::Prefix(prefix) => match_prefix(prefix.as_bytes(), path),
            PathRule::Regex(regex) => {
                let start = clock::now();
                let is_a_match = regex.is_match(path);
                let now = clock::now();
                time!(
                    names::event_loop::REGEX_MATCHING_TIME,
                    (now - start).as_millis()
                );

                if is_a_match {
                    PathRuleResult::Regex
                } else {
                    PathRuleResult::None
                }
            }
            PathRule::RegexPath(regex) => {
                let (path_only, _) = split_query(path);
                let start = clock::now();
                let is_a_match = regex.is_match(path_only);
                let now = clock::now();
                time!(
                    names::event_loop::REGEX_MATCHING_TIME,
                    (now - start).as_millis()
                );

                if is_a_match {
                    PathRuleResult::Regex
                } else {
                    PathRuleResult::None
                }
            }
            PathRule::Equals(pattern) => match_equals(pattern.as_bytes(), path),
            PathRule::EqualsPath(pattern) => {
                let (path_only, _) = split_query(path);
                match_equals(pattern.as_bytes(), path_only)
            }
        }
    }

    /// Compile a configured `path_type = "REGEX"` value anchored at both ends,
    /// so it matches the WHOLE request path and nothing else — the behaviour
    /// `doc/configure.md` has documented since v2.0.0 and the code did not
    /// implement (sozu#1350). `regex::bytes::Regex::is_match` is a substring
    /// search, so the previous bare `Regex::new(&rule.value)` let `bc` match
    /// `/abcd`.
    ///
    /// `\A(?:` … `)\z` is the form the hostname side uses too, in
    /// [`convert_regex_domain_rule`] around each slash-delimited segment and
    /// in `pattern_trie.rs`'s `anchored_segment` at segment-insert time
    /// (sozu#1356 closed the hostname half; this path half landed first, as
    /// sozu#1357).
    ///
    /// The non-capturing group is NOT decoration: `|` binds looser than
    /// concatenation, so the ungrouped `\Aa|b\z` parses as `(\Aa)|(b\z)`
    /// and each branch keeps only one anchor — measured, it still matches
    /// `axx`. `\A(?:a|b)\z` does not. `(?:` … `)` is non-capturing, so
    /// `captures_len` and therefore every `$PATH[n]` rewrite index are
    /// unchanged.
    ///
    /// The configured value is compiled ON ITS OWN first and only a value
    /// that compiles is wrapped. The wrapper supplies one `(` and one `)`, so
    /// an unbalanced pattern can be balanced BY the wrapping: `a)(b` is
    /// rejected by `Regex::new`, yet `\A(?:a)(b)\z` compiles and matches
    /// `ab`. Without the first compile, anchoring would silently promote a
    /// rule the router rejects today into a live rule matching something the
    /// operator never wrote.
    ///
    /// This closes invalid-becomes-valid only. The opposite direction is NOT
    /// closed and is not claimed to be: a pattern that compiles bare can be
    /// rejected once wrapped, because the appended `)\z` has to survive
    /// whatever the pattern left open. Measured: `(?x)/api/v1 # v1 only`
    /// compiles bare and fails wrapped with `unclosed group` — `(?x)` enables
    /// `#` comments, and the appended `)` lands inside one — and a 249-deep
    /// nested group compiles bare and fails wrapped against the crate's
    /// 250-nesting limit. Both land in the `None` arm of `from_config` and
    /// surface as [`RouterError::InvalidPathRule`] at frontend registration,
    /// which `crates/bin/src/command/requests.rs`'s `validate_frontend_request` runs
    /// through this very same `add_http_front` before fanning out: the
    /// frontend is refused loudly and identically in main and worker, never
    /// silently mis-routed.
    ///
    /// Anchors the operator wrote by hand are harmless and are left alone:
    /// `regex`'s `^`/`$` are `\A`/`\z` in the default (non-multi-line) mode —
    /// `$` does not match before a trailing `\n` — so the repeated zero-width
    /// assertions in `\A(?:^/abc$)\z` collapse. Measured: that pattern matches
    /// `/abc` and not `/xabcd`, exactly as `\A(?:/abc)\z` does.
    fn anchored_regex(value: &str) -> Option<Regex> {
        anchored_regex(value)
    }

    pub fn from_config(rule: CommandPathRule) -> Option<Self> {
        match PathRuleKind::try_from(rule.kind) {
            Ok(PathRuleKind::Prefix) => Some(PathRule::Prefix(rule.value)),
            Ok(PathRuleKind::Regex) => Self::anchored_regex(&rule.value).map(PathRule::Regex),
            Ok(PathRuleKind::Equals) => Some(PathRule::Equals(rule.value)),
            Ok(PathRuleKind::RegexPath) => {
                Self::anchored_regex(&rule.value).map(PathRule::RegexPath)
            }
            // A value holding a `?` could never equal a path that ends at
            // its first `?`: the rule would be installed and match nothing.
            // It is refused like a regex that does not compile, so a rule
            // written to protect a path cannot be dead without a word.
            Ok(PathRuleKind::EqualsPath) => CommandPathRule::is_matchable_equals_path(&rule.value)
                .then_some(PathRule::EqualsPath(rule.value)),
            Err(_) => None,
        }
    }
}

/// Compile `value` anchored at both ends, refusing a value that does not
/// compile on its own. [`PathRule::anchored_regex`] documents why both
/// steps are needed; header predicates (sozu-proxy/sozu#1253) reuse it so
/// a `regex` header value and a `REGEX` path follow one grammar.
fn anchored_regex(value: &str) -> Option<Regex> {
    Regex::new(value).ok()?;
    Regex::new(&format!("\\A(?:{value})\\z")).ok()
}

/// `Regex` carries no `PartialEq`, so the comparison is written by hand
/// and compares patterns by `as_str()`. Every variant must answer for
/// itself: without an `Equals` arm the catch-all made two identical
/// `PathRule::Equals` unequal — not even reflexive — and the router's
/// bookkeeping (`add_*_rule` dedup, `remove_*_rule` eviction) silently
/// lost every `--path-equals` frontend, reporting success either way.
impl std::cmp::PartialEq for PathRule {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (PathRule::Prefix(s1), PathRule::Prefix(s2)) => s1 == s2,
            (PathRule::Regex(r1), PathRule::Regex(r2)) => r1.as_str() == r2.as_str(),
            (PathRule::Equals(s1), PathRule::Equals(s2)) => s1 == s2,
            (PathRule::RegexPath(r1), PathRule::RegexPath(r2)) => r1.as_str() == r2.as_str(),
            (PathRule::EqualsPath(s1), PathRule::EqualsPath(s2)) => s1 == s2,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodRule {
    pub inner: Option<Method>,
}

#[derive(PartialEq, Eq)]
pub enum MethodRuleResult {
    All,
    Equals,
    None,
}

impl MethodRule {
    pub fn new(method: Option<String>) -> Self {
        MethodRule {
            inner: method.map(|s| Method::new(s.as_bytes())),
        }
    }

    pub fn matches(&self, method: &Method) -> MethodRuleResult {
        match self.inner {
            None => MethodRuleResult::All,
            Some(ref m) => {
                if method == m {
                    MethodRuleResult::Equals
                } else {
                    MethodRuleResult::None
                }
            }
        }
    }
}

/// What to do with a request that matches a frontend.
///
/// [`Router::add_http_front_with_hsts_origin`] picks the variant from the
/// [`HttpFrontend`]:
///
/// - [`Route::Frontend`] when the frontend sets a policy (redirect, rewrite,
///   header edits, required authentication, HSTS, answer status) or tags, or
///   names weighted clusters.
/// - [`Route::ClusterId`] when it only names a cluster.
/// - [`Route::Deny`] when it sets nothing and names no cluster.
///
/// The last two stay so that a frontend without policy does not cost an
/// `Rc<Frontend>`. A listener that gets an HSTS default promotes them (see
/// [`Router::refresh_inheriting_hsts`]).
///
/// `Eq`/`PartialEq` compare `Frontend` variants by `Rc` pointer identity to
/// stay consistent with `Hash`/`Ord` on [`Rc`]; this is sufficient for the
/// router's de-duplication (`add_pre_rule`, `add_post_rule`,
/// `add_tree_rule`) which only checks against routes created from the same
/// configuration call.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Route {
    /// send a 401 default answer
    Deny,
    /// the cluster to which the frontend belongs
    ClusterId(ClusterId),
    /// rich routing decision carrying redirect, rewrite, header, and auth
    /// configuration
    Frontend(Rc<Frontend>),
}

/// Materialise the listener-default HSTS into a single shareable
/// [`HeaderEdit`] when the supplied policy resolves to a non-empty
/// `Strict-Transport-Security` header.
///
/// Returns `None` when the listener has no HSTS configured
/// (`new_hsts.is_none()`), when HSTS is explicitly disabled
/// (`enabled = Some(false)`), or when the render fails because of a
/// missing `max_age` (`enabled = Some(true)` with `max_age = None`,
/// the malformed-IPC defense-in-depth gate). Mirrors the gate
/// previously embedded in `rebuild_with_listener_hsts`.
///
/// Used by [`Router::refresh_inheriting_hsts`] to:
/// - decide whether promoting a lightweight `Route::ClusterId` /
///   `Route::Deny` to `Route::Frontend` is worth doing (`Some` =
///   promote + counted; `None` = lightweight route untouched, no
///   allocation created just to hold an empty edit), AND
/// - **share the same `Rc`-backed `key` / `val` allocation across
///   every visited frontend in this patch**. Without sharing, each
///   refreshed frontend would allocate a fresh
///   `Rc::from(b"strict-transport-security")` and a fresh
///   `Rc::from(rendered.into_bytes())` — on a 91 k-frontend
///   `cleverapps.io` shared listener × 8 workers, one HSTS-enable
///   patch produces ~1.5 M identical-content `Rc` allocations per
///   worker. With sharing the cost collapses to one allocation per
///   patch plus a refcount bump on each frontend (`HeaderEdit::clone`
///   is two `Rc::clone`s + a byte copy).
fn build_listener_hsts_edit(new_hsts: Option<&HstsConfig>) -> Option<HeaderEdit> {
    let cfg = new_hsts?;
    if !matches!(cfg.enabled, Some(true)) {
        return None;
    }
    let rendered = render_hsts(cfg)?;
    let mode = if matches!(cfg.force_replace_backend, Some(true)) {
        HeaderEditMode::Set
    } else {
        HeaderEditMode::SetIfAbsent
    };
    Some(HeaderEdit {
        key: Rc::from(&b"strict-transport-security"[..]),
        val: rendered.into_bytes().into(),
        mode,
    })
}

/// Build a new [`Frontend`] cloned from `frontend`, with its
/// `headers_response` re-materialised against `new_edit` — the
/// shared listener-default HSTS edit pre-built by
/// [`build_listener_hsts_edit`]. Used by
/// [`Router::refresh_inheriting_hsts`].
///
/// Preserves every operator-defined response-header edit (`Append`,
/// `Set`, legacy empty-`val`-Append delete) and replaces any existing
/// `Strict-Transport-Security` entry with `new_edit`. When `new_edit`
/// is `None` (listener-default HSTS resolves to "no HSTS"), the
/// function strips the existing STS entry and adds nothing.
///
/// Preserves the existing `inherits_listener_hsts` marker; callers
/// ensure it is `true` before invoking this helper (the function
/// uses `..frontend.clone()` so it inherits whatever the input has).
fn rebuild_with_listener_hsts(frontend: &Frontend, new_edit: Option<&HeaderEdit>) -> Frontend {
    // Strip any existing Strict-Transport-Security entry.
    let mut headers_response: Vec<HeaderEdit> = frontend
        .headers_response
        .iter()
        .filter(|edit| !edit.key.eq_ignore_ascii_case(b"strict-transport-security"))
        .cloned()
        .collect();

    // `HeaderEdit::clone` here is two `Rc::clone`s on the shared
    // key/val plus a one-byte `mode` copy — no buffer allocation.
    if let Some(edit) = new_edit {
        headers_response.push(edit.clone());
    }

    Frontend {
        headers_response: headers_response.into(),
        // every other field is unchanged
        ..frontend.clone()
    }
}

/// Render an [`HstsConfig`] into a canonical RFC 6797 §6.1
/// `Strict-Transport-Security` header value: `max-age=N` first, then
/// optional `; includeSubDomains`, then optional `; preload`. No
/// trailing semicolon. `includeSubDomains` is the RFC §6.1 spelling
/// (camelCase); `preload` is lowercase per the de-facto Chrome/HSTS
/// preload-list convention (<https://hstspreload.org/>).
///
/// Returns `None` when the config has no `max_age` (the caller should
/// have substituted the default at config-load via
/// `crates/command/src/config.rs::FileHstsConfig::to_proto` before reaching
/// this site; if it didn't, a `None` here suppresses the emission so a
/// malformed wire frame can't leak `max-age=0` accidentally).
pub fn render_hsts(cfg: &HstsConfig) -> Option<String> {
    let max_age = cfg.max_age?;
    let mut s = format!("max-age={max_age}");
    if matches!(cfg.include_subdomains, Some(true)) {
        s.push_str("; includeSubDomains");
    }
    if matches!(cfg.preload, Some(true)) {
        s.push_str("; preload");
    }
    Some(s)
}

/// A single header mutation collected from a [`Frontend`] configuration.
///
/// `key` and `val` are owned via [`Rc`] so a `Frontend` can be held by many
/// routing entries (pre, tree, post) without copying the underlying bytes.
///
/// `mode` controls how the per-stream `apply_response_header_edits` pass
/// emits the entry on the wire — see [`HeaderEditMode`]. Operator-supplied
/// `[[...frontends.headers]]` entries default to [`HeaderEditMode::Append`]
/// (preserving the legacy empty-val-deletes encoding); typed policies
/// (HSTS, future RFC-correct response policies) opt into
/// [`HeaderEditMode::SetIfAbsent`].
#[derive(Clone, PartialEq, Eq)]
pub struct HeaderEdit {
    pub key: Rc<[u8]>,
    pub val: Rc<[u8]>,
    pub mode: HeaderEditMode,
}

impl Debug for HeaderEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_fmt(format_args!(
            "({:?}, {:?}, {:?})",
            String::from_utf8_lossy(&self.key),
            String::from_utf8_lossy(&self.val),
            self.mode,
        ))
    }
}

/// A parsed segment of a rewrite template.
///
/// `Host(i)` references the `i`-th host capture: index 0 is the full
/// hostname; positive indices are regex or wildcard subgroups. `Path(i)`
/// references the `i`-th path capture: index 0 is the full path; positive
/// indices are regex groups or prefix tails. `String` holds a literal
/// segment between captures.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RewritePart {
    String(String),
    Host(usize),
    Path(usize),
}

/// A pre-parsed rewrite template, decomposed into `RewritePart`s.
///
/// `RewriteParts` is built once at frontend registration time
/// ([`Frontend::new`]) and then re-applied at lookup time via
/// [`RewriteParts::run`] against the captures collected by the router.
///
/// Grammar:
/// - `$HOST[N]` — substitute the N-th host capture
/// - `$PATH[N]` — substitute the N-th path capture
/// - any other byte sequence — substitute literally
///
/// Out-of-bounds capture indices substitute to the empty string at run
/// time, but [`RewriteParts::parse`] rejects templates that reference
/// capture indices the router cannot produce (the `*_cap_cap` arguments).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriteParts(Vec<RewritePart>);

impl RewriteParts {
    /// Parse `template` against the host/path capture caps the router can
    /// produce for the matching domain/path rule.
    ///
    /// `host_cap_cap` and `path_cap_cap` are upper bounds (exclusive) on the
    /// host and path capture indices the router can fill at lookup time.
    /// `used_index_host` / `used_index_path` are out parameters tracking the
    /// highest index actually referenced — callers use them to short-circuit
    /// capture extraction when no template references captures.
    ///
    /// Returns `None` on syntactically malformed templates: dangling `$`,
    /// missing closing `]`, non-digit index, or an index ≥ the cap.
    pub fn parse(
        template: &str,
        host_cap_cap: usize,
        path_cap_cap: usize,
        used_index_host: &mut usize,
        used_index_path: &mut usize,
    ) -> Option<Self> {
        let mut result = Vec::new();
        let mut i = 0;
        let pattern = template.as_bytes();
        while i < pattern.len() {
            if pattern[i] == b'$' {
                let is_host = if pattern[i..].starts_with(b"$HOST[") {
                    i += 6;
                    true
                } else if pattern[i..].starts_with(b"$PATH[") {
                    i += 6;
                    false
                } else {
                    return None;
                };
                let mut index = 0usize;
                let digits_start = i;
                while i < pattern.len() && pattern[i].is_ascii_digit() {
                    index = index
                        .checked_mul(10)?
                        .checked_add((pattern[i] - b'0') as usize)?;
                    i += 1;
                }
                if i == digits_start {
                    // no digits between the `[` and the `]`
                    return None;
                }
                if i >= pattern.len() || pattern[i] != b']' {
                    return None;
                }
                if is_host {
                    if index >= host_cap_cap {
                        return None;
                    }
                    if index >= *used_index_host {
                        *used_index_host = index + 1;
                    }
                    result.push(RewritePart::Host(index));
                } else {
                    if index >= path_cap_cap {
                        return None;
                    }
                    if index >= *used_index_path {
                        *used_index_path = index + 1;
                    }
                    result.push(RewritePart::Path(index));
                }
                i += 1; // consume `]`
            } else {
                let start = i;
                while i < pattern.len() && pattern[i] != b'$' {
                    i += 1;
                }
                // `pattern` is `template.as_bytes()` and the split is on
                // the ASCII byte `$` (0x24), which is always a single-byte
                // UTF-8 character — so `template[start..i]` lies on char
                // boundaries and is safe to index directly.
                result.push(RewritePart::String(template[start..i].to_owned()));
            }
        }
        // Every capture reference the parser emitted is within the caps it
        // was given; out-of-range indices return None above, never a part.
        debug_assert!(
            result.iter().all(|part| match part {
                RewritePart::Host(idx) => *idx < host_cap_cap,
                RewritePart::Path(idx) => *idx < path_cap_cap,
                RewritePart::String(_) => true,
            }),
            "a parsed rewrite template must only reference captures within the rule's caps",
        );
        debug_assert!(
            *used_index_host <= host_cap_cap && *used_index_path <= path_cap_cap,
            "the highest referenced capture index cannot exceed the cap",
        );
        Some(Self(result))
    }

    /// Substitute `host_captures` and `path_captures` into the template.
    ///
    /// Out-of-bounds captures substitute to an empty string. The result is
    /// allocated in one pass with the exact required capacity.
    pub fn run(&self, host_captures: &[&str], path_captures: &[&str]) -> String {
        let mut cap = 0usize;
        for part in &self.0 {
            cap += match part {
                RewritePart::String(s) => s.len(),
                RewritePart::Host(i) => host_captures.get(*i).map(|s| s.len()).unwrap_or(0),
                RewritePart::Path(i) => path_captures.get(*i).map(|s| s.len()).unwrap_or(0),
            };
        }
        let mut result = String::with_capacity(cap);
        for part in &self.0 {
            // String::write_str cannot fail — ignore the formatter result.
            let _ = match part {
                RewritePart::String(s) => result.write_str(s),
                RewritePart::Host(i) => result.write_str(host_captures.get(*i).unwrap_or(&"")),
                RewritePart::Path(i) => result.write_str(path_captures.get(*i).unwrap_or(&"")),
            };
        }
        // The capacity pass and the write pass consult the same parts and
        // captures, so the single up-front allocation must be exact — the
        // result never reallocates.
        debug_assert_eq!(
            result.len(),
            cap,
            "rewrite output length must equal the pre-computed one-pass capacity",
        );
        result
    }
}

/// Upper bound, in bytes, on the name a `rewrite_host` template may produce,
/// an optional trailing dot not counted: the 253 octets of a domain name's
/// dotted text form (255 on the wire, RFC 1035 §2.3.4). It bounds what a
/// capture can put in the authority, not what DNS resolves: a label is not
/// held to 63 bytes.
pub(crate) const MAX_REWRITTEN_HOST_NAME_LENGTH: usize = 253;

/// Why [`check_rewritten_host`] refused the host a frontend's `rewrite_host`
/// template produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RewrittenHostRefusal {
    /// The part before the port is neither a name of labels of ASCII
    /// letters, digits, `-` and `_` separated by single dots, nor a bracketed
    /// IPv6 literal: empty, an empty label, userinfo, a path, a query, a
    /// fragment, a percent-encoding, a space, a quote, a byte above 0x7E.
    NotAHostname,
    /// The name is longer than [`MAX_REWRITTEN_HOST_NAME_LENGTH`] bytes.
    TooLong,
    /// What follows the host is not `:` and a port 1..=65535 written with 1
    /// to 5 digits: `a:`, `a:0`, `a:65536`, `a:1:2`, `[::1]x`.
    InvalidPort,
}

impl RewrittenHostRefusal {
    /// The closed word logged and carried by
    /// `RetrieveClusterError::RewrittenHostRefused`; never request bytes.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NotAHostname => "not_a_hostname",
            Self::TooLong => "too_long",
            Self::InvalidPort => "invalid_port",
        }
    }
}

/// Whether `name` is a non-empty sequence of labels of ASCII letters, digits,
/// `-` and `_` separated by single dots, an optional single trailing dot
/// included, no longer than [`MAX_REWRITTEN_HOST_NAME_LENGTH`] bytes without
/// it. `_` is accepted: an operator literal such as `a_b.internal` is a valid
/// backend name although the inbound `Host` parser only admits it under
/// `tolerant-http1-parser`.
fn check_rewritten_host_name(name: &[u8]) -> Result<(), RewrittenHostRefusal> {
    let unrooted = name.strip_suffix(b".").unwrap_or(name);
    let well_formed = !unrooted.is_empty()
        && unrooted.split(|byte| *byte == b'.').all(|label| {
            !label.is_empty()
                && label
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        });
    if !well_formed {
        return Err(RewrittenHostRefusal::NotAHostname);
    }
    debug_assert!(
        unrooted.is_ascii() && !unrooted.starts_with(b".") && !unrooted.ends_with(b"."),
        "a well-formed name is ASCII and neither starts nor ends with a dot",
    );
    if unrooted.len() > MAX_REWRITTEN_HOST_NAME_LENGTH {
        return Err(RewrittenHostRefusal::TooLong);
    }
    Ok(())
}

/// Whether `port` (what follows the host, `:` included) is empty, or `:`
/// and 1 to 5 digits whose value is 1..=65535.
fn check_rewritten_host_port(port: &[u8]) -> Result<(), RewrittenHostRefusal> {
    let Some(digits) = port.strip_prefix(b":") else {
        return if port.is_empty() {
            Ok(())
        } else {
            Err(RewrittenHostRefusal::InvalidPort)
        };
    };
    if digits.is_empty() || digits.len() > 5 || !digits.iter().all(u8::is_ascii_digit) {
        return Err(RewrittenHostRefusal::InvalidPort);
    }
    let value = digits
        .iter()
        .fold(0u32, |value, digit| value * 10 + u32::from(digit - b'0'));
    debug_assert!(value <= 99_999, "five digits never exceed 99999");
    if !(1..=u32::from(u16::MAX)).contains(&value) {
        return Err(RewrittenHostRefusal::InvalidPort);
    }
    Ok(())
}

/// Check the host a frontend's `rewrite_host` template produced before it
/// becomes the authority sent to the backend or the authority of a redirect
/// `Location`: it must be `host[:port]`.
///
/// `host` is a name [`check_rewritten_host_name`] accepts, or `[`, an address
/// [`std::net::Ipv6Addr`] parses (hex digits, `:` and `.` only, no zone), and
/// `]`. `port`, when present, is `:` and 1 to 5 digits whose value is
/// 1..=65535. Nothing is decoded or normalized, so userinfo (`@`), a path
/// (`/`, `\`), a query (`?`), a fragment (`#`), a percent-encoding, a space, a
/// quote and any byte above 0x7E are refused wherever a capture put them.
pub(crate) fn check_rewritten_host(host: &str) -> Result<(), RewrittenHostRefusal> {
    let bytes = host.as_bytes();
    let port = if let Some(bracketed) = bytes.strip_prefix(b"[") {
        let Some(close) = bracketed.iter().position(|byte| *byte == b']') else {
            return Err(RewrittenHostRefusal::NotAHostname);
        };
        let literal = &host[1..=close];
        if literal.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(RewrittenHostRefusal::NotAHostname);
        }
        &bracketed[close + 1..]
    } else {
        let end = bytes
            .iter()
            .position(|byte| *byte == b':')
            .unwrap_or(bytes.len());
        check_rewritten_host_name(&bytes[..end])?;
        &bytes[end..]
    };
    debug_assert!(
        port.len() < bytes.len(),
        "the port part never holds the whole authority once a host was accepted",
    );
    check_rewritten_host_port(port)
}

/// What to do with the traffic for a routed frontend.
///
/// Built once at frontend registration time. The expensive work (parsing
/// rewrite templates, resolving headers into [`HeaderEdit`]s) happens here
/// so [`Router::lookup`] can run cheaply on the hot path.
///
/// A frontend with `redirect == FORWARD` that names no cluster, alone or among
/// weighted ones, is coerced to `UNAUTHORIZED` in [`Frontend::new`] to avoid a forward loop with no
/// backend; the explicit `UNAUTHORIZED` policy then renders a 401.
///
/// Tags are wrapped in [`Rc<CachedTags>`] so the same frontend can be
/// referenced from multiple routing slots (pre/tree/post) without copying.
#[derive(Debug, Clone)]
pub struct Frontend {
    pub cluster_id: Option<ClusterId>,
    /// The clusters that share the requests of this frontend, which then has
    /// no `cluster_id` (sozu-proxy/sozu#2009).
    pub weighted_clusters: Option<Rc<WeightedClusters>>,
    pub redirect: RedirectPolicy,
    pub redirect_scheme: RedirectScheme,
    pub redirect_template: Option<String>,
    /// Number of host captures the router will collect for this frontend.
    /// Sized from the matching [`DomainRule`]; the router skips capture
    /// extraction entirely when this is 0 (no rewrite references `$HOST[…]`).
    pub capture_cap_host: usize,
    /// Number of path captures the router will collect for this frontend.
    /// Sized from the matching [`PathRule`]; the router skips capture
    /// extraction entirely when this is 0 (no rewrite references `$PATH[…]`).
    pub capture_cap_path: usize,
    pub rewrite_host: Option<RewriteParts>,
    pub rewrite_path: Option<RewriteParts>,
    pub rewrite_port: Option<u16>,
    pub headers_request: Rc<[HeaderEdit]>,
    pub headers_response: Rc<[HeaderEdit]>,
    pub required_auth: bool,
    pub tags: Option<Rc<CachedTags>>,
    /// The status a [`RedirectPolicy::Answer`] frontend answers with, one
    /// of `FRONTEND_ANSWER_STATUSES` (`crates/command/src/config.rs`); `None` for
    /// every other policy (sozu-proxy/sozu#1962).
    pub answer_status: Option<u16>,
    /// `true` when the frontend declared no per-frontend
    /// `RequestHttpFrontend.hsts` block, so the HSTS edit (if any) in
    /// [`Self::headers_response`] follows the listener-default
    /// `HttpsListenerConfig.hsts` — including when that default was
    /// absent at add time, so a default set later, or the default of a
    /// listener the frontend is copied into, still reaches it
    /// (sozu-proxy/sozu#1691). Consulted by
    /// [`Router::refresh_inheriting_hsts`] so a
    /// `UpdateHttpsListenerConfig.hsts` patch reflows the new default
    /// onto inheriting frontends without overwriting explicit
    /// per-frontend HSTS overrides.
    pub inherits_listener_hsts: bool,
}

/// Origin of the per-frontend HSTS policy carried by an
/// [`HttpFrontend`] when the router materialises it into a
/// [`Frontend`]. Tracked separately because the resolved
/// `HttpFrontend.hsts` field is the same shape regardless of how it
/// was filled in — the inheritance bit lets later listener-default
/// patches refresh inheriting frontends without disturbing explicit
/// per-frontend overrides.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HstsOrigin {
    /// `front.hsts` came from the per-frontend configuration directly
    /// (operator wrote `[clusters.<id>.frontends.hsts]` in TOML or
    /// passed `--hsts-*` on the CLI). Listener-default patches do NOT
    /// refresh this entry.
    Explicit,
    /// The frontend declared no `hsts`, and `add_https_frontend` filled
    /// `front.hsts` in from the listener-default
    /// `HttpsListenerConfig.hsts` — `None` when the listener has no
    /// default. A future
    /// `UpdateHttpsListenerConfig.hsts` patch will refresh this entry
    /// via [`Router::refresh_inheriting_hsts`].
    InheritedFromListenerDefault,
}

impl PartialEq for Frontend {
    fn eq(&self, other: &Self) -> bool {
        // Frontend instances share the rest of their fields with the
        // originating HttpFrontend; equality is decided by the same fields
        // the router uses for de-duplication.
        self.cluster_id == other.cluster_id
            && self.weighted_clusters == other.weighted_clusters
            && self.redirect == other.redirect
            && self.redirect_scheme == other.redirect_scheme
            && self.redirect_template == other.redirect_template
            && self.rewrite_host == other.rewrite_host
            && self.rewrite_path == other.rewrite_path
            && self.rewrite_port == other.rewrite_port
            && self.headers_request == other.headers_request
            && self.headers_response == other.headers_response
            && self.required_auth == other.required_auth
            && self.answer_status == other.answer_status
    }
}

impl Eq for Frontend {}

impl std::hash::Hash for Frontend {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.cluster_id.hash(state);
        self.weighted_clusters.hash(state);
        // RedirectPolicy / RedirectScheme are i32-backed proto enums; hash
        // them as i32 to avoid requiring a Hash impl on the generated enum.
        (self.redirect as i32).hash(state);
        (self.redirect_scheme as i32).hash(state);
        self.redirect_template.hash(state);
        self.required_auth.hash(state);
        self.answer_status.hash(state);
    }
}

impl PartialOrd for Frontend {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Frontend {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.cluster_id
            .cmp(&other.cluster_id)
            .then_with(|| self.weighted_clusters.cmp(&other.weighted_clusters))
            .then_with(|| (self.redirect as i32).cmp(&(other.redirect as i32)))
            .then_with(|| (self.redirect_scheme as i32).cmp(&(other.redirect_scheme as i32)))
            .then_with(|| self.redirect_template.cmp(&other.redirect_template))
            .then_with(|| self.required_auth.cmp(&other.required_auth))
            .then_with(|| self.answer_status.cmp(&other.answer_status))
    }
}

impl Frontend {
    /// Build a [`Frontend`] from a domain/path rule pair and an
    /// [`HttpFrontend`] configuration.
    ///
    /// The policy fields (`redirect`, `redirect_scheme`,
    /// `redirect_template`, `rewrite_*`, `headers`, `required_auth`) come as
    /// arguments of their own because `front` holds them as the protobuf
    /// does: [`Router::add_http_front_with_hsts_origin`] resolves the enums,
    /// the defaults and the port first. The tags, the HSTS policy and the
    /// answer status are read from `front`.
    ///
    /// Coercions:
    /// - `redirect == UNAUTHORIZED` zeroes out rewrite/headers/auth — the
    ///   request will be rejected with a 401 regardless.
    /// - `redirect == FORWARD` on a clusterless frontend (no `cluster_id` and
    ///   no weighted cluster) is coerced to `UNAUTHORIZED` (logged as a warning) to
    ///   avoid a forward loop with no backend.
    /// - `redirect == ANSWER` zeroes out rewrite/headers/redirect template
    ///   like `UNAUTHORIZED`, keeps the HSTS edit, and records
    ///   `front.answer_status` (sozu-proxy/sozu#1962), with or without a
    ///   cluster.
    ///
    /// Returns [`RouterError::InvalidAnswerPolicy`] when the policy and
    /// `front.answer_status` disagree, [`RouterError::InvalidWeightedClusters`]
    /// when `front.weighted_clusters` cannot share the requests, and [`RouterError::InvalidHostRewrite`] /
    /// [`RouterError::InvalidPathRewrite`] when a rewrite template fails to
    /// parse against the rule's capture caps. A `rewrite_host` with no
    /// placeholder that is not `host[:port]` registers with a `warn`: every
    /// request to the frontend is then answered 400.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        domain_rule: &DomainRule,
        path_rule: &PathRule,
        front: &HttpFrontend,
        redirect: RedirectPolicy,
        redirect_scheme: RedirectScheme,
        redirect_template: Option<String>,
        rewrite_host: Option<String>,
        rewrite_path: Option<String>,
        rewrite_port: Option<u16>,
        headers: &[sozu_command::proto::command::Header],
        required_auth: bool,
        hsts_origin: HstsOrigin,
    ) -> Result<Self, RouterError> {
        // HSTS is read from `front.hsts` directly inside the function;
        // an explicit parameter would be redundant since `front` is
        // already in scope and the field is the single source of truth.
        // The `hsts_origin` parameter records whether the frontend declared
        // its own `hsts` (whatever the listener default was at add time) so
        // [`Router::refresh_inheriting_hsts`] can reflow listener defaults
        // without disturbing explicit per-frontend overrides.
        let hsts = front.hsts.as_ref();
        let inherits_listener_hsts =
            matches!(hsts_origin, HstsOrigin::InheritedFromListenerDefault);
        let cluster_id = front.cluster_id.clone();
        let tags = front
            .tags
            .clone()
            .map(|tags| Rc::new(CachedTags::new(tags)));

        // Coerce clusterless FORWARD to UNAUTHORIZED before doing any
        // expensive parsing: those routes can never proceed to a backend, so
        // emitting a 401 is the safe default. Empty redirect_template is
        // treated as None semantics so we never store an empty Rc<[…]>.
        let redirect_template = redirect_template.filter(|s| !s.is_empty());
        let rewrite_host = rewrite_host.filter(|s| !s.is_empty());
        let rewrite_path = rewrite_path.filter(|s| !s.is_empty());

        // Checked again here as the answer status is below, and for the same
        // reason.
        let weighted_clusters = WeightedClusters::of(front, redirect)?.map(Rc::new);
        debug_assert!(
            weighted_clusters.is_none()
                || (cluster_id.is_none() && redirect == RedirectPolicy::Forward),
            "weighted clusters stand in for the cluster of a frontend that forwards"
        );

        let deny = match (&cluster_id, redirect) {
            (_, RedirectPolicy::Unauthorized) => true,
            (None, RedirectPolicy::Forward) if weighted_clusters.is_none() => {
                let (domain_kind, domain_bytes) = match &domain_rule {
                    DomainRule::Any => ("any", 0),
                    DomainRule::Exact(value) => ("exact", value.len()),
                    DomainRule::Wildcard(value) => ("wildcard", value.len()),
                    DomainRule::Regex(value) => ("regex", value.as_str().len()),
                };
                let (path_kind, path_bytes) = match &path_rule {
                    PathRule::Prefix(value) => ("prefix", value.len()),
                    PathRule::Regex(value) => ("regex", value.as_str().len()),
                    PathRule::Equals(value) => ("equals", value.len()),
                    PathRule::RegexPath(value) => ("regex_path", value.as_str().len()),
                    PathRule::EqualsPath(value) => ("equals_path", value.len()),
                };
                warn!(
                    "{} Frontend[domain_kind={}, domain_bytes={}, path_kind={}, path_bytes={}]: forward on clusterless frontends are unauthorized",
                    log_module_context!(),
                    domain_kind,
                    domain_bytes,
                    path_kind,
                    path_bytes,
                );
                true
            }
            _ => false,
        };
        // An `ANSWER` frontend answers its status itself (sozu-proxy/sozu#1962).
        // Checked again here, not only in `Router::build_http_front`,
        // because this constructor is public and takes the policy apart from
        // `front`.
        let answer_status = validate_answer_policy(Some(redirect as i32), front.answer_status)
            .map_err(RouterError::InvalidAnswerPolicy)?;
        if deny || answer_status.is_some() {
            // The Unauthorized and Answer policies zero out request rewrites,
            // header injections and the redirect template (the request never
            // reaches a backend, and the answer renders no `Location`), but
            // RFC 6797 §8.1 still requires HSTS on the default answer when
            // the frontend is on an HTTPS listener. Build the HSTS edit (when
            // configured) so the per-stream snapshot copy in `mux/router.rs`
            // carries it through to `set_default_answer_with_retry_after`.
            let mut hsts_headers_response: Vec<HeaderEdit> = Vec::new();
            if let Some(cfg) = hsts
                && matches!(cfg.enabled, Some(true))
                && let Some(rendered) = render_hsts(cfg)
            {
                let mode = if matches!(cfg.force_replace_backend, Some(true)) {
                    HeaderEditMode::Set
                } else {
                    HeaderEditMode::SetIfAbsent
                };
                hsts_headers_response.push(HeaderEdit {
                    key: Rc::from(&b"strict-transport-security"[..]),
                    val: rendered.into_bytes().into(),
                    mode,
                });
                crate::incr!(names::http::HSTS_FRONTEND_ADDED);
            }
            let redirect = if deny {
                RedirectPolicy::Unauthorized
            } else {
                RedirectPolicy::Answer
            };
            // Pair assertion: the two short-circuit shapes never mix, a
            // status travels with the Answer policy only.
            debug_assert!(
                (redirect == RedirectPolicy::Answer) == answer_status.is_some(),
                "an answer status is carried exactly by an Answer frontend"
            );
            debug_assert!(
                hsts_headers_response
                    .iter()
                    .all(|edit| edit.key.as_ref() == b"strict-transport-security"),
                "a deny or answer frontend carries the HSTS edit alone"
            );

            debug_assert!(
                weighted_clusters.is_none(),
                "a frontend that answers by itself shares no request"
            );
            return Ok(Self {
                cluster_id,
                weighted_clusters: None,
                redirect,
                redirect_scheme,
                redirect_template: None,
                capture_cap_host: 0,
                capture_cap_path: 0,
                rewrite_host: None,
                rewrite_path: None,
                rewrite_port: None,
                headers_request: Rc::new([]),
                headers_response: hsts_headers_response.into(),
                required_auth,
                tags,
                answer_status,
                inherits_listener_hsts,
            });
        }

        // Capture caps: the maximum index a `$HOST[N]` / `$PATH[N]`
        // template can reference for this rule pair. Index 0 is always the
        // full hostname/path; subsequent indices are wildcard tail / regex
        // groups.
        //
        // On the trie, `*` captures the leftmost label wherever it stands. A
        // pre or post rule reads it as any host when it is alone
        // (`DomainRule::Any`) and as a literal beside a regex label
        // (`convert_regex_domain_rule`), and captures nothing for it.
        let star_on_the_trie = front.position == RulePosition::Tree
            && (front.hostname == "*" || front.hostname.starts_with("*."));
        let mut capture_cap_host = match domain_rule {
            DomainRule::Any => 1 + usize::from(star_on_the_trie),
            DomainRule::Exact(_) => 1,
            DomainRule::Wildcard(_) => 2,
            DomainRule::Regex(regex) => regex.captures_len() + usize::from(star_on_the_trie),
        };
        let mut capture_cap_path = match path_rule {
            PathRule::Equals(_) | PathRule::EqualsPath(_) => 1,
            PathRule::Prefix(_) => 2,
            PathRule::Regex(regex) | PathRule::RegexPath(regex) => regex.captures_len(),
        };
        let mut used_capture_host = 0usize;
        let mut used_capture_path = 0usize;
        let rewrite_host_parts = if let Some(p) = rewrite_host {
            // A template with no `$` placeholder is a literal: every request
            // gets exactly this host, so one `check_rewritten_host` refuses
            // is answered 400 on every request by `Router::route_from_request`
            // (`crates/proto/src/protocol/mux/router.rs`). Say so once, and register
            // the frontend anyway: refusing it would make the loaders that
            // skip a refused frontend hand its paths to a broader one. A
            // `silent_close` frontend closes before that check and is not told.
            if !p.contains('$')
                && redirect != RedirectPolicy::SilentClose
                && check_rewritten_host(&p).is_err()
            {
                warn!(
                    "{} Frontend[rewrite_host_bytes={}]: this literal rewrite_host is not host[:port]; every request to this frontend will be answered 400",
                    log_module_context!(),
                    p.len(),
                );
            }
            Some(
                RewriteParts::parse(
                    &p,
                    capture_cap_host,
                    capture_cap_path,
                    &mut used_capture_host,
                    &mut used_capture_path,
                )
                .ok_or(RouterError::InvalidHostRewrite(p))?,
            )
        } else {
            None
        };
        let rewrite_path_parts = if let Some(p) = rewrite_path {
            Some(
                RewriteParts::parse(
                    &p,
                    capture_cap_host,
                    capture_cap_path,
                    &mut used_capture_host,
                    &mut used_capture_path,
                )
                .ok_or(RouterError::InvalidPathRewrite(p))?,
            )
        } else {
            None
        };
        // Skip capture extraction at lookup time when no template references
        // a capture for this dimension.
        if used_capture_host == 0 {
            capture_cap_host = 0;
        }
        if used_capture_path == 0 {
            capture_cap_path = 0;
        }

        let mut headers_request = Vec::new();
        let mut headers_response = Vec::new();
        for header in headers {
            let edit = HeaderEdit {
                key: header.key.as_bytes().into(),
                val: header.val.as_bytes().into(),
                mode: HeaderEditMode::Append,
            };
            match header.position() {
                HeaderPosition::Request => headers_request.push(edit),
                HeaderPosition::Response => headers_response.push(edit),
                HeaderPosition::Both => {
                    headers_request.push(edit.clone());
                    headers_response.push(edit);
                }
                // The proto-default-encoded shape (`position: 0`). The TOML
                // loader rejects this case in `parse_header_edit` so the
                // path is only reachable via a manually-constructed
                // `Header { position: 0, … }` from a buggy or older
                // client. Drop the edit rather than guessing a position.
                HeaderPosition::Unspecified => {
                    warn!(
                        "{} dropping {:?} with HEADER_POSITION_UNSPECIFIED",
                        log_module_context!(),
                        header,
                    );
                }
            }
        }

        // Materialise HSTS (RFC 6797) into the response-side header
        // collection as a single `SetIfAbsent` edit so an upstream-emitted
        // `Strict-Transport-Security` survives unchanged (RFC 6797 §6.1
        // single-header requirement). `enabled = Some(false)` is the
        // explicit-disable signal — emit nothing. The §7.2 "no STS over
        // plaintext HTTP" gate is enforced by the runtime snapshot site,
        // which only copies `headers_response` for HTTPS-served requests.
        if let Some(cfg) = hsts
            && matches!(cfg.enabled, Some(true))
        {
            if let Some(rendered) = render_hsts(cfg) {
                // RFC 6797 §6.1 default: PRESERVE backend-supplied STS
                // (SetIfAbsent). Operator opts into harden-centrally
                // override via `force_replace_backend = true`, which
                // selects `Set` (delete-then-insert) so any backend
                // STS is replaced with sozu's rendered policy.
                let mode = if matches!(cfg.force_replace_backend, Some(true)) {
                    HeaderEditMode::Set
                } else {
                    HeaderEditMode::SetIfAbsent
                };
                headers_response.push(HeaderEdit {
                    key: Rc::from(&b"strict-transport-security"[..]),
                    val: rendered.into_bytes().into(),
                    mode,
                });
                crate::incr!(names::http::HSTS_FRONTEND_ADDED);
            } else {
                // Both upstream config layers (FileHstsConfig::to_proto and
                // build_hsts_from_cli) substitute DEFAULT_HSTS_MAX_AGE when
                // enabled = Some(true) && max_age = None, so reaching this
                // branch means a programmatic IPC sender produced an
                // ill-formed HstsConfig. Surface it loudly rather than
                // silently emitting no header — operators inspecting their
                // dashboards for http.hsts.unrendered will catch the bug.
                warn!(
                    "{} HSTS enabled = true on frontend cluster_id_bytes={:?} but render_hsts \
                     returned None (max_age missing). Frontend will not emit \
                     Strict-Transport-Security; the config layer that built \
                     this HstsConfig must substitute DEFAULT_HSTS_MAX_AGE.",
                    log_module_context!(),
                    cluster_id.as_deref().map(str::len),
                );
                crate::incr!(names::http::HSTS_UNRENDERED);
            }
        }

        Ok(Frontend {
            cluster_id,
            weighted_clusters,
            redirect,
            redirect_scheme,
            redirect_template,
            capture_cap_host,
            capture_cap_path,
            rewrite_host: rewrite_host_parts,
            rewrite_path: rewrite_path_parts,
            rewrite_port,
            headers_request: headers_request.into(),
            headers_response: headers_response.into(),
            required_auth,
            tags,
            answer_status: None,
            inherits_listener_hsts,
        })
    }

    /// Build a minimal Frontend that simply forwards to `cluster_id`,
    /// with no rewrite / header / auth configuration. Equivalent to a
    /// `Route::ClusterId(cluster_id)` lookup-wise (lookup short-circuits
    /// to `RouteResult::forward(id)` for both shapes), with the added
    /// ability to carry response-header edits — used by
    /// [`Router::refresh_inheriting_hsts`] to promote a lightweight
    /// `Route::ClusterId` to a `Route::Frontend` carrying just the
    /// listener-default HSTS edit. The `inherits_listener_hsts = true`
    /// marker lets subsequent listener-default patches keep refreshing
    /// the promoted entry.
    pub(crate) fn minimal_forward(cluster_id: ClusterId) -> Self {
        Self {
            cluster_id: Some(cluster_id),
            weighted_clusters: None,
            redirect: RedirectPolicy::Forward,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            capture_cap_host: 0,
            capture_cap_path: 0,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::new([]),
            required_auth: false,
            tags: None,
            answer_status: None,
            inherits_listener_hsts: true,
        }
    }

    /// Build a minimal clusterless Frontend with the
    /// [`RedirectPolicy::Unauthorized`] policy. Equivalent to a
    /// `Route::Deny` lookup-wise (both yield a 401 default answer),
    /// with the added ability to carry response-header edits — used by
    /// [`Router::refresh_inheriting_hsts`] to promote `Route::Deny`
    /// entries when the listener-default HSTS becomes enabled, so the
    /// 401 default answer carries the `Strict-Transport-Security`
    /// header per RFC 6797 §8.1. The `inherits_listener_hsts = true`
    /// marker lets subsequent listener-default patches keep refreshing
    /// the promoted entry.
    pub(crate) fn minimal_deny() -> Self {
        Self {
            cluster_id: None,
            weighted_clusters: None,
            redirect: RedirectPolicy::Unauthorized,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            capture_cap_host: 0,
            capture_cap_path: 0,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::new([]),
            required_auth: false,
            tags: None,
            answer_status: None,
            inherits_listener_hsts: true,
        }
    }
}

/// Carry a `REGEX_PATH` request's query string over to its rewritten path
/// (sozu-proxy/sozu#1909). The rule matched, and its `$PATH[n]` captured,
/// the path alone, so a template cannot reach the query: it is appended,
/// `?` included, unless the rewritten path already carries a `?` of its
/// own, in which case the template's query is kept as written and the
/// original one is dropped. `original_query` is empty for every other rule
/// kind and for a request without a query, and nothing is appended.
fn append_original_query(mut rewritten: String, original_query: &[u8]) -> String {
    debug_assert!(
        original_query.is_empty() || original_query[0] == b'?',
        "a non-empty original query starts with its `?`",
    );
    let had_own_query = rewritten.contains('?');
    if !original_query.is_empty() && !had_own_query {
        // The query half was split off the `&str` the router was handed, on
        // the ASCII `?`, so it is valid UTF-8 and `from_utf8` never fails.
        rewritten.push_str(from_utf8(original_query).unwrap_or_default());
    }
    debug_assert!(
        had_own_query || rewritten.ends_with(from_utf8(original_query).unwrap_or_default()),
        "absent a query of its own, the rewritten path must end with the original query",
    );
    rewritten
}

/// Routing decision returned by [`Router::lookup`] and consumed by the
/// session layer.
///
/// Computed from a matched [`Frontend`] by running [`RewriteParts::run`]
/// against the captures collected during routing. Legacy [`Route::ClusterId`]
/// and [`Route::Deny`] entries synthesize a minimal `RouteResult` with the
/// proto enums set to defaults (`FORWARD` / `UNAUTHORIZED`) so existing
/// session code keeps working until the mux layer is updated to read every
/// `RouteResult` field directly.
///
/// Implements `PartialEq` for test parity: existing router tests compare
/// `router.lookup(...)` against an expected route. Equality compares every
/// public field, including the `Rc<[HeaderEdit]>` slices via pointer-or-content
/// equality on the slice contents.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteResult {
    pub cluster_id: Option<ClusterId>,
    /// The clusters that share the requests of the frontend, which then has no
    /// `cluster_id` (sozu-proxy/sozu#2009). The lookup chooses none:
    /// `Router::route_from_request` (`crates/proto/src/protocol/mux/router.rs`)
    /// draws one per request.
    pub weighted_clusters: Option<Rc<WeightedClusters>>,
    pub redirect: RedirectPolicy,
    pub redirect_scheme: RedirectScheme,
    pub redirect_template: Option<String>,
    pub rewritten_host: Option<String>,
    pub rewritten_path: Option<String>,
    pub rewritten_port: Option<u16>,
    pub headers_request: Rc<[HeaderEdit]>,
    pub headers_response: Rc<[HeaderEdit]>,
    pub required_auth: bool,
    pub tags: Option<Rc<CachedTags>>,
    /// The status of a [`RedirectPolicy::Answer`] frontend
    /// (sozu-proxy/sozu#1962), `None` for every other policy.
    pub answer_status: Option<u16>,
}

impl RouteResult {
    /// Synthesize a `RouteResult` representing a 401 (Deny) decision.
    pub fn deny(cluster_id: Option<ClusterId>) -> Self {
        Self {
            cluster_id,
            weighted_clusters: None,
            redirect: RedirectPolicy::Unauthorized,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            rewritten_host: None,
            rewritten_path: None,
            rewritten_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::new([]),
            required_auth: false,
            tags: None,
            answer_status: None,
        }
    }

    /// Synthesize a `RouteResult` representing a "forward to this cluster"
    /// decision (legacy [`Route::ClusterId`] adapter).
    pub fn forward(cluster_id: ClusterId) -> Self {
        Self {
            cluster_id: Some(cluster_id),
            weighted_clusters: None,
            redirect: RedirectPolicy::Forward,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            rewritten_host: None,
            rewritten_path: None,
            rewritten_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::new([]),
            required_auth: false,
            tags: None,
            answer_status: None,
        }
    }

    /// Build a `RouteResult` from a [`Frontend`] and the captures collected
    /// for this lookup.
    fn from_frontend(
        frontend: &Frontend,
        captures_host: Vec<&str>,
        path: &[u8],
        path_rule: &PathRule,
    ) -> Self {
        // Unauthorized short-circuit: skip the path-capture extraction
        // entirely — the response will not consume any rewrite output.
        // `headers_response` IS preserved here (unlike `headers_request`)
        // so the per-stream snapshot copy in `mux/router.rs` can still
        // pick up the per-frontend HSTS edit and inject it on the 401
        // default answer (RFC 6797 §8.1 — HSTS applies to all response
        // codes, including the proxy's typed unauthorized answer).
        //
        // An Answer frontend (sozu-proxy/sozu#1962) takes the same short-cut:
        // its answer reads no rewrite output either, so a rewrite template it
        // carries can never refuse it with a 400.
        if matches!(
            frontend.redirect,
            RedirectPolicy::Unauthorized | RedirectPolicy::Answer
        ) {
            debug_assert_eq!(
                frontend.answer_status.is_some(),
                frontend.redirect == RedirectPolicy::Answer,
                "an answer status is carried exactly by an Answer frontend"
            );
            return Self {
                cluster_id: frontend.cluster_id.clone(),
                // Always `None`: only a frontend that forwards has some.
                weighted_clusters: frontend.weighted_clusters.clone(),
                redirect: frontend.redirect,
                redirect_scheme: frontend.redirect_scheme,
                redirect_template: frontend.redirect_template.clone(),
                rewritten_host: None,
                rewritten_path: None,
                rewritten_port: None,
                headers_request: Rc::new([]),
                headers_response: frontend.headers_response.clone(),
                required_auth: frontend.required_auth,
                tags: frontend.tags.clone(),
                answer_status: frontend.answer_status,
            };
        }

        // A `REGEX_PATH` or `EQUALS_PATH` rule matched the path alone, so
        // every `$PATH[n]`, index 0 included, is taken from the path alone
        // too, and the query it never saw is carried over to the rewritten
        // path below.
        let (path, original_query) = match path_rule {
            PathRule::RegexPath(_) | PathRule::EqualsPath(_) => split_query(path),
            _ => (path, &path[path.len()..]),
        };
        let mut captures_path: Vec<&str> = Vec::with_capacity(frontend.capture_cap_path);
        if frontend.capture_cap_path > 0 {
            captures_path.push(from_utf8(path).unwrap_or_default());
            match path_rule {
                PathRule::Prefix(prefix) => {
                    let tail_start = prefix.len().min(path.len());
                    captures_path.push(from_utf8(&path[tail_start..]).unwrap_or_default());
                }
                PathRule::Regex(regex) | PathRule::RegexPath(regex) => {
                    if let Some(caps) = regex.captures(path) {
                        captures_path.extend(caps.iter().skip(1).map(|c| {
                            c.map(|m| from_utf8(m.as_bytes()).unwrap_or_default())
                                .unwrap_or("")
                        }));
                    }
                }
                PathRule::Equals(_) | PathRule::EqualsPath(_) => {}
            }
        }

        Self {
            cluster_id: frontend.cluster_id.clone(),
            weighted_clusters: frontend.weighted_clusters.clone(),
            redirect: frontend.redirect,
            redirect_scheme: frontend.redirect_scheme,
            redirect_template: frontend.redirect_template.clone(),
            rewritten_host: frontend
                .rewrite_host
                .as_ref()
                .map(|rewrite| rewrite.run(&captures_host, &captures_path)),
            rewritten_path: frontend.rewrite_path.as_ref().map(|rewrite| {
                append_original_query(rewrite.run(&captures_host, &captures_path), original_query)
            }),
            rewritten_port: frontend.rewrite_port,
            headers_request: frontend.headers_request.clone(),
            headers_response: frontend.headers_response.clone(),
            required_auth: frontend.required_auth,
            tags: frontend.tags.clone(),
            // Always `None`: an Answer frontend returned above.
            answer_status: frontend.answer_status,
        }
    }

    /// Build a `RouteResult` for a pre/post rule match.
    ///
    /// Pre/post rules carry the matched [`DomainRule`] directly so we can
    /// extract host captures from it without going through the trie.
    fn new_no_trie<'a>(
        domain: &'a [u8],
        domain_rule: &DomainRule,
        path: &'a [u8],
        path_rule: &PathRule,
        route: &Route,
    ) -> Self {
        let frontend = match route {
            Route::Frontend(f) => f.clone(),
            Route::ClusterId(id) => return Self::forward(id.clone()),
            Route::Deny => return Self::deny(None),
        };
        let mut captures_host: Vec<&str> = Vec::with_capacity(frontend.capture_cap_host);
        if frontend.capture_cap_host > 0 {
            captures_host.push(from_utf8(domain).unwrap_or_default());
            match domain_rule {
                DomainRule::Wildcard(pattern) => {
                    // `domain` lost its absolute-form trailing dot in
                    // `normalize_hostname`; the pattern loses its own here,
                    // or `*.example.com.` would cut one byte short.
                    let suffix = split_absolute_form(pattern).0;
                    let head_end = domain.len().saturating_sub(suffix.len().saturating_sub(1));
                    captures_host.push(from_utf8(&domain[..head_end]).unwrap_or_default());
                }
                DomainRule::Regex(regex) => {
                    if let Some(caps) = regex.captures(domain) {
                        captures_host.extend(caps.iter().skip(1).map(|c| {
                            c.map(|m| from_utf8(m.as_bytes()).unwrap_or_default())
                                .unwrap_or("")
                        }));
                    }
                }
                DomainRule::Any | DomainRule::Exact(_) => {}
            }
        }
        Self::from_frontend(&frontend, captures_host, path, path_rule)
    }

    /// Build a `RouteResult` for a tree-match.
    ///
    /// Tree matches carry the captures collected by the trie traversal
    /// (`InlineTrieMatches`) alongside the matched leaf path rule.
    ///
    /// The trie records segments in walk order, rightmost label first, so
    /// they are read back in reverse: `$HOST[n]` counts left to right, as the
    /// whole-host regex of a pre/post rule does (sozu#1595). Each segment's
    /// own groups keep their regex order.
    fn new_with_trie<'a, 'b>(
        domain: &'a [u8],
        domain_submatches: &InlineTrieMatches<'a, 'b>,
        path: &'a [u8],
        path_rule: &PathRule,
        route: &Route,
    ) -> Self {
        let frontend = match route {
            Route::Frontend(f) => f.clone(),
            Route::ClusterId(id) => return Self::forward(id.clone()),
            Route::Deny => return Self::deny(None),
        };
        let mut captures_host: Vec<&str> = Vec::with_capacity(frontend.capture_cap_host);
        if frontend.capture_cap_host > 0 {
            captures_host.push(from_utf8(domain).unwrap_or_default());
            for submatch in domain_submatches.iter().rev() {
                match submatch {
                    TrieSubMatch::Wildcard(part) => {
                        captures_host.push(from_utf8(part).unwrap_or_default());
                    }
                    TrieSubMatch::Regexp(part, regex) => {
                        if let Some(caps) = regex.captures(part) {
                            captures_host.extend(caps.iter().skip(1).map(|c| {
                                c.map(|m| from_utf8(m.as_bytes()).unwrap_or_default())
                                    .unwrap_or("")
                            }));
                        }
                    }
                }
            }
        }
        Self::from_frontend(&frontend, captures_host, path, path_rule)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use quickcheck::{Arbitrary, Gen, TestResult, quickcheck};

    /// A frontend's `method` is classified by the same case-sensitive
    /// [`Method::new`] as the request's (sozu-proxy/sozu#1451), so the
    /// operator-facing rule is "declare the method in the exact case the
    /// client sends". A frontend declared `method = "get"` is a custom-method
    /// rule: it no longer answers a canonical `GET` request, and it answers a
    /// literal `get` one instead.
    #[test]
    fn method_rule_is_case_sensitive() {
        let declared_lowercase = MethodRule::new(Some("get".to_owned()));

        assert_eq!(
            declared_lowercase.inner,
            Some(Method::Custom("get".to_owned())),
            "a lowercase declaration must not collapse onto Method::Get"
        );
        assert!(
            declared_lowercase.matches(&Method::Get) == MethodRuleResult::None,
            "a lowercase declaration must not match a canonical GET request"
        );
        assert!(
            declared_lowercase.matches(&Method::new(b"get")) == MethodRuleResult::Equals,
            "a lowercase declaration must match a literal lowercase request"
        );

        let declared_canonical = MethodRule::new(Some("GET".to_owned()));

        assert!(
            declared_canonical.matches(&Method::Get) == MethodRuleResult::Equals,
            "a canonical declaration must still match a canonical GET request"
        );
        assert!(
            declared_canonical.matches(&Method::new(b"get")) == MethodRuleResult::None,
            "a canonical declaration must not match a lowercase request"
        );
    }

    pub(crate) fn test_http_frontend() -> HttpFrontend {
        HttpFrontend {
            cluster_id: Some("cluster".into()),
            address: "127.0.0.1:8080"
                .parse()
                .expect("test frontend address must parse"),
            hostname: "example.com".to_owned(),
            path: CommandPathRule::prefix("/".to_owned()),
            method: None,
            position: RulePosition::Tree,
            tags: None,
            redirect: None,
            redirect_scheme: None,
            redirect_template: None,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            required_auth: None,
            headers: Vec::new(),
            hsts: None,
            header_predicates: Vec::new(),
            answer_status: None,
            priority: None,
            weighted_clusters: Vec::new(),
        }
    }

    #[test]
    fn clusterless_forward_warning_redacts_domain_and_path_rules() {
        const DOMAIN_SECRET: &str = "clusterless_domain_secret_sentinel";
        const PATH_SECRET: &str = "CLUSTERLESS_PATH_SECRET_SENTINEL";

        // The hostname stays below `MAX_HOSTNAME_LENGTH` so it reaches the
        // code under test instead of the pre-parse bound; the redaction
        // property being asserted is length-independent.
        let domain = format!("{DOMAIN_SECRET}{}", "x".repeat(2048));
        let path = format!("/{PATH_SECRET}{}", "x".repeat(4096));
        let domain_len = domain.len();
        let path_len = path.len();
        let output = crate::capture_test_logs(move || {
            let mut router = Router::new();
            let mut front = test_http_frontend();
            front.cluster_id = None;
            front.hostname = domain;
            front.path = CommandPathRule::prefix(path);
            front.redirect = Some(RedirectPolicy::Forward as i32);
            router
                .add_http_front(&front)
                .expect("clusterless forward must be coerced to unauthorized");
        });

        for secret in [DOMAIN_SECRET, PATH_SECRET] {
            assert!(
                !output.contains(secret),
                "clusterless-forward warning leaked rule marker {secret}"
            );
        }
        for metadata in [
            "domain_kind=exact".to_owned(),
            format!("domain_bytes={domain_len}"),
            "path_kind=prefix".to_owned(),
            format!("path_bytes={path_len}"),
        ] {
            assert!(
                output.contains(&metadata),
                "clusterless-forward warning omitted bounded metadata {metadata}: {output}"
            );
        }
        assert!(
            output.len() <= 512,
            "clusterless-forward warning is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn malformed_hsts_warning_redacts_cluster_id() {
        const CLUSTER_SECRET: &str = "MALFORMED_HSTS_CLUSTER_SECRET_SENTINEL";

        let cluster_id = format!("{CLUSTER_SECRET}{}", "x".repeat(4096));
        let cluster_id_len = cluster_id.len();
        let output = crate::capture_test_logs(move || {
            let mut router = Router::new();
            let mut front = test_http_frontend();
            front.cluster_id = Some(cluster_id.into());
            front.hsts = Some(HstsConfig {
                enabled: Some(true),
                max_age: None,
                include_subdomains: Some(true),
                preload: Some(true),
                force_replace_backend: Some(false),
            });
            router
                .add_http_front(&front)
                .expect("malformed HSTS must preserve routing and omit the header");
        });

        assert!(
            !output.contains(CLUSTER_SECRET),
            "malformed-HSTS warning leaked cluster id {CLUSTER_SECRET}"
        );
        assert!(
            output.contains(&format!("cluster_id_bytes=Some({cluster_id_len})")),
            "malformed-HSTS warning omitted the bounded cluster id length: {output}"
        );
        assert!(
            output.len() <= 768,
            "malformed-HSTS warning is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn router_errors_redact_frontend_rule_and_rewrite_fields() {
        const PATH_SECRET: &str = "ROUTER_ERROR_PATH_SECRET_SENTINEL";
        const HOSTNAME_SECRET: &str = "ROUTER_ERROR_HOSTNAME_SECRET_SENTINEL";
        const HOST_REWRITE_SECRET: &str = "ROUTER_ERROR_HOST_REWRITE_SECRET_SENTINEL";
        const PATH_REWRITE_SECRET: &str = "ROUTER_ERROR_PATH_REWRITE_SECRET_SENTINEL";

        let long_value = |marker: &str| format!("{marker}{}", "x".repeat(4096));
        let cases = [
            (
                "path_bytes",
                PATH_SECRET,
                long_value(PATH_SECRET).len(),
                RouterError::InvalidPathRule(long_value(PATH_SECRET)),
            ),
            (
                "hostname_bytes",
                HOSTNAME_SECRET,
                long_value(HOSTNAME_SECRET).len(),
                RouterError::InvalidDomain {
                    hostname: long_value(HOSTNAME_SECRET),
                },
            ),
            (
                "rewrite_host_bytes",
                HOST_REWRITE_SECRET,
                long_value(HOST_REWRITE_SECRET).len(),
                RouterError::InvalidHostRewrite(long_value(HOST_REWRITE_SECRET)),
            ),
            (
                "rewrite_path_bytes",
                PATH_REWRITE_SECRET,
                long_value(PATH_REWRITE_SECRET).len(),
                RouterError::InvalidPathRewrite(long_value(PATH_REWRITE_SECRET)),
            ),
        ];

        for (length_label, secret, value_len, error) in cases {
            for (format_label, output) in [
                ("Display", error.to_string()),
                ("Debug", format!("{error:?}")),
            ] {
                assert!(
                    !output.contains(secret),
                    "RouterError {format_label} leaked frontend marker {secret}"
                );
                let metadata = format!("{length_label}={value_len}");
                assert!(
                    output.contains(&metadata),
                    "RouterError {format_label} omitted bounded metadata {metadata}: {output}"
                );
                assert!(
                    output.len() <= 256,
                    "RouterError {format_label} output is not bounded: {} bytes",
                    output.len()
                );
            }
        }
    }

    #[test]
    fn route_miss_error_retains_inputs_but_bounds_textual_formatting() {
        const HOST_SECRET: &str = "ROUTE_MISS_HOST_SECRET_SENTINEL";
        const PATH_SECRET: &str = "ROUTE_MISS_PATH_SECRET_SENTINEL";
        const METHOD_SECRET: &str = "ROUTE_MISS_METHOD_SECRET_SENTINEL";

        let long_value = |marker: &str| format!("{marker}{}", "x".repeat(4096));
        let host = long_value(HOST_SECRET);
        let path = long_value(PATH_SECRET);
        let method = Method::Custom(long_value(METHOD_SECRET));
        let error = match Router::new().lookup(&host, &path, &method) {
            Err(error) => error,
            Ok(_) => panic!("empty router must return a route miss"),
        };

        match &error {
            RouterError::RouteNotFound {
                host: retained_host,
                path: retained_path,
                method: retained_method,
            } => {
                assert_eq!(retained_host, &host);
                assert_eq!(retained_path, &path);
                assert_eq!(retained_method, &method);
            }
            other => panic!("expected RouterError::RouteNotFound, got {other:?}"),
        }

        for output in [error.to_string(), format!("{error:?}")] {
            for secret in [HOST_SECRET, PATH_SECRET, METHOD_SECRET] {
                assert!(
                    !output.contains(secret),
                    "route miss formatting leaked {secret}: {output}"
                );
            }
            for metadata in [
                format!("host_bytes={}", host.len()),
                format!("path_bytes={}", path.len()),
                format!("bytes={}", method.as_ref().len()),
            ] {
                assert!(
                    output.contains(&metadata),
                    "route miss formatting omitted {metadata}: {output}"
                );
            }
            assert!(
                output.len() <= 256,
                "route miss formatting is not bounded: {} bytes",
                output.len()
            );
        }
    }

    #[test]
    fn render_hsts_max_age_only() {
        let cfg = HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        assert_eq!(render_hsts(&cfg), Some("max-age=31536000".to_owned()));
    }

    #[test]
    fn render_hsts_with_include_subdomains() {
        let cfg = HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: Some(true),
            preload: None,
            force_replace_backend: None,
        };
        assert_eq!(
            render_hsts(&cfg),
            Some("max-age=31536000; includeSubDomains".to_owned())
        );
    }

    #[test]
    fn render_hsts_with_preload_only() {
        let cfg = HstsConfig {
            enabled: Some(true),
            max_age: Some(63_072_000),
            include_subdomains: None,
            preload: Some(true),
            force_replace_backend: None,
        };
        assert_eq!(
            render_hsts(&cfg),
            Some("max-age=63072000; preload".to_owned())
        );
    }

    #[test]
    fn render_hsts_full() {
        let cfg = HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: Some(true),
            preload: Some(true),
            force_replace_backend: None,
        };
        assert_eq!(
            render_hsts(&cfg),
            Some("max-age=31536000; includeSubDomains; preload".to_owned())
        );
    }

    #[test]
    fn render_hsts_kill_switch_max_age_zero() {
        let cfg = HstsConfig {
            enabled: Some(true),
            max_age: Some(0),
            include_subdomains: Some(true),
            preload: None,
            force_replace_backend: None,
        };
        // `max_age = 0` is the RFC 6797 §11.4 kill switch and renders
        // verbatim — UA receives it and stops treating the host as a
        // Known HSTS Host.
        assert_eq!(
            render_hsts(&cfg),
            Some("max-age=0; includeSubDomains".to_owned())
        );
    }

    #[test]
    fn render_hsts_omitted_when_max_age_missing() {
        let cfg = HstsConfig {
            enabled: Some(true),
            max_age: None,
            include_subdomains: Some(true),
            preload: None,
            force_replace_backend: None,
        };
        // The TOML loader substitutes the default at config-load; if the
        // field reaches `render_hsts` as `None`, suppress emission so a
        // malformed wire frame can't accidentally render `max-age=`.
        assert_eq!(render_hsts(&cfg), None);
    }

    #[test]
    fn rebuild_with_listener_hsts_replaces_existing_entry() {
        // An inheriting frontend whose listener-default HSTS changed
        // from 1y → 2y must end up with the 2y entry on its
        // headers_response, with no leftover 1y entry.
        let frontend = Frontend {
            cluster_id: Some("api".into()),
            redirect: RedirectPolicy::Forward,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            capture_cap_host: 0,
            capture_cap_path: 0,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::from(vec![
                HeaderEdit {
                    key: Rc::from(&b"x-cache"[..]),
                    val: Rc::from(&b"hit"[..]),
                    mode: HeaderEditMode::Append,
                },
                HeaderEdit {
                    key: Rc::from(&b"strict-transport-security"[..]),
                    val: Rc::from(&b"max-age=31536000"[..]),
                    mode: HeaderEditMode::SetIfAbsent,
                },
            ]),
            required_auth: false,
            tags: None,
            inherits_listener_hsts: true,
            answer_status: None,
            weighted_clusters: None,
        };
        let new_hsts = HstsConfig {
            enabled: Some(true),
            max_age: Some(63_072_000),
            include_subdomains: Some(true),
            preload: None,
            force_replace_backend: None,
        };
        let new_edit = build_listener_hsts_edit(Some(&new_hsts));
        let rebuilt = rebuild_with_listener_hsts(&frontend, new_edit.as_ref());

        let response: Vec<_> = rebuilt.headers_response.iter().collect();
        assert_eq!(response.len(), 2, "x-cache + new STS, no leftover STS");
        assert_eq!(&*response[0].key, b"x-cache");
        assert_eq!(&*response[1].key, b"strict-transport-security");
        assert_eq!(
            &*response[1].val,
            b"max-age=63072000; includeSubDomains".as_slice()
        );
        assert!(rebuilt.inherits_listener_hsts);
    }

    #[test]
    fn rebuild_with_listener_hsts_strips_when_none() {
        // Listener-default HSTS removed → strip the existing STS edit
        // and add nothing. Operator response headers stay in place.
        let frontend = Frontend {
            cluster_id: Some("api".into()),
            redirect: RedirectPolicy::Forward,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            capture_cap_host: 0,
            capture_cap_path: 0,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::from(vec![
                HeaderEdit {
                    key: Rc::from(&b"x-cache"[..]),
                    val: Rc::from(&b"hit"[..]),
                    mode: HeaderEditMode::Append,
                },
                HeaderEdit {
                    key: Rc::from(&b"strict-transport-security"[..]),
                    val: Rc::from(&b"max-age=31536000"[..]),
                    mode: HeaderEditMode::SetIfAbsent,
                },
            ]),
            required_auth: false,
            tags: None,
            inherits_listener_hsts: true,
            answer_status: None,
            weighted_clusters: None,
        };
        let new_edit = build_listener_hsts_edit(None);
        let rebuilt = rebuild_with_listener_hsts(&frontend, new_edit.as_ref());
        let response: Vec<_> = rebuilt.headers_response.iter().collect();
        assert_eq!(response.len(), 1);
        assert_eq!(&*response[0].key, b"x-cache");
    }

    #[test]
    fn rebuild_with_listener_hsts_disabled_strips() {
        // `enabled = Some(false)` is the explicit-disable signal; the
        // existing STS entry is dropped and no new one is added.
        let frontend = Frontend {
            cluster_id: Some("api".into()),
            redirect: RedirectPolicy::Forward,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            capture_cap_host: 0,
            capture_cap_path: 0,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::from(vec![HeaderEdit {
                key: Rc::from(&b"strict-transport-security"[..]),
                val: Rc::from(&b"max-age=31536000"[..]),
                mode: HeaderEditMode::SetIfAbsent,
            }]),
            required_auth: false,
            tags: None,
            inherits_listener_hsts: true,
            answer_status: None,
            weighted_clusters: None,
        };
        let new_hsts = HstsConfig {
            enabled: Some(false),
            max_age: None,
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        let new_edit = build_listener_hsts_edit(Some(&new_hsts));
        let rebuilt = rebuild_with_listener_hsts(&frontend, new_edit.as_ref());
        assert_eq!(rebuilt.headers_response.len(), 0);
    }

    #[test]
    fn refresh_inheriting_hsts_skips_explicit_overrides() {
        // Two frontends: one inheriting (gets refreshed), one explicit
        // override (must NOT change). `Router::refresh_inheriting_hsts`
        // returns the count of refreshed entries.
        use crate::router::pattern_trie::TrieNode;
        let mut router = Router {
            pre: Vec::new(),
            tree: TrieNode::root(),
            post: Vec::new(),
            patterns: PatternCensus::default(),
        };
        let inheriting = Frontend {
            cluster_id: Some("api".into()),
            redirect: RedirectPolicy::Forward,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            capture_cap_host: 0,
            capture_cap_path: 0,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::from(vec![HeaderEdit {
                key: Rc::from(&b"strict-transport-security"[..]),
                val: Rc::from(&b"max-age=31536000"[..]),
                mode: HeaderEditMode::SetIfAbsent,
            }]),
            required_auth: false,
            tags: None,
            inherits_listener_hsts: true,
            answer_status: None,
            weighted_clusters: None,
        };
        let explicit = Frontend {
            cluster_id: Some("legacy".into()),
            redirect: RedirectPolicy::Forward,
            redirect_scheme: RedirectScheme::UseSame,
            redirect_template: None,
            capture_cap_host: 0,
            capture_cap_path: 0,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            headers_request: Rc::new([]),
            headers_response: Rc::from(vec![HeaderEdit {
                key: Rc::from(&b"strict-transport-security"[..]),
                val: Rc::from(&b"max-age=300"[..]),
                mode: HeaderEditMode::SetIfAbsent,
            }]),
            required_auth: false,
            tags: None,
            inherits_listener_hsts: false,
            answer_status: None,
            weighted_clusters: None,
        };
        router.pre.push(ListedRule {
            domain: DomainRule::Any,
            path: PathRule::Prefix("/api".to_owned()),
            method: MethodRule::new(None),
            headers: HeaderRules::default(),
            route: Route::Frontend(Rc::new(inheriting)),
            forms: PatternForms::default(),
            priority: 0,
        });
        router.post.push(ListedRule {
            domain: DomainRule::Any,
            path: PathRule::Prefix("/legacy".to_owned()),
            method: MethodRule::new(None),
            headers: HeaderRules::default(),
            route: Route::Frontend(Rc::new(explicit)),
            forms: PatternForms::default(),
            priority: 0,
        });

        let new_hsts = HstsConfig {
            enabled: Some(true),
            max_age: Some(63_072_000),
            include_subdomains: Some(true),
            preload: None,
            force_replace_backend: None,
        };
        let count = router.refresh_inheriting_hsts(Some(&new_hsts));
        assert_eq!(count, 1, "only the inheriting frontend should refresh");

        if let Route::Frontend(rc) = &router.pre[0].route {
            let response: Vec<_> = rc.headers_response.iter().collect();
            assert_eq!(
                &*response.last().unwrap().val,
                b"max-age=63072000; includeSubDomains".as_slice(),
                "inheriting frontend's STS must reflect the new listener default"
            );
        } else {
            panic!("pre[0] should be Route::Frontend");
        }
        if let Route::Frontend(rc) = &router.post[0].route {
            let response: Vec<_> = rc.headers_response.iter().collect();
            assert_eq!(
                &*response.last().unwrap().val,
                b"max-age=300".as_slice(),
                "explicit override must be preserved unchanged"
            );
        } else {
            panic!("post[0] should be Route::Frontend");
        }
    }

    #[test]
    fn refresh_inheriting_hsts_promotes_clusterid_on_enable() {
        // The "no policy" frontend case observed on cleverapps.io shared
        // (91k+ frontends, 99 % stored as `Route::ClusterId` with no
        // policy fields). Before the fix, `refresh_inheriting_hsts`
        // walked only `Route::Frontend` entries and silently skipped
        // these — leaving HSTS unapplied across the entire fleet.
        // Now the lightweight route is promoted in place to a
        // `Route::Frontend` carrying just the HSTS edit; subsequent
        // patches refresh the promoted entry through the normal
        // `inherits_listener_hsts == true` path.
        use crate::router::pattern_trie::TrieNode;
        let mut router = Router {
            pre: Vec::new(),
            tree: TrieNode::root(),
            post: vec![ListedRule {
                domain: DomainRule::Any,
                path: PathRule::Prefix("/".to_owned()),
                method: MethodRule::new(None),
                headers: HeaderRules::default(),
                route: Route::ClusterId("api".into()),
                forms: PatternForms::default(),
                priority: 0,
            }],
            patterns: PatternCensus::default(),
        };

        let new_hsts = HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: Some(true),
            preload: None,
            force_replace_backend: None,
        };
        let count = router.refresh_inheriting_hsts(Some(&new_hsts));
        assert_eq!(count, 1, "the ClusterId entry must be promoted + counted");

        let Route::Frontend(rc) = &router.post[0].route else {
            panic!("post[0] should now be Route::Frontend, not the original Route::ClusterId");
        };
        assert_eq!(rc.cluster_id.as_deref(), Some("api"));
        assert_eq!(
            rc.redirect,
            RedirectPolicy::Forward,
            "promoted entry must keep Forward semantics so lookup yields the same backend"
        );
        assert!(
            rc.inherits_listener_hsts,
            "promoted entry must mark itself inheriting so the next patch refreshes it"
        );
        let response: Vec<_> = rc.headers_response.iter().collect();
        assert_eq!(
            response.len(),
            1,
            "promoted entry carries exactly one STS edit, no operator headers"
        );
        assert_eq!(&*response[0].key, b"strict-transport-security");
        assert_eq!(
            &*response[0].val,
            b"max-age=31536000; includeSubDomains".as_slice()
        );
    }

    #[test]
    fn refresh_inheriting_hsts_promotes_deny_on_enable() {
        // RFC 6797 §8.1: HSTS applies to ALL HTTPS responses, including
        // proxy-generated 401s. A `Route::Deny` with no policy field at
        // add-time would, before the fix, never get HSTS injected onto
        // the 401 default answer even when the listener default
        // declared HSTS.
        use crate::router::pattern_trie::TrieNode;
        let mut router = Router {
            pre: Vec::new(),
            tree: TrieNode::root(),
            post: vec![ListedRule {
                domain: DomainRule::Any,
                path: PathRule::Prefix("/forbidden".to_owned()),
                method: MethodRule::new(None),
                headers: HeaderRules::default(),
                route: Route::Deny,
                forms: PatternForms::default(),
                priority: 0,
            }],
            patterns: PatternCensus::default(),
        };

        let new_hsts = HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        let count = router.refresh_inheriting_hsts(Some(&new_hsts));
        assert_eq!(count, 1);

        let Route::Frontend(rc) = &router.post[0].route else {
            panic!("post[0] should now be Route::Frontend, not the original Route::Deny");
        };
        assert_eq!(rc.cluster_id, None, "promoted Deny stays clusterless");
        assert_eq!(
            rc.redirect,
            RedirectPolicy::Unauthorized,
            "promoted Deny must keep Unauthorized so lookup yields a 401"
        );
        assert!(rc.inherits_listener_hsts);
        let response: Vec<_> = rc.headers_response.iter().collect();
        assert_eq!(response.len(), 1);
        assert_eq!(&*response[0].key, b"strict-transport-security");
        assert_eq!(&*response[0].val, b"max-age=31536000".as_slice());
    }

    #[test]
    fn refresh_inheriting_hsts_skips_lightweight_on_disable() {
        // No HSTS to emit → no allocation of a Route::Frontend just to
        // hold an empty headers_response. The lightweight route is
        // preserved as-is. Three sub-cases cover the disable surface:
        //   - new_hsts == None (operator omitted the field — preserve current… but
        //     this function is called only when the patch DID carry a value, so
        //     None here represents "block was not present"; lightweight stays).
        //   - new_hsts == Some(enabled = Some(false)) (explicit kill switch).
        //   - new_hsts == Some(enabled = Some(true), max_age = None) (malformed
        //     enable — render_hsts returns None, defense-in-depth gate).
        use crate::router::pattern_trie::TrieNode;
        let make_router = || Router {
            pre: vec![ListedRule {
                domain: DomainRule::Any,
                path: PathRule::Prefix("/".to_owned()),
                method: MethodRule::new(None),
                headers: HeaderRules::default(),
                route: Route::ClusterId("api".into()),
                forms: PatternForms::default(),
                priority: 0,
            }],
            tree: TrieNode::root(),
            post: vec![ListedRule {
                domain: DomainRule::Any,
                path: PathRule::Prefix("/forbidden".to_owned()),
                method: MethodRule::new(None),
                headers: HeaderRules::default(),
                route: Route::Deny,
                forms: PatternForms::default(),
                priority: 0,
            }],
            patterns: PatternCensus::default(),
        };

        for (label, hsts) in [
            ("none", None),
            (
                "disabled",
                Some(HstsConfig {
                    enabled: Some(false),
                    max_age: None,
                    include_subdomains: None,
                    preload: None,
                    force_replace_backend: None,
                }),
            ),
            (
                "enabled-without-max-age",
                Some(HstsConfig {
                    enabled: Some(true),
                    max_age: None,
                    include_subdomains: None,
                    preload: None,
                    force_replace_backend: None,
                }),
            ),
        ] {
            let mut router = make_router();
            let count = router.refresh_inheriting_hsts(hsts.as_ref());
            assert_eq!(count, 0, "no promotion expected for {label}");
            assert!(
                matches!(router.pre[0].route, Route::ClusterId(_)),
                "{label}: ClusterId must stay lightweight"
            );
            assert!(
                matches!(router.post[0].route, Route::Deny),
                "{label}: Deny must stay lightweight"
            );
        }
    }

    #[test]
    fn refresh_inheriting_hsts_promoted_entry_refreshes_on_subsequent_patches() {
        // First patch promotes ClusterId → Route::Frontend with HSTS.
        // Second patch with a different max-age must refresh the
        // promoted entry through the normal path-1 branch (no double
        // STS edit, no second promotion of an already-promoted entry).
        use crate::router::pattern_trie::TrieNode;
        let mut router = Router {
            pre: Vec::new(),
            tree: TrieNode::root(),
            post: vec![ListedRule {
                domain: DomainRule::Any,
                path: PathRule::Prefix("/".to_owned()),
                method: MethodRule::new(None),
                headers: HeaderRules::default(),
                route: Route::ClusterId("api".into()),
                forms: PatternForms::default(),
                priority: 0,
            }],
            patterns: PatternCensus::default(),
        };

        let first_patch = HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        assert_eq!(router.refresh_inheriting_hsts(Some(&first_patch)), 1);

        let second_patch = HstsConfig {
            enabled: Some(true),
            max_age: Some(63_072_000),
            include_subdomains: Some(true),
            preload: None,
            force_replace_backend: None,
        };
        assert_eq!(
            router.refresh_inheriting_hsts(Some(&second_patch)),
            1,
            "the previously promoted entry must be re-counted via the path-1 branch"
        );

        let Route::Frontend(rc) = &router.post[0].route else {
            panic!("post[0] should still be Route::Frontend after the second patch");
        };
        let response: Vec<_> = rc.headers_response.iter().collect();
        assert_eq!(
            response.len(),
            1,
            "second patch must REPLACE the existing STS edit, not append a duplicate"
        );
        assert_eq!(
            &*response[0].val,
            b"max-age=63072000; includeSubDomains".as_slice()
        );
    }

    #[test]
    fn refresh_inheriting_hsts_promoted_entry_loses_hsts_on_disable_patch() {
        // After a promotion, a disable patch must strip the STS edit
        // through the path-1 branch. The Route::Frontend wrapper stays
        // (we don't demote back to Route::ClusterId — the small per-
        // request overhead of running through `from_frontend` instead
        // of the short-circuit is acceptable, and demotion would
        // require carrying additional state).
        use crate::router::pattern_trie::TrieNode;
        let mut router = Router {
            pre: vec![ListedRule {
                domain: DomainRule::Any,
                path: PathRule::Prefix("/".to_owned()),
                method: MethodRule::new(None),
                headers: HeaderRules::default(),
                route: Route::ClusterId("api".into()),
                forms: PatternForms::default(),
                priority: 0,
            }],
            tree: TrieNode::root(),
            post: Vec::new(),
            patterns: PatternCensus::default(),
        };

        let enable = HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        assert_eq!(router.refresh_inheriting_hsts(Some(&enable)), 1);

        let disable = HstsConfig {
            enabled: Some(false),
            max_age: None,
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        assert_eq!(
            router.refresh_inheriting_hsts(Some(&disable)),
            1,
            "the promoted entry must still be touched on disable to strip its STS edit"
        );

        let Route::Frontend(rc) = &router.pre[0].route else {
            panic!("pre[0] should still be Route::Frontend (no demotion)");
        };
        assert_eq!(rc.cluster_id.as_deref(), Some("api"));
        assert_eq!(
            rc.headers_response.len(),
            0,
            "disable patch must strip the STS edit from the promoted entry"
        );
    }

    #[test]
    fn refresh_inheriting_hsts_promotes_clusterid_in_trie_on_enable() {
        // Trie-leaf coverage for path 2: the existing five tests
        // exercise the `pre`/`post` Vecs only, but the same `visit`
        // closure runs for tree leaves through
        // `tree.for_each_value_mut`. Assert that a `Route::ClusterId`
        // sitting in the trie is promoted in place on an enable
        // patch, with routing semantics preserved.
        use crate::router::pattern_trie::TrieNode;
        let mut router = Router {
            pre: Vec::new(),
            tree: TrieNode::root(),
            post: Vec::new(),
            patterns: PatternCensus::default(),
        };
        let path_rule = PathRule::Prefix("/".to_owned());
        let method_rule = MethodRule::new(None);
        assert!(router.add_tree_rule(
            b"example.com",
            &path_rule,
            &method_rule,
            &Route::ClusterId("api".into()),
        ));

        let new_hsts = HstsConfig {
            enabled: Some(true),
            max_age: Some(31_536_000),
            include_subdomains: Some(true),
            preload: None,
            force_replace_backend: None,
        };
        let count = router.refresh_inheriting_hsts(Some(&new_hsts));
        assert_eq!(
            count, 1,
            "trie-resident ClusterId must be promoted + counted"
        );

        let (_, paths) = router
            .tree
            .domain_lookup_mut(b"example.com", false)
            .expect("trie leaf still present after refresh");
        assert_eq!(paths.len(), 1);
        let Route::Frontend(rc) = &paths[0].route else {
            panic!("trie leaf should now be Route::Frontend, not Route::ClusterId");
        };
        assert_eq!(rc.cluster_id.as_deref(), Some("api"));
        assert_eq!(rc.redirect, RedirectPolicy::Forward);
        assert!(rc.inherits_listener_hsts);
        let response: Vec<_> = rc.headers_response.iter().collect();
        assert_eq!(response.len(), 1);
        assert_eq!(&*response[0].key, b"strict-transport-security");
        assert_eq!(
            &*response[0].val,
            b"max-age=31536000; includeSubDomains".as_slice()
        );
    }

    #[test]
    fn convert_regex() {
        // Compiled regexes are anchored with `\A` … `\z` so `Regex::is_match`
        // (unanchored by default) only succeeds on a full-host match, and each
        // slash-delimited regex segment is wrapped in a non-capturing group so
        // an alternation inside it cannot split those anchors between its
        // branches (sozu#1356). A literal segment is not a pattern and is not
        // grouped.
        assert_eq!(
            convert_regex_domain_rule("www.example.com")
                .unwrap()
                .as_str(),
            "\\Awww\\.example\\.com\\z"
        );
        // A `*` label reaches this function only when the hostname ALSO
        // carries a `/` segment, because `DomainRule::from_str` tests
        // `contains('/')` first — these two rows exercise the function
        // directly. `*` is a LITERAL label here, not a wildcard, and is
        // escaped as one. Unescaped it was a regex quantifier over the
        // preceding atom: `\A*` repeats a zero-width assertion, so it
        // matched empty at any offset and left the whole pattern unanchored
        // at its start.
        assert_eq!(
            convert_regex_domain_rule("*.example.com").unwrap().as_str(),
            "\\A\\*\\.example\\.com\\z"
        );
        assert_eq!(
            convert_regex_domain_rule("test.*.example.com")
                .unwrap()
                .as_str(),
            "\\Atest\\.\\*\\.example\\.com\\z"
        );
        assert_eq!(
            convert_regex_domain_rule("css./cdn[a-z0-9]+/.example.com")
                .unwrap()
                .as_str(),
            "\\Acss\\.(?:cdn[a-z0-9]+)\\.example\\.com\\z"
        );

        assert_eq!(
            convert_regex_domain_rule("css./cdn[a-z0-9]+.example.com"),
            None
        );
        assert_eq!(
            convert_regex_domain_rule("css./cdn[a-z0-9]+/a.example.com"),
            None
        );
    }

    /// Compiled regex rules must reject suffix / prefix matches. Without
    /// `\A` / `\z` anchors, `Regex::is_match` treats the pattern as
    /// "match anywhere in the haystack", letting `attacker.example.com.evil.org`
    /// reach a frontend that only intends to serve `example.com`.
    #[test]
    fn regex_domain_rule_rejects_suffix_and_prefix() {
        let rule: DomainRule = "/example\\.com/".parse().unwrap();
        assert!(rule.matches(b"example.com"));
        assert!(!rule.matches(b"attacker.example.com"));
        assert!(!rule.matches(b"example.com.evil.org"));
        assert!(!rule.matches(b"prefixexample.com"));
        assert!(!rule.matches(b"example.commercial"));
    }

    /// A multi-segment regex hostname (alternating regex and literal
    /// subdomains) must keep each segment confined: only the first `/`
    /// after the opening delimiter closes a regex segment. A missing
    /// `break` collapsed every later `/` into the same segment, swallowing
    /// the literal `.` separators between them.
    #[test]
    fn regex_domain_rule_multi_segment_segments_are_isolated() {
        let pattern = convert_regex_domain_rule("/seg1/.foo./seg2/.com")
            .expect("multi-segment regex hostname must compile");
        assert_eq!(pattern.as_str(), "\\A(?:seg1)\\.foo\\.(?:seg2)\\.com\\z");
    }

    #[test]
    fn parse_domain_rule() {
        assert_eq!("*".parse::<DomainRule>().unwrap(), DomainRule::Any);
        assert_eq!(
            "www.example.com".parse::<DomainRule>().unwrap(),
            DomainRule::Exact("www.example.com".to_string())
        );
        assert_eq!(
            "*.example.com".parse::<DomainRule>().unwrap(),
            DomainRule::Wildcard("*.example.com".to_string())
        );
        assert_eq!("test.*.example.com".parse::<DomainRule>(), Err(()));
        assert_eq!(
            "/cdn[0-9]+/.example.com".parse::<DomainRule>().unwrap(),
            DomainRule::Regex(Regex::new("\\A(?:cdn[0-9]+)\\.example\\.com\\z").unwrap())
        );
    }

    #[test]
    fn match_domain_rule() {
        assert!(DomainRule::Any.matches("www.example.com".as_bytes()));
        assert!(
            DomainRule::Exact("www.example.com".to_string()).matches("www.example.com".as_bytes())
        );
        assert!(
            DomainRule::Wildcard("*.example.com".to_string()).matches("www.example.com".as_bytes())
        );
        assert!(
            !DomainRule::Wildcard("*.example.com".to_string())
                .matches("test.www.example.com".as_bytes())
        );
        assert!(
            "/cdn[0-9]+/.example.com"
                .parse::<DomainRule>()
                .unwrap()
                .matches("cdn1.example.com".as_bytes())
        );
        assert!(
            !"/cdn[0-9]+/.example.com"
                .parse::<DomainRule>()
                .unwrap()
                .matches("www.example.com".as_bytes())
        );
        assert!(
            !"/cdn[0-9]+/.example.com"
                .parse::<DomainRule>()
                .unwrap()
                .matches("cdn10.exampleAcom".as_bytes())
        );
    }

    #[test]
    fn match_domain_rule_wildcard_short_hostname_does_not_panic() {
        let rule = DomainRule::Wildcard("*.foo.example.com".to_string());

        // Regression for issue #1223: an empty hostname must not panic and must not match.
        assert!(!rule.matches(b""));

        // Hostname strictly shorter than the suffix must not panic and must not match.
        assert!(!rule.matches(b"a.b"));
        assert!(!rule.matches(b"x"));

        // Boundary: hostname equal to the suffix (s without the leading '*') has an empty
        // leftmost label. RFC 1035 §3.1 forbids empty labels, so reject.
        assert!(!rule.matches(b".foo.example.com"));

        // Multi-label leftmost prefix (existing intent — single-label only).
        assert!(!rule.matches(b"y.x.foo.example.com"));

        // Single-label leftmost prefix — must still match (this is the happy case the
        // pre-existing match_domain_rule already covers, repeated here for symmetry).
        assert!(rule.matches(b"x.foo.example.com"));
    }

    #[test]
    fn router_lookup_wildcard_pre_rule_short_hostname_does_not_panic() {
        let mut router = Router::new();

        // Wildcard in a pre-rule routes through DomainRule::Wildcard::matches
        // (not the trie). This is the path that panicked on issue #1223.
        assert!(router.add_pre_rule(
            &"*.foo.example.com".parse::<DomainRule>().unwrap(),
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("wildcard".into()),
        ));

        let method = Method::new(&b"GET"[..]);

        // Issue #1223: short hostnames must not panic Router::lookup.
        assert!(router.lookup("", "/", &method).is_err());
        assert!(router.lookup("x", "/", &method).is_err());
        assert!(router.lookup("a.b", "/", &method).is_err());

        // Boundary: hostname equal to the suffix has an empty leftmost label.
        assert!(router.lookup(".foo.example.com", "/", &method).is_err());

        // Happy case: single-label leftmost matches via the pre-rule path.
        assert_eq!(
            router.lookup("x.foo.example.com", "/", &method),
            Ok(RouteResult::forward("wildcard".into()))
        );
    }

    #[test]
    fn match_path_rule() {
        assert!(PathRule::Prefix("".to_string()).matches("/".as_bytes()) != PathRuleResult::None);
        assert!(
            PathRule::Prefix("".to_string()).matches("/hello".as_bytes()) != PathRuleResult::None
        );
        assert!(
            PathRule::Prefix("/hello".to_string()).matches("/hello".as_bytes())
                != PathRuleResult::None
        );
        assert!(
            PathRule::Prefix("/hello".to_string()).matches("/hello/world".as_bytes())
                != PathRuleResult::None
        );
        assert!(
            PathRule::Prefix("/hello".to_string()).matches("/".as_bytes()) == PathRuleResult::None
        );
    }

    ///  [io]
    ///      \
    ///       [sozu]
    ///             \
    ///              [*]  <- this wildcard has multiple children
    ///             /   \
    ///         (base) (api)
    #[test]
    fn multiple_children_on_a_wildcard() {
        let mut router = Router::new();

        assert!(router.add_tree_rule(
            b"*.sozu.io",
            &PathRule::Prefix("".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("base".into())
        ));
        println!("{:#?}", router.tree);
        assert_eq!(
            router.lookup("www.sozu.io", "/api", &Method::Get),
            Ok(RouteResult::forward("base".into()))
        );
        assert!(router.add_tree_rule(
            b"*.sozu.io",
            &PathRule::Prefix("/api".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("api".into())
        ));
        println!("{:#?}", router.tree);
        assert_eq!(
            router.lookup("www.sozu.io", "/ap", &Method::Get),
            Ok(RouteResult::forward("base".into()))
        );
        assert_eq!(
            router.lookup("www.sozu.io", "/api", &Method::Get),
            Ok(RouteResult::forward("api".into()))
        );
    }

    ///  [io]
    ///      \
    ///       [sozu]  <- this node has multiple children including a wildcard
    ///      /      \
    ///   (api)      [*]  <- this wildcard has multiple children
    ///                 \
    ///                (base)
    #[test]
    fn multiple_children_including_one_with_wildcard() {
        let mut router = Router::new();

        assert!(router.add_tree_rule(
            b"*.sozu.io",
            &PathRule::Prefix("".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("base".into())
        ));
        println!("{:#?}", router.tree);
        assert_eq!(
            router.lookup("www.sozu.io", "/api", &Method::Get),
            Ok(RouteResult::forward("base".into()))
        );
        assert!(router.add_tree_rule(
            b"api.sozu.io",
            &PathRule::Prefix("".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("api".into())
        ));
        println!("{:#?}", router.tree);
        assert_eq!(
            router.lookup("www.sozu.io", "/api", &Method::Get),
            Ok(RouteResult::forward("base".into()))
        );
        assert_eq!(
            router.lookup("api.sozu.io", "/api", &Method::Get),
            Ok(RouteResult::forward("api".into()))
        );
    }

    /// A malformed hostname arriving from the control plane
    /// (`AddHttpFrontend` over the command socket, or a `LoadState`
    /// replay) must be REJECTED, never panic the worker. `TrieNode::insert`
    /// used to `assert_ne!` on `InsertResult::Failed`, so a frontend whose
    /// hostname ended in `/` killed every worker the master fanned the
    /// request out to -- and killed them again on each restart replay.
    #[test]
    fn add_tree_rule_rejects_malformed_hostnames_without_panicking() {
        // Every shape here reached `InsertResult::Failed` (or an empty
        // `partial_key`) inside `insert_recursive`.
        for hostname in [
            &b"example.com/"[..],
            b"www.example.com/",
            b"foo/",
            b"a/*/",
            b"/",
            b"///",
            b"abc/[0-9]+/.example.com",
            b"/[/.example.com",
            // Named as rejected in `doc/configure.md`'s regex-hostname
            // section: a leading `.` before a regex segment is an empty label.
            b"./test[0-9]/.example.com",
            b".example.com",
            b".a.b",
            b"..",
        ] {
            let mut router = Router::new();
            assert!(
                !router.add_tree_rule(
                    hostname,
                    &PathRule::Prefix("/".to_string()),
                    &MethodRule::new(Some("GET".to_string())),
                    &Route::ClusterId("cluster".into()),
                ),
                "{:?} must be rejected, not inserted",
                String::from_utf8_lossy(hostname),
            );
            // A rejected add must leave NO trace: the route table is
            // exactly as empty as it was before the attempt.
            assert!(
                router.tree.is_empty(),
                "{:?} was rejected but still mutated the route table",
                String::from_utf8_lossy(hostname),
            );
        }
    }

    /// The same rejection, one layer up: `add_http_front` must surface a
    /// `RouterError::AddRoute` so the worker answers the master with a
    /// failure instead of dying.
    #[test]
    fn add_http_front_surfaces_a_malformed_hostname_as_an_error() {
        let mut router = Router::new();
        let front = HttpFrontend {
            hostname: "example.com/".to_owned(),
            ..test_http_frontend()
        };
        assert!(matches!(
            router.add_http_front(&front),
            Err(RouterError::AddRoute(_))
        ));
        assert!(router.tree.is_empty());

        // A hostname whose last segment is followed by a bare trailing `.`
        // is rejected one layer earlier still, by the unconditional
        // `DomainRule` parse -- which used to walk out of bounds on it
        // (see `domain_rule_rejects_a_trailing_dot_after_a_regex_segment`).
        for hostname in ["/a/.", "a/b/.", "x./y/."] {
            let mut router = Router::new();
            let front = HttpFrontend {
                hostname: (*hostname).to_owned(),
                ..test_http_frontend()
            };
            assert!(
                matches!(
                    router.add_http_front(&front),
                    Err(RouterError::InvalidDomain { .. })
                ),
                "{hostname:?} must be rejected as an invalid domain, not panic",
            );
            assert!(router.tree.is_empty());
        }
    }

    /// `convert_regex_domain_rule` used to walk one byte past the end of a
    /// hostname whose last segment is followed by a bare trailing `.`
    /// (`/a/.`, `a/b/.`, `x./y/.`): the `.` arm of the loop tail advances
    /// `index` to `s.len()` and the next iteration indexed `s[index]` out
    /// of bounds -- a release panic (slice bounds checks never compile
    /// out) reachable from the control plane through the unconditional
    /// `DomainRule` parse in `add_http_front`, sidestepping every trie
    /// guard.
    #[test]
    fn domain_rule_rejects_a_trailing_dot_after_a_regex_segment() {
        for hostname in ["/a/.", "a/b/.", "/[/.", "x./y/."] {
            assert!(
                hostname.parse::<DomainRule>().is_err(),
                "{hostname:?} must be rejected, not panic",
            );
        }
        // The guard must not disturb the legitimate `.`-anchored
        // regex-segment grammar.
        assert!("abc./[0-9]+/.example.com".parse::<DomainRule>().is_ok());
    }

    /// The trie recurses once per label and the regex-segment grammar
    /// compiles control-plane-supplied patterns, so both add and remove
    /// bound the hostname to [`MAX_HOSTNAME_LENGTH`] before parsing
    /// anything: a ~100k-label hostname otherwise aborts the worker with
    /// an uncatchable stack overflow, and regex compilation time grows
    /// with the pattern (a 2 MiB hostname stalls the single-threaded
    /// worker for hundreds of milliseconds before rejection).
    #[test]
    fn add_http_front_rejects_an_oversized_hostname() {
        // At the bound: accepted.
        let mut router = Router::new();
        let front = HttpFrontend {
            hostname: "a".repeat(MAX_HOSTNAME_LENGTH),
            ..test_http_frontend()
        };
        assert!(router.add_http_front(&front).is_ok());

        // One byte over: rejected on add AND on remove, before any parse.
        let mut router = Router::new();
        let front = HttpFrontend {
            hostname: "a".repeat(MAX_HOSTNAME_LENGTH + 1),
            ..test_http_frontend()
        };
        assert!(matches!(
            router.add_http_front(&front),
            Err(RouterError::InvalidDomain { .. })
        ));
        assert!(matches!(
            router.remove_http_front(&front),
            Err(RouterError::InvalidDomain { .. })
        ));
        assert!(router.tree.is_empty());

        // A label-count bomb is caught by the same byte bound.
        let front = HttpFrontend {
            hostname: "a.".repeat(MAX_HOSTNAME_LENGTH),
            ..test_http_frontend()
        };
        assert!(matches!(
            router.add_http_front(&front),
            Err(RouterError::InvalidDomain { .. })
        ));
    }

    /// The policy and `answer_status` must agree before anything is stored
    /// (sozu-proxy/sozu#1962): the main process runs this same probe, so a
    /// mismatch is refused by the main process and by every worker alike.
    #[test]
    fn add_http_front_refuses_an_inconsistent_answer_policy() {
        let answer = Some(RedirectPolicy::Answer as i32);
        for (redirect, answer_status) in [
            (answer, None),
            (answer, Some(200)),
            (answer, Some(401)),
            (answer, Some(502)),
            (None, Some(500)),
            (Some(RedirectPolicy::Forward as i32), Some(500)),
            (Some(RedirectPolicy::SilentClose as i32), Some(404)),
        ] {
            let mut router = Router::new();
            let front = HttpFrontend {
                redirect,
                answer_status,
                ..test_http_frontend()
            };
            assert!(
                matches!(
                    router.add_http_front(&front),
                    Err(RouterError::InvalidAnswerPolicy(_))
                ),
                "redirect {redirect:?} with answer_status {answer_status:?} must be refused"
            );
            assert!(
                router.tree.is_empty() && router.pre.is_empty() && router.post.is_empty(),
                "a refused answer policy must store nothing"
            );
        }
        for status in sozu_command::config::FRONTEND_ANSWER_STATUSES {
            let mut router = Router::new();
            let front = HttpFrontend {
                redirect: answer,
                answer_status: Some(u32::from(status)),
                ..test_http_frontend()
            };
            assert!(
                router.add_http_front(&front).is_ok(),
                "an answer frontend with status {status} must register"
            );
        }
    }

    /// An answer frontend's lookup carries its status and no rewrite output,
    /// with or without a cluster, and keeps only the HSTS response edit
    /// (sozu-proxy/sozu#1962).
    #[test]
    fn an_answer_frontend_lookup_carries_its_status_and_no_rewrite() {
        let method = Method::new(&b"GET"[..]);
        for cluster_id in [Some("cluster".into()), None] {
            let mut router = Router::new();
            let front = HttpFrontend {
                cluster_id,
                redirect: Some(RedirectPolicy::Answer as i32),
                answer_status: Some(500),
                rewrite_path: Some("/elsewhere$PATH[1]".to_owned()),
                headers: vec![sozu_command::proto::command::Header {
                    position: HeaderPosition::Both as i32,
                    key: "x-frontend".to_owned(),
                    val: "1".to_owned(),
                }],
                hsts: Some(HstsConfig {
                    enabled: Some(true),
                    max_age: Some(60),
                    ..Default::default()
                }),
                ..test_http_frontend()
            };
            router
                .add_http_front(&front)
                .expect("an answer frontend must register");
            let route = router
                .lookup("example.com", "/some/path", &method)
                .expect("the answer frontend must match");
            assert_eq!(route.redirect, RedirectPolicy::Answer);
            assert_eq!(route.answer_status, Some(500));
            assert_eq!(route.rewritten_path, None, "an answer reads no rewrite");
            assert!(route.headers_request.is_empty(), "no request edit survives");
            assert_eq!(
                route
                    .headers_response
                    .iter()
                    .map(|edit| edit.key.as_ref())
                    .collect::<Vec<_>>(),
                [&b"strict-transport-security"[..]],
                "only the HSTS response edit survives"
            );
        }
        // Negative space: a forwarding frontend carries no status.
        let mut router = Router::new();
        router
            .add_http_front(&HttpFrontend {
                tags: Some(Default::default()),
                ..test_http_frontend()
            })
            .expect("a forwarding frontend must register");
        let route = router
            .lookup("example.com", "/", &method)
            .expect("the forwarding frontend must match");
        assert_eq!(route.answer_status, None);
    }

    /// A lookup answers with the clusters that share the requests of a
    /// frontend and chooses none, under every reading of the path. It is not
    /// a frontend without a cluster, which refuses its requests, and neither
    /// an HSTS default that comes to the listener nor a replacement of its
    /// weights makes it one (sozu-proxy/sozu#2009).
    ///
    /// TO SEE THIS RED: in `Frontend::new`, deny a clusterless forward
    /// whatever its weighted clusters. Or in `Router::build_http_front`, take
    /// them out of `has_policy`. Or give `weighted_clusters: None` in
    /// `RouteResult::from_frontend`.
    #[test]
    fn a_lookup_gives_the_weighted_clusters_and_chooses_none() {
        use sozu_command::proto::command::WeightedCluster;

        let get = Method::new(&b"GET"[..]);
        for position in [RulePosition::Pre, RulePosition::Tree, RulePosition::Post] {
            let front = |blue, green| HttpFrontend {
                cluster_id: None,
                position,
                weighted_clusters: vec![
                    WeightedCluster::new("blue", blue),
                    WeightedCluster::new("green", green),
                ],
                ..test_http_frontend()
            };
            let shares = |router: &Router| {
                let route = router
                    .lookup("example.com", "/a%2Fb", &get)
                    .expect("the frontend matches");
                assert_eq!(route.cluster_id, None);
                assert_eq!(route.redirect, RedirectPolicy::Forward);
                let clusters = route.weighted_clusters.expect("two clusters share it");
                (0..4)
                    .filter(|number| clusters.draw(|_| *number).as_ref() == "green")
                    .count()
            };
            let mut router = Router::new();
            router
                .add_http_front(&front(3, 1))
                .expect("the frontend registers");
            assert_eq!(shares(&router), 1);

            let replacement = router
                .prepare_replacement(&front(1, 3), HstsOrigin::InheritedFromListenerDefault)
                .expect("the frontend exists");
            router.commit_replacement(replacement);
            assert_eq!(shares(&router), 3);

            let hsts = HstsConfig {
                enabled: Some(true),
                max_age: Some(60),
                ..Default::default()
            };
            assert_eq!(router.refresh_inheriting_hsts(Some(&hsts)), 1);
            assert_eq!(shares(&router), 3);

            let refused = HttpFrontend {
                hostname: "other.example.com".to_owned(),
                ..front(0, 0)
            };
            assert!(matches!(
                router.add_http_front(&refused),
                Err(RouterError::InvalidWeightedClusters(_))
            ));
            assert!(!router.has_hostname("other.example.com"));
        }
    }

    /// Two answer frontends that differ by their status alone are different
    /// routes: equality, ordering and hash all read the status.
    #[test]
    fn frontends_that_differ_by_answer_status_alone_differ() {
        use std::hash::{BuildHasher, RandomState};

        let build = |status: u32| {
            Frontend::new(
                &DomainRule::Exact("example.com".to_owned()),
                &PathRule::Prefix("/".to_owned()),
                &HttpFrontend {
                    redirect: Some(RedirectPolicy::Answer as i32),
                    answer_status: Some(status),
                    ..test_http_frontend()
                },
                RedirectPolicy::Answer,
                RedirectScheme::UseSame,
                None,
                None,
                None,
                None,
                &[],
                false,
                HstsOrigin::Explicit,
            )
            .expect("an answer frontend must build")
        };
        let (a, b) = (build(500), build(503));
        assert_eq!(a.answer_status, Some(500));
        assert_ne!(a, b);
        assert_ne!(a.cmp(&b), std::cmp::Ordering::Equal);
        let hasher = RandomState::new();
        assert_ne!(hasher.hash_one(&a), hasher.hash_one(&b));
        assert_eq!(a, build(500), "the same status builds an equal frontend");
    }

    #[test]
    fn router_insert_remove_through_regex() {
        let mut router = Router::new();

        assert!(router.add_tree_rule(
            b"www./.*/.io",
            &PathRule::Prefix("".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("base".into())
        ));
        println!("{:#?}", router.tree);
        assert!(router.add_tree_rule(
            b"www.doc./.*/.io",
            &PathRule::Prefix("".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("doc".into())
        ));
        println!("{:#?}", router.tree);
        assert_eq!(
            router.lookup("www.sozu.io", "/", &Method::Get),
            Ok(RouteResult::forward("base".into()))
        );
        assert_eq!(
            router.lookup("www.doc.sozu.io", "/", &Method::Get),
            Ok(RouteResult::forward("doc".into()))
        );
        assert!(router.remove_tree_rule(
            b"www./.*/.io",
            &PathRule::Prefix("".to_string()),
            &MethodRule::new(Some("GET".to_string()))
        ));
        println!("{:#?}", router.tree);
        assert!(router.lookup("www.sozu.io", "/", &Method::Get).is_err());
        assert_eq!(
            router.lookup("www.doc.sozu.io", "/", &Method::Get),
            Ok(RouteResult::forward("doc".into()))
        );
    }

    #[test]
    fn match_router() {
        let mut router = Router::new();

        assert!(router.add_pre_rule(
            &"*".parse::<DomainRule>().unwrap(),
            &PathRule::Prefix("/.well-known/acme-challenge".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("acme".into())
        ));
        assert!(router.add_tree_rule(
            "www.example.com".as_bytes(),
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("example".into())
        ));
        assert!(router.add_tree_rule(
            "*.test.example.com".as_bytes(),
            &PathRule::Regex(Regex::new("/hello[A-Z]+/").unwrap()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("examplewildcard".into())
        ));
        assert!(router.add_tree_rule(
            "/test[0-9]/.example.com".as_bytes(),
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("exampleregex".into())
        ));

        assert_eq!(
            router.lookup("www.example.com", "/helloA", &Method::new(&b"GET"[..])),
            Ok(RouteResult::forward("example".into()))
        );
        assert_eq!(
            router.lookup(
                "www.example.com",
                "/.well-known/acme-challenge",
                &Method::new(&b"GET"[..])
            ),
            Ok(RouteResult::forward("acme".into()))
        );
        assert!(
            router
                .lookup("www.test.example.com", "/", &Method::new(&b"GET"[..]))
                .is_err()
        );
        assert_eq!(
            router.lookup(
                "www.test.example.com",
                "/helloAB/",
                &Method::new(&b"GET"[..])
            ),
            Ok(RouteResult::forward("examplewildcard".into()))
        );
        assert_eq!(
            router.lookup("test1.example.com", "/helloAB/", &Method::new(&b"GET"[..])),
            Ok(RouteResult::forward("exampleregex".into()))
        );
    }

    #[test]
    fn has_hostname_checks_tree_pre_and_post() {
        let mut router = Router::new();

        // Empty router has no hostnames
        assert!(!router.has_hostname("www.example.com"));

        // Add a tree rule
        assert!(router.add_tree_rule(
            b"www.example.com",
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("cluster1".into())
        ));
        assert!(router.has_hostname("www.example.com"));
        assert!(!router.has_hostname("api.example.com"));

        // Remove the tree rule — hostname should disappear
        assert!(router.remove_tree_rule(
            b"www.example.com",
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(Some("GET".to_string()))
        ));
        assert!(!router.has_hostname("www.example.com"));

        // Add a pre rule with an exact domain
        assert!(router.add_pre_rule(
            &DomainRule::Exact("api.example.com".to_string()),
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(None),
            &Route::ClusterId("cluster2".into())
        ));
        assert!(router.has_hostname("api.example.com"));
        assert!(!router.has_hostname("www.example.com"));

        // Add a post rule
        assert!(router.add_post_rule(
            &DomainRule::Exact("cdn.example.com".to_string()),
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(None),
            &Route::ClusterId("cluster3".into())
        ));
        assert!(router.has_hostname("cdn.example.com"));

        // Remove pre rule, post rule should still be detected
        assert!(router.remove_pre_rule(
            &DomainRule::Exact("api.example.com".to_string()),
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(None),
        ));
        assert!(!router.has_hostname("api.example.com"));
        assert!(router.has_hostname("cdn.example.com"));
    }

    #[test]
    fn has_hostname_false_after_last_route_removed() {
        let mut router = Router::new();

        // Add two routes for the same hostname with different paths
        assert!(router.add_tree_rule(
            b"www.example.com",
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("cluster1".into())
        ));
        assert!(router.add_tree_rule(
            b"www.example.com",
            &PathRule::Prefix("/api".to_string()),
            &MethodRule::new(Some("GET".to_string())),
            &Route::ClusterId("cluster2".into())
        ));
        assert!(router.has_hostname("www.example.com"));

        // Remove first route — hostname should still exist
        assert!(router.remove_tree_rule(
            b"www.example.com",
            &PathRule::Prefix("/".to_string()),
            &MethodRule::new(Some("GET".to_string()))
        ));
        assert!(router.has_hostname("www.example.com"));

        // Remove second route — hostname should be gone
        assert!(router.remove_tree_rule(
            b"www.example.com",
            &PathRule::Prefix("/api".to_string()),
            &MethodRule::new(Some("GET".to_string()))
        ));
        assert!(!router.has_hostname("www.example.com"));
    }
    /// The operator-visible half of the trie's leftmost-regex insert gap.
    /// A frontend whose leftmost host segment is a regex
    /// (`/test[0-9]/.example.com`) could not be added once a DEEPER
    /// frontend sharing that segment (`foo./test[0-9]/.example.com`) had
    /// already opened it: `TrieNode::insert_recursive` answered `Existing`
    /// for a host it stored nowhere.
    ///
    /// The two profiles failed differently, which is why this test asserts
    /// the STORE rather than the return code alone. In debug the
    /// post-insert reachability `debug_assert!` below `domain_insert`
    /// killed the worker outright — "a freshly inserted tree domain must
    /// resolve to its inserted rule" — on a control-plane `AddHttpFrontend`
    /// (and again on every `LoadState` replay). In release that assert is
    /// compiled out, so `add_tree_rule` returned `true`, the CLI reported
    /// OK and `sozu frontend list` listed the route, while the trie never
    /// served it.
    ///
    /// To SEE THIS RED: in the `pos == 0` arm of the dedup loop in
    /// `TrieNode::insert_recursive` (`router/pattern_trie.rs`), replace
    /// `return t.1.insert_own_value(key, value);` with
    /// `return InsertResult::Existing;`. In release the `lookup` assertion
    /// below fails with `Err(route_not_found …)`; in debug the
    /// `debug_assert!` in `add_tree_rule` panics first at
    /// "a freshly inserted tree domain must resolve to its inserted rule"
    /// — comment that `debug_assert!` out and debug lands on the same
    /// `lookup` assertion release does.
    #[test]
    fn a_leftmost_regex_frontend_is_addable_after_a_deeper_sibling() {
        let path = PathRule::Prefix("/".to_string());
        let method = MethodRule::new(Some("GET".to_string()));

        // Order A: deeper frontend first — the order that used to lose the
        // leftmost host.
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"foo./test[0-9]/.example.com",
            &path,
            &method,
            &Route::ClusterId("deeper".into()),
        ));
        assert!(
            router.add_tree_rule(
                b"/test[0-9]/.example.com",
                &path,
                &method,
                &Route::ClusterId("leftmost".into()),
            ),
            "a leftmost-regex frontend must be accepted after a deeper sibling",
        );
        assert_eq!(
            router.lookup("test4.example.com", "/", &Method::Get),
            Ok(RouteResult::forward("leftmost".into())),
            "the leftmost-regex frontend must actually route, not just report OK",
        );
        assert_eq!(
            router.lookup("foo.test4.example.com", "/", &Method::Get),
            Ok(RouteResult::forward("deeper".into())),
            "the deeper frontend must still route",
        );

        // Order B: leftmost frontend first — the order that already worked.
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"/test[0-9]/.example.com",
            &path,
            &method,
            &Route::ClusterId("leftmost".into()),
        ));
        assert!(router.add_tree_rule(
            b"foo./test[0-9]/.example.com",
            &path,
            &method,
            &Route::ClusterId("deeper".into()),
        ));
        assert_eq!(
            router.lookup("test4.example.com", "/", &Method::Get),
            Ok(RouteResult::forward("leftmost".into())),
        );
        assert_eq!(
            router.lookup("foo.test4.example.com", "/", &Method::Get),
            Ok(RouteResult::forward("deeper".into())),
        );

        // And removal through the public surface still takes exactly one.
        assert!(router.remove_tree_rule(b"/test[0-9]/.example.com", &path, &method));
        assert!(
            router
                .lookup("test4.example.com", "/", &Method::Get)
                .is_err()
        );
        assert_eq!(
            router.lookup("foo.test4.example.com", "/", &Method::Get),
            Ok(RouteResult::forward("deeper".into())),
        );
    }

    /// `add_tree_rule` returning `true` is a claim that the route table now
    /// serves the rule. The trie's leftmost-regex gap broke exactly that
    /// contract in RELEASE builds, where the post-insert reachability
    /// `debug_assert!` is compiled out: the control plane reported success
    /// and the data plane never routed the host.
    ///
    /// This pins the contract itself, so it fails in a release build too —
    /// no `debug_assert` is involved in the assertion. Every shape here is
    /// one the trie stores through a different arm (literal, wildcard,
    /// leftmost regex, deeper regex, regex opened by a deeper sibling), and
    /// each is checked BOTH ways round: a reported success must route, and
    /// a reported failure must leave nothing behind.
    ///
    /// To SEE THIS RED: in the `pos == 0` arm of the dedup loop in
    /// `TrieNode::insert_recursive`, replace
    /// `return t.1.insert_own_value(key, value);` with
    /// `return InsertResult::Existing;`. The `/test[0-9]/.example.com` row
    /// added after `foo./test[0-9]/.example.com` then reports `true` while
    /// `lookup` answers `Err(route_not_found …)`, failing the
    /// "reported success but does not route" assertion in release. In debug
    /// the `debug_assert!` in `add_tree_rule` fires first with
    /// "a freshly inserted tree domain must resolve to its inserted rule".
    #[test]
    fn add_tree_rule_never_reports_success_for_a_rule_it_did_not_store() {
        let path = PathRule::Prefix("/".to_string());
        let method = MethodRule::new(Some("GET".to_string()));

        // (hostname to add, hostname that must then route)
        let sequence: &[(&[u8], &str)] = &[
            (b"www.example.com", "www.example.com"),
            (b"*.wild.example.com", "any.wild.example.com"),
            (b"foo./test[0-9]/.example.com", "foo.test4.example.com"),
            // Opened above by its deeper sibling: the regression.
            (b"/test[0-9]/.example.com", "test4.example.com"),
            (b"bar./test[0-9]/.example.com", "bar.test7.example.com"),
        ];

        let mut router = Router::new();
        for (index, (hostname, routable)) in sequence.iter().enumerate() {
            let cluster = ClusterId::from(format!("cluster{index}"));
            let added =
                router.add_tree_rule(hostname, &path, &method, &Route::ClusterId(cluster.clone()));
            let resolved = router.lookup(routable, "/", &Method::Get);
            assert!(
                added,
                "{:?} must be accepted",
                String::from_utf8_lossy(hostname),
            );
            assert_eq!(
                resolved,
                Ok(RouteResult::forward(cluster)),
                "add_tree_rule reported success for {:?} but it does not route",
                String::from_utf8_lossy(hostname),
            );
        }

        // The converse half of the contract: a REJECTED add must not be
        // reported as stored either, and must leave no route behind.
        for hostname in [
            &b"example.com/"[..],
            b".example.com",
            b"abc/[0-9]+/.example.com",
        ] {
            let mut router = Router::new();
            assert!(
                !router.add_tree_rule(
                    hostname,
                    &path,
                    &method,
                    &Route::ClusterId("rejected".into()),
                ),
                "{:?} must be rejected",
                String::from_utf8_lossy(hostname),
            );
            assert!(
                router.tree.is_empty(),
                "{:?} was rejected but still mutated the route table",
                String::from_utf8_lossy(hostname),
            );
        }
    }

    // ---- Rule-ordering contract (`doc/configure.md`, "When declaration order
    // decides"). The path rules of one hostname are a flat `Vec` at the trie
    // leaf, scanned once in declaration order: `Regex`/`Equals` RETURN on the
    // first match, while `Prefix` accumulates the longest. Nothing pinned any
    // of that, and the documented rule has been wrong three times, so each
    // ordering below is its own case.

    /// Declare one tree rule for `www.example.com`. `method` is a PARAMETER,
    /// never a constant: whether a rule carries one decides if it ends the
    /// lookup scan early, so holding it fixed hides half the orderings below.
    fn add_path_rule(
        router: &mut Router,
        path: PathRule,
        method: Option<&str>,
        cluster: &str,
    ) -> bool {
        router.add_tree_rule(
            b"www.example.com",
            &path,
            &MethodRule::new(method.map(str::to_owned)),
            &Route::ClusterId(cluster.into()),
        )
    }

    /// The cluster a `GET` for `path` on `www.example.com` resolves to.
    fn routed_cluster(router: &Router, path: &str) -> Option<String> {
        router
            .lookup("www.example.com", path, &Method::Get)
            .ok()
            .and_then(|result| result.cluster_id)
            .map(|cluster_id| cluster_id.to_string())
    }

    /// Declare `first` then `second` — each with its own `method` — and resolve
    /// `path`. Declaration order is the variable under test, so callers assert
    /// both orders.
    fn winner_of(
        first: (PathRule, Option<&str>, &str),
        second: (PathRule, Option<&str>, &str),
        path: &str,
    ) -> Option<String> {
        let mut router = Router::new();
        assert!(add_path_rule(&mut router, first.0, first.1, first.2));
        assert!(add_path_rule(&mut router, second.0, second.1, second.2));
        routed_cluster(&router, path)
    }

    /// `Some("GET")` — a rule whose method matches the request, so it ends the
    /// scan. Spelled out at every call site so the axis stays visible.
    const GET: Option<&str> = Some("GET");
    /// `None` — a rule with no method. It matches every request but does NOT
    /// end the scan.
    const NO_METHOD: Option<&str> = None;
    /// `Some("POST")` against a `GET` request — a method that is PRESENT and
    /// does NOT match, i.e. `MethodRuleResult::None`. The third value of the
    /// method axis: such a rule is skipped entirely, whatever its `path_type`.
    /// Covering only `GET` and `NO_METHOD` left every claim about this value
    /// untested, which is how two false sentences reached the documentation.
    const WRONG_METHOD: Option<&str> = Some("POST");

    /// Among `PREFIX` path rules the LONGEST match wins, and that is the one
    /// genuinely order-independent case in the router.
    ///
    /// To SEE THIS RED: in `Router::lookup`'s path-rule loop, replace the
    /// `PathRuleResult::Prefix(size) => { if size >= prefix_length {` guard
    /// with `if matched.is_none() {` so the FIRST matching prefix wins instead
    /// of the longest. The `SHORT`-first case below then resolves to `SHORT`.
    #[test]
    fn the_longest_prefix_wins_whichever_prefix_is_declared_first() {
        let short = || PathRule::Prefix("/a".to_owned());
        let long = || PathRule::Prefix("/ab".to_owned());

        assert_eq!(
            winner_of((short(), GET, "SHORT"), (long(), GET, "LONG"), "/abc").as_deref(),
            Some("LONG"),
            "the longer prefix must win even when the shorter one was declared first",
        );
        assert_eq!(
            winner_of((long(), GET, "LONG"), (short(), GET, "SHORT"), "/abc").as_deref(),
            Some("LONG"),
            "the longer prefix must win when it was declared first too",
        );
    }

    /// Two `PREFIX` rules can only tie on length by carrying the SAME prefix
    /// string and differing on `method` — `add_tree_rule` dedups on
    /// `(path, method)`, so that pair coexists. The scan keeps the LAST such
    /// rule, because the guard is `size >= prefix_length`, not `>`.
    ///
    /// This is the subtlest ordering in the router and the easiest to "fix"
    /// by accident: tightening `>=` to `>` looks like a harmless no-op that
    /// stops a rule overwriting an equally-good one, and silently flips which
    /// cluster serves the request.
    ///
    /// To SEE THIS RED: change `if size >= prefix_length {` to
    /// `if size > prefix_length {` in `Router::lookup`'s path-rule loop. Both
    /// assertions below then resolve to the FIRST declared rule.
    #[test]
    fn equal_length_prefixes_differing_only_by_method_resolve_to_the_last_declared() {
        let declare = |first_is_get: bool| {
            let mut router = Router::new();
            let get = (
                MethodRule::new(Some("GET".to_owned())),
                Route::ClusterId("GET-RULE".into()),
            );
            let all = (MethodRule::new(None), Route::ClusterId("ALL-RULE".into()));
            let (a, b) = if first_is_get { (get, all) } else { (all, get) };
            for (method, route) in [a, b] {
                assert!(router.add_tree_rule(
                    b"www.example.com",
                    &PathRule::Prefix("/ab".to_owned()),
                    &method,
                    &route,
                ));
            }
            routed_cluster(&router, "/abc")
        };

        assert_eq!(
            declare(true).as_deref(),
            Some("ALL-RULE"),
            "the LAST equal-length prefix declared must win (`>=`, not `>`)",
        );
        assert_eq!(
            declare(false).as_deref(),
            Some("GET-RULE"),
            "the LAST equal-length prefix declared must win in the other order too",
        );
    }

    /// Two overlapping `REGEX` path rules are decided by declaration order:
    /// the scan returns on the first match, and nothing weighs one pattern as
    /// more specific than another. A wider pattern declared first therefore
    /// shadows a narrower one declared later.
    ///
    /// To SEE THIS RED: in `Router::lookup`'s path-rule loop, replace the
    /// `MethodRuleResult::Equals => { return Ok(RouteResult::new_with_trie(..)) }`
    /// arm under `PathRuleResult::Regex | PathRuleResult::Equals` with the
    /// non-returning body its `MethodRuleResult::All` sibling uses
    /// (`prefix_length = path_b.len(); matched = Some((rule, route));`). Losing
    /// the early return makes the LAST match win, so both assertions flip.
    #[test]
    fn with_a_matching_method_the_first_declared_regex_path_rule_wins() {
        let wide = || PathRule::Regex(Regex::new("/a.*").expect("test regex must compile"));
        let narrow = || PathRule::Regex(Regex::new("/ab.*").expect("test regex must compile"));

        assert_eq!(
            winner_of((wide(), GET, "WIDE"), (narrow(), GET, "NARROW"), "/abc").as_deref(),
            Some("WIDE"),
            "the first-declared regex must win even though the later one is narrower",
        );
        assert_eq!(
            winner_of((narrow(), GET, "NARROW"), (wide(), GET, "WIDE"), "/abc").as_deref(),
            Some("NARROW"),
            "reversing the declaration order reverses the winner",
        );
    }

    /// `EQUALS` holds no priority over `REGEX`: they share one match arm and
    /// the scan returns on whichever comes first. An exact-match rule does NOT
    /// outrank a pattern that was declared before it.
    ///
    /// To SEE THIS RED: the same mutation as
    /// `with_a_matching_method_the_first_declared_regex_path_rule_wins`
    /// — drop the early `return` from the `MethodRuleResult::Equals` arm under
    /// `PathRuleResult::Regex | PathRuleResult::Equals`. Both assertions flip
    /// to the last declared rule.
    #[test]
    fn with_a_matching_method_neither_equals_nor_regex_outranks_the_other() {
        let equals = || PathRule::Equals("/abc".to_owned());
        let regex = || PathRule::Regex(Regex::new("/a.*").expect("test regex must compile"));

        assert_eq!(
            winner_of((equals(), GET, "EQUALS"), (regex(), GET, "REGEX"), "/abc").as_deref(),
            Some("EQUALS"),
            "EQUALS declared first must win",
        );
        assert_eq!(
            winner_of((regex(), GET, "REGEX"), (equals(), GET, "EQUALS"), "/abc").as_deref(),
            Some("REGEX"),
            "REGEX declared first must win — EQUALS has no inherent priority",
        );
    }

    /// A matching `EQUALS` or `REGEX` beats a `PREFIX` rule in either order,
    /// even when the prefix is the longer, more specific pattern: the early
    /// return short-circuits the scan before any prefix accumulation is read.
    /// This is the one cross-type precedence the router really does have.
    ///
    /// To SEE THIS RED: the same mutation again — drop the early `return` from
    /// the `MethodRuleResult::Equals` arm under
    /// `PathRuleResult::Regex | PathRuleResult::Equals`. That arm's
    /// replacement sets `prefix_length = path_b.len()`, so the equally-long
    /// `PREFIX` rule then satisfies `size >= prefix_length` and overwrites it;
    /// the `PREFIX`-declared-second cases below resolve to `PREFIX`.
    #[test]
    fn with_a_matching_method_equals_or_regex_beats_a_longer_prefix_either_order() {
        let prefix = || PathRule::Prefix("/abc".to_owned());
        let regex = || PathRule::Regex(Regex::new("/a.*").expect("test regex must compile"));
        let equals = || PathRule::Equals("/abc".to_owned());

        assert_eq!(
            winner_of((prefix(), GET, "PREFIX"), (regex(), GET, "REGEX"), "/abc").as_deref(),
            Some("REGEX"),
            "a regex must beat a longer prefix declared before it",
        );
        assert_eq!(
            winner_of((regex(), GET, "REGEX"), (prefix(), GET, "PREFIX"), "/abc").as_deref(),
            Some("REGEX"),
            "a regex must beat a longer prefix declared after it",
        );
        assert_eq!(
            winner_of((prefix(), GET, "PREFIX"), (equals(), GET, "EQUALS"), "/abc").as_deref(),
            Some("EQUALS"),
            "an exact match must beat an equally long prefix declared before it",
        );
        assert_eq!(
            winner_of((equals(), GET, "EQUALS"), (prefix(), GET, "PREFIX"), "/abc").as_deref(),
            Some("EQUALS"),
            "an exact match must beat an equally long prefix declared after it",
        );
    }

    /// Without a `method`, an `EQUALS` or `REGEX` rule does NOT end the scan:
    /// its match is only recorded, and a later match overwrites it. So the
    /// ordering is the exact REVERSE of the matching-method case — the LAST
    /// declared wins.
    ///
    /// This is the dimension the first six ordering tests all missed, because
    /// their helper hard-coded `Some("GET")`. `HttpFrontend.method` is an
    /// `Option<String>` and both production call sites build the rule with
    /// `MethodRule::new(front.method.clone())`, so a frontend declared without
    /// a method lands here — it is the default shape, not an exotic one.
    ///
    /// To SEE THIS RED: in `Router::lookup`'s path-rule loop, give the
    /// `MethodRuleResult::All` arm under `PathRuleResult::Regex |
    /// PathRuleResult::Equals` the early `return` its `MethodRuleResult::Equals`
    /// sibling has. Method-less rules then short-circuit too and both
    /// assertions flip to the FIRST declared.
    #[test]
    fn without_a_method_the_last_declared_regex_or_equals_wins_not_the_first() {
        let wide = || PathRule::Regex(Regex::new("/a.*").expect("test regex must compile"));
        let narrow = || PathRule::Regex(Regex::new("/ab.*").expect("test regex must compile"));
        let equals = || PathRule::Equals("/abc".to_owned());

        assert_eq!(
            winner_of(
                (wide(), NO_METHOD, "WIDE"),
                (narrow(), NO_METHOD, "NARROW"),
                "/abc"
            )
            .as_deref(),
            Some("NARROW"),
            "without a method the LAST declared regex must win",
        );
        assert_eq!(
            winner_of(
                (narrow(), NO_METHOD, "NARROW"),
                (wide(), NO_METHOD, "WIDE"),
                "/abc"
            )
            .as_deref(),
            Some("WIDE"),
            "reversing the order reverses the winner — still the last declared",
        );
        assert_eq!(
            winner_of(
                (equals(), NO_METHOD, "EQUALS"),
                (wide(), NO_METHOD, "REGEX"),
                "/abc"
            )
            .as_deref(),
            Some("REGEX"),
            "without a method an EQUALS declared first loses to a later REGEX",
        );
        assert_eq!(
            winner_of(
                (wide(), NO_METHOD, "REGEX"),
                (equals(), NO_METHOD, "EQUALS"),
                "/abc"
            )
            .as_deref(),
            Some("EQUALS"),
            "and the reverse order reverses that too",
        );
    }

    /// Without a `method`, a matching `EQUALS`/`REGEX` does not reliably outrank
    /// a `PREFIX` either — the documented cross-type precedence INVERTS. Because
    /// the non-returning arm records `prefix_length = path_b.len()`, a `PREFIX`
    /// declared afterwards overwrites it exactly when its prefix covers the
    /// WHOLE request path; a shorter prefix cannot clear that bar and leaves the
    /// regex standing.
    ///
    /// "Whole request path" means the request-target as it arrives, QUERY
    /// STRING INCLUDED — kawa's `parse_origin_form` hands the router
    /// `/index.html?k=v#h` verbatim. So the identical configuration routes the
    /// opposite way once the client appends `?x=1`: `/abc` no longer spans
    /// `/abc?x=1`, the prefix stops clearing the bar, and the regex wins. The
    /// last case below pins that, because the worked example in
    /// `doc/configure.md` would otherwise teach `/abc` as "the whole path".
    ///
    /// To SEE THIS RED: in `Router::lookup`'s path-rule loop, change the
    /// `MethodRuleResult::All` arm under `PathRuleResult::Regex |
    /// PathRuleResult::Equals` from `prefix_length = path_b.len();` to
    /// `prefix_length = 0;`. The first two assertions still pass; the third
    /// fails first, with `left: Some("SHORT-PREFIX"), right: Some("REGEX")`,
    /// because the shorter `/a` prefix now clears the bar. That one mutation
    /// also breaks the query-string case below it — delete the third assertion
    /// and the fourth fails with `left: Some("PREFIX"), right: Some("REGEX")`,
    /// the prefix having overwritten the regex it should no longer span.
    #[test]
    fn without_a_method_only_a_whole_path_prefix_declared_later_beats_a_regex() {
        let regex = || PathRule::Regex(Regex::new("/a.*").expect("test regex must compile"));
        let whole_path = || PathRule::Prefix("/abc".to_owned());
        let shorter = || PathRule::Prefix("/a".to_owned());

        assert_eq!(
            winner_of(
                (regex(), NO_METHOD, "REGEX"),
                (whole_path(), NO_METHOD, "PREFIX"),
                "/abc"
            )
            .as_deref(),
            Some("PREFIX"),
            "a whole-path prefix declared after a method-less regex must overwrite it",
        );
        assert_eq!(
            winner_of(
                (whole_path(), NO_METHOD, "PREFIX"),
                (regex(), NO_METHOD, "REGEX"),
                "/abc"
            )
            .as_deref(),
            Some("REGEX"),
            "declared before it, the same prefix loses — the last writer wins",
        );
        assert_eq!(
            winner_of(
                (regex(), NO_METHOD, "REGEX"),
                (shorter(), NO_METHOD, "SHORT-PREFIX"),
                "/abc"
            )
            .as_deref(),
            Some("REGEX"),
            "a prefix shorter than the request path must NOT displace the regex",
        );

        // Same rules, same declaration order — only the request gains a query
        // string, and the winner inverts. The request path the router matches
        // is `/abc?x=1`, which `/abc` no longer covers.
        assert_eq!(
            winner_of(
                (regex(), NO_METHOD, "REGEX"),
                (whole_path(), NO_METHOD, "PREFIX"),
                "/abc?x=1"
            )
            .as_deref(),
            Some("REGEX"),
            "with a query string the prefix no longer spans the request path, so the regex wins",
        );
    }

    /// A rule carrying a matching `method` beats a method-less one in either
    /// declaration order: the matching rule returns immediately, and when the
    /// method-less rule runs first it has only recorded a candidate that the
    /// return then overrides.
    ///
    /// To SEE THIS RED: drop the early `return` from the
    /// `MethodRuleResult::Equals` arm under `PathRuleResult::Regex |
    /// PathRuleResult::Equals` in `Router::lookup` (the same mutation the
    /// matching-method tests name). Both rules then merely record, so the last
    /// declared wins and the first assertion below fails with
    /// `left: Some("ANY-REGEX"), right: Some("GET-REGEX")`.
    #[test]
    fn a_rule_with_a_matching_method_beats_a_method_less_rule_in_either_order() {
        let any = || PathRule::Regex(Regex::new("/a.*").expect("test regex must compile"));
        let getr = || PathRule::Regex(Regex::new("/ab.*").expect("test regex must compile"));

        assert_eq!(
            winner_of(
                (getr(), GET, "GET-REGEX"),
                (any(), NO_METHOD, "ANY-REGEX"),
                "/abc"
            )
            .as_deref(),
            Some("GET-REGEX"),
            "a matching-method rule declared first must win",
        );
        assert_eq!(
            winner_of(
                (any(), NO_METHOD, "ANY-REGEX"),
                (getr(), GET, "GET-REGEX"),
                "/abc"
            )
            .as_deref(),
            Some("GET-REGEX"),
            "a matching-method rule declared second must still win",
        );
    }

    /// A rule whose `method` is PRESENT but does not match the request
    /// (`MethodRuleResult::None`) is skipped outright, so it never competes on
    /// path length at all. Both consequences contradict the unqualified
    /// "longest prefix wins" reading: a LONGER prefix loses to a shorter one
    /// when its method mismatches, and an equal-length tie goes to the FIRST
    /// declared rather than the last, because the later one is skipped before
    /// the `size >= prefix_length` comparison is ever reached.
    ///
    /// To SEE THIS RED: in `Router::lookup`'s path-rule loop, make the
    /// `MethodRuleResult::None` arm under `PathRuleResult::Prefix(size)`
    /// behave like its `MethodRuleResult::All` sibling
    /// (`prefix_length = size; matched = Some((rule, route));`). Non-matching
    /// methods then compete: the first assertion resolves to `LONG-POST` and
    /// the second to `SECOND-POST`.
    #[test]
    fn a_prefix_whose_method_does_not_match_is_skipped_so_it_cannot_win_on_length() {
        assert_eq!(
            winner_of(
                (PathRule::Prefix("/a".to_owned()), GET, "SHORT-GET"),
                (
                    PathRule::Prefix("/ab".to_owned()),
                    WRONG_METHOD,
                    "LONG-POST"
                ),
                "/abc",
            )
            .as_deref(),
            Some("SHORT-GET"),
            "a longer prefix whose method mismatches must not beat a shorter matching one",
        );
        assert_eq!(
            winner_of(
                (PathRule::Prefix("/ab".to_owned()), GET, "FIRST-GET"),
                (
                    PathRule::Prefix("/ab".to_owned()),
                    WRONG_METHOD,
                    "SECOND-POST"
                ),
                "/abc",
            )
            .as_deref(),
            Some("FIRST-GET"),
            "an equal-length tie goes to the FIRST when the later rule's method mismatches",
        );
    }

    /// The same third method value, one tier up: an `EQUALS`/`REGEX` rule whose
    /// method mismatches does not short-circuit and does not even register as a
    /// candidate, so a `PREFIX` that would otherwise lose to it wins.
    ///
    /// To SEE THIS RED: in `Router::lookup`'s path-rule loop, make the
    /// `MethodRuleResult::None` arm under
    /// `PathRuleResult::Regex | PathRuleResult::Equals` behave like its
    /// `MethodRuleResult::All` sibling
    /// (`prefix_length = path_b.len(); matched = Some((rule, route));`). The
    /// mismatching regex then takes the request and the assertion resolves to
    /// `WRONG-METHOD-REGEX`.
    #[test]
    fn a_regex_whose_method_does_not_match_never_beats_a_matching_prefix() {
        assert_eq!(
            winner_of(
                (
                    PathRule::Regex(Regex::new("/a.*").expect("test regex must compile")),
                    WRONG_METHOD,
                    "WRONG-METHOD-REGEX",
                ),
                (PathRule::Prefix("/a".to_owned()), GET, "MATCHING-PREFIX"),
                "/abc",
            )
            .as_deref(),
            Some("MATCHING-PREFIX"),
            "a regex whose method mismatches must not short-circuit the scan",
        );
    }

    /// Declare one regex path rule built the way a configured frontend builds
    /// it — through `PathRule::from_config`, which is where the anchoring
    /// lives — and resolve `path`.
    fn regex_rule_routes(pattern: &str, path: &str) -> Option<String> {
        let rule = PathRule::from_config(CommandPathRule::regex(pattern.to_owned()))
            .unwrap_or_else(|| panic!("the regex path rule {pattern:?} must build"));
        let mut router = Router::new();
        assert!(add_path_rule(&mut router, rule, GET, "REGEX"));
        routed_cluster(&router, path)
    }

    /// Resolve a table of `(pattern, request path, must route)` triples
    /// through [`regex_rule_routes`]. Each row names itself in the failure
    /// message, so a red run says which triple broke rather than which
    /// assertion index did.
    fn assert_regex_routing(cases: &[(&str, &str, bool)]) {
        let verdict = |routes: bool| if routes { "match" } else { "no match" };
        for &(pattern, path, must_route) in cases {
            let routes = regex_rule_routes(pattern, path).is_some();
            assert_eq!(
                routes,
                must_route,
                "path regex {pattern:?} against request path {path:?}: \
                 expected {}, measured {}",
                verdict(must_route),
                verdict(routes),
            );
        }
    }

    /// `path_type = "REGEX"` is anchored at both ends: the configured pattern
    /// must match the WHOLE request path, not a substring of it.
    ///
    /// This test is the INVERSION of the test formerly named
    /// `a_path_regex_is_unanchored_and_matches_anywhere_in_the_request_path`
    /// — a name no longer in the tree, this one having replaced it —
    /// added by #1352 to pin the opposite. That test was correct about the
    /// code and is now deliberately obsolete: sozu#1350 asked whether
    /// `doc/configure.md` (which has promised `\A...\z` since v2.0.0) or
    /// `PathRule::from_config` (a bare `Regex::new` against the substring
    /// search `regex::bytes::Regex::is_match`) was the thing to change, and
    /// the answer was the code. The old test's own comment said it existed so
    /// that the answer would be "a deliberate change, not a silent one" —
    /// this is that deliberate change, kept visible by rewriting the test
    /// rather than deleting it.
    ///
    /// `bc` matching `/abcd` is sozu#1350's own example, so it is the case
    /// kept here.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. The first assertion then fails
    /// with `left: Some("REGEX"), right: None`.
    #[test]
    fn a_path_regex_is_anchored_at_both_ends_and_must_match_the_whole_request_path() {
        assert_eq!(
            regex_rule_routes("bc", "/abcd"),
            None,
            "an anchored path regex must not match in the middle of the request path",
        );
        assert_eq!(
            regex_rule_routes("/ab[cd]", "/abc").as_deref(),
            Some("REGEX"),
            "a regex spanning the whole request path must still match",
        );
        assert_eq!(
            regex_rule_routes("/ab[cd]", "/abcd"),
            None,
            "the trailing `\\z` must reject a longer path with a matching head",
        );
        assert_eq!(
            regex_rule_routes("/ab[cd]", "/x/abc"),
            None,
            "the leading `\\A` must reject a path with a matching tail",
        );

        // The matched "request path" is the request-target as it arrives,
        // query string included, so anchoring bites a query string the way it
        // already bit `path_type = "EQUALS"` — the consequence
        // `doc/configure.md` now states.
        assert_eq!(
            regex_rule_routes("/ab[cd]", "/abc?x=1"),
            None,
            "an anchored regex must not match a path carrying a query string \
             unless the pattern accounts for it",
        );
        assert_eq!(
            regex_rule_routes("/ab[cd].*", "/abc?x=1").as_deref(),
            Some("REGEX"),
            "appending `.*` is what makes such a rule survive a query string",
        );
    }

    /// The narrowing reaches the degenerate pattern too: an empty `REGEX`
    /// value compiles (it always has) and used to match every request path,
    /// because an empty match at offset 0 is a match. Anchored, it matches the
    /// empty path and nothing else. An operator using `path_type = "REGEX"`
    /// with an empty `path` as a catch-all loses every request to it.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. The assertion then fails with
    /// `left: Some("REGEX"), right: None`.
    #[test]
    fn an_empty_path_regex_no_longer_matches_every_request_path() {
        assert!(
            Regex::new("").is_ok(),
            "the empty pattern must stay a VALID regex — this test is about \
             what it matches, not about rejecting it",
        );
        assert_eq!(
            regex_rule_routes("", "/abcd"),
            None,
            "an anchored empty path regex must not match a non-empty path",
        );
        // "matched every path", measured against the BARE regex of 2.2.1 — a
        // control. An empty match at offset 0 is a match, so `is_match`
        // succeeded on every input; that is what made an empty `REGEX` value
        // usable as a catch-all in the first place.
        let bare_empty = Regex::new("").expect("the empty pattern compiles");
        for every_path in ["/anything", "/abcd", "/", ""] {
            assert!(
                bare_empty.is_match(every_path.as_bytes()),
                "up to 2.2.1 the unwrapped empty pattern matched {every_path:?}, \
                 as it matched every path",
            );
        }

        assert_eq!(
            regex_rule_routes("", "").as_deref(),
            Some("REGEX"),
            "\"matches only the empty path\" is half a claim without the path \
             it does still match",
        );
    }

    /// Anchors an operator wrote by hand keep working, and are neither
    /// detected nor stripped: `regex`'s `^`/`$` ARE `\A`/`\z` outside
    /// multi-line mode, so the repeated zero-width assertions in
    /// `\A(?:^/abc$)\z` collapse to one at each end. Measured rather than
    /// assumed — that is what the pattern-string assertion below pins.
    ///
    /// The third case is the one that changes: a HALF-anchored pattern
    /// (`^/abc`, start only) used to match `/abcd` and no longer does. An
    /// operator who wrote the leading anchor on the strength of the old
    /// unanchored behaviour gets the missing end supplied for them.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. The half-anchored case then
    /// fails with `left: Some("REGEX"), right: None`, and the pattern-string
    /// assertion fails too. To see ONLY the pattern-string assertion red,
    /// strip a leading `^`/`\A` and a trailing `$`/`\z` from `value` before
    /// wrapping it.
    #[test]
    fn a_hand_written_path_anchor_is_kept_and_double_anchoring_is_harmless() {
        for hand_anchored in ["^/abc$", "\\A/abc\\z", "^/abc"] {
            assert_eq!(
                regex_rule_routes(hand_anchored, "/abc").as_deref(),
                Some("REGEX"),
                "{hand_anchored} must still match the path it was written for",
            );
            assert_eq!(
                regex_rule_routes(hand_anchored, "/abcd"),
                None,
                "{hand_anchored} must not match a longer path",
            );
            assert_eq!(
                regex_rule_routes(hand_anchored, "/x/abc"),
                None,
                "{hand_anchored} must not match a path with a matching tail",
            );
        }

        assert_eq!(
            PathRule::anchored_regex("^/abc$")
                .expect("a hand-anchored pattern must compile")
                .as_str(),
            "\\A(?:^/abc$)\\z",
            "the configured value is wrapped verbatim; no anchor is stripped",
        );

        // `CHANGELOG.md` and `PathRule::anchored_regex` both quote `/xabcd`
        // as the path `\A(?:^/abc$)\z` must not match. It is a positive
        // control rather than a reddenable row — `^/abc$` excludes it with or
        // without the wrapping — but the quoted example was asserted nowhere.
        assert_eq!(
            regex_rule_routes("^/abc$", "/xabcd"),
            None,
            "the example `CHANGELOG.md` quotes verbatim must hold",
        );

        // The load-bearing half of "`^`/`$` ARE `\A`/`\z`": in the `regex`
        // crate's default mode `$` is `\z` and NOT `\Z`, so it does not
        // match before a trailing `\n`. Were it `\Z`, the claim that an
        // already-anchored `^/abc$` is unchanged by the wrapping would be
        // false for exactly one input — a path ending in a newline. Whether a
        // client can drive such a request-target past the parser is NOT
        // established here, and deliberately so: the wrapping claim has to
        // hold on the bytes the router is handed, whatever produced them.
        // Measured against the crate directly, so it is a control.
        assert!(
            !Regex::new("^/abc$")
                .expect("the hand-anchored pattern compiles")
                .is_match(b"/abc\n"),
            "`$` must be `\\z` and not `\\Z`, or wrapping a hand-anchored \
             pattern would not be the no-op this test claims",
        );
        assert_eq!(
            regex_rule_routes("^/abc$", "/abc\n"),
            None,
            "and the wrapped rule must agree with it",
        );
    }

    /// The anchoring wraps the configured value in a NON-CAPTURING GROUP, and
    /// that group is load-bearing: `|` binds looser than concatenation, so the
    /// ungrouped `\A/a|/b\z` parses as `(\A/a)|(/b\z)` and leaves each branch
    /// anchored at one end only. `/a` would still match `/axx`.
    ///
    /// Two branches only ever exercise the FIRST and LAST branch, so the
    /// three-branch case below is what makes `doc/configure.md`'s "every
    /// branch […] not just the first and last" a testable sentence: ungrouped,
    /// a MIDDLE branch keeps neither anchor and matches as a bare substring
    /// anywhere in the path — worse than the half-anchored ends.
    ///
    /// The hostname sites carried the same gap when this landed and were
    /// closed separately by sozu#1356: `convert_regex_domain_rule` now
    /// groups each slash-delimited segment, and `pattern_trie.rs`'s
    /// `anchored_segment` builds `\A(?:{segment})\z` for the regex fed to
    /// `regexp.is_match(segment)`. See
    /// `every_branch_of_an_alternating_regex_hostname_rule_is_anchored` and
    /// `an_alternating_regex_hostname_segment_is_anchored_on_every_branch`.
    ///
    /// To SEE THIS RED: drop the group in `PathRule::anchored_regex` — wrap as
    /// `format!("\\A{value}\\z")`, the ungrouped hostname form. The `/axx`
    /// assertion then fails with `left: Some("REGEX"), right: None`; with the
    /// two-branch rows removed, the three-branch table fails on
    /// `"/a|/b|/c"` against `"zzz/bzzz"` with `left: true, right: false`, the
    /// middle branch matching in the middle of the path.
    #[test]
    fn every_branch_of_an_alternating_path_regex_is_anchored() {
        for whole in ["/a", "/b"] {
            assert_eq!(
                regex_rule_routes("/a|/b", whole).as_deref(),
                Some("REGEX"),
                "{whole} is a whole-path match for one branch and must route",
            );
        }
        assert_eq!(
            regex_rule_routes("/a|/b", "/axx"),
            None,
            "the first branch must be anchored at its END too",
        );
        assert_eq!(
            regex_rule_routes("/a|/b", "/xx/b"),
            None,
            "the last branch must be anchored at its START too",
        );
        assert_eq!(
            PathRule::anchored_regex("/a|/b")
                .expect("an alternation must compile")
                .captures_len(),
            1,
            "the wrapping group must be non-capturing, so `$PATH[n]` indices \
             are untouched",
        );

        // The exact wrapper string, so "grouped" is asserted and not merely
        // implied by the three routing verdicts above.
        assert_eq!(
            PathRule::anchored_regex("/a|/b")
                .expect("an alternation must compile")
                .as_str(),
            "\\A(?:/a|/b)\\z",
            "the wrapper must be the NON-capturing group form",
        );

        // The control for all of the above, built by hand against the `regex`
        // crate rather than through `anchored_regex`: the UNGROUPED wrapper —
        // the form the hostname sites use — parses as `(\A/a)|(/b\z)` and
        // still matches `/axx`. No mutation of `anchored_regex` can move this
        // assertion, which is the point: it measures why the group is there.
        let ungrouped = Regex::new("\\A/a|/b\\z").expect("the ungrouped wrapper compiles");
        assert!(
            ungrouped.is_match(b"/axx"),
            "{} leaves the first branch anchored at its start only",
            ungrouped.as_str(),
        );
        assert!(
            ungrouped.is_match(b"/xx/b"),
            "{} leaves the last branch anchored at its end only",
            ungrouped.as_str(),
        );

        // Two branches cannot show what `doc/configure.md` actually claims —
        // "every branch of an alternation is anchored, NOT JUST THE FIRST AND
        // LAST" — because with two branches there is no other kind. A third
        // branch has one, and it is strictly worse than the half-anchored
        // ends above: ungrouped, the MIDDLE branch keeps NEITHER anchor, so
        // `/b` matches as a bare substring anywhere in the path. Control,
        // measured against the crate.
        let three = Regex::new("\\A/a|/b|/c\\z").expect("the ungrouped wrapper compiles");
        for anywhere in ["zzz/bzzz", "/xx/b/yy", "xx/byy"] {
            assert!(
                three.is_match(anywhere.as_bytes()),
                "{} leaves the MIDDLE branch unanchored at BOTH ends, so it \
                 matches {anywhere} anywhere in the path",
                three.as_str(),
            );
        }

        // The grouped form the router actually builds refuses all three, and
        // still matches each branch whole. This half IS production.
        assert_regex_routing(&[
            ("/a|/b|/c", "/a", true),
            ("/a|/b|/c", "/b", true),
            ("/a|/b|/c", "/c", true),
            ("/a|/b|/c", "zzz/bzzz", false),
            ("/a|/b|/c", "/xx/b/yy", false),
            ("/a|/b|/c", "xx/byy", false),
            ("/a|/b|/c", "/axx", false),
            ("/a|/b|/c", "/xx/c", false),
        ]);
        assert_eq!(
            PathRule::anchored_regex("/a|/b|/c")
                .expect("a three-branch alternation must compile")
                .as_str(),
            "\\A(?:/a|/b|/c)\\z",
            "a middle branch needs the group as much as the outer two do",
        );
    }

    /// Anchoring must not rescue a pattern the router rejects today. The
    /// wrapper supplies one `(` and one `)`, so an unbalanced value can be
    /// balanced BY the wrapping — `a)(b` is not a regex, yet `\A(?:a)(b)\z`
    /// is, and it matches `ab`. `PathRule::anchored_regex` therefore compiles
    /// the configured value on its own before wrapping it.
    ///
    /// This test covers that one direction. The converse is NOT guarded and
    /// is not asserted here: wrapping can reject a pattern that compiles
    /// bare, measured on `(?x)/api/v1 # v1 only` (the appended `)` lands in
    /// the `#` comment `(?x)` enables) and on a 249-deep nested group (the
    /// crate's 250-nesting limit). Both are refused at frontend registration
    /// as [`RouterError::InvalidPathRule`], so they cost a loud rejection and
    /// not a mis-route — see `PathRule::anchored_regex`.
    ///
    /// To SEE THIS RED: delete the `Regex::new(value).ok()?;` validation line
    /// in `PathRule::anchored_regex`. The `a)(b` assertion then fails — the
    /// rule builds, and matches `ab`.
    #[test]
    fn anchoring_never_turns_a_rejected_path_regex_into_an_accepted_one() {
        // The hazard is real, not hypothetical. Both patterns are assembled
        // at run time rather than written as literals because
        // `clippy::invalid_regex` rejects an invalid literal at a `Regex::new`
        // call site — and the invalidity is the whole point here, so the
        // literal is what moves, not the lint.
        let unbalanced = format!("a{}b", ")(");
        assert!(
            Regex::new(&unbalanced).is_err(),
            "{unbalanced:?} must be an invalid regex for this test to mean anything",
        );
        let wrapped = Regex::new(&format!("\\A(?:{unbalanced})\\z")).expect(
            "the wrapped form of the unbalanced pattern compiles — that balancing \
             is what the pre-validation exists to defeat",
        );
        assert!(
            wrapped.is_match(b"ab"),
            "{} matches `ab`, which the operator never wrote",
            wrapped.as_str(),
        );

        for invalid in [unbalanced.as_str(), "(", ")", "[a-", "*"] {
            assert_eq!(
                PathRule::from_config(CommandPathRule::regex(invalid.to_owned())),
                None,
                "{invalid:?} must stay rejected once the value is anchored",
            );
        }
    }

    /// Anchoring narrows `Route::Deny` exactly as it narrows a forward, and
    /// that is the dangerous edge of the change: a deny rule written loosely
    /// stops covering the family of paths it used to cover. `/admin` denied
    /// `/admin`, `/admin/secret` and `/administrator`; anchored it denies
    /// `/admin` alone and the rest fall through to whatever else matches.
    ///
    /// Both rules carry a matching `method`, so the deny is tier 1 in
    /// `doc/configure.md`'s precedence list and ends the scan when it matches
    /// — the fall-through below is the deny genuinely not matching, not the
    /// prefix outranking it.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. Both fall-through assertions
    /// then fail with `left: None, right: Some("FALLBACK")`.
    #[test]
    fn anchoring_narrows_a_deny_path_regex_to_the_exact_path() {
        let mut router = Router::new();
        let deny = PathRule::from_config(CommandPathRule::regex("/admin".to_owned()))
            .expect("the deny regex path rule must build");
        assert!(router.add_tree_rule(
            b"www.example.com",
            &deny,
            &MethodRule::new(Some("GET".to_owned())),
            &Route::Deny,
        ));
        assert!(add_path_rule(
            &mut router,
            PathRule::Prefix("/".to_owned()),
            GET,
            "FALLBACK",
        ));

        let resolve = |path: &str| {
            router
                .lookup("www.example.com", path, &Method::Get)
                .expect("every path below is covered by the `/` prefix rule")
        };

        let denied = resolve("/admin");
        assert_eq!(
            denied.redirect,
            RedirectPolicy::Unauthorized,
            "the exact path the deny regex spells must still be denied",
        );
        assert_eq!(denied.cluster_id, None);

        for still_reaching_the_backend in ["/admin/secret", "/administrator"] {
            let result = resolve(still_reaching_the_backend);
            assert_eq!(
                result.cluster_id.as_deref(),
                Some("FALLBACK"),
                "BREAKING: the anchored deny no longer covers \
                 {still_reaching_the_backend}, which now reaches the backend",
            );
            assert_eq!(result.redirect, RedirectPolicy::Forward);
        }
    }

    /// `doc/configure.md`'s remediation table, rows one and two: a
    /// SUBSTRING-shaped or PREFIX-shaped pattern narrows to the exact path it
    /// spells, and a TRAILING `.*` is what gives it back — those two shapes
    /// are open at the END, so that is the side the wildcard goes on.
    ///
    /// `bc` against `/abcd` is sozu#1350's own example and is pinned whole in
    /// `a_path_regex_is_anchored_at_both_ends_and_must_match_the_whole_request_path`;
    /// it is repeated here as the table's first row, beside its remediation.
    /// The table answers the prefix-shaped row twice, with `.*` or with
    /// `path_type = "PREFIX"`; only the regex answer is a regex claim, so only
    /// that one is asserted.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. Every narrowing row below flips
    /// to a match; the first failure is `"bc"` against `"/abcd"`.
    #[test]
    fn a_substring_or_prefix_shaped_path_regex_narrows_to_the_path_it_spells() {
        assert_regex_routing(&[
            // What the two shapes lose.
            ("bc", "/abcd", false),
            ("/ab", "/abcd", false),
            ("/api", "/api/v1", false),
            // …and what they keep: the path they spell whole.
            ("/api", "/api", true),
            // The table says `bc` now matches "only the path `bc`"; that is
            // two claims, and this is the half the narrowing rows do not
            // cover.
            ("bc", "bc", true),
            // The documented remediation, on the side each pattern is open on.
            (".*bc.*", "/abcd", true),
            ("/api.*", "/api/v1", true),
            ("/api.*", "/api", true),
        ]);

        // The table's "used to match" column, measured. These go through the
        // BARE, unwrapped regex — the 2.2.1 code — so they are controls: no
        // mutation of `anchored_regex` can move them, and that is exactly
        // what makes them evidence for what the release took away. Without
        // them the whole first column is prose.
        for (pattern, used_to_match) in [("bc", "/abcd"), ("/api", "/api/v1")] {
            assert!(
                Regex::new(pattern)
                    .expect("the bare pattern compiles")
                    .is_match(used_to_match.as_bytes()),
                "up to 2.2.1 the unwrapped {pattern:?} matched {used_to_match:?} \
                 as a substring — that is the behaviour this release removes",
            );
        }
    }

    /// **The row that breaks silently.** A SUFFIX-shaped pattern is open at
    /// the START, so it needs a LEADING `.*`; the trailing one that answers
    /// the substring and prefix shapes does nothing for it. Extension routing
    /// is plausibly the commonest real use of a path regex, and it does not
    /// narrow — it stops matching.
    ///
    /// Every verdict below is `doc/configure.md`'s third table row and the two
    /// paragraphs under it, measured.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. `"\.js$"` against
    /// `"/static/app.js"` fails first, and every other `false` row above the
    /// leading-`.*` ones fails with it.
    #[test]
    fn a_suffix_shaped_path_regex_needs_a_leading_wildcard_not_a_trailing_one() {
        assert_regex_routing(&[
            // The three the documentation names, all silently dead.
            (r"\.js$", "/static/app.js", false),
            (r"\.(js|css)$", "/a/b/style.css", false),
            ("/v1$", "/api/v1", false),
            // `/v1$` is the less dramatic half: it still matches its own path.
            ("/v1$", "/v1", true),
            // The trailing `.*` that rescues the other two shapes does NOT
            // rescue this one.
            (r"\.js.*", "/static/app.js", false),
            ("/v1.*", "/api/v1", false),
            // The leading one does.
            (r".*\.js$", "/static/app.js", true),
            (r".*\.(js|css)$", "/a/b/style.css", true),
            (".*/v1$", "/api/v1", true),
        ]);

        // "…matches nothing a client can send": an end-anchored pattern with
        // nothing in front of it can only match a path that IS its own
        // suffix, which for `\.js$` is the literal path `.js`. An origin-form
        // request-target always begins with `/`, so no client can send it.
        assert_regex_routing(&[(r"\.js$", ".js", true)]);

        // The table's third "used to match" cell, measured against the BARE
        // regex of 2.2.1 — a control, like the two in
        // `a_substring_or_prefix_shaped_path_regex_narrows_to_the_path_it_spells`.
        // This is the cell that matters most: it is the one whose loss is
        // silent.
        assert!(
            Regex::new(r"\.js$")
                .expect("the bare suffix pattern compiles")
                .is_match(b"/static/app.js"),
            "up to 2.2.1 the unwrapped `\\.js$` DID match `/static/app.js` — \
             losing that is the silent break this release documents",
        );
        for origin_form in ["/", "/.js", "/app.js", "/static/app.js"] {
            assert!(
                regex_rule_routes(r"\.js$", origin_form).is_none(),
                "an origin-form request-target begins with `/`, and {origin_form} \
                 must not match the end-anchored `\\.js$`",
            );
        }
    }

    /// The empty path of `http://h?x`, which kawa hands over as `?x`, is
    /// looked up as `/?x` (RFC 3986 §6.2.3), so a frontend whose `path` is
    /// omitted captures `/?x`: its `$PATH[0]` and `$PATH[1]` read `/?x`
    /// where they read `?x` before. A target that starts with `/` is captured
    /// as sent.
    ///
    /// To SEE THIS RED: in `Router::lookup_with_headers` make the `rooted`
    /// condition `false`: the rewrite yields `/to?x|?x`.
    #[test]
    fn a_bare_query_is_captured_under_the_root() {
        let mut front = test_http_frontend();
        front.path = CommandPathRule::prefix(String::new());
        front.rewrite_path = Some("/to$PATH[0]|$PATH[1]".to_owned());
        let mut router = Router::new();
        router
            .add_http_front(&front)
            .expect("the rewriting frontend must register");
        for (path, expected) in [("?x", "/to/?x|/?x"), ("/a?x", "/to/a?x|/a?x")] {
            let rewritten = router
                .lookup("example.com", path, &Method::Get)
                .expect("the request must route")
                .rewritten_path;
            assert_eq!(rewritten.as_deref(), Some(expected), "{path:?}");
        }
    }

    /// **The `$PATH[n]` regression test.** The anchoring group is `(?:` … `)`
    /// and not `(` … `)` precisely so it adds no capture. `Router::lookup`
    /// collects path captures as `caps.iter().skip(1)` and `Frontend::new`
    /// sizes the buffer from `PathRule::Regex(regex) => regex.captures_len()`,
    /// so a CAPTURING wrapper would bump that cap and shift every configured
    /// `$PATH[n]` by one: a frontend asking for its first group would start
    /// receiving the whole request path, and keep serving traffic while doing
    /// it. This is the one property here that corrupts silently rather than
    /// stops matching.
    ///
    /// Asserted three ways: `captures_len()` parity against the bare pattern
    /// for zero, one and two groups; end to end, that `rewrite_path` of
    /// `$PATH[1]` still receives the first group's text; and that the CAP
    /// itself did not grow, by pinning that a `$PATH[n]` one past the last
    /// group the operator wrote is still refused.
    ///
    /// To SEE THIS RED: make the wrapper capturing in
    /// `PathRule::anchored_regex` — `format!("\\A({value})\\z")`. The parity
    /// assertion fails first with `left: 2, right: 1` on the group-less
    /// pattern; with that loop deleted the rewrite yields `/api/v2/users`
    /// instead of `v2`, and the out-of-range `$PATH[2]` registers instead of
    /// being refused.
    #[test]
    fn the_anchoring_group_is_non_capturing_so_path_rewrite_indices_do_not_shift() {
        for pattern in ["/api/v2/.*", "/api/(v[0-9]+)/.*", "/api/(v[0-9]+)/(.*)"] {
            let bare = Regex::new(pattern).expect("the bare pattern must compile");
            let anchored =
                PathRule::anchored_regex(pattern).expect("the anchored pattern must compile");
            assert_eq!(
                anchored.captures_len(),
                bare.captures_len(),
                "anchoring {pattern:?} must not add a capture group",
            );
        }

        let rewriting_frontend = |pattern: &str, rewrite: &str| {
            let mut front = test_http_frontend();
            front.hostname = "www.example.com".to_owned();
            front.path = CommandPathRule::regex(pattern.to_owned());
            front.rewrite_path = Some(rewrite.to_owned());
            front
        };
        let rewritten = |pattern: &str, rewrite: &str, path: &str| {
            let mut router = Router::new();
            router
                .add_http_front(&rewriting_frontend(pattern, rewrite))
                .expect("the rewriting frontend must register");
            router
                .lookup("www.example.com", path, &Method::Get)
                .expect("the request must route")
                .rewritten_path
        };

        assert_eq!(
            rewritten("/api/(v[0-9]+)/.*", "$PATH[1]", "/api/v2/users").as_deref(),
            Some("v2"),
            "`$PATH[1]` must still be the FIRST group the operator wrote, not \
             the anchoring wrapper",
        );
        assert_eq!(
            rewritten("/api/(v[0-9]+)/(.*)", "/$PATH[2]", "/api/v2/users").as_deref(),
            Some("/users"),
            "`$PATH[2]` must still be the SECOND group the operator wrote",
        );
        assert_eq!(
            rewritten("/api/(v[0-9]+)/.*", "$PATH[0]", "/api/v2/users").as_deref(),
            Some("/api/v2/users"),
            "`$PATH[0]` stays the whole request path",
        );

        let mut router = Router::new();
        assert!(
            matches!(
                router.add_http_front(&rewriting_frontend("/api/(v[0-9]+)/.*", "$PATH[2]")),
                Err(RouterError::InvalidPathRewrite(_)),
            ),
            "the capture CAP is `captures_len()` too: a `$PATH[n]` past the \
             last group the operator wrote must stay refused",
        );
    }

    /// The pre-validation in `PathRule::anchored_regex` closes
    /// invalid-becomes-valid only. The opposite direction is real, documented
    /// and NOT closed: a pattern that compiles BARE can be refused once
    /// wrapped, because the appended `)\z` has to survive whatever the pattern
    /// left open.
    ///
    /// Both halves are asserted for each case — `Regex::new(value).is_ok()`
    /// AND `from_config(…).is_none()` — because the second alone would not
    /// show the wrapping is what rejected it.
    ///
    /// The `249` both `CHANGELOG.md` and `doc/configure.md` quote is measured
    /// here rather than derived from the crate's documented limit, and it is
    /// the SMALLEST depth with this property: on `regex` 1.13.1 depth 248
    /// still survives the wrapping, depth 249 does not, and depth 251 no
    /// longer compiles bare either.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. Both `from_config` assertions
    /// fail, each rule building instead of being refused. (The `Regex::new`
    /// rows are controls measuring the crate directly and do not move.)
    #[test]
    fn a_path_regex_that_compiles_bare_can_be_refused_once_it_is_anchored() {
        // `(?x)` turns on extended mode, in which `#` starts a comment that
        // runs to end of line — and the wrapper's `)` lands inside it.
        let extended_mode_comment = "(?x)/api/v1 # v1 only".to_owned();
        let nested = |depth: usize| format!("{}{}", "(".repeat(depth), ")".repeat(depth));

        for (value, expected_error) in [
            (extended_mode_comment, "unclosed group"),
            (
                nested(249),
                "exceed the maximum number of nested parentheses/brackets (250)",
            ),
        ] {
            assert!(
                Regex::new(&value).is_ok(),
                "this case only means something while the BARE pattern compiles",
            );
            let error = Regex::new(&format!("\\A(?:{value})\\z"))
                .expect_err("the WRAPPED pattern is the one that must fail");
            assert!(
                error.to_string().contains(expected_error),
                "the documentation quotes {expected_error:?}; the wrapping \
                 actually failed with: {error}",
            );
            assert_eq!(
                PathRule::from_config(CommandPathRule::regex(value)),
                None,
                "a value only the WRAPPING rejects must still be refused",
            );
        }

        // The boundary itself, so the quoted 249 cannot drift unnoticed.
        assert!(
            Regex::new(&format!("\\A(?:{})\\z", nested(248))).is_ok(),
            "depth 248 must still survive the wrapping, or 249 is not the boundary",
        );
        assert!(
            Regex::new(&nested(250)).is_ok() && Regex::new(&nested(251)).is_err(),
            "the BARE limit must still sit between 250 and 251, or the wrapper \
             is no longer what makes depth 249 fail",
        );
    }

    /// Every pattern `PathRule::from_config` refuses — bare-invalid or
    /// invalid-only-once-wrapped — surfaces at the public registration
    /// surface as [`RouterError::InvalidPathRule`]. That is the same
    /// `Router::add_http_front` the main process runs through
    /// `validate_frontend_request` (`crates/bin/src/command/requests.rs`) before
    /// fanning a frontend out, which is what makes such a pattern a loudly
    /// rejected frontend and never a main/worker divergence.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. The last two rows then
    /// register successfully. To redden the FIRST row instead, delete the
    /// `Regex::new(value).ok()?;` validation line: the wrapper balances
    /// `a)(b` and the frontend registers.
    #[test]
    fn a_refused_path_regex_surfaces_as_an_invalid_path_rule_at_registration() {
        // Assembled rather than written as a literal: `clippy::invalid_regex`
        // rejects an invalid literal at a `Regex::new` call site, and the
        // invalidity is the point.
        let unbalanced = format!("a{}b", ")(");
        for value in [
            unbalanced,
            "(?x)/api/v1 # v1 only".to_owned(),
            format!("{}{}", "(".repeat(249), ")".repeat(249)),
        ] {
            let mut router = Router::new();
            let mut front = test_http_frontend();
            front.path = CommandPathRule::regex(value.clone());
            assert!(
                matches!(
                    router.add_http_front(&front),
                    Err(RouterError::InvalidPathRule(_))
                ),
                "the path regex {value:?} must be refused as an invalid path rule",
            );
        }
    }

    /// The FIRST of the two 401 shapes `doc/configure.md` names: a frontend
    /// with no `cluster_id`. It narrows exactly as the
    /// `redirect = "unauthorized"` shape does, which is the substance of
    /// "both answer 401 … through the very same `path`/`path_type` matching".
    ///
    /// Asserted through `Router::add_http_front`, because that is where the
    /// shape becomes a route and the claim is about the FRONTEND, not about
    /// `Route::Deny`. The two sub-shapes take different branches and both are
    /// covered here: a bare clusterless frontend sets no policy field, so
    /// `add_http_front`'s `has_policy` is false and it maps to `Route::Deny`
    /// directly; one that spells `redirect = "forward"` flips `has_policy`,
    /// runs `Frontend::new`, and is coerced to unauthorized there instead.
    /// Nothing in the anchoring cares which — that is the point.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. The unanchored `/admin` covers
    /// the family again and both fall-through assertions fail with
    /// `left: None, right: Some("FALLBACK")`.
    #[test]
    fn a_clusterless_regex_frontend_denies_through_the_same_anchored_path_rule() {
        for spells_forward in [false, true] {
            let mut router = Router::new();
            let mut clusterless = test_http_frontend();
            clusterless.hostname = "www.example.com".to_owned();
            clusterless.cluster_id = None;
            clusterless.path = CommandPathRule::regex("/admin".to_owned());
            clusterless.method = Some("GET".to_owned());
            if spells_forward {
                clusterless.redirect = Some(RedirectPolicy::Forward as i32);
            }
            router
                .add_http_front(&clusterless)
                .expect("a clusterless frontend must register as a deny");
            assert!(add_path_rule(
                &mut router,
                PathRule::Prefix("/".to_owned()),
                GET,
                "FALLBACK",
            ));

            let resolve = |path: &str| {
                router
                    .lookup("www.example.com", path, &Method::Get)
                    .expect("every path below is covered by the `/` prefix rule")
            };

            let denied = resolve("/admin");
            assert_eq!(
                denied.redirect,
                RedirectPolicy::Unauthorized,
                "a clusterless frontend must still deny the path it spells \
                 (spells_forward={spells_forward})",
            );
            assert_eq!(denied.cluster_id, None);

            for now_reaching_the_backend in ["/admin/secret", "/administrator"] {
                assert_eq!(
                    resolve(now_reaching_the_backend).cluster_id.as_deref(),
                    Some("FALLBACK"),
                    "BREAKING: the anchored clusterless deny no longer covers \
                     {now_reaching_the_backend} (spells_forward={spells_forward})",
                );
            }
        }
    }

    /// The documented remediation for the deny narrowing: a deny-shaped
    /// `REGEX` meant as a subtree is widened with a trailing `.*` and covers
    /// the family again. It is a regex and not a path-segment rule, so
    /// `/admin.*` takes `/administrator` back with `/admin/secret` — widening
    /// is not surgical, and that is worth seeing.
    ///
    /// Declared through `Router::add_http_front` carrying
    /// `redirect = "unauthorized"`, which is the SECOND of the two 401 shapes
    /// `doc/configure.md` names. The first — a frontend with no `cluster_id` —
    /// is covered by
    /// `a_clusterless_regex_frontend_denies_through_the_same_anchored_path_rule`.
    /// `anchoring_narrows_a_deny_path_regex_to_the_exact_path` covers NEITHER
    /// frontend shape: it builds `Route::Deny` directly through
    /// `add_tree_rule`, which is the route those two shapes resolve TO, and
    /// says nothing about either resolving to it.
    ///
    /// To SEE THIS RED: the anchoring mutation does NOT redden this test, and
    /// cannot — `/admin.*` covers these paths anchored or not, which is
    /// exactly why it is the remediation. Break the wildcard instead: take the
    /// configured value literally in `PathRule::anchored_regex`, as
    /// `Regex::new(&format!("\\A(?:{})\\z", regex::escape(value)))`. Every
    /// denied path below then falls through to `FALLBACK`.
    #[test]
    fn widening_a_deny_path_regex_with_a_trailing_wildcard_covers_the_subtree_again() {
        let mut router = Router::new();
        let mut deny = test_http_frontend();
        deny.hostname = "www.example.com".to_owned();
        deny.cluster_id = Some("DENIED".into());
        deny.path = CommandPathRule::regex("/admin.*".to_owned());
        deny.method = Some("GET".to_owned());
        deny.redirect = Some(RedirectPolicy::Unauthorized as i32);
        router
            .add_http_front(&deny)
            .expect("the widened deny frontend must register");
        assert!(add_path_rule(
            &mut router,
            PathRule::Prefix("/".to_owned()),
            GET,
            "FALLBACK",
        ));

        let resolve = |path: &str| {
            router
                .lookup("www.example.com", path, &Method::Get)
                .expect("every path below is covered by the `/` prefix rule")
        };

        for denied in ["/admin", "/admin/secret", "/administrator"] {
            assert_eq!(
                resolve(denied).redirect,
                RedirectPolicy::Unauthorized,
                "the widened deny must cover {denied} again",
            );
        }
        assert_eq!(
            resolve("/other").cluster_id.as_deref(),
            Some("FALLBACK"),
            "widening the deny must not turn it into a catch-all",
        );
        assert_eq!(
            resolve("/other").redirect,
            RedirectPolicy::Forward,
            "a path outside the widened family must still be forwarded",
        );
    }

    /// The matched request path is the request-target as it arrives, QUERY
    /// STRING INCLUDED, so anchoring bites a query string the way it already
    /// bit `path_type = "EQUALS"`. A trailing `.*` answers that only for a
    /// pattern open at the END: after a `$` it is dead text, because nothing
    /// can follow end-of-text. A suffix rule that must tolerate a query string
    /// has to spell it out.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. `"/abc"` against `"/abc?x=1"`
    /// fails first, and `".*\.js([?].*)?"` against `"/static/app.json"` fails
    /// with it, the optional group matching empty after a substring `.js`.
    #[test]
    fn an_anchored_path_regex_must_span_the_query_string_it_is_matched_against() {
        assert_regex_routing(&[
            ("/abc", "/abc", true),
            ("/abc", "/abc?x=1", false),
            // Appending `.*` after a `$` does nothing at all.
            ("^/abc$.*", "/abc", true),
            ("^/abc$.*", "/abc?x=1", false),
            // What a suffix rule surviving a query string has to look like.
            (r".*\.js([?].*)?", "/static/app.js", true),
            (r".*\.js([?].*)?", "/static/app.js?v=2", true),
            (r".*\.js([?].*)?", "/static/app.json", false),
        ]);

        // "not a regression": the plain suffix rule did not match a
        // query-string request before the anchoring either. Measured against
        // the BARE, unwrapped regex — the 2.2.1 behaviour — so this row is a
        // control and does not move when `anchored_regex` does.
        assert!(
            !Regex::new(r"\.js$")
                .expect("the bare suffix pattern compiles")
                .is_match(b"/static/app.js?v=2"),
            "the unanchored `\\.js$` of 2.2.1 did not match a query-string \
             request either, so that half is not a regression",
        );
    }

    /// Precedence between a method-less `REGEX` and a method-less `PREFIX`
    /// turns on whether the regex matches the request path AT ALL, and
    /// anchoring changes that once a query string is involved.
    ///
    /// `doc/configure.md`'s third table row is the `/a.*` case: `GET /abc`
    /// goes to the prefix, and `GET /abc?x=1` flips to the regex, because
    /// `/abc` no longer spans the request path while `/a.*` still does. With
    /// the regex `/abc`, which anchored does not match `/abc?x=1` at all, the
    /// flip does NOT happen and both requests go to the prefix — the prefix
    /// has merely lost its rival. The regex did not lose the contest, it
    /// stopped entering it: declared alone it leaves `GET /abc?x=1` unrouted.
    /// That distinction is stated in prose and is what these six cases pin.
    ///
    /// Both rules are method-less and the regex is declared FIRST, the exact
    /// shape the documented table measures; the regex is built through
    /// `PathRule::from_config`, so the anchoring is in play.
    ///
    /// To SEE THIS RED: remove the anchoring in `PathRule::anchored_regex` —
    /// make the body `Regex::new(value).ok()`. The unanchored `/abc` matches
    /// `/abc?x=1` as a substring and becomes a candidate again: the
    /// both-go-to-the-prefix case fails with
    /// `left: Some("REGEX"), right: Some("PREFIX")` and the declared-alone
    /// case fails with `left: Some("REGEX"), right: None`.
    #[test]
    fn an_anchored_regex_that_cannot_span_the_query_string_stops_being_a_candidate() {
        let configured = |pattern: &str| {
            PathRule::from_config(CommandPathRule::regex(pattern.to_owned()))
                .unwrap_or_else(|| panic!("the regex path rule {pattern:?} must build"))
        };
        let against_the_whole_path_prefix = |pattern: &str, path: &str| {
            winner_of(
                (configured(pattern), NO_METHOD, "REGEX"),
                (PathRule::Prefix("/abc".to_owned()), NO_METHOD, "PREFIX"),
                path,
            )
        };

        // A regex that spans the query string: the documented flip, unchanged.
        assert_eq!(
            against_the_whole_path_prefix("/a.*", "/abc").as_deref(),
            Some("PREFIX"),
            "the whole-path prefix declared after the regex must still win",
        );
        assert_eq!(
            against_the_whole_path_prefix("/a.*", "/abc?x=1").as_deref(),
            Some("REGEX"),
            "with a query string `/abc` no longer spans the request path, so \
             a regex that does wins",
        );

        // A regex that does not span it: the flip disappears entirely.
        assert_eq!(
            against_the_whole_path_prefix("/abc", "/abc").as_deref(),
            Some("PREFIX"),
            "the prefix wins here exactly as it does against `/a.*`",
        );
        assert_eq!(
            against_the_whole_path_prefix("/abc", "/abc?x=1").as_deref(),
            Some("PREFIX"),
            "an anchored `/abc` cannot match `/abc?x=1`, so adding a query \
             string changes nothing and the prefix keeps the request",
        );

        // …and the reason is candidacy, not defeat.
        assert_eq!(
            regex_rule_routes("/abc", "/abc").as_deref(),
            Some("REGEX"),
            "declared alone, the regex answers the request it spells",
        );
        assert_eq!(
            regex_rule_routes("/abc", "/abc?x=1"),
            None,
            "declared alone, it leaves the query-string request UNROUTED — it \
             is not a candidate any more",
        );
    }

    /// The `REGEX_PATH` twin of [`regex_rule_routes`]: one path-only regex
    /// rule on `www.example.com`, then a `GET` for `path`.
    fn regex_path_rule_routes(pattern: &str, path: &str) -> Option<String> {
        let rule = PathRule::from_config(CommandPathRule::regex_path(pattern.to_owned()))
            .unwrap_or_else(|| panic!("the path-only regex rule {pattern:?} must build"));
        assert!(
            matches!(rule, PathRule::RegexPath(_)),
            "a REGEX_PATH config rule must build a RegexPath router rule",
        );
        let mut router = Router::new();
        assert!(add_path_rule(&mut router, rule, GET, "REGEX_PATH"));
        routed_cluster(&router, path)
    }

    /// `path_type = "REGEX_PATH"` matches the path up to its first `?` and
    /// never the query string (sozu-proxy/sozu#1909), while `REGEX` on the
    /// very same pattern and request keeps matching the path WITH its query.
    /// Each row names the `REGEX` verdict beside the `REGEX_PATH` one, so the
    /// table is also the proof that `REGEX` did not change.
    ///
    /// To SEE THIS RED: in `PathRule::matches`, make the `RegexPath` arm test
    /// `path` instead of the `split_query` path half — every row whose two
    /// verdicts differ flips.
    #[test]
    fn a_path_only_regex_ignores_the_query_string_and_regex_still_spans_it() {
        // (pattern, request path, REGEX routes, REGEX_PATH routes)
        let cases: &[(&str, &str, bool, bool)] = &[
            // The issue's two examples.
            ("/api/.+", "/api/?x=1", true, false),
            ("^/api/v2$", "/api/v2?x=1", false, true),
            // A path-only match ignores whatever query follows.
            ("/api/.+", "/api/x?y", true, true),
            ("/api/.+", "/api/x", true, true),
            ("/api/.+", "/api/", false, false),
            // An empty query still splits at its `?`.
            ("^/api/v2$", "/api/v2?", false, true),
            // Only the FIRST `?` splits: the rest is query, `?` included.
            ("/a", "/a?b?c", false, true),
            // A pattern spelling a query can never match path-only.
            ("/a[?]x=1", "/a?x=1", true, false),
            // Anchoring is unchanged: still the WHOLE path half.
            ("/ab", "/abc?x=1", false, false),
            ("bc", "/abc", false, false),
        ];
        for &(pattern, path, regex_routes, regex_path_routes) in cases {
            assert_eq!(
                regex_rule_routes(pattern, path).is_some(),
                regex_routes,
                "REGEX {pattern:?} against {path:?} must keep its historical verdict",
            );
            assert_eq!(
                regex_path_rule_routes(pattern, path).is_some(),
                regex_path_routes,
                "REGEX_PATH {pattern:?} against {path:?}",
            );
        }
    }

    /// `PREFIX` and `EQUALS` still see the request path WITH its query string;
    /// adding the path-only kind did not move them (sozu-proxy/sozu#1909).
    #[test]
    fn prefix_and_equals_still_match_against_the_query_string() {
        let routes = |rule: CommandPathRule, path: &str| {
            let rule = PathRule::from_config(rule).expect("the path rule must build");
            let mut router = Router::new();
            assert!(add_path_rule(&mut router, rule, GET, "RULE"));
            routed_cluster(&router, path).is_some()
        };
        assert!(!routes(CommandPathRule::equals("/abc"), "/abc?x=1"));
        assert!(routes(CommandPathRule::equals("/abc?x=1"), "/abc?x=1"));
        assert!(routes(CommandPathRule::prefix("/abc?x"), "/abc?x=1"));
        assert!(!routes(CommandPathRule::prefix("/abc?y"), "/abc?x=1"));
    }

    /// A `REGEX` and a `REGEX_PATH` rule on the same pattern are different
    /// rules: they compare unequal, and both register on one leaf.
    #[test]
    fn a_path_only_regex_is_a_distinct_rule_from_the_same_regex() {
        let regex = PathRule::from_config(CommandPathRule::regex("/a.*")).expect("REGEX builds");
        let regex_path =
            PathRule::from_config(CommandPathRule::regex_path("/a.*")).expect("REGEX_PATH builds");
        assert_ne!(regex, regex_path);
        assert_eq!(regex_path, regex_path.clone());
        assert!(
            PathRule::from_config(CommandPathRule::regex_path("a)(b")).is_none(),
            "a pattern refused bare stays refused for the path-only kind too",
        );
    }

    /// `rewrite_path` on a `REGEX_PATH` frontend: `$PATH[n]`, index 0
    /// included, comes from the path-only match, and the request's original
    /// `?query` is appended unless the rewritten path carries a `?` of its own
    /// (sozu-proxy/sozu#1909). A `REGEX` frontend is untouched: its captures
    /// still span the query, and nothing is appended. A permanent redirect
    /// builds its `Location` from the same `rewritten_path`, so it follows.
    ///
    /// To SEE THIS RED: drop the `append_original_query` call in
    /// `RouteResult::from_frontend` — the appended-query assertions fail.
    #[test]
    fn a_path_only_regex_rewrite_captures_the_path_and_carries_the_query_over() {
        let rewritten =
            |path_rule: CommandPathRule, rewrite: &str, redirect: RedirectPolicy, path: &str| {
                let mut front = test_http_frontend();
                front.hostname = "www.example.com".to_owned();
                front.path = path_rule;
                front.rewrite_path = Some(rewrite.to_owned());
                front.redirect = Some(redirect as i32);
                let mut router = Router::new();
                router
                    .add_http_front(&front)
                    .expect("the rewriting frontend must register");
                router
                    .lookup("www.example.com", path, &Method::Get)
                    .expect("the request must route")
                    .rewritten_path
            };
        let regex_path = || CommandPathRule::regex_path("/api/(v[0-9]+)/(.*)");
        for redirect in [RedirectPolicy::Forward, RedirectPolicy::Permanent] {
            assert_eq!(
                rewritten(
                    regex_path(),
                    "/$PATH[1]/$PATH[2]",
                    redirect,
                    "/api/v2/users?id=7"
                )
                .as_deref(),
                Some("/v2/users?id=7"),
                "{redirect:?}: captures stop at `?`, and the query is appended",
            );
            assert_eq!(
                rewritten(regex_path(), "$PATH[0]", redirect, "/api/v2/users?id=7").as_deref(),
                Some("/api/v2/users?id=7"),
                "{redirect:?}: `$PATH[0]` is the path half, and the query follows it once",
            );
            assert_eq!(
                rewritten(regex_path(), "/$PATH[2]", redirect, "/api/v2/users").as_deref(),
                Some("/users"),
                "{redirect:?}: without a query nothing is appended",
            );
            assert_eq!(
                rewritten(regex_path(), "/$PATH[2]", redirect, "/api/v2/users?").as_deref(),
                Some("/users?"),
                "{redirect:?}: an empty query is carried over as written",
            );
            assert_eq!(
                rewritten(
                    regex_path(),
                    "/$PATH[2]?src=v",
                    redirect,
                    "/api/v2/users?id=7"
                )
                .as_deref(),
                Some("/users?src=v"),
                "{redirect:?}: a rewritten path with a query of its own keeps it alone",
            );
            // `REGEX` unchanged: its last group swallows the query, nothing is
            // appended, so the query appears exactly once.
            assert_eq!(
                rewritten(
                    CommandPathRule::regex("/api/(v[0-9]+)/(.*)"),
                    "/$PATH[2]",
                    redirect,
                    "/api/v2/users?id=7",
                )
                .as_deref(),
                Some("/users?id=7"),
                "{redirect:?}: a REGEX capture still spans the query string",
            );
            assert_eq!(
                rewritten(
                    CommandPathRule::regex("/api/(v[0-9]+)/(.*)"),
                    "/$PATH[1]",
                    redirect,
                    "/api/v2/users?id=7",
                )
                .as_deref(),
                Some("/v2"),
                "{redirect:?}: a REGEX rewrite gains no query it did not capture",
            );
        }
    }

    /// The cluster a `GET` for `path` reaches when one `EQUALS` (or, with
    /// `path_only`, `EQUALS_PATH`) rule for `value` stands alone.
    fn equals_rule_routes(value: &str, path: &str, path_only: bool) -> Option<String> {
        let rule = if path_only {
            CommandPathRule::equals_path(value)
        } else {
            CommandPathRule::equals(value)
        };
        let rule = PathRule::from_config(rule)
            .unwrap_or_else(|| panic!("the rule for {value:?} must build"));
        assert_eq!(
            matches!(rule, PathRule::EqualsPath(_)),
            path_only,
            "an EQUALS_PATH config rule, and it alone, builds an EqualsPath router rule",
        );
        let mut router = Router::new();
        assert!(add_path_rule(&mut router, rule, GET, "RULE"));
        routed_cluster(&router, path)
    }

    /// `path_type = "EQUALS_PATH"` compares its value with the path up to
    /// its first `?` and never with the query string, while `EQUALS` on the
    /// very same value and request keeps comparing the whole request-target.
    /// Each row names the `EQUALS` verdict beside the `EQUALS_PATH` one, so
    /// the table is also the proof that `EQUALS` did not change.
    ///
    /// To SEE THIS RED: in `PathRule::matches`, make the `EqualsPath` arm
    /// compare `path` instead of the `split_query` path half. Every row
    /// whose two verdicts differ flips.
    #[test]
    fn a_path_only_equals_ignores_the_query_string_and_equals_still_spans_it() {
        // (value, request path, EQUALS routes, EQUALS_PATH routes)
        let cases: &[(&str, &str, bool, bool)] = &[
            ("/secret", "/secret", true, true),
            // What the kind is for: a query string no longer steps around it.
            ("/secret", "/secret?x", false, true),
            ("/secret", "/secret?x=1&y=2", false, true),
            // An empty query still splits at its `?`.
            ("/secret", "/secret?", false, true),
            // Only the FIRST `?` splits: the rest is query, `?` included.
            ("/secret", "/secret?a?b", false, true),
            // Still the WHOLE path, byte for byte: neither a prefix nor a
            // path some backend would read as this one.
            ("/secret", "/secrets?x", false, false),
            ("/secret", "/secre?t", false, false),
            ("/secret", "/secret/", false, false),
            ("/secret", "/secret/?x", false, false),
            ("/secret", "/secret;x", false, false),
            ("/secret", "/Secret?x", false, false),
            ("/", "/?utm=1", false, true),
            ("/", "/a?utm=1", false, false),
        ];
        for &(value, path, equals_routes, equals_path_routes) in cases {
            assert_eq!(
                equals_rule_routes(value, path, false).is_some(),
                equals_routes,
                "EQUALS {value:?} against {path:?} must keep its historical verdict",
            );
            assert_eq!(
                equals_rule_routes(value, path, true).is_some(),
                equals_path_routes,
                "EQUALS_PATH {value:?} against {path:?}",
            );
        }
    }

    /// An `EQUALS` and an `EQUALS_PATH` rule on the same value are different
    /// rules: they compare unequal, both register on one leaf, and each is
    /// removed alone. A value holding a `?` is refused for the path-only
    /// kind, where it could never match, and stays valid for `EQUALS`.
    ///
    /// To SEE THIS RED: drop the `(EqualsPath, EqualsPath)` arm of
    /// `PathRule`'s `PartialEq`: the rule is no longer equal to itself, so
    /// it is added twice and never removed. Or accept any value in the
    /// `EqualsPath` arm of `PathRule::from_config`.
    #[test]
    fn a_path_only_equals_is_a_distinct_rule_from_the_same_equals() {
        let build = |rule: CommandPathRule| PathRule::from_config(rule);
        let equals = build(CommandPathRule::equals("/a")).expect("EQUALS builds");
        let equals_path = build(CommandPathRule::equals_path("/a")).expect("EQUALS_PATH builds");
        assert_ne!(equals, equals_path);
        assert_eq!(equals_path, equals_path.clone());

        let mut router = Router::new();
        assert!(add_path_rule(&mut router, equals.clone(), GET, "EQUALS"));
        assert!(add_path_rule(
            &mut router,
            equals_path.clone(),
            GET,
            "EQUALS_PATH"
        ));
        assert!(
            !add_path_rule(&mut router, equals_path.clone(), GET, "EQUALS_PATH"),
            "the same path-only rule is not added twice",
        );
        assert_eq!(routed_cluster(&router, "/a").as_deref(), Some("EQUALS"));
        assert_eq!(
            routed_cluster(&router, "/a?x").as_deref(),
            Some("EQUALS_PATH"),
            "only the path-only rule matches once a query follows",
        );
        assert!(router.remove_tree_rule(
            b"www.example.com",
            &equals_path,
            &MethodRule::new(GET.map(str::to_owned)),
        ));
        assert_eq!(routed_cluster(&router, "/a").as_deref(), Some("EQUALS"));
        assert_eq!(routed_cluster(&router, "/a?x"), None);

        for value in ["/a?x=1", "/a?", "?"] {
            assert!(
                build(CommandPathRule::equals_path(value)).is_none(),
                "an EQUALS_PATH value holding a `?` could never match: {value:?} is refused",
            );
            assert!(
                build(CommandPathRule::equals(value)).is_some(),
                "EQUALS still takes {value:?}, which it compares with the query",
            );
        }
    }

    /// The reason the kind exists. Beside a broader rule, an `EQUALS` deny
    /// guards its path only while no query string follows it: `/secret?x`,
    /// which every backend serves under the path `/secret`, reaches the
    /// broader rule's cluster. The same deny written `EQUALS_PATH` refuses
    /// it. A path a backend may or may not read as `/secret` is routed as
    /// before under both kinds.
    ///
    /// To SEE THIS RED: in `PathRule::matches`, make the `EqualsPath` arm
    /// compare `path` instead of the `split_query` path half. The
    /// `EQUALS_PATH` router then forwards `/secret?x` to `OPEN` too.
    #[test]
    fn a_path_only_equals_deny_holds_against_a_query_string() {
        let router_with_deny = |deny: CommandPathRule| {
            let mut router = Router::new();
            let deny = PathRule::from_config(deny).expect("the deny rule must build");
            assert!(router.add_tree_rule(
                b"www.example.com",
                &deny,
                &MethodRule::new(None),
                &Route::Deny,
            ));
            assert!(add_path_rule(
                &mut router,
                PathRule::Prefix("/".to_owned()),
                NO_METHOD,
                "OPEN",
            ));
            router
        };
        let reaches = |router: &Router, path: &str| {
            let result = router
                .lookup("www.example.com", path, &Method::Get)
                .expect("every path below is covered by the `/` prefix rule");
            match result.cluster_id {
                Some(cluster_id) => cluster_id.to_string(),
                None => {
                    assert_eq!(result.redirect, RedirectPolicy::Unauthorized);
                    "DENIED".to_owned()
                }
            }
        };

        let equals = router_with_deny(CommandPathRule::equals("/secret"));
        let equals_path = router_with_deny(CommandPathRule::equals_path("/secret"));
        // (request path, with the EQUALS deny, with the EQUALS_PATH deny)
        for (path, with_equals, with_equals_path) in [
            ("/secret", "DENIED", "DENIED"),
            ("/secret?x", "OPEN", "DENIED"),
            ("/secret?", "OPEN", "DENIED"),
            ("/secret?next=/public", "OPEN", "DENIED"),
            ("/public?next=/secret", "OPEN", "OPEN"),
            ("/secret/", "OPEN", "OPEN"),
            ("/secret;x", "OPEN", "OPEN"),
            ("/secrets", "OPEN", "OPEN"),
        ] {
            assert_eq!(reaches(&equals, path), with_equals, "EQUALS, {path:?}");
            assert_eq!(
                reaches(&equals_path, path),
                with_equals_path,
                "EQUALS_PATH, {path:?}"
            );
        }
    }

    /// A non-canonical spelling of the guarded path is refused under the
    /// path-only kind as it is under `EQUALS`, with or without a query
    /// string: the divergence check reads `/x/../secret?y` as `/secret?y`,
    /// whose path the `EQUALS_PATH` deny selects where the request as
    /// received selected the open rule. A value some reading rewrites
    /// (`/%73ecret` reads `/secret`) is matched through its readings too.
    ///
    /// To SEE THIS RED: in `PathRule::matches_read`
    /// (`crates/proto/src/router/canonical_path.rs`), compare the read form of an
    /// `EqualsPath` value with `path` instead of its `split_query` path
    /// half. `/secret?y` then reaches `OPEN` beside the rewritten value.
    #[test]
    fn a_path_only_equals_takes_part_in_the_divergence_check() {
        let router_with_deny = |value: &str| {
            let mut front = test_http_frontend();
            front.hostname = "www.example.com".to_owned();
            front.cluster_id = None;
            front.path = CommandPathRule::equals_path(value);
            let mut open = test_http_frontend();
            open.hostname = "www.example.com".to_owned();
            open.cluster_id = Some("OPEN".into());
            let mut router = Router::new();
            router.add_http_front(&front).expect("the deny registers");
            router
                .add_http_front(&open)
                .expect("the open rule registers");
            router
        };
        let lookup = |router: &Router, path: &str| {
            router
                .lookup("www.example.com", path, &Method::Get)
                .map(|result| match result.cluster_id {
                    Some(cluster_id) => cluster_id.to_string(),
                    None => "DENIED".to_owned(),
                })
        };

        let router = router_with_deny("/secret");
        assert_eq!(lookup(&router, "/secret?y").as_deref(), Ok("DENIED"));
        assert_eq!(lookup(&router, "/other?y").as_deref(), Ok("OPEN"));
        for divergent in [
            "/x/../secret",
            "/x/../secret?y",
            "/%73ecret?y",
            "//secret?y",
            "/./secret?y",
        ] {
            assert!(
                matches!(
                    lookup(&router, divergent),
                    Err(RouterError::PathDivergence { .. })
                ),
                "{divergent:?} reads as the guarded path and must be refused, got {:?}",
                lookup(&router, divergent),
            );
        }

        // The value itself is read: written `/%73ecret`, it guards `/secret`.
        let rewritten = router_with_deny("/%73ecret");
        assert_eq!(lookup(&rewritten, "/%73ecret?y").as_deref(), Ok("DENIED"));
        assert!(
            matches!(
                lookup(&rewritten, "/secret?y"),
                Err(RouterError::PathDivergence { .. })
            ),
            "the canonical spelling of a rewritten value is refused, not left open, got {:?}",
            lookup(&rewritten, "/secret?y"),
        );
    }

    /// `rewrite_path` on an `EQUALS_PATH` frontend follows `REGEX_PATH`:
    /// `$PATH[0]` is the path alone, and the request's original `?query` is
    /// appended unless the rewritten path carries a `?` of its own. An
    /// `EQUALS` frontend is untouched: nothing is appended.
    ///
    /// To SEE THIS RED: drop `PathRule::EqualsPath(_)` from the `split_query`
    /// arm of `RouteResult::from_frontend`. Nothing is appended any more, so
    /// the literal rewrite loses the query.
    #[test]
    fn a_path_only_equals_rewrite_carries_the_query_over() {
        let rewritten = |path_rule: CommandPathRule, rewrite: &str, path: &str| {
            let mut front = test_http_frontend();
            front.hostname = "www.example.com".to_owned();
            front.path = path_rule;
            front.rewrite_path = Some(rewrite.to_owned());
            let mut router = Router::new();
            router
                .add_http_front(&front)
                .expect("the rewriting frontend must register");
            router
                .lookup("www.example.com", path, &Method::Get)
                .expect("the request must route")
                .rewritten_path
        };
        let equals_path = || CommandPathRule::equals_path("/login");
        assert_eq!(
            rewritten(equals_path(), "/v2/login", "/login?next=/a").as_deref(),
            Some("/v2/login?next=/a"),
            "a literal rewrite keeps the query the rule never saw",
        );
        assert_eq!(
            rewritten(equals_path(), "/v2$PATH[0]", "/login?next=/a").as_deref(),
            Some("/v2/login?next=/a"),
            "`$PATH[0]` is the path half, and the query follows it once",
        );
        assert_eq!(
            rewritten(equals_path(), "/v2/login", "/login").as_deref(),
            Some("/v2/login"),
            "without a query nothing is appended",
        );
        assert_eq!(
            rewritten(equals_path(), "/v2/login?src=old", "/login?next=/a").as_deref(),
            Some("/v2/login?src=old"),
            "a rewritten path with a query of its own keeps it alone",
        );
        assert_eq!(
            rewritten(
                CommandPathRule::equals("/login?next=/a"),
                "/v2/login",
                "/login?next=/a"
            )
            .as_deref(),
            Some("/v2/login"),
            "an EQUALS rewrite gains no query: its value already spelled it",
        );
    }

    /// An `EQUALS` rule that guards a path is reported when it is added,
    /// because the same path followed by a query string steps around it, and
    /// the line names `EQUALS_PATH`. It carries the length of the value and
    /// never its bytes. A rule that only routes, a value written with its
    /// query, and the path-only kind are not reported.
    ///
    /// To SEE THIS RED: make `restricting_equals_rule` return `None`, drop a
    /// policy from its `matches!`, or make it report every frontend that
    /// has no cluster.
    #[test]
    fn an_equals_rule_that_guards_a_path_is_reported_once_added() {
        const WARNING: &str = "Use path_type EQUALS_PATH";
        const PATH_SECRET: &str = "/GUARDED_PATH_SECRET_SENTINEL";
        type Edit = fn(&mut HttpFrontend);
        let added = |edit: Edit| {
            crate::capture_test_logs(move || {
                let mut front = test_http_frontend();
                front.path = CommandPathRule::equals(PATH_SECRET);
                edit(&mut front);
                Router::new()
                    .add_http_front(&front)
                    .expect("the frontend must register");
                // The capture refuses an empty output, which is what a
                // frontend that is not reported leaves.
                info!("{} the frontend is added", log_module_context!());
            })
        };

        let guards: [(&str, Edit); 6] = [
            ("no cluster", |front| front.cluster_id = None),
            ("unauthorized", |front| {
                front.redirect = Some(RedirectPolicy::Unauthorized as i32)
            }),
            ("silent_close", |front| {
                front.redirect = Some(RedirectPolicy::SilentClose as i32)
            }),
            ("answer", |front| {
                front.redirect = Some(RedirectPolicy::Answer as i32);
                front.answer_status = Some(403);
            }),
            ("required_auth", |front| front.required_auth = Some(true)),
            // A policy field puts the frontend on the `Route::Frontend`
            // shape, where a clusterless forward is stored as unauthorized.
            ("no cluster, with a rewrite", |front| {
                front.cluster_id = None;
                front.rewrite_port = Some(8443);
            }),
        ];
        for (name, edit) in guards {
            let output = added(edit);
            assert_eq!(
                output.matches(WARNING).count(),
                1,
                "{name}: one warning per added rule: {output}"
            );
            assert!(
                output.contains(&format!("path_bytes={}", PATH_SECRET.len())),
                "{name}: the warning gives the length of the value: {output}"
            );
            assert!(
                !output.contains(PATH_SECRET),
                "{name}: the warning must not print the value: {output}"
            );
        }

        let quiet: [(&str, Edit); 6] = [
            ("a plain forward", |_| {}),
            ("a redirect", |front| {
                front.redirect = Some(RedirectPolicy::Permanent as i32)
            }),
            ("a redirect without a cluster", |front| {
                front.cluster_id = None;
                front.redirect = Some(RedirectPolicy::Permanent as i32);
            }),
            ("a value written with its query", |front| {
                front.cluster_id = None;
                front.path = CommandPathRule::equals("/guarded?token=1");
            }),
            ("the path-only kind", |front| {
                front.cluster_id = None;
                front.path = CommandPathRule::equals_path(PATH_SECRET);
            }),
            ("a prefix", |front| {
                front.cluster_id = None;
                front.path = CommandPathRule::prefix(PATH_SECRET);
            }),
        ];
        for (name, edit) in quiet {
            let output = added(edit);
            assert!(
                !output.contains(WARNING),
                "{name} is not reported: {output}"
            );
        }
    }

    /// Every branch of an alternation in a regex hostname SEGMENT is
    /// anchored, not just the first and the last.
    ///
    /// This test is the INVERSION of the test formerly named
    /// `an_alternating_regex_hostname_segment_is_still_anchored_at_one_end_only`
    /// — a name no longer in the tree, this one having replaced it —
    /// which pinned the defect so that closing it would be "a deliberate
    /// change, not a silent one" and asked, in its own comment, to be
    /// inverted rather than deleted when the fix landed. This is that
    /// deliberate change (sozu#1356), and the old name is kept here so the
    /// behaviour change leaves a trace.
    ///
    /// `pattern_trie.rs`'s `anchored_segment` now builds
    /// `\A(?:{s})\z`. Ungrouped, `|` binds looser than concatenation, so
    /// `\Aa|b\z` parsed as `(\Aa)|(b\z)`: a label merely STARTING with `a`
    /// or merely ENDING with `b` reached the frontend.
    ///
    /// Two branches cannot show what this test claims, because with two
    /// branches "first and last" is every branch there is. The three-branch
    /// case below has a MIDDLE branch, which ungrouped keeps NEITHER anchor
    /// and matches as a bare substring anywhere in the label — strictly
    /// worse than the half-anchored ends.
    ///
    /// To SEE THIS RED: drop the group in `pattern_trie.rs`'s
    /// `anchored_segment` — build `format!("\\A{segment}\\z")`, the form
    /// this tree carried up to 2.2.1, and relax the `debug_assert!` beside it,
    /// which in a debug build fires first. `a.example.com` still resolves,
    /// and the `axx.example.com` assertion fails with
    /// `left: Some("ALTERNATION"), right: None`.
    #[test]
    fn an_alternating_regex_hostname_segment_is_anchored_on_every_branch() {
        let resolve_with = |pattern: &[u8], hostname: &str| {
            let mut router = Router::new();
            assert!(router.add_tree_rule(
                pattern,
                &PathRule::Prefix("/".to_owned()),
                &MethodRule::new(Some("GET".to_owned())),
                &Route::ClusterId("ALTERNATION".into()),
            ));
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        // Two branches: each one keeps BOTH anchors now.
        assert_eq!(
            resolve_with(b"/a|b/.example.com", "a.example.com").as_deref(),
            Some("ALTERNATION"),
            "the segment must still match what it was written for",
        );
        assert_eq!(
            resolve_with(b"/a|b/.example.com", "b.example.com").as_deref(),
            Some("ALTERNATION"),
            "and the other branch too",
        );
        assert_eq!(
            resolve_with(b"/a|b/.example.com", "axx.example.com"),
            None,
            "the first branch must be anchored at its END too",
        );
        assert_eq!(
            resolve_with(b"/a|b/.example.com", "xxb.example.com"),
            None,
            "the last branch must be anchored at its START too",
        );
        assert_eq!(
            resolve_with(b"/a|b/.example.com", "xx.example.com"),
            None,
            "a label matching neither branch must still miss",
        );

        // Three branches. `zzbzz` is the case two branches cannot express:
        // ungrouped, the MIDDLE branch carries no anchor at either end, so
        // the bare label `b` matches in the middle of any label at all.
        for whole in ["a.example.com", "b.example.com", "c.example.com"] {
            assert_eq!(
                resolve_with(b"/a|b|c/.example.com", whole).as_deref(),
                Some("ALTERNATION"),
                "{whole} is a whole-label match for one branch and must route",
            );
        }
        for leak in [
            "axx.example.com",
            "xxc.example.com",
            "zzbzz.example.com",
            "bzz.example.com",
            "zzb.example.com",
        ] {
            assert_eq!(
                resolve_with(b"/a|b|c/.example.com", leak),
                None,
                "{leak} matches no branch WHOLE and must not route",
            );
        }

        // The control for all of the above, built by hand against the
        // `regex` crate rather than through the trie: the UNGROUPED wrapper
        // — the form this tree carried up to 2.2.1 — leaves the middle
        // branch anchored at neither end. No mutation of `anchored_segment`
        // can move this assertion, which is the point: it measures why the
        // group is there.
        let two = Regex::new("\\Aa|b\\z").expect("the ungrouped wrapper compiles");
        for anywhere in ["axx", "xxb"] {
            assert!(
                two.is_match(anywhere.as_bytes()),
                "{} leaks on {anywhere}",
                two.as_str(),
            );
        }
        let ungrouped = Regex::new("\\Aa|b|c\\z").expect("the ungrouped wrapper compiles");
        for anywhere in ["axx", "zzbzz", "bzz", "zzb", "xxc"] {
            assert!(
                ungrouped.is_match(anywhere.as_bytes()),
                "{} leaks on {anywhere}",
                ungrouped.as_str(),
            );
        }
        let grouped = Regex::new("\\A(?:a|b|c)\\z").expect("the grouped wrapper compiles");
        for anywhere in ["axx", "zzbzz", "bzz", "zzb", "xxc"] {
            assert!(
                !grouped.is_match(anywhere.as_bytes()),
                "{} must refuse {anywhere}",
                grouped.as_str(),
            );
        }
    }

    /// Declare one regex hostname frontend the way a configured frontend
    /// declares it — through `Router::add_http_front`, so the hostname goes
    /// through `DomainRule::from_str` and `convert_regex_domain_rule` — and
    /// resolve `hostname`.
    ///
    /// `position` picks the code path, and the two are genuinely different
    /// code: `Pre`/`Post` match the WHOLE host against the single regex
    /// `convert_regex_domain_rule` assembles, while `Tree` matches label by
    /// label against `pattern_trie`'s per-segment regexes.
    fn regex_host_routes(position: RulePosition, pattern: &str, hostname: &str) -> Option<String> {
        let mut front = test_http_frontend();
        front.hostname = pattern.to_owned();
        front.position = position;
        front.cluster_id = Some("REGEX-HOST".into());
        let mut router = Router::new();
        router
            .add_http_front(&front)
            .unwrap_or_else(|error| panic!("the regex hostname {pattern:?} must build: {error}"));
        router
            .lookup(hostname, "/", &Method::Get)
            .ok()
            .and_then(|result| result.cluster_id)
            .map(|cluster_id| cluster_id.to_string())
    }

    /// The companion of
    /// `an_alternating_regex_hostname_segment_is_anchored_on_every_branch`
    /// for the OTHER hostname code path: a pre/post rule never touches the
    /// trie, it matches the whole host against the single regex
    /// `convert_regex_domain_rule` assembles, and that assembly carried the
    /// same ungrouped `\A` … `\z` (sozu#1356).
    ///
    /// The exact assembled pattern is asserted, so "grouped" is pinned and
    /// not merely implied by the routing verdicts.
    ///
    /// Two branches cannot show what this test claims — with two branches
    /// "first and last" is every branch. The three-branch case has a MIDDLE
    /// branch, which ungrouped keeps NEITHER anchor: it is a bare `b`,
    /// matching any hostname on earth that contains a `b`, including one on
    /// a different registrable domain entirely.
    ///
    /// To SEE THIS RED: drop the group in `convert_regex_domain_rule` —
    /// replace the `push_str`/`push` calls in the `/` arm with the single
    /// `result.push_str(r)` this tree carried up to 2.2.1. The
    /// `axx.example.com` row then fails with
    /// `left: Some("REGEX-HOST"), right: None`, and the exact-pattern
    /// assertion below it with
    /// `left: "\\Aa|b|c\\.example\\.com\\z", right: "\\A(?:a|b|c)\\.example\\.com\\z"`.
    #[test]
    fn every_branch_of_an_alternating_regex_hostname_rule_is_anchored() {
        for position in [RulePosition::Pre, RulePosition::Post] {
            for whole in ["a.example.com", "b.example.com", "c.example.com"] {
                assert_eq!(
                    regex_host_routes(position, "/a|b|c/.example.com", whole).as_deref(),
                    Some("REGEX-HOST"),
                    "{position:?}: {whole} is a whole-host match for one branch and must route",
                );
            }
            for leak in [
                "axx.example.com",
                "xxc.example.com",
                "zzbzz.example.com",
                "b.example.com.evil.org",
                "zzbzz.evil.org",
            ] {
                assert_eq!(
                    regex_host_routes(position, "/a|b|c/.example.com", leak),
                    None,
                    "{position:?}: {leak} matches no branch WHOLE and must not route",
                );
            }
        }

        // The exact assembled pattern, so "grouped" is asserted and not
        // merely implied by the routing verdicts above.
        assert_eq!(
            convert_regex_domain_rule("/a|b|c/.example.com")
                .expect("an alternating hostname segment must convert"),
            "\\A(?:a|b|c)\\.example\\.com\\z",
            "each regex segment must be wrapped in a NON-capturing group",
        );

        // The control, built by hand against the `regex` crate rather than
        // through `convert_regex_domain_rule`: the UNGROUPED assembly — the
        // form this tree carried up to 2.2.1 — parses as
        // `(\Aa)|(b)|(c\.example\.com\z)`. The middle branch is a bare `b`,
        // so it matches a host on an unrelated registrable domain. No
        // mutation of `convert_regex_domain_rule` can move these
        // assertions, which is the point: they measure why the group is
        // there.
        for (assembly, leaks) in [
            (
                "\\Aa|b|c\\.example\\.com\\z",
                &[
                    "axx.example.com",
                    "zzbzz.example.com",
                    "b.example.com.evil.org",
                    "zzbzz.evil.org",
                ][..],
            ),
            (
                "\\Aapi|admin\\.example\\.com\\z",
                &["apifoo.example.com", "xadmin.example.com"][..],
            ),
        ] {
            let ungrouped = Regex::new(assembly).expect("the ungrouped assembly compiles");
            for anywhere in leaks {
                assert!(
                    ungrouped.is_match(anywhere.as_bytes()),
                    "{} leaks on {anywhere}",
                    ungrouped.as_str(),
                );
            }
        }

        // `doc/configure.md`'s own worked example, asserted here because it
        // is written there as a measurement: the frontend
        // `/api|admin/.example.com` used to also serve `apifoo.example.com`
        // and `xadmin.example.com`, and the remediation the same paragraph
        // gives has to keep working.
        for (pattern, hostname, must_route) in [
            ("/api|admin/.example.com", "api.example.com", true),
            ("/api|admin/.example.com", "admin.example.com", true),
            ("/api|admin/.example.com", "apifoo.example.com", false),
            ("/api|admin/.example.com", "xadmin.example.com", false),
            ("/api.*|.*admin/.example.com", "api.example.com", true),
            ("/api.*|.*admin/.example.com", "admin.example.com", true),
            ("/api.*|.*admin/.example.com", "apifoo.example.com", true),
            ("/api.*|.*admin/.example.com", "xadmin.example.com", true),
        ] {
            assert_eq!(
                regex_host_routes(RulePosition::Pre, pattern, hostname).is_some(),
                must_route,
                "hostname regex {pattern:?} against {hostname:?}",
            );
        }

        // `captures_len` must be untouched by the wrapping — see
        // `a_host_capture_rewrite_resolves_to_the_operators_own_group` for
        // the consequence when it is not.
        let compiled = |pattern: &str| {
            Regex::new(&convert_regex_domain_rule(pattern).expect("the hostname must convert"))
                .expect("the assembled hostname regex must compile")
        };
        assert_eq!(
            compiled("/a|b|c/.example.com").captures_len(),
            1,
            "a pattern with no operator group must stay at the implicit group 0 alone",
        );
        assert_eq!(
            compiled("/cdn([0-9]+)/.example.com").captures_len(),
            2,
            "the operator's own group must stay at index 1",
        );
    }

    /// A `*` label in a hostname that ALSO carries a regex segment means two
    /// different things depending on the rule position, and
    /// `doc/configure.md` § "Regex hostname segments" now carries the table
    /// this test asserts.
    ///
    /// On the trie a `*` label is the ordinary single-label wildcard: the
    /// trie splits on `.` and `TrieNode` stores it in its `wildcard` slot,
    /// untouched by anything here. On `Pre`/`Post` the whole host is matched
    /// by the single pattern `convert_regex_domain_rule` assembles, where the
    /// `*` is now a LITERAL — the sozu#1356 escaping. Up to and including
    /// 2.2.1 it was neither: an unescaped `*` was a regex quantifier over the
    /// preceding atom, which for a leftmost label is the opening `\A`, so the
    /// pattern was not anchored at its start and took any host ending in
    /// `.x.example.com` at any depth.
    ///
    /// The remediation the section gives for `Pre`/`Post` is asserted too,
    /// because a documented remediation that does not work is worse than
    /// none.
    ///
    /// To SEE THIS RED: drop the escaping in the literal arm of
    /// `convert_regex_domain_rule` — push `&label` instead of
    /// `&regex::escape(&label)`. The `Pre` row for `zz.x.example.com` then
    /// routes and fails with `left: true, right: false`. (That mutation also reddens
    /// `a_literal_hostname_label_is_escaped_and_cannot_become_a_pattern` and
    /// `convert_regex`.)
    #[test]
    fn a_star_label_is_a_wildcard_on_the_trie_and_a_literal_on_pre_and_post() {
        // The table in `doc/configure.md`, both rows, all three positions.
        for (position, host, must_route) in [
            (RulePosition::Tree, "zz.x.example.com", true),
            (RulePosition::Tree, "*.x.example.com", true),
            (RulePosition::Pre, "zz.x.example.com", false),
            (RulePosition::Pre, "*.x.example.com", true),
            (RulePosition::Post, "zz.x.example.com", false),
            (RulePosition::Post, "*.x.example.com", true),
        ] {
            assert_eq!(
                regex_host_routes(position, "*./x/.example.com", host).is_some(),
                must_route,
                "{position:?}: `*./x/.example.com` against {host:?}",
            );
        }

        // Common to every position, and the reason the trie row is a
        // wildcard and not a free-for-all: `*` is ONE label.
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            for miss in ["x.example.com", "a.b.x.example.com"] {
                assert_eq!(
                    regex_host_routes(position, "*./x/.example.com", miss),
                    None,
                    "{position:?}: a `*` label is exactly one label, so {miss:?} misses",
                );
            }
        }

        // What 2.2.1 did on `Pre`/`Post`, built by hand against the crate:
        // `\A*` repeats a zero-width assertion, so the pattern was not
        // anchored at its start. No mutation of the escaping can move this.
        let quantified =
            Regex::new("\\A*\\.(?:x)\\.example\\.com\\z").expect("the raw assembly compiles");
        for anywhere in [
            "evil.attacker.x.example.com",
            "anything.at.all.x.example.com",
            "zzz.x.example.com",
        ] {
            assert!(
                quantified.is_match(anywhere.as_bytes()),
                "{} took {anywhere} at any depth",
                quantified.as_str(),
            );
        }
        assert!(
            !quantified.is_match(b"x.example.com"),
            "{} still required a leading label",
            quantified.as_str(),
        );

        // The remediation `doc/configure.md` gives for `Pre`/`Post`: a regex
        // segment spelling the single label out.
        for position in [RulePosition::Pre, RulePosition::Post] {
            for (host, must_route) in [
                ("zz.x.example.com", true),
                ("*.x.example.com", true),
                ("a.b.x.example.com", false),
                ("x.example.com", false),
            ] {
                assert_eq!(
                    regex_host_routes(position, "/[^.]*/./x/.example.com", host).is_some(),
                    must_route,
                    "{position:?}: the documented `Pre`/`Post` remediation against {host:?}",
                );
            }
        }
    }

    /// sozu#633: `hostname = "*"` with `position = "POST"` is the catch-all
    /// `doc/configure.md` documents — `DomainRule::Any`, which matches every
    /// host, an IP literal or a single-label name included — while the same
    /// `*` on the trie (the default position) is the one-label wildcard and
    /// matches only a single-label host. The last block pins that a `Post`
    /// rule is consulted only once the trie matched nothing.
    ///
    /// To SEE THIS RED: in `DomainRule::from_str`, change the `s == "*"`
    /// test to `s == "**"`. A bare `*` then falls through to the literal
    /// arm, and the `127.0.0.1` row fails with `left: None, right:
    /// Some("REGEX-HOST")`.
    #[test]
    fn a_bare_star_hostname_is_a_catch_all_on_post_and_one_label_on_the_trie() {
        for host in [
            "127.0.0.1",
            "localhost",
            "penguin.linux.test",
            "10.0.0.7",
            "www.example.com",
        ] {
            assert_eq!(
                regex_host_routes(RulePosition::Post, "*", host).as_deref(),
                Some("REGEX-HOST"),
                "Post: `*` is the catch-all and must route {host:?}",
            );
        }

        for (host, must_route) in [
            ("localhost", true),
            ("127.0.0.1", false),
            ("penguin.linux.test", false),
            ("www.example.com", false),
        ] {
            assert_eq!(
                regex_host_routes(RulePosition::Tree, "*", host).is_some(),
                must_route,
                "Tree: `*` is exactly one label, against {host:?}",
            );
        }

        let mut router = Router::new();
        for (hostname, position, cluster_id) in [
            ("*", RulePosition::Post, "CATCH-ALL"),
            ("www.example.com", RulePosition::Tree, "EXAMPLE"),
        ] {
            let mut front = test_http_frontend();
            front.hostname = hostname.to_owned();
            front.position = position;
            front.cluster_id = Some(cluster_id.into());
            router
                .add_http_front(&front)
                .unwrap_or_else(|error| panic!("{hostname:?} must build: {error}"));
        }
        for (host, expected) in [
            ("www.example.com", "EXAMPLE"),
            ("127.0.0.1", "CATCH-ALL"),
            ("api.example.com", "CATCH-ALL"),
        ] {
            assert_eq!(
                router
                    .lookup(host, "/", &Method::Get)
                    .ok()
                    .and_then(|result| result.cluster_id)
                    .as_deref(),
                Some(expected),
                "a `Post` catch-all answers only what the trie did not: {host:?}",
            );
        }
    }

    /// A `.*` inside a regex segment does not stop at the label boundary, and
    /// where it stops depends on the rule POSITION — the two hostname paths
    /// genuinely differ here. A trie rule matches each segment against one
    /// label, so `.*` cannot leave it. A `Pre`/`Post` rule is matched by the
    /// single whole-host pattern `convert_regex_domain_rule` assembles, in
    /// which `.` matches the `.` separator like any other character.
    ///
    /// Pre-existing and NOT introduced by the anchoring, but
    /// `doc/configure.md` walks operators into it: the remediation it gives
    /// for the narrowing is exactly a `.*`. The section now names the
    /// divergence and recommends `[^.]*` on `Pre`/`Post`, so all three
    /// measurements it makes are pinned here.
    ///
    /// To SEE THIS RED: escape the REGEX-segment arm of
    /// `convert_regex_domain_rule` as well as the literal arm — push
    /// `&regex::escape(r)` in the `/` arm too. Every `Pre` row then goes
    /// false, starting with `api.example.com`, because the segment stops
    /// being a pattern at all.
    #[test]
    fn a_wildcard_in_a_hostname_segment_crosses_labels_on_pre_and_post_only() {
        // Trie: one segment, one label. `.*` cannot escape the label.
        for (hostname, must_route) in [
            ("api.example.com", true),
            ("admin.example.com", true),
            ("apifoo.example.com", true),
            ("api.foo.example.com", false),
            ("zz.admin.example.com", false),
        ] {
            assert_eq!(
                regex_host_routes(RulePosition::Tree, "/api.*|.*admin/.example.com", hostname)
                    .is_some(),
                must_route,
                "trie rule `/api.*|.*admin/` against {hostname:?}",
            );
        }

        // Pre/Post: one whole-host pattern, in which `.` matches the
        // separator. The same rule reaches subdomains the operator did not
        // write. This is the clause `doc/configure.md` now carries.
        for position in [RulePosition::Pre, RulePosition::Post] {
            for hostname in [
                "api.example.com",
                "admin.example.com",
                "apifoo.example.com",
                "api.foo.example.com",
                "zz.admin.example.com",
            ] {
                assert!(
                    regex_host_routes(position, "/api.*|.*admin/.example.com", hostname).is_some(),
                    "{position:?}: `.*` spans the label separator, so {hostname:?} routes",
                );
            }
        }

        // ... and the remediation that section recommends for `Pre`/`Post`.
        for position in [RulePosition::Pre, RulePosition::Post] {
            for (hostname, must_route) in [
                ("api.example.com", true),
                ("admin.example.com", true),
                ("apifoo.example.com", true),
                ("xadmin.example.com", true),
                ("api.foo.example.com", false),
                ("zz.admin.example.com", false),
            ] {
                assert_eq!(
                    regex_host_routes(position, "/api[^.]*|[^.]*admin/.example.com", hostname,)
                        .is_some(),
                    must_route,
                    "{position:?}: `[^.]*` spells the boundary out, {hostname:?}",
                );
            }
        }
    }

    /// The LITERAL-label arm of `convert_regex_domain_rule` split the anchors
    /// exactly as the regex-segment arm did, one `else` away from it: a label
    /// the operator never wrapped in slashes was pushed verbatim into the
    /// assembly, so a `|` in it was a live alternation. Measured on the tree
    /// as it stood, `/a/.x|y.com` assembled to `\A(?:a)\.x|y\.com\z` —
    /// `(\A(?:a)\.x)|(y\.com\z)` — and matched `a.xZZZ` and `ZZZy.com`.
    ///
    /// The fix is `regex::escape`, not a group. A literal label is a literal,
    /// so grouping would confine the alternation while leaving `+`, `?`, `*`,
    /// `^` and `$` live inside the same arm — `b+c` matching `bbbc` is the
    /// same defect with a different operator. Escaping is a no-op in matching
    /// behaviour for every label a real hostname can carry: an LDH label is
    /// `[A-Za-z0-9-]`, `escape` touches only the `-`, and `\-` is `-` outside
    /// a character class. That parity is asserted below rather than asserted
    /// of the hostname grammar in the abstract.
    ///
    /// To SEE THIS RED: drop the escaping in the literal arm of
    /// `convert_regex_domain_rule` — push `&label` instead of
    /// `&regex::escape(&label)`. The `a.xZZZ` row then fails with
    /// `left: true, right: false`. That mutation reddens THREE tests, not
    /// just this one: `convert_regex`'s two `*` rows go back to the
    /// unescaped spelling, and
    /// `a_star_label_is_a_wildcard_on_the_trie_and_a_literal_on_pre_and_post`
    /// loses the `Pre`/`Post` half of its table.
    #[test]
    fn a_literal_hostname_label_is_escaped_and_cannot_become_a_pattern() {
        // The three routing verdicts the defect turned on, through the
        // frontend surface that carries it.
        for (hostname, must_route) in [("a.x|y.com", true), ("a.xZZZ", false), ("ZZZy.com", false)]
        {
            assert_eq!(
                regex_host_routes(RulePosition::Pre, "/a/.x|y.com", hostname).is_some(),
                must_route,
                "literal label `x|y` against {hostname:?}",
            );
        }
        assert_eq!(
            convert_regex_domain_rule("/a/.x|y.com").expect("the hostname must convert"),
            "\\A(?:a)\\.x\\|y\\.com\\z",
            "a literal label must be escaped, not grouped and not pushed raw",
        );

        // The control, built by hand: the UNESCAPED assembly is what leaked.
        // No mutation of `convert_regex_domain_rule` can move this.
        let unescaped = Regex::new("\\A(?:a)\\.x|y\\.com\\z").expect("the raw assembly compiles");
        for anywhere in ["a.xZZZ", "ZZZy.com"] {
            assert!(
                unescaped.is_match(anywhere.as_bytes()),
                "{} leaks on {anywhere}",
                unescaped.as_str(),
            );
        }

        // Escaping must be inert for every label a hostname can actually
        // carry. `-` is the only LDH byte `regex::escape` touches, and `\-`
        // is `-` outside a character class.
        assert_eq!(
            convert_regex_domain_rule("/a/.my-host01.example.com")
                .expect("an LDH hostname must convert"),
            "\\A(?:a)\\.my\\-host01\\.example\\.com\\z",
            "escape only adds a backslash before the `-`",
        );
        for (hostname, must_route) in [
            ("a.my-host01.example.com", true),
            ("a.myXhost01.example.com", false),
            ("a.my-host01.example.comZZZ", false),
        ] {
            assert_eq!(
                regex_host_routes(RulePosition::Pre, "/a/.my-host01.example.com", hostname)
                    .is_some(),
                must_route,
                "escaped LDH label against {hostname:?}",
            );
        }

        // Grouping instead of escaping would have closed the `|` only. This
        // is why the arms are treated differently, measured rather than
        // argued: the same three quantifiers stay live under a group.
        let grouped_not_escaped =
            Regex::new("\\A(?:a)\\.(?:b+c)\\.com\\z").expect("the grouped assembly compiles");
        assert!(
            grouped_not_escaped.is_match(b"a.bbbc.com"),
            "{} still repeats the literal `b`",
            grouped_not_escaped.as_str(),
        );
        for (hostname, must_route) in [("a.b+c.com", true), ("a.bbbc.com", false)] {
            assert_eq!(
                regex_host_routes(RulePosition::Pre, "/a/.b+c.com", hostname).is_some(),
                must_route,
                "escaped literal label `b+c` against {hostname:?}",
            );
        }

        // Two deliberate behaviour changes, both narrowing, both stated in
        // `convert_regex_domain_rule`'s doc comment.
        //
        // (1) A literal `*` label was a quantifier over the preceding atom.
        // `\A*` repeats a zero-width assertion, which matches empty at any
        // offset, so the pattern was not anchored at its start at all.
        let star_unescaped =
            Regex::new("\\A*\\.(?:x)\\.example\\.com\\z").expect("the raw assembly compiles");
        assert!(
            star_unescaped.is_match(b"evil.attacker.x.example.com"),
            "{} is not anchored at its start",
            star_unescaped.as_str(),
        );
        assert_eq!(
            regex_host_routes(
                RulePosition::Pre,
                "*./x/.example.com",
                "evil.attacker.x.example.com",
            ),
            None,
            "a literal `*` label must no longer leave the pattern unanchored",
        );
        assert_eq!(
            regex_host_routes(RulePosition::Pre, "*./x/.example.com", "*.x.example.com").as_deref(),
            Some("REGEX-HOST"),
            "it matches the literal label the operator wrote, and only that",
        );

        // (2) A literal label carrying an unbalanced `(` or `[` made the
        // assembly fail to compile and the frontend was REJECTED. It is now
        // accepted and matches exactly the host that was typed. Assembled at
        // run time because the unbalanced literal is the point.
        for bracket in ["(", "["] {
            let hostname = format!("/a/.b{bracket}c.com");
            assert!(
                convert_regex_domain_rule(&hostname).is_some(),
                "{hostname} must convert",
            );
            assert_eq!(
                regex_host_routes(RulePosition::Pre, &hostname, &format!("a.b{bracket}c.com"))
                    .as_deref(),
                Some("REGEX-HOST"),
                "{hostname} must match the literal host it spells",
            );
            assert_eq!(
                regex_host_routes(RulePosition::Pre, &hostname, "a.bc.com"),
                None,
                "{hostname} must match nothing else",
            );
        }
    }

    /// `$HOST[n]` rewrite indices are read from `caps.iter().skip(1)` with
    /// the buffer sized by `captures_len()`, so the anchoring wrapper has to
    /// be NON-capturing: a capturing `(` … `)` shifts every index by one and
    /// silently rewrites traffic to the wrong target — a wrong `Host` header
    /// and a wrong backend, with nothing in the configuration to show for it.
    ///
    /// Both hostname code paths are asserted, because they read the capture
    /// from two DIFFERENT regexes that have to agree: a pre/post rule reads
    /// the whole-host regex `convert_regex_domain_rule` assembles
    /// (`RouteResult::new_no_trie`), a tree rule reads `pattern_trie`'s
    /// per-segment regex (`RouteResult::new_with_trie`) — while
    /// `capture_cap_host`, which bounds the template, is taken from the
    /// whole-host one in BOTH cases.
    ///
    /// To SEE THIS RED: make either wrapper capturing — `result.push_str("(")`
    /// instead of `"(?:"` in `convert_regex_domain_rule`, or
    /// `format!("\\A({segment})\\z")` in `pattern_trie.rs`'s
    /// `anchored_segment`. `$HOST[1]` then resolves to the whole segment
    /// `cdn42` instead of the operator's own group `42`, failing with
    /// `left: Some("cdn42.internal"), right: Some("42.internal")`.
    #[test]
    fn a_host_capture_rewrite_resolves_to_the_operators_own_group() {
        let rewritten_host = |position: RulePosition, template: &str, hostname: &str| {
            let mut front = test_http_frontend();
            front.hostname = "/cdn([0-9]+)/.example.com".to_owned();
            front.position = position;
            front.rewrite_host = Some(template.to_owned());
            let mut router = Router::new();
            router
                .add_http_front(&front)
                .unwrap_or_else(|error| panic!("{position:?} frontend must build: {error}"));
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.rewritten_host)
        };

        for position in [RulePosition::Pre, RulePosition::Post, RulePosition::Tree] {
            assert_eq!(
                rewritten_host(position, "$HOST[1].internal", "cdn42.example.com").as_deref(),
                Some("42.internal"),
                "{position:?}: $HOST[1] must be the operator's own group, not the wrapper's",
            );
            assert_eq!(
                rewritten_host(position, "$HOST[0]", "cdn42.example.com").as_deref(),
                Some("cdn42.example.com"),
                "{position:?}: $HOST[0] is the whole hostname",
            );
        }

        // The cap itself. `captures_len()` is 2, so index 2 does not exist
        // and the frontend must be refused loudly at registration rather
        // than rewriting to an empty string. A capturing wrapper would make
        // this index legal — which is exactly how a shifted index reaches
        // production unnoticed.
        let mut front = test_http_frontend();
        front.hostname = "/cdn([0-9]+)/.example.com".to_owned();
        front.rewrite_host = Some("$HOST[2]".to_owned());
        assert!(
            matches!(
                Router::new().add_http_front(&front),
                Err(RouterError::InvalidHostRewrite(_)),
            ),
            "a $HOST index past captures_len must be refused at registration",
        );
    }

    /// The shape a rewritten host must have: `host[:port]`, where `host` is
    /// labels of ASCII letters, digits, `-` and `_` separated by single dots
    /// (one trailing dot allowed, at most 253 bytes without it) or a bracketed
    /// IPv6 literal, and `port` is 1 to 5 digits valued 1..=65535. Every value
    /// a `rewrite_host` in the tree or the documentation produces is accepted.
    ///
    /// To SEE THIS RED: make `check_rewritten_host` return `Ok(())` at once.
    #[test]
    fn a_rewritten_host_must_be_a_name_or_an_ipv6_literal_with_an_optional_port() {
        use RewrittenHostRefusal::{InvalidPort, NotAHostname, TooLong};
        let longest = format!("{}.{}", "a".repeat(126), "b".repeat(126));
        assert_eq!(longest.len(), MAX_REWRITTEN_HOST_NAME_LENGTH);
        let too_long = format!("{longest}c");
        for (host, refusal) in [
            // Userinfo, path, query, fragment, space, percent-encoding.
            ("a@b", NotAHostname),
            ("a@evil.example/x.internal", NotAHostname),
            ("a/b", NotAHostname),
            ("evil.example/.internal", NotAHostname),
            ("a?b", NotAHostname),
            ("evil.example?.internal", NotAHostname),
            ("a#b", NotAHostname),
            ("a b", NotAHostname),
            ("a%2Fb", NotAHostname),
            ("a\\b", NotAHostname),
            ("a\"b", NotAHostname),
            ("<x>.internal", NotAHostname),
            ("\u{e9}.internal", NotAHostname),
            ("a\rb", NotAHostname),
            // Empty, empty labels, a lone or doubled dot.
            ("", NotAHostname),
            (".", NotAHostname),
            ("a..b", NotAHostname),
            (".a", NotAHostname),
            ("a..", NotAHostname),
            (":80", NotAHostname),
            // Bracketed literals that are not IPv6 addresses.
            ("[::1", NotAHostname),
            ("[]", NotAHostname),
            ("[::g]", NotAHostname),
            ("[::1%25eth0]", NotAHostname),
            ("[127.0.0.1]", NotAHostname),
            // An unbracketed IPv6 address: the name before its first `:` is
            // empty.
            ("::1", NotAHostname),
            // Ports.
            ("a:", InvalidPort),
            ("a:0", InvalidPort),
            ("a:65536", InvalidPort),
            ("a:100000", InvalidPort),
            ("a:1:2", InvalidPort),
            ("a:+1", InvalidPort),
            ("a:8080.internal", InvalidPort),
            ("[::1]:", InvalidPort),
            ("[::1]:0", InvalidPort),
            ("[::1]x", InvalidPort),
            ("[::1]]", InvalidPort),
            // Length, the trailing dot not counted.
            (too_long.as_str(), TooLong),
        ] {
            assert_eq!(
                check_rewritten_host(host),
                Err(refusal),
                "{host:?} must be refused as {refusal:?}",
            );
        }
        let longest_rooted = format!("{longest}.");
        for host in [
            "backend.local",
            "new.example.com",
            "internal.example.com",
            "internal.test",
            "backend.internal",
            "backend.example.com",
            "42.internal",
            "cdn42.example.com",
            "x-9-1",
            "tenant1.internal",
            "a",
            "a_b.internal",
            "a.internal.",
            "-a.internal",
            "Backend.Internal",
            "127.0.0.1",
            "a:1",
            "a:65535",
            "a:08080",
            "backend.internal:8080",
            "[::1]",
            "[::1]:8080",
            "[2001:db8::1]:443",
            "[::ffff:192.0.2.1]",
            longest.as_str(),
            longest_rooted.as_str(),
        ] {
            assert_eq!(
                check_rewritten_host(host),
                Ok(()),
                "{host:?} must be accepted"
            );
        }
    }

    /// A `rewrite_host` with no placeholder that is not `host[:port]` still
    /// registers. Refusing it here would skip the frontend wherever
    /// `validate_frontend_request` (`crates/bin/src/command/requests.rs`) skips a
    /// refused one — the configuration file and a saved state — and its
    /// requests would fall to a broader frontend; registered, every request to
    /// it is answered 400 by `Router::route_from_request`
    /// (`crates/proto/src/protocol/mux/router.rs`). Literals that pass and templates
    /// register as before, and a deny frontend drops its rewrite.
    ///
    /// To SEE THIS RED: make `Frontend::new` return
    /// `RouterError::InvalidHostRewrite` for a literal `check_rewritten_host`
    /// refuses.
    #[test]
    fn a_literal_rewrite_host_that_is_not_a_host_still_registers() {
        let register = |rewrite_host: &str, redirect: Option<RedirectPolicy>| {
            let mut front = test_http_frontend();
            front.path = CommandPathRule::regex("/t/(.*)".to_owned());
            front.rewrite_host = Some(rewrite_host.to_owned());
            front.redirect = redirect.map(|policy| policy as i32);
            Router::new().add_http_front(&front)
        };
        for literal in [
            "a b",
            "a@evil.example",
            "evil.example/x",
            "a..b",
            "backend:0",
            "a:1:2",
        ] {
            assert!(
                check_rewritten_host(literal).is_err(),
                "{literal:?} must be a literal the request-time check refuses",
            );
            assert!(
                register(literal, None).is_ok(),
                "the literal {literal:?} must register, to be answered 400 per request",
            );
            assert!(
                register(literal, Some(RedirectPolicy::Unauthorized)).is_ok(),
                "a deny frontend drops {literal:?} with its rewrite and still registers",
            );
        }
        for template in [
            "backend.local",
            "new.example.com",
            "backend.internal:8080",
            "a_b.internal",
            "[::1]:8080",
            "$PATH[1].internal",
            "$PATH[1]",
            "$HOST[0].internal",
        ] {
            assert!(
                register(template, None).is_ok(),
                "{template:?} must register",
            );
        }
    }

    /// The warning a literal `rewrite_host` that is not a host raises when its
    /// frontend is added names the literal's length, never its bytes, and a
    /// `silent_close` frontend, which closes before the request-time check,
    /// raises none.
    ///
    /// To SEE THIS RED: log the literal itself in that warning in
    /// `Frontend::new`, or drop its `silent_close` condition.
    #[test]
    fn a_literal_rewrite_host_warning_names_its_length_not_its_bytes() {
        const LITERAL_SECRET: &str = "REWRITE_HOST_LITERAL_SECRET_SENTINEL";
        const WARNING: &str = "this literal rewrite_host is not host[:port]";

        let literal = format!("{LITERAL_SECRET} @evil.example");
        let literal_len = literal.len();
        let output = crate::capture_test_logs(move || {
            for redirect in [RedirectPolicy::Forward, RedirectPolicy::SilentClose] {
                let mut front = test_http_frontend();
                front.rewrite_host = Some(literal.clone());
                front.redirect = Some(redirect as i32);
                Router::new()
                    .add_http_front(&front)
                    .expect("a literal rewrite_host that is not a host must register");
            }
        });

        assert!(
            !output.contains(LITERAL_SECRET),
            "the literal rewrite_host warning leaked the literal: {output}"
        );
        assert!(
            output.contains(&format!("rewrite_host_bytes={literal_len}")),
            "the literal rewrite_host warning omitted its length: {output}"
        );
        assert_eq!(
            output.matches(WARNING).count(),
            1,
            "one warning for the forwarding frontend, none for the silent_close one: {output}"
        );
    }

    /// A tree lookup allocates nothing of its own: whatever host shape
    /// answers, the only heap work is building the [`RouteResult`] itself,
    /// which the control reproduces. The cluster id is not part of it: the
    /// result carries a handle on the legacy [`Route::ClusterId`] entry's
    /// reference-counted id, and so does the control.
    ///
    /// The three shapes cover every sink push the walk makes: a literal host
    /// records no segment, a wildcard host records one on its leaf, a regex
    /// host records one on the way down.
    ///
    /// TO SEE THIS RED: hand `lookup_with_path` a `Vec::with_capacity(16)`
    /// again in `Router::lookup`, one allocation per lookup on every shape;
    /// or build the legacy arm of `RouteResult::new_with_trie` from
    /// `ClusterId::from(&**id)` instead of `id.clone()`, one more.
    #[test]
    fn a_tree_lookup_allocates_nothing_past_its_route_result() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        let mut router = Router::new();
        for hostname in [
            "literal.example.com",
            "*.wildcard.example.com",
            "/api[0-9]+/.regex.example.com",
        ] {
            let mut front = test_http_frontend();
            front.hostname = hostname.to_owned();
            router
                .add_http_front(&front)
                .unwrap_or_else(|error| panic!("{hostname} must register: {error}"));
        }

        let cluster = ClusterId::from("cluster");
        let control = || {
            let before = allocations();
            let result = RouteResult::forward(black_box(&cluster).clone());
            let allocated = allocations() - before;
            drop(black_box(result));
            allocated
        };
        for host in [
            "literal.example.com",
            "foo.wildcard.example.com",
            "api42.regex.example.com",
        ] {
            // Warm-up: a regex builds its per-thread search cache on its
            // first match.
            drop(router.lookup(host, "/", &Method::Get));
            let before = allocations();
            let result = router.lookup(black_box(host), black_box("/"), &Method::Get);
            let allocated = allocations() - before;
            assert_eq!(
                result.ok().and_then(|result| result.cluster_id).as_deref(),
                Some("cluster"),
                "{host} must route to the test cluster",
            );
            assert_eq!(
                allocated,
                control(),
                "{host}: a tree lookup must allocate only its RouteResult",
            );
        }
    }

    /// A trie walk records every non-literal segment it matched, in walk
    /// order, and `RouteResult::new_with_trie` reads that record back in
    /// reverse to number the `$HOST[n]` captures. The record keeps its first
    /// 16 entries on the stack; this hostname has 20 regex segments, so four
    /// spill past them, and every one of the 20 must still reach the
    /// template in the same position.
    ///
    /// The walk runs from the rightmost label, so the spilled entries are
    /// the four LEFTMOST segments, `s1` to `s4`, and the reversed read has to
    /// cross from the spill into the inline array. The expected order is
    /// left to right, the order a pre/post rule reads its whole-host regex
    /// in (sozu#1595); `a_tree_rule_numbers_its_host_captures_like_a_pre_or_post_rule`
    /// holds the two positions against each other.
    #[test]
    fn a_host_capture_past_sixteen_trie_segments_keeps_every_segment() {
        const SEGMENTS: usize = 20;
        let hostname = format!(
            "{}.example.com",
            (1..=SEGMENTS)
                .map(|_| "/s([0-9]+)/")
                .collect::<Vec<_>>()
                .join(".")
        );
        let request = format!(
            "{}.example.com",
            (1..=SEGMENTS)
                .map(|segment| format!("s{segment}"))
                .collect::<Vec<_>>()
                .join(".")
        );
        let template = (1..=SEGMENTS)
            .map(|index| format!("$HOST[{index}]"))
            .collect::<Vec<_>>()
            .join("-");

        let mut front = test_http_frontend();
        front.hostname = hostname;
        front.position = RulePosition::Tree;
        front.rewrite_host = Some(template);
        let mut router = Router::new();
        router
            .add_http_front(&front)
            .unwrap_or_else(|error| panic!("the tree frontend must build: {error}"));

        let hostname_order = (1..=SEGMENTS)
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>()
            .join("-");
        assert_eq!(
            router
                .lookup(&request, "/", &Method::Get)
                .ok()
                .and_then(|result| result.rewritten_host),
            Some(hostname_order),
            "every trie segment, inline or spilled, must reach $HOST[n] in hostname order",
        );
    }

    /// The same hostname numbers its `$HOST[n]` captures the same way
    /// whichever position compiled it (sozu#1595). A pre/post rule reads
    /// one whole-host regex, so its groups come left to right; a tree rule
    /// matches one regex per label while the trie walks from the rightmost
    /// label, and `RouteResult::new_with_trie` renumbers them left to right.
    /// The second segment carries two groups, which keep their order inside
    /// the segment: reversing the flattened captures instead of the
    /// segments would be caught too.
    ///
    /// TO SEE THIS RED: drop the `.rev()` in `RouteResult::new_with_trie`;
    /// the tree rule then yields `x-9-1` where the pre/post rules yield
    /// `1-x-9`.
    #[test]
    fn a_tree_rule_numbers_its_host_captures_like_a_pre_or_post_rule() {
        let rewritten_host = |position: RulePosition| {
            let mut front = test_http_frontend();
            front.hostname = "/a([0-9]+)/./([a-z])([0-9])/.example.com".to_owned();
            front.position = position;
            front.rewrite_host = Some("$HOST[1]-$HOST[2]-$HOST[3]".to_owned());
            let mut router = Router::new();
            router
                .add_http_front(&front)
                .unwrap_or_else(|error| panic!("{position:?} frontend must build: {error}"));
            router
                .lookup("a1.x9.example.com", "/", &Method::Get)
                .ok()
                .and_then(|result| result.rewritten_host)
        };

        for position in [RulePosition::Pre, RulePosition::Post, RulePosition::Tree] {
            assert_eq!(
                rewritten_host(position).as_deref(),
                Some("1-x-9"),
                "{position:?}: $HOST[n] must number the captures left to right",
            );
        }
    }

    /// On the trie, `*` captures the leftmost label, whether it stands alone
    /// or beside regex labels, so `$HOST[n]` goes one capture further than the
    /// groups of the regexes. `Frontend::new` counted the captures of a pre or
    /// post rule, which reads `*` alone as any host and `*` beside a regex
    /// label as itself: it refused a template that named the last capture.
    /// Those two positions still have nothing to capture there.
    ///
    /// To SEE THIS RED: drop `star_on_the_trie` from `Frontend::new`.
    #[test]
    fn a_star_label_is_a_host_capture_on_the_trie_only() {
        let rewritten_host =
            |position: RulePosition, hostname: &str, template: &str, asked: &str| {
                let mut front = test_http_frontend();
                front.hostname = hostname.to_owned();
                front.position = position;
                front.rewrite_host = Some(template.to_owned());
                let mut router = Router::new();
                router.add_http_front(&front)?;
                Ok(router.lookup(asked, "/", &Method::Get)?.rewritten_host)
            };

        for (hostname, template, asked, expected, one_too_many) in [
            (
                "*",
                "$HOST[1].internal",
                "localhost",
                "localhost.internal",
                "$HOST[2]",
            ),
            (
                "*./app([0-9]+)/.example.com",
                "$HOST[2]-$HOST[1].internal",
                "blue.app7.example.com",
                "7-blue.internal",
                "$HOST[3]",
            ),
        ] {
            assert_eq!(
                rewritten_host(RulePosition::Tree, hostname, template, asked),
                Ok(Some(expected.to_owned())),
                "{hostname}: `*` is a capture on the trie",
            );
            for (position, template) in [
                (RulePosition::Tree, one_too_many),
                (RulePosition::Pre, template),
                (RulePosition::Post, template),
            ] {
                assert!(
                    matches!(
                        rewritten_host(position, hostname, template, asked),
                        Err(RouterError::InvalidHostRewrite(_)),
                    ),
                    "{position:?} {hostname}: {template} names a capture that does not exist",
                );
            }
        }
    }

    /// Grouping must not rescue a hostname the router rejects today. The
    /// wrapper supplies one `(` and one `)`, so an unbalanced segment can be
    /// balanced BY the wrapping — `a)(b` is not a regex, yet
    /// `\A(?:a)(b)\.example\.com\z` is, and it matches `ab.example.com`.
    /// Both hostname sites therefore compile the segment on its own before
    /// wrapping it, exactly as `PathRule::anchored_regex` does for a path.
    ///
    /// This covers that one direction. The converse is NOT guarded and is
    /// not asserted here: a segment that compiles bare can be rejected once
    /// wrapped. Such a hostname lands in `RouterError::InvalidDomain` at
    /// frontend registration, so it costs a loud rejection and not a
    /// mis-route.
    ///
    /// To SEE THIS RED: delete the `Regex::new(r).ok()?;` line in
    /// `convert_regex_domain_rule` — the first assertion then fails, the
    /// hostname builds, and `ab.example.com` routes. Delete the
    /// `Regex::new(segment).ok()?;` line in `pattern_trie.rs`'s
    /// `anchored_segment` instead and the `add_tree_rule` assertion fails.
    #[test]
    fn grouping_never_turns_a_rejected_hostname_regex_into_an_accepted_one() {
        // Assembled at run time rather than written as a literal because the
        // invalidity is the whole point and a literal invites a lint at the
        // `Regex::new` call site.
        let unbalanced = format!("/a{}b/.example.com", ")(");

        assert_eq!(
            convert_regex_domain_rule(&unbalanced),
            None,
            "{unbalanced} carries a segment that is not a regex on its own",
        );
        assert_eq!(
            unbalanced.parse::<DomainRule>(),
            Err(()),
            "{unbalanced} must not become a usable DomainRule",
        );
        assert!(
            !Router::new().add_tree_rule(
                unbalanced.as_bytes(),
                &PathRule::Prefix("/".to_owned()),
                &MethodRule::new(Some("GET".to_owned())),
                &Route::ClusterId("RESCUED".into()),
            ),
            "{unbalanced} must not be storable in the trie either",
        );

        // The hazard is real, not hypothetical: the wrapping alone turns it
        // into a live pattern matching a host the operator never wrote.
        let rescued = Regex::new(&format!("\\A(?:a{}b)\\.example\\.com\\z", ")("))
            .expect("the wrapping balances the segment");
        assert!(
            rescued.is_match(b"ab.example.com"),
            "{} is what the missing pre-validation would have built",
            rescued.as_str(),
        );
    }

    /// One level up from the path rules, two overlapping regex HOSTNAME
    /// segments follow the same first-declared-wins rule: a trie node holds
    /// its regex segments in an ordered list, the lookup takes the first
    /// that matches AND serves the request, and a new segment is appended.
    /// Both segments below serve this request, so the first declared
    /// answers;
    /// `a_hostname_segment_whose_rules_reject_the_method_falls_through_to_the_next`
    /// covers the case where it does not.
    ///
    /// To SEE THIS RED: in `TrieNode::lookup_recursive`
    /// (`router/pattern_trie.rs`), iterate the regex segments in reverse —
    /// `for (regexp, child) in self.regexps.iter().rev()`. The last declared
    /// segment then answers and both assertions below flip.
    #[test]
    fn the_first_declared_regex_hostname_segment_wins_over_a_later_overlapping_one() {
        // Both patterns match the segment `test4`.
        let numbered: &[u8] = b"/test[0-9]/.example.com";
        let any_suffixed: &[u8] = b"/[a-z]+[0-9]/.example.com";

        let declare = |first: &[u8], first_cluster: &str, second: &[u8], second_cluster: &str| {
            let mut router = Router::new();
            for (hostname, cluster) in [(first, first_cluster), (second, second_cluster)] {
                assert!(router.add_tree_rule(
                    hostname,
                    &PathRule::Prefix("/".to_owned()),
                    &MethodRule::new(Some("GET".to_owned())),
                    &Route::ClusterId(cluster.into()),
                ));
            }
            router
                .lookup("test4.example.com", "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            declare(numbered, "NUMBERED", any_suffixed, "ANY-SUFFIXED").as_deref(),
            Some("NUMBERED"),
            "the first-declared regex hostname segment must win",
        );
        assert_eq!(
            declare(any_suffixed, "ANY-SUFFIXED", numbered, "NUMBERED").as_deref(),
            Some("ANY-SUFFIXED"),
            "reversing the declaration order reverses the winner",
        );

        // The worked example in `doc/configure.md` promises `/test[0-9]/`
        // matches `test4` "and not testAB". `[0-9]` is a SINGLE digit and the
        // segment is `\A`-`\z` anchored, so `test44` and `xtest4` must miss
        // too — the anchoring is pinned generally by
        // `segment_regex_rejects_partial_matches`, this pins the doc's own
        // example.
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            numbered,
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("REGIONAL".into()),
        ));
        assert_eq!(
            router
                .lookup("test4.example.com", "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
                .as_deref(),
            Some("REGIONAL"),
        );
        for miss in [
            "testAB.example.com",
            "test44.example.com",
            "xtest4.example.com",
        ] {
            assert!(
                router.lookup(miss, "/", &Method::Get).is_err(),
                "{miss} must not match the single-digit anchored segment",
            );
        }
    }

    /// sozu#1351, shape one — the routing leak. An exact hostname added
    /// AFTER a regex segment that matches it used to attach its rule to
    /// the REGEX segment's leaf: `add_tree_rule` addresses the leaf
    /// through `domain_lookup_mut`, and that resolver walked a literal
    /// segment through the first regex segment matching it. The rule the
    /// operator wrote for `test4.example.com` was then served for every
    /// host `/test[0-9]/` matches, while `sozu frontend list` showed
    /// exactly what was typed.
    ///
    /// `TrieNode::lookup_mut` is key-addressed now: with
    /// `accept_wildcard: false` a literal key may not resolve into a
    /// non-literal entry (the guard `insert_sni_route` already documented
    /// for the wildcard slot, extended to the regex segments), so the add
    /// creates `test4.example.com`'s own node.
    ///
    /// To SEE THIS RED: in `TrieNode::lookup_mut`
    /// (`router/pattern_trie.rs`), drop the `accept_wildcard &&` guard in
    /// front of the `self.regexps` scan, so a literal segment resolves
    /// through a matching regex segment again. `test7` and `test9` then
    /// answer with EXACT-SPECIFIC.
    #[test]
    fn an_exact_host_added_after_a_matching_regex_segment_does_not_leak_to_the_family() {
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"/test[0-9]/.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(None),
            &Route::ClusterId("REGEX-FAMILY".into()),
        ));
        assert!(router.add_tree_rule(
            b"test4.example.com",
            &PathRule::Prefix("/only-for-test4".to_owned()),
            &MethodRule::new(None),
            &Route::ClusterId("EXACT-SPECIFIC".into()),
        ));

        let resolve = |hostname: &str, path: &str| {
            router
                .lookup(hostname, path, &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            resolve("test4.example.com", "/only-for-test4").as_deref(),
            Some("EXACT-SPECIFIC"),
            "the host the rule was written for must get it",
        );
        for leaked in ["test7.example.com", "test9.example.com"] {
            assert_eq!(
                resolve(leaked, "/only-for-test4").as_deref(),
                Some("REGEX-FAMILY"),
                "{leaked} must keep the family route and never reach the \
                 rule scoped to test4",
            );
        }
        assert_eq!(
            resolve("test4.example.com", "/").as_deref(),
            Some("REGEX-FAMILY"),
            "the exact node carries only /only-for-test4, so every other \
             path on that host falls through to the regex segment that \
             also claims it",
        );
    }

    /// sozu#1351 — the clearest statement of the same bug, and of its fix:
    /// declaring the exact host and the regex segment that matches it in
    /// either order must produce the SAME routing table. Before the fix
    /// the regex-first order attached the exact rule to the regex leaf
    /// (so `test7` answered with it and `test4/` answered at all), while
    /// the exact-first order built two separate nodes.
    ///
    /// To SEE THIS RED: same mutation as
    /// `an_exact_host_added_after_a_matching_regex_segment_does_not_leak_to_the_family`
    /// — drop the `accept_wildcard &&` guard in front of the
    /// `self.regexps` scan of `TrieNode::lookup_mut`. The two arrays then
    /// differ on `test4.example.com/` and on `test7.example.com`.
    #[test]
    fn hostname_routing_does_not_depend_on_declaration_order() {
        let exact: (&[u8], &str, &str) =
            (b"test4.example.com", "/only-for-test4", "EXACT-SPECIFIC");
        let regex: (&[u8], &str, &str) = (b"/test[0-9]/.example.com", "/", "REGEX-FAMILY");

        let routes = |declared: [(&[u8], &str, &str); 2]| {
            let mut router = Router::new();
            for (hostname, path, cluster) in declared {
                assert!(router.add_tree_rule(
                    hostname,
                    &PathRule::Prefix(path.to_owned()),
                    &MethodRule::new(None),
                    &Route::ClusterId(cluster.into()),
                ));
            }
            [
                ("test4.example.com", "/only-for-test4"),
                ("test4.example.com", "/"),
                ("test7.example.com", "/only-for-test4"),
                ("test9.example.com", "/"),
            ]
            .map(|(hostname, path)| {
                router
                    .lookup(hostname, path, &Method::Get)
                    .ok()
                    .and_then(|result| result.cluster_id)
            })
        };

        let regex_first = routes([regex, exact]);
        let exact_first = routes([exact, regex]);
        assert_eq!(
            regex_first, exact_first,
            "hostname resolution must not depend on the order the \
             frontends were added in",
        );
        assert_eq!(
            regex_first[0].as_deref(),
            Some("EXACT-SPECIFIC"),
            "and the order-independent answer is the exact host's own rule",
        );
        assert_eq!(
            regex_first[2].as_deref(),
            Some("REGEX-FAMILY"),
            "while a sibling of the regex family never sees it",
        );
    }

    /// Hostname precedence is most-specific-first: an exact name beats a
    /// regex segment, a regex segment beats the `*` wildcard. One
    /// assertion per transition, since `doc/configure.md` states the order
    /// in prose.
    ///
    /// Regex-over-wildcard is the half that changed: `lookup_with_path`
    /// used to consult the wildcard slot BEFORE the regex list whenever
    /// the leftmost label was reached, so `*` outranked the narrower
    /// pattern.
    ///
    /// To SEE THIS RED: in `TrieNode::lookup_recursive`
    /// (`router/pattern_trie.rs`), move the wildcard block above the
    /// `self.regexps` loop. The REGEX-over-WILDCARD assertions then answer
    /// WILDCARD.
    #[test]
    fn hostname_precedence_is_exact_then_regex_then_wildcard() {
        let exact: &[u8] = b"test4.example.com";
        let regex: &[u8] = b"/test[0-9]/.example.com";
        let wildcard: &[u8] = b"*.example.com";

        let declare = |hostnames: &[(&[u8], &str)]| {
            let mut router = Router::new();
            for (hostname, cluster) in hostnames {
                assert!(router.add_tree_rule(
                    hostname,
                    &PathRule::Prefix("/".to_owned()),
                    &MethodRule::new(None),
                    &Route::ClusterId((*cluster).into()),
                ));
            }
            router
                .lookup("test4.example.com", "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            declare(&[(regex, "REGEX"), (exact, "EXACT")]).as_deref(),
            Some("EXACT"),
            "an exact hostname outranks a regex segment that matches it",
        );
        assert_eq!(
            declare(&[(wildcard, "WILDCARD"), (exact, "EXACT")]).as_deref(),
            Some("EXACT"),
            "an exact hostname outranks the wildcard",
        );
        assert_eq!(
            declare(&[(wildcard, "WILDCARD"), (regex, "REGEX")]).as_deref(),
            Some("REGEX"),
            "a regex segment outranks the wildcard",
        );
        assert_eq!(
            declare(&[(regex, "REGEX"), (wildcard, "WILDCARD")]).as_deref(),
            Some("REGEX"),
            "and it outranks it in the other declaration order too",
        );
        assert_eq!(
            declare(&[(wildcard, "WILDCARD"), (regex, "REGEX"), (exact, "EXACT")]).as_deref(),
            Some("EXACT"),
            "with all three declared the most specific one answers",
        );
        assert_eq!(
            declare(&[(wildcard, "WILDCARD")]).as_deref(),
            Some("WILDCARD"),
            "the wildcard still answers when nothing narrower claims the host",
        );
    }

    /// The tenant set-up the precedence order protects: an exact frontend
    /// carrying `required_auth` beside a wildcard whose `rewrite_host`
    /// maps the label to an internal name, and the same pair for a regex
    /// segment. A `Host` with an empty leftmost label is none of these
    /// hosts. `.secret.svc.example.com` used to reach the wildcard with
    /// `$HOST[1] = secret`, so the backend received `secret.internal`,
    /// exactly what an authenticated request sends, without the
    /// authentication; `.admin.rx.example.com` reached the regex segment
    /// past the exact `admin.rx.example.com`.
    ///
    /// To SEE THIS RED: in `TrieNode::lookup_recursive`
    /// (`crates/proto/src/router/pattern_trie.rs`), delete the `pos == Some(0)`
    /// early return. The leading-dot hosts then resolve to `WILDCARD` and
    /// `REGEX`.
    #[test]
    fn a_host_with_an_empty_leftmost_label_reaches_no_tree_wildcard_or_regex_segment() {
        let mut router = Router::new();
        for (hostname, cluster_id, required_auth, rewrite_host) in [
            (
                "*.svc.example.com",
                "WILDCARD",
                None,
                Some("$HOST[1].internal"),
            ),
            (
                "secret.svc.example.com",
                "SECRET",
                Some(true),
                Some("secret.internal"),
            ),
            ("/[a-z]+/.rx.example.com", "REGEX", None, None),
            ("admin.rx.example.com", "ADMIN", Some(true), None),
        ] {
            router
                .add_http_front(&HttpFrontend {
                    hostname: hostname.to_owned(),
                    cluster_id: Some(cluster_id.into()),
                    required_auth,
                    rewrite_host: rewrite_host.map(str::to_owned),
                    ..test_http_frontend()
                })
                .unwrap_or_else(|error| panic!("{hostname:?} must install: {error}"));
        }
        let route = |host: &str| {
            router.lookup(host, "/", &Method::Get).ok().map(|result| {
                (
                    result.cluster_id,
                    result.required_auth,
                    result.rewritten_host,
                )
            })
        };

        // Controls: every legitimate host resolves as before.
        for (host, cluster_id, required_auth, rewritten_host) in [
            (
                "foo.svc.example.com",
                "WILDCARD",
                false,
                Some("foo.internal"),
            ),
            (
                "secret.svc.example.com",
                "SECRET",
                true,
                Some("secret.internal"),
            ),
            (
                "SECRET.svc.example.com",
                "SECRET",
                true,
                Some("secret.internal"),
            ),
            ("foo.rx.example.com", "REGEX", false, None),
            ("admin.rx.example.com", "ADMIN", true, None),
        ] {
            assert_eq!(
                route(host),
                Some((
                    Some(cluster_id.into()),
                    required_auth,
                    rewritten_host.map(str::to_owned),
                )),
                "{host:?} must keep its frontend",
            );
        }

        for host in [
            ".secret.svc.example.com",
            ".SECRET.svc.example.com",
            "..svc.example.com",
            ".admin.rx.example.com",
            ".foo.rx.example.com",
        ] {
            assert_eq!(
                route(host),
                None,
                "{host:?} has an empty leftmost label and must reach no frontend",
            );
        }
    }

    /// The `Pre`/`Post` half of the same request, for comparison: those
    /// rules never took an empty leftmost label. `DomainRule::matches`
    /// requires a non-empty `*` label, and an anchored regex segment that
    /// needs one character (`[a-z]+`) cannot start at a `.`. Green before
    /// and after the trie change; it pins that the two paths agree.
    #[test]
    fn a_host_with_an_empty_leftmost_label_reaches_no_pre_or_post_rule_either() {
        for position in [RulePosition::Pre, RulePosition::Post] {
            let mut router = Router::new();
            for (hostname, cluster_id) in [
                ("*.svc.example.com", "WILDCARD"),
                ("/[a-z]+/.rx.example.com", "REGEX"),
            ] {
                router
                    .add_http_front(&HttpFrontend {
                        hostname: hostname.to_owned(),
                        cluster_id: Some(cluster_id.into()),
                        position,
                        ..test_http_frontend()
                    })
                    .unwrap_or_else(|error| panic!("{hostname:?} must install: {error}"));
            }
            let cluster = |host: &str| {
                router
                    .lookup(host, "/", &Method::Get)
                    .ok()
                    .and_then(|result| result.cluster_id)
            };

            assert_eq!(cluster("foo.svc.example.com").as_deref(), Some("WILDCARD"));
            assert_eq!(cluster("foo.rx.example.com").as_deref(), Some("REGEX"));
            for host in [
                ".secret.svc.example.com",
                "..svc.example.com",
                ".admin.rx.example.com",
            ] {
                assert_eq!(
                    cluster(host),
                    None,
                    "{position:?}: {host:?} must reach no frontend",
                );
            }
        }
    }

    /// The precedence order above is a search order, not a filter: a more
    /// specific hostname candidate that serves no rule for THIS request
    /// hands the request to the next one instead of ending the lookup.
    /// Without this, splitting a host's paths across an exact frontend and
    /// a regex family would make every path the exact frontend does not
    /// carry unroutable.
    ///
    /// To SEE THIS RED: in `TrieNode::lookup_recursive`
    /// (`router/pattern_trie.rs`), return
    /// `child.lookup_recursive(prefix, accept_wildcard, trace, accept)`
    /// directly from the `self.children.get(suffix)` arm instead of
    /// falling through on `None` — the pre-fix shape. `/regex-only` and
    /// `/served-by-neither` on `test4.example.com` then answer `None`.
    #[test]
    fn a_hostname_candidate_that_serves_no_rule_falls_through_to_the_next() {
        let mut router = Router::new();
        for (hostname, path, cluster) in [
            (&b"test4.example.com"[..], "/exact-only", "EXACT"),
            (&b"/test[0-9]/.example.com"[..], "/regex-only", "REGEX"),
            (&b"*.example.com"[..], "/", "WILDCARD"),
        ] {
            assert!(router.add_tree_rule(
                hostname,
                &PathRule::Prefix(path.to_owned()),
                &MethodRule::new(None),
                &Route::ClusterId(cluster.into()),
            ));
        }

        let resolve = |hostname: &str, path: &str| {
            router
                .lookup(hostname, path, &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            resolve("test4.example.com", "/exact-only").as_deref(),
            Some("EXACT"),
        );
        assert_eq!(
            resolve("test4.example.com", "/regex-only").as_deref(),
            Some("REGEX"),
            "the exact node carries no rule for this path, so the regex \
             segment that also claims the host answers",
        );
        assert_eq!(
            resolve("test4.example.com", "/served-by-neither").as_deref(),
            Some("WILDCARD"),
            "and when neither serves it the wildcard does",
        );
        assert_eq!(
            resolve("testA.example.com", "/regex-only").as_deref(),
            Some("WILDCARD"),
            "a host the regex segment does not match never reaches it",
        );
    }

    /// sozu#1351, shape two — the 404. Hostname candidates are chosen
    /// without looking at the request method, so the first segment to
    /// claim a host used to end the lookup even when its only rule was
    /// declared for another method. The second segment, which would have
    /// answered, was never consulted.
    ///
    /// The fallback above covers it: `Router::lookup` hands the trie the
    /// same (path, method) selection it will run on the winner, so a
    /// candidate that selects nothing is skipped.
    ///
    /// To SEE THIS RED: in `Router::lookup`, pass `&mut |_| true` as the
    /// `accept` predicate of `lookup_with_path` instead of
    /// `select_tree_rule(...).is_some()`. The GET below then answers
    /// `None` because the POST-only segment was declared first.
    #[test]
    fn a_hostname_segment_whose_rules_reject_the_method_falls_through_to_the_next() {
        let mut router = Router::new();
        // Both segments match `test4`; the POST-only one is declared first.
        assert!(router.add_tree_rule(
            b"/test[0-9]/.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("POST".to_owned())),
            &Route::ClusterId("POST-ONLY".into()),
        ));
        assert!(router.add_tree_rule(
            b"/[a-z]+[0-9]/.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("GET-ONLY".into()),
        ));

        let resolve = |method: &Method| {
            router
                .lookup("test4.example.com", "/", method)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            resolve(&Method::Get).as_deref(),
            Some("GET-ONLY"),
            "the first-declared segment carries no GET rule, so the second \
             one answers instead of the request 404ing",
        );
        assert_eq!(
            resolve(&Method::Post).as_deref(),
            Some("POST-ONLY"),
            "and the first-declared segment still wins whenever it serves \
             the request",
        );
    }

    /// `PathRule`'s `PartialEq` carried no `(Equals, Equals)` arm, so two
    /// identical `PathRule::Equals` compared unequal — an equality that is
    /// not even reflexive. Every router bookkeeping path is written against
    /// it: `add_tree_rule` could not see the rule it had just pushed (so the
    /// same `--path-equals` frontend was stored again on every re-add
    /// instead of being refused), `remove_tree_rule`'s `retain` kept the
    /// entry it was asked to drop, and `remove_http_front` still answered
    /// `Ok` for a route it had not removed.
    ///
    /// To SEE THIS RED: drop the
    /// `(PathRule::Equals(s1), PathRule::Equals(s2)) => s1 == s2` arm from
    /// `impl std::cmp::PartialEq for PathRule` so the catch-all `_ => false`
    /// answers again — the reflexivity assertion below is the first statement
    /// and fails on `left: Equals("/exact") / right: Equals("/exact")`.
    /// Without that assertion a debug build panics one line later, inside
    /// `add_http_front`, on "a freshly inserted tree domain must resolve to
    /// its inserted rule".
    #[test]
    fn an_equals_path_frontend_is_deduplicated_and_removable() {
        assert_eq!(
            PathRule::Equals("/exact".to_owned()),
            PathRule::Equals("/exact".to_owned()),
            "PathRule equality must be reflexive for the Equals variant",
        );

        let mut router = Router::new();
        let mut front = test_http_frontend();
        front.path = CommandPathRule::equals("/exact".to_owned());

        router
            .add_http_front(&front)
            .expect("an Equals frontend must be added");
        assert!(
            router.lookup("example.com", "/exact", &Method::Get).is_ok(),
            "the Equals frontend must resolve once added",
        );

        // The identical frontend is already stored, so the router must
        // refuse it instead of pushing a second, unremovable copy.
        assert!(
            matches!(router.add_http_front(&front), Err(RouterError::AddRoute(_))),
            "re-adding the same Equals frontend must be refused, not duplicated",
        );

        router
            .remove_http_front(&front)
            .expect("an Equals frontend must be removable");
        assert!(
            router
                .lookup("example.com", "/exact", &Method::Get)
                .is_err(),
            "the Equals frontend must no longer resolve once removed",
        );
    }

    // ── RFC 9110 §4.2.3: the Host is case-insensitive ──────────────────
    //
    // `add_tree_rule` (via `tree_hostname_to_ascii`) and
    // `DomainRule::from_str` both normalise a configured hostname
    // through `idna::domain_to_ascii`, which ASCII-lowercases (measured:
    // `"WWW.EXAMPLE.COM"` -> `"www.example.com"`, `"*.EXAMPLE.COM"` ->
    // `"*.example.com"`). A `/`-delimited regex segment is the one part
    // that is NOT normalised — see `tree_hostname_to_ascii` and
    // sozu#1377 — and is compiled case-insensitively instead, so an
    // uppercase literal inside it still meets the normalised key.
    // `Router::lookup` used to walk the
    // trie and the pre/post lists with the client's raw bytes, so the two
    // sides disagreed and no configuration could make an uppercase
    // `Host:` route. The tests below pin the restored invariant: add and
    // lookup normalise identically.

    /// To SEE THIS RED: in `Router::lookup`, replace
    /// `let normalized_hostname = normalize_hostname(hostname);` with
    /// `let normalized_hostname = Cow::Borrowed(hostname);`. Every
    /// uppercase and mixed-case assertion below then fails with
    /// `left: None, right: Some("CASE")` — the byte-exact trie walk the
    /// fix removed.
    #[test]
    fn an_uppercase_host_reaches_a_lowercase_tree_frontend() {
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"www.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("CASE".into()),
        ));

        let resolve = |hostname: &str| {
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        for host in [
            "www.example.com",
            "WWW.EXAMPLE.COM",
            "WwW.ExAmPlE.cOm",
            "www.EXAMPLE.com",
        ] {
            assert_eq!(
                resolve(host).as_deref(),
                Some("CASE"),
                "Host {host:?} names the same frontend as its lowercase form",
            );
        }
    }

    /// The other half of the issue: declaring the frontend in uppercase
    /// never was a workaround, because the add path lowercases it on the
    /// way in. Both spellings of the frontend must route both spellings
    /// of the Host.
    ///
    /// To SEE THIS RED: same mutation as
    /// `an_uppercase_host_reaches_a_lowercase_tree_frontend`.
    #[test]
    fn an_uppercase_tree_frontend_is_stored_and_looked_up_lowercase() {
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"WWW.EXAMPLE.COM",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("CASE".into()),
        ));

        for host in ["www.example.com", "WWW.EXAMPLE.COM"] {
            assert_eq!(
                router
                    .lookup(host, "/", &Method::Get)
                    .ok()
                    .and_then(|result| result.cluster_id)
                    .as_deref(),
                Some("CASE"),
                "an uppercase frontend is stored lowercase, so {host:?} must resolve",
            );
        }
    }

    /// Wildcard and regex trie segments walk the same normalised key.
    /// The regex segment is the interesting one: its source is stored
    /// VERBATIM (`tree_hostname_to_ascii` normalises the literal labels
    /// only, because folding the source inverted `\D` into `\d` —
    /// sozu#1377), so an uppercase literal inside it meets the
    /// lowercased lookup key only because
    /// `pattern_trie::compiled_segment` compiles it case-insensitively.
    ///
    /// To SEE THIS RED: same mutation as
    /// `an_uppercase_host_reaches_a_lowercase_tree_frontend`. Dropping
    /// `.case_insensitive(true)` from `compiled_segment` reddens the
    /// `API7` assertion alone, which is the half this test also guards.
    #[test]
    fn an_uppercase_host_reaches_wildcard_and_regex_tree_segments() {
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"*.wild.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("WILDCARD".into()),
        ));
        assert!(router.add_tree_rule(
            b"/API[0-9]/.rx.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("REGEX".into()),
        ));

        let resolve = |hostname: &str| {
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(resolve("FOO.WILD.EXAMPLE.COM").as_deref(), Some("WILDCARD"));
        assert_eq!(resolve("FoO.wild.EXAMPLE.com").as_deref(), Some("WILDCARD"));
        assert_eq!(
            resolve("API7.RX.EXAMPLE.COM").as_deref(),
            Some("REGEX"),
            "the operator's `/API[0-9]/` is stored verbatim and compiled \
             case-insensitively, so the normalised key matches it",
        );
        assert_eq!(resolve("api7.rx.example.com").as_deref(), Some("REGEX"));
    }

    /// Pre and post rules carry a `DomainRule` rather than a trie node.
    /// `Exact` and `Wildcard` are lowercased by `DomainRule::from_str`
    /// (again `idna::domain_to_ascii`) and compared byte-exact, so they
    /// had exactly the tree's asymmetry.
    ///
    /// To SEE THIS RED: same mutation as
    /// `an_uppercase_host_reaches_a_lowercase_tree_frontend`.
    #[test]
    fn an_uppercase_host_reaches_exact_and_wildcard_pre_post_rules() {
        let mut router = Router::new();
        let exact = "pre.example.com"
            .parse::<DomainRule>()
            .expect("an exact domain rule must parse");
        let wildcard = "*.post.example.com"
            .parse::<DomainRule>()
            .expect("a wildcard domain rule must parse");
        assert!(router.add_pre_rule(
            &exact,
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(None),
            &Route::ClusterId("PRE".into()),
        ));
        assert!(router.add_post_rule(
            &wildcard,
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(None),
            &Route::ClusterId("POST".into()),
        ));

        let resolve = |hostname: &str| {
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(resolve("PRE.EXAMPLE.COM").as_deref(), Some("PRE"));
        assert_eq!(resolve("PrE.ExAmPlE.cOm").as_deref(), Some("PRE"));
        assert_eq!(resolve("FOO.POST.EXAMPLE.COM").as_deref(), Some("POST"));
        assert_eq!(resolve("foo.post.example.com").as_deref(), Some("POST"));
    }

    /// The interaction that makes normalising the lookup key dangerous on
    /// its own: a pre/post hostname REGEX keeps the operator's bytes —
    /// `convert_regex_domain_rule` copies the segment source verbatim,
    /// as the trie now does too (`tree_hostname_to_ascii`, sozu#1377;
    /// up to and including 2.2.1 `domain_to_ascii` lowercased it there).
    /// Matching a
    /// normalised key against a case-sensitive `/API[0-9]/` would have
    /// turned a rule that used to match `API7.…` into one that matches
    /// nothing. `DomainRule::from_str` therefore compiles hostname
    /// regexes case-insensitively, which is also the only reading
    /// that agrees with the trie: `pattern_trie::compiled_segment`
    /// folds the same way, on the same stored bytes.
    ///
    /// To SEE THIS RED: in `DomainRule::from_str`, drop the
    /// `.case_insensitive(true)` from the `RegexBuilder` and build with
    /// `regex::bytes::Regex::new(&s)` again. Both assertions below fail
    /// with `left: None, right: Some("RX")`.
    #[test]
    fn an_uppercase_pre_rule_hostname_regex_still_matches_its_own_host() {
        let mut router = Router::new();
        let uppercase_regex = "/API[0-9]/.example.com"
            .parse::<DomainRule>()
            .expect("an uppercase hostname regex must parse");
        assert!(router.add_pre_rule(
            &uppercase_regex,
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(None),
            &Route::ClusterId("RX".into()),
        ));

        let resolve = |hostname: &str| {
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            resolve("API7.example.com").as_deref(),
            Some("RX"),
            "the spelling the operator wrote must keep routing",
        );
        assert_eq!(
            resolve("api7.example.com").as_deref(),
            Some("RX"),
            "and its canonical lowercase form, which never routed before",
        );
    }

    /// The regression guard for the `.unicode(false)` that
    /// [`DomainRule::from_str`] deliberately does NOT set. Setting it
    /// would make the case folding ASCII-only — which is what the
    /// hostnames ever reaching `matches` are anyway — but it also
    /// refuses Unicode-class syntax at compile time, and `\p{L}` matches
    /// ASCII letters perfectly well, so a frontend that installs and
    /// routes today would start being rejected at add time.
    ///
    /// To SEE THIS RED: add `.unicode(false)` to the `RegexBuilder` in
    /// `DomainRule::from_str`. The parse fails and the `expect` fires.
    #[test]
    fn a_unicode_class_hostname_regex_still_compiles_and_routes() {
        let mut router = Router::new();
        let unicode_class = "/\\p{L}+[0-9]/.example.com"
            .parse::<DomainRule>()
            .expect("a hostname regex using a Unicode class must still compile");
        assert!(router.add_pre_rule(
            &unicode_class,
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(None),
            &Route::ClusterId("UNICODE".into()),
        ));

        let resolve = |hostname: &str| {
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            resolve("api7.example.com").as_deref(),
            Some("UNICODE"),
            "a Unicode letter class covers ASCII letters, so this rule is live, not decorative",
        );
        assert_eq!(
            resolve("API7.example.com").as_deref(),
            Some("UNICODE"),
            "and it stays live for the uppercase spelling of the same host",
        );
    }

    /// Normalisation and the hostname precedence order of sozu#1351
    /// compose in one direction only: the key is normalised first, then
    /// the most-specific-first search runs on it, so case never decides
    /// WHICH candidate wins. Stated in `doc/configure.md` under
    /// "Hostname case", so it needs an assertion.
    ///
    /// The shape is the one the precedence section uses: an exact name
    /// and a regex segment that also claims it. The exact frontend must
    /// win for both spellings — a normalisation applied anywhere after
    /// the candidate search would let the uppercase spelling miss the
    /// exact node and fall through to the regex family.
    ///
    /// To SEE THIS RED: in `Router::lookup`, replace
    /// `let normalized_hostname = normalize_hostname(hostname);` with
    /// `let normalized_hostname = Cow::Borrowed(hostname);`. The
    /// uppercase spelling stops resolving at all.
    #[test]
    fn case_normalisation_runs_before_the_hostname_precedence_search() {
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"test4.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("EXACT".into()),
        ));
        assert!(router.add_tree_rule(
            b"/test[0-9]/.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("REGEX-FAMILY".into()),
        ));

        let resolve = |hostname: &str| {
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            resolve("test4.example.com").as_deref(),
            Some("EXACT"),
            "the exact name outranks a regex segment that also claims it",
        );
        for spelling in ["TEST4.EXAMPLE.COM", "TeSt4.ExAmPlE.cOm"] {
            assert_eq!(
                resolve(spelling).as_deref(),
                Some("EXACT"),
                "{spelling:?} must pick the same tier as its lowercase form, \
                 not fall through to the regex family",
            );
        }

        // A host only the regex family claims still reaches it in either
        // spelling: normalising did not collapse the tiers, it fed them.
        assert_eq!(
            resolve("test7.example.com").as_deref(),
            Some("REGEX-FAMILY")
        );
        assert_eq!(
            resolve("TEST7.EXAMPLE.COM").as_deref(),
            Some("REGEX-FAMILY")
        );
    }

    /// `has_hostname` decides whether a removed frontend's cached tags may
    /// be dropped. It is fed the CONFIGURED hostname, which the pre/post
    /// arms then compared byte-exact against a `DomainRule` the add path
    /// had already lowercased — so an uppercase frontend answered `false`
    /// while its route was still installed, and the tags went away under a
    /// live route.
    ///
    /// To SEE THIS RED: in `has_hostname`, replace
    /// `let normalized_hostname = normalize_hostname(hostname);` with
    /// `let normalized_hostname = Cow::Borrowed(hostname);`. The two
    /// uppercase assertions fail.
    #[test]
    fn has_hostname_answers_for_an_uppercase_spelling() {
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"tree.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("TREE".into()),
        ));
        assert!(
            router.add_pre_rule(
                &"pre.example.com"
                    .parse::<DomainRule>()
                    .expect("an exact domain rule must parse"),
                &PathRule::Prefix("/".to_owned()),
                &MethodRule::new(None),
                &Route::ClusterId("PRE".into()),
            )
        );

        assert!(router.has_hostname("TREE.EXAMPLE.COM"));
        assert!(router.has_hostname("PRE.EXAMPLE.COM"));
        assert!(!router.has_hostname("ABSENT.EXAMPLE.COM"));
    }

    /// `$HOST[n]` captures are taken from the key the router matched on,
    /// so a rewrite template now emits the normalised host rather than
    /// the client's raw bytes. That is the intended reading — the
    /// configured frontend is itself stored lowercase — and it is stated
    /// in `doc/configure.md`, so it needs an assertion.
    ///
    /// To SEE THIS RED: same mutation as
    /// `an_uppercase_host_reaches_a_lowercase_tree_frontend`; the rewrite
    /// stops resolving at all (`RouteNotFound`) and the `expect` fires.
    #[test]
    fn a_host_rewrite_capture_sees_the_normalized_host() {
        let mut router = Router::new();
        router
            .add_http_front(&HttpFrontend {
                hostname: "rewrite.example.com".to_owned(),
                rewrite_host: Some("$HOST[0].internal".to_owned()),
                ..test_http_frontend()
            })
            .expect("the rewrite frontend must install");

        let route = router
            .lookup("REWRITE.EXAMPLE.COM", "/", &Method::Get)
            .expect("an uppercase Host must resolve");
        assert_eq!(
            route.rewritten_host.as_deref(),
            Some("rewrite.example.com.internal"),
            "`$HOST[0]` carries the normalised host, not the client's bytes",
        );
    }

    /// The normalisation must cost a scan and not an allocation on the
    /// overwhelmingly common path — every conforming client already sends
    /// a lowercase Host, and this runs once per request.
    ///
    /// To SEE THIS RED: make `normalize_hostname` return
    /// `Cow::Owned(hostname.to_ascii_lowercase())` unconditionally. The
    /// first assertion fails.
    #[test]
    fn normalize_hostname_borrows_an_already_lowercase_host() {
        assert!(
            matches!(normalize_hostname("www.example.com"), Cow::Borrowed(_)),
            "a lowercase host must not allocate",
        );
        assert!(
            matches!(normalize_hostname("123.example-host.com"), Cow::Borrowed(_)),
            "digits and hyphens are not uppercase and must not allocate",
        );
        assert_eq!(
            normalize_hostname("WwW.ExAmPlE.cOm"),
            Cow::Owned::<str>("www.example.com".to_owned()),
        );
    }

    /// RFC 1034 §3.1 makes `www.example.com.` the absolute form of
    /// `www.example.com`, and the TLS side already strips one trailing dot
    /// (`crates/proto/src/https.rs`'s `sni_owned`, `authority_matched_cert_name` in
    /// `crates/proto/src/protocol/mux/router.rs`, `crates/proto/src/protocol/tcp_preread/mod.rs`'s
    /// `normalize_sni`). Routing now agrees: the dotted spelling reaches the
    /// frontend of the same name, in any case. Formerly
    /// `an_absolute_form_host_does_not_reach_a_relative_frontend_yet`, which
    /// pinned the miss.
    ///
    /// To SEE THIS RED: make `split_absolute_form` return
    /// `(hostname, HostnameForm::Relative)` unconditionally. Both lookups
    /// fail with `RouteNotFound`.
    #[test]
    fn an_absolute_form_host_reaches_its_relative_frontend() {
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            b"www.example.com",
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(Some("GET".to_owned())),
            &Route::ClusterId("CASE".into()),
        ));

        for host in ["www.example.com.", "WWW.EXAMPLE.COM."] {
            assert_eq!(
                router
                    .lookup(host, "/", &Method::Get)
                    .ok()
                    .and_then(|route| route.cluster_id)
                    .as_deref(),
                Some("CASE"),
                "{host} is the absolute form of the frontend's hostname",
            );
        }
    }

    // ── RFC 1034 §3.1: one trailing dot is the same host ────────────────
    //
    // Every test below fails when `split_absolute_form` stops removing the
    // dot (return `(hostname, HostnameForm::Relative)`), except the ones
    // that pin what must NOT be folded, which pass either way by design.

    fn resolve(router: &Router, host: &str) -> Option<ClusterId> {
        router
            .lookup(host, "/", &Method::Get)
            .ok()
            .and_then(|route| route.cluster_id)
    }

    #[test]
    fn split_absolute_form_removes_one_dot_after_a_label_only() {
        use HostnameForm::{Absolute, Relative};
        for (hostname, expected) in [
            ("admin.example.com.", ("admin.example.com", Absolute)),
            ("admin.example.com", ("admin.example.com", Relative)),
            ("localhost.", ("localhost", Absolute)),
            ("*.", ("*", Absolute)),
            ("*.example.com.", ("*.example.com", Absolute)),
            ("/[a-z]+/.example.com.", ("/[a-z]+/.example.com", Absolute)),
            ("admin.example.com..", ("admin.example.com..", Relative)),
            ("admin..example.com", ("admin..example.com", Relative)),
            (".", (".", Relative)),
            ("..", ("..", Relative)),
            ("", ("", Relative)),
            ("/a/.", ("/a/.", Relative)),
            ("x./y/.", ("x./y/.", Relative)),
        ] {
            assert_eq!(split_absolute_form(hostname), expected, "{hostname:?}");
        }
    }

    #[test]
    fn a_tree_rule_declared_in_absolute_form_answers_both_spellings_and_is_removed_by_its_own() {
        let mut router = Router::new();
        let path = PathRule::Prefix("/".to_owned());
        let method = MethodRule::new(None);
        assert!(router.add_tree_rule(
            b"abs.example.com.",
            &path,
            &method,
            &Route::ClusterId("ABS".into())
        ));
        assert_eq!(resolve(&router, "abs.example.com").as_deref(), Some("ABS"));
        assert_eq!(resolve(&router, "abs.example.com.").as_deref(), Some("ABS"));
        assert!(
            !router.add_tree_rule(
                b"abs.example.com.",
                &path,
                &method,
                &Route::ClusterId("ABS".into())
            ),
            "the same spelling twice is a duplicate",
        );

        // The relative spelling names another rule: removing it leaves
        // the absolute one in place.
        router.remove_tree_rule(b"abs.example.com", &path, &method);
        assert_eq!(resolve(&router, "abs.example.com").as_deref(), Some("ABS"));

        assert!(router.remove_tree_rule(b"abs.example.com.", &path, &method));
        assert_eq!(resolve(&router, "abs.example.com"), None);
        assert_eq!(resolve(&router, "abs.example.com."), None);
        assert!(
            router.tree.is_empty(),
            "the last rule takes its node with it"
        );
    }

    #[test]
    fn a_tree_wildcard_and_regex_segment_answer_the_absolute_form() {
        let mut router = Router::new();
        let path = PathRule::Prefix("/".to_owned());
        let method = MethodRule::new(None);
        assert!(router.add_tree_rule(
            b"*.example.com",
            &path,
            &method,
            &Route::ClusterId("WILD".into())
        ));
        assert!(router.add_tree_rule(
            b"*.example.net.",
            &path,
            &method,
            &Route::ClusterId("WILD-ABS".into())
        ));
        assert!(router.add_tree_rule(
            b"/[a-z]+/.rx.example.org",
            &path,
            &method,
            &Route::ClusterId("RX".into())
        ));

        assert_eq!(
            resolve(&router, "foo.example.com.").as_deref(),
            Some("WILD")
        );
        assert_eq!(resolve(&router, "foo.example.com").as_deref(), Some("WILD"));
        assert_eq!(
            resolve(&router, "foo.example.net").as_deref(),
            Some("WILD-ABS")
        );
        assert_eq!(
            resolve(&router, "foo.example.net.").as_deref(),
            Some("WILD-ABS")
        );
        assert_eq!(
            resolve(&router, "foo.rx.example.org.").as_deref(),
            Some("RX")
        );
        assert_eq!(
            resolve(&router, "foo.rx.example.org").as_deref(),
            Some("RX")
        );
        // Still one label for the wildcard, dot or not.
        assert_eq!(resolve(&router, "a.b.example.com."), None);
    }

    #[test]
    fn pre_and_post_domain_rules_answer_both_spellings() {
        let mut router = Router::new();
        let path = PathRule::Prefix("/".to_owned());
        let method = MethodRule::new(None);
        let rule = |hostname: &str| hostname.parse::<DomainRule>().expect(hostname);
        assert!(router.add_pre_rule(
            &rule("pre.example.com"),
            &path,
            &method,
            &Route::ClusterId("PRE".into())
        ));
        assert!(router.add_pre_rule(
            &rule("abs.example.com."),
            &path,
            &method,
            &Route::ClusterId("ABS".into())
        ));
        assert!(router.add_post_rule(
            &rule("*.example.org."),
            &path,
            &method,
            &Route::ClusterId("POST".into())
        ));

        assert_eq!(resolve(&router, "pre.example.com.").as_deref(), Some("PRE"));
        assert_eq!(resolve(&router, "PRE.EXAMPLE.COM.").as_deref(), Some("PRE"));
        assert_eq!(resolve(&router, "abs.example.com").as_deref(), Some("ABS"));
        assert_eq!(resolve(&router, "abs.example.com.").as_deref(), Some("ABS"));
        assert_eq!(resolve(&router, "foo.example.org").as_deref(), Some("POST"));
        assert_eq!(
            resolve(&router, "foo.example.org.").as_deref(),
            Some("POST")
        );
        assert_eq!(resolve(&router, "a.b.example.org."), None);

        // Removal goes by the declared spelling, as identity does.
        assert!(!router.remove_pre_rule(&rule("abs.example.com"), &path, &method));
        assert!(router.remove_pre_rule(&rule("abs.example.com."), &path, &method));
        assert_eq!(resolve(&router, "abs.example.com."), None);
    }

    /// `*.` is the wildcard `*` in absolute form: one label, never every
    /// host, in the pre and post lists and in the trie alike.
    #[test]
    fn a_star_dot_domain_rule_is_one_label_and_not_any() {
        let star_dot = "*.".parse::<DomainRule>().expect("`*.` parses");
        assert!(!matches!(star_dot, DomainRule::Any));
        assert!(star_dot.matches(b"localhost"));
        assert!(!star_dot.matches(b"www.example.com"));

        let path = PathRule::Prefix("/".to_owned());
        let method = MethodRule::new(None);
        let mut star = Router::new();
        assert!(star.add_tree_rule(b"*", &path, &method, &Route::ClusterId("T".into())));
        let mut star_dot = Router::new();
        assert!(star_dot.add_tree_rule(b"*.", &path, &method, &Route::ClusterId("T".into())));
        for host in [
            "localhost",
            "localhost.",
            "www.example.com",
            "www.example.com.",
        ] {
            assert_eq!(
                resolve(&star_dot, host),
                resolve(&star, host),
                "the trie `*.` must answer {host:?} as `*` does",
            );
        }
        assert_eq!(resolve(&star_dot, "localhost").as_deref(), Some("T"));
        assert_eq!(resolve(&star_dot, "www.example.com"), None);
    }

    /// A `$HOST[1]` wildcard capture is the leftmost label whatever the
    /// spelling of the pattern or of the request.
    #[test]
    fn a_pre_wildcard_capture_ignores_the_absolute_form_dot() {
        for hostname in ["*.svc.example.com", "*.svc.example.com."] {
            let mut router = Router::new();
            router
                .add_http_front(&HttpFrontend {
                    hostname: hostname.to_owned(),
                    position: RulePosition::Pre,
                    rewrite_host: Some("$HOST[1].internal".to_owned()),
                    ..test_http_frontend()
                })
                .expect("the wildcard frontend must install");
            for host in ["foo.svc.example.com", "foo.svc.example.com."] {
                let route = router
                    .lookup(host, "/", &Method::Get)
                    .expect("the wildcard must resolve");
                assert_eq!(
                    route.rewritten_host.as_deref(),
                    Some("foo.internal"),
                    "pattern {hostname:?}, host {host:?}",
                );
            }
        }
    }

    /// A `PRE`/`POST` hostname regex is matched against the request host
    /// without its trailing dot, so a regex written to match only a host
    /// ending in a dot no longer matches either spelling.
    ///
    /// To SEE THIS RED: keep the dot in `normalize_hostname` (use the
    /// hostname as given instead of `split_absolute_form(hostname).0`, and
    /// drop the `debug_assert_eq!` that would stop it first): `PRE`
    /// answers `admin.example.com.` with `DOT` again.
    #[test]
    fn a_listed_regex_that_requires_the_dot_matches_no_request() {
        for position in [RulePosition::Pre, RulePosition::Post] {
            let mut router = Router::new();
            router
                .add_http_front(&HttpFrontend {
                    hostname: "/.+\\./".to_owned(),
                    cluster_id: Some("DOT".into()),
                    position,
                    ..test_http_frontend()
                })
                .expect("a regex segment ending in an escaped dot is a valid pattern");
            for host in ["admin.example.com", "admin.example.com."] {
                assert_eq!(resolve(&router, host), None, "{position:?} {host}");
            }
        }
    }

    /// Two dots, an empty inner label and the trailing-dot shapes the
    /// route table refuses are not the absolute form: they keep missing an
    /// exact frontend, and the refused ones stay refused.
    #[test]
    fn hosts_that_are_not_the_absolute_form_are_not_folded() {
        let mut router = Router::new();
        let path = PathRule::Prefix("/".to_owned());
        let method = MethodRule::new(None);
        assert!(router.add_tree_rule(
            b"admin.example.com",
            &path,
            &method,
            &Route::ClusterId("TREE".into())
        ));
        assert!(router.add_pre_rule(
            &"pre.example.com".parse::<DomainRule>().expect("parses"),
            &path,
            &method,
            &Route::ClusterId("PRE".into())
        ));
        for host in [
            "admin.example.com..",
            "admin..example.com",
            "pre.example.com..",
            "pre..example.com",
        ] {
            assert_eq!(resolve(&router, host), None, "{host}");
        }
        assert!(router.add_post_rule(
            &DomainRule::Any,
            &path,
            &method,
            &Route::ClusterId("ANY".into())
        ));
        assert_eq!(
            resolve(&router, "admin.example.com..").as_deref(),
            Some("ANY")
        );
        assert_eq!(
            resolve(&router, "admin..example.com").as_deref(),
            Some("ANY")
        );

        // Refused at every position, as before; a hostname regex cannot end
        // in a dot either.
        for hostname in ["/a/.", "a/b/.", "x./y/.", "/[a-z]+/.rx.example.com."] {
            for position in [RulePosition::Pre, RulePosition::Post, RulePosition::Tree] {
                assert!(
                    router
                        .add_http_front(&HttpFrontend {
                            hostname: hostname.to_owned(),
                            position,
                            ..test_http_frontend()
                        })
                        .is_err(),
                    "{hostname} at {position:?} must stay refused",
                );
            }
        }
    }

    /// A configuration that declares both spellings as two frontends, as
    /// the documentation used to advise, still loads: both are accepted,
    /// the tree holds two rules on one node (the pre list two entries),
    /// the relative one answers both spellings in either insertion order —
    /// a state replay inserts the absolute one first in the tree, and
    /// keeps the order they were added in the pre and post lists — and
    /// removing either leaves the other answering both.
    #[test]
    fn twin_frontends_in_both_spellings_coexist_and_are_removed_independently() {
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            for absolute_first in [false, true] {
                let front = |hostname: &str, cluster: &str| HttpFrontend {
                    hostname: hostname.to_owned(),
                    cluster_id: Some(cluster.into()),
                    position,
                    ..test_http_frontend()
                };
                let relative = front("x.example.net", "REL");
                let absolute = front("x.example.net.", "ABS");
                let case = format!("{position:?}, absolute first: {absolute_first}");

                let mut router = Router::new();
                let order = if absolute_first {
                    [&absolute, &relative]
                } else {
                    [&relative, &absolute]
                };
                for f in order {
                    router.add_http_front(f).expect(&case);
                }
                if position == RulePosition::Tree {
                    let (_, rules) = router
                        .tree
                        .domain_lookup_mut(b"x.example.net", false)
                        .expect(&case);
                    let mut forms: Vec<_> = rules.iter().map(|rule| rule.form).collect();
                    forms.sort_by_key(|form| *form == HostnameForm::Absolute);
                    assert_eq!(
                        forms,
                        [HostnameForm::Relative, HostnameForm::Absolute],
                        "{case}"
                    );
                }
                for host in ["x.example.net", "x.example.net."] {
                    assert_eq!(
                        resolve(&router, host).as_deref(),
                        Some("REL"),
                        "{case} {host}"
                    );
                }

                let mut without_relative = router.clone();
                without_relative.remove_http_front(&relative).expect(&case);
                for host in ["x.example.net", "x.example.net."] {
                    assert_eq!(
                        resolve(&without_relative, host).as_deref(),
                        Some("ABS"),
                        "{case} {host}"
                    );
                }

                router.remove_http_front(&absolute).expect(&case);
                for host in ["x.example.net", "x.example.net."] {
                    assert_eq!(
                        resolve(&router, host).as_deref(),
                        Some("REL"),
                        "{case} {host}"
                    );
                }
            }
        }
    }

    /// One row of [`assert_twin_resolution`]: a request's method and
    /// headers, and the cluster both spellings must resolve to.
    type TwinRow<'a> = (Method, &'a [(&'a str, &'a str)], Option<&'a str>);

    /// Install `relative` and `absolute` in `position`, in both orders, and
    /// check that every `(method, headers) -> cluster` row resolves the
    /// same for both spellings and both orders. A state replay inserts the
    /// absolute spelling first in the tree (`x.example.net.;` sorts before
    /// `x.example.net;`), and a `PRE` or `POST` twin in the order it was
    /// added, so both orders are live and replayed states.
    fn assert_twin_resolution(
        position: RulePosition,
        relative: &HttpFrontend,
        absolute: &HttpFrontend,
        rows: &[TwinRow<'_>],
    ) {
        for absolute_first in [false, true] {
            let mut router = Router::new();
            let order = if absolute_first {
                [absolute, relative]
            } else {
                [relative, absolute]
            };
            for front in order {
                router
                    .add_http_front(&HttpFrontend {
                        position,
                        ..front.clone()
                    })
                    .expect("each twin must install");
            }
            for (method, headers, expected) in rows {
                for host in ["x.example.net", "x.example.net."] {
                    let got = router
                        .lookup_with_headers(host, "/", method, &TestHeaders(headers))
                        .ok()
                        .and_then(|route| route.cluster_id);
                    assert_eq!(
                        got.as_deref(),
                        *expected,
                        "{position:?}, absolute first: {absolute_first}, {host} {method:?} {headers:?}",
                    );
                }
            }
        }
    }

    fn twin(hostname: &str, cluster: &str) -> HttpFrontend {
        HttpFrontend {
            hostname: hostname.to_owned(),
            cluster_id: Some(cluster.into()),
            ..test_http_frontend()
        }
    }

    /// Twins on one path that differ by their method: the rule declared
    /// without the dot answers every request it matches, for both
    /// spellings and in both insertion orders; the rule declared with the
    /// dot answers only what it alone matches.
    ///
    /// To SEE THIS RED: in `select_tree_rule`, scan both forms in one pass
    /// (call `select_tree_rule_of_form` once, with its form filter
    /// removed): the tree answers `ABS` with the relative spelling added
    /// first. Or drop the `yields_to_relative_twin` skip from
    /// `select_listed_rule`: `PRE` answers `ABS` with the absolute
    /// spelling added first. The header-predicate test below fails the
    /// same way.
    #[test]
    fn twins_that_differ_by_method_resolve_to_the_relative_spelling_in_either_order() {
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            assert_twin_resolution(
                position,
                &HttpFrontend {
                    method: Some("GET".to_owned()),
                    ..twin("x.example.net", "REL")
                },
                &twin("x.example.net.", "ABS"),
                &[
                    (Method::Get, &[], Some("REL")),
                    (Method::Post, &[], Some("ABS")),
                ],
            );
            assert_twin_resolution(
                position,
                &twin("x.example.net", "REL"),
                &HttpFrontend {
                    method: Some("GET".to_owned()),
                    ..twin("x.example.net.", "ABS")
                },
                &[
                    (Method::Get, &[], Some("REL")),
                    (Method::Post, &[], Some("REL")),
                ],
            );
        }
    }

    /// Twins on one path that differ by their header predicates: the
    /// relative spelling's rule answers whenever it matches, before the
    /// predicate class is looked at, so a predicate declared on the
    /// absolute spelling only answers a request the relative spelling has
    /// no rule for.
    #[test]
    fn twins_that_differ_by_header_predicates_resolve_to_the_relative_spelling_in_either_order() {
        let present = |name: &str| vec![predicate(name, HeaderMatchKind::Present, None)];
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            assert_twin_resolution(
                position,
                &HttpFrontend {
                    header_predicates: present("x-a"),
                    ..twin("x.example.net", "REL")
                },
                &HttpFrontend {
                    header_predicates: present("x-b"),
                    ..twin("x.example.net.", "ABS")
                },
                &[
                    (Method::Get, &[("x-a", ""), ("x-b", "")], Some("REL")),
                    (Method::Get, &[("x-a", "")], Some("REL")),
                    (Method::Get, &[("x-b", "")], Some("ABS")),
                    (Method::Get, &[], None),
                ],
            );
            assert_twin_resolution(
                position,
                &twin("x.example.net", "REL"),
                &HttpFrontend {
                    header_predicates: present("x-b"),
                    ..twin("x.example.net.", "ABS")
                },
                &[
                    (Method::Get, &[("x-b", "")], Some("REL")),
                    (Method::Get, &[], Some("REL")),
                ],
            );
            assert_twin_resolution(
                position,
                &HttpFrontend {
                    header_predicates: present("x-a"),
                    ..twin("x.example.net", "REL")
                },
                &twin("x.example.net.", "ABS"),
                &[
                    (Method::Get, &[("x-a", "")], Some("REL")),
                    (Method::Get, &[], Some("ABS")),
                ],
            );
        }
    }

    /// Twins in two positions are two rules of one host, and the position
    /// order decides: a `PRE` rule declared with the dot answers both
    /// spellings ahead of a `TREE` rule declared without it, its
    /// `required_auth` included, and a `TREE` rule with the dot answers
    /// both ahead of a `POST` rule without it.
    #[test]
    fn twins_in_two_positions_follow_the_position_order() {
        for absolute_first in [false, true] {
            let pre_absolute = HttpFrontend {
                position: RulePosition::Pre,
                required_auth: Some(true),
                ..twin("x.example.net.", "PRE")
            };
            let tree_relative = HttpFrontend {
                position: RulePosition::Tree,
                ..twin("x.example.net", "TREE")
            };
            let mut router = Router::new();
            let order = if absolute_first {
                [&pre_absolute, &tree_relative]
            } else {
                [&tree_relative, &pre_absolute]
            };
            for front in order {
                router
                    .add_http_front(front)
                    .expect("each twin must install");
            }
            for host in ["x.example.net", "x.example.net."] {
                let route = router
                    .lookup(host, "/", &Method::Get)
                    .expect("the host must resolve");
                assert_eq!(route.cluster_id.as_deref(), Some("PRE"), "{host}");
                assert!(route.required_auth, "{host}: the PRE rule's auth applies");
            }

            let tree_absolute = HttpFrontend {
                position: RulePosition::Tree,
                ..twin("x.example.net.", "TREE")
            };
            let post_relative = HttpFrontend {
                position: RulePosition::Post,
                ..twin("x.example.net", "POST")
            };
            let mut router = Router::new();
            let order = if absolute_first {
                [&tree_absolute, &post_relative]
            } else {
                [&post_relative, &tree_absolute]
            };
            for front in order {
                router
                    .add_http_front(front)
                    .expect("each twin must install");
            }
            for host in ["x.example.net", "x.example.net."] {
                assert_eq!(resolve(&router, host).as_deref(), Some("TREE"), "{host}");
            }
        }
    }

    /// A hostname whose last rule is removed is not declared any more, even when
    /// `*`, a wildcard or a regex still serves it: its tags must go. Those rules
    /// are declared under their own hostname, which keeps their tags.
    ///
    /// TO SEE THIS RED: in `has_hostname`, have a pre or post rule answer with
    /// `DomainRule::matches`. The removed hostname is still reported, and the
    /// regex is not.
    #[test]
    fn a_hostname_that_a_broader_rule_serves_is_not_declared() {
        for position in [RulePosition::Pre, RulePosition::Post] {
            for broad in ["*", "*.example.net", "/x|y/.example.net"] {
                let mut router = Router::new();
                let front = |hostname, cluster| HttpFrontend {
                    position,
                    ..twin(hostname, cluster)
                };
                let removed = front("x.example.net", "GONE");
                router.add_http_front(&removed).expect("a hostname");
                assert!(!router.has_hostname(broad), "{position:?} {broad}");
                router
                    .add_http_front(&front(broad, "BROAD"))
                    .expect("a broader one");
                assert!(router.has_hostname("x.example.net"));
                router.remove_http_front(&removed).expect("its removal");
                assert!(
                    !router.has_hostname("x.example.net"),
                    "{position:?} {broad}: the hostname is gone"
                );
                assert!(router.has_hostname(broad), "{position:?} {broad} stays");
                assert_eq!(resolve(&router, "x.example.net").as_deref(), Some("BROAD"));
            }
        }
    }

    /// `has_hostname` answers for the spelling it is given: the listener
    /// caches tags under the declared hostname, so removing one twin must
    /// let its own entry go while the other twin still routes both
    /// spellings.
    ///
    /// To SEE THIS RED: in `has_hostname`, drop the comparison of `form`, and
    /// have a pre or post rule answer with `DomainRule::matches`. The removed
    /// spelling is then still reported, in every position.
    #[test]
    fn has_hostname_answers_for_the_declared_spelling_only() {
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            for (kept, removed) in [
                ("x.example.net", "x.example.net."),
                ("x.example.net.", "x.example.net"),
            ] {
                let mut router = Router::new();
                let kept_front = HttpFrontend {
                    position,
                    ..twin(kept, "KEPT")
                };
                let removed_front = HttpFrontend {
                    position,
                    ..twin(removed, "GONE")
                };
                router.add_http_front(&kept_front).expect("kept twin");
                router.add_http_front(&removed_front).expect("removed twin");
                assert!(router.has_hostname(kept), "{position:?} {kept}");
                assert!(router.has_hostname(removed), "{position:?} {removed}");

                router
                    .remove_http_front(&removed_front)
                    .expect("the twin must remove");
                assert!(router.has_hostname(kept), "{position:?} {kept}");
                assert!(
                    !router.has_hostname(removed),
                    "{position:?}: {removed} has no route of its own left"
                );
                assert!(
                    router.has_hostname(&kept.to_ascii_uppercase()),
                    "{position:?}: the case is still folded"
                );
            }
        }
    }

    /// Twins that differ by their path: the rule declared without the dot
    /// answers every path it matches, in either spelling, and the dotted
    /// one only a path no rule declared without it matches. On `PRE` and
    /// `POST` that is the path clause of `DomainRule::yields_to_relative_twin`.
    ///
    /// To SEE THIS RED: in `DomainRule::yields_to_relative_twin`, drop the
    /// `p.matches_as(forms, path, patterns)` clause: `PRE` answers
    /// `/elsewhere` with nothing, the dotted rule yielding to a twin that
    /// does not match that path.
    #[test]
    fn twins_that_differ_by_path_resolve_to_the_relative_spelling_in_either_order() {
        let at = |hostname: &str, path: &str, cluster: &str| HttpFrontend {
            path: CommandPathRule::prefix(path.to_owned()),
            ..twin(hostname, cluster)
        };
        let pairs = [
            (
                at("x.example.net", "/api", "REL"),
                at("x.example.net.", "/", "ABS"),
                [("/api/v1", Some("REL")), ("/elsewhere", Some("ABS"))],
            ),
            (
                at("x.example.net", "/", "REL"),
                at("x.example.net.", "/api", "ABS"),
                [("/api/v1", Some("REL")), ("/elsewhere", Some("REL"))],
            ),
        ];
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            for (relative, absolute, rows) in &pairs {
                for absolute_first in [false, true] {
                    let mut router = Router::new();
                    let order = if absolute_first {
                        [absolute, relative]
                    } else {
                        [relative, absolute]
                    };
                    for front in order {
                        router
                            .add_http_front(&HttpFrontend {
                                position,
                                ..front.clone()
                            })
                            .expect("each twin must install");
                    }
                    for (path, expected) in rows {
                        for host in ["x.example.net", "x.example.net."] {
                            let got = router
                                .lookup(host, path, &Method::Get)
                                .ok()
                                .and_then(|route| route.cluster_id);
                            assert_eq!(
                                got.as_deref(),
                                *expected,
                                "{position:?}, relative on {:?}, absolute first: {absolute_first}, {host}{path}",
                                relative.path,
                            );
                        }
                    }
                }
            }
        }
    }

    /// Wildcard twins, `*.example.net` and `*.example.net.`, are two rules
    /// of one wildcard: the one declared without the dot answers every
    /// request it matches, for both spellings of a concrete host and in
    /// both insertion orders.
    ///
    /// To SEE THIS RED: in `select_tree_rule`, call
    /// `select_tree_rule_of_form` once with its form filter removed, and
    /// drop the `yields_to_relative_twin` skip from `select_listed_rule`.
    #[test]
    fn wildcard_twins_resolve_to_the_relative_spelling_in_either_order() {
        let get_only = |hostname: &str, cluster: &str| HttpFrontend {
            method: Some("GET".to_owned()),
            ..twin(hostname, cluster)
        };
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            for (relative, absolute, rows) in [
                (
                    twin("*.example.net", "REL"),
                    twin("*.example.net.", "ABS"),
                    [(Method::Get, Some("REL")), (Method::Post, Some("REL"))],
                ),
                (
                    get_only("*.example.net", "REL"),
                    twin("*.example.net.", "ABS"),
                    [(Method::Get, Some("REL")), (Method::Post, Some("ABS"))],
                ),
            ] {
                for absolute_first in [false, true] {
                    let mut router = Router::new();
                    let order = if absolute_first {
                        [&absolute, &relative]
                    } else {
                        [&relative, &absolute]
                    };
                    for front in order {
                        router
                            .add_http_front(&HttpFrontend {
                                position,
                                ..front.clone()
                            })
                            .expect("each twin must install");
                    }
                    for (method, expected) in &rows {
                        for host in ["a.example.net", "a.example.net."] {
                            let got = router
                                .lookup(host, "/", method)
                                .ok()
                                .and_then(|route| route.cluster_id);
                            assert_eq!(
                                got.as_deref(),
                                *expected,
                                "{position:?}, absolute first: {absolute_first}, {host} {method:?}",
                            );
                        }
                    }
                }
            }
        }
    }

    /// `P` when the route asks for credentials or denies, `O` when it
    /// forwards, `-` when nothing answers.
    fn protection(router: &Router, host: &str) -> &'static str {
        match router.lookup(host, "/", &Method::Get) {
            Ok(route) if route.required_auth || route.redirect == RedirectPolicy::Unauthorized => {
                "P"
            }
            Ok(_) => "O",
            Err(_) => "-",
        }
    }

    /// The three ways a frontend declared with the dot now answers the
    /// spelling without it ahead of a rule that used to, as
    /// `doc/configure.md` lists them under "A frontend declared with the
    /// dot now answers both spellings". Each row is `(x.example.net,
    /// x.example.net.)`, `P` protected and `O` open. Before this change the
    /// rows answered (a) `O`/`P`, (b) `P`/`O` and (c) `P`/`O`; each answers
    /// `O`/`O` now, an answer the previous release already gave one of the
    /// two spellings. Both insertion orders.
    ///
    /// To SEE THIS RED: make `split_absolute_form` return
    /// `(hostname, HostnameForm::Relative)` unconditionally, which keeps
    /// the dot as before this change: every row reports its old answer.
    #[test]
    fn a_dotted_frontend_answers_the_undotted_spelling_ahead_of_the_rules_that_did() {
        let rule = |hostname: &str, position: RulePosition, protected: bool| HttpFrontend {
            hostname: hostname.to_owned(),
            position,
            required_auth: protected.then_some(true),
            cluster_id: Some(if protected { "P" } else { "O" }.into()),
            ..test_http_frontend()
        };
        let deny_everything = HttpFrontend {
            hostname: "*".to_owned(),
            position: RulePosition::Post,
            cluster_id: None,
            ..test_http_frontend()
        };
        let mut cases = Vec::new();
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            cases.push((
                format!("(a) x. P and x O, both {position:?}"),
                vec![
                    rule("x.example.net.", position, true),
                    rule("x.example.net", position, false),
                ],
            ));
        }
        cases.push((
            "(b) TREE x P, PRE x. O".to_owned(),
            vec![
                rule("x.example.net", RulePosition::Tree, true),
                rule("x.example.net.", RulePosition::Pre, false),
            ],
        ));
        cases.push((
            "(b) POST x P, TREE x. O".to_owned(),
            vec![
                rule("x.example.net", RulePosition::Post, true),
                rule("x.example.net.", RulePosition::Tree, false),
            ],
        ));
        cases.push((
            "(c) TREE *.example.net P, TREE x. O".to_owned(),
            vec![
                rule("*.example.net", RulePosition::Tree, true),
                rule("x.example.net.", RulePosition::Tree, false),
            ],
        ));
        cases.push((
            "(c) TREE /[a-z]+/.example.net P, TREE x. O".to_owned(),
            vec![
                rule("/[a-z]+/.example.net", RulePosition::Tree, true),
                rule("x.example.net.", RulePosition::Tree, false),
            ],
        ));
        cases.push((
            "(c) POST * deny, TREE x. O".to_owned(),
            vec![
                deny_everything,
                rule("x.example.net.", RulePosition::Tree, false),
            ],
        ));

        let mut wrong = Vec::new();
        for (case, fronts) in &cases {
            for reversed in [false, true] {
                let mut router = Router::new();
                let mut order: Vec<&HttpFrontend> = fronts.iter().collect();
                if reversed {
                    order.reverse();
                }
                for front in order {
                    router
                        .add_http_front(front)
                        .expect("each rule must install");
                }
                let answers = (
                    protection(&router, "x.example.net"),
                    protection(&router, "x.example.net."),
                );
                if answers != ("O", "O") {
                    wrong.push(format!("{case}, reversed: {reversed}: {answers:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "expected O/O everywhere: {wrong:#?}");
    }

    /// IDNA maps a trailing U+3002, U+FF0E or U+FF61 to the ASCII dot, so a
    /// hostname ending in one is the absolute form once converted: at every
    /// position it answers both spellings, its rule is removed by its own
    /// spelling, and on the trie `has_hostname` keeps reporting it while a
    /// rule on another path of that spelling stays. Followed by an ASCII
    /// dot it is two trailing dots, which no position folds: it answers as
    /// `x.example.net..` does.
    ///
    /// To SEE THIS RED: in `tree_rule_key`, return
    /// `(converted, declared_form)` whatever `converted_form` is, and drop
    /// its two `debug_assert_eq!`s, which would stop it first. The `TREE`
    /// rule is then stored under `x.example.net.`, a key no lookup carries,
    /// and answers neither spelling.
    #[test]
    fn a_trailing_unicode_full_stop_is_the_absolute_form_at_every_position() {
        for stop in ['\u{3002}', '\u{FF0E}', '\u{FF61}'] {
            let hostname = format!("x.example.net{stop}");
            // IDNA maps the stop to the ASCII dot; the trie key drops it.
            assert_eq!(
                tree_hostname_to_ascii(&hostname).as_deref(),
                Some("x.example.net.")
            );
            assert_eq!(
                tree_rule_key(&hostname),
                Some(("x.example.net".to_owned(), HostnameForm::Absolute))
            );
            let wildcard = format!("*.example.net{stop}");
            for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
                let mut router = Router::new();
                router
                    .add_http_front(&HttpFrontend {
                        position,
                        ..twin(&wildcard, "W")
                    })
                    .expect("a wildcard ending in a Unicode stop installs");
                for host in ["a.example.net", "a.example.net."] {
                    assert_eq!(
                        resolve(&router, host).as_deref(),
                        Some("W"),
                        "{position:?} {wildcard:?} {host}"
                    );
                }
            }
            for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
                let case = format!("{position:?} {hostname:?}");
                let front = HttpFrontend {
                    position,
                    ..twin(&hostname, "U")
                };
                let other_path = HttpFrontend {
                    path: CommandPathRule::prefix("/other".to_owned()),
                    ..twin(&hostname, "OTHER")
                };
                let other_path = HttpFrontend {
                    position,
                    ..other_path
                };
                let mut router = Router::new();
                router.add_http_front(&front).expect(&case);
                router.add_http_front(&other_path).expect(&case);
                for host in ["x.example.net", "x.example.net."] {
                    assert_eq!(
                        resolve(&router, host).as_deref(),
                        Some("U"),
                        "{case} {host}"
                    );
                }
                if position == RulePosition::Tree {
                    assert!(router.has_hostname(&hostname), "{case}");
                }

                router.remove_http_front(&front).expect(&case);
                for host in ["x.example.net", "x.example.net."] {
                    assert_eq!(resolve(&router, host), None, "{case} {host}: removed");
                    assert_eq!(
                        router
                            .lookup(host, "/other", &Method::Get)
                            .ok()
                            .and_then(|route| route.cluster_id)
                            .as_deref(),
                        Some("OTHER"),
                        "{case} {host}/other stays",
                    );
                }
                if position == RulePosition::Tree {
                    assert!(
                        router.has_hostname(&hostname),
                        "{case}: the rule on /other keeps the hostname"
                    );
                }
                router.remove_http_front(&other_path).expect(&case);
                assert_eq!(
                    router.lookup("x.example.net", "/other", &Method::Get).ok(),
                    None,
                    "{case}: both rules removed"
                );
                assert!(!router.has_hostname(&hostname), "{case}: nothing left");
            }

            for hostname in [
                format!("x.example.net{stop}."),
                format!("x.example.net.{stop}"),
            ] {
                for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
                    let mut unicode = Router::new();
                    unicode
                        .add_http_front(&HttpFrontend {
                            position,
                            ..twin(&hostname, "U")
                        })
                        .expect("two trailing dots install as they always did");
                    let mut ascii = Router::new();
                    let ascii_added = ascii.add_http_front(&HttpFrontend {
                        position,
                        ..twin("x.example.net..", "U")
                    });
                    assert!(ascii_added.is_ok(), "{position:?}: x.example.net..");
                    for host in ["x.example.net", "x.example.net.", "x.example.net.."] {
                        assert_eq!(
                            resolve(&unicode, host),
                            resolve(&ascii, host),
                            "{position:?} {hostname:?} {host}: as x.example.net.. answers",
                        );
                    }
                    assert_eq!(
                        resolve(&unicode, "x.example.net"),
                        None,
                        "{position:?} {hostname:?}"
                    );
                    assert_eq!(
                        resolve(&unicode, "x.example.net."),
                        None,
                        "{position:?} {hostname:?}"
                    );
                }
            }
        }
    }

    // ── sozu#1377: IDNA folding must not reach a regex segment ─────────
    //
    // `add_tree_rule`, `remove_tree_rule` and `has_hostname` used to run
    // the WHOLE configured hostname through `idna::domain_to_ascii`,
    // which ASCII-lowercases (measured: `"/\\D+/.example.com"` ->
    // `"/\\d+/.example.com"`, `"/[^\\D]/.example.com"` ->
    // `"/[^\\d]/.example.com"`, `"/API[0-9]/.rx.example.com"` ->
    // `"/api[0-9]/.rx.example.com"`). Folding an uppercase regex escape
    // INVERTS the character class it names -- `\D` is "not a digit",
    // `\d` is "a digit"; `\W`/`\w` and `\S`/`\s` invert the same way --
    // so the stored rule matched the exact COMPLEMENT of what the
    // operator wrote while `sozu frontend list` still echoed the
    // original spelling.
    //
    // `Pre`/`Post` never carried it: `convert_regex_domain_rule` copies a
    // segment's source verbatim and `DomainRule::from_str` takes its case
    // insensitivity from the `RegexBuilder` instead. The tree now agrees:
    // `tree_hostname_to_ascii` normalises only the literal labels and
    // `pattern_trie::compiled_segment` folds case at compile time.

    /// To SEE THIS RED: in `tree_hostname_to_ascii`, replace the whole
    /// body with `::idna::domain_to_ascii(hostname).ok()`, the form the
    /// three call sites carried up to 2.2.1. Both assertions then fail
    /// INVERTED -- `abc.rx.example.com` resolves to `None` and
    /// `777.rx.example.com` to `Some("NOT-A-DIGIT")` -- which is the
    /// defect itself: the rule matches the complement of its source --
    /// `\D` matching a digit.
    #[test]
    fn a_tree_hostname_regex_escape_is_not_case_folded() {
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            "/\\D+/.rx.example.com".as_bytes(),
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(None),
            &Route::ClusterId("NOT-A-DIGIT".into()),
        ));

        let resolve = |hostname: &str| {
            router
                .lookup(hostname, "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
        };

        assert_eq!(
            resolve("777.rx.example.com"),
            None,
            "`\\D+` must NOT match a run of digits; folded to `\\d+` it matched \
             exactly this and nothing else",
        );
        assert_eq!(
            resolve("abc.rx.example.com").as_deref(),
            Some("NOT-A-DIGIT"),
            "`\\D+` is \"one or more non-digits\" and `abc` is three of them",
        );
    }

    /// The negated-class spelling from the report, and the two other
    /// uppercase escapes that invert: `\W` (not a word character) and
    /// `\S` (not whitespace). `[^\D]` is "not a non-digit", i.e. a digit;
    /// folded to `[^\d]` it becomes its own complement.
    ///
    /// To SEE THIS RED: same mutation as
    /// `a_tree_hostname_regex_escape_is_not_case_folded`. Every
    /// `matches` assertion below fails, each with its complement.
    #[test]
    fn every_inverting_uppercase_regex_escape_survives_a_tree_insert() {
        // (segment source, a host label it must match, one it must not)
        for (segment, hit, miss) in [
            ("[^\\D]+", "777", "abc"),
            ("\\W+", "---", "abc"),
            ("\\S+", "abc", "   "),
        ] {
            let mut router = Router::new();
            let hostname = format!("/{segment}/.rx.example.com");
            assert!(
                router.add_tree_rule(
                    hostname.as_bytes(),
                    &PathRule::Prefix("/".to_owned()),
                    &MethodRule::new(None),
                    &Route::ClusterId("ESCAPE".into()),
                ),
                "{hostname} must install",
            );

            let resolve = |hostname: &str| {
                router
                    .lookup(hostname, "/", &Method::Get)
                    .ok()
                    .and_then(|result| result.cluster_id)
            };

            assert_eq!(
                resolve(&format!("{hit}.rx.example.com")).as_deref(),
                Some("ESCAPE"),
                "{segment} must match {hit}",
            );
            assert_eq!(
                resolve(&format!("{miss}.rx.example.com")),
                None,
                "{segment} must not match {miss}",
            );
        }
    }

    /// The other half of the split: a LITERAL label is still a domain
    /// label and still goes through IDNA, in the very same hostname whose
    /// regex segment is copied verbatim. Only a `/`-delimited segment is
    /// exempt -- the same split `convert_regex_domain_rule` and the trie's
    /// `insert_recursive` already make.
    ///
    /// `remove_tree_rule` normalises through the same helper, so the rule
    /// stays addressable: a second spelling of the stored key would make
    /// the frontend permanently un-removable.
    ///
    /// To SEE THIS RED: same mutation as
    /// `a_tree_hostname_regex_escape_is_not_case_folded`. The first
    /// assertion fails with `left: None, right: Some("IDN")` -- the
    /// punycode is right, the folded `\d+` segment is what misses.
    #[test]
    fn a_unicode_label_is_punycoded_while_its_sibling_regex_segment_is_not() {
        let hostname = "/\\D+/.MÜNCHEN.example.com";
        let mut router = Router::new();
        assert!(router.add_tree_rule(
            hostname.as_bytes(),
            &PathRule::Prefix("/".to_owned()),
            &MethodRule::new(None),
            &Route::ClusterId("IDN".into()),
        ));

        // `idna::domain_to_ascii("MÜNCHEN")` -> `"xn--mnchen-3ya"`
        // (measured, and identical label-by-label and whole-domain).
        assert_eq!(
            router
                .lookup("abc.xn--mnchen-3ya.example.com", "/", &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id)
                .as_deref(),
            Some("IDN"),
            "the literal label must still be punycoded and lowercased",
        );

        assert!(
            router.remove_tree_rule(
                hostname.as_bytes(),
                &PathRule::Prefix("/".to_owned()),
                &MethodRule::new(None),
            ),
            "the frontend must still be addressable by the spelling that \
             installed it",
        );
        assert!(
            router
                .lookup("abc.xn--mnchen-3ya.example.com", "/", &Method::Get)
                .is_err(),
            "and removing it must actually unroute it",
        );
    }

    /// The same at the other positions, where one regex matches the whole
    /// host. It kept the literal labels as they were written, and a host comes
    /// in ASCII, so a `PRE` or `POST` frontend whose hostname had a regex and a
    /// Unicode label answered nothing.
    ///
    /// To SEE THIS RED: in `convert_regex_domain_rule`, do not convert the
    /// literal label.
    #[test]
    fn a_unicode_label_beside_a_regex_segment_is_punycoded_at_every_position() {
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            for (hostname, asked) in [
                (
                    "/\\D+/.MÜNCHEN.example.com",
                    "abc.xn--mnchen-3ya.example.com",
                ),
                (
                    "MÜNCHEN./\\D+/.example.com",
                    "xn--mnchen-3ya.abc.example.com",
                ),
                // IDNA maps this full stop to a dot.
                ("/\\D+/.example。com", "abc.example.com"),
            ] {
                assert!(
                    regex_host_routes(position, hostname, asked).is_some(),
                    "{position:?}: {hostname} answers {asked}",
                );
                let other = asked.replace("abc", "123");
                assert_eq!(
                    regex_host_routes(position, hostname, &other),
                    None,
                    "{position:?}: the regex of {hostname} is copied as it is",
                );
            }
        }
    }

    /// A label that is not ASCII and that IDNA refuses can match no host, so
    /// the frontend is refused, at every position. An ASCII one can:
    /// `PRE` and `POST` still take it as it is written.
    ///
    /// To SEE THIS RED: in `convert_regex_domain_rule`, convert the ASCII
    /// labels too, or keep a label that IDNA refuses.
    #[test]
    fn a_label_without_an_ascii_form_is_refused_beside_a_regex_segment() {
        for position in [RulePosition::Pre, RulePosition::Post] {
            let (hostname, asked) = ("/\\D+/.xn--a.example.com", "abc.xn--a.example.com");
            assert!(
                regex_host_routes(position, hostname, asked).is_some(),
                "{position:?}: {hostname} answers {asked}",
            );
        }
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            let mut front = test_http_frontend();
            front.hostname = "/\\D+/.xn--bücher.example.com".to_owned();
            front.position = position;
            let added = Router::new().add_http_front(&front);
            assert!(added.is_err(), "{position:?}: {} is taken", front.hostname);
        }
    }

    // ═══════════════════════════════════════════════════════════════════
    // Property-test harness: sozu#1349, sozu#1351, sozu#1356, sozu#1377
    // ═══════════════════════════════════════════════════════════════════
    //
    // Every regression test above pins ONE fixed example. This harness
    // generates many, against an ORACLE that is independent of the trie:
    // it does not call `pattern_trie::anchored_segment`,
    // `compiled_segment`, `TrieNode::lookup*`, `tree_hostname_to_ascii` or
    // `convert_regex_domain_rule` — reusing any of those would make the
    // oracle agree with the implementation by construction, proving
    // nothing. It is written fresh from `doc/configure.md`'s "Hostname
    // precedence" and "Regex hostname segments" sections and the RFC text
    // those sections cite (RFC 9110 §4.2.3 for case, RFC 9110's own
    // grammar for the wildcard), and it uses the `regex` crate only as a
    // primitive — exactly as `pattern_trie` does — never the router's own
    // wrapping of it.
    //
    // Scope, stated explicitly because it is a deliberate narrowing: every
    // generated rule and every query share the fixed two-label suffix
    // `example.com`, one variable FRONT label, and `MethodRule::new(None)`
    // (matches every method). This is what puts every rule in a scenario
    // on the SAME trie branch, which is where sozu#1351's leak and
    // precedence questions live, and it removes METHOD precedence from
    // the oracle's job — a separate concern with its own existing tests
    // (`case_normalisation_runs_before_the_hostname_precedence_search`
    // and neighbours). PATH does vary — see `PATH_POOL` — because sozu#1351's
    // actual production symptom needs it: with every rule pinned to the
    // SAME path, a literal whose insert would leak onto a regex leaf finds
    // that leaf already carrying an identical `(path, method)`, so
    // `add_tree_rule`'s append-skip condition is always false and the
    // insert is refused before any lookup happens — the leak is real but
    // observable only as `add_tree_rule` returning `false`, never as a
    // routing mismatch. Varying path is what lets the SAME leak surface the
    // way it did in production: an exact rule at one path answering a
    // request for a hostname nobody declared, at a DIFFERENT declared path.
    //
    // The generator is biased, not uniform: `REGEX_CATALOG` is the fixed
    // set of segment shapes that actually bit sozu, `LITERAL_POOL`
    // deliberately overlaps those shapes' `hits` so an exact rule and a
    // regex rule naturally collide on the same host (sozu#1351), case is
    // varied on both the declared rule and the query independently
    // (sozu#1349), declaration order is an explicit Fisher-Yates shuffle
    // driven by the same `Gen` (sozu#1351 again — order must not move an
    // exact-vs-regex verdict, and must move a regex-vs-regex one), and
    // queries cross every generated hit/miss hostname against every path
    // declared anywhere in the scenario, not just the declaring rule's own
    // (sozu#1351's leak crosses fronts, so a query pairing has to as well).
    //
    // Two honesty notes about this harness's own limits, not the router's:
    //
    // - **No reproducible seed.** `quickcheck` 1.1.0's `Gen::new` seeds
    //   from OS entropy with no seed exposed to reproduce a specific run,
    //   unlike the FoundationDB-style simulators `doc/testing.md` §5
    //   describes (`SOZU_UDP_SIM_SEED` and friends). A failing CI run here
    //   is reproduced by RE-RUNNING locally with a raised `QUICKCHECK_TESTS`
    //   (this property's generator is dense enough that a real regression
    //   reappears quickly), not by replaying the failing seed — there is
    //   none to replay. Not fixed in this changeset.
    // - **The anchoring convention is shared, not external.** This oracle's
    //   `\A(?:source)\z` case-insensitive anchoring matches
    //   `doc/configure.md`'s "Regex hostname segments" section — but that
    //   section's prose was itself ADDED by the sozu#1356 fix this harness
    //   is supposed to catch a regression of. So for the GROUPING half of
    //   that anchoring, the oracle and the implementation share a
    //   convention rather than the oracle checking against an independent
    //   spec; a regression that un-groups BOTH the doc and the code back to
    //   their pre-#1356 form would not be caught by prose comparison alone
    //   — it is caught here because the oracle's grouping is also
    //   independently reasoned from what `|`'s precedence in a regex
    //   grammar requires, the same reasoning #1356's own fix commit gives.
    //   The CASE-FOLDING half (`(?i)`) is genuinely independent, derived
    //   straight from RFC 9110 §4.2.3, not from anything #1356 or #1377
    //   added to `doc/configure.md`.

    /// One `/regex/` hostname segment source this harness declares, with
    /// concrete labels independently reasoned to match or not match it
    /// under `\A(?:source)\z` compiled case-insensitively — the anchoring
    /// `doc/configure.md` documents and sozu#1356 restored, built fresh
    /// here rather than borrowed from `anchored_segment`.
    struct RegexCase {
        source: &'static str,
        /// Whole-label matches for one branch of the pattern.
        hits: &'static [&'static str],
        /// Labels that must NOT match under the documented semantics, but
        /// that a pre-fix implementation matched: a half-anchored
        /// alternation branch (sozu#1356 — `axx`, `xxb`, the bare
        /// substring `zzbzz` for a 3-way alternation's ungrouped middle
        /// branch) or the inverted class an ASCII-lowercase fold produces
        /// (sozu#1377 — folding `\D` into `\d` turns "not a digit" into
        /// "a digit").
        misses: &'static [&'static str],
    }

    const REGEX_CATALOG: &[RegexCase] = &[
        RegexCase {
            source: "a|b",
            hits: &["a", "b"],
            misses: &["axx", "xxb", "xx"],
        },
        RegexCase {
            source: "a|b|c",
            // The 3-branch case two branches cannot express: ungrouped,
            // the MIDDLE branch of `\Aa|b|c\z` keeps NEITHER anchor and
            // matches as a bare substring anywhere in the label.
            hits: &["a", "b", "c"],
            misses: &["axx", "xxc", "zzbzz", "bzz", "zzb"],
        },
        RegexCase {
            source: "api|admin",
            // `doc/configure.md`'s own worked example for sozu#1356.
            hits: &["api", "admin"],
            misses: &["apifoo", "xadmin"],
        },
        RegexCase {
            source: "\\D+",
            // sozu#1377's own measured shape: folded to `\d+`, this
            // matched digits and rejected letters — the complement.
            hits: &["abc", "xyz"],
            misses: &["777", "42"],
        },
        RegexCase {
            source: "\\W+",
            hits: &["---", "..."],
            misses: &["abc", "42a"],
        },
        RegexCase {
            source: "\\S+",
            hits: &["abc", "777"],
            // Folded to `\s`, this would match ONLY whitespace; no ASCII
            // hostname label the wire ever admits can carry one, but
            // `Router::lookup` takes a plain `&str` and does not itself
            // re-validate the charset, so the harness can still probe it.
            misses: &[" "],
        },
        RegexCase {
            source: "[^\\D]+",
            // sozu#1377's negated-class shape from the issue itself:
            // "not a non-digit" is a digit; folded it becomes its own
            // complement.
            hits: &["777", "42"],
            misses: &["abc"],
        },
        RegexCase {
            source: "API[0-9]",
            // An uppercase literal INSIDE a class: must still meet the
            // lowercased lookup key by folding at compile time, not by
            // folding the stored source (which would invert the escapes
            // above in the very same pass).
            hits: &["api7", "API7", "ApI4"],
            misses: &["apiZ"],
        },
        RegexCase {
            source: "test[0-9]",
            // sozu#1351's own shape: `test4` is also `LITERAL_POOL`'s
            // exact-rule text, so a literal `test4` rule and this regex
            // rule collide on the same host with decent probability.
            hits: &["test4", "TEST7", "Test9"],
            misses: &["testA", "test10x"],
        },
        RegexCase {
            source: "[a-z]+[0-9]",
            hits: &["test4", "cdn1"],
            misses: &["4test", "TEST"],
        },
    ];

    /// Literal exact-rule candidates. Deliberately overlapping with
    /// `REGEX_CATALOG`'s `hits` — `test4`, `api`, `admin`, `a`, `b`, `c`
    /// all reappear there — so an exact rule and an overlapping regex
    /// rule land in the SAME generated scenario often enough to exercise
    /// sozu#1351 without hand-injecting a forced pair.
    const LITERAL_POOL: &[&str] = &[
        "a", "b", "c", "api", "admin", "test4", "test7", "test9", "TEST4", "API7", "abc", "777",
        "42", "cdn1", "zz", "apifoo", "xadmin",
    ];

    /// Declared-path candidates. Small and deliberately NOT elaborate: the
    /// production shape of sozu#1351 needs exactly two rules at two
    /// different paths (reproduced live against the reverted fix: an exact
    /// `test4.example.com` frontend at `/other` leaking onto the
    /// `/test[0-9]/.example.com` regex family, answering `test7.example.com`
    /// requests for `/other`). `"/"` is a prefix of every other entry here
    /// and is weighted to appear often, so a scenario still frequently
    /// declares two fronts at the SAME path (exercising the harness's
    /// pre-existing hostname-only coverage) as well as at different ones
    /// (exercising the path dimension this fixes). Every entry is used only
    /// as a `PathRule::Prefix`; `PathRule::Equals`/`PathRule::Regex` are not
    /// generated — see the module doc comment for why method stays fixed
    /// too, and the same reasoning applies here: sozu#1351 needs two
    /// declared paths to differ, not the full path-matching precedence
    /// surface, which has its own existing tests.
    const PATH_POOL: &[&str] = &["/", "/", "/other", "/api", "/only"];

    /// The dot-separated FRONT label of a generated Tree-position
    /// hostname rule. Every rule in a [`Scenario`] shares the fixed
    /// trailing `example.com` — see the harness's module-level doc
    /// comment for why.
    #[derive(Clone, Copy, Debug)]
    enum FrontLabel {
        /// A literal label, in whatever case the generator chose.
        /// `tree_hostname_to_ascii` case-folds it on insert (sozu#1377).
        Literal(&'static str),
        /// The leftmost-only wildcard, exactly one label.
        Wildcard,
        /// A `/regex/` segment, addressed into [`REGEX_CATALOG`].
        Regex(usize),
    }

    /// Dedup identity for a [`FrontLabel`] within one scenario. Two
    /// literals that differ only by case must be treated as the SAME
    /// front: `add_tree_rule` case-folds them to the same trie node, and
    /// generating both would silently drop one rule's cluster id from the
    /// harness's own model — a harness bug, not something under test.
    #[derive(Clone, PartialEq, Eq, Debug)]
    enum FrontKey {
        Literal(String),
        Wildcard,
        Regex(usize),
    }

    impl From<FrontLabel> for FrontKey {
        fn from(front: FrontLabel) -> Self {
            match front {
                FrontLabel::Literal(text) => FrontKey::Literal(text.to_ascii_lowercase()),
                FrontLabel::Wildcard => FrontKey::Wildcard,
                FrontLabel::Regex(idx) => FrontKey::Regex(idx),
            }
        }
    }

    #[derive(Clone, Debug)]
    struct GenRule {
        front: FrontLabel,
        /// This rule's OWN declared path, from [`PATH_POOL`]. Every front
        /// carries exactly one `(path, route)` pair in this harness's
        /// model — one `add_tree_rule` call per generated front — so there
        /// is no within-one-hostname path-precedence list to model; only
        /// whether THIS front's path serves a given query path.
        path: &'static str,
        cluster: String,
    }

    /// One generated case: a set of Tree-position rules, in DECLARATION
    /// order (already shuffled — see [`Scenario::arbitrary`]), and a set
    /// of (hostname, path) queries to look up against them.
    #[derive(Clone, Debug)]
    struct Scenario {
        rules: Vec<GenRule>,
        queries: Vec<(String, String)>,
    }

    fn render_hostname(front: FrontLabel) -> String {
        match front {
            FrontLabel::Literal(text) => format!("{text}.example.com"),
            FrontLabel::Wildcard => "*.example.com".to_owned(),
            FrontLabel::Regex(idx) => format!("/{}/.example.com", REGEX_CATALOG[idx].source),
        }
    }

    /// The oracle's OWN anchoring: `\A(?:source)\z`, case-insensitive.
    /// Built fresh from `doc/configure.md`'s "Regex hostname segments"
    /// section and the sozu#1356 fix's stated invariant, not by calling
    /// `pattern_trie::anchored_segment` or `compiled_segment`. Using the
    /// `regex` crate as a primitive is not reusing the implementation:
    /// regex matching itself is not what any of the four issues broke —
    /// Sozu's own anchoring, grouping and case handling around it is.
    fn oracle_regex_matches(source: &str, label: &str) -> bool {
        let pattern = format!("(?i)\\A(?:{source})\\z");
        Regex::new(&pattern)
            .unwrap_or_else(|error| {
                panic!("the harness's own catalog regex {source:?} must compile: {error}")
            })
            .is_match(label.as_bytes())
    }

    fn front_label_matches(front: FrontLabel, query_label: &str) -> bool {
        match front {
            FrontLabel::Literal(text) => text.eq_ignore_ascii_case(query_label),
            FrontLabel::Wildcard => !query_label.is_empty(),
            FrontLabel::Regex(idx) => oracle_regex_matches(REGEX_CATALOG[idx].source, query_label),
        }
    }

    /// Whether `front` (this harness's stand-in for one declared Tree
    /// rule) matches the full hostname `query` — case-insensitively on
    /// the fixed `example.com` suffix (RFC 9110 §4.2.3, sozu#1349) and
    /// per [`front_label_matches`] on the one variable label.
    fn oracle_hostname_matches(front: FrontLabel, query: &str) -> bool {
        let mut labels = query.split('.');
        let (Some(first), Some(second), Some(third), None) =
            (labels.next(), labels.next(), labels.next(), labels.next())
        else {
            return false;
        };
        second.eq_ignore_ascii_case("example")
            && third.eq_ignore_ascii_case("com")
            && front_label_matches(front, first)
    }

    /// `PathRule::Prefix` semantics (`PathRule::matches`, `router/mod.rs`):
    /// a rule matches iff the query path starts with the declared path's
    /// bytes. Every generated front carries exactly one path, so there is
    /// no longest-prefix tie-break to model here — see [`GenRule::path`].
    fn oracle_path_matches(rule_path: &str, query_path: &str) -> bool {
        query_path.starts_with(rule_path)
    }

    /// The oracle's precedence search, stated in `doc/configure.md` under
    /// "Hostname precedence" and restored by sozu#1351: the EXACT name,
    /// then a REGEX segment (the first declared among those that match),
    /// then the `*` WILDCARD — each candidate accepted only when it ALSO
    /// serves this request's path (`Router::lookup` hands the trie the
    /// same path-serving predicate it uses on the winner, so a hostname
    /// candidate that matches but does not serve this path is skipped
    /// rather than ending the search — `doc/configure.md`, "Hostname
    /// precedence": "a search, not a filter"). Exact-vs-regex hostname
    /// precedence is checked in a pass that does not depend on `rules`'
    /// order at all — the documented, order-independent half of the
    /// invariant sozu#1351 restored. Regex-vs-regex precedence is "first
    /// in `rules`' own order that matches (hostname AND path)" — the half
    /// that DOES still depend on declaration order, by design
    /// (`doc/configure.md`, "Regex hostname segments").
    fn oracle_lookup<'r>(rules: &'r [GenRule], hostname: &str, path: &str) -> Option<&'r str> {
        let serves = |rule: &&GenRule| {
            oracle_hostname_matches(rule.front, hostname) && oracle_path_matches(rule.path, path)
        };
        rules
            .iter()
            .find(|rule| matches!(rule.front, FrontLabel::Literal(_)) && serves(rule))
            .or_else(|| {
                rules
                    .iter()
                    .find(|rule| matches!(rule.front, FrontLabel::Regex(_)) && serves(rule))
            })
            .or_else(|| {
                rules
                    .iter()
                    .find(|rule| matches!(rule.front, FrontLabel::Wildcard) && serves(rule))
            })
            .map(|rule| rule.cluster.as_str())
    }

    /// Vary the case of `s`: as declared, all-uppercase, all-lowercase, or
    /// a per-character random mix — independently of whatever case the
    /// OTHER side (rule vs. query) picked, so RFC 9110 §4.2.3
    /// case-insensitivity (sozu#1349) is exercised on both sides and not
    /// just one.
    fn case_variant(g: &mut Gen, s: &str) -> String {
        match u8::arbitrary(g) % 4 {
            0 => s.to_owned(),
            1 => s.to_ascii_uppercase(),
            2 => s.to_ascii_lowercase(),
            _ => s
                .chars()
                .map(|c| {
                    if bool::arbitrary(g) {
                        c.to_ascii_uppercase()
                    } else {
                        c.to_ascii_lowercase()
                    }
                })
                .collect(),
        }
    }

    fn push_unique_front(
        front: FrontLabel,
        path: &'static str,
        rules: &mut Vec<GenRule>,
        seen: &mut Vec<FrontKey>,
    ) {
        let key = FrontKey::from(front);
        if seen.contains(&key) {
            return;
        }
        seen.push(key);
        let cluster = format!("C{}", rules.len());
        rules.push(GenRule {
            front,
            path,
            cluster,
        });
    }

    /// One hit and one miss hostname sample per declared front (see
    /// [`RegexCase`]'s doc comment for what those pin), plus three
    /// universal hostname probes every scenario gets regardless of what it
    /// declared: an unrelated host that must match nothing, the bare
    /// suffix with the front label dropped entirely (must miss even a
    /// declared wildcard, which stands for exactly one label and not
    /// zero), and its uppercase spelling.
    ///
    /// Each hit hostname is queried at EVERY distinct path declared
    /// anywhere in the scenario, not just its own front's path — sozu#1351's
    /// leak crosses fronts (an exact rule's cluster answering a DIFFERENT
    /// hostname, at whatever path THAT hostname's own rule declared), so a
    /// query pairing that only ever asked a front's own path could not
    /// observe it. Miss hostnames and the universal probes are checked only
    /// at their own front's path (or `/`): they exist to confirm a mismatch
    /// does not appear where none is expected, which does not need the
    /// cross product.
    fn push_hit_queries(
        g: &mut Gen,
        label: &str,
        declared_paths: &[&str],
        queries: &mut Vec<(String, String)>,
    ) {
        for &path in declared_paths {
            queries.push((
                format!("{}.example.com", case_variant(g, label)),
                path.to_owned(),
            ));
        }
    }

    fn generate_queries(g: &mut Gen, rules: &[GenRule]) -> Vec<(String, String)> {
        let mut queries = Vec::new();
        let mut declared_paths: Vec<&str> = rules.iter().map(|rule| rule.path).collect();
        declared_paths.sort_unstable();
        declared_paths.dedup();

        for rule in rules {
            match rule.front {
                FrontLabel::Literal(text) => {
                    push_hit_queries(g, text, &declared_paths, &mut queries);
                }
                FrontLabel::Wildcard => {
                    let label = *g.choose(LITERAL_POOL).unwrap_or(&"zz");
                    push_hit_queries(g, label, &declared_paths, &mut queries);
                }
                FrontLabel::Regex(idx) => {
                    let case = &REGEX_CATALOG[idx];
                    if let Some(&hit) = g.choose(case.hits) {
                        push_hit_queries(g, hit, &declared_paths, &mut queries);
                    }
                    if let Some(miss) = g.choose(case.misses) {
                        queries.push((
                            format!("{}.example.com", case_variant(g, miss)),
                            rule.path.to_owned(),
                        ));
                    }
                }
            }
        }

        queries.push((
            format!("{}.example.com", case_variant(g, "unmatched-host")),
            "/".to_owned(),
        ));
        queries.push(("example.com".to_owned(), "/".to_owned()));
        queries.push(("EXAMPLE.COM".to_owned(), "/".to_owned()));

        queries
    }

    impl Arbitrary for Scenario {
        fn arbitrary(g: &mut Gen) -> Self {
            let mut rules = Vec::new();
            let mut seen_keys = Vec::new();

            let pick_path = |g: &mut Gen| {
                *g.choose(PATH_POOL)
                    .expect("PATH_POOL is a non-empty const slice")
            };

            // With even odds, include the wildcard: it participates in
            // every precedence chain and costs only one extra rule.
            if bool::arbitrary(g) {
                let path = pick_path(g);
                push_unique_front(FrontLabel::Wildcard, path, &mut rules, &mut seen_keys);
            }

            // 1..=3 additional fronts, each independently a regex segment
            // or a literal drawn from the overlap-biased pool, each with
            // its own independently chosen path.
            let extra = 1 + (u8::arbitrary(g) % 3);
            for _ in 0..extra {
                if bool::arbitrary(g) {
                    let idx = usize::from(u8::arbitrary(g)) % REGEX_CATALOG.len();
                    let path = pick_path(g);
                    push_unique_front(FrontLabel::Regex(idx), path, &mut rules, &mut seen_keys);
                } else {
                    let text = *g
                        .choose(LITERAL_POOL)
                        .expect("LITERAL_POOL is a non-empty const slice");
                    let path = pick_path(g);
                    push_unique_front(FrontLabel::Literal(text), path, &mut rules, &mut seen_keys);
                }
            }

            // Declaration order is itself under test (sozu#1351): shuffle
            // with a Fisher-Yates driven by the same `Gen`, independent of
            // insertion order above.
            for i in (1..rules.len()).rev() {
                let j = usize::from(u8::arbitrary(g)) % (i + 1);
                rules.swap(i, j);
            }

            let queries = generate_queries(g, &rules);
            Scenario { rules, queries }
        }

        fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
            let mut shrunk = Vec::new();

            for i in 0..self.rules.len() {
                let mut rules = self.rules.clone();
                rules.remove(i);
                shrunk.push(Scenario {
                    rules,
                    queries: self.queries.clone(),
                });
            }

            for i in 0..self.queries.len() {
                let mut queries = self.queries.clone();
                queries.remove(i);
                shrunk.push(Scenario {
                    rules: self.rules.clone(),
                    queries,
                });
            }

            Box::new(shrunk.into_iter())
        }
    }

    /// Every catalog entry's own `hits`/`misses` verdicts, checked against
    /// nothing but [`oracle_regex_matches`] — a self-check that the
    /// harness's table is internally consistent BEFORE it is trusted to
    /// judge the router. This does not touch `Router` or `TrieNode` at
    /// all.
    #[test]
    fn regex_catalog_samples_match_their_own_documented_semantics() {
        for case in REGEX_CATALOG {
            for hit in case.hits {
                assert!(
                    oracle_regex_matches(case.source, hit),
                    "{:?} must match {hit:?} under \\A(?:...)\\z case-insensitive",
                    case.source,
                );
            }
            for miss in case.misses {
                assert!(
                    !oracle_regex_matches(case.source, miss),
                    "{:?} must NOT match {miss:?} under \\A(?:...)\\z case-insensitive",
                    case.source,
                );
            }
        }
    }

    /// Build the rules `scenario` declares into a fresh [`Router`], in
    /// its own declaration order, then check every query against both the
    /// oracle and the router.
    fn oracle_matches_router(scenario: Scenario) -> TestResult {
        if scenario.rules.is_empty() {
            return TestResult::discard();
        }

        let mut router = Router::new();
        for rule in &scenario.rules {
            let hostname = render_hostname(rule.front);
            // A refused insert here is not automatically dismissed as a
            // harness artifact: sozu#1351's own mechanism (a literal
            // resolving through a matching regex segment because
            // `TrieNode::lookup_mut`'s guard is gone) can make this EXACT
            // call return `false`, when the two fronts' generated paths
            // happen to coincide -- see the module doc comment. Every
            // front here is still unique (`FrontKey`-deduped) and every
            // catalog regex compiles standalone, so a refusal is real
            // signal either way: fail loudly and report it rather than
            // silently skipping the rule, which would just hide the
            // question inside a `None` at lookup time instead of at
            // insert time.
            if !router.add_tree_rule(
                hostname.as_bytes(),
                &PathRule::Prefix(rule.path.to_owned()),
                &MethodRule::new(None),
                &Route::ClusterId(rule.cluster.as_str().into()),
            ) {
                eprintln!(
                    "INSERT REFUSED hostname={hostname:?} path={:?} cluster={:?} \
                     declared-so-far={:?}",
                    rule.path,
                    rule.cluster,
                    scenario
                        .rules
                        .iter()
                        .map(|r| (render_hostname(r.front), r.path))
                        .collect::<Vec<_>>(),
                );
                return TestResult::failed();
            }
        }

        for (hostname, path) in &scenario.queries {
            let expected = oracle_lookup(&scenario.rules, hostname, path);
            let actual = router
                .lookup(hostname, path, &Method::Get)
                .ok()
                .and_then(|result| result.cluster_id);

            if expected != actual.as_deref() {
                let declared: Vec<(String, &str)> = scenario
                    .rules
                    .iter()
                    .map(|rule| (render_hostname(rule.front), rule.path))
                    .collect();
                eprintln!(
                    "MISMATCH host={hostname:?} path={path:?} expected={expected:?} \
                     actual={actual:?} declared (in order, with path)={declared:?}",
                );
                return TestResult::failed();
            }
        }

        TestResult::passed()
    }

    /// Request headers for a header-predicate lookup: first occurrence,
    /// names compared case-insensitively — the contract
    /// `FrontRequestHeaders` (`crates/proto/src/protocol/mux/router.rs`) implements
    /// over a real request.
    struct TestHeaders<'a>(&'a [(&'a str, &'a str)]);

    impl RequestHeaders for TestHeaders<'_> {
        fn header(&self, name: &[u8]) -> Option<&[u8]> {
            self.0
                .iter()
                .find(|(key, _)| key.as_bytes().eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_bytes())
        }
    }

    fn predicate(name: &str, kind: HeaderMatchKind, value: Option<&str>) -> HeaderPredicate {
        HeaderPredicate {
            name: name.to_owned(),
            kind: kind as i32,
            value: value.map(str::to_owned),
        }
    }

    fn routed_by_headers(router: &Router, path: &str, headers: &[(&str, &str)]) -> Option<String> {
        router
            .lookup_with_headers("example.com", path, &Method::Get, &TestHeaders(headers))
            .ok()
            .and_then(|route| route.cluster_id)
            .map(|id| id.to_string())
    }

    /// sozu-proxy/sozu#1253: a canary frontend that differs from its base
    /// only by a header predicate serves exactly the requests carrying the
    /// header, whichever of the two was declared first and in every rule
    /// position. Before predicates were a routing input, the two frontends
    /// had one identity, so the second addition was refused.
    #[test]
    fn a_header_predicate_canary_outranks_its_base_in_any_declaration_order() {
        let canary_predicates = vec![predicate(
            "X-Canary",
            HeaderMatchKind::Exact,
            Some("always"),
        )];
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            for path in [
                CommandPathRule::prefix("/api".to_owned()),
                CommandPathRule::equals("/api".to_owned()),
            ] {
                for canary_first in [false, true] {
                    let base = HttpFrontend {
                        cluster_id: Some("stable".into()),
                        path: path.clone(),
                        position,
                        ..test_http_frontend()
                    };
                    let canary = HttpFrontend {
                        cluster_id: Some("canary".into()),
                        header_predicates: canary_predicates.clone(),
                        ..base.clone()
                    };
                    let mut router = Router::new();
                    let order = if canary_first {
                        [&canary, &base]
                    } else {
                        [&base, &canary]
                    };
                    for front in order {
                        router
                            .add_http_front(front)
                            .expect("a canary and its base must coexist");
                    }

                    let context = format!("{position:?} {path:?} canary_first={canary_first}");
                    assert_eq!(
                        routed_by_headers(&router, "/api", &[("x-canary", "always")]).as_deref(),
                        Some("canary"),
                        "{context}: a request carrying the header must reach the canary",
                    );
                    assert_eq!(
                        routed_by_headers(&router, "/api", &[]).as_deref(),
                        Some("stable"),
                        "{context}: a request without the header must reach the base",
                    );
                    assert_eq!(
                        routed_by_headers(&router, "/api", &[("X-Canary", "Always")]).as_deref(),
                        Some("stable"),
                        "{context}: an exact value is compared byte for byte",
                    );
                    assert_eq!(
                        router
                            .lookup("example.com", "/api", &Method::Get)
                            .ok()
                            .and_then(|route| route.cluster_id)
                            .as_deref(),
                        Some("stable"),
                        "{context}: a header-less lookup never matches a predicated rule",
                    );
                }
            }
        }
    }

    /// Predicates are a conjunction; names match case-insensitively; the
    /// first occurrence of a header answers; a `regex` value matches the
    /// WHOLE value, like a `REGEX` path rule; `present` accepts any value,
    /// the empty one included.
    #[test]
    fn header_predicates_hold_together_with_their_documented_semantics() {
        let mut router = Router::new();
        let front = HttpFrontend {
            cluster_id: Some("eu-beta".into()),
            header_predicates: vec![
                predicate("x-region", HeaderMatchKind::Regex, Some("eu-.*")),
                predicate("X-BETA", HeaderMatchKind::Present, None),
            ],
            ..test_http_frontend()
        };
        router.add_http_front(&front).expect("valid predicates");
        router
            .add_http_front(&test_http_frontend())
            .expect("the base frontend");

        let route = |headers: &[(&str, &str)]| routed_by_headers(&router, "/", headers);
        assert_eq!(
            route(&[("X-Region", "eu-west"), ("x-beta", "")]).as_deref(),
            Some("eu-beta")
        );
        assert_eq!(
            route(&[("X-Region", "eu-west")]).as_deref(),
            Some("cluster"),
            "every predicate must hold",
        );
        assert_eq!(
            route(&[("X-Region", "us-eu-west"), ("x-beta", "1")]).as_deref(),
            Some("cluster"),
            "a regex is anchored at the start of the value",
        );
        assert_eq!(
            route(&[
                ("X-Region", "us-east"),
                ("X-Region", "eu-west"),
                ("x-beta", "1")
            ])
            .as_deref(),
            Some("cluster"),
            "only the first occurrence of a header answers",
        );
    }

    /// Removing a frontend removes the rule of exactly its predicates: the
    /// base survives the canary's removal and the reverse, and a removal
    /// that spells the same conjunction in another order or case finds it.
    #[test]
    fn removing_a_predicated_frontend_leaves_its_base_and_the_reverse() {
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            let base = HttpFrontend {
                cluster_id: Some("stable".into()),
                position,
                ..test_http_frontend()
            };
            let canary = HttpFrontend {
                cluster_id: Some("canary".into()),
                header_predicates: vec![
                    predicate("X-Canary", HeaderMatchKind::Present, None),
                    predicate("X-Tenant", HeaderMatchKind::Exact, Some("acme")),
                ],
                ..base.clone()
            };
            let canary_respelled = HttpFrontend {
                header_predicates: vec![
                    predicate("x-tenant", HeaderMatchKind::Exact, Some("acme")),
                    predicate("x-canary", HeaderMatchKind::Present, None),
                ],
                ..canary.clone()
            };
            let canary_headers = [("X-Canary", "1"), ("X-Tenant", "acme")];

            let mut router = Router::new();
            router.add_http_front(&base).expect("base");
            router.add_http_front(&canary).expect("canary");
            assert!(
                router.add_http_front(&canary_respelled).is_err(),
                "{position:?}: a respelled conjunction is the same rule",
            );
            router
                .remove_http_front(&canary_respelled)
                .expect("a respelled removal must find the canary");
            assert_eq!(
                routed_by_headers(&router, "/", &canary_headers).as_deref(),
                Some("stable"),
                "{position:?}: the base must survive the canary's removal",
            );

            router.add_http_front(&canary).expect("canary again");
            router.remove_http_front(&base).expect("base removal");
            assert_eq!(
                routed_by_headers(&router, "/", &canary_headers).as_deref(),
                Some("canary"),
                "{position:?}: the canary must survive the base's removal",
            );
            assert_eq!(
                routed_by_headers(&router, "/", &[]),
                None,
                "{position:?}: without its base, a request lacking the header has no route",
            );
        }
    }

    /// A hostname whose only rules are predicated, none holding, hands the
    /// request to the next hostname candidate instead of ending the lookup
    /// (the sozu#1351 shape): the trie's acceptance predicate sees headers.
    #[test]
    fn an_unsatisfied_predicated_hostname_falls_through_to_the_wildcard() {
        let mut router = Router::new();
        router
            .add_http_front(&HttpFrontend {
                cluster_id: Some("wildcard".into()),
                hostname: "*.example.com".to_owned(),
                ..test_http_frontend()
            })
            .expect("wildcard");
        router
            .add_http_front(&HttpFrontend {
                cluster_id: Some("exact".into()),
                hostname: "www.example.com".to_owned(),
                header_predicates: vec![predicate("X-Canary", HeaderMatchKind::Present, None)],
                ..test_http_frontend()
            })
            .expect("predicated exact host");

        let route = |headers: &[(&str, &str)]| {
            router
                .lookup_with_headers("www.example.com", "/", &Method::Get, &TestHeaders(headers))
                .ok()
                .and_then(|route| route.cluster_id)
                .map(|id| id.to_string())
        };
        assert_eq!(route(&[("x-canary", "")]).as_deref(), Some("exact"));
        assert_eq!(route(&[]).as_deref(), Some("wildcard"));
    }

    /// A predicate no request could satisfy, or that cannot be compiled, is
    /// refused at frontend addition — which `validate_frontend_request`
    /// (`crates/bin/src/command/requests.rs`) also runs in the main process — and
    /// the error carries the predicate's index, never its name or value.
    #[test]
    fn unusable_header_predicates_are_refused_without_echoing_them() {
        let refused = [
            predicate("Host", HeaderMatchKind::Exact, Some("example.com")),
            predicate("cookie", HeaderMatchKind::Present, None),
            predicate("X Bad", HeaderMatchKind::Present, None),
            predicate("", HeaderMatchKind::Present, None),
            predicate("X-Debug", HeaderMatchKind::Present, Some("1")),
            predicate("X-Tenant", HeaderMatchKind::Exact, None),
            predicate("X-Tenant", HeaderMatchKind::Regex, None),
            predicate("X-Tenant", HeaderMatchKind::Exact, Some("a\r\nb")),
            predicate("X-Tenant", HeaderMatchKind::Regex, Some("a)(b")),
            HeaderPredicate {
                name: "X-Tenant".to_owned(),
                kind: 42,
                value: None,
            },
        ];
        for bad in refused {
            let mut router = Router::new();
            let front = HttpFrontend {
                header_predicates: vec![
                    predicate("X-Valid", HeaderMatchKind::Present, None),
                    bad.clone(),
                ],
                ..test_http_frontend()
            };
            let error = router
                .add_http_front(&front)
                .expect_err("an unusable predicate must be refused");
            assert!(
                matches!(error, RouterError::InvalidHeaderPredicate { index: 1, .. }),
                "{bad:?}: unexpected {error}",
            );
            let message = error.to_string();
            assert!(
                !message.contains("X-Tenant") && !message.contains("example.com"),
                "the error must not echo the predicate: {message}",
            );
            assert!(router.tree.is_empty(), "a refused frontend adds no rule");
        }
    }

    quickcheck! {
        fn qc_router_hostname_resolution_matches_the_documented_semantics(scenario: Scenario) -> TestResult {
            oracle_matches_router(scenario)
        }
    }

    // ── Explicit priorities (sozu-proxy/sozu#1963) ──────────────────────
    //
    // The documented rule is short: within the PRE list, one trie leaf or the
    // POST list, the matching rule of the highest priority answers, and all
    // that decided before decides between rules of one priority.

    const POSITIONS: [RulePosition; 3] =
        [RulePosition::Pre, RulePosition::Tree, RulePosition::Post];

    /// A frontend of `example.com` that forwards to `cluster`.
    fn front_with_priority(
        cluster: &str,
        priority: Option<i32>,
        path: CommandPathRule,
        method: Option<&str>,
    ) -> HttpFrontend {
        HttpFrontend {
            cluster_id: Some(cluster.into()),
            path,
            method: method.map(str::to_owned),
            priority,
            ..test_http_frontend()
        }
    }

    /// A router holding `fronts` at `position`, added in that order.
    fn router_at<'f>(
        position: RulePosition,
        fronts: impl IntoIterator<Item = &'f HttpFrontend>,
    ) -> Router {
        let mut router = Router::new();
        for front in fronts {
            router
                .add_http_front(&HttpFrontend {
                    position,
                    ..front.clone()
                })
                .unwrap_or_else(|error| panic!("{position:?} {front:?} must install: {error}"));
        }
        router
    }

    /// `winner` and `loser` both match a `GET` for `/ab` with these headers:
    /// `winner` answers in every position and whichever was added first.
    fn assert_wins_in_either_order(
        winner: &HttpFrontend,
        loser: &HttpFrontend,
        headers: &[(&str, &str)],
        case: &str,
    ) {
        for position in POSITIONS {
            for alone in [winner, loser] {
                assert_eq!(
                    routed_by_headers(&router_at(position, [alone]), "/ab", headers).as_deref(),
                    alone.cluster_id.as_deref(),
                    "{case}, {position:?}: each rule must match the request by itself",
                );
            }
            for order in [[winner, loser], [loser, winner]] {
                assert_eq!(
                    routed_by_headers(&router_at(position, order), "/ab", headers).as_deref(),
                    winner.cluster_id.as_deref(),
                    "{case}, {position:?}, {:?} added first",
                    order[0].cluster_id,
                );
            }
        }
    }

    /// Two overlapping rules that only the order of addition told apart are
    /// told apart by their priority, whichever was added first: two `REGEX`,
    /// two exact paths, two prefixes of one length, with and without a method.
    ///
    /// To SEE THIS RED: in `insert_by_priority`, push the rule at the end of
    /// the list (and drop its assertion and the one of `select_by_priority`):
    /// `LOW` answers from `PRE` when it was added first. Or let
    /// `select_by_priority` hand the whole list to `select`: `LOW` answers from
    /// the trie, where the last of two rules without a method wins.
    #[test]
    fn a_priority_beats_the_order_of_addition() {
        let regex = |value: &str| CommandPathRule::regex(value.to_owned());
        let equals = || CommandPathRule::equals("/ab".to_owned());
        let prefix = || CommandPathRule::prefix("/ab".to_owned());
        for (case, high, low) in [
            ("two regexes", (regex("/a.*"), None), (regex("/.*"), None)),
            (
                "two regexes with the method",
                (regex("/a.*"), Some("GET")),
                (regex("/.*"), Some("GET")),
            ),
            (
                "an exact path and a regex",
                (equals(), None),
                (regex("/.*"), None),
            ),
            (
                "a regex and an exact path",
                (regex("/.*"), None),
                (equals(), None),
            ),
            (
                "two exact paths",
                (equals(), None),
                (CommandPathRule::equals_path("/ab".to_owned()), None),
            ),
            (
                "one prefix, the method on the first",
                (prefix(), Some("GET")),
                (prefix(), None),
            ),
            (
                "one prefix, the method on the second",
                (prefix(), None),
                (prefix(), Some("GET")),
            ),
        ] {
            for priority in [1, 10, i32::MAX] {
                assert_wins_in_either_order(
                    &front_with_priority("HIGH", Some(priority), high.0.clone(), high.1),
                    &front_with_priority("LOW", None, low.0.clone(), low.1),
                    &[],
                    case,
                );
            }
        }
    }

    /// What outranks another rule of the same priority does not outrank one of
    /// a higher priority: satisfied header predicates, a longer prefix, an
    /// exact path with an exact method.
    ///
    /// To SEE THIS RED: let `select_by_priority` hand the whole list to
    /// `select`. The rule with predicates answers in the three positions, the
    /// longer prefix and the exact method in the trie.
    #[test]
    fn a_priority_beats_predicates_a_longer_prefix_and_an_exact_method() {
        let high = front_with_priority(
            "HIGH",
            Some(1),
            CommandPathRule::prefix("/".to_owned()),
            None,
        );
        let predicated = HttpFrontend {
            header_predicates: vec![predicate("x-canary", HeaderMatchKind::Present, None)],
            ..front_with_priority("LOW", None, CommandPathRule::prefix("/".to_owned()), None)
        };
        assert_wins_in_either_order(&high, &predicated, &[("x-canary", "")], "predicates");
        let longer =
            front_with_priority("LOW", None, CommandPathRule::prefix("/ab".to_owned()), None);
        assert_wins_in_either_order(&high, &longer, &[], "a longer prefix");
        let exact = front_with_priority(
            "LOW",
            None,
            CommandPathRule::equals("/ab".to_owned()),
            Some("GET"),
        );
        assert_wins_in_either_order(&high, &exact, &[], "an exact path and method");
    }

    /// A rule without a priority has the priority 0, so a negative one yields
    /// to it whatever it matches with, and the whole range is ordered.
    ///
    /// To SEE THIS RED: in `build_http_front`, read the
    /// priority as `front.priority.unwrap_or(i32::MIN)`, or as
    /// `front.priority.unwrap_or(0).max(0)`.
    #[test]
    fn a_negative_priority_loses_to_a_frontend_without_one() {
        let broad = |cluster, priority| {
            front_with_priority(
                cluster,
                priority,
                CommandPathRule::prefix("/".to_owned()),
                None,
            )
        };
        let exact = |cluster, priority| {
            let path = CommandPathRule::equals("/ab".to_owned());
            front_with_priority(cluster, priority, path, Some("GET"))
        };
        for (high, low) in [
            (None, Some(-1)),
            (None, Some(i32::MIN)),
            (Some(-1), Some(-2)),
            (Some(i32::MIN + 1), Some(i32::MIN)),
            (Some(i32::MAX), Some(i32::MAX - 1)),
        ] {
            assert_wins_in_either_order(
                &broad("HIGH", high),
                &exact("LOW", low),
                &[],
                &format!("{high:?} against {low:?}"),
            );
        }
    }

    /// The two spellings of a hostname are two rules of one list: the priority
    /// decides before the spelling does, so a rule declared with the dot and a
    /// higher priority answers both spellings. Within one priority the
    /// relative spelling still answers first, even beside a third rule.
    ///
    /// To SEE THIS RED: let `select_by_priority` hand the whole list to
    /// `select`: the relative spelling answers in every position. Or give
    /// `yields_to_relative_twin` the whole list from `select_listed_rule`, and
    /// the dotted rule of `PRE` yields to a twin of a lower priority.
    #[test]
    fn a_priority_beats_the_spelling_of_the_hostname() {
        let resolves = |position, order: &[&HttpFrontend], expected: &str| {
            let router = router_at(position, order.iter().copied());
            for host in ["x.example.net", "x.example.net."] {
                assert_eq!(
                    router
                        .lookup(host, "/", &Method::Get)
                        .ok()
                        .and_then(|route| route.cluster_id)
                        .as_deref(),
                    Some(expected),
                    "{position:?} {host}, {order:?}",
                );
            }
        };
        for (relative, absolute) in [
            ("x.example.net", "x.example.net."),
            ("*.example.net", "*.example.net."),
        ] {
            let at = |hostname, cluster, priority| HttpFrontend {
                priority,
                ..twin(hostname, cluster)
            };
            let base = at(relative, "REL", None);
            let dotted = at(absolute, "ABS", Some(1));
            // A second relative rule, of the priority of the dotted one.
            let equal = HttpFrontend {
                method: Some("GET".to_owned()),
                ..at(relative, "EQUAL", Some(1))
            };
            for position in POSITIONS {
                for order in [[&base, &dotted], [&dotted, &base]] {
                    resolves(position, &order, "ABS");
                }
                for order in [
                    [&base, &dotted, &equal],
                    [&dotted, &equal, &base],
                    [&equal, &base, &dotted],
                ] {
                    resolves(position, &order, "EQUAL");
                }
            }
        }
    }

    /// Every order in which `items` can be taken.
    fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.is_empty() {
            return vec![Vec::new()];
        }
        let mut orders = Vec::new();
        for (at, first) in items.iter().enumerate() {
            let mut others = items.to_vec();
            others.remove(at);
            for mut order in permutations(&others) {
                order.insert(0, first.clone());
                orders.push(order);
            }
        }
        orders
    }

    /// The case that asked for priorities: rules on one path, each with a
    /// predicate on its own header. A request can carry several of these
    /// headers, and the priority tells which rule answers, whatever the order
    /// the rules were added in: every order, every set of headers, every list.
    ///
    /// To SEE THIS RED: either mutation of `a_priority_beats_the_order_of_addition`.
    #[test]
    fn priorities_rank_rules_whose_predicates_hold_together() {
        const NAMES: [&str; 4] = ["x-a", "x-b", "x-c", "x-d"];
        // The priorities do not follow the names, and two of them are negative.
        const PRIORITIES: [i32; 4] = [-2, 30, -1, 10];
        let fronts: Vec<HttpFrontend> = NAMES
            .iter()
            .zip(PRIORITIES)
            .map(|(name, priority)| HttpFrontend {
                header_predicates: vec![predicate(name, HeaderMatchKind::Present, None)],
                ..front_with_priority(
                    name,
                    Some(priority),
                    CommandPathRule::prefix("/".to_owned()),
                    None,
                )
            })
            .collect();
        let orders = permutations(&fronts);
        assert_eq!(orders.len(), 24);
        for position in POSITIONS {
            for order in &orders {
                let router = router_at(position, order);
                for carried in 0..1_usize << NAMES.len() {
                    let carried: Vec<usize> = (0..NAMES.len())
                        .filter(|name| carried & (1 << name) != 0)
                        .collect();
                    let headers: Vec<_> = carried.iter().map(|&name| (NAMES[name], "")).collect();
                    let expected = carried.iter().max_by_key(|&&name| PRIORITIES[name]);
                    assert_eq!(
                        routed_by_headers(&router, "/", &headers).as_deref(),
                        expected.map(|&name| NAMES[name]),
                        "{position:?} {headers:?}, added in the order {:?}",
                        order.iter().map(|f| &f.cluster_id).collect::<Vec<_>>(),
                    );
                }
            }
        }
    }

    /// Rules that all have different priorities answer every request the same
    /// whatever the order they were added in, and the answer is the rule of
    /// the highest priority among those that match the request alone. Each
    /// drawn tuple picks a rule from small sets of paths, methods, predicates
    /// and spellings, and the key that places it in the second order.
    fn distinct_priorities_ignore_the_order(rules: Vec<(u8, u8, u8, u8, u8)>) -> TestResult {
        let paths = [
            CommandPathRule::prefix("/".to_owned()),
            CommandPathRule::prefix("/a".to_owned()),
            CommandPathRule::prefix("/ab".to_owned()),
            CommandPathRule::equals("/ab".to_owned()),
            CommandPathRule::equals_path("/ab".to_owned()),
            CommandPathRule::regex("/a.*".to_owned()),
            CommandPathRule::regex("/.*".to_owned()),
        ];
        let methods = [None, Some("GET"), Some("POST")];
        let headers = [None, Some("x-a"), Some("x-b")];
        let mut seen = Vec::new();
        let mut drawn: Vec<(u8, HttpFrontend)> = Vec::new();
        for (path, method, header, dotted, key) in rules {
            let identity = (
                usize::from(path) % paths.len(),
                usize::from(method) % methods.len(),
                usize::from(header) % headers.len(),
                dotted % 2 == 0,
            );
            // One identity is one rule: a second one would be refused, and
            // which of the two is depends on the order.
            if seen.contains(&identity) {
                continue;
            }
            seen.push(identity);
            let (path, method, header, dotted) = identity;
            // Distinct, on both sides of 0, and in no order.
            let rank = drawn.len() as i32;
            let priority = if rank % 2 == 0 { rank } else { -rank };
            drawn.push((
                key,
                HttpFrontend {
                    hostname: if dotted {
                        "example.com."
                    } else {
                        "example.com"
                    }
                    .to_owned(),
                    header_predicates: headers[header]
                        .map(|name| predicate(name, HeaderMatchKind::Present, None))
                        .into_iter()
                        .collect(),
                    ..front_with_priority(
                        &priority.to_string(),
                        Some(priority),
                        paths[path].clone(),
                        methods[method],
                    )
                },
            ));
        }
        if drawn.len() < 2 {
            return TestResult::discard();
        }
        let mut moved = drawn.clone();
        moved.sort_by_key(|(key, _)| *key);
        for position in POSITIONS {
            let first = router_at(position, drawn.iter().map(|(_, front)| front));
            let second = router_at(position, moved.iter().map(|(_, front)| front));
            let alone: Vec<_> = drawn
                .iter()
                .map(|(_, front)| (front.priority, router_at(position, [front])))
                .collect();
            for path in ["/", "/a", "/ab", "/abc", "/ab?x"] {
                for method in [Method::Get, Method::Post, Method::Put] {
                    for headers in [
                        &[][..],
                        &[("x-a", "")],
                        &[("x-b", "")],
                        &[("x-a", ""), ("x-b", "")],
                    ] {
                        let answer = |router: &Router| {
                            router
                                .lookup_with_headers(
                                    "example.com",
                                    path,
                                    &method,
                                    &TestHeaders(headers),
                                )
                                .ok()
                                .and_then(|route| route.cluster_id)
                                .map(|id| id.to_string())
                        };
                        let expected = alone
                            .iter()
                            .filter(|(_, router)| answer(router).is_some())
                            .filter_map(|(priority, _)| *priority)
                            .max()
                            .map(|priority| priority.to_string());
                        if answer(&first) != expected || answer(&second) != expected {
                            return TestResult::error(format!(
                                "{position:?} {method:?} {path} {headers:?}: expected {expected:?}, got {:?} then {:?}, from {drawn:?}",
                                answer(&first),
                                answer(&second),
                            ));
                        }
                    }
                }
            }
        }
        TestResult::passed()
    }

    /// Within one priority, the rule that comes back after it was removed is
    /// the youngest one, as before priorities: it goes behind the rules of its
    /// priority and stays ahead of the lower ones.
    ///
    /// To SEE THIS RED: in `insert_by_priority`, compare with `>` instead of
    /// `>=`, which puts a rule ahead of those of its priority.
    #[test]
    fn a_rule_added_again_goes_behind_the_rules_of_its_priority() {
        let regex = |cluster: &str, value: &str, priority| {
            let path = CommandPathRule::regex(value.to_owned());
            front_with_priority(cluster, priority, path, Some("GET"))
        };
        for priority in [None, Some(5), Some(-5)] {
            let lower = Some(priority.unwrap_or(0) - 1);
            let fronts = [
                regex("LOWER", "/ab.*", lower),
                regex("A", "/a.*", priority),
                regex("B", "/.*", priority),
                regex("C", "/a|/ab", priority),
            ];
            // With the method, the first of the matching regexes answers in
            // every position.
            for position in POSITIONS {
                let mut router = router_at(position, &fronts);
                let mut winners = Vec::new();
                for front in &fronts[1..] {
                    winners.push(routed_by_headers(&router, "/ab", &[]));
                    let front = HttpFrontend {
                        position,
                        ..front.clone()
                    };
                    router.remove_http_front(&front).expect("it is in place");
                    router.add_http_front(&front).expect("it was removed");
                }
                winners.push(routed_by_headers(&router, "/ab", &[]));
                let winners: Vec<_> = winners.iter().map(Option::as_deref).collect();
                assert_eq!(
                    winners,
                    [Some("A"), Some("B"), Some("C"), Some("A")],
                    "{position:?} {priority:?}",
                );
            }
        }
    }

    /// The path divergence check selects by priority too, so it refuses a
    /// spelling exactly when the rule of the highest priority differs between
    /// two of its readings: an open rule cannot be reached through a spelling
    /// of a protected path, and a rule of a higher priority that takes every
    /// spelling leaves nothing to refuse.
    ///
    /// To SEE THIS RED: let `select_by_priority` hand the whole list to
    /// `select`. In the trie, the protected prefix never answers beside a regex,
    /// so nothing is refused; and the longer `/admin` answers beside the
    /// catch-all, so its spellings are refused.
    #[test]
    fn the_divergence_check_selects_by_priority() {
        let admin = |priority| {
            let path = CommandPathRule::prefix("/admin".to_owned());
            front_with_priority("ADMIN", priority, path, None)
        };
        let regex = |priority| {
            let path = CommandPathRule::regex("/.*".to_owned());
            front_with_priority("OPEN", priority, path, None)
        };
        let root = |priority| {
            let path = CommandPathRule::prefix("/".to_owned());
            front_with_priority("OPEN", priority, path, None)
        };
        let spellings = ["/x/../admin", "//admin", "/%61dmin"];
        let answer =
            |router: &Router, path: &str| match router.lookup("example.com", path, &Method::Get) {
                Ok(route) => route.cluster_id.map(|id| id.to_string()),
                Err(RouterError::PathDivergence { .. }) => None,
                Err(error) => panic!("{path}: unexpected {error}"),
            };
        for position in POSITIONS {
            for open_first in [false, true] {
                let build = |admin: HttpFrontend, open: HttpFrontend| {
                    let mut order = [admin, open];
                    if open_first {
                        order.reverse();
                    }
                    router_at(position, &order)
                };
                let case = format!("{position:?}, the open rule first: {open_first}");
                let protected = build(admin(Some(1)), regex(None));
                assert_eq!(
                    answer(&protected, "/admin").as_deref(),
                    Some("ADMIN"),
                    "{case}"
                );
                assert_eq!(answer(&protected, "/x").as_deref(), Some("OPEN"), "{case}");
                let covered = build(admin(None), root(Some(1)));
                assert_eq!(
                    answer(&covered, "/admin").as_deref(),
                    Some("OPEN"),
                    "{case}"
                );
                for path in spellings {
                    assert_eq!(answer(&protected, path), None, "{case}: {path}");
                    assert_eq!(
                        answer(&covered, path).as_deref(),
                        Some("OPEN"),
                        "{case}: {path}",
                    );
                }
            }
        }
    }

    /// `PRE` and `POST` are flat lists: a priority ranks their rules whatever
    /// their hostnames.
    ///
    /// To SEE THIS RED: the insertion mutation of
    /// `a_priority_beats_the_order_of_addition`.
    #[test]
    fn a_priority_ranks_the_hostnames_of_pre_and_post() {
        let exact = twin("www.example.com", "EXACT");
        let any = HttpFrontend {
            priority: Some(1),
            ..twin("*", "ANY")
        };
        for position in [RulePosition::Pre, RulePosition::Post] {
            for order in [[&exact, &any], [&any, &exact]] {
                assert_eq!(
                    resolve(&router_at(position, order), "www.example.com").as_deref(),
                    Some("ANY"),
                    "{position:?}",
                );
            }
        }
    }

    /// A priority never crosses the positions (`PRE`, then the trie, then
    /// `POST`), nor the hostnames of the trie (the exact name, then a regex
    /// label, then the wildcard).
    ///
    /// To SEE THIS RED: in `Router::select`, read `self.post` first and
    /// `self.pre` last. Or accept, in the trie walk, only a leaf whose first rule
    /// has a priority of 0 or more, and the exact name is passed over.
    #[test]
    fn a_priority_does_not_cross_positions_nor_the_hostnames_of_the_trie() {
        let at = |hostname: &str, cluster: &str, priority, position| HttpFrontend {
            priority: Some(priority),
            position,
            ..twin(hostname, cluster)
        };
        for order in permutations(&[
            at("www.example.com", "PRE", -10, RulePosition::Pre),
            at("www.example.com", "EXACT", -5, RulePosition::Tree),
            at("/w+/.example.com", "REGEX", 5, RulePosition::Tree),
            at("*.example.com", "WILDCARD", 10, RulePosition::Tree),
            at("www.example.com", "POST", 20, RulePosition::Post),
        ]) {
            let mut router = Router::new();
            for front in &order {
                router.add_http_front(front).expect("each must install");
            }
            for expected in ["PRE", "EXACT", "REGEX", "WILDCARD", "POST"] {
                assert_eq!(
                    resolve(&router, "www.example.com").as_deref(),
                    Some(expected),
                    "{order:?}",
                );
                let answered = order
                    .iter()
                    .find(|front| front.cluster_id.as_deref() == Some(expected))
                    .expect("one of them");
                router.remove_http_front(answered).expect("it is in place");
            }
            assert_eq!(resolve(&router, "www.example.com"), None);
        }
    }

    /// The rules of the highest priority that do not match the request, by
    /// their path, method, predicates or hostname, leave it to the next
    /// priority, then to the next hostname of the trie.
    ///
    /// To SEE THIS RED: in `select_by_priority`, only read the first run
    /// (`.next().and_then(select)` instead of `.find_map(select)`).
    #[test]
    fn a_priority_that_matches_nothing_hands_the_request_over() {
        let root = || CommandPathRule::prefix("/".to_owned());
        let high = [
            front_with_priority(
                "PATH",
                Some(4),
                CommandPathRule::prefix("/other".to_owned()),
                None,
            ),
            front_with_priority("METHOD", Some(3), root(), Some("POST")),
            HttpFrontend {
                header_predicates: vec![predicate("x-a", HeaderMatchKind::Present, None)],
                ..front_with_priority("HEADER", Some(2), root(), None)
            },
        ];
        let base = front_with_priority("BASE", None, root(), None);
        for position in POSITIONS {
            let mut router = router_at(position, high.iter().chain([&base]));
            assert_eq!(
                routed_by_headers(&router, "/", &[]).as_deref(),
                Some("BASE")
            );
            assert_eq!(
                routed_by_headers(&router, "/", &[("x-a", "")]).as_deref(),
                Some("HEADER"),
            );
            assert_eq!(
                routed_by_headers(&router, "/other", &[]).as_deref(),
                Some("PATH"),
            );
            // Without a base, the request goes on to a wildcard of the trie.
            let base = HttpFrontend {
                position,
                ..base.clone()
            };
            router.remove_http_front(&base).expect("it is in place");
            router
                .add_http_front(&HttpFrontend {
                    position: RulePosition::Tree,
                    ..twin("*.com", "WILDCARD")
                })
                .expect("the wildcard must install");
            assert_eq!(
                routed_by_headers(&router, "/", &[]).as_deref(),
                Some("WILDCARD"),
                "{position:?}",
            );
        }
        // In a flat list, the hostname is one of the things to match.
        for position in [RulePosition::Pre, RulePosition::Post] {
            let other = HttpFrontend {
                priority: Some(5),
                ..twin("other.example.com", "OTHER")
            };
            let router = router_at(position, [&other, &base]);
            assert_eq!(
                routed_by_headers(&router, "/", &[]).as_deref(),
                Some("BASE")
            );
        }
    }

    /// One priority on every rule, whichever it is, routes as no priority at
    /// all: each case names the rule that has always answered.
    ///
    /// To SEE THIS RED: in `select_by_priority`, make every rule a run of its
    /// own (drop the comparison of the two ends, and split with `|_, _| false`).
    #[test]
    fn rules_of_one_priority_keep_their_historical_precedence() {
        let equals = |cluster, method| {
            let path = CommandPathRule::equals("/ab".to_owned());
            front_with_priority(cluster, None, path, method)
        };
        let regex = |cluster, method| {
            let path = CommandPathRule::regex("/.*".to_owned());
            front_with_priority(cluster, None, path, method)
        };
        let prefix = |cluster, value: &str, method| {
            let path = CommandPathRule::prefix(value.to_owned());
            front_with_priority(cluster, None, path, method)
        };
        let dotted = |front: HttpFrontend| HttpFrontend {
            hostname: "example.com.".to_owned(),
            ..front
        };
        let predicated = |front: HttpFrontend| HttpFrontend {
            header_predicates: vec![predicate("x-a", HeaderMatchKind::Present, None)],
            ..front
        };
        // Two rules in the order they are added, then who answers from the trie
        // and who answers from a list.
        let cases = [
            (
                "first exact method",
                equals("1", Some("GET")),
                regex("2", Some("GET")),
                "1",
                "1",
            ),
            (
                "last exact path",
                equals("1", None),
                regex("2", None),
                "2",
                "1",
            ),
            (
                "exact method last",
                regex("1", None),
                equals("2", Some("GET")),
                "2",
                "1",
            ),
            (
                "exact method first",
                equals("1", Some("GET")),
                regex("2", None),
                "1",
                "1",
            ),
            (
                "longer prefix last",
                prefix("1", "/", None),
                prefix("2", "/a", None),
                "2",
                "1",
            ),
            (
                "longer prefix first",
                prefix("1", "/a", None),
                prefix("2", "/", None),
                "1",
                "1",
            ),
            (
                "one prefix",
                prefix("1", "/a", Some("GET")),
                prefix("2", "/a", None),
                "2",
                "1",
            ),
            (
                "predicates last",
                equals("1", Some("GET")),
                predicated(prefix("2", "/", None)),
                "2",
                "2",
            ),
            (
                "twin last",
                dotted(equals("1", Some("GET"))),
                prefix("2", "/", None),
                "2",
                "2",
            ),
            (
                "twin first",
                prefix("1", "/", None),
                dotted(equals("2", Some("GET"))),
                "1",
                "1",
            ),
        ];
        for (case, first, second, in_the_trie, in_a_list) in cases {
            for priority in [None, Some(0), Some(7), Some(-7)] {
                let fronts = [&first, &second].map(|front| HttpFrontend {
                    priority,
                    ..front.clone()
                });
                for position in POSITIONS {
                    let expected = match position {
                        RulePosition::Tree => in_the_trie,
                        RulePosition::Pre | RulePosition::Post => in_a_list,
                    };
                    assert_eq!(
                        routed_by_headers(&router_at(position, &fronts), "/ab", &[("x-a", "")])
                            .as_deref(),
                        Some(expected),
                        "{case}, {position:?}, {priority:?}",
                    );
                }
            }
        }
        // An absent priority and 0 are one priority.
        for priorities in [[None, Some(0)], [Some(0), None]] {
            let mut fronts = [equals("1", Some("GET")), regex("2", Some("GET"))];
            for (front, priority) in fronts.iter_mut().zip(priorities) {
                front.priority = priority;
            }
            for position in POSITIONS {
                assert_eq!(
                    routed_by_headers(&router_at(position, &fronts), "/ab", &[]).as_deref(),
                    Some("1"),
                    "{position:?} {priorities:?}",
                );
            }
        }
    }

    /// The priority is not part of what names a rule: a frontend that only
    /// changes the priority of one in place is refused and changes nothing,
    /// and a frontend is removed without telling its priority.
    ///
    /// To SEE THIS RED: in the three `add_*_rule_with_priority`, let a rule
    /// of another priority through (`&& rule.priority == priority` beside
    /// `has_identity`).
    #[test]
    fn a_rule_in_place_is_refused_whatever_its_priority() {
        let root = || CommandPathRule::prefix("/".to_owned());
        for position in POSITIONS {
            let at = |cluster, priority, method| HttpFrontend {
                position,
                ..front_with_priority(cluster, priority, root(), method)
            };
            let mut router = Router::new();
            for front in [at("KEPT", Some(3), None), at("OTHER", Some(2), Some("GET"))] {
                router.add_http_front(&front).expect("a new rule");
            }
            for priority in [Some(3), Some(9), Some(1), Some(-1), None] {
                assert!(
                    matches!(
                        router.add_http_front(&at("AGAIN", priority, None)),
                        Err(RouterError::AddRoute(_))
                    ),
                    "{position:?} {priority:?}",
                );
                assert_eq!(
                    routed_by_headers(&router, "/", &[]).as_deref(),
                    Some("KEPT")
                );
            }
            router
                .remove_http_front(&at("KEPT", None, None))
                .expect("the priority is not needed to remove it");
            assert_eq!(
                routed_by_headers(&router, "/", &[]).as_deref(),
                Some("OTHER")
            );
            router
                .add_http_front(&at("AGAIN", Some(1), None))
                .expect("it was removed");
            assert_eq!(
                routed_by_headers(&router, "/", &[]).as_deref(),
                Some("OTHER"),
                "{position:?}: it comes back with the priority it is added with",
            );
        }
    }

    /// Reading a list priority by priority allocates nothing: a lookup among
    /// rules of many priorities only builds its [`RouteResult`], as
    /// `a_tree_lookup_allocates_nothing_past_its_route_result` holds for a list
    /// of one.
    ///
    /// To SEE THIS RED: collect the runs of `select_by_priority` in a `Vec`
    /// before reading them.
    #[test]
    fn a_lookup_among_priorities_allocates_nothing_past_its_route_result() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        let cluster = ClusterId::from("31");
        let control = {
            let before = allocations();
            drop(black_box(RouteResult::forward(black_box(&cluster).clone())));
            allocations() - before
        };
        let fronts: Vec<HttpFrontend> = (0..32)
            .map(|rank| {
                let path = CommandPathRule::equals(format!("/{rank}"));
                front_with_priority(&rank.to_string(), Some(-rank), path, None)
            })
            .collect();
        for position in POSITIONS {
            let router = router_at(position, &fronts);
            drop(router.lookup("example.com", "/31", &Method::Get));
            let before = allocations();
            let result = router.lookup(black_box("example.com"), black_box("/31"), &Method::Get);
            let allocated = allocations() - before;
            assert_eq!(
                result.ok().and_then(|result| result.cluster_id).as_deref(),
                Some("31"),
                "{position:?}: the rule of the lowest priority must answer",
            );
            assert_eq!(allocated, control, "{position:?}");
        }
    }

    quickcheck! {
        /// To SEE THIS RED: either mutation of
        /// `a_priority_beats_the_order_of_addition`.
        fn qc_distinct_priorities_ignore_the_order_of_addition(
            rules: Vec<(u8, u8, u8, u8, u8)>
        ) -> TestResult {
            distinct_priorities_ignore_the_order(rules)
        }
    }

    // ── Replacement in place (sozu-proxy/sozu#2181) ─────────────────────

    /// A `GET` frontend of `/ab` that several rules can match at once: in every
    /// position, the first added of those of one priority answers.
    fn overlapping(cluster: &str, path: &str, priority: Option<i32>) -> HttpFrontend {
        let path = CommandPathRule::regex(path.to_owned());
        front_with_priority(cluster, priority, path, Some("GET"))
    }

    fn replace(router: &mut Router, front: &HttpFrontend) {
        let prepared = router
            .prepare_replacement(front, HstsOrigin::Explicit)
            .unwrap_or_else(|error| panic!("{front:?} must be replaced: {error}"));
        router.commit_replacement(prepared);
    }

    /// A rule replaced without a change of priority keeps its place among the
    /// rules of that priority, and takes the whole content of the replacement.
    /// An absent priority and 0 are one priority.
    ///
    /// TO SEE THIS RED: in `replace_rule`, always remove the rule and insert it
    /// again: the replaced first rule goes behind the second one.
    #[test]
    fn a_replaced_rule_keeps_its_place() {
        for position in POSITIONS {
            for (held, new) in [(None, Some(0)), (Some(0), None), (Some(4), Some(4))] {
                let at = |cluster, path, priority| HttpFrontend {
                    position,
                    ..overlapping(cluster, path, priority)
                };
                let fronts = [at("FIRST", "/a.*", held), at("SECOND", "/.*", held)];
                let case = format!("{position:?} {held:?} {new:?}");

                let mut router = router_at(position, &fronts);
                replace(&mut router, &at("SECOND-NEW", "/.*", new));
                assert_eq!(
                    routed_by_headers(&router, "/ab", &[]).as_deref(),
                    Some("FIRST"),
                    "{case}: the second rule must stay second",
                );
                replace(
                    &mut router,
                    &HttpFrontend {
                        required_auth: Some(true),
                        ..at("FIRST-NEW", "/a.*", new)
                    },
                );
                let route = router
                    .lookup("example.com", "/ab", &Method::Get)
                    .expect("both rules match");
                assert_eq!(
                    route.cluster_id.as_deref(),
                    Some("FIRST-NEW"),
                    "{case}: the first rule must stay first",
                );
                assert!(route.required_auth, "{case}");
                assert_eq!(
                    routed_by_headers(&router, "/b", &[]).as_deref(),
                    Some("SECOND-NEW"),
                    "{case}",
                );
            }
        }
    }

    /// A replacement that changes the priority goes last of its new priority,
    /// whether it rises or falls.
    ///
    /// TO SEE THIS RED: in `replace_rule`, change the rule in its slot whatever
    /// its priority (and drop the assertions on the order), or insert it at the
    /// head of its new priority (`held.priority() > rule.priority()` in
    /// `insert_by_priority`).
    #[test]
    fn a_replacement_of_another_priority_goes_last_of_it() {
        for position in POSITIONS {
            let at = |cluster, path, priority| HttpFrontend {
                position,
                ..overlapping(cluster, path, Some(priority))
            };
            let winner = |router: &Router| routed_by_headers(router, "/ab", &[]);
            let mut router = router_at(
                position,
                &[
                    at("MOVED", "/a.*", 1),
                    at("HIGH", "/.*", 5),
                    at("LOW", "/.b", 0),
                ],
            );
            for (priority, expected) in [(5, "HIGH"), (6, "MOVED"), (5, "HIGH"), (0, "HIGH")] {
                replace(&mut router, &at("MOVED", "/a.*", priority));
                assert_eq!(
                    winner(&router).as_deref(),
                    Some(expected),
                    "{position:?} {priority}",
                );
            }
            router
                .remove_http_front(&at("HIGH", "/.*", 5))
                .expect("it is in place");
            assert_eq!(
                winner(&router).as_deref(),
                Some("LOW"),
                "{position:?}: the fallen rule must be behind the one that was there",
            );
        }
    }

    /// Replacing the only rule of a regex hostname segment leaves the segment
    /// where it is: a sibling segment declared later, which also matches the
    /// host, does not take over, and still answers for its other hosts.
    ///
    /// TO SEE THIS RED: in `commit_replacement`, remove the tree rule with
    /// `remove_tree_rule_with_headers` and add it with
    /// `add_tree_rule_with_priority`: the segment comes back behind its sibling.
    #[test]
    fn replacing_the_only_rule_of_a_regex_segment_keeps_the_segment() {
        let on = |hostname: &str, cluster: &str, priority| HttpFrontend {
            hostname: hostname.to_owned(),
            cluster_id: Some(cluster.into()),
            priority,
            ..test_http_frontend()
        };
        let (first, second) = ("/test[0-9]/.example.com", "/[a-z]+[0-9]/.example.com");
        for priority in [None, Some(7)] {
            let mut router = Router::new();
            for front in [on(first, "FIRST", None), on(second, "SECOND", None)] {
                router.add_http_front(&front).expect("a new rule");
            }
            replace(&mut router, &on(first, "FIRST-NEW", priority));
            for (host, expected) in [
                ("test4.example.com", "FIRST-NEW"),
                ("other4.example.com", "SECOND"),
            ] {
                assert_eq!(
                    resolve(&router, host).as_deref(),
                    Some(expected),
                    "{host} {priority:?}",
                );
            }
        }
    }

    /// A rule is found by the hostname it was declared with, in every shape a
    /// position takes.
    ///
    /// TO SEE THIS RED: in `prepare_replacement`, look the leaf up with
    /// `domain_lookup`, which resolves a request and not a declared hostname.
    #[test]
    fn a_rule_is_replaced_under_every_shape_of_hostname() {
        for position in POSITIONS {
            for (hostname, host) in [
                ("example.com", "example.com"),
                ("example.com.", "example.com."),
                ("*.example.com", "a.example.com"),
                ("/a[0-9]/.example.com", "a1.example.com"),
                ("www./a[0-9]/.example.com", "www.a1.example.com"),
                ("Bücher.example.com", "xn--bcher-kva.example.com"),
            ] {
                let front = HttpFrontend {
                    hostname: hostname.to_owned(),
                    position,
                    ..test_http_frontend()
                };
                let mut router = router_at(position, [&front]);
                replace(
                    &mut router,
                    &HttpFrontend {
                        cluster_id: Some("NEW".into()),
                        ..front
                    },
                );
                assert_eq!(
                    resolve(&router, host).as_deref(),
                    Some("NEW"),
                    "{position:?} {hostname}",
                );
            }
        }
    }

    /// The two spellings of one hostname share a trie leaf and are two rules:
    /// a replacement changes the one it names, whichever was added first.
    ///
    /// TO SEE THIS RED: in `prepare_replacement`, give `ReplacedPlace::Tree`
    /// the form `HostnameForm::Relative` whatever `tree_rule_key` found: the
    /// replacement of the dotted rule changes the other one.
    #[test]
    fn a_replacement_changes_the_twin_it_names() {
        let (relative, dotted) = ("example.com", "example.com.");
        for order in [[relative, dotted], [dotted, relative]] {
            for (replaced, kept) in [(relative, dotted), (dotted, relative)] {
                for priority in [None, Some(3)] {
                    let mut router = Router::new();
                    for hostname in order {
                        router
                            .add_http_front(&twin(hostname, hostname))
                            .expect("two spellings are two rules");
                    }
                    replace(
                        &mut router,
                        &HttpFrontend {
                            priority,
                            ..twin(replaced, "NEW")
                        },
                    );
                    let case = format!("{order:?}, {replaced} replaced, {priority:?}");
                    let mut other = router.clone();
                    router
                        .remove_http_front(&twin(kept, kept))
                        .expect("it is in place");
                    assert_eq!(resolve(&router, relative).as_deref(), Some("NEW"), "{case}");
                    other
                        .remove_http_front(&twin(replaced, replaced))
                        .expect("it is in place");
                    assert_eq!(resolve(&other, relative).as_deref(), Some(kept), "{case}");
                }
            }
        }
    }

    /// A refused replacement, and one prepared but not committed, leave the
    /// rule in place, so a caller can prepare several routers and commit none.
    /// A rule that is not there is not added.
    ///
    /// TO SEE THIS RED: in `prepare_replacement`, remove the rule
    /// (`self.remove_http_front(front)`) when `build_http_front` fails, or
    /// before returning `Ok`.
    #[test]
    fn a_replacement_that_is_not_committed_leaves_the_rule_in_place() {
        type IsExpected = fn(&RouterError) -> bool;
        for position in POSITIONS {
            let held = HttpFrontend {
                position,
                ..overlapping("HELD", "/a.*", None)
            };
            let new = HttpFrontend {
                cluster_id: Some("NEW".into()),
                ..held.clone()
            };
            let mut router = router_at(position, [&held]);
            let prepared = router
                .prepare_replacement(&new, HstsOrigin::Explicit)
                .unwrap_or_else(|error| panic!("{position:?}: {error}"));
            drop(prepared);
            assert_eq!(
                routed_by_headers(&router, "/ab", &[]).as_deref(),
                Some("HELD"),
                "{position:?}: preparing changes nothing",
            );

            let is_absent: IsExpected = |error| matches!(error, RouterError::ReplaceRoute(_));
            let cases: [(&str, HttpFrontend, IsExpected); 11] = [
                (
                    "host rewrite",
                    HttpFrontend {
                        rewrite_host: Some("$HOST[9]".to_owned()),
                        ..new.clone()
                    },
                    |error| matches!(error, RouterError::InvalidHostRewrite(_)),
                ),
                (
                    "path rewrite",
                    HttpFrontend {
                        rewrite_path: Some("$PATH[9]".to_owned()),
                        ..new.clone()
                    },
                    |error| matches!(error, RouterError::InvalidPathRewrite(_)),
                ),
                (
                    "header predicate",
                    HttpFrontend {
                        header_predicates: vec![predicate("", HeaderMatchKind::Exact, None)],
                        ..new.clone()
                    },
                    |error| matches!(error, RouterError::InvalidHeaderPredicate { .. }),
                ),
                (
                    "answer policy",
                    HttpFrontend {
                        answer_status: Some(500),
                        ..new.clone()
                    },
                    |error| matches!(error, RouterError::InvalidAnswerPolicy(_)),
                ),
                (
                    "long hostname",
                    HttpFrontend {
                        hostname: "a".repeat(MAX_HOSTNAME_LENGTH + 1),
                        ..new.clone()
                    },
                    |error| matches!(error, RouterError::InvalidDomain { .. }),
                ),
                (
                    "another hostname",
                    HttpFrontend {
                        hostname: "www.example.com".to_owned(),
                        ..new.clone()
                    },
                    is_absent,
                ),
                (
                    "another path",
                    HttpFrontend {
                        path: CommandPathRule::regex("/ab".to_owned()),
                        ..new.clone()
                    },
                    is_absent,
                ),
                (
                    "another method",
                    HttpFrontend {
                        method: None,
                        ..new.clone()
                    },
                    is_absent,
                ),
                (
                    "another predicate",
                    HttpFrontend {
                        header_predicates: vec![predicate("x-a", HeaderMatchKind::Present, None)],
                        ..new.clone()
                    },
                    is_absent,
                ),
                (
                    "the other spelling",
                    HttpFrontend {
                        hostname: "example.com.".to_owned(),
                        ..new.clone()
                    },
                    // A listed rule is told apart by its domain, dot included.
                    is_absent,
                ),
                (
                    "another position",
                    HttpFrontend {
                        position: match position {
                            RulePosition::Pre => RulePosition::Tree,
                            RulePosition::Tree => RulePosition::Post,
                            RulePosition::Post => RulePosition::Pre,
                        },
                        ..new.clone()
                    },
                    is_absent,
                ),
            ];
            for (case, front, is_expected) in &cases {
                let error = router
                    .prepare_replacement(front, HstsOrigin::Explicit)
                    .err()
                    .unwrap_or_else(|| panic!("{position:?}, {case}: must be refused"));
                assert!(is_expected(&error), "{position:?}, {case}: {error}");
                assert_eq!(
                    routed_by_headers(&router, "/ab", &[]).as_deref(),
                    Some("HELD"),
                    "{position:?}, {case}",
                );
            }
            router
                .remove_http_front(&held)
                .expect("the held rule is in place");
            assert!(
                router.pre.is_empty() && router.tree.is_empty() && router.post.is_empty(),
                "{position:?}: a refused replacement must add nothing",
            );
        }
    }

    /// A replacement says anew whether the frontend follows the HSTS default of
    /// its listener: a later patch of that default reaches the ones that do,
    /// whatever the replaced frontend declared, and leaves the others.
    ///
    /// TO SEE THIS RED: in `prepare_replacement`, build with
    /// `HstsOrigin::Explicit` whatever `hsts_origin` says, or with
    /// `HstsOrigin::InheritedFromListenerDefault`.
    #[test]
    fn a_replacement_changes_whether_hsts_is_inherited() {
        let inherited = HstsOrigin::InheritedFromListenerDefault;
        let hsts = |max_age| HstsConfig {
            enabled: Some(true),
            max_age: Some(max_age),
            include_subdomains: None,
            preload: None,
            force_replace_backend: None,
        };
        for position in POSITIONS {
            for held in [HstsOrigin::Explicit, inherited] {
                for (origin, expected) in [
                    (HstsOrigin::Explicit, &b"max-age=2"[..]),
                    (inherited, b"max-age=3"),
                ] {
                    let front = |max_age| HttpFrontend {
                        position,
                        hsts: Some(hsts(max_age)),
                        ..test_http_frontend()
                    };
                    let mut router = Router::new();
                    router
                        .add_http_front_with_hsts_origin(&front(1), held)
                        .expect("a new rule");
                    let prepared = router
                        .prepare_replacement(&front(2), origin)
                        .unwrap_or_else(|error| panic!("{position:?}: {error}"));
                    router.commit_replacement(prepared);
                    router.refresh_inheriting_hsts(Some(&hsts(3)));
                    let route = router
                        .lookup("example.com", "/", &Method::Get)
                        .expect("the rule matches");
                    let sent: Vec<&[u8]> = route
                        .headers_response
                        .iter()
                        .map(|edit| edit.val.as_ref())
                        .collect();
                    assert_eq!(sent, [expected], "{position:?}, {held:?} to {origin:?}");
                }
            }
        }
    }

    /// The pattern census counts a replaced rule once: the divergence check
    /// stays on while its pattern is in place, and stops once it is removed.
    ///
    /// TO SEE THIS RED: in `commit_replacement`, count the path again
    /// (`self.patterns.add(&PatternForms::of(&path))`).
    #[test]
    fn a_replacement_leaves_the_pattern_census_alone() {
        for position in POSITIONS {
            for priority in [None, Some(2)] {
                let front = HttpFrontend {
                    position,
                    ..front_with_priority(
                        "NEW",
                        priority,
                        CommandPathRule::prefix("/a/../b".to_owned()),
                        None,
                    )
                };
                let mut router = router_at(
                    position,
                    [&HttpFrontend {
                        priority: None,
                        ..front.clone()
                    }],
                );
                assert!(router.patterns.any_rewritten(), "{position:?}");
                replace(&mut router, &front);
                assert!(router.patterns.any_rewritten(), "{position:?}");
                router.remove_http_front(&front).expect("it is in place");
                assert!(
                    !router.patterns.any_rewritten(),
                    "{position:?} {priority:?}: the rule was counted twice",
                );
            }
        }
    }

    /// A replacement that makes an `EQUALS` rule restrict its path warns, as
    /// the addition of such a rule does, and only when it is committed.
    ///
    /// TO SEE THIS RED: in `commit_replacement`, drop the call of
    /// `warn_restricting_equals_rule`, or move it to `prepare_replacement`.
    #[test]
    fn a_replacement_that_restricts_an_equals_rule_warns_once() {
        const PATH_SECRET: &str = "/REPLACED_PATH_SECRET_SENTINEL";
        let output = crate::capture_test_logs(|| {
            let open = HttpFrontend {
                path: CommandPathRule::equals(PATH_SECRET.to_owned()),
                ..test_http_frontend()
            };
            let mut router = router_at(RulePosition::Tree, [&open]);
            let protected = HttpFrontend {
                required_auth: Some(true),
                ..open
            };
            assert!(
                router
                    .prepare_replacement(&protected, HstsOrigin::Explicit)
                    .is_ok()
            );
            replace(&mut router, &protected);
        });
        assert_eq!(
            output.matches("path_kind=equals").count(),
            1,
            "one commit, one warning: {output}",
        );
        assert!(!output.contains(PATH_SECRET), "the warning leaks the path");
    }

    /// `RouterError::ReplaceRoute` prints the length of the frontend, never its
    /// content.
    ///
    /// TO SEE THIS RED: print `{0}` in its `#[error]`.
    #[test]
    fn a_refused_replacement_prints_no_field_of_the_frontend() {
        const SECRET: &str = "refused-replacement-secret-sentinel";
        let front = HttpFrontend {
            hostname: format!("{SECRET}.example.com"),
            ..test_http_frontend()
        };
        let error = Router::new()
            .prepare_replacement(&front, HstsOrigin::Explicit)
            .err()
            .expect("an empty router holds no rule to replace");
        let expected = format!(
            "Could not replace route, route_bytes={}",
            format!("{front:?}").len()
        );
        assert_eq!([error.to_string(), format!("{error:?}")], [&*expected; 2]);
    }
}
