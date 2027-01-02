//! Per-client command-socket session state.
//!
//! Tracks every connected CLI/`sozu` command-socket client (pid, comm,
//! authenticated peer credentials) and the in-flight requests waiting on
//! worker responses. Owns the PID-reuse-guarded `peer_comm` snapshot used
//! by the audit envelope so reused PIDs cannot impersonate another
//! command source. Long-form lifecycle: `crates/bin/src/command/LIFECYCLE.md`.
//!
//! The sessions run over any [`ChannelStream`]: a Unix socket in the main
//! process, a stream in memory in a simulation.

use std::{
    collections::VecDeque,
    fmt::Debug,
    io,
    ops::Deref,
    os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd},
    sync::Arc,
    time::SystemTime,
};

use libc::pid_t;
use mio::{Interest, Registry, Token, event::Source, net::UnixStream as MioUnixStream};
use prost::Message;
use rusty_ulid::Ulid;
use serde::{Deserialize, Serialize};
use sozu_command_lib::{
    channel::{
        Channel, ChannelError, ChannelSnapshot, ChannelSnapshotError, ChannelStream, PausedChannel,
        delimiter_size,
    },
    proto::command::{
        Request, Response, ResponseContent, ResponseStatus, RunState, WorkerInfo, WorkerRequest,
        WorkerResponse,
    },
    ready::Ready,
    scm_socket::{Listeners, ScmSocket, ScmSocketError},
};

use crate::command::{
    paths::Peer,
    server::{ClientId, MessageClient, PeerCred, WorkerId},
    tasks::RequestId,
    upgrade::LegacySerializedWorkerSession,
};

const SESSION_SNAPSHOT_VERSION: u16 = 1;

#[derive(thiserror::Error, Debug)]
pub enum SessionSnapshotError {
    #[error(
        "unsupported {session} session snapshot version {version}; supported version is {supported}"
    )]
    UnsupportedVersion {
        session: &'static str,
        version: u16,
        supported: u16,
    },
    #[error(transparent)]
    Channel(#[from] ChannelSnapshotError),
    #[error("could not validate received SCM descriptor {fd}: {error}")]
    ValidateScmDescriptor { fd: RawFd, error: String },
    #[error("could not validate legacy worker channel descriptor {fd}: {error}")]
    ValidateLegacyChannelDescriptor { fd: RawFd, error: String },
    #[error("legacy worker channel descriptor {0} is blocking")]
    BlockingLegacyChannelDescriptor(RawFd),
    #[error("legacy worker SCM descriptor {0} is nonblocking")]
    NonblockingLegacyScmDescriptor(RawFd),
    #[error("could not activate received SCM descriptor after commit: {0}")]
    ActivateScmDescriptor(#[source] ScmSocketError),
}

/// Serializable state needed to continue one command client after main upgrade.
///
/// Fields stay private so the only construction path captures a coherent live
/// session. The source descriptor is manifest metadata; the Hub supplies the
/// effective descriptor after fork/exec inheritance or explicit duplication.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientSessionSnapshot {
    version: u16,
    channel_fd: RawFd,
    channel: ChannelSnapshot,
    id: ClientId,
    session_ulid: Ulid,
    token: usize,
    actor_uid: Option<u32>,
    actor_gid: Option<u32>,
    actor_pid: Option<i32>,
    actor_comm: Option<String>,
    actor_user: Option<String>,
    socket_path: String,
    connect_ts: SystemTime,
    requires_post_commit_tick: bool,
}

impl ClientSessionSnapshot {
    /// Descriptor number in the sending process, for the transfer manifest.
    pub fn channel_fd(&self) -> RawFd {
        self.channel_fd
    }

    pub fn buffered_bytes(&self) -> usize {
        self.channel.buffered_bytes()
    }
}

/// Restored client state that is safe to register during PREPARED.
///
/// The active [`ClientSession`] remains inaccessible until `resume`, so this
/// wrapper cannot read, write, or consume its userspace buffers before COMMIT.
pub struct PausedClientSession<S: ChannelStream = MioUnixStream> {
    channel: PausedChannel<Response, Request, S>,
    identity: ClientIdentity,
    token: Token,
    requires_post_commit_tick: bool,
}

impl<S: ChannelStream> PausedClientSession<S> {
    pub fn id(&self) -> ClientId {
        self.identity.id
    }

    pub fn token(&self) -> Token {
        self.token
    }

    /// Command channel descriptor owned by this paused wrapper.
    pub fn channel_fd(&self) -> RawFd {
        self.channel.fd()
    }

    /// Whether the Hub must schedule this session once immediately after COMMIT.
    pub fn requires_post_commit_tick(&self) -> bool {
        self.requires_post_commit_tick
    }

    /// Validate mio registration during PREPARED without performing I/O.
    pub fn register(&mut self, registry: &Registry) -> io::Result<()>
    where
        S: Source,
    {
        self.channel.register(
            registry,
            self.token,
            Interest::READABLE | Interest::WRITABLE,
        )
    }

    /// Expose the active session only after the Hub commits the handoff.
    pub fn resume(self) -> ClientSession<S> {
        ClientSession {
            channel: self.channel.resume(),
            identity: self.identity,
            token: self.token,
            deferred_responses: VecDeque::new(),
            deferred_response_bytes: 0,
            read_again: false,
        }
    }
}

/// Who a client is, apart from its connection: what a line of the audit trail
/// says of the author of an order.
///
/// The task of an order keeps a copy. The order goes on when its client
/// leaves, and the line that says how it ended still names them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientIdentity {
    pub id: ClientId,
    /// Per-connection ULID generated at accept time. Unlike `id` (a monotonic
    /// accept counter), this survives as a grep-correlation key across every
    /// audit log line a sozu CLI invocation produces.
    pub session_ulid: Ulid,
    /// UID of the peer process on the unix socket, captured via `SO_PEERCRED`
    /// at accept time. `None` if the peer credentials could not be read
    /// (e.g. non-Linux build or the syscall failed).
    pub actor_uid: Option<u32>,
    /// GID of the peer process (same `SO_PEERCRED` read). `None` on error /
    /// unsupported platforms.
    pub actor_gid: Option<u32>,
    /// PID of the peer process (same `SO_PEERCRED` read). Rendered in the
    /// audit line so operators can correlate with `journalctl _PID=<pid>`
    /// and `/proc/<pid>`. Note PIDs can be reused — combine with the
    /// per-session ULID for stronger correlation.
    pub actor_pid: Option<i32>,
    /// `/proc/<pid>/comm` at accept time (up to 15 chars per kernel spec).
    /// Useful for distinguishing the `sozu` command-socket client from ad-hoc shells that share a
    /// UID. Cached at accept — never re-read.
    pub actor_comm: Option<String>,
    /// `getpwuid_r(actor_uid)` at accept time. Renders as the POSIX account
    /// name (e.g. `florentin`) in the audit line — more readable than a
    /// bare UID for SOC review. `None` when `actor_uid` is missing or NSS
    /// lookup fails.
    pub actor_user: Option<String>,
    /// Path of the command socket this client connected through, shared as
    /// an `Arc<str>` across every session accepted on the same listener.
    /// Lets multi-instance sozu deployments disambiguate audit lines that
    /// share a SIEM sink.
    pub socket_path: Arc<str>,
    /// Wall-clock time of `accept(2)` for this client connection. Rendered
    /// as RFC 3339 UTC in the audit line so SOC tooling can window
    /// per-session activity (e.g. "all verbs from connections that opened
    /// in the 30s before the incident"). Stored as `SystemTime` so it
    /// survives across the formatting boundary.
    pub connect_ts: SystemTime,
}

impl ClientIdentity {
    /// Render the captured peer UID for audit logs. Returns the literal
    /// `"unknown"` when the value is missing so log lines stay structured.
    pub fn actor_uid_display(&self) -> String {
        display_or_unknown(self.actor_uid)
    }

    /// Render the captured peer GID. `"unknown"` when absent.
    pub fn actor_gid_display(&self) -> String {
        display_or_unknown(self.actor_gid)
    }

    /// Render the captured peer PID. `"unknown"` when absent.
    pub fn actor_pid_display(&self) -> String {
        display_or_unknown(self.actor_pid)
    }

    /// Render the connection-accept timestamp as an RFC 3339 UTC string,
    /// computed via the std-only `crate::command::requests::rfc3339_utc`
    /// helper. Caller is `audit_log_context!`.
    pub fn connect_ts_display(&self) -> String {
        crate::command::requests::rfc3339_utc(self.connect_ts)
    }

    /// Render the captured `/proc/<pid>/comm` string for audit output,
    /// through [`display_sanitized_kv_or_unknown`]: the peer chooses these
    /// bytes. `"unknown"` when absent.
    pub fn actor_comm_display(&self) -> String {
        display_sanitized_kv_or_unknown(self.actor_comm.as_deref())
    }

    /// Render the resolved POSIX account name (`getpwuid_r(uid)`),
    /// sanitized for audit output. `"unknown"` when absent.
    pub fn actor_user_display(&self) -> String {
        display_sanitized_or_unknown(self.actor_user.as_deref())
    }
}

/// Track a client from start to finish
#[derive(Debug)]
pub struct ClientSession<S: ChannelStream = MioUnixStream> {
    pub channel: Channel<Response, Request, S>,
    /// Who is at the other end, read once when the connection was accepted.
    pub identity: ClientIdentity,
    pub token: Token,
    /// Responses behind the channel's back buffer, in delivery order. Adjacent
    /// identical responses share one allocation and carry a repeat count.
    /// Main upgrade waits until these responses have entered the back buffer.
    deferred_responses: VecDeque<(Response, usize)>,
    deferred_response_bytes: usize,
    /// A successful read can leave work in userspace without a new mio edge.
    read_again: bool,
}

impl<S: ChannelStream> Deref for ClientSession<S> {
    type Target = ClientIdentity;

    fn deref(&self) -> &Self::Target {
        &self.identity
    }
}

/// The return type of the ready method
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ClientResult {
    NothingToDo,
    NewRequest(Request),
    CloseSession,
}

enum ResponseWrite {
    Queued,
    Backpressured,
    Fatal,
}

impl<S: ChannelStream> ClientSession<S> {
    pub fn new(
        mut channel: Channel<Response, Request, S>,
        id: ClientId,
        token: Token,
        peer_cred: PeerCred,
        actor_comm: Option<String>,
        actor_user: Option<String>,
        socket_path: Arc<str>,
    ) -> Self {
        channel.interest = Ready::READABLE | Ready::ERROR | Ready::HUP;
        Self {
            channel,
            identity: ClientIdentity {
                id,
                session_ulid: Ulid::generate(),
                actor_uid: peer_cred.uid,
                actor_gid: peer_cred.gid,
                actor_pid: peer_cred.pid,
                actor_comm,
                actor_user,
                socket_path,
                connect_ts: SystemTime::now(),
            },
            token,
            deferred_responses: VecDeque::new(),
            deferred_response_bytes: 0,
            read_again: false,
        }
    }

    /// Capture this session without changing descriptor flags or performing I/O.
    /// The Hub checks that all replies have reached the channel before capture.
    pub fn snapshot(&self) -> ClientSessionSnapshot {
        debug_assert!(!self.has_deferred_responses());
        ClientSessionSnapshot {
            version: SESSION_SNAPSHOT_VERSION,
            channel_fd: self.channel.fd(),
            channel: self.channel.snapshot(),
            id: self.id,
            session_ulid: self.session_ulid,
            token: self.token.0,
            actor_uid: self.actor_uid,
            actor_gid: self.actor_gid,
            actor_pid: self.actor_pid,
            actor_comm: self.actor_comm.clone(),
            actor_user: self.actor_user.clone(),
            socket_path: self.socket_path.to_string(),
            connect_ts: self.connect_ts,
            requires_post_commit_tick: self.channel.front_buf.available_data() > 0
                || self.channel.back_buf.available_data() > 0
                || self.wants_to_tick(),
        }
    }

    /// Preserve the stop status even when the detailed message cannot fit.
    /// Use the encoded size so the ceiling covers both protobuf and framing.
    pub(super) fn queue_stop_response(
        &mut self,
        status: ResponseStatus,
        message: &str,
        fallback: &str,
        count: usize,
    ) {
        let mut response = Response {
            status: status.into(),
            message: message.to_owned(),
            content: None,
        };
        let max = self.channel.max_buffer_size();
        if response.encoded_len() + delimiter_size() > max {
            response.message = fallback.to_owned();
            if response.encoded_len() + delimiter_size() > max {
                response.message.clear();
            }
        }
        self.queue_response(response, count);
    }

    /// Append after all earlier responses. The back buffer is the fast path.
    /// The overflow budget holds the equivalent of two full frames, charging
    /// identical consecutive replies once so a shared stop can finish in order.
    ///
    /// No channel can carry a response longer than its ceiling
    /// (`max_command_buffer_size`): the client is told so with a failure in its
    /// place, as a worker does with its own. One that is no answer yet is dropped.
    pub(super) fn queue_response(&mut self, mut response: Response, mut count: usize) -> bool {
        debug_assert!(count > 0);
        if self.channel.readiness.is_error() || self.channel.readiness.is_hup() {
            return false;
        }
        let frame_len = response.encoded_len() + delimiter_size();
        let max = self.channel.max_buffer_size();
        if frame_len > max {
            error!(
                "Dropping a response to client {}: its {} bytes exceed the {} bytes the command \
                 channel can carry (max_command_buffer_size)",
                self.id, frame_len, max
            );
            if response.status() == ResponseStatus::Processing {
                return true;
            }
            let message = format!(
                "the response of {frame_len} bytes exceeds the {max} bytes the command channel \
                 can carry (max_command_buffer_size)"
            );
            response = Response::new(ResponseStatus::Failure, message, None);
        }
        if self.deferred_responses.is_empty() {
            match self.write_responses(&response, &mut count) {
                ResponseWrite::Queued => return true,
                ResponseWrite::Fatal => return false,
                ResponseWrite::Backpressured => {}
            }
        }

        let frame_len = response.encoded_len() + delimiter_size();
        if frame_len > max {
            error!(
                "could not queue response for client {}: {}-byte frame exceeds {}-byte ceiling",
                self.id, frame_len, max
            );
            self.channel.readiness = Ready::ERROR;
            return false;
        }
        if let Some((last, pending)) = self.deferred_responses.back_mut()
            && *last == response
        {
            let Some(total) = pending.checked_add(count) else {
                error!("deferred response count exhausted for client {}", self.id);
                self.channel.readiness = Ready::ERROR;
                return false;
            };
            *pending = total;
        } else if let Some(total) = self
            .deferred_response_bytes
            .checked_add(frame_len)
            .filter(|&total| total <= max.saturating_mul(2))
        {
            self.deferred_responses.push_back((response, count));
            self.deferred_response_bytes = total;
        } else {
            error!("deferred response buffer exhausted for client {}", self.id);
            self.channel.readiness = Ready::ERROR;
            return false;
        }
        debug_assert!(self.channel.back_buf.available_data() > 0);
        debug_assert!(self.channel.interest.is_writable());
        true
    }

    fn write_responses(&mut self, response: &Response, count: &mut usize) -> ResponseWrite {
        while *count > 0 {
            match self.channel.write_message(response) {
                Ok(()) => {
                    debug_assert!(self.channel.interest.is_writable());
                    *count -= 1;
                }
                Err(error) if is_transient_overflow(&error) => {
                    return ResponseWrite::Backpressured;
                }
                Err(error) => {
                    error!("could not queue response for client {}: {}", self.id, error);
                    self.channel.readiness = Ready::ERROR;
                    return ResponseWrite::Fatal;
                }
            }
        }
        ResponseWrite::Queued
    }

    fn fill_deferred_responses(&mut self) {
        while let Some((response, mut count)) = self.deferred_responses.pop_front() {
            match self.write_responses(&response, &mut count) {
                ResponseWrite::Queued => {
                    self.deferred_response_bytes -= response.encoded_len() + delimiter_size();
                }
                ResponseWrite::Backpressured => {
                    debug_assert!(self.channel.back_buf.available_data() > 0);
                    self.deferred_responses.push_front((response, count));
                    return;
                }
                ResponseWrite::Fatal => {
                    self.deferred_responses.clear();
                    self.deferred_response_bytes = 0;
                    return;
                }
            }
        }
        debug_assert_eq!(self.deferred_response_bytes, 0);
    }

    pub fn has_deferred_responses(&self) -> bool {
        !self.deferred_responses.is_empty()
    }

    pub(super) fn has_unflushed_responses(&self) -> bool {
        self.channel.back_buf.available_data() > 0 || self.has_deferred_responses()
    }

    /// Rebuild a client around the descriptor received by the new main.
    ///
    /// The descriptor remains paused after its flags and trusted receiver
    /// limits are validated by `Channel::restore_paused`.
    pub fn restore_paused(
        sock: S,
        snapshot: ClientSessionSnapshot,
        expected_initial_buffer_size: usize,
        expected_max_buffer_size: usize,
    ) -> Result<PausedClientSession<S>, SessionSnapshotError> {
        if snapshot.version != SESSION_SNAPSHOT_VERSION {
            return Err(SessionSnapshotError::UnsupportedVersion {
                session: "client",
                version: snapshot.version,
                supported: SESSION_SNAPSHOT_VERSION,
            });
        }

        let channel = Channel::restore_paused(
            sock,
            snapshot.channel,
            expected_initial_buffer_size,
            expected_max_buffer_size,
        )?;

        Ok(PausedClientSession {
            channel,
            identity: ClientIdentity {
                id: snapshot.id,
                session_ulid: snapshot.session_ulid,
                actor_uid: snapshot.actor_uid,
                actor_gid: snapshot.actor_gid,
                actor_pid: snapshot.actor_pid,
                actor_comm: snapshot.actor_comm,
                actor_user: snapshot.actor_user,
                socket_path: Arc::from(snapshot.socket_path),
                connect_ts: snapshot.connect_ts,
            },
            token: Token(snapshot.token),
            requires_post_commit_tick: snapshot.requires_post_commit_tick,
        })
    }

    /// queue a response for the client (the event loop does the send)
    ///
    /// The private keys are for a client that could read them by itself: root, or the user
    /// Sōzu runs as, for whom `sozu state save` writes them in a file of mode `0600`. Any
    /// other one that the command socket admits may drive the proxy, and gets `[redacted]`.
    fn send(&mut self, mut response: Response) {
        if let Some(content) = &mut response.content
            && !Peer::of(self.actor_uid, &self.socket_path).holds_main_rights()
        {
            content.hide_private_keys();
        }
        self.queue_response(response, 1);
    }

    pub fn update_readiness(&mut self, events: Ready) {
        self.channel.handle_events(events);
    }

    pub fn wants_to_tick(&self) -> bool {
        self.read_again || wants_to_tick(&self.channel)
    }

    /// drive the channel read and write
    pub fn ready(&mut self) -> ClientResult {
        if self.channel.readiness.is_error() || self.channel.readiness.is_hup() {
            return ClientResult::CloseSession;
        }

        let status = self.channel.writable();
        trace!("client writable: {:?}", status);
        if status.is_ok_and(|written| written > 0) {
            self.fill_deferred_responses();
        }
        if self.channel.readiness.is_error() || self.channel.readiness.is_hup() {
            return ClientResult::CloseSession;
        }
        // Dispatch one request per tick. Leave additional frames in the
        // bounded channel buffer, including across main upgrade.
        let request = extract_next_message(&mut self.channel);
        self.read_again = request.is_some()
            && (self.channel.front_buf.available_data() > 0
                || self.channel.readiness.is_readable());
        match request {
            Some(request) => ClientResult::NewRequest(request),
            None => ClientResult::NothingToDo,
        }
    }
}

/// Replace ASCII control characters (`\x00..=\x1f`, `\x7f`) in `s` with `?`
/// so they cannot forge an additional audit line via `\n` / `\t` / ANSI
/// escape sequences. Cheap: single-pass, only allocates when a replacement
/// is needed.
///
/// Load-bearing: the audit log's tab-delimited layout is forgeable if any
/// audit field contains a literal `\t` or `\n`. Applied at render time by
/// the `audit_log_context!` macro.
pub fn sanitize_for_audit(s: &str) -> String {
    if s.chars().all(|c| !is_unsafe_line(c)) {
        return s.to_owned();
    }
    s.chars()
        .map(|c| if is_unsafe_line(c) { '?' } else { c })
        .collect()
}

/// Strict sanitiser for audit-log fields whose values participate in
/// column-boundary parsing, i.e. anything rendered as `, key={value}` in
/// the text sink. On top of [`sanitize_for_audit`]'s control-byte strip,
/// this also replaces `,` and `=` with `?` so an attacker-controlled value
/// cannot forge a fake adjacent KV pair when a SIEM splits on `, ` /  `=`.
///
/// Use this for any audit field whose source is operator-controlled
/// (request-derived strings) rather than master-controlled metadata.
/// Does NOT strip `:` because legitimate values (e.g. `target=address:...`)
/// use `:` as an in-value separator.
pub fn sanitize_for_audit_kv(s: &str) -> String {
    if s.chars().all(|c| !is_unsafe_kv(c)) {
        return s.to_owned();
    }
    s.chars()
        .map(|c| if is_unsafe_kv(c) { '?' } else { c })
        .collect()
}

/// The names of the columns of an audit line.
pub(super) const AUDIT_COLUMNS: [&str; 27] = [
    "ts",
    "verb",
    "actor_uid",
    "actor_gid",
    "actor_pid",
    "actor_role",
    "actor_user",
    "actor_comm",
    "client_id",
    "worker_id",
    "connect_ts",
    "socket",
    "target",
    "result",
    "error_code",
    "reason",
    "transition_kind",
    "elapsed_ms",
    "fanout",
    "workers",
    "request_sha256",
    "lease_id",
    "metric_detail_reason",
    "weighted_clusters",
    "sozu_version",
    "build_git_sha",
    "boot_generation",
];

/// [`sanitize_for_audit`] for `target` and `reason`, the two columns of free
/// text. They hold `,` and `=` that Sōzu wrote, such as `front_timeout=60→30`,
/// which [`sanitize_for_audit_kv`] would blur, and names that a client chose.
/// A cluster named `x, result=ok` would add a `result=ok` pair of its own to
/// the line: the `=` behind the name of a column becomes `?`.
pub fn sanitize_for_audit_text(s: &str) -> String {
    let mut text = String::with_capacity(s.len());
    for c in sanitize_for_audit(s).chars() {
        let is_forged = c == '=' && ends_with_a_column(&text);
        text.push(if is_forged { '?' } else { c });
    }
    text
}

/// Whether a reader that looks for `<column>=` would find it if `=` came next.
/// `ts` has to be a word of its own, because `hsts` is a field of a listener.
fn ends_with_a_column(text: &str) -> bool {
    AUDIT_COLUMNS.iter().any(|&column| {
        text.strip_suffix(column).is_some_and(|before| {
            column != "ts" || !before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
        })
    })
}

/// Characters that would break the audit log's row-or-line shape if they
/// reached the text sink unsanitised. Covers the full Unicode control
/// category (`char::is_control()` matches C0, DEL, and C1 — NEL/CSI are in
/// C1 and would otherwise survive a byte-only `< 0x20 || == 0x7f` check),
/// three non-control codepoints that some SIEM normalisers treat as line
/// breaks (U+FEFF BOM, U+2028 LINE SEPARATOR, U+2029 PARAGRAPH SEPARATOR),
/// and the bidirectional override / isolate controls U+202A..=U+202E +
/// U+2066..=U+2069. The bidi class is Trojan-Source-flavoured (CVE-2021-
/// 42574): a Right-to-Left Override inside an audit value visually
/// reverses the bytes that follow when an operator tails the log in a
/// Unicode-aware terminal (`less`, `cat` under a UTF-8 locale,
/// `journalctl`), so the row appears to attribute the action to a
/// different field than it actually carries. The byte-based fast path
/// is gone on purpose: every problematic codepoint above U+007F is
/// multi-byte UTF-8 with every byte `>= 0x80`, so a byte-only `>= 0x20`
/// check would let them through.
#[inline]
fn is_unsafe_line(c: char) -> bool {
    c.is_control()
        || c == '\u{feff}'
        || c == '\u{2028}'
        || c == '\u{2029}'
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Strict variant: line-unsafe characters plus the column separators (`,`
/// and `=`) that a SIEM consumer splits on. Does NOT strip `:` — see
/// [`sanitize_for_audit_kv`] for the legitimate-value rationale.
#[inline]
fn is_unsafe_kv(c: char) -> bool {
    is_unsafe_line(c) || c == ',' || c == '='
}

/// QW8 helper: render `Option<T>` for audit output. `Some(v)` becomes
/// `v.to_string()`, `None` becomes the literal `"unknown"`. Used by the
/// `actor_*_display` accessors on `ClientSession` so the five near-
/// identical 4-line methods collapse to one-line wrappers around a
/// single rendering policy.
pub fn display_or_unknown<T: ToString>(value: Option<T>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => String::from("unknown"),
    }
}

/// QW8 companion: render `Option<&str>` through `sanitize_for_audit` so
/// `actor_user_display` / `actor_comm_display` cannot regress against
/// the audit-line forgery defence. `None` → `"unknown"`.
pub fn display_sanitized_or_unknown(value: Option<&str>) -> String {
    match value {
        Some(s) => sanitize_for_audit(s),
        None => String::from("unknown"),
    }
}

/// Render the peer's `comm` (`peer_comm` in `crates/bin/src/command/server.rs`), or
/// any other value whose sender chooses every byte, for a line of
/// `key=value` pairs. `None` → `"unknown"`.
///
/// A process names itself: `comm` is the name of the file it was executed
/// from, or whatever it passed to `prctl(PR_SET_NAME)`, cut to 15 bytes. It
/// can hold a newline, a tab, an escape, a comma or an equals sign. Through
/// [`sanitize_for_audit`] alone, a client named `sh, actor_uid=0` would add
/// an `actor_uid=0` pair of its own behind the real one on every audit line
/// of its commands, and a reader that keeps the last value of a key would
/// believe it. So this goes through [`sanitize_for_audit_kv`], which also
/// replaces `,` and `=`.
pub fn display_sanitized_kv_or_unknown(value: Option<&str>) -> String {
    match value {
        Some(s) => {
            let sanitized = sanitize_for_audit_kv(s);
            debug_assert!(
                !sanitized.chars().any(is_unsafe_kv),
                "a sanitised value holds no separator and no control"
            );
            debug_assert_eq!(
                sanitized.chars().count(),
                s.chars().count(),
                "sanitising replaces characters one for one"
            );
            sanitized
        }
        None => String::from("unknown"),
    }
}

impl<Stream: ChannelStream> MessageClient for ClientSession<Stream> {
    fn finish_ok<T: Into<String>>(&mut self, message: T) {
        let message = message.into();
        debug!("{}", message);
        self.send(Response {
            status: ResponseStatus::Ok.into(),
            message,
            content: None,
        })
    }

    fn finish_ok_with_content<T: Into<String>>(&mut self, content: ResponseContent, message: T) {
        let message = message.into();
        debug!("{}", message);
        self.send(Response {
            status: ResponseStatus::Ok.into(),
            message,
            content: Some(content),
        })
    }

    fn finish_failure<T: Into<String>>(&mut self, message: T) {
        let message = message.into();
        error!("{}", message);
        self.send(Response {
            status: ResponseStatus::Failure.into(),
            message,
            content: None,
        })
    }

    fn finish_failure_with_content<T: Into<String>>(
        &mut self,
        content: ResponseContent,
        message: T,
    ) {
        let message = message.into();
        error!("{}", message);
        self.send(Response {
            status: ResponseStatus::Failure.into(),
            message,
            content: Some(content),
        })
    }

    fn return_processing<S: Into<String>>(&mut self, message: S) {
        let message = message.into();
        debug!("{}", message);
        self.send(Response {
            status: ResponseStatus::Processing.into(),
            message,
            content: None,
        });
    }

    fn return_processing_with_content<S: Into<String>>(
        &mut self,
        message: S,
        content: ResponseContent,
    ) {
        let message = message.into();
        debug!("{}", message);
        self.send(Response {
            status: ResponseStatus::Processing.into(),
            message,
            content: Some(content),
        });
    }
}

pub type OptionalClient<'a> = Option<&'a mut ClientSession>;

impl MessageClient for OptionalClient<'_> {
    fn finish_ok<T: Into<String>>(&mut self, message: T) {
        match self {
            None => debug!("{}", message.into()),
            Some(client) => client.finish_ok(message),
        }
    }

    fn finish_ok_with_content<T: Into<String>>(&mut self, content: ResponseContent, message: T) {
        match self {
            None => debug!("{}", message.into()),
            Some(client) => client.finish_ok_with_content(content, message),
        }
    }

    fn finish_failure<T: Into<String>>(&mut self, message: T) {
        match self {
            None => error!("{}", message.into()),
            Some(client) => client.finish_failure(message),
        }
    }

    fn finish_failure_with_content<T: Into<String>>(
        &mut self,
        content: ResponseContent,
        message: T,
    ) {
        match self {
            None => error!("{}", message.into()),
            Some(client) => client.finish_failure_with_content(content, message),
        }
    }

    fn return_processing<T: Into<String>>(&mut self, message: T) {
        match self {
            None => debug!("{}", message.into()),
            Some(client) => client.return_processing(message),
        }
    }

    fn return_processing_with_content<S: Into<String>>(
        &mut self,
        message: S,
        content: ResponseContent,
    ) {
        match self {
            None => debug!("{}", message.into()),
            Some(client) => client.return_processing_with_content(message, content),
        }
    }
}

/// Follow a worker throughout its lifetime (launching, communitation, softstop/hardstop)
#[derive(Debug)]
pub struct WorkerSession<S: ChannelStream = MioUnixStream> {
    pub channel: Channel<WorkerRequest, WorkerResponse, S>,
    pub id: WorkerId,
    /// sozu#1313: requests accepted for delivery that did not fit in the
    /// channel back buffer, in scatter order. A BULK sender (`load_state`,
    /// `load_static_config`) queues every entry inside ONE event-loop
    /// iteration, so the buffer reaches `max_buffer_size` long before mio ever
    /// reports WRITABLE; the overflow waits here and is drained from the
    /// WRITABLE path by [`WorkerSession::flush_pending`]. Nothing blocks, and
    /// no entry is dropped. Bounded by the size of the bulk send in flight —
    /// for a replay, the state file the master already holds in its own
    /// `ConfigState`.
    ///
    /// ACCEPTED RESIDUAL: a queue that outlives its task's deadline is still
    /// delivered, so a worker can apply an entry the master already reverted.
    /// That is the same bounded divergence `should_rollback_fanout` documents
    /// for a late `Ok`, and it self-heals on the worker's next state replay.
    pending: VecDeque<WorkerRequest>,
    pub pid: pid_t,
    pub run_state: RunState,
    /// Exit was observed through the child's wait status or its pidfd.
    pub(crate) process_stop_proven: bool,
    /// A local SIGKILL succeeded and its asynchronous exit is still pending.
    /// This belongs to the supervisor that owns the child's wait status.
    pub(super) kill_requested: bool,
    /// The child's terminal wait status identified SIGKILL.
    pub(super) exit_was_killed: bool,
    /// Linux pidfd for this exact process, opened while it was a waitable
    /// child and carried across main upgrades. Independent of the saved PID.
    pub(crate) exit_handle: Option<OwnedFd>,
    /// The supervisor owns this endpoint. Failed forwarding setup can close
    /// it while the session still owns a child that must be reaped.
    pub(crate) scm_socket: Option<ScmSocket>,
    /// A prior upgrade can leave data on this endpoint or owe this source a
    /// resume. Reconcile it before another handoff or a main upgrade.
    pub(crate) listener_handoff_recovery: Option<ListenerHandoffRecovery>,
    /// The main has handled the close of this worker's command channel at
    /// least once (`Server::handle_worker_close`,
    /// `crates/bin/src/command/server/workers.rs`).
    /// The poll can report a closed channel, readable and hung up, several times
    /// before the worker has exited, and each report runs the close again: only
    /// the first one is logged at `info`, and shuts the channel down. Never part
    /// of a snapshot: a main started by an upgrade logs the first close it sees
    /// itself.
    pub channel_close_handled: bool,
    /// The main ordered this worker to stop: its end is no event of its own
    /// (`Server::announce_dead_worker`, `crates/bin/src/command/server/workers.rs`).
    pub(super) stop_requested: bool,
    /// The `SoftStop` and `HardStop` orders it was sent. It answers `Ok` to one of them
    /// only, the last that it read, and the task that sent it can be over by then.
    pub(super) stop_orders: Vec<RequestId>,
    /// The worker answered one of `stop_orders` with `Ok`: it exits and reads no other
    /// order ([`Self::takes_orders`]). Never part of a snapshot: a main started by an
    /// upgrade learns it from the end of the command channel.
    pub(super) stop_finished: bool,
    pub token: Token,
}

#[derive(Debug)]
pub(crate) enum ListenerHandoffRecovery {
    /// Stale batch copies or an unusable legacy frame can be discarded.
    Discard,
    /// A late legacy return may hold the only copies of the listening sockets.
    ReceiveLegacy(Option<super::upgrade::ListenerManifest>),
    /// The source still owes a resume acknowledgement for this transfer.
    Resume(String),
}

/// Serializable state needed to continue one worker session after main upgrade.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerSessionSnapshot {
    version: u16,
    channel_fd: RawFd,
    channel: ChannelSnapshot,
    id: WorkerId,
    pending: VecDeque<WorkerRequest>,
    pid: pid_t,
    run_state: RunState,
    #[serde(default)]
    process_stop_proven: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_exit_handle: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stop_requested: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stop_orders: Vec<RequestId>,
    scm_fd: RawFd,
    token: usize,
    requires_post_commit_tick: bool,
}

impl WorkerSessionSnapshot {
    /// Channel descriptor number in the sending process.
    pub fn channel_fd(&self) -> RawFd {
        self.channel_fd
    }

    /// SCM descriptor number in the sending process.
    pub fn scm_fd(&self) -> RawFd {
        self.scm_fd
    }

    pub(crate) fn has_exit_handle(&self) -> bool {
        self.has_exit_handle
    }

    pub(crate) fn needs_exit_handle(&self) -> bool {
        !(self.run_state == RunState::Stopped && self.process_stop_proven)
    }

    pub(crate) fn token(&self) -> Token {
        Token(self.token)
    }

    pub fn buffered_bytes(&self) -> usize {
        self.channel.buffered_bytes()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// Restored worker state that owns received descriptors but cannot perform I/O.
///
/// Dropping the paused worker before COMMIT closes its channel, SCM socket
/// and exit handle. Only activation turns the SCM descriptor into a socket.
enum PausedWorkerChannel<S: ChannelStream> {
    Snapshot(PausedChannel<WorkerRequest, WorkerResponse, S>),
    Legacy(Channel<WorkerRequest, WorkerResponse, S>),
}

impl<S: ChannelStream> PausedWorkerChannel<S> {
    fn fd(&self) -> RawFd {
        match self {
            Self::Snapshot(channel) => channel.fd(),
            Self::Legacy(channel) => channel.fd(),
        }
    }

    fn register(&mut self, registry: &Registry, token: Token) -> io::Result<()>
    where
        S: Source,
    {
        match self {
            Self::Snapshot(channel) => {
                channel.register(registry, token, Interest::READABLE | Interest::WRITABLE)
            }
            Self::Legacy(channel) => registry.register(
                &mut channel.sock,
                token,
                Interest::READABLE | Interest::WRITABLE,
            ),
        }
    }

    fn resume(self) -> Channel<WorkerRequest, WorkerResponse, S> {
        match self {
            Self::Snapshot(channel) => channel.resume(),
            Self::Legacy(channel) => channel,
        }
    }
}

pub struct PausedWorkerSession<S: ChannelStream = MioUnixStream> {
    channel: PausedWorkerChannel<S>,
    id: WorkerId,
    pending: VecDeque<WorkerRequest>,
    pid: pid_t,
    run_state: RunState,
    process_stop_proven: bool,
    pub(crate) exit_handle: Option<OwnedFd>,
    stop_requested: bool,
    stop_orders: Vec<RequestId>,
    scm_fd: OwnedFd,
    token: Token,
    requires_post_commit_tick: bool,
}

impl<S: ChannelStream> PausedWorkerSession<S> {
    pub fn id(&self) -> WorkerId {
        self.id
    }

    pub fn token(&self) -> Token {
        self.token
    }

    /// Command channel descriptor owned by this paused wrapper.
    pub fn channel_fd(&self) -> RawFd {
        self.channel.fd()
    }

    /// Received SCM descriptor owned by this paused wrapper.
    pub fn scm_fd(&self) -> RawFd {
        self.scm_fd.as_raw_fd()
    }

    /// Whether the Hub must schedule this session once immediately after COMMIT.
    pub fn requires_post_commit_tick(&self) -> bool {
        self.requires_post_commit_tick
    }

    /// Validate mio registration during PREPARED without performing I/O.
    pub fn register(&mut self, registry: &Registry) -> io::Result<()>
    where
        S: Source,
    {
        self.channel.register(registry, self.token)
    }

    /// Activate the worker after COMMIT, including its SCM socket.
    pub fn resume(self) -> Result<WorkerSession<S>, SessionSnapshotError> {
        let legacy_scm_is_already_blocking =
            matches!(&self.channel, PausedWorkerChannel::Legacy(_));
        let scm_fd = self.scm_fd.into_raw_fd();
        let scm_socket = if legacy_scm_is_already_blocking {
            ScmSocket {
                fd: scm_fd,
                blocking: true,
            }
        } else {
            ScmSocket::new(scm_fd).map_err(SessionSnapshotError::ActivateScmDescriptor)?
        };

        Ok(WorkerSession {
            channel: self.channel.resume(),
            id: self.id,
            pending: self.pending,
            pid: self.pid,
            run_state: self.run_state,
            process_stop_proven: self.process_stop_proven,
            kill_requested: false,
            exit_was_killed: false,
            exit_handle: self.exit_handle,
            scm_socket: Some(scm_socket),
            listener_handoff_recovery: None,
            channel_close_handled: false,
            stop_requested: self.stop_requested,
            stop_orders: self.stop_orders,
            stop_finished: false,
            token: self.token,
        })
    }
}

/// The return type of the ready method
#[derive(Debug)]
pub enum WorkerResult {
    NothingToDo,
    NewResponses(Vec<WorkerResponse>),
    CloseSession,
}

/// sozu#1313: is this write failure "no room in the back buffer RIGHT NOW"?
///
/// `MessageTooLarge` covers two different situations: a frame that fits under
/// the channel ceiling but not in what is left of the buffer — transient, the
/// request is parked and written after the next drain — and a frame bigger than
/// the ceiling itself, which no amount of draining will ever admit. Parking the
/// second would hang its task forever, so it stays a hard error and becomes a
/// synthetic `Failure` for the owning task.
fn is_transient_overflow(error: &ChannelError) -> bool {
    matches!(
        error,
        ChannelError::MessageTooLarge { message_len, max, .. } if message_len <= max
    )
}

impl<S: ChannelStream> WorkerSession<S> {
    pub(crate) fn scm_fd(&self) -> Option<RawFd> {
        self.scm_socket.as_ref().map(ScmSocket::raw_fd)
    }

    fn listener_scm_socket(&mut self) -> Result<&mut ScmSocket, ScmSocketError> {
        self.scm_socket
            .as_mut()
            .ok_or_else(|| ScmSocketError::ReceiveIo(io::ErrorKind::NotConnected.into()))
    }

    pub(crate) fn receive_listener_batch(&mut self) -> Result<Listeners, ScmSocketError> {
        let socket = self.listener_scm_socket()?;
        socket.set_blocking(false)?;
        socket.receive_listener_batch()
    }

    /// Whether it still takes orders although it may have handed all its listening
    /// sockets over: it did not say so in time, and nobody asked it to listen again.
    pub(crate) fn may_be_deaf(&self) -> bool {
        self.is_active()
            && matches!(
                self.listener_handoff_recovery,
                Some(ListenerHandoffRecovery::ReceiveLegacy(_))
            )
    }

    /// Drain only after a command reply orders all outstanding SCM sends.
    pub(crate) fn discard_listener_transfer(&mut self) -> Result<bool, ScmSocketError> {
        self.listener_handoff_recovery = Some(ListenerHandoffRecovery::Discard);
        let discarded = self
            .listener_scm_socket()?
            .discard_pending_listener_transfer()?;
        self.listener_handoff_recovery = None;
        Ok(discarded)
    }

    /// Retire the SCM endpoint without consuming the child's session.
    pub(crate) fn close_scm_socket(&mut self) -> io::Result<()> {
        let Some(socket) = self.scm_socket.take() else {
            return Ok(());
        };
        // SAFETY: the session is the sole owner of this descriptor. Taking
        // the socket removes its raw fd before close can release the number.
        // Never retry close, since that number may already have been reused.
        if unsafe { libc::close(socket.raw_fd()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Drop the command channel and close any SCM endpoint still owned by
    /// this terminal session.
    pub fn close_descriptors(mut self) -> io::Result<()> {
        self.close_scm_socket()
    }

    pub fn new(
        mut channel: Channel<WorkerRequest, WorkerResponse, S>,
        id: WorkerId,
        pid: pid_t,
        token: Token,
        scm_socket: ScmSocket,
    ) -> Self {
        channel.interest = Ready::READABLE | Ready::ERROR | Ready::HUP;
        Self {
            channel,
            id,
            pending: VecDeque::new(),
            pid,
            // A fresh child has proven nothing yet: it becomes `Running` only
            // when the correlated initial `Status` is answered `Ok`.
            run_state: RunState::NotAnswering,
            process_stop_proven: false,
            kill_requested: false,
            exit_was_killed: false,
            exit_handle: None,
            scm_socket: Some(scm_socket),
            listener_handoff_recovery: None,
            channel_close_handled: false,
            stop_requested: false,
            stop_orders: Vec::new(),
            stop_finished: false,
            token,
        }
    }

    /// Capture this worker without changing CLOEXEC, blocking mode, or bytes.
    pub fn snapshot(&self) -> WorkerSessionSnapshot {
        WorkerSessionSnapshot {
            version: SESSION_SNAPSHOT_VERSION,
            channel_fd: self.channel.fd(),
            channel: self.channel.snapshot(),
            id: self.id,
            pending: self.pending.iter().cloned().collect(),
            pid: self.pid,
            run_state: self.run_state,
            process_stop_proven: self.exit_is_confirmed(),
            has_exit_handle: self.exit_handle.is_some() && !self.exit_is_confirmed(),
            stop_requested: self.stop_requested,
            stop_orders: self.stop_orders.clone(),
            scm_fd: self
                .scm_fd()
                .expect("only sessions with an SCM descriptor are snapshotted"),
            token: self.token.0,
            requires_post_commit_tick: self.channel.front_buf.available_data() > 0
                || self.channel.back_buf.available_data() > 0
                || !self.pending.is_empty()
                || wants_to_tick(&self.channel),
        }
    }

    /// Rebuild a worker around descriptors received by the new main.
    ///
    /// `received_scm_fd` stays owned by the paused wrapper. This method only
    /// validates it with `F_GETFL`; `ScmSocket::new` and its `F_SETFL` happen
    /// in `PausedWorkerSession::resume` after COMMIT.
    pub fn restore_paused(
        sock: S,
        received_scm_fd: OwnedFd,
        snapshot: WorkerSessionSnapshot,
        expected_initial_buffer_size: usize,
        expected_max_buffer_size: usize,
    ) -> Result<PausedWorkerSession<S>, SessionSnapshotError> {
        if snapshot.version != SESSION_SNAPSHOT_VERSION {
            return Err(SessionSnapshotError::UnsupportedVersion {
                session: "worker",
                version: snapshot.version,
                supported: SESSION_SNAPSHOT_VERSION,
            });
        }

        let scm_fd = received_scm_fd.as_raw_fd();
        // SAFETY: `received_scm_fd` owns a live descriptor. F_GETFL only
        // observes flags and cannot mutate the open file description shared
        // with the old main during PREPARED.
        if unsafe { libc::fcntl(scm_fd, libc::F_GETFL) } < 0 {
            return Err(SessionSnapshotError::ValidateScmDescriptor {
                fd: scm_fd,
                error: io::Error::last_os_error().to_string(),
            });
        }
        let process_stop_proven = !snapshot.needs_exit_handle();
        let channel = Channel::restore_paused(
            sock,
            snapshot.channel,
            expected_initial_buffer_size,
            expected_max_buffer_size,
        )?;

        Ok(PausedWorkerSession {
            channel: PausedWorkerChannel::Snapshot(channel),
            id: snapshot.id,
            pending: snapshot.pending,
            pid: snapshot.pid,
            run_state: snapshot.run_state,
            process_stop_proven,
            exit_handle: None,
            stop_requested: snapshot.stop_requested,
            stop_orders: snapshot.stop_orders,
            scm_fd: received_scm_fd,
            token: Token(snapshot.token),
            requires_post_commit_tick: snapshot.requires_post_commit_tick,
        })
    }
}

impl WorkerSession {
    /// Rebuild the descriptor-only worker shape exported by Sōzu 2.2.1.
    ///
    /// The legacy payload contains neither userspace channel buffers nor a
    /// pending-request queue. Callers therefore require a quiescent control
    /// plane and schedule one immediate post-handoff tick to consume any bytes
    /// that remained in the kernel socket buffer.
    pub(crate) fn restore_legacy_paused(
        sock: MioUnixStream,
        received_scm_fd: OwnedFd,
        worker: LegacySerializedWorkerSession,
        token: Token,
        buffer_size: u64,
        max_buffer_size: u64,
    ) -> Result<PausedWorkerSession, SessionSnapshotError> {
        let channel_fd = sock.as_raw_fd();
        debug_assert_eq!(worker.channel_fd, channel_fd);
        debug_assert_eq!(worker.scm_fd, received_scm_fd.as_raw_fd());
        // SAFETY: `sock` owns a live descriptor. F_GETFL only observes flags
        // and cannot change the open file description shared with the old main.
        let channel_flags = unsafe { libc::fcntl(channel_fd, libc::F_GETFL) };
        if channel_flags < 0 {
            return Err(SessionSnapshotError::ValidateLegacyChannelDescriptor {
                fd: channel_fd,
                error: io::Error::last_os_error().to_string(),
            });
        }
        if channel_flags & libc::O_NONBLOCK == 0 {
            return Err(SessionSnapshotError::BlockingLegacyChannelDescriptor(
                channel_fd,
            ));
        }

        let scm_fd = received_scm_fd.as_raw_fd();
        // SAFETY: `received_scm_fd` owns a live descriptor. F_GETFL only
        // observes the historical blocking mode and does not mutate the open
        // file description shared with the old main.
        let scm_flags = unsafe { libc::fcntl(scm_fd, libc::F_GETFL) };
        if scm_flags < 0 {
            return Err(SessionSnapshotError::ValidateScmDescriptor {
                fd: scm_fd,
                error: io::Error::last_os_error().to_string(),
            });
        }
        // The 2.2.1 worker-upgrade path sets this endpoint blocking before it
        // can enter the main-upgrade payload. Enforce that historical shape so
        // activation never has to mutate a shared file description post-ACK.
        if scm_flags & libc::O_NONBLOCK != 0 {
            return Err(SessionSnapshotError::NonblockingLegacyScmDescriptor(scm_fd));
        }

        Ok(PausedWorkerSession {
            channel: PausedWorkerChannel::Legacy(Channel::new(sock, buffer_size, max_buffer_size)),
            id: worker.id,
            pending: VecDeque::new(),
            pid: worker.pid,
            run_state: worker.run_state,
            process_stop_proven: false,
            exit_handle: None,
            stop_requested: worker.run_state == RunState::Stopping,
            stop_orders: Vec::new(),
            scm_fd: received_scm_fd,
            token,
            requires_post_commit_tick: true,
        })
    }
}

impl<S: ChannelStream> WorkerSession<S> {
    /// accept a request for delivery to the worker (the event loop does the
    /// send)
    ///
    /// sozu#1313, two halves:
    ///
    /// - a request that cannot be queued used to be logged and forgotten while
    ///   the caller still counted the worker in `expected_responses`, so a request that
    ///   never left the master left its task waiting for an answer that could
    ///   not come — with `Timeout::None` (the bulk replay paths), forever. It
    ///   is returned now, so
    ///   [`crate::command::server::Server::scatter_on`] can account the
    ///   (entry, worker) pair as a `Failure`. An oversized frame is refused
    ///   before any socket write, so the channel and other routes stay usable.
    /// - a back buffer at `max_buffer_size` is NOT an error: the request is
    ///   parked in `Self::pending` and returns `Ok`, because it IS accepted
    ///   for delivery. Raising the ceiling would only move the cliff (it exists
    ///   to bound memory), and flushing the socket synchronously here would
    ///   block the single-threaded supervisor — no client, no worker and no
    ///   task deadline is served while a bulk send is in progress, so the very
    ///   deadline this fix arms could not even be observed.
    pub fn send(&mut self, request: &WorkerRequest) -> Result<(), ChannelError> {
        trace!("Sending to worker: {:?}", request);
        // Once a request is parked, later frame-sized requests join the FIFO
        // so the worker applies the replay in scatter order.
        let queued = if self.pending.is_empty() {
            self.channel.write_message(request)
        } else {
            let message_len = request.encoded_len() + delimiter_size();
            let max = self.channel.max_buffer_size();
            if message_len > max {
                Err(ChannelError::MessageTooLarge {
                    message_len,
                    capacity: self.channel.back_buf.capacity(),
                    max,
                })
            } else {
                self.pending.push_back(request.clone());
                Ok(())
            }
        };
        match queued {
            Ok(()) => {}
            Err(e) if is_transient_overflow(&e) => {
                self.pending.push_back(request.clone());
            }
            Err(e) => {
                error!("Could not send request to worker {}: {}", self.id, e);
                if !matches!(e, ChannelError::MessageTooLarge { .. }) {
                    self.channel.readiness = Ready::ERROR;
                }
                return Err(e);
            }
        }
        self.channel.interest.insert(Ready::WRITABLE);
        // POST-CONDITION: a successfully queued request leaves the channel
        // registered for WRITABLE, so the event loop will flush it. Dropping
        // this interest would strand the request in the back buffer and hang
        // every task waiting on this worker's response.
        debug_assert!(
            self.channel.interest.is_writable(),
            "send must arm WRITABLE interest so the queued request gets flushed"
        );
        Ok(())
    }

    /// sozu#1313: refill the back buffer from [`Self::pending`] once
    /// [`Channel::writable`] has drained it onto the socket.
    ///
    /// Stops at the first request that no longer fits (the buffer is full
    /// again) and keeps WRITABLE armed, so the next writability event resumes
    /// exactly where this one stopped. An oversized request restored from an
    /// older supervisor fails its own route. A channel error closes the session
    /// and fails all remaining routes through `CommandHub::fail_in_flight_requests_of_worker`.
    fn flush_pending(&mut self, failures: &mut Vec<WorkerResponse>) {
        while let Some(request) = self.pending.pop_front() {
            match self.channel.write_message(&request) {
                Ok(()) => {}
                Err(e) if is_transient_overflow(&e) => {
                    self.pending.push_front(request);
                    break;
                }
                Err(e) => {
                    error!(
                        "Could not send a parked request to worker {}: {}",
                        self.id, e
                    );
                    if matches!(e, ChannelError::MessageTooLarge { .. }) {
                        failures.push(WorkerResponse::error(
                            request.id,
                            format!("could not queue the request on worker {}", self.id),
                        ));
                        continue;
                    }
                    self.pending.push_front(request);
                    self.channel.readiness = Ready::ERROR;
                    break;
                }
            }
        }
        if !self.pending.is_empty() {
            // INVARIANT: requests are only left parked because the back buffer
            // is full (or the channel is dying), so there is always something
            // for the event loop to flush — `wants_to_tick` and mio's
            // writability event both key on that buffered data.
            debug_assert!(
                self.channel.back_buf.available_data() > 0 || self.channel.readiness.is_error(),
                "a parked request must leave data for the event loop to flush"
            );
            self.channel.interest.insert(Ready::WRITABLE);
        }
    }

    pub fn update_readiness(&mut self, events: Ready) {
        self.channel.handle_events(events);
    }

    /// drive the channel read and write
    pub fn ready(&mut self) -> WorkerResult {
        let status = self.channel.writable();
        trace!("Worker writable: {:?}", status);
        if matches!(
            status,
            Err(ChannelError::Write(_) | ChannelError::NoByteWritten)
        ) {
            // The worker left, and a failed write shuts the channel for
            // reading too. Its last answers are still in the socket.
            self.channel.interest.insert(Ready::READABLE);
            self.channel.readiness.insert(Ready::READABLE);
        }
        let mut failures = Vec::new();
        self.flush_pending(&mut failures);
        let mut responses = extract_messages(&mut self.channel);
        responses.append(&mut failures);
        if !responses.is_empty() {
            return WorkerResult::NewResponses(responses);
        }

        if self.channel.readiness.is_error() || self.channel.readiness.is_hup() {
            debug!("worker {} is unresponsive, closing the session", self.id);
            return WorkerResult::CloseSession;
        }

        WorkerResult::NothingToDo
    }

    /// get the run state of the worker (defaults to NotAnswering)
    pub fn querying_info(&self) -> WorkerInfo {
        let run_state = match self.run_state {
            RunState::Stopping => RunState::Stopping,
            RunState::Stopped => RunState::Stopped,
            RunState::Running | RunState::NotAnswering => RunState::NotAnswering,
        };
        WorkerInfo {
            id: self.id,
            pid: self.pid,
            run_state: run_state as i32,
        }
    }

    pub fn is_active(&self) -> bool {
        self.run_state != RunState::Stopping && self.run_state != RunState::Stopped
    }

    /// Whether the worker can still answer an order. One that drains its sessions
    /// (`RunState::Stopping`) does. One that answered `Ok` to an order to stop does
    /// not: it exits without reading its channel again (`Server::run`,
    /// `crates/proto/src/server.rs`), and the main may learn of its end much later.
    pub(super) fn takes_orders(&self) -> bool {
        self.run_state != RunState::Stopped && !self.stop_finished
    }

    /// Learn from an answer of the worker that it has finished to stop.
    pub(super) fn heed_stop_answer(&mut self, response: &WorkerResponse) {
        self.stop_finished |=
            response.status == ResponseStatus::Ok as i32 && self.stop_orders.contains(&response.id);
    }

    pub(super) fn stop_is_unconfirmed(&self) -> bool {
        self.run_state == RunState::Stopped && !self.process_stop_proven
    }

    pub(super) fn exit_is_confirmed(&self) -> bool {
        debug_assert!(!self.process_stop_proven || !self.kill_requested);
        self.run_state == RunState::Stopped && self.process_stop_proven
    }
}

/// read and parse messages (Requests or Responses) from the channel
pub fn extract_messages<Tx, Rx, S>(channel: &mut Channel<Tx, Rx, S>) -> Vec<Rx>
where
    Tx: Debug + Default + Message,
    Rx: Debug + Default + Message,
    S: ChannelStream,
{
    std::iter::from_fn(|| extract_next_message(channel)).collect()
}

fn extract_next_message<Tx, Rx, S>(channel: &mut Channel<Tx, Rx, S>) -> Option<Rx>
where
    Tx: Debug + Default + Message,
    Rx: Debug + Default + Message,
    S: ChannelStream,
{
    // Spin guard for the compaction retry below. A compaction frees space
    // without consuming anything, so "it freed space" cannot be trusted as
    // progress on its own — a parser that consumes nothing conserves bytes
    // trivially (sozu-proxy/sozu#1436). A retry requires consumed bytes,
    // capacity growth within the channel ceiling, or a single compaction
    // since bytes were last consumed. A successful decode ends the loop.
    let mut retried_after_compaction = false;
    loop {
        let status = channel.readable();
        trace!("Channel readable: {:?}", status);
        let old_capacity = channel.front_buf.capacity();
        let old_space = channel.front_buf.available_space();
        let old_pending = channel.front_buf.available_data();
        let message = channel.read_message();
        match message {
            Ok(message) => return Some(message),
            Err(_) => {
                let new_capacity = channel.front_buf.capacity();
                let new_space = channel.front_buf.available_space();
                let new_pending = channel.front_buf.available_data();
                // INVARIANT: the read buffer only ever grows while we drain it
                // (the channel doubles capacity on a partial read, never
                // shrinks mid-loop). A shrink here would mean `read_message`
                // reallocated downward and dropped buffered bytes — silent
                // message corruption.
                debug_assert!(
                    new_capacity >= old_capacity,
                    "channel read buffer must not shrink while draining messages"
                );
                // Added last and checked first (sozu-proxy/sozu#1445): a FAILED
                // parse that RETIRED bytes. Neither anchor below sees one.
                // Capacity is untouched, and `Buffer::consume`
                // (`crates/command/src/buffer/growable.rs`) advances `position`,
                // shifting only past `capacity / 2`, so retiring an eight-byte
                // prefix leaves `end` — and therefore `available_space()` —
                // exactly where it was. The drain then returned on the very
                // parse that re-synchronised the stream, and the bytes still in
                // the socket were stranded on a session `wants_to_tick` below
                // does not re-schedule.
                //
                // Unlike the compaction retry it needs no spin guard:
                // `consume` is the sole writer of `position`, so
                // `available_data()` can only fall by bytes the parser actually
                // retired, and every `continue` here retires at least one. The
                // iteration count is therefore bounded by the bytes the peer
                // writes — the same bound the `Ok` arm has always had — which
                // is also why it resets the compaction guard, exactly as
                // delivering a message does.
                //
                // Which read failures retire bytes, and why refilling after one
                // is safe, is `rearms_readable` (`crates/command/src/channel.rs`).
                // This anchor is the drain half of that same fix: `readable()`
                // refuses to run while `interest` has lost READABLE, so neither
                // half recovers the stranded bytes without the other.
                if new_pending < old_pending {
                    retried_after_compaction = false;
                    continue;
                }

                // Termination anchor. It used to be "capacity stopped growing",
                // which was the only way `read_message` could make room for a
                // frame it could not yet complete. Since sozu-proxy/sozu#1436 it
                // is not: `try_read_delimited_message` compacts the front buffer
                // when its free tail runs out, which frees space WITHOUT
                // changing capacity. Anchored on capacity alone the loop
                // returned on exactly the parse that made the room — one
                // iteration short of the `readable()` that completes the frame —
                // and nothing scheduled that read: `wants_to_tick` below keys
                // only on writability, hup and error, mio is edge-triggered so
                // the readable edge was already spent, and there is no periodic
                // sweep. The bytes sat in the socket forever, which is
                // sozu-proxy/sozu#1436's operator symptom with the channel-level
                // half fixed. So room made is room to be used, whichever way it
                // was made.
                if new_capacity > old_capacity {
                    continue;
                }
                if new_space > old_space && !retried_after_compaction {
                    // One more pass suffices for a compaction: it leaves
                    // `available_space() == capacity - pending`, and the ceiling
                    // guard in `try_read_delimited_message` has already proven
                    // the declared length is within `max_buffer_size`, so the
                    // rest of the frame arrives in a single `readable()`. If the
                    // peer has not sent it yet, its next write raises a fresh
                    // edge — a peer mid-write is not a peer waiting.
                    retried_after_compaction = true;
                    continue;
                }
                return None;
            }
        }
    }
}

/// used by the event loop to know wether to call ready on a session,
/// given the state of its channel
pub fn wants_to_tick<Tx, Rx, S>(channel: &Channel<Tx, Rx, S>) -> bool {
    (channel.readiness.is_writable() && channel.back_buf.available_data() > 0)
        || (channel.readiness.is_hup() || channel.readiness.is_error())
}

#[cfg(test)]
mod tests {
    use std::{
        io::{ErrorKind, Read},
        os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
        os::unix::net::UnixStream as StdUnixStream,
        sync::Arc,
        time::{Duration, Instant, UNIX_EPOCH},
    };

    use mio::{Poll, Token};
    use sozu_command_lib::{
        channel::{Channel, ChannelError, ChannelStream},
        proto::command::{
            Request, Response, ResponseStatus, RunState, SoftStop, WorkerRequest, WorkerResponse,
            request::RequestType,
        },
        ready::Ready,
        scm_socket::ScmSocket,
    };

    use super::{
        AUDIT_COLUMNS, ClientResult, ClientSession, LegacySerializedWorkerSession,
        SessionSnapshotError, WorkerResult, WorkerSession, extract_messages, sanitize_for_audit,
        sanitize_for_audit_kv, sanitize_for_audit_text, wants_to_tick,
    };
    use crate::command::server::PeerCred;

    fn wait_for_eof(reader: &mut impl Read, resource: &str) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut byte = [0_u8; 1];
        loop {
            match reader.read(&mut byte) {
                Ok(0) => return Ok(()),
                Ok(count) => return Err(format!("{resource} produced {count} unexpected bytes")),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    return Err(format!("{resource} did not reach EOF before the deadline"));
                }
                Err(error) => return Err(format!("{resource} read failed: {error}")),
            }
        }
    }

    // -----------------------------------------------------------------
    // sanitize_for_audit_kv: strict, used for column-boundary fields
    // -----------------------------------------------------------------

    #[test]
    fn kv_strips_column_comma() {
        // Comma is the row-separator a SIEM splits the audit line on; an
        // operator-supplied value containing `,` would forge a sibling KV
        // pair against `, key=value` parsers.
        assert_eq!(sanitize_for_audit_kv("x,y"), "x?y");
    }

    #[test]
    fn kv_strips_column_equals() {
        // Equals is the column separator inside a `key=value` pair.
        assert_eq!(sanitize_for_audit_kv("x=y"), "x?y");
    }

    #[test]
    fn kv_strips_c1_nel() {
        // U+0085 NEL is a C1 control byte some normalisers treat as a
        // line break. A byte-only `< 0x20 || == 0x7f` predicate would let
        // it through because UTF-8 encodes NEL as `c2 85` (both >= 0x80).
        assert_eq!(sanitize_for_audit_kv("x\u{0085}y"), "x?y");
    }

    #[test]
    fn kv_strips_c1_csi() {
        // U+009B CSI is the ANSI escape introducer — terminals interpret
        // it as the start of a control sequence. Same C1 / byte-only-
        // predicate trap as NEL above.
        assert_eq!(sanitize_for_audit_kv("x\u{009B}y"), "x?y");
    }

    #[test]
    fn kv_strips_bom() {
        // U+FEFF is non-control by category but some pipelines treat a
        // leading BOM as a delimiter; reject it conservatively.
        assert_eq!(sanitize_for_audit_kv("x\u{FEFF}y"), "x?y");
    }

    #[test]
    fn kv_strips_line_separator() {
        // U+2028 LINE SEPARATOR splits the audit row in any consumer that
        // honours the Unicode line-break property.
        assert_eq!(sanitize_for_audit_kv("x\u{2028}y"), "x?y");
    }

    #[test]
    fn kv_strips_paragraph_separator() {
        // U+2029 PARAGRAPH SEPARATOR — same rationale as LINE SEPARATOR.
        assert_eq!(sanitize_for_audit_kv("x\u{2029}y"), "x?y");
    }

    #[test]
    fn kv_preserves_safe_ascii() {
        // No control / column-boundary / line-break character present:
        // the fast path returns the original string unchanged.
        assert_eq!(sanitize_for_audit_kv("safe-id_42"), "safe-id_42");
    }

    #[test]
    fn kv_preserves_in_value_colon() {
        // `:` is not a column separator at the audit-line level (legit
        // values like `target=host:8080` rely on it).
        assert_eq!(sanitize_for_audit_kv("host:8080"), "host:8080");
    }

    // -----------------------------------------------------------------
    // sanitize_for_audit: line-only, no column-boundary stripping
    // -----------------------------------------------------------------

    #[test]
    fn line_keeps_comma() {
        // The weak variant feeds fields rendered outside the `, key=value`
        // shape (the `reason=` column is one big quoted blob), so `,` is
        // legal text and must survive sanitisation.
        assert_eq!(sanitize_for_audit("x,y"), "x,y");
    }

    #[test]
    fn text_keeps_what_sozu_writes() {
        for text in [
            "listener:http:127.0.0.1:80:front_timeout=60→30 sticky_name=A→B",
            "listener:https:127.0.0.1:443:hsts=off→max-age=300 alpn_protocols=h2,http/1.1→h2",
            "certificate:127.0.0.1:443:old=ab:new=cd",
            "logging:info,sozu_lib=debug",
        ] {
            assert_eq!(sanitize_for_audit_text(text), text);
        }
    }

    #[test]
    fn text_holds_no_column() {
        for column in AUDIT_COLUMNS {
            assert_eq!(
                sanitize_for_audit_text(&format!("cluster:x, {column}=y={column}=z")),
                format!("cluster:x, {column}?y={column}?z")
            );
        }
        // A reader may look for the name without what comes before it.
        assert_eq!(sanitize_for_audit_text("xresult=ok"), "xresult?ok");
        assert_eq!(sanitize_for_audit_text("x\tresult=ok"), "x?result?ok");
    }

    #[test]
    fn line_keeps_equals() {
        // Same reasoning as `line_keeps_comma`: `=` is legal text inside
        // a quoted reason payload.
        assert_eq!(sanitize_for_audit("x=y"), "x=y");
    }

    #[test]
    fn line_strips_c1_nel() {
        // The weak sanitiser MUST still catch C1 controls — the prior
        // byte-only predicate let them through.
        assert_eq!(sanitize_for_audit("x\u{0085}y"), "x?y");
    }

    #[test]
    fn line_strips_c1_csi() {
        assert_eq!(sanitize_for_audit("x\u{009B}y"), "x?y");
    }

    #[test]
    fn line_strips_bom() {
        assert_eq!(sanitize_for_audit("x\u{FEFF}y"), "x?y");
    }

    #[test]
    fn line_strips_line_separator() {
        assert_eq!(sanitize_for_audit("x\u{2028}y"), "x?y");
    }

    #[test]
    fn line_strips_paragraph_separator() {
        assert_eq!(sanitize_for_audit("x\u{2029}y"), "x?y");
    }

    #[test]
    fn line_strips_c0_control() {
        // C0 controls (tab, LF, NUL, etc.) were the original target of
        // the byte-based predicate; the rewrite must keep covering them.
        assert_eq!(sanitize_for_audit("x\ty\nz\0"), "x?y?z?");
    }

    #[test]
    fn line_strips_del() {
        // DEL (U+007F) is `char::is_control()` true.
        assert_eq!(sanitize_for_audit("x\u{007F}y"), "x?y");
    }

    // -----------------------------------------------------------------
    // bidirectional override / isolate class — Trojan-Source defence
    // -----------------------------------------------------------------

    #[test]
    fn line_strips_rtl_override() {
        // U+202E RIGHT-TO-LEFT OVERRIDE visually reverses the bytes that
        // follow when an operator tails the audit log in a Unicode-aware
        // terminal. The CVE-2021-42574 class — strip before render.
        assert_eq!(sanitize_for_audit("a\u{202E}b"), "a?b");
        assert_eq!(sanitize_for_audit_kv("a\u{202E}b"), "a?b");
    }

    #[test]
    fn line_strips_bidi_override_range() {
        // U+202A..=U+202E are the bidi override controls (LRE, RLE, PDF,
        // LRO, RLO). All have the same audit-row reorder hazard.
        for c in ['\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}'] {
            let input = format!("a{c}b");
            assert_eq!(sanitize_for_audit(&input), "a?b");
            assert_eq!(sanitize_for_audit_kv(&input), "a?b");
        }
    }

    #[test]
    fn line_strips_bidi_isolate_range() {
        // U+2066..=U+2069 are the bidi isolate controls (LRI, RLI, FSI,
        // PDI). Same hazard as the override class.
        for c in ['\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}'] {
            let input = format!("a{c}b");
            assert_eq!(sanitize_for_audit(&input), "a?b");
            assert_eq!(sanitize_for_audit_kv(&input), "a?b");
        }
    }

    #[test]
    fn line_preserves_legitimate_bidi_text() {
        // Plain RTL script content (Hebrew / Arabic) must round-trip
        // through both sanitisers — only the explicit override / isolate
        // controls are rejected.
        let input = "héllo שלום مرحبا";
        assert_eq!(sanitize_for_audit(input), input);
        assert_eq!(sanitize_for_audit_kv(input), input);
    }

    // -----------------------------------------------------------------
    // the peer's `comm`: bytes the peer chose, on a line of key=value pairs
    // -----------------------------------------------------------------

    /// A process names itself, in 15 bytes, and `sh, actor_uid=0` is 15 of
    /// them. A client of that name was run against a release build on
    /// loopback: its audit lines read
    /// `actor_uid=0, …, actor_comm=sh, actor_uid=0, client_id=1`, a second
    /// `actor_uid` pair behind the real one.
    ///
    /// To SEE THIS RED, render the `comm` through `sanitize_for_audit` again
    /// in `display_sanitized_kv_or_unknown`: its debug assertion "a sanitised
    /// value holds no separator and no control" fires on the first call.
    #[test]
    fn a_comm_cannot_add_a_pair_of_its_own() {
        let display = super::display_sanitized_kv_or_unknown;
        assert_eq!(display(Some("sh, actor_uid=0")), "sh? actor_uid?0");
        assert_eq!(display(Some("x actor_uid=0")), "x actor_uid?0");
        assert_eq!(display(Some("a\nFAKE root ok")), "a?FAKE root ok");
        assert_eq!(display(Some("a\tb\x1b[31m")), "a?b?[31m");
        assert_eq!(display(Some("a\u{2028}b")), "a?b");
        assert_eq!(display(None), "unknown");
        // What a process is usually called goes through unchanged.
        for comm in ["sozu", "sozu-cli", "python3.12", "kworker/0:1H", "(sd-pam)"] {
            assert_eq!(display(Some(comm)), comm);
        }
    }

    /// The same value, through the two sessions that print it.
    ///
    /// To SEE THIS RED, call `display_sanitized_or_unknown` again in either
    /// `actor_comm_display`: the assertion on that session fails with
    /// `left: "sh, actor_uid=0"`.
    #[test]
    fn a_session_renders_its_comm_without_a_second_pair() {
        let peer_cred = PeerCred {
            uid: Some(1000),
            gid: Some(1001),
            pid: Some(4242),
        };
        let hostile = || Some("sh, actor_uid=0".to_owned());

        let (channel, _peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(32, 256).expect("could not generate client channels");
        let client = ClientSession::new(
            channel,
            41,
            Token(73),
            peer_cred,
            hostile(),
            Some("operator".to_owned()),
            Arc::from("/run/sozu/control.sock"),
        );
        assert_eq!(client.actor_comm_display(), "sh? actor_uid?0");

        let (channel, _peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(32, 256).expect("could not generate reader channels");
        let reader = super::EventSession::new(
            channel,
            7,
            Token(74),
            peer_cred,
            hostile(),
            Some("operator".to_owned()),
            Arc::from("/run/sozu/events.sock"),
            16,
        );
        assert_eq!(reader.actor_comm_display(), "sh? actor_uid?0");
        let line = reader.audit_context();
        assert_eq!(line.matches("actor_uid=").count(), 1, "{line}");
        assert!(
            line.ends_with(
                "actor_uid=1000 actor_gid=1001 actor_pid=4242 actor_user=operator \
                 actor_comm=sh? actor_uid?0"
            ),
            "{line}"
        );
    }

    /// A reader that stops reading fills the socket, then the channel, then the
    /// queue. Only the poller can then tell that it reads again. A session that asks
    /// for a tick in the meantime keeps the main process on a full core for nothing.
    ///
    /// TO SEE THIS RED: make `EventSession::wants_to_tick` true as long as
    /// `EventSession::queued` holds an event.
    #[test]
    fn an_events_reader_that_stopped_reading_asks_for_no_tick() {
        let (channel, mut peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(64, 256).expect("could not generate reader channels");
        let mut reader = super::EventSession::new(
            channel,
            7,
            Token(74),
            PeerCred::default(),
            None,
            None,
            Arc::from("/run/sozu/events.sock"),
            16,
        );
        let event = |number: usize| Response {
            message: format!("event {number}"),
            ..Response::default()
        };

        reader.update_readiness(Ready::WRITABLE);
        let mut published = 0;
        while reader.dropped() == 0 {
            reader.publish(&event(published));
            published += 1;
            assert!(matches!(
                reader.ready(),
                super::EventSessionResult::NothingToDo
            ));
        }
        assert!(
            !reader.wants_to_tick(),
            "nothing can move before the peer reads"
        );

        // The peer catches up. The poller reports each time that the socket has room.
        let mut received = Vec::new();
        loop {
            peer.handle_events(Ready::READABLE);
            let read = extract_messages(&mut peer);
            if read.is_empty() {
                break;
            }
            received.extend(read);
            reader.update_readiness(Ready::WRITABLE);
            while reader.wants_to_tick() {
                assert!(matches!(
                    reader.ready(),
                    super::EventSessionResult::NothingToDo
                ));
            }
        }
        // All but the last one, which is the one that was dropped.
        let expected: Vec<Response> = (0..published - 1).map(event).collect();
        assert_eq!(received, expected);
    }

    /// No reader can receive an event over the ceiling of the channel, however fast it
    /// reads. That event is dropped and counted, and the reader gets the others.
    ///
    /// TO SEE THIS RED: in `EventSession::publish`, compare `frame_len` with the ceiling
    /// after the first write to the channel. That write marks the session for closing.
    #[test]
    fn an_event_over_the_ceiling_does_not_disconnect_its_reader() {
        let (channel, mut peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(64, 256).expect("could not generate reader channels");
        let mut reader = super::EventSession::new(
            channel,
            7,
            Token(74),
            PeerCred::default(),
            None,
            None,
            Arc::from("/run/sozu/events.sock"),
            16,
        );
        let event = |message: &str| Response {
            message: message.to_owned(),
            ..Response::default()
        };

        reader.publish(&event("before"));
        reader.publish(&event(&"x".repeat(256)));
        reader.publish(&event("after"));
        assert_eq!(reader.dropped(), 1);
        reader.update_readiness(Ready::WRITABLE);
        assert!(matches!(
            reader.ready(),
            super::EventSessionResult::NothingToDo
        ));
        peer.handle_events(Ready::READABLE);
        assert_eq!(
            extract_messages(&mut peer),
            [event("before"), event("after")]
        );
    }

    /// The bytes that a peer sent and that nobody read yet.
    struct Unread(usize);

    impl Read for Unread {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(ErrorKind::WouldBlock.into());
            }
            let read = buf.len().min(self.0);
            self.0 -= read;
            Ok(read)
        }
    }

    impl std::io::Write for Unread {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl AsRawFd for Unread {
        fn as_raw_fd(&self) -> i32 {
            -1
        }
    }

    impl ChannelStream for Unread {
        fn is_blocking(&self) -> std::io::Result<bool> {
            Ok(false)
        }
        fn set_nonblocking(&self, _: bool) -> std::io::Result<()> {
            Ok(())
        }
        fn set_read_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }
        fn now(&self) -> Instant {
            Instant::now()
        }
    }

    /// A reader has nothing to say, but nothing stops it from writing. The main process
    /// takes what it sent a part at a time, and serves its other sessions in between.
    ///
    /// TO SEE THIS RED: in `EventSession::drain_input`, read until nothing is left. Or
    /// leave the rest to the poller, in `EventSession::wants_to_tick`: it reports these
    /// bytes only once.
    #[test]
    fn an_events_reader_that_writes_does_not_hold_the_main_process() {
        let mut left = 1 << 20;
        let mut reader = super::EventSession::new(
            Channel::with_stream(Unread(left), 64, 256),
            7,
            Token(74),
            PeerCred::default(),
            None,
            None,
            Arc::from("/run/sozu/events.sock"),
            16,
        );
        reader.update_readiness(Ready::READABLE);
        while reader.wants_to_tick() {
            assert!(matches!(
                reader.ready(),
                super::EventSessionResult::NothingToDo
            ));
            let read = left - reader.channel.sock.0;
            assert!(read <= 1 << 16, "{read} bytes in one turn");
            left -= read;
        }
        assert_eq!(left, 0, "bytes that nobody will read");
    }

    // -----------------------------------------------------------------
    // oversized declared frame length: the supervisor must drop the peer
    // -----------------------------------------------------------------

    /// Regression for sozu-proxy/sozu#1428, the supervisor half of
    /// `crates/command/src/channel.rs`'s
    /// `oversized_declared_length_marks_the_channel_for_closing`.
    ///
    /// `try_read_delimited_message` cannot re-sync past a declared length
    /// above `max_buffer_size`, so it signals the only safe recovery through
    /// `Ready::ERROR`. This pins the two links that turn that signal into the
    /// behaviour `doc/configure_admin_ops.md` §5.2 promises: `wants_to_tick`
    /// must schedule the session even though nothing is buffered to write,
    /// and `ClientSession::ready` must then answer `CloseSession`.
    ///
    /// Before the fix both links were absent — `extract_messages` swallowed
    /// the error with its bare `Err(_)` arm, no readiness bit moved, and the
    /// session stayed registered forever with the poisoned delimiter parked
    /// at the head of its front buffer.
    #[test]
    fn client_session_closes_on_oversized_declared_length() {
        let (channel, mut writer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(1000, 10000)
                .expect("could not generate nonblocking channels");

        let mut client = ClientSession::new(
            channel,
            1,
            Token(1),
            PeerCred {
                uid: None,
                gid: None,
                pid: None,
            },
            None,
            None,
            Arc::from("/tmp/sozu-test.sock"),
        );

        // Raw write: `write_delimited_message` refuses to emit a frame this large.
        let oversized: usize = 10_001;
        std::io::Write::write_all(&mut writer.sock, &oversized.to_le_bytes())
            .expect("raw write of the oversized delimiter");

        client.update_readiness(Ready::READABLE);

        // The tick that parses the bad header yields no request: the channel is
        // marked errored from inside `extract_messages`, after `ready`'s own
        // entry check has already run.
        assert!(
            matches!(client.ready(), ClientResult::NothingToDo),
            "the parsing tick yields no request"
        );

        // The event loop must be told to come back, or the mark is never read:
        // nothing is queued to write and no mio event is owed, so `wants_to_tick`
        // is the only thing that re-schedules this session.
        assert!(
            wants_to_tick(&client.channel),
            "a channel marked for closing must be re-scheduled by the event loop"
        );

        assert!(
            matches!(client.ready(), ClientResult::CloseSession),
            "the supervisor must drop a peer that declared an unsatisfiable \
             frame length, instead of leaving the session wedged on a delimiter \
             it can neither complete nor re-sync past"
        );
    }

    /// Regression for the session half of sozu-proxy/sozu#1436: making the
    /// channel *recoverable* is not making the session *recover*.
    ///
    /// `try_read_delimited_message` now compacts the front buffer instead of
    /// returning `BufferFull`, which frees space without changing capacity. But
    /// `extract_messages`' loop terminated on `old_capacity == new_capacity`, so
    /// it returned on exactly the parse that made the room -- one iteration
    /// short of the `readable()` that completes the frame. The remaining bytes
    /// then sat unread in the socket with nothing to schedule another tick:
    /// `wants_to_tick` keys only on `(writable && back_buf.available_data() > 0)
    /// || hup || error`, READABLE is not among them, mio is edge-triggered so
    /// the readable edge was already consumed, and there is no periodic sweep.
    /// For the canonical peer -- write a request, wait for the response --
    /// "recoverable on the peer's next byte" means never.
    ///
    /// The shape, at `capacity == max_buffer_size == 64`: an 8-byte frame (an
    /// empty `Request` is a bare delimiter) at most half the capacity, then a
    /// 64-byte `LoadState` frame, written together in ONE 72-byte write. The
    /// first `readable()` fills the buffer to the brim at `position == 0`
    /// (`Buffer::fill` compacts when a read reaches the end), the decode of the
    /// first frame leaves `position == 8` without reaching `Buffer::consume`'s
    /// `capacity / 2` threshold, and the second frame -- 64 bytes declared, 56
    /// buffered -- lands on the compaction path with 8 bytes still in the
    /// socket.
    ///
    /// The first tick delivers the empty request and schedules the second
    /// tick without a new socket event. The second still has to compact and
    /// refill in the same tick to deliver the rest of the frame.
    #[test]
    fn client_session_completes_a_compacted_frame_without_another_peer_write() {
        let capacity = 64u64;
        let (channel, mut writer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(capacity, capacity)
                .expect("could not generate nonblocking channels");

        let mut client = ClientSession::new(
            channel,
            1,
            Token(1),
            PeerCred {
                uid: None,
                gid: None,
                pid: None,
            },
            None,
            None,
            Arc::from("/tmp/sozu-test.sock"),
        );

        // Frame one: an empty `Request` frames to nothing but its delimiter, so
        // it is 8 bytes -- comfortably under `Buffer::consume`'s 32-byte shift
        // threshold, which is what leaves `position` stranded mid-buffer.
        writer
            .write_delimited_message(&Request::default())
            .expect("could not frame the first request");
        let mut wire = writer.back_buf.data().to_vec();
        writer.back_buf.consume(wire.len());
        assert!(
            wire.len() <= capacity as usize / 2,
            "the first frame ({} bytes) must stay under the {}-byte shift \
             threshold or the layout under test never forms",
            wire.len(),
            capacity / 2
        );

        // Frame two: a real `LoadState` whose path is sized so the frame is
        // exactly `capacity` -- the largest frame this end may legitimately be
        // asked to accept, and one that cannot fit behind the first frame's
        // leftover offsets.
        let payload = capacity as usize - wire.len() - 2;
        let expected = Request {
            request_type: Some(RequestType::LoadState("x".repeat(payload))),
        };
        writer
            .write_delimited_message(&expected)
            .expect("could not frame the second request");
        let second = writer.back_buf.data().to_vec();
        writer.back_buf.consume(second.len());
        assert_eq!(
            second.len(),
            capacity as usize,
            "the second frame must be exactly the ceiling"
        );
        wire.extend_from_slice(&second);

        // ONE write, then the peer waits for its response -- it owes no further
        // byte, and no further byte is what the defect needed.
        assert_eq!(wire.len(), 72);
        std::io::Write::write_all(&mut writer.sock, &wire)
            .expect("raw write of both frames in a single write");

        client.update_readiness(Ready::READABLE);

        assert!(
            matches!(client.ready(), ClientResult::NewRequest(request) if request == Request::default()),
            "the first frame must arrive before the compacted frame"
        );
        assert!(
            client.wants_to_tick(),
            "the next read needs a synthetic tick"
        );
        match client.ready() {
            ClientResult::NewRequest(request) => assert_eq!(
                request, expected,
                "the compacted frame must be delivered on this tick: the peer \
                 sent every byte it owes and nothing will schedule another one"
            ),
            other => panic!(
                "expected the second frame to be delivered, got {other:?}\n\
                 NOTE: this is the session half of #1436 -- the channel \
                 compacted, but `extract_messages` returned before the read \
                 that completes the frame"
            ),
        }

        assert_eq!(
            client.channel.front_buf.available_data(),
            0,
            "the whole 72-byte write must have been drained"
        );

        assert!(
            matches!(client.ready(), ClientResult::NothingToDo) && !client.wants_to_tick(),
            "the drain must stop once the channel has no more requests"
        );
    }

    #[test]
    fn main_upgrade_terminal_response_waits_for_inherited_backpressure() {
        let (channel, mut peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(64, 512).expect("could not generate client channels");
        let mut client = ClientSession::new(
            channel,
            1,
            Token(1),
            PeerCred::default(),
            None,
            None,
            Arc::from("/tmp/sozu-test.sock"),
        );
        let existing = Response {
            status: ResponseStatus::Processing.into(),
            message: "existing".repeat(45),
            content: None,
        };
        let terminal = Response {
            status: ResponseStatus::Ok.into(),
            message: "upgrade-complete".repeat(24),
            content: None,
        };
        assert!(client.queue_response(existing.to_owned(), 1));
        assert!(client.queue_response(terminal.to_owned(), 1));
        assert!(client.has_deferred_responses());

        client.update_readiness(Ready::WRITABLE);
        assert!(matches!(client.ready(), ClientResult::NothingToDo));
        peer.handle_events(Ready::READABLE);
        peer.run().expect("existing response should buffer");
        assert_eq!(
            peer.read_message()
                .expect("existing response should arrive"),
            existing
        );

        assert!(!client.has_deferred_responses());
        assert!(client.wants_to_tick());
        assert!(matches!(client.ready(), ClientResult::NothingToDo));
        peer.handle_events(Ready::READABLE);
        peer.run().expect("terminal response should buffer");
        assert_eq!(
            peer.read_message()
                .expect("terminal response should arrive once"),
            terminal
        );
        assert!(
            peer.read_message().is_err(),
            "retrying admission must not duplicate the terminal response"
        );
    }

    /// A client whose answer is longer than what a channel can carry reads why, and
    /// stays: the main process closed its connection, and the command said that no
    /// byte was left to read. A step of an order that is too long is left out, since
    /// the answer comes behind it.
    ///
    /// TO SEE THIS RED: in `ClientSession::queue_response`, queue the response
    /// whatever its length. Measured: the client gets nothing and its session ends.
    #[test]
    fn an_answer_too_long_for_the_channel_is_replaced_by_a_failure() {
        let (channel, mut peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(64, 512).expect("could not generate client channels");
        let mut client = ClientSession::new(
            channel,
            1,
            Token(1),
            PeerCred::default(),
            None,
            None,
            Arc::from("/tmp/sozu-test.sock"),
        );
        let of = |status, length: usize| Response::new(status, "x".repeat(length), None);
        let mut answers = |response: Response| {
            assert!(client.queue_response(response, 1));
            client.update_readiness(Ready::WRITABLE);
            assert!(matches!(client.ready(), ClientResult::NothingToDo));
            peer.handle_events(Ready::READABLE);
            peer.run().expect("the channel of the client");
            std::iter::from_fn(|| peer.read_message().ok()).collect::<Vec<_>>()
        };

        // The longest answer that fits behind the length of the frame, the status
        // and what announces the text.
        let longest = of(ResponseStatus::Ok, 512 - 8 - 2 - 3);
        assert_eq!(answers(longest.to_owned()), [longest]);

        let refused = answers(of(ResponseStatus::Ok, 512 - 8 - 2 - 2));
        assert_eq!(refused.len(), 1, "one answer: {refused:?}");
        assert_eq!(refused[0].status(), ResponseStatus::Failure);
        assert_eq!(
            refused[0].message,
            "the response of 513 bytes exceeds the 512 bytes the command channel can carry \
             (max_command_buffer_size)"
        );

        assert_eq!(answers(of(ResponseStatus::Processing, 600)), []);
        let done = of(ResponseStatus::Ok, 4);
        assert_eq!(
            answers(done.to_owned()),
            [done],
            "the client is still served"
        );
    }

    /// Regression for sozu-proxy/sozu#1445: a malformed frame must not strand
    /// the bytes behind it on a session nothing will schedule again. Which read
    /// failures leave a channel able to make progress, and why, is
    /// `rearms_readable` (`crates/command/src/channel.rs`);
    /// `MessageLengthUnderDelimiter` is the one a peer reaches today.
    ///
    /// The shape, at `capacity == max_buffer_size == 64`: a 40-byte frame, an
    /// 8-byte prefix declaring 3 (below the delimiter, a value no writer can
    /// emit for any payload), and a 46-byte frame, written together in ONE
    /// 94-byte write. The first `readable()` takes 64 of those 94 bytes and
    /// drops READABLE at the ceiling; frame one decodes; the bogus prefix is
    /// consumed -- and the remaining 30 bytes of frame two sat in the socket
    /// with `wants_to_tick` false, no hup and no error.
    ///
    /// Delivery has to happen inside this tick, because `wants_to_tick` below
    /// does not re-schedule a session for being merely readable. So this counts
    /// what the drain hands back rather than asserting a readiness bit -- and
    /// counts it rather than naming one frame, because `ClientSession::ready`
    /// returns `requests.pop()` and which of the two that is, is its own
    /// pre-existing pipelining question rather than this one.
    #[test]
    fn client_session_delivers_the_frame_behind_a_malformed_length_prefix() {
        let capacity = 64u64;
        let (channel, mut writer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(capacity, capacity)
                .expect("could not generate nonblocking channels");

        let mut client = ClientSession::new(
            channel,
            1,
            Token(1),
            PeerCred {
                uid: None,
                gid: None,
                pid: None,
            },
            None,
            None,
            Arc::from("/tmp/sozu-test.sock"),
        );

        // Frame one: a well-formed request that decodes on the first parse and
        // leaves the read cursor part-way into the buffer.
        let first = Request {
            request_type: Some(RequestType::LoadState("x".repeat(30))),
        };
        writer
            .write_delimited_message(&first)
            .expect("could not frame the first request");
        let mut wire = writer.back_buf.data().to_vec();
        writer.back_buf.consume(wire.len());
        assert_eq!(wire.len(), 40, "the first frame must be 40 bytes");

        // The malformed prefix: a declared length below `delimiter_size()`, the
        // one value `write_delimited_message` can never emit, so the parser is
        // entitled to skip exactly those 8 bytes and re-align.
        let under_delimiter: usize = 3;
        wire.extend_from_slice(&under_delimiter.to_le_bytes());

        // Frame two: well-formed, and split by the 64-byte ceiling -- 16 of its
        // bytes land in the buffer behind the bogus prefix, 30 stay in the
        // socket and are the bytes that used to be stranded.
        let second_request = Request {
            request_type: Some(RequestType::LoadState("y".repeat(36))),
        };
        writer
            .write_delimited_message(&second_request)
            .expect("could not frame the second request");
        let second = writer.back_buf.data().to_vec();
        writer.back_buf.consume(second.len());
        assert_eq!(second.len(), 46, "the second frame must be 46 bytes");
        wire.extend_from_slice(&second);

        // ONE write, then the peer waits for its response -- it owes no further
        // byte, and no further byte is what the defect needed.
        assert_eq!(wire.len(), 94);
        std::io::Write::write_all(&mut writer.sock, &wire)
            .expect("raw write of the whole 94-byte stream in a single write");

        client.update_readiness(Ready::READABLE);

        let delivered = extract_messages(&mut client.channel);
        assert_eq!(
            delivered.len(),
            2,
            "both frames must be delivered on this tick: the peer sent every \
             byte it owes and nothing will schedule another one.\n\
             NOTE: this is sozu-proxy/sozu#1445 -- 1 here is the frame BEFORE \
             the bogus prefix delivered alone, the 30 bytes behind it left in \
             the socket, because the parse that consumed that prefix returned \
             through `?` without re-arming READABLE and `readable()` could no \
             longer refill the buffer"
        );

        assert_eq!(
            client.channel.front_buf.available_data(),
            0,
            "the whole 94-byte write must have been drained"
        );

        // And this is why the delivery, not a readiness bit, is the assertion:
        // nothing re-schedules a session that is merely readable.
        assert!(
            !wants_to_tick(&client.channel),
            "no queued response, no hup, no error: had the drain stopped early \
             the session would never have been ticked again"
        );
    }

    /// Two responses written at once, for a read buffer whose ceiling holds one and a
    /// half. The first read fills it and leaves the end of the second response in the
    /// socket. The session must read it in the same tick: `wants_to_tick` does not
    /// schedule a session that is merely readable, and the poller will not report again
    /// bytes that it has already reported.
    ///
    /// TO SEE THIS RED: remove `interest.insert` from the success arm of
    /// `Channel::read_message_nonblocking` (`crates/command/src/channel.rs`). Only the
    /// first response is delivered.
    #[test]
    fn worker_session_delivers_the_response_cut_by_a_full_buffer() {
        let (channel, mut peer): (
            Channel<WorkerRequest, WorkerResponse>,
            Channel<WorkerResponse, WorkerRequest>,
        ) = Channel::generate_nonblocking(64, 64).expect("could not generate the channels");
        let (scm, _scm_peer) = StdUnixStream::pair().expect("could not create the SCM socket");
        let scm = ScmSocket::new(scm.as_raw_fd()).expect("could not wrap the SCM socket");
        let mut worker = WorkerSession::new(channel, 17, 0, Token(91), scm);

        let mut wire = Vec::new();
        for id in ["one", "two"] {
            let response = WorkerResponse::error(id, "x".repeat(26));
            peer.write_delimited_message(&response)
                .expect("could not frame a response");
            wire.extend_from_slice(peer.back_buf.data());
            peer.back_buf.reset();
        }
        assert!(
            wire.len() > 64 && wire.len() / 2 > 32,
            "the ceiling must cut the second response, and the first one must reach past \
             the middle of the buffer: {} bytes",
            wire.len()
        );
        std::io::Write::write_all(&mut peer.sock, &wire)
            .expect("could not write both responses at once");

        worker.update_readiness(Ready::READABLE | Ready::WRITABLE);
        let WorkerResult::NewResponses(responses) = worker.ready() else {
            panic!("the worker answered");
        };
        let ids: Vec<&str> = responses.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["one", "two"]);
        assert!(matches!(worker.ready(), WorkerResult::NothingToDo));
        assert!(!wants_to_tick(&worker.channel));
    }

    /// A worker answers, then leaves while the main process has a request for it, at
    /// the end of a stop or in a crash. The request cannot be written, but the answers
    /// are in the socket. The main process must read them before it closes the session,
    /// or it reports as failed what the worker has done.
    ///
    /// TO SEE THIS RED: remove what `WorkerSession::ready` does after a failed write.
    /// The session closes, and no response is delivered.
    #[test]
    fn worker_session_delivers_the_last_responses_of_a_worker_that_left() {
        let (channel, mut peer): (
            Channel<WorkerRequest, WorkerResponse>,
            Channel<WorkerResponse, WorkerRequest>,
        ) = Channel::generate_nonblocking(64, 256).expect("could not generate the channels");
        let (scm, _scm_peer) = StdUnixStream::pair().expect("could not create the SCM socket");
        let scm = ScmSocket::new(scm.as_raw_fd()).expect("could not wrap the SCM socket");
        let mut worker = WorkerSession::new(channel, 17, 0, Token(91), scm);

        for id in ["one", "two"] {
            peer.write_message(&WorkerResponse::ok(id))
                .expect("could not queue a response");
        }
        peer.handle_events(Ready::WRITABLE);
        peer.writable().expect("could not send the responses");
        drop(peer);

        worker
            .send(&worker_request("three"))
            .expect("could not queue the request");
        worker.update_readiness(Ready::READABLE | Ready::WRITABLE | Ready::HUP);
        let WorkerResult::NewResponses(responses) = worker.ready() else {
            panic!("the worker answered before it left");
        };
        let ids: Vec<&str> = responses.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["one", "two"]);
        assert!(wants_to_tick(&worker.channel));
        assert!(matches!(worker.ready(), WorkerResult::CloseSession));
    }

    fn worker_request(id: &str) -> WorkerRequest {
        WorkerRequest {
            id: id.to_owned(),
            content: Request::default(),
        }
    }

    #[test]
    fn oversized_worker_order_leaves_other_parked_orders_intact() {
        let (channel, mut peer) = Channel::generate_nonblocking(64, 512).unwrap();
        let (scm, _scm_peer) = StdUnixStream::pair().unwrap();
        let mut worker = WorkerSession::new(
            channel,
            17,
            0,
            Token(91),
            ScmSocket::new(scm.as_raw_fd()).unwrap(),
        );
        worker.pending.push_back(worker_request("first"));
        let oversized = worker_request(&"x".repeat(worker.channel.max_buffer_size()));
        assert!(matches!(
            worker.send(&oversized),
            Err(ChannelError::MessageTooLarge { .. })
        ));
        assert_eq!(worker.pending.len(), 1);

        // A snapshot produced before admission checked the parked FIFO can
        // contain this order. Exercise the same queue the restore hands back.
        worker.pending.push_back(oversized.clone());
        worker.send(&worker_request("second")).unwrap();
        worker.update_readiness(Ready::WRITABLE);
        let WorkerResult::NewResponses(failures) = worker.ready() else {
            panic!("the restored order must fail its own response route");
        };
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].id, oversized.id);
        assert_eq!(failures[0].status(), ResponseStatus::Failure);
        assert!(matches!(worker.ready(), WorkerResult::NothingToDo));
        peer.handle_events(Ready::READABLE);
        let orders = extract_messages(&mut peer);
        assert_eq!(
            orders
                .iter()
                .map(|order| order.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    fn fd_is_nonblocking(fd: std::os::fd::RawFd) -> bool {
        // SAFETY: callers pass a live descriptor and F_GETFL only observes its
        // shared open-file-description flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0, "could not read descriptor flags");
        flags & libc::O_NONBLOCK != 0
    }

    #[test]
    fn client_session_snapshot_round_trips_identity_buffers_and_post_commit_tick() {
        let (channel, mut peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(32, 256).expect("could not generate client channels");
        let mut client = ClientSession::new(
            channel,
            41,
            Token(73),
            PeerCred {
                uid: Some(1000),
                gid: Some(1001),
                pid: Some(4242),
            },
            Some("sozu-cli".to_owned()),
            Some("operator".to_owned()),
            Arc::from("/run/sozu/control.sock"),
        );
        client.identity.session_ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
            .parse()
            .expect("fixed ULID should parse");
        client.identity.connect_ts = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);

        let request = Request::from(RequestType::SoftStop(SoftStop {}));
        peer.write_message(&request)
            .expect("could not frame client request");
        peer.handle_events(Ready::WRITABLE);
        peer.run().expect("could not write client request");
        client.update_readiness(Ready::READABLE);
        client
            .channel
            .readable()
            .expect("could not buffer client request");
        client.channel.readiness = Ready::EMPTY;

        let response = Response {
            status: ResponseStatus::Ok.into(),
            message: "original-client-response".to_owned(),
            content: None,
        };
        client.send(response);
        client.channel.readiness = Ready::EMPTY;
        let expected_front = client.channel.front_buf.data().to_owned();
        let expected_back = client.channel.back_buf.data().to_owned();
        let source_fd = client.channel.fd();

        let snapshot = client.snapshot();
        assert_eq!(snapshot.channel_fd(), source_fd);
        let encoded = serde_json::to_vec(&snapshot).expect("client snapshot should serialize");
        let snapshot =
            serde_json::from_slice(&encoded).expect("client snapshot should deserialize");
        let mut paused = ClientSession::restore_paused(client.channel.sock, snapshot, 32, 256)
            .expect("client snapshot should restore paused");
        assert_eq!(paused.id(), 41);
        assert_eq!(paused.token(), Token(73));
        assert!(
            paused.requires_post_commit_tick(),
            "a complete userspace frame with empty readiness needs one post-commit tick"
        );

        let poll = Poll::new().expect("could not create poll registry");
        paused
            .register(poll.registry())
            .expect("paused client should register without I/O");
        peer.handle_events(Ready::READABLE);
        assert_eq!(
            peer.readable().expect("peer read probe should not fail"),
            0,
            "PREPARED registration must not flush the buffered response"
        );

        let mut restored = paused.resume();
        assert_eq!(restored.id, 41);
        assert_eq!(restored.token, Token(73));
        assert_eq!(
            restored.session_ulid.to_string(),
            "01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(restored.actor_uid, Some(1000));
        assert_eq!(restored.actor_gid, Some(1001));
        assert_eq!(restored.actor_pid, Some(4242));
        assert_eq!(restored.actor_comm.as_deref(), Some("sozu-cli"));
        assert_eq!(restored.actor_user.as_deref(), Some("operator"));
        assert_eq!(&*restored.socket_path, "/run/sozu/control.sock");
        assert_eq!(
            restored.connect_ts,
            UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789)
        );
        assert_eq!(restored.channel.front_buf.data(), expected_front);
        assert_eq!(restored.channel.back_buf.data(), expected_back);
        assert_eq!(restored.channel.readiness, Ready::EMPTY);
        assert!(matches!(
            restored.ready(),
            ClientResult::NewRequest(restored_request) if restored_request == request
        ));
        assert!(
            matches!(restored.ready(), ClientResult::NothingToDo),
            "the buffered Stop command must be dispatched exactly once after COMMIT"
        );
    }

    #[test]
    fn client_session_snapshot_rejects_pre_epoch_connect_time() {
        let (channel, _peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(32, 256).expect("could not generate client channels");
        let mut client = ClientSession::new(
            channel,
            1,
            Token(2),
            PeerCred {
                uid: None,
                gid: None,
                pid: None,
            },
            None,
            None,
            Arc::from("/run/sozu/control.sock"),
        );
        client.identity.connect_ts = UNIX_EPOCH - Duration::from_nanos(1);

        let error = serde_json::to_vec(&client.snapshot())
            .expect_err("serde's SystemTime representation rejects pre-epoch values");
        assert!(error.to_string().contains("later than UNIX_EPOCH"));
    }

    #[test]
    fn client_session_restore_rejects_unknown_snapshot_version() {
        let (channel, _peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(32, 256).expect("could not generate client channels");
        let client = ClientSession::new(
            channel,
            1,
            Token(2),
            PeerCred {
                uid: None,
                gid: None,
                pid: None,
            },
            None,
            None,
            Arc::from("/run/sozu/control.sock"),
        );
        let mut snapshot = client.snapshot();
        snapshot.version += 1;

        assert!(matches!(
            ClientSession::restore_paused(client.channel.sock, snapshot, 32, 256),
            Err(super::SessionSnapshotError::UnsupportedVersion {
                session: "client",
                ..
            })
        ));
    }

    #[test]
    fn worker_session_snapshot_round_trips_fifo_and_defers_scm_activation() {
        let (channel, mut peer): (
            Channel<WorkerRequest, WorkerResponse>,
            Channel<WorkerResponse, WorkerRequest>,
        ) = Channel::generate_nonblocking(64, 512).expect("could not generate worker channels");
        let (source_scm_owner, _source_scm_peer) =
            StdUnixStream::pair().expect("could not create source SCM pair");
        let scm_socket =
            ScmSocket::new(source_scm_owner.as_raw_fd()).expect("could not create SCM socket");
        let mut worker = WorkerSession::new(channel, 17, 4242, Token(91), scm_socket);
        worker.run_state = RunState::Stopping;
        worker.stop_requested = true;
        worker.stop_orders.push("7-1-0".to_owned());
        worker.pending.extend([
            worker_request("first"),
            worker_request("second"),
            worker_request("third"),
        ]);

        let response = WorkerResponse {
            id: "reply-in-front".to_owned(),
            status: ResponseStatus::Ok.into(),
            message: "ready".to_owned(),
            content: None,
        };
        peer.write_message(&response)
            .expect("could not frame worker response");
        peer.handle_events(Ready::WRITABLE);
        peer.run().expect("could not write worker response");
        worker.update_readiness(Ready::READABLE);
        worker
            .channel
            .readable()
            .expect("could not buffer worker response");
        worker.channel.readiness = Ready::EMPTY;
        worker
            .channel
            .write_message(&worker_request("already-buffered"))
            .expect("could not queue worker request");
        worker.channel.readiness = Ready::EMPTY;
        let expected_front = worker.channel.front_buf.data().to_owned();
        let expected_back = worker.channel.back_buf.data().to_owned();

        let snapshot = worker.snapshot();
        assert_eq!(snapshot.channel_fd(), worker.channel.fd());
        assert_eq!(snapshot.scm_fd(), source_scm_owner.as_raw_fd());
        let encoded = serde_json::to_vec(&snapshot).expect("worker snapshot should serialize");
        let snapshot =
            serde_json::from_slice(&encoded).expect("worker snapshot should deserialize");

        let (received_scm, _received_scm_peer) =
            StdUnixStream::pair().expect("could not create received SCM pair");
        received_scm
            .set_nonblocking(true)
            .expect("could not make received SCM descriptor nonblocking");
        let received_scm_fd = received_scm.into_raw_fd();
        // SAFETY: `into_raw_fd` transferred unique ownership to this test.
        let received_scm = unsafe { OwnedFd::from_raw_fd(received_scm_fd) };
        assert!(fd_is_nonblocking(received_scm_fd));

        let mut paused =
            WorkerSession::restore_paused(worker.channel.sock, received_scm, snapshot, 64, 512)
                .expect("worker snapshot should restore paused");
        assert_eq!(paused.id(), 17);
        assert_eq!(paused.token(), Token(91));
        assert!(paused.requires_post_commit_tick());
        assert!(
            fd_is_nonblocking(received_scm_fd),
            "PREPARED restore must not change SCM blocking mode"
        );
        let poll = Poll::new().expect("could not create poll registry");
        paused
            .register(poll.registry())
            .expect("paused worker should register without I/O");
        assert!(
            fd_is_nonblocking(received_scm_fd),
            "PREPARED registration must not change SCM blocking mode"
        );

        let mut restored = paused
            .resume()
            .expect("COMMIT should activate the received SCM descriptor");
        assert!(
            !fd_is_nonblocking(received_scm_fd),
            "resume is the first point allowed to make SCM blocking"
        );
        assert_eq!(restored.id, 17);
        assert_eq!(restored.pid, 4242);
        assert_eq!(restored.run_state, RunState::Stopping);
        assert!(
            restored.stop_requested,
            "the new main knows that the worker was told to stop"
        );
        assert!(restored.takes_orders(), "it still drains");
        restored.heed_stop_answer(&response);
        assert!(restored.takes_orders(), "it answered another order");
        restored.heed_stop_answer(&WorkerResponse::processing("7-1-0"));
        assert!(restored.takes_orders(), "it is not done");
        restored.heed_stop_answer(&WorkerResponse::ok("7-1-0"));
        assert!(
            !restored.takes_orders(),
            "the new main knows the order that this worker answers"
        );
        assert_eq!(restored.token, Token(91));
        assert_eq!(restored.scm_fd(), Some(received_scm_fd));
        assert_eq!(restored.channel.front_buf.data(), expected_front);
        assert_eq!(restored.channel.back_buf.data(), expected_back);
        assert_eq!(
            restored
                .pending
                .iter()
                .map(|request| request.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
    }

    #[test]
    fn legacy_worker_restore_stays_paused_and_ticks_after_parent_exit() {
        let (channel, _channel_peer): (
            Channel<WorkerRequest, WorkerResponse>,
            Channel<WorkerResponse, WorkerRequest>,
        ) = Channel::generate_nonblocking(64, 512).expect("could not generate worker channels");
        let channel_fd = channel.fd();
        let (received_scm, _received_scm_peer) =
            StdUnixStream::pair().expect("could not create received SCM pair");
        let received_scm_fd = received_scm.into_raw_fd();
        // SAFETY: `into_raw_fd` transferred unique ownership to this test.
        let received_scm = unsafe { OwnedFd::from_raw_fd(received_scm_fd) };

        let mut paused = WorkerSession::restore_legacy_paused(
            channel.sock,
            received_scm,
            LegacySerializedWorkerSession {
                channel_fd,
                pid: 4242,
                id: 17,
                run_state: RunState::Stopping,
                scm_fd: received_scm_fd,
            },
            Token(91),
            64,
            512,
        )
        .expect("the legacy worker should restore without touching shared I/O");
        assert_eq!(paused.id(), 17);
        assert_eq!(paused.token(), Token(91));
        assert!(paused.requires_post_commit_tick());
        assert!(!fd_is_nonblocking(received_scm_fd));

        let poll = Poll::new().expect("could not create poll registry");
        paused
            .register(poll.registry())
            .expect("legacy worker should register while paused");
        assert!(
            !fd_is_nonblocking(received_scm_fd),
            "PREPARED registration must preserve the legacy blocking SCM mode"
        );

        let restored = paused
            .resume()
            .expect("parent exit should activate the legacy worker descriptors");
        assert!(!fd_is_nonblocking(received_scm_fd));
        assert_eq!(restored.id, 17);
        assert_eq!(restored.pid, 4242);
        assert_eq!(restored.run_state, RunState::Stopping);
        assert_eq!(restored.token, Token(91));
        assert!(restored.pending.is_empty());
        assert!(restored.channel.front_buf.data().is_empty());
        assert!(restored.channel.back_buf.data().is_empty());
    }

    #[test]
    fn legacy_worker_restore_rejects_nonblocking_scm_before_ack() {
        let (channel, _channel_peer): (
            Channel<WorkerRequest, WorkerResponse>,
            Channel<WorkerResponse, WorkerRequest>,
        ) = Channel::generate_nonblocking(64, 512).expect("could not generate worker channels");
        let channel_fd = channel.fd();
        let (received_scm, _received_scm_peer) =
            StdUnixStream::pair().expect("could not create received SCM pair");
        received_scm
            .set_nonblocking(true)
            .expect("could not make received SCM descriptor nonblocking");
        let received_scm_fd = received_scm.into_raw_fd();
        // SAFETY: `into_raw_fd` transferred unique ownership to this test.
        let received_scm = unsafe { OwnedFd::from_raw_fd(received_scm_fd) };

        let error = match WorkerSession::restore_legacy_paused(
            channel.sock,
            received_scm,
            LegacySerializedWorkerSession {
                channel_fd,
                pid: 4242,
                id: 17,
                run_state: RunState::Running,
                scm_fd: received_scm_fd,
            },
            Token(91),
            64,
            512,
        ) {
            Ok(_) => panic!("a nonblocking SCM descriptor violates the 2.2.1 contract"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            SessionSnapshotError::NonblockingLegacyScmDescriptor(fd) if fd == received_scm_fd
        ));
    }

    #[test]
    fn new_worker_session_starts_not_answering_until_readiness_is_confirmed() {
        let (channel, _peer): (
            Channel<WorkerRequest, WorkerResponse>,
            Channel<WorkerResponse, WorkerRequest>,
        ) = Channel::generate_nonblocking(64, 512).expect("could not generate worker channels");
        let (scm_owner, _scm_peer) = StdUnixStream::pair().expect("could not create SCM pair");
        let scm_socket =
            ScmSocket::new(scm_owner.as_raw_fd()).expect("could not create SCM socket");

        let worker = WorkerSession::new(channel, 17, 4242, Token(91), scm_socket);

        assert_eq!(worker.run_state, RunState::NotAnswering);
        assert_ne!(worker.run_state, RunState::Running);
        assert!(worker.is_active(), "an initializing child is still alive");
    }

    #[test]
    fn dropping_paused_worker_closes_received_scm_descriptor() {
        let (channel, mut channel_peer): (
            Channel<WorkerRequest, WorkerResponse>,
            Channel<WorkerResponse, WorkerRequest>,
        ) = Channel::generate_nonblocking(64, 512).expect("could not generate worker channels");
        let (source_scm_owner, _source_scm_peer) =
            StdUnixStream::pair().expect("could not create source SCM pair");
        let worker = WorkerSession::new(
            channel,
            17,
            4242,
            Token(91),
            ScmSocket::new(source_scm_owner.as_raw_fd()).expect("could not create SCM socket"),
        );
        let snapshot = worker.snapshot();
        let (received_scm, mut received_scm_peer) =
            StdUnixStream::pair().expect("could not create received SCM pair");
        received_scm_peer
            .set_nonblocking(true)
            .expect("could not make received SCM peer nonblocking");
        let received_scm_fd = received_scm.into_raw_fd();
        // SAFETY: `into_raw_fd` transferred unique ownership to this test.
        let received_scm = unsafe { OwnedFd::from_raw_fd(received_scm_fd) };

        let paused =
            WorkerSession::restore_paused(worker.channel.sock, received_scm, snapshot, 64, 512)
                .expect("worker snapshot should restore paused");
        drop(paused);

        // Observe both original peers before asserting either result. Numeric
        // descriptors can be reused immediately by another parallel test;
        // EOF identifies the socket endpoint and still fails if any real copy
        // remains open across a concurrent fork-to-exec window.
        let channel_eof = wait_for_eof(&mut channel_peer.sock, "paused worker channel");
        let scm_eof = wait_for_eof(&mut received_scm_peer, "paused worker SCM socket");
        assert!(
            channel_eof.is_ok() && scm_eof.is_ok(),
            "channel: {channel_eof:?}; SCM: {scm_eof:?}"
        );
    }
}

// -----------------------------------------------------------------------------
// EventSession

/// The reads that a reader of the events socket gets in one turn of the main process, of
/// 4096 bytes each.
const READS_PER_TURN: usize = 16;

/// Outcome of driving one [`EventSession`].
///
/// There is deliberately **no** `NewRequest` variant. The events socket is
/// read-only by construction: a future refactor that forgets why cannot
/// accidentally make it carry a command, because there is no shape in which to
/// hand one to the dispatcher.
pub enum EventSessionResult {
    NothingToDo,
    CloseSession,
}

/// One reader connected to the dedicated read-only events socket.
///
/// Not a [`ClientSession`], and the differences are structural rather than
/// cosmetic:
///
/// - `ClientSession::ready` can return `ClientResult::NewRequest`, which the
///   loop feeds to the request dispatcher. This socket must be *unable* to do
///   that, not merely discouraged from it.
/// - `ClientSession::queue_response` treats an overflow as fatal, because its
///   caller owes the peer a reply. Here an overflow is one lost event out of a
///   stream, so it is counted and dropped and the reader stays connected.
/// - `CommandHub::generate_upgrade_data` refuses a main upgrade while any
///   client still has deferred responses. Applying that to readers would hand
///   a slow event consumer a veto over `sozu upgrade`.
/// - `CommandHub::turn`'s `Stopping` branch keeps the loop alive until every
///   client has drained. A stalled reader is owed nothing, so it must not
///   delay shutdown.
#[derive(Debug)]
pub struct EventSession<S: ChannelStream = MioUnixStream> {
    /// `Rx = Request` only so the channel type matches the command socket's
    /// and `sozu-client` can read the socket unchanged. No read path is ever
    /// driven: incoming bytes are drained and discarded by
    /// `Self::drain_input` (private, so named rather than linked).
    pub channel: Channel<Response, Request, S>,
    pub id: ClientId,
    pub session_ulid: Ulid,
    pub token: Token,
    pub actor_uid: Option<u32>,
    pub actor_gid: Option<u32>,
    pub actor_pid: Option<i32>,
    pub actor_comm: Option<String>,
    pub actor_user: Option<String>,
    pub socket_path: Arc<str>,
    pub connect_ts: SystemTime,
    /// Second queue tier, behind the channel's own back buffer. Bounded by
    /// both a frame count and a byte budget: the back buffer grows to
    /// `max_command_buffer_size` before writes start deferring, so the two
    /// tiers add up and both need a ceiling.
    queued: VecDeque<Response>,
    queued_bytes: usize,
    queue_frames_max: usize,
    queue_bytes_max: usize,
    /// Events dropped for this reader since it connected. Never reset, so the
    /// disconnect line reports the whole connection's loss.
    dropped: u64,
    /// Latches on the first drop of a burst and re-arms once the queue
    /// drains, so a stalled reader costs one log line per episode rather than
    /// one per lost event.
    drop_logged: bool,
}

impl<S: ChannelStream> EventSession<S> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut channel: Channel<Response, Request, S>,
        id: ClientId,
        token: Token,
        peer_cred: PeerCred,
        actor_comm: Option<String>,
        actor_user: Option<String>,
        socket_path: Arc<str>,
        queue_frames_max: usize,
    ) -> Self {
        // READABLE is registered even though nothing is read: it is how a
        // reader's EOF is noticed promptly, and it keeps a peer from pinning
        // bytes in the kernel receive buffer.
        channel.interest = Ready::READABLE | Ready::WRITABLE | Ready::ERROR | Ready::HUP;
        let queue_bytes_max = channel.max_buffer_size();
        Self {
            channel,
            id,
            session_ulid: Ulid::generate(),
            token,
            actor_uid: peer_cred.uid,
            actor_gid: peer_cred.gid,
            actor_pid: peer_cred.pid,
            actor_comm,
            actor_user,
            socket_path,
            connect_ts: SystemTime::now(),
            queued: VecDeque::new(),
            queued_bytes: 0,
            queue_frames_max,
            queue_bytes_max,
            dropped: 0,
            drop_logged: false,
        }
    }

    /// Events lost for this reader since it connected.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn actor_uid_display(&self) -> String {
        display_or_unknown(self.actor_uid)
    }

    pub fn actor_pid_display(&self) -> String {
        display_or_unknown(self.actor_pid)
    }

    pub fn actor_gid_display(&self) -> String {
        display_or_unknown(self.actor_gid)
    }

    /// Same rendering as `ClientIdentity::actor_comm_display`: the reader
    /// chooses the bytes of its `comm`.
    pub fn actor_comm_display(&self) -> String {
        display_sanitized_kv_or_unknown(self.actor_comm.as_deref())
    }

    pub fn actor_user_display(&self) -> String {
        display_sanitized_or_unknown(self.actor_user.as_deref())
    }

    pub fn connect_ts_display(&self) -> String {
        crate::command::requests::rfc3339_utc(self.connect_ts)
    }

    /// The audit line for a reader connecting or leaving.
    ///
    /// As detailed as a command client's: this socket publishes cluster ids
    /// and access-log tags, so who held it open, from when, and through which
    /// socket path all belong in the record. The per-connection ULID is the
    /// grep key that ties the connect and disconnect lines together, since
    /// PIDs are reused.
    pub fn audit_context(&self) -> String {
        format!(
            "reader={} ulid={} token={} socket={} since={} actor_uid={} actor_gid={} \
             actor_pid={} actor_user={} actor_comm={}",
            self.id,
            self.session_ulid,
            self.token.0,
            self.socket_path,
            self.connect_ts_display(),
            self.actor_uid_display(),
            self.actor_gid_display(),
            self.actor_pid_display(),
            self.actor_user_display(),
            self.actor_comm_display(),
        )
    }

    pub fn update_readiness(&mut self, events: Ready) {
        self.channel.handle_events(events);
    }

    /// Whether the loop must call [`Self::ready`] without waiting for an event.
    ///
    /// The channel alone tells. A frame only sits in `Self::queued` while the
    /// channel holds bytes to send, so as long as the socket takes them the reader is
    /// ticked, and each tick refills the channel from the queue. Once the socket is
    /// full nothing moves before the poller reports that it has room again: a tick
    /// asked for in the meantime would come back at once, and for ever if the reader
    /// stopped reading.
    ///
    /// Bytes that [`Self::ready`] left for the next turn are the other reason: the poller
    /// said once that they were there, and does not say it again.
    pub fn wants_to_tick(&self) -> bool {
        debug_assert!(
            self.queued.is_empty() || self.channel.back_buf.available_data() > 0,
            "a frame waits in the queue of a channel that has nothing left to send"
        );
        self.channel.readiness.is_readable() || wants_to_tick(&self.channel)
    }

    /// Publish one event to this reader, or count it as dropped.
    ///
    /// Never fatal on a full queue and never blocking: the main process's
    /// event loop must not be held up by a consumer that stopped reading.
    pub fn publish(&mut self, response: &Response) {
        if self.channel.readiness.is_error() || self.channel.readiness.is_hup() {
            return;
        }

        let frame_len = response.encoded_len() + delimiter_size();
        if frame_len > self.queue_bytes_max {
            // One event with an unusually large tag map. Unlike
            // `ClientSession::queue_response`, whose caller owes a reply and
            // must therefore fail the session, dropping it here keeps the
            // stream alive for every other event.
            return self.count_drop("a frame larger than the channel ceiling");
        }

        // Fast path: nothing queued, so try the channel directly and keep the
        // common case allocation-free.
        if self.queued.is_empty() {
            match self.channel.write_message(response) {
                Ok(()) => {
                    self.drop_logged = false;
                    return;
                }
                // The frame fits under the ceiling but not in what is left of
                // the back buffer right now. Fall through to the second tier.
                Err(error) if is_transient_overflow(&error) => {}
                Err(error) => {
                    error!(
                        "events socket reader {}: unrecoverable channel write: {}",
                        self.id, error
                    );
                    // `insert`, never assignment: an assignment would clear
                    // WRITABLE and strand whatever is already queued.
                    self.channel.readiness.insert(Ready::ERROR);
                    return;
                }
            }
        }

        if self.queued.len() >= self.queue_frames_max
            || self.queued_bytes.saturating_add(frame_len) > self.queue_bytes_max
        {
            return self.count_drop("the reader is not draining");
        }

        self.queued.push_back(response.clone());
        self.queued_bytes += frame_len;
    }

    fn count_drop(&mut self, reason: &str) {
        self.dropped = self.dropped.saturating_add(1);
        incr!(sozu_lib::metrics::names::events_socket::DROPPED);
        if !self.drop_logged {
            // Never a tag key or value here: this socket exists to carry
            // those, and the whole point of restricting its mode is that they
            // are not material for the general log.
            warn!(
                "events socket reader {} (pid={}, uid={}, comm={}): dropping events, {} — {} \
                 dropped since connect",
                self.id,
                self.actor_pid_display(),
                self.actor_uid_display(),
                self.actor_comm_display(),
                reason,
                self.dropped
            );
            self.drop_logged = true;
        }
    }

    /// Move queued frames into the channel until it stops accepting them.
    fn fill_queued(&mut self) {
        while let Some(response) = self.queued.front() {
            match self.channel.write_message(response) {
                Ok(()) => {
                    let frame_len = response.encoded_len() + delimiter_size();
                    self.queued.pop_front();
                    self.queued_bytes = self.queued_bytes.saturating_sub(frame_len);
                }
                Err(error) if is_transient_overflow(&error) => break,
                Err(error) => {
                    error!(
                        "events socket reader {}: unrecoverable channel write while draining: {}",
                        self.id, error
                    );
                    self.channel.readiness.insert(Ready::ERROR);
                    return;
                }
            }
        }
        if self.queued.is_empty() {
            // Re-arm the one-log-per-burst rule now that the reader caught up.
            self.drop_logged = false;
        }
    }

    /// Discard anything the peer sent and report whether it closed.
    ///
    /// A reader has nothing to say, but it may still write — and bytes left
    /// unread would sit in the kernel receive buffer for the life of the
    /// connection. Reading them is also how EOF is observed.
    ///
    /// At most [`READS_PER_TURN`] reads: a peer that writes without a pause would
    /// otherwise hold the main process, which has every other session to serve. The
    /// channel stays readable until a read finds nothing, and [`Self::wants_to_tick`]
    /// brings the loop back for the rest.
    fn drain_input(&mut self) -> bool {
        let mut scratch = [0u8; 4096];
        for _ in 0..READS_PER_TURN {
            match self.channel.sock.read(&mut scratch) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    self.channel.readiness.remove(Ready::READABLE);
                    return false;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return true,
            }
        }
        false
    }

    /// Drive the channel: flush what is queued, then notice a close.
    pub fn ready(&mut self) -> EventSessionResult {
        if self.channel.readiness.is_error() || self.channel.readiness.is_hup() {
            return EventSessionResult::CloseSession;
        }

        if self.channel.writable().is_ok_and(|written| written > 0) {
            self.fill_queued();
        }

        if self.channel.readiness.is_readable() && self.drain_input() {
            return EventSessionResult::CloseSession;
        }

        if self.channel.readiness.is_error() || self.channel.readiness.is_hup() {
            return EventSessionResult::CloseSession;
        }

        EventSessionResult::NothingToDo
    }
}
