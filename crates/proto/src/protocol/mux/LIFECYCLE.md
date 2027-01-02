# H2 Mux — Session Workflow and Stream Lifecycle

Reference document for maintainers of the HTTP/1.1 + HTTP/2 multiplexing layer
under `crates/proto/src/protocol/mux/`.

Every claim is anchored to code. Where the prose names an item — a function, a
method, a struct, an enum — the anchor is that item plus its file, with no line
number, because a line number does not survive an edit above it. A `file.rs:LINE`
or `file.rs:LINE-LINE` anchor is kept only where the claim is about a specific
statement or branch inside an item; those were refreshed against `main` at
`0cb1e2a7` on 2026-09-20. A second site in the same file may continue from the
first as a bare `` `:LINE` `` on the SAME line, which this document does once;
see doc/README.md#continuing-a-citation-without-repeating-the-path.

Scope: the server-side frontend path is the primary subject, because that is
where the dangerous invariants live. The client-side (backend) path is covered
only where it diverges.

---

## 1. Architecture Overview

The mux layer is a single [`Mux`] session that wraps one frontend connection and
zero-or-more backend connections. It dispatches to either an H1 or an H2
implementation depending on what the frontend negotiated.

### 1.1 Module layout

| Module                        | Path                                 | Responsibility                                    |
| ----------------------------- | ------------------------------------ | ------------------------------------------------- |
| `mod.rs`                      | `crates/proto/src/protocol/mux/mod.rs`        | `Mux`, `Context`, `SessionState` impl, event loop |
| `connection.rs`               | `crates/proto/src/protocol/mux/connection.rs` | `Connection` enum dispatching H1/H2               |
| `h1.rs`                       | `crates/proto/src/protocol/mux/h1.rs`         | HTTP/1.1 connection state machine                 |
| `h2.rs`                       | `crates/proto/src/protocol/mux/h2.rs`         | HTTP/2 connection state machine (the big one)     |
| `stream.rs`                   | `crates/proto/src/protocol/mux/stream.rs`     | `Stream` and `StreamState`                        |
| `router.rs`                   | `crates/proto/src/protocol/mux/router.rs`     | Backend selection, the connections of a session   |
| `idle_pool.rs`                | `crates/proto/src/protocol/mux/idle_pool.rs`  | Which backend connection at rest serves or closes: no socket, no clock |
| `idle_backends.rs`            | `crates/proto/src/protocol/mux/idle_backends.rs` | The connections at rest of a worker: sockets, slab entries, counts (§3.4) |
| `kawa::h2::{parser, serializer}` | `crates/kawa/src/protocol/h2/`            | RFC 9113 frame codec                              |
| `parser.rs`                   | `crates/proto/src/protocol/mux/parser.rs`     | The parser above, with the `MUX-PARSER` log lines |
| `kawa::h2::converter`         | `crates/kawa/src/protocol/h2/converter.rs` | kawa blocks → HEADERS, CONTINUATION and DATA frames |
| `converter.rs`                | `crates/proto/src/protocol/mux/`        | The metrics and `MUX-CONV` log lines of that conversion |
| `headers.rs`                  | `crates/kawa/src/protocol/h2/`        | HPACK → kawa blocks (`decode_head`)               |
| `pkawa.rs`                    | `crates/proto/src/protocol/mux/`        | limits, trailer elisions, metrics and logs around it |
| `h2_scheduler.rs`             | `crates/proto/src/protocol/mux/h2_scheduler.rs` | RFC 9218 priorities + the write-pass order/yield decision |
| `h2_close.rs`                 | `crates/proto/src/protocol/mux/h2_close.rs` | Close and write-pass finalization decisions under TLS backpressure |
| `h2_control_tx.rs`            | `crates/proto/src/protocol/mux/h2_control_tx.rs` | Proxy-emitted `RST_STREAM` queue and its pending bound |
| `h2_drain.rs`                 | `crates/proto/src/protocol/mux/h2_drain.rs` | RFC 9113 §6.8 double-GOAWAY drain state and its transitions |
| `h2_flood_detector.rs`        | `crates/proto/src/protocol/mux/h2_flood_detector.rs` | CVE-2023-44487 / CVE-2024-27316 / CVE-2025-8671 mitigations, frame rate limits |
| `h2_flow_control.rs`          | `crates/proto/src/protocol/mux/h2_flow_control.rs` | Connection-level send window, queued `WINDOW_UPDATE`s; the advertised receive window is not enforced |
| `kawa::h2::header_block`      | `crates/kawa/src/protocol/h2/header_block.rs` | Owned accumulator for an in-progress HEADERS + CONTINUATION block |
| `h2_output.rs`                | `crates/proto/src/protocol/mux/h2_output.rs` | The connection's ordered output queue: control frames, the adopted rest of a cut stream frame, and the frames that a SETTINGS acknowledgement must not overtake (invariant 28) |
| `h2_stream_table.rs`          | `crates/proto/src/protocol/mux/h2_stream_table.rs` | Wire `StreamId` → `GlobalStreamId` map, RST dedupe, liveness and stall caches |
| `kawa::h2::transmit`          | `crates/kawa/src/protocol/h2/transmit.rs` | Vectored `gather`/`confirm` of one stream's pending output, behind the output queue (`gather_after`), and `frame_tail` |
| `h2_write_pass.rs`            | `crates/proto/src/protocol/mux/h2_write_pass.rs` | Owned state and phase of one `write_streams` pass |
| `kawa::h2::hpack`             | `crates/kawa/src/protocol/h2/hpack/mod.rs` | Sans-io RFC 7541 codec: decoder, encoder, dynamic table, `const` Huffman machine |
| `hpack_state.rs`              | `crates/proto/src/protocol/mux/hpack_state.rs` | RFC 7541 codec pair and its reusable scratch buffers |
| `buffer_source.rs`            | `crates/proto/src/protocol/mux/buffer_source.rs` | Where the core takes every buffer; a refusal is not an error |
| `answers.rs`                  | `crates/proto/src/protocol/mux/answers.rs` | Materialises a configured default answer into a stream's kawa |
| `auth.rs`                     | `crates/proto/src/protocol/mux/auth.rs` | HTTP Basic extraction, SHA-256 canonicalisation, constant-time compare |
| `shared.rs`                   | `crates/proto/src/protocol/mux/shared.rs` | Routines H1 and H2 share, including TLS `close_notify` ordering |
| `debug.rs`                    | `crates/proto/src/protocol/mux/debug.rs` | Bounded per-session event ring; a no-op without `debug_assertions` |

### 1.2 The split between `ConnectionH2` and `Context`

Two orthogonal structs hold H2 session state:

- [`ConnectionH2`] — `crates/proto/src/protocol/mux/h2.rs` —
  **per-connection** wire-level state: HPACK coders, frame-parser state
  (`H2State`), flow control window, flood counters, priority map, and a
  `BTreeMap<StreamId, GlobalStreamId>` wire map — private to
  [`H2StreamTable`](h2_stream_table.rs), reached via `self.stream_table` (§4.1).
- [`Context<L>`] — `crates/proto/src/protocol/mux/mod.rs` — **per-session** stream
  buffers and routing data: `context.streams: Vec<Stream>`, `pending_links`,
  `backend_streams`, pool handle, listener, debug history.

A `Stream` lives in `context.streams`; it is referenced from a connection by
index (`GlobalStreamId = usize`). `ConnectionH2.streams` maps the on-the-wire
`StreamId` (u32, odd for client-initiated, even for server-initiated) to that
index.

```
        ConnectionH2 (frontend)      Context                 ConnectionH2 (backend)
        ─────────────────────        ─────────────────        ──────────────────────
        streams: BTreeMap            streams: Vec<Stream>    streams: BTreeMap
          0x1 ─┐                       [0] ─┐ active          0x1 ──┐
          0x3 ─┼── gid=0 ──▶ ──────▶   [1] ─┘ active  ◀───── 0x5   │
               │                       [2] Recycle              │
          ...  │                       [3] ...  ◀──── gid=3 ────┘
               │
               └── state machine, flow window, HPACK, ...
```

The `Context` also carries two connection-scoped TLS fields populated once at
handshake and propagated to every per-stream `HttpContext` via
`Context::create_stream`:

- `tls_server_name: Option<String>` — the SNI the client sent (lowercased,
  trailing dot stripped). `None` on plaintext listeners or when the client
  omitted SNI.
- `tls_cert_names: Option<Arc<Vec<String>>>` — snapshot of the SAN dNSName
  entries of the certificate Sōzu actually served on this TLS session
  (RFC 6125 §6.4.4: when the SAN extension contains at least one dNSName
  entry, those entries are authoritative and the Common Name is ignored;
  CN is honoured only as a fallback when SAN is absent or has no dNSName
  entry). Captured in
  `crates/proto/src/https.rs::HttpsStateMachine::upgrade_handshake` from the resolver.
  `Arc`-shared so fan-out across N H2 streams allocates once; frozen for the
  connection lifetime even if the operator swaps the cert mid-flight (mirrors
  browser cache semantics). `None` for plaintext or no-SNI handshakes, and
  also when rustls fell back to the default cert (no SAN matched the SNI) —
  routing then uses the legacy `authority_matches_sni` exact-match
  predicate, preserving the pre-fix safety guarantee without blocking
  intentionally-misconfigured listeners.

The routing layer (`crates/proto/src/protocol/mux/router.rs::route_from_request`)
matches each request's `:authority` (H2) or `Host` (H1) against
`tls_cert_names` with RFC 6125 §6.4.3 wildcard handling — accepting H2
connection coalescing per RFC 7540 §9.1.1 / RFC 9113 §9.1.1, the way Firefox
and Chrome do. Misses are answered with **421 Misdirected Request** (RFC 9110
§15.5.20), which both browsers retry on a fresh connection with the correct
SNI. Coalesced acceptances (matched SAN != initial SNI) bump
`h2.coalescing.accepted` and emit a `debug!` log for ops observability.

**A frontend that several clusters share.** The lookup gives the
`WeightedClusters` of the frontend (`crates/proto/src/router/weighted.rs`) and
chooses none: `Router::route_from_request` draws one, with the generator of the
worker (`RoutingView`), before it reads the policies of the cluster. From there
the request is one of the cluster drawn, for its limits, its answers, its
metrics, its access log and the connection that it takes (§3.4): open ones to
a backend of another cluster are not looked at. A retry on another backend, the
replay of a request and one that waited for a buffer do not route again: they
stay in the cluster drawn.

### 1.3 Key type declarations

| Type                                 | Declaration                     | Purpose                                                              |
| ------------------------------------ | ------------------------------- | -------------------------------------------------------------------- | ------------ |
| `Mux<Front, L, Back>`                | `mod.rs`                        | Top-level session state                                              |
| `Context<L>`                         | `mod.rs`                        | Per-session context                                                  |
| `Connection<Front>`                  | `connection.rs`                 | `H1                                                                  | H2` dispatch |
| `ConnectionH2`                       | `h2.rs`                         | H2 connection state (no socket)                                      |
| `H2Shell<Front>`                     | `h2.rs`                         | `ConnectionH2` + the socket it speaks through                        |
| `ConnectionH1`                       | `h1.rs`                         | H1 connection state (no socket)                                      |
| `H1Shell<Front>`                     | `h1.rs`                         | `ConnectionH1` + the socket it speaks through                        |
| `Stream`                             | `stream.rs`                     | Per-request buffers + HTTP context                                   |
| `StreamState`                        | `stream.rs`                     | `Idle`/`Link`/`Linked`/`Unlinked`/`Recycle`                          |
| `H2State`                            | `h2.rs`                         | H2 connection-level state machine                                    |
| `H2StreamId`                         | `h2.rs`                         | `Zero` or `Other { id, gid }` — used by `expect_read`/`expect_write` |
| `StreamId` (alias for `u32`)         | `mod.rs`                        | On-the-wire H2 stream identifier                                     |
| `GlobalStreamId` (alias for `usize`) | `mod.rs`                        | Index into `context.streams`                                         |
| `H2FlowControl`                      | `h2_flow_control.rs`            | Connection-level send window + receive-side byte accounting          |
| `H2DrainState`                       | `h2_drain.rs`                   | Graceful-shutdown bookkeeping                                        |
| `H2ByteAccounting`                   | `h2.rs`                         | Overhead byte attribution                                            |
| `H2ConnectionConfig`                 | `h2.rs`                         | Per-listener tuning                                                  |
| `H2FloodConfig`                      | `h2_flood_detector.rs`          | CVE-mitigation thresholds                                            |
| `H2FloodViolation`                   | `h2_flood_detector.rs`          | A tripped threshold's (reason, count, threshold)                     |
| `H2FloodDetector`                    | `h2_flood_detector.rs`          | CVE-mitigation rate/lifetime counters                                |

`H2FlowControl`'s row says "receive-side byte accounting" and not "receive
window" on purpose. Sōzu advertises a connection-level receive window — RFC
9113 §6.9.2's fixed 65535 octets plus every stream-0 `WINDOW_UPDATE` it sends,
which is how `H2ConnectionConfig::initial_connection_window` reaches the peer —
and then enforces nothing against it. `H2FlowControl::window` is the SEND
window, peer-granted credit for our own writes, and
`H2FlowControl::account_received_bytes` is a counter whose only job is deciding
when to hand credit back: no state is decremented by an inbound DATA frame, so
none can go negative and no connection-level `FLOW_CONTROL_ERROR` is raised.
Measured: 106496 octets of DATA accepted against an advertised 98303, with no
GOAWAY (sozu-proxy/sozu#1488). The real boundary is memory, bounded by the
buffer pool: a `BufferSource` refusal degrades one stream with
`RST_STREAM(REFUSED_STREAM)` and never the connection — `buffer_source.rs`'s
module doc is that contract, and §8.2's `refuse_stream_and_discard` is where
the H2 core spends it. Unsoftened: a peer that trusts the advertisement has no
way to discover the real limit, and RFC 9113 §6.9.1 makes enforcement a MUST,
so a conformance suite will flag this as a §6.9.1 violation. The decision was
to document the gap rather than close it, so do not describe this window as
enforced. The full statement lives in `h2_flow_control.rs`'s module doc and in
doc/h2_mux_internals.md's "The advertised connection-level receive window is
not enforced".

---

## 2. Session Lifecycle (Server Position)

### 2.1 From accept to preface

1. The server-level session accepts a TCP connection and upgrades to the mux
   protocol: `HttpsSession` after the TLS handshake negotiated ALPN `h2`
   (`HttpsSession::upgrade_handshake`, `crates/proto/src/https.rs`), `HttpSession` on
   an `h2c_prior_knowledge` listener once `H2cPrefaceSniff`
   (`crates/proto/src/protocol/h2c.rs`) has peeked the 24-byte preface
   (`HttpSession::upgrade_sniff`, `crates/proto/src/http.rs`). The sniff consumes
   nothing, so in both cases the preface is still unread and the steps below
   are identical; the h2c mux frontend is armed READABLE and WRITABLE at the
   upgrade because the peeked bytes raise no new edge.
2. `MuxSetup::http2` (`mod.rs`) builds the `Mux`, and `Connection::new_h2_server`
   (`connection.rs`) its `ConnectionH2`, pre-seeded with:
   - `expect_read = Some((H2StreamId::Zero, CLIENT_PREFACE_SIZE))` — 24-byte
     preface + 9-byte SETTINGS header (see `h2.rs::CLIENT_PREFACE_SIZE`).
   - `readiness.interest = READABLE | HUP | ERROR`.
3. The event loop fires `ready()` which dispatches to `Connection::readable`
   (`connection.rs`) → `ConnectionH2::readable` (`h2.rs`).
4. A read that comes back SHORT of that request re-arms `expect_read` with the
   remainder and runs an early guard, so a client that is plainly not speaking
   H2 is dropped (`ConnectionH2::force_disconnect`, logged as `EARLY INVALID
   PREFACE`) without waiting for the whole window. The guard compares only the
   octets the magic string can cover — `serializer::H2_PRI` is 24 octets while
   the request is `CLIENT_PREFACE_SIZE`, so between the two lies a window the
   guard must accept rather than refuse. Nothing about a TCP segment or a TLS
   record makes a read land on the 24-octet boundary, and a byte-perfect
   preface split anywhere inside the request is a conforming client:
   `a_byte_perfect_client_preface_survives_every_read_fragmentation` sweeps
   every fixed chunk size in `1..=40` (not every partition of the window),
   `an_invalid_client_preface_is_still_refused_before_the_window_is_filled`
   holds the other side.

### 2.2 Connection state machine (`H2State`)

Declared in `h2.rs` (`pub enum H2State`):

```
                 ClientPreface                 ← server read: 24B magic + 9B SETTINGS header
                       │
                       ▼
                ClientSettings                 ← consume SETTINGS payload, reply with our SETTINGS
                       │
                       ▼
                ServerSettings                 ← flush our SETTINGS, (optionally) enlarge window
                       │
                       ▼
                    Header      ◀──────────┐  ← read 9-byte frame header
                       │                    │
            ┌──────────┼──────────┐         │
            ▼          ▼          ▼         │
     Frame(...)   Continuation    Discard   │  ← payload consumption / RST discard
            │     Header/Frame       │      │
            └──────────┴─────────────┴──────┘
                       │
                       ▼
                    GoAway        ← sent GOAWAY; draining
                       │
                       ▼
                    Error         ← terminal (force_disconnect queued)
```

- On a backend (`Position::Client`) the same names run the other way: the
  `ClientPreface` writable arm queues the preface and SETTINGS, which must be
  the first bytes on the wire (RFC 9113 §3.4, debug-asserted: nothing is queued
  before them), `ClientSettings` flushes them and turns READABLE on, and
  `ServerSettings` waits for the server's SETTINGS. A write readiness in
  `ServerSettings` is withdrawn, not an error: `ConnectionH2::start_stream`
  arms one for every stream the router links, and `Router::plan_connect` links onto
  a `Connected` connection whatever its handshake state; the SETTINGS ACK the
  read then queues re-arms it (sozu-proxy/sozu#1631,
  `a_backend_stream_ended_during_the_handshake_keeps_the_connection`,
  `a_request_linked_during_the_handshake_goes_out_after_the_settings`).
- `ClientPreface` → `ClientSettings` in the `(H2State::ClientPreface,
  Position::Server)` arm of `ConnectionH2::handle_read` (`h2.rs`), once the
  client preface parses.
- `ClientSettings` → `ServerSettings` in the `H2State::ClientSettings` arm of
  `ConnectionH2::handle_read` (`h2.rs`), right after the SETTINGS frame is
  serialized. By symbol, not line: `self.state = H2State::ServerSettings;` is
  one of two identical lines in the file (the other is in `writable`), and the
  line number this bullet would otherwise carry is one the bullet above it
  used at an earlier revision — a collision the drift rule cannot tell from
  staleness, because it keys on the citation and not on where it sits. Do not
  convert it back.
- A frontend reads nothing in `ServerSettings`. The client may send its requests
  right behind its SETTINGS, and this state has no frame to expect yet, so the
  arm that enters it withdraws READABLE. The `ServerSettings` arm of
  `ConnectionH2::dispatch_writable_state`, which runs once the settings of Sōzu
  are out, turns it on again. Left on, a read pass spent the READABLE edge of
  those requests for nothing when the client had no room yet for the settings,
  and the session slept until its timeout. Pinned by
  `the_bytes_behind_the_settings_are_read_once_those_of_sozu_are_out` (`mod.rs`).
- `Discard` (stream refused, a frame dropped for a stream reset by a stream
  error or earlier by us — RFC 9113 §5.1 —, or an orphaned DATA remainder
  skipped — see §5.4) is set in `refuse_stream_and_discard`,
  `discard_field_block` or `skip_orphaned_data_payload` (`h2.rs`) and exited by the `H2State::Discard` arm of `ConnectionH2::handle_read`
  (`crates/proto/src/protocol/mux/h2.rs`). By symbol, not line, for the same reason as
  the bullet above: `self.expect_header();` is one of four identical lines in
  the file, and the line number this bullet would otherwise carry is one the
  `ClientPreface` bullet above used at an earlier revision — a collision the
  drift rule cannot tell from staleness, because it keys on the citation text
  rather than on where it sits (sozu-proxy/sozu#1447). Do not convert it back.
- `Continuation*` states handle multi-frame HEADERS per RFC 9113 §4.3 — enter in
  `ConnectionH2::handle_headers_frame` (`h2.rs`).
- **Discard does not hold the other streams.** A frame that is dropped takes as
  long to come as its peer wants, so a write pass sends the streams in `Discard`
  as it does between two frames (`ConnectionH2::dispatch_writable_state`): what
  is read goes through `zero`, what is written through `output` (invariant 28). They
  used to wait for the end of that frame. A client that stopped in the middle of a
  refused HEADERS got none of the answers to its other requests, and its session
  closed at its timeout as that of a client that does not read; the requests of an
  H2 backend that sent a frame for a cancelled one waited in the same way. Pinned
  by `an_answer_does_not_wait_for_the_end_of_a_dropped_frame`,
  `a_client_silent_inside_a_dropped_frame_is_told_goodbye` and
  `a_request_does_not_wait_for_a_frame_that_its_backend_sends_for_nobody`
  (`mod.rs`), and by
  `test_a_client_that_stops_inside_a_refused_request_has_its_other_answers`.
- **Discard does not spin on WRITABLE.** The RST_STREAM of a refusal
  (`enqueue_rst`) and the connection WINDOW_UPDATE of
  `skip_orphaned_data_payload` arm WRITABLE, and the payload to discard may
  not be readable yet: it follows in a later TCP segment or TLS record. A
  WRITABLE interest left armed then has `Mux::ready_inner` call the same
  `writable()` pass on every inner iteration until `MAX_LOOP_ITERATIONS`:
  `http.infinite_loop.error`, then a closed session with every stream of the
  connection unless other output is queued. `ConnectionH2::finalize_write`
  withdraws it once nothing is left to write, as between two frames, except while
  rustls still holds records, which only a write pass flushes. Pinned by
  `a_discarded_field_block_still_in_flight_does_not_spin_the_loop_to_its_limit`,
  `a_discard_with_nothing_to_flush_withdraws_the_write_interest` and
  `a_discard_with_tls_records_pending_keeps_the_write_interest`.
- **The final GOAWAY of a drain waits for the end of a discard**, because the
  connection reads nothing more behind it (`ConnectionH2::finalize_write`, and
  `Mux::shutting_down_inner`, which holds the session). The discard ends with the
  last octet of the frame, or with the stream of the peer, behind which the rest
  never comes (`ConnectionH2::is_discarding`). The pass that sent the last stream
  withdrew WRITABLE, so either end raises it when the interest is down
  (`ConnectionH2::write_behind_discard`), on a frontend and on a backend connection
  alike. The write pass it earns settles through `FinalizeAction::Quiesce` when
  nothing is queued. A discard that ends in `ConnectionH2::goaway` arms WRITABLE
  itself. Over TLS the end of the peer comes in the read of its last octets, and no
  other read tells of it (`ConnectionH2::end_input`). Pinned by
  `a_drain_waits_for_the_rest_of_a_frame_that_is_dropped`,
  `the_last_goaway_of_a_drain_comes_behind_a_dropped_frame`,
  `a_drain_does_not_wait_for_a_dropped_frame_that_its_client_cut`,
  `a_drain_ends_with_the_last_octets_of_a_tls_client`,
  `the_end_of_a_discard_raises_the_write_interest_its_pass_withdrew`,
  `a_client_that_ends_inside_a_dropped_frame_has_its_other_answers`,
  `a_dropped_frame_ends_with_the_last_octets_of_a_tls_client` and
  `a_frame_that_is_dropped_behind_the_end_of_its_client_is_over`.
- **Discard does not skip HPACK.** HPACK field-compression state is scoped to
  the *connection* (RFC 9113 §4.3), not the stream, so the bytes `Discard`
  drops on a refused stream are still a field block the peer's encoder has
  already applied to its own dynamic table. Before `H2State::Discard`'s
  `handle_read()` arm clears `zero.storage`, it decodes that field block into
  `ConnectionH2::decoder` (result discarded, callback is a no-op) via the
  free function `decode_discarded_field_block`, using the
  `ConnectionH2::discarded_field_block` value `discard_field_block`
  stashed for it (see `DiscardedFieldBlock`, `h2.rs`). A brand-new stream's
  whole HEADERS payload still carries its own PADDED/PRIORITY prefix
  (RFC 9113 §6.2), which is stripped by re-running `parser::headers_frame`
  before decoding; a CONTINUATION frame of a block already being discarded
  gets its prior frames' bytes from `ConnectionH2::pending_discarded_block`
  (`h2.rs`) — the fragment the `H2State::Discard` arm kept when it read
  the previous frame without END_HEADERS, owned bytes rather than a window
  into `zero.storage`, which is cleared after every frame. At a refusal,
  `enqueue_rst` still arms WRITABLE and the same event-loop pass's
  `writable()` preamble (`flush_pending_control_frames`) serialises the
  RST_STREAM before the next `readable()` pass reads the refused frame's own
  payload, into the separate output queue, which shares nothing with `zero`
  (#1604) — see invariants 24 and 28. When END_HEADERS was not set on the
  discarded frame, its fragment waits in `pending_discarded_block` and the
  block is decoded whole once the CONTINUATION frames that complete it have
  been discarded, since a fragment can end mid-integer or mid-Huffman-string;
  any other frame in between is a connection error (`handle_header_state`).
  A genuine decode failure of a complete block is reported as
  `GOAWAY(COMPRESSION_ERROR)` per RFC 9113 §4.3.
- **A non-refused `Continuation*` block must not be flushed out from under
  itself.** An accepted, in-progress header block accumulates in
  `ConnectionH2::header_reassembly` (`kawa::h2::header_block`), a `Vec<u8>`
  no write-side code has a field to reach — see invariant 24 for the full
  design and why this makes the accumulated history unclobberable BY
  CONSTRUCTION rather than merely guarded. The narrower window that
  remained — `zero.storage` holding a single CONTINUATION frame's own
  not-yet-fully-read payload (a partial `socket_read()`) while
  `flush_pending_control_frames`'s WINDOW_UPDATE and RST_STREAM stages
  reused it as write scratch, which `Mux::ready`'s readable-then-writable
  sweep made an ordinary case, not an attack — is closed by construction
  too since #1604: control frames are serialised into the separate output
  queue (invariant 28), `zero` is input only, and those stages no longer
  consult `ConnectionH2::header_block_reassembly_in_progress` nor defer.
- **`graceful_goaway` sends its advisory GOAWAY even mid-block.** Before
  #1604 its first GOAWAY cleared and reused `zero.storage` to serialize
  `GOAWAY(NO_ERROR, last_stream_id=MAX)` — the third instance of this bug
  class (#1401) — so `H2DrainState::begin_graceful_drain` (`h2_drain.rs`)
  deferred it while a block was in progress, through a `DeferInitial`
  decision and an `initial_goaway_pending` flag that
  `flush_pending_control_frames` drained once the block completed. Since
  #1604 the GOAWAY is queued in the separate output queue and can clobber
  nothing, and #1637 removed the deferral: it protected no buffer, and a
  drain landing while the only stream was mid-block let
  `Mux::shutting_down_inner` (`mod.rs`) close the session with nothing
  queued — the peer saw no GOAWAY at all, against RFC 9113 §6.8. RFC 9113
  §4.3/§6.10 constrain the block's sender, not a GOAWAY travelling the other
  way. `begin_graceful_drain` now takes only `now`, marks the connection
  draining, arms the forced-close budget (§9.3 below) and answers
  `SendInitial`; `ConnectionH2::graceful_goaway` queues the frame through
  `ConnectionH2::send_initial_goaway`, and `H2Shell::flush_output_buffer` —
  the direct, `writable()`-bypassing flush `Mux::shutting_down` calls right
  after `graceful_goaway` — sends it in the same pass.
- **A drain waits for a block in progress (#1647).** Sending the advisory
  GOAWAY mid-block was not enough: the block's stream is still
  `StreamState::Idle`, and `Mux::shutting_down_inner` then waited only for
  `Linked` and non-quiesced `Unlinked` streams, so it closed the session as
  soon as the advisory GOAWAY was flushed — the request was lost and no final
  GOAWAY followed. `ConnectionH2::peer_header_block_in_progress` now holds the
  session in either reassembly state, and while the rest of a HEADERS frame is
  still to come, within the forced-close budget (invariant 31).

### 2.3 Entry points

| Method                                   | Definition   | Called from                           |
| ---------------------------------------- | ------------ | ------------------------------------- |
| `ConnectionH2::readable`                 | `h2.rs`      | `Mux::ready` when `READABLE` asserted |
| `ConnectionH2::writable`                 | `h2.rs`      | `Mux::ready` when `WRITABLE` asserted |
| `ConnectionH2::close`                    | `h2.rs`      | `Mux::close` and dead-backend cleanup |
| `ConnectionH2::graceful_goaway`          | `h2.rs`      | `Mux::shutting_down` (`mod.rs`)       |
| `ConnectionH2::goaway_before_idle_close` | `h2.rs`      | `Mux::timeout` (`mod.rs`)             |
| `ConnectionH2::judge_streams`            | `h2.rs`      | top of every `readable()` call        |
| `ConnectionH2::cancel_timed_out_streams` | `h2.rs`      | `Mux::timeout` (`mod.rs`)             |

### 2.4 Termination triggers

The session returns to the higher-level server loop via `SessionResult` returned
from `Mux::ready`. Termination may be triggered by:

- Frontend HUP — detected by the `readiness().event.is_hup()` branch of
  `Mux::ready` (`crates/proto/src/protocol/mux/mod.rs`), subject to
  `delay_close_for_frontend_flush` (`mod.rs`) to avoid truncating TLS. The
  HUP also stands for a client's half-close (`EPOLLRDHUP`, which
  `Ready::from(&Event)` in `crates/command/src/ready.rs` maps to HUP), and for a
  TLS `close_notify` that comes without one. The client may keep its TCP
  connection open until it has the `close_notify` of Sōzu (RFC 8446 §6.1), and no
  event tells that end, so the read that finds it records HUP
  (`record_close_notify`, `shared.rs`). Without it, both waited for a timeout.
  Pinned by `a_client_that_says_goodbye_over_tls_is_let_go_at_once` (`mod.rs`) and
  `test_a_client_that_says_goodbye_over_tls_is_let_go_at_once`
  (`crates/testing/e2e/src/tests/session_end_tests.rs`). While
  `Mux::frontend_exchange_in_flight` (`mod.rs`) holds — input is still
  unread (`Connection::has_unread_input`), a stream whose request was
  received whole owes a part of its response, or a page that Sōzu wrote itself
  has not all left — the session serves the exchange and closes once
  the response is complete
  ([#1779](https://github.com/sozu-proxy/sozu/issues/1779)). A
  `Content-Length: 0` makes an HTTP/2 request whole before its END_STREAM, and its
  stream stays open behind the response for as long as the client does not end it.
  That holds nothing once the response has left (`is_answered`, `h2.rs`), because
  the EOF says that no END_STREAM follows. Pinned by
  `a_client_that_half_closes_behind_its_whole_answer_closes_the_session_at_once`
  (`mod.rs`). An HTTP/1.1 stream still holds there: when the last TLS records of a
  101 have no room in the socket, its tunnel is to come. Pinned by
  `crates/testing/sim/tests/websocket_pipe_walk.rs`. A request left
  incomplete at the client's EOF holds nothing, but the page that answers it
  already, a 400, a 408 or a 413, goes out whole. Pinned by
  `a_page_leaves_whole_whatever_its_client_does_meanwhile` (`mod.rs`), which also
  has the client go on with bytes that no request can hold
  (`ConnectionH1::handle_read`). Nor does a response whose next
  octets wait for a flow-control window (`ConnectionH2::waits_for_window`,
  `h2.rs`): no WINDOW_UPDATE follows the EOF, so those octets can never leave,
  and the close does not wait for them either
  (`ConnectionH2::holds_stream_output`, `h2.rs`). Nor do a head or trailers that
  the backend has sent in part, which are only encoded whole (`waits_for_fields`,
  `h2.rs`): behind an incomplete request they used to keep the session until the
  backend timeout. Pinned by
  `a_client_that_leaves_its_request_unfinished_does_not_wait_for_its_backend`
  (`mod.rs`). Once the EOF is read
  (`ConnectionH2::input_ended`), later edges come from the output, and the
  READABLE that comes with them is no input any more: taken for some, it kept
  the session, and the last octets of an answer, until a timeout. Pinned by
  `an_edge_behind_the_end_of_a_client_brings_no_input` (`mod.rs`). A timeout
  can end the last exchange of such a client, and no event follows to close the
  session on: `Mux::needs_ready_pass` asks for the pass that does. Pinned by
  `a_timeout_that_answers_a_half_closed_client_asks_for_the_pass_that_closes`
  (`mod.rs`) and `test_a_504_ends_the_connection_of_a_half_closed_client`
  (`crates/testing/e2e/src/tests/session_end_tests.rs`). A full hang-up
  (`Mux::client_is_gone`) is never in flight, nor does the close then wait for
  a flush: ERROR, or WRITE_CLOSED (mio's
  `is_write_closed`, `EPOLLHUP` or `EPOLLERR`, which a half-close never
  raises), except on a lingering frontend whose write side sozu shut itself.
  ERROR alone is not enough: a reset whose error sozu's own `read` or `write`
  consumed first is reported as `EPOLLHUP` without `EPOLLERR`. A write to the
  client that fails closes the session too, on H1 (`ConnectionH1::client_write_failed`)
  and on H2 (`H2Shell::writable`), and the connection then reports nothing
  left to flush, so the session closes at once
  ([#1792](https://github.com/sozu-proxy/sozu/issues/1792)). So does a read from
  the client that fails (`SocketResult::Error` in `ConnectionH1::handle_read` and
  `ConnectionH2::handle_read`): its socket broke, or its TLS did, on a record that
  does not open or on a fatal alert, and nothing more can pass in either direction
  (RFC 8446 §6.2). That read records ERROR, and the alert that rustls owes leaves
  with the last flush of the close (`drain_tls_close_notify`, `shared.rs`). Without
  it, the session slept until its timeout, and over HTTP/1.1 the alert never left.
  Pinned by `a_session_whose_tls_connection_broke_ends_at_once` (`mod.rs`) and
  `test_a_broken_tls_connection_ends_its_session`
  (`crates/testing/e2e/src/tests/session_end_tests.rs`). Output already
  pending is flushed as a delayed close would, without `close_notify`. A lingering
  frontend counts as unread input from `H1Shell::start_linger`, which
  raises READABLE, until its drain reads the EOF. The request reader keeps
  reading an answered stream: `ConnectionH1::handle_read` never links a request
  whose stream is already `Unlinked`, such as one `Mux::timeout_inner`
  answered 408 while its head was incomplete.
- `MuxResult::CloseSession` from any readable/writable path (the frontend
  readable and writable arms of `Mux::ready_inner`, etc.).
- A loop-iteration budget overrun (`MAX_LOOP_ITERATIONS = 10_000`, `mod.rs`,
  checked in the inner loop of `Mux::ready_inner`) in a call that moved
  no stream byte (a call that did yields instead, §7.4 step 6) with nothing
  queued for
  the client, or reached again with no byte written to the client since the
  last time. Otherwise, with output still queued in the connection or in an
  open stream's response buffer, `Mux::wait_for_client_at_loop_limit` keeps
  the session and waits for its next writable event
  ([#1819](https://github.com/sozu-proxy/sozu/issues/1819)).
- Timeout (`Mux::timeout`, `mod.rs`). What is still owed to the client then goes
  first. An idle HTTP/2 client gets its final GOAWAY, over TLS with the
  `close_notify` behind it, and the session lingers (§8.1). An HTTP/1.1 one gets a
  408. An HTTP/2 one that never sent its SETTINGS is closed at once, and `Mux::close`
  sends its `close_notify`. When a session over TLS has none of these, that alert is
  left, though no pass of Sōzu is known to leave a session in such a state. No
  event of a socket asks for that write, so the deadline leaves a mark
  (`MuxTimeouts::is_over`), on which `Mux::needs_ready_pass` asks for a pass, and
  that pass closes the session once nothing is left. Pinned by
  `a_session_over_tls_with_nothing_to_say_leaves_when_its_time_is_over` (`mod.rs`).
- Graceful shutdown initiated by the server (`Mux::shutting_down`,
  `mod.rs`).

### 2.5 Listener configuration: what a request runs on, and for how long

Hot reconfiguration is the reason this proxy exists, so an operator may patch a
listener — `HttpListener::update_config` / `HttpsListener::update_config`
(`crates/proto/src/http.rs`, `crates/proto/src/https.rs`) — at any instant, including while a
connection is mid-request. The mux answers that with a snapshot rather than a
live handle:

> **A request captures the listener configuration it needs when it arrives and
> runs to completion on that capture. A reload landing afterwards does not
> reach it. The next request picks the reload up. The staleness window is
> therefore exactly one request** — stated here rather than left to emerge from
> wherever the next `listener.borrow()` happens to sit (sozu-proxy/sozu#1340,
> Question 7).

Neither extreme in that question is what the mux does. Freezing the listener
into the session at construction would be the simplest core and would break hot
reconfiguration: a long-lived H2 connection would serve every one of its streams
under the configuration that happened to be in force when it was accepted.
Borrowing the listener live on the write, reset and access-log paths — what the
code did before — has the opposite failure: a request already in flight can be
answered under a sticky cookie name, an `X-Real-IP` policy or an error page an
operator installed after it started.

**The single capture point** is `Context::create_stream` (`mod.rs`).
`ConnectionH2::create_stream` (`h2.rs`) calls it, and is itself called from
`ConnectionH2::handle_header_state` (`h2.rs`) as a HEADERS frame opening a new
stream is accepted — so an H2 stream captures at HEADERS. Everything the
capture holds is owned by the request:


| Captured value                    | Lives on                    | Read by |
| --------------------------------- | --------------------------- | ------- |
| `get_sticky_name`                 | `HttpContext::sticky_name`  | the request cookie walk in `HttpContext::on_request_headers` and the `Set-Cookie` edit in `HttpContext::on_response_headers` (`editor.rs`) |

| `get_sozu_id_header`              | `HttpContext::sozu_id_header` | `HttpContext::on_response_headers` (`editor.rs`) |
| `get_strict_sni_binding`          | `HttpContext::strict_sni_binding` | `Router::route_from_request` (`router.rs`) |
| `get_elide_x_real_ip`             | `HttpContext::elide_x_real_ip` | `HttpContext::on_request_headers` (`editor.rs`), `pkawa::handle_trailer` |
| `get_send_x_real_ip`              | `HttpContext::send_x_real_ip` | idem |
| `get_forwarded_headers`           | `HttpContext::forwarded_headers` | `HttpContext::on_request_headers` (`editor.rs`), `apply_request_rewrites_and_headers` (`router.rs`) |
| `get_answers`                     | `Stream::answers` (`stream.rs`) | every `set_default_answer` / `forcefully_terminate_answer` site |

`Stream::answers` is a handle, not a copy — `Template` owns a `kawa::Kawa` and
cannot be cloned — so the snapshot only holds if a reload **publishes** a new
registry instead of rewriting the captured one. It does: `update_config` builds
a fresh `HttpAnswers` and installs it under a new `Rc`, copying the per-cluster
overrides across (`HttpAnswers::cluster_answers` holds `Rc<Template>` for
exactly that copy). Migrating those overrides by `std::mem::take` instead would
empty the registry the in-flight requests are still holding and strip their
custom pages mid-response.

That publication boundary is the listener reload and nothing else.
`HttpProxy::add_cluster` / `HttpProxy::remove_cluster` (`crates/proto/src/http.rs`) and
their HTTPS counterparts still reach `HttpAnswers::replace_cluster_answers` /
`HttpAnswers::remove_cluster_answers` through a `borrow_mut` on whatever
registry the listener currently holds, so a cluster-level answer added or
removed without a listener reload is visible to requests already in flight.
Closing that too means publishing on those paths as well; it is not what
Question 7 asked and is left as it was.

`replace_cluster_answers` is the `AddCluster` upsert: it makes the cluster's new
map the whole set, so a status the upsert no longer names (or an empty map)
stops being overridden, and it compiles every template before it touches the
registry. `HttpProxy::add_listener` / `HttpsProxy::add_listener` replay the same
call for every cluster the proxy already holds onto the new listener's own,
empty registry; the stored cluster carries the legacy `answer_503` folded into
its `answers` map for that purpose. A cluster accepted while the proxy had no
listener was compiled nowhere: if its templates do not compile, the replay logs
it and the new listener serves its own pages for that cluster instead of being
refused.


**Captured once per connection, not per request**, because no patch can change
them: `Context::protocol` (the listener's HTTP/HTTPS kind, which decides the H2
`:scheme` in `ConnectionH2::begin_scheduler_pass`) and
`Context::h2_stream_shrink_ratio`, which governs the connection's own slot
array. The TLS fields (`Context::tls_server_name`, `Context::tls_cert_names`,
`Context::tls_version`, `Context::tls_cipher`, `Context::tls_alpn`) are
handshake facts and are frozen for the same reason — see §1.2.

**Two listener reads remain live on the datapath, deliberately:**

- `L7ListenerHandler::frontend_from_request`, called from
  `Router::route_from_request` (`router.rs`). Routing is Question 6 of the same
  issue and is still open; a request must in any case be routed against the
  frontends that exist when it is routed, not against a table captured earlier.
- `ListenerHandler::get_tags`, called from `Stream::generate_access_log`
  (`stream.rs`). This is the *fallback* tag source, reached only for a request
  that never completed routing — malformed, unknown host, SNI/authority
  mismatch — because a routed request carries the tags of the frontend rule that
  matched it in `HttpContext::tags`. `HttpContext::reset` (`editor.rs`) clears
  `tags` between the requests of an H1 connection, so a keep-alive request
  refused before routing falls back to this lookup instead of logging the
  previous request's tags. It clears the cluster and the backend too, for the
  log and the metrics of such a request. Resolving it needs the request authority,
  which does not exist yet at the capture point, and snapshotting the listener's
  whole authority-keyed map per request would cost more than the observability
  it buys.

**H1 is a connection, not a stream.** `http.rs` and `https.rs` call
`Context::create_stream` once per H1 connection, and `HttpContext::reset`
(`editor.rs`) deliberately carries the listener-scoped knobs — along with the
session id — across every keep-alive and pipelined request in that slot. The
request id is not carried: `reset` takes a fresh one from
`Context::next_request_id`, so each request of the connection has its own. An H1 connection's staleness window is therefore the connection, not
one request. Narrowing it means giving the H1 keep-alive reset in
`ConnectionH1::end_stream` (`h1.rs`) a re-capture of its own, which is a
separate change.

Pinned by `a_listener_reload_between_two_streams_moves_only_the_second`
(`mod.rs`) for the mux half and
`a_listener_answers_reload_publishes_a_new_registry` (`crates/proto/src/http.rs`) for the
publication half.

---

## 3. Stream Lifecycle

### 3.1 HTTP/2 logical states vs Sōzu `StreamState`

RFC 9113 §5.1 defines six stream states. Sōzu collapses this onto the
five-variant `StreamState` declared in `stream.rs`:

```
RFC 9113:        idle → open → half-closed(remote) → closed
                               half-closed(local)
                               reserved(local/remote)

StreamState:     Idle  → Link → Linked(Token) → Unlinked → Recycle
```

- `Idle` — slot created but no request attached yet. `stream.rs`.
- `Link` — request fully parsed; waiting for a backend connection. Transitions:
  `ConnectionH1::handle_read`, `ConnectionH1::handle_write`, and the `Reconnect` and
  `ReplayOnFreshBackend` arms of `ConnectionH1::end_stream` (`h1.rs`);
  `ConnectionH2::handle_headers_frame`, `ConnectionH2::handle_goaway_frame`,
  and the same two arms of `ConnectionH2::end_stream` (`h2.rs`). Eight sites;
  the reviewer check is `grep -n 'state = StreamState::Link;'` over both
  files. Symbols rather than line numbers here on purpose: this list was a
  hand-maintained index of six numbers that was mechanically renumbered
  while the two arms of `end_stream` added by sozu-proxy/sozu#1442 were
  never added to it.
- `Linked(Token)` — bound to a backend (`token` identifies which one); H2
  request/response bytes flow both ways. Set by `Context::link_stream`
  (`mod.rs`), cleared by `Context::unlink_stream` (`mod.rs`).
- `Unlinked` — backend finished or was reset; response may still need to drain
  to the client. Transitions: `set_default_answer_with_retry_after` and
  `forcefully_terminate_answer` (`answers.rs`), the `StreamState::Unlinked`
  assignments of `ConnectionH1::end_stream` (`h1.rs`), and in
  `h2.rs` the `StreamState::Unlinked` assignments of
  `ConnectionH2::tear_down_reset_stream` (which `ConnectionH2::reset_stream`
  runs) and `ConnectionH2::end_stream` (the client-side retirement plus the
  `ForwardTerminated` and `CloseDelimited` arms of the server side). By symbol,
  not line: those four assignments move together whenever either function is
  edited, and a `/`-separated number group rots one element at a time — the
  reader then follows the surviving numbers into unrelated code. Do not convert
  it back. A reset leaves a slot `Unlinked` only on a backend connection
  (`Position::Client`), where the slot is the frontend stream's: on a frontend
  connection `ConnectionH2::tear_down_reset_stream` goes on to `Recycle`.
- `Recycle` — slot fully finalized; reusable by `Context::create_stream`.
  Transitions: `Mux::close` (`mod.rs`);
  `ConnectionH2::prune_inactive_streams_while_closing`,
  `ConnectionH2::cancel_timed_out_streams`,
  `ConnectionH2::handle_rst_stream_frame` and
  `ConnectionH2::tear_down_reset_stream` (`h2.rs`). Five sites; the reviewer
  check is `grep -rn 'state = StreamState::Recycle;' crates/proto/src/protocol/mux/`,
  whose other hits are tests. The write path's
  `ConnectionH2::try_recycle_server_stream` and
  `ConnectionH2::complete_server_stream` reach it through `std::mem::replace`,
  which that grep does not match.
  Symbols rather than line numbers, for the reason given under `Link` above.
  Every `h2.rs` site recycles a frontend slot before, or as, its wire id
  leaves the stream table, because nothing reaches the slot through the table
  afterwards: §4.3 invariant 4, §9 invariant 33.

`StreamState::is_open()` returns true for everything except `Idle` and `Recycle`
(`stream.rs`).

### 3.2 Who transitions what

- **Stream creation.** `Context::create_stream` (`mod.rs`) either reuses a
  `Recycle` slot or pushes a new `Stream`. For H2, the per-stream wire-id
  mapping and the liveness timer are both armed together by
  `ConnectionH2::create_stream` (`h2.rs`) via `H2StreamTable::register`
  (`h2_stream_table.rs`) — cited by symbol on both ends because the call site's
  own line, `self.stream_table`, is one of thirteen identical lines in `h2.rs`.
- **H1 keep-alive reuse.** An H1 frontend keeps its one slot for the next
  request: the keep-alive branch of `ConnectionH1::handle_write` (`h1.rs`) resets
  it in place instead of going through `Context::create_stream`. It resets
  `HttpContext` (`HttpContext::reset`, with a fresh request id), clears
  `front`, `back` and the response storage, `front_bound_to_backend`,
  `attempts`, `Stream::front_received_end_of_stream`,
  `Stream::back_received_end_of_stream`, `Stream::front_data_received` and
  `Stream::back_data_received`, forgets the replay capture, and returns the
  slot to `Idle`. Unlike `Context::create_stream`, it keeps the slot's
  `answers` (the connection's listener templates), leaves
  `Stream::front_window` alone (an H1 frontend leg has no window), and does
  not touch `request_counted`, which `Stream::generate_access_log` already
  cleared, nor mark a request start, which `ConnectionH1::poll_read_target` marks when
  the next request arrives. `ConnectionH2::start_stream` sizes
  `Stream::back_window` from the backend's SETTINGS_INITIAL_WINDOW_SIZE each
  time the slot opens on an H2 backend, and asserts that the backend leg's
  end-of-stream flag and DATA counter are clear. An H2 backend connection
  reads `Stream::back_received_end_of_stream` to refuse a frame on a closed
  stream (RFC 9113 §5.1): before sozu-proxy/sozu#1781 the stale flag of the
  first response made it refuse the second response's HEADERS with
  GOAWAY(STREAM_CLOSED), and the client got a 502. Pinned by
  `test_h1_to_h2_keep_alive_requests` and
  `test_h1_to_h2_keep_alive_requests_small_backend_window`
  (`crates/testing/e2e/src/tests/tests.rs`).
- **Backend attach.** Two call sites, on the two paths a stream can reach a
  backend, both reached from `Mux::ready_inner`'s `pending_links` drain:
  `Router::attach` calls `Context::link_stream` for a connection that is open,
  and `Router::commit_dialed` calls it once the embedder has dialled.
  Either way it sets `Linked(token)` and pushes to `context.backend_streams`.
  Which connection is open for a request is the decision of
  `Mux::connect_to_backend` (`mod.rs`): the one that is tied to its client, if
  there is one (`Position::keep_for_client`); otherwise the backend is selected
  first, then an open connection of the session to it, then one at rest in the
  pool of the worker (`IdleBackends::check_out`, `idle_backends.rs`), then a new
  one. A request that was lost on a connection that had served already goes on a
  new one (`Stream::wants_new_connection`, `stream.rs`).
  That index is an `InlineTokenMap<LinkedStreams>`: the lowest backend token's
  entry is held inline, and an entry holds its first stream inline too,
  spilling into a `Vec` only when a second stream links to the same
  connection, so a one-backend H1 session links without allocating (#1613).
  An unlink leaves the emptied entry in place rather than removing the key,
  so the next attach on the same connection — every request on a keep-alive
  socket or an H2 multiplex slot — reuses it instead of allocating
  (#1583). The key leaves with the connection, in the dead-backend sweep of
  `Mux::ready_inner`, and `Mux::close` clears the index.

  The split is Question 6 of
  [#1340](https://github.com/sozu-proxy/sozu/issues/1340): the core decides and
  the embedder performs. `Router::plan_connect` routes, gates and looks for the
  connection that is tied to this client, then answers a `ConnectPlan` —
  `Attached` when it completed the attach there, `Dial` when it needs a backend
  selected. It performs no dial, no
  `setsockopt`, no slab insertion and no epoll registration; `Mux::dial_backend`
  and the `Mux::attach_dialed` it calls do all of those, in the order `Router::connect` used, and hands the result
  to `Router::commit_dialed`. `a_dial_plan_performs_no_effect_of_its_own`
  (`router.rs`) pins the purity half: a `Dial` that had already dialled would
  still be a `Dial`, so the test asserts on the state the router and the stream
  are left in rather than on the returned value.

  An H2 connection is reused only while it has room for one more stream, in
  both states the scan accepts: a `Connected` connection whose stream count has
  reached `peer_settings.settings_max_concurrent_streams` is skipped, and so is
  a `BackendStatus::Connecting` one, the fallback taken when no `Connected`
  connection has room. A connecting connection's limit is the default
  (`H2Settings::default()`), because the backend's SETTINGS have not arrived,
  and streams attached to it count against it from the moment
  `ConnectionH2::start_stream` registers them. Without the check on the
  `Connecting` arm, the stream past that limit was attached anyway, refused by
  `ConnectionH2::start_stream`, and answered 503 with `MaxSessionsMemory`;
  with it the router answers `ConnectPlan::Dial` and the stream waits on a
  second connection. Pinned by
  `a_full_pooled_h2_connection_is_not_reused_connected_or_connecting`
  (`router.rs`).

  The backend's SETTINGS can say later that it takes fewer streams than that.
  `ConnectionH2::relink_excess_streams` (`h2.rs`) then gives the requests past
  the limit back to the router, the last ones first, for another connection.
  Sent, they would come back refused (RFC 9113 §5.1.2) and be answered 502. A
  request that has a frame on this connection, sent or ready to leave, stays.
  Such a relink takes nothing from `max_connection_attempts`, since the backend
  serves that many streams on each connection, unless it takes none at all.
  Pinned by `the_requests_past_the_stream_limit_of_a_backend_go_elsewhere`
  (`h2.rs`) and `test_requests_past_the_stream_limit_of_a_backend_go_elsewhere`
  (`crates/testing/e2e/src/tests/h2_backend_stream_limit_tests.rs`).

  A new H2 connection takes a buffer of the worker's pool, and the plan to dial
  looks for it first. The sessions of silent clients may hold the last ones, and
  only the worker can close them, between two passes. The request therefore stays
  at the head of `pending_links`, in `Link`, the ones behind it wait too, and the
  pass sets `Context::dial_lacks_buffer`: the session yields (`Mux::yielded`) and
  asks for one buffer (`Mux::buffers_to_serve`), so `Worker::serve` makes room
  before it runs the next pass. A request waits once, takes nothing from
  `max_connection_attempts`, and is answered 503 if there is no buffer even so.
  This is the one case where `Link` outlives a pass, so a soft stop waits for it
  over HTTP/1.1 as well (`Mux::shutting_down_inner`). The first request of an
  HTTP/1.1 client does not wait: the worker makes room for it before the pass that
  reads it. Pinned by the tests of `silent_connection_tests`
  (`crates/proto/src/server.rs`), such as
  `a_request_for_another_backend_gets_a_buffer_of_silent_sessions` and
  `each_stream_of_a_client_gets_a_buffer_of_silent_sessions_for_its_backend`.

  An HTTP/2 stream that finds no buffer is refused, except in a worker that stops and
  has left idle HTTP/1.1 connections open: it closes those first. Before it opens a
  stream without a recycled slot, `ConnectionH2::handle_header_state` asks
  `Context::stream_waits_for_buffers`. If the stream has to wait, the frame header goes
  back to the buffer it was read in, the frontend reads no further, and the pass sets
  `Context::stream_lacks_buffers`. The session yields, and the worker makes room and runs
  it again in the same turn (`Worker::stops_short_of_buffers`): the stop goes on by the
  end of that turn, and refuses the streams that come later. A stream of the same
  session that ends meanwhile may leave it its slot, and the pass then goes on by itself.
  Nothing waits once the worker has closed them: what still finds no buffer is refused
  with `REFUSED_STREAM`, in the turn that reads it. No stream waits in a worker that goes
  on, nor in one that stops with a `drain_timeout_seconds` of 0. Pinned by
  `a_stopping_worker_serves_a_burst_of_requests_before_its_idle_connections`,
  `a_stopping_worker_refuses_the_requests_that_its_idle_connections_leave_no_room_for`,
  `a_stopping_worker_refuses_a_request_when_its_idle_connections_are_busy_again` and
  `a_request_waits_for_no_buffer_without_a_stop_nor_without_a_drain`
  (`crates/proto/src/server.rs`), and on both runtimes by the conversation
  `burst_of_requests_behind_idle_connections_when_the_worker_stops`.

  The pool scan matches a connection by the cluster id in its
  `Position::Client`, and skips one whose backend has left the configuration.
  A cluster id outlives `RemoveCluster` followed by `AddCluster` of the same
  id, and a cluster outlives `RemoveBackend`, so the id alone does not say the
  backend is still configured. `BackendList::remove_backend` and
  `BackendMap::remove_cluster` (`crates/proto/src/backends.rs`) mark every backend they
  drop `Closing`. The session's `BackendRegistry` holds that `Rc` as long as the
  session has a connection to it, and `BackendRegistry::is_retired` (`mod.rs`)
  reads its status for the
  `RoutingView` the embedder builds (`RoutingView::with_backend_retired`,
  `router.rs`). A retired connection takes no new stream and drains the ones it
  carries. A backend added again, even at the same address, is a new `Rc` in a
  new slot, so the next request dials it.

  The textual cluster and backend ids are likewise insufficient for delayed
  metrics: a remove then add may reuse both ids and the address while the old
  connection is still draining. `Router::plan_connect` captures the active
  `ClusterMetricsIncarnation` per routed stream, and a newly dialled
  `BackendId` carries it through connection close. H1 resets clear the stream
  capture before the next request is routed; H2 streams capture independently.
  At `cluster` and `backend` detail the metrics aggregator rejects a stale
  incarnation before it can reach the replacement row. At `process` and
  today's `frontend` detail the event still contributes to the intentional
  worker aggregate after label removal, while separately emitted unlabelled
  proxy counters also record the physical close.

  The connections at rest of a retired backend close at the order
  (`IdleBackends::settle`), and one that comes back later closes instead of
  resting (`IdleBackends::check_in`). One that stays with its client (§3.4) is
  closed by `Mux::ready_inner` once it carries no stream — an H1 `KeepAlive`, or
  an H2 `Connected` connection with an empty stream table —
  (`Connection::idle_pooled_backend`, then `Connection::force_disconnect`).
  The HUP that raises sends it through the dead-backend sweep on the next
  iteration, which releases its connection on the backend, so a `Closing`
  backend reaches `Closed` instead of holding a parked socket until the session
  ends. This check runs on every pass of the session, so a connection idle
  before the removal is closed on the session's next event. The
  `RemovedBackendHasNoConnections` event is emitted when the last `Rc` of a
  retired backend drops. A session holds one only while it has a connection to
  this backend: each pass ends with `BackendRegistry::release_unused`. A client
  that stays has been to every backend, so without this it would hold back the
  event of each of them. The slot of a backend that is gone names the next one,
  so the table of such a client does not grow at each reload. Only a retired backend
  (`BackendStatus::Closing` or `Closed`, which `BackendList::remove_backend` and
  `BackendMap::remove_cluster` set before they release it) announces itself: the
  temporary `Backend` an `AddBackend` upsert is given and drops, once its fields
  are copied onto the configured backend, is `Normal` and emits nothing.

  An idle H1 connection that received something is not reused either. HTTP/1.1
  has no request identifier: a response belongs to a request by its position
  on the connection, and RFC 9112 §9.2 closes the gap that leaves: "If a
  client receives data on a connection that doesn't have outstanding requests,
  the client MUST NOT consider that data to be a valid response; the client
  SHOULD close the connection, since message delimitation is now ambiguous".
  A connection at rest reads nothing (`ConnectionH1::end_stream` drops every
  interest), so bytes its backend writes while it is idle wait in the kernel;
  attached to the next request, the connection hands them over as that
  request's answer, and every later response on it answers the request before
  its own. The victim is the next request to that backend, which any client may
  send (§3.4). Four sites apply the rule, and none reads a
  byte:

  - `ConnectionH1::end_stream` (`h1.rs`) keeps a connection only when its
    backend sent nothing past the response: no unparsed byte left in the
    response buffer (the keep-alive reset of `ConnectionH1::handle_write` clears
    that storage, so this is the last moment a surplus read with the end of
    the response can be seen), and nothing in the socket.
  - the dead-backend sweep of `Mux::ready_inner` (`mod.rs`) asks every backend
    connection `Connection::unsolicited_input` and closes one that answers
    anything but `Nothing`, in the pass that recorded the edge.
  - the H1 `KeepAlive` arm of `Router::open_connection` (`router.rs`) passes over
    a connection with an input edge nobody examined yet
    (`Connection::has_unexamined_input`), so a pass that links a request
    before its sweep runs dials instead. With the sweep removed, this alone
    keeps the stray bytes away from the next request; the connection is then
    never closed.
  - `IdleBackends::look_at` (`idle_backends.rs`) asks the same of a connection at
    rest when an event comes for it, before any session runs in that turn, and
    `IdleBackends::check_out` of one whose event may not have come yet (§3.4).

  The socket is asked with one `recv(MSG_PEEK)` of twelve bytes
  (`H1Shell::probe_unsolicited_input`), and only when READABLE is
  recorded for the connection. The edge-triggered poller records it when the
  backend writes again; a read that filled its buffer with the last bytes of
  a response leaves it recorded too (`plain_socket_read`, `crates/proto/src/socket.rs`,
  answers `Continue` for it), which the probe tells apart: an empty socket
  clears the edge and the connection is kept. A response that ended on a
  short read, which is nearly all of them, records nothing and its connection is
  kept without a system call. A kept connection whose readiness already carries
  HUP or ERROR is closed as before, without a probe and without a warning: a
  backend that closes an idle connection is not a protocol error. Sōzu does
  not use the exception §9.2 allows for surplus made only of CRLF: any byte
  closes the connection.

  One kind of unsolicited bytes is ordinary: the `408 Request Timeout` some
  servers write on a connection they time out, just before they close it
  (RFC 9110 §15.5.9). The notice and the FIN behind it reach the poller in
  one report or in two, so a backend doing nothing wrong would otherwise be
  logged and counted on some of its closes and not on others. The probe
  peeks twelve bytes for that reason: a prefix that reads `HTTP/1.x 408`
  (`is_request_timeout_status_line`) answers `IdleTimeout`, and the
  connection is closed with a `debug!` line and no count. Go's
  `net/http` does the same in `persistConn.readLoopPeekFailLocked`
  (`is408Message`, golang.org/issue/32310), and Envoy does not charge a
  `408` received with no active request as a protocol error. Only the count
  and the log level depend on it: the connection is closed whatever the
  bytes are.

  Each connection closed for other bytes increments `backend.unsolicited_data`,
  labelled with its backend, and logs one `warn!`. The counter is a lower
  bound: a connection whose HUP is already recorded is not examined, so stray
  bytes followed at once by the backend's own close are counted only when
  the poller reported them before the close. What remains is the window
  no HTTP/1.1 client can close: bytes that reach the socket after the poller
  last reported and before the request is written are indistinguishable from
  an early response. So are the same bytes one round trip later, when the
  request is on its way, which is much longer, and nothing closes that one. A
  `recv(MSG_PEEK)` on every reuse would only remove the first part, the time
  between `epoll_wait` and the checkout, for one more system call per request on
  a kept connection; it is not paid. Two cases are not in this window, and the
  connection is asked: it changes session in the turn in which it came to rest, or
  it is taken behind a wait that may have left its event for the next one (§3.4).
  nginx takes the
  same approach on an idle upstream connection's read event
  (`ngx_http_upstream_keepalive_close_handler`: one `recv(MSG_PEEK)`, close
  unless `EAGAIN`), and Envoy closes on data received with no active request
  (`CodecClient::onData`).

  A response with both `Content-Length` and `Transfer-Encoding` holds that window
  open: a proxy on its way may read it as longer than Sōzu does, and still have
  the rest of it to relay when the next request is written. Its connection is
  closed instead of pooled, whatever the socket holds, and not counted
  (`HttpContext::on_content_length_overridden`,
  `crates/proto/src/protocol/kawa_h1/LIFECYCLE.md` §2.1). So is a connection that
  Sōzu said it would close, behind an upgrade request that has a body
  (`HttpContext::upgrade_closes_backend`, §2.6 there).

  The trailers of a request hold it open too: a backend that does not read them
  takes them for the next request, and answers it. The connection that carried
  them is closed as well, and not counted (`HttpContext::request_has_trailers`,
  `crates/proto/src/protocol/kawa_h1/LIFECYCLE.md` §2.3).

  Pinned by `a_backend_that_sent_bytes_past_its_response_is_not_pooled` and
  `a_pooled_connection_reports_what_its_backend_sent_while_idle` (`h1.rs`;
  both read the counter, and the first also holds the zero-system-call
  column), `only_a_408_status_line_is_read_as_a_timeout_notice` (`h1.rs`),
  `an_idle_backend_that_sends_bytes_is_closed_before_a_request_can_read_them`
  (`mod.rs`), `a_pooled_connection_with_unexamined_input_is_never_reused`
  (`router.rs`), and the eight e2e tests of
  `crates/testing/e2e/src/tests/h1_backend_unsolicited_data_tests.rs`, where an HTTP/1.1 and
  an HTTP/2 client were answered `POISON` for their next request before the
  change.

  A reload that changes a backend's weight, `sticky_id` or `backup` reaches the
  workers as `RemoveBackend` then `AddBackend` (`ConfigState::diff`,
  `crates/command/src/state.rs`). The removal retires the backend, so its
  connections at rest close and the next request dials the re-added backend, where
  an in-place update used to keep the connection.

  That is what took `Rc<RefCell<dyn ProxySession>>` out of the router entirely —
  its single use was `L7Proxy::add_session`, which is the embedder's.

  Two of the three reads `plan_connect` made through
  `Rc<RefCell<dyn L7Proxy>>` are gone too. `L7Proxy::clusters` and
  `L7Proxy::kind` are pure, and they now arrive as `RoutingView`, built once
  per decision by `Mux::ready_inner` from a single `proxy.borrow()` — Question
  12's mechanism applied a second time rather than reinvented, with a
  staleness of exactly one routing decision. `Router::route_from_request` no
  longer takes the handle at all. `the_routing_decision_reads_cluster_config_from_the_view`
  (`router.rs`) pins it by handing the decision a view that disagrees with the
  proxy and asserting the plan follows the view.

  The per-(cluster, source-IP) limit gate could not follow them, because it is
  not a read: it calls `SessionManager::cluster_ip_at_limit` **and**
  `SessionManager::track_cluster_ip`, a mutation of worker-global state
  (`connections_per_cluster_ip`, keyed on `(cluster, ip)` across every session
  and read again by `crates/proto/src/tcp.rs`'s own gate). A read-only view cannot carry
  a mutation, so the gate is a **returned step** instead:
  `Router::plan_connect` answers `ConnectStep::CheckIpLimit(ConnectResume)`,
  `consult_ip_gate` (`mod.rs`) performs the consult and the track, and
  `Router::plan_connect_resume` finishes on the verdict. `plan_connect` now
  takes no `Rc<RefCell<dyn L7Proxy>>` at all.

  The cluster the gate is keyed on does not travel in `ConnectResume`.
  `plan_connect` moves the id `route_from_request` returned into the stream's
  `HttpContext::cluster_id`, and `consult_ip_gate` and
  `Router::decide_after_gate` borrow it from there (#1583). `ClusterId` is a
  reference-counted `Arc<str>`, so that id is itself a handle on the route
  table's allocation, and so are the keys `SessionManager::track_cluster_ip`
  stores and the id a dial hands over: `ConnectPlan::Dial` carries a handle
  and `Mux::attach_dialed` moves it into the new connection's
  `Position::Client`. No step of a request copies its cluster id.

  Two things make the split hard to get wrong rather than merely documented.
  `ConnectResume` is taken **by value**, so a parked decision cannot be
  resumed twice — `H2Shell::settled` taking its parked target, applied here.
  And the resumed call returns `ConnectPlan`, not `ConnectStep`, so a second
  gate consultation is unrepresentable rather than just incorrect. Both
  entries share one `Router::decide_after_gate` body, so the gated and ungated
  paths cannot drift.

  **The track happens before the decision resumes, and that ordering is the
  invariant.** An `IpGateVerdict::Admitted` asserts to the core that the slot
  has been taken; resuming as `Admitted` without tracking would let the stream
  through uncounted, and because the counter is worker-global the next session
  from the same IP would find a slot that should already be gone.
  `an_admitted_stream_is_counted_before_the_decision_resumes` (`router.rs`)
  drives the real three-step sequence for two different frontend tokens from
  one source IP against a limit of one — two tokens, because the gate is
  deliberately idempotent within a token.

  Backend selection no longer reaches the handle either (Question 12's second
  part). `Router::backend_from_request` is lent a `BackendSelector`
  (`router.rs`) for one call, whose single method selects a backend **and
  reserves** a connection on it; `Mux::dial_backend` implements it over the
  worker's `BackendMap` and the session's `BackendRegistry`
  (`RegistrySelector`), so the router receives an opaque `BackendId` and
  never an `Rc<RefCell<Backend>>`, and then dials `BackendId::address` itself
  ([#1684](https://github.com/sozu-proxy/sozu/issues/1684)). It is a
  capability rather than a data view like `RoutingView` because selection
  mutates — the round-robin cursor and running weights, the fail-open latch, `PeakEWMA`, the
  Maglev table, the availability latch — and a snapshot of N backends each
  behind its own `RefCell` cannot be lent without allocating. Selecting
  reserves under the same borrow as the choice, and a failed `connect(2)`
  releases through the ledger (see "Selection reserves, failure releases"
  under invariant 14 in §9), so no window opens between reading the counters
  and the connection they count.
  `a_second_selection_observes_the_first_selections_reservation`
  (`router.rs`) holds that property. The map itself is `Mux::backends`,
  handed over when the session is built (`HttpSession::new`, or the proxy's
  field at the expect-proxy and TLS-handshake upgrades); `L7Proxy` has no
  `backends` method any more, so a dial borrows neither the proxy nor a
  fresh handle to reach it ([#1684](https://github.com/sozu-proxy/sozu/issues/1684)).
  `BackendSelector::select` also takes the request's client affinity
  key, which `HRW` and `MAGLEV` pin the client with and a shuffle-sharded
  cluster ranks the client's shard by
  ([#524](https://github.com/sozu-proxy/sozu/issues/524)). Sharding itself
  lives below the selector, in `BackendList::select_with_key`
  (`crates/proto/src/backends.rs`): it narrows the candidates to the shard before the
  cluster's policy runs, so the router and the reservation are unchanged.
  `Router::plan_connect` derives it (`affinity_key`, `router.rs`) right after
  `route_from_request`, where both the routed cluster and the request's header
  blocks are in hand, and stores it in `HttpContext::affinity_key` beside
  `cluster_id`. The storage is for the same reason as the cluster's: a retry or
  a replay does not route again, so it reuses the key the first attempt derived
  rather than recomputing it from blocks that were edited or are gone. The key
  is `None` under every other policy, and a sticky cookie naming a live backend
  still wins over it. The backend is selected before a connection is looked for,
  so each request goes where its own key or cookie says, whatever connection is
  open. Only a connection that is tied to its client (`Position::keep_for_client`)
  serves the next request of this client whatever it carries.
- **Backend rest.** `Mux::rest_backends` (`mod.rs`), at the end of a pass and of
  the session, gives each backend connection that carries no stream any more
  (`Connection::is_at_rest`) to the pool of the worker
  (`IdleBackends::check_in`), where the next request to this backend finds it,
  whoever sends it. A connection that is tied to its client, and those of a
  session that was ordered to end (`BackendRegistry::keeps_connections`), stay
  and close with the session. A client at rest therefore holds no connection to
  a backend.
- **Backend detach.** `Context::unlink_stream` (`mod.rs`) — called from the four
  timeout arms of `Mux::timeout_inner` (`mod.rs`), from H1 EOF
  (`ConnectionH1::end_stream`, `h1.rs`),
  and from `ConnectionH2::tear_down_reset_stream` and `ConnectionH2::end_stream`
  (`h2.rs`), each of which opens with it. By symbol, not line, for the same
  reason as the `Unlinked` bullet above. Do not convert it back.
- **Recycle.** The H2 write path recycles a server stream once both the front
  request and back response are `is_terminated() && is_completed()` — see
  `try_recycle_server_stream` flow in `h2.rs`. A frontend stream that ends
  before that is recycled on the spot, by the path that drops its wire id: a
  reset Sōzu sends (`ConnectionH2::reset_stream`, through
  `ConnectionH2::tear_down_reset_stream`), one the client sends
  (`ConnectionH2::handle_rst_stream_frame`), and the idle reaper
  (`ConnectionH2::cancel_timed_out_streams`). Each logs the request before
  it recycles, because `Context::create_stream` takes a `Recycle` slot for one
  whose request was logged and un-counted: the last two unconditionally, the
  reset only when no log has reached the request yet (`SessionMetrics::start`
  is still `Some`). Before this, `reset_stream` left the slot
  `Unlinked`, its callers dropped the wire id, and the slot pinned its two
  pool buffers until the session closed: about 499 provoked resets on one
  connection emptied a worker's default 1000-buffer pool, and the worker
  refused every new stream. Pinned by `peer_provoked_reset_recycles_stream_slot`,
  `content_length_reset_recycles_stream_slot`,
  `reset_of_an_unlinked_stream_recycles_its_slot` (`h2.rs`),
  `test_h2_malformed_requests_release_their_stream_slots` and
  `test_h2_content_length_resets_release_their_stream_slots`
  (`crates/testing/e2e/src/tests/h2_stream_slot_tests.rs`). The write path recycles one
  stream before the client has ended its request: a response Sōzu ends in
  error (`forcefully_terminate_answer` from the backend-token branch of
  `Mux::timeout_inner` on a started response and from a backend GOAWAY on a
  stream whose request was consumed, `ConnectionH2::end_stream` on an
  unterminated or truncated close-delimited response) is
  followed by the converter's own RST_STREAM, and `try_recycle_server_stream`
  no longer defers on `Stream::front_received_end_of_stream` once
  `H2StreamTable::was_reset_locally` holds for the id. That deferral waits
  for DATA the read path will never deliver, since `handle_header_state`
  discards every DATA and HEADERS frame on a stream Sōzu reset (RFC 9113
  §5.1) before `mark_end_of_stream` can set the flag: the stream kept its
  slot, its two pool buffers, its wire-map entry (counted against
  `SETTINGS_MAX_CONCURRENT_STREAMS`) and its counted request until the
  connection closed. Retiring it moves the id from `rst_sent` into
  `recently_reset`, which keeps ignoring the client's remaining frames.
  Pinned by
  `a_response_ended_in_error_before_the_request_is_complete_recycles_its_slot`
  (`h2.rs`). The deferral on a client that is still sending has its own
  wake-up. The write pass that found the response whole and deferred the
  recycle leaves a quiescent connection with no WRITABLE interest, and the
  client's last frame is the only thing that lets the stream go, yet it queues
  no flow-control credit of its own: a DATA frame with END_STREAM earns no
  stream WINDOW_UPDATE and sends the connection-level one only when it happens
  to cross the threshold (an empty one never does), and a trailer block
  carries no DATA to credit. `ConnectionH2::mark_end_of_stream` therefore arms
  WRITABLE (`Readiness::arm_writable`) when it sets
  `Stream::front_received_end_of_stream` on a server connection whose
  response is already terminated and completed, the condition the write pass
  tests before it recycles. Its three callers share it — the `Unlinked` and
  the `Linked` DATA branches of `ConnectionH2::handle_data_frame` and the
  trailer branch of `ConnectionH2::handle_headers_frame` — and a request that
  ends before its response is whole arms nothing. The drain pass of
  `Mux::shutting_down_inner` already arms next to the flag.
  Without it the stream kept its slot, its two pool buffers, its entry against
  `SETTINGS_MAX_CONCURRENT_STREAMS` and its access log until an unrelated
  write pass ran or `ConnectionH2::cancel_timed_out_streams` reaped it, which
  logged the finished exchange as `H2::IdleTimeout` with an error and sent
  RST_STREAM(CANCEL) on a stream both sides had closed. Pinned by
  `a_client_end_of_stream_after_a_complete_answer_recycles_the_stream` and
  `a_client_trailer_after_a_complete_answer_recycles_the_stream` (`h2.rs`); the
  `Linked` DATA branch has no test of its own. A recycled `Link` slot may
  still have its id queued in `context.pending_links`. The drain in
  `Mux::ready_inner` skips every entry whose slot is not `Link`, so the
  stale entry is skipped while the slot is `Recycle` or `Idle`. When the slot
  was meanwhile reused for a new request that reached `Link`, the queue holds
  its id twice. Each entry popped while the slot is `Link` takes one routing
  decision, and only a failed `connect(2)` leaves it `Link` and queues it
  again; every attempt counts against the stream's one `Stream::attempts`
  budget, which `Router::plan_connect` caps. Once the stream leaves `Link`
  (linked, answered, or out of attempts) the remaining entry is skipped: the
  duplicate adds neither an attempt nor a second link.

### 3.3 What "Recycle" means and when slots are popped

`StreamState::Recycle` marks a slot as **logically free but still allocated**.
It means:

- The pool buffers are cleared when the slot is taken over (the reuse branch
  of `Context::create_stream`, `mod.rs`).
- Metrics have been reset — the `SessionMetrics::reset` call in
  `Context::create_stream`'s recycled-slot branch (`mod.rs`).
- The slot can be handed back to a new request by `Context::create_stream`
  which, on entry, searches for a `Recycle` slot — the `recycle_slot` binding
  at the top of that function (`mod.rs`). By symbol, not line: `recycle_slot`
  is the one binding in `create_stream` that performs this search, so the
  symbol resolves unambiguously, while the range it would otherwise carry
  spans a `position` closure whose lines move whenever the predicate is
  edited. Do not convert it back.

Until then the slot **keeps its two pool buffers**: recycling a slot gives
nothing back to the pool. A `Recycle` slot is **physically popped**, and its
buffers returned, in two places only — `Context::shrink_trailing_recycle`,
when a new stream reuses a slot, and `Context::release_idle_slots`, when a
`Mux::ready` or `Mux::timeout` pass ends. See §6.

### 3.4 The backend connections at rest

A backend connection belongs to one session while it carries a request of this
session. Between two requests it belongs to the worker: `IdleBackends`
(`idle_backends.rs`) has it, and gives it to the next request to its backend,
whichever session sends it. `IdlePool` (`idle_pool.rs`) decides which one serves and
which one closes, and holds no socket.

| | In a session | At rest |
| --- | --- | --- |
| slab entry | the session | `IdleBackends`, under the same token (`SessionSlab::set_owner`) |
| epoll | registered | still registered: nothing is asked of the kernel |
| deadline | `MuxTimeouts::backends` | `IdleBackends::tend`, called once a turn |
| buffer (HTTP/2) | one | none, but for the time of a read |
| `Backend::active_connections` | counted | counted |
| `Backend::idle_connections` | not counted | counted |
| accept gate (`SessionManager::session_slots`) | counted | not counted |

- **What may rest.** `Connection::is_at_rest` (`connection.rs`): no stream, a
  complete exchange over HTTP/1.1, no frame half read, no input that nobody looked
  at, nothing left to write, and no tie to a client. `IdleConnection::is_reusable`
  asks again at each event and at the checkout.
- **What keeps a connection with its session** is `BackendId::tie` (`Tie`, `mod.rs`),
  for two reasons that are kept apart:
  - `Tie::Client`: a request is written or answered that authenticates the connection
    or that has a body its method gives no meaning to (`Position::keep_for_client`,
    which asks `HttpContext::makes_connection_private`). The next requests of this
    client to this cluster go there before any selection
    (`Router::decide_after_gate`), and nothing clears it.
  - `Tie::Unheard`: an HTTP/2 request ended without an answer
    (`Position::keep_unanswered`), so the backend may be gone without a word. It gives
    no preference: the next request selects its backend, and takes this connection
    only when it selects this one. The next byte of the backend clears it
    (`Position::hear_backend`, from `ConnectionH2::handle_read`).

  An HTTP/1.1 connection that its backend may close never comes to rest
  (`HttpContext::backend_may_close`).
- **Events.** The worker shows the events of a turn to `IdleBackends::begin_turn` before
  any session runs, so a request never takes a connection whose end is among them. Over
  HTTP/2, `hear_out` answers PING and SETTINGS there, unless the backend hung up
  (invariant 28). An event may not be among them yet in two cases, those of the next two
  points. Then `IdleBackends::check_out` looks at the socket of the connection
  (`IdleBackends::hear`), and closes it when anything came or when it ended. In every
  other case a checkout costs no system call. What arrives after `epoll_wait` is the
  window that no HTTP/1.1 client can close (§3.2, "Backend attach").
- **Given and taken in one turn.** The event of a connection that comes to rest in a
  turn may still be in the list of this turn, behind the session that takes it. So
  such a connection is looked at when the session that takes it is not the one that
  gave it. `SessionSlab::turn` tells the turn (`crates/proto/src/session_slab.rs`).
- **Taken behind a full wait.** A wait gives `EVENTS_PER_TURN` events at most
  (`crates/proto/src/turn.rs`), and leaves the others for the next one. So in a turn
  that got that many, a connection that rested over a turn is looked at too, whoever
  takes it. A wait that is not full gives every event there is, those that the full one
  left included.
- **No buffer for the look.** Over HTTP/2 the look at a checkout reads into a buffer of
  the worker's pool. When none is free, nobody knows what the backend said, so the
  connection closes and the request dials another one. This is a handshake lost in a
  worker that is short of buffers, and it is accepted.
- **Deadlines.** `IdlePool::expire` looks at the connections once in
  `idle_pool::PRECISION` at most, a second, so a burst of them costs one look each and
  not one look each time one is due.
- **A worker that stops.** The order closes nothing at rest. Until the last session
  ends, the clients that are left take these connections as before. So does an HTTP/1.1
  client that the stop finds between two requests, for the one request that it may still
  send (`SoftStopDrain::for_http1`, `crates/proto/src/lib.rs`). As every request on a
  stream marked closing, that one says `Connection: close` to its backend
  (`HttpContext::on_request_headers`). Over HTTP/1.1 the connection that it took
  therefore ends with its answer. Over HTTP/2, which has no such field, it rests again.
  A session that was asked to close (`Mux::shutting_down`) gives nothing back: the worker
  asks it while `SessionManager` is borrowed. `Worker::shut_down_sessions` counts the
  sessions alone (`SessionManager::slots_besides_idle`), so nothing at rest holds the
  worker, and `IdleBackends::close_all` closes what is left with the last one. Pinned by
  `a_stopping_worker_serves_its_idle_clients_over_the_connections_at_rest` and
  `a_worker_leaves_at_the_later_deadline_of_an_idle_client_and_an_opening_one`
  (`crates/proto/src/server.rs`).
- **A client stays idle without its backend.** `Mux::announce_last_exchange` and
  `Mux::is_kept_idle` read the stream of the frontend, which is `StreamState::Idle`
  between two requests, and ask for no backend. So it changes nothing for the stop
  whether the connection went to rest or is tied to this client. Pinned by
  `an_idle_client_that_keeps_its_backend_connection_has_the_time_of_the_others`
  (`crates/proto/src/server.rs`).
- **The idle clients of a stop pay for no connection at rest.** They close when a session
  lacks a buffer (`IdleGrace`, `crates/proto/src/admission/mod.rs`), and the pool is no
  such session: it looks at its connections before any session runs
  (`IdleBackends::begin_turn`), and only a stream that a client opens asks
  `Context::stream_waits_for_buffers`. A connection at rest that has something to read
  while no buffer is free closes, in a stop as before one. A request for an HTTP/2 backend takes its buffer before it looks for a
  connection (`Mux::connect_to_backend`). Without one it waits, whether a connection is
  at rest or not, and the worker closes the idle clients for it: a client does wait
  there. Pinned by `only_a_client_that_lacks_a_buffer_ends_the_time_of_the_idle_ones`
  (`crates/proto/src/server.rs`).
- **Borrows** go one way: session, `BackendMap`, `IdleBackends`, then
  `SessionManager` or `Backend` or `Pool`. Nothing in `IdleBackends` calls a session.
- **One reason per close.** Every close at rest goes through
  `IdleBackends::close_idle`, which counts its `Eviction`.

`http_session_sim` (`crates/testing/sim/tests/http_session_sim.rs`) holds these rules
against a model, and `crates/testing/e2e/src/tests/backend_pool_tests.rs` shows them
to a client.

---

## 4. The Two Stream Maps

### 4.1 `ConnectionH2.streams` (per-connection wire map)

- Type: `BTreeMap<StreamId, GlobalStreamId>` — private field of
  [`H2StreamTable`](h2_stream_table.rs), named `streams`, since the
  step-3 stream-slot-bookkeeping extraction. `ConnectionH2` holds a single
  `stream_table: H2StreamTable` field (`h2.rs`) and reaches the map only
  through `H2StreamTable`'s closed API — see §5.4.
- Scope: one map per `ConnectionH2` (frontend _and_ each H2 backend).
- Key: the 31-bit wire stream ID negotiated in the H2 frame header.
- Value: the `Vec` index (`GlobalStreamId`) pointing into `context.streams`.
- Mutated by:
  - insert — `H2StreamTable::register` (`h2_stream_table.rs`), called from
    `ConnectionH2::create_stream` and `ConnectionH2::start_stream` (`h2.rs`).
  - remove — `H2StreamTable::remove` (`h2_stream_table.rs`) only, called from
    `ConnectionH2::remove_dead_stream` (`h2.rs`); every caller routes through
    it (see §5.4). This is now a **compiler-enforced** fact, not just a
    convention: `streams` is private to `h2_stream_table.rs`, so
    `self.streams.remove(...)` cannot even be written from `h2.rs`.

### 4.2 `Context.streams` (per-session buffer array)

- Type: `Vec<Stream>` — the `Context::streams` field (`mod.rs`).
- Scope: one `Vec` per `Mux` session. **Both** H1 and H2 frontends use it, and
  **every** backend `ConnectionH2` attached to this session indexes into it.
- Index: `GlobalStreamId = usize` (`mod.rs`).
- Mutated by:
  - push — `create_stream` when no `Recycle` slot is available (`Context::create_stream`,
  `mod.rs`).
  - pop — `Context::shrink_trailing_recycle` and
    `Context::release_idle_slots` (`mod.rs`), see §6.
  - in-place state edits — everywhere.

### 4.3 Invariants

1. For every entry `(wire_id → gid)` in `ConnectionH2.streams`, `gid` is a valid
   in-bounds index into `context.streams`.
2. The `Stream` at that index is not in `StreamState::Recycle` — or, if it is,
   the caller is in the middle of a teardown pass that is about to remove the
   wire-id entry (never a public surface). `ConnectionH2::reset_stream` is
   such a teardown on a frontend connection: it leaves the slot `Recycle`, and
   its caller removes the entry with `ConnectionH2::remove_dead_stream` next.
3. A `StreamState::Linked(token)` must have a matching entry in
   `context.backend_streams[token]`. This is asserted in debug builds at
   the end of `Mux::ready_inner`, after every `ready()` pass.
4. Conversely, on the frontend connection (`Position::Server`), every slot of
   `context.streams` that is not `StreamState::Recycle` is named by an entry
   of its wire map. An H2 frontend creates every slot of its session through
   `ConnectionH2::create_stream`, which registers the entry, and every path
   that recycles a slot while the connection lives finds it through the map,
   so a slot dropped from the map un-recycled is never reused. Asserted in
   debug builds by `ConnectionH2::check_slot_ownership` (`h2.rs`), from
   `ConnectionH2::check_invariants` after every frame and from the shell at the
   end of every read and write pass (§9 invariant 33). A backend connection
   owns no slot and is not checked.

The H1 side keeps its single `stream: Option<GlobalStreamId>` in `ConnectionH1`
— there is no hashmap because H1 multiplexing is limited to request pipelining
with at most one live stream at a time.

---

## 5. Index-Caching Invariants (`expect_write` / `expect_read`)

### 5.1 The fields

Both private fields of [`H2StreamTable`](h2_stream_table.rs)
(`H2StreamTable::expect_read`, `H2StreamTable::expect_write`) since the step-3 extraction, reached from
`h2.rs` only through `expect_read()`/`set_expect_read()` and
`expect_write()`/`set_expect_write()`:

```rust
expect_read:  Option<(H2StreamId, usize)>,  // (id, remaining bytes)
expect_write: Option<H2StreamId>,
```

`H2StreamId` (`h2.rs`):

```rust
pub enum H2StreamId {
    Zero,                                            // connection-level (preface, SETTINGS, etc.)
    Other { id: StreamId, gid: GlobalStreamId },     // a specific stream
}
```

Their meaning:

- `expect_read = Some((sid, n))` — we need `n` more bytes of payload on stream
  `sid`; the read path will top up the relevant buffer.
- `expect_write = Some(sid)` — a write on `sid` stalled and it is parked;
  `write_streams` resumes it first on the next writable pass. It is only
  ever `Other` since #1604: the park keeps the stream's whole remaining
  frames first in line and says nothing about framing. The rest of the frame
  the stall cut is no longer the stream's: the ordered output queue adopted
  it (invariant 28), so a PING or SETTINGS ACK, a GOAWAY or a RST_STREAM
  queued meanwhile follows it on the wire (#1600), and removing the parked
  stream drops only frames the wire has not started (#1604) — which keeps
  the framing whole. When one of those frames is an already-encoded header
  block, `ConnectionH2::parked_header_block` records it at the park, and the
  next pass resets the HPACK encoder's table if the block was dropped
  (#1627, invariant 28). The DATA payload the park still holds whole is
  recorded beside it, `ConnectionH2::parked_data`, because the prepare
  already debited both send windows for it: dropped unsent, it is given back
  (#1641, invariant 28). In
  `H2State::GoAway` a parked stream is still written, since a GOAWAY does not
  close the streams at or below its last stream id.

### 5.2 Load-bearing invariant

> If `expect_write` or `expect_read` holds an `H2StreamId::Other { gid, .. }`,
> then `gid` **MUST** be a valid in-bounds index into `context.streams` at the
> moment it is dereferenced.

Dereference sites:

- write resume path — reads `context.streams[global_stream_id]` in the
  `H2WritePhase::Resume` arm of `ConnectionH2::poll_write_target`, whose
  `H2StreamId::Other` payload comes straight out of `expect_write` (`h2.rs`).
  By symbol, not line: that read is one of fifteen identical
  `let stream = &mut context.streams[global_stream_id];` lines.
- `try_resume_reading` — reads `context.streams[global_stream_id]` in its
  `expect_read` block (`h2.rs`). By symbol, not line: that read is the file's
  only `let stream = &context.streams[global_stream_id];`, so the symbol
  resolves unambiguously and cannot drift, which a line number here would.
- `read_buffer` — indexes `context.streams[global_stream_id]` on behalf of
  both halves of the read protocol: `ConnectionH2::poll_read_target` and
  `ConnectionH2::handle_read` each hand it `&mut context.streams`, and its
  `H2StreamId::Other` arm does the dereference (the free function
  `read_buffer`, `h2.rs`). `readable`
  itself only sits between the two halves — it reaches this slice through
  `read_space`, which calls `read_buffer` for it.

An out-of-bounds index will panic via `Vec`'s bounds check.

### 5.3 Why the invariant is non-trivial

`gid` is a `Vec` index — it is **physically invalidated** when
`shrink_trailing_recycle` pops slots from the end of `context.streams` (§6). A
`gid` that was valid at the time it was cached in `expect_write` can therefore
become out-of-bounds later on if:

1. The stream pointed to by `gid` (or a trailing block of streams beyond it) is
   transitioned to `StreamState::Recycle`;
2. A new stream is created which triggers `shrink_trailing_recycle`;
3. The slot at `gid` is popped;
4. The cached `expect_write` is then dereferenced.

Step 1 happens in every `remove_dead_stream` caller and in every reset / cancel
path (see §8). Step 2 happens on every `create_stream` call that finds a
recycled slot to reuse and then crosses the shrink ratio (the `h2_stream_shrink_ratio` test at the end of
`Context::create_stream`, `mod.rs`).
Step 3 follows automatically.

The end-of-pass release (`Context::release_idle_slots`, §6.4) pops slots too,
with no new stream involved, and cannot reach step 4: it is told the highest
slot any connection still names, cached `expect_write` / `expect_read`
included (`H2StreamTable::slots_named`, `h2_stream_table.rs`), and pops
nothing at or below it.

### 5.4 Who invalidates these fields

**Every site that removes a stream from the wire map is responsible for
invalidating both `expect_write` and `expect_read` when they reference that
stream's `gid`.** Since the step-3 extraction this is enforced by
[`H2StreamTable::remove`](h2_stream_table.rs) itself (`h2_stream_table.rs`),
the sole function that can touch the private `streams` field:

```rust
if matches!(self.expect_write, Some(H2StreamId::Other { gid, .. }) if gid == global_stream_id) {
    self.expect_write = None;
}
if matches!(self.expect_read, Some((H2StreamId::Other { gid, .. }, _)) if gid == global_stream_id) {
    self.expect_read = None;
}
```

`ConnectionH2::remove_dead_stream` (`h2.rs`) is the thin orchestrating wrapper
every caller still goes through — it delegates the bookkeeping above to
`H2StreamTable::remove` and additionally evicts the RFC 9218 `prioriser` entry
(out of `h2_stream_table.rs`'s scope; see that module's doc). Call sites
(non-exhaustive — new ones may be added without updating this list, but the
routing discipline is compiler-enforced, not just documented). An entry whose
method holds exactly one `remove_dead_stream` call is cited by symbol — the
method name is the whole address there, and a line only rots; do not convert
those back. The entries that keep a line mean one specific branch inside a
method that calls it more than once, or — for the `close` exception below —
one block inside a method that does several unrelated things:

- `poll_write_target` after end-of-stream — the `H2WritePhase::Resume` retirement
  and `H2WritePhase::End`'s deferred `completed_streams` loop, both in
  `ConnectionH2::poll_write_target` (`h2.rs`).
- `ConnectionH2::prune_inactive_streams_while_closing` (`h2.rs`).
- `ConnectionH2::handle_window_update_frame` zero-increment path (`h2.rs`).
- `ConnectionH2::cancel_timed_out_streams` slow-multiplex guard (`h2.rs`).
- `ConnectionH2::handle_rst_stream_frame` peer RST (`h2.rs`).
- `ConnectionH2::handle_goaway_frame` retry loop (`h2.rs`), `Position::Client`
  only: on a frontend connection `last_stream_id` bounds server-initiated
  streams (RFC 9113 §6.8), which sozu never opens, so nothing is retired.
- `ConnectionH2::end_stream` client-side retirement (`h2.rs`).

No call site in this file performs `self.streams.remove(...)` inline: it
cannot — `streams` is a private field of `h2_stream_table.rs`, so that
expression does not even compile from `h2.rs` (verified: a deliberately
reintroduced inline `self.streams.remove(...)` inside `ConnectionH2` fails
with `E0609: no field 'streams'`). The one exception below does not remove at
all:

- `close` backend-stream teardown — the final loop of `H2Shell::close` (`h2.rs`) (does not remove, only
  notifies the endpoint — the surrounding `close` path drops the whole
  connection, and every entry in the wire map (`self.stream_table`) with it,
  shortly after).

The two-check pattern — one for `expect_write`, one for `expect_read` — is
mechanical work `remove_dead_stream` now performs for every removal above; a
reviewer's job on a new removal site is to confirm it calls the helper rather
than reintroducing an inline `self.streams.remove(...)`.

Nulling `expect_read` is only half of the job when the removed stream owns
the DATA payload being read (`H2State::Frame` with
`expect_read == Some((Other { gid, .. }, n))`). Left at that, the connection
has nothing to read and never reads again (sozu-proxy/sozu#1597). So
`remove_dead_stream` reads that pair before `H2StreamTable::remove` clears it,
and hands the unread remainder `n` to
`ConnectionH2::skip_orphaned_data_payload` (`h2.rs`). That function:

- moves to `H2State::Discard` with `expect_read = Some((Zero, n))` and no
  `discarded_field_block`, which marks the remainder as skipped rather than
  refused. `poll_read_target` then caps each read at the free space in
  `zero`, and `handle_read` drops the bytes instead of filling `zero`, so the
  payload is consumed piece by piece and `zero`'s content is never touched;
- credits the frame's whole `payload_len` to the connection receive window.
  `handle_data_frame` never sees this frame, and RFC 9113 §6.9 counts it
  anyway;
- restores READABLE interest, since a stream parked on buffer pressure is
  resumed only by `try_resume_reading`, which needs the stream to exist. It
  does so even while output is queued: `zero` is input only (invariant 28).

A HEADERS or CONTINUATION payload is the opposite case: it is read through
`H2StreamId::Zero`, which belongs to no stream, so `remove_dead_stream` has
nothing to repair and the `Frame` state and the `(Zero, n)` debt survive the
removal. The block is read to its end and reaches `ConnectionH2::handle_headers_frame`
with its stream gone, which can only mean the stream was removed while the
block was being read: `ConnectionH2::handle_header_state` lets a HEADERS frame
through only for a stream the table holds or just created, and
`ConnectionH2::handle_continuation_header_state` checks the stream id the
CONTINUATION names against the HEADERS frame's, not that the stream still
exists. `ConnectionH2::drop_field_block_of_removed_stream` decodes the block
(through `ConnectionH2::decode_and_drop_field_block`, which also retires the
reassembly accumulator and `zero.storage`) into the connection's HPACK decoder
and drops it: the peer's encoder already
indexed its fields, so skipping them would desynchronise every later block of
the connection (RFC 9113 §4.3), and the connection is shared with every other
stream of the session, so one client's cancel must not close it. The result is
`MuxResult::Continue`, `zero.storage` and the reassembly accumulator are
retired, and the bytes are attributed to overhead; the
`h2.headers_no_stream.error` counter counts the dropped block. A block that
does not decode is a connection error of type COMPRESSION_ERROR, as on a live
stream. The backend-side `ConnectionH2::end_stream` that cancels a request
between two reads of its response HEADERS, or between its HEADERS and its
CONTINUATION frames, is the case reproduced. Pinned by
`a_response_headers_block_of_a_cancelled_stream_keeps_the_backend_connection`,
`a_response_continuation_of_a_cancelled_stream_keeps_the_backend_connection`,
`the_block_of_a_cancelled_stream_still_reaches_the_hpack_decoder` and
`an_undecodable_block_of_a_cancelled_stream_is_a_compression_error` (`h2.rs`).

A completed HEADERS block that carries an RFC 7540 PRIORITY depending on its
own stream is the other block `ConnectionH2::handle_headers_frame` ends without
handing it to `pkawa::handle_header`: the stream is reset and removed
(RFC 7540 §5.3.1 forbids the dependency), and the block is decoded first
through the same `ConnectionH2::decode_and_drop_field_block`, because the
block reached the peer's HPACK encoder all the same and the reset is a stream
error, not a reason to let the connection's decoder fall behind. A block that
does not decode is `GOAWAY(COMPRESSION_ERROR)` in place of the stream reset.
Pinned by `a_priority_self_dependency_reset_keeps_the_hpack_decoder_in_sync`,
`an_undecodable_block_of_a_self_dependent_stream_is_a_compression_error` and
`a_priority_self_dependency_reset_does_not_leak_the_reassembly_accumulator`
(`h2.rs`).

The backend-side `ConnectionH2::end_stream` RST_STREAM(CANCEL) once went
into `zero` with neither `expect_write` nor READABLE touched. A backend
connection that skipped an orphaned DATA remainder then read the next frame
header in behind it and took the RST for one of the backend's own frames
(sozu-proxy/sozu#1597). It is queued in the ordered output queue now, like a
PING or SETTINGS ACK, behind any half-written stream frame's rest.

### 5.5 A request without room holds its connection back

One buffer holds what a client uploads on a stream until a backend takes it.
When the next DATA frame does not fit in what is left of it, the connection
drops its READABLE interest and waits, `expect_read` naming that stream. All of
it waits: frames are read in the order they came, so what the client sent for
another stream, or a WINDOW_UPDATE, stays behind that DATA frame. The write that
gives the upload to its backend makes room, and `Connection::try_resume_reading`
resumes the read.

Nothing makes room when nobody takes these bytes any more: the request was
answered without its backend, or that backend is gone (`StreamState::Unlinked`),
or it has closed its side behind the beginning of its answer, and
`Mux::ready_inner` writes nothing more to it. The client and Sōzu then waited
for each other until a timeout closed the connection with every stream on it,
whenever the client had to send a frame for the exchange to go on, as the
WINDOW_UPDATE the answer needs. `Mux::abandoned_request` finds that request,
and `Mux::make_room_in_abandoned_request` drops what it holds, at each iteration
of `Mux::ready_inner`; the rest of the upload goes the same way. A timeout
answers a request outside `Mux::ready`, and no event announces frames that have
been in the client's socket for long, so `Mux::needs_ready_pass` asks for the
pass that reads them.

A backend that is still there and takes nothing does hold the connection back,
until it reads or a timeout answers for it.

A read from the backend makes room too. The acknowledgement of its SETTINGS
follows the frames that wait for its socket, so these leave the buffer of the
request for the output queue (`ConnectionH2::queue_parked_frames`, §9). A backend
that hung up gets no write that would resume the client, and a request that has
room is not one that `Mux::abandoned_request` finds, so `Mux::ready_inner` calls
`Connection::try_resume_reading` behind that read. Without it nothing read the
client again: its connection stood still until its timeouts closed it.

Pinned by `a_frame_behind_an_answered_upload_is_read`,
`a_frame_behind_an_upload_that_timed_out_is_read`,
`a_window_update_behind_an_upload_is_read_when_its_backend_has_closed` and
`settings_of_a_backend_that_hung_up_do_not_stop_the_client`
(`mod.rs`), and end to end by
`test_h2_window_update_behind_a_refused_upload_is_read` and
`test_h2_window_update_behind_an_upload_that_timed_out_is_read`
(`crates/testing/e2e/src/tests/h2_window_update_tests.rs`).

### 5.6 A response without room holds its backend back

One buffer also holds what a backend answers on a stream until the client takes
it. When it has no room left, the backend connection stops reading. An HTTP/1.1
one drops its READABLE event (`parked_on_buffer_pressure`), which the kernel
does not raise again for bytes that are in the socket already. An HTTP/2 one
drops its READABLE interest when the next frame does not fit, `expect_read`
naming the stream, and its other streams wait with it.

No event says that the client took a part of the response, so
`Mux::resume_backends` asks every backend whether it has room now
(`Connection::try_resume_reading`). `Mux::ready_inner` does so after each of its
writes to the client and each of its reads from it, and at the start of each pass
for those made outside of one, by a timeout (`Mux::timeout_inner`) or by a drain
(`Mux::drive_frontend_shutdown_io`, §8.3). The event that let the client's socket
take what was written brings that pass, but the pass has nothing left to write, and the
backend slept behind it: a slow HTTP/2 download stood still in the middle of a
soft stop, until the forced close cut it.

A backend that closes behind its response while it waits for room is kept, since
the rest of the response is in its socket (`Connection::has_buffer_pressure`),
and gets no other request (`Router::decide_after_gate`). One that Sōzu drops
(`ConnectionH2::force_disconnect`) is not kept.

A read from the client makes room too. The acknowledgement of its SETTINGS
follows the frames that wait for its socket, so these leave the buffer of the
response for the output queue (`ConnectionH2::queue_parked_frames`, §9). The
check of the same iteration closes a dead backend that has room and no READABLE,
so `Mux::resume_backends` runs between that read and the check. Without it the backend was closed with the end of the
response in its socket, and the client got a reset.

One pass over HTTP/1.1 parses without a read: a response that waited behind an
interim head can fill the buffer from its start (`H1ReadTarget::Parse`). It may
leave some room, since the parser keeps nothing of the `HTTP/1.1 ` in front of a
head. No write makes that room, so the pass asks for the next read itself
(`ConnectionH1::handle_read`).

Pinned by `a_backend_reads_on_behind_what_a_drain_wrote`,
`settings_do_not_cut_the_response_of_a_backend_that_hung_up`,
`an_h2_backend_that_closed_is_kept_for_the_frames_that_wait_for_room`,
`an_h2_backend_that_sozu_drops_does_not_wait_for_room` and
`a_head_that_fits_without_its_version_is_delivered_behind_an_interim_head`
(`mod.rs`), by
`a_connection_whose_h2_backend_closed_is_never_reused` (`router.rs`), and end to
end by `test_a_download_goes_on_while_its_worker_stops`
(`crates/testing/e2e/src/tests/h2_drain_tests.rs`) and
`test_a_late_client_gets_the_response_of_an_h2_backend_that_left`
(`crates/testing/e2e/src/tests/session_end_tests.rs`).

---

## 6. `shrink_trailing_recycle` (mod.rs)

```rust
pub fn shrink_trailing_recycle(&mut self) {
    while self.streams.last().is_some_and(|s| s.state == StreamState::Recycle) {
        self.streams.pop();
    }
}
```

### 6.1 When it runs

Called from `Context::create_stream` after a `Recycle` slot is reused, guarded
by a ratio threshold so we don't thrash on every request (the `h2_stream_shrink_ratio` test at the
end of `Context::create_stream`, `mod.rs`):

```rust
if total > 1 && active > 0 && total > active * self.h2_stream_shrink_ratio {
    self.shrink_trailing_recycle();
}
```

The default ratio is 2 (`h2.rs`, `DEFAULT_STREAM_SHRINK_RATIO`),
overrideable per listener via `H2ConnectionConfig::stream_shrink_ratio`
(`h2.rs`). In short: if more than `2×active` slots are held, trim trailing
`Recycle` entries.

### 6.2 What it pops

Only **trailing** `Recycle` slots. Interior `Recycle` slots are kept so that
live `GlobalStreamId` values in the middle of the `Vec` stay stable. This means:

- A `gid` in the middle of the `Vec` keeps its index across a shrink, regardless
  of whether the `Vec` shrinks or not.
- A `gid` **past the new length** after shrink becomes invalid — any cache
  (notably `expect_write` / `expect_read`) that holds such a `gid` will panic on
  its next dereference.

### 6.3 Why it matters for `GlobalStreamId` validity

Together with §5: a `gid` that was valid when written into
`expect_write`/`expect_read` can silently turn into a dangling index. The
defence is the invalidation discipline in §5.4 — combined with the invariant
that an entry cached for a specific `gid` must be cleared _before_ that `gid`'s
slot can be popped.

### 6.4 The end-of-pass release (`Context::release_idle_slots`)

`shrink_trailing_recycle` runs only when a stream is created. A connection
that opened many streams and then opens no other never reached it: every slot
stayed, `Recycle`, with its two pool buffers, until the session closed. Five
connections that had each opened `h2_max_concurrent_streams` (100) streams and
reset them held the default pool of 1000 buffers with no stream open, and the
worker, whose accept gate needs two free buffers, accepted no client for as
long as they stayed connected.

`Mux::ready` and `Mux::timeout` therefore end with `Mux::release_idle_slots`
(`mod.rs`), after `Mux::ready_inner` / `Mux::timeout_inner` returned and
`Mux::reschedule` ran, when nothing on the stack holds a `GlobalStreamId` any
more. It pops trailing `Recycle` slots while the session holds more than it
keeps:

- **What it keeps.** `max(active, 1) * h2_stream_shrink_ratio` slots, the
  bound `Context::create_stream` shrinks to, with one stream counted when none
  is open: a connection that sends its requests one after the other keeps
  reusing a slot instead of rebuilding one, and an idle connection holds
  `h2_stream_shrink_ratio` slots (two by default, four buffers).
- **What it never pops.** A slot that is not `Recycle`; a slot below one that
  is not `Recycle` (only the trailing run goes, so every surviving
  `GlobalStreamId` keeps its index, as in §6.2); and a slot at or below the
  highest one a connection of the session still names. That last bound is
  `Connection::slots_named` (`connection.rs`) over the frontend and every
  backend: the one stream of an H1 connection, and for an H2 connection the
  wire map and the cached `expect_read` / `expect_write` of its stream table
  (`H2StreamTable::slots_named`, `h2_stream_table.rs`). §4.3 invariant 2 lets
  a wire-map entry outlive the recycling of its slot, briefly in a teardown
  pass and for the whole of an error-GOAWAY linger
  (`Mux::release_streams_and_backends_for_error_linger` recycles the open
  streams and leaves the map to the close), and the lingering passes go
  through `Mux::ready` like any other. Pinned by
  `a_recycled_slot_a_stream_table_still_names_is_never_released` (`mod.rs`).
- **What it costs.** `Context::has_idle_slots` first: two comparisons, false
  whenever the last slot is not recycled or the session holds no more than
  `h2_stream_shrink_ratio` slots, which is every pass that recycles nothing
  and every HTTP/1.1 session. Only then are the connections asked what they
  name and the open streams counted, both linear in the slots of the session.
  A connection whose load comes in bursts rebuilds the slots it released at
  the next burst (`Stream::new`, `stream.rs`: two pool checkouts and the
  stream's own state); raising `h2_stream_shrink_ratio` keeps more of them.

`pending_links` may still hold the index of a popped slot, for a stream reset
between its queueing and the routing pass: that pass reads it through
`Vec::get` and skips it (the `pending_links` loop of `Mux::ready_inner`).

The other half of the same fix is in `crates/proto/src/admission/sessions.rs`: buffers
returning to the pool close no session, so nothing reopened an accept gate the pool had
closed. `SessionManager::reopen_accept_gate` does, every turn of the run
loop (`doc/lifetime_of_a_session.md` §3.3).

---

## 7. Timeouts

There are four timer surfaces, fired by the proxy's central timer wheel and
funneled into `Mux::timeout` (`mod.rs`). Their `duration` is configured per
listener. All four are evaluated against the per-pass clock snapshot of §7.5,
not against a fresh `clock::now()`. The wheel can hand an entry over up to a
full tick minus a millisecond BEFORE its deadline, so `Mux::timeout`
re-validates every delivery and puts an early one back — §7.6.

### 7.1 Connection-level (frontend) idle timeout

- Tracker: `ConnectionH{1,2}.timeout_deadline`, the instant the core wants its
  embedder to call back at. The wheel handle is `Mux.timeouts.frontend` — see
  §7.7.
- Fired when: no traffic observed for `configured_frontend_timeout`
  (the `Mux::configured_frontend_timeout` field, `mod.rs`) while any stream is live, or the shorter `request_timeout`
  until the first `Link` transition (`Mux::ready_inner` switches the frontend
  to `configured_frontend_timeout` there).
- Reset: on meaningful activity — HEADERS for an existing stream, DATA bytes
  read, and a write-pass transmit that moved a stream's bytes — see
  `ConnectionH2::handle_headers_frame` (`h2.rs`), the `arm_timeout()` call in
  the DATA-payload arm of `ConnectionH2::poll_read_target` (`h2.rs`), and the
  `H2StreamId::Other` arm of `ConnectionH2::handle_write` (`h2.rs`). All three
  are by symbol, not line: the number the second would carry is one the
  `context.streams[global_stream_id]` dereference bullet in §5.2 used at the
  base revision, and the drift rule keys on the citation rather than on where
  it sits, so it cannot tell that collision from staleness. Do not convert them
  back. Control frames (PING, WINDOW_UPDATE, SETTINGS) deliberately do **not**
  reset it so a misbehaving peer cannot pin the session with keepalive noise —
  the comment block that opens `ConnectionH2::poll_read_target`, also by symbol
  rather than by line. That last part was prose only until
  sozu-proxy/sozu#1489: `ConnectionH2::write_streams` armed at pass entry and
  `writable()` reaches it on every proxying-state pass, so the pass that
  flushed a PING ACK reset the deadline the read side had just refused to
  reset. The write site is now per transmit and gated on the bytes, so an
  acknowledgement-only pass arms nothing.
- Handling: `Mux::timeout` inspects each stream's state (`Mux::timeout_inner`) and
  either writes a default 408/503/504 answer, forcefully terminates, or keeps
  draining. A whole response stays, also when the client has taken none of it:
  a client that pipelines may still be reading the one before, and a 504 used to
  take the place of the next one. Pinned by
  `a_whole_response_waits_for_a_client_that_takes_the_one_before` (`mod.rs`).
- An HTTP/2 frontend that has nothing to write and nothing to wait for closes with a
  GOAWAY(NO_ERROR) (`ConnectionH2::goaway_before_idle_close`, §8.1). When the
  timeout wrote something first, the 504 of a silent backend for example, the next
  one does it. A client with no room for the GOAWAY is closed at once, as one that
  stopped reading (below). One that takes a part of it, or the GOAWAY without the
  whole `close_notify`, has one more timeout for the rest, and another one each time
  that it takes some of it. The two are fewer than 100 octets, which bounds these
  timeouts, and one in which it takes nothing is the last. The linger has not begun
  then (`Connection::is_lingering`), so no pass is asked for, and the idle backends of
  the session stay until the client makes room, whose WRITABLE event brings the pass,
  or until the session closes. Pinned by
  `an_idle_http2_client_without_room_is_not_waited_for_twice` (`mod.rs`).
- The head of an H1 request has one deadline, and none of its bytes moves it
  (`ConnectionH1::awaits_head`, `h1.rs`). That of the first request is
  `request_timeout` after its client connected, or ended its TLS handshake: a
  PROXY protocol header and the look for an HTTP/2 preface take from that time
  (`MuxSetup::build`, `mod.rs`). That of a later one is `request_timeout` after
  its first byte (`ConnectionH1::arm_head_timeout`), or after the end of the
  response before it when it had started behind the request just answered;
  until then the connection is idle, and keeps the deadline armed when that
  response ended. Each read used to arm the timeout again, so a client sending
  a byte now and then kept its connection for as long as it liked.
  - Three things besides a byte of the head reach the code that arms a
    deadline, and none of them moves this one: a read that brings nothing, such
    as that of half a TLS record; the write pass that follows the end of a
    response, for `ConnectionH1::poll_write_target` arms the timeout only when
    the stream is not `Idle`; and the bytes of the request just answered, some of which can
    still be in the storage when the next one is parsed.
  - A whole head hands over to `configured_frontend_timeout` at the first `Link`
    of its request. A head that is not whole in time is answered 408
    (`client_timeout`), and its connection lingers, then closes.
  - The body is not concerned: each read of it arms the timeout.
- A client that stopped reading: keeping a session past this deadline for the
  output it still owes its client (the whole response of an H1 stream, the
  frames of an H2 connection, the records of a TLS one) goes through the
  `should_write` tail of `Mux::timeout_inner`, which offers that output again,
  then closes the session if the client took nothing since the deadline was
  armed (`Mux::client_stopped_reading`). Each expiry used to arm the next one
  instead, for as long as the client left its connection open.
  - What the client took is what the kernel took for it,
    `SocketHandler::bytes_sent` (`crates/runtime-mio/src/socket.rs`); `Mux::reschedule`
    notes it in `MuxTimeouts::frontend_mark` with each new deadline. The bytes a
    write accepts would not tell: rustls accepts up to 64 KiB that the kernel
    has refused. That deadline is the one of an idle client
    (`Connection::idle_deadline`, `connection.rs`), and no other: the one of a
    SETTINGS acknowledgement comes first and goes with it, and noted in its
    place it made Sōzu forget what the client had taken until then.
  - The attempt comes before the question, because a client may read too slowly
    to raise a WRITABLE edge within `front_timeout`: Linux raises one when a
    third of the send buffer is free, and takes bytes well before that.
  - What an H1 client sends behind a request that is whole, or was refused, is
    not activity (`ConnectionH1::reads_ahead`, `h1.rs`). It starts the
    next request and says nothing of the response in flight, so this deadline
    stays where it is. The backend's does too: the backend is not woken, for
    its `writable` would arm it. Handled as the rest of the request, a single
    byte cleared this deadline for good. A client that still sends the body of
    its request is active, whether it reads or not, and so is an H2 one that
    sends HEADERS or DATA.
  - The end of an H1 request clears this deadline
    (`ConnectionH1::handle_read`, `h1.rs`), because the backend usually owes the
    next byte. It does not when the response came first, from a backend that did
    not wait for the body or from the 408 of a late head, and the client already
    holds it up: `Mux::bound_client_that_holds_output` then arms the deadline
    again as the pass ends.
  - An H2 stream whose client granted no window is not concerned: nothing is
    pending on the connection, and the guards of §7.2 bound it.
- Access-log discriminator: before each `set_default_answer` or
  `forcefully_terminate_answer`, the arm sets
  `stream.context.access_log_message` to a stable token, which
  `Stream::generate_access_log` (`stream.rs`) logs instead of the message of
  its caller (`H1::Complete`, `H2::Complete`, `session close`), and which
  `HttpContext::reset` clears for the next request: `client_timeout` for the H1
  `Idle` 408 arm (mux H2 `Idle` is silently ignored, not a timeout from the
  operator's view), and `client_timeout_during_response` for both the `Linked`
  504 arm and the `Linked` `forcefully_terminate_answer(InternalError)` arm. The
  503 arm in `StreamState::Link` (no backend resolved yet) is not a timeout and
  leaves `access_log_message = None`. See `doc/configure.md` § "Access-log
  `message` field on timeout" for the full vocabulary.
- Silent close (sozu-proxy/sozu#767): a `RedirectPolicy::SilentClose`
  frontend makes `Router::route_from_request` (`router.rs`) answer
  `RetrieveClusterError::SilentClose` before any other policy, and the
  routing-error arm of the link loop in `Mux::ready_inner` (`mod.rs`) calls
  `silent_close_answer` (`answers.rs`). It ends the response through
  `forcefully_terminate_answer(Cancel)` with nothing queued — an H2 frontend
  resets that stream alone, an H1 frontend closes without writing — and emits
  the access log itself, status 444 and message `silent_close`, then resets
  the stream's metrics. It is not left to a later emission site: `Mux::close`
  would log the response in error as a failed request (`http.errors`). The
  reset metrics are what `Mux::close` and
  `ConnectionH2::try_recycle_server_stream` read as "already logged". Pinned
  by `a_silent_close_writes_nothing_and_logs_444_silent_close` (`answers.rs`)
  and `a_silent_close_frontend_refuses_without_an_answer_bound_or_clusterless`
  (`router.rs`).

### 7.2 Per-stream reap guards (slow-multiplex + window-stall)

Two independent per-stream deadlines, both from
`ConnectionH2.stream_idle_timeout` and reaped by
`ConnectionH2::judge_streams` (`h2.rs`), which unions them
(deduped) in `H2StreamTable::collect_timed_out`
(`h2_stream_table.rs`). Both deadlines are compared against `ConnectionH2.now` (§7.5):

- **Bidirectional-silence guard** — `H2StreamTable.stream_last_activity_at:
  BTreeMap<StreamId, Instant>`. Refreshed on every non-empty inbound DATA frame,
  on HEADERS for an existing stream (trailers), and on outbound bytes written.
  Catches a stream making no forward progress in either direction
  (slow-multiplex Slowloris: DATA or HEADERS on one stream reset the
  connection-level timer for all of them, so without this per-stream guard a peer
  could hold `max_concurrent_streams` slots by keeping one stream active).
  - Its deadline is longer when the listener leaves
    `h2_stream_idle_timeout_seconds` unset. The clock of this guard runs from the
    request, and that of the backend (§7.3) from the end of its dial, so
    `stream_idle_timeout`, which is `max(30, back_timeout)` then, came first and
    reset a stream whose backend was in time. `default_idle_deadline` (`mod.rs`)
    is `back_timeout`, plus `connect_timeout` and a tick of the wheel for each of
    the attempts that the cluster allows, `front_timeout` at most, plus a second:
    46.5 s with the defaults. `Mux::ready_inner` gives it to the stream at each
    link, once the router knows the cluster, through
    `ConnectionH2::set_idle_deadline` (`h2.rs`); `H2StreamTable::set_idle_grace`
    (`h2_stream_table.rs`) keeps what it has over `stream_idle_timeout`, which is
    never negative. It belongs to the stream: a cluster with many attempts does
    not keep the streams of another one that share the connection.
  - A deadline that is set applies as it is, and the dials take from it, even
    when it is the value of the default. `MuxSetup::http2` (`mod.rs`) reads which
    one it is when it reads the deadline, into `ConnectionH2::idle_covers_dials`:
    a patch of the listener is for its next connections.
  - A dial that the budget of attempts does not count
    (`ConnectionH2::relink_excess_streams`, `h2.rs`), one that follows a
    backend which had used part of its `back_timeout`, or dials longer than
    `front_timeout` are not covered: no backend can move the bound of a client
    that sends and gets nothing.
- **Outbound-flow-control-stall guard** — its deadline is `stream_idle_timeout`,
  without the time of the dials: the peer that keeps its window shut is the only
  one late. The last byte of a silent stream is no later than its stall, and the
  silence guard wins a tie. So with a deadline
  that is set, it ends as `H2::IdleTimeout`; with the default one, the stall comes
  first and it ends as `H2::WindowStall`, unless its last byte is older than the
  stall by more than the time of the dials. Tracker: `H2StreamTable.stream_fc_stalled_since:
  BTreeMap<StreamId, Instant>`, paired with
  `H2StreamTable.stream_fc_stalled_progress: BTreeMap<StreamId, usize>` (the
  cumulative-stall budget). Armed (in `ConnectionH2::poll_write_target`) whenever a stream holds
  sendable buffered data it cannot send because its effective send window
  `min(stream window, connection.window)` is exhausted (the stream window is
  this connection's leg: `Stream::front_window` on a frontend connection,
  `Stream::back_window` on a backend one). This is
  **bidirectional**: the buffered data is the **response** on a `Position::Server`
  (frontend) connection and the **request upload** on a `Position::Client`
  (backend) connection — so a slot pinned by a stalled upload to a slow H2 backend
  is reaped too (a legitimately slow upload to a window-shut backend is then
  cancelled and returned to the client as a `502` via `end_stream_decision`; size
  `h2_stream_idle_timeout_seconds` accordingly). It is **never** refreshed by
  inbound DATA/HEADERS, so a peer keeping the silence guard warm with an inbound
  1-byte DATA drip cannot keep it alive. The deadline clears only on a genuinely
  open window OR once `stream_fc_stalled_progress` reaches `FC_STALL_CLEAR_FLOOR`
  (16 KiB = one max DATA frame). A `WINDOW_UPDATE(+1)` drip that trickles ~1 byte
  per idle period — on the main write loop **and** on the socket-backpressure
  resume path (the `resume_bytes > 0` block of `H2WritePhase::Resume` in
  `ConnectionH2::poll_write_target`, `h2.rs`) — therefore never reaches the floor, so the deadline
  ages out and the stream is reaped (the HTTP/2 window-stall / `WINDOW_UPDATE`-drip
  vector is closed). The progress accumulator is kept in lockstep with
  `stream_fc_stalled_since` at every arm/clear/evict site.

- Action (both): queue `RST_STREAM(CANCEL)` via `enqueue_rst`. Behind a complete
  response the code is NO_ERROR, on a frontend stream: its client only never
  ended its request (RFC 9113 §8.1). Once the client ended it too, nothing is
  queued: the stream is closed, and the end of the response waits for the socket
  (§5.1). Pinned by `an_idle_answered_request_is_reset_without_error` and
  `an_idle_stream_that_both_sides_ended_is_not_reset` (`h2.rs`). Then remove the wire-id
  mapping, mark the stream `Recycle` (on `Position::Server`; the `Position::Client`
  reap is finalized through the linked frontend's `end_stream`), notify the linked
  endpoint. The access-log reason discriminates them — `"H2::IdleTimeout"` vs
  `"H2::WindowStall"` — and is emitted once, frontend-side.
- **Read before judging.** A worker that was held up may have the DATA or the
  WINDOW_UPDATE of a late stream unread, or the answer of its backend. The first pass
  that finds one late begins a read (`ConnectionH2::late_read`). `Mux::ready_inner`
  goes on until no socket has work: DATA has put the deadline off by then, and so has
  the write that a window allows. `Mux::judge_late_streams` then asks every connection
  that carries a stream for one more read, since its event may be later in the batch,
  and cancels what is still late once there is nothing left again. All of it is in the
  pass that found the stream late. Such a read has no event behind it, so it restarts
  the timer of its connection only if it brings bytes (`reads_without_event`): the
  `back_timeout` of a silent backend goes on. It is a read and not a `peek`, which would
  take the error of a reset and make a cut response look whole.
  `ConnectionH2::stream_read_grace` bounds that read for a connection whose peer never
  stops sending or whose reads are paused, from that first
  pass on; at 0 the stream is judged at once. A frontend
  publishes the end of that time through `ConnectionH2::poll_timeout`, since a client
  whose reads are paused gives no pass; `Mux::timeout_inner` judges then, without
  touching the idle timer. A backend connection publishes none, as for its
  SETTINGS. Pinned by `a_client_is_read_before_its_streams_are_reset` and the five
  tests that follow it (`mod.rs`).
- Run from the top of every `readable()` call **and** from the connection-level
  `MuxState::timeout`, so a fully-silent peer — which never triggers a read
  event — still has its window-stalled stream reaped; the timeout path consults
  `ConnectionH2::has_pending_control_write` and sets `should_write` so the queued
  RST_STREAM is flushed to the peer before close (`has_pending_write`
  intentionally ignores `pending_rst_streams` because it gates connection close).
- **Does** go through `enqueue_rst` (dedupe, pending-queue bound, `WRITABLE`
  arming — security review LISA-001; see §8.2) and feeds
  `total_rst_streams_queued`, but as `RstOrigin::Local`: the reap is Sōzu's
  decision, so `account_emitted_rst` does not charge it to the peer's
  MadeYouReset count.
- All four per-stream maps (`stream_last_activity_at`, `idle_grace`,
  `stream_fc_stalled_since`, `stream_fc_stalled_progress`) are evicted in
  `remove_dead_stream` (with `debug_assert`s guarding against a leaked entry).
- Observability: `cancel_timed_out_streams` returns
  `h2.streams.reaped.{idle_timeout,window_stall}` per guard as `MetricEvent`s
  the shell records, plus `h2.streams.reaped.stall_budget` (a subset of
  `window_stall`) when the reaped stream had dribbled progress below the floor.
  `a_response_that_waits_for_a_dripping_client_is_reset` (`mod.rs`) pins which
  guard reaps, and what each counts.

### 7.3 Backend timeout

- Tracker: the backend connection's own `timeout_deadline`, reflected onto the
  wheel by the handle under `back_token` in `Mux.timeouts.backends` (§7.7).
- Armed with `configured_connect_timeout` when the connection is built
  (`Connection::new_h1_client`, `Connection::new_h2_client`), and set to
  `configured_backend_timeout` after successful connect
  (`Connection::set_timeout_duration`, called from `Mux::ready_inner`). An H2
  client therefore waits for the dials, then for that time. The default deadline
  of its silent stream (§7.2) covers both, so that this timer answers first,
  with a 504.
- A connection still `BackendStatus::Connecting` when it fires timed out on
  `connect_timeout`: no byte of any request reached the backend. The
  backend-token branch of `Mux::timeout_inner` flags its readiness `ERROR`, as
  the kernel flags a refused dial, and returns; `Mux::needs_ready_pass`
  makes `Worker::timeout` run `ready` (`ProxySession::needs_ready_pass`), whose
  dead-backend branch counts the failure (`failures`, `retry_policy`,
  `backend.down`), records the address in each stream's
  `Stream::tried_backends`, and closes the connection, so its streams are
  re-linked through `EndStreamAction::Reconnect` (sozu-proxy/sozu#1800). The
  same branch takes a dial whose WRITABLE edge carries an `SO_ERROR`; a
  WRITABLE on a socket `getpeername(2)` still reports `ENOTCONN` for is one
  sozu raised itself, and is dropped until the kernel's completion edge.
  A first event that carries bytes and the close of the backend, with no error,
  is a dial that succeeded (`answered_and_closed_while_connecting`): the backend
  took the connection and answered at once, as one that refuses work does. The
  same first event without a byte is a failed dial.
  `Router::plan_connect` bounds the re-links with the cluster's
  `max_connection_attempts` and answers 503 once they are spent. The
  pending-links loop of `Mux::ready_inner` sets the frontend's nominal timeout
  only on a request's first link (`stream.attempts == 0`), so the frontend
  deadline bounds the whole failover; when it fires first, the `Linked` arm of
  the frontend-token branch answers 504 (`client_timeout_during_response`), and
  a stream still `Link` gets the `Link` arm's 503. That bound holds for an H1
  frontend only. An H2 frontend's timer is the connection's: the first link of
  any new stream (a fresh or recycled `Stream` has `attempts == 0`) and the
  connection's ordinary frame activity (`ConnectionH2::arm_timeout`) re-arm it,
  so on a busy H2 connection a failover is bounded only by
  `max_connection_attempts × connect_timeout`.
- Fired by: timer wheel → `Mux::timeout` with the backend token.
- Action: on an established connection, for each stream linked to that backend, either send 504, or forcefully
  terminate, or keep draining — see the backend-token branch of `Mux::timeout_inner`. The
  timeout is re-armed there if the session stays alive to avoid the "immortal zombie"
  state. A backend that waits for its client is not late: a response already
  received, or the tunnel behind a 101 (§7.7), is left to the frontend timeout.
  A client that has every one of these responses whole, and was still sending
  the requests, gets nothing: an HTTP/1.1 session closes, and an HTTP/2 one goes
  on with its other streams, which its own timer bounds. Pinned by
  `a_backend_timeout_behind_a_whole_response_leaves_the_other_streams_alone`
  (`mod.rs`).
- An HTTP/2 backend is told with RST_STREAM(CANCEL), which `ConnectionH2::end_stream`
  (`h2.rs`) queues. Its socket has room and no event will say so again:
  `Mux::has_backend_to_write` has `Mux::needs_ready_pass` ask for the pass that
  writes it, whichever timer ended the request (§7.1, §7.2). That pass moves no
  deadline. Pinned by `a_timer_that_ends_a_request_tells_its_http2_backend_at_once`
  and `a_request_that_a_timer_ends_leaves_the_others_alone` (`mod.rs`).
- Access-log discriminator: the "response not started" arm sets
  `stream.context.access_log_message = Some("backend_timeout")`; the "response
  in progress" `forcefully_terminate_answer(InternalError)` arm sets it to
  `Some("backend_response_timeout")`. Both tokens map the same
  `Mux::timeout_inner` branch onto stable, HAProxy-aligned strings on the
  access-log `message` field — see `doc/configure.md` § "Access-log `message`
  field on timeout".

### 7.4 Interaction order on a loaded connection

1. `readable()` entry runs `judge_streams` first, inside
   `ConnectionH2::poll_read_target` (§7.2). A late stream is reset at the end of that
   pass, once the sockets are empty. It comes before the timer of a
   backend that is due at the same time, and `Mux::timeout_inner` runs it before
   the 504 of the frontend timer too: a stream past its deadline is reset, not
   answered.
2. Then that same call looks at the SETTINGS ACK deadline. The first pass that
   finds it passed only opens one second in which to read what already waited
   in the socket (`H2Shell::read_before_settings_ack_timeout`, `h2.rs`, which
   `H2Shell::readable_inner` calls first). Past that second, the call fires
   `goaway(SettingsTimeout)` before any read is offered.
3. Then `ConnectionH2::handle_read` consumes the frame / payload. A read that
   finds the socket empty while the ACK is overdue fires the same GOAWAY
   (`ConnectionH2::input_ran_out`).
4. `writable()` mirrors this check, via `flush_pending_control_frames`
   (`ConnectionH2::flush_pending_control_frames`, `h2.rs`), and
   `H2Shell::writable_inner` opens that second first. So does the frontend
   timer, which then asks for a pass (`Mux::needs_ready_pass`) and leaves the
   idle deadline as it is: one that passes during that second waits for its end.
5. If the frontend timer fires while streams are linked, the timeout logic in
   `Mux::timeout` (`mod.rs`) decides per-stream; backend timer fires independently.
6. Loop budget (`MAX_LOOP_ITERATIONS = 10_000`, `mod.rs`) is a hard backstop
   in `Mux::ready_inner`, whose `counter` is declared above BOTH of its loops,
   so the budget is shared across every outer iteration of one `ready()` call.
   A call that reaches it after moving at least one stream byte per
   budgeted iteration (`progressed_through_loop_budget`: `Context::stream_bytes_moved`
   moved that far since the call began, so a spin that trickles a few bytes
   still takes the spin path; stream bytes any
   connection's write accepted, client or backend, and the H2 DATA frames
   read from either; H2 control frames
   excluded) is a transfer whose peers keep up, not a spin: it yields. The
   frames read count on their own because the rest of an upload that is
   already answered is read and dropped, two iterations a frame, and moves
   nothing out: a client that sent it in thousands of small frames had its
   connection closed, with every other stream on it. The call
   breaks out with every readiness bit left as it is, sets
   `Context::loop_budget_yielded`, counts `http.mux.loop_budget_yield`, and
   returns `Continue`. The session reports the flag through
   `ProxySession::yielded`; `Worker::ready` and `Worker::timeout` queue it,
   the next poll does not block, and `Worker::resume_yielded_sessions` runs
   `ready` again after that poll's events, with no new readiness merged in.
   No epoll edge would come back for work the pass left, and the worker
   serves every other descriptor between two budgets. Closing there instead
   cut a fast transfer at a random offset with a clean close in the middle
   of a `Content-Length` body, download or upload, once both peers kept up
   for the whole budget in one call (about 160 MiB with 16 KiB buffers)
   ([#1906](https://github.com/sozu-proxy/sozu/issues/1906)). A session
   resumed on a turn where it also receives events gets one `ready` call more
   than those events alone would give it. Only a call that moved nothing
   takes the
   `http.infinite_loop.error` path below.
   A frontend HUP never counts as work against it: the inner loop closes the
   session on one once no output is left to flush and no exchange is in
   flight (`Mux::frontend_exchange_in_flight`). A lingering frontend (§8.4)
   is in flight until its drain reads the client's EOF, as unread input, so
   its last bytes are drained first. Its exit check counts only frontend
   READABLE, WRITABLE and ERROR interest; a full hang-up (ERROR or
   WRITE_CLOSED) is never in flight, and closes the session at once. A
   backend is work (`Connection::has_loop_work`) for READABLE or WRITABLE,
   and for a HUP or ERROR the dead-backend check has yet to act on: sozu
   raises HUP itself during an iteration (`force_disconnect`, after an H2
   backend protocol error), after that iteration's check, and no socket
   event would bring the loop back to close the connection and answer the
   client. A dead backend the check keeps for the bytes it still has to
   deliver, or for the tunnel behind a 101 (`Connection::has_buffer_pressure`),
   is not work: it waits for the client to drain the stream buffer, which
   `Connection::try_resume_reading` signals (§5.6), or to take that 101 (§7.7).
   Counting its HUP spun the loop to the budget whenever a slow
   client downloaded a response its backend had already sent whole and
   closed ([#1819](https://github.com/sozu-proxy/sozu/issues/1819)). Reaching
   the budget is a bug: `Mux::wait_for_client_at_loop_limit` increments
   `http.infinite_loop.error` and logs a warning, then waits for the
   client's next writable event while output is queued for it. A second
   time with no byte written to the client since (`Context::client_bytes_out`,
   a session-wide count the per-stream metric resets do not touch) closes
   the session, as does nothing queued. Once the budget is spent, the outer
   loop re-enters the inner one at most once, for a stream that sweep just
   linked, and that iteration stops without counting the limit again.

Steps 1-4 all run inside one `readable()`/`writable()` call and therefore all
read the same `ConnectionH2.now` — see §7.5.

### 7.5 Clock sampling — one snapshot per pass

Every deadline above is evaluated against a snapshot, not against a fresh
`clock::now()`. **`Mux` is the only clock sampler in the mux.** The clock is the
worker's, `crates/proto/src/clock.rs`: the system's, unless a simulation gives the
time to its thread. `Mux` writes
`Context.now` (the `Context::now` field, `mod.rs`) at three points:

- once per **outer** `Mux::ready` pass (the top of `Mux::ready_inner`'s outer
  loop), so that the inner loop
  deliberately shares one instant — that is the property the snapshot exists
  for, not a claim about how long a sweep takes. `MAX_LOOP_ITERATIONS` is a
  count and bounds iterations, not wall clock, and `counter` (declared at the top of
  `Mux::ready_inner`) sits above both loops, so one `ready()` call can spend the whole budget
  under a single snapshot;
- at the top of `Mux::timeout_inner` (`mod.rs`);
- at the top of `Mux::shutting_down_inner` (`mod.rs`), which runs outside
  `ready()` entirely. That line is load-bearing, not belt-and-braces:
  `drive_frontend_shutdown_io` (`mod.rs`) always reaches `readable()` for
  an H2 frontend — `force_h2_read` is unconditionally true, so the early
  return above it cannot fire — and `readable` mirrors `context.now` into
  `ConnectionH2::now` before the forced-close check runs. Drop it and a
  silent draining session propagates its last `ready()` snapshot forever.
  Pinned by `shutting_down_refreshes_the_snapshot_so_the_drain_budget_expires`.

The H2 core reads `ConnectionH2.now` (`h2.rs`), a mirror assigned from
`context.now` once per pass — `writable`, `cancel_timed_out_streams` and
`start_stream` carry `self.now = context.now;` at their top, and the read pass
carries it at the top of `poll_read_target`, which `readable` calls first, not
in `readable` itself (`h2.rs`, four sites) — from the `now` parameter of `graceful_goaway`
(`h2.rs`), and directly by `Mux::shutting_down`. It is a field rather than
a threaded parameter because the read sites are unreachable from a `context`:
`handle_ping_frame` takes no context at all, and the ten
`check_flood_or_return!` sites are spread across six frame handlers.
`H2FloodDetector` likewise takes `now` as a parameter
(`check_flood` and `maybe_reset_window`, `h2_flood_detector.rs`) and keeps
`window_start` (`h2_flood_detector.rs`) private, so nothing can advance the
rate window against a clock the connection is not reading.

**Consequence.** Every deadline armed or evaluated inside a pass is accurate to
within that pass, **in either direction**. The error is not one-sided, and the
asymmetry that produces it is architectural:

- An **arm** site runs at an arbitrary depth into its pass — the liveness
  refreshes in the DATA-payload arm of `ConnectionH2::poll_read_target` (`h2.rs`, by
  symbol for the collision the liveness `Reset:` bullet above records — do not
  convert it back) and in `ConnectionH2::handle_headers_frame` (`h2.rs`, HEADERS), the
  outbound-byte refreshes in the `H2WritePhase::Resume` branch of
  `ConnectionH2::poll_write_target` (`h2.rs`, by symbol because the `writable`
  lift moved another citation onto the number this one used to carry — do not
  convert it back) and at
  the `H2WritePhase::Flush` arm of `ConnectionH2::poll_write_target` (`h2.rs`), the `FcStallAction::Arm` branch of
  `ConnectionH2::poll_write_target` (`h2.rs`) — and stamps the
  snapshot taken at the START of that pass. The
  stored instant is therefore OLDER than the event it records.
- An **eval** site runs near the top of a pass: `judge_streams` is
  the first thing `readable` does (§7.4 step 1), and the SETTINGS-ACK check
  (in `ConnectionH2::poll_read_target` and in `ConnectionH2::flush_pending_control_frames`, `h2.rs`)
  is step 2.
- The measured age is therefore inflated by the arm site's depth, so a deadline
  can fire up to one pass **early** as well as one pass late. Worked against the
  strict `>` predicate in `H2StreamTable::collect_timed_out`: pass P has snapshot `T`;
  at real `T+Δ` a DATA frame stores `T`; pass Q has snapshot `T+deadline+δ` and
  computes `deadline+δ > deadline`, so it reaps — while true elapsed is
  `deadline+δ−Δ < deadline` whenever `Δ > δ`. At base both ends read the real
  clock and the comparison was exact. This is the cost of the snapshot, and it
  is bounded by one pass.

The flood window (`maybe_reset_window`, `h2_flood_detector.rs`) and the
RFC 9113 §5.1.2 back-pressure window
(`ConnectionH2::record_refusal_for_backpressure`) are the one asymmetric case,
and they
**fail closed**: `now` is
constant for the whole pass, so a window cannot decay part-way through one. A
burst arriving during a pass is weighed in full against the window that was open
when the pass started, where before the change a long pass could halve the
counters under the burst. The window BOUNDARY still carries the same one-pass
error in either direction as every other deadline.

Two readers deliberately do not take the snapshot. `SessionMetrics` reads the
worker's clock at each call — metrics want true elapsed time, not a quantised
one. `TimeoutContainer` and the thread-local timer wheel do too: they are the
embedder's timer, they live in the `Mux` adapter (§7.7), and no core touches
them. A core's `timeout_deadline` is stamped from the pass snapshot like every
other deadline here.

**The frontend RTT is sampled on the same discipline, at a different cadence.**
No core reaches a socket for it: `ConnectionH2::snapshot_rtts` asks its
`Endpoint` through `Endpoint::local_rtt`, and `H2Shell` — the owner of the
socket — answers through `ShellEndpoint`, which it builds around the endpoint
at each core call from disjoint borrows of its own fields. `H1Shell` does the
same for the access logs of `ConnectionH1::handle_write`. `H2Shell::local_rtt`
memoizes the answer through `memoized_rtt` (`crates/proto/src/protocol/mux/mod.rs`),
the one function every mux RTT read goes through. It differs from the clock in
three ways that matter when changing either:

- **Laziness.** `Context::now` is written before anything reads it. The RTT is
  read only when a stream is logged: the first `snapshot_rtts` of the
  connection takes the `getsockopt(TCP_INFO)` and stores it, every later one
  reuses it, and a connection that logs nothing reads nothing (issue #1590).
  Before that, `Mux::refresh_client_rtt` sampled at the top of every pass
  whether or not the pass logged, about five reads for the one an H2 request
  prints.
- **Cadence.** `Context::now` is refreshed once per *outer loop iteration* of
  `Mux::ready`; the RTT memo is never refreshed at all. It is one sample per
  connection, taken at the connection's first access log. Until the
  per-connection sample, `Mux::expire_client_rtt` forgot it at the top of every
  `ready`, `timeout_inner` and `shutting_down_inner` pass, so a keep-alive
  connection paid one read per request; that function is gone. The sample is
  not taken at `accept`: Linux already has a handshake RTT there (27–34 µs on
  loopback straight out of `accept`, measured), so it would be valid, but a
  lazy read is free on a connection that never logs.
- **Visibility.** A stale clock snapshot costs at most a one-pass deadline
  error, discussed above. The RTT sample is *published*: it lands in the
  access log's `client_rtt` cell, so every stream of one connection reports
  one identical number, the frontend SRTT when the connection's first stream
  was logged. Issue #1339 question 11 made that value per pass, #1590 made it
  lazy, and the per-connection sample made it per connection —
  `doc/configure.md` states it for operators and `doc/h2_mux_internals.md`
  carries the syscall measurements.

Pinned by `snapshot_rtts_samples_the_frontend_once_per_connection`,
`a_pass_that_logs_nothing_reads_no_tcp_info` and
`streams_reaped_in_one_pass_log_one_present_client_rtt` (`h2.rs`), by
`a_mux_pass_keeps_the_connection_sample_and_reads_none_without_a_log` and
`mux_close_reads_the_frontend_rtt_only_for_a_stream_it_logs` (`mod.rs`), and by
`keep_alive_requests_read_tcp_info_once_per_connection` (`h1.rs`).
`server_rtt` is memoized the same way, on the backend `Connection`:
`Endpoint::peer_rtt` answers through `Connection::rtt`, which samples the
backend socket at the first response logged through it and keeps that value
for the connection's life, keep-alive pool reuse included. The two cells of a
log line therefore come from two different instants, each the first access log
of its own connection.

### 7.6 Early wheel delivery, re-validation, and why the two are one operation

The wheel behind all four surfaces above is duration-based and rounds a
requested delay to the NEAREST tick (`timer.rs` `duration_to_tick`:
`(elapsed_ms + tick_ms / 2) / tick_ms`), then `poll` recomputes `current_tick`
from the worker's clock and fires everything whose tick has come. An entry armed
for deadline `D` lands in tick `round(D / tick)` and is delivered by the first
poll at or after `tick * round(D / tick) - tick/2`, and the delivery CONSUMES
the slab entry either way. Every consumer must read a wakeup as "my entry is
gone", never as "my deadline has arrived".
`timer::test::test_timeout_fires_up_to_half_a_tick_early` is the wheel-level
statement of the grid half of that property.

**The earliness bound is a full tick minus a millisecond, not half a tick.** It
is `(D_ms + tick_ms/2) mod tick_ms`, spanning `[0, 99]` ms at the worker's
default 100 ms tick. The `<= 50 ms` half is unconditional: `next_poll_date`
returns the grid point `start + tick_ms * tick`, so a loop that sleeps until it
wakes on the grid. The further `<= 49 ms` needs the loop to poll inside
`[100T - 50, 100T)`, which it reaches through another session's earlier wheel
entry plus loop latency, or through the `Token(1)` arm — both ordinary. Reason
with 99 ms.

The same bound applies identically on the backend branch. It does NOT apply to
`Mux::shutting_down`, which `shut_down_sessions()` drives directly and which
compares `context.now` against `drain.started_at` rather than consuming a wheel
delivery.

`Mux::timeout` used to take every delivery at face value, so a 60 s
`front_timeout` could close a live session at 59.901 s. It now re-validates:
`TimeoutContainer` records the absolute instant each armed entry is meant to
fire at (`TimeoutContainer::deadline()`, the mirror of the wheel entry the
wheel itself does not keep) and `consume_timer_entry` in `mod.rs` is the single
gate both the frontend and the backend branch pass through.

That gate does three things, in order, and **they are one operation**:

1. mark the entry consumed (`TimeoutContainer::triggered`) — the wheel has
   already handed it over and the container must not try to cancel it later;
2. compare the deadline captured BEFORE step 1 against the pass's clock
   snapshot (§7.5);
3. on an early delivery, put the entry back **at the same absolute deadline**
   (`TimeoutContainer::set_at`), then return `StateResult::Continue` without
   running the timeout body.

Step 3 is the counter-intuitive one, and it is why re-validation is never
shipped on its own:

- re-arming with `set` instead of `set_at` would push the deadline out by a
  fresh full duration, so an entry delivered a few tens of milliseconds before
  a 60 s timeout would next fire at ~120 s — silently doubling the operator's
  configured timeout;
- **not re-arming at all is a lost wakeup.** The wheel entry is already gone.
  Rejecting the firing without putting it back leaves the session with no timer,
  and nothing else arms one. That is exactly the bug fixed for the UDP shell in
  `UdpManager::handle_timeout` (`crates/proto/src/protocol/udp/manager.rs`), where
  `reschedule` emitted `ArmTimer` only when the minimum deadline had MOVED, and
  the fix was clearing `armed_deadline` on entry — consume-then-reschedule.

When the re-validation above first landed, the mux could not have the UDP bug
at all: `TimeoutContainer` had no memoization — `set` / `reset` unconditionally
cancelled and re-armed, and every `StateResult::Continue` exit from
`Mux::timeout` re-armed. The hazard belonged to any design that ADDED
memoization on top, which is why the re-validation had to land first.

**That design is now here** (§7.7): `Mux::sync_timeout` touches the wheel only
when what a handle holds differs from what its core wants. What keeps that safe
is the rule this section exists for — the firing handler clears what it believes
the wheel holds before anything reschedules. `Mux::consume_timer_entry` does it
by calling `TimeoutContainer::triggered`, which clears the handle's deadline;
`UdpManager::handle_timeout` does it by setting `armed_deadline = None`. Whoever
moves either must move all three steps together.

A firing for a core that wants no timer fails **open** and is reported due.
That is the behaviour of every release before the re-validation existed, and it
keeps a session whose deadline was dropped somewhere from becoming immortal.

### 7.7 Who owns the timer: cores publish, the adapter arms

No H1/H2 core owns a `TimeoutContainer` any more, and neither `h1.rs` nor
`h2.rs` references `crate::timer` at all. Each core carries two plain fields —
`timeout_duration` (configured) and `timeout_deadline: Option<Instant>` (the
instant it wants `timeout()` called at) — and publishes the second through
`poll_timeout()`. `Connection::{arm_timeout, clear_timeout,
set_timeout_duration}` are the whole write surface, and they replace the old
`timeout_container().{reset, cancel, set, set_duration}` one for one.

The `Mux` adapter owns every wheel handle, in `Mux.timeouts: MuxTimeouts` — a
`frontend` field for the frontend token, whose key never changes, plus one
`backends` entry per connection in `router.backends`, held in an
`InlineTokenMap` whose lowest-token entry is inline, so the usual session keeps
both handles without allocating (#1613). This is the only place in the mux that talks to the timer
wheel. `Mux::reschedule` walks the cores and calls `Mux::sync_timeout`, which
arms, re-arms or cancels an entry only when what the handle holds differs from
what the core wants, then drops handles for departed tokens (`retain`;
`TimeoutContainer::drop` cancels). This is the same shape as
`UdpManager::{poll_timeout, reschedule}` (`crates/proto/src/protocol/udp/manager.rs`),
which is the worked example the split is modelled on.

Three rules keep it honest, and each has a test that fails when it is dropped:

- **The reschedule is structural, not hand-placed.** `SessionState::{ready,
  timeout, shutting_down}` are thin wrappers around `*_inner` bodies whose only
  job is to run `reschedule` on the way out, so none of the dozen early
  `return`s inside them can skip it. `cancel_timeouts` calls it directly and
  `close` drops every backend handle and replaces the frontend's with an
  unarmed one.
- **Consume before you reschedule.** `Mux::consume_timer_entry` calls
  `TimeoutContainer::triggered` on entry, which clears the handle's deadline, so
  the memo reads "the wheel holds nothing" and re-arms even when the core's
  deadline has not moved. Without that clearing, an early delivery is memoized
  away and the session is left with no entry at all — the lost wakeup of §7.6,
  and the reason the stored deadline had to land before the memoized reschedule.
  Pinned by `an_early_wheel_delivery_leaves_a_live_entry_at_the_same_deadline`.
- **A real expiry clears the core's deadline.** The core asked to be called at
  `D` and has been; leaving `D` in place has `reschedule` re-arm an elapsed
  instant, which the wheel re-delivers on the next tick — a busy loop. Every
  branch that keeps the session alive re-arms explicitly with `arm_timeout`.
  Pinned by `a_real_expiry_clears_the_elapsed_deadline_instead_of_re_arming_it`
  and by the strict-advance `debug_assert!` in `SessionState::timeout`, carried
  over from `UdpManager::handle_timeout`.

Two `debug_assert`s come across from the UDP manager: that strict-advance guard,
and `Mux::debug_assert_timer_coherence` (the analogue of
`UdpManager::check_invariants` (6)) which checks, after every reschedule, that
each handle is armed iff its core wants a timer, holds exactly the core's
instant, and that no handle outlived its connection.

The WebSocket upgrade (`Pipe::from_mux`, `crates/proto/src/protocol/pipe.rs`, for
`ws` and `wss` alike) takes the frontend
and backend handles out of `Mux.timeouts` and hands them to `Pipe`, which is why
`sync_timeout` keeps each handle's `duration()` current through
`TimeoutContainer::retune` — `Pipe` re-arms from it.

Only a 101 answering a request that asked to switch reaches the upgrade. An
HTTP/1.1 request asks when its `Upgrade` offers a protocol other than h2c and
its `Connection` lists `upgrade` (RFC 9110 §7.8); a client's h2c upgrade is
stripped before forwarding, and a 101 whose own `Upgrade` lists h2c never
answers a request that asked. A 101 to a request that asked must also name,
in its `Upgrade`, at least one protocol and only protocols that request
offered (`HttpContext::upgrade_offer`). `HttpContext::on_response_headers`
(`crates/proto/src/protocol/kawa_h1/editor.rs`) fails the parse of any other 101, which
`ConnectionH1::handle_read` and `shared::end_stream_decision` answer 502, closing
that backend connection. The decision is made there because the 101 arm of
`ConnectionH1::handle_write` runs only once the 101 is written. The 502 is clean
because `ConnectionH1::poll_write_target` writes nothing of a response head that has
not finished parsing, which is also what keeps the early 1xx wake of
`ConnectionH1::handle_read` from writing a partial head. The 101 arm keeps a
`debug_assert!` on `HttpContext::upgrade_requested`, and in release marks the
stream closing and closes the connection rather than tunnel an unasked 101.
Without the check, a backend answering 101 to a plain request captured every
later request of the client connection, whatever its cluster.
`crates/proto/src/protocol/kawa_h1/LIFECYCLE.md` §2.4 has the predicate and its tests,
§2.5 the h2c strip.

The upgrade starts with the last byte of the 101, and over TLS with the last of
its records. The client may have no room for them yet. Until it has, the backend
is the other end of a tunnel to come (`kawa::response::holds_protocol_switch`)
and nothing takes it away: not its own close, which may follow what it says
behind its 101 (`Connection::has_buffer_pressure`), and neither its timeout nor
the client's (`Mux::timeout_inner`). The client's bounds the wait. Let go, that
backend left the client with a whole 101 and nobody behind it, and what it had
said was lost.

A timer can write that last byte too, since the kernel announces the room of a
socket once a third of its buffer is free and takes bytes well before that.
`Mux::timeout_inner` then answers `StateResult::Upgrade`, as `Mux::ready_inner`
does. The session begins its `Pipe` there (`HttpSession::timeout`,
`HttpsSession::timeout`) and asks to run at once (`ProxySession::needs_ready_pass`),
because no event announces again what the peers already sent. Pinned by
`the_backend_of_a_101_is_kept_until_the_client_has_it` and
`a_timer_that_ends_a_101_hands_over_what_came_behind_it`
(`crates/proto/src/protocol/mux/mod.rs`), by `a_timer_that_ends_a_101_begins_the_tunnel`
(`crates/proto/src/http.rs`, and its twin in `crates/proto/src/https.rs`), and by the
simulation `crates/testing/sim/tests/websocket_pipe_walk.rs`.

A drain, for a soft stop or for `sozu cluster close-sessions`, waits for that last
byte as for the end of any response, and the tunnel begins there although the
stream is marked closing: it ends under its own rule, at once or when the
listener's `drain_timeout_seconds` elapse (`SoftStopDrain::for_pipe`,
`crates/proto/src/lib.rs`). `ConnectionH1::handle_write` used to close behind the 101,
so a client that asked for its upgrade just before the soft stop never got the
time that the listener leaves it. The pass of the drain itself writes nothing of a
101 that waits for room (`Mux::drive_frontend_shutdown_io`), because it cannot
hand the tunnel over: the kernel refused that head, so it announces the room to
`Mux::ready`. Pinned by `a_soft_stop_waits_for_the_tunnel_of_an_upgrade_under_way`
(`crates/proto/src/protocol/mux/mod.rs`), by
`test_drain_keeps_a_websocket_session_upgraded_after_the_soft_stop`
(`crates/testing/e2e/src/tests/drain_tests.rs`) and by the same simulation.

A soft stop leaves an HTTP/1.1 client between two requests some time to send the next
one (`SoftStopDrain::for_http1`, `crates/proto/src/lib.rs`), and does not call
`Mux::shutting_down` before its end. It calls `Mux::announce_last_exchange`, which
moves no byte and ends nothing: it marks the stream closing while no head of its
response was read, and the connection with `ConnectionH1::closes_after_next`, which
`ConnectionH1::handle_write` gives to the next request once
`HttpContext::reset` made room for it. The stream alone would not do: marked behind
a head that left already, it closes a connection that announced nothing. Both set
`HttpContext::closes_after_grace` beside `closing`, so that a page of the operator says
that the connection closes: no other close changes that page. A client whose
first request is still to come has the time of §8.3 instead, and `sozu cluster
close-sessions` gives none. Pinned by
`a_request_of_a_stopping_worker_is_served_and_ends_its_connection`,
`a_response_begun_before_the_stop_leaves_its_client_one_more_request`
(`crates/proto/src/http.rs`) and
`a_soft_stop_ends_a_request_without_a_backend_at_the_deadline_of_its_client`
(`crates/proto/src/protocol/mux/mod.rs`).

A backend may answer its 101 before it took the whole request. The client uses the
new protocol once its request is sent, so the end of that request goes through the
pipe first (RFC 9110 §7.8). `inherited_bytes` (`crates/proto/src/protocol/pipe.rs`)
puts it in the buffer that the pipe takes: what the mux had parsed and that this
backend had no room for, as the mux would have written it, then the bytes that are
not parsed. The mux used to hand over these alone. The others were lost, and when
they filled the buffer the pipe had neither a byte for the backend nor room for the
client: its two sides woke each other for 100,000 turns, then the session closed.
Pinned by `a_pipe_goes_on_where_the_mux_was_in_the_request`,
`a_pipe_waits_for_room_behind_a_request_that_fills_its_buffer` (same file),
`a_tunnel_takes_the_rest_of_its_request_or_gives_its_backend_back`
(`crates/proto/src/protocol/mux/mod.rs`),
`test_upgrade_agreed_before_the_end_of_the_request_body` and its TLS twin
`test_upgrade_agreed_before_the_end_of_the_request_body_over_tls`
(`crates/testing/e2e/src/tests/h1_upgrade_request_body_tests.rs`).

The two parts make up what came, each byte once, wherever the body was cut: `kawa`
writes nothing of a body ahead of the client. `kawa::h1::parse`
(`crates/kawa/src/protocol/h1/parser/mod.rs`) used to write the line end of a chunk
once its data was complete, and to read the one of the client with the header of the
next chunk. A backend that agreed between the two chunks got both, an empty line
where it wanted a chunk size. Pinned by
`a_chunked_body_is_handed_over_from_any_byte` (`crates/kawa/tests/edge_cases.rs`)
and `test_upgrade_agreed_between_two_chunks_of_the_request_body` (same file as the
two tests above).

The upgrade also consumes the `Mux` without ever running `Mux::close`, so it owes
the backend accounting `Mux::close` would have settled. The connection it hands
to the `Pipe` is released by `Pipe::close` (`crates/proto/src/protocol/pipe.rs`): the
`active_connections` reservation selection took and the `backend.connections`,
`backend.pool.size` and `connections_per_backend` gauges `attach_dialed` raised.
Every other connection of the session is given back to the worker when it is at rest
(`Mux::rest_backends`), and released otherwise, by
`Mux::release_backend_connections_except` (`crates/proto/src/protocol/mux/mod.rs`),
called by `Pipe::from_mux` once it holds the bytes of both sides, with the upgrading
stream's backend token as the one it skips: it then runs `Mux::close_backend_connections`
and drains the ledger, because the mux does not outlive the upgrade to drain it
later. The skip is what keeps the pipe's connection from being released twice. When
its buffer cannot hold the end of the request (`UpgradeError::NoRoom`), no pipe
follows: nothing is skipped, and every connection is released. The skip has one cost:
an error of `Pipe::from_mux` after the release (an H2 frontend or backend,
a backend no longer `Connected`, an unknown registry slot) drops the kept
connection unreleased, since no `Pipe` takes it; none of these exits has a
known trigger. Pinned by
`closing_a_websocket_pipe_releases_its_backend_connection`,
`closing_a_websocket_pipe_twice_releases_its_connection_once`
(`crates/proto/src/protocol/pipe.rs`),
`a_websocket_upgrade_releases_the_pooled_connections_but_not_the_kept_one`
(`crates/proto/src/protocol/mux/mod.rs`), `websocket_sessions_each_release_their_own_backend_connection`
and `websocket_upgrade_releases_the_other_pooled_backend_connections`
(`crates/testing/e2e/src/tests/metrics_lifecycle_tests.rs`), plus their TLS twins
`websocket_sessions_over_tls_each_release_their_own_backend_connection` and
`websocket_upgrade_over_tls_releases_the_other_pooled_backend_connections`
(same file), which reach `HttpsSession::upgrade_mux` through a TLS client
instead of `HttpSession::upgrade_mux`.

One deliberate semantic shift comes with the split, and it is not literally "no
change": the old `TimeoutContainer::reset()` computed its deadline from a fresh
`Instant::now()` at the call site, whereas `arm_timeout(now)` computes it from
the pass snapshot (§7.5). A deadline therefore lands earlier by however long the
pass had been running when the re-arm ran — bounded by one pass, in the same
direction as every other deadline the snapshot governs, and required by
invariant 20. The wheel's own rounding (up to 99 ms, §7.6) dominates it.

---

## 8. Termination Paths

### 8.1 Graceful GOAWAY (double-GOAWAY per RFC 9113 §6.8)

Two GOAWAY frames in `ConnectionH2::graceful_goaway` (`h2.rs`):

1. **Initial GOAWAY** — send GOAWAY with `last_stream_id = 0x7FFFFFFF`
   (`STREAM_ID_MAX`, `h2.rs`); keep `READABLE` so in-flight request bodies
   can still arrive. Called first time from `Mux::shutting_down_inner`
   (`crates/proto/src/protocol/mux/mod.rs`). Draining flag set. A client whose
   SETTINGS are still to come (`ConnectionH2::awaits_client_settings`) gets the
   final GOAWAY instead, behind Sōzu's own SETTINGS, which a server sends before
   anything else (RFC 9113 §3.4). It names stream 0: no request was read, so
   the client may send every one of them again elsewhere. Alone, the advisory
   GOAWAY was the first frame of the connection, which is a connection error for
   the client. Pinned by
   `a_drain_greets_an_h2_client_before_it_says_goodbye` (`mod.rs`) and
   `test_a_drain_greets_a_client_before_it_says_goodbye`
   (`crates/testing/e2e/src/tests/h2_drain_tests.rs`).
2. **Final GOAWAY** — on the second invocation (draining already true), call
   `goaway(NoError)` (`ConnectionH2::goaway`, `h2.rs`) with the actual `highest_peer_stream_id`,
   remove `READABLE` interest (same function), transition to `H2State::GoAway`.
   Caller is `finalize_write` when all streams drain (`h2.rs`). On a connection
   to a backend that brings no write of its own: the last answer goes to the
   client. `ConnectionH2::remove_dead_stream` arms `WRITABLE` there, or a drained
   connection stays open until its backend closes it. Pinned by
   `a_drained_connection_to_a_backend_closes_behind_its_last_request`
   (`crates/proto/src/http.rs`). When the
   forced-close budget elapses first (§8.3), `Mux::shutting_down_inner` sends
   it through `ConnectionH2::goaway_before_forced_close` instead, which
   reports a stream whose opening block never completed as unprocessed
   (invariant 31). A connection already in `H2State::GoAway` or
   `H2State::Error` has sent (or failed to send) its final GOAWAY and gets no
   second one: when the resume of a stream parked by a stalled write retires
   the last stream of such a connection, `ConnectionH2::finalize_write` only
   re-arms WRITABLE for the close decision of the `H2State::GoAway` arm
   and does not call `graceful_goaway`. A second `goaway(NoError)` there
   would put another GOAWAY(NO_ERROR) on the wire after an error GOAWAY and
   mark the connection graceful, which hands its close the graceful linger
   budget below instead of the error one.

**An idle timeout sends the final GOAWAY alone.** `Mux::timeout_inner` queues it
through `ConnectionH2::goaway_before_idle_close`, with `NO_ERROR` and the same last
stream id as a forced close (invariant 31), and writes it at once. No advisory GOAWAY
comes first, unless a soft stop sent it: a request that crosses the final one has a
higher id, so the client may send it again elsewhere. Then the session lingers, but
for as short a time as behind an error, since no answer is owed, and keeps no backend
meanwhile. No socket event follows, so `Mux::needs_ready_pass` asks for the pass that
releases them (`Mux::has_unread_h2_linger`), as behind the GOAWAY(SETTINGS_TIMEOUT)
that a timer sends. A client whose preface or SETTINGS are still to come hears
nothing, since Sōzu's own SETTINGS did not leave. Nor does a client that hung up.
The connection used to end without a word, and a client that sent a request at that
moment could not tell whether it was served. Pinned by
`an_idle_http2_client_is_told_which_stream_was_the_last`,
`an_idle_http2_client_has_a_second_to_read_its_goaway`,
`a_linger_that_a_timer_starts_asks_for_a_pass_over_http2_alone` and
`an_idle_timeout_and_a_soft_stop_send_one_last_goaway` (`mod.rs`), by
`a_frontend_timeout_makes_the_peer_receive_a_tls_close_notify` (`h2.rs`), and end to
end by `test_h2_idle_client_is_told_before_the_close`
(`crates/testing/e2e/src/tests/h2_clock_tests.rs`).

`peer_gone_after_final_goaway` (`h2.rs`) guards against deadlock on a
peer-side hang-up after the final GOAWAY. A hang-up is `WRITE_CLOSED`
(`EPOLLHUP`, or `EPOLLERR`) or `ERROR` (`ConnectionH2::frontend_hung_up_while_draining`),
the two bits `Mux::frontend_exchange_in_flight` reads (§2.4), not the `HUP`
alone of a client's half-close: that client still reads, so the TLS records
still buffered are flushed, a close after the final GOAWAY lingers (the client's
EOF is already there, so the drain ends at once), and a draining connection
keeps its output queue, its parked stream and its control frames for it.
Until that linger reads, the READABLE event of a half-closed client stays
raised: it alone says that something is unread (`Connection::has_unread_input`),
and holds the session open against the HUP while a parked stream is written.
The drive of a soft stop (§8.3) calls `readable` behind the GOAWAY all the same,
and `ConnectionH2::poll_read_target` then withdraws the interest, not the event.
Pinned by `a_soft_stop_reads_what_a_half_closed_client_sent_behind_its_mistake`
(`mod.rs`).

**The close after a final GOAWAY lingers.** The client may still be
sending frames it wrote before it read the GOAWAY (RFC 9113 §6.8 lets it), and
reading stops at the GOAWAY; a close with those frames unread, or followed by
more, makes the kernel reset the connection and discard response bytes still
queued in the socket, the GOAWAY itself included. So when a `writable` pass
that began in `H2State::GoAway` decides `CloseSession`, and the client has not
hung up, `H2Shell::linger_instead_of_closing` stages the close the way §8.4
does for H1, through the same `Linger` state and `shared::drain_discard`:
`close_notify` first — when it is still pending the linger is
`Linger::Pending` and the next pass, whose state is `Error` by then, resumes
it — then `shutdown_write`, then the raw socket is read and dropped until the
client's EOF, the byte budget, or the deadline that `ConnectionH2::linger_budget`
picks from the reason of the GOAWAY (`ConnectionH2::graceful_goaway`, set by
`goaway_with_last_stream_id` and `goaway_before_idle_close`). At the end of a drain
they are `LINGER_MAX_BYTES` and the listener's `request_timeout`. After an error
code (a protocol violation, a flood) or an idle timeout the linger only has to
deliver the GOAWAY, so it is short: `shared::ERROR_GOAWAY_LINGER_MAX_BYTES` (256 KiB) and
`shared::ERROR_GOAWAY_LINGER_TIMEOUT` (1 s, or `request_timeout` when that is
shorter). Before sozu-proxy/sozu#1861 such a connection closed at once, and
the reset that close drew discarded the GOAWAY: a client flooding refused
streams read a prefix of its RST_STREAM frames, then `ECONNRESET`, never the
GOAWAY(ENHANCE_YOUR_CALM). One second is a few round trips even on a ~300 ms
path, all the drain needs once the GOAWAY and `close_notify` are in the
kernel; 256 KiB is Linux's default initial receive buffer
(`net.ipv4.tcp_rmem[1]`, 128 KiB — sozu sets no `SO_RCVBUF`, and autotuning
stops growing it once reading stops at the GOAWAY) plus as much again in
flight. An error GOAWAY can leave streams open, unlike the final GOAWAY of a
drain, which waits for the stream table to empty, and none of them
will be answered. So the pass that decides such a linger first releases
them, the order `ngx_http_v2_finalize_connection` follows. Decided means
`Linger::Pending` or `Linger::Draining` after a GOAWAY that is not graceful
(`Connection::lingers_after_error_goaway`), not draining alone: on TLS, a
GOAWAY that leaves streams open goes out without `close_notify`
(`ConnectionH2::output_flush_closes_connection` wants an empty stream table),
so the deciding pass queues the alert and leaves the linger pending, and when
the kernel refuses the alert's record nothing re-arms the write and that pass
reaches `pending_links` with the linger still pending; a gate on draining
alone let that pass dial a backend for a stream the next pass then closed.
`Mux::release_streams_and_backends_for_error_linger` emits their access logs
with the outcome the immediate close gave them (`session close`), recycles
them, and shuts down, accounts for and drops every backend connection, through
the same `Mux::log_and_recycle_open_streams` and
`Mux::close_backend_connections` that `Mux::close` runs. It is called in
`Mux::ready_inner` after the frontend write, before the `pending_links` pass,
which skips every recycled stream, so nothing is re-linked; and again at the
top of `Mux::ready_inner`, for a linger started by a timeout or a soft stop,
neither of which holds the proxy. The stream table still names these streams:
`ConnectionH2::timed_out_streams` judges none during a linger, or a late one
is logged twice (`a_late_stream_of_a_connection_in_error_is_logged_once`).
Recycled slots keep their buffers until the session drops, at the latest at
the short deadline. With that, lingering after an error costs a session slot,
two stream buffers per recycled slot and a socket for at most 1 s and 256 KiB
of reads. The write side is shut by then, so
what a recycled slot still holds does not delay the close that the client's EOF
decides (`Mux::delay_close_for_frontend_flush`). A client can reset its
connection between the last write and `shutdown_write`, which then fails:
nothing lingers, and `H2Shell::linger_instead_of_closing` raises the `ERROR`
that the next event would bring, so the session closes at once, whatever its
streams hold. Pinned by
`a_client_that_resets_behind_the_last_goaway_is_not_waited_for`,
`a_lingering_session_closes_at_the_clients_eof_whatever_its_streams_hold`,
`an_error_goaway_lingers_under_the_short_budget_and_a_graceful_one_keeps_its_own`,
`an_error_goaway_linger_releases_its_streams_and_backends_when_it_starts`
and `an_error_goaway_linger_pending_on_close_notify_releases_before_pending_links`
(`mod.rs`), and, for the parked stream whose resume retires the last stream
of an error GOAWAY (no second GOAWAY, still the error budget), by
`an_error_goaway_gets_no_second_graceful_goaway_when_the_parked_stream_retires`
and `an_error_goaway_whose_parked_stream_retires_still_reaches_the_error_linger`
(`h2.rs`), and, for the parked stream that drains but stays open (it waits on
its backend, so the resume pass quiesces), by
`an_error_goaway_whose_parked_stream_stays_open_still_reaches_the_error_linger`
(`h2.rs`). `ConnectionH2::arm_timeout` and `set_timeout_duration` leave the
deadline in place, so bytes the client sends never extend it. The lingering `readable`
and `writable` passes adopt the pass's clock (`ConnectionH2::adopt_now`)
before they return, so the bounds are: the linger deadline that
`ConnectionH2::linger_budget` gave when the linger started, which
`Mux::timeout_inner` enforces; and, during a soft stop, the H2 listener's
graceful-shutdown budget (§8.3) whenever it is armed and elapses first — `graceful_goaway`
arms it when the soft stop sends its first GOAWAY. A drain that the client's
own GOAWAY started does not arm that budget, so its linger runs to the linger
deadline even during a soft stop. Pinned by
`a_soft_stop_closes_a_lingering_h2_session_once_its_budget_elapses` (`mod.rs`),
`an_h2_frontend_lingers_after_its_final_goaway_so_the_client_reads_everything`
(`mod.rs`), `a_linger_deferred_behind_close_notify_starts_on_the_next_pass`
and `the_final_goaway_and_close_notify_leave_in_one_tls_write` (`h2.rs`).

### 8.2 RST_STREAM

Three directions:

- **Peer-initiated** — `handle_rst_stream_frame` (`h2.rs` — reaches
  `self.remove_dead_stream(rst_stream.stream_id, global_stream_id)`, which
  purges the wire-id via `H2StreamTable::remove`). Also runs flood counters
  (CVE-2023-44487 Rapid Reset).
- **Proxy-initiated, error response** — `reset_stream` (`h2.rs`).
  Tears the stream down in `ConnectionH2::tear_down_reset_stream`: unlinks
  it, ends its response in error with `forcefully_terminate_answer`, and ends
  the backend stream it was linked to. On a frontend connection it then logs
  the request (`H2::Reset`) unless a log already did (`SessionMetrics::start`
  is `None` after one, as after a `silent_close_answer`), whatever the slot's
  state — `Idle`, `Link`, `Linked` or `Unlinked` — and recycles the slot
  (§3.2). On a backend connection the slot stays `Unlinked` for the frontend
  stream that owns it, which answers and logs, and the stream's
  `active_requests` charge is released there with `StreamsEnded(1)` when the
  connection is `BackendStatus::Connected` (§9 invariant 14): the frontend's
  `end_stream` books nothing, and the unlink has already emptied the reverse
  index the later sweeps count from. It then queues the outgoing RST via
  [`enqueue_rst`](#proxy-rst-emission-path), and counts against
  `record_rst_emitted` (CVE-2025-8671 MadeYouReset) unless `NoError`.
  A request rejected at its HEADERS (a malformed `:path`) is therefore
  logged `H2::Reset` when it is reset, where it used to be logged
  `session close` when its connection closed. Pinned by
  `a_backend_stream_reset_leaves_the_frontend_slot_to_the_frontend` and
  the tests §3.2 lists.
- **A provoked reset that trips a flood limit ends the connection, not just
  the stream.** `ConnectionH2::reset_stream_and_discard_frame` answers DATA or
  HEADERS on a half-closed (remote) stream, and a trailer block without
  END_STREAM, with RST_STREAM and then discards the frame's payload
  (`ConnectionH2::discard_frame_payload`). Every provoked reset records a
  glitch and one emitted RST, and checks the flood limits at once, so the
  reset that crosses the glitch limit or the emitted-RST cap queues
  GOAWAY(ENHANCE_YOUR_CALM) from inside `reset_stream` (`ConnectionH2::enqueue_rst`
  through `ConnectionH2::handle_flood_violation`). `ConnectionH2::goaway`
  answers `MuxResult::Continue`, so the result cannot tell that case from a
  reset that only queued its frame: the connection state does. A connection
  left in `H2State::GoAway` or `H2State::Error` keeps it and the payload is
  not discarded, because `H2State::Discard` would overwrite the final
  GOAWAY's state: after a HEADERS frame the connection kept no READABLE
  interest and never took the `GoAway` close decision, after a DATA frame it
  restored READABLE interest and read the peer's frames after its final
  GOAWAY. `ConnectionH2::refuse_stream_and_discard` returns the flood verdict
  of its own `enqueue_rst` before discarding, which is the same rule. Pinned
  by `a_flood_goaway_raised_by_a_headers_reset_survives_the_discard` and
  `a_flood_goaway_raised_by_a_data_reset_survives_the_discard` (`h2.rs`).
- **Never for a backend stream still idle** — on `Position::Client` a stream id
  is allocated by `ConnectionH2::start_stream` when the router links the
  request, but its HEADERS leave with a later write pass, possibly never (the
  preface is not out, the pass has not run, or the socket took nothing and the
  block is parked in `front.out`). `front.consumed` is exactly "a request byte
  reached this socket", and a stream's first frame is its HEADERS, so until it
  is set the backend has not seen the stream: a RST_STREAM for it is a
  connection error there (RFC 9113 §5.1, §6.4), and one queued before the
  preface breaks the connection preface (§3.4). The `Position::Client` arm of
  `ConnectionH2::end_stream` and `ConnectionH2::cancel_timed_out_streams`
  therefore retire such a stream with no frame, and the `H2WritePhase::Prepare`
  arm of `ConnectionH2::poll_write_target` does not hand a request in error
  whose HEADERS never left to the converter, whose `initialize` would queue
  the RST (an H1 frontend that rejects a malformed body answers 400 itself and
  leaves the backend stream registered), as hyperium/h2 drops a stream
  still pending open; the burnt id is closed implicitly by the next HEADERS on
  a higher id (§5.1.1), and a HEADERS block parked unsent is dropped with the
  stream and resets the HPACK encoder's table on the next pass (§9 invariant
  28). A request may also fail inside the converter: its field block outgrows
  `MAX_HEADER_LIST_SIZE` (`crates/kawa/src/protocol/h2/settings.rs`) with the
  fields Sōzu adds, which takes a `buffer_size` that lets such a head in.
  `H2BlockConverter::finalize` writes no RST_STREAM for a request, whose
  dropped block is most often the one that opens the stream:
  `ConnectionH2::fail_request` ends it once the pass is over, with a
  RST_STREAM only if `front.consumed`, and the frontend answers 502. The
  connection is shared by the concurrent streams of the session's one frontend
  connection (`Router::plan_connect`; a backend connection belongs to one `Mux`
  session and is never shared with another client connection), so a RST here
  used to cost all of them (sozu-proxy/sozu#1631). Pinned by
  `a_backend_stream_ended_before_its_headers_left_is_not_reset`,
  `a_backend_stream_ended_before_the_preface_leaves_the_preface_first`,
  `a_backend_stream_reaped_before_its_headers_left_is_not_reset`,
  `a_backend_stream_ended_with_its_headers_parked_is_not_reset` (`h2.rs`, red
  on `d5161919`),
  `a_backend_stream_whose_request_failed_before_its_headers_left_is_not_reset`
  (red on `6eef0ba1`) and
  `a_request_too_large_to_be_sent_is_answered_and_spares_its_connection`.
- **Proxy-initiated, idle cancel** — `cancel_timed_out_streams` (§7.2); the
  per-stream `forcefully_terminate_answer` call in the `Mux::timeout_inner` timeout
  path now arms `Ready::WRITABLE` via `arm_writable()` so the pair with
  `event::WRITABLE` actually schedules the next `writable()` tick under
  edge-triggered epoll.

All three paths eventually purge the wire-id from the wire map
(`self.stream_table`).

#### Proxy-RST emission path

`ConnectionH2::enqueue_rst(wire_stream_id, error)` (`h2.rs`) is the
canonical entry point for every proxy-emitted stream reset. It delegates the
queueing to `H2ControlTx::enqueue_rst` (`h2_control_tx.rs`), which owns the
queue and is unit-tested without a full `ConnectionH2` fixture (see the five
`test_enqueue_rst_into_*` tests and the `prop_pending_rst_queue_stays_within_its_bound`
property, which moved there with the state they drive). Four invariants are
kept in lock-step:

- **Dedupe** via `H2StreamTable`'s private `rst_sent: HashSet<StreamId>`
  (reached through `self.stream_table.rst_sent_contains()`/`rst_sent_mut()`):
  at most one RST per wire stream id. `HashSet::insert` returns `false` when
  the id is already present;
  `H2ControlTx::enqueue_rst` short-circuits on that branch so its queue and
  its lifetime counter stay consistent even when a cascading error path
  re-enters the reset flow for the same stream. Only a registered stream's id is recorded:
  `ConnectionH2::enqueue_rst` passes no set for a refused stream or a closed
  one, because only the stream table's eviction removes an id again, and an
  unregistered id would stay for the connection's lifetime.
  When `H2StreamTable::remove`
  evicts an id from `rst_sent`, it keeps it among the last
  `RECENTLY_RESET_CAPACITY` reset streams, so
  `H2StreamTable::was_reset_locally` still recognises it, and one read-side
  branch of `ConnectionH2::handle_header_state` ignores the DATA and HEADERS
  frames (with their CONTINUATION frames) the peer sent before reading the
  reset (RFC 9113 §5.1), on a tracked or a retired stream alike
  (sozu-proxy/sozu#1751, sozu-proxy/sozu#1783). A header block is still
  decoded whole for HPACK. Two header blocks per stream and DATA within the
  stream's initial receive window count no glitch; each block beyond two, and
  each DATA frame beyond the window, count one, and an empty DATA frame
  without END_STREAM counts toward the empty-DATA flood limit
  (CVE-2019-9518). The allowances are held for at most
  `RESET_ALLOWANCES_CAPACITY` streams.
  Pinned by `frames_on_a_backend_stream_sozu_reset_are_ignored`,
  `frames_on_a_client_stream_sozu_reset_are_ignored`,
  `data_on_a_reset_backend_stream_counts_a_glitch_beyond_its_window_only`,
  `data_on_a_tracked_backend_stream_sozu_reset_is_ignored`,
  `header_blocks_on_a_reset_backend_stream_beyond_two_count_glitches`,
  `a_continuation_of_a_refused_header_block_is_discarded_with_it`,
  `a_refused_header_block_counts_its_first_fragment_toward_its_size`,
  `empty_data_frames_on_a_reset_backend_stream_count_toward_the_flood_limit`
  (`h2.rs`), `was_reset_locally_survives_removal_within_the_bound` and
  `reset_stream_allowances_stay_bounded` (`h2_stream_table.rs`).
- **Lifetime count** via `H2ControlTx`'s `total_rst_streams_queued`: each
  freshly queued RST bumps it and nothing rewinds it. It is reported by the
  session log line and bounds nothing. The CVE-2025-8671 MadeYouReset cap is
  `H2FloodDetector::record_rst_emitted`
  (`crates/proto/src/protocol/mux/h2_flood_detector.rs`), reached from
  `ConnectionH2::account_emitted_rst` only for a reset whose `RstOrigin` is
  `PeerProvoked`.
- **Per-insert queue bound**, `max_pending` — `pending_rst_bound` of the
  connection's `max_concurrent_streams`: `MIN_PENDING_RST_STREAMS` (4000), or
  four resets per advertised concurrent stream when that is larger
  (`h2_control_tx.rs`). It bounds what is *pending*, not the connection's
  lifetime: the queue drains on every `writable()`. `H2ControlTx::enqueue_rst`
  applies it to its own queue length at the insert rather than at the drain.
  An insert at the bound returns `EnqueueRstOutcome::Dropped` and sets
  `H2ControlTx::overflowed`: nothing is queued, nothing is recorded in
  `rst_sent`, `WRITABLE` is not re-armed, and `ConnectionH2::enqueue_rst`
  answers with a `h2.rst_stream_dropped` counter plus a session-context
  `error!` line. The order is load-bearing and is what
  `test_enqueue_rst_into_refuses_at_capacity_without_side_effects` pins: the
  bound is tested BEFORE `rst_sent.insert`, because recording an id whose frame
  was never queued would make a later, legitimate reset for that stream dedupe
  against a frame that does not exist. `cancel_timed_out_streams` queues one
  RST per timed-out stream in a single sweep with no flush in between; a mass
  idle-timeout reap used to push the queue past the bound invariant 3 asserts
  (sozu-proxy/sozu#1413). Four per concurrent stream keeps one sweep below the
  bound, but the queue holds what every caller queued since the last
  successful drain; the DATA-on-closed-stream reset in `handle_header_state`
  and the refusals are insert paths `ConnectionH2::check_invariants` never
  inspects, rate-limited by `record_glitch` + `check_flood_or_return!`
  rather than by the queue bound. Nothing that would have reached the wire is
  lost: `flush_pending_control_frames` tests `H2ControlTx::overflowed`
  *before* its drain loop and emits `GOAWAY(ENHANCE_YOUR_CALM)` instead of
  serialising anything. That test also carries a state gate,
  `!matches!(self.state, H2State::GoAway | H2State::Error)`, which the drain
  below it does not share, so after the first GOAWAY an overflow does not
  re-escalate: `goaway()` enters `H2State::GoAway` without calling
  `H2ControlTx::clear_pending`, and a `Mux::timeout` reap landing in that window is
  dropped with no second escalation. That window is bounded — the peer
  already holds the GOAWAY and `writable()`'s `GoAway` arm force-disconnects
  on the same pass. The peer is told to back off and the connection is torn
  down; it is not left believing a refused stream is still live.
- **Invariant 15** via `Readiness::arm_writable()` (`crates/proto/src/lib.rs`):
  pairs `Ready::WRITABLE` interest with the matching event bit so `writable()`
  is scheduled on the next epoll tick.

The five RST push sites retrofit to `enqueue_rst`:

- DATA-on-closed-stream (the closed-stream DATA branch of
  `ConnectionH2::handle_header_state`, `h2.rs` — `H2Error::StreamClosed`).
- `refuse_stream_and_discard` (`h2.rs` — MCS / pool exhaustion).
- the flood-pressure refusal branch of `ConnectionH2::handle_header_state`
  (`h2.rs` — `H2Error::RefusedStream` while
  `H2FloodDetector::refuses_new_streams` holds; `RstOrigin::Local`, one
  glitch once the client acknowledged Sōzu's SETTINGS as for the MCS refusal,
  and, unlike `refuse_stream_and_discard`, not counted for back-pressure).

A refused stream, from either refusal site, is never registered, so
`enqueue_rst` keeps its id out of `rst_sent`; both sites record it in the
bounded recently-reset ring instead (`H2StreamTable::remember_refused`), so
`H2StreamTable::was_reset_locally` knows it. Frames the client sent on it
before reading `REFUSED_STREAM` are ignored as on a stream Sōzu reset (RFC 9113
§5.1): DATA, credited to the connection window, and request trailers, within
the reset-stream allowances, past which each frame counts one glitch. This
covers flood-pressure, draining (a drain still ends with `NO_ERROR`), MCS and
pool-exhaustion refusals (sozu-proxy/sozu#1815).
- `reset_stream` (`h2.rs` — per-stream error paths: malformed HEADERS,
  content-length mismatch, WINDOW_UPDATE zero-increment or overflow,
  unauthorised priority updates, self-dependent HEADERS).
- `fail_request` (`h2.rs` — `H2Error::InternalError`, `RstOrigin::Local`: a
  request already on its way whose trailers are too large to be encoded).

Serialisation happens in `H2ControlTx::drain_rst_streams_into`
(`h2_control_tx.rs`), which walks the module's own `pending_rst_streams` and
writes each frame with `serializer::gen_rst_stream`.
`flush_pending_control_frames` (`h2.rs`) owns only the decision to drain and
the buffer it hands over — its RST_STREAM cap-check-and-drain stage calls that
method with room reserved at the end of the ordered output queue. This path is independent of the
owning `Stream` still being present in the wire map (`self.stream_table`), so
it survives the immediate `remove_dead_stream` call that every `reset_stream`
caller performs synchronously after return.

`finalize_write` (`h2.rs`) retains `Ready::WRITABLE` when the pass
completes but `pending_rst_streams` or `flow_control.pending_window_updates` are
still non-empty — otherwise a pass that ended before the RST_STREAM drain
stage (a stalled output flush, a GOAWAY) would strand a queued RST until an
unrelated event re-raised the writable bit. The decision is
`h2_close::finalize_action`'s `FinalizeAction::ArmControlQueue`;
`finalize_write` owns the bits and calls `Readiness::arm_writable`. This guard, together with the
invariant-15 arm
inside `enqueue_rst`, closes the 18-check h2spec 2.0 gap previously reported in
RFC 9113 §§5.3, 6.9, 8.1.2.

### 8.3 Session drain

A soft stop asks nothing of a session whose client has asked for nothing since it
connected, for two seconds at most (`Worker::first_request_by`,
`crates/proto/src/server.rs`): its first request is on its way, and no other
worker can serve it. `Mux::awaits_first_request` (`mod.rs`) is the answer of this
layer. Over HTTP/1.1 no request head is whole yet, over HTTP/2 the client has
opened no stream and neither side has sent a GOAWAY
(`ConnectionH2::awaits_first_stream`, `h2.rs`). Pinned by
`a_client_awaits_its_first_request_until_it_has_sent_it` (`mod.rs`) and
`test_a_drain_waits_for_the_first_request_of_a_client`.

`Mux::shutting_down` (`mod.rs`) is called by the server loop during process
shutdown or listener reload. It:

1. Initiates the double-GOAWAY (`Mux::shutting_down_inner`).
2. Drives frontend I/O outside the epoll loop (`drive_frontend_shutdown_io`,
   `mod.rs`) — H2 needs extra passes for the peer's END_STREAM and final TLS
   flush. `ConnectionH1::poll_write_target` arms the frontend deadline, so a
   pass that an H1 client took nothing from puts the previous deadline back:
   with one pass every 100 ms, `front_timeout` would otherwise never close a
   client that stopped reading (§7.1), and the worker would never stop.
   Unlike the event loop, the pass also reads an H1 client whose request is
   whole. What it finds starts a request that will never be served, but left
   unread it would turn the close into a reset, and the client would lose the
   end of the response in flight. What the pass writes makes room for the
   backend, which the next `Mux::ready` pass wakes (§5.6). This read follows the
   READABLE event, and is one buffer long at most, unless the session lingers
   already: a session that closes is read once more (see below).
3. Checks the graceful-shutdown forced-close deadline: when
   `ConnectionH2::graceful_shutdown_deadline_elapsed` (`h2.rs`) returns
   `true` (i.e. `drain.started_at + drain.graceful_shutdown_deadline <=
   ConnectionH2.now`) the session queues the final GOAWAY
   (`ConnectionH2::goaway_before_forced_close`), flushes it once, best effort,
   and returns `true` so the server loop can tear the connection down even
   with Linked streams still in flight. The
   comparison is against the connection's snapshot, which `shutting_down`
   refreshes unconditionally at its top (§7.5) — including on the
   already-draining path, which never reaches `graceful_goaway`. Without that
   unconditional refresh a silent draining session would freeze `now` at its
   last `ready()` pass and the budget would never expire.
4. Resets with NO_ERROR the streams whose response is complete and written, and
   whose request, forwarded so far, may still be uploading
   (`ConnectionH2::refuse_the_rest_of_answered_requests`, `h2.rs`): the backend
   answered it, and nobody waits for the rest. RFC 9113 §8.1 has that code
   behind a complete response, so the client keeps the response. The write pass
   that sends the reset retires the stream, and what the client still sends on
   it is ignored. The drain used to retire such a stream without a word: the
   next DATA frame found a closed stream and was refused with
   RST_STREAM(STREAM_CLOSED), an error for a request the client had the
   response to. Pinned by
   `a_drain_refuses_the_rest_of_an_answered_upload_without_error` and
   `test_a_drain_refuses_the_rest_of_an_answered_h2_upload`. A request that
   Sōzu answered itself, or whose backend is gone, needs no backend to have what
   was received of it (`StreamState::Unlinked`): it held the session until the
   forced close. Pinned by
   `a_drain_refuses_the_rest_of_a_request_that_sozu_answered` (`mod.rs`) and
   `test_a_drain_refuses_the_rest_of_a_request_that_sozu_answered`. A stream whose
   response is still to come is left alone: the upload would be cut in the
   middle of the drain. Pinned by `test_a_drain_lets_a_slow_h2_upload_finish`.
5. Returns `true` when no `Linked` or non-quiesced `Unlinked` streams remain,
   and, on an H2 frontend, no peer header block is in progress, no stream
   awaits its link (`StreamState::Link`) — invariant 31 — no RST_STREAM
   waits to be sent (`ConnectionH2::has_pending_control_write`), and no frame is
   being dropped (`Connection::is_discarding`): the final GOAWAY comes behind the
   rest of it, and the client never got it. A stream is quiesced
   (`Stream::is_quiesced`, `stream.rs`) once nothing of its response is left to
   send. An answer of Sōzu's own keeps its bytes outside of the storage, so what
   is left of one shows in the blocks: such an answer, larger than the window of
   its client, was cut by the drain. Pinned by
   `a_drain_waits_for_the_rest_of_a_frame_that_is_dropped` and
   `a_drain_waits_for_the_window_that_a_page_of_sozu_needs` (`mod.rs`), and by
   two e2e tests of the same names (`h2_drain_tests.rs`).

   An H1 frontend that got a request has its socket read once more behind that
   `true`, whichever step answers it (`H1Shell::discard_unread_input`, `h1.rs`, in
   `Mux::shutting_down`). The end of a response can still be in the socket, and
   what the client sent since the last poll has no READABLE event yet: left
   unread, it would turn the close into a reset. It is dropped below TLS, up to
   `LAST_READ_MAX_BYTES`, and starts no request. An idle session does not linger:
   it would hold the worker. What arrives after that read can still reset the
   connection, until the client has acknowledged the response: the worker asks
   all its sessions before it closes one. So it does for the idle connections that it
   closes before their time, for a client that lacks a buffer
   (`SessionManager::kept_idle`, `crates/proto/src/admission/sessions.rs`). Pinned by
   `a_stopping_worker_resets_no_connection_that_it_closes_for_another`
   (`crates/proto/src/server.rs`),
   `a_soft_stop_reads_what_no_event_has_announced_yet`,
   `a_soft_stop_reads_its_client_behind_the_response_it_ends` and
   `a_soft_stop_resets_no_client_over_tls` (`mod.rs`).

The forced-close deadline is armed inside
[`H2DrainState::begin_graceful_drain`](h2_drain.rs), which
`ConnectionH2::graceful_goaway` (`h2.rs`) delegates the decision to —
`graceful_goaway` itself reads and writes none of `H2DrainState`'s five
private fields. `begin_graceful_drain` arms `started_at` from the `now` it is
handed, and the `debug_assert!` guarding that assignment states the invariant
the budget rests on:

```rust crates/proto/src/protocol/mux/h2_drain.rs:218-221
debug_assert!(
    self.started_at.is_none(),
    "begin_graceful_drain must arm started_at exactly once, on the first call"
);
```

A later drain returns `GracefulDrainDecision::AlreadyDraining` before reaching
the assignment, so it can neither re-arm nor extend the budget. `now` is
`graceful_goaway`'s one parameter precisely because its caller,
`Mux::shutting_down`, runs outside the pass that last refreshed the mirror. The budget itself comes from the
listener knob `h2_graceful_shutdown_deadline_seconds` (proto field
`h2_graceful_shutdown_deadline_seconds`, defaulting to 5 s). Setting the knob to
`0` maps to `graceful_shutdown_deadline = None`, which disables the forced-close
branch entirely — shutdown then reverts to "wait for every stream to drain"
semantics. Peer-initiated drains received via `handle_goaway_frame` deliberately
do **not** arm `started_at` when they happen: the budget only applies to the
proxy's own soft-stop. A soft-stop that finds the connection already draining
skips `graceful_goaway`, so `Mux::shutting_down` arms the budget itself through
`H2DrainState::arm_deadline_if_unarmed`, once, from that pass's `now`
(`test_h2_client_goaway_then_soft_stop_honors_deadline`). A client GOAWAY on a
frontend connection leaves every in-flight stream running until it completes
(RFC 9113 §6.8: the sender's own streams are unaffected); `draining` refuses
new streams and the final GOAWAY follows once the stream table is empty
(`test_h2_client_goaway_keeps_in_flight_response`). Each received GOAWAY counts
toward the glitch budget, which bounds a peer that repeats it
(`test_h2_repeated_client_goaway_is_bounded`).

### 8.4 `Connection::end_stream` (backend-side retirement)

`ConnectionH2::end_stream` (`h2.rs`) is the server-side wiper for a single
stream that has completed on the backend. Behavior depends on `Position`:

- **Client** position (i.e. the backend's view) — the `Position::Client` arm
  of `ConnectionH2::end_stream` (`h2.rs`). Sends
  RST_STREAM(CANCEL) unless both request and response have terminated, or the
  request's HEADERS never left (`front.consumed` false), removes the wire
  mapping, marks the stream `Unlinked` if not already `Recycle`. A stream the
  backend has never seen gets no frame at all (sozu-proxy/sozu#1631): see §8.2.
- **Server** position — the `Position::Server` arm of `ConnectionH2::end_stream`
  (`h2.rs`; by symbol because `Position::Server => {` is one of eight
  identical lines). Dispatches on
  `end_stream_decision` (`shared.rs`): either `ForwardTerminated`,
  `CloseDelimited`, `ForwardUnterminated`, `SendDefault(status)`, `Reconnect`,
  or `ReplayOnFreshBackend` — each path sets the appropriate `StreamState` and
  schedules the frontend write.

**A backend close before the end of the response** (sozu-proxy/sozu#1633).
With `keep_alive_backend == false` the backend's EOF reaches
`ConnectionH1::terminate_close_delimited` (`h1.rs`) from both EOF branches of
`ConnectionH1::handle_read`. `HttpContext::on_response_headers` clears the flag
for a backend `Connection: close`, for a non-persistent HTTP/1.0 response and
for a close-delimited response of any version, so an HTTP/1.1 response with
neither `Content-Length` nor chunked coding is ended cleanly by the EOF
whether or not it also says `Connection: close`; with the flag still set, the
EOF would reach `end_stream_decision` as `ForwardUnterminated` and truncate a
complete response. Only a body with neither
`Content-Length` nor chunked coding (`BodySize::Empty`) is delimited by the
close (RFC 9112 §6.3 rule 8) and ends `Terminated`. A `Content-Length` body
still expecting bytes (rule 5) or a chunked body without its terminating zero
chunk (§7.1) is truncated: `warn!`,
`h1.backend_eof_before_message_complete`, and the kawa goes to `Error`.

Only an EOF ends a close-delimited body. RFC 9112 §8 has it complete "unless an
error was indicated by the underlying connection", so a backend that resets its
connection, or that is lost without an EOF, truncates it as it does any other
body: `ConnectionH1::cut_response`, with the same `warn!` and metric. A reset
reads as `SocketResult::Closed`, as an EOF does, and
`SocketHandler::was_reset` (`crates/runtime-mio/src/socket.rs`) tells them apart. The
kernel gives what came before a reset first, and reports it once, to a read or
to a write. A backend lost to another socket error, such as `ETIMEDOUT`, which
`ConnectionH1::handle_read` does not turn into an end of message, reaches the
`CloseDelimited` arm of `ConnectionH2::end_stream` or of
`ConnectionH1::end_stream` through the sweep of the dead backend. An HTTP/2
client then gets a RST_STREAM(INTERNAL_ERROR), where it got the END_STREAM of a
whole response. An HTTP/1.1 client is told nothing: such a body ends with the
connection for it too, and Sōzu shuts the connection down as usual. The access
log and the metric say it. Pinned by
`a_reset_cuts_a_body_that_only_the_end_of_the_stream_delimits` (`h1.rs`),
`an_unframed_response_whose_backend_is_lost_ends_with_a_reset` (`h2.rs`),
`a_session_stream_tells_a_reset_from_an_end_of_stream`
(`crates/proto/src/socket.rs`) and
`test_h2_close_delimited_body_cut_by_a_reset_rsts`
(`crates/testing/e2e/src/tests/h2_correctness_tests.rs`).

A response in `Error` then ends in error on both frontends, never with a
substitute answer once part of it left: `end_stream_decision` answers
`ForwardUnterminated` for a back kawa in `Error` whose `consumed` is set
(`Kawa::consume`, called by the H1 write path and the H2 converter), where
`SendDefault(502)` would have cleared the kawa and written a 502 behind the
bytes already sent — into the body of the 200 on H1, as DATA of the same
stream on H2. Before any byte left, the clean 502 stands. The H2 converter
turns `Error` into RST_STREAM(INTERNAL_ERROR). H1 has no stream reset, so
`ConnectionH1::handle_write` closes the frontend (`defer_close_for_tls_flush`,
write-only shutdown) once the errored response is flushed, never keeping it
alive: the client sees a close before `Content-Length`, the incomplete-message
signal of RFC 9112 §6.3, and no pipelined response can follow the truncated
body. `Mux::close` logs the stream as an error. Pinned by
`only_a_close_delimited_body_ends_cleanly_at_the_backend_eof` and
`an_unframed_http11_response_without_connection_close_is_not_truncated_by_the_backend_eof`
(`h1.rs`), `an_unframed_http11_response_is_close_delimited_and_a_framed_one_is_not`
(`editor.rs`),
`an_errored_response_already_handed_to_the_client_is_not_replaced`
(`shared.rs`), `a_content_length_response_cut_short_ends_with_a_reset`
(`h2.rs`), `an_h1_frontend_ends_a_response_whose_close_delimited_backend_is_gone`
(`h1.rs`), and the e2e `test_h2_content_length_truncated_*`,
`test_h1_content_length_truncated_*` and `*_chunked_truncated_*` tests.

**The H1 client connection closes after that response even when it ended
cleanly** (sozu-proxy/sozu#1642). `HttpContext::on_response_headers` forwards
the backend's `Connection: close` to the client, so RFC 9112 §9.6 requires
sozu to close the connection after the response and to process no further
request on it; a close-delimited body, moreover, ends for the client only
with the close (§6.3 rule 8), which its response announces whatever the
backend said (`crates/proto/src/protocol/kawa_h1/LIFECYCLE.md` §2). The
`Terminated` branch of `ConnectionH1::handle_write` therefore keeps the
connection only while both `keep_alive_frontend` and `keep_alive_backend` hold,
and otherwise takes the same
`defer_close_for_tls_flush("response-complete")` exit as a client
`Connection: close`: write-only shutdown once the response is flushed, after
its `H1::Complete` access log. A pipelined request already buffered in
`stream.front` is dropped with the connection rather than parsed, so its
response can never follow the close-delimited body; the client retries it on
a new connection (§9.3.2). Before this, the client waited for more body until
the frontend timeout and the next pipelined response was appended to the
body. This is an H1-frontend decision only: `keep_alive_frontend` is not
cleared, because an H2 client neither sees `Connection` (RFC 9113 §8.2.2) nor
needs the close to end the body, which carries END_STREAM. The H2 write pass
does not read `keep_alive_frontend` at all: a default answer whose template
carries `Connection: close` clears it, as does one that states no length to a
request other than HEAD, and on an H2 frontend that answer ends
its own stream and nothing else — no GOAWAY, the other streams continue
(sozu-proxy/sozu#1740). Pinned by the e2e
`test_h2_default_answer_terminates_stream` and
`test_h2_default_answer_502_spares_other_streams`. HAProxy's `h1_set_cli_conn_mode`
(`src/mux_h1.c`) closes the client on a response without a known length as
well; sozu does not re-frame such a body as chunked to keep the connection.
Pinned by the e2e `test_h1_close_delimited_body_closes_client`,
`test_h1_close_delimited_body_read_with_the_eof_closes_client`,
`test_h1_close_delimited_body_is_not_followed_by_a_pipelined_response`,
`test_h1_content_length_complete_then_backend_close_closes_client`,
`test_h1_framed_keep_alive_responses_keep_the_client` and
`test_h2_*_keeps_the_h2_connection`.

**An interim response whose backend is gone ends the session.** A backend that
sends `100 Continue` (or another 1xx) and closes before the frontend has
flushed it is ended by the sweep of the dead backend as if the 1xx were the
final response: `end_stream_decision` answers `ForwardTerminated` for the
terminated interim head and the stream becomes `Unlinked`. The `100` arm of
`ConnectionH1::handle_write` clears the response and re-arms the backend read to
wait for the final response, which only a linked backend can send, so that arm
applies while the stream is still `Linked`. An unlinked `100` takes the arm of
the other interim responses: it logs the request as `H1::Interim`, resets the
stream's metrics so that `Mux::close`, which logs every open stream whose
metrics still carry a start, does not log it a second time, marks the stream
closing, as the close of a completed response does, so that the second
`writable` pass a TLS close deferred behind its `close_notify` brings takes the
`closing-context` exit instead of logging the request again, and closes the
frontend through `defer_close_for_tls_flush("interim")`. Before this, the
client waited for the frontend timeout (re-armed by every read of a request
still uploading) and then saw a silent close, where it now sees the close once
the `100` is flushed; and the other interim responses logged their request
again on that close, at `Mux::close` and, on a TLS frontend, on the deferred
pass as well, counting its status bucket each time. Pinned by
`a_backend_close_after_100_continue_does_not_leave_the_request_unanswered`,
`an_interim_response_whose_backend_is_gone_is_logged_once` and
`a_deferred_tls_close_after_an_interim_response_logs_the_request_once`
(`h1.rs`).

**An interim head is a terminated message, not a response.**
`kawa::Kawa::is_terminated` holds for a queued 1xx, so whoever asks whether the
response is over asks `kawa::response::holds_whole_response`, which excludes one:

- `ConnectionH1::end_stream` pools a backend connection only after the final
  response. Pooled behind an interim head, the connection still owed that
  response, which then answered the next request of the session.
- `ConnectionH1::handle_write` closes the connection of a drain behind the final
  response, not behind an interim head whose stream is still linked.
- `Mux::timeout_inner` counts a stream whose backend sent only an interim head
  as still waiting for it, and passive detection as one the backend owes a
  response. The bytes of that head may be out of `Stream::back` and still in
  the frontend connection: with nothing behind it, the stream waits on its
  backend, and otherwise on the client (`response_waits_on_client`).
- `ConnectionH2::end_stream` decides for an H2 frontend through
  `shared::h2_end_stream_decision`. The connection stays open, so the stream
  itself must end: with a 502 that replaces the head when none of it has left,
  with RST_STREAM otherwise.

An H2 backend is read while the client holds an interim head back, since its
connection carries other streams, so the final HEADERS can arrive first.
`ConnectionH2::handle_header_state` does not take it for a trailer block, and
`kawa::response::reopen_behind_interim_head` makes room for it: behind the
interim head when that one is already encoded for the client, in its place otherwise. A
further interim head is dropped the same way rather than refused: its block is
decoded all the same, which keeps the HPACK table of the connection in step. A
`100 Continue` is the exception. A client may wait for it to send its body, so
when what comes behind it is one more interim head, that one is dropped and the
100 queued again (`kawa::response::requeue_continue`). The bytes of the encoded head
move out of the buffer, so what follows has all of it: a long final head is not
refused because a slow client still has a long interim one to take. That stops
once more than a buffer of them is queued: a backend that goes on sending them to
an HTTP/1.1 client that stalls can still have its final head refused for lack of
room. When that final head is refused behind one the client has part of,
`shared::end_stream_decision` resets the stream rather than write a 502 in the
middle of a head. DATA in place of the final head is malformed (RFC 9113 §8.1):
`ConnectionH2::handle_data_frame` resets the backend stream before it queues a
byte, which an HTTP/1.1 client would have read as the start of a response.

A response that fails while its head is parked behind an exhausted window ends
with RST_STREAM. The arm of `ConnectionH2::poll_write_target` that resumes the
parked stream leaves its end to the scheduler arm, which emits the frame:
retired as soon as its last bytes had left, the stream ended with neither
END_STREAM nor RST_STREAM and the client waited for ever. `ConnectionH2::handle_1xx_reset` reopens a stream behind a
1xx only when that head is whole, so that a failed one ends the same way.

An H1 backend is not read ahead: kawa parses nothing past the interim head, so
what the backend sent behind it, which may be the whole response, waits in the
buffer (`kawa::response::holds_bytes_behind_interim_head`). It keeps the backend from
being closed when it hangs up (`Connection::has_buffer_pressure`) and from
being timed out: the client is what the stream waits for. A 101 keeps its backend
too, with or without bytes behind it (§7.7). An interim head that
is itself cut short keeps nothing, since only the backend can finish it. Those
bytes may fill the buffer. Once the interim head has left, nothing else moves
them, and no room is left to read what follows: `ConnectionH1::poll_read_target` calls
`Kawa::make_room`, which shifts them to the start of the buffer before it
reads, with the blocks of a head that has started. The head of a request
pipelined behind another is in the same place, and gets the same room. So do
trailers that fill the buffer behind a body that has left: an H2 peer gets them
in one header block, so none leaves before their end is read. The size of the
last chunk may stand in front of them, and nothing written to that peer frees
it: `make_room` does. `Kawa::consume`
calls `make_room` too, because `Connection::try_resume_reading`
(`connection.rs`) resumes a parked read only if the write left room.

An interim head that leaves in several writes makes that room little by little,
and a backend that has already sent its response fills it as fast. Once the head
has left, the response then fills the buffer from its very start: there is
nothing to shift, and no room for the read that would have it parsed.
`ConnectionH1::poll_read_target` asks for the parse alone
(`H1ReadTarget::Parse`).

The backend may have hung up behind those bytes. The read that parses them then
finds nothing new but the end, and the sweep of the dead backend, which comes
before the write to the client, would cut the response there: the client of a
backend that sent a `103`, the beginning of its response and a FIN at once lost
that beginning, head included. `ConnectionH1::handle_read` leaves the end to the
next pass, which reads it again once the client was offered what was parsed.

Pinned by `an_interim_head_is_not_a_whole_response`,
`a_response_that_fills_the_buffer_behind_an_interim_head_is_delivered` (`mod.rs`),
`a_response_goes_behind_an_encoded_interim_head_and_replaces_any_other`,
`a_continue_outlives_the_interim_heads_behind_it`,
`bytes_behind_an_interim_head_are_held_until_it_leaves`
(`crates/kawa/src/protocol/response.rs`),
`a_frontend_timeout_does_not_take_an_interim_head_for_the_response` (`mod.rs`),
`a_response_that_fails_on_a_parked_stream_is_reset` (`h2.rs`),
`no_answer_is_written_inside_an_interim_head` (`stream.rs`),
`a_response_cut_behind_an_interim_one_reaches_its_client`
(`crates/proto/src/http.rs`),
`trailers_cut_by_the_end_of_the_buffer_get_room` and
`trailers_that_fill_the_buffer_after_the_last_write_get_room`
(`crates/kawa/tests/shift_with_queued_blocks.rs`),
`test_h2_trailers_cut_by_the_end_of_the_buffer_arrive`
(`crates/testing/e2e/src/tests/h2_correctness_tests.rs`),
`test_h1_long_trailer_behind_a_short_body_is_forwarded`
(`crates/testing/e2e/src/tests/mux_tests.rs`),
`test_h2_backend_data_before_the_final_head_is_a_502`
(`crates/testing/e2e/src/tests/h2_security_header_injection.rs`) and
`crates/testing/e2e/src/tests/interim_response_tests.rs`.

**Neither connection outlives a response that completed before its request**
(sozu-proxy/sozu#1721). A backend may answer early — a 413 or a 401 on an
upload — while the client is still sending the body, and so may a default
answer whose template keeps the connection. RFC 9112 §9.3 lets a connection
carry another message only once the previous one is complete, and the rest of
that body belongs to the request already answered. The same `Terminated`
branch of `ConnectionH1::handle_write` therefore also requires `stream.front` to be
terminated (received whole) before it keeps the client, and otherwise takes
`defer_close_for_tls_flush("request-incomplete")`. It does not require the
request to have been written upstream: a default answer leaves unsent a
request it never forwarded, and a keep-alive template stays keep-alive. The keep-alive reset
`stream.front.clear()` puts the parser back to its status line while
`front.storage` is kept for pipelining, so keeping the connection used to parse
the rest of the body as a new request — routed, edited and forwarded like any
other, a request-smuggling primitive. On the close path the parser is not
reset, so the remaining body bytes are read as the body they are and dropped
with the connection. Symmetrically, `ConnectionH1::end_stream` moves a
`Connected` backend to `BackendStatus::KeepAlive` only when the request is
terminated and completed as well as the response; otherwise it disconnects,
because that backend still expects the rest of the body and would read the
next request pooled onto it as that body. That backend guard serves both
frontends: an H2 frontend already defers `try_recycle_server_stream` until
the client's END_STREAM, except on a stream Sōzu itself reset, which retires
once its RST_STREAM is flushed. A client RST_STREAM after the whole response
reaches `end_stream` with the request still incomplete, and so can the
retirement of a stream Sōzu reset while it was still linked. An H2 backend takes a
different path: a stream it carries is never reused, and when one ends the
connection sends RST_STREAM(CANCEL) unless `back_received_end_of_stream &&
front.is_terminated() && front.is_completed()` (`fully_completed` in
`ConnectionH2`): the response's END_STREAM was read and the request's was
handed to the output, which flushes in order. Received whole is not enough: a
request whose last DATA frames or END_STREAM are still queued toward the
backend — a backend that answered early may never open the window for them
(RFC 9113 §8.1) — would otherwise be forgotten without a reset, leaving the
stream half-closed on the backend and holding one of its
MAX_CONCURRENT_STREAMS slots (§5.1.2) for the connection's lifetime. Pinned by
the unit `a_backend_stream_answered_before_its_request_was_written_is_cancelled`. The close costs a client that pipelined behind its upload
that pipelined request, which it retries on a new connection (§9.3.2).
Sozu does not drain the rest of the body to keep the connection, but it drains
it to close it: a socket closed with bytes still unread, or that receives more
after the close, makes the kernel send a reset that discards whatever part of
the response the client has not read yet. RFC 9112 §9.6 asks for a staged
close instead, so whenever this branch closes with `stream.front` not
terminated but started — part of the head or of the body arrived — it sets
`ConnectionH1::linger` to `Linger::Pending`. That covers `request-incomplete`,
a backend `Connection: close` response mid-upload, and the answers sozu
generates itself to a partly received request (400, 401, 413, 503, 504, or a
408 after part of a head): each lingers, bounded by `request_timeout`. A
whole request with another one behind it lingers too, whether the bytes of the
next one are read already or wait in the socket: a client is not read while its
request is in flight, but the READABLE event stays. A drain reads it all the same
(§8.3), and a head that fills its buffer to the last byte has that read park and
drop the event, so `parked_on_buffer_pressure` counts as bytes that wait: without
it the client lost the page that answered it
(`a_close_lingers_behind_a_head_that_filled_its_buffer`). Closed on those bytes, a
client that pipelined behind a `Connection: close` lost the end of a large
response. The next request may also come after the close, and then the reset
still cuts what the client has not read. The two closes behind a response that
its backend did not end, `incomplete-response` and `interim`, linger on the same
terms (`ConnectionH1::linger_behind`): the client may have yet to receive the
end of the response before that one. The request of a cut response is then
logged at once, since the time of a linger is not its own. A
request of which no byte arrived (the 408 `client_timeout` to a silent client,
whose `stream.front` is still at `StatusLine` with empty storage) has nothing
in flight to drain and closes at once, as before. So does the first request of a
connection when it is refused without a byte (`RedirectPolicy::SilentClose`,
§7.1): its client has nothing to receive. The branch ends the linked
backend stream through `endpoint.end_stream` whether it lingers or not — the
backend is done with the stream either way, and the call is what records the
stream's `StreamsEnded` (invariant 14). `ConnectionH1::end_stream` then
returns the backend connection to `BackendStatus::KeepAlive` when its response
was whole, the request was written to it whole, it did not ask to close, and
its backend sent nothing past the response (RFC 9112 §9.2, §3.2's
`Router::plan_connect` notes), and disconnects it otherwise (always, for a
request received in part); the session's close closes a kept one with the
rest.
Once nothing is left to flush (the response, then any TLS
`close_notify`), `defer_close_for_tls_flush` calls `start_linger` instead of
returning `CloseSession`: it shuts the write side down with `shutdown_write`,
so the FIN follows the response, and leaves only READABLE in the interest.
`readable` then reads the raw socket and drops what it reads
(`drain_linger`), counting it in the frontend bytes-in metric, and `writable`
does nothing. `ConnectionH1::arm_timeout` is a no-op while lingering, so no
caller moves the deadline: not a read, and not the re-arm `Mux::timeout_inner`
runs after its write pass, which can itself start the linger when a timeout
answer (408, 503, 504) or a pending flush completes in it. The session
closes on the client's EOF — a frontend HUP makes `Mux::ready_inner` read to
that EOF rather than close at once — on a socket error, after `LINGER_MAX_BYTES` (4 MiB) have been dropped, or at the
deadline: the listener's `request_timeout` from the response's completion,
which `Mux::timeout_inner` enforces before any per-stream timeout handling.
Nothing is allocated for the drain, and `Mux::shutting_down_inner` leaves a
session that waits for the rest of a request to its own deadline. Behind a
request that came whole it closes once what came is read: nobody will serve
another one, and a worker would stop up to `request_timeout` later for it. Past
either bound the close may still reset; the bounds cap what one client can make
sozu read after its response.
The close sets `stream.context.closing`, as every close this branch takes does:
a TLS close is deferred until `close_notify` is flushed and `writable` runs
again, and that pass then takes the `closing-context` exit instead of
completing the response a second time — which logged the request twice and
re-took the keep-alive decision after `close_notify`. A drain sets the same flag
before the response has left (`Mux::shutting_down_inner`), so the flag alone
does not take that exit: `ConnectionH1::close_notify_sent` tells the two apart.
The response of a drained stream takes this branch, which keeps no connection
then, and lingers when its request is incomplete. Taken for it, the exit closed
at once, and the reset destroyed what an uploading client had not read of its
response; it also left the request to `Mux::close`, which logged it as a
`session close`. The 101 of a drained stream does not take it either: its tunnel
begins (§7.7).
The stream of a logged request can stay open while its session lingers or waits
for its `close_notify`. Its metrics have no start any more, which is what
`Mux::close` goes by, and `Mux::ready_inner` starts the service time of the
streams that have one only. It did so for every open stream: each pass gave the
logged request a start again, and the close logged it a second time as a
`session close`, and counted its status twice. The read of a TLS connection that
waits for its `close_notify` did so too: `ConnectionH1::poll_read_target` starts
the request of an idle stream only. A request that Sōzu answers before a read
started it, such as one that came behind another, gets its start from
`set_default_answer` (`answers.rs`), and `Mux::close` logs it when the client does
not take the answer. Pinned by
`a_request_is_logged_once_when_its_session_lingers`,
`a_request_answered_before_its_end_is_logged_once_while_close_notify_waits` and
`a_request_whose_answer_is_not_taken_is_logged_once` (`mod.rs`). Each close for an
incomplete request increments `http.close.request_incomplete`. Pinned by the
e2e `test_h1_early_response_mid_content_length_upload`,
`test_h1_early_response_mid_chunked_upload`,
`test_h1_early_response_survives_the_rest_of_the_upload`,
`test_h1_early_response_survives_the_rest_of_the_upload_during_a_soft_stop` and
`test_a_request_behind_the_last_one_does_not_cut_its_response`, and the units
`a_close_lingers_when_another_request_waits_behind_the_answered_one`,
`a_close_lingers_when_another_request_waits_behind_a_cut_response` and
`a_refusal_without_an_answer_closes_at_once` (`mod.rs`),
`a_backend_that_answered_before_the_whole_request_is_not_pooled`,
`a_deferred_tls_close_completes_the_response_once`,
`a_drained_response_is_completed_once`,
`a_drain_lets_an_upgrade_begin`,
`a_drain_lingers_behind_an_early_response`,
`a_lingering_close_half_closes_then_drains_to_the_client_eof`,
`a_lingering_close_stops_at_its_byte_budget_and_its_deadline`,
`a_linger_started_by_a_timeout_write_keeps_its_own_deadline`,
`a_408_to_a_silent_client_closes_without_lingering` and
`a_silent_client_is_closed_at_the_linger_deadline`.

**The keep-alive reset makes room for the next request.** `front.storage` is
kept, because the next request may already be in it, but it lets go of the one
that was answered: `stream.front.consume(0)`, after `stream.front.clear()`,
releases what was parsed. A request that a backend took has released its bytes
already. One that Sōzu answered itself has not, and with an answer template
that keeps the connection these bytes used to add up until the buffer was full
and the next request was answered 408 at the frontend timeout. The branch then
parses what the storage holds. When that is a whole request, it drops the
READABLE interest, as `ConnectionH1::handle_read` does for a request it read: a
read during the exchange would find a full buffer and park
(`ConnectionH1::parked_on_buffer_pressure`), and only a write to a backend ends
that (`Connection::try_resume_reading`, `connection.rs`), while the head that
comes next goes to no backend before it is whole. A `100 Continue` asks for that
read again. If its backend then answers a request that it has not taken whole,
it is written nothing more, and the branch resumes the read itself
(`a_request_behind_one_answered_before_its_backend_took_it_is_read`, `mod.rs`).
Pinned by
`test_answers_go_on_past_the_size_of_the_buffer`
(`crates/testing/e2e/src/tests/frontend_answer_tests.rs`) and
`test_h1_large_head_behind_pipelined_requests_is_answered`
(`crates/testing/e2e/src/tests/mux_tests.rs`).

**A head that does not fit in the buffer is refused when the buffer is full.**
kawa parses a head in one piece, and nothing of it is forwarded before its end:
no write makes room for the rest of it. The connection used to park for good
(`ConnectionH1::parked_on_buffer_pressure`), until a timer answered a 408 for a
request and a 504 for a response. `refuse_head_over_buffer` (`shared.rs`) puts
the message in error, and the rest is what follows any message that does not
parse. `ConnectionH1::handle_read` calls it once it has parsed what it read, and
`ConnectionH1::handle_write` once it has parsed the request that was read behind
the one it answered.
A request gets a 413 instead of a 400, is never linked, and its connection
lingers and closes whatever the page says: what the client sends next is the
rest of that head, not a request. A response ends its backend stream, whose
connection is closed and never pooled, and `end_stream_decision` answers 507
where it answers 502 for the others. A read that fills the buffer behind
something that has left is not concerned: `kawa::Kawa::make_room` takes that
room back first. Trailers are not either, and still park. Pinned by
`a_request_head_larger_than_the_buffer_is_answered_413_at_once`,
`a_head_that_filled_the_buffer_behind_a_request_is_answered_413`,
`a_response_head_larger_than_the_buffer_ends_its_request_at_once`,
`an_h2_client_gets_the_507_of_a_response_head_larger_than_the_buffer`
(`mod.rs`) and `oversized_head_tests.rs` (`crates/testing/e2e/src/tests/`).

**An H2 trailer block on a `Content-Length`-framed message is dropped towards
an H1 peer only.** HTTP/1.1 carries a trailer section only with chunked coding
(RFC 9112 §7.1), a length-framed message ends with its last body byte (§6.3),
and the framing cannot become chunked once the header section is sent.
`pkawa::handle_trailer` validates, elides and queues the trailer block as for
any message, so `H2BlockConverter` forwards it to an H2 peer as a HEADERS
frame with END_STREAM. `ConnectionH1::poll_write_target` (`h1.rs`) calls
`ConnectionH1::drop_length_framed_trailers` before its `kawa.prepare`, which
logs and counts what `kawa::h1::framing::drop_length_framed_trailers` does: for a
`BodySize::Length` message whose queue ends with a trailer block (the
`Header` blocks before a closing `Flags { end_header, end_stream }` that do
not follow a header section's `StatusLine` or `Cookies`), it removes the
fields and clears `end_header`, so kawa's H1 serializer writes nothing after
the body, for a request to an H1 backend and a response to an H1 client.
RFC 9110 §6.5.1 lets a recipient discard trailers; each dropped block logs a
`warn!` and increments `h2.trailers_dropped_content_length`, at the write, so
a stream reset before it is not counted. An H2 trailer block is queued whole
and kawa's H1 serializer drains the queue in one pass, so a block is never
split across writes. Before sozu-proxy/sozu#1730 the fields and a closing
empty line were written after the body. Pinned by
`a_length_framed_message_writes_no_trailer_to_an_h1_peer`,
`a_length_framed_header_section_is_not_taken_for_trailers`,
`a_length_framed_header_section_ending_with_cookies_is_not_taken_for_trailers`,
`a_header_only_head_response_is_not_taken_for_trailers` (`h1.rs`),
`a_length_framed_trailer_block_reaches_an_h2_peer` (`converter.rs`),
`handle_trailer_filters_and_keeps_a_length_framed_block` (`pkawa.rs`) and
`test_h2_length_framed_request_trailers_keep_h1_backend_framing`
(`crates/testing/e2e/src/tests/h2_security_header_injection.rs`).

**An H2 trailer block is kept whatever room the body leaves.** One DATA frame
of 16384 bytes fills the buffer of its stream, and stays there while the peer
it goes to does not read, or keeps its window closed. The trailer HEADERS frame
behind it is not flow-controlled (RFC 9113 §6.9), and nothing can put it back
once it is decoded: `kawa::h2::headers::decode_trailers` writes each name and
each value into the buffer when it has room for it whole, and into an
allocation of its own otherwise. `pkawa::MAX_TRAILER_BYTES` bounds what a
stream may hold that way. A block refused for want of room used to reset the
stream, as a malformed one does. Pinned by
`trailers_are_kept_whatever_room_the_body_leaves`
(`crates/kawa/src/protocol/h2/headers.rs`) and, end to end, by
`test_h2_request_trailers_behind_a_full_buffer` and
`test_h2_response_trailers_behind_a_full_buffer_h2_client`
(`crates/testing/e2e/src/tests/h2_security_header_injection.rs`).

**No end-of-body framing or trailer section follows the head of a response
without a body towards an H1 client.** A response to HEAD, a 204 or a 304 has no body by definition
(RFC 9110 §9.3.2, §15.3.5, §15.4.5), and an H1 client reads it as ending with
its header section whatever its framing fields say (RFC 9112 §6.3 rule 1), so
any byte after the head is read as the next response on a keep-alive
connection. The end of an H2 backend stream, an empty DATA frame or a trailer
HEADERS frame, queues `Flags` that kawa's H1 serializer writes as the last
chunk `0\r\n` under chunked framing, and as the trailer fields and an empty
line. For a
`Position::Server` pass whose `HttpContext` holds a HEAD method or a 204 or
304 status (`ConnectionH1::response_has_no_body`), `ConnectionH1::poll_write_target`
calls `ConnectionH1::drop_bodiless_response_framing` after
`drop_length_framed_trailers` and before its `kawa.prepare`, which logs and counts what
`kawa::h1::framing::drop_bodiless_response_framing` does: every block
after the header section (the last queued `StatusLine` up to its first
closing `Flags { end_header }`, or the whole queue once the head is written) loses
its `Header` fields and its `Flags` lose `end_body`, `end_chunk` and
`end_header`, so for a stream ended by a trailer HEADERS frame or an empty
DATA frame nothing is written after the head. Each dropped trailer
block logs a `warn!` and increments `h2.trailers_dropped_no_body`; a
`Content-Length`-framed one is still dropped and counted by
`drop_length_framed_trailers` first.

An H1 backend may write `Transfer-Encoding: chunked` in a 1xx, a 204 or a 304
all the same. kawa's H1 parser ends such a response at its head, so the last
chunk that may follow it is not forwarded, and a client that takes the field at
its word waits for one until it gives up: Python's `http.client` (`requests`,
`urllib3`) and OkHttp do. `ConnectionH1::poll_write_target` therefore takes the
field out of these three with
`kawa::h1::framing::drop_bodiless_transfer_encoding`. A server MUST NOT send it
in a 1xx or a 204 (RFC 9112 §6.1), and a 304 does without it. A response to HEAD
of any other status keeps it, as the same section allows. Pinned by
`a_response_without_content_says_no_transfer_encoding`
(`crates/kawa/src/protocol/h1/framing.rs`), by `kawa_h1_walk`
(`crates/testing/sim/tests/kawa_h1_walk.rs`) and by
`test_h1_a_response_without_content_says_no_transfer_encoding`
(`crates/testing/e2e/src/tests/h1_security_tests.rs`).

An H2 client gets no `content-length` in a 1xx or a 204, whichever protocol the
backend speaks. A server MUST NOT send one there (RFC 9110 §8.6), but some
HTTP/1.1 backends do, and a client built on nghttp2, such as curl, refuses the
whole response for it. `drop_content_length`
(`crates/kawa/src/protocol/h2/converter.rs`) takes it out as the head is written.
An H1 client gets it as the backend sent it: it ends these responses at their
head whatever the field says. Pinned by
`a_1xx_and_a_204_are_written_without_a_length` (same file).

A client that speaks HTTP/1.0 knows neither interim responses nor chunks.
`ConnectionH1::fit_http10_client`, the last call before `kawa.prepare`, takes both
out of what it is sent, the chunks with
`kawa::h1::framing::drop_chunked_framing`. What becomes of its connection is in
`crates/proto/src/protocol/kawa_h1/LIFECYCLE.md`.

`kawa::h2::headers::decode_head` gives a response with no content by definition no
framing: a response with a 1xx, 204 or 304 status, or to HEAD (which
`HttpContext::on_response_headers` has already marked `Terminated`), whose
header section arrives without END_STREAM gains no `Transfer-Encoding:
chunked` field and no chunked framing (RFC 9112 §6.1 forbids the field in a
1xx or 204). A `content-length` the backend sent is removed from a 1xx or a
204, where a server MUST NOT send it, and passed through on a 304 or a
response to HEAD (RFC 9110 §8.6), also when the HEADERS frame carries
END_STREAM: the END_STREAM check that refuses a non-zero `content-length` as
PROTOCOL_ERROR exempts every response with no content, as RFC 9113 §8.1.1
allows, and a response with no content that arrives with neither gains no
`Content-Length: 0`, which on a 304 or a response to HEAD would state that the
selected representation is empty. Before sozu-proxy/sozu#1791 a response to
HEAD was not exempt, so the client got a 502, or a `Content-Length: 0` when the
backend sent no `content-length`. A 1xx is interim: like kawa's H1 parser,
`handle_header` marks it complete (`ParsingPhase::Terminated`) at its head, and
the final response follows on the same stream once the frontend has written
it (`ConnectionH2::handle_1xx_reset` on an H2 frontend). A 204, a 304 or a
response to HEAD whose HEADERS frame carries END_STREAM is complete there, like
any message that ends its stream; one that would end it on a 1xx is malformed
(RFC 9113 §8.1) and refused as a stream error. Without END_STREAM, a 204, a
304, a response to HEAD or any other response whose `content-length` is 0
stays open (`ParsingPhase::Body`) until the backend ends its
stream with an empty DATA frame or a trailer HEADERS frame (RFC 9113 §8.1):
released at its head, the backend stream would be reset by
`ConnectionH2::end_stream` while those frames were in flight, and the
closed-stream check of `ConnectionH2::handle_read` would answer the trailer HEADERS
with GOAWAY(STREAM_CLOSED), ending every stream of the backend connection; an
H2 frontend would also have sent the head without END_STREAM and retired the
stream, so the client never saw it end. The backend's END_STREAM is what ends
the response for every frontend: an H1 client reads the head alone, as above,
and an H2 client receives the head without END_STREAM, then an empty DATA
frame or the trailer HEADERS frame carrying it. A `:status 101` is malformed
in HTTP/2 (RFC 9113 §8.6): `decode_head` refuses it as a stream error
(PROTOCOL_ERROR), so the client gets a 502 rather than an upgrade attempt.
Before sozu-proxy/sozu#1776 such a head gained `Transfer-Encoding: chunked`
and chunked framing, and a 1xx never completed, so an H1 client read a chunked
103 and never the final response. Pinned by
`a_bodiless_h2_response_gains_no_transfer_encoding_towards_an_h1_client`
(`h1.rs`), `a_101_response_is_a_stream_protocol_error`
(`crates/kawa/src/protocol/h2/headers.rs`),
`test_h2_bodiless_response_head_has_no_transfer_encoding`,
`test_h2_bodiless_response_ends_the_h2_client_stream`,
`test_h2_bodiless_response_end_keeps_the_backend_connection`,
`test_h2_response_ended_by_its_head_frees_the_h1_client`,
`test_h2_backend_interim_response_reaches_the_client`,
`test_h2_backend_101_is_a_bad_gateway` and
`test_h2_head_response_with_end_stream_keeps_the_backend_content_length`
(`crates/testing/e2e/src/tests/h2_security_header_injection.rs`).

DATA carrying a payload on a 204, a 304 or a response to HEAD therefore
reaches `ConnectionH2::handle_data_frame` (`h2.rs`) while the backend stream is
still linked, whether it arrives in the read of the head or later.
`handle_data_frame` classifies the backend response
(`ConnectionH2::backend_response_content`), where
`ConnectionH2::content_length_exempt` skips the `content-length` checks for
these responses. It skips them for a response only: on the server side
`HttpContext::status` is the status of the response, which a backend may start
before the request body has arrived, and a 100 or a 103 used to exempt the
request still being read from its own `content-length` (pinned by
`a_response_status_never_exempts_the_request_from_its_content_length` (`h2.rs`)
and `test_h2_interim_response_keeps_the_request_content_length_check`
(`crates/testing/e2e/src/tests/h2_security_header_injection.rs`)). A 204 or a 304 cannot carry content (RFC 9110 §15.3.5,
§15.4.5), so a payload makes it malformed (RFC 9113 §8.1.1): the backend
stream is reset with PROTOCOL_ERROR before the payload is queued, and
`h2.bodiless_response_data_reset` is incremented. An H1 client that was
already written the head then sees the connection close (RFC 9112 §8); one
that was not gets a 502 from `forcefully_terminate_answer`. A response to HEAD
only SHOULD NOT carry content (RFC 9110 §9.3.2): its windows are credited, the
payload is never queued, as kawa's H1 parser leaves the bytes an H1 backend
sends after such a head unread, and `kawa::h2::body::discard_data` drops it
from the end of the stream buffer (`storage.end` moves back by the frame's wire
length) rather than keep it behind `storage.head`. Only the frontend consuming a queued block frees that
space, and no block refers to a discarded payload, so a payload larger than the
buffer would otherwise remove READABLE from the whole backend connection
before the stream's END_STREAM, stalling every stream it carries. The stream
then ends with the backend's END_STREAM like any other. Before
sozu-proxy/sozu#1772 the payload was written after the head, with a chunk-size
line under chunked framing. Pinned by
`a_backend_response_content_is_forbidden_for_204_and_304_and_discarded_for_head`,
`a_204_response_carrying_data_resets_its_backend_stream_and_a_head_response_discards_it`
(`h2.rs`),
`a_bodiless_response_writes_nothing_after_its_head_to_an_h1_client`,
`a_bodiless_response_trailer_block_queued_after_its_head_is_dropped`,
`a_response_has_no_body_for_head_204_and_304_only` (`h1.rs`),
`test_h2_bodiless_response_trailers_keep_h1_client_framing`,
`test_h2_bodiless_response_data_never_reaches_h1_client`,
`test_h2_head_response_with_large_data_completes` and
`test_h2_head_response_with_large_data_keeps_the_backend_connection`
(`crates/testing/e2e/src/tests/h2_security_header_injection.rs`).

After the PROTOCOL_ERROR reset of a 204 or a 304, a frame the backend had
already sent on that stream is ignored as RFC 9113 §5.1 requires, by the
`H2StreamTable::was_reset_locally` branch of
`ConnectionH2::handle_header_state` described in §8.2: a trailer block, in one
HEADERS frame or split over CONTINUATION frames, is decoded for HPACK and
discarded, and the backend connection keeps its other streams. Before
sozu-proxy/sozu#1784 (sozu-proxy/sozu#1783) the CONTINUATION of a split
trailer block was taken for a standalone frame and answered
GOAWAY(PROTOCOL_ERROR), ending every stream of the backend connection; a
trailer in one HEADERS frame was already ignored. Pinned by
`a_trailer_after_the_reset_of_a_204_carrying_data_is_ignored` (`h2.rs`).

### 8.5 Stale-upstream replay (`ReplayOnFreshBackend`)

`end_stream_decision` splits "the backend closed without answering" in four,
on three questions: did the request reach the upstream, is it replayable, and
was it encoded for an H2 upstream?

| Request state | Upstream answered | Action |
|---|---|---|
| untouched (`!front.consumed`, `!front_bound_to_backend`), a replay whose dial failed included | no | `Reconnect` — re-link and dial another backend with the front kawa as the first routing left it (not routed again) |
| encoded for an H2 backend, unsent (`!front.consumed`, `front_bound_to_backend`) | no | `SendDefault(502)` — its frames belong to that connection |
| written, replayable | no | `ReplayOnFreshBackend` — re-link and re-serialize the captured bytes |
| written, not replayable | no | `SendDefault(502)` |

A `Reconnect` also empties the back kawa and its storage (`Stream::relink`,
`stream.rs`). Nothing of the request left, so what the lost connection said
answers nobody: a backend can reset a connection that it kept open behind the
start of a response. The response of the next backend used to be parsed behind
these bytes, and the client got the two heads in one, or a 502 or a 507 when
they did not parse or filled the buffer. Pinned by
`a_request_sent_elsewhere_gets_nothing_of_the_first_backend` (`mod.rs`).

An H2 backend's write pass HPACK-encodes the request into `front.out` and pops
its blocks (`kawa.prepare`) before any byte is written, and the socket may take
none of them. `front.consumed` is then still false, but the request is no
longer untouched: its frames carry that connection's stream id and field blocks
encoded against that connection's encoder table, and the blocks are gone, so it
can be neither sent on nor encoded for another connection. Re-linked, it used
to go out first on the new connection — possibly one `Router::plan_connect`
shares with the other streams of the same frontend connection — where the
block decodes against another table: another request's indexed fields, or a
COMPRESSION_ERROR/PROTOCOL_ERROR that takes the whole connection down
(sozu-proxy/sozu#1632). Both stay within one frontend connection, since a
backend connection belongs to one `Mux` session. `Stream::front_bound_to_backend`
records it: set by the `Position::Client` prepare of
`ConnectionH2::poll_write_target` when it leaves output, cleared with the front
kawa where a slot takes a new request (`Context::create_stream`'s reuse,
`ConnectionH1`'s keep-alive reset). `ConnectionH2::handle_goaway_frame` reads
it too: a stream above `last_stream_id` was not processed (RFC 9113 §6.8), but
a bound one is answered a whole `503` (the backend refused it unprocessed,
RFC 9110 §15.6.4) instead of re-linked
(`an_h1_client_behind_a_goaway_refusing_its_encoded_request_gets_a_response`).
So is one that was sent (`front.consumed`), for an HTTP/1.1 client
(`a_sent_request_that_a_goaway_refuses_is_refused_to_its_client`). For an
HTTP/2 client that one gets REFUSED_STREAM, which tells the client that it may
send the request again. REFUSED_STREAM cannot serve both
(`Endpoint::is_http2`): its answer, `forcefully_terminate_answer`, is an empty
response kawa in `Error`, which an H2 frontend turns into a RST_STREAM, but on
which an H1 frontend closes the connection without a word. As defense in depth,
`ConnectionH2::start_stream` refuses a request whose `front.out` already holds
output, before allocating an id. An H1 backend never sets the flag: its output
is protocol bytes a fresh H1 connection sends as they are, so its untouched
requests keep `Reconnect`. Re-encoding from the kawa is not possible without
keeping a copy of every request's blocks on the nominal path; hyperium/h2
avoids the question by encoding at send time (`FramedWrite::buffer`). Pinned by
`a_request_encoded_for_a_backend_is_refused_on_goaway_not_relinked`,
`a_request_encoded_for_a_lost_backend_is_answered_not_relinked`,
`a_request_encoded_for_one_backend_never_reaches_another` (`h2.rs`, red on
`d5161919`), `a_request_encoded_for_an_h2_backend_is_not_reconnected` and
`an_untouched_request_prepared_for_an_h1_backend_is_still_reconnected`
(`stream.rs`).

`ReplayOnFreshBackend` exists because an H1 connection at rest can be
closed by its peer, with no event sozu has processed yet. The next
request is written onto that socket, the read returns EOF, and before
sozu-proxy/sozu#1442 the session answered `502 Bad Gateway` in well under a
millisecond — a fast wrong answer no latency budget can see. Measured
2026-09-22 with only this decision reverted: 25 failures over 576 pooled
`test_issue_806` trials, 4.3% per trial, 25 red runs of 25; 25 green runs of
25 with the replay in place. (`repeat_until_error_or` stops at the first
failure, so a run performs between 1 and `n` trials, not `n`.)

The boundary is **no response byte has been received**, because nothing was
observed by the client, so re-issuing is unobservable. It is narrowed by four
further conditions, the first three carrying their precedent and the fourth a
memory bound:

- **Connections that served before only.** `ConnectionH1::reused_from_pool` is set on the
  `KeepAlive -> Connected` transition in `start_stream` and nowhere else, and
  only that path arms the capture. This is pingora's `RetryType::ReusedOnly`.
  It is a POLICY, not a diagnosis: sozu cannot tell a connection closed at rest from
  an origin that half-closed after processing the request, or from one that
  crashed mid-request — `ConnectionH1::handle_read` treats every `size == 0`
  alike, and an empty back buffer proves only that no response byte arrived.
  Restricting the replay to these connections narrows it to the case where
  an unobserved idle close is plausible; the idempotence condition below is
  what makes re-issuing permissible at all.
- **Idempotent methods only** (`Method::is_idempotent`, RFC 9110 §9.2.2).
  nginx keeps `non_idempotent` out of the `proxy_next_upstream` default;
  pingora's default `error_while_proxy` vetoes `!method.is_idempotent()`.
  `Method::Custom` — which is how sozu parses `PATCH`, and, since
  sozu-proxy/sozu#1451 made `Method::new` case-sensitive, also how it parses a
  lowercase `get` — counts as non-idempotent. A non-canonical spelling is
  therefore NOT replayable: the origin receives those exact bytes and may give
  them semantics of its own. Enforced TWICE since sozu-proxy/sozu#1450:
  `Stream::arm_upstream_replay` refuses to capture a non-idempotent request at
  all, so it spends no capture budget, and `can_replay_on_fresh_upstream`
  keeps its own conjunct as defense in depth. The method is known at arm time
  — `HttpContext::on_request_headers` sets it during the frontend parse, and
  `Router::plan_connect` routes on it before reaching `start_stream`.
- **One front buffer.** `ConnectionH1::capture_request` copies the bytes it hands the
  socket into `Stream::retry_buffer` before `kawa::Kawa::consume` drops them,
  and truncates the capture to `None` past `front.storage.capacity()`. HAProxy
  states the same trade: retrying past `conn-failure` "requires to allocate a
  buffer and copy the whole request into it", and "Requests not fitting in a
  single buffer will never be retried". That guard bounds the capture's
  *length*, not its capacity: the copy grows through `Vec::reserve`, which
  allocates `max(2 * old_capacity, required)`, so a capture assembled over
  several partial writes can have allocated twice what it carries (measured:
  one 16393-byte write gives `len/cap 16393/16393`, `[8192, 8192, 9]` gives
  `16393/32768`). Every heap figure here says which of the two it is.
- **Capture budget available** (`MAX_ARMED_REPLAY_CAPTURES`, `stream.rs`, 512
  per worker). A capture is a plain allocation on the global allocator,
  outside the buffer `Pool`, so no `max_buffers` accounting sees it. Its only
  bound used to be transitive — a capture exists only on a live `Stream` and
  `Stream::new` takes two `BufferSource::checkout` calls onto the same `Pool`, so `max_buffers / 2` of
  them, ≈8.2 MB carried at the defaults and linear in `max_buffers` from
  there. The ceiling makes it a constant instead: `512 * 16400` ≈ 8.4 MB
  carried, ≈16.8 MB allocated, whatever `max_buffers` becomes. 512 sits just
  above the 500 the defaults can reach, so a stock deployment replays exactly
  what it replayed before. Past the ceiling `arm_upstream_replay` installs no
  buffer and increments `backend.retry.captures_declined`; the request
  proceeds un-replayable and a stale upstream answers the 502 it answered
  before the replay existed. Nothing is refused and no frontend parks — which is
  precisely what pool-allocating the captures would have cost under the same
  memory pressure, and why they are not pooled. The charge is owned by the
  `ReplayCapture` newtype and released by its `impl Drop`, so it is released
  wherever the capture is, including the `Stream` simply being dropped.
  `Stream::recycle` drops it with the request: an HTTP/2 connection can keep a
  recycled slot for as long as it stays open.
  `doc/configure.md`'s "Capture budget" carries the operator-facing version.

The copy belongs to the attempt that armed it: `Router::plan_connect` drops
what the attempt before left (`Stream::forget_upstream_replay`). A kept
connection lost before it took a byte leaves its copy armed and empty, its
request is untouched (`Reconnect`), and the connection dialled next copies
nothing. Kept, that copy made the request replayable once the dialled backend
had taken it and closed: the replay sent nothing to a third backend, and the
client waited for its response until a timeout. Pinned by
`a_copy_kept_for_a_replay_does_not_outlive_its_attempt` (`router.rs`).

The cluster's `max_connection_attempts` is what bounds how many times a replay
may be RE-ISSUED, but it
is no longer the only thing that decides whether a replay happens at all —
the capture budget above can decline the capture before any of this is
reached. Given a capture, the capture is *taken*, not cloned, so it does not
survive its own replay. The replay goes on a new connection
(`Stream::wants_new_connection`, `stream.rs`), where a request is not replayed, so
the twenty connections that a backend left closed behind it cost a request one
attempt and not twenty. One case is left: a backend at its `max_connections` may
have no new connection, so the replay takes another one at rest there,
`start_stream` arms a fresh capture on its `KeepAlive -> Connected` transition, and the
request may be replayed again. The bound on that is the re-link going back
through `Router::plan_connect`, whose
gate of `stream.attempts` against `max_connection_attempts` (5 by default,
`crates/command/src/config.rs`) answers 503 once the budget is spent.
`backend.retry.stale_upstream` can then increment more than once for one client
request.

`Router::plan_connect` skips `route_from_request` on a replay — `front.consumed` is
the discriminator — because routing already ran and its rewrites are baked
into the captured bytes. Re-running it against a drained front kawa cannot
reproduce them, and whatever the next `prepare` emitted would land BEHIND the
replayed bytes (`prepare` appends; `queue_upstream_replay` prepends) as a
second partial copy of the request. A replay whose `cluster_id` did not
survive, and one whose cluster switched to `http2` between attempts, are both
refused through `BackendConnectionError::ReplayRefused` and answered 502 —
what the stream would have received before the replay existed. The second
refusal reads `front.out`, not `front.consumed`: HTTP/1.1 bytes are there
whether the replay comes straight from its stale upstream or from a dial that
failed (`a_replay_is_refused_when_its_cluster_became_http2`, `router.rs`).

`Router::plan_connect` then clears `front.consumed`: no byte of the new attempt
has left, and what a replay sends is whole again in `front.out`. A replay whose
dial is refused or times out is therefore linked to the next backend
(`Reconnect`), within the same attempt budget as any request that no backend
took. The flag used to stay set through that dial, and the first backend that
refused the replay answered it 502 while others could serve it. Pinned by
`a_replay_whose_dial_is_refused_goes_to_the_next_backend` (`router.rs`) and
`test_a_replayed_request_survives_refused_backends_{h1,h2}`
(`backend_failover_tests.rs`).

It skips it on a `Reconnect` too, and for a reason that does not need a drained
kawa: the front kawa of an untouched request is intact, but it is the one
routing already edited in place, and routing is not idempotent on it. An
operator request header edit with a value is inserted before the end-of-headers
flag with no record of having run, so a second pass would send the header once
per attempt; an edit that deleted a header has already run, so the Basic-auth
check and the header predicates of the frontend lookup, which read
`front.blocks`, would no longer see it. The discriminator is `Stream::attempts`
read before `plan_connect` counts the attempt: it is zero when a request starts
(`Context::create_stream`, the H1 keep-alive reset) and a stream only returns to
`Link` after an attempt that routed it — every routing error ends in a default
answer — so every re-link of the same request, whichever path queued it (the
H1 and H2 `Reconnect`, the failed `connect(2)` re-queue, the re-link after a
backend GOAWAY), reuses the cluster, the affinity key, the access-log tags and
the response edits the first routing left on the stream's `HttpContext`. Backend
selection and the per-(cluster, source-IP) gate still run on every attempt.
`a_retried_dial_inserts_an_operator_request_header_once` (`router.rs`) pins it.

The captured bytes are PREPENDED to `front.out`, because `out` need not be
empty: a partial `socket_write_vectored` leaves the refused remainder queued
(`kawa::Kawa::consume` pushes the partially consumed store back to the front),
and appending behind it would put `[tail][head]` on the wire. Once queued they
live in `front.out` as an owned `kawa::Store::Alloc` — still off-pool, and no
longer charged to the capture budget, which `queue_upstream_replay` releases
as it takes the capture. That window is bounded by `max_connection_attempts` and by the
same one-front-buffer limit the bytes were captured under, and it is not
separately accounted.

Replaying the serialized form rather than re-running the block converter makes
the retried request byte-identical to the first attempt: same `Sozu-Id`, same
`X-Forwarded-*`, so one access-log line still describes one client request.
`backend.retry.stale_upstream` counts each replay, labelled with the cluster
and the stale backend.

---

## 9. Known Invariants Checklist

Mechanical list of invariants. A reviewer can check each one on a PR that
touches `h2.rs`, `mod.rs`, or `stream.rs`.

1. **Wire-map validity.** For every entry `(sid → gid)` in the wire map
   (`H2StreamTable.streams`), `gid < context.streams.len()`.
2. **Backend index consistency.** If
   `context.streams[gid].state == StreamState::Linked(token)`, then
   `context.backend_streams[&token]` contains `gid`. Asserted under
   `debug_assertions` at the end of `Mux::ready_inner`. The converse
   holds for every non-empty entry; an emptied entry is capacity kept for the
   next link (#1583) and must name a connection still in `router.backends`.
3. **`expect_write` validity.** If
   `expect_write == Some(H2StreamId::Other { gid, .. })`, then
   `gid < context.streams.len()` and the slot at `gid` is not `Recycle`. Every
   stream-removal site MUST null `expect_write` out before returning; the helper
   is `remove_dead_stream` (`h2.rs`). Manual-removal sites (§5.4) must
   replicate the check inline.
4. **`expect_read` validity.** Same as (3) for `expect_read`.
5. **Recycled slot cleanliness.** A `StreamState::Recycle` slot has cleared
   `front`, `back`, `front.storage`, `back.storage`, reset metrics
   (the slot-reuse branch of `Context::create_stream`, `mod.rs`).
6. **No stale `Linked` after backend close.** Before transitioning a stream away
   from `Linked(token)`, call `unlink_stream` (`mod.rs`) or
   `remove_backend_stream` (`mod.rs`) to keep the reverse index honest.
7. **No duplicate QUEUED RST_STREAM.** Scoped to the queued path, which is
   not every RST_STREAM this proxy emits. `H2BlockConverter` serializes one
   straight into `kawa.out` from its `initialize` chokepoint, from the
   trailer-error arm, and from the HPACK over-budget abort of a response;
   `ConnectionH2::end_stream` queues a `Cancel` frame in the ordered output
   queue directly. Those four sites bypass the queue and this invariant says
   nothing about them — each carries its own `rst_sent_contains` guard instead.
   On the queued path, `H2ControlTx::enqueue_rst` (`h2_control_tx.rs`) is the
   chokepoint: it inserts the id into `rst_sent` and short-circuits when the
   insert reports the id was already present, so the same stream cannot be
   queued twice. Callers that must not re-emit consult
   `self.stream_table.rst_sent_contains(sid)` directly.
   Cited by symbol rather than by line on purpose — the enforcement is one
   `HashSet::insert` whose surrounding statements are generic, so a line
   number here would anchor on text that says nothing about the rule. Do not
   convert it back.
8. **No new streams during drain.** `ConnectionH2::create_stream` and
   `ConnectionH2::start_stream` both short-circuit when `self.drain.draining()`
   (`h2.rs`).
   Cited by symbol rather than by line on purpose — in each method the guard
   precedes every stream allocation and is the only `drain.draining()` test in
   the body, so the method name locates it as precisely as a range did while
   surviving every insertion above it. Measured: a 21-line insertion into
   `ConnectionH2::initiate_close_notify` moved the two ranges this replaces onto
   `self.flush_tls_records()` and a bare `context` argument, and both still
   RESOLVED — `--root` flagged neither. Only the drifted-citation rule, which
   `ci.yml` supplies a `--base` for on a pull request, would have caught them,
   and what it then asks for is a re-anchor: exactly what sozu-proxy/sozu#1501
   and #1497 each performed faithfully on this file's HEADERS citation and each
   landed on the wrong statement. Do not convert it back.
9. **Connection-level timer resets only on application activity.** H2 control
   frames (PING / WINDOW_UPDATE / SETTINGS / RST_STREAM) do **not** push
   `ConnectionH2.timeout_deadline` out. `arm_timeout()` has exactly three call
   sites: DATA payload (the `H2StreamId::Other` arm of `poll_read_target`), HEADERS
   (inside `handle_headers_frame`), and the `H2StreamId::Other` arm of
   `handle_write`, gated on `size > 0` — outbound application data is activity
   too, and that third site is why the READ path alone does not describe the
   invariant.
   The third site used to be the first statement of `write_streams`, and there
   the invariant was false in exactly the case it exists for
   (sozu-proxy/sozu#1489). Reaching `write_streams` is not evidence that
   application data is being written: `writable()` dispatches into it for every
   proxying state, and a connection whose only queued output is the PING or
   SETTINGS acknowledgement `flush_pending_control_frames` just drained is in
   `H2State::Header` like any other. So a PING-only peer renewed the connection
   deadline indefinitely — the Slowloris shape this invariant refuses — while
   WINDOW_UPDATE, which queues no acknowledgement and therefore gave the write
   path nothing to do, correctly did not. Keying the arm on a real stream id
   AND on bytes the socket took is what makes a control frame reach none of the
   three.
   Pinned by `a_ping_only_peer_does_not_postpone_the_connection_deadline`,
   `a_settings_only_peer_does_not_postpone_the_connection_deadline`,
   `a_reset_does_not_postpone_the_connection_deadline`,
   `a_write_pass_that_moves_stream_bytes_arms_the_connection_deadline` and
   `a_draining_write_pass_that_moves_stream_bytes_still_arms_the_deadline`.
   Each pairs its negative with a positive leg on the same connection: a build
   that never arms is the opposite defect — an unconditional session cap — and
   a "the deadline did not move" assertion alone cannot tell the two apart.
10. **Single `graceful_goaway` per session outside the final GOAWAY.**
    `Mux::shutting_down_inner` (`crates/proto/src/protocol/mux/mod.rs`) only calls it if
    `!self.frontend.is_draining()`; a second unconditional call would
    collapse the initial GOAWAY into the final one and disconnect
    in-flight streams. The one final GOAWAY `Mux::shutting_down_inner` sends
    itself goes through `ConnectionH2::goaway_before_forced_close`, and only
    once the forced-close deadline has elapsed and the session is closing
    anyway (invariant 31). That of an idle timeout goes through
    `ConnectionH2::goaway_before_idle_close`, which sends none behind another final
    one (§8.1).
11. **Frontend HUP defers close when output is pending.**
    `delay_close_for_frontend_flush` (`mod.rs`) must be consulted before
    returning `SessionResult::Close` so that unflushed TLS/GOAWAY records are
    not lost. It never delays the close for a client that is gone
    (`Mux::client_is_gone`): nothing is written of what the client's
    flow-control window holds back, so no failed write would end the wait, and
    the inner loop spun to its budget on the bytes still pending.
    Neither HUP check of `Mux::ready_inner` consults it while
    `Mux::frontend_exchange_in_flight` holds: it queues `close_notify` on its
    first line, and a half-closed client (RFC 9293 §3.6) is still owed the
    whole response ([#1779](https://github.com/sozu-proxy/sozu/issues/1779)).
    What a closed window holds back from a half-closed client delays no close
    either (`ConnectionH2::holds_stream_output`, `h2.rs`): the session used to
    wait for a WINDOW_UPDATE that could not come, until a timeout. Nor do a head
    or trailers that a backend has sent in part (`waits_for_fields`, `h2.rs`).
12. **Loop budget.** Every inner loop in `Mux::ready` and
    `drive_frontend_shutdown_io` bounds iterations at
    `MAX_LOOP_ITERATIONS = 10_000` (`mod.rs`). A `Mux::ready` call that
    reaches it after moving at least one stream byte per budgeted
    iteration, out to a peer or in from an H2 DATA frame, yields to the event loop with
    its readiness intact, and the server resumes it after the next poll
    (§7.4, step 6; [#1906](https://github.com/sozu-proxy/sozu/issues/1906)).
    Reaching it in `Mux::ready` without moving any does not drop output queued for a client that is still draining it: the
    session then waits for its next writable event, and closes on a second
    time with no byte written since (§7.4, step 6;
    [#1819](https://github.com/sozu-proxy/sozu/issues/1819)). In `ConnectionH1::handle_write`
    (`h1.rs`), a write that did not answer `SocketResult::Continue` never
    re-raises its own WRITABLE event: a `WouldBlock` is resumed by the
    kernel's next edge, and an `Error` or `Closed` leaves nothing to retry.
    It signals a pending write while the TLS socket still holds records only
    after a write that answered `Continue`; re-raising it after a blocked one
    spun the inner loop to the budget when a TLS client stopped reading
    ([#1780](https://github.com/sozu-proxy/sozu/issues/1780)).
    `ConnectionH2` follows the same rule through
    `ConnectionH2::ensure_tls_flushed`: it raises no synthetic WRITABLE when
    the latest socket write of the pass answered `WouldBlock`, and consumes
    the event instead ([#1788](https://github.com/sozu-proxy/sozu/issues/1788);
    see "Keeping the connection open is not re-arming it" below). On a TLS
    frontend an `Error` write also marks the channel dead
    (`FrontRustls::peer_reset`, `crates/proto/src/socket.rs`), so the records rustls
    still holds stop reading as a pending write on both protocols.
13. **Slots are popped in two places, and nowhere else.**
    `shrink_trailing_recycle` runs only from `Context::create_stream`
    (`mod.rs`): calling it from elsewhere can invalidate cached
    `GlobalStreamId` values (including `expect_write`/`expect_read`) that the
    caller is not prepared to re-check. `Context::release_idle_slots` runs
    only through `Mux::release_idle_slots`, as the last step of `Mux::ready`
    and `Mux::timeout` (`mod.rs`), once no caller holds an index, and it is
    handed the highest slot any connection still names
    (`Connection::slots_named`, `connection.rs`), below which it pops nothing
    (§6.4). A third site needs the same two guarantees: no `GlobalStreamId`
    live on the stack, and no slot popped under a wire-map entry, an
    `expect_read`/`expect_write` or an H1 connection's `stream`.
14. **Backend `active_requests` balance.** Every site that removes a stream
    outside `Connection::end_stream` must release the charge that stream's
    creation took (`ConnectionH2::cancel_timed_out_streams`,
    `ConnectionH2::handle_rst_stream_frame`,
    `ConnectionH2::handle_goaway_frame` and
    `ConnectionH2::tear_down_reset_stream`, which every
    `ConnectionH2::reset_stream` goes through; all `h2.rs`; and the
    backend-response parse error of `ConnectionH1::handle_read`, `h1.rs`, which
    ends its own stream through the inherent `ConnectionH1::end_stream`).
    Otherwise load-balancing counters drift monotonically. A stream Sōzu
    resets on a backend connection because of a frame the backend sent
    (WINDOW_UPDATE with a zero increment, DATA on a 204 or past its
    `content-length`, a PRIORITY self-dependency, a header block that fails to
    parse) leaves through the last of these: its unlink empties the
    `Context::backend_streams` entry the dead-backend sweep and the session
    teardown count their `StreamsEnded(count)` from, and the frontend's
    `Connection::end_stream` books nothing on a `Position::Server`, so only
    the explicit `StreamsEnded(1)` releases the charge. Like the other
    per-stream sites, it emits only on a `BackendStatus::Connected`
    connection, the status `Connection::start_stream` charges on. Pinned by
    `invariant_14_a_backend_provoked_stream_reset_releases_its_charge`
    (`h2.rs`).

    A connection that Sōzu drops (`force_disconnect`) is
    `BackendStatus::Disconnecting` until the sweep of the next iteration, and the
    client side can end a stream of it in between, when it writes the last byte
    of a response that was whole. `Connection::end_stream` releases that charge as
    well, for a stream that the connection carries: the sweep counts the ones that
    are still linked, and misses it. Pinned by
    `a_stream_that_ends_on_a_connection_being_dropped_gives_its_charge_back`
    (`h2.rs`).

    The release must also be recorded **while the stream is still in the
    reverse index**, or by the site that removes it: `Mux::close_backend_connections`
    and the dead-backend sweep of `Mux::ready_inner` count their
    `StreamsEnded(n)` from `Context::backend_streams`, so a stream taken out
    of it first (`remove_backend_stream`) is counted by neither. That is why
    the closing arm of `ConnectionH1::handle_write` ends the backend stream
    through `Endpoint::end_stream` for every request it answers, as the
    keep-alive arm does, and not only for the lingering one: a complete
    response on a frontend that closes after it (client `Connection: close`,
    or the backend's) would otherwise leave one charge per request on the
    backend. Pinned by
    `a_complete_response_on_a_closing_h1_frontend_releases_the_backend_stream_charge`,
    `a_backend_response_that_does_not_parse_releases_the_backend_stream_charge`
    and their `*_charge_once` companions, which charge a second stream to the
    same backend so a double release reads as a wrong count instead of
    saturating at zero (`mod.rs`).

    The core does not perform the release; it **emits** it. Question 12 of
    [#1340](https://github.com/sozu-proxy/sozu/issues/1340) took
    `Rc<RefCell<Backend>>` out of `Position::Client`, which now carries an
    opaque `BackendId`, so no datapath site can reach the worker's registry.
    Each of them records a `BackendChange` on `Context::backend_deltas`
    through `Context::record_backend_delta`, and `Mux::apply_backend_deltas`
    is the single writer that performs them against
    `Mux::backend_registry`. The pair-assertions that used to sit at each
    site live in `BackendRegistry::apply`, where both halves are observable.

    That makes the invariant a property of one observable list rather than of
    six scattered mutations: summing a ledger's `StreamsStarted` against its
    `StreamsEnded` is the balance itself. `h2.rs`'s
    `invariant_14_*` tests reconcile it across the nominal, refused-start,
    `RST_STREAM`, backend-provoked reset, `GOAWAY` and idle-reap paths, and
    then apply the ledger and assert the counter returns to zero.

    Passive failure detection
    ([#1985](https://github.com/sozu-proxy/sozu/issues/1985)) rides the same
    ledger without touching the balance: `BackendChange::Observed` carries
    what the core saw on an established connection — the final status of a
    backend response, its last byte, or a connection that died owing one —
    to `Backend::record_observed_error` / `Backend::record_observed_success`
    (`crates/proto/src/backends.rs`). The core pushes one only when the connection's
    `BackendId::observes` it, which follows the cluster's `observe` at dial
    time: under the default `connect` nothing is pushed. The status and the
    last byte are recorded by `ConnectionH1::handle_read` and, on H2, by
    `ConnectionH2::handle_headers_frame` and `ConnectionH2::mark_end_of_stream`;
    the dead connection by the backend sweep in `Mux::ready_inner`, ahead of
    that connection's `StreamsEnded`. FIFO application keeps a response's
    verdict before the next selection reads the retry policy.

    How long each request waits for its answer
    ([#676](https://github.com/sozu-proxy/sozu/issues/676)) rides it as well, and
    moves no counter either. `Stream::awaited` (`Awaited`, `stream.rs`) says what a
    request waits for, and each change of it is one `BackendChange::Answer`:

    - **A connection.** A request that is put on a connection that is being opened
      is `Held` (`Context::record_stream_held`, called by
      `Connection::start_stream`). It is charged nothing yet, but it counts in
      `Backend::requests_given`. It is `Released` at the connect edge, with the
      charge, or `Withdrawn` when it leaves the dial in any other way. The wait of
      a dial that did not open stays known, so a backend that drops every `SYN`
      reads as slow.
    - **The rest of the request.** A request that is charged is `Due`, or `Released`
      as above. The backend is `Asked` for an answer when the last of it was written
      there: with the charge for a request that is whole by then, which
      `Stream::awaits_answer_from` tells, and for an upload when
      `ConnectionH1::handle_write` or `ConnectionH2::poll_write_target` has sent the
      end (`BackendId::end_request_into`). Until then a backend that says nothing may
      wait for the client, and it is not silent.
    - **An answer.** The request is reported once more: `Came` with the time and the
      status when the head of its final answer is parsed (`BackendId::time_answer_into`,
      called by `ConnectionH1::handle_read` and `ConnectionH2::handle_headers_frame`; an
      interim head says nothing, except a `101`), or `Failed` or `GivenUp` when it
      ends without one. The time starts where the backend is `Asked`, so neither the
      dial nor the time that the client takes to send is in it, and it is
      `Context::now` at both ends: no clock is read for it. An answer that comes
      before the end of its request is timed from the charge, and an upload that ends
      without one reports no time.

    Whoever reports takes `Stream::awaited`, so a request reports once. An end is
    `Failed` when the backend is why: the connection died, the backend reset the
    stream or closed it with an error, its answer does not parse, or it stayed
    silent with the whole request until the timeout. Everything else is `GivenUp`,
    and so is the request on an HTTP/1.1 connection that had served others and that
    died without a byte for this one: the backend may have closed it at rest
    (`Connection::may_have_closed_at_rest`). `Connection::end_stream` reports
    `GivenUp` by default, so a site that knows better calls
    `Context::record_unanswered` **before** it ends the stream anywhere: behind
    that, the client side may have given the slot to another request, or the
    request to another backend. `RequestLatency`
    (`crates/proto/src/request_latency.rs`) makes one figure of it. Pinned by
    `a_request_to_an_http1_backend_is_timed_once_however_it_ends`,
    `a_request_counts_on_its_backend_while_the_connection_opens`,
    `a_request_is_timed_from_when_its_connection_opens` (`mod.rs`),
    `a_request_to_an_http2_backend_is_timed_once_however_it_ends` (`h2.rs`) and, for a
    request that comes during a soft stop,
    `a_request_sent_during_a_soft_stop_counts_on_its_backend_until_it_ends`
    and, for an upload, `an_upload_is_timed_from_when_the_last_of_it_left`
    (`crates/proto/src/http.rs`);
    `BackendRegistry::apply` asserts that no charge is released before its
    request has reported, and `Context::await_from` that a request has left one
    backend before it goes to another.

    Two ordering rules the emit/apply split has to keep, both load-bearing:

    * **Drain before any read.** The load balancer `Router::backend_from_request`
      reaches through its `BackendSelector` is the only reader of
      `active_requests`, `active_connections`, `connection_time` and
      `request_latency` on this path. `Mux::ready_inner` drains immediately before each
      `Router::plan_connect`, and the four `Mux` wrappers that owe the timer wheel
      a reschedule (`ready`, `timeout`, `close`, `shutting_down`) drain on the
      way out. FIFO application plus drain-before-read leaves the counters at
      every read point exactly where mutating in place left them, saturation
      included. Both drains go through `BackendRegistry::apply_all`, which
      empties the queue as it performs it, so a second drain is idempotent
      rather than a double charge. It drains in place rather than taking the
      `Vec`, so the ledger keeps its capacity and the charge
      `Connection::start_stream` records on every request does not reallocate
      it (#1583).
    * **Selection reserves, failure releases.** `active_connections` is
      raised by selection itself, not by the dial: `BackendMap::reserve_backend`
      (`crates/proto/src/backends.rs`) takes the reservation under the same borrow as
      the choice, so the next selection weighs it before anything connects —
      the view a select-and-dial in one call gave, without the dial in the
      selector ([#1684](https://github.com/sozu-proxy/sozu/issues/1684)).
      `Mux::dial_backend` then connects to the reserved backend through
      `L7Proxy::dial` (`crates/proto/src/lib.rs`): the network belongs to the
      proxy, so a simulation can give the session another one. A
      `connect(2)` that fails is counted in `backend.connections.error` and
      pushes `BackendChange::DialFailed`, whose
      application releases the reservation and records the failure
      (`failures += 1`, `retry_policy.fail`); the drain before the next
      selection applies it, so that selection sees the backend exactly where
      a failed `Backend::try_connect` left it. A dial that connects keeps the
      reservation as its connection's count, and the connection's
      `ConnectionClosed` releases it. The one connection that never gets a
      `ConnectionClosed` is the one a WebSocket upgrade moves into a `Pipe`: it
      leaves `router.backends` with its `Backend` handle, and `Pipe::close`
      calls `Backend::dec_connections` itself. That is the single embedder-side
      write to `active_connections` outside the ledger. A connection that no pipe
      can take, because it is not an established HTTP/1.1 one, is released with
      the others (`Pipe::from_mux`).

      A dial that connects but is then abandoned releases it too
      ([#1713](https://github.com/sozu-proxy/sozu/issues/1713)). Every exit
      past a successful connect lives in `Mux::attach_dialed`:
      `Connection::new_h2_client` returning `None` (buffer pool exhausted),
      a refused `Connection::start_stream`, and the `register_socket`
      rollback, whose `Connection::release_start_stream_charge` pairs any
      `active_requests` charge `start_stream` took — none for a fresh dial,
      which is still `BackendStatus::Connecting` and was never charged.
      `Connection` has no
      `Drop`, so dropping the connection releases nothing; instead
      `Mux::dial_backend` pushes one `ConnectionClosed` for whichever of them
      returned `Err`, a single release point a new exit cannot bypass. It is
      not `DialFailed`: these are local failures, and recording one against
      the backend's `failures` and `retry_policy` would steer traffic away
      from a healthy backend. Before #1713 all three leaked the reservation,
      as they had leaked the count `Backend::try_connect` took before #1684.
      Pinned by
      `a_second_selection_observes_the_first_selections_reservation`,
      `power_of_two_weighs_every_reservation`,
      `a_failed_dial_releases_its_reservation_and_records_the_failure`,
      `a_synchronously_failed_dial_releases_its_reservation`,
      `a_successful_dial_counts_its_connection_once`,
      `an_h2_client_the_pool_cannot_build_releases_its_reservation`,
      `a_refused_stream_start_releases_its_reservation` and
      `a_socket_the_poller_refuses_releases_its_reservation` (`router.rs`).
    * **Charge only a stream that started.** `Connection::start_stream`
      records `StreamsStarted` *after* the inner start returns true. The
      pre-#1340 shape charged first and undid the charge on refusal; a ledger
      holding a `+1` and a compensating `-1` also reconciles to zero, so
      `invariant_14_a_refused_start_stream_charges_nothing` asserts the
      ledger is EMPTY rather than balanced.

      Moving the charge after the inner call **fixes a standing violation of
      this invariant on the H1 keep-alive path**, and is the one behaviour
      change here. The charge is guarded on `BackendStatus::Connected`, and a
      connection coming back out of the pool is `BackendStatus::KeepAlive`
      until `ConnectionH1::start_stream` flips it — so charging beforehand
      skipped the reuse entirely, while the matching `Connection::end_stream`
      released one (it runs before `ConnectionH1::end_stream` flips the status
      back, so its own guard passes). Every keep-alive reuse cycle net `-1`d
      the backend, `saturating_sub` floored it at zero, and a reused H1
      connection reported no in-flight request while it served one — biasing
      least-loaded and PeakEWMA balancing toward backends that are already
      busy. Pinned by `invariant_14_an_h1_keep_alive_reuse_is_charged`.

    The ledger is not core-only, and cannot be: a fresh dial's first streams
    link while the connection is still `BackendStatus::Connecting`, where
    `Connection::start_stream`'s `Connected` guard skips them. `Mux`'s
    `Connecting` -> `Connected` transition is what charges them, so it emits
    `StreamsStarted(n)` onto the same list — as do the dead-backend arm and
    session teardown (`Mux::close_backend_connections`, which `Mux::close` and
    the error-GOAWAY linger both run), each emitting the `StreamsEnded(count)`
    its `Context::backend_streams` entry owes. Both skip a connection still
    `BackendStatus::Connecting`: its streams were never charged, and a release
    for them would subtract from the `active_requests` other sessions raised on
    the same backend. The session-teardown skip is pinned by
    `close_does_not_release_a_charge_for_a_stream_linked_to_a_connecting_backend`
    (`mod.rs`). The health and latency writes
    (`Backend::failures`, `retry_policy`, `set_connection_time`) are NOT part
    of this balance and stay immediate at their embedder-side call sites,
    because the load balancer reads `retry_policy`. The retry policy and the
    connection-time average read no clock or ambient RNG: they take the
    pass's `Context::now`, and a failure draws its backoff jitter from the
    worker's `BackendMap` generator, the one that seeds every load-balancing
    policy. The connection time itself is still measured as
    `start.elapsed()`
    ([#1684](https://github.com/sozu-proxy/sozu/issues/1684)). Selection
    itself judges backoff windows and connection-time decay against the same
    `Context::now`, which `RegistrySelector` carries into
    `BackendMap::reserve_backend`.

    A `BackendId` names a session-scoped slot rather than the backend's id or
    address. A reload that replaces a registry entry mid-session builds a new
    `Rc`, which takes a new slot, so connections dialled before it keep
    charging the handle they were dialled against — the behaviour holding the
    `Rc` inside `Position::Client` used to give. Keying on the backend's name
    would split a balanced pair across two `Backend` values, leaving the
    superseded one charged forever and the fresh one saturating at zero.
    The slot also keeps the two identity fields a `BackendId` carries, read
    once when the session interns the backend, so minting the id for every
    later dial of it bumps a reference count instead of copying the backend's
    name into a fresh `Rc<str>`
    ([#1564](https://github.com/sozu-proxy/sozu/issues/1564)). The copy cannot
    go stale for the reason above: a replaced backend is a new `Rc` in a new
    slot. `a_redial_of_an_interned_backend_allocates_nothing` (`mod.rs`) pins
    the redial at zero allocations.
15. **Incremental scheduler — solo-bucket non-yield.** The converter
    (`H2BlockConverter::call`, `crates/kawa/src/protocol/h2/converter.rs`, DATA arm) must only yield after a
    DATA frame when `incremental_mode == true` _and_
    `incremental_peer_count > 1`. A solo incremental stream with no peer to
    interleave with must drain sequentially — otherwise `finalize_write`
    (`h2.rs` `fn finalize_write`) would withdraw `Ready::WRITABLE` on a clean
    pass (no `expect_write` set by the converter) and edge-triggered epoll would
    never re-fire. `ConnectionH2::poll_write_target` populates both fields per
    `kawa.prepare` from the pass census that
    [`H2Scheduler::begin_pass`](h2_scheduler.rs) built — `is_incremental` from
    `H2Scheduler::priority`, the peer count from
    `ReadyIncrementalCensus::incremental_peer_count`. The `> 1` comparison
    itself stays in the converter. Only the `next_closes_stream` term of that
    expression is immovable — it reads `kawa.blocks.front()`; the first two
    conjuncts could collapse into one scheduler-computed `may_interleave`,
    leaving `may_interleave && !next_closes_stream` here with the look-ahead
    untouched. That is deferred because editing the converter forfeits this
    step's byte-identity with its parent, which is the evidence for its
    no-new-copy claim — not because the collapse is unsound.
16. **Never withdraw `Ready::WRITABLE` with pending back-buffer after a pass
    that made forward progress.** `finalize_write` (`h2.rs` `fn finalize_write`)
    removes `Ready::WRITABLE` only when the pass drained cleanly
    (`!socket_wants_write && expect_write.is_none()`) _and either_
    `bytes_written_this_pass == 0` _or_ no open stream has queued response bytes
    (`back.out`/`back.blocks`). The progress check is load-bearing: a
    zero-progress pass (e.g. all streams flow-control-starved) must relinquish
    `Ready::WRITABLE` so the session dispatcher does not busy-spin — the next
    wake-up arrives from `WINDOW_UPDATE`, backend readable, or a new request.
    The exception is a connection in `H2State::GoAway` or `H2State::Error`: it
    reads none of those but the backend's, so `finalize_write` re-arms the bit
    on a `Quiesce` there (`Readiness::arm_writable`) and the next pass takes
    the close decision of the `H2State::GoAway` arm of
    `ConnectionH2::dispatch_writable_state`, instead of waiting for a backend
    byte or a timer. Enforced at runtime via the file-private helper
    `any_stream_has_pending_back` (`h2.rs`), which `finalize_write` hands to
    `h2_close::finalize_action` as a closure rather than a `bool` so the walk
    stays behind the same short-circuit it had inline. The decision is that
    function's `FinalizeAction::RetainPendingBack` (keep the bit) versus
    `FinalizeAction::Quiesce` (withdraw it); `finalize_write` performs whichever
    it is handed. The table is
    `h2_close::tests::invariant_16_retains_writable_only_with_progress_and_pending_back`. A voluntary scheduler yield (RFC
    9218 incremental rotation and any future yield site) can leave bytes
    buffered without `expect_write` being set; stripping `WRITABLE` in that
    state strands the stream because edge-triggered epoll never re-fires for
    sozu-owned buffers. Defence-in-depth for invariant 15. The same probe, less
    what no client can release any more (invariant 11), backs
    `H2Shell::has_pending_write_full`, consulted by
    `delay_close_for_frontend_flush` so shutdown-drain does not close before the
    stream bytes land on the socket.
17. **RFC 9218 incremental peer count is bucket-scoped, ready-only, and kept
    live mid-pass.** `converter.incremental_peer_count` (consumed by the
    converter's DATA-arm yield decision) counts incremental streams in the _same
    urgency bucket_ that are _also ready to emit this pass_ (`is_main_phase()` /
    terminated-but-not-completed / error-but-RST-not-yet-sent). It is
    `ReadyIncrementalCensus` (`h2_scheduler.rs`), a fixed `[usize; 8]` — RFC
    9218 §4.1 urgency is `[0, 7]` and `Prioriser::push_priority` clamps to it —
    built once per pass by `H2Scheduler::begin_pass` and read per stream by its
    own urgency through `ReadyIncrementalCensus::incremental_peer_count`. A
    connection-global count would wrongly yield a solo incremental stream when
    an unrelated incremental stream sits in a different urgency bucket —
    regressing the invariant-15 solo-bucket fast path. Readiness is the one
    fact the scheduler does not own: `begin_pass` takes it as a
    `FnMut(StreamId) -> bool` the caller computes over `Context.streams` and
    `H2StreamTable::rst_sent`, and calls it for incremental streams only.
    Any transition to ineligible _mid-pass_ MUST leave the matching bucket
    before a later `H2WritePhase::Prepare` reads it. Three sites in
    `ConnectionH2::poll_write_target` call
    `ReadyIncrementalCensus::note_ineligible` so later same-urgency peers do
    not read the stale snapshot: the pre-prepare `rst_sent` insert, the
    post-prepare HPACK over-budget abort, and `H2WritePhase::Flush`'s
    `completed_streams.push` path. That method is where the
    non-incremental guard and the `saturating_sub` live, so a fourth site
    cannot get either wrong by copying them.
    Post-loop the connection stores `ReadyIncrementalCensus::ready_total` in
    `ready_incremental_streams` and publishes it through
    `gauge_connection_state`, which returns
    `h2.streams.ready_incremental.by_urgency` as a signed `MetricEvent` delta
    for the shell to record, so the aggregate sums across live connections;
    `impl Drop for H2Shell` subtracts the contribution on teardown. The sample is taken in
    `H2WritePhase::End` because the entry call to `gauge_connection_state`, in
    `ConnectionH2::begin_scheduler_pass`, runs before the pass census exists. Guarded by e2e test
    `test_h2_rfc9218_incremental_multi_bucket_drains_sequentially` and by the
    unit tests `the_ready_census_is_scoped_to_one_urgency_bucket`,
    `an_unready_incremental_stream_is_not_counted_as_a_peer`,
    `the_readiness_projection_runs_for_incremental_streams_only`,
    `note_ineligible_reduces_only_its_own_bucket`,
    `note_ineligible_saturates_at_zero` and
    `note_ineligible_is_a_no_op_for_a_non_incremental_stream`
    (`h2_scheduler.rs`), which drive the production methods — the three they
    replace re-implemented the arithmetic inline in the test body and could
    not have caught the scheduler getting it wrong.
18. **RFC 9218 §7.1 PRIORITY_UPDATE is parsed and honoured.** Frame type `0x10`
    is recognised at the parser (`kawa::h2::parser` `FrameType::PriorityUpdate` +
    `priority_update_frame`) rather than swallowed as `FrameType::Unknown`.
    `frame_header` enforces `stream_id == 0` at receipt (RFC 9218 §7.1), and the
    handler (`h2.rs` `handle_priority_update_frame`) rejects a
    prioritized-stream-id of `0` with GOAWAY(PROTOCOL_ERROR). Valid frames are
    decoded via `pkawa::parse_rfc9218_priority` and pushed through the same
    memory-guarded path as standalone PRIORITY frames
    (`Prioriser::push_priority_guarded`), so a flood of PRIORITY_UPDATEs for
    far-future stream IDs cannot pin more than `MAX_PRIORITIES` entries. Updates
    for streams that are no longer open and outside the idle look-ahead are
    silently dropped. Guarded by e2e tests
    `test_h2_priority_update_on_open_stream_is_accepted` and
    `test_h2_priority_update_on_stream_zero_is_protocol_error`.
19. **Converter close-race: no yield between last DATA and closing Flags.** The
    H2 converter's DATA arm (`H2BlockConverter::call`) peeks
    `kawa.blocks.front()` and suppresses the RFC 9218 incremental-mode yield
    when the next queued block is a closing `Block::Flags` with
    `end_stream=true`. Yielding between the last DATA and its companion
    END_STREAM marker would strand the closing frame in `kawa.blocks` — the
    invariant-16 guard in `finalize_write` already prevents the wake-up being
    lost, but forcing a round-trip through the event loop for the terminal
    9-byte empty-DATA frame is wasted work. The suppression is scoped narrowly:
    intermediate Flags blocks (e.g. chunked `end_chunk` without `end_stream`)
    still yield, and a trailing `Block::Chunk` also yields. Unit-tested in
    `converter::tests::test_converter_suppresses_yield_before_closing_end_stream_flags`
    / `test_converter_yields_before_trailing_flags_without_end_stream` /
    `test_converter_yields_before_chunk_block`; end-to-end guard
    `test_h2_incremental_round_robin_closes_every_stream`.
20. **Only `Mux` samples the clock.** No code under `ConnectionH1` or
    `ConnectionH2` reads one; every time-based decision reads
    `ConnectionH2.now` or is given a `now`, and `H2FloodDetector` takes `now` as
    a parameter (§7.5). A connection is constructed at accept / backend-connect
    time, outside any pass, so its constructor is given the time too:
    `ConnectionH2::new` seeds `now`, `refuse_window_start` and the flood
    detector's `window_start` from that one value.
    `no_other_file_reads_the_clock` and `only_the_clock_reads_the_system_s`
    (`crates/proto/tests/sans_io.rs`) hold it: they fail when `h1.rs`, `h2.rs` or
    `h2_flood_detector.rs` reads the worker's clock or the system's outside
    their test modules. One missed call site would leave a dual clock, which is
    invisible in production because both clocks are correct.

    **A search for the usual spellings cannot see a clock reached through a
    dependency.** `ConnectionH2::create_stream` called `Ulid::generate()` for
    the request id, and `rusty_ulid` 2.0.1 defines that as
    `Ulid::from_timestamp_with_rng(unix_epoch_ms(), &mut rand::rng())` — a
    wall-clock read AND a random draw, both one crate away. Every search
    returned zero hits for that line throughout, and the invariant above read
    as satisfied while the reach was live (`sans_io.rs` names `Ulid::generate`
    since). It now calls
    `Context::next_request_id`, which composes the same ULID from
    `Context::now_wall_ms` (the wall-clock sibling of `Context::now`,
    refreshed by `Mux` at the same three sampling points) and
    `Context::request_id_rng` (seeded once per session in `Context::new` by
    `clock::entropy`: from the OS-backed `rand::rng()`, or from the order of the
    sessions under a `GivenClock`). The general rule this leaves behind: a
    reference sweep for an ambient reach must enumerate what each EXTERNAL
    call does, not only match the spellings a local reach would use — the
    second half of the criterion a search alone cannot express. Pinned by
    `h2_request_ids_are_a_pure_function_of_the_seed`
    (`crates/testing/sim/tests/h2_simulation.rs`), which is red the moment the call site goes
    back to `Ulid::generate()`.

    A second consequence worth stating, because it is easy to read the wrong
    way: `Mux` now refreshes TWO fields at each of its three sampling points,
    `Context::now` and `Context::now_wall_ms`. They are siblings. A future
    sampling point that sets one and not the other lets a request id carry the
    timestamp of an older pass — correct-looking, monotone, and wrong.

    A list of files is a weak guard, so the property is also pinned by tests that
    advance the snapshot WITHOUT advancing the real clock and observe the
    decision move:
    `graceful_shutdown_deadline_is_evaluated_against_the_connection_snapshot`,
    `backpressure_window_rolls_over_on_the_connection_snapshot`,
    `settings_ack_deadline_is_evaluated_against_the_connection_snapshot`, and
    `per_stream_liveness_reaping_is_evaluated_against_the_connection_snapshot`
    (which also covers the `cancel_timed_out_streams` entry-point mirror).
    `Mux::shutting_down`'s own sampling point is pinned at the `Mux` level by
    `shutting_down_refreshes_the_snapshot_so_the_drain_budget_expires`, because
    no `ConnectionH2`-level test enters that handler. The flood-window
    half-decay is pinned on an injected instant rather than a sleep in
    `test_flood_detector_half_decay_on_window_expiry`.

21. **A delivered wheel entry is consumed, re-validated and put back as one
    operation.** `Mux::timeout` never acts on a delivery without passing it
    through `consume_timer_entry` (`mod.rs`), which calls
    `TimeoutContainer::triggered`, compares the recorded
    `TimeoutContainer::deadline()` against `context.now`, and on an early
    delivery re-arms with `set_at` at the SAME absolute deadline before
    returning `StateResult::Continue`. Dropping any one of the three is a
    distinct bug: no re-validation closes a session up to a full tick minus a
    millisecond (99 ms at the default tick) before its configured timeout;
    re-arming with `set` silently doubles that timeout; not re-arming is a LOST
    WAKEUP, because the wheel entry is already gone (§7.6). Pinned by
    `an_early_wheel_delivery_does_not_run_the_timeout_body`,
    `an_early_wheel_delivery_leaves_a_live_entry_at_the_same_deadline`,
    `a_delivery_past_the_deadline_runs_the_timeout_body` and
    `a_firing_with_no_deadline_is_treated_as_due` in `mod.rs`, and at the
    container level by
    `timeout_container_mirrors_the_deadline_of_its_armed_entry` in `timer.rs`.
    Coverage note: the early-delivery half is exercised on the FRONTEND token
    only; the backend tests park an already-elapsed deadline. The gate is
    shared — `consume_timer_entry` runs before the branch split — so the
    behaviour is common, but no test drives an early backend delivery.

22. **A timed-out backend holds no linked stream when the shared tail runs.**
    A backend timer bounds the inactivity of the streams linked to that
    backend, so the backend-token branch of `Mux::timeout` returns
    `StateResult::Continue` before the loop below when
    `context.backend_streams[&token]` is empty: no stream to answer or reap,
    and the shared tail, which closes the session unless a stream asked to
    keep it, would cut every stream the other backends still serve. The case
    is an idle H2 connection that the session keeps for its client, and whose
    last stream has ended. `ConnectionH1`
    clears its deadline when the backend's response terminates, so an idle
    H1 keep-alive backend never fires, but an H2 connection has no such edge
    and keeps the deadline its last DATA, HEADERS or stream write armed. `consume_timer_entry` has
    already cleared the elapsed deadline and `Mux::reschedule` cancels the
    wheel entry; the connection stays without a timer, exactly as an
    idle H1 keep-alive connection does, and its first write that moves a
    stream's bytes arms the deadline again (invariant 9). The frontend timer is
    not re-armed on that return. Pinned by
    `an_idle_h2_backend_deadline_does_not_close_a_session_with_a_live_stream`
    and `an_idle_h2_backend_timeout_leaves_the_streams_of_other_backends_alone`,
    the second also pinning the reuse leg. The branch returns it after the loop
    too, on an H2 frontend, when none of these streams has anything more to
    write (§7.3).
    The rest of this invariant concerns the backends that do have linked
    streams. The backend-token branch of `Mux::timeout` re-arms the backend
    container only when `!should_close`, yet the shared tail below it can still return
    `Continue` — through the `should_write` writable loop, or through
    `delay_close_for_frontend_flush("timeout")` — with only the FRONTEND
    container re-armed. That is safe only because the branch calls
    `Connection::end_stream` for every id in `context.backend_streams[&token]`
    that does not defer to the client, ahead of the arms of the loop. It runs
    before an arm installs its answer because `ConnectionH1::end_stream` pools
    the connection when `Stream::back` is terminated: called after the 504, it
    read the 504 as the backend's own whole response and pooled a connection
    whose request the backend had not answered, so the session's next request
    read that late answer. `ConnectionH2::end_stream` then
    begins with `Context::unlink_stream`; `ConnectionH1::end_stream` does NOT —
    it guards `self.stream != Some(stream)` and returns early first. That guard
    cannot reject a stream this loop passes it, because an H1 connection carries
    at most one linked stream and it equals `self.stream`: `self.stream =
    Some(..)` occurs only in `start_stream` (paired with `link_stream`) and
    `self.stream = None` only inside `end_stream`, after the unlink. That
    one-active-stream invariant is asserted, not merely written down:
    `debug_assert_h1_owns_stream` runs immediately before every `end_stream`
    call in `Mux::timeout`, in every debug / test / e2e build. Invariant 2 pins
    the other direction. `Context::unlink_stream` is the eviction point
    THIS path relies on, not the only one in the module: `remove_backend_stream`
    also has direct callers in `h1.rs` and `h2.rs`, and extra eviction only
    strengthens the conclusion. Work attached to the backend afterwards does
    not depend on this site either: a kept backend stays in
    `router.backends`, so `Mux::reschedule` keeps its handle armed at whatever
    deadline the core holds, on every pass. (`arm_timeout()` at the top of
    `ConnectionH1::{readable,writable}` and in
    `ConnectionH2::{handle_write,handle_headers_frame}` pushes that deadline
    out on the first pass a backend actually moves bytes on, but nothing hangs
    on it — invariant 9.) That is what covers
    `Router::attach` never arming a timeout, unlike the
    fresh-dial branch. The early return at the start of this invariant drops
    an idle H2 connection's elapsed deadline without re-arming it, so a
    stream linked to that connection afterwards has no backend timer until the
    first pass that moves its bytes arms one. Asserted under `debug_assertions` at the
    re-arm site and pinned by
    `a_backend_timeout_leaves_no_linked_stream_behind_on_the_close_path` and
    `a_completed_backend_response_timeout_unlinks_through_end_stream_alone`;
    the pooling half by
    `a_backend_timeout_answering_504_closes_the_backend_that_still_owes_an_answer`
    and `a_backend_timeout_after_a_whole_response_keeps_the_backend_pooled`.
    The first two tests set `h1.stream = Some(0)` by hand, so they exercise
    `ConnectionH1::end_stream`'s matched path only; the mismatch arm is covered
    by the one-active-stream invariant above, not by a test.

23. **Only the `Mux` adapter touches the timer wheel.** No code under
    `ConnectionH1` or `ConnectionH2` references `crate::timer`; the cores carry
    `timeout_duration` + `timeout_deadline` and publish the latter through
    `poll_timeout()`. Every `TimeoutContainer` lives in `Mux.timeouts`, is
    reconciled by `Mux::reschedule` (memoized on handle-vs-core), and is
    released by that function's `retain` when its token leaves
    `router.backends`. The reviewer check is
    `grep -n 'timer::\|TimeoutContainer' crates/proto/src/protocol/mux/h1.rs crates/proto/src/protocol/mux/h2.rs crates/proto/src/protocol/mux/router.rs crates/proto/src/protocol/mux/connection.rs`.
    Every hit must be inside a comment — `///` on the replacement accessors and
    a plain `//` on the constructor note in `h2.rs` — and none may be code. The
    reconciliation is placed
    in wrappers around `ready_inner` / `timeout_inner` / `shutting_down_inner`
    precisely so it cannot be forgotten on an early return (§7.7). Pinned by
    `a_departed_backend_releases_its_wheel_handle`,
    `a_real_expiry_clears_the_elapsed_deadline_instead_of_re_arming_it` and
    `Mux::debug_assert_timer_coherence`, which runs after every reschedule in
    debug builds — including every e2e and simulation run.

24. **HEADERS+CONTINUATION reassembly is a dedicated, owned accumulator.
    The ACCUMULATED, multi-frame history of a block is now unrepresentable
    to write-side control-frame code — not merely guarded — but two
    narrower hazards survived the first version of this design and needed
    fixing in review before it could land.** Until the accumulator-
    extraction step below, `self.zero` (`h2.rs`) played BOTH the read-side
    accumulator a HEADERS/CONTINUATION field block was reassembled into —
    `headers.header_block_fragment` a `(start, len)` window over
    `self.zero.storage` that had to survive multiple `readable()` passes
    until `END_HEADERS` (§2.2) — AND the write-side scratch buffer every
    control-frame flush (WINDOW_UPDATE, RST_STREAM, GOAWAY) clears and
    reuses. That single shared buffer is not what ships today; it is kept
    below as provenance, because four separate bugs shipped from the
    unnamed hazard before it was closed stage by stage:

    - **sozu-proxy/sozu#1396** (merge `42ac35bfcb52`) — a refused stream's
      field block was dropped without decoding it into the connection-level
      HPACK decoder (the decoder is connection-scoped, not stream-scoped —
      §2.2), permanently desyncing it from the peer's encoder.
    - **sozu-proxy/sozu#1397** (merge `610eaa048ead`) — an unrelated
      WINDOW_UPDATE/RST_STREAM flush inside `flush_pending_control_frames`
      cleared `zero.storage` mid-reassembly, silently corrupting the
      accumulating header-block window. The bytes still decode (HPACK carries
      no self-check), so the failure mode is wrong header *values*, not a
      crash or a decode error — no adversarial peer required, an ordinary
      connection-level WINDOW_UPDATE housekeeping flush was enough.
    - **sozu-proxy/sozu#1401** (`e0e74097f547`) — the same class in
      `graceful_goaway`, firing unconditionally on every drain landing
      mid-reassembly. An operator-triggered soft-stop (hot reload,
      `Mux::shutting_down`) was enough to trip it every time, not just under
      adversarial timing.
    - **sozu-proxy/sozu#1423** — `flush_pending_control_frames`'s
      `frontend_hung_up_while_draining()` stage, ahead of every other
      guarded stage, cleared `zero.storage` with no guard at all. Found
      while landing the #1401 fix, deliberately left for its own changeset
      (this one, resolved below) rather than patched with a fourth ad hoc
      guard.

    **The design (this step, sozu-proxy/sozu#1425 successor).** The
    reassembly accumulator is now [`HeaderBlockAccumulator`](../../../../kawa/src/protocol/h2/header_block.rs)
    — `ConnectionH2::header_reassembly`, a private field with a real owned
    `Vec<u8>` lifetime, encapsulated the same way
    [`H2DrainState`](h2_drain.rs), [`H2FlowControl`](h2_flow_control.rs),
    [`H2StreamTable`](h2_stream_table.rs) and
    [`H2FloodDetector`](h2_flood_detector.rs) already are. `self.zero`
    itself is now purely control-frame write scratch plus the transient read
    landing zone for whichever ONE stream-0 frame is currently being read —
    it never holds the accumulated history of a multi-frame block across a
    pass boundary:
    - The initiating HEADERS frame's own fragment is copied out of
      `zero.storage` into the accumulator (`HeaderBlockAccumulator::begin`)
      and `zero.storage` is cleared, in the same step that transitions to
      `H2State::ContinuationHeader` (`ConnectionH2::handle_headers_frame`).
    - Each CONTINUATION frame's payload is folded in
      (`HeaderBlockAccumulator::append`) and `zero.storage` is cleared again,
      in the same step that transitions out of `H2State::ContinuationFrame`
      (the match arm in `ConnectionH2::handle_read`) — before `handle_frame`
      is even re-entered.
    - The block is retired via `HeaderBlockAccumulator::finish`, either
      decoded into a kept message (`handle_headers_frame`'s `END_HEADERS`
      branch) or decoded and dropped by an early return of
      `handle_headers_frame` (the PRIORITY self-dependency reset, and the
      block of a removed stream, both through
      `ConnectionH2::decode_and_drop_field_block`) — the single exit point
      matching the single entry point `begin`. A dropped block is still
      decoded: the peer's encoder has indexed its fields, and an undecoded
      block leaves every later block of the connection resolving dynamic
      indices against a table missing them (RFC 9113 §4.3). **Every early-return path in
      `handle_headers_frame` between the `!end_headers` check and the
      normal `finish()` call must retire an in-progress accumulator before
      returning, or `is_in_progress()` leaks `true` into the NEXT HEADERS
      frame processed on this connection** — see the review finding below;
      this is a real, load-bearing requirement, not a decorative note.
    - The old `self.zero.storage.end -= 9` trick — which kept a
      CONTINUATION frame's incoming header from disturbing the
      already-accumulated fragment's *physical position* inside
      `zero.storage`, so the next payload read would land contiguously
      after it — no longer has anything to stay contiguous with, and is
      gone; every zero-stream frame (HEADERS included) now frees
      `zero.storage` the same way every other frame type already did.

    Because no write-side code holds a field named `header_reassembly`,
    `flush_pending_control_frames` and `graceful_goaway` cannot reach the
    ACCUMULATED bytes of a reassembly in progress: not one write-side site
    names the field, in any build profile. That closes the #1396/#1397/#1401
    class outright — the same clobber can no longer happen the same way.

    **Two hazards this design did NOT automatically close, both found and
    fixed by review of this changeset's first version (`e1c3c2fb`) before
    it landed:**

    - **The accumulator can still leak `is_in_progress() == true` across
      streams if a READ-side early return skips retiring it.**
      `handle_headers_frame`'s RFC 7540 §5.3.1 PRIORITY self-dependency
      branch (`reset_stream` + `remove_dead_stream`, then `return`) used to
      do exactly that: when the aborted stream's block had gone through
      CONTINUATION reassembly, the flag stayed `true`, and the NEXT HEADERS
      frame on the connection — possibly an entirely different, well-formed
      stream — had its own `!self.header_reassembly.is_in_progress()`
      fast-path check see the stale flag as "still reassembling" and decode
      the PREVIOUS stream's stale, already-discarded bytes instead of its
      own. No `debug_assert!` fired: `HeaderBlockAccumulator::begin`'s own
      assertion only runs on a call that happens, and the bug is precisely
      that the call — the seeding `begin()` for the new stream's fragment —
      was *skipped*. Fixed by retiring the accumulator on that early return
      (and every such return); a `debug_assert!(!self.header_reassembly
      .is_in_progress())` was also added to the fast-path branch as a
      general invariant check, though — being inside the branch that is
      only reached when the flag already reads `false` — it could not by
      itself have caught this specific leak, which took the OTHER branch
      instead. Pinned by
      `a_priority_self_dependency_reset_does_not_leak_the_reassembly_accumulator`
      (`h2.rs`), red on `e1c3c2fb` (an unrelated stream 3 decoded from
      stream 1's stale 22-byte fragment, `context.path` corrupted) and
      green after. This is a debug/test-time and human-review discipline,
      not a compile-time guarantee: `begin`/`append`/`finish` are
      public methods of a `kawa` type, on a private field of the very struct whose
      methods must call them correctly — nothing in the type system stops
      a future early return from repeating this mistake, and their
      `debug_assert!`s compile out entirely in release.
    - **`flush_pending_control_frames`'s frontend-hung-up-while-draining
      stage's justification for staying unguarded was factually wrong.**
      The first version of this step reasoned that `Ready::HUP` means "no
      further bytes can ever arrive on this socket", so the only thing that
      stage could still clobber — a single CONTINUATION frame's own
      not-yet-fully-read payload — could never have completed into a
      decodable block regardless. That reasoning does not hold:
      `Ready::HUP` is `is_read_closed() || is_write_closed()`
      (`crates/command/src/ready.rs`), and mio's own documentation states
      `is_read_closed()` is true not only on a full close but also "the
      peer stream has shutdown the write half of its socket" — a TCP
      half-close, where data the peer already sent can still be sitting,
      unread, in the kernel receive queue. `drive_frontend_shutdown_io`
      (`mod.rs`) force-calls `readable()` for H2 on every `shutting_down()`
      poll, so a CONTINUATION frame split across TCP segments landing a HUP
      event alongside its first segment is the ordinary soft-stop path, not
      a contrived corner case. This stage now carries the same
      `header_block_reassembly_in_progress()` guard as its three siblings.
      Pinned by
      `a_continuation_frame_split_by_tcp_segmentation_survives_a_hup_while_draining`
      (`h2.rs`), red on `e1c3c2fb` with the exact
      `StringDecodingError(NotEnoughOctets)` / decoder-desync failure shape
      #1397/#1401 already showed, green after.

    Both findings mean **#1423 is closed by this changeset, but not by the
    mechanism originally claimed** ("resolved without adding a guard"): the
    frontend-hung-up-while-draining stage DOES now carry a guard, matching
    its siblings, because the argument for leaving it unguarded turned out
    to be wrong. What genuinely IS true, and is the real structural
    contribution of this step, is that the ACCUMULATED multi-frame history
    of a block — the thing #1396/#1397/#1401 actually clobbered — is
    unrepresentable to write-side code by construction; #1423's narrower
    residual (a single in-flight frame's partial bytes) needed, and now
    has, the ordinary guard.

    **Amended by #1604 (invariant 28) and #1637: all six guards below are
    gone, because what they guarded is gone.** Control frames are now
    serialised into the separate ordered output queue, `zero` is input only,
    and no write-side site clears or reuses `zero.storage` any more. #1604
    removed five; the sixth, `graceful_goaway`'s defer-or-send decision, was
    kept as a drain policy until #1637 removed it together with
    `header_block_reassembly_in_progress()` itself (§2.2). The tests listed
    below still pin the outcome, a block that survives every interleaved
    flush. The paragraph that follows is the account the six guards were
    written against.

    **All six `header_block_reassembly_in_progress()` call sites were
    load-bearing (before #1604).** `ConnectionH2::header_block_reassembly_in_progress()`
    (true while `self.state` is `ContinuationHeader`/`ContinuationFrame`) is
    checked before the frontend-hung-up-while-draining, WINDOW_UPDATE-drain
    and RST_STREAM-drain stages and the deferred-initial-GOAWAY-readiness
    check of `flush_pending_control_frames`, and inside
    `ConnectionH2::graceful_goaway` itself before it decides whether to
    defer or send immediately (via `h2_drain::H2DrainState::begin_graceful_drain`'s
    `reassembly_in_progress` parameter and
    `H2DrainState::take_deferred_initial_goaway`'s `ready_to_flush`
    parameter — `h2_drain.rs` has neither `self.zero` nor `H2State` to
    compute the guard itself), and inside `ConnectionH2::flush_zero_buffer`
    as a no-op guard. What all six protect is the same narrow window: a
    single CONTINUATION frame's payload can be *mid-flight* in
    `zero.storage` — a `socket_read()` that has only partially filled this
    one frame — when a write pass runs in the same event-loop sweep
    (`mod.rs`'s inner loop dispatches frontend `readable()` then
    `writable()` together, §2.2). On an ordinary, healthy, still-connected
    session more CONTINUATION bytes genuinely are still coming, so losing
    that in-flight chunk would still truncate or corrupt an otherwise-
    completable block — and, per the finding above, "the frontend already
    hung up" does not reliably rule this out either.
    `h2_drain::H2DrainState::initial_goaway_pending` was the flag
    `begin_graceful_drain` set so a `graceful_goaway` landing
    mid-reassembly deferred its advisory GOAWAY, drained by
    `flush_pending_control_frames` via `take_deferred_initial_goaway` once
    reassembly completed. Pinned by
    `a_legitimate_continuation_survives_an_unrelated_window_update_flush`
    (the WINDOW_UPDATE-stage case, #1397),
    `a_legitimate_continuation_survives_a_graceful_goaway` (the GOAWAY case,
    #1401; since #1637 it also reads the advisory GOAWAY before the block
    completes), `a_legitimate_continuation_survives_a_hup_while_draining` (the
    inter-frame HUP case) and
    `a_continuation_frame_split_by_tcp_segmentation_survives_a_hup_while_draining`
    (the mid-frame HUP case, #1423's actual residual); the RST_STREAM drain
    stage shares the identical guard expression but has no dedicated
    deterministic regression test of its own. A `quickcheck` property,
    `reassembly_property::qc_h2_header_reassembly_survives_interleaved_control_frame_flushes`
    (`h2.rs`), generalises all four deterministic triggers (unrelated
    WINDOW_UPDATE flush, `graceful_goaway`, HUP-while-draining) composed in
    every order and count across a 2..=5-way split block, independently
    choosing per interleave point whether it lands between two frames or
    inside one frame's own TCP-level write (the two shapes are not
    interchangeable — only the latter reaches the narrower guard above; a
    first version of the property that only produced the former could not
    have caught the frontend-hung-up-while-draining finding).
25. **One write pass, one encoder, one HPACK size-update prefix.**
    `ConnectionH2::poll_write_target` builds an `H2BlockConverter` for exactly ONE
    `kawa.prepare` call, not one per pass, so its `&mut self.hpack` borrow
    never spans the per-stream phases and every `&self` / `&mut self` method
    stays callable inside it. Two properties that the single long-lived
    converter used to hold structurally are now carried across the streams of
    a pass by `converter::H2ConverterPass` and MUST stay true:
    - **One encoder.** Every converter of a pass borrows the SAME
      `hpack::Encoder` through `HpackState::encoder_mut`, so the dynamic
      table is continuous across the pass and a peer replaying the pass's
      blocks in order with one decoder stays in sync. A per-stream encoder
      would emit blocks that are individually decodable and collectively
      desynced.
    - **One size-update prefix.** The RFC 7541 §6.3 dynamic-table-size-update
      goes on the FIRST header block of the pass and on no other.
      `H2ConverterPass::converter` hands the pending value to each converter
      and `H2ConverterPass::reclaim` takes back whatever
      `emit_pending_size_update_if_new_block` left of it — the converter
      `take()`s the value the moment it writes the prefix, so threading it back
      is what stops a second stream re-emitting it. `H2WritePhase::End` takes
      `H2ConverterPass::pending_table_size_update` back as
      `ConnectionH2::pending_table_size_update`: `None` once a block carried
      the signal, unchanged after a DATA-only pass, which keeps it queued,
      and re-armed when `H2BlockConverter::check_header_capacity` dropped a
      block and reset the encoder's table (#1627, invariant 28). The prefix is one or
      two updates: `Encoder::encode_size_updates_into` puts the smallest size
      the peer set since the last block before the last one when it is lower
      (RFC 7541 §4.2).

    Neither property is visible to `kawa::h2::converter`'s own unit tests, which
    drive one converter over one kawa. Both are pinned on the wire by
    `one_write_pass_prefixes_its_first_header_block_only_and_shares_one_encoder`
    (`h2.rs`), whose last assertion is the negative half — a peer decoder that
    never saw the first block must FAIL on the second — and generalised over
    2..=5 streams and the advertised table size by
    `write_pass_property::qc_one_write_pass_prefixes_its_first_header_block_only`
    (`h2.rs`).

26. **RFC 9218 §4 incremental leadership rotates inside EVERY urgency
    bucket — rotate AND commit, per bucket, or a stream starves.** Scheduler
    fairness has two halves and neither is sufficient alone.
    `Prioriser::apply_incremental_rotation` (`h2_scheduler.rs`), called from
    `H2Scheduler::begin_pass`, rotates each urgency bucket's incremental tail
    to start at the first stream id *strictly greater* than **that bucket's
    own entry** in `Prioriser::incremental_cursor`, wrapping;
    `H2Scheduler::end_pass` then commits each of those cursors to the
    matching entry of `ReadyIncrementalCensus::first_incremental_fired` — the
    first incremental stream **of that bucket** which actually **consumed
    send window**. Together they advance leadership exactly one position per
    pass in every populated bucket, so K ready incremental peers sharing a
    bucket each lead once every K passes and none waits longer than K-1,
    whatever the bucket's urgency and whatever the other buckets are doing.

    Each half fails differently and both failures are starvation, not a
    slowdown. Rotating without committing re-reads the same cursor forever
    and the smallest id in the bucket leads every pass. Committing without
    rotating leaves the ascending order untouched and does the same. And
    `consumed > 0` is load-bearing in its own right: a permanently
    window-blocked stream that "led" without sending would hand the cursor
    onward every pass while its peers never actually got a turn either.

    **Per bucket is the scope, and the connection-global shape it replaced is
    named here so no later change restores it** (sozu-proxy/sozu#1456). With
    one cursor for the whole connection, `end_pass` could only ever commit an
    id drawn from the lowest-numbered urgency bucket that had a ready
    incremental stream fire — the pass order is ascending by urgency, so the
    first stream to consume window came from there. Every other bucket was
    rotated by a cursor from a foreign id range, and when that cursor sat
    entirely below or entirely above the bucket's own ids `partition_point`
    returned a constant and the bucket never rotated at all. Measured on that
    shape: u=0 incremental `{1, 3}` beside u=3 incremental `{5, 7}`, all
    ready and all consuming, six passes — u=0 alternated `1, 3, 1, 3, …`
    while u=3 was `5, 7` in every pass and stream 7 never led. That was
    positional starvation, and a stalled flush at stream 5
    (`H2WritePass::stalled`, which ends the pass) turned it into byte
    starvation for 7, pass after pass. The same six passes now read
    `[1,3,5,7]` / `[3,1,7,5]` alternating, and the change is visible on the
    wire: on a connection with two populated incremental buckets the trailing
    bucket's frame order was stable and now rotates.

    Three things carry the scope, and the third is the one that was missing:
    `incremental_cursor: [StreamId; 8]` — exact rather than a cap, because
    RFC 9218 §4.1 urgency is `[0, 7]` and `Prioriser::push_priority` clamps
    into it; a per-bucket `first_incremental_fired` in
    `ReadyIncrementalCensus`; and `ReadyIncrementalCensus::note_fired` taking
    the **urgency**, without which the census cannot attribute the firing
    stream to a bucket at all and can only name one leader per connection.

    The census of invariant 17 must stay bucket-scoped for an unrelated
    reason: a connection-global peer count starves nothing, but it makes a
    solo incremental stream yield to a peer it can never interleave with,
    which is the invariant-15 strand.

    Pinned deterministically by `incremental_leadership_rotates_one_position_per_pass`
    (four peers, eight passes, the exact leader sequence),
    `no_incremental_peer_is_starved_over_a_full_cycle` (five peers, ten
    passes, each leading exactly twice — deliberately five rather than two,
    because a rotation bug that swaps a pair still looks fair on two streams
    and starves the fifth), `a_window_blocked_stream_does_not_take_the_lead`,
    `a_pass_with_no_incremental_progress_leaves_the_cursor_alone`,
    `test_advance_incremental_cursor_is_per_bucket` (one bucket's committed
    leader moves no other bucket's cursor) and
    `every_urgency_bucket_rotates_its_own_incremental_tail` (two buckets of
    two, six passes, both tails alternating); and generalised over 2..=8
    peers, their ids and gaps, the shared urgency bucket, 1..=4 full cycles,
    a second multi-peer incremental bucket at strictly lower priority and a
    distractor set by
    `fairness_property::qc_incremental_leadership_visits_every_peer_once_per_cycle`,
    whose oracle now checks the cyclic successor for **every** bucket it
    generated rather than the main one alone. All of them are in
    `h2_scheduler.rs`; each carries a `TO SEE THIS RED` recipe naming the
    exact statement to mutate and the panic it produces. The wire half is
    `h2_correctness_tests.rs`'s `test_h2_per_bucket_incremental_rotation`,
    which reads the trailing bucket's leader out of the DATA frame trace.

    The composition is what pins the pair. At the commit that extracted the
    scheduler, deleting the `advance_incremental_cursor` call site from
    `ConnectionH2::write_streams` left the entire `protocol::mux` suite green
    — 402 passed, 0 failed. The rotation primitive was pinned; the
    rotate-and-commit pair was not. And restoring the connection-global
    commit — the lowest urgency's leader written to every bucket — reds
    exactly three of the 1093 `sozu-lib` tests today, all three of them the
    coverage this invariant's per-bucket scope added.

27. **A close under TLS backpressure asks TWO questions, not one, and asks
    the second after a flush it performed itself.** Three sites decide
    whether an H2 connection may close while rustls may still hold encrypted
    records — the `H2State::GoAway` arm of
    `ConnectionH2::dispatch_writable_state`, the
    `(H2State::Error, Position::Server)` arm beside it, and
    `ConnectionH2::force_disconnect`'s server arm. Closing with records
    pending sends FIN, destroys them, and the client reads a truncated
    response; the GoAway arm's own comment calls it the primary truncation
    vector under HAProxy chaining.

    Which two questions they are, why the second cannot be read off the first,
    and why the flush and the re-query stay inside one `writable()` call, are
    stated once in `h2_close`'s module doc — see `h2_close::TlsFlushPhase`.
    Do not restate that reasoning here; a second copy drifts.
    `h2_close::tests::the_two_phases_are_not_interchangeable` pins the
    distinction and `a_flush_that_succeeds_closes_within_one_writable_call`
    (`h2.rs`) pins the tick count.

    **Neither close arm performs its own I/O any more.** Both are answered by
    `ConnectionH2::dispatch_writable_state`, which takes the pre-flush answer
    as a `tls_wants_write: bool` and hands its caller a step:
    `H2WritableStateTarget::Flush` for the GOAWAY arm's own flush, and
    `ConnectionH2::dispatch_writable_state_after_flush` for the post-flush
    answer. `ConnectionH2::writable` — now in the shell impl block beside
    `ConnectionH2::readable` and `ConnectionH2::write_streams` — performs the
    preamble flush, both `ConnectionH2::tls_wants_write` reads around it and
    the third read after the GOAWAY flush. Each read is a separate binding,
    which is what keeps the two questions two values: a core holding one
    `bool` cannot answer the other. Same protocol as the fourth site below,
    same reason.

    What is tested, and what is not. `BackpressuredTlsSocket` (`h2.rs`) is the
    first harness in this repository whose `socket_wants_write()` can answer
    `true` — `mio::net::TcpStream` and `SessionTcpStream` take the trait's
    `false` default and only `FrontRustls` overrides it, which no test
    instantiates — so before it every branch named in this invariant was
    statically dead in the suite. It drives a real `ConnectionH2` through the
    `H2State::GoAway` arm and covers both post-flush outcomes. The other two
    sites are now reached over the production handler itself.
    `handshaken_front_rustls` (`h2.rs`) settles a real TLS 1.3 session in
    memory and attaches it to a loopback socket whose kernel queues are pinned
    small, so `socket_wants_write()` answers `true` because rustls really is
    holding records it could not push;
    `a_rustls_frontend_in_error_state_stays_open_until_its_records_drain` drives
    the `(H2State::Error, Position::Server)` arm over it,
    `force_disconnect_over_a_real_rustls_frontend_waits_for_the_records_to_drain`
    drives `force_disconnect`'s server arm, and
    `a_rustls_frontend_in_goaway_stays_open_until_its_records_drain` drives the
    `H2State::GoAway` arm, each asserting both answers on one connection whose
    only change between them is whether the peer read. The GoAway one also
    asserts the state is still `GoAway`, because falling through that arm
    reaches `force_disconnect`, whose own record guard answers
    `MuxResult::Continue` as well — the result alone cannot tell the two
    apart. That is what sozu-proxy/sozu#1454 asked for. `h2_close`'s tables
    remain the exhaustive statement of the decisions; these are their callers.

    **Keeping the connection open is not re-arming it.** Every site that
    keeps a connection for its pending records goes through
    `ConnectionH2::ensure_tls_flushed`, which raises a synthetic WRITABLE
    event only when the latest socket write of the pass was not refused by
    the kernel. A write that answered `WouldBlock` met a full socket: the
    kernel raises the next WRITABLE edge once the peer reads, and that edge
    flushes the records and lets the close proceed. A synthetic edge would
    only repeat the refused write, and `Mux::ready_inner` did so on every
    inner iteration until `MAX_LOOP_ITERATIONS` whenever a TLS client stopped
    reading ([#1788](https://github.com/sozu-proxy/sozu/issues/1788)). A
    refused write also consumes the WRITABLE event, including the empty-buffer
    flushes whose status nothing else reads. The decisions above are
    unchanged: they still read `tls_wants_write`, and a connection with
    records pending keeps WRITABLE interest. The two real-rustls tests above
    assert that the refused pass queues no event and, once the records have
    drained (the test drains them itself), that the next pass closes;
    `a_refused_goaway_flush_waits_for_the_kernel_edge_then_closes` checks over
    `BackpressuredTlsSocket` that the pass the kernel edge triggers flushes
    the records and disconnects, `a_refused_control_frame_drain_leaves_writable_to_the_kernel`
    and `a_refused_stream_write_leaves_writable_to_the_kernel` cover the
    control-frame flush and the stream write, and
    `test_tls_h2_stalled_reader_does_not_exhaust_loop_budget`
    (`crates/testing/e2e/src/tests/h2_tests.rs`) end to end.

    **A fourth site shares the shape without deciding a close.** The end of
    every `ConnectionH2::write_streams` pass runs the same
    query / flush / query triple — the shell performs the three steps and
    `ConnectionH2::finalize_write` decides them, with
    `ConnectionH2::finalize_write_after_flush` told the post-flush answer —
    and the decision is `h2_close::finalize_action`. It is a sibling
    `FinalizeAction` and not four
    more `CloseAction` variants because its non-flush branch is invariant 16's
    readiness policy above, which decides nothing about closing — widening
    `CloseAction` would force a named-impossible arm into every exhaustive
    `match` `dispatch_writable_state` already writes over it. Its middle flush
    is also
    CONDITIONAL (`if !socket_write`), a third input the GOAWAY arm has no
    analogue for; that `if` becomes an input and surfaces as two distinct
    pre-flush answers rather than staying in `h2.rs`. Both points are argued
    once in `h2_close`'s module doc; do not restate them here.
    `a_finalized_write_pass_flushes_once_and_re_arms_while_records_survive`
    (`h2.rs`) drives the flush-and-re-arm path through
    `BackpressuredTlsSocket` in `H2State::Header` and
    `a_write_pass_that_owes_nothing_withdraws_writable_interest` covers the
    withdrawal. The other four answers — `SkipFlush`, `Parked`,
    `RetainPendingBack` and `ArmControlQueue` — are pinned by `h2_close`'s pure
    rows only; no assertion in `h2.rs` reads any of them. Reaching the first
    three through `writable()` needs a stream carrying response bytes through
    the scheduler, which no fixture in `h2.rs` builds.
28. **Every byte committed to the wire is owned by the connection's ordered
    output queue, whole frame by whole frame (sozu-proxy/sozu#1604).**
    `ConnectionH2::output` (`h2_output.rs`) queues, in wire order, every
    control frame the connection serialises, the unsent rest of the one
    stream frame a partial write cut, and the frames that a SETTINGS
    acknowledgement must not overtake; each entry is a whole frame (or the
    rest of one already started) when it is queued. `zero` is input only.
    Three properties MUST hold:
    - **A stream's `kawa.out` starts on a frame boundary outside a header
      block.** A stream transmit gathers the output queue first, then the
      stream's frames (`h2_transmit::gather_after`). When the socket stops
      inside a stream frame, `h2_transmit::frame_tail` measures the rest of
      that frame — through END_HEADERS when the frame opened or continued an
      unfinished header block, since RFC 9113 §6.10 allows no other frame in
      between — and `ConnectionH2::handle_write` has the queue adopt it
      (`H2Output::adopt_tail`), counted to the stream at once. So a stream
      only ever owns frames the wire has not started, and removing it (peer
      RST, `end_stream`, expiry, `prune_inactive_streams_while_closing`, any
      `remove_dead_stream` caller) drops whole unsent frames, never the
      second half of one the peer is already parsing. A violation surfaces
      first in `h2_transmit::queued_data_payload`'s debug assertion (`an H2
      stream queues whole frames only`, `crates/kawa/src/protocol/h2/transmit.rs`); `frame_tail_walk`,
      which `frame_tail` wraps, asserts `a frame runs past the gathered
      bytes` for a frame that outruns what was gathered. With debug
      assertions off, the wire assertions of the half-written-frame tests are
      what catch it — see the `TO SEE THIS RED` recipe of
      `a_ping_during_a_half_written_frame_is_acknowledged_after_it` (`h2.rs`).
    - **A SETTINGS acknowledgement follows every frame encoded before it.** The
      peer holds what it reads behind the acknowledgement to the new values
      (RFC 9113 §6.5.3): DATA past a window it has shrunk, or a header block
      that names entries of a table it has shrunk, may cost the connection.
      Only the stream parked in `expect_write` can hold such frames, so
      `ConnectionH2::handle_settings_frame` has the queue adopt them all
      (`ConnectionH2::queue_parked_frames`) before the acknowledgement. Pinned by
      `settings_are_acknowledged_after_the_data_cut_to_the_old_ones` and
      `settings_are_acknowledged_after_the_field_block_encoded_under_the_old_ones`
      (`h2.rs`).
    - **A header block encoded and dropped unsent resets the HPACK encoder's
      table before the next block is encoded (sozu-proxy/sozu#1627).** The
      framing guarantee above does not cover HPACK: an unsent
      HEADERS/CONTINUATION block was encoded in `kawa.prepare`, so its
      insertions and any size update it carried are already in the
      connection's encoder table. Entries are numbered from the newest
      (RFC 7541 §2.3.3), so a missed insertion shifts every older entry in
      the encoder's table only, and a later block naming one makes the peer
      read ANOTHER field, silently. Only the stream parked in `expect_write`
      can hold unsent frames (a pass flushes each stream before preparing
      the next and ends at the first stall), so where a pass parks a stream
      it records `ConnectionH2::parked_header_block =
      h2_transmit::holds_header_frame(kawa)`, and the next
      `H2WritePhase::Start` calls `ConnectionH2::reset_encoder_table` when
      the park is gone (the stream was removed) or its `kawa.out` is empty
      (`forcefully_terminate_answer` or a default answer cleared it).
      Inside the converter, every path that throws encoded bytes away —
      `H2BlockConverter::check_header_capacity`, the `StatusLine::Unknown`
      abort, `finalize` clearing an unfinished block — goes through
      `H2BlockConverter::discard_encoded_block`, which does the same and
      re-arms the pass's signal; and a field block is never encoded before
      its closing `Flags { end_header }` is queued
      (`header_block_closing`): kawa's H1 parser queues trailer
      lines one by one and the closing flags only with the final CRLF, while
      `ParsingPhase::Trailers` is a main phase, so a pass used to encode a
      trailer still arriving and drop it. A block that the next queued flags
      do not close was cut short: it is dropped unencoded rather than waited
      on, and `ConnectionH2::end_stream`'s close-delimited arm ends a chunked
      response its backend closed mid-body (trailers included), like any
      other one that no EOF ended, with RST_STREAM, as
      `ConnectionH1::cut_response` does (§8.4), so no
      stream waits forever on trailers. A frame header that fails to serialise
      (it cannot: 9-byte buffer, length < 2^24) also resets the table.
      `Encoder::reset_table` empties the table and records the
      size updates `0`, then the maximum size, which the next block opens
      with (RFC 7541 §4.2), so the peer's decoder empties its table too. No
      frame is sent for the dropped block. Pinned by
      `a_header_block_dropped_with_its_stream_keeps_the_peer_table_in_sync`
      and `a_header_block_cleared_from_a_parked_stream_keeps_the_peer_table_in_sync`
      (`h2.rs`, red on `58550dd4`),
      `a_header_block_parked_across_two_stalled_passes_keeps_the_peer_table_in_sync`,
      `an_oversized_block_reset_outlives_the_pass_that_dropped_it` (`h2.rs`),
      `an_oversized_block_dropped_after_encoding_keeps_the_peer_table_in_sync`,
      `h1_trailers_split_across_reads_are_encoded_whole` (red on `fedb4304`),
      `a_chunked_response_closed_inside_its_trailers_ends_with_a_reset` (`h2.rs`,
      red on `d12c3299`), `an_unknown_status_line_keeps_the_size_update_signal`,
      `a_field_block_cut_short_never_stalls_its_stream`,
      `test_converter_finalize_clears_remaining_buffer`
      (`crates/kawa/src/protocol/h2/converter.rs`), `a_dropped_block_substitutes_fields_until_the_table_is_reset`
      (`crates/kawa/src/protocol/h2/hpack/tests.rs`), `holds_header_frame_finds_a_block_behind_other_frames`
      (`crates/kawa/src/protocol/h2/transmit.rs`) and the `fuzz_hpack_roundtrip` target.
    - **DATA prepared and dropped unsent gives its send credit back
      (sozu-proxy/sozu#1641).** `H2WritePhase::Prepare` debits the stream's
      and the connection's send windows (`H2FlowControl::consume_send_window`)
      for the DATA it encodes, before the socket takes any of it, while RFC
      9113 §6.9 counts only DATA that was sent: the peer returns credit for
      what it received and for nothing else. By the same "only the parked
      stream holds unsent frames" argument, where a pass parks a stream it
      records `ConnectionH2::parked_data`, the DATA payload `kawa.out` still
      holds whole (`h2_transmit::queued_data_payload`). The rest of a frame a
      partial write cut is not counted: the output queue adopted it and sends
      it whole (sozu-proxy/sozu#1625). `ConnectionH2::remove_dead_stream`
      gives the parked credit back to the connection window when it removes
      the parked stream, and re-arms WRITABLE when that reopens the window;
      the next `H2WritePhase::Start` gives back, to both windows, whatever a
      live park no longer queues (`forcefully_terminate_answer` or a default
      answer cleared it). Both go through `ConnectionH2::refund_parked_data`
      and `H2FlowControl::refund_send_window`. A refund that would pass
      2^31-1 means the peer's WINDOW_UPDATEs overgranted while the DATA sat
      parked: it is not applied and the connection sends
      GOAWAY(FLOW_CONTROL_ERROR), as for an overflowing increment (RFC 9113
      §6.9.1). Without it every such drop
      shrank the connection window for the life of the connection, until
      every stream's DATA waited on a WINDOW_UPDATE the peer would never
      send. Pinned by
      `data_dropped_with_its_parked_stream_gives_the_connection_window_back`,
      `data_dropped_from_a_live_parked_stream_gives_both_windows_back`,
      `data_a_partial_write_started_is_sent_whole_and_not_given_back`
      (`h2.rs`, red on `5db53c60`),
      `data_still_parked_after_a_second_stalled_pass_is_not_given_back`,
      `a_refund_the_peer_pushed_past_the_window_ceiling_is_a_flow_control_error`
      (`h2.rs`),
      `a_refund_past_the_window_ceiling_is_an_overflow_and_changes_nothing`,
      `queued_data_payload_counts_only_data_payload_octets`
      (`crates/kawa/src/protocol/h2/transmit.rs`)
      and `refund_gives_back_consumed_credit_and_reports_a_reopened_window`
      (`h2_flow_control.rs`).
    - **Queued output goes out before any new stream frame.** It is flushed
      by the control-frame preamble, and a transmit that finds it non-empty
      sends it ahead of the stream's own frames in the same `writev(2)`.
    Reading is independent of the queue but bounded by it: past one buffer of
    queued output (`ConnectionH2::output_read_cap`) `poll_read_target`
    withdraws READABLE until `ConnectionH2::consume_output` drains it below
    the cap, as HAProxy's demux stops on a full `mbuf` (`H2_CF_DEM_MROOM`).
    Only the connection's own frames count (`ConnectionH2::output_is_full`,
    `H2Output::overhead_len`), not the stream frames the queue adopted, the rest
    of a cut one or those in front of a SETTINGS acknowledgement: they can take a
    whole buffer, and nothing that the peer sent made them. They stay bounded, as
    no stream gets a new frame before the queue has drained. When those in front
    of the acknowledgement counted, a backend that took nothing of an upload, sent
    SETTINGS and answered was not read any more, and the client got a 504 (pinned
    by `settings_of_a_backend_that_takes_no_upload_do_not_hide_its_answer`,
    `mod.rs`, and
    `the_frames_in_front_of_an_acknowledgement_leave_the_output_bounded`, `h2.rs`).
    Nothing more is written to a backend that hangs up, so its queue would
    never drain: `Connection::drop_output` drops it, and what that backend had
    sent is read to the end (pinned by
    `a_response_whose_h2_backend_left_without_reading_is_delivered`, `mod.rs`).
    The rest of a cut frame goes with it, and a backend that only ended its own
    side still reads, so a session that closes then does not hear it out
    (`Connection::serves_nobody`, pinned by
    `a_backend_that_hung_up_gets_nothing_behind_a_cut_frame`, `mod.rs`).
    Before #1604, `zero` was both the frame-header input buffer and the
    control-frame output buffer, stream frames were serialised against it
    only through `expect_write`, and a stream removed while parked mid-frame
    left that frame truncated on the wire; the one-off defences that
    followed (`zero_output_deferred`, the `ResumeZero` flush stage,
    `expect_write = Some(Zero)`, the `zero_holds_output` read guard) are all
    gone with the shared buffer. Pinned by
    `a_removed_half_written_stream_still_completes_its_frame`,
    `a_removed_half_written_stream_does_not_corrupt_the_next_stream_frame`,
    `a_peer_reset_of_a_half_written_stream_still_completes_its_frame` (red
    on `a0785505`), `a_cut_header_block_is_completed_before_the_ack`, the
    #1601 half-written-frame tests, `h2_transmit`'s
    `frame_tail_cases`, `h2_output`'s unit tests,
    `a_full_output_queue_stops_reading_until_it_drains` and
    `the_rest_of_a_cut_frame_does_not_stop_reading`.

29. **A backend stream the backend has never seen gets no frame.** On
    `Position::Client`, until `front.consumed` is set no byte of the
    request has reached the socket, so its HEADERS have not left and the
    stream is idle on the backend. Retiring it (`ConnectionH2::end_stream`,
    `ConnectionH2::cancel_timed_out_streams`, `ConnectionH2::fail_request`)
    queues nothing, and a request in error is not handed to the converter
    (`H2WritePhase::Prepare`): a RST_STREAM on an idle stream is a connection
    error (RFC 9113 §5.1, §6.4) on a connection the other streams of the same
    frontend connection share. The client preface is the first thing queued on a backend
    connection (debug-asserted in the `ClientPreface` arm
    of `ConnectionH2::dispatch_writable_state`), and a write readiness while
    the server's SETTINGS are awaited is withdrawn, never answered with a
    disconnect (§2.2, §8.2, sozu-proxy/sozu#1631).

30. **Frames a backend connection encoded never leave on another one.**
    Once an H2 backend's write pass leaves a request's frames in `front.out`
    (`Stream::front_bound_to_backend`), that request is bound to the
    connection: `end_stream_decision` answers it `SendDefault(502)` rather
    than `Reconnect`, `ConnectionH2::handle_goaway_frame` answers it `503` rather
    than re-link it (debug-asserted: a re-linked stream holds no frame), and
    `ConnectionH2::start_stream` refuses any request whose `front.out` is not
    empty (§8.5, sozu-proxy/sozu#1632).

31. **A draining H2 session waits for a request still on its way to a
    backend, and a forced close is announced.** `Mux::shutting_down_inner`
    (`crates/proto/src/protocol/mux/mod.rs`) keeps an H2 frontend open while
    `ConnectionH2::peer_header_block_in_progress` holds (the rest of a HEADERS
    frame or a CONTINUATION is still to come, the block's stream is
    still `StreamState::Idle`) and while any stream is `StreamState::Link` —
    the state a CONTINUATION read by `Mux::drive_frontend_shutdown_io` leaves,
    since only `Mux::ready` links it. The request is then served and
    `ConnectionH2::finalize_write` sends the final GOAWAY with its id, as for
    any drained stream. Both waits are bounded by
    `h2_graceful_shutdown_deadline_seconds` (§8.3); when it elapses,
    `ConnectionH2::goaway_before_forced_close` queues the final
    `GOAWAY(NO_ERROR)` before the close, for every draining H2 session. Its
    `last_stream_id` is `H2StreamTable::highest_peer_stream_id`, except that a
    stream whose opening block never completed is excluded: every stream
    `ConnectionH2::create_stream` accepted has a lower id (RFC 9113 §5.1.1,
    §6.10), and a higher observed id can only be a refused stream, so the id
    two below it is reported and the client may retry it. The GOAWAY of an idle
    timeout reports the same id (`ConnectionH2::last_stream_acted_on`). With the knob at
    `0` the drain has no bound of its own and the wait ends with the
    connection's own timeouts. Before sozu-proxy/sozu#1647 the
    session closed as soon as the advisory GOAWAY was flushed, and a forced
    close sent no final GOAWAY at all. Pinned by
    `test_h2_graceful_drain_waits_for_an_incomplete_header_block`,
    `test_h2_graceful_drain_deadline_mid_header_block_sends_final_goaway`,
    `test_h2_graceful_drain_deadline_with_a_linked_stream_sends_final_goaway`
    (`crates/testing/e2e/src/tests/h2_tests.rs`, all red before the change) and
    `a_draining_h2_session_waits_for_a_stream_awaiting_its_link`. A HEADERS
    frame cut by the network, without any CONTINUATION, was left out until
    `a_drain_waits_for_the_rest_of_a_headers_frame`,
    `test_h2_graceful_drain_waits_for_the_rest_of_a_headers_frame` and
    `test_h2_graceful_drain_deadline_mid_headers_frame_sends_final_goaway`.
32. **An H2 trailer block ends a chunked H1 body with the last chunk.**
    Once it has accepted a trailer block, `kawa::h2::headers::decode_trailers` queues
    `Flags { end_body: true }` in front of the trailer fields and closes them
    with `Flags { end_header, end_stream }`, the block shape kawa's H1 parser
    gives a chunked trailer section; a refused block adds no marker. kawa's
    H1 serializer writes the last chunk `0\r\n` for the `end_body` block of
    a chunked message, so an H1 peer reads `0\r\n`, the trailer fields and
    the empty line (RFC 9112 §7.1), in both directions: a request from an H2
    client to an H1 backend, and a response from an H2 backend to an H1
    client. A block with no field left (empty, or every field elided) ends
    the body with `0\r\n\r\n`. `H2BlockConverter` ignores `end_body`: an
    H2 peer gets one trailer HEADERS frame with END_STREAM when a field is
    left, and an empty DATA frame with END_STREAM otherwise. Before
    sozu-proxy/sozu#1722 the block had no `end_body` marker: the backend read
    `5\r\nhello\r\ngrpc-status: 0\r\n\r\n` and took the first trailer
    field for a chunk-size line, which breaks the request framing on a
    keep-alive backend connection, and a block with no field left gave
    `5\r\nhello\r\n\r\n`, a body that never ends. Pinned by
    `handle_trailer_follows_the_last_chunk_on_h1`
    (`crates/kawa/src/protocol/h2/headers.rs`),
    `handle_trailer_with_every_field_elided_ends_the_chunked_body_on_h1`
    (`pkawa.rs`) and `test_h2_request_trailers_follow_last_chunk_h1_backend`
    (`crates/testing/e2e/src/tests/h2_security_header_injection.rs`), all red before the
    change.
33. **No frontend slot leaves the wire map un-recycled.** On an H2 frontend,
    every slot of `context.streams` that is not `StreamState::Recycle` is
    named by the connection's wire map (§4.3 invariant 4): a path that drops a
    frontend stream's wire id recycles its slot first, logging its request if
    no log has yet. `ConnectionH2::check_slot_ownership` (`h2.rs`) asserts it
    after every frame and at the end of every read and write pass of the
    frontend shell, so the whole unit and e2e suites hunt for an orphaning
    path. `ConnectionH2::reset_stream` was one: it left the slot `Unlinked`
    while every caller dropped the wire id, so the slot and its two pool
    buffers stayed out of reach until the session closed (§3.2). With that
    fix reverted, the assertion fires on the first provoked reset in
    `peer_provoked_reset_recycles_stream_slot`,
    `content_length_reset_recycles_stream_slot` and
    `reset_of_an_unlinked_stream_recycles_its_slot` (`h2.rs`).

34. **A client that stopped reading is closed at its frontend deadline.** A
    session is kept past that deadline for output its client has not taken only
    if the client took something since the deadline was armed (§7.1). Two
    changes would bring back a connection that lasts as long as its client
    wants, and a soft stop that never ends: an arm of `Mux::timeout_inner` that
    keeps the session for such output without setting `should_write`, and a path
    that moves, or clears, the deadline of a client that takes nothing and has
    nothing left to send. `Mux::ready` therefore ends each pass with a deadline
    for a client that holds up its output. Pinned by
    `a_client_that_takes_nothing_is_closed_at_its_deadline`,
    `a_request_that_ends_behind_a_held_up_response_leaves_its_client_a_deadline`,
    `a_client_that_takes_a_byte_is_kept_past_its_deadline`,
    `an_h2_client_that_takes_nothing_is_closed_at_its_deadline`,
    `what_a_client_took_before_it_acknowledged_the_settings_counts`,
    `an_early_delivery_keeps_what_the_client_had_taken`,
    `a_drain_pass_pushes_the_deadline_only_for_a_client_that_takes_something`
    and `bytes_behind_a_whole_request_move_no_deadline`
    (`mod.rs`), by `a_tcp_handler_counts_the_bytes_its_peer_reads` and
    `a_tls_handler_counts_the_bytes_its_peer_reads` (`socket.rs`), and end to
    end by `stalled_client_tests.rs`.

35. **The bytes of an H1 request head move no deadline.** That deadline is set
    once: when the client connects, or ends its TLS handshake, for its first
    request, at the first byte for a later one (§7.1). A frontend that awaits a
    head and arms its timeout all the same, on a read or on a write pass, brings
    back a connection that lasts as long as its client sends a byte now and
    then. Pinned by `the_bytes_of_a_first_request_head_do_not_move_its_deadline`,
    `a_later_request_head_has_request_timeout_from_its_first_byte` and
    `a_response_that_ends_gives_the_next_request_its_deadline` (`mod.rs`), by
    `what_comes_before_a_request_takes_from_its_time` (`crates/proto/src/http.rs`),
    and end to end by `slow_request_tests.rs`.

---

## 10. Pointers for First Steps

If you are fixing a bug in this module:

- **Panic on `context.streams[gid]`** — start at §5, then walk every
  stream-removal site listed in §5.4. The fix is usually a missed invalidation
  of `expect_write`/`expect_read`.
- **Hung session** — check §7. Verify the timer in question is being reset only
  on application activity, not on control frames.
- **Doubled metrics / gauge drift** — check §9 item 14, then read the ledger:
  every `Backend::active_requests` and `Backend::active_connections` write on
  this path goes through `BackendRegistry::apply`, driven by
  `Mux::apply_backend_deltas`, so the drift is either a missing
  `Context::record_backend_delta` at a stream-removal site or a drain that
  ran after something read the counter. After a WebSocket upgrade the one
  connection the `Pipe` kept is the exception: `Pipe::close` releases it.
- **Truncated response / TLS decode error** — check `has_pending_write`
  (`h2.rs`), `delay_close_for_frontend_flush` (`mod.rs`), and the TLS
  drain logic in the `Position::Server` arm of `H2Shell::close`
  (`h2.rs`; the arm is one of eight identical `Position::Server => {`
  lines, hence the symbol).
- **Stream count underflows `max_concurrent_streams`** — see
  `prune_inactive_streams_while_closing` (`h2.rs`) and make sure every
  removal increments nothing and decrements what it should.

Last revision date of the surviving line anchors: 2026-09-28, when the last
five `file.rs:NNN` anchors outside a pinned code block (§3.3, §4.2, §5.1,
§5.2, §7.5) were converted to the symbols their prose names; the only line
numbers left in this file are the ranges of pinned code blocks, which
`check_doc_citations.py` compares line by line. The sweep before that was
2026-09-25, against
`refactor/h2-writable-flush-lift` (issue #1339 Q10, lifting the
`(H2State::Error, Position::Server)` and `H2State::GoAway` flush triples out of
`ConnectionH2::writable` into `ConnectionH2::dispatch_writable_state` and
`ConnectionH2::dispatch_writable_state_after_flush`, and moving `writable`
itself into the shell impl block), which re-anchored the 50 spans its own edits
shifted. Every one was remapped by CONTENT — `difflib.SequenceMatcher`
equal-opcodes from `c5c80909`, never a global offset — and then checked on two
keys: byte-identical line text, and an identically-named enclosing item. The
`H2WritePhase::Resume` outbound-byte refresh in §5.4's timer bullet dropped its
number for the symbol instead, because this changeset's insertions moved it onto
a line number another span already carried at the base revision, and the drift
rule compares a reused number against whatever the base revision put on it
(sozu-proxy/sozu#1447) — the same remedy the
`ConnectionH2::poll_read_target` anchor beside it already carries.
`doc/h2_mux_internals.md`'s `writable()` signature block is the one span content
could not map, because a ~3 350-line move is a delete plus an insert and not an
equal opcode; it was re-anchored by hand and its five quoted lines verified
byte-for-byte. The previous sweep was 2026-09-24, against
`refactor/h2-finalize-write-split` (issue #1339 Q10, splitting
`ConnectionH2::finalize_write` and `ConnectionH2::flush_pending_control_frames`
at their flush points), which re-anchored 23 anchors and dropped §8.1's
`finalize_write` caller pin in favour of the symbol that sentence already names.
Keep this line _actually_
current when you touch the file — greppable as "Last revision date".

---

## 11. Close-path log severity tiers

The TLS-drain warning at `H2Shell::close` (`h2.rs`, `Position::Server`
arm) fires when `socket_wants_write()` is still true after `MAX_DRAIN_ROUNDS`
empty `socket_write_vectored(&[])` calls. The severity is tiered along
**stream-count + close-state**, not peer-vs-operator. The tier is intentionally
orthogonal to — and composes with — the send-side `H2Error`-variant tier in
`ConnectionH2::goaway` (`h2.rs`); both rules demote benign paths and keep
loss-bearing paths loud.

| Stream count   | `H2State`           | Severity | Rationale                                                                                                                                                                                                                                                                         |
| -------------- | ------------------- | -------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `streams != 0` | any                 | `error!` | Live streams at close time. Response bytes may have been queued in the TLS write buffer and stranded by the kernel RST. Real data loss is possible.                                                                                                                               |
| `streams == 0` | `GoAway` or `Error` | `warn!`  | Idle close after a GOAWAY exchange (peer-initiated abort, idle timeout or our own graceful drain). What is stranded is best-effort GOAWAY/close_notify; no application data was queued. Covers both the production HAProxy-chain RST race and operator soft-stop on an already-idle connection. |
| `streams == 0` | any other state     | `error!` | Idle close from an unexpected state (no GOAWAY exchange, e.g. `Header` or `Settings`). Worth keeping loud so unknown teardown paths surface.                                                                                                                                      |

The format string is prefixed with `"{}"` and `log_context!(self)` so the line
carries the canonical `MUX-H2 Session(...)` envelope. This matches every other
log site on `ConnectionH2`, which is required for operators to grep-correlate
against the preceding `WARN MUX-H2` GOAWAY-receipt line for the same session.

Regression coverage:

- `crates/testing/e2e/src/tests/h2_correctness_tests.rs::test_h2_peer_goaway_protocol_error_then_rst_clean_drain`
  — peer abort with stream count zero (the production scenario; new `warn!`
  path).
- `test_h2_peer_goaway_no_error_clean_close` — happy-abort baseline.
- `test_h2_peer_goaway_during_response_body` — in-flight stream at close time
  (`error!` path; asserts the stream is torn down).
- `crates/proto/tests/log_layout.rs` — static check that this site uses
  `log_context!(self)` and that no protocol/runtime log call drifts away from
  the canonical envelope.

---

## 12. What a request costs on the nominal path

The hot-path work of 2026-09-26 to 2026-09-28 (`doc/hot_path_zero_copy.md`)
left the mux with the costs below. Measured figures per protocol are in
`doc/lifetime_of_a_session.md` §6.7 (H1) and §7.6 (H2); this section says where
in the mux each remaining cost sits, so a change that adds one is visible in
review.

**Once per session.** The session object (`Rc<RefCell<HttpSession>>` or
`HttpsSession`) holds the `Mux` inline, including the first backend connection
(`BackendConnections`), the frontend's timer handle (`MuxTimeouts`), the first
entry of `Context::backend_streams` (`InlineTokenMap` of `LinkedStreams`) and an
empty `DebugHistory`. A connection's first stream slot, its first
`BackendRegistry` entry, `Context::pending_links` and its write-descriptor
vectors (`io_slices`) are each allocated once, sized for one. The H2 output
queue (`H2Output`) holds 128 bytes inline and allocates only under
backpressure.

**Once per connection.** The access log's RTT cells cost one
`getsockopt(TCP_INFO)` per connection and side, at its first logged request
(`memoized_rtt`, `Connection::rtt`). The H1 forwarding values are rendered once
per frontend connection (`ForwardingHop`, `kawa_h1/LIFECYCLE.md` §2). A backend
connection costs `socket`, `connect`, `setsockopt(TCP_NODELAY)` and
`epoll_ctl(EPOLL_CTL_ADD)` when it is dialled (`Mux::dial_backend`, `Mux::attach_dialed`), and its
`close(2)` with no `EPOLL_CTL_DEL`; a `shutdown(SHUT_WR)` only while its peer has
not closed (`shutdown_write`).

**Once per request or stream.** The stream's request id is minted without a
system call (`Context::next_request_id`) and rendered once into an `Rc<str>`
that its headers and its log line share. Routing, the per-(cluster,
source-IP) gate and a reused backend copy no identifier: the cluster id is a
`ClusterId = Arc<str>` and the backend id an `Rc<str>` interned per session
(`BackendRegistry::id_for`), both cloned by reference count. One read per
direction and flight (a short read stops it, `update_readiness_after_read`),
one `writev(2)` per direction and write pass (`h2_transmit::gather`, and
`h2_transmit::gather_after` behind the H2 output queue), and one access-log
record rendered into the logger's reused buffer. The clock is sampled
once per `Mux` pass through the vDSO (§7.5). Returning an H1 backend connection
to the keep-alive pool costs no system call when its response ended on a short
read; one `recv(MSG_PEEK)` is paid only for a connection that has an input edge
recorded with no request outstanding (`H1Shell::probe_unsolicited_input`,
§3.2).

**What is held by tests.** The allocation budgets use `crate::test_allocations`
(`doc/testing.md` §2) and the system-call counts use counters compiled under
`cfg(test)` (`protocol::mux::sample_rtt`'s read count, `shutdown_write`'s
shutdown count, `crate::socket::tls_writes`, `h1::unsolicited_probes`); the list of tests, one per
property, is `doc/hot_path_zero_copy.md` §5.
