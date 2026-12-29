//! Default HTTP answer templating.
//!
//! Owns the per-cluster default-answer table (`HttpAnswers`) used when Sōzu
//! synthesises a response (parse error, route miss, backend unreachable, …).
//! Templates are pre-rendered into `Kawa<SharedBuffer>` instances at
//! configuration time so the hot path only needs a clone of the shared
//! buffer.
//!
//! Templates are keyed by HTTP status as a string (e.g. `"503"`). Bodies
//! and selected headers may carry `%PLACEHOLDER` variables — the `Template`
//! engine validates the variable set at parse time and substitutes the
//! runtime values when rendering. Variables with `or_elide_header: true`
//! cause the surrounding header line to be dropped if the substituted value
//! is empty (`%WWW_AUTHENTICATE` being the canonical case).
//!
//! A value substituted into a body is escaped for the kind of document the
//! template declares (`BodyEscape`): several variables carry bytes the client
//! chose (`%ROUTE` is its method, authority and path), and a body that a
//! browser renders must not let those bytes become markup.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, VecDeque},
    fmt,
    rc::Rc,
};

use kawa::{
    AsBuffer, Block, BodySize, Buffer, Chunk, Flags, Kawa, Kind, Pair, ParsingPhase,
    ParsingPhaseMarker, StatusLine, Store,
    field::{compare_no_case, has_list_element},
    h1::NoCallbacks,
    response::status_has_no_content,
};
use sozu_command::proto::command::CustomHttpAnswers;

use crate::{protocol::http::DefaultAnswer, sozu_command::state::ClusterId};

#[derive(Clone)]
pub struct SharedBuffer(Rc<[u8]>);

impl AsBuffer for SharedBuffer {
    fn as_buffer(&self) -> &[u8] {
        &self.0
    }

    fn as_mut_buffer(&mut self) -> &mut [u8] {
        panic!()
    }
}

pub type DefaultAnswerStream = Kawa<SharedBuffer>;

#[derive(thiserror::Error, Debug)]
pub enum TemplateError {
    #[error("invalid template type: request was found, expected response")]
    InvalidType,
    #[error("template seems invalid or incomplete: {0:?}")]
    InvalidTemplate(ParsingPhase),
    #[error("unexpected status code: {0}")]
    InvalidStatusCode(u16),
    #[error("unexpected size info: {0:?}")]
    InvalidSizeInfo(BodySize),
    #[error("streaming is not supported in templates")]
    UnsupportedStreaming,
    #[error("template variable {0} is not allowed in headers")]
    NotAllowedInHeader(&'static str),
    #[error("template variable {0} is not allowed in body")]
    NotAllowedInBody(&'static str),
    #[error("template variable {0} can only be used once")]
    AlreadyConsumed(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub struct TemplateVariable {
    name: &'static str,
    valid_in_body: bool,
    valid_in_header: bool,
    or_elide_header: bool,
    /// The value is a literal Sōzu writes itself (`null`, or a quoted string of
    /// hexadecimal digits), meant to be read as a value by a script or a JSON
    /// document: it is substituted as is in every body. Every other variable is
    /// text, and is escaped for the body it lands in (`BodyEscape`).
    literal: bool,
    typ: ReplacementType,
}

/// How a value is escaped when it is substituted into the body of a template.
///
/// The kind of document decides, and the template declares it with its
/// `Content-Type` header (`BodyEscape::of_media_type`). A template that declares
/// nothing is treated as markup: with no media type a browser sniffs the body,
/// and Sōzu's own pages are HTML.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyEscape {
    /// HTML and XML: `&`, `<`, `>`, `"` and `'` become character references.
    Markup,
    /// JSON: the value is escaped as the inside of a string. `<`, `>` and `&`
    /// are written `\u00XX` as well, so the result is also inert in markup.
    Json,
    /// Any other media type, `text/plain` among them: the value as it is.
    Verbatim,
}

impl BodyEscape {
    /// The escaping for the value of a `Content-Type` header.
    fn of_media_type(content_type: &[u8]) -> Self {
        let media_type = content_type
            .split(|byte| *byte == b';')
            .next()
            .unwrap_or_default()
            .trim_ascii()
            .to_ascii_lowercase();
        let media_type = media_type.as_slice();
        if media_type == b"text/html"
            || media_type.ends_with(b"/xml")
            || media_type.ends_with(b"+xml")
        {
            BodyEscape::Markup
        } else if media_type == b"application/json" || media_type.ends_with(b"+json") {
            BodyEscape::Json
        } else {
            BodyEscape::Verbatim
        }
    }

    /// What `byte` is replaced with, or `None` when it stays as it is.
    fn replacement(self, byte: u8) -> Option<Cow<'static, str>> {
        match (self, byte) {
            (BodyEscape::Verbatim, _) => None,
            (BodyEscape::Markup, b'&') => Some("&amp;".into()),
            (BodyEscape::Markup, b'<') => Some("&lt;".into()),
            (BodyEscape::Markup, b'>') => Some("&gt;".into()),
            (BodyEscape::Markup, b'"') => Some("&quot;".into()),
            (BodyEscape::Markup, b'\'') => Some("&#39;".into()),
            (BodyEscape::Markup, _) => None,
            (BodyEscape::Json, b'"') => Some("\\\"".into()),
            (BodyEscape::Json, b'\\') => Some("\\\\".into()),
            (BodyEscape::Json, b'<' | b'>' | b'&') | (BodyEscape::Json, 0x00..=0x1f) => {
                Some(format!("\\u{byte:04x}").into())
            }
            (BodyEscape::Json, _) => None,
        }
    }

    /// `value`, escaped. Borrowed when no byte of it needs escaping, which is
    /// the common case: the answer then costs what it cost before.
    fn apply(self, value: &[u8]) -> Cow<'_, [u8]> {
        let Some(first) = value
            .iter()
            .position(|byte| self.replacement(*byte).is_some())
        else {
            return Cow::Borrowed(value);
        };
        let mut escaped = Vec::with_capacity(value.len() + 16);
        escaped.extend_from_slice(&value[..first]);
        for byte in &value[first..] {
            match self.replacement(*byte) {
                Some(replacement) => escaped.extend_from_slice(replacement.as_bytes()),
                None => escaped.push(*byte),
            }
        }
        // Post: escaping only ever adds bytes, and it leaves none of the bytes
        // that open or close a tag.
        debug_assert!(escaped.len() > value.len());
        debug_assert!(
            !escaped.iter().any(|byte| matches!(byte, b'<' | b'>')),
            "an escaped value still carries a byte that opens or closes a tag"
        );
        Cow::Owned(escaped)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ReplacementType {
    Variable(usize),
    VariableOnce(usize),
    ContentLength,
}

#[derive(Clone, Copy, Debug)]
pub struct Replacement {
    block_index: usize,
    or_elide_header: bool,
    /// How the value is escaped. Always `BodyEscape::Verbatim` for a header: a
    /// header value is not a document, and its own syntax is the template's
    /// author's to respect.
    escape: BodyEscape,
    typ: ReplacementType,
}

pub struct Template {
    /// HTTP status code parsed from the template's status line.
    status: u16,
    /// `false` when one of the parsed template's `Connection` lines lists the
    /// `close` option (RFC 9110 §7.6.1, matched by `kawa::field::has_list_element`).
    /// Used by callers to flip `keep_alive_frontend` once the rendered answer
    /// is queued.
    keep_alive: bool,
    kawa: DefaultAnswerStream,
    body_replacements: Vec<Replacement>,
    header_replacements: Vec<Replacement>,
    /// Size of body without any variables
    body_size: usize,
}

impl fmt::Debug for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Template")
            .field("status", &self.status)
            .field("keep_alive", &self.keep_alive)
            .field("body_replacements", &self.body_replacements)
            .field("header_replacements", &self.header_replacements)
            .field("body_size", &self.body_size)
            .finish()
    }
}

impl Template {
    /// Sanitize the template (CR → CRLF), parse its head as the one of an
    /// HTTP/1.1 response, validate every `%VAR` against the variable set, and
    /// pre-bake the block sequence so [`Template::fill`] only needs to swap
    /// `Store`s.
    fn new(
        status: Option<u16>,
        answer: &str,
        variables: &[TemplateVariable],
    ) -> Result<Self, TemplateError> {
        // Re-index the caller-supplied variables so each `Variable` /
        // `VariableOnce` occupies a contiguous slot. Callers describe
        // variables declaratively (Variable(0)/VariableOnce(0)) and we
        // rewrite the indices to match the per-template flat array.
        let mut i = 0;
        let mut j = 0;
        let variables = variables
            .iter()
            .map(|v| match v.typ {
                ReplacementType::Variable(_) => {
                    i += 1;
                    TemplateVariable {
                        typ: ReplacementType::Variable(i - 1),
                        ..*v
                    }
                }
                ReplacementType::VariableOnce(_) => {
                    j += 1;
                    TemplateVariable {
                        typ: ReplacementType::VariableOnce(j - 1),
                        ..*v
                    }
                }
                ReplacementType::ContentLength => *v,
            })
            .collect::<Vec<_>>();
        let answer = answer
            .replace("\r\n", "\n")
            .replace('\n', "\r\n")
            .into_bytes();

        // kawa reads the head only, and what follows the first empty line is
        // the body, whole. A `Content-Length` in the template does not
        // delimit it: `fill` writes the length of what is sent, so the
        // literal may be out of date, or count the line endings before the
        // step above. A body kawa cut where it says would lose its last bytes.
        let len = answer.len();
        let head_len = answer
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .map_or(len, |index| index + 4);
        let mut kawa = Kawa::new(Kind::Response, Buffer::new(SharedBuffer(Rc::from(answer))));
        kawa.storage.end = head_len;
        kawa::h1::parse(&mut kawa, &mut NoCallbacks);
        kawa.storage.end = len;
        if !kawa.is_main_phase() {
            return Err(TemplateError::InvalidTemplate(kawa.parsing_phase));
        }
        // Reject only `Chunked` — a streaming framing makes no sense in a
        // static answer template. `BodySize::Length(N)` is what kawa
        // reports for the common operator shape
        // `…\r\nContent-Length: N\r\n\r\n<N-byte body>` (used by the
        // legacy `answer_NNN` fields and the test fixtures that round-
        // trip those responses), so accepting it is required for
        // backwards compatibility. The block walk below routes the
        // operator's `Content-Length` header through the `ContentLength`
        // placeholder so the rendered response carries exactly one
        // header (RFC 9110 §8.6 / RFC 7230 §3.3.2 dedup invariant).
        if matches!(kawa.body_size, BodySize::Chunked) {
            return Err(TemplateError::InvalidSizeInfo(kawa.body_size));
        }
        let resolved_status = if let StatusLine::Response { code, .. } = &kawa.detached.status_line
        {
            if let Some(expected_code) = status
                && expected_code != *code
            {
                return Err(TemplateError::InvalidStatusCode(*code));
            }
            *code
        } else {
            return Err(TemplateError::InvalidType);
        };
        // No post-condition on the range. A named template ("301", "302",
        // "308", "400" … "507") is pinned by the `InvalidStatusCode` guard
        // just above, but the `_ =>` arm of `HttpAnswers::template` passes
        // `status: None`, so an answer under any other name skips that guard
        // entirely — and both its name and its body come from the operator's
        // `BTreeMap<String, String>`, over the command socket via a listener
        // patch. kawa reads the status line with `take(3)` plus
        // `str::parse::<u16>()` and applies no range check, so `HTTP/1.1 000 x`
        // compiles to status `0`. Asserting the range here would panic the
        // worker on a control-plane request in every debug, test, e2e and fuzz
        // build. Such a code simply lands in the `STATUS_OTHER` bucket of
        // `mux::stream::generate_access_log`, which is what that catch-all is
        // for.
        let buf = kawa.storage.buffer();
        // A 1xx, a 204 and a 304 have no content (RFC 9110 §15), and one that
        // follows their head would be read as the next response.
        let body = if status_has_no_content(resolved_status) {
            &[]
        } else {
            &buf[head_len..]
        };
        let body_blocks = [
            (!body.is_empty()).then(|| {
                Block::Chunk(Chunk {
                    data: Store::new_slice(buf, body),
                })
            }),
            // A body of known length ends the message by itself; without a
            // length, the caller closes the message.
            (!body.is_empty() && matches!(kawa.body_size, BodySize::Length(_))).then_some(
                Block::Flags(Flags {
                    end_body: true,
                    end_chunk: false,
                    end_header: false,
                    end_stream: true,
                }),
            ),
        ];
        let mut blocks = VecDeque::new();
        let mut header_replacements = Vec::new();
        let mut body_replacements = Vec::new();
        let mut body_size = 0;
        let mut keep_alive = true;
        let mut used_once = Vec::new();
        // Track whether the operator-supplied template carried its own
        // `Content-Length` header. If yes we wire that block up to the
        // `ContentLength` placeholder (so the value is auto-resolved at
        // `fill` time after any `%`-substitutions in the body) instead
        // of letting the literal value drift away from the actual body
        // length — RFC 9110 §8.6 / RFC 7230 §3.3.2 forbid duplicate
        // `Content-Length` and downstream agents reject those messages
        // hard as a request-smuggling vector.
        //
        // We deliberately do NOT synthesise a `Content-Length` when the
        // operator template omits one. Inserting a synthetic
        // `Content-Length: 0` line would shift wire bytes for every
        // header-only template (default 301 redirects, default 404,
        // operator-supplied templates that intentionally rely on
        // `Connection: close` for body framing). Operators who want a
        // specific Content-Length include it in their template; those
        // who don't get the bytes they wrote.
        let mut content_length_seen = false;
        // A line kawa elided keeps its value unless it is the first `Host`,
        // and its name is gone: beside a `Transfer-Encoding`, it is taken for
        // the `Content-Length` kawa drops there.
        let mut elided_value_seen = false;
        let mut transfer_encoding_seen = false;
        // How this template's body escapes what is substituted into it. The
        // headers come before the body in the block sequence, so the answer is
        // settled when the first body chunk is walked. No `Content-Type` line:
        // markup. Lines that disagree: markup as well, which is the escaping a
        // browser needs if it ends up rendering the body.
        let mut body_escape: Option<BodyEscape> = None;
        for mut block in kawa
            .blocks
            .into_iter()
            .chain(body_blocks.into_iter().flatten())
        {
            match &mut block {
                Block::ChunkHeader(_) => return Err(TemplateError::UnsupportedStreaming),
                Block::Flags(Flags {
                    end_header: true,
                    end_stream,
                    ..
                }) => {
                    // `Content-Length: 0` above a body: kawa ended the message
                    // with its head.
                    *end_stream &= body.is_empty();
                    blocks.push_back(block);
                }
                Block::StatusLine | Block::Cookies | Block::Flags(_) => {
                    blocks.push_back(block);
                }
                // kawa empties the name of a line it takes out of a message:
                // `Host`, a `Content-Length` that repeats the one before it,
                // and any `Content-Length` beside a `Transfer-Encoding`. No
                // converter writes such a line, and its name has no bytes to
                // read.
                Block::Header(pair) if pair.is_elided() => {
                    elided_value_seen |= !pair.val.is_empty();
                }
                Block::Header(Pair { key, val }) => {
                    let val_data = val.data(buf);
                    let key_data = key.data(buf);
                    if compare_no_case(key_data, b"connection")
                        && has_list_element(val_data, b"close")
                    {
                        keep_alive = false;
                    }
                    transfer_encoding_seen |= compare_no_case(key_data, b"transfer-encoding");
                    if compare_no_case(key_data, b"content-type") {
                        let declared = BodyEscape::of_media_type(val_data);
                        body_escape = Some(match body_escape {
                            Some(previous) if previous != declared => BodyEscape::Markup,
                            _ => declared,
                        });
                    }
                    if compare_no_case(key_data, b"content-length") {
                        // Hand the operator's literal Content-Length over
                        // to the same `ContentLength` placeholder machinery
                        // so the rendered response carries exactly one
                        // header with the auto-computed body size.
                        if content_length_seen {
                            return Err(TemplateError::AlreadyConsumed("Content-Length"));
                        }
                        content_length_seen = true;
                        *val = Store::Static(b"PLACEHOLDER");
                        header_replacements.push(Replacement {
                            block_index: blocks.len(),
                            or_elide_header: false,
                            escape: BodyEscape::Verbatim,
                            typ: ReplacementType::ContentLength,
                        });
                        blocks.push_back(block);
                        continue;
                    }
                    if let Some(b'%') = val_data.first() {
                        for variable in &variables {
                            if &val_data[1..] == variable.name.as_bytes() {
                                if !variable.valid_in_header {
                                    return Err(TemplateError::NotAllowedInHeader(variable.name));
                                }
                                *val = Store::Static(b"PLACEHOLDER");
                                match variable.typ {
                                    ReplacementType::Variable(_) => {}
                                    ReplacementType::VariableOnce(var_index) => {
                                        if used_once.contains(&var_index) {
                                            return Err(TemplateError::AlreadyConsumed(
                                                variable.name,
                                            ));
                                        }
                                        used_once.push(var_index);
                                    }
                                    ReplacementType::ContentLength => {}
                                }
                                header_replacements.push(Replacement {
                                    block_index: blocks.len(),
                                    or_elide_header: variable.or_elide_header,
                                    escape: BodyEscape::Verbatim,
                                    typ: variable.typ,
                                });
                                break;
                            }
                        }
                    }
                    blocks.push_back(block);
                }
                Block::Chunk(Chunk { data }) => {
                    let data = data.data(buf);
                    body_size += data.len();
                    let mut start = 0;
                    let mut i = 0;
                    while i < data.len() {
                        if data[i] == b'%' {
                            for variable in &variables {
                                if data[i + 1..].starts_with(variable.name.as_bytes()) {
                                    if !variable.valid_in_body {
                                        return Err(TemplateError::NotAllowedInBody(variable.name));
                                    }
                                    if start < i {
                                        blocks.push_back(Block::Chunk(Chunk {
                                            data: Store::new_slice(buf, &data[start..i]),
                                        }));
                                    }
                                    // Pre (no underflow): the `%NAME` literal we
                                    // are about to remove from the running
                                    // body-size total (`%` + the variable name)
                                    // was counted into `body_size` when this
                                    // chunk's bytes were added above, so the
                                    // subtraction cannot underflow.
                                    debug_assert!(
                                        body_size > variable.name.len(),
                                        "body_size accounting underflow: {} < %{} ({} bytes)",
                                        body_size,
                                        variable.name,
                                        variable.name.len() + 1
                                    );
                                    body_size -= variable.name.len() + 1;
                                    start = i + variable.name.len() + 1;
                                    i += variable.name.len();
                                    match variable.typ {
                                        ReplacementType::Variable(_) => {}
                                        ReplacementType::ContentLength => {}
                                        ReplacementType::VariableOnce(var_index) => {
                                            if used_once.contains(&var_index) {
                                                return Err(TemplateError::AlreadyConsumed(
                                                    variable.name,
                                                ));
                                            }
                                            used_once.push(var_index);
                                        }
                                    }
                                    body_replacements.push(Replacement {
                                        block_index: blocks.len(),
                                        or_elide_header: false,
                                        escape: if variable.literal {
                                            BodyEscape::Verbatim
                                        } else {
                                            body_escape.unwrap_or(BodyEscape::Markup)
                                        },
                                        typ: variable.typ,
                                    });
                                    blocks.push_back(Block::Chunk(Chunk {
                                        data: Store::Static(b"PLACEHOLDER"),
                                    }));
                                    break;
                                }
                            }
                        }
                        i += 1;
                    }
                    if start < data.len() {
                        blocks.push_back(Block::Chunk(Chunk {
                            data: Store::new_slice(buf, &data[start..]),
                        }));
                    }
                }
            }
        }
        // The only length was elided: a `Transfer-Encoding` that is not chunked
        // contradicts it, and nothing would delimit the answer.
        if transfer_encoding_seen && elided_value_seen && !content_length_seen {
            return Err(TemplateError::InvalidSizeInfo(kawa.body_size));
        }
        if matches!(kawa.body_size, BodySize::Length(_)) {
            kawa.parsing_phase = ParsingPhase::Terminated;
        }
        kawa.blocks = blocks;
        // Post (replacement bookkeeping): every replacement we recorded points
        // at a block index that exists in the pre-baked sequence — `fill`
        // indexes `blocks[replacement.block_index]` directly, so a stale index
        // would be an out-of-bounds panic on the hot path. Both replacement
        // lists are bounded by the block count.
        debug_assert!(
            header_replacements
                .iter()
                .chain(body_replacements.iter())
                .all(|r| r.block_index < kawa.blocks.len()),
            "every replacement index must address a block within the pre-baked sequence"
        );
        // Post (one ContentLength): at most one block is wired to the
        // auto-computed `Content-Length` placeholder — duplicate
        // `Content-Length` is a CWE-444 request-smuggling primitive and is
        // rejected via `AlreadyConsumed` above, so the rendered response must
        // never carry two.
        debug_assert!(
            header_replacements
                .iter()
                .filter(|r| matches!(r.typ, ReplacementType::ContentLength))
                .count()
                <= 1,
            "at most one Content-Length placeholder may survive template compilation"
        );
        Ok(Self {
            status: resolved_status,
            keep_alive,
            kawa,
            body_replacements,
            header_replacements,
            body_size,
        })
    }

    /// Substitute runtime values into a pre-parsed template, eliding header
    /// lines whose value substitutes to empty when `or_elide_header` is set.
    pub(crate) fn fill(
        &self,
        variables: &[Vec<u8>],
        variables_once: &mut [Vec<u8>],
    ) -> DefaultAnswerStream {
        // Pre (slot coverage): every `Variable(i)` / `VariableOnce(i)` recorded
        // at compile time must have a runtime slot supplied by the caller.
        // `Template::new` re-indexes the variables into contiguous slots, so
        // the caller's vectors must be at least as long as the highest index
        // referenced. A short vector would be an out-of-bounds index panic on
        // the hot path; this surfaces the caller/template mismatch loudly in
        // debug while staying a plain index in release.
        #[cfg(debug_assertions)]
        for replacement in self
            .body_replacements
            .iter()
            .chain(&self.header_replacements)
        {
            match replacement.typ {
                ReplacementType::Variable(i) => debug_assert!(
                    i < variables.len(),
                    "Variable({i}) has no runtime slot (only {} supplied)",
                    variables.len()
                ),
                ReplacementType::VariableOnce(i) => debug_assert!(
                    i < variables_once.len(),
                    "VariableOnce({i}) has no runtime slot (only {} supplied)",
                    variables_once.len()
                ),
                ReplacementType::ContentLength => {}
            }
        }
        let mut blocks = self.kawa.blocks.clone();
        let mut body_size = self.body_size;
        for replacement in &self.body_replacements {
            match replacement.typ {
                ReplacementType::Variable(var_index) => {
                    let variable = replacement.escape.apply(&variables[var_index]);
                    body_size += variable.len();
                    blocks[replacement.block_index] = Block::Chunk(Chunk {
                        data: Store::from_slice(&variable),
                    })
                }
                ReplacementType::VariableOnce(var_index) => {
                    let variable = std::mem::take(&mut variables_once[var_index]);
                    let variable = match replacement.escape.apply(&variable) {
                        Cow::Borrowed(_) => variable,
                        Cow::Owned(escaped) => escaped,
                    };
                    body_size += variable.len();
                    blocks[replacement.block_index] = Block::Chunk(Chunk {
                        data: Store::from_vec(variable),
                    })
                }
                ReplacementType::ContentLength => unreachable!(),
            }
        }
        for replacement in &self.header_replacements {
            // A header value is substituted as it is: the escaping is the
            // body's, and `Template::new` records none for a header.
            debug_assert_eq!(
                replacement.escape,
                BodyEscape::Verbatim,
                "a header replacement must not carry a body escaping"
            );
            if let Block::Header(pair) = &mut blocks[replacement.block_index] {
                match replacement.typ {
                    ReplacementType::Variable(var_index) => {
                        pair.val = Store::from_slice(&variables[var_index]);
                    }
                    ReplacementType::VariableOnce(var_index) => {
                        let variable = std::mem::take(&mut variables_once[var_index]);
                        pair.val = Store::from_vec(variable);
                    }
                    ReplacementType::ContentLength => {
                        pair.val = Store::from_string(body_size.to_string())
                    }
                }
                // `Store::is_empty` reports the enum variant, not the byte
                // length of the held data; we want elision when the
                // substituted value contributes zero bytes, so check `len`.
                #[allow(clippy::len_zero)]
                if pair.val.len() == 0 && replacement.or_elide_header {
                    pair.elide();
                }
            }
        }
        // Post (body-size monotonicity): substituting runtime values only ever
        // adds bytes on top of the template's literal body, so the rendered
        // total cannot be smaller than the compile-time `body_size` of the
        // literal-only body. A regression that subtracted here would render a
        // short `Content-Length` and truncate the answer on the wire.
        debug_assert!(
            body_size >= self.body_size,
            "rendered body_size {} must not be below the template's literal body_size {}",
            body_size,
            self.body_size
        );
        Kawa {
            storage: Buffer::new(self.kawa.storage.buffer.clone()),
            blocks,
            out: Default::default(),
            detached: self.kawa.detached.clone(),
            kind: Kind::Response,
            expects: 0,
            parsing_phase: ParsingPhase::Terminated,
            body_size: BodySize::Length(body_size),
            consumed: false,
        }
    }
}

/// Per-cluster + per-listener templated HTTP answer registry.
///
/// `cluster_answers` overrides `listener_answers` when both define the same
/// status. `fallback` is used when neither has the requested status — useful
/// for templates picked by name rather than by code (currently only the
/// `Answer*` variants in [`DefaultAnswer`]).
pub struct HttpAnswers {
    /// Per-cluster overrides, each template behind an `Rc`.
    ///
    /// The indirection exists so a registry can be *published* rather than
    /// rewritten: `HttpListener::update_config` / `HttpsListener::update_config`
    /// build a fresh `HttpAnswers`, carry these overrides into it with a plain
    /// map clone, and install the result under a new `Rc`, leaving the registry
    /// that in-flight requests captured at
    /// `mux::Context::create_stream` untouched. [`Template`] itself cannot be
    /// cloned — it owns a `kawa::Kawa`, which has no `Clone` — so the shared
    /// ownership has to sit here. Nothing ever mutates a template through the
    /// handle: `Template::fill` takes `&self`, and
    /// [`HttpAnswers::add_cluster_answers`] and
    /// [`HttpAnswers::replace_cluster_answers`] replace entries rather than
    /// editing them.
    pub cluster_answers: HashMap<ClusterId, BTreeMap<String, Rc<Template>>>,
    pub listener_answers: BTreeMap<String, Template>,
    pub fallback: Template,
}

fn fallback() -> String {
    String::from(
        "\
HTTP/1.1 404 Not Found\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>404 Not Found</h1>
<pre>
{
    \"status_code\": 404,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\",
    \"cluster_id\": \"%CLUSTER_ID\"
}
</pre>
<h1>A frontend requested template \"%TEMPLATE_NAME\" that couldn't be found</h1>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_301() -> String {
    String::from(
        "\
HTTP/1.1 301 Moved Permanently\r
Location: %REDIRECT_LOCATION\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r\n",
    )
}

/// RFC 9110 §15.4.3 — temporary redirect. UAs may rewrite POST → GET on
/// follow. Closes #1009.
fn default_302() -> String {
    String::from(
        "\
HTTP/1.1 302 Found\r
Location: %REDIRECT_LOCATION\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r\n",
    )
}

/// RFC 9110 §15.4.4 — the client fetches the `Location` with a GET (#2010).
fn default_303() -> String {
    String::from(
        "\
HTTP/1.1 303 See Other\r
Location: %REDIRECT_LOCATION\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r\n",
    )
}

/// RFC 9110 §15.4.8 — temporary redirect; the HTTP method MUST be
/// preserved on follow (no GET-rewrite on POST) (#2010).
fn default_307() -> String {
    String::from(
        "\
HTTP/1.1 307 Temporary Redirect\r
Location: %REDIRECT_LOCATION\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r\n",
    )
}

/// RFC 9110 §15.4.9 — permanent redirect; the HTTP method MUST be
/// preserved on follow (no GET-rewrite on POST). Closes #1009.
fn default_308() -> String {
    String::from(
        "\
HTTP/1.1 308 Permanent Redirect\r
Location: %REDIRECT_LOCATION\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r\n",
    )
}

fn default_400() -> String {
    String::from(
        "\
HTTP/1.1 400 Bad Request\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>400 Bad Request</h1>
<pre>
{
    \"status_code\": 400,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\",
    \"parsing_phase\": \"%PHASE\",
    \"successfully_parsed\": %SUCCESSFULLY_PARSED,
    \"partially_parsed\": %PARTIALLY_PARSED,
    \"invalid\": %INVALID
}
</pre>
<p>Request could not be parsed. %MESSAGE</p>
<div id=details hidden=true>
<p>While parsing %PHASE, this was reported as invalid:</p>
<pre>
<span id=p1 style='background:rgba(0,255,0,0.2)'></span><span id=p2 style='background:rgba(255,255,0,0.2)'></span><span id=p3 style='background:rgba(255,0,0,0.2)'></span>
</pre>
</div>
<script>
function display(id, chunks) {
    let [start, end] = chunks.split(' … ');
    let dec = new TextDecoder('utf8');
    let decode = chunk => dec.decode(new Uint8Array(chunk.split(' ').filter(e => e).map(e => parseInt(e, 16))));
    document.getElementById(id).innerText = JSON.stringify(end ? `${decode(start)} […] ${decode(end)}` : `${decode(start)}`).slice(1,-1);
}
let p1 = %SUCCESSFULLY_PARSED;
let p2 = %PARTIALLY_PARSED;
let p3 = %INVALID;
if (p1 !== null) {
    document.getElementById('details').hidden=false;
    display('p1', p1);display('p2', p2);display('p3', p3);
}
</script>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_401() -> String {
    String::from(
        "\
HTTP/1.1 401 Unauthorized\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
WWW-Authenticate: %WWW_AUTHENTICATE\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>401 Unauthorized</h1>
<pre>
{
    \"status_code\": 401,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\"
}
</pre>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

/// 403 template — answered by a `RedirectPolicy::Answer` frontend whose
/// `answer_status` is 403 (sozu-proxy/sozu#1962).
fn default_403() -> String {
    String::from(
        "\
HTTP/1.1 403 Forbidden\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>403 Forbidden</h1>
<pre>
{
    \"status_code\": 403,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\"
}
</pre>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_404() -> String {
    String::from(
        "\
HTTP/1.1 404 Not Found\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>404 Not Found</h1>
<pre>
{
    \"status_code\": 404,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\"
}
</pre>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_408() -> String {
    String::from(
        "\
HTTP/1.1 408 Request Timeout\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>408 Request Timeout</h1>
<pre>
{
    \"status_code\": 408,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\"
}
</pre>
<p>Request timed out after %DURATION.</p>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_413() -> String {
    String::from(
        "\
HTTP/1.1 413 Payload Too Large\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>413 Payload Too Large</h1>
<pre>
{
    \"status_code\": 413,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\"
}
</pre>
<p>Request needed more than %CAPACITY bytes to fit. Parser stopped at phase: %PHASE. %MESSAGE</p>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_421() -> String {
    String::from(
        "\
HTTP/1.1 421 Misdirected Request\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>421 Misdirected Request</h1>
<pre>
{
    \"status_code\": 421,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\"
}
</pre>
<p>The request's authority does not match the TLS SNI negotiated for this connection. Retry on a fresh TLS connection that matches the target authority.</p>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

/// 429 template — emitted when the per-(cluster, source-IP) connection
/// limit is reached. The `Retry-After` header line uses the
/// `or-elide-header` placeholder so the engine drops the entire line
/// when `retry_after` is empty (`Some(0)` or `None`). `Retry-After: 0`
/// would invite an immediate retry that defeats the limit.
fn default_429() -> String {
    String::from(
        "\
HTTP/1.1 429 Too Many Requests\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Retry-After: %RETRY_AFTER\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>429 Too Many Requests</h1>
<pre>
{
    \"status_code\": 429,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\",
    \"cluster_id\": \"%CLUSTER_ID\"
}
</pre>
<p>The per-(cluster, source-IP) connection limit for this cluster has been reached. Slow down or retry later.</p>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

/// 500 template — answered by a `RedirectPolicy::Answer` frontend whose
/// `answer_status` is 500 (sozu-proxy/sozu#1962), for instance a route whose
/// every backend reference is invalid.
fn default_500() -> String {
    String::from(
        "\
HTTP/1.1 500 Internal Server Error\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>500 Internal Server Error</h1>
<pre>
{
    \"status_code\": 500,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\"
}
</pre>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_502() -> String {
    String::from(
        "\
HTTP/1.1 502 Bad Gateway\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>502 Bad Gateway</h1>
<pre>
{
    \"status_code\": 502,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\",
    \"cluster_id\": \"%CLUSTER_ID\",
    \"backend_id\": \"%BACKEND_ID\",
    \"parsing_phase\": \"%PHASE\",
    \"successfully_parsed\": %SUCCESSFULLY_PARSED,
    \"partially_parsed\": %PARTIALLY_PARSED,
    \"invalid\": %INVALID
}
</pre>
<p>Response could not be parsed. %MESSAGE</p>
<div id=details hidden=true>
<p>While parsing %PHASE, this was reported as invalid:</p>
<pre>
<span id=p1 style='background:rgba(0,255,0,0.2)'></span><span id=p2 style='background:rgba(255,255,0,0.2)'></span><span id=p3 style='background:rgba(255,0,0,0.2)'></span>
</pre>
</div>
<script>
function display(id, chunks) {
    let [start, end] = chunks.split(' … ');
    let dec = new TextDecoder('utf8');
    let decode = chunk => dec.decode(new Uint8Array(chunk.split(' ').filter(e => e).map(e => parseInt(e, 16))));
    document.getElementById(id).innerText = JSON.stringify(end ? `${decode(start)} […] ${decode(end)}` : `${decode(start)}`).slice(1,-1);
}
let p1 = %SUCCESSFULLY_PARSED;
let p2 = %PARTIALLY_PARSED;
let p3 = %INVALID;
if (p1 !== null) {
    document.getElementById('details').hidden=false;
    display('p1', p1);display('p2', p2);display('p3', p3);
}
</script>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_503() -> String {
    String::from(
        "\
HTTP/1.1 503 Service Unavailable\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>503 Service Unavailable</h1>
<pre>
{
    \"status_code\": 503,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\",
    \"cluster_id\": \"%CLUSTER_ID\",
    \"backend_id\": \"%BACKEND_ID\"
}
</pre>
<p>%MESSAGE</p>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_504() -> String {
    String::from(
        "\
HTTP/1.1 504 Gateway Timeout\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>504 Gateway Timeout</h1>
<pre>
{
    \"status_code\": 504,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\",
    \"cluster_id\": \"%CLUSTER_ID\",
    \"backend_id\": \"%BACKEND_ID\"
}
</pre>
<p>Response timed out after %DURATION.</p>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn default_507() -> String {
    String::from(
        "\
HTTP/1.1 507 Insufficient Storage\r
Cache-Control: no-cache\r
Content-Type: text/html; charset=utf-8\r
X-Content-Type-Options: nosniff\r
Connection: close\r
Sozu-Id: %REQUEST_ID\r
\r
<html><head><meta charset='utf-8'><head><body>
<style>pre{background:#EEE;padding:10px;border:1px solid #AAA;border-radius: 5px;}</style>
<h1>507 Insufficient Storage</h1>
<pre>
{
    \"status_code\": 507,
    \"route\": \"%ROUTE\",
    \"request_id\": \"%REQUEST_ID\",
    \"cluster_id\": \"%CLUSTER_ID\",
    \"backend_id\": \"%BACKEND_ID\"
}
</pre>
<p>Response needed more than %CAPACITY bytes to fit. Parser stopped at phase: %PHASE. %MESSAGE</p>
<footer>This is an automatic answer by Sōzu.</footer></body></html>",
    )
}

fn phase_to_vec(phase: ParsingPhaseMarker) -> Vec<u8> {
    match phase {
        ParsingPhaseMarker::StatusLine => "StatusLine",
        ParsingPhaseMarker::Headers => "Headers",
        ParsingPhaseMarker::Cookies => "Cookies",
        ParsingPhaseMarker::Body => "Body",
        ParsingPhaseMarker::Chunks => "Chunks",
        ParsingPhaseMarker::Trailers => "Trailers",
        ParsingPhaseMarker::Terminated => "Terminated",
        ParsingPhaseMarker::Error => "Error",
    }
    .into()
}

/// Flatten a legacy [`CustomHttpAnswers`] (per-status `Option<String>` fields)
/// into the new [`BTreeMap<String, String>`] shape, dropping any `None` field.
///
/// Used to reconcile state files produced by older managers (which still
/// emit `http_answers`) with the new template-engine map. The new map wins
/// on collision; this helper only fills in entries that the new map does
/// not already define.
pub fn legacy_to_map(legacy: &CustomHttpAnswers) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    macro_rules! insert {
        ($code:literal, $field:ident) => {
            if let Some(ref v) = legacy.$field {
                out.insert($code.to_owned(), v.to_owned());
            }
        };
    }
    insert!("301", answer_301);
    insert!("400", answer_400);
    insert!("401", answer_401);
    insert!("404", answer_404);
    insert!("408", answer_408);
    insert!("413", answer_413);
    insert!("421", answer_421);
    insert!("429", answer_429);
    insert!("502", answer_502);
    insert!("503", answer_503);
    insert!("504", answer_504);
    insert!("507", answer_507);
    out
}

/// Fold a legacy [`CustomHttpAnswers`] into the new map without overriding
/// existing entries. Lets the worker accept managers that still populate
/// `http_answers` while preferring the template map when both are set.
pub fn merge_legacy_into_map(answers: &mut BTreeMap<String, String>, legacy: &CustomHttpAnswers) {
    for (code, body) in legacy_to_map(legacy) {
        answers.entry(code).or_insert(body);
    }
}

impl HttpAnswers {
    /// Parse a single template body. Use the status-string variants of the
    /// canonical variable set when the name parses as a known HTTP status;
    /// otherwise fall back to the broadest variable set so user-defined
    /// templates (selected by name) still get the common variables.
    #[rustfmt::skip]
    pub fn template(name: &str, answer: &str) -> Result<Template, (String, TemplateError)> {
        let route = TemplateVariable {
            name: "ROUTE",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::Variable(0),
        };
        let request_id = TemplateVariable {
            name: "REQUEST_ID",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::Variable(0),
        };
        let cluster_id = TemplateVariable {
            name: "CLUSTER_ID",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::Variable(0),
        };
        let backend_id = TemplateVariable {
            name: "BACKEND_ID",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::Variable(0),
        };
        let duration = TemplateVariable {
            name: "DURATION",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::Variable(0),
        };
        let capacity = TemplateVariable {
            name: "CAPACITY",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::Variable(0),
        };
        let phase = TemplateVariable {
            name: "PHASE",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::Variable(0),
        };

        let location = TemplateVariable {
            name: "REDIRECT_LOCATION",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::VariableOnce(0),
        };
        let message = TemplateVariable {
            name: "MESSAGE",
            valid_in_body: true,
            valid_in_header: false,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::VariableOnce(0),
        };
        let template_name = TemplateVariable {
            name: "TEMPLATE_NAME",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::VariableOnce(0),
        };
        let www_authenticate = TemplateVariable {
            name: "WWW_AUTHENTICATE",
            valid_in_body: false,
            valid_in_header: true,
            // empty realm → drop the `WWW-Authenticate` header line entirely
            or_elide_header: true,
            literal: false,
            typ: ReplacementType::VariableOnce(0),
        };
        let retry_after = TemplateVariable {
            name: "RETRY_AFTER",
            valid_in_body: false,
            valid_in_header: true,
            // empty value → drop the `Retry-After` header line entirely.
            // `Retry-After: 0` invites an immediate retry that defeats
            // the per-(cluster, source-IP) limit, so we elide instead of
            // rendering a literal zero.
            or_elide_header: true,
            literal: false,
            typ: ReplacementType::VariableOnce(0),
        };
        let successfully_parsed = TemplateVariable {
            name: "SUCCESSFULLY_PARSED",
            valid_in_body: true,
            valid_in_header: false,
            or_elide_header: false,
            literal: true,
            typ: ReplacementType::Variable(0),
        };
        let partially_parsed = TemplateVariable {
            name: "PARTIALLY_PARSED",
            valid_in_body: true,
            valid_in_header: false,
            or_elide_header: false,
            literal: true,
            typ: ReplacementType::Variable(0),
        };
        let invalid = TemplateVariable {
            name: "INVALID",
            valid_in_body: true,
            valid_in_header: false,
            or_elide_header: false,
            literal: true,
            typ: ReplacementType::Variable(0),
        };

        match name {
            "301" => Template::new(
                Some(301),
                answer,
                &[route, request_id, location]
            ),
            "302" => Template::new(
                Some(302),
                answer,
                &[route, request_id, location]
            ),
            "303" => Template::new(
                Some(303),
                answer,
                &[route, request_id, location]
            ),
            "307" => Template::new(
                Some(307),
                answer,
                &[route, request_id, location]
            ),
            "308" => Template::new(
                Some(308),
                answer,
                &[route, request_id, location]
            ),
            "400" => Template::new(
                Some(400),
                answer,
                &[route, request_id, message, phase, successfully_parsed, partially_parsed, invalid],
            ),
            "401" => Template::new(
                Some(401),
                answer,
                &[route, request_id, www_authenticate]
            ),
            "403" => Template::new(
                Some(403),
                answer,
                &[route, request_id]
            ),
            "404" => Template::new(
                Some(404),
                answer,
                &[route, request_id]
            ),
            "408" => Template::new(
                Some(408),
                answer,
                &[route, request_id, duration]
            ),
            "413" => Template::new(
                Some(413),
                answer,
                &[route, request_id, capacity, message, phase],
            ),
            "421" => Template::new(
                Some(421),
                answer,
                &[route, request_id]
            ),
            "429" => Template::new(
                Some(429),
                answer,
                &[route, request_id, cluster_id, retry_after],
            ),
            "500" => Template::new(
                Some(500),
                answer,
                &[route, request_id]
            ),
            "502" => Template::new(
                Some(502),
                answer,
                &[route, request_id, cluster_id, backend_id, message, phase, successfully_parsed, partially_parsed, invalid],
            ),
            "503" => Template::new(
                Some(503),
                answer,
                &[route, request_id, cluster_id, backend_id, message],
            ),
            "504" => Template::new(
                Some(504),
                answer,
                &[route, request_id, cluster_id, backend_id, duration],
            ),
            "507" => Template::new(
                Some(507),
                answer,
                &[route, request_id, cluster_id, backend_id, capacity, message, phase],
            ),
            _ => Template::new(
                None,
                answer,
                &[route, request_id, cluster_id, location, template_name],
            ),
        }
        .map_err(|e| (name.to_owned(), e))
    }

    /// Compile every `(name → body)` pair into a templates map. Stops on the
    /// first parse error; the returned tuple identifies which template failed.
    pub fn templates(
        answers: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, Template>, (String, TemplateError)> {
        answers
            .iter()
            .map(|(name, answer)| {
                Self::template(name, answer).map(|template| (name.clone(), template))
            })
            .collect::<Result<_, _>>()
    }

    /// Parse every template an `Update{Http,Https}ListenerConfig` patch
    /// brings, without building a registry (sozu-proxy/sozu#1703).
    ///
    /// The worker's `update_config` runs it before its first write, and the
    /// main process runs it before `ConfigState::dispatch`
    /// (`validate_listener_request`, `crates/bin/src/command/requests.rs`), so both
    /// refuse the same patches. It reads the patch alone: the templates a
    /// listener already holds parsed when they were added, and the built-in
    /// defaults are static.
    ///
    /// It follows the merge `update_config` applies: an empty `answers` body is
    /// skipped (the worker ignores it), and a legacy `http_answers` field is
    /// skipped when the same patch's `answers` map covers its status (the map
    /// wins in `merge_listener_answers`, `crates/command/src/state.rs`). It is
    /// parsed when only the listener has an entry for its status: it replaces
    /// that entry.
    pub fn validate_patch_templates(
        legacy: Option<&CustomHttpAnswers>,
        answers: &BTreeMap<String, String>,
    ) -> Result<(), (String, TemplateError)> {
        for (name, body) in answers {
            if !body.is_empty() {
                Self::template(name, body)?;
            }
        }
        if let Some(legacy) = legacy {
            for (name, body) in legacy_to_map(legacy) {
                if answers.get(&name).is_some_and(|body| !body.is_empty()) {
                    continue;
                }
                Self::template(&name, &body)?;
            }
        }
        Ok(())
    }

    /// Build the listener-level template registry. The map can be empty —
    /// every status code referenced in [`DefaultAnswer`] gets a built-in
    /// fallback template.
    pub fn new(answers: &BTreeMap<String, String>) -> Result<Self, (String, TemplateError)> {
        type DefaultBuilder = fn() -> String;
        let mut listener_answers = Self::templates(answers)?;
        let expected_defaults: &[(&str, DefaultBuilder)] = &[
            ("301", default_301),
            ("302", default_302),
            ("303", default_303),
            ("307", default_307),
            ("308", default_308),
            ("400", default_400),
            ("401", default_401),
            ("403", default_403),
            ("404", default_404),
            ("408", default_408),
            ("413", default_413),
            ("421", default_421),
            ("429", default_429),
            ("500", default_500),
            ("502", default_502),
            ("503", default_503),
            ("504", default_504),
            ("507", default_507),
        ];
        for (name, default) in expected_defaults {
            if !listener_answers.contains_key(*name) {
                // The built-in templates are static strings shipped with
                // the crate. A parse failure here means a regression in
                // the bundled defaults — propagate the typed error so the
                // worker surfaces a `ListenerError::TemplateParse(name,
                // …)` at boot rather than panicking. Pinned by the
                // `default_templates_all_parse` regression test below.
                let template = Self::template(name, &default())?;
                listener_answers.insert(name.to_string(), template);
            }
        }
        Ok(HttpAnswers {
            fallback: Self::template("", &fallback())?,
            listener_answers,
            cluster_answers: HashMap::new(),
        })
    }

    /// Register or extend the per-cluster template overrides for `cluster_id`.
    ///
    /// New entries shadow the listener-level templates for the matching
    /// status. Existing entries with the same status are replaced. Entries
    /// already registered for the cluster but absent from `answers` are kept.
    pub fn add_cluster_answers(
        &mut self,
        cluster_id: &str,
        answers: &BTreeMap<String, String>,
    ) -> Result<(), (String, TemplateError)> {
        if answers.is_empty() {
            return Ok(());
        }
        let compiled = Self::templates(answers)?;
        self.cluster_answers
            .entry(cluster_id.into())
            .or_default()
            .extend(
                compiled
                    .into_iter()
                    .map(|(name, template)| (name, Rc::new(template))),
            );
        Ok(())
    }

    /// Make `answers` the complete set of per-cluster template overrides of
    /// `cluster_id`: statuses the cluster used to override and `answers` no
    /// longer names stop being served, and an empty `answers` drops them all.
    ///
    /// This is what an `AddCluster` upsert means, since the main process
    /// replaces the cluster as a whole. [`HttpAnswers::add_cluster_answers`]
    /// only extends, so applying an upsert through it alone would keep serving
    /// what the operator removed until `RemoveCluster`, while a worker rebuilt
    /// from the main state would serve the default.
    ///
    /// Every template is compiled before the registry changes: on an error the
    /// overrides already registered for the cluster stay exactly as they were.
    pub fn replace_cluster_answers(
        &mut self,
        cluster_id: &str,
        answers: &BTreeMap<String, String>,
    ) -> Result<(), (String, TemplateError)> {
        let compiled = Self::templates(answers)?;
        if compiled.is_empty() {
            self.remove_cluster_answers(cluster_id);
        } else {
            self.cluster_answers.insert(
                cluster_id.into(),
                compiled
                    .into_iter()
                    .map(|(name, template)| (name, Rc::new(template)))
                    .collect(),
            );
        }
        Ok(())
    }

    /// Drop every per-cluster override for `cluster_id`. Subsequent lookups
    /// fall through to the listener-level template.
    pub fn remove_cluster_answers(&mut self, cluster_id: &str) {
        self.cluster_answers.remove(cluster_id);
    }

    /// Compile a frontend-supplied 301 template on the fly and render it
    /// with the canonical `(REDIRECT_LOCATION, ROUTE, REQUEST_ID)`
    /// variable schema, returning the same `(status, keep_alive,
    /// rendered_stream)` triple as [`HttpAnswers::get`].
    ///
    /// ── Why a one-off compile path ──
    ///
    /// `HttpAnswers::get` resolves a template via the persistent lookup
    /// chain (per-cluster override → listener default → fallback). A
    /// `Frontend` may instead carry its own `redirect_template` (proto +
    /// TOML) that should override the chain for a single
    /// `RedirectPolicy::PERMANENT` request. Storing the compiled
    /// template in the persistent map would require a per-frontend key
    /// (which the map is not designed for) and would still diverge if
    /// two frontends on the same cluster carried different templates.
    /// Compiling on demand sidesteps both issues at the cost of one
    /// `Template::new` per redirected request — measurable but bounded
    /// by Frontend cardinality, since templates that compile cleanly
    /// today will compile cleanly tomorrow.
    ///
    /// Returns `None` when compilation fails. Callers MUST fall back to
    /// the regular `HttpAnswers::get` path so a late-discovered config
    /// bug never blocks the request — the rendered listener default is
    /// always preferable to a 503 / hung response.
    pub fn render_inline_301(
        answer_str: &str,
        location: Option<String>,
        request_id: String,
        route: String,
    ) -> Option<(u16, bool, DefaultAnswerStream)> {
        Self::render_inline_redirect(301, answer_str, location, request_id, route)
    }

    /// Compile + render an operator-supplied template as a 301 / 302 / 303
    /// / 307 / 308 redirect (#1009, #2010). Same shape as `render_inline_301` (which is now a
    /// thin wrapper) — the variable order is fixed `(ROUTE, REQUEST_ID,
    /// REDIRECT_LOCATION)` regardless of the redirect status.
    ///
    /// Returns `None` when compilation fails, when the supplied `code` is
    /// not a recognised redirect status, or when the parsed template's
    /// status header doesn't match the requested code (operator config bug:
    /// the answer engine downstream expects `template.status == code`).
    pub fn render_inline_redirect(
        code: u16,
        answer_str: &str,
        location: Option<String>,
        request_id: String,
        route: String,
    ) -> Option<(u16, bool, DefaultAnswerStream)> {
        // Each redirect status has its own template name in the registry
        // (`"301"`, `"302"`, `"303"`, `"307"`, `"308"`); reject anything else early so a
        // miswired call site does not silently render the wrong status.
        let name = match code {
            301 => "301",
            302 => "302",
            303 => "303",
            307 => "307",
            308 => "308",
            _ => return None,
        };
        let template = Self::template(name, answer_str).ok()?;
        // The redirect template name (`"301"` … `"308"`) pins the
        // expected status at compile time (`Template::new(Some(code), …)`), so
        // a successfully compiled template's status must equal the requested
        // redirect code. The doc comment promises callers `template.status ==
        // code`; this guards that contract against a future name/code skew.
        debug_assert_eq!(
            template.status, code,
            "inline redirect template status must match the requested redirect code"
        );
        // Variable order must match the matching `DefaultAnswer::Answer{301,302,303,307,308}`
        // arm of `HttpAnswers::get`: `(ROUTE, REQUEST_ID)` are persistent
        // `Variable` slots, `REDIRECT_LOCATION` is the once slot.
        let variables: Vec<Vec<u8>> = vec![route.into(), request_id.into()];
        let mut variables_once: Vec<Vec<u8>> = vec![location.unwrap_or_default().into()];
        let stream = template.fill(&variables, &mut variables_once);
        Some((template.status, template.keep_alive, stream))
    }

    /// Lookup + render. Returns the resolved status, the template's
    /// `keep_alive` flag (false when the template carries
    /// `Connection: close`), and the rendered Kawa stream ready to be
    /// prepared for the wire.
    pub fn get(
        &self,
        answer: DefaultAnswer,
        request_id: String,
        cluster_id: Option<&str>,
        backend_id: Option<&str>,
        route: String,
    ) -> (u16, bool, DefaultAnswerStream) {
        let variables: Vec<Vec<u8>>;
        let mut variables_once: Vec<Vec<u8>>;
        let name = match answer {
            DefaultAnswer::Answer301 { location } => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![location.into()];
                "301"
            }
            DefaultAnswer::Answer302 { location } => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![location.into()];
                "302"
            }
            DefaultAnswer::Answer303 { location } => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![location.into()];
                "303"
            }
            DefaultAnswer::Answer307 { location } => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![location.into()];
                "307"
            }
            DefaultAnswer::Answer308 { location } => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![location.into()];
                "308"
            }
            DefaultAnswer::Answer400 {
                message,
                phase,
                successfully_parsed,
                partially_parsed,
                invalid,
            } => {
                variables = vec![
                    route.into(),
                    request_id.into(),
                    phase_to_vec(phase),
                    successfully_parsed.into(),
                    partially_parsed.into(),
                    invalid.into(),
                ];
                variables_once = vec![message.into()];
                "400"
            }
            DefaultAnswer::Answer401 { www_authenticate } => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![www_authenticate.unwrap_or_default().into()];
                "401"
            }
            DefaultAnswer::Answer403 {} => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![];
                "403"
            }
            DefaultAnswer::Answer404 {} => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![];
                "404"
            }
            DefaultAnswer::Answer408 { duration } => {
                variables = vec![route.into(), request_id.into(), duration.to_string().into()];
                variables_once = vec![];
                "408"
            }
            DefaultAnswer::Answer413 {
                message,
                phase,
                capacity,
            } => {
                variables = vec![
                    route.into(),
                    request_id.into(),
                    capacity.to_string().into(),
                    phase_to_vec(phase),
                ];
                variables_once = vec![message.into()];
                "413"
            }
            DefaultAnswer::Answer421 {} => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![];
                "421"
            }
            DefaultAnswer::Answer429 { retry_after } => {
                variables = vec![
                    route.into(),
                    request_id.into(),
                    cluster_id.unwrap_or_default().into(),
                ];
                // `None` or `Some(0)` ⇒ empty, which the template engine
                // turns into a dropped `Retry-After:` line via the
                // `or_elide_header` flag on the RETRY_AFTER variable.
                let retry_after_value: Vec<u8> = match retry_after {
                    Some(v) if v > 0 => v.to_string().into(),
                    _ => Vec::new(),
                };
                variables_once = vec![retry_after_value];
                "429"
            }
            DefaultAnswer::Answer500 {} => {
                variables = vec![route.into(), request_id.into()];
                variables_once = vec![];
                "500"
            }
            DefaultAnswer::Answer502 {
                message,
                phase,
                successfully_parsed,
                partially_parsed,
                invalid,
            } => {
                variables = vec![
                    route.into(),
                    request_id.into(),
                    cluster_id.unwrap_or_default().into(),
                    backend_id.unwrap_or_default().into(),
                    phase_to_vec(phase),
                    successfully_parsed.into(),
                    partially_parsed.into(),
                    invalid.into(),
                ];
                variables_once = vec![message.into()];
                "502"
            }
            DefaultAnswer::Answer503 { message } => {
                variables = vec![
                    route.into(),
                    request_id.into(),
                    cluster_id.unwrap_or_default().into(),
                    backend_id.unwrap_or_default().into(),
                ];
                variables_once = vec![message.into()];
                "503"
            }
            DefaultAnswer::Answer504 { duration } => {
                variables = vec![
                    route.into(),
                    request_id.into(),
                    cluster_id.unwrap_or_default().into(),
                    backend_id.unwrap_or_default().into(),
                    duration.to_string().into(),
                ];
                variables_once = vec![];
                "504"
            }
            DefaultAnswer::Answer507 {
                phase,
                message,
                capacity,
            } => {
                variables = vec![
                    route.into(),
                    request_id.into(),
                    cluster_id.unwrap_or_default().into(),
                    backend_id.unwrap_or_default().into(),
                    capacity.to_string().into(),
                    phase_to_vec(phase),
                ];
                variables_once = vec![message.into()];
                "507"
            }
        };
        let template = cluster_id
            .and_then(|id| self.cluster_answers.get(id))
            .and_then(|answers| answers.get(name).map(Rc::as_ref))
            .or_else(|| self.listener_answers.get(name))
            .unwrap_or(&self.fallback);
        // Post (resolved status validity). NOT inherited from `Template::new`,
        // which deliberately validates no range: an answer compiled under an
        // unrecognised name goes through the `_ =>` arm with `status: None`
        // and may legitimately carry any code. The invariant here comes from
        // the *selection* path instead — `name` above is derived from the
        // `DefaultAnswer` variant, so the lookup chain (per-cluster → listener
        // → fallback) can only ever resolve a built-in code name ("301" …
        // "507"), each pinned by the `InvalidStatusCode` guard in
        // `Self::template`, or the bundled `fallback`. An operator's custom
        // answer is compiled into the map but is never selectable. Locked by
        // `an_unrecognised_custom_answer_may_carry_an_out_of_range_status`.
        // The returned code feeds `HttpContext::status` and the status
        // bucketer in `mux::stream::generate_access_log`.
        debug_assert!(
            (100..=999).contains(&template.status),
            "resolved answer status must be a 3-digit HTTP code, got {}",
            template.status
        );
        (
            template.status,
            template.keep_alive,
            template.fill(&variables, &mut variables_once),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use sozu_command::proto::command::CustomHttpAnswers;

    use kawa::BodySize;

    use super::{
        BodyEscape, DefaultAnswerStream, HttpAnswers, ReplacementType, Template, TemplateError,
        TemplateVariable, legacy_to_map, merge_legacy_into_map,
    };
    use crate::protocol::http::DefaultAnswer;

    /// Every bundled default template (and the fallback) must parse
    /// cleanly so `HttpAnswers::new(&BTreeMap::new())` never returns an
    /// error. This guards the previously-`expect`'d invariant in
    /// `HttpAnswers::new` and turns any future regression in a default
    /// body into a unit-test failure rather than a worker-boot panic.
    #[test]
    fn default_templates_all_parse() {
        HttpAnswers::new(&BTreeMap::new())
            .expect("every bundled default template + fallback must parse");
    }

    /// `HttpAnswers::template`'s `_ =>` arm
    /// (`crates/lib/src/protocol/kawa_h1/answers.rs`) builds an unrecognised answer
    /// name with `Template::new(None, …)`, so the `InvalidStatusCode` guard
    /// that protects every named template ("301", "302", "308", "400" … "507")
    /// never runs for it. The map `HttpAnswers::templates` iterates is
    /// `BTreeMap<String, String>` taken straight from the listener
    /// configuration and from a listener patch over the command socket, so both
    /// the key and the body are operator input arriving as a control-plane
    /// request.
    ///
    /// kawa applies no range check to a status line (`take(3)` then
    /// `str::parse::<u16>()`), so a custom answer whose body starts
    /// `HTTP/1.1 000 x` resolves to status `0` — same root cause as the status
    /// bucketer in `mux::stream::generate_access_log`, reached from the
    /// control plane instead of from a backend socket.
    ///
    /// To SEE THIS RED: restore the deleted post-condition after
    /// `resolved_status` in `Template::new`,
    /// `debug_assert!((100..=999).contains(&resolved_status), "parsed template
    /// status must be a 3-digit HTTP code, got {resolved_status}")` — this test
    /// then panics with `parsed template status must be a 3-digit HTTP code,
    /// got 0` in every debug, test, e2e and fuzz build.
    #[test]
    fn an_unrecognised_custom_answer_may_carry_an_out_of_range_status() {
        let mut answers = BTreeMap::new();
        answers.insert(
            "foo".to_owned(),
            "HTTP/1.1 000 x\r\nConnection: close\r\n\r\n".to_owned(),
        );

        let templates = HttpAnswers::templates(&answers)
            .expect("an unrecognised answer name must not fail template compilation");

        let template = templates
            .get("foo")
            .expect("the custom answer must be compiled under its own name");
        assert_eq!(
            template.status, 0,
            "the out-of-range status must be carried verbatim, not asserted away"
        );

        // …and it is compiled into the registry without ever becoming
        // selectable: `HttpAnswers::get` derives its lookup key from the
        // `DefaultAnswer` variant, so only the built-in code names ("301" …
        // "507") and the bundled fallback can be resolved. This is what keeps
        // the one remaining range post-condition downstream — `get`'s own — a
        // genuine invariant after the `Template::new` post-condition above was
        // removed. (`kawa_h1::Http::set_answer` carried a second copy until
        // the unreachable H1 session was removed, sozu#1346.)
        let registry = HttpAnswers::new(&answers)
            .expect("an unrecognised answer name must not fail registry construction");
        let (resolved_status, _keep_alive, _stream) = registry.get(
            DefaultAnswer::Answer400 {
                message: "test".to_owned(),
                phase: kawa::ParsingPhaseMarker::StatusLine,
                successfully_parsed: "0".to_owned(),
                partially_parsed: "0".to_owned(),
                invalid: "0".to_owned(),
            },
            "request-id".to_owned(),
            None,
            None,
            "GET example.com/".to_owned(),
        );
        assert_eq!(
            resolved_status, 400,
            "an unrecognised custom answer must never be selected by the answer engine"
        );
    }

    fn body_route() -> TemplateVariable {
        TemplateVariable {
            name: "ROUTE",
            valid_in_body: true,
            valid_in_header: true,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::Variable(0),
        }
    }

    fn header_realm() -> TemplateVariable {
        TemplateVariable {
            name: "WWW_AUTHENTICATE",
            valid_in_body: false,
            valid_in_header: true,
            or_elide_header: true,
            literal: false,
            typ: ReplacementType::VariableOnce(0),
        }
    }

    fn variable_once_message() -> TemplateVariable {
        TemplateVariable {
            name: "MESSAGE",
            valid_in_body: true,
            valid_in_header: false,
            or_elide_header: false,
            literal: false,
            typ: ReplacementType::VariableOnce(0),
        }
    }

    /// `Template::new` accepts a well-formed body that uses a declared
    /// variable.
    #[test]
    fn template_new_accepts_known_variable() {
        let body = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nroute=%ROUTE";
        let template =
            Template::new(Some(200), body, &[body_route()]).expect("template must compile");
        let mut empty_once: Vec<Vec<u8>> = Vec::new();
        let rendered = template.fill(&[b"hello".to_vec()], &mut empty_once);
        let buf = rendered.storage.buffer();
        assert!(
            rendered.blocks.iter().any(
                |block| matches!(block, kawa::Block::Chunk(kawa::Chunk { data })
                    if data.data(buf) == b"hello")
            ),
            "rendered body must contain the substituted ROUTE variable"
        );
    }

    /// What a filled template would send: its headers, its body, and whether
    /// its last block, and no other, ends the message.
    fn rendered(answer: &str) -> (Vec<(String, String)>, String, bool) {
        let template = Template::new(None, answer, &[]).expect("template must compile");
        let filled = template.fill(&[], &mut Vec::new());
        let buf = filled.storage.buffer();
        let text = |store: &kawa::Store| String::from_utf8_lossy(store.data(buf)).into_owned();
        let mut headers = Vec::new();
        let mut body = String::new();
        let mut ends = Vec::new();
        for (index, block) in filled.blocks.iter().enumerate() {
            match block {
                kawa::Block::Header(kawa::Pair { key, val }) => {
                    headers.push((text(key), text(val)));
                }
                kawa::Block::Chunk(kawa::Chunk { data }) => body.push_str(&text(data)),
                kawa::Block::Flags(kawa::Flags {
                    end_stream: true, ..
                }) => ends.push(index),
                _ => {}
            }
        }
        (headers, body, ends == [filled.blocks.len() - 1])
    }

    fn header(name: &str, value: &str) -> (String, String) {
        (name.to_owned(), value.to_owned())
    }

    /// kawa takes the `Host` line out of a response, and the second of two
    /// equal `Content-Length` lines, by emptying the name of the header. An
    /// operator can write either in a template, and reading that name
    /// panicked the process that compiled it.
    #[test]
    fn template_new_drops_the_lines_kawa_elides() {
        for host in ["Host: a.test\r\n", "Host: a.test\r\nHost: b.test\r\n"] {
            let answer = format!("HTTP/1.1 503 Busy\r\n{host}Connection: close\r\n\r\nbusy");
            assert_eq!(
                rendered(&answer),
                (
                    vec![header("Connection", "close")],
                    "busy".to_owned(),
                    false
                ),
                "{host:?}"
            );
        }
        let repeated = "HTTP/1.1 503 Busy\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\nbusy";
        assert_eq!(
            rendered(repeated),
            (vec![header("Content-Length", "4")], "busy".to_owned(), true)
        );
        for undelimited in [
            "HTTP/1.1 503 Busy\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\nbusy",
            "HTTP/1.1 503 Busy\r\nTransfer-Encoding: gzip\r\nContent-Length: 4\r\n\r\nbusy",
            "HTTP/1.1 503 Busy\r\nContent-Length: 4\r\nTransfer-Encoding: gzip\r\n\r\nbusy",
        ] {
            assert!(
                Template::new(None, undelimited, &[]).is_err(),
                "{undelimited:?} must be refused"
            );
        }
    }

    /// The body is sent whole, with its own length, whatever the template's
    /// `Content-Length` says: a page saved with LF line endings and the
    /// length of that file lost one byte per line, and one lengthened
    /// without its header lost what was added.
    #[test]
    fn template_content_length_never_cuts_the_body() {
        for (body, sent) in [
            ("one\ntwo\nend", "one\r\ntwo\r\nend"),
            ("one\r\ntwo\r\nend", "one\r\ntwo\r\nend"),
            ("\n\nend\n", "\r\n\r\nend\r\n"),
            ("one line", "one line"),
            ("", ""),
        ] {
            for eol in ["\n", "\r\n"] {
                for literal in [0, 1, body.len(), sent.len(), 1000] {
                    let answer =
                        format!("HTTP/1.1 503 Busy{eol}Content-Length: {literal}{eol}{eol}{body}");
                    let (headers, rendered, ended) = rendered(&answer);
                    assert_eq!(rendered, sent, "{answer:?}");
                    assert_eq!(
                        headers,
                        [header("Content-Length", &sent.len().to_string())],
                        "{answer:?}"
                    );
                    // An empty body of announced length has nothing to end it
                    // here: `ensure_default_answer_end_stream` does.
                    assert!(ended || body.is_empty(), "{answer:?}");
                }
                let closed = format!("HTTP/1.1 503 Busy{eol}Connection: close{eol}{eol}{body}");
                assert_eq!(rendered(&closed).1, sent, "{closed:?}");
            }
        }
    }

    /// A status without content keeps none, whatever follows its head.
    #[test]
    fn template_without_content_drops_its_body() {
        for status in [103, 204, 304] {
            let answer = format!("HTTP/1.1 {status} Test\r\nX-A: b\r\n\r\nignored");
            assert_eq!(
                rendered(&answer),
                (vec![header("X-A", "b")], String::new(), true),
                "{answer:?}"
            );
        }
    }

    /// Header-only variable referenced from the body must error at compile
    /// time. Exercises the `valid_in_body` guard, which is the same code
    /// path that catches an unknown `%FOOBAR` (no matching variable, but
    /// inversely: a typed mismatch).
    #[test]
    fn template_new_rejects_header_only_in_body() {
        let body = "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\nrealm=%WWW_AUTHENTICATE";
        let err = Template::new(Some(401), body, &[header_realm()])
            .expect_err("variable not allowed in body must error");
        match err {
            TemplateError::NotAllowedInBody(name) => assert_eq!(name, "WWW_AUTHENTICATE"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    /// The opposite case: what a page may only say in its body is refused in a header. The
    /// message and the octets of a request that did not parse are such text.
    ///
    /// TO SEE THIS RED: drop the `valid_in_header` check from `Template::new`, or let one
    /// of these variables in a header in `HttpAnswers::template`.
    #[test]
    fn a_page_with_body_only_text_in_a_header_is_refused() {
        for (status, variable) in [
            ("400", "MESSAGE"),
            ("400", "SUCCESSFULLY_PARSED"),
            ("400", "PARTIALLY_PARSED"),
            ("400", "INVALID"),
            ("503", "MESSAGE"),
        ] {
            let page = |header: &str, body: &str| {
                let page = format!("HTTP/1.1 {status} No\r\nX-Why: {header}\r\n\r\n{body}");
                HttpAnswers::template(status, &page)
            };
            let variable_name = format!("%{variable}");
            page("because", &variable_name).expect("the body of the page may hold it");
            match page(&variable_name, "") {
                Err((_, TemplateError::NotAllowedInHeader(name))) => assert_eq!(name, variable),
                other => panic!("{status}, {variable}: {other:?}"),
            }
        }
    }

    /// `Template::new` enforces `VariableOnce` semantics: a one-shot
    /// variable referenced twice must error at compile time.
    #[test]
    fn template_new_rejects_variable_once_reused() {
        let body = "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n%MESSAGE %MESSAGE";
        let err = Template::new(Some(503), body, &[variable_once_message()])
            .expect_err("VariableOnce reused twice must error");
        match err {
            TemplateError::AlreadyConsumed(name) => assert_eq!(name, "MESSAGE"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    /// `Template::fill` substitutes the runtime value into the body chunk.
    #[test]
    fn template_fill_substitutes_body_variable() {
        let body = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nroute=%ROUTE";
        let template = Template::new(Some(200), body, &[body_route()]).expect("template compiles");
        let mut empty_once: Vec<Vec<u8>> = Vec::new();
        let rendered = template.fill(&[b"abc".to_vec()], &mut empty_once);
        let mut concatenated = Vec::new();
        let buf = rendered.storage.buffer();
        for block in &rendered.blocks {
            if let kawa::Block::Chunk(kawa::Chunk { data }) = block {
                concatenated.extend_from_slice(data.data(buf));
            }
        }
        assert!(
            concatenated
                .windows(b"route=abc".len())
                .any(|w| w == b"route=abc"),
            "rendered body must contain the substituted variable, got {:?}",
            String::from_utf8_lossy(&concatenated),
        );
    }

    /// Adjacent body variables (`%A%B` with no literal between them) must
    /// keep `body_size` accounting consistent. Each variable's placeholder
    /// is removed from the running body size before the runtime value is
    /// added, so the post-fill total equals the substituted value bytes
    /// even when two placeholders are back-to-back. This guards against
    /// the `body_size -= variable.name.len() + 1` underflow class that
    /// would otherwise be brittle on corner cases.
    #[test]
    fn template_fill_adjacent_body_variables() {
        // Two placeholders, no literal between them, plus a literal head
        // and tail so we're sure the inter-chunk arithmetic balances.
        let body = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n[%ROUTE%ROUTE]";
        let template = Template::new(Some(200), body, &[body_route()])
            .expect("adjacent %VAR%VAR template compiles");
        let mut empty_once: Vec<Vec<u8>> = Vec::new();
        let rendered = template.fill(&[b"X".to_vec()], &mut empty_once);
        let mut concatenated = Vec::new();
        let buf = rendered.storage.buffer();
        for block in &rendered.blocks {
            if let kawa::Block::Chunk(kawa::Chunk { data }) = block {
                concatenated.extend_from_slice(data.data(buf));
            }
        }
        // Each `%ROUTE` placeholder (6 bytes + leading `%` = 7 bytes) is
        // replaced with the 1-byte runtime value. The concatenated body
        // bytes must read literally `[XX]` — proving both substitutions
        // landed and the inter-chunk arithmetic kept the chunk
        // boundaries.
        assert!(
            concatenated.windows(b"[XX]".len()).any(|w| w == b"[XX]"),
            "adjacent variables must both substitute, got {:?}",
            String::from_utf8_lossy(&concatenated),
        );
    }

    /// `or_elide_header: true` drops the surrounding header line when the
    /// substitution is empty. This is the path that makes
    /// `WWW-Authenticate: <realm>` disappear when the cluster has no realm
    /// configured.
    #[test]
    fn template_fill_elides_header_when_empty() {
        let body = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: %WWW_AUTHENTICATE\r\nConnection: close\r\n\r\n";
        let template =
            Template::new(Some(401), body, &[header_realm()]).expect("template compiles");
        // empty realm → header is elided
        let mut variables_once = vec![Vec::<u8>::new()];
        let rendered = template.fill(&[], &mut variables_once);
        let buf = rendered.storage.buffer();
        let elided = rendered.blocks.iter().any(|block| match block {
            kawa::Block::Header(pair) => pair.is_elided() && pair.val.data(buf).is_empty(),
            _ => false,
        });
        assert!(
            elided,
            "WWW-Authenticate header must be elided when realm is empty"
        );
        // Non-empty realm → header is kept with the substituted value.
        let mut variables_once = vec![b"Basic realm=\"test\"".to_vec()];
        let rendered = template.fill(&[], &mut variables_once);
        let buf = rendered.storage.buffer();
        let kept = rendered.blocks.iter().any(|block| match block {
            kawa::Block::Header(pair) => {
                !pair.is_elided() && pair.key.data(buf).eq_ignore_ascii_case(b"WWW-Authenticate")
            }
            _ => false,
        });
        assert!(
            kept,
            "WWW-Authenticate header must be kept when realm is non-empty"
        );
    }

    /// The statuses `answers` holds a per-cluster override for.
    fn cluster_statuses(answers: &HttpAnswers, cluster_id: &str) -> Vec<String> {
        answers
            .cluster_answers
            .get(cluster_id)
            .map(|overrides| overrides.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// `replace_cluster_answers` makes the given set the whole set: a status
    /// it omits stops being overridden, an empty set drops the cluster, and a
    /// set with a template that does not compile changes nothing.
    #[test]
    fn replace_cluster_answers_replaces_the_whole_set() {
        let template =
            |status: &str| format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\n\r\n");
        let both = BTreeMap::from([
            ("404".to_owned(), template("404")),
            ("503".to_owned(), template("503")),
        ]);
        let mut answers = HttpAnswers::new(&BTreeMap::new()).expect("default HttpAnswers");
        answers
            .replace_cluster_answers("c1", &both)
            .expect("both overrides compile");
        assert_eq!(cluster_statuses(&answers, "c1"), ["404", "503"]);

        let refused = BTreeMap::from([("503".to_owned(), "not a valid http response".to_owned())]);
        assert!(answers.replace_cluster_answers("c1", &refused).is_err());
        assert_eq!(
            cluster_statuses(&answers, "c1"),
            ["404", "503"],
            "a refused set must leave the registered overrides as they were"
        );

        let only_503 = BTreeMap::from([("503".to_owned(), template("503"))]);
        answers
            .replace_cluster_answers("c1", &only_503)
            .expect("the shrunk set compiles");
        assert_eq!(
            cluster_statuses(&answers, "c1"),
            ["503"],
            "a status the new set omits must stop being overridden"
        );

        answers
            .replace_cluster_answers("c1", &BTreeMap::new())
            .expect("the empty set compiles");
        assert!(
            !answers.cluster_answers.contains_key("c1"),
            "an empty set must drop the cluster's entry, not leave an empty map"
        );
    }

    /// `add_cluster_answers` followed by `get` returns the per-cluster
    /// override; `remove_cluster_answers` falls back to the listener-level
    /// template.
    #[test]
    fn cluster_overrides_listener() {
        let mut answers = HttpAnswers::new(&BTreeMap::new()).expect("default HttpAnswers");
        let custom_503 =
            "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\nfrom-cluster";
        let mut overrides = BTreeMap::new();
        overrides.insert("503".to_owned(), custom_503.to_owned());
        answers
            .add_cluster_answers("c1", &overrides)
            .expect("override compiles");

        let (status, _keep_alive, rendered) = answers.get(
            DefaultAnswer::Answer503 {
                message: String::new(),
            },
            "rid".to_owned(),
            Some("c1"),
            None,
            "/".to_owned(),
        );
        assert_eq!(status, 503);
        let buf = rendered.storage.buffer();
        let body_has_override = rendered.blocks.iter().any(|block| match block {
            kawa::Block::Chunk(kawa::Chunk { data }) => data.data(buf) == b"from-cluster",
            _ => false,
        });
        assert!(body_has_override, "cluster-level body must win");

        // Remove and check the listener-level body comes back.
        answers.remove_cluster_answers("c1");
        let (_, _, rendered) = answers.get(
            DefaultAnswer::Answer503 {
                message: String::new(),
            },
            "rid".to_owned(),
            Some("c1"),
            None,
            "/".to_owned(),
        );
        let buf = rendered.storage.buffer();
        let body_still_overridden = rendered.blocks.iter().any(|block| match block {
            kawa::Block::Chunk(kawa::Chunk { data }) => data.data(buf) == b"from-cluster",
            _ => false,
        });
        assert!(
            !body_still_overridden,
            "after remove, listener-level body must take over"
        );
    }

    /// Every status a `redirect = answer` frontend may answer with has a
    /// built-in template that renders that status (sozu-proxy/sozu#1962),
    /// and the listener's `answers` map overrides it like any other status.
    #[test]
    fn every_frontend_answer_status_has_an_overridable_template() {
        let answer_for = |status: u16| match status {
            403 => DefaultAnswer::Answer403 {},
            404 => DefaultAnswer::Answer404 {},
            500 => DefaultAnswer::Answer500 {},
            503 => DefaultAnswer::Answer503 {
                message: String::new(),
            },
            other => panic!("no frontend answer for {other}"),
        };
        let body_of = |rendered: &super::DefaultAnswerStream| {
            let buf = rendered.storage.buffer();
            rendered
                .blocks
                .iter()
                .filter_map(|block| match block {
                    kawa::Block::Chunk(kawa::Chunk { data }) => Some(data.data(buf).to_vec()),
                    _ => None,
                })
                .flatten()
                .collect::<Vec<u8>>()
        };

        let defaults = HttpAnswers::new(&BTreeMap::new()).expect("built-in templates parse");
        for status in sozu_command::config::FRONTEND_ANSWER_STATUSES {
            let answer = answer_for(status);
            assert_eq!(u16::from(&answer), status, "the variant names its status");
            let (resolved, keep_alive, rendered) =
                defaults.get(answer, "rid".to_owned(), None, None, "/".to_owned());
            assert_eq!(
                resolved, status,
                "the built-in {status} template renders {status}"
            );
            assert!(
                !keep_alive,
                "the built-in {status} template closes the connection"
            );
            assert!(
                !body_of(&rendered).windows(8).any(|w| w == b"%REQUEST"),
                "the built-in {status} template substitutes its variables"
            );
        }

        let overrides: BTreeMap<String, String> = sozu_command::config::FRONTEND_ANSWER_STATUSES
            .into_iter()
            .map(|status| {
                (
                    status.to_string(),
                    format!("HTTP/1.1 {status} Custom\r\nConnection: close\r\n\r\nfrom-listener"),
                )
            })
            .collect();
        let overridden = HttpAnswers::new(&overrides).expect("the overrides compile");
        for status in sozu_command::config::FRONTEND_ANSWER_STATUSES {
            let (resolved, _, rendered) = overridden.get(
                answer_for(status),
                "rid".to_owned(),
                None,
                None,
                "/".to_owned(),
            );
            assert_eq!(resolved, status);
            assert_eq!(
                body_of(&rendered),
                b"from-listener",
                "the listener's {status} override must win over the built-in template"
            );
        }
    }

    /// `"403"` and `"500"` became built-in names (sozu-proxy/sozu#1962), so a
    /// template stored under them must answer that status, as for every
    /// other built-in name.
    #[test]
    fn a_403_or_500_template_must_carry_its_status() {
        for (name, body) in [
            ("403", "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n"),
            (
                "500",
                "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n",
            ),
        ] {
            assert!(
                matches!(
                    HttpAnswers::template(name, body),
                    Err((_, TemplateError::InvalidStatusCode(_)))
                ),
                "a {name} template with another status must be refused"
            );
        }
    }

    /// Round-trip a legacy `CustomHttpAnswers { answer_503: ... }` through
    /// `legacy_to_map` + `HttpAnswers::new`, and verify the rendered 503
    /// carries the legacy body.
    #[test]
    fn legacy_to_map_roundtrip() {
        let legacy = CustomHttpAnswers {
            answer_503: Some(
                "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\nlegacy-503"
                    .to_owned(),
            ),
            ..Default::default()
        };
        let map = legacy_to_map(&legacy);
        assert!(map.contains_key("503"), "legacy_to_map must preserve 503");
        let answers = HttpAnswers::new(&map).expect("HttpAnswers::new accepts legacy map");
        let (status, _, rendered) = answers.get(
            DefaultAnswer::Answer503 {
                message: String::new(),
            },
            "rid".to_owned(),
            None,
            None,
            "/".to_owned(),
        );
        assert_eq!(status, 503);
        let buf = rendered.storage.buffer();
        let has_legacy = rendered.blocks.iter().any(|block| match block {
            kawa::Block::Chunk(kawa::Chunk { data }) => data.data(buf) == b"legacy-503",
            _ => false,
        });
        assert!(
            has_legacy,
            "legacy-503 body must round-trip into the new map"
        );
    }

    /// Operator-supplied templates that carry a literal `Content-Length`
    /// must compile (no `InvalidSizeInfo` rejection) AND must not emit
    /// two `Content-Length` headers on the wire — the literal value
    /// gets routed through the [`ReplacementType::ContentLength`]
    /// placeholder so the rendered response carries exactly one header,
    /// auto-recomputed from the actual body size after fill-time
    /// substitutions.
    ///
    /// Regression guard against the CI failure on
    /// `test_http_answers_replace_preserves_cluster_overrides` where
    /// the parser rejected `…\r\nContent-Length: 19\r\n\r\n<19-byte body>`
    /// with `InvalidSizeInfo(Length(19))`.
    #[test]
    fn template_new_accepts_literal_content_length() {
        let body =
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 19\r\n\r\ncluster-custom-503!";
        let template =
            Template::new(Some(503), body, &[]).expect("literal Content-Length compiles");
        let mut empty_once: Vec<Vec<u8>> = Vec::new();
        let rendered = template.fill(&[], &mut empty_once);
        let buf = rendered.storage.buffer();

        // Exactly one Content-Length header survives in the rendered
        // response. Two would be a CWE-444 / smuggling primitive.
        let cl_count = rendered
            .blocks
            .iter()
            .filter(|block| match block {
                kawa::Block::Header(pair) => {
                    !pair.is_elided() && pair.key.data(buf).eq_ignore_ascii_case(b"Content-Length")
                }
                _ => false,
            })
            .count();
        assert_eq!(
            cl_count, 1,
            "literal Content-Length must dedup to a single header"
        );
        // Body bytes survived the parse → fill round-trip.
        let has_body = rendered.blocks.iter().any(|block| match block {
            kawa::Block::Chunk(kawa::Chunk { data }) => data.data(buf) == b"cluster-custom-503!",
            _ => false,
        });
        assert!(
            has_body,
            "literal body bytes must survive into the rendered response"
        );
    }

    /// `Template::new` decides whether a template closes the frontend
    /// connection from its `Connection` lines. That field value is a
    /// comma-separated list of case-insensitive options (RFC 9110 §7.6.1), so
    /// an operator template listing `close` beside another option still
    /// closes, while an option that merely starts with `close` does not.
    ///
    /// To SEE THIS RED: in `Template::new`, compare the whole `Connection`
    /// value with `compare_no_case(val_data, b"close")` instead of calling
    /// `has_list_element`. The list-valued cases then keep the frontend
    /// alive.
    #[test]
    fn a_template_listing_the_close_option_closes_the_connection() {
        let keep_alive_of = |connection: &str| {
            let body =
                format!("HTTP/1.1 503 Service Unavailable\r\nConnection: {connection}\r\n\r\n");
            Template::new(Some(503), &body, &[])
                .expect("a header-only template compiles")
                .keep_alive
        };

        for closing in [
            "close",
            "Close",
            "keep-alive, close",
            "close, x-custom",
            " x-custom ,CLOSE ",
        ] {
            assert!(
                !keep_alive_of(closing),
                "`Connection: {closing}` lists the close option and must close"
            );
        }
        for persistent in ["closed", "keep-alive", "x-close", "clo se"] {
            assert!(
                keep_alive_of(persistent),
                "`Connection: {persistent}` does not list the close option"
            );
        }

        let lines = "HTTP/1.1 503 Service Unavailable\r\nConnection: keep-alive\r\nConnection: x-custom, close\r\n\r\n";
        let template =
            Template::new(Some(503), lines, &[]).expect("a header-only template compiles");
        assert!(
            !template.keep_alive,
            "a close option on any `Connection` line must close"
        );
    }

    /// Every built-in template, and the fallback, carries a lone
    /// `Connection: close` and so closes the frontend connection.
    #[test]
    fn every_built_in_template_closes_the_connection() {
        let answers = HttpAnswers::new(&BTreeMap::new()).expect("built-in templates parse");
        assert_eq!(answers.listener_answers.len(), 18);
        for (name, template) in &answers.listener_answers {
            assert!(
                !template.keep_alive,
                "built-in template {name} must close the connection"
            );
        }
        assert!(
            !answers.fallback.keep_alive,
            "the fallback template must close the connection"
        );
    }

    /// Templates that omit `Content-Length` must NOT have one
    /// synthesised — operators rely on the byte-for-byte shape of
    /// header-only templates (default 301 redirect, default 404, any
    /// `Connection: close` short response). Auto-injecting
    /// `Content-Length: 0` is the regression that broke
    /// `test_http_behaviors` and `test_https_redirect` in CI.
    #[test]
    fn template_new_does_not_synthesise_content_length() {
        let body = "HTTP/1.1 301 Moved Permanently\r\nLocation: https://example.com/\r\nConnection: close\r\n\r\n";
        let template = Template::new(Some(301), body, &[]).expect("header-only template compiles");
        let mut empty_once: Vec<Vec<u8>> = Vec::new();
        let rendered = template.fill(&[], &mut empty_once);
        let buf = rendered.storage.buffer();
        let cl_count = rendered
            .blocks
            .iter()
            .filter(|block| match block {
                kawa::Block::Header(pair) => {
                    !pair.is_elided() && pair.key.data(buf).eq_ignore_ascii_case(b"Content-Length")
                }
                _ => false,
            })
            .count();
        assert_eq!(
            cl_count, 0,
            "templates without Content-Length must not have one synthesised"
        );
    }

    /// `Transfer-Encoding: chunked` is the only `BodySize` shape we
    /// reject — a streaming framing makes no sense in a static
    /// template. `Length(_)` and `Empty` both compile.
    #[test]
    fn template_new_rejects_chunked_template() {
        let body =
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n";
        let err =
            Template::new(Some(200), body, &[]).expect_err("chunked template must be rejected");
        match err {
            TemplateError::InvalidSizeInfo(BodySize::Chunked) => {}
            other => panic!("expected InvalidSizeInfo(Chunked), got {other:?}"),
        }
    }

    /// `merge_legacy_into_map` does not override existing entries — the new
    /// map wins on collision (per the proto comment on field 9/12/21/38/43).
    #[test]
    fn merge_legacy_into_map_prefers_new() {
        let mut new_map = BTreeMap::new();
        new_map.insert(
            "503".to_owned(),
            "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\nfrom-new".to_owned(),
        );
        let legacy = CustomHttpAnswers {
            answer_503: Some(
                "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\nfrom-legacy"
                    .to_owned(),
            ),
            answer_404: Some(
                "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\nlegacy-404".to_owned(),
            ),
            ..Default::default()
        };
        merge_legacy_into_map(&mut new_map, &legacy);
        assert_eq!(
            new_map.get("503").map(String::as_str),
            Some("HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\nfrom-new"),
            "new map must keep its 503 even though legacy has one"
        );
        assert!(
            new_map.contains_key("404"),
            "legacy 404 must fill in when new map does not define one"
        );
    }

    /// The body of a rendered answer.
    fn body_of(rendered: &DefaultAnswerStream) -> String {
        let buf = rendered.storage.buffer();
        let mut body = Vec::new();
        for block in &rendered.blocks {
            if let kawa::Block::Chunk(kawa::Chunk { data }) = block {
                body.extend_from_slice(data.data(buf));
            }
        }
        String::from_utf8(body).expect("the body is UTF-8")
    }

    /// The values of the header `name` in a rendered answer, elided lines left out.
    fn headers_of(rendered: &DefaultAnswerStream, name: &str) -> Vec<String> {
        let buf = rendered.storage.buffer();
        rendered
            .blocks
            .iter()
            .filter_map(|block| match block {
                kawa::Block::Header(pair)
                    if !pair.is_elided()
                        && pair.key.data(buf).eq_ignore_ascii_case(name.as_bytes()) =>
                {
                    Some(String::from_utf8_lossy(pair.val.data(buf)).into_owned())
                }
                _ => None,
            })
            .collect()
    }

    /// What a client can put in a request target, and what must not reach a page as is.
    const HOSTILE_ROUTE: &str = "GET h/<script>alert('x')</script>?a=1&b=\"2\"";

    /// A body a browser renders as markup never receives the client's bytes as markup,
    /// whether the template says it is HTML, says it is XML, or says nothing. The
    /// template's `Content-Length`, 13 for its literal body, is rewritten to count the
    /// escaped bytes.
    ///
    /// TO SEE THIS RED: in `Template::fill`, substitute `&variables[var_index]` without
    /// `replacement.escape.apply`. The body then carries `<script>alert('x')</script>`.
    #[test]
    fn a_markup_body_escapes_the_bytes_the_client_chose() {
        for content_type in [
            "",
            "Content-Type: text/html; charset=utf-8\r\n",
            "content-type:   TEXT/HTML\r\n",
            "Content-Type: application/xhtml+xml\r\n",
            "Content-Type: image/svg+xml\r\n",
            "Content-Type: text/xml\r\n",
        ] {
            let answer = format!(
                "HTTP/1.1 404 Not Found\r\n{content_type}Content-Length: 13\r\n\r\n<p>%ROUTE</p>"
            );
            let template =
                Template::new(Some(404), &answer, &[body_route()]).expect("template compiles");
            let rendered = template.fill(&[HOSTILE_ROUTE.as_bytes().to_vec()], &mut []);
            let body = body_of(&rendered);
            assert_eq!(
                body,
                "<p>GET h/&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;?a=1&amp;b=&quot;2&quot;</p>",
                "with {content_type:?}"
            );
            assert_eq!(
                headers_of(&rendered, "Content-Length"),
                [body.len().to_string()],
                "the length must count the escaped bytes, with {content_type:?}"
            );
            assert_eq!(rendered.body_size, BodySize::Length(body.len()));
        }
    }

    /// A JSON body receives the value as the inside of a string: a quote or a backslash
    /// from the client cannot end the string, and the result is inert if a browser
    /// renders it as markup anyway.
    ///
    /// TO SEE THIS RED: in `BodyEscape::of_media_type`, answer `BodyEscape::Markup` for
    /// `application/json`. The body then carries `&quot;` where JSON wants `\"`.
    #[test]
    fn a_json_body_escapes_the_value_as_a_string() {
        for content_type in [
            "application/json",
            "Application/JSON; charset=utf-8",
            "application/problem+json",
        ] {
            let answer = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: {content_type}\r\n\r\n{{\"route\":\"%ROUTE\"}}"
            );
            let template =
                Template::new(Some(404), &answer, &[body_route()]).expect("template compiles");
            let route = b"GET h/a\"b\\c<d>&e\x01\n".to_vec();
            let rendered = template.fill(&[route], &mut []);
            assert_eq!(
                body_of(&rendered),
                r#"{"route":"GET h/a\"b\\c\u003cd\u003e\u0026e\u0001\u000a"}"#,
                "with {content_type:?}"
            );
        }
    }

    /// Any other media type is not a document a browser renders as markup: the value
    /// is substituted as it is, as it always was.
    ///
    /// TO SEE THIS RED: in `BodyEscape::of_media_type`, answer `BodyEscape::Markup` in
    /// the last branch. The `text/plain` body then reads `route=GET h/&lt;script&gt;…`.
    #[test]
    fn any_other_media_type_keeps_the_value_as_it_is() {
        for content_type in [
            "text/plain",
            "text/plain; charset=utf-8",
            "application/octet-stream",
        ] {
            let answer = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: {content_type}\r\n\r\nroute=%ROUTE"
            );
            let template =
                Template::new(Some(404), &answer, &[body_route()]).expect("template compiles");
            let rendered = template.fill(&[HOSTILE_ROUTE.as_bytes().to_vec()], &mut []);
            assert_eq!(
                body_of(&rendered),
                format!("route={HOSTILE_ROUTE}"),
                "with {content_type:?}"
            );
        }
    }

    /// `Content-Type` lines that disagree leave the reader of the answer to choose: the
    /// body is escaped as markup, which is what a browser needs if it renders it.
    ///
    /// TO SEE THIS RED: in `Template::new`, let the last `Content-Type` line win
    /// (`Some(previous) if previous != declared => declared`). The first body is then
    /// escaped as JSON, `\u003ca\u003e`.
    #[test]
    fn content_type_lines_that_disagree_escape_as_markup() {
        let answer = "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\n\
                      Content-Type: application/json\r\n\r\n%ROUTE";
        let template =
            Template::new(Some(404), answer, &[body_route()]).expect("template compiles");
        let rendered = template.fill(&[b"<a>".to_vec()], &mut []);
        assert_eq!(body_of(&rendered), "&lt;a&gt;");

        // Lines that agree keep their escaping.
        let answer = "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\n\
                      Content-Type: text/plain; charset=utf-8\r\n\r\n%ROUTE";
        let template =
            Template::new(Some(404), answer, &[body_route()]).expect("template compiles");
        let rendered = template.fill(&[b"<a>".to_vec()], &mut []);
        assert_eq!(body_of(&rendered), "<a>");
    }

    /// The escaping is the body's. The same variable in a header of the same template
    /// is substituted as it is.
    ///
    /// TO SEE THIS RED: in `Template::new`, record `BodyEscape::Markup` for a header
    /// replacement. The `debug_assert_eq!` of the header loop in `Template::fill` then
    /// fails with "a header replacement must not carry a body escaping", here and in
    /// five other tests of this module.
    #[test]
    fn a_header_value_is_not_escaped() {
        let answer = "HTTP/1.1 404 Not Found\r\nX-Route: %ROUTE\r\n\r\n%ROUTE";
        let template =
            Template::new(Some(404), answer, &[body_route()]).expect("template compiles");
        let rendered = template.fill(&[b"GET h/<a>&".to_vec()], &mut []);
        assert_eq!(headers_of(&rendered, "X-Route"), ["GET h/<a>&"]);
        assert_eq!(body_of(&rendered), "GET h/&lt;a&gt;&amp;");
    }

    /// A value with nothing to escape is not copied.
    ///
    /// TO SEE THIS RED: in `BodyEscape::apply`, return `Cow::Owned(value.to_vec())`
    /// where no byte needs escaping. The first `matches!` then fails.
    #[test]
    fn a_value_with_nothing_to_escape_is_borrowed() {
        for escape in [BodyEscape::Markup, BodyEscape::Json, BodyEscape::Verbatim] {
            assert!(matches!(
                escape.apply(b"GET example.com/a/b?c=d"),
                std::borrow::Cow::Borrowed(_)
            ));
        }
        assert!(matches!(
            BodyEscape::Verbatim.apply(HOSTILE_ROUTE.as_bytes()),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(matches!(
            BodyEscape::Markup.apply(b"a&b"),
            std::borrow::Cow::Owned(_)
        ));
    }

    /// The built-in 303 and 307 (#2010) carry their own status and the
    /// `Location`, and a listener page replaces each of them.
    #[test]
    fn see_other_and_temporary_redirect_have_their_own_page() {
        let location = "https://example.com/next";
        let built_in = HttpAnswers::new(&BTreeMap::new()).expect("built-in templates parse");
        for (code, answer) in [
            (
                303,
                DefaultAnswer::Answer303 {
                    location: location.to_owned(),
                },
            ),
            (
                307,
                DefaultAnswer::Answer307 {
                    location: location.to_owned(),
                },
            ),
        ] {
            assert_eq!(u16::from(&answer), code);
            let get = |answers: &HttpAnswers| {
                answers.get(
                    answer.clone(),
                    "01M2WV005MHC6FDKVS19000JFY".to_owned(),
                    None,
                    None,
                    "POST example.com/".to_owned(),
                )
            };
            let (status, keep_alive, rendered) = get(&built_in);
            assert_eq!(status, code);
            assert!(!keep_alive, "the built-in {code} closes the connection");
            assert_eq!(headers_of(&rendered, "Location"), [location]);
            assert_eq!(body_of(&rendered), "", "the built-in {code} has no body");

            let page = format!(
                "HTTP/1.1 {code} Elsewhere\r\nLocation: %REDIRECT_LOCATION\r\nContent-Length: 5\r\n\r\nmoved"
            );
            let custom = HttpAnswers::new(&BTreeMap::from([(code.to_string(), page)]))
                .expect("the page of the listener compiles");
            let (status, _, rendered) = get(&custom);
            assert_eq!(status, code);
            assert_eq!(headers_of(&rendered, "Location"), [location]);
            assert_eq!(body_of(&rendered), "moved");
        }
    }

    /// Every answer Sōzu can select, and the fallback page, rendered from the built-in
    /// templates with markup in every value a request or the configuration can supply:
    /// no page carries that markup, every page says it is HTML and forbids sniffing,
    /// and the values that are literals for the page's script are still literals.
    ///
    /// TO SEE THIS RED: mark `ROUTE` as `literal: true` in `HttpAnswers::template`, and
    /// the first page rendered, the 400, fails with "the 400 page carries markup from a
    /// value". Or remove the `Content-Type` line of one built-in template, `fallback`
    /// among them: that page fails with "must say what it is".
    #[test]
    fn no_built_in_page_carries_markup_from_a_request() {
        const MARKUP: &str = "<i>pwn</i>";
        let hostile = || format!("x{MARKUP}&\"'");
        // What every page must hold, whichever template rendered it.
        let check_page = |page: &str, rendered: &DefaultAnswerStream| {
            let body = body_of(rendered);
            assert!(
                !body.contains(MARKUP),
                "the {page} page carries markup from a value: {body}"
            );
            assert!(
                body.contains("GET h/x&lt;i&gt;pwn&lt;/i&gt;&amp;&quot;&#39;"),
                "the {page} page must show the route, escaped: {body}"
            );
            assert_eq!(
                headers_of(rendered, "Content-Type"),
                ["text/html; charset=utf-8"],
                "the {page} page must say what it is"
            );
            assert_eq!(
                headers_of(rendered, "X-Content-Type-Options"),
                ["nosniff"],
                "the {page} page must forbid sniffing"
            );
        };
        let phase = kawa::ParsingPhaseMarker::Headers;
        let answers = HttpAnswers::new(&BTreeMap::new()).expect("built-in templates parse");
        let all = [
            DefaultAnswer::Answer301 {
                location: hostile(),
            },
            DefaultAnswer::Answer302 {
                location: hostile(),
            },
            DefaultAnswer::Answer303 {
                location: hostile(),
            },
            DefaultAnswer::Answer307 {
                location: hostile(),
            },
            DefaultAnswer::Answer308 {
                location: hostile(),
            },
            DefaultAnswer::Answer400 {
                message: hostile(),
                phase,
                successfully_parsed: "\"47 45 54\"".to_owned(),
                partially_parsed: "null".to_owned(),
                invalid: "null".to_owned(),
            },
            DefaultAnswer::Answer401 {
                www_authenticate: Some("Basic realm=\"x\"".to_owned()),
            },
            DefaultAnswer::Answer403 {},
            DefaultAnswer::Answer404 {},
            DefaultAnswer::Answer408 {
                duration: hostile(),
            },
            DefaultAnswer::Answer413 {
                message: hostile(),
                phase,
                capacity: 1,
            },
            DefaultAnswer::Answer421 {},
            DefaultAnswer::Answer429 {
                retry_after: Some(1),
            },
            DefaultAnswer::Answer500 {},
            DefaultAnswer::Answer502 {
                message: hostile(),
                phase,
                successfully_parsed: "\"47 45 54\"".to_owned(),
                partially_parsed: "null".to_owned(),
                invalid: "null".to_owned(),
            },
            DefaultAnswer::Answer503 { message: hostile() },
            DefaultAnswer::Answer504 {
                duration: hostile(),
            },
            DefaultAnswer::Answer507 {
                phase,
                message: hostile(),
                capacity: 1,
            },
        ];

        // A new built-in page that is not in the list above fails here.
        let listed: BTreeSet<String> = all.iter().map(|a| u16::from(a).to_string()).collect();
        let built_in: BTreeSet<String> = answers.listener_answers.keys().cloned().collect();
        assert_eq!(listed, built_in, "every built-in page must be rendered");

        let mut pages = 0;
        for answer in all {
            let literals = matches!(
                answer,
                DefaultAnswer::Answer400 { .. } | DefaultAnswer::Answer502 { .. }
            );
            let (status, _, rendered) = answers.get(
                answer,
                "01M2WV005MHC6FDKVS19000JFY".to_owned(),
                Some(&hostile()),
                Some(&hostile()),
                format!("GET h/{}", hostile()),
            );
            let body = body_of(&rendered);
            if body.is_empty() {
                assert!(
                    matches!(status, 301 | 302 | 303 | 307 | 308),
                    "{status} has no body"
                );
                continue;
            }
            pages += 1;
            check_page(&status.to_string(), &rendered);
            if literals {
                assert!(
                    body.contains("let p1 = \"47 45 54\";"),
                    "the {status} page must keep the literal its script reads: {body}"
                );
            }
        }
        assert_eq!(
            pages, 13,
            "every answer with a page must have been rendered"
        );

        // The fallback page answers for a template that could not be found. No
        // `DefaultAnswer` selects it while every built-in name has its template, so
        // it is rendered directly, with the values `HttpAnswers::template` gives it:
        // route, request and cluster, then location and template name.
        let rendered = answers.fallback.fill(
            &[
                format!("GET h/{}", hostile()).into_bytes(),
                b"01M2WV005MHC6FDKVS19000JFY".to_vec(),
                hostile().into_bytes(),
            ],
            &mut [hostile().into_bytes(), hostile().into_bytes()],
        );
        check_page("fallback", &rendered);
    }
}
