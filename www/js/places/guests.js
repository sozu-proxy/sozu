// Connections that come to a worker, stay with it for a while, and leave.
import { V, hash, ss } from '../kit.js';

const COMES = 1.3; // seconds from the spring to the worker

export class Guests {
  /** `way(from, to, u)` is where a connection is on its way to a worker. */
  constructor(k, { most, spring, way, every = 0.34, stay = 5 }) {
    Object.assign(this, { most, spring, way, every, stay, all: [], came: 0, soon: 0 });
    this.drops = k.drops(most);
  }
  of(worker) {
    return this.all.filter(g => g.worker === worker && !g.cut);
  }
  /** The worker fell: its connections go with it. Tells how many. */
  cut(worker, time) {
    const lost = this.of(worker);
    for (const g of lost) g.cut = time;
    return lost.length;
  }
  /** `hidden(worker)`: the connections of this worker are drawn elsewhere. */
  update(time, dt, workers, hidden = () => false) {
    const { all, most, stay } = this;
    this.soon -= dt;
    if (this.soon <= 0 && all.length < most && workers.length) {
      this.soon = this.every;
      const n = this.came++;
      const worker = workers[Math.floor(hash(n, 2) * workers.length)];
      all.push({ n, worker, start: time, stay: stay * (1 + hash(n)) });
    }
    this.all = all.filter(g => (g.cut ? time - g.cut < 0.8 : time - g.start < g.stay));
    for (let i = 0; i < most; i++) {
      const g = this.all[i];
      if (!g || hidden(g.worker)) {
        this.drops.hide(i);
        continue;
      }
      const u = time - g.start;
      const { x, z } = g.worker.at;
      const r = g.worker.r * 1.35;
      const turn = g.n * 2.4 + u * 0.9;
      const seat = V(x + Math.cos(turn) * r, 0.5 + 0.5 * hash(g.n, 4), z + Math.sin(turn) * r);
      const p = this.way(this.spring, seat, ss(u, 0, COMES));
      const a = g.cut ? 1 - ss(time - g.cut, 0, 0.8) : ss(u, 0, 0.3) * (1 - ss(u, g.stay - 0.7, g.stay));
      this.drops.set(i, p.x, p.y, p.z, 0.1, undefined, a);
    }
  }
}
