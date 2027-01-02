#!/usr/bin/env bash
# What may not enter the crates that ship.
#
# The core of a worker, `sozu-proto`, runs on any runtime, so it depends on none: not on
# mio, nor on what calls the kernel. Only its tests do. No crate that ships links
# moonpool, the runtime of the simulations. And tokio stays with the four commands of
# `sozu` that run a connector or an exporter. What the connectors share, `sozu-connector-contract`,
# links nothing of Sōzu and nothing that does I/O. The issuer of their tokens links it and nothing else
# of Sōzu: what holds the private root key has no way to the command socket.
#
# `crates/proto/tests/sans_io.rs` checks what the sources name, and this what Cargo links.
#
# TO SEE IT FAIL: add `mio = { workspace = true }` to the dependencies of `sozu-proto`.
set -euo pipefail
cd "$(dirname "$0")/../.."

failed=0
# refuse <what> <names> <arguments of `cargo tree`>...
refuse() {
  local what=$1 names=$2 tree found
  shift 2
  # Apart from the search, whose `|| true` would hide that Cargo failed.
  tree=$(cargo tree --locked --edges normal --prefix none "$@")
  found=$(cut -d' ' -f1 <<<"$tree" | sort -u | grep -xE "$names" || true)
  if [ -n "$found" ]; then
    echo "::error::$what: $(echo "$found" | paste -sd' ')"
    failed=1
  else
    echo "ok: $what"
  fi
}

runtimes='tokio|moonpool-.*|sozu-runtime-.*|sozu-sim'
refuse 'sozu-proto depends on no runtime and calls no kernel' \
  "mio|socket2|libc|nix|$runtimes" -p sozu-proto --all-features --depth 1
refuse 'sozu-proto links no runtime but the mio of its channel' "$runtimes" -p sozu-proto --all-features
refuse 'sozu-lib links neither tokio nor moonpool' 'tokio|moonpool-.*|sozu-sim' -p sozu-lib --all-features
refuse 'sozu links no moonpool' 'moonpool-.*|sozu-sim|sozu-runtime-moonpool' -p sozu --all-features
refuse 'sozu links tokio for its connector and exporter commands only' tokio \
  -p sozu --no-default-features --features jemallocator,crypto-aws-lc-rs,simd,splice,opentelemetry,tui
refuse 'sozu-connector-contract links no runtime and nothing of Sōzu' \
  'tokio|mio|socket2|sozu|sozu-(client|command-lib|lib|proto|runtime-.*)|kawa|poule' -p sozu-connector-contract
refuse 'sozu-connector-issuer links no runtime and only the contract of Sōzu' \
  'tokio|mio|socket2|sozu|sozu-(client|command-lib|lib|proto|runtime-.*)|kawa|poule' -p sozu-connector-issuer
refuse 'sozu links the tokens of its connectors with their features only' \
  'biscuit-auth|sozu-connector-contract|sozu-connector-issuer' \
  -p sozu --features connector-acme,tui,splice,opentelemetry
exit $failed
