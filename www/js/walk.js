// Walking: the paths of the garden, and the visitor on them.
import { V, clamp, curve, ease, ss } from './kit.js';

const STEP = 0.7; // metres between two points of a path
const WIDTH = 1.2; // how far from the middle of a path one can walk

/** The paths as one network of points. */
export class Paths {
  constructor(lines) {
    this.points = [];
    for (const line of lines) {
      const path = curve(line.map(([x, z]) => V(x, 0, z)));
      const n = Math.max(2, Math.round(path.getLength() / STEP));
      let last = null;
      for (let i = 0; i <= n; i++) {
        const { x, z } = path.getPointAt(i / n);
        // An end that touches another path is a crossing.
        const crossing = (i === 0 || i === n) && this.nearest(x, z, 1.4);
        const point = crossing || { x, z, next: [] };
        if (!crossing) this.points.push(point);
        if (last && last !== point) {
          last.next.push(point);
          point.next.push(last);
        }
        last = point;
      }
    }
  }

  nearest(x, z, within = Infinity) {
    let best = null;
    let least = within * within;
    for (const p of this.points) {
      const d = (p.x - x) ** 2 + (p.z - z) ** 2;
      if (d < least) [best, least] = [p, d];
    }
    return best;
  }

  /** The shortest way between two points of the network. */
  way(from, to) {
    const cost = new Map([[from, 0]]);
    const before = new Map();
    const open = new Set([from]);
    while (open.size) {
      let at = null;
      for (const p of open) if (!at || cost.get(p) < cost.get(at)) at = p;
      if (at === to) break;
      open.delete(at);
      for (const p of at.next) {
        const c = cost.get(at) + Math.hypot(p.x - at.x, p.z - at.z);
        if (c < (cost.get(p) ?? Infinity)) {
          cost.set(p, c);
          before.set(p, at);
          open.add(p);
        }
      }
    }
    const way = [to];
    while (way[0] !== from && before.has(way[0])) way.unshift(before.get(way[0]));
    return way;
  }
}

const turn = a => Math.atan2(Math.sin(a), Math.cos(a)); // the short way round
const headingTo = (from, to) => Math.atan2(to.x - from.x, -(to.z - from.z));

/** The visitor: a place on the paths, and where they look. */
export class Visitor {
  constructor(paths, clearings) {
    this.paths = paths;
    this.clearings = clearings; // where one can stand beside a path: {x, z}
    this.at = V(0, 2.4, 0);
    this.yaw = 0; // 0 looks at -z, the heart of the garden
    this.pitch = 0;
    this.keys = { ahead: 0, side: 0, turn: 0 };
    this.trip = null;
    this.speed = 0;
    this.still = false; // no walk between two places: reduced motion
  }

  get moving() {
    return !!this.trip || this.speed > 0.05;
  }

  /** Stand at `stop` at once. */
  stand({ at: [x, z], y = 2.4, look }) {
    this.trip = this.rest = null;
    this.at.set(x, y, z);
    this.#look(look);
  }

  #facing([x, y, z], from = this.at) {
    const flat = Math.hypot(x - from.x, z - from.z);
    return { yaw: headingTo(from, { x, z }), pitch: Math.atan2(y - from.y, flat) };
  }
  #look(target) {
    Object.assign(this, this.#facing(target));
  }

  /** Walk to `stop`, `look` being where to look once there. */
  go({ at: [x, z], y = 2.4, look }, done) {
    const from = this.paths.nearest(this.at.x, this.at.z);
    const way = this.paths.way(from, this.paths.nearest(x, z)).map(p => V(p.x, 0, p.z));
    const start = V(this.at.x, 0, this.at.z);
    const end = V(x, 0, z);
    // The points of the network too close to an end would make a hook.
    const inner = way.filter(p => p.distanceTo(start) > 1.5 && p.distanceTo(end) > 1.5);
    if (start.distanceTo(end) < 0.05) end.x += 0.05;
    const line = curve([start, ...inner, end]);
    const length = line.getLength();
    const goal = look && this.#facing(look, V(x, y, z));
    this.rest = null;
    this.trip = {
      line,
      length,
      done,
      goal,
      y0: this.at.y,
      y1: y,
      s: 0,
      looking: true,
      time: 0,
      total: clamp(length / 5.5, 0.9, 7.5),
    };
  }

  /** The visitor turns their head. */
  turn(dx, dy) {
    this.yaw -= dx;
    this.pitch = clamp(this.pitch + dy, -0.7, 0.55);
    if (this.trip) this.trip.looking = false;
    this.rest = null;
  }

  update(dt) {
    const { trip, keys } = this;
    if (keys.ahead || keys.side) this.trip = this.rest = null;
    if (keys.turn) this.turn(-keys.turn * dt * 1.5, 0);
    if (this.trip) {
      trip.time += dt;
      const u = clamp(trip.time / trip.total);
      const s = ss(u, 0, 1);
      const p = trip.line.getPointAt(s);
      this.at.set(p.x, trip.y0 + (trip.y1 - trip.y0) * s, p.z);
      if (trip.looking) {
        // Along the path first, then at what there is to see.
        const ahead = trip.line.getPointAt(clamp(s + 4 / trip.length));
        const along = p.distanceTo(ahead) > 0.4 ? headingTo(p, ahead) : this.yaw;
        const k = trip.goal ? ss(s, 0.5, 0.95) : 0;
        const yaw = along + turn((trip.goal?.yaw ?? along) - along) * k;
        this.yaw += turn(yaw - this.yaw) * (1 - Math.exp(-dt / 0.3));
        this.pitch = ease(this.pitch, trip.goal ? trip.goal.pitch * k : 0, dt, 0.35);
      }
      if (u >= 1) {
        this.trip = null;
        this.rest = trip.looking && trip.goal;
        trip.done?.();
      }
      return;
    }
    if (this.rest) {
      // The head finishes to turn once the walk is over.
      this.yaw += turn(this.rest.yaw - this.yaw) * (1 - Math.exp(-dt / 0.35));
      this.pitch = ease(this.pitch, this.rest.pitch, dt, 0.35);
    }
    // Free walk, held to the paths and to the clearings.
    this.speed = ease(this.speed, keys.ahead || keys.side ? 5 : 0, dt, 0.18);
    if (keys.ahead || keys.side) this.heading = Math.atan2(keys.side, keys.ahead);
    if (this.speed < 0.02) return;
    const a = this.yaw + (this.heading ?? 0);
    this.at.x += Math.sin(a) * this.speed * dt;
    this.at.z -= Math.cos(a) * this.speed * dt;
    this.at.y = ease(this.at.y, 2.4, dt, 0.8);
    this.#hold();
  }

  #hold() {
    const near = this.clearings.some(c => Math.hypot(c.x - this.at.x, c.z - this.at.z) < 2.2);
    const p = this.paths.nearest(this.at.x, this.at.z);
    const d = Math.hypot(this.at.x - p.x, this.at.z - p.z);
    if (near || d <= WIDTH) return;
    this.at.x = p.x + ((this.at.x - p.x) * WIDTH) / d;
    this.at.z = p.z + ((this.at.z - p.z) * WIDTH) / d;
  }

  /** Where the visitor looks. */
  get direction() {
    const flat = Math.cos(this.pitch);
    return V(Math.sin(this.yaw) * flat, Math.sin(this.pitch), -Math.cos(this.yaw) * flat);
  }
}
