//! Default-answer helpers shared by the H1 and H2 mux paths.
//!
//! These helpers materialise sozu's configured error templates into the
//! per-stream kawa buffers, then flip the appropriate readiness bits so the
//! response is flushed on the next writable pass.

use std::{cell::RefCell, rc::Rc, time::Duration};

use kawa::{field::compare_no_case, h1::connection::merge_connection_options_into_close};
use sozu_command::logging::ansi_palette;

use super::{GenericHttpStream, H2Error, Readiness, Stream, StreamState, h2::MetricEvent};
use crate::metrics::names;
use crate::protocol::http::{
    DefaultAnswer,
    answers::{DefaultAnswerStream, HttpAnswers},
    diagnostics::ParseDetail,
    editor::HttpContext,
    parser::Method,
};
use crate::{L7ListenerHandler, ListenerHandler};

/// Module-level prefix used on every log line emitted from the mux
/// answers helpers. The standalone helpers run before any per-stream
/// scope is in hand (or after it has been torn down), so a single
/// `MUX-ANSWERS` label is used, coloured bold bright-white (uniform
/// across every protocol) when the logger supports ANSI.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-ANSWERS{reset}\t >>>", open = open, reset = reset)
    }};
}

/// Terminate a default answer with optional `Connection: close` and `Cache-Control` headers.
///
/// Note: the `Connection: close` header is only valid for HTTP/1.1. For H2 streams,
/// the H2 block converter (`is_connection_specific_header`) automatically strips it
/// before serialization, so callers need not guard on the protocol version.
pub fn terminate_default_answer<T: kawa::AsBuffer>(kawa: &mut kawa::Kawa<T>, close: bool) {
    if close {
        kawa.push_block(kawa::Block::Header(kawa::Pair {
            key: kawa::Store::Static(b"Cache-Control"),
            val: kawa::Store::Static(b"no-cache"),
        }));
        kawa.push_block(kawa::Block::Header(kawa::Pair {
            key: kawa::Store::Static(b"Connection"),
            val: kawa::Store::Static(b"close"),
        }));
    }
    kawa.push_block(kawa::Block::Flags(kawa::Flags {
        end_body: false,
        end_chunk: false,
        end_header: true,
        end_stream: true,
    }));
    kawa.parsing_phase = kawa::ParsingPhase::Terminated;
}

/// Copy blocks from a rendered `DefaultAnswerStream` into `stream.back`.
///
/// The template-rendered stream uses `SharedBuffer` storage, so any `Store::Slice`
/// references must be captured (converted to owned `Store::Alloc`) before copying.
fn copy_default_answer_to_stream(rendered: DefaultAnswerStream, kawa: &mut GenericHttpStream) {
    let buf = rendered.storage.buffer();

    // Copy the status line, capturing any buffer-dependent Stores
    kawa.detached.status_line = match rendered.detached.status_line {
        kawa::StatusLine::Response {
            version,
            code,
            status,
            reason,
        } => kawa::StatusLine::Response {
            version,
            code,
            status: status.capture(buf),
            reason: reason.capture(buf),
        },
        other => other,
    };
    kawa.push_block(kawa::Block::StatusLine);

    // Copy all remaining blocks, capturing buffer-dependent Stores
    for block in rendered.blocks {
        let captured = match block {
            kawa::Block::StatusLine => continue, // already handled above
            kawa::Block::Header(kawa::Pair { key, val }) => kawa::Block::Header(kawa::Pair {
                key: key.capture(buf),
                val: val.capture(buf),
            }),
            kawa::Block::Chunk(kawa::Chunk { data }) => kawa::Block::Chunk(kawa::Chunk {
                data: data.capture(buf),
            }),
            kawa::Block::Flags(flags) => kawa::Block::Flags(flags),
            kawa::Block::Cookies => kawa::Block::Cookies,
            kawa::Block::ChunkHeader(kawa::ChunkHeader { length }) => {
                kawa::Block::ChunkHeader(kawa::ChunkHeader {
                    length: length.capture(buf),
                })
            }
        };
        kawa.push_block(captured);
    }

    kawa.parsing_phase = rendered.parsing_phase;
    kawa.body_size = rendered.body_size;
}

fn ensure_default_answer_end_stream(kawa: &mut GenericHttpStream) {
    let has_end_stream = kawa.blocks.iter().any(|block| {
        matches!(
            block,
            kawa::Block::Flags(kawa::Flags {
                end_stream: true,
                ..
            })
        )
    });

    if !has_end_stream {
        kawa.push_block(kawa::Block::Flags(kawa::Flags {
            end_body: false,
            end_chunk: false,
            end_header: false,
            end_stream: true,
        }));
    }
    kawa.parsing_phase = kawa::ParsingPhase::Terminated;
}

/// Whether the request being answered is a HEAD.
///
/// A request refused before `HttpContext::on_request_headers`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`) recorded its method, or cut
/// short of its headers, still has the request line kawa parsed.
fn is_head_request(context: &HttpContext, front: &GenericHttpStream) -> bool {
    match (&context.method, &front.detached.status_line) {
        (Some(method), _) => *method == Method::Head,
        (None, kawa::StatusLine::Request { method, .. }) => {
            method.data_opt(front.storage.buffer()) == Some(b"HEAD".as_slice())
        }
        (None, _) => false,
    }
}

/// Keep the head alone of an answer to a HEAD request.
///
/// Such an answer ends with its header section (RFC 9110 §9.3.2, RFC 9112
/// §6.3 rule 1): an HTTP/1.1 client reads what follows on a connection kept
/// open as the start of its next response. The `Content-Length` stays, as the
/// one a GET would get (RFC 9110 §8.6).
fn drop_default_answer_content(kawa: &mut GenericHttpStream) {
    let head_end = kawa.blocks.iter().position(|block| {
        matches!(
            block,
            kawa::Block::Flags(kawa::Flags {
                end_header: true,
                ..
            })
        )
    });
    debug_assert!(head_end.is_some(), "a rendered answer has a whole head");
    if let Some(head_end) = head_end {
        kawa.blocks.truncate(head_end);
        kawa.push_block(kawa::Block::Flags(kawa::Flags {
            end_body: true,
            end_chunk: false,
            end_header: true,
            end_stream: true,
        }));
    }
}

/// Whether a rendered answer carries a `Content-Length`.
///
/// `Template::fill` gives every answer a `BodySize::Length`, the size of the
/// body it rendered. That is not what the client is told: a page written
/// without the field is sent without it.
fn states_its_length(rendered: &DefaultAnswerStream) -> bool {
    let buf = rendered.storage.buffer();
    rendered.blocks.iter().any(|block| match block {
        kawa::Block::Header(pair) => {
            !pair.is_elided() && compare_no_case(pair.key.data(buf), b"content-length")
        }
        _ => false,
    })
}

/// Build a `DefaultAnswer` variant for the given status code.
///
/// `front` and `back` are the request and the response that the answer ends or
/// replaces: a 400 and a 413 say where the parser stopped on the first, a 502
/// and a 507 where it stopped on the second ([`ParseDetail`]). `elapsed` is the
/// timeout behind a 408 or a 504. The redirect and 401 unauthorized
/// variants take the caller-supplied context (the `Location` URL and the
/// `WWW-Authenticate` realm respectively) so the routing layer can drive both
/// `https_redirect` and the explicit redirect (301, 302, 303, 307, 308) and
/// `RedirectPolicy::UNAUTHORIZED` policies through the same chokepoint.
fn default_answer_for_code(
    code: u16,
    redirect_location: Option<&str>,
    www_authenticate: Option<&str>,
    retry_after: Option<u32>,
    elapsed: Option<Duration>,
    front: &GenericHttpStream,
    back: &GenericHttpStream,
) -> DefaultAnswer {
    // `10s`, `500ms`
    let duration = || elapsed.map_or_else(String::new, |elapsed| format!("{elapsed:?}"));
    match code {
        301 => DefaultAnswer::Answer301 {
            location: redirect_location.unwrap_or_default().to_owned(),
        },
        302 => DefaultAnswer::Answer302 {
            location: redirect_location.unwrap_or_default().to_owned(),
        },
        303 => DefaultAnswer::Answer303 {
            location: redirect_location.unwrap_or_default().to_owned(),
        },
        307 => DefaultAnswer::Answer307 {
            location: redirect_location.unwrap_or_default().to_owned(),
        },
        308 => DefaultAnswer::Answer308 {
            location: redirect_location.unwrap_or_default().to_owned(),
        },
        400 => {
            let parse = ParseDetail::of(
                front,
                "The method, the host or the path of the request is missing or not valid.",
            );
            DefaultAnswer::Answer400 {
                message: parse.message,
                phase: parse.phase,
                successfully_parsed: parse.successfully_parsed,
                partially_parsed: parse.partially_parsed,
                invalid: parse.invalid,
            }
        }
        401 => DefaultAnswer::Answer401 {
            // The realm flows in from `cluster.www_authenticate` via
            // `HttpContext.www_authenticate`. The template engine elides
            // the `WWW-Authenticate` header when the value is empty
            // (`or_elide_header = true`) so a None / empty realm yields
            // a plain 401 without a synthetic header.
            www_authenticate: www_authenticate.map(str::to_owned),
        },
        403 => DefaultAnswer::Answer403 {},
        404 => DefaultAnswer::Answer404 {},
        408 => DefaultAnswer::Answer408 {
            duration: duration(),
        },
        413 => DefaultAnswer::Answer413 {
            message: "The request line and the headers must be shorter.".to_owned(),
            phase: ParseDetail::of(front, "").phase,
            capacity: front.storage.capacity(),
        },
        421 => DefaultAnswer::Answer421 {},
        429 => DefaultAnswer::Answer429 { retry_after },
        500 => DefaultAnswer::Answer500 {},
        502 => {
            let no_error = if front.is_error() {
                // `ConnectionH2::fail_request` (`crates/proto/src/protocol/mux/h2.rs`).
                "The whole request could not be sent to the backend."
            } else {
                "The backend did not send a whole response."
            };
            let parse = ParseDetail::of(back, no_error);
            DefaultAnswer::Answer502 {
                message: parse.message,
                phase: parse.phase,
                successfully_parsed: parse.successfully_parsed,
                partially_parsed: parse.partially_parsed,
                invalid: parse.invalid,
            }
        }
        503 => DefaultAnswer::Answer503 {
            message: "No backend took the request.".to_owned(),
        },
        504 => DefaultAnswer::Answer504 {
            duration: duration(),
        },
        507 => DefaultAnswer::Answer507 {
            message: "The status line and the headers must be shorter.".to_owned(),
            phase: ParseDetail::of(back, "").phase,
            capacity: back.storage.capacity(),
        },
        _ => DefaultAnswer::Answer503 {
            message: format!("Unexpected error code: {code}"),
        },
    }
}

/// Replace the content of the kawa message with a default Sozu answer for a given status code.
///
/// Uses the listener's `HttpAnswers` templates to produce responses matching the configured
/// custom answers, so an operator's `answer_NNN` overrides keep rendering exactly as they did
/// before the mux took over the H1 datapath.
pub(crate) fn set_default_answer(
    stream: &mut Stream,
    readiness: &mut Readiness,
    code: u16,
    answers: &HttpAnswers,
) {
    set_default_answer_with(stream, readiness, code, answers, None, None);
}

/// Variant of [`set_default_answer`] for a 408 or a 504: `elapsed` is the
/// timeout that ran out, which their pages name.
pub(crate) fn set_default_answer_after(
    stream: &mut Stream,
    readiness: &mut Readiness,
    code: u16,
    answers: &HttpAnswers,
    elapsed: Duration,
) {
    set_default_answer_with(stream, readiness, code, answers, None, Some(elapsed));
}

/// Variant of `set_default_answer` that also threads a `Retry-After` value
/// (in seconds) into the rendered answer for 429 responses. `None` (or
/// `Some(0)`) instructs the template engine to omit the `Retry-After`
/// header — `Retry-After: 0` invites an immediate retry that defeats the
/// per-(cluster, source-IP) limit. Other status codes ignore the value.
pub(crate) fn set_default_answer_with_retry_after(
    stream: &mut Stream,
    readiness: &mut Readiness,
    code: u16,
    answers: &HttpAnswers,
    retry_after: Option<u32>,
) {
    set_default_answer_with(stream, readiness, code, answers, retry_after, None);
}

/// The one body of [`set_default_answer`] and of its variants.
fn set_default_answer_with(
    stream: &mut Stream,
    readiness: &mut Readiness,
    code: u16,
    answers: &HttpAnswers,
    retry_after: Option<u32>,
    elapsed: Option<Duration>,
) {
    let metric_incarnation = stream.context.cluster_metrics_incarnation();
    // A request behind another one of its connection can be answered before a
    // read gives it a start: refused as the parser reaches it, or never sent.
    // `Mux::close` (`crates/proto/src/protocol/mux/mod.rs`) logs no stream without
    // one, and the client may not take this answer.
    if stream.metrics.start.is_none() {
        stream.metrics.mark_request_start();
    }
    let context = &mut stream.context;
    let kawa = &mut stream.back;
    let key = match code {
        301 => "http.301.redirection",
        302 => "http.302.redirection",
        303 => names::http::REDIRECTION_303,
        307 => names::http::REDIRECTION_307,
        308 => "http.308.redirection",
        400 => names::http::ERR_400,
        401 => "http.401.errors",
        403 => names::http::ERR_403,
        404 => names::http::ERR_404,
        408 => "http.408.errors",
        413 => "http.413.errors",
        421 => "http.421.errors",
        429 => "connections.rejected_per_cluster_ip",
        500 => names::http::ERR_500,
        502 => "http.502.errors",
        503 => "http.503.errors",
        504 => "http.504.errors",
        507 => "http.507.errors",
        _ => "http.other.errors",
    };
    incr!(
        key,
        context.cluster_id.as_deref(),
        context.backend_id.as_deref(),
        metric_incarnation
    );

    // Routing layer stashes both the resolved `Location` URL (for 301) and
    // the `WWW-Authenticate` realm (for 401). Fall back to the legacy
    // `https://<authority><path>` shape when no explicit redirect target was
    // computed — this preserves behaviour for the historical
    // `cluster.https_redirect = true` path that did not carry per-frontend
    // policy.
    let is_redirect = matches!(code, 301 | 302 | 303 | 307 | 308);
    let fallback_location;
    let redirect_location = match context.redirect_location.as_deref() {
        Some(l) => Some(l),
        None if is_redirect => {
            fallback_location = format!(
                "https://{}{}",
                context.authority.as_deref().unwrap_or_default(),
                context.path.as_deref().unwrap_or_default()
            );
            Some(fallback_location.as_str())
        }
        None => None,
    };
    let answer = default_answer_for_code(
        code,
        redirect_location,
        context.www_authenticate.as_deref(),
        retry_after,
        elapsed,
        &stream.front,
        kawa,
    );
    // The answer has read what it says of the response that it replaces.
    kawa.clear();
    kawa.storage.clear();

    let request_id = context.id.to_string();
    // The answer to HEAD is the head of the answer to a GET (RFC 9110 §9.3.2).
    // `%ROUTE` starts with the method: rendered with HEAD in a body that is then
    // dropped, it would state a `Content-Length` one byte too long (§8.6).
    let head_request = is_head_request(context, &stream.front);
    let mut route = context.get_route();
    if head_request {
        route = route.replacen("HEAD", "GET", 1);
    }
    let cluster_id = context.cluster_id.as_deref();
    let backend_id = context.backend_id.as_deref();

    // ── Frontend-scoped redirect template override (#1009) ──
    //
    // A `Frontend` with `redirect = permanent | found | see_other |
    // temporary_redirect | permanent_redirect` may carry its own
    // `redirect_template` body that overrides the persistent listener /
    // cluster default for this one request.
    // Compile on demand via `HttpAnswers::render_inline_redirect`; on
    // any compile failure (operator config bug surfacing late) fall
    // through to the regular `answers.get` path so the request still
    // completes with the listener default — a rendered fallback is
    // always preferable to a hung response or 503.
    let inline_override = if is_redirect {
        context
            .frontend_redirect_template
            .as_deref()
            .and_then(|template_str| {
                let result = HttpAnswers::render_inline_redirect(
                    code,
                    template_str,
                    context.redirect_location.clone(),
                    context.id.to_string(),
                    route.clone(),
                );
                if result.is_none() {
                    error!(
                        "{} frontend redirect_template failed to compile, falling back to default {} template",
                        log_module_context!(),
                        code
                    );
                    incr!(names::http::REDIRECT_TEMPLATE_COMPILE_ERROR);
                }
                result
            })
    } else {
        None
    };

    let (resolved_status, keep_alive, rendered) = inline_override
        .unwrap_or_else(|| answers.get(answer, request_id, cluster_id, backend_id, route));
    // Honour the rendered template's `Connection` header. Most error
    // templates carry `Connection: close`, which flips the frontend
    // keep-alive bit to false; cluster operators can opt back into
    // keep-alive by shipping a custom template without that header.
    //
    // Such a template has to carry a `Content-Length` too: without one, an H1
    // client reads the answer until the close (RFC 9112 §6.3 rule 8), and
    // waited for it until the frontend timeout. The answer to a HEAD request
    // ends with its head (rule 1), so it is not concerned: an unannounced
    // close behind it would race with the next request of the client.
    //
    // Only an H1 frontend reads the bit: on H2 the header is stripped
    // (RFC 9113 §8.2.2) and the answer ends its own stream only.
    if !keep_alive || !(head_request || states_its_length(&rendered)) {
        context.keep_alive_frontend = false;
    }
    // An HTTP/1.0 client waits for the close behind an answer that does not
    // list `keep-alive`, whatever it asked for (RFC 9112 §9.3).
    if context.client_is_http10
        && !kawa::h1::connection::lists_field(&rendered, b"connection", |val| {
            kawa::field::has_list_element(val, b"keep-alive")
        })
    {
        context.keep_alive_frontend = false;
    }
    copy_default_answer_to_stream(rendered, kawa);
    // The connection closes behind this answer (`ConnectionH1::handle_write`,
    // `crates/proto/src/protocol/mux/h1.rs`), and a page of the operator may not say so.
    if context.closes_after_grace && keep_alive {
        merge_connection_options_into_close(kawa, false);
    }
    if head_request {
        drop_default_answer_content(kawa);
    }
    ensure_default_answer_end_stream(kawa);

    // The template's resolved status may differ from the requested code
    // when a fallback template is selected (e.g. unknown status).
    context.status = Some(resolved_status);
    // The reason phrase, if any, came with a response this answer replaces: a
    // 502 sent in place of an unsent 103 was logged as `502 Early Hints`.
    context.reason = None;
    stream.state = StreamState::Unlinked;
    readiness.arm_writable();
    incr!(names::h2::SIGNAL_WRITABLE_REARMED_DEFAULT_ANSWER);
}

/// Forcefully terminates a kawa message by setting the "end_stream" flag and setting the parsing_phase to Error.
/// An H2 converter will produce an RstStream frame.
pub(crate) fn forcefully_terminate_answer(
    stream: &mut Stream,
    readiness: &mut Readiness,
    error: H2Error,
) {
    let kawa = &mut stream.back;
    kawa.out.clear();
    kawa.blocks.clear();
    kawa.parsing_phase.error(error.as_str().into());
    stream.state = StreamState::Unlinked;
    readiness.arm_writable();
    incr!(names::h2::SIGNAL_WRITABLE_REARMED_FORCEFULLY_TERMINATE_ANSWER);
}

/// Access-log status of a request refused by `RedirectPolicy::SilentClose`.
/// nginx logs 444 for the same close-without-response; it never reaches the
/// wire.
pub(super) const SILENT_CLOSE_STATUS: u16 = 444;

/// Access-log message of a request refused by `RedirectPolicy::SilentClose`.
pub(super) const SILENT_CLOSE_MESSAGE: &str = "silent_close";

/// Refuse a request without writing a single response byte
/// (`RedirectPolicy::SilentClose`, sozu-proxy/sozu#767), and emit its access
/// log. Returns the metric events the caller must record.
///
/// The response ends in error with `H2Error::Cancel` and nothing queued, via
/// [`forcefully_terminate_answer`]: an H2 frontend turns that into a
/// RST_STREAM(CANCEL) on this stream only, and an H1 frontend closes the
/// connection without writing (the incomplete-response branch of
/// `ConnectionH1::handle_write`, `crates/proto/src/protocol/mux/h1.rs`).
///
/// The access log is emitted here, not left to the path that later retires
/// the stream (`Mux::close` in `crates/proto/src/protocol/mux/mod.rs`,
/// `ConnectionH2::try_recycle_server_stream` in
/// `crates/proto/src/protocol/mux/h2.rs`), because `Mux::close` logs a response
/// that ends in error as an error, and counts it in `http.errors`. This line is
/// not one: the refusal is the frontend's configured policy, like a 401 or a
/// redirect. Resetting the metrics afterwards is what both of them read as
/// "already logged".
#[must_use]
pub(super) fn silent_close_answer<L>(
    stream: &mut Stream,
    readiness: &mut Readiness,
    listener: Rc<RefCell<L>>,
    client_rtt: Option<Duration>,
) -> [Option<MetricEvent>; 2]
where
    L: ListenerHandler + L7ListenerHandler,
{
    stream.context.status = Some(SILENT_CLOSE_STATUS);
    forcefully_terminate_answer(stream, readiness, H2Error::Cancel);
    debug_assert!(
        stream.back.is_error() && stream.back.is_completed(),
        "a silent close must leave an errored response with nothing to write"
    );
    let events = stream.generate_access_log(
        false,
        Some(SILENT_CLOSE_MESSAGE),
        listener,
        client_rtt,
        None,
    );
    stream.metrics.reset();
    debug_assert!(
        stream.metrics.start.is_none(),
        "a logged silent close must read as already logged to every later path"
    );
    events
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use rusty_ulid::Ulid;
    use sozu_command::proto::command::SocketAddress;

    use super::*;
    use crate::{
        Protocol,
        pool::Pool,
        protocol::{
            kawa_h1::editor::HttpContext,
            mux::{buffer_source::PoolBufferSource, h2::tests::proxy_counter},
        },
    };

    fn make_stream() -> (Rc<RefCell<Pool>>, Stream) {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 20, 16_384)));
        let session_id = Ulid::generate();
        let http_ctx = HttpContext {
            keep_alive_backend: true,
            keep_alive_frontend: true,
            request_has_two_framings: false,
            request_has_trailers: false,
            response_has_two_framings: false,
            upgrade_closes_backend: false,
            backend_may_close: false,
            authenticates_connection: false,
            client_is_http10: false,
            sticky_session_found: None,
            method: None,
            authority: None,
            path: None,
            status: None,
            reason: None,
            user_agent: None,
            x_request_id: None,
            xff_chain: None,
            #[cfg(feature = "opentelemetry")]
            otel: None,
            closing: false,
            closes_after_grace: false,
            session_id,
            id: Ulid::generate(),
            backend_id: None,
            cluster_id: None,
            cluster_metrics_incarnation: Default::default(),
            affinity_key: None,
            protocol: Protocol::HTTPS,
            public_address: SocketAddress::new_v4(127, 0, 0, 1, 0).into(),
            session_address: None,
            sticky_name: String::new(),
            sticky_session: None,
            backend_address: None,
            tls_server_name: None,
            tls_cert_names: None,
            strict_sni_binding: false,
            elide_x_real_ip: false,
            send_x_real_ip: false,
            forwarded_headers: sozu_command_lib::proto::command::ForwardedHeaders::Both,
            elide_client_forwarding_headers: false,
            max_trailer_fields: 128,
            trailer_fields: 0,
            tls_version: None,
            tls_cipher: None,
            tls_alpn: None,
            sozu_id_header: String::from("Sozu-Id"),
            redirect_location: None,
            www_authenticate: None,
            original_authority: None,
            headers_response: Vec::new(),
            retry_after_seconds: None,
            frontend_redirect_template: None,
            redirect_status: None,
            tags: None,
            forwarding_hop: None,
            access_log_message: None,
            backends_unavailable: false,
            upgrade_requested: false,
            upgrade_offer: Vec::new(),
        };
        let stream = Stream::new(
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            http_ctx,
            crate::protocol::mux::test_support::test_answers(),
            65_535,
        )
        .expect("pool checkout failed");
        (pool, stream)
    }

    /// `set_default_answer` must leave the frontend readiness with both
    /// `interest` AND `event` carrying `Ready::WRITABLE`. The `event` bit
    /// is the `signal_pending_write` side of the invariant-15 pair — under
    /// edge-triggered epoll, this is what causes the scheduler's next
    /// tick to re-enter `writable()` and flush the default answer without
    /// waiting for an external epoll event.
    #[test]
    fn set_default_answer_arms_writable_and_signals() {
        let (_pool, mut stream) = make_stream();
        let mut readiness = Readiness::new();
        let answers = HttpAnswers::new(&std::collections::BTreeMap::new())
            .expect("HttpAnswers::new with empty map must succeed");

        set_default_answer(&mut stream, &mut readiness, 504, &answers);

        assert!(
            readiness.interest.is_writable(),
            "set_default_answer must leave Ready::WRITABLE in interest: {readiness:?}"
        );
        assert!(
            readiness.event.is_writable(),
            "set_default_answer must pair the insert with signal_pending_write so \
             ET epoll sees WRITABLE on the event side: {readiness:?}"
        );
    }

    /// The answer replaces a response the client never got, its reason phrase
    /// included: the access log names the answer alone.
    #[test]
    fn a_default_answer_forgets_the_reason_of_the_response_it_replaces() {
        let (_pool, mut stream) = make_stream();
        stream.context.status = Some(103);
        stream.context.reason = Some("Early Hints".into());
        let answers = HttpAnswers::new(&std::collections::BTreeMap::new())
            .expect("HttpAnswers::new with empty map must succeed");
        set_default_answer(&mut stream, &mut Readiness::new(), 502, &answers);
        assert_eq!(stream.context.status, Some(502));
        assert_eq!(stream.context.reason, None);
    }

    /// A status that has no page of its own goes out as the page of a 503, and counts in
    /// `http.other.errors`.
    ///
    /// TO SEE THIS RED: answer another page for the statuses that
    /// `default_answer_for_code` does not name, or count them elsewhere in
    /// `set_default_answer_with`.
    #[test]
    fn a_status_without_a_page_is_answered_with_the_503_one_and_counted_apart() {
        let counts = || ["http.other.errors", "http.503.errors"].map(proxy_counter);
        let answers = HttpAnswers::new(&std::collections::BTreeMap::from([(
            "503".to_owned(),
            "HTTP/1.1 503 Busy\r\nContent-Length: 4\r\n\r\nbusy".to_owned(),
        )]))
        .expect("the page must compile");
        for (status, counted) in [(418, [1, 0]), (503, [0, 1])] {
            let (_pool, mut stream) = make_stream();
            let before = counts();
            set_default_answer(&mut stream, &mut Readiness::new(), status, &answers);
            let after = counts();
            assert_eq!([after[0] - before[0], after[1] - before[1]], counted);
            assert_eq!(stream.context.status, Some(503), "{status}");
            stream.back.prepare(&mut kawa::h1::BlockConverter);
            let sent = stream.back.as_io_slice();
            let sent: Vec<u8> = sent.iter().flat_map(|slice| slice.to_vec()).collect();
            let sent = String::from_utf8_lossy(&sent);
            assert!(sent.starts_with("HTTP/1.1 503 Busy\r\n"), "{sent:?}");
            assert!(sent.ends_with("\r\n\r\nbusy"), "{sent:?}");
        }
    }

    /// An HTTP/1.0 client that asked for `keep-alive` keeps its connection
    /// behind an answer that lists the option too, and waits for the close
    /// behind any other (RFC 9112 §9.3). An HTTP/1.1 client needs no option.
    ///
    /// To SEE THIS RED: delete the `client_is_http10` branch of
    /// `set_default_answer_with`
    /// (`crates/proto/src/protocol/mux/answers.rs`).
    #[test]
    fn an_answer_without_keep_alive_closes_the_connection_of_an_http10_client() {
        for (fields, kept_in_http10, kept_in_http11) in [
            ("Content-Length: 4\r\n", false, true),
            (
                "Connection: Keep-Alive\r\nContent-Length: 4\r\n",
                true,
                true,
            ),
            ("Connection: close\r\nContent-Length: 4\r\n", false, false),
        ] {
            let answers = HttpAnswers::new(&std::collections::BTreeMap::from([(
                "503".to_owned(),
                format!("HTTP/1.1 503 Busy\r\n{fields}\r\nbusy"),
            )]))
            .expect("the page must compile");
            for (client_is_http10, is_kept) in [(true, kept_in_http10), (false, kept_in_http11)] {
                let (_pool, mut stream) = make_stream();
                stream.context.client_is_http10 = client_is_http10;
                set_default_answer(&mut stream, &mut Readiness::new(), 503, &answers);
                assert_eq!(
                    stream.context.keep_alive_frontend, is_kept,
                    "{fields:?}, HTTP/1.0: {client_is_http10}"
                );
            }
        }
    }

    /// The answer to a HEAD request is the head of the answer to a GET, its
    /// `Content-Length` included, and ends the stream there.
    #[test]
    fn a_default_answer_to_head_is_the_head_alone() {
        let answers = HttpAnswers::new(&std::collections::BTreeMap::from([(
            "503".to_owned(),
            "HTTP/1.1 503 Busy\r\nContent-Length: 4\r\n\r\nbusy".to_owned(),
        )]))
        .expect("the page must compile");
        let wire = |method, request: &[u8]| {
            let (_pool, mut stream) = make_stream();
            stream.context.method = method;
            let front = &mut stream.front;
            front.storage.space()[..request.len()].copy_from_slice(request);
            front.storage.fill(request.len());
            kawa::h1::parse(front, &mut kawa::h1::NoCallbacks);
            set_default_answer(&mut stream, &mut Readiness::new(), 503, &answers);
            let back = &mut stream.back;
            let end_streams = back
                .blocks
                .iter()
                .filter(|block| matches!(block, kawa::Block::Flags(flags) if flags.end_stream))
                .count();
            assert_eq!(end_streams, 1, "the stream ends once");
            assert!(back.is_terminated());
            back.prepare(&mut kawa::h1::BlockConverter);
            let bytes = back
                .as_io_slice()
                .iter()
                .flat_map(|slice| slice.to_vec())
                .collect::<Vec<u8>>();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let head = "HTTP/1.1 503 Busy\r\nContent-Length: 4\r\n\r\n";
        let whole = format!("{head}busy");
        assert_eq!(wire(Some(Method::Get), b""), whole);
        assert_eq!(wire(Some(Method::Head), b""), head);
        // Refused, or timed out, before the method was recorded.
        assert_eq!(wire(None, b"HEAD / HTTP/1.1\r\nHo"), head);
        assert_eq!(
            wire(None, b"HEAD / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n"),
            head
        );
        assert_eq!(wire(None, b"GET / HTTP/1.1\r\nHo"), whole);
        assert_eq!(wire(None, b"HEAD / HT"), whole);
    }

    /// `%ROUTE` starts with the method, so an answer to HEAD rendered with it
    /// stated a `Content-Length` one byte longer than the answer to a GET
    /// (RFC 9110 §8.6).
    ///
    /// To SEE THIS RED: delete the `route.replacen("HEAD", "GET", 1)` of
    /// `set_default_answer_with`
    /// (`crates/proto/src/protocol/mux/answers.rs`), or hand
    /// `HttpAnswers::render_inline_redirect` the route of the context there.
    #[test]
    fn the_answer_to_head_states_the_length_of_the_one_to_get() {
        let answers = HttpAnswers::new(&std::collections::BTreeMap::from([(
            "503".to_owned(),
            "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nX-Route: %ROUTE\r\n\r\nbusy: %ROUTE"
                .to_owned(),
        )]))
        .expect("the page must compile");
        let wire = |method, code| {
            let (_pool, mut stream) = make_stream();
            stream.context.method = Some(method);
            stream.context.authority = Some("HEAD.example".to_owned());
            stream.context.path = Some("/HEAD".to_owned());
            stream.context.frontend_redirect_template = Some(format!(
                "HTTP/1.1 {code} Moved\r\nLocation: %REDIRECT_LOCATION\r\nContent-Length: 0\r\nX-Route: %ROUTE\r\n\r\nbusy: %ROUTE"
            ));
            set_default_answer(&mut stream, &mut Readiness::new(), code, &answers);
            stream.back.prepare(&mut kawa::h1::BlockConverter);
            let bytes = stream
                .back
                .as_io_slice()
                .iter()
                .flat_map(|slice| slice.to_vec())
                .collect::<Vec<u8>>();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        // The page of the listener, and the ones a frontend sets for itself.
        for code in [503, 301, 302, 303, 307, 308] {
            let get = wire(Method::Get, code);
            let body = "busy: GET HEAD.example/HEAD";
            assert!(get.starts_with(&format!("HTTP/1.1 {code} ")), "{get}");
            assert!(get.ends_with(body), "{get}");
            assert!(
                get.contains(&format!("Content-Length: {}\r\n", body.len())),
                "{get}"
            );
            assert_eq!(wire(Method::Head, code), get[..get.len() - body.len()]);
        }
    }

    /// An HTTP/1.1 client learns where an answer ends from its length, or from
    /// the close that follows it (RFC 9112 §6.3). Of the pages that do not
    /// list `close`, the ones that state no length therefore close the
    /// connection too, the page of a frontend's redirect included. The answer
    /// to a HEAD request ends with its head, so it closes nothing by itself.
    ///
    /// To SEE THIS RED: replace `states_its_length(&rendered)` with `true` in
    /// `set_default_answer_with`
    /// (`crates/proto/src/protocol/mux/answers.rs`).
    #[test]
    fn an_answer_without_a_length_closes_the_connection() {
        let keeps_the_connection = |method: Method, code: u16, fields: &str, body: &str| {
            let page = format!("HTTP/1.1 {code} Page\r\n{fields}\r\n{body}");
            let answers = HttpAnswers::new(&std::collections::BTreeMap::from([(
                "503".to_owned(),
                format!("HTTP/1.1 503 Page\r\n{fields}\r\n{body}"),
            )]))
            .expect("the page must compile");
            let (_pool, mut stream) = make_stream();
            stream.context.method = Some(method);
            stream.context.frontend_redirect_template = Some(page);
            set_default_answer(&mut stream, &mut Readiness::new(), code, &answers);
            assert_eq!(stream.context.status, Some(code), "the page is the one set");
            stream.context.keep_alive_frontend
        };
        // The page of the listener, and the one a frontend sets for itself.
        for code in [503, 308] {
            for (fields, body, stated) in [
                ("Content-Length: 4\r\n", "busy", true),
                ("content-length: 9\r\n", "busy", true),
                ("Content-Length: 0\r\n", "", true),
                (
                    "Connection: keep-alive\r\nContent-Length: 4\r\n",
                    "busy",
                    true,
                ),
                ("", "busy", false),
                ("", "", false),
                ("Connection: keep-alive\r\n", "busy", false),
                ("Transfer-Encoding: gzip\r\n", "busy", false),
                ("X-Content-Length: 4\r\n", "busy", false),
            ] {
                assert_eq!(
                    keeps_the_connection(Method::Get, code, fields, body),
                    stated,
                    "GET, {code}, {fields:?}, {body:?}"
                );
                assert!(
                    keeps_the_connection(Method::Head, code, fields, body),
                    "HEAD, {code}, {fields:?}, {body:?}"
                );
            }
            for method in [Method::Get, Method::Head] {
                let fields = "Connection: close\r\nContent-Length: 4\r\n";
                assert!(
                    !keeps_the_connection(method.clone(), code, fields, "busy"),
                    "{method:?}, {code}: the page asks for the close"
                );
            }
        }
        // Without a realm, the first line of this page leaves it: its name has
        // no bytes left to compare.
        let answers = HttpAnswers::new(&std::collections::BTreeMap::from([(
            "401".to_owned(),
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: %WWW_AUTHENTICATE\r\nContent-Length: 4\r\n\r\nbusy"
                .to_owned(),
        )]))
        .expect("the page must compile");
        let (_pool, mut stream) = make_stream();
        set_default_answer(&mut stream, &mut Readiness::new(), 401, &answers);
        assert!(
            stream.context.keep_alive_frontend,
            "the length of a page counts behind a line taken out of it"
        );
    }

    /// Every status a `redirect = answer` frontend may answer with renders
    /// as that status and is recorded on the stream, where the access log
    /// and the status metrics read it (sozu-proxy/sozu#1962). Before 403 and
    /// 500 had a variant, `default_answer_for_code` turned them into a 503.
    ///
    /// To SEE THIS RED: delete the `500 => DefaultAnswer::Answer500 {}` arm
    /// of `default_answer_for_code` (`crates/proto/src/protocol/mux/answers.rs`): the
    /// 500 then renders and records 503.
    #[test]
    fn every_frontend_answer_status_renders_and_records_that_status() {
        let answers = HttpAnswers::new(&std::collections::BTreeMap::new())
            .expect("HttpAnswers::new with empty map must succeed");
        for status in sozu_command::config::FRONTEND_ANSWER_STATUSES {
            let (_pool, mut stream) = make_stream();
            let mut readiness = Readiness::new();
            set_default_answer(&mut stream, &mut readiness, status, &answers);
            assert_eq!(
                stream.context.status,
                Some(status),
                "a {status} answer must record {status} for the access log"
            );
            assert!(
                matches!(
                    stream.back.detached.status_line,
                    kawa::StatusLine::Response { code, .. } if code == status
                ),
                "a {status} answer must render a {status} status line"
            );
            assert!(
                !stream.context.keep_alive_frontend,
                "the built-in {status} template closes the frontend connection"
            );
        }
    }

    /// The pages of a refused message, and of a time that ran out, say what
    /// happened: the phase and the error of the parser, or one sentence where it
    /// has none, the octets of a refused request, and the duration.
    ///
    /// TO SEE THIS RED: in `set_default_answer_with`, clear `kawa` before
    /// `default_answer_for_code` reads it, or hand that function `None` for
    /// `elapsed`.
    #[test]
    fn an_answer_says_what_the_parser_or_the_timer_knows_of_its_cause() {
        let page = |variables: &str| format!("HTTP/1.1 {variables}");
        let answers = HttpAnswers::new(&std::collections::BTreeMap::from(
            [
                (
                    "400",
                    "400 a\r\nContent-Type: text/plain\r\n\r\n%PHASE|%MESSAGE|%PARTIALLY_PARSED|%INVALID",
                ),
                (
                    "408",
                    "408 a\r\nContent-Type: text/plain\r\n\r\n%DURATION",
                ),
                (
                    "502",
                    "502 a\r\nContent-Type: text/plain\r\n\r\n%PHASE|%MESSAGE|%PARTIALLY_PARSED|%INVALID",
                ),
                (
                    "503",
                    "503 a\r\nContent-Type: text/plain\r\n\r\n%MESSAGE",
                ),
                (
                    "504",
                    "504 a\r\nContent-Type: text/plain\r\n\r\n%DURATION",
                ),
            ]
            .map(|(code, answer)| (code.to_owned(), page(answer))),
        ))
        .expect("the pages must compile");
        let body = |request: &[u8], response: &[u8], code| {
            let (_pool, mut stream) = make_stream();
            for (kawa, octets) in [(&mut stream.front, request), (&mut stream.back, response)] {
                kawa.storage.space()[..octets.len()].copy_from_slice(octets);
                kawa.storage.fill(octets.len());
                kawa::h1::parse(kawa, &mut kawa::h1::NoCallbacks);
            }
            set_default_answer_after(
                &mut stream,
                &mut Readiness::new(),
                code,
                &answers,
                Duration::from_secs(10),
            );
            stream.back.prepare(&mut kawa::h1::BlockConverter);
            let bytes = stream
                .back
                .as_io_slice()
                .iter()
                .flat_map(|slice| slice.to_vec())
                .collect::<Vec<u8>>();
            let answer = String::from_utf8_lossy(&bytes).into_owned();
            let (_, body) = answer.split_once("\r\n\r\n").expect("a whole head");
            body.to_owned()
        };
        let refused = b"GET / HTTP/1.1\r\nX-Na\x01: a";
        let whole = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n";
        let failed = b"HTTP/1.1 200 OK\r\nX-Na\x01: a";

        for (request, response, code, start, end) in [
            (
                &refused[..],
                &b""[..],
                400,
                "Headers|One header of the request is invalid: ",
                ".|\"58 2d 4e 61\"|\"01 3a 20 61\"",
            ),
            (whole, b"", 400, "Terminated|The method, ", ".|null|null"),
            (
                whole,
                failed,
                502,
                "Headers|One header of the response is invalid: ",
                ".|null|null",
            ),
            (
                whole,
                b"",
                502,
                "StatusLine|The backend did ",
                ".|null|null",
            ),
            (
                refused,
                b"",
                502,
                "StatusLine|The whole request ",
                ".|null|null",
            ),
            (whole, b"", 503, "No backend took the request.", ""),
            (whole, b"", 408, "10s", ""),
            (whole, b"", 504, "10s", ""),
        ] {
            let answer = body(request, response, code);
            assert!(
                answer.starts_with(start) && answer.ends_with(end),
                "{code}: {answer}"
            );
        }
    }

    /// A silent close (`RedirectPolicy::SilentClose`, sozu-proxy/sozu#767)
    /// leaves nothing to write, ends the response in error with the code an
    /// H2 frontend sends as RST_STREAM, and logs the request once, as 444
    /// `silent_close`, marking it logged for every later path.
    ///
    /// To SEE THIS RED: in `silent_close_answer`
    /// (`crates/proto/src/protocol/mux/answers.rs`), delete the
    /// `generate_access_log` call and the `metrics.reset()` that follows it,
    /// leaving the log to the path that retires the stream, as the stream
    /// is otherwise handled. No line is emitted here and `metrics.start`
    /// stays set, so `Mux::close` later logs it as `session close`.
    #[test]
    fn a_silent_close_writes_nothing_and_logs_444_silent_close() {
        let output = crate::capture_test_logs(|| {
            let (_pool, mut stream) = make_stream();
            stream.context.method = Some(crate::protocol::http::parser::Method::Get);
            stream.context.authority = Some("blocked.example.com".to_owned());
            stream.context.path = Some("/silent-767".to_owned());
            stream.metrics.service_start();
            let mut readiness = Readiness::new();

            let _ = silent_close_answer(
                &mut stream,
                &mut readiness,
                Rc::new(RefCell::new(
                    crate::protocol::mux::test_support::TestListener::new(),
                )),
                None,
            );

            assert!(
                stream.back.out.is_empty() && stream.back.blocks.is_empty(),
                "a silent close must queue no response byte"
            );
            let code = match stream.back.parsing_phase {
                kawa::ParsingPhase::Error {
                    kind: kawa::ParsingErrorKind::Processing { message },
                    ..
                } => message.parse::<H2Error>().ok(),
                _ => None,
            };
            assert_eq!(
                code,
                Some(H2Error::Cancel),
                "an H2 frontend must reset the stream with CANCEL"
            );
            assert_eq!(stream.state, StreamState::Unlinked);
            assert!(
                readiness.interest.is_writable(),
                "the writable pass must run to reset or close: {readiness:?}"
            );
            assert_eq!(stream.context.status, Some(SILENT_CLOSE_STATUS));
            assert!(
                stream.metrics.start.is_none(),
                "the stream must read as already logged"
            );
        });

        let lines: Vec<&str> = output
            .lines()
            .filter(|line| line.contains("/silent-767"))
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "exactly one access-log line for the refused request, got: {output}"
        );
        assert!(
            lines[0].contains(" 444 ") && lines[0].contains(SILENT_CLOSE_MESSAGE),
            "the line must carry status 444 and `silent_close`, got: {}",
            lines[0]
        );
    }
}
