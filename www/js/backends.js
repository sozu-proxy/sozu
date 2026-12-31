// The backends of a cluster as a worker sees them. The choice is made by the
// code of Sōzu (`sozu.js`); this holds what surrounds it: a backend that does
// not answer is tried once per request, then put aside for a while
// (`ExponentialBackoffPolicy`, `crates/proto/src/retry.rs`).
import { clearing } from './sozu.js';

const ATTEMPTS = 5; // `max_connection_attempts`, by default
const LONGEST = 6; // `MAX_BACKOFF_EXPONENT`

export class Backends {
  /** `draw` gives a number between 0 and 1. */
  constructor({ algorithm = 'ROUND_ROBIN', weights, lit = weights.map(() => true), draw }) {
    Object.assign(this, { algorithm, weights, lit, draw });
    this.state = weights.map(() => ({ open: 0, failures: 0, until: 0, wait: 0 }));
    clearing.start(algorithm, weights);
  }

  aside(i, time) {
    return time < this.state[i].until;
  }

  /**
   * A request of the client at `address` looks for a backend. `cookie` is the
   * backend that its cookie names, or null. Returns the backends that did not
   * answer, then the one that did, or null when there is none: a 503.
   */
  connect(address, time, cookie = null) {
    const failed = [];
    while (failed.length < ATTEMPTS) {
      const free = this.state.map((_, i) => !failed.includes(i) && !this.aside(i, time));
      this.state.forEach(({ open }, i) => clearing.load(i, open));
      const stuck = cookie !== null && free[cookie];
      const i = stuck ? cookie : clearing.pick(free, address);
      if (i === null) break;
      if (this.lit[i]) {
        Object.assign(this.state[i], { failures: 0, until: 0 });
        this.state[i].open++;
        return { failed, chosen: i, stuck };
      }
      this.#fail(i, time);
      failed.push(i);
    }
    return { failed, chosen: null, stuck: false };
  }

  #fail(i, time) {
    const s = this.state[i];
    const most = 2 ** Math.min(s.failures, LONGEST); // 1 second first
    s.wait = most === 1 ? 1 : 1 + Math.floor(this.draw() * (most - 1));
    s.until = time + s.wait;
    s.failures++;
  }

  /** `backend` has answered: its connection is closed. */
  done(i) {
    this.state[i].open--;
  }
}
