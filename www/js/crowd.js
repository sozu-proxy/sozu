// How a worker of Sōzu lets connections in: `Admission`
// (`crates/proto/src/admission/mod.rs`), with its default `evict_on_queue_full`,
// which is false. One guest of this model stands for ten plain HTTP connections.

export const CONNECTIONS_PER_GUEST = 10;
const BUFFERS_PER_CONNECTION = 2; // taken when the connection is accepted

export class Crowd {
  constructor({ maxConnections = 10_000, maxBuffers = 1_000 } = {}) {
    this.maxConnections = maxConnections;
    this.maxBuffers = maxBuffers;
    this.inside = []; // in the order they came in
    this.waiting = []; // held by the kernel, in the order they came
    this.closed = null; // what closed the gate: 'connections', 'buffers' or null
    this.evicted = 0; // connections closed while silent, to make room
  }

  get connections() {
    return this.inside.length * CONNECTIONS_PER_GUEST;
  }
  get buffers() {
    return this.connections * BUFFERS_PER_CONNECTION;
  }

  /** What is missing for one more guest, or null. */
  #missing() {
    if (this.connections + CONNECTIONS_PER_GUEST > this.maxConnections) return 'connections';
    if (this.buffers + CONNECTIONS_PER_GUEST * BUFFERS_PER_CONNECTION > this.maxBuffers) return 'buffers';
    return null;
  }

  /** `guest` is at the gate: `{silent, …}`. */
  arrive(guest) {
    this.waiting.push(guest);
  }
  leave(guest) {
    this.inside = this.inside.filter(g => g !== guest);
    this.waiting = this.waiting.filter(g => g !== guest);
  }

  /** Let in whoever can come in. Returns `{entered, evicted}`. */
  settle() {
    const [entered, evicted] = [[], []];
    // Closed by the cap of connections, the gate opens again under nine tenths
    // of it. Closed for want of buffers, as soon as one session has its two.
    if (this.closed === 'connections' && this.connections < this.maxConnections * 0.9) this.closed = null;
    if (this.closed === 'buffers' && !this.#missing()) this.closed = null;
    while (this.waiting.length) {
      const missing = this.closed || this.#missing();
      if (missing) {
        // Those who have not said a word make room, the oldest first.
        const silent = this.inside.find(g => g.silent && !entered.includes(g));
        if (!silent) {
          this.closed = missing;
          break;
        }
        this.closed = null;
        this.leave(silent);
        this.evicted += CONNECTIONS_PER_GUEST;
        evicted.push(silent);
        continue;
      }
      const guest = this.waiting.shift();
      this.inside.push(guest);
      entered.push(guest);
    }
    return { entered, evicted };
  }
}
