# Sōzu unix-socket protocol

This document describes the wire format used between Sōzu's master process
and its CLI clients over the `command_socket` unix domain socket configured
in the main TOML. The reference client is the `sozu` binary itself in
client mode; third-party clients can be written against the protobuf
schema using any language with a `prost`-compatible code generator.

It addresses [#1155](https://github.com/sozu-proxy/sozu/issues/1155).

> **Status**: structural reference. The protobuf schema in
> `crates/command/src/command.proto` is the source of truth; this document
> covers the framing, lifecycle, and authentication discipline that are
> not directly captured by the schema. Wire-level field numbers and
> message shapes are best read straight from
> [`crates/command/src/command.proto`](../crates/command/src/command.proto).

## At a glance

- **Transport**: unix domain stream socket (`AF_UNIX`, `SOCK_STREAM`),
  mode `0o600` by default, configurable with `command_socket_mode`.
- **Authentication**: the UID of the peer, read with `SO_PEERCRED` at
  `accept(2)` time and checked on every request against the optional
  `command_allowed_uids` allowlist. The socket file permission is itself a
  coarse gate; UIDs that pass kernel-level access control still face the
  allowlist.
- **Framing**: 8-byte little-endian length-prefix followed by a protobuf
  message. The length value includes the prefix itself.
- **Message types**: `Request` (client → master) and `Response` (master
  → client), both `oneof`-typed in [`crates/command/src/command.proto`](../crates/command/src/command.proto).
- **File-descriptor passing**: a separate side-band channel uses
  `SCM_RIGHTS` (see `crates/command/src/scm_socket.rs`) to hand off listener
  fds during hot upgrades. Regular CLI traffic does not use SCM.
  Received descriptors are close-on-exec (`MSG_CMSG_CLOEXEC`): the main
  process forks and execs the new worker while it holds the listeners it
  received from the retiring one, and they reach that worker over SCM only.
  A descriptor that must cross `exec` (channels, state and upgrade files, the
  command socket) has `FD_CLOEXEC` cleared explicitly by
  `util::disable_close_on_exec` in `crates/bin/`, for that one hand-off only: the
  main end of a worker's SCM socket and channel lose the flag in
  `CommandHub::disable_cloexec_before_upgrade`, for every worker session the
  next main adopts (a `Stopping` one is still draining and needs its command
  channel), and it is set back by `PausedCommandHub::enable_cloexec_after_upgrade`
  in the new main before it reports `PREPARED`, or by
  `CommandHub::enable_cloexec_after_upgrade` in the old main when the upgrade
  failed. The new main closes its upgrade file and confirmation channel once
  used, and a worker its state file once read.
  `crates/bin/tests/upgrade_fd_inheritance_e2e.rs` fails when two sozu processes
  share a socket after worker and main upgrades.

### Worker exit handles in main-upgrade protocol v3

The private main-to-main transfer socket carries Linux worker pidfds as
`SCM_RIGHTS` on the initial bytes of the JSON snapshot, one byte per batch
of up to 200 descriptors. Each worker without confirmed exit declares
`has_exit_handle: true` and supplies one descriptor in snapshot order.
A retained stopped record with confirmed exit carries its channels and
routes with no pidfd.
The replacement validates the count and descriptor type before
`PREPARED` and keeps its copies close-on-exec. `PREPARED` carries the
validated count in optional protobuf field 9 (`worker_exit_handles`). If
there are any worker records, the sender requires the field to be present
and equal the number of descriptors sent, including an explicit zero when
all retained workers have exited.

Older v3 readers discard the ancillary data and omit field 9. Older v3
senders, v2 and legacy handoffs cannot supply worker pidfds. A handoff
carrying a running fleet fails before transfer of authority in either
case. A transactional candidate started with inherited `SIGCHLD=SIG_IGN`
makes the refusal visible on the private channels and waits for the
historical sender's abort signal or parent exit. This reserves the
candidate PID through the sender's numeric signal. Use a controlled
service restart for these peers or on platforms without Linux worker
pidfds.

## Wire frame

Each frame on the wire is:

```
+--------------------------+----------------------+
| length: u64 little-endian| protobuf payload     |
| (8 bytes)                | (length − 8 bytes)   |
+--------------------------+----------------------+
```

- `length` is `sizeof(usize)` bytes — 8 on every supported platform
  (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
  `x86_64-unknown-freebsd`).
- `length` is the **total** frame length **including** the prefix
  itself. A 100-byte protobuf body has `length = 108`.
- The receiver bounds `length` by `max_buffer_size` (default 2 MB,
  configured via the `max_command_buffer_size` global TOML key) to
  defeat allocation-pressure attacks. Frames declaring a length above
  the cap are rejected with `MessageTooLarge`: the master logs an error
  and closes the connection, and a worker that gets one from the master
  logs an error and stops (see
  [`configure_admin_ops.md`](configure_admin_ops.md) §5.2).

The reference Rust implementation lives at
[`crates/command/src/channel.rs`](../crates/command/src/channel.rs); the helpers
`Channel::write_message`, `Channel::read_message`, and the
`delimiter_size()` constant are the entry points.

## Message types

### Client → master (`Request`)

```
message Request {
  oneof request_type {
    SubscribeEvents           subscribe_events           = 10;
    Cluster                   add_cluster                = 13;
    string                    remove_cluster             = 14;
    RequestHttpFrontend       add_http_frontend          = 15;
    AddCertificate            add_certificate            = 19;
    ReplaceCertificate        replace_certificate        = 20;
    RemoveCertificate         remove_certificate         = 21;
    AddBackend                add_backend                = 24;
    HttpListenerConfig        add_http_listener          = 26;
    HttpsListenerConfig       add_https_listener         = 27;
    UpdateHttpListenerConfig  update_http_listener       = 47;
    uint64                    set_max_connections_per_ip = 50;
    SetHealthCheck            set_health_check           = 52;
    ReplaceHttpFrontend       replace_http_frontend      = 83;
    ReplaceHttpFrontend       replace_https_frontend     = 84;
    RequestHttpFrontend       add_http_frontend_with_weighted_clusters = 85;
    // … see crates/command/src/command.proto for the full set
  }
}
```

Some frontends have verbs of their own, such as `add_http_frontend_with_weighted_clusters`
for one whose requests several clusters share. The message is the same, and a worker that
does not know the field cannot decode the request, where it would route the frontend
otherwise in silence. The main process moves a frontend to the verb that its fields call for,
so `add_http_frontend` works for them all. A Rust program chooses the verb with
`RequestType::add_http_frontend`, `add_https_frontend`, `replace_http_frontend` and
`replace_https_frontend`.

Neither message has an id. Send one request, wait for its terminal
response, then send the next: the responses to several outstanding
requests can come in another order.

### Master → client (`Response`)

```
message Response {
  required ResponseStatus status   = 1;  // OK, PROCESSING, FAILURE
  required string message          = 2;  // free-form diagnostic
  optional ResponseContent content = 3;  // oneof — see command.proto
}
```

`ResponseStatus::PROCESSING` tells the progress of a request that takes
time, such as one that the master sends to the workers. The terminal
response is `OK` or `FAILURE`.

## Lifecycle

### Connect

```
client                                      master
  | --- connect(unix:/var/lib/sozu.sock) ----> |
  | <-- accept (kernel SO_PEERCRED captures UID) |
```

If the UID of the client is not in `command_allowed_uids` (when set), the
connection stays open, the master answers each of its requests with
`FAILURE`, and the [audit trail](observability.md#refused-requests) says so.

### Request / response

```
client                                      master
  | --- Request{add_cluster=Cluster{...}} ---> |
  | <-- Response{status=PROCESSING}            |
  | <-- Response{status=OK}                    |
```

Some verbs fan out to N workers. The master sends zero or more
`PROCESSING` responses, whose number does not follow that of the workers,
then one terminal `OK` / `FAILURE` once the replies are aggregated.

### Subscribe events (server-push)

```
client                                      master
  | --- Request{subscribe_events} -----------> |
  | <-- Response{status=PROCESSING, message="main", content=Event{...}} |
  | <-- Response{status=PROCESSING, message="0", content=Event{...}}    |
  | … indefinite stream of events              |
```

There is no terminal response: events come until the connection closes.
`message` is `main` for an event of the master, or the id of the worker
that sent it.

Event delivery uses the same frame format. The `EventKind` variants
emitted by the audit-log family (`CLUSTER_ADDED`, `FRONTEND_REMOVED`,
`FRONTEND_REPLACED`, `LISTENER_UPDATED`, `MAIN_UPGRADED`, etc.) are described in
[`doc/observability.md`](observability.md).

A later version may send a kind that the client does not know, as it did with
`FRONTEND_REPLACED` (31). Read the number of `Event.kind` itself: the `kind()` that
prost generates for Rust answers the first value, `BACKEND_DOWN`, for a number it does
not know.

### Disconnect

Either side can close the underlying socket. Pending PROCESSING fans
abandoned by the client are still completed master-side (the worker
fan-out is not cancellable mid-flight) but the response is dropped.

## Auto-generated reference (planned)

A follow-up commit can run `protoc-gen-doc` against
`crates/command/src/command.proto` so the auto-generated
Rust types in Cargo's `OUT_DIR`, exposed by `proto::command`, are paired with a fresh wire-level
reference document.

Until then, the canonical wire reference is `crates/command/src/command.proto`
itself; this document covers the framing, lifecycle, and auth that are
not visible in the schema.

## Examples

### Pseudo-code (Python)

```python
import socket
import struct
from command_pb2 import FAILURE, OK, ROUND_ROBIN, Cluster, Request, Response

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect("/var/lib/sozu.sock")

req = Request(
    add_cluster=Cluster(
        cluster_id="example",
        sticky_session=False,
        https_redirect=False,
        load_balancing=ROUND_ROBIN,
    ),
)
body = req.SerializeToString()
length = 8 + len(body)                    # delimiter is 8 bytes
s.sendall(struct.pack("<Q", length) + body)  # little-endian u64 prefix

# Receive responses until terminal status
while True:
    prefix = s.recv(8)
    (length,) = struct.unpack("<Q", prefix)
    body = b""
    while len(body) < length - 8:
        body += s.recv(length - 8 - len(body))
    resp = Response()
    resp.ParseFromString(body)
    print(resp)
    if resp.status in (OK, FAILURE):
        break
```

The `command_pb2` module is generated from `command.proto` via
`protoc --python_out=...`; pin the schema to a specific Sōzu release
to avoid mid-upgrade mismatches.

### Rust

A typed Rust client can be built directly on top of `sozu-command-lib`
(the same crate the binary uses). For an external project the pattern
is: depend on `sozu-command-lib`, build a `Channel<Request, Response>`
over `UnixStream`, call `write_message` / `read_message`. The crate
already exposes `Channel::generate(buffer_size, max_buffer_size)` and
the prost-generated `Request` / `Response` types.

## Hardening / observability

- **Allocation pressure**: `max_command_buffer_size` (default 2 MB)
  bounds the per-channel buffer.
- **UID allowlist**: `command_allowed_uids: Vec<u32>` rejects every
  request of a UID it does not list, before dispatch.
- **Audit log v2** records every privileged mutation with actor
  attribution (UID/GID/PID/comm via `SO_PEERCRED` + `/proc/<pid>/stat`)
  and a 16-hex SHA-256 fingerprint for replay correlation. See the
  control-plane audit log section of [`doc/observability.md`](observability.md).
- **Paths**: `SaveState`, `LoadState` and `ReloadConfiguration` carry a
  path the main process opens with its own rights. A peer that is neither
  root nor the user Sōzu runs as may only name the `saved_state` file, a
  state file it owns (`LoadState`), or the configuration file in use; see
  [who may name a file](configure_cli.md#who-may-name-a-file).
- **Mode 0o600** (the `command_socket_mode` default) on the socket file
  blocks cross-UID access at the kernel level. A wider mode such as
  `0o660` admits the socket's group, and every UID it admits can drive
  the proxy. Combine with `command_allowed_uids` for defence in depth
  when multiple daemons run as the same UID.

## Related

- [`crates/command/src/command.proto`](../crates/command/src/command.proto) — schema source of truth
- [`crates/command/src/channel.rs`](../crates/command/src/channel.rs) — Rust framing implementation
- [`crates/command/src/scm_socket.rs`](../crates/command/src/scm_socket.rs) — SCM_RIGHTS fd-passing for hot upgrades
- [`crates/bin/src/command/server.rs`](../crates/bin/src/command/server.rs) — master-side command server
- [`crates/bin/src/command/LIFECYCLE.md`](../crates/bin/src/command/LIFECYCLE.md) — supervisor lifecycle, audit-log envelope
- [`doc/observability.md`](observability.md) — audit log schema + retention
- [`doc/upgrade/1.x-to-2.0.md`](upgrade/1.x-to-2.0.md) — v1.1.x → v2.0.0 migration guide
