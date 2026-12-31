# sozu-runtime-mio, the runtime of production of Sōzu

[`sozu-proto`](../proto/README.md) holds what a worker of [Sōzu](https://github.com/sozu-proxy/sozu) does, without a socket nor a system call. This crate runs it on those of the kernel, with [mio](https://docs.rs/mio).

To write a proxy, use [`sozu-lib`](../lib/README.md), which gives both under one name.

- `src/server.rs`: `Server`, the event loop of a worker, single-threaded, over edge-triggered epoll.
- `src/network.rs`: `MioNetwork`, which opens connections and watches them.
- `src/socket.rs`: `MioStream`, a connection of the kernel, and the listening sockets. `src/socket/stats.rs` reads `TCP_INFO`.
- `src/splice.rs`: the `splice(2)` path of a TCP session (feature `splice`, Linux).
- `src/statsd.rs`: the socket of the statsd collector.
- `src/over_mio.rs`: the types of the core over these sockets.
- `src/{testing,workers}.rs`: a worker of one listener, for examples and tests.

## Tests

The unit tests of `sozu-proto` run sessions over real sockets, so they include the sources of this crate: as a dependency, it would bring a second copy of `sozu-proto`. The unit tests of this crate run there too: `cargo test -p sozu-proto kernel::`.
