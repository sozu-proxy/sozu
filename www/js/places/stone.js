// The great stone: the main process, and the four workers that serve. The
// visitor gives an order, drops a worker, or looks at one from close by.
import { C, V, ease, hash, seg, ss } from '../kit.js';
import { check, h, meter, rich, shell, steps, tabs } from '../dom.js';
import { number, t } from '../text.js';
import { Guests } from './guests.js';

const MAIN = V(1.6, 0, 5.4);
const TOP = MAIN.clone().setY(3.5);
const WORKERS = [
  [-3.2, 3.2],
  [-1.7, 10.2],
  [5.6, 10.4],
  [6.6, 2.6],
].map(([x, z]) => V(x, 0, z));
const R = 1.05;
const DOOR = V(4.6, 1.1, 14.4); // where the orders of the visitor come from
const SPRING = V(-6.4, 0.5, 13.6); // where the connections come from

/** The orders of the visitor. A route that nobody takes is undone. */
const ORDERS = {
  backend: 'sozu backend add --id garden --backend-id garden-6 --address 192.0.2.16:8080',
  route: 'sozu frontend http add --address 192.0.2.1:80 --hostname shop.example.com id garden',
};
/** When each part of an order happens, in seconds. `WAIT` stands for
 *  `worker_timeout`, which is ten seconds. */
const [READ, SENT, TOOK, BACK, WAIT] = [0.8, 1, 1.7, 2.5, 4];

const NEW = 1.1; // seconds before the stone of a new worker is there
const TOLD = 2.1; // before it has the whole configuration
const READY = 3; // before it has answered
/** How long the main process waits before try number `n`. */
const pause = n => (n ? Math.min(30, 2 ** (n - 1)) : 0);

const EVENTS = { calm: 1.2, lively: 9, crowd: 60 }; // each second
const SOCKETS = 28;
const TURN = 0.13; // seconds to serve one connection, slowed down
const NEAR = 2; // the worker that the visitor looks at

const look = (position, target) => ({ position, direction: target.clone().sub(position).normalize(), fov: 50 });
const WIDE = [look(V(9.4, 10.4, 19), V(1, 0.2, 6.2)), look(V(4, 17.4, 22.8), V(1.7, 0, 6.6))];
const VIEWS = {
  order: WIDE,
  fall: WIDE,
  loop: [look(V(10.6, 5.6, 16.4), V(4.9, 0.6, 10.2)), look(V(7.2, 8, 17.8), V(5.6, 0.2, 10))],
};
const name = id => `WRK-${String(id).padStart(2, '0')}`;
const over = (from, to, u, rise = 1.4) => {
  const p = from.clone().lerp(to, u);
  p.y += Math.sin(u * Math.PI) * rise;
  return p;
};
/** Point `i` of `n` on a circle around `c`. */
const round = (c, i, n, r, y) => V(c.x + Math.cos((i / n) * 6.2832) * r, y, c.z + Math.sin((i / n) * 6.2832) * r);

export class Stone {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, time: 0, seen: 0, tab: 'order', touched: false });
    this.main = k.stone(MAIN.x, MAIN.z, 2.4, { step: 0.075 });
    this.mainLabel = k.label({ at: MAIN.clone().setY(4.3) });
    this.kept = 7; // orders that the main process holds
    this.workers = WORKERS.map((at, i) => ({
      at,
      r: R,
      i,
      id: i,
      stone: k.stone(at.x, at.z, R, { seed: [1, 2, 4, 5][i] }),
      thread: k.stream(
        Array.from({ length: 49 }, (_, j) => round(at, j, 48, R * 1.35, 0.07)),
        { r: 0.03, color: C.lume, flow: 0.2, base: 0.8 },
      ),
      tie: k.line([MAIN.clone().setY(0.06), at.clone().setY(0.06)], { r: 0.016, base: 0.6 }),
      label: k.label({ at: at.clone().setY(2.25), code: true }),
      ember: k.ember({ r: 0.13, tail: 9 }),
      has: this.kept,
      silent: false,
      up: 1,
      fell: null, // when it fell
    }));
    this.next = WORKERS.length;
    this.ember = k.ember({ r: 0.17 });
    this.answers = k.drops(WORKERS.length, { color: C.lume, k: 1.2 });
    this.asked = 'backend';
    this.guests = new Guests(k, { most: 26, spring: SPRING, way: (from, to, u) => over(from, to, u, 0.7) });

    // From close by: the connections of a worker, and the wheel of its delays.
    const c = WORKERS[NEAR];
    this.seats = Array.from({ length: SOCKETS }, (_, i) => round(c, i, SOCKETS, 2.05, 0.35));
    this.sockets = k.drops(SOCKETS);
    this.ray = k.drops(6, { color: C.lume, k: 1.3 });
    this.wheel = k.points(256, i => [...round(c, i, 256, 2.62, 0.1).toArray(), i % 16 ? 0.7 : 1.5], { op: 0 });
    this.hand = k.drops(1, { color: C.lume, k: 1.3 });
    this.pace = 'lively';
    this.asleep = 0;
    this.loop = { turns: 0, count: 0, queue: [], batch: [], next: 0, slept: 0 };
  }

  leave() {
    for (const w of this.workers) w.silent = false;
  }
  get intro() {
    return !this.touched;
  }
  pose() {
    return VIEWS[this.tab][this.world.tall > 0.5 ? 1 : 0];
  }
  lead() {
    return null;
  }

  #open(tab) {
    if (tab === this.tab) return;
    this.tab = tab;
    if (tab === 'loop') {
      this.fails = false;
      Object.assign(this.workers[NEAR], { fell: null, silent: false });
    }
    this.world.sound.play('page');
    this.ui.panel();
  }

  /* ---------- an order ---------- */

  get busy() {
    return !!this.order && !this.order.verdict;
  }
  #order() {
    if (this.busy) return;
    this.touched = true;
    const late = this.workers.filter(w => w.silent || w.fell !== null).map(w => w.i);
    this.order = { kind: this.asked, start: this.time, late };
    this.world.sound.play('order');
    this.ui.panel();
  }
  #hush(w) {
    if (this.busy) return;
    this.touched = true;
    w.silent = !w.silent;
    this.world.sound.play('tok');
    this.ui.panel();
  }

  #follow() {
    const { order, time, workers } = this;
    if (!this.busy) {
      // A worker that listens again takes the orders that waited for it.
      for (const w of workers) if (!w.silent && w.fell === null) w.has = this.kept;
      this.ember.go(null, time);
      return this.answers.hideAll();
    }
    const u = time - order.start;
    this.ember.go(u < READ ? over(DOOR, TOP, ss(u, 0, READ), 1.6) : null, time);
    if (u > SENT && !order.kept) {
      order.kept = true;
      this.kept++;
      this.world.sound.play('tok');
    }
    workers.forEach((w, i) => {
      if (w.fell !== null) return this.answers.hide(i);
      const head = w.at.clone().setY(1.7);
      w.ember.go(u > SENT && u < TOOK ? over(TOP, head, seg(u, SENT, TOOK)) : null, time);
      const back = order.late.includes(i) ? 0 : seg(u, TOOK + i * 0.1, BACK + i * 0.1);
      if (back) w.has = this.kept;
      if (!back || back === 1) return this.answers.hide(i);
      const p = over(head, TOP, back);
      this.answers.set(i, p.x, p.y, p.z, 0.13);
    });
    const late = order.late.length;
    const left = SENT + WAIT - u;
    if (late ? left <= 0 : u > BACK + 0.4) {
      const none = late === workers.length;
      order.verdict = !late ? 'done' : !none ? 'partial' : order.kind === 'route' ? 'undone' : 'alone';
      if (order.verdict === 'undone') this.kept--;
      this.world.sound.play(late ? 'stop' : 'chime');
      this.ui.panel();
    } else this.#wait(left, WAIT);
  }
  #wait(left, most) {
    this.wait?.set(t('waters.seconds', { n: number(Math.max(1, Math.ceil(left))) }), Math.min(1, left / most));
  }

  /* ---------- a worker that falls ---------- */

  #drop(w) {
    if (w.fell !== null || this.busy) return;
    this.touched = true;
    Object.assign(w, { fell: this.time, tries: 0, step: 'gone', silent: false, first: w.id });
    w.cut = this.guests.cut(w, this.time);
    this.last = w;
    this.world.sound.play('stop');
    this.ui.panel();
  }

  /** What a worker that fell goes through, until another serves in its place. */
  #raise(w, dt) {
    const { time } = this;
    if (w.fell !== null) {
      const u = time - w.fell - pause(w.tries);
      const step = u < NEW ? 'gone' : u < TOLD ? 'told' : 'asked';
      if (step !== w.step) {
        if (w.step === 'gone') {
          w.id = this.next++;
          this.world.sound.play('rise');
        }
        w.step = step;
        this.ui.panel();
      }
      const away = seg(u, NEW + 0.3, TOLD);
      w.ember.go(away > 0 && away < 1 ? over(TOP, w.at.clone().setY(1.7), away) : null, time);
      if (this.fails && step === 'asked') {
        // It falls before it is ready: the next try waits twice as long.
        Object.assign(w, { fell: time, tries: w.tries + 1, step: 'gone' });
        this.world.sound.play('stop');
        this.ui.panel();
      } else if (u > READY) {
        Object.assign(w, { fell: null, has: this.kept });
        this.world.sound.play('chime');
        this.ui.panel();
      } else if (u < 0 && this.last === w) this.#wait(-u, pause(w.tries));
    }
    const up = w.fell === null ? 1 : w.step === 'gone' ? 0 : 0.9;
    w.up = Math.abs(w.up - up) < 0.01 ? up : ease(w.up, up, dt, up ? 0.3 : 0.18);
    w.stone.grow(w.up);
    w.stone.dim(w.silent ? 0.4 : 0.35 + 0.65 * w.up);
    w.thread.op(w.up * (w.silent ? 0.15 : 0.9));
  }

  #serve(dt) {
    const live = this.workers.filter(w => w.fell === null && !w.silent);
    this.guests.update(this.time, dt, live, w => this.tab === 'loop' && w.i === NEAR);
  }

  /* ---------- the loop of a worker ---------- */

  #turn(dt) {
    const { loop, time, seats } = this;
    const seen = this.tab === 'loop' ? this.seen : 0;
    this.wheel.op(0.8 * seen);
    if (seen < 0.02) {
      for (const drops of [this.sockets, this.ray, this.hand]) drops.hideAll();
      return;
    }
    // Connections become ready, whatever the worker does.
    loop.next -= dt;
    while (loop.next <= 0) {
      const n = loop.count++;
      const who = Math.floor(hash(n, 11) * SOCKETS);
      if (!loop.queue.includes(who)) loop.queue.push(who);
      loop.next += (0.4 + 1.2 * hash(n, 12)) / EVENTS[this.pace];
    }
    if (!loop.batch.length && loop.queue.length && time - loop.slept > 0.35) {
      Object.assign(loop, { batch: loop.queue, size: loop.queue.length, queue: [], start: time });
      loop.turns++;
      this.#tell();
    }
    const done = loop.batch.length ? Math.floor((time - loop.start) / TURN) : 0;
    const serving = loop.batch[done];
    if (loop.batch.length && serving === undefined) Object.assign(loop, { batch: [], slept: time });
    const waits = new Set([...loop.queue, ...loop.batch.slice(done)]);
    seats.forEach((p, i) => {
      const hot = waits.has(i);
      const r = i === serving ? 0.2 : hot ? 0.15 : 0.09;
      this.sockets.set(i, p.x, p.y + (hot ? 0.12 : 0), p.z, r, undefined, seen * (hot ? 1 : 0.35));
    });
    const heart = WORKERS[NEAR].clone().setY(0.9);
    for (let i = 0; i < 6; i++) {
      if (serving === undefined) {
        this.ray.hide(i);
        continue;
      }
      const p = heart.clone().lerp(seats[serving], 0.45 + 0.09 * i);
      this.ray.set(i, p.x, p.y, p.z, 0.05, undefined, seen);
    }
    this.asleep = ease(this.asleep, loop.batch.length ? 0 : 1, dt, 0.1);
    if (this.workers[NEAR].up === 1) this.workers[NEAR].stone.dim(1 - 0.45 * this.asleep * seen);
    const at = round(WORKERS[NEAR], Math.floor(time * 10) % 256, 256, 2.62, 0.14);
    this.hand.set(0, at.x, at.y, at.z, 0.09, undefined, seen);
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const { world, tab } = this;
    const here = world.place?.id === 'stone' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    this.#follow();
    for (const w of this.workers) this.#raise(w, dt);
    this.#serve(dt);
    this.#turn(dt);
    const labels = tab === 'loop' ? 0 : this.seen;
    this.mainLabel.say(t('stone.main'), t('stone.kept', { n: this.kept }));
    this.mainLabel.show(labels);
    for (const w of this.workers) {
      const gone = w.fell !== null && w.step === 'gone';
      const state = gone ? 'fell' : w.fell !== null ? 'starts' : w.silent ? 'silent' : null;
      const guests = this.guests.of(w).length;
      const count = tab === 'order' ? t('stone.orders', { n: w.has }) : t('stone.guests', { n: guests });
      w.label.say(name(w.id), state ? t(`stone.${state}`) : count);
      w.label.show(labels);
    }
  }

  touch(eye, ray) {
    if (this.tab === 'loop') return false;
    const far = ({ at }) => {
      const to = at.clone().setY(0.8).sub(eye);
      return to.addScaledVector(ray, -to.dot(ray)).length();
    };
    const near = this.workers.reduce((a, b) => (far(a) < far(b) ? a : b));
    if (far(near) > 1.5) return false;
    if (this.tab === 'fall') this.#drop(near);
    else this.#hush(near);
    return true;
  }

  /* ---------- the panel ---------- */

  panel(el) {
    this.wait = this.told = null;
    const parts = { order: () => this.#orderPanel(), fall: () => this.#fallPanel(), loop: () => this.#loopPanel() };
    el.append(
      tabs(
        Object.keys(parts).map(tab => [tab, t(`stone.${tab}`)]),
        this.tab,
        tab => this.#open(tab),
      ),
      ...parts[this.tab]().filter(Boolean),
    );
  }
  #lamps(on, press) {
    return h(
      'div',
      { class: 'lamps four' },
      this.workers.map(w =>
        h(
          'button',
          { type: 'button', class: 'lamp', 'aria-pressed': String(on(w)), 'aria-label': name(w.id), onclick: () => press(w) },
          h('i', {}, String(w.id)),
        ),
      ),
    );
  }

  #orderPanel() {
    const { order, asked, busy } = this;
    const late = order?.late.length;
    if (busy && late) this.wait = meter(t('stone.waiting'));
    const numbers = order && {
      n: WORKERS.length - late,
      late,
      ok: this.workers
        .filter(w => !order.late.includes(w.i))
        .map(w => `${w.id}: OK`)
        .join(', '),
    };
    return [
      steps(
        t('stone.which'),
        Object.keys(ORDERS).map(kind => [kind, t(`stone.${kind}`)]),
        asked,
        kind => {
          this.asked = kind;
          this.world.sound.play('tok');
          this.ui.panel();
        },
      ),
      shell(ORDERS[asked]),
      h('button', { class: 'go', type: 'button', disabled: busy, onclick: () => this.#order() }, t('stone.give')),
      this.wait,
      order?.verdict && h('p', { class: 'say', role: 'status' }, ...rich(t(`stone.${order.verdict}`, numbers))),
      h('p', { class: 'text' }, ...rich(t('stone.hush'))),
      this.#lamps(
        w => !w.silent,
        w => this.#hush(w),
      ),
      h('p', { class: 'text' }, ...rich(t('stone.orderText', { s: WAIT }))),
    ];
  }

  #fallPanel() {
    const w = this.last;
    const again = w && w.fell !== null && w.tries > 0;
    if (again && w.step === 'gone') this.wait = meter(t('stone.nextTry'));
    const key = !w ? 'fallHint' : w.fell === null ? 'back' : w.step !== 'gone' ? 'given' : again ? 'again' : 'lost';
    const names = w && { old: name(w.first), new: name(w.id), n: number(w.cut) };
    return [
      h('p', { class: 'say', role: 'status' }, ...rich(t(`stone.${key}`, names ?? {}))),
      this.wait,
      this.#lamps(
        w => w.fell === null,
        w => this.#drop(w),
      ),
      check(t('stone.fails'), !!this.fails, on => {
        this.fails = on;
        this.world.sound.play('tok');
      }),
      h('p', { class: 'text' }, ...rich(t('stone.fallText'))),
    ];
  }

  #loopPanel() {
    this.told = h('p', { class: 'say' });
    this.#tell();
    return [
      this.told,
      steps(
        t('stone.pace'),
        Object.keys(EVENTS).map(pace => [pace, t(`stone.${pace}`)]),
        this.pace,
        pace => {
          this.pace = pace;
          this.world.sound.play('tok');
          this.ui.panel();
        },
      ),
      h('p', { class: 'text' }, ...rich(t('stone.loopText'))),
      h('p', { class: 'text' }, ...rich(t('stone.wheelText'))),
    ];
  }
  #tell() {
    const { turns, size } = this.loop;
    if (this.told) this.told.textContent = turns ? t('stone.turn', { turns: number(turns), n: size }) : t('stone.sleeps');
  }
}
