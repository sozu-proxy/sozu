# Sōzu client

> This repository exposes a client to interact with [Sōzu](https://github.com/sozu-proxy/sozu).
> It allows to send one request at a time or batching them using the `LoadState` commands.

# Status

This client is under development, you can use it, but it may have bugs.

# Installation

To install this dependency, just add the following line to your Cargo.toml manifest.

```toml
sozu-client = "^2.3.8"
sozu-command-lib = "^2.3.8"
```

`sozu-client` has the version number of Sōzu since it moved to its repository:
version 2.3.8 comes after 0.7.2, the last one that crates.io has until the next
release of Sōzu. Until then, name this repository in the dependency:

```toml
sozu-client = { git = "https://github.com/sozu-proxy/sozu" }
sozu-command-lib = { git = "https://github.com/sozu-proxy/sozu" }
```

Each version requires the `sozu-command-lib` of the same number, the protocol
types of that Sōzu; it makes no promise about newer Sōzu versions.
It requires Rust 1.98.0 or newer. Keep `sozu-client` and `sozu-command-lib` on
compatible versions so request types are shared by both crates.
Direct `send` returns an explicit Sōzu `Failure` as an error with the full
`Response`. `send_all` writes a `LoadState` batch, which the 2.3.2 runtime can
finish successfully while skipping a refused or invalid entry: add each cluster
before its backends, and use `send` when you need a per-order `Failure`.
This generic library neither reads TOML value files, orchestrates the protected
health-check protocol, checks worker capability, nor provides a security
engine: the caller owns protected request types and mixed-version preflight,
and the CLI and runtime behavior belongs to Sōzu. Before enabling the
health-check `port`, `headers`, `method`, `tls` or `alpn` fields, upgrade the
Sōzu main process, every worker, and the Sōzu CLI. Header values stay outside
ordinary config and state types; a `FileHealthCheckHeader { name, value_file }` only references the file
holding one. See the changelog for the contract and the new public fields.

# Usage

You can use the client like this:

```Rust
let opts = ConnectionProperties::try_from(&PathBuf::from("path/to/sozu-configuration.toml"))
    .expect("the Sōzu configuration must be valid");
let client = Client::try_new(opts)
    .await
    .expect("the Sōzu client pool must be created")
    .with_request_timeout(std::time::Duration::from_secs(10));

client
    .send(RequestType::LoadState("path/to/state.json".to_owned()))
    .await
    .expect("Sōzu must accept the state file");
```

`send` and `send_all` use one absolute deadline for the complete operation:
waiting for a pooled connection, retrying the socket connection, writing the
request, receiving every `Processing` response, and receiving the terminal
response. The default is 30 seconds; configure it per client with
`Client::with_request_timeout`. Tokio's runtime must have its I/O driver
enabled. A timeout means the request may already have reached Sōzu, so
`Error::Timeout` is not recoverable and must not be retried blindly. The client
discards the connection after a timeout or cancellation so a late response
cannot be mistaken for the result of a later request.

Before it sends a request, the client checks the connection it is about to use.
If Sōzu closed it, as a restart does, or if it holds a message that answers no
request, the client discards it and opens another one. The request then waits
for Sōzu to listen again, until its deadline.

The `unpooled` feature applies the same request deadline. Its
`Client::connect_with_timeout` also bounds the initial connection. That client
has one connection and never opens another: once a request was interrupted, or
the check above fails, every request answers `unpooled::Error::Unavailable`
without being sent.

When rolling back a controller built with an older `sozu-command-lib`, avoid
rewriting clusters that use Sōzu 2.3 fields: an older `AddCluster` order
cannot preserve fields it does not know. Keep the 2.3-compatible client in
place until every controller that can emit cluster state has been upgraded.

See [CHANGELOG.md](CHANGELOG.md) for release notes.

# Events

Sōzu publishes each change of state of a backend on a socket of its own, if its
configuration has `events_socket`. The module `events` reads it: it connects,
waits for a Sōzu that is not up yet, splits the frames, and says why a connection
is over and how many events Sōzu dropped because the reader was too slow. It needs
no `Client`, and logs nothing.

```Rust
let mut position = Position::default();
let mut stream = events::connect(&socket, min_backoff, max_backoff, |error| {
    eprintln!("waiting for the events socket, {error}");
})
.await;
let mut buffer = Vec::new();

let frames = events::read_frames(&mut stream, &mut buffer).await;
for event in frames.payloads.iter().filter_map(|payload| events::decode(payload)) {
    match position.note(&event) {
        Continuity::Next => {}
        loss => eprintln!("events were lost: {loss:?}"),
    }
}
```

An upgrade of Sōzu closes the connection, and `frames.end` is then `Some`: connect
again, after a pause, and keep `position`. Sōzu numbers its events even while nobody
reads the socket, so the next event says how many were missed in between, or that
Sōzu started again. That event can take hours to come: a program that keeps the
state of the backends reads it again each time that it is connected, without waiting.
The documentation of the module has the whole loop.

# Contributing

See the [CONTRIBUTING.md](../../CONTRIBUTING.md) and [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) files of Sōzu.

# License

See the [LICENSE](LICENSE) file.

# Getting in touch

- Twitter: [@FlorentinDUBOIS](https://twitter.com/FlorentinDUBOIS)
