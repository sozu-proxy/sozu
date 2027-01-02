//! Field blocks of HTTP/2: what Sōzu makes of the decoder of kawa.
//!
//! `kawa::h2::headers` decodes a block and checks its fields. This module gives
//! it the limits of the listener, takes the client-attribution and forbidden
//! fields out of the trailers, hands the RFC 9218 priority to the H2
//! `Prioriser`, and turns each refusal into the rejection metrics of
//! `doc/configure.md` and a log line.

pub(super) use kawa::h2::headers::parse_rfc9218_priority;
use kawa::{
    Kind,
    h1::{ParserCallbacks, trailers::reads_as_request_line},
    h2::headers::{
        FieldBlockError, FieldBlockLimits, FieldBlockReport, RejectReason, decode_head,
        decode_trailers,
    },
};
use sozu_command::logging::ansi_palette;

use crate::{
    pool::Checkout,
    protocol::{
        http::editor::{TRAILER_FORBIDDEN_FIELDS, TRAILER_SPOOF_VECTOR_HEADERS},
        mux::{
            GenericHttpStream, StreamId,
            h2::MetricEvent,
            h2_scheduler::Prioriser,
            hpack::Decoder,
            parser::{H2Error, PriorityPart},
        },
    },
};

/// Module-level prefix used on every log line emitted from the pkawa H2
/// converter. Pkawa operates on raw HPACK blocks without direct session
/// context, so a single `MUX-PKAWA` label is used, colored bold bright-white
/// (uniform across every protocol) when the logger supports ANSI.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-PKAWA{reset}\t >>>", open = open, reset = reset)
    }};
}

/// Per-trailer-block byte cap (trailer carve-out). HEADERS and trailers
/// run independent budget counters against
/// `SETTINGS_MAX_HEADER_LIST_SIZE`, so without a tighter trailer-only
/// ceiling the effective per-stream cap doubles. Real-world gRPC trailer
/// blocks observed in production are 1–4 KB; 8 KiB leaves comfortable
/// headroom while denying a peer the chance to spend a second
/// `MAX_HEADER_LIST_SIZE` worth of bytes after the request HEADERS were
/// already accepted. True cumulative-per-stream tracking is a follow-up
/// (it requires adding a `Stream::cumulative_header_bytes` field plumbed
/// through every HEADERS / CONTINUATION / trailer entry point).
pub const MAX_TRAILER_BYTES: usize = 8 * 1024;

/// Compile-time mapping from `(prefix, RejectReason)` to a static metric key.
///
/// Same `concat!`-based pattern as `h2_error_metric_key!` in `mux/h2.rs`:
/// the literal is materialised at compile time so the statsd drain can store
/// it as `&'static str` without a per-rejection allocation. Adding a new
/// `RejectReason` variant fails the build inside this match — the metric
/// breakdown stays in lock-step with the bounded enum (and with
/// `doc/configure.md`'s HTTP/2 header validation table).
macro_rules! reject_metric_key {
    ($prefix:literal, $reason:expr) => {
        match $reason {
            RejectReason::InvalidNameByte => concat!($prefix, ".invalid_name_byte"),
            RejectReason::ConnectionSpecificHeader => {
                concat!($prefix, ".connection_specific_header")
            }
            RejectReason::TeNotTrailers => concat!($prefix, ".te_not_trailers"),
            RejectReason::CrlfInValue => concat!($prefix, ".crlf_in_value"),
            RejectReason::NulInValue => concat!($prefix, ".nul_in_value"),
            RejectReason::OversizedPseudoValue => concat!($prefix, ".oversized_pseudo_value"),
            RejectReason::InvalidMethod => concat!($prefix, ".invalid_method"),
            RejectReason::ConnectMethod => concat!($prefix, ".connect_method"),
            RejectReason::InvalidScheme => concat!($prefix, ".invalid_scheme"),
            RejectReason::InvalidPath => concat!($prefix, ".invalid_path"),
            RejectReason::InvalidStatus => concat!($prefix, ".invalid_status"),
            RejectReason::ClTeConflict => concat!($prefix, ".cl_te_conflict"),
            RejectReason::DuplicateCl => concat!($prefix, ".duplicate_cl"),
            RejectReason::DuplicatePseudo => concat!($prefix, ".duplicate_pseudo"),
            RejectReason::PseudoAfterRegular => concat!($prefix, ".pseudo_after_regular"),
            RejectReason::UnknownPseudo => concat!($prefix, ".unknown_pseudo"),
            RejectReason::EmptyPseudo => concat!($prefix, ".empty_pseudo"),
            RejectReason::HeaderListOverBudget => concat!($prefix, ".header_list_size"),
            RejectReason::TooManyHeaderFields => concat!($prefix, ".header_fields"),
        }
    };
}

/// Increment the per-reason counter `h2.headers.rejected.<reason>` and the
/// per-rejection-event counter `h2.headers.rejected.total`. The total is the
/// coarse roll-up dashboards alert on; the per-reason counter is the breakdown
/// SOC uses to triage. Emitting both per call (rather than total once per
/// request) keeps the totals in lockstep with the breakdown — easier to
/// reconcile when a single request piles up several rejections.
fn metric_reject(reason: RejectReason, events: &mut Vec<MetricEvent>) {
    events.push(MetricEvent::HeaderRejected {
        reason_key: reject_metric_key!("h2.headers.rejected", reason),
    });
}

/// Log why `handle_header` or `handle_trailer` refused a block, and answer with
/// the error of the stream, or of the connection when the flag is set.
fn refuse(error: FieldBlockError, block: &str) -> (H2Error, bool) {
    match error {
        FieldBlockError::Hpack(error) => {
            error!("{} INVALID FRAGMENT: {:?}", log_module_context!(), error);
        }
        FieldBlockError::ListTooLarge { size, max } => error!(
            "{} HPACK decoded {} size {} exceeds MAX_HEADER_LIST_SIZE {}",
            log_module_context!(),
            block,
            size,
            max
        ),
        FieldBlockError::TooManyFields { count, max } => error!(
            "{} HPACK {} field count {} exceeds max_header_fields {}",
            log_module_context!(),
            block,
            count,
            max
        ),
        FieldBlockError::Malformed if block == TRAILER => {
            error!("{} INVALID TRAILERS", log_module_context!());
        }
        FieldBlockError::Malformed => error!("{} INVALID HEADERS", log_module_context!()),
        FieldBlockError::Connect => warn!(
            "{} rejecting request: the CONNECT method is not supported",
            log_module_context!()
        ),
        FieldBlockError::InvalidPathForm => {}
        FieldBlockError::SeveralHosts => error!(
            "{} H2 host header: multiple disagreeing values",
            log_module_context!()
        ),
        FieldBlockError::HostNotAuthority => error!(
            "{} H2 host header does not match :authority",
            log_module_context!()
        ),
        FieldBlockError::SwitchingProtocols => error!(
            "{} :status 101 in an H2 response (RFC 9113 §8.6)",
            log_module_context!()
        ),
        FieldBlockError::InterimEndsStream => error!(
            "{} END_STREAM on an informational response (RFC 9113 §8.1)",
            log_module_context!()
        ),
        FieldBlockError::MissingBody { length } => error!(
            "{} END_STREAM with non-zero Content-Length: {} (RFC 9113 §8.1.1)",
            log_module_context!(),
            length
        ),
    }
    (error.code(), error.is_connection_error())
}

/// How the log lines name a head and a trailer block.
const HEADER: &str = "header";
const TRAILER: &str = "trailer";

/// Decode a HEADERS field block into `kawa`: the head of a message when
/// `kawa` is in its initial phase, its trailers otherwise.
///
/// A refused head leaves no block behind. An H1 frontend writes while an
/// interim head is still queued in front of the refused one
/// (`kawa::response::reopen_behind_interim_head`,
/// `crates/kawa/src/protocol/response.rs`): the blocks left would reach a
/// converter that has no way to write them.
///
/// Sōzu sets up no tunnel and sends `SETTINGS_ENABLE_CONNECT_PROTOCOL` as 0, so
/// it serves no CONNECT: `decode_head` refuses each of them. A refused request
/// keeps its method, its authority and its path for the access log
/// (`Stream::generate_access_log`, `crates/proto/src/protocol/mux/stream.rs`,
/// reads them through `rejected_request_line`, sozu-proxy/sozu#1566).
#[allow(clippy::too_many_arguments)]
pub fn handle_header<C>(
    decoder: &mut Decoder,
    prioriser: &mut Prioriser,
    stream_id: StreamId,
    kawa: &mut GenericHttpStream,
    input: &[u8],
    end_stream: bool,
    callbacks: &mut C,
    max_header_list_size: u32,
    max_header_fields: u32,
    elide_x_real_ip: bool,
) -> (Vec<MetricEvent>, Result<(), (H2Error, bool)>)
where
    C: ParserCallbacks<Checkout>,
{
    // Owned here and returned, rather than taken as an eleventh parameter:
    // this function already carries ten and an
    // `#[allow(clippy::too_many_arguments)]`, and #1341 rejected a twelfth
    // parameter for exactly that reason. The return type already crosses the
    // boundary, so the events travel on something that was already there. An
    // empty `Vec` does not allocate, so the path that rejects nothing — the
    // common one — costs nothing.
    let mut events: Vec<MetricEvent> = Vec::new();
    if !kawa.is_initial() {
        let status = handle_trailer(
            kawa,
            input,
            end_stream,
            decoder,
            max_header_list_size,
            max_header_fields,
            elide_x_real_ip,
            &mut events,
        );
        return (events, status);
    }
    let limits = FieldBlockLimits {
        max_list_size: max_header_list_size as usize,
        max_fields: max_header_fields as usize,
    };
    let (report, status) = decode_head(
        decoder,
        kawa,
        input,
        end_stream,
        limits,
        &mut LogHead(callbacks),
    );
    let FieldBlockReport {
        rejected,
        priority,
        content_length_elided,
    } = report;
    for reason in rejected {
        metric_reject(reason, &mut events);
    }
    if let Some((urgency, incremental)) = priority {
        prioriser.push_priority(
            stream_id,
            PriorityPart::Rfc9218 {
                urgency,
                incremental,
            },
        );
    }
    if content_length_elided {
        debug!(
            "{} content-length removed from a 1xx or 204 response (RFC 9110 §8.6)",
            log_module_context!()
        );
    }
    let status = status.map_err(|error| refuse(error, HEADER));
    (events, status)
}

/// The callbacks of a head, behind the log line that tells where the storage
/// holds it: the head is whole by then, and they are the first to edit it.
struct LogHead<'a, C>(&'a mut C);

impl<C: ParserCallbacks<Checkout>> ParserCallbacks<Checkout> for LogHead<'_, C> {
    fn on_headers(&mut self, kawa: &mut GenericHttpStream) {
        debug!(
            "{} index: {}/{}/{}",
            log_module_context!(),
            kawa.storage.start,
            kawa.storage.head,
            kawa.storage.end
        );
        self.0.on_headers(kawa);
    }
}

/// Decode an H2 trailer HEADERS frame and append the validated trailer
/// pairs to `kawa.blocks`.
///
/// The shared `HttpContext::on_request_headers` callback that handles
/// elision on **initial** HEADERS frames is **not** invoked here, so any
/// listener-scoped header rewrites must be plumbed in explicitly.
///
/// ── Spoof-vector elision per RFC 9110 §6.5 ──
///
/// RFC 9110 §6.5 forbids trailers from carrying fields that affect
/// "message framing, message routing, or response semantics." sōzu
/// handles seven client-attribution headers on the initial HEADERS pass
/// (`HttpContext::on_request_headers` in
/// `crates/proto/src/protocol/kawa_h1/editor.rs`; the router also injects
/// `X-Forwarded-Host` on a host rewrite), listed once in
/// `TRAILER_SPOOF_VECTOR_HEADERS` (same file) so the H1 trailer path
/// (`HttpContext::filter_request_trailers`) drops exactly the same names:
///   * `X-Real-IP` is replaced by the post-PROXY-v2 peer IP when
///     `send_x_real_ip = true` and stripped client-side when
///     `elide_x_real_ip = true`.
///   * `X-Forwarded-For` has the peer IP appended.
///   * `Forwarded` (RFC 7239) has a `proto=…;for=…;by=…` clause appended.
///   * `X-Request-Id` is preserved verbatim (de-facto correlation
///     header used by Envoy/HAProxy/most LBs).
///   * `X-Forwarded-Proto`, `X-Forwarded-Port` and `X-Forwarded-Host` are
///     synthesised (`both`, `x_forwarded`) or removed (`rfc7239`)
///     according to the listener's `forwarded_headers` mode.
///
/// A naive H2 client could otherwise smuggle any of those by sending
/// them as a trailer block: an H2 backend that merges trailers into
/// its header view (gRPC-style, or anything that uses
/// `headers::extend(trailers.iter())`) would observe an attacker-
/// controlled value. The seven elisions below run **unconditionally** —
/// the spec already prohibits them, the operator gains no observability
/// or routing signal from a trailer-side copy, and forwarding them is
/// strictly a spoof vector.
///
/// ── Forbidden-field elision per RFC 9110 §6.5.1 ──
///
/// A request trailer field named in `TRAILER_FORBIDDEN_FIELDS`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`) — framing, routing, request
/// modifiers, authentication and content-processing fields — is elided as
/// well, and counted in `h2.trailer.forbidden_field_elided`, the list and the
/// rule `HttpContext::filter_request_trailers` applies to an H1 chunked
/// trailer section (sozu-proxy/sozu#1714). The connection-specific names that
/// list shares with RFC 9113 §8.2.2 never get that far:
/// the decoder refuses them first as a malformed field
/// block. A response trailer keeps these fields, as on H1. The elision runs
/// in the frontend decode, before a backend is chosen, so the set of
/// trailer fields left for an H1 or an H2 backend is the same.
///
/// ── Elision of a request line (CWE-444) ──
///
/// So is a request trailer whose value makes a request line of it for an H1
/// backend that does not read trailers
/// (`kawa::h1::trailers::reads_as_request_line`), as on H1, and it is counted
/// in the same metric. The name does not matter to such a backend.
///
/// `elide_x_real_ip` is kept as an explicit parameter for symmetry
/// with the initial-HEADERS path's listener flag, but the trailer-side
/// elision of `x-real-ip` no longer depends on it — the listener flag
/// only governs whether sōzu *injects* an `X-Real-IP` header on the
/// forward, never whether it filters one off the wire.
#[allow(clippy::too_many_arguments)]
pub fn handle_trailer(
    kawa: &mut GenericHttpStream,
    input: &[u8],
    end_stream: bool,
    decoder: &mut Decoder,
    max_header_list_size: u32,
    max_header_fields: u32,
    elide_x_real_ip: bool,
    events: &mut Vec<MetricEvent>,
) -> Result<(), (H2Error, bool)> {
    // Acknowledge the parameter; dropping it would force a callsite
    // change. The elision below covers x-real-ip unconditionally so
    // the listener flag is no longer a gate for trailer-side defence.
    let _ = elide_x_real_ip;
    // HEADERS and trailers each tracked an independent `decoded_bytes`
    // counter against `max_header_list_size`, so the
    // effective per-stream budget was `2 × MAX_HEADER_LIST_SIZE`
    // (~128 KiB at the default). True per-stream cumulative tracking
    // would require plumbing a shared counter through the `Stream`
    // struct; in the interim, cap trailer-only budget at `MAX_TRAILER_BYTES`
    // — well above legitimate gRPC trailer sizes (1-4 KB observed in the
    // wild, RFC 9110 §6.5 imposes no minimum) and an order of magnitude
    // tighter than the HEADERS cap.
    let limits = FieldBlockLimits {
        max_list_size: (max_header_list_size as usize).min(MAX_TRAILER_BYTES),
        max_fields: max_header_fields as usize,
    };
    // The trailer carve-out can only tighten the budget, never relax it below
    // the negotiated MAX_HEADER_LIST_SIZE.
    debug_assert!(
        limits.max_list_size <= max_header_list_size as usize
            && limits.max_list_size <= MAX_TRAILER_BYTES,
        "trailer budget is the min of MAX_HEADER_LIST_SIZE and the carve-out cap"
    );
    let elide = |kind: Kind, name: &[u8], value: &[u8]| {
        // ── Spoof-vector elision per RFC 9110 §6.5 ──
        //
        // RFC 9110 §6.5 forbids trailers from carrying message-routing
        // semantics. The client-attribution headers of
        // `TRAILER_SPOOF_VECTOR_HEADERS` (`crates/proto/src/protocol/kawa_h1/editor.rs`,
        // shared with the H1 trailer path) are the ones sōzu manages on the
        // initial-HEADERS pass; depending on the listener's
        // `forwarded_headers` mode it synthesises, extends, removes or passes
        // each one through as sent (`none` touches no forwarding header, and
        // `x_forwarded` leaves `Forwarded` alone). Whatever the mode, a
        // trailer copy never went through that pass, so admitting them as
        // trailers would let a naive H2 client smuggle a spoofed value to a
        // backend that merges trailers into its header view. Drop them
        // unconditionally — keys are already lower-case here (the decoder
        // rejects any uppercase byte per RFC 9113 §8.2), so a byte-equality
        // check is sufficient.
        // `incr!` records the rejection so dashboards observe the
        // attempted smuggle without spamming logs.
        if TRAILER_SPOOF_VECTOR_HEADERS.contains(&name) {
            events.push(MetricEvent::TrailerSpoofVectorElided);
            return true;
        }
        // ── Forbidden-field elision per RFC 9110 §6.5.1 ──
        //
        // The request-side names of `TRAILER_FORBIDDEN_FIELDS`
        // (`crates/proto/src/protocol/kawa_h1/editor.rs`, shared with the H1 trailer
        // path): a trailer copy of `content-length`, `host`, `authorization`,
        // `cookie`, a conditional or a content-processing field never went
        // through the header-block handling, and RFC 7230 §4.1.2 has a
        // recipient ignore it. The decoder asks once the field is
        // validated, so the connection-specific names both lists hold keep
        // their RFC 9113 §8.2.2 stream error, and once it is counted, so an
        // elided field still counts against `max_header_fields`. Keys are
        // lower-case here, as for the spoof vectors above. Responses are
        // left alone, as `HttpContext::filter_request_trailers` leaves them.
        //
        // `reads_as_request_line` keeps out, whatever its name, the field that
        // a backend which does not read the trailer section takes for the next
        // request of the connection.
        if matches!(kind, Kind::Request)
            && (TRAILER_FORBIDDEN_FIELDS.contains(&name) || reads_as_request_line(value))
        {
            events.push(MetricEvent::TrailerForbiddenFieldElided);
            return true;
        }
        false
    };
    let (report, status) = decode_trailers(decoder, kawa, input, end_stream, limits, elide);
    for reason in report.rejected {
        metric_reject(reason, events);
    }
    // A message framed by Content-Length keeps its trailer block, for every
    // peer: `kawa::h2::converter::H2BlockConverter` forwards it to an H2 peer,
    // and the H1 write path drops it (`drop_length_framed_trailers`,
    // `crates/proto/src/protocol/mux/h1.rs`), because HTTP/1.1 carries trailers
    // only with chunked coding (RFC 9112 §7.1).
    status.map_err(|error| refuse(error, TRAILER))
}

#[cfg(test)]
mod tests {
    use kawa::{Block, BodySize, Flags, Pair, ParsingPhase, StatusLine, Store};

    use super::*;
    use crate::protocol::kawa_h1::editor::HttpContext;

    /// Read a process-local counter by raw key, treating an absent key as 0.
    fn proxy_counter(key: &str) -> i64 {
        use sozu_command::proto::command::filtered_metrics::Inner;
        crate::metrics::METRICS.with(|metrics| {
            metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(key)
                .and_then(|fm| fm.inner.as_ref())
                .and_then(|inner| match inner {
                    Inner::Count(v) => Some(*v),
                    _ => None,
                })
                .unwrap_or(0)
        })
    }

    /// A header rejection is RETURNED, not recorded.
    ///
    /// `metric_reject` is the single emission point for all 23 rejection call
    /// sites in this module, so it is the one place where pkawa could reach
    /// the worker-local `METRICS` aggregator behind its caller's back. It is
    /// also invisible from the outside: a rejection that both emits directly
    /// AND returns an event double-counts, and one that emits directly and
    /// returns nothing looks identical to a correct one on the dashboard.
    ///
    /// To SEE THIS RED: put `incr!(names::h2::HEADERS_REJECTED_TOTAL);` back
    /// at the top of `metric_reject` (with `use crate::metrics::names;`). The
    /// first assertion fails with `left: <before + 1>, right: <before>` —
    /// pkawa writing the registry its caller is supposed to own.
    #[test]
    fn a_header_rejection_is_returned_not_recorded() {
        let before = proxy_counter(crate::metrics::names::h2::HEADERS_REJECTED_TOTAL);

        let mut events = Vec::new();
        metric_reject(RejectReason::InvalidMethod, &mut events);

        assert_eq!(
            proxy_counter(crate::metrics::names::h2::HEADERS_REJECTED_TOTAL),
            before,
            "pkawa must not write METRICS: the rejection travels back to \
             `ConnectionH2` as a MetricEvent and its shell records it"
        );
        assert_eq!(events.len(), 1, "exactly one event per rejection");
        assert!(
            matches!(events[0], MetricEvent::HeaderRejected { .. }),
            "and it carries the per-reason key alongside the roll-up, got {:?}",
            events[0]
        );
    }

    // ── store_pseudo_header ──────────────────────────────────────────────

    /// Create a `GenericHttpStream` backed by a pool `Checkout` for testing.
    fn make_generic_kawa(pool: &mut crate::pool::Pool, kind: Kind) -> GenericHttpStream {
        let checkout = pool.checkout().expect("pool checkout should succeed");
        kawa::Kawa::new(kind, kawa::Buffer::new(checkout))
    }

    // ── field values: leading / trailing SP / HTAB (RFC 9113 §8.2.1) ─────

    /// The `(name, value)` of every header a decoded block stored, and the
    /// HTTP/1.1 head kawa serializes from it — what a predicate, the
    /// Basic-auth check and an H1 peer read.
    type StoredBlock = (Vec<(Vec<u8>, Vec<u8>)>, String);

    /// Decode `headers` as a `kind` field block (END_STREAM set) through
    /// `handle_header`, then serialize it for an HTTP/1.1 peer.
    fn stored_block(
        pool: &mut crate::pool::Pool,
        kind: Kind,
        headers: &[(&[u8], &[u8])],
    ) -> StoredBlock {
        let (_events, result, mut kawa) = decode_block(pool, kind, headers, true);
        assert!(result.is_ok(), "handle_header failed: {:?}", result.err());
        (stored_fields(&kawa), h1_head(&mut kawa))
    }

    /// What `handle_header` made of a field block: the metric events it
    /// returned, its verdict, and the message it left in kawa.
    type DecodedBlock = (
        Vec<MetricEvent>,
        Result<(), (H2Error, bool)>,
        GenericHttpStream,
    );

    /// HPACK-encode `headers` and decode them as a `kind` field block through
    /// `handle_header`, whether the block is accepted or refused.
    fn decode_block(
        pool: &mut crate::pool::Pool,
        kind: Kind,
        headers: &[(&[u8], &[u8])],
        end_stream: bool,
    ) -> DecodedBlock {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in headers {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let mut kawa = make_generic_kawa(pool, kind);
        struct NoOpCallbacks;
        impl kawa::h1::ParserCallbacks<crate::pool::Checkout> for NoOpCallbacks {
            fn on_headers(&mut self, _kawa: &mut GenericHttpStream) {}
        }
        let (events, result) = handle_header(
            &mut crate::protocol::mux::hpack::Decoder::new(),
            &mut Prioriser::default(),
            1,
            &mut kawa,
            &encoded,
            end_stream,
            &mut NoOpCallbacks,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
        );
        (events, result, kawa)
    }

    /// The `(name, value)` of every header `kawa` stores and has not elided.
    fn stored_fields(kawa: &GenericHttpStream) -> Vec<(Vec<u8>, Vec<u8>)> {
        let buffer = kawa.storage.buffer();
        kawa.blocks
            .iter()
            .filter_map(|block| match block {
                Block::Header(pair) if !pair.is_elided() => Some((
                    pair.key.data(buffer).to_vec(),
                    pair.val.data(buffer).to_vec(),
                )),
                _ => None,
            })
            .collect()
    }

    /// The HTTP/1.1 head kawa serializes from the blocks of `kawa`.
    fn h1_head(kawa: &mut GenericHttpStream) -> String {
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let head: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        String::from_utf8(head).expect("the serialized head must be UTF-8")
    }

    /// The first stored value of `name`, as `FrontRequestHeaders::header`
    /// (`crates/proto/src/protocol/mux/router.rs`) hands it to a header predicate.
    fn stored_value(stored: &[(Vec<u8>, Vec<u8>)], name: &[u8]) -> Option<Vec<u8>> {
        stored
            .iter()
            .find(|(key, _)| key.as_slice() == name)
            .map(|(_, value)| value.to_owned())
    }

    fn request_with(
        name: &'static [u8],
        value: &'static [u8],
    ) -> [(&'static [u8], &'static [u8]); 5] {
        [
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":path", b"/"),
            (b":authority", b"example.com"),
            (name, value),
        ]
    }

    /// The Basic-auth check (`decode_basic_credentials`,
    /// `crates/proto/src/protocol/mux/auth.rs`) reads the stored value and assumes the
    /// parser removed the whitespace around it. A trailing SP or a leading
    /// HTAB used to refuse, over HTTP/2 only, a credential HTTP/1.1 accepts.
    ///
    /// TO SEE THIS RED: store `value` instead of `trim_ows(value)` in
    /// `write_regular_header`.
    #[test]
    fn a_padded_authorization_value_authenticates_as_on_http1() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for sent in [
            &b"Basic YWRtaW46c2VjcmV0"[..],
            b"Basic YWRtaW46c2VjcmV0 ",
            b"\tBasic YWRtaW46c2VjcmV0",
            b" Basic YWRtaW46c2VjcmV0\t",
        ] {
            let (stored, _) = stored_block(
                &mut pool,
                Kind::Request,
                &request_with(b"authorization", sent),
            );
            let value = stored_value(&stored, b"authorization").expect("authorization is stored");
            let credentials = crate::protocol::mux::auth::decode_basic_credentials(&value);
            assert_eq!(
                credentials.map(|(username, _)| username).as_deref(),
                Some("admin"),
                "authorization sent as {sent:?}"
            );
        }
    }

    // ── CONNECT is refused ────────────────────────────────────────────────

    /// The fields of a block, as `decode_block` takes them.
    type Fields = [(&'static [u8], &'static [u8])];

    /// The reason keys of the header rejections among `events`.
    fn rejection_keys(events: &[MetricEvent]) -> Vec<&'static str> {
        events
            .iter()
            .filter_map(|event| match event {
                MetricEvent::HeaderRejected { reason_key } => Some(*reason_key),
                _ => None,
            })
            .collect()
    }

    /// Sōzu sets up no tunnel. A CONNECT that carried `:scheme` and `:path`,
    /// which RFC 9113 §8.5 forbids, passed the presence gate as an ordinary
    /// request and reached an HTTP/1.1 backend as `CONNECT / HTTP/1.1`. Every
    /// CONNECT is refused once its block is decoded, in any case of the
    /// method, counted under its own reason, and what it carried is kept for
    /// the access log: its method, its authority, and its path when it has
    /// one.
    ///
    /// TO SEE THIS RED: delete the CONNECT clause of `handle_header`, the one
    /// that counts `RejectReason::ConnectMethod`. The first row is then
    /// accepted: `left: Ok(())`, `right: Err((ProtocolError, false))`.
    #[test]
    fn a_connect_request_is_refused_whatever_its_pseudo_headers() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        // (label, fields, path the access log keeps)
        let cases: [(&str, &Fields, Option<&[u8]>); 5] = [
            (
                "four pseudo-headers",
                &[
                    (b":method", b"CONNECT"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com:443"),
                ],
                Some(b"/"),
            ),
            (
                "RFC 9113 §8.5 form",
                &[
                    (b":method", b"CONNECT"),
                    (b":authority", b"example.com:443"),
                ],
                None,
            ),
            (
                "lowercase",
                &[
                    (b":method", b"connect"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com:443"),
                ],
                Some(b"/"),
            ),
            (
                "method last",
                &[
                    (b":authority", b"example.com:443"),
                    (b":scheme", b"https"),
                    (b":path", b"/chat"),
                    (b":method", b"CONNECT"),
                    (b"x-after", b"1"),
                ],
                Some(b"/chat"),
            ),
            (
                "path that is not in origin form",
                &[
                    (b":method", b"CONNECT"),
                    (b":scheme", b"https"),
                    (b":path", b"example.com:443"),
                    (b":authority", b"example.com:443"),
                ],
                Some(b"example.com:443"),
            ),
        ];
        for (label, headers, logged_path) in cases {
            for end_stream in [false, true] {
                let (events, result, kawa) =
                    decode_block(&mut pool, Kind::Request, headers, end_stream);
                assert_eq!(
                    result,
                    Err((H2Error::ProtocolError, false)),
                    "{label}, END_STREAM {end_stream}: a CONNECT is a stream error"
                );
                assert_eq!(
                    rejection_keys(&events),
                    ["h2.headers.rejected.connect_method"],
                    "{label}, END_STREAM {end_stream}"
                );
                let StatusLine::Request {
                    method,
                    authority,
                    path,
                    ..
                } = &kawa.detached.status_line
                else {
                    panic!(
                        "{label}: the refused request line is recorded, got {:?}",
                        kawa.detached.status_line
                    );
                };
                let buffer = kawa.storage.buffer();
                assert!(
                    method
                        .data_opt(buffer)
                        .is_some_and(|method| method.eq_ignore_ascii_case(b"CONNECT")),
                    "{label}: the access log names the refused method"
                );
                assert_eq!(
                    authority.data_opt(buffer),
                    Some(&b"example.com:443"[..]),
                    "{label}: the access log keeps the authority"
                );
                assert_eq!(
                    path.data_opt(buffer),
                    logged_path,
                    "{label}: the access log keeps the path"
                );
                assert!(
                    kawa.is_error() && kawa.blocks.is_empty(),
                    "{label}: nothing of a refused CONNECT is left to forward"
                );
            }
        }
    }

    /// Non-regression for the CONNECT clause: it judges the whole method, and
    /// the method alone. A method that only starts with, or is a prefix of,
    /// `CONNECT` is a token like any other, and `CONNECT` in a path or in a
    /// field value is not a method.
    #[test]
    fn a_method_that_is_not_connect_is_still_accepted() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for method in [&b"GET"[..], b"CONNECTX", b"CONNEC", b"XCONNECT"] {
            let (events, result, mut kawa) = decode_block(
                &mut pool,
                Kind::Request,
                &[
                    (b":method", method),
                    (b":scheme", b"https"),
                    (b":path", b"/CONNECT"),
                    (b":authority", b"example.com"),
                    (b"x-method", b"CONNECT"),
                ],
                true,
            );
            let method = String::from_utf8_lossy(method);
            assert_eq!(result, Ok(()), "method {method}");
            assert_eq!(rejection_keys(&events), [""; 0], "method {method}");
            let head = h1_head(&mut kawa);
            assert!(
                head.starts_with(&format!("{method} /CONNECT HTTP/1.1\r\n")),
                "method {method}: forwarded as sent, got {head:?}"
            );
        }
    }

    /// A block already refused for one of its fields keeps that reason
    /// alone: it is not counted as a CONNECT on top of it. That holds for a
    /// field read before `:method` and for one read after it, and for an
    /// extended CONNECT (RFC 8441), whose `:protocol` Sōzu does not know.
    ///
    /// TO SEE THIS RED: drop `!invalid_headers &&` from the CONNECT clause of
    /// `handle_header`. Every row then carries two reasons, its own and
    /// `h2.headers.rejected.connect_method`.
    #[test]
    fn a_connect_refused_for_another_field_keeps_one_reason() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let cases: [(&str, &Fields, &str); 4] = [
            (
                "second :method",
                &[(b":method", b"CONNECT"), (b":method", b"GET")],
                "h2.headers.rejected.duplicate_pseudo",
            ),
            (
                "pseudo-header after a regular field",
                &[
                    (b":method", b"CONNECT"),
                    (b"x-first", b"1"),
                    (b":authority", b"example.com:443"),
                ],
                "h2.headers.rejected.pseudo_after_regular",
            ),
            (
                "scheme refused before the method is read",
                &[(b":scheme", b"ftp"), (b":method", b"CONNECT")],
                "h2.headers.rejected.invalid_scheme",
            ),
            (
                "extended (RFC 8441)",
                &[
                    (b":method", b"CONNECT"),
                    (b":protocol", b"websocket"),
                    (b":scheme", b"https"),
                    (b":path", b"/chat"),
                    (b":authority", b"example.com"),
                ],
                "h2.headers.rejected.unknown_pseudo",
            ),
        ];
        for (label, headers, reason) in cases {
            let (events, result, _kawa) = decode_block(&mut pool, Kind::Request, headers, true);
            assert_eq!(result, Err((H2Error::ProtocolError, false)), "{label}");
            assert_eq!(rejection_keys(&events), [reason], "{label}");
        }
    }

    /// Without a `content-length`, the body of a request in HTTP/2 is only known once
    /// `HttpContext::on_request_headers` has run. The connection to the backend is
    /// private (`HttpContext::makes_connection_private`) all the same, since the
    /// question is asked when the request is written.
    ///
    /// TO SEE THIS RED: write the answer in `HttpContext::record_sent_request`, and have
    /// `HttpContext::makes_connection_private` give it.
    #[test]
    fn the_body_of_a_get_in_http2_makes_its_connection_private() {
        let get = request_with(b"accept", b"*/*");
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for field in get {
            encoder.encode_header_into(field, &mut encoded);
        }
        for (end_stream, is_private) in [(true, false), (false, true)] {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let mut kawa = make_generic_kawa(&mut pool, Kind::Request);
            let mut context = HttpContext::new(
                rusty_ulid::Ulid::generate(),
                rusty_ulid::Ulid::generate(),
                crate::Protocol::HTTPS,
                "127.0.0.1:443".parse().expect("an address"),
                None,
                "SOZUBALANCEID".to_owned(),
                "Sozu-Id".to_owned(),
                false,
                false,
            );
            let (_, read) = handle_header(
                &mut crate::protocol::mux::hpack::Decoder::new(),
                &mut Prioriser::default(),
                1,
                &mut kawa,
                &encoded,
                end_stream,
                &mut context,
                crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
                u32::MAX,
                false,
            );
            assert_eq!(read, Ok(()));
            assert_eq!(
                context.makes_connection_private(&kawa),
                is_private,
                "END_STREAM: {end_stream}"
            );
        }
    }

    // ── content-length repeated with one value ────────────────────────────

    /// RFC 9110 §8.6: a recipient may take a Content-Length repeated with one
    /// value as that value once. Each `content-length` field of a block was
    /// stored, so `content-length: 5` sent twice reached an HTTP/1.1 backend
    /// as two `content-length: 5` lines, which a backend may refuse or read
    /// as the list `5, 5`. The repeat is accepted and not stored: one line
    /// reaches the backend, as on the HTTP/1.1 path, where kawa elides it.
    ///
    /// TO SEE THIS RED: delete the `has_content_length` early return of
    /// `write_regular_header`. The second field is then stored like the
    /// first, and the function's own post-condition stops the test: `a
    /// stored content-length must be the only one`.
    #[test]
    fn a_repeated_content_length_is_stored_once() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        const CL: &[u8] = b"content-length";
        // (label, kind, END_STREAM, regular fields, value stored, length)
        type Case = (
            &'static str,
            Kind,
            bool,
            &'static [(&'static [u8], &'static [u8])],
            &'static str,
            usize,
        );
        let cases: [Case; 7] = [
            (
                "twice",
                Kind::Request,
                false,
                &[(CL, b"5"), (CL, b"5")],
                "5",
                5,
            ),
            (
                "three times",
                Kind::Request,
                false,
                &[(CL, b"5"), (CL, b"5"), (CL, b"5")],
                "5",
                5,
            ),
            (
                "around another field",
                Kind::Request,
                false,
                &[(CL, b"5"), (b"x-between", b"1"), (CL, b"5")],
                "5",
                5,
            ),
            (
                "another spelling of the length",
                Kind::Request,
                false,
                &[(CL, b"5"), (CL, b"05")],
                "5",
                5,
            ),
            (
                "zero with END_STREAM",
                Kind::Request,
                true,
                &[(CL, b"0"), (CL, b"0")],
                "0",
                0,
            ),
            (
                "response",
                Kind::Response,
                false,
                &[(CL, b"5"), (CL, b"5")],
                "5",
                5,
            ),
            ("once", Kind::Request, false, &[(CL, b"5")], "5", 5),
        ];
        for (label, kind, end_stream, fields, value, length) in cases {
            let mut headers: Vec<(&[u8], &[u8])> = match kind {
                Kind::Request => vec![
                    (b":method", b"POST"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com"),
                ],
                Kind::Response => vec![(b":status", b"200")],
            };
            headers.extend_from_slice(fields);
            let (events, result, mut kawa) = decode_block(&mut pool, kind, &headers, end_stream);
            assert_eq!(result, Ok(()), "{label}");
            assert_eq!(rejection_keys(&events), [""; 0], "{label}");
            assert_eq!(kawa.body_size, BodySize::Length(length), "{label}");
            let stored: Vec<_> = stored_fields(&kawa)
                .into_iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(CL))
                .collect();
            assert_eq!(stored.len(), 1, "{label}: stored {stored:?}");
            assert_eq!(stored[0].1, value.as_bytes(), "{label}");
            let head = h1_head(&mut kawa).to_ascii_lowercase();
            assert_eq!(
                head.matches("content-length:").count(),
                1,
                "{label}: an HTTP/1.1 peer receives one Content-Length, got {head:?}"
            );
            assert!(
                head.contains(&format!("\r\ncontent-length: {value}\r\n")),
                "{label}: got {head:?}"
            );
        }
    }

    /// Non-regression: a Content-Length repeated with another value is still
    /// refused, in either order and after an accepted repeat.
    #[test]
    fn a_content_length_repeated_with_another_value_is_still_refused() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        const CL: &[u8] = b"content-length";
        let cases: [&[(&[u8], &[u8])]; 3] = [
            &[(CL, b"5"), (CL, b"6")],
            &[(CL, b"6"), (CL, b"5")],
            &[(CL, b"5"), (CL, b"5"), (CL, b"6")],
        ];
        for fields in cases {
            let mut headers: Vec<(&[u8], &[u8])> = vec![
                (b":method", b"POST"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
            ];
            headers.extend_from_slice(fields);
            let (events, result, _kawa) = decode_block(&mut pool, Kind::Request, &headers, false);
            assert_eq!(
                result,
                Err((H2Error::ProtocolError, false)),
                "fields {fields:?}"
            );
            assert_eq!(rejection_keys(&events).len(), 1, "fields {fields:?}");
        }
    }

    /// Non-regression: a repeat is judged like a first field. One that is not
    /// `1*DIGIT` is refused, even when it would read as the length already
    /// stored once trimmed or stripped of a sign.
    #[test]
    fn a_repeated_content_length_that_is_not_digits_is_still_refused() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for repeat in [&b" 5"[..], b"5 ", b"5\t", b"+5", b""] {
            let (events, result, _kawa) = decode_block(
                &mut pool,
                Kind::Request,
                &[
                    (b":method", b"POST"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com"),
                    (b"content-length", b"5"),
                    (b"content-length", repeat),
                ],
                false,
            );
            assert_eq!(
                result,
                Err((H2Error::ProtocolError, false)),
                "repeat {repeat:?}"
            );
            assert_eq!(
                rejection_keys(&events),
                ["h2.headers.rejected.duplicate_cl"],
                "repeat {repeat:?}"
            );
        }
    }

    // ── handle_trailer: forbidden-field elision (sozu-proxy/sozu#1714) ────

    /// A kawa of `kind` past its initial HEADERS, so `handle_header` would
    /// route the next field block to `handle_trailer`.
    fn kawa_past_headers(pool: &mut crate::pool::Pool, kind: Kind) -> GenericHttpStream {
        use kawa::Buffer;
        let checkout = pool.checkout().expect("checkout");
        let mut kawa: GenericHttpStream = kawa::Kawa::new(kind, Buffer::new(checkout));
        kawa.push_block(Block::StatusLine);
        kawa
    }

    /// What `run_trailer` observed: the result of `handle_trailer`, the
    /// metric events it recorded and the trailer names it kept.
    type TrailerRun = (Result<(), (H2Error, bool)>, Vec<MetricEvent>, Vec<Vec<u8>>);

    /// Run `handle_trailer` over `fields`, HPACK-encoded.
    fn run_trailer(kawa: &mut GenericHttpStream, fields: &[(&[u8], &[u8])]) -> TrailerRun {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for (name, value) in fields {
            encoder.encode_header_into((*name, *value), &mut encoded);
        }
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut events = Vec::new();
        let result = handle_trailer(
            kawa,
            &encoded,
            true,
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut events,
        );
        let buf = kawa.storage.buffer();
        let kept = kawa
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Header(Pair { key, .. }) => Some(key.data(buf).to_vec()),
                _ => None,
            })
            .collect();
        (result, events, kept)
    }

    /// Every request trailer field named in `TRAILER_FORBIDDEN_FIELDS` is
    /// elided and counted, and the other fields are kept, whatever backend
    /// the request goes to: the kawa filtered here is what both the H1
    /// serializer and `H2BlockConverter` read.
    ///
    /// TO SEE THIS RED: drop the `TRAILER_FORBIDDEN_FIELDS` check from the
    /// decode closure of `handle_trailer`.
    #[test]
    fn test_handle_trailer_elides_forbidden_request_fields() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        // Every forbidden name that `classify_invalid_h2_header` does not
        // already refuse as connection-specific (RFC 9113 §8.2.2).
        let connection_specific: [&[u8]; 6] = [
            b"connection",
            b"keep-alive",
            b"proxy-connection",
            b"transfer-encoding",
            b"upgrade",
            b"te",
        ];
        let forbidden: Vec<&[u8]> = TRAILER_FORBIDDEN_FIELDS
            .iter()
            .copied()
            .filter(|name| !connection_specific.contains(name))
            .collect();
        assert_eq!(
            forbidden.len(),
            TRAILER_FORBIDDEN_FIELDS.len() - connection_specific.len()
        );
        let mut fields: Vec<(&[u8], &[u8])> = vec![(b"x-checksum", b"abc123")];
        fields.extend(forbidden.iter().map(|name| (*name, &b"forged"[..])));
        fields.push((b"grpc-status", b"0"));

        let (result, events, kept) = run_trailer(&mut kawa, &fields);

        assert!(
            result.is_ok(),
            "forbidden fields are elided, not refused: {result:?}"
        );
        assert_eq!(
            kept,
            vec![b"x-checksum".to_vec(), b"grpc-status".to_vec()],
            "only the fields outside TRAILER_FORBIDDEN_FIELDS reach the backend"
        );
        let elided = events
            .iter()
            .filter(|event| matches!(event, MetricEvent::TrailerForbiddenFieldElided))
            .count();
        assert_eq!(elided, forbidden.len(), "one increment per elided field");
        assert_eq!(events.len(), forbidden.len(), "no other metric event");
        assert!(matches!(kawa.parsing_phase, ParsingPhase::Terminated));
    }

    /// The connection-specific names `TRAILER_FORBIDDEN_FIELDS` shares with
    /// RFC 9113 §8.2.2 keep their stream error instead of being elided.
    #[test]
    fn test_handle_trailer_still_refuses_connection_specific_fields() {
        // `te` carries `x` here, not `trailers`, the one value RFC 9113
        // §8.2.2 allows.
        for name in [
            &b"connection"[..],
            b"keep-alive",
            b"proxy-connection",
            b"transfer-encoding",
            b"upgrade",
            b"te",
        ] {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
            let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
            let (result, events, _) = run_trailer(&mut kawa, &[(name, b"x")]);
            assert!(
                matches!(result, Err((H2Error::ProtocolError, false))),
                "{} must stay a malformed trailer: {result:?}",
                String::from_utf8_lossy(name)
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, MetricEvent::TrailerForbiddenFieldElided)),
                "a refused field is not counted as elided"
            );
        }
    }

    /// `te: trailers` is the one `te` value RFC 9113 §8.2.2 allows, so it
    /// passes `classify_invalid_h2_header`; as a request trailer it is then
    /// elided and counted like any other name of `TRAILER_FORBIDDEN_FIELDS`.
    ///
    /// TO SEE THIS RED: drop the `TRAILER_FORBIDDEN_FIELDS` check from the
    /// decode closure of `handle_trailer`.
    #[test]
    fn test_handle_trailer_elides_te_trailers() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        let (result, events, kept) =
            run_trailer(&mut kawa, &[(b"te", b"trailers"), (b"grpc-status", b"0")]);
        assert!(
            result.is_ok(),
            "`te: trailers` is elided, not refused: {result:?}"
        );
        assert_eq!(kept, vec![b"grpc-status".to_vec()]);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            events[0],
            MetricEvent::TrailerForbiddenFieldElided
        ));
    }

    /// An elided field still counts against `max_header_fields`, as on H1:
    /// three fields, two of them forbidden, against a bound of two, are
    /// refused with ENHANCE_YOUR_CALM.
    ///
    /// TO SEE THIS RED: in `handle_trailer`, move the forbidden-field check
    /// above the `field_count` increment.
    #[test]
    fn test_handle_trailer_elided_fields_count_against_the_bound() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for field in [
            (&b"authorization"[..], &b"Bearer forged"[..]),
            (b"cookie", b"session=forged"),
            (b"grpc-status", b"0"),
        ] {
            encoder.encode_header_into(field, &mut encoded);
        }
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut events = Vec::new();
        let result = handle_trailer(
            &mut kawa,
            &encoded,
            true,
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            2,
            false,
            &mut events,
        );
        assert!(
            matches!(result, Err((H2Error::EnhanceYourCalm, false))),
            "the third field goes over the bound of two: {result:?}"
        );
    }

    /// The name of a forbidden trailer field may come from the HPACK dynamic
    /// table rather than a literal: `authorization` is inserted by an earlier
    /// field block on the same connection, and the trailer block names it by
    /// index 62 (the first dynamic entry, RFC 7541 §2.3.3). It is still
    /// elided and counted.
    ///
    /// TO SEE THIS RED: drop the `TRAILER_FORBIDDEN_FIELDS` check from the
    /// decode closure of `handle_trailer`.
    #[test]
    fn test_handle_trailer_elides_a_forbidden_name_from_the_dynamic_table() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        // Literal with incremental indexing, new name: adds
        // `authorization: prime` to the dynamic table at index 62.
        let mut prime = vec![0x40, 13];
        prime.extend_from_slice(b"authorization");
        prime.push(5);
        prime.extend_from_slice(b"prime");
        decoder
            .decode_with_cb(&prime, |_, _| {})
            .expect("the priming block decodes");
        // Literal with incremental indexing, name indexed at 62, then a
        // literal without indexing for `grpc-status: 0`.
        let mut trailers = vec![0x40 | 62, 6];
        trailers.extend_from_slice(b"forged");
        trailers.extend_from_slice(&[0x00, 11]);
        trailers.extend_from_slice(b"grpc-status");
        trailers.extend_from_slice(&[1, b'0']);
        let mut events = Vec::new();
        let result = handle_trailer(
            &mut kawa,
            &trailers,
            true,
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut events,
        );
        assert!(result.is_ok(), "{result:?}");
        let buf = kawa.storage.buffer();
        let kept: Vec<Vec<u8>> = kawa
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Header(Pair { key, .. }) => Some(key.data(buf).to_vec()),
                _ => None,
            })
            .collect();
        assert_eq!(kept, vec![b"grpc-status".to_vec()]);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            events[0],
            MetricEvent::TrailerForbiddenFieldElided
        ));
    }

    /// A request trailer whose value makes a request line of it is elided,
    /// whatever its name, and counted as a forbidden one: an H1 backend that
    /// does not read the trailer section takes that line for the next request
    /// of the connection. The other fields are kept, and so are all those of a
    /// response.
    ///
    /// TO SEE THIS RED: drop the `reads_as_request_line` check from the decode
    /// closure of `handle_trailer`.
    #[test]
    fn a_request_trailer_that_makes_a_request_line_is_elided() {
        let fields: [(&[u8], &[u8]); 4] = [
            (b"get", b"/hidden HTTP/1.1"),
            (b"x-user", b"admin"),
            (b"x-note", b"/hidden\thttp/1.0"),
            (b"x-version", b"HTTP/1.1"),
        ];
        for (kind, expected) in [
            (Kind::Request, &[1, 3][..]),
            (Kind::Response, &[0, 1, 2, 3]),
        ] {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
            let mut kawa = kawa_past_headers(&mut pool, kind);
            let (result, events, kept) = run_trailer(&mut kawa, &fields);
            assert!(result.is_ok(), "{kind:?}: {result:?}");
            let names: Vec<_> = expected.iter().map(|at| fields[*at].0.to_vec()).collect();
            assert_eq!(kept, names, "{kind:?}");
            assert_eq!(events.len(), fields.len() - expected.len(), "{events:?}");
            assert!(
                events
                    .iter()
                    .all(|event| matches!(event, MetricEvent::TrailerForbiddenFieldElided)),
                "{events:?}"
            );
        }
    }

    /// A response trailer is left alone, as `HttpContext::filter_request_trailers`
    /// leaves H1 response trailers alone.
    #[test]
    fn test_handle_trailer_keeps_forbidden_names_in_responses() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Response);
        let (result, events, kept) = run_trailer(
            &mut kawa,
            &[
                (b"content-type", b"application/grpc"),
                (b"grpc-status", b"0"),
            ],
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            kept,
            vec![b"content-type".to_vec(), b"grpc-status".to_vec()]
        );
        assert!(events.is_empty(), "{events:?}");
    }
    // ── handle_trailer: spoof-vector elision per RFC 9110 §6.5 ───────────

    /// Helper: HPACK-encode a set of trailer pairs and run them through
    /// `handle_trailer`. Returns the kawa stream so the caller can
    /// inspect which trailer headers landed in `kawa.blocks`.
    fn decode_trailer(
        pool: &mut crate::pool::Pool,
        trailers: &[(&[u8], &[u8])],
    ) -> GenericHttpStream {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in trailers {
            encoder.encode_header_into((name, value), &mut encoded);
        }

        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut kawa = make_generic_kawa(pool, Kind::Request);

        let result = handle_trailer(
            &mut kawa,
            &encoded,
            true, // end_stream
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false, // elide_x_real_ip — listener flag, not the trailer-side gate
            &mut Vec::new(),
        );
        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());
        kawa
    }

    /// Returns the lowercased trailer keys that survived the elision filter.
    fn surviving_trailer_keys(kawa: &GenericHttpStream) -> Vec<Vec<u8>> {
        let buf = kawa.storage.buffer();
        kawa.blocks
            .iter()
            .filter_map(|b| match b {
                Block::Header(Pair { key, .. }) => Some(key.data(buf).to_vec()),
                _ => None,
            })
            .collect()
    }

    /// RFC 9110 §6.5 forbids trailers from carrying message-routing
    /// fields. The initial-HEADERS path rewrites four client-attribution
    /// headers (`X-Real-IP`, `X-Forwarded-For`, `Forwarded`,
    /// `X-Request-Id`). An H2 client must not be able to smuggle a
    /// spoofed copy as a trailer, since H2 backends that merge trailers
    /// into their header view would observe the attacker-controlled
    /// value. Drop them unconditionally.
    #[test]
    fn handle_trailer_elides_spoof_vector_headers() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_trailer(
            &mut pool,
            &[
                (b"x-real-ip", b"1.2.3.4"),
                (b"x-forwarded-for", b"5.6.7.8"),
                (b"forwarded", b"for=9.10.11.12"),
                (b"x-request-id", b"attacker-correlation-id"),
                (b"x-trailer-keep", b"please-keep-me"),
            ],
        );
        let surviving = surviving_trailer_keys(&kawa);
        assert_eq!(
            surviving,
            vec![b"x-trailer-keep".to_vec()],
            "only non-spoof trailers must survive the RFC 9110 §6.5 elision"
        );
    }

    /// Each spoof-vector header must be dropped on its own, so a
    /// single-trailer attempt cannot bypass the filter just because the
    /// others are absent. The names come from the list shared with the H1
    /// trailer path (`TRAILER_SPOOF_VECTOR_HEADERS`,
    /// `crates/proto/src/protocol/kawa_h1/editor.rs`, sozu-proxy/sozu#1689).
    /// `x-forwarded-proto`, `-port` and `-host` are the rest of the
    /// `X-Forwarded-*` family the initial-HEADERS pass manages:
    /// `forwarded_headers = "rfc7239"` removes them there, and `both` /
    /// `x_forwarded` synthesise them, so a trailer copy is the same spoof
    /// vector in every mode (sozu#322).
    ///
    /// TO SEE THIS RED: drop `x-forwarded-proto` from
    /// `TRAILER_SPOOF_VECTOR_HEADERS`, or restore a name-by-name `matches!`
    /// in `handle_trailer` that omits it.
    #[test]
    fn handle_trailer_drops_each_spoof_header_individually() {
        for name in TRAILER_SPOOF_VECTOR_HEADERS {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let kawa = decode_trailer(&mut pool, &[(name, b"v")]);
            let surviving = surviving_trailer_keys(&kawa);
            assert!(
                surviving.is_empty(),
                "trailer with only {} should leave no surviving block",
                std::str::from_utf8(name).unwrap()
            );
        }
    }

    /// Sanity: an unrelated trailer (e.g. `grpc-status`) is still kept.
    /// Without this we'd be silently breaking gRPC semantics.
    #[test]
    fn handle_trailer_keeps_grpc_status() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_trailer(&mut pool, &[(b"grpc-status", b"0")]);
        let surviving = surviving_trailer_keys(&kawa);
        assert_eq!(surviving, vec![b"grpc-status".to_vec()]);
    }

    /// Run `handle_trailer` over `fields` on a chunked `kind` kawa that holds
    /// one `hello` chunk, framed as `handle_data` frames a DATA frame for H1,
    /// and return what kawa's H1 serializer writes for it.
    fn h1_body_after_trailer(kind: Kind, fields: &[(&[u8], &[u8])]) -> String {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = make_generic_kawa(&mut pool, kind);
        kawa.body_size = BodySize::Chunked;
        kawa.push_block(Block::ChunkHeader(kawa::ChunkHeader {
            length: Store::Static(b"5"),
        }));
        kawa.push_block(Block::Chunk(kawa::Chunk {
            data: Store::Static(b"hello"),
        }));
        kawa.push_block(Block::Flags(Flags {
            end_body: false,
            end_chunk: true,
            end_header: false,
            end_stream: false,
        }));
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in fields {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let result = handle_trailer(
            &mut kawa,
            &encoded,
            true,
            &mut crate::protocol::mux::hpack::Decoder::new(),
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut Vec::new(),
        );
        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());

        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let serialized: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        String::from_utf8(serialized).expect("the serialized body must be UTF-8")
    }

    /// A trailer block with no field left, every one elided, still ends the
    /// chunked body with `0\r\n\r\n`. Without the last chunk the H1 peer
    /// read `5\r\nhello\r\n\r\n`, a body that never ends, and waited for
    /// the next chunk.
    ///
    /// TO SEE THIS RED: remove the `end_body` `Flags` block `handle_trailer`
    /// queues before the trailer fields.
    #[test]
    fn handle_trailer_with_every_field_elided_ends_the_chunked_body_on_h1() {
        for kind in [Kind::Request, Kind::Response] {
            assert_eq!(
                h1_body_after_trailer(kind, &[(b"x-real-ip", b"1.2.3.4")]),
                "5\r\nhello\r\n0\r\n\r\n",
                "{kind:?}: an emptied trailer block must still end the body"
            );
        }
    }

    /// A trailer block on a Content-Length-framed message is filtered and
    /// kept like any other: the spoof-vector and forbidden-field elisions
    /// run and are counted, and the remaining fields stay queued for an H2
    /// peer. Only the H1 write path drops the block
    /// (`drop_length_framed_trailers`, `h1.rs`).
    ///
    /// TO SEE THIS RED: return from the decode closure of `handle_trailer`
    /// before the elision checks when `body_size` is `BodySize::Length`.
    #[test]
    fn handle_trailer_filters_and_keeps_a_length_framed_block() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        kawa.body_size = BodySize::Length(5);

        let (result, events, kept) = run_trailer(
            &mut kawa,
            &[
                (b"content-length", b"6666"),
                (b"x-forwarded-for", b"5.6.7.8"),
                (b"grpc-status", b"0"),
            ],
        );

        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());
        assert_eq!(kept, vec![b"grpc-status".to_vec()]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, MetricEvent::TrailerForbiddenFieldElided)),
            "the forbidden-field elision must be counted: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, MetricEvent::TrailerSpoofVectorElided)),
            "the spoof-vector elision must be counted: {events:?}"
        );
    }

    /// The trailers of a stream may take [`MAX_TRAILER_BYTES`], or what the
    /// listener accepts for a head when it is less: head and trailers are
    /// counted apart, and a peer must not double its budget.
    ///
    /// TO SEE THIS RED: give `decode_trailers` the `max_header_list_size` of
    /// the listener as it is.
    #[test]
    fn trailers_have_a_tighter_budget_than_a_head() {
        // Each `x: v...` weighs its name, its value and 32 octets.
        const FIELD: usize = 1 + 991 + 32;
        let value = [b'v'; 991];
        let decode = |fields: usize, max_header_list_size: u32| {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 1 << 16);
            let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
            let mut encoder = crate::protocol::mux::hpack::Encoder::new();
            let mut encoded = Vec::new();
            for _ in 0..fields {
                encoder.encode_header_into((&b"x"[..], &value[..]), &mut encoded);
            }
            handle_trailer(
                &mut kawa,
                &encoded,
                true,
                &mut Decoder::new(),
                max_header_list_size,
                u32::MAX,
                false,
                &mut Vec::new(),
            )
        };
        const REFUSED: Result<(), (H2Error, bool)> = Err((H2Error::EnhanceYourCalm, false));
        assert_eq!(FIELD * 8, MAX_TRAILER_BYTES);
        assert_eq!(decode(8, 1 << 16), Ok(()));
        assert_eq!(decode(9, 1 << 16), REFUSED);
        assert_eq!(decode(2, FIELD as u32 * 2), Ok(()));
        assert_eq!(decode(3, FIELD as u32 * 2), REFUSED);
    }

    /// The `priority` field of a request reaches the scheduler, for the stream
    /// of the block.
    #[test]
    fn the_priority_of_a_request_reaches_the_prioriser() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = make_generic_kawa(&mut pool, Kind::Request);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for (name, value) in request_with(b"priority", b"u=1, i") {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let mut prioriser = Prioriser::default();
        let (_events, result) = handle_header(
            &mut Decoder::new(),
            &mut prioriser,
            5,
            &mut kawa,
            &encoded,
            true,
            &mut kawa::h1::NoCallbacks,
            1 << 16,
            u32::MAX,
            false,
        );
        assert_eq!(result, Ok(()));
        assert_eq!(prioriser.get(&5), (1, true));
        assert_eq!(prioriser.get(&7), (3, false));
    }
}
