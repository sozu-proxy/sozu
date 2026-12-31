// The clearing of lanterns: each one is a backend. The visitor changes how they
// are chosen, puts them out, and sends requests.
import { C, V, clamp, ease, hash, lerp, ss } from '../kit.js';
import { Backends } from '../backends.js';
import { check, choice, h, rich } from '../dom.js';
import { ALGORITHMS, ready } from '../sozu.js';
import { number, t } from '../text.js';

const LANTERNS = [
  [3.4, -33.8],
  [5.6, -36.4],
  [8.2, -37.4],
  [10.8, -36.4],
  [13, -33.8],
].map(([x, z]) => V(x, 0, z));
const FROM = V(4.5, 0.75, -27.2); // where the river brings the requests
const SLOW = 2; // the lantern that can take its time
const ME = '198.51.100.7';
const CROWD = 40;
const LEG = 0.62; // seconds between two lanterns
const VISITOR = C.aqua.clone().multiplyScalar(0.95);

const look = (position, target) => ({ position, direction: target.clone().sub(position).normalize(), fov: 50 });
const WIDE = look(V(5.2, 5.4, -20.8), V(8.2, 0.7, -35.4));
const TALL = look(V(6.9, 9.4, -14.4), V(8.2, 0.4, -34));

export class Lanterns {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, time: 0, seen: 0, sent: 0 });
    this.lanterns = LANTERNS.map((at, i) => ({
      at,
      lamp: k.lantern(at.x, at.z, { s: 1.55, on: 1 }),
      label: k.label({ at: at.clone().setY(3.95), code: true }),
      river: k.river(
        [
          [4.4, -27.8],
          [lerp(4.6, at.x, 0.45), lerp(-28.4, at.z, 0.5)],
          [at.x + (8.2 - at.x) * 0.1, at.z + 1.3],
        ],
        { w: 0.42, op: 0.7 },
      ),
      glow: 1,
      count: 0,
      i,
    }));
    k.basin(4.3, -26.9, 1.35, { h: 0.42, fill: 0.9 });
    this.drops = k.drops(CROWD * 2 + 10);
    this.weights = LANTERNS.map(() => 100);
    this.lit = LANTERNS.map(() => true);
    this.algorithm = 'ROUND_ROBIN';
    this.slow = this.sticky = false;
    this.cookie = null;
    this.guests = [];
    this.coming = []; // when the next visitors of the crowd leave
    this.told = null;
    if (ready()) this.#start();
  }

  #start() {
    const { algorithm, weights, lit } = this;
    this.backends = new Backends({ algorithm, weights, lit, draw: () => hash(this.sent, 7) });
    this.guests = [];
    this.coming = [];
    for (const l of this.lanterns) l.count = 0;
  }

  play() {
    this.#send(ME);
  }
  leave() {
    this.coming = [];
  }
  get intro() {
    return !this.told;
  }
  pose() {
    return this.world.tall > 0.5 ? TALL : WIDE;
  }

  /* ---------- requests ---------- */

  #send(address) {
    if (!ready()) return;
    const mine = address === ME;
    const { world, time } = this;
    const { failed, chosen, stuck } = this.backends.connect(address, time, mine && this.sticky ? this.cookie : null);
    const stops = [...failed, ...(chosen === null ? [] : [chosen])];
    const stay = chosen === SLOW && this.slow ? 7 : 1.7;
    this.guests.push({ i: this.sent++, mine, failed, chosen, stops, stay, start: time, reached: 0 });
    if (chosen !== null) this.lanterns[chosen].count++;
    if (!mine) return;
    this.guests = this.guests.filter((g, i) => !g.mine || i === this.guests.length - 1);
    this.told = { failed, chosen, stuck, sticky: this.sticky, waits: failed.map(i => this.backends.state[i].wait) };
    if (chosen !== null && this.sticky) this.cookie = chosen;
    world.answer = { status: chosen === null ? 503 : 200, cluster: true, backend: chosen, tries: stops.length };
    world.sound.play('drop');
    this.ui.panel();
  }

  /** Where a guest is, and how visible. */
  #where(g) {
    const { stops, chosen, stay, start } = g;
    const u = this.time - start;
    const front = i => {
      const { at } = this.lanterns[i];
      return V(lerp(at.x, 8.2, 0.12), 0.95, at.z + 1.25);
    };
    const leg = Math.min(Math.floor(u / LEG), stops.length);
    const spread = (hash(g.i) - 0.5) * (g.mine ? 0 : 0.5);
    if (leg < stops.length) {
      const from = leg ? front(stops[leg - 1]) : FROM;
      const p = from.clone().lerp(front(stops[leg]), ss(u / LEG - leg, 0, 1));
      p.y += Math.sin((u / LEG - leg) * Math.PI) * 0.45;
      p.x += spread;
      return { p, a: ss(u, 0, 0.15), leg };
    }
    const since = u - stops.length * LEG;
    if (chosen === null) {
      const p = (stops.length ? front(stops.at(-1)) : FROM).clone();
      return { p, a: 1 - ss(since, 0.1, 1.5), leg, gone: since > 1.6 };
    }
    // Served: around the light, then back with the answer.
    const { at } = this.lanterns[chosen];
    const turn = g.i * 2.4 + since * 1.6;
    const around = V(at.x + Math.cos(turn) * 0.75, 1.75 + 0.5 * hash(g.i, 3), at.z + Math.sin(turn) * 0.75 + 0.25);
    const p = front(chosen)
      .lerp(around, ss(since, 0, 0.5))
      .lerp(FROM, ss(since, stay, stay + 0.8));
    if (since > stay && !g.done) {
      g.done = true;
      this.backends.done(chosen);
    }
    return { p, a: 1 - ss(since, stay + 0.55, stay + 0.85), leg, gone: since > stay + 0.9 };
  }

  lead() {
    if (this.world.moving) return null;
    const mine = this.guests.find(g => g.mine);
    if (!mine) return FROM.clone().setY(0.8 + 0.08 * Math.sin(this.time * 1.7));
    return this.#where(mine).p;
  }
  get life() {
    const mine = this.guests.find(g => g.mine);
    return mine && mine.chosen === null ? this.#where(mine).a : 1;
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const { world, backends } = this;
    const here = world.place?.id === 'lanterns' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    while (this.coming.length && this.coming[0].at <= time) this.#send(this.coming.shift().address);

    let d = 0;
    this.guests = this.guests.filter(g => {
      const { p, a, leg, gone } = this.#where(g);
      if (gone) {
        if (g.chosen !== null && !g.done) backends.done(g.chosen);
        return false;
      }
      if (leg > g.reached) {
        g.reached = leg;
        const at = this.lanterns[g.stops[leg - 1]];
        const dark = leg <= g.failed.length;
        if (dark) at.hit = time;
        else at.flash = time;
        if (g.mine) world.sound.play(dark ? 'tok' : 'chime');
      }
      if (!g.mine && d < CROWD * 2 + 10) this.drops.set(d++, p.x, p.y, p.z, 0.16, VISITOR, clamp(a));
      return true;
    });
    for (; d < CROWD * 2 + 10; d++) this.drops.hide(d);

    this.lanterns.forEach((l, i) => {
      const flash = 0.45 * (1 - ss(time - (l.flash ?? -9), 0, 0.6));
      l.glow = ease(l.glow, this.lit[i] ? 1 : 0, dt, 0.2);
      l.lamp.on(l.glow * (0.9 + flash));
      const wait = backends ? backends.state[i].until - time : 0;
      const text =
        wait > 0 && time - (l.hit ?? -9) < 70 && l.hit
          ? t('lanterns.aside', { n: number(Math.ceil(wait)) })
          : !this.lit[i]
            ? t('lanterns.out')
            : l.count
              ? t(l.count === 1 ? 'lanterns.one' : 'lanterns.many', { n: number(l.count) })
              : '';
      l.label.say(String(i + 1), text);
      l.label.show(this.seen);
      if (this.cells?.[i]) this.cells[i].textContent = number(l.count);
    });
  }

  /* ---------- the panel ---------- */

  panel(el) {
    if (!ready()) return void el.append(h('p', { class: 'say' }, t('noSozu')));
    const { lit, weights } = this;
    const again = change => {
      change();
      this.world.sound.play('tok');
      this.ui.panel();
    };
    this.cells = LANTERNS.map(() => h('b', { class: 'code' }));
    const lantern = (cell, i) =>
      h(
        'div',
        {},
        h(
          'button',
          {
            type: 'button',
            class: 'lamp',
            'aria-pressed': String(lit[i]),
            'aria-label': t('lanterns.lamp', { n: i + 1 }),
            onclick: () => this.#switch(i),
          },
          h('i', {}, i + 1),
          cell,
        ),
        h(
          'select',
          {
            class: 'code',
            'aria-label': t('lanterns.weight', { n: i + 1 }),
            onchange: e =>
              again(() => {
                weights[i] = +e.target.value;
                this.#start();
              }),
          },
          [50, 100, 200].map(w => h('option', { selected: w === weights[i] }, w)),
        ),
      );
    el.append(
      h(
        'div',
        { class: 'row' },
        h('button', { class: 'go', type: 'button', onclick: () => this.#send(ME) }, t('lanterns.mine')),
        h('button', { class: 'line', type: 'button', onclick: () => this.#crowd() }, t('lanterns.crowd', { n: CROWD })),
      ),
      ...(this.told
        ? [h('p', { class: `say${this.told.chosen === null ? ' bad' : ''}`, role: 'status' }, ...rich(this.#tell()))]
        : []),
      choice(
        t('lanterns.algorithm'),
        ALGORITHMS.map(a => [a, t(`lanterns.${a}`)]),
        this.algorithm,
        a =>
          again(() => {
            this.algorithm = a;
            this.told = null;
            this.#start();
          }),
      ),
      h('p', { class: 'text' }, ...rich(t(`lanterns.${this.algorithm}Text`))),
      h('div', { class: 'lamps' }, this.cells.map(lantern)),
      h('p', { class: 'text' }, t('lanterns.hint')),
      check(t('lanterns.sticky'), this.sticky, on =>
        again(() => {
          this.sticky = on;
          this.cookie = null;
          this.told = null;
        }),
      ),
      check(t('lanterns.slow', { n: SLOW + 1 }), this.slow, on => again(() => (this.slow = on))),
    );
  }

  #switch(i) {
    this.lit[i] = !this.lit[i];
    this.world.sound.play('tok');
    this.ui.panel();
  }
  /** The visitor touches the picture, along a ray: a lantern goes out, or is
   *  lit again. */
  touch(eye, ray) {
    const far = ({ at }) => {
      const to = at.clone().setY(1.7).sub(eye);
      return to.addScaledVector(ray, -to.dot(ray)).length();
    };
    const near = this.lanterns.reduce((a, b) => (far(a) < far(b) ? a : b));
    if (far(near) > 1.5) return false;
    this.#switch(near.i);
    return true;
  }

  #crowd() {
    const free = CROWD * 2 - this.guests.length - this.coming.length;
    for (let i = 0; i < Math.min(CROWD, free); i++)
      this.coming.push({ at: this.time + i * 0.11, address: `203.0.113.${10 + i * 5}` });
    this.world.sound.play('rise');
  }

  #tell() {
    const { failed, chosen, stuck, sticky, waits } = this.told;
    const names = failed.map(i => i + 1);
    if (chosen === null) return names.length ? t('lanterns.none', { names: names.join(', ') }) : t('lanterns.noneFree');
    const n = chosen + 1;
    const lines = [];
    if (names.length === 1) lines.push(t('lanterns.retried', { name: names[0], n, wait: number(waits[0]) }));
    else if (names.length) lines.push(t('lanterns.retriedMany', { names: names.join(', '), n }));
    else lines.push(stuck ? t('lanterns.stuck', { n }) : t('lanterns.served', { n }));
    if (sticky && !stuck) lines.push(t('lanterns.cookie', { n }));
    return lines.join(' ');
  }
}
