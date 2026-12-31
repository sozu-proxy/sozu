# sozu-proto, the core of Sōzu

This is what a worker of [Sōzu](https://github.com/sozu-proxy/sozu) does: HTTP/1.1, HTTP/2, TCP, UDP, TLS and the PROXY protocol, routing, the sessions, which connections it serves, and the metrics. It opens no socket and names no system call. It reads the root certificates of the system once, when a worker starts.

To write a proxy, use [`sozu-lib`](../lib/README.md), which gives this crate and its runtime of production under one name.

## What it asks of a runtime

- `transport::Network` opens connections and says which events to watch for, and `transport::Transport` is one of those connections. UDP has `udp::UdpProbeNetwork`.
- `runtime::Runtime` is the rest of what a worker needs around it: the channel to the main process, and the listening sockets.
- `server::Worker<R>` is the worker itself. Each time something happened, the runtime calls `Worker::turn` with the events, then `Worker::before_wait` to know how long it may wait for the next ones.
- `clock` is the time. A simulation can hold it.

Two runtimes exist: [`sozu-runtime-mio`](../runtime-mio/README.md) in production, and `sozu-runtime-moonpool` for tests, over a simulated network.

`tests/sans_io.rs` fails when a file of this crate names mio, `socket2`, `libc` or `nix`, or reads the clock of the system.

## Exploring the source

- `src/protocol/mux/`: the HTTP/1.1 **and** HTTP/2 datapath (frame parser, HPACK, stream pool, flood detector, RFC 9218 priorities, GOAWAY drain, router, backend connect). Its reference is `src/protocol/mux/LIFECYCLE.md`.
- `src/protocol/kawa_h1/`: the H1 vocabulary the mux builds on: default answers and their templates, the `HttpContext` header editor, and the `Method` / hostname helpers, all on the [`kawa`](../kawa/README.md) zero-copy parser.
- `src/protocol/proxy_protocol/`: HAProxy PROXY protocol v2.
- `src/protocol/{pipe,rustls}.rs`: byte-stream pipe (post-upgrade), TLS handshake / ALPN driver.
- `src/{http,https,tcp,udp}.rs`: front-door dispatch for the four transport stacks.
- `src/server.rs`: the worker, one turn over the events of its proxies, whatever waited for them.
- `src/admission/`: which connections the worker serves and which sessions it closes to serve others (connection cap, buffer pool, eviction, per-source limits).
- `src/socket.rs`: the rules of a read and of a write, plain or over TLS (`FrontRustls`), on anything that reads and writes.
- `src/{metrics,pool,tls}.rs`: metrics emission, buffer pool, certificate resolver.
