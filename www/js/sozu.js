// Sōzu itself, in the page: the crate `www/wasm`, compiled to WebAssembly into
// `lib/garden.wasm`. The places call it, and draw what it answers.
//
// The module asks for a clock and a source of randomness, as every program
// does. It gets neither: the garden is the same for everyone.

const IN = 16_393; // `INPUT`, in `www/wasm/src/lib.rs`

let x = null; // what the module exports
const encode = text => new TextEncoder().encode(text);

/** Start the module held in `bytes`. */
export async function open(bytes) {
  const nothing = () => 0;
  const memory = () => new Uint8Array(x.memory.buffer);
  const wasi = {
    clock_time_get: nothing,
    environ_get: nothing,
    environ_sizes_get: nothing,
    random_get: (at, length) => void memory().fill(0, at, at + length) || 0,
    fd_write: (_, list, count) => {
      // Only a panic writes: the browser shows it.
      const view = new DataView(x.memory.buffer);
      const parts = Array.from({ length: count }, (_, i) => {
        const at = view.getUint32(list + 8 * i, true);
        return new TextDecoder().decode(memory().subarray(at, at + view.getUint32(list + 8 * i + 4, true)));
      });
      console.error(parts.join(''));
      return 0;
    },
    proc_exit: code => {
      throw new Error(`exit ${code}`);
    },
  };
  const { instance } = await WebAssembly.instantiate(bytes, { wasi_snapshot_preview1: wasi });
  x = instance.exports;
  x._initialize?.();
}

/** Fetch it. False where the browser has no WebAssembly. */
export const load = () =>
  fetch(new URL('../lib/garden.wasm', import.meta.url))
    .then(answer => answer.arrayBuffer())
    .then(open)
    .then(
      () => true,
      () => false,
    );

/** Whether Sōzu is there. */
export const ready = () => x !== null;

const write = bytes => new Uint8Array(x.memory.buffer, x.input(), IN).set(bytes);
const read = length => JSON.parse(new TextDecoder().decode(new Uint8Array(x.memory.buffer, x.output(), length)));

/**
 * Give an HTTP/1.1 request to kawa. `edits` holds what a proxy changes in it:
 * `Name: value` adds a header, `Name:` removes it, `:path:` and `:authority:`
 * rewrite its target. `blocks` says what kawa read and where, `http1` is what
 * it would send, a string where the bytes are not those of the buffer.
 */
export function readMessage(text, edits = []) {
  const message = encode(text);
  const changes = encode(edits.join('\n'));
  if (message.length + changes.length > IN) return { error: true, blocks: [], http1: [], http2: [] };
  const both = new Uint8Array(message.length + changes.length);
  both.set(message);
  both.set(changes, message.length);
  write(both);
  const { http1, ...rest } = read(x.river_read(message.length, changes.length));
  const decode = ([start, end]) => new TextDecoder().decode(message.subarray(start, end));
  return {
    ...rest,
    bytes: message,
    http1: http1.map(piece =>
      typeof piece === 'string' ? { text: piece, added: true } : { text: decode(piece), at: piece, added: false },
    ),
  };
}

/** The frames of several responses, in the order Sōzu sends them to a client
 *  that takes one DATA frame at a time: `[type, stream, length]`. */
export function weave(streams) {
  write(streams.flatMap(({ urgency, incremental, frames }) => [urgency, +incremental, frames]));
  return read(x.river_weave(streams.length));
}

/** The numbers of `LoadBalancingAlgorithms`, in `command.proto`. */
export const ALGORITHMS = ['ROUND_ROBIN', 'RANDOM', 'LEAST_LOADED', 'POWER_OF_TWO', 'HRW', 'MAGLEV'];

/** One bit for each backend that is lit. */
const mask = lit => lit.reduce((bits, on, i) => bits | (on ? 1 << i : 0), 0);

/** The balancing of Sōzu, over backends of these weights. */
export const clearing = {
  start(algorithm, weights, seed = 1) {
    write(weights);
    x.clearing_new(ALGORITHMS.indexOf(algorithm), weights.length, BigInt(seed));
  },
  load: (backend, connections) => x.clearing_load(backend, connections),
  /** The backend of the client at `address`, among those `lit`, or null. */
  pick(lit, address) {
    const number = address.split('.').reduce((n, part) => n * 256 + +part, 0);
    const chosen = x.clearing_pick(mask(lit), number);
    return chosen < 0 ? null : chosen;
  },
};

/**
 * The flows of a UDP listener. Each call takes the time, in milliseconds since
 * `start`, and returns what the manager asks for (`events`: `['open', flow]`,
 * `['sent']`, `['back', client]`, `['close', flow, why]`, `['drop', why]`) and
 * the `flows` it holds: `{id, client, backend, left, talk}`.
 */
export const pond = {
  start: ({ flows, backends, idle, responses }) => x.pond_new(flows, backends, idle, responses),
  send: (client, lit, ms) => read(x.pond_send(client, mask(lit), ms)),
  reply: (flow, ms) => read(x.pond_reply(flow, ms)),
  tick: ms => read(x.pond_tick(ms)),
};

/** The storm of a seed: `right`, and `[what, lantern, bytes]` for each event. */
export const storm = (seed, broken = false) => read(x.storm(BigInt(seed), +broken));

/** The first seed, from `from` on, whose storm goes wrong, or null. */
export function firstWrong(from, count, broken) {
  const far = x.storms(BigInt(from), count, +broken);
  return far < 0 ? null : from + far;
}
