# Kawa H1 — Shared HTTP/1.1 Vocabulary

Reference document for maintainers of `crates/proto/src/protocol/kawa_h1/`. Companion to
`crates/proto/src/protocol/mux/LIFECYCLE.md` (the H1/H2 datapath that consumes this
module) and `crates/proto/src/protocol/proxy_protocol/LIFECYCLE.md` (PROXY-v2 ingress).

Every claim is anchored to code by symbol — a type, a function, a method or a
field, plus its file — never by line number, because a line number does not
survive an edit above it (converted on 2026-09-28; see `CLAUDE.md`). A stale
symbol here is treated as broken documentation.

**Scope changed on 2026-09-20.** This module used to own an `Http<Front, L>`
session state machine and this document used to describe its lifecycle. That
session was removed (sozu#1346): neither `HttpStateMachine` (`crates/proto/src/http.rs`,
`Expect | Mux | WebSocket`) nor `HttpsStateMachine` (`crates/proto/src/https.rs`,
`Expect | Handshake | Mux | WebSocket`) had a variant holding one, and
`Http::new` had no code caller under either module spelling
(`crate::protocol::kawa_h1::` or the `crate::protocol::http::` re-export,
`kawa_h1 as http` in `crates/proto/src/protocol/mod.rs`). An unconditional
`panic!("PROBEALWAYS …")` planted at the top of `Http::new` and
`save_http_status_metric` fired 0 times across four real proxied e2e sessions,
while the same binary panicked immediately under the function's own unit test.
`TimeoutStatus`, `ResponseStream`, `save_http_status_metric`, **this module's**
`handle_connection_result` (`crates/proto/src/tcp.rs` keeps its own separate copy,
which is live), this module's `log_context!` macro (and with it the `KAWA-H1`
log tag) and the `diagnostics.rs` module of that time went with it, because
nothing else reached them; the module of the same name today is another one,
which the mux calls. sozu#1347 — a frontend timeout consumed without
re-arming — was closed by that removal rather than patched.

**For the H1 session lifecycle read `crates/proto/src/protocol/mux/LIFECYCLE.md`.**
Accept, request parsing, routing, backend connect, response streaming,
keep-alive, timeouts and access logs all live in `crates/proto/src/protocol/mux/`
(`ConnectionH1` in `mux/h1.rs`, `Router` in `mux/router.rs`, `Stream` in
`mux/stream.rs`).

---

## 1. What this module still provides

`kawa_h1` is the HTTP/1.1 vocabulary the mux builds on: the parser callbacks
that rewrite headers, the answer templates, the method enum, and the catalogue
of synthesised replies. It has no `SessionState` implementation.

### 1.1 Consumers

| Item | Consumed by |
|---|---|
| `editor::HttpContext` | `mux/stream.rs`, `mux/router.rs`, `mux/answers.rs`, `mux/h2.rs` |
| `editor::HeaderEditMode`, `editor::HeaderEditSnapshot`, both re-exported from `kawa::edit` | `mux/router.rs`, `router/mod.rs` |
| `answers::HttpAnswers` | `crates/proto/src/http.rs`, `crates/proto/src/https.rs`, `mux/answers.rs` |
| `answers::DefaultAnswerStream`, `answers::merge_legacy_into_map` | `mux/answers.rs`, `crates/proto/src/http.rs`, `crates/proto/src/https.rs` |
| `parser::hostname_and_port`, and `parser::Method` and `parser::compare_no_case`, both re-exported from `kawa` | `crates/proto/src/https.rs`, `crates/proto/src/http.rs`, `router/mod.rs` |
| `DefaultAnswer` (in `mod.rs`) | `protocol/pipe.rs`, `crates/proto/src/http.rs`, `mux/answers.rs` |

### 1.2 Module layout

| Module       | Path                                      | Responsibility                                                                             |
|--------------|-------------------------------------------|--------------------------------------------------------------------------------------------|
| `mod.rs`     | `crates/proto/src/protocol/kawa_h1/mod.rs`          | `DefaultAnswer` catalogue, its `u16` mapping, the `GenericHttpStream` alias and the crate's single `kawa::AsBuffer for Checkout` impl |
| `editor.rs`  | `crates/proto/src/protocol/kawa_h1/editor.rs`       | `HttpContext`, header rewrites (`Forwarded`, `X-Forwarded-*`, `Sozu-Id`), `log_context()`     |
| `parser.rs`  | `crates/proto/src/protocol/kawa_h1/parser.rs`       | Hostname/port helper, tolerant-vs-strict charset split                                        |
| `answers.rs` | `crates/proto/src/protocol/kawa_h1/answers.rs`      | `Template`, `HttpAnswers`, `DefaultAnswerStream` for synthesised 3xx/4xx/5xx replies          |
| `connection_auth.rs` | `crates/proto/src/protocol/kawa_h1/connection_auth.rs` | Whether a challenge or credentials name a scheme that authenticates the connection (`NTLM`, `Negotiate`) |

### 1.3 Key types

| Type                  | Declaration                                   | Purpose                                                            |
|-----------------------|-----------------------------------------------|--------------------------------------------------------------------|
| `DefaultAnswer`       | `crates/proto/src/protocol/kawa_h1/mod.rs`             | Catalogue of synthesised replies (301/302/303/307/308/400/401/403/404/408/413/421/429/500/502/503/504/507) |
| `GenericHttpStream`   | `crates/proto/src/protocol/kawa_h1/mod.rs`             | `kawa::Kawa<Checkout>` — the pooled-buffer parser stream            |
| `HttpContext`         | `crates/proto/src/protocol/kawa_h1/editor.rs`          | Per-request mutable state used by Kawa parser callbacks             |
| `HeaderEditMode` / `HeaderEditSnapshot` | `crates/kawa/src/protocol/edit.rs`        | Per-frontend header-edit programme and its pre-edit snapshot |
| `Method`              | `crates/kawa/src/protocol/method.rs`                 | Owned-string-free method enum                                       |
| `HttpAnswers`         | `crates/proto/src/protocol/kawa_h1/answers.rs`         | Listener + cluster template registry                                |
| `DefaultAnswerStream` | `crates/proto/src/protocol/kawa_h1/answers.rs`         | `Kawa<SharedBuffer>` carrying a rendered default answer             |

Note that `mod.rs`'s `impl kawa::AsBuffer for Checkout` (`mod.rs`) is the
crate's only impl **for `Checkout`** — the orphan rule permits no second copy —
so `mux` depends on it even though `mux` declares its own `GenericHttpStream`
alias. (`answers.rs` carries a separate `impl AsBuffer for SharedBuffer`, the
storage behind a rendered default answer.)

---

## 2. Editor — `HttpContext` and the parser callbacks

`HttpContext` (`crates/proto/src/protocol/kawa_h1/editor.rs`) is the per-request
mutable companion to the Kawa parser. Its `kawa::h1::ParserCallbacks` impl
(`editor.rs`) fires:

- `on_headers` (`editor.rs`) — split between request and response by
  `stream.kind`;
- `on_request_headers` (`editor.rs`) — captures the `:method`, authority,
  path; copies `X-Forwarded-For` into `xff_chain` for the access log; appends
  the `Forwarded`/`X-Forwarded-*` hop of the families the listener's
  `forwarded_headers` mode emits (`HttpContext::forwarded_headers`,
  `editor.rs`) — both, one, or none — and, in `rfc7239` mode only, elides a
  client `X-Forwarded-For`, `-Proto`, `-Port` or `-Host`
  (`strips_x_forwarded`, `editor.rs`). In the modes that extend a client
  `Forwarded` chain, a line that is not a well-formed RFC 7239 §4 list
  (`is_valid_forwarded`, `editor.rs`) is elided rather than extended, so
  Sōzu's element is never swallowed by an unclosed quoted-string; each
  elided line increments `http.forwarded_malformed_elided`
  (`names::http::FORWARDED_MALFORMED_ELIDED`). It injects the `Sozu-Id`
  correlation header named by `sozu_id_header`. The hop is rendered once per
  connection (`ForwardingHop`, `HttpContext::forwarding_hop`, `editor.rs`)
  from its only inputs — the protocol, the public address and the peer
  address — and rendered again only when one of them changes. The hop does
  not depend on the mode: every value is rendered and the mode only gates
  what is emitted, so `X-Real-IP` keeps its rendering under `none`. A synthesised
  `X-Forwarded-For`, `Forwarded`, `X-Real-IP` or `X-Forwarded-Port` shares
  that rendering (`kawa::Store::Shared`), while a client-supplied chain,
  which is request-scoped, is extended into an exact-size copy of its own.
  It also ends a request that declares no body after its headers should
  kawa not have done so already — defense in depth since kawa 0.7.2 (§2.2).
  After the framing checks and the request-target fragment clause, and
  before the sticky cookie, the forwarding walk, the router (header
  predicates, Basic auth, affinity) or the backend read the head,
  `strip_connection_nominated_fields`
  (`editor.rs`) acts as the intermediary RFC 9110 §7.6.1 describes: every
  field a `Connection` option nominates is elided, wherever it lies, and
  `Connection` keeps only the options Sōzu acts on itself, `close`,
  `keep-alive` and `upgrade` (`is_own_connection_option`, `editor.rs`). The
  rewrite itself is `kawa::h1::connection::strip_connection_nominated_fields`
  (`crates/kawa/src/protocol/h1/connection.rs`), which takes those options as a
  parameter. A
  line whose options are all Sōzu's own is left as the client spelled it,
  one that loses an option is rewritten in place, and one that loses them
  all, an empty line included, is elided. Forwarded verbatim, a client's
  `Connection: keep-alive, X-Forwarded-For, Forwarded, X-Real-IP` read as
  Sōzu's own to a compliant next hop, which deleted the forwarding headers
  Sōzu pushes after the client's fields, in this callback, and the operator's
  request edits, appended later at routing, and rebuilt `X-Forwarded-For`
  from Sōzu's address alone. Which forwarding headers exist depends on the
  listener: `X-Forwarded-For`, `-Proto` and `-Port` under the
  `forwarded_headers` modes `both` (the default) and `x_forwarded`,
  `Forwarded` under `both` and `rfc7239`, none under `none`, and `X-Real-IP`
  with `send_x_real_ip`. It runs before the
  walk because the walk records a client `X-Forwarded-For`, `Forwarded`,
  `X-Forwarded-Proto` or `X-Forwarded-Port` and then skips synthesising
  Sōzu's own. `Host`, `Content-Length` and `Transfer-Encoding` never go on
  a client's say-so (`survives_nomination`,
  `crates/kawa/src/protocol/h1/connection.rs`): only the option
  naming them is dropped, so the framing and the authority Sōzu read are the
  ones it forwards. A nominated `Cookie` empties the cookie jar, so no
  cookie, the sticky one included, is read or forwarded. The fields named
  by a kept option (`Keep-Alive`, `Upgrade`) stay nominated for the next
  hop, and the upgrade decisions below still apply to them: they are
  forwarded. `Proxy-Connection` never is (§2.6). The `Transfer-Encoding` walk of the framing checks also flags
  a `Connection` line to rewrite, one `keeps_connection_line` (`editor.rs`)
  refuses, testing the field name before it reads the value, and the strip
  runs only then: a request whose every `Connection` line lists only Sōzu's
  own options, or that has none, is left byte for byte and pays no header
  walk and no allocation for it. The client chooses how many options and
  fields it sends, bounded only by the buffer, so the strip copies the
  nominated names into one arena sized beforehand, sorts and de-duplicates
  them without case (`kawa::field::cmp_no_case`) and finds each header name
  by binary search: with k nominated options the work is
  O((name bytes + header-name bytes) × log k) byte comparisons, both byte
  counts bounded by the head, never the product of the two counts. Whatever
  k, it allocates the arena and its index, each only when a field is
  nominated, and one buffer per rewritten line that keeps an option, sized
  before it is filled. Operator request edits run after the strip
  (`apply_request_rewrites_and_headers`, `crates/proto/src/protocol/mux/router.rs`),
  so the client cannot nominate them. Covered by
  `a_field_the_client_connection_nominates_is_not_forwarded`,
  `a_nominated_forwarding_header_gives_way_to_sozus_own`,
  `host_and_the_framing_fields_survive_their_nomination`,
  `a_nominated_authorization_is_gone_before_basic_auth_reads_it`,
  `an_upgrade_option_survives_beside_a_dropped_one`,
  `a_rewritten_connection_line_keeps_its_place`,
  `a_nominated_cookie_takes_the_cookie_jar_with_it`,
  `a_crowded_nomination_is_stripped_whatever_the_buffer_size`,
  `a_long_nomination_list_allocates_what_a_short_one_does`,
  `a_connection_of_own_options_adds_no_allocation` (unit, in `editor.rs`),
  `an_operator_request_edit_named_by_the_client_is_still_forwarded`,
  `a_header_predicate_reads_the_fields_the_backend_receives` (unit, in
  `crates/proto/src/protocol/mux/router.rs`),
  `test_h1_client_connection_cannot_nominate_sozus_forwarding_headers`,
  `test_https_client_connection_cannot_nominate_sozus_forwarding_headers`,
  `test_h1_header_predicate_sees_the_fields_the_backend_receives` and
  `test_h1_websocket_upgrade_survives_a_dropped_connection_option`
  (`crates/testing/e2e/src/tests/h1_connection_nomination_tests.rs`).
  A request whose `Connection` lines list the `close` option clears
  `keep_alive_frontend`, so `ConnectionH1::handle_write`
  (`crates/proto/src/protocol/mux/h1.rs`) closes the client connection after the
  response (RFC 9112 §9.6). `close` is matched as a case-insensitive list
  token across every `Connection` line (RFC 9110 §7.6.1), as
  `on_response_headers` matches it, so `Connection: keep-alive, close` and
  `Connection: close, TE` close too and `closed` does not; the lines are
  forwarded with Sōzu's own options only (above), so `Connection: close, TE`
  is forwarded as `Connection: close`. Covered by
  `a_close_option_in_a_request_connection_list_closes_the_client` (unit, in
  `editor.rs`) and
  `test_h1_client_connection_close_option_in_a_list_closes_client`
  (`crates/testing/e2e/src/tests/mux_tests.rs`).
  While Sōzu shuts down (`HttpContext::closing`, set by
  `Mux::shutting_down_inner`, `crates/proto/src/protocol/mux/mod.rs`),
  `ConnectionH1::handle_write` closes the client connection after the response
  whatever the flags say, and the request announces it (sozu-proxy/sozu#1690):
  `merge_connection_options_into_close`
  (`crates/kawa/src/protocol/h1/connection.rs`) elides every
  `Connection` line and pushes one that lists the remaining options
  followed by a single `close`, dropping the `keep-alive` the close
  contradicts. Only Sōzu's own options remain by then: the others went
  with the fields they nominate (above), so the merged line is
  `Connection: close` once the upgrade is refused. A request without
  `Connection` gets `Connection: close`. A client `close` still clears
  `keep_alive_frontend`.
  The shutdown refuses a protocol upgrade: the `upgrade` option is dropped
  with every `Upgrade` field it nominates, so the backend answers in
  HTTP/1.1, which it always may (RFC 9110 §7.8), and the client retries
  the upgrade on a new connection. Keeping it would begin a tunnel in a
  worker that stops, which closes it at once or after what is left of the
  listener's `drain_timeout_seconds`. An upgrade that was forwarded before
  Sōzu shuts down goes through, under that same rule
  (`crates/proto/src/protocol/mux/LIFECYCLE.md` §7.7). Covered by
  `a_shutting_down_request_announces_only_the_close` and
  `a_shutting_down_request_does_not_upgrade` (unit, in `editor.rs`). The
  request-side shutdown branch is unreachable today:
  `Mux::shutting_down_inner` (`crates/proto/src/protocol/mux/mod.rs`) sets
  `closing` on an `Unlinked`, non-quiesced stream and on the `Linked` one of
  an HTTP/1.1 client, whose request heads were both already edited, and it
  closes an idle keep-alive session instead of marking it. The branch is
  defensive, for a future caller that sets `closing` before a request head is
  parsed, and only unit tests cover it: measured on 2026-09-29 with a probe
  there, the whole `sozu-e2e` suite never reached it;
- `on_response_headers` (`editor.rs`) — captures `:status`, `:reason`,
  optionally rewrites `Set-Cookie` for sticky sessions. The reason is kept
  for the access log as the `'static` phrase RFC 9110 §15 registers for the
  code (`standard_reason`, `editor.rs`) when the backend sent exactly that
  phrase, and copied otherwise; the forwarded status line is kawa's own and
  never reads it. The walk that reads the response's `Connection` lines for
  `close` and `keep-alive` also flags one to rewrite, and right after it,
  before anything edits the head, `strip_connection_nominated_fields`
  (`editor.rs`) applies to the response as on the request side: every field
  the backend's `Connection` nominates is elided, `Content-Length` and
  `Transfer-Encoding` excepted, and the line keeps only `close`,
  `keep-alive` and `upgrade`, so a proxy between Sōzu and the client cannot
  be told to delete the `Sozu-Id` pushed here or the response edits and
  HSTS `ConnectionH1::poll_write_target` (`crates/proto/src/protocol/mux/h1.rs`) adds after
  the callback. The walk's reading stands, since the strip keeps both
  options, and a response that needs no strip pays no walk for it. A 101
  keeps its `Connection: Upgrade`. A backend's trailer section is not
  filtered (`HttpContext::filter_request_trailers` reads only requests, and
  kawa calls no callback for trailers), so a `Connection` trailer is
  forwarded unfiltered to an HTTP/1.x client. That it removes nothing Sōzu
  adds is an argument from RFC 9110 §6.5.1, not a measurement: Sōzu never
  reads it, and the RFC forbids a recipient to merge a trailer field into
  the header section, where `Sozu-Id`, the response edits and HSTS travel,
  unless the field's definition permits it, which that of `Connection` does
  not; no test sends such a trailer. The HTTP/2 converter
  drops it with every connection-specific field
  (`H2BlockConverter::call` reads `is_connection_specific_header`, both in
  `crates/kawa/src/protocol/h2/converter.rs`). Covered by
  `a_field_the_backend_connection_nominates_is_not_forwarded` (unit, in
  `editor.rs`),
  `test_h1_backend_connection_cannot_nominate_sozus_response_headers`,
  `test_https_backend_connection_cannot_nominate_hsts_or_sozus_headers` and
  `test_h2_client_never_receives_a_field_the_backend_connection_nominates`
  (`crates/testing/e2e/src/tests/h1_connection_nomination_tests.rs`). It also clears
  `keep_alive_backend` on a backend `Connection: close`, which is forwarded
  with Sōzu's own options only, and on a
  close-delimited response of any version: one with neither `Content-Length`
  nor a chunked `Transfer-Encoding` is delimited by the close (RFC 9112
  §6.3 rule 8), whether or not it also says `Connection: close`, because
  that option is advisory (RFC 9112 §9.6). kawa hands such a response to the
  callback in `ParsingPhase::Body` with `BodySize::Empty`; a 1xx, a 204 and
  a 304 arrive as `Length(0)`, a response to HEAD is `Terminated` by the
  callback itself, and an H2 response reaches it in the initial phase, so
  none of them is mistaken for one.

  Some clients end a response before Sōzu does. They would send their next
  request on the connection while Sōzu still forwards what this backend sends,
  and read it as the answer, so these responses announce the close
  (`ends_the_connection`): their `Connection` options are merged into a line
  ending in `close`, as for an HTTP/1.0 response below, and no client sends
  another request on the connection. They are of three kinds:

  - A 205, unless it states a length of zero (`is_read_as_empty`). RFC 9110
    §15.3.6 forbids content in it, but RFC 9112 §6.3, which ends a 204 and a 304
    at their head, does not end a 205 there, so a backend that writes some has
    it forwarded. Chromium, Apache HttpClient 4 and Ruby's `Net::HTTP` do end a
    205 at its head. An empty chunked body counts as content, because its last
    chunk would be left on the connection. `Net::HTTP` reads a 305, a deprecated
    status (RFC 9110 §15.4.6), as it does a 205.
  - A response with a `Content-Range` that does not name its `Content-Length`
    (`content_range_length`). wget and aria2 end the content at the length of
    the range, or at the complete length behind its `/`, whatever length the
    response states, and wget does so in chunks too. `Net::HTTP` does when the
    response states none. The content of a 206 is as long as its range (RFC 9110
    §15.3.7.1), so an honest one keeps the connection, unless it comes in
    chunks: nothing tells the length of those from the head.
  - A close-delimited response, whatever its head says. wget ends one at its
    head when its status is not a 2xx, and Varnish when it asks for
    `keep-alive`; aria2 ends one that has a `Content-Encoding` with the
    compressed stream; nginx before 1.23, Varnish or curl end one at the last
    chunk when a `Transfer-Encoding` line names `chunked` without ending the
    field with it, as in `chunked, identity` or in a line `chunked` followed by
    another one. No client is known to end the others early, and they announce
    the close as well: RFC 9112 §9.6 asks a sender that intends to close the
    connection to say so, and a client that nobody tried is told too.

  Behind the first two kinds the callback clears `keep_alive_frontend` too,
  since nothing else would close the connection behind a response that has a
  length or chunks. It cannot see that the head of a response read over HTTP/2
  ends the stream, so one of them that states no length closes the connection
  even when it is empty. Pinned by
  `an_unframed_http11_response_is_close_delimited_and_a_framed_one_is_not`,
  `a_response_that_a_client_may_end_early_announces_the_close`,
  `an_unframed_response_that_asks_for_keep_alive_announces_the_close` and
  `a_response_that_names_chunked_without_being_chunked_announces_the_close`
  (`editor.rs`), by the e2e tests of the last two names and
  `test_h1_unframed_response_announces_the_close` in `mux_tests.rs`, by
  `test_h1_a_response_that_a_client_may_end_early_ends_the_connection`
  (`crates/testing/e2e/src/tests/h1_security_tests.rs`) and, behind an H2
  backend, by `an_h1_client_keeps_its_connection_behind_an_h2_response_it_reads_whole`
  (`crates/proto/src/protocol/mux/h1.rs`) and
  `test_a_205_with_content_from_an_h2_backend_closes_the_h1_client`
  (`crates/testing/e2e/src/tests/h2_security_header_injection.rs`).

  A response whose codings end with `chunked` and then empty elements, as in
  `chunked,` or in a line `chunked` followed by an empty one, is not among
  them: a recipient ignores empty elements (RFC 9110 §5.6.1), so kawa reads
  the response as chunked, and leaves them out of what it writes
  (`trim_empty_elements`, `crates/kawa/src/protocol/h1/parser/mod.rs`). It
  refuses a request spelled that way (§2.1). Pinned by
  `a_response_that_ends_with_empty_codings_is_chunked` (`editor.rs`) and
  `test_h2_chunked_body_behind_an_empty_coding_is_decoded`
  (`h2_correctness_tests.rs`).

  The cleared `keep_alive_backend` is what sends a backend EOF into
  `ConnectionH1::terminate_close_delimited` (`crates/proto/src/protocol/mux/h1.rs`),
  where only a body with neither `Content-Length` nor chunked coding ends
  cleanly: a body the close cut short ends in `ParsingPhase::Error`,
  RST_STREAM to an H2 client and a closed connection to an H1 one. So does any
  body when the backend resets its connection (`ConnectionH1::cut_response`)
  (`crates/proto/src/protocol/mux/LIFECYCLE.md` §8.4). It is also what closes an H1
  client connection after the response, cleanly ended or not:
  `ConnectionH1::handle_write` keeps the connection only while both
  `keep_alive_frontend` and `keep_alive_backend` hold (RFC 9112 §9.6,
  sozu-proxy/sozu#1642). The callback clears `keep_alive_frontend` itself
  behind a response that a client may end early (above) and for an HTTP/1.0
  client (below). An H2 client keeps its connection all the same: `HttpContext` also
  serves H2 frontends, but `ConnectionH2::write_streams`
  (`crates/proto/src/protocol/mux/h2.rs`) does not read that flag
  (sozu-proxy/sozu#1740).

  The status line carries Sōzu's own version, not the backend's (RFC 9110
  §6.2, sozu-proxy/sozu#16). kawa's H1 converter writes `HTTP/1.1` for
  `Version::V11` and `Version::V20` but `HTTP/1.0` for `Version::V10`, so
  `on_response_headers` rewrites an HTTP/1.0 response to `Version::V11`; the
  H2 converter ignores the version. HTTP/1.1 is persistent by default where
  HTTP/1.0 is not (RFC 9112 §9.3), so the same branch clears
  `keep_alive_backend` for an HTTP/1.0 response that lacks a `keep-alive`
  connection option or carries `Transfer-Encoding` (faulty framing in
  HTTP/1.0, RFC 9112 §6.1), on top of the close-delimited body that clears
  it for every version (above). For any of the three it then
  merges the response's `Connection` options, Sōzu's own only since the
  strip above, into one line ending in `close` (RFC 9112 §9.6), dropping
  the `keep-alive` the close contradicts. That flag then does what a backend
  `Connection: close` does above: the backend EOF ends a close-delimited
  body, and the H1 client connection closes after the response, so a
  backend that answers HTTP/1.0 without `keep-alive` costs its H1 clients a
  new connection per response. The H2 converter drops the merged line with
  every connection-specific one, and the H2 connection stays open. A 1xx is
  left alone apart from its version: its persistence belongs to the final
  response, which runs the callback again, and a 101 keeps its
  `Connection: Upgrade`. A persistent HTTP/1.0 response
  (`Connection: keep-alive` with a length) keeps both connections and its
  header. The `close` option is matched as a list token, for every version,
  so `Connection: keep-alive, close` closes the backend too. While Sōzu
  shuts down, every final response gets the same merged line ending in
  `close`, in HTTP/1.1 as in HTTP/1.0 and with or without a `Connection` of
  its own, since `ConnectionH1::handle_write` closes the client connection after
  it; the backend's own `close` still clears `keep_alive_backend`, and a 1xx
  is left alone as above (sozu-proxy/sozu#1690, covered by
  `a_shutting_down_response_announces_only_the_close` and
  `a_shutting_down_interim_response_is_left_alone`). Covered by
  `an_http10_keep_alive_response_is_forwarded_as_http11`,
  `an_http10_response_without_keep_alive_is_forwarded_as_http11_with_close`,
  `a_close_option_in_a_connection_list_closes_the_backend`,
  `a_non_persistent_http10_response_announces_only_the_close`,
  `a_chunked_http10_response_closes_the_backend`,
  `an_http10_101_keeps_its_connection_upgrade`,
  `an_http10_100_leaves_persistence_to_the_final_response` (unit, in
  `editor.rs`), the `test_h1_http10_*` rows of
  `crates/testing/e2e/src/tests/mux_tests.rs` and the `test_h2_http10_*` rows of
  `crates/testing/e2e/src/tests/h2_correctness_tests.rs`.

  A client that speaks HTTP/1.0 (`HttpContext::client_is_http10`) waits for its
  connection to close behind the response, unless it asked for `keep-alive`
  (RFC 9112 §9.3): without that option, `on_request_headers` clears
  `keep_alive_frontend`. With it, `on_response_headers` clears the flag when the
  backend closes, and when the client cannot tell where the response ends: it
  is sent no chunk, so nothing but the close ends a response that states no
  length and may have content. The response then says what is done, `close` or
  `keep-alive`, which the backend had no reason to say when it speaks another
  version. A page of Sōzu keeps the connection when it lists `keep-alive`
  itself (`set_default_answer_with`,
  `crates/proto/src/protocol/mux/answers.rs`). What the version does not have is
  taken out as the response is written, by `ConnectionH1::fit_http10_client`
  (`crates/proto/src/protocol/mux/h1.rs`): the head of an interim response, which a
  server MUST NOT send to such a client (RFC 9110 §15.2), and the chunked
  coding (RFC 9112 §6.1). A backend that speaks HTTP/1.1 reads the version of
  the client in the request, and most settle all of this themselves; one that
  speaks HTTP/2 cannot, and the client waited for the frontend timeout. Pinned
  by `an_http10_client_keeps_its_connection_only_when_it_asks` (`editor.rs`),
  `an_http10_client_is_sent_neither_an_interim_head_nor_chunks`
  (`crates/proto/src/protocol/mux/h1.rs`),
  `an_answer_without_keep_alive_closes_the_connection_of_an_http10_client`
  (`crates/proto/src/protocol/mux/answers.rs`) and
  `crates/testing/e2e/src/tests/http10_client_tests.rs`.

`HttpContext::extract_route` (`editor.rs`) hands the mux router the
authority, path and method it needs, and `HttpContext::log_context`
(`editor.rs`) is the canonical helper for producing the
`LogContext { session_id, request_id, cluster_id, backend_id }` record consumed
by every `log_context!` macro that has an `HttpContext` in scope — prefer it
over hand-rolling a struct literal (per repo `CLAUDE.md`).

Notable security-relevant fields on `HttpContext`:

- `tls_server_name` (`editor.rs`) — SNI captured at handshake (lowercased,
  trailing dot stripped). Used for logging and as a fallback exact-match check
  when `tls_cert_names` is unavailable.
- `tls_cert_names` (`editor.rs`) — `Option<Arc<Vec<String>>>` snapshot of
  the SAN dNSName entries of the certificate Sōzu actually served on this TLS
  session (RFC 6125 §6.4.4: when the SAN extension contains at least one
  dNSName entry, those entries are authoritative and the Common Name is
  ignored — Sōzu only honours CN as a fallback when SAN is absent or has no
  dNSName entry). Captured once at handshake from the cert resolver, frozen
  for the connection lifetime, `Arc`-shared across every per-stream
  `HttpContext` so H2 fan-out allocates once. The routing layer matches
  `:authority` against this set with RFC 6125 §6.4.3 wildcard handling,
  accepting browser connection coalescing while preserving the
  CWE-346 / CWE-444 trust boundary (operator-defined SAN scope). `None` when
  the resolver fell back to the default cert — routing then fall-backs to
  legacy SNI exact-match.
- `strict_sni_binding` (`editor.rs`) — mirrors
  `HttpsListenerConfig::strict_sni_binding`; gates the `tls_cert_names` check
  on/off. Defends against cross-tenant authority spoofing (CWE-346 / CWE-444).
- `xff_chain` (`editor.rs`) — verbatim upstream `X-Forwarded-For` snapshot
  taken before Sōzu appends its own hop, so the access log records the
  attested chain even when Sōzu mutates the live header.
- `x_request_id` (`editor.rs`) — universal correlation token; populated
  unconditionally in `on_request_headers` so the access log always has a
  cross-component join key.

What reaches the callbacks has already passed kawa's own grammar. Since kawa
0.7.3 (CleverCloud/kawa#31) that grammar refuses an empty method, an empty
request-target and a field line with an empty name (RFC 9110 §5.6.2
`token = 1*tchar`, RFC 9112 §3.2), in a request, a response or a trailer
section, and a request with more than one `Host` field line, whatever their
values (RFC 9112 §3.2). The authority `on_request_headers` captures therefore
comes from the request line or from the one `Host` line there is: kawa 0.7.2
routed on the first line and dropped the others without a trace. A request
kawa refuses is answered 400 and a response 502, before any callback runs.
The HTTP/2 path refuses a repeated `host` field itself
(`kawa::h2::headers::decode_head`, `crates/kawa/src/protocol/h2/headers.rs`). Pinned by
`test_h1_multiple_host_headers`, `test_h1_empty_request_line_tokens`,
`test_h1_empty_field_name` and `test_h1_empty_field_name_in_response`
(`crates/testing/e2e/src/tests/h1_security_tests.rs`), all four red against kawa 0.7.2.

### 2.1 CL.TE framing guard (`on_request_headers`)

The very first thing `HttpContext::on_request_headers` does (`editor.rs`, before
capturing `:method`/authority/path) is reject requests whose Transfer-Encoding
framing is ambiguous (RFC 9110 §7.6 / RFC 9112 §6.1; reopen of
[#726](https://github.com/sozu-proxy/sozu/issues/726)). An intermediary must not
forward a message whose framing is ambiguous.

The guard runs once per request, after kawa's own header pass (`process_headers`)
has finalised `body_size` but before `HttpContext` captures anything from the
request. kawa never elides the `Transfer-Encoding` header, so every TE field line
is still there to be forwarded, and `body_size` alone cannot tell you how many
there were — which is why the guard folds over the blocks rather than reading the
aggregate.

kawa **>= 0.7.1** resolves the combined Transfer-Encoding from the LAST TE field
line, per RFC 9110 §5.3 combining, and errors the parse for a REQUEST whose
combined final coding is not `chunked` (RFC 9112 §6.3), returning before
`callbacks.on_headers` is called at all. Two consequences, read from kawa's
`src/protocol/h1/parser/mod.rs` rather than measured here (0.7.1 and 0.7.2, the
version this workspace locks, resolve Transfer-Encoding identically):

- a leading `Transfer-Encoding: chunked` line can no longer latch chunked framing
  while a later `identity` line rides along. That latch was a kawa **0.7.0**
  shape, and it is the shape the second and third clauses below were written
  against;
- the residual gap is the mirror of it: a chunked-final LAST line with a
  differently-framed EARLIER one — `identity` then `chunked` — parses clean under
  kawa >= 0.7.1, and forwarding both lines is what the count clause refuses.

The guard therefore folds over every non-elided `Transfer-Encoding` header in
`request.blocks` (the `te_count` fold at the top of
`HttpContext::on_request_headers`, `crates/proto/src/protocol/kawa_h1/editor.rs`),
producing `te_count`, `te_all_suffix_chunked` — true only when EVERY such value's literal
trailing bytes are `chunked` (`compare_no_case` over the last seven bytes) — and
`te_repeats_chunked`, true when an element listed before those seven bytes is the
chunked coding already (`is_chunked_coding`, `editor.rs`: any case, any parameter).
`is_http10` comes from the version of the request line. The rejection predicate is
exactly (the `if` that follows the fold):

```rust
te_count > 1
    || (te_count == 1
        && (is_http10
            || !te_all_suffix_chunked
            || te_repeats_chunked
            || request.body_size != kawa::BodySize::Chunked))
```

which rejects five distinct shapes:

- `te_count > 1` — more than one non-elided TE header. RFC 9112 §6.1 requires
  `chunked` be applied once and be the final coding; multiple TE field lines
  cannot be safely reconciled here, and forwarding them all hands the backend the
  combining problem sōzu just declined to solve. It fires on a request kawa
  accepted, in the `identity`-then-`chunked` shape above;
- a TE header in an HTTP/1.0 request (`is_http10`). `Transfer-Encoding` came with
  HTTP/1.1, and RFC 9112 §6.1 has a recipient treat the framing of an HTTP/1.0
  message that carries it as faulty, even with a `Content-Length` beside it. kawa
  frames the body as chunked, whatever the version, and leaves the verdict to its
  caller, so this clause is the only one that refuses it. The request used to be
  forwarded as it came, `HTTP/1.0` included, on a backend connection Sōzu keeps
  open: a backend that ignores `Transfer-Encoding` in HTTP/1.0, as Go's `net/http`
  does, read an empty body and, under `Connection: keep-alive`, took the chunks for
  its next request;
- one TE header that lists `chunked` more than once (`te_repeats_chunked`),
  e.g. `Transfer-Encoding: chunked, chunked`. A sender MUST NOT apply chunked twice
  (RFC 9112 §6.1). kawa frames such a request on its final coding, once, and accepts
  it, so this clause too is the only one that refuses it;
- one surviving TE header whose final coding is not `chunked`
  (`!te_all_suffix_chunked`), e.g. `Transfer-Encoding: chunked, gzip`;
- one surviving TE header while kawa did not adopt chunked framing
  (`body_size != BodySize::Chunked`).

The last two cannot fire under kawa >= 0.7.1: a TE line that survives to this point
is chunked-final, or kawa already refused the request, and `body_size` is then
`Chunked`. They stay as defense in depth against a kawa regression — do not read
either as closing a live hole, and do not delete them on that basis. The
`not-final-coding` and `multi-line-chunked-then-identity` rows of `e2e`'s
`TE_SMUGGLING_CASES` do still answer 400, but through kawa's own refusal rather
than through this predicate. Only this predicate refuses the HTTP/1.0 and the
repeated-coding requests: `FAULTY_TE_CASES`, in the same file, sends them to a
worker, and `an_http10_request_with_a_transfer_encoding_is_rejected` and
`a_transfer_encoding_that_lists_chunked_twice_is_rejected` pin them in `editor.rs`.

**An OWS-obfuscated coding is NOT rejected by this guard.** kawa >= 0.7.1
excludes leading/trailing OWS from every field value (RFC 9112 §5), so
`chunked\t` and `chunked ` read as `chunked`: `te_all_suffix_chunked` stays
true, kawa frames the message as chunked and elides the Content-Length, and the
request is legal. What keeps it safe is that the coding sozu framed on is the
coding it forwards — the obfuscated spelling never reaches the backend — which
`e2e`'s `test_h1_te_ows_forwarded_canonically` pins on the forwarded bytes.
(kawa 0.7.0 framed on the trimmed reading but forwarded the raw field line; a
backend that did not itself trim then saw no recognised coding and no length,
and read the chunked body as a pipelined request. That is the TE.TE desync
`chunked\t` used to be refused for.) The `trailing-tab` / `trailing-space`
entries in `TE_SMUGGLING_CASES` still 400, but for their invalid chunked
**body** — `Hello` is not a chunk — not through this predicate.

If the predicate holds, the guard increments
`names::http::FRONTEND_TE_SMUGGLING`, logs a `warn!`, and calls
`request.parsing_phase.error(...)` before returning early. It does **not**
short-circuit anything else in kawa — the very next line back in
`kawa::h1::parse`'s loop re-checks `parsing_phase`, sees `Error`, and returns.

#### A message with both framings (`on_content_length_overridden`)

A `Content-Length` beside a chunked `Transfer-Encoding` is not refused. kawa ends
the body at its last chunk and takes every `Content-Length` out (RFC 9112 §6.3
rule 3), so what Sōzu forwards has one framing and every reader behind it finds
the same end. The peer that the message came from may have found another one: a
proxy in front of Sōzu that reads such a request by its length relays the bytes
behind the last chunk as the rest of the body, and Sōzu used to route and answer
them as the next request of the connection, which that proxy never checked
(CWE-444). RFC 9112 §6.1 therefore requires a server that accepts such a request
to close the connection behind its response.

Nothing in the message that Sōzu holds says that it had both, so kawa tells its
caller: `ParserCallbacks::on_content_length_overridden`
(`crates/kawa/src/protocol/h1/parser/mod.rs`), called just before `on_headers`.
`HttpContext` answers it by the kind of the message:

- a request clears `keep_alive_frontend`, as a client's `Connection: close`
  does, so `ConnectionH1::handle_write` closes the connection behind the
  response and reads no other request from it. `request_has_two_framings` has
  `on_response_headers` announce that close (RFC 9112 §9.6), which the backend
  does not know of. A 1xx is left alone, as above;
- a response sets `response_has_two_framings`, and `ConnectionH1::end_stream`
  (`crates/proto/src/protocol/mux/h1.rs`) closes the backend connection instead of
  pooling it. The client connection is kept, over HTTP/1.1 as over HTTP/2, since
  the client got one framing. `keep_alive_backend` is not cleared: a body cut
  before its last chunk would then pass for a close-delimited one
  (`shared::end_stream_decision`, `crates/proto/src/protocol/mux/shared.rs`).

Covered by `an_overridden_content_length_is_told_to_the_caller`
(`crates/kawa/tests/edge_cases.rs`), `a_request_with_two_framings_closes_the_client_behind_its_response`
and `a_response_with_two_framings_is_the_last_of_its_backend_connection` (unit, in
`editor.rs`), and end to end by `test_h1_two_framings_end_the_connection`
(`crates/testing/e2e/src/tests/h1_security_tests.rs`), where the hidden request used
to reach its backend, and by the two `two_framings` tests of
`crates/testing/e2e/src/tests/h1_backend_unsolicited_data_tests.rs`.

#### Content-Length value clause

Right after the Transfer-Encoding predicate, `on_request_headers` rejects a
request whose non-elided `Content-Length` value is not exclusively ASCII
digits (`has_non_digit_content_length`, `editor.rs`). RFC 9110 §8.6 defines
`Content-Length = 1*DIGIT` and forbids a sender to forward a message whose
value does not match it; RFC 9112 §6.3 rule 5 makes it an unrecoverable
framing error (400 for a request, 502 for a response received by a proxy).

kawa 0.7.1's `process_headers` read the value with `nom::ParseTo`, i.e.
`usize::from_str`, which accepts one leading `+`, and left the field line
in place with its original spelling (CleverCloud/kawa#25). Without the
clause, `Content-Length: +5` framed a 5-byte body and reached the backend as
`+5`: a backend that refuses or re-reads that spelling takes the body for the
start of the next request, never routed nor Basic-auth checked (CWE-444,
sozu-proxy/sozu#1652).

kawa **>= 0.7.2** checks the value against `1*DIGIT` itself, before parsing it
and before `callbacks.on_headers` is called
([CleverCloud/kawa#26](https://github.com/CleverCloud/kawa/pull/26)), so every
non-digit spelling is refused by kawa with `Invalid Content-Length field
value`, and the parse error is still answered 400 (502 for a response). The
clause no longer fires on any traffic kawa accepts: it stays as defense in
depth against a kawa regression, and the `FRONTEND_CONTENT_LENGTH_INVALID` /
`BACKEND_CONTENT_LENGTH_INVALID` counters stay at zero while kawa holds —
such a message is counted in `http.frontend_parse_errors` /
`http.backend_parse_errors` instead. Do not delete the clause on that basis.

| Value | kawa 0.7.1 | kawa >= 0.7.2 (locked) |
|---|---|---|
| `+5`, `+0` | accepted by kawa; rejected by this clause (400) | refused by kawa (400); the clause is defense in depth |
| `-0`, `+`, `5 5`, `0x5`, `5.0`, overflow, non-ASCII digits, empty | refused by kawa (400) | refused by kawa (400) |
| `5, 5` | refused by kawa (400) | refused by kawa (400); RFC 9110 §8.6 lets a recipient reject or collapse a list of equal values, and Sōzu rejects |
| `005` | `1*DIGIT`: accepted and forwarded as sent, as the H2 path forwards it | same |

Only non-elided lines are judged, because they are the lines the H1
serializer forwards: kawa elides a second line equal to the first and
every `Content-Length` beside a `Transfer-Encoding` (RFC 9110 §6.3). Under
kawa 0.7.1, `5` then `+5` forwarded `5` (the second line parsed equal and was
elided) while `+5` then `5` was rejected by this clause; kawa >= 0.7.2 judges
every line against `1*DIGIT` first, so both orders are refused by kawa. The guard
increments `names::http::FRONTEND_CONTENT_LENGTH_INVALID`, logs a `warn!`
and errors the parse, like the predicate above. The clause cannot fire for an
H2 request: `write_regular_header` (`crates/kawa/src/protocol/h2/headers.rs`)
already refuses a non-digit `content-length` with `RejectReason::DuplicateCl` before this callback runs.

`on_response_headers` applies the same check first, before the 204/304/1xx
override of `body_size`, and increments
`names::http::BACKEND_CONTENT_LENGTH_INVALID`. The failed response parse makes
`ConnectionH1::handle_read` end the backend stream, and
`shared::end_stream_decision` answers the client 502 because no byte of the
response was consumed.

Covered by `a_request_content_length_that_is_not_only_digits_is_rejected`,
`a_forwarded_content_length_is_only_digits`,
`a_response_content_length_that_is_not_only_digits_is_rejected` and
`the_content_length_helper_judges_every_non_digit_value` (unit, in
`editor.rs`) and by `test_h1_signed_content_length_request_rejected`,
`test_h1_signed_content_length_response_rejected` and
`test_h1_leading_zero_content_length_forwarded` in
`crates/testing/e2e/src/tests/h1_security_tests.rs`. Under kawa >= 0.7.2 the parse-driven
tests and the e2e tests pin the end-to-end outcome — kawa's refusal and the
clause together — so deleting the clause alone leaves them green. The only
test that still goes red on the clause by itself is
`the_content_length_helper_judges_every_non_digit_value`, which calls the
helper directly. To see the parse-driven tests red on the clause, build
against kawa 0.7.1 from crates.io (`kawa = { version = "=0.7.1", … }` in the
root `Cargo.toml`, in place of the path dependency) and delete the clause: the `+5`
rows then parse clean.

The resulting `ParsingPhase::Error` is observed by the mux H1 connection in
`ConnectionH1::handle_read` (`crates/proto/src/protocol/mux/h1.rs`), which checks
`kawa.is_error()` immediately after `kawa::h1::parse` and, on the server side,
calls
`set_default_answer(..., 400, ...)` and returns — before routing or the
per-frontend Basic-auth check (the `check_basic` guard in
`Router::route_from_request`, `mux/router.rs`, calling
`mux/auth.rs::check_basic`) run, so an ambiguously-framed request is
rejected before it reaches routing. Note that `crate::protocol::http` is a
`pub use ... kawa_h1 as http` re-export, not a separate type, so a grep for
consumers must search both spellings.

Mirrors the equivalent HTTP/2 → H1 defense, `RejectReason::ClTeConflict`
(`crates/kawa/src/protocol/h2/headers.rs`).

#### Request-target fragment clause

Right after the Content-Length value clause, `on_request_headers` rejects a
request whose request-target carries a `#`. RFC 9112 §3.2 leaves the fragment
out of every form of request-target. kawa admits `#` in the request line (its
`vchar` table) and keeps it in the origin-form path, which is the whole target,
and the H1 serializer forwards the target as received. The router matches that
path raw and cuts the query at `?` only (`split_query`,
`crates/proto/src/router/mod.rs`), so `GET /panel#` missed an `EQUALS`, an anchored
`REGEX` or a `REGEX_PATH` rule for `/panel`, fell to a broader frontend of the
same host, and skipped that rule's `required_auth` or deny, while a backend that
drops the fragment, such as a Node.js handler that reads `req.url` with the
WHATWG `URL` parser, served `/panel`.

The clause judges the status line's `uri`, the whole target as received, not
the path kawa split from it, so the absolute form is caught wherever the `#`
sits: `http://host/panel#` and `http://host#/panel` alike. A percent-encoded
`%23` is not a fragment and is forwarded as sent, as is a `#` in a header value
or in the body. kawa refuses none of these targets itself, so unlike the
Content-Length clause above this one fires on traffic kawa accepts, and deleting it turns its
tests red. The guard increments
`names::http::FRONTEND_REQUEST_TARGET_FRAGMENT`, logs a `warn!` and errors the
parse, which is answered 400 before routing at both frontend parse sites of
`ConnectionH1` (`crates/proto/src/protocol/mux/h1.rs`): `ConnectionH1::handle_read`, and
the keep-alive branch of `ConnectionH1::handle_write` that parses a pipelined
request. Both also count `http.frontend_parse_errors`.

The clause cannot fire for an H2 request: `kawa::h2::headers::decode_head` already
refuses a `:path` carrying `#` with `RejectReason::InvalidPath`
(`h2.headers.rejected.invalid_path`) before this callback runs, and builds the
status line's `uri` from that `:path`.

Covered by `a_request_target_carrying_a_fragment_is_rejected` and
`a_hash_outside_the_request_target_is_forwarded` (unit, in `editor.rs`) and by
`test_h1_request_target_fragment_refused` in
`crates/testing/e2e/src/tests/h1_security_tests.rs`.

#### CONNECT clause

Right after the request-target clause, `on_request_headers` rejects a request
whose method is `CONNECT`. RFC 9110 §9.3.6 makes `CONNECT` a request for a
tunnel to the authority in its target, and Sōzu sets up no tunnel. kawa parses
the authority form (`CONNECT host:port HTTP/1.1`) like any request line, so the
request used to be routed on its authority and forwarded as received, and the
backend's answer relayed as an ordinary response. After a 2xx the client and
the backend each believe they hold a tunnel, and no byte of it is relayed: Sōzu
goes on reading the client as HTTP. Behind a 2xx with no framing, which it takes
for a body that ends when the backend closes, it holds the client's bytes back;
behind a framed one it parses them as a new request, which it routes and
forwards on its own.

The method is compared without case, as kawa's `parse_url` compares it to pick
the authority form for the target. A method that only starts or ends with
`CONNECT` is a token like any other and is forwarded. kawa refuses none of
these requests itself, so the clause fires on traffic kawa accepts, and deleting
it turns its tests red. The guard increments
`names::http::FRONTEND_CONNECT_METHOD`, logs a `warn!` and errors the parse,
which is answered 400 before routing at the same two parse sites as the
request-target clause, with the same `http.frontend_parse_errors` accounting.

The clause cannot fire for an H2 request: `kawa::h2::headers::decode_head` already
refuses a stream whose `:method` is `CONNECT` with `RejectReason::ConnectMethod`
(`h2.headers.rejected.connect_method`) before this callback runs, whether the
request follows RFC 9113 §8.5 or carries `:scheme` and `:path`.

Covered by `a_connect_request_is_rejected` and
`a_method_that_is_not_connect_is_forwarded` (unit, in `editor.rs`), by
`test_h1_connect_method_refused` in `crates/testing/e2e/src/tests/h1_security_tests.rs` and,
for HTTP/2, by `a_connect_request_is_refused_whatever_its_pseudo_headers`
(unit, in `crates/proto/src/protocol/mux/pkawa.rs`) and `test_h2_connect_refused` in
`crates/testing/e2e/src/tests/h2_security_header_injection.rs`.

### 2.2 A request without Content-Length or Transfer-Encoding has no body

RFC 9112 §6.3 rule 7: a request with neither header has a zero-length body,
whatever its method or version. Read-until-close (rule 8) belongs to
responses only. kawa 0.7.1 did not make that distinction: after
`process_headers`, `kawa::h1::parse` mapped `BodySize::Empty` to
`ParsingPhase::Body` with `expects = 1` for both kinds, and its `Body` arm
takes every byte left in the buffer when `body_size` is `Empty`
(CleverCloud/kawa#23). Left alone, a request pipelined behind a plain `GET`
became that `GET`'s body and was forwarded raw to its backend — never routed,
never checked by `check_basic`, without `Sozu-Id` or `X-Forwarded-*`
(CWE-444, sozu-proxy/sozu#1650).

kawa **>= 0.7.2** applies rule 7 itself
([CleverCloud/kawa#27](https://github.com/CleverCloud/kawa/pull/27)): for a
request, `kawa::h1::parse` maps `BodySize::Empty` to
`ParsingPhase::Terminated` before calling `callbacks.on_headers`, pushes the
end-of-headers `Flags` block with `end_stream: true`, and leaves the bytes
that follow in `unparsed_data()`. Responses keep the close-delimited mapping.
The request is therefore forwarded complete, `ConnectionH1::handle_read` stops
reading the frontend, and the pipelined request stays unparsed until the
keep-alive branch of `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`)
parses, routes and edits it on its own. `body_size` stays `Empty`: nothing is
injected on the wire, the phase alone ends the message.

`HttpContext::on_request_headers` (`editor.rs`) still sets
`ParsingPhase::Terminated` when it finds `parsing_phase == ParsingPhase::Body`
and `body_size == BodySize::Empty`. Under kawa >= 0.7.2 that branch never
fires — the H1 parser no longer calls back in that state — and it stays as
defense in depth against a kawa regression; do not delete it on that basis.
kawa pushes the end-of-headers `Flags` block right after the callback with
`end_stream: kawa.is_terminated()`, which is why a phase set there would
still end the stream.

- **The `ParsingPhase::Body` conjunct confines the rule to the H1 parser.**
  `pkawa::handle_header` (`crates/proto/src/protocol/mux/pkawa.rs`) calls the same
  `on_headers` for an H2 request while `body_size` is still `Empty` and the
  phase still the initial one, then frames a request whose DATA follows as
  chunked — unless the callback terminated it. `Empty` alone would drop those
  bodies (`an_h2_request_is_left_for_pkawa_to_frame`).
- **Responses keep their framing.** `on_response_headers` never runs this
  rule, so a response without length stays close-delimited, ended by
  `ConnectionH1::terminate_close_delimited`: `on_response_headers` clears
  `keep_alive_backend` for it, so the backend EOF ends the body instead of
  being judged a truncation. The response announces that close, and one in
  HTTP/1.0 has its version edited too (§2), but none gets a length.
- **Interactions.** `Expect: 100-continue` with no length has no body to wait
  for. A WebSocket `GET` with `Upgrade` has no body either; the 101 still
  switches to the pipe. Bytes a client sends behind the upgrade request
  before the 101 (which RFC 6455 §4.1 forbids) are held and reach the
  backend after the 101, through the pipe, whether they share the request's
  segment or not; they used to be forwarded before the 101 as the request's
  body. Measured on 2026-09-28 with a temporary e2e probe on a clear
  listener. `CONNECT` is not tunnelled by Sōzu: its request ends
  after its headers like any other, where it used to stream client bytes to
  the backend as a close-delimited "body". HTTP/1.0 follows the same rule.

Covered by `a_request_without_length_ends_after_its_headers`,
`a_framed_request_and_an_unframed_response_keep_their_bodies` (unit, in
`editor.rs`) and the `test_h1_unframed_request_then_*` rows of
`crates/testing/e2e/src/tests/h1_security_tests.rs`, which pipeline a second request behind
an unframed `GET`, `HEAD`, `DELETE` or `POST` in one write, to the same
cluster, another cluster and a Basic-auth-gated cluster, over clear and TLS
listeners. Under kawa >= 0.7.2 these tests pin kawa's rule 7 and the Sōzu
branch together, so deleting the branch alone leaves them green; to see
them red on the branch, build against kawa 0.7.1 from crates.io (`kawa = { version
= "=0.7.1", … }` in the root `Cargo.toml`, in place of the path dependency) and
delete it.

### 2.3 Request trailers never carry client attribution or header-only fields

`HttpContext::on_request_headers` edits the header block only. kawa's H1
parser calls no callback for a chunked request's trailer section: its
`ParsingPhase::Trailers` arm pushes each trailer field as a `Block::Header`
after the `Flags` block carrying `end_body` (the last chunk), then closes the
section with a `Flags` block carrying `end_header` and `end_stream`. Until
sozu-proxy/sozu#1689 those fields reached the backend verbatim, so a client
could append `X-Forwarded-For`, `Forwarded` or `X-Real-IP` to its body and
hand a forged address to a backend that merges trailers into its header view.
Until sozu-proxy/sozu#1701 the same went for `Content-Length`, `Host`,
`Authorization` and every other field whose meaning is fixed by the header
block, and nothing bounded the number of trailer fields but the buffer.

`HttpContext::filter_request_trailers` (`editor.rs`) closes both paths. Both
frontend parse sites of `ConnectionH1` (`crates/proto/src/protocol/mux/h1.rs`) call it
right after `kawa::h1::parse`: `ConnectionH1::handle_read`, and the keep-alive
branch of `ConnectionH1::handle_write` that parses a pipelined request.

- **Client attribution.** Every field named in `TRAILER_SPOOF_VECTOR_HEADERS`
  (`editor.rs`), compared without case, is elided: `X-Real-IP`,
  `X-Forwarded-For`, `Forwarded`, `X-Request-Id`, `X-Forwarded-Proto`,
  `X-Forwarded-Port` and `X-Forwarded-Host`. The H2 filter
  `pkawa::handle_trailer` (`crates/proto/src/protocol/mux/pkawa.rs`) reads the same
  list, so the two frontends drop the same names. Each elided H1 field
  increments `http.trailer.spoof_vector_elided`.
- **Header-only fields.** Every field named in `TRAILER_FORBIDDEN_FIELDS`
  (`crates/kawa/src/protocol/field.rs`), compared without case, is elided and increments
  `http.trailer.forbidden_field_elided`. `pkawa::handle_trailer` reads the
  same list for an H2 request trailer block and counts each drop in
  `h2.trailer.forbidden_field_elided` (sozu-proxy/sozu#1714). RFC 9110
  §6.5.1 keeps out of a trailer section the fields "whose evaluation is necessary prior to receiving
  the content, such as those that describe message framing, routing,
  authentication, request modifiers, response controls, or content format",
  but names only those categories; the list takes the names RFC 7230 §4.1.2
  gave for each of them on the request side (`Content-Length`,
  `Transfer-Encoding`; `Host`; the controls and conditionals of RFC 7231
  §5.1–§5.2; `Authorization`, `Proxy-Authorization`, `Cookie`;
  `Content-Encoding`, `Content-Type`, `Content-Range`, `Trailer`) and adds the
  connection-specific `Connection`, `Keep-Alive`, `Proxy-Connection` and
  `Upgrade`, which RFC 9110 §7.6.1 has an intermediary remove before
  forwarding.
- **Request lines.** A field whose line also reads as a request line, such as
  `GET: /hidden HTTP/1.1`, is elided whatever its name, and counted with the
  header-only ones. Some servers do not read the trailer section. Cheroot leaves
  the whole of it on the connection, and eventlet left all but its first line
  before 0.40.3 (CVE-2025-58068). They take what is left for the next request,
  which Sōzu has neither routed nor checked (CWE-444).
  `kawa::h1::trailers::reads_as_request_line` looks for white space just before
  `HTTP/` in the value: such a server takes any name for a method, so the name
  tells nothing. White space is every byte that is not a visible ASCII character,
  and the case does not matter, because servers differ on both.
  `pkawa::handle_trailer` applies the same rule.
- **The last request of its backend connection.** The other fields go through,
  for the backends that read them. One that does not still takes them for a
  request, and answers it, most often with a 400. That answer would pass for the
  one of the next request written on the connection.
  `ConnectionH1::poll_write_target` notes that trailers go to an HTTP/1.1 backend
  (`HttpContext::request_has_trailers`), and `ConnectionH1::end_stream` closes the
  connection instead of pooling it. Sōzu cannot announce the close: the head is
  gone when the trailers come.
- **Elided, not refused.** RFC 7230 §4.1.2 has a recipient "ignore (or
  consider as an error)" a forbidden trailer field, and RFC 9112 §7.1.2 lets a
  recipient "selectively retain or discard the received trailer fields".
  Eliding keeps the request whole for the backend, which already holds its
  head and body when the trailer section arrives, and matches how the H2
  frontend drops a spoof vector.
- **Field bound.** Every trailer field, elided or not, counts against
  `HttpContext::max_trailer_fields`, which `Context::create_stream`
  (`crates/proto/src/protocol/mux/mod.rs`) copies from the listener's
  `h2_max_header_fields`: `pkawa::handle_trailer` counts an H2 trailer block
  against the same value, elided fields included. The running count lives in
  `HttpContext::trailer_fields`, because `prepare` may already have drained
  the earlier fields towards the backend; `HttpContext::reset` zeroes it for
  the next pipelined request. The field that goes over the bound marks the
  kawa in error, so the parse-error branch of the call site answers it: 400
  when no response started, or a cut response when the backend already
  answered (the `Position::Server` arms of that branch in
  `ConnectionH1::handle_read`). Both arms first end the backend stream when the
  stream is linked, because the head and body may already sit on the backend
  as a request cut before its trailer section. On an H1 backend the
  connection then closes and is never pooled. The 400 arm clears the response
  before it replaces it, because a complete response would return the
  connection to the keep-alive pool; the cut-response arm clears
  `keep_alive_backend` for the same reason. On an H2 backend only that stream
  ends: `ConnectionH2::end_stream` (`crates/proto/src/protocol/mux/h2.rs`) resets it with
  `RST_STREAM(CANCEL)` when its request reached the wire, and the shared
  connection stays open for its other streams (sozu-proxy/sozu#1716). The
  client connection closes once the answer is flushed, whatever the answer's
  `Connection` header says: the rejected request was never received whole, so
  `ConnectionH1::handle_write` reads no further request from that connection
  (RFC 9112 §6.3, sozu-proxy/sozu#1721). The field over the bound is never forwarded. The request
  is refused rather than trimmed, as H2 resets the stream with
  `ENHANCE_YOUR_CALM`, because a peer sending that many trailer fields is
  either broken or probing, and no default answer exists for 431; 400 is the
  answer every other H1 framing violation gets. Each refusal increments
  `http.trailer.field_limit_exceeded`.
- **`Trailer` header.** The advisory `Trailer` request header is left as
  sent, even when it names a field the filter drops. RFC 9110 §6.6.2 makes it
  a hint: "there is no guarantee that a sender of Trailer will always follow
  through by sending the named fields", and "if an intermediary discards the
  trailer section in transit, the Trailer field could provide a hint of what
  metadata was lost". The header block is also usually forwarded before the
  trailer section is read, so pruning it would mean rewriting every such list
  at header time.
- **Where the walk stops.** Each call site reads `kawa.blocks.len()` just
  before `kawa::h1::parse` and passes it as `first_new_block`. The walk goes
  back from the end of the block queue over the closing `Flags` block and the
  trailer fields, and stops at the first other block (the `end_body` marker)
  or at `first_new_block`. The header block ends with its own `end_header`
  marker before the chunks, so it is never reached.
- **Linear cost.** A parse only appends blocks and `prepare` only drains them
  from the front between parses, so the fields past `first_new_block` are
  exactly the ones that parse added, and every older field was examined, and
  counted, by the call after the parse that queued it. A client trickling one
  trailer line per segment while the backend is not writable therefore costs
  one block per line, not a re-walk of the whole section. A trailer section
  split across reads, its first part already forwarded, is filtered part by
  part.
- **Framing.** An elided field has an empty key, which kawa's H1 converter and
  the H2 converter skip; the last chunk (`0\r\n`) and the closing empty line
  are still written, so the chunk framing stays valid when every trailer field
  is dropped.
- **Cost.** A request that is not chunked, or has not reached its trailer
  section, returns on the kind, `body_size` and `parsing_phase` checks before
  any block is read, and nothing is allocated.
- **Responses are not filtered.** A response trailer travels towards the
  client, which takes no client attribution from it; `on_response_headers`
  keeps its own rules.

The H2 frontend applies `TRAILER_FORBIDDEN_FIELDS` too (sozu-proxy/sozu#1714):
`pkawa::handle_trailer` elides a request trailer field the list names while kawa
decodes the trailer HEADERS frame, before a backend is chosen, so the set of
trailer fields left for an H1 or an H2 backend is the same; this says nothing
about how each backend protocol frames them. The connection-specific names the
list shares with RFC 9113 §8.2.2 (`Connection`, `Keep-Alive`,
`Proxy-Connection`, `Transfer-Encoding`, `Upgrade`, and a `TE` other than
`trailers`) never reach that check: `kawa::h2::headers::decode_trailers` refuses them
first and the stream is reset, as for a header block. Response trailers keep
these fields on both frontends.

Covered by `a_chunked_request_trailer_section_loses_its_spoof_vector_fields`,
`a_chunked_request_trailer_section_loses_its_forbidden_fields`,
`a_chunked_request_trailer_section_holds_no_request_line`,
`trailer_forbidden_fields_are_matched_without_case_and_disjoint_from_spoof_vectors`,
`a_trailer_section_over_the_field_bound_is_an_error`,
`the_trailer_field_bound_spans_reads_and_resets_per_request`,
`a_trailer_section_parsed_after_the_last_chunk_was_forwarded_is_filtered`,
`a_trailer_section_split_across_reads_is_filtered_in_each_part`,
`a_trailer_walk_stops_at_the_blocks_queued_before_the_parse` and
`trailer_elision_leaves_headers_and_responses_alone` (unit, in `editor.rs`),
and by `test_h1_trailer_spoof_headers_dropped`,
`test_h1_trailer_spoof_headers_dropped_split`,
`test_h1_trailer_spoof_headers_dropped_split_inside_trailers`,
`test_h1_pipelined_trailer_spoof_headers_dropped`,
`test_h1_trailer_forbidden_fields_dropped`,
`test_h1_trailer_forbidden_fields_dropped_split`,
`test_h1_trailer_forbidden_fields_dropped_split_inside_trailers`,
`test_h1_pipelined_trailer_forbidden_fields_dropped`,
`test_h1_trailers_that_read_as_request_lines_dropped`,
`test_h1_trailer_field_limit_at_bound_forwarded`,
`test_h1_trailer_field_limit_exceeded_rejected` and
`test_h1_trailer_field_limit_exceeded_rejected_split`
(`crates/testing/e2e/src/tests/h1_security_tests.rs`), which read the bytes the backend
receives and the answer the client gets. The H2 side is covered by
`test_handle_trailer_elides_forbidden_request_fields`,
`test_handle_trailer_still_refuses_connection_specific_fields`,
`test_handle_trailer_elides_te_trailers`,
`test_handle_trailer_elided_fields_count_against_the_bound`,
`test_handle_trailer_elides_a_forbidden_name_from_the_dynamic_table`,
`a_request_trailer_that_makes_a_request_line_is_elided` and
`test_handle_trailer_keeps_forbidden_names_in_responses` (unit, in
`crates/proto/src/protocol/mux/pkawa.rs`), and by
`test_h2_trailer_forbidden_fields_dropped_h1_backend`,
`test_h2_trailer_forbidden_fields_dropped_h2_backend` and
`test_h2_request_trailers_hold_no_request_line_h1_backend`
(`crates/testing/e2e/src/tests/h2_security_header_injection.rs`). What reads as a
request line is in `a_value_may_read_as_the_end_of_a_request_line`
(`crates/kawa/src/protocol/h1/trailers.rs`), and
`crates/testing/sim/tests/kawa_h2_walk.rs` compares the trailers that go to a
backend with those that a model keeps. That a connection which carried trailers
is not pooled is in `trailers_are_held_until_they_are_written` (same file),
`a_backend_that_was_sent_trailers_is_not_pooled`
(`crates/proto/src/protocol/mux/h1.rs`), and the two `trailers` tests of
`crates/testing/e2e/src/tests/h1_backend_unsolicited_data_tests.rs`.

### 2.4 A 101 answers only a request that asked for it

A backend's `101 Switching Protocols` hands the rest of the client connection
to that backend: `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`)
answers a forwarded 101 with `MuxResult::Upgrade`, and
`HttpSession::upgrade_mux` (`crates/proto/src/http.rs`) or `HttpsSession::upgrade_mux`
(`crates/proto/src/https.rs`) turns the session into a `Pipe`, which forwards every
later client byte to that backend without parsing it. Before this check the
status code alone decided. A backend that answered 101 to a plain `GET`
therefore received every request the client sent afterwards, whatever its
host, path, cluster or cookies, past routing, header editing,
`strict_sni_binding` and the access log. A backend behind an H2 client had its
101 forwarded as an interim `:status 101`, which HTTP/2 does not have (RFC
9113 §8.6).

RFC 9110 §7.8 lets a server send 101 only to a request that asked to switch.
`requests_upgrade` (`crates/kawa/src/protocol/h1/connection.rs`) decides that
from the request as forwarded:
it is HTTP/1.1, it carries an `Upgrade` field offering a protocol other
than h2c (`offers_upgrade_protocol`, same file; §2.5), and a `Connection`
line lists the `upgrade` option, matched as a case-insensitive list token
across every line (`kawa::field::has_list_element`). An HTTP/1.0 request
never asks, since a server MUST ignore `Upgrade` in one (§7.8). An
`Upgrade` that `Connection` does not nominate asks for nothing (§7.6.1), and
neither does `Connection: upgrade` without an `Upgrade` field. An H2 request is
`Version::V20` and `kawa::h2::headers::decode_head` (`crates/kawa/src/protocol/h2/headers.rs`)
refuses both fields in it (RFC 9113 §8.2.2), so it never asks.
The answer is stored in `HttpContext::upgrade_requested` twice. `on_request_headers`
records it after the shutdown merge, which withdraws an upgrade. The router's
`apply_request_rewrites_and_headers` (`crates/proto/src/protocol/mux/router.rs`)
records it again after operator request-header edits, which can add or delete
either field. `HttpContext::reset` clears it, so one request's upgrade never
licenses the next request's 101. The same two points decide whether the backend
connection closes behind the request (§2.6).

Asking is not enough. RFC 9110 §7.8 also has the server send `Upgrade` in its
101, naming the protocol it switches to, and never switch to one the client
did not indicate. With the flag alone, a request that asked for a WebSocket
licensed any 101: a backend that answers a client-chosen status (an
httpbin-style `/status/101`) with a bare 101, or with `Upgrade: bar`, keeps
speaking HTTP/1.1, and the tunnel carried the client's next requests to it
unrouted, past `required_auth` and the deny frontends of the same backend.
Both recording points therefore go through `HttpContext::record_sent_request`
(`editor.rs`), whose `HttpContext::record_upgrade_request` stores the flag
and, only when it is set, the names the request's non-elided `Upgrade` lines
offer, in `HttpContext::upgrade_offer` (`record_upgrade_offer`,
`crates/kawa/src/protocol/h1/connection.rs`): the part of each element before any `/version`, trimmed
(`upgrade_protocol_name`, same file, which `is_h2c_protocol` also reads),
kept once whatever its case, in offer order, each followed by a comma. A name
that is not a token, or h2c, is left out, since no forwarded 101 can name it;
the `Upgrade` lines are still forwarded as the client wrote them. A request that
asks for nothing leaves the offer empty and allocates nothing for it. The
offer is read from the request as forwarded, after the h2c strip and the
shutdown merge, and again after operator edits, which can replace it;
`HttpContext::reset` clears it with the flag and keeps its capacity.
`switches_only_to_offered_protocols` (same file) then requires the 101's
`Upgrade` lines, across comma lists and several lines, to name at least one
protocol; every element to have the form `protocol-name ["/"
protocol-version]` with both parts tokens (`is_upgrade_protocol`,
same file); and its name to match a recorded one without ASCII case.
Versions are not compared, so `websocket/13` answers a `WebSocket` offer and
`SPDY/3.1` answers `SPDY/3.1`, while RFC 2817's `TLS/1.0, HTTP/1.1` to a
`TLS/1.0` offer names `HTTP`, which was not offered, and is refused.

The comparison is bounded. At most `MAX_UPGRADE_OFFER_NAMES` (same file,
eight) distinct names are recorded, so each element of a 101's `Upgrade` costs
at most eight comparisons, each of which `compare_no_case` ends at once on a
length mismatch: a request and a 101 each carrying a 16 KiB `Upgrade` of
one-byte names no longer cost some 8k × 8k comparisons. Recording dedups
against the same eight names. A protocol first offered after the eighth
distinct name is not recorded, and a 101 that switches to it is refused; real
offers name one or two.

`on_response_headers` refuses a 101 when the flag is clear, when the 101's
own `Upgrade` lists h2c (§2.5), or when it names no protocol, a protocol that
is not a token, or one the request did not offer, right after the
Content-Length clause of §2.1
and before the status is captured. It
increments `names::http::BACKEND_UNSOLICITED_UPGRADE`, logs a `warn!` and
errors the parse. The decision has to be made there. A parsed head is
serialised to the client, and the 101 arm of `ConnectionH1::handle_write` runs
only once the response is completely written, so by then the 101 is on the
wire and can no longer become a 502. The failed parse takes the path of §2.1:
`ConnectionH1::handle_read` ends the backend stream and, the response being
neither terminated nor kept alive, force-disconnects that backend connection,
whose protocol state is now unknown. `shared::end_stream_decision` then
answers 502 to the client, H1 or H2. No byte of the 101 has left by then,
even when its head arrives over several backend reads: the H1 frontend's
`ConnectionH1::poll_write_target` writes nothing of a response whose head has not
finished parsing, and `ConnectionH2::write_streams`
(`crates/proto/src/protocol/mux/h2.rs`) prepares nothing before the main phase. Before
that gate an H1 client could read the partial 101 head, cut or followed by
the 502. An interim response forwarded before the 101 was cleared together
with what it had consumed (`kawa::Kawa::clear`), so the 502 follows it as the
final response. The access log records that 502 under the routed cluster,
and `names::http::BACKEND_PARSE_ERRORS` counts it too. A backend that closes
inside the 101 head is never judged as a 101 and is not counted: the stream
ends on a dead backend, which is also a 502. The 101 arm of
`ConnectionH1::handle_write` keeps a `debug_assert!` on the flag and, should a
101 ever reach it unasked, counts it, marks the stream closing, and closes
the connection instead of tunnelling. That 101 has already been written, so
the client gets no 502 there. The H2-backend twin is the 101 refusal of
`pkawa::handle_header`.

What the check cannot see is a backend that answers a 101 naming the offered
protocol and then does not speak it: one that echoes `Upgrade: websocket`
whatever it serves, or keeps parsing HTTP after the handshake, still receives
the tunnelled bytes. The check narrows the class and does not close it: Sōzu
only trusts the backend's word there, so path-scoped access control in front
of a backend that can be made to answer 101 must also live in the backend; a
per-frontend opt-in to upgrades would be the guard.

Covered by `a_101_to_a_request_that_did_not_ask_for_an_upgrade_is_refused`,
`a_101_to_a_request_that_asked_for_an_upgrade_is_forwarded`,
`a_101_to_a_request_forwarded_while_shutting_down_is_refused`,
`an_h2_request_never_asks_for_an_upgrade`,
`a_101_switching_to_no_offered_protocol_is_refused`,
`a_101_switching_to_an_offered_protocol_is_forwarded`,
`only_an_upgrade_request_records_the_protocols_it_offers`,
`test_reset_clears_request_response_state` (unit, in `editor.rs`),
`operator_request_edits_decide_whether_an_upgrade_was_requested`,
`an_operator_edit_that_replaces_the_offer_decides_which_101_is_forwarded`
(unit, in `crates/proto/src/protocol/mux/router.rs`), by
`crates/testing/e2e/src/tests/h1_upgrade_offered_protocol_tests.rs`, which pipelines a
request for a `required_auth` path and one for an `Unauthorized` redirect
path behind a 101 that names no protocol or one not offered, over HTTP and
HTTPS, and checks that neither reaches the backend, with a WebSocket that
still tunnels as the positive control, and by the probes of
`crates/testing/e2e/src/tests/h1_unsolicited_upgrade_tests.rs`, which send a second request
for another cluster behind a refused 101 and check that it never reaches
the backend that answered, that the refusal is counted once and that the
backend connection is closed, over HTTP, HTTPS and an H2 client, with
`test_requested_upgrade_still_tunnels` and
`test_requested_upgrade_over_tls_still_tunnels` as the positive control. The
same file splits the 101 head across two backend writes, gated on
`back_bytes_in` (`test_a_101_head_split_across_two_backend_writes_never_reaches_the_client`,
`test_a_101_head_cut_by_a_backend_close_never_reaches_the_client`,
`test_a_101_head_split_behind_an_interim_response_never_reaches_the_client`),
and scopes the flag to its request on one client connection
(`test_a_101_to_a_plain_request_after_an_upgrade_request_answered_200_is_refused`,
`test_a_websocket_upgrade_pipelined_behind_a_plain_request_still_tunnels`).

### 2.5 The h2c upgrade is never forwarded

A request carrying `Upgrade: h2c`, `Connection: Upgrade, HTTP2-Settings` and
an `HTTP2-Settings` field asks its server to switch the connection to
cleartext HTTP/2 (RFC 7540 §3.2). RFC 9113 §3.1 deprecates the token, and
Sōzu never answers it itself (`HttpListener`, `crates/proto/src/http.rs`). It used to
forward it, though, and the request did ask for an upgrade, so §2.4 let an
h2c-capable backend's 101 through: `HttpSession::upgrade_mux`
(`crates/proto/src/http.rs`) or `HttpsSession::upgrade_mux` (`crates/proto/src/https.rs`) then
turned the client connection into a `Pipe`, and the client spoke HTTP/2
straight to that backend. Every stream it opened reached the backend at
whatever authority and path it named, past the per-frontend routing,
`required_auth` and path rules, header edits and access log: h2c smuggling.

`strip_h2c_upgrade` (`crates/kawa/src/protocol/h1/connection.rs`) closes it in
`on_request_headers`, just before the shutdown merge of §2.4, whatever the version and whether or not
`Connection` nominates the fields:

- every `HTTP2-Settings` field is elided;
- when an `Upgrade` line lists h2c (`is_h2c_protocol`, same file: the
  protocol name before any `/version`, matched without case and with
  optional whitespace trimmed), every `Upgrade` line is elided and the
  protocols that are not h2c are pushed back in order on one line, or on
  none when nothing is left;
- `Connection` loses its `http2-settings` option and, when h2c was offered
  and no protocol is left, its `upgrade` option. Its lines are merged into
  one pushed line, or none when nothing is left. A nominated
  `HTTP2-Settings` is already gone by then with its option
  (`strip_connection_nominated_fields`, `editor.rs`, above); the strip
  still removes one `Connection` does not nominate. Its own removal of the
  `http2-settings` option therefore never fires from `on_request_headers`,
  and is kept as defence in depth, so the h2c strip holds on its own
  whatever runs before it
  (`a_connection_http2_settings_option_is_dropped_by_the_h2c_strip_alone`,
  unit, in `editor.rs`).

Both rebuilds go through `rebuild_list_field` (same file), the
elide-and-push of the shutdown merge (`merge_connection_options_into_close`
uses it too). A request that offers no h2c and carries no `HTTP2-Settings` is
left byte for byte and allocates nothing more. The backend therefore sees a
plain HTTP/1.1 request and answers in HTTP/1.1, which RFC 9110 §7.8 always
allows and which is the fallback the h2c upgrade was designed around: `curl
--http2 http://…` gets the ordinary response. A WebSocket offered beside h2c
keeps its upgrade.

The strip alone is not the guard. `requests_upgrade` reads an `Upgrade`
offering h2c alone as no request (`offers_upgrade_protocol`, the predicate
the strip also uses), so the router's re-read after operator request-header
edits (§2.4) still answers `false` when an edit puts `Upgrade: h2c` and
`Connection: upgrade` back, and a backend 101 is refused as unsolicited, with
a 502 and `names::http::BACKEND_UNSOLICITED_UPGRADE`. This is a denylist of
h2c, not an allowlist of WebSocket.

Nor is the request side alone. `is_h2c_protocol` matches whole list
elements, so a client's lenient spelling of h2c (`"h2c"`, `h2c;q=1`, a
space-separated `websocket h2c`) survives the strip and asks for an upgrade,
and so does an operator edit offering h2c beside another protocol
(`websocket, h2c`). `on_response_headers` therefore also refuses a 101 whose
own `Upgrade` lists h2c, when the request asked: such a 101 can only answer
an h2c offer, which Sōzu never forwards, so it is unsolicited by
construction. It takes the same path as §2.4 — the counter, a `warn!` and a
parse error, both saying the 101 names h2c, then the 502 and the closed
backend connection. Only a 101 is scanned, and only when the request asked.
The match is the same whole-element `is_h2c_protocol`. Every other 101 to a
lenient offer is refused by the offered-protocol clause of §2.4: one with no
`Upgrade` or naming a protocol the offer does not list, and one that echoes
the lenient spelling itself (`"h2c"` to `"h2c"`, `h2c;q=1` to `h2c;q=1`),
whose element is not a token, a form Sōzu neither records from the offer nor
accepts in a 101. The offer is still forwarded as the client wrote it.

Covered by `an_h2c_upgrade_is_stripped_from_the_forwarded_request`,
`a_websocket_upgrade_is_forwarded_untouched`,
`a_shutting_down_h2c_request_announces_only_the_close`,
`an_upgrade_offering_only_h2c_asks_for_nothing`,
`a_101_naming_h2c_is_refused_even_to_an_upgrade_request`,
`a_101_not_naming_h2c_still_answers_an_upgrade_request` (unit, in `editor.rs`),
`an_operator_edit_that_adds_an_h2c_upgrade_does_not_ask_for_one` (unit, in
`crates/proto/src/protocol/mux/router.rs`), and by
`crates/testing/e2e/src/tests/h1_h2c_upgrade_tests.rs`, which runs the two-cluster probe of
§2.4: an h2c upgrade answered 200 (`test_an_h2c_upgrade_is_answered_in_http11`),
the same answered 101 over HTTP and HTTPS, with casing, whitespace, an
un-nominated `Upgrade`, `HTTP2-Settings` alone and a pipelined request, a
WebSocket offered beside h2c that still tunnels
(`test_a_websocket_offered_beside_h2c_still_tunnels`), and an operator edit
that adds the h2c upgrade back
(`test_an_operator_edit_that_adds_an_h2c_upgrade_cannot_open_a_tunnel`), and
a 101 naming h2c to a lenient spelling
(`test_a_101_naming_h2c_to_a_lenient_h2c_spelling_is_refused`) or to an
operator edit offering h2c beside WebSocket
(`test_an_operator_edit_offering_h2c_beside_websocket_cannot_open_an_h2c_tunnel`).

### 2.6 An upgrade with a body is the last request of its backend connection

A server reads the whole request before it speaks the new protocol (RFC 9110
§7.8), and may ignore the `Upgrade` and answer in HTTP/1.1. Some servers end an
upgrade request at its head and, when they stay in HTTP/1.1, read its body as the
next request of the connection, as aiohttp did before 3.14.2 (CVE-2026-69243).
Sōzu had forwarded that body as content. The hidden request was therefore routed
by no frontend, met no `required_auth` and carried the forwarding headers of the
client's choice, and its response could pass for that of the next request
(CWE-444).

`HttpContext::record_upgrade_request` (`editor.rs`) therefore announces the close
in a request that has both fields of an upgrade, an `Upgrade` that is not empty
and a `Connection` that lists `upgrade` (`has_upgrade_fields`,
`crates/kawa/src/protocol/h1/connection.rs`), and a body:
`merge_connection_options_into_close` (same file) merges its `Connection` lines
into one that ends in `close`. A server reads no request behind one that says so
(RFC 9112 §9.6), and may still agree to the upgrade, since what follows its 101
is not a request. `HttpContext::upgrade_closes_backend` has
`ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`) close the
backend connection instead of pooling it, even when the response keeps it. The
client connection closes only when the response says so, like any other
(`crates/proto/src/protocol/mux/LIFECYCLE.md` §8.4), but most servers answer
`close` to a request that announces it. Both facts are read again after the
edits of the operator. One that removes the `Upgrade` alone leaves the close, and
the backend connection still closes; one that removes the `Connection` takes both
away.

The condition is wider than that of §2.4 on purpose: an HTTP/1.0 request, or an
`Upgrade` that names no protocol, asks for nothing, but such a server may not
look at the version or at the protocol. aiohttp 3.14.1 ended the first at its
head too. It still needs an `Upgrade`, because a proxy in front of Sōzu may write
`Connection: upgrade` in every request, and a body, so a WebSocket handshake is
forwarded as before. So is an upload that offers h2c alone, as `curl --http2`
sends it: it has lost both fields by then (§2.5).

`Proxy-Connection` is removed from every request, as RFC 9110 §7.6.1 has an
intermediary do. Some servers read it as `Connection`, so an `upgrade` in it
would have gone unseen.

Covered by `an_upgrade_request_with_a_body_announces_the_close` (unit, in
`editor.rs`), `operator_request_edits_decide_whether_an_upgrade_closes_the_backend`
(unit, in `crates/proto/src/protocol/mux/router.rs`),
`a_backend_told_that_the_connection_closes_is_not_pooled` (unit, in
`crates/proto/src/protocol/mux/h1.rs`),
`both_fields_of_an_upgrade_are_found_even_when_it_asks_for_nothing` and
`a_close_is_announced_in_a_closed_head` (unit, in
`crates/kawa/src/protocol/h1/connection.rs`), and end to end by
`test_a_refused_upgrade_with_a_body_closes_the_backend_connection`
(`crates/testing/e2e/src/tests/h1_upgrade_request_body_tests.rs`), beside the
tests of an upgrade that a backend accepts before it took the whole body.

---

## 3. Default Answers

Synthesised 3xx/4xx/5xx responses are not handcrafted byte buffers — they are
template-rendered Kawa streams. The relevant pieces:

- `DefaultAnswer` enum (`crates/proto/src/protocol/kawa_h1/mod.rs`) lists every
  variant Sōzu can emit (301/302/303/307/308 redirects, 400, 401, 403, 404, 408, 413, 421,
  429, 500, 502, 503, 504, 507) and carries the per-call diagnostic strings.
- `Template`, `Replacement` and `TemplateVariable` (`answers.rs`) drive the
  substitution engine:
  variables can be plain (text) or typed (URL/path/integer) — typed
  substitutions go through the corresponding sanitizer to avoid log /
  header injection.
- `HttpAnswers` (`answers.rs`) holds the registry; its `cluster_answers` /
  `listener_answers` split (`HttpAnswers::cluster_answers`,
  `HttpAnswers::listener_answers`) lets a cluster override a
  listener-level template. `HttpAnswers::get` (`answers.rs`) is the
  selection chokepoint: its lookup key is derived from the `DefaultAnswer`
  variant, so only the built-in code names ("301" … "507") and the bundled
  fallback are ever selectable — an operator's custom answer under an
  unrecognised name is compiled but never chosen.
- `mux::answers::set_default_answer` (`crates/proto/src/protocol/mux/answers.rs`)
  is the one chokepoint that queues a rendered answer onto a `Stream` and arms
  the readiness flags so the writable pass flushes it. It replaces a response
  only while none of it has left: `end_stream_decision`
  (`crates/proto/src/protocol/mux/shared.rs`) no longer picks it for a failed response
  whose kawa is `consumed`, which would put the answer behind bytes the client
  already has. It clears `keep_alive_frontend` when the template asks for the
  close, and when the rendered answer states no `Content-Length`
  (`states_its_length`, `crates/proto/src/protocol/mux/answers.rs`): the close is then
  the only end an HTTP/1.1 client can see (RFC 9112 §6.3 rule 8). The answer to a
  HEAD request ends with its head (rule 1), so it needs no length. Pinned by
  `an_answer_without_a_length_closes_the_connection` (same file) and
  `test_answer_without_a_length_ends_with_the_connection`
  (`crates/testing/e2e/src/tests/frontend_answer_tests.rs`).
  `default_answer_for_code` (`mux/answers.rs`) fills what a page
  says of its cause before the response it replaces is cleared.
  `ParseDetail::of` (`diagnostics.rs`) reads the phase and the error from the
  kawa that failed: the request for a 400, the response for a 502. For a 400 it
  also takes the request line and the line that was refused, whose value it
  hides when it holds credentials. It takes neither another line nor the body: a
  proxy may have added the first, and what follows a head can be the request of
  another client. The octets of a response are never written. The timeout behind
  a 408 or a 504 comes from `Mux::timeout_inner` (`mux/mod.rs`), through
  `set_default_answer_after`.

Status mapping `DefaultAnswer → u16` lives in `impl From<&DefaultAnswer> for u16`
(`mod.rs`), and the status
bucket / per-code metrics are emitted once, from
`mux::stream::generate_access_log` (`crates/proto/src/protocol/mux/stream.rs`).

---

## 4. Invariants

These rules are load-bearing — break them and you risk a truncated response,
a wedged session, or a security regression.

1. **Never panic on network-facing input.** Parser failures, oversized bodies,
   bad TLS handshake state, lost backends — all funnel into `DefaultAnswer` +
   metric + log. `unwrap`/`expect`/`panic!` are reserved for hard internal
   invariants. Per repo `CLAUDE.md`, the H1 parser, editor and default-answer
   paths are explicitly listed under "no panic on network-facing input". A
   status line is wire data, not an invariant: kawa parses `HTTP/1.1 000 …`
   into status `0` with no range check, so no bucketer may assert a
   `100..=999` range — locked by
   `mux::stream::tests::a_backend_status_line_below_100_is_bucketed_not_asserted`
   and `answers::tests::an_unrecognised_custom_answer_may_carry_an_out_of_range_status`.

2. **Write-only shutdown on TLS frontends.** Closing the frontend socket with
   `Shutdown::Both` discards any unread receive data and elicits a TCP RST,
   truncating the already-queued response. The canonical write-up is the
   comment above the `mux::shutdown_write` call in `HttpsSession::close`
   (`crates/proto/src/https.rs`). Backends speak plaintext H1 today, so
   `Shutdown::Both` is permitted on the backend socket; that carve-out must be
   revisited when backend TLS lands.

3. **`tolerant-http1-parser` is opt-in.** The strict parser is the default;
   the tolerant variant is enabled only via the `tolerant-http1-parser`
   feature on `sozu-lib` and `sozu-bin` (the `tolerant-http1-parser` entry of
   the `[features]` table in `crates/proto/Cargo.toml` and `crates/bin/Cargo.toml`). Tolerant
   mode relaxes the hostname charset rules (the two `cfg`-gated
   `is_hostname_char` in `parser.rs`). It also has kawa accept the bytes `0xA0`
   to `0xFF` in methods, request targets, field values, cookies and reason
   phrases (`crates/kawa/src/protocol/h1/parser/primitives.rs`). A field name
   stays ASCII in both modes: a backend may end the head at any other name, and
   read a second request in the body of the first (CWE-444). The mode must not be
   enabled in security-sensitive deployments without measuring the risk against
   the upstream backends' strictness.

4. **`HttpContext` outlives a single request when keep-alive is in play.**
   `HttpContext::reset` (`editor.rs`) clears the per-request fields but
   preserves the per-connection ULID (`session_id`, `editor.rs`), the
   SNI-derived TLS state, the connection's rendered forwarding values
   (`forwarding_hop`, `editor.rs`) and the listener's `forwarded_headers`
   mode, and the rendered `sozu_id_header` label
   (`editor.rs`). The request id (`HttpContext::id`, `editor.rs`) IS
   rotated per request: `reset` takes the next request's id as its argument,
   and the keep-alive branch of `ConnectionH1::handle_write`
   (`crates/proto/src/protocol/mux/h1.rs`) mints it with `Context::next_request_id`
   (`crates/proto/src/protocol/mux/mod.rs`), the per-session source that also numbers
   H2 streams — no syscall, no allocation. `Sozu-Id` (request and response),
   a generated `X-Request-Id`, `%REQUEST_ID` and the access log's
   `request_id` therefore agree within a request and differ between two
   requests of one connection. A client-supplied `X-Request-Id` is still
   forwarded verbatim. Pinned by `header_editing_output_is_byte_exact_across_keep_alive_requests`
   (`editor.rs`) and `test_keep_alive_rotates_request_id`
   (`crates/testing/e2e/src/tests/tests.rs`). The sticky-session answer
   (`HttpContext::sticky_session`) is request-scoped too: the router writes
   it only for a frontend that sticks and `on_response_headers` answers any
   value left there with a `Set-Cookie`, so `reset` clears it and a request
   to a frontend that does not stick never carries the previous request's
   cookie ([#1822](https://github.com/sozu-proxy/sozu/issues/1822)). Pinned by
   `reset_clears_the_sticky_session_answer_of_the_previous_request`
   (`editor.rs`) and `test_keep_alive_does_not_carry_a_sticky_cookie_over`
   (`crates/testing/e2e/src/tests/tests.rs`). So are the matched frontend's access-log tags
   (`HttpContext::tags`) and its redirect stash
   (`HttpContext::redirect_status`, `HttpContext::frontend_redirect_template`):
   the router writes them only once a frontend matched, so `reset` clears them
   and a request refused before routing (an unknown host, an SNI/authority
   mismatch) logs through the listener's tag fallback rather than with the
   previous request's tags. Pinned by
   `a_keep_alive_request_refused_before_routing_does_not_log_the_previous_requests_tags`
   (`crates/proto/src/protocol/mux/h1.rs`) and `test_reset_clears_request_response_state`
   (`editor.rs`). So are the cluster and the backend (`HttpContext::cluster_id`,
   `HttpContext::backend_id`, `HttpContext::backend_address`), which the router
   writes as well: the 404 of an unknown host was logged and counted as an
   answer of the backend that served the request before it. Pinned by
   `reset_forgets_where_the_previous_request_went` (`editor.rs`) and
   `test_access_log_of_a_404_names_no_backend`
   (`crates/testing/e2e/src/tests/access_log_tests.rs`). So are
   `HttpContext::upgrade_requested` and
   `HttpContext::upgrade_offer` (§2.4): a stale value would let the next
   request's backend switch the connection with a 101 that request never
   asked for, or to a protocol only the previous request offered. `reset`
   clears the offer without freeing it, so a connection allocates for it
   once. It clears `HttpContext::upgrade_closes_backend` (§2.6) too, or the
   backend connection of the next request would close behind it.

5. **`impl kawa::AsBuffer for Checkout` is unique to this module.** It lives at
   `mod.rs`; the orphan rule permits no second impl **for `Checkout`**, so
   `mux` depends on this one through its own `GenericHttpStream` alias. Do not
   move it without moving every `kawa::Kawa<Checkout>` user with it. The
   sibling `impl AsBuffer for SharedBuffer` (`answers.rs`) is a different
   type and unaffected.

---

## 5. Cross-References

- `crates/proto/src/protocol/mux/LIFECYCLE.md` — the H1 and H2 session lifecycle. Every
  question this document used to answer about accept, parse, route, connect,
  forward and close now belongs there.
- `crates/proto/src/protocol/proxy_protocol/LIFECYCLE.md` — PROXY-v2 ingress that
  precedes the mux on PROXY-aware listeners.
- `crates/bin/src/command/LIFECYCLE.md` — supervisor view; explains how listener
  reloads (which can swap `HttpAnswers` templates) propagate into running
  sessions.
- `doc/lifetime_of_a_session.md` — operator-facing prose introduction; this
  document is the maintainer-facing deep dive it links into.
- `doc/configure.md` — listener / cluster / answer configuration reference.
- `crates/testing/e2e/COVERAGE.md > Out of e2e reach by construction` — the reachability
  measurement that retired the `Http` session, kept as the worked example.
