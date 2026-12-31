# sozu_lib, a proxy development library

`sozu_lib` provides tools to write a proxy that can be reconfigured
without any downtime. See `examples/http.rs` for a small example
of starting a HTTP proxy with one cluster.

A proxy starts as an event loop with which you communicate through
a `Channel`. You can add or remove clusters by sending messages
through that channel. Each message has an identifier that the event
loop will use in its answer.

The proxy implementations handle differently the frontend and backend
configurations. A single cluster could have multiple backend
servers, but it can also answer to different hostnames and various
TLS certificates. All those settings can be changed independently
from the currently active connections. As an example, a backend
server could be removed from the configuration while a client
is still proxied through to that server. It should be possible later
to force that connection to close if too many of those are lingering.

## Exploring the source

This crate has no code of its own. It gives two others at the paths that a program knows:

- [`sozu-proto`](../proto/README.md): the core of a worker, its protocols, its routing and its sessions, without a socket nor a system call.
- [`sozu-runtime-mio`](../runtime-mio/README.md): the event loop and the sockets that production runs it on.

A type of the core that is generic over the network has here the one of production: `sozu_lib::http::HttpProxy` is `sozu_proto::http::HttpProxy<MioNetwork>`.

See `examples/http.rs` for a small example of starting an HTTP proxy with one cluster without the supervisor.
