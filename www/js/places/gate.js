// The gate: a request comes in, a crowd comes in, and a certificate changes
// without the gate being closed.
import { C, V, bump, clamp, ease, hash, lerp, ss } from '../kit.js';
import { h, rich } from '../dom.js';
import { CONNECTIONS_PER_GUEST, Crowd } from '../crowd.js';
import { summary } from '../request.js';
import { number, t } from '../text.js';

const [X, Z] = [-1.2, 30];
const POOL = 170; // drops of the crowd, in one draw call
const MOST_WAITING = 36;

/** Behind the gate: the reserve of buffers, ten basins on both sides. */
const BASINS = [
  [-3.6, 24.6],
  [0.9, 24.6],
  [-5, 23.8],
  [2.4, 23.8],
  [-4.2, 22.6],
  [1.6, 22.6],
  [-6.2, 22.4],
  [3.6, 22.4],
  [-5.3, 21.2],
  [2.7, 21.2],
];

const look = (position, target, fov = 50) => ({ position, direction: target.clone().sub(position).normalize(), fov });
const VIEWS = {
  crowd: look(V(X + 0.1, 8.8, 44.5), V(X, 0, 26.6)),
  certificate: look(V(X + 0.1, 2.9, 40), V(X, 2.5, 30)),
};

const SILENT = C.line.clone().multiplyScalar(0.42);
const VISITOR = C.aqua.clone().multiplyScalar(0.95);
const CLOTH = C.lume.clone().multiplyScalar(1.2);
const RENEWED = C.lume.clone().multiplyScalar(1.15);

export class Gate {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, tab: 'request', passing: null, passed: false });
    this.door = k.gate(X, Z, { rot: Math.PI / 2, w: 5.2, h: 5.2, curtain: 0 });
    k.lantern(X - 4.4, 28.6, { s: 1.2 });
    k.lantern(X + 4.6, 28.6, { s: 1.2 });
    this.basins = BASINS.map(([x, z]) => k.basin(x, z, 0.62, { fill: 0.12 }));
    this.drops = k.drops(POOL);
    this.closed = 0;

    this.crowd = new Crowd();
    this.guests = [];
    this.coming = []; // {at, silent}: they will show at that time
    this.born = 0;

    this.dates = 0; // which date the plate shows
    this.plate = k.board({
      at: [X, 3.62, Z + 0.16],
      w: 3,
      h: 0.86,
      px: 640,
      draw(g, W, H, { name, text }) {
        g.textAlign = 'center';
        g.fillStyle = '#eef3ec';
        g.font = '500 62px Kode';
        g.fillText(name, W / 2, H * 0.46);
        g.fillStyle = '#c9dcd3';
        g.font = '500 44px Shizuku';
        g.fillText(text, W / 2, H * 0.82);
      },
    });
    this.plateSeen = 0;
    this.ember = k.ember();
    this.order = null; // the time when the order of a new certificate left
    this.sessions = [];
    this.nextSession = 0;
    this.time = 0;
    this.say();
  }

  /** The words written in the garden, again after a change of language. */
  say() {
    const dates = t('gate.dates');
    this.plate.show({ name: 'example.com', text: t('gate.expires', { date: dates[this.dates % dates.length] }) });
  }

  enter() {}
  leave() {
    this.passing = null;
    if (this.tab !== 'request') {
      this.tab = 'request';
      this.#empty();
    }
  }

  /** What the place is, said once: the other tabs need the room. */
  get intro() {
    return this.tab === 'request';
  }

  pose() {
    return VIEWS[this.tab] ?? null;
  }

  /** Where the drop of the visitor is while the gate leads it. */
  lead() {
    if (!this.passing) return null;
    const { from, start } = this.passing;
    const u = this.time - start;
    if (u < 1.1) return from.clone().lerp(V(X, 1.05, Z + 3), ss(u, 0, 1.1));
    const inside = V(X, 1.05 - 0.2 * ss(u, 2, 3), lerp(Z + 3, 25.6, ss(u, 1, 3)));
    inside.y += 0.08 * Math.sin(u * 2);
    return inside;
  }

  /* ---------- the panel ---------- */

  panel(el) {
    this.el = el;
    const tabs = ['request', 'crowd', 'certificate'].map(tab =>
      h(
        'button',
        { type: 'button', role: 'tab', 'aria-selected': String(this.tab === tab), onclick: () => this.#open(tab) },
        t(`gate.${tab}`),
      ),
    );
    el.replaceChildren(h('div', { class: 'tabs', role: 'tablist' }, tabs), ...this[`${this.tab}Panel`]());
    this.shown = null;
    this.#write();
  }

  #open(tab) {
    if (tab === this.tab) return;
    this.tab = tab;
    this.passing = null;
    this.#empty();
    this.ui.panel();
  }

  requestPanel() {
    return [
      h('p', { class: 'text' }, t('gate.requestText')),
      this.ui.requestForm(t('gate.pass'), () => this.#pass()),
      (this.passedText = h(
        'p',
        { class: 'say', role: 'status', hidden: !this.passed },
        ...rich(t('gate.passed', { request: summary(this.world.request) })),
      )),
    ];
  }

  crowdPanel() {
    const { crowd } = this;
    const cap = (key, name, values) =>
      h(
        'label',
        { class: 'field' },
        h('span', { class: 'code' }, key),
        h(
          'select',
          { class: 'code', onchange: e => (crowd[name] = +e.target.value) },
          values.map(v => h('option', { value: v, selected: v === crowd[name] }, number(v))),
        ),
      );
    const meter = name => h('div', { class: 'meter' }, h('span', {}, t(`gate.${name}`)), h('b', {}), h('i', {}));
    this.meters = { connections: meter('connections'), buffers: meter('buffers') };
    this.state = h('p', { class: 'say', role: 'status' });
    this.more = h('button', { class: 'go whole', type: 'button', onclick: () => this.#call(20, false) }, t('gate.more'));
    this.quiet = h('button', { class: 'line', type: 'button', onclick: () => this.#call(5, true) }, t('gate.silent'));
    return [
      h(
        'div',
        { class: 'row' },
        this.more,
        this.quiet,
        h('button', { class: 'line', type: 'button', onclick: () => this.#goAway(15) }, t('gate.leave')),
      ),
      this.state,
      this.meters.connections,
      this.meters.buffers,
      h('p', { class: 'text' }, t('gate.crowdText')),
      h(
        'div',
        { class: 'row' },
        cap('max_connections', 'maxConnections', [400, 10_000]),
        cap('max_buffers', 'maxBuffers', [500, 1_000, 2_000]),
      ),
    ];
  }

  certificatePanel() {
    this.replace = h('button', { class: 'order', type: 'button', onclick: () => this.#replace() }, t('gate.replace'));
    this.counts = ['before', 'after'].map(name =>
      h('div', { class: 'meter' }, h('span', {}, t(`gate.${name}`)), h('b', {}), h('i', {})),
    );
    return [
      h('p', { class: 'text' }, t('gate.certificateText')),
      this.replace,
      ...this.counts,
      h('p', { class: 'text' }, h('code', {}, 'sozu certificate replace')),
    ];
  }

  /** What changes in the panel, only when it changes. */
  #write() {
    const { crowd } = this;
    if (this.tab === 'crowd' && this.meters) {
      const { connections, buffers, closed, evicted } = crowd;
      const waiting = crowd.waiting.length * CONNECTIONS_PER_GUEST;
      const state = [connections, buffers, closed, waiting, evicted, crowd.maxConnections, crowd.maxBuffers].join();
      if (state === this.shown) return;
      this.shown = state;
      const set = (meter, value, most) => {
        meter.classList.toggle('full', value >= most * 0.98);
        meter.children[1].textContent = `${number(value)} / ${number(most)}`;
        meter.children[2].style.setProperty('--v', clamp(value / most));
      };
      set(this.meters.connections, connections, crowd.maxConnections);
      set(this.meters.buffers, buffers, crowd.maxBuffers);
      const text = closed
        ? t(closed === 'buffers' ? 'gate.closed' : 'gate.closedConnections', { n: number(waiting) })
        : t('gate.open');
      this.state.replaceChildren(
        ...rich(`${text} ${evicted ? t('gate.evicted', { n: number(evicted) }) : closed ? '' : t('gate.evictedNone')}`.trim()),
      );
      this.state.classList.toggle('bad', !!closed);
    }
    if (this.tab === 'certificate' && this.counts) {
      const open = this.sessions.filter(s => s.certificate !== undefined && !s.gone);
      const after = open.filter(s => s.certificate === this.dates).length;
      const [a, b] = [open.length - after, after];
      const state = `${a},${b}`;
      if (state === this.shown) return;
      this.shown = state;
      [a, b].forEach((n, i) => {
        this.counts[i].children[1].textContent = number(n);
        this.counts[i].children[2].style.setProperty('--v', n / Math.max(1, open.length));
      });
    }
  }

  /* ---------- what the visitor asks for ---------- */

  #pass() {
    const { world } = this;
    if (world.still) this.passing = { from: V(X, 1, Z + 5), start: this.time - 3 };
    else this.passing = { from: V(X + 0.7, 1, Z + 4.4), start: this.time };
    this.passed = false;
    this.passedText.hidden = true;
    world.sound.play('drop');
  }

  /** `n` guests come. */
  #call(n, silent) {
    const free = POOL - this.guests.length - this.coming.length;
    for (let i = 0; i < Math.min(n, free); i++) this.coming.push({ at: this.time + i * 0.07, silent });
  }
  #goAway(n) {
    const leaving = this.crowd.inside.filter(g => !g.silent).slice(0, n);
    leaving.forEach((guest, i) => {
      this.crowd.leave(guest);
      guest.state = 'leaving';
      guest.wait = this.time + i * 0.05;
    });
    this.world.sound.play('drop');
  }
  #replace() {
    if (this.order !== null) return;
    this.order = this.time;
    this.world.sound.play('order');
    this.replace.disabled = true;
  }
  /** Start again with nobody. */
  #empty() {
    const { maxConnections, maxBuffers } = this.crowd;
    this.crowd = new Crowd({ maxConnections, maxBuffers });
    this.guests = [];
    this.coming = [];
    this.sessions = [];
    this.nextSession = this.time;
    this.order = null;
    this.ember.go(null);
    this.drops.hideAll();
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    let curtain = 0;
    if (this.passing) {
      const u = time - this.passing.start;
      curtain = bump(u, 1.3, 2.5, 0.5) * 0.5;
      if (u > 3 && !this.passed) {
        this.passed = true;
        this.world.sound.play('chime');
        if (this.tab === 'request' && this.passedText) this.ui.panel();
      }
      if (u > 7) this.passing = null;
    }
    if (this.tab === 'crowd') this.#crowd(time, dt);
    if (this.tab === 'certificate') this.#certificate(time, dt);
    this.closed = ease(this.closed, this.tab === 'crowd' && this.crowd.closed ? 1 : 0, dt, 0.25);
    this.door.curtain(Math.max(curtain, this.closed), CLOTH);
    this.plateSeen = ease(this.plateSeen, this.tab === 'certificate' ? 1 : 0, dt, 0.3);
    this.plate.op(this.plateSeen);
    const used = this.tab === 'crowd' ? this.crowd.buffers / this.crowd.maxBuffers : 0.12;
    this.basins.forEach((b, i) => {
      this.fill ||= [];
      this.fill[i] = ease(this.fill[i] ?? 0.12, Math.max(0.08, used), dt, 0.4);
      if (Math.abs((this.filled ||= [])[i] - this.fill[i]) > 0.003 || this.filled[i] === undefined)
        b.fill((this.filled[i] = this.fill[i]));
    });
    if (this.el?.isConnected) this.#write();
  }

  #crowd(time, dt) {
    const { crowd } = this;
    while (this.coming.length && this.coming[0].at <= time) {
      const i = this.born++;
      const { silent } = this.coming.shift();
      this.guests.push({ i, silent, state: 'coming', p: V(X + (hash(i) - 0.5) * 7, 0.6, 43 + hash(i, 2) * 3), a: 0 });
    }
    // At the gate: in, or in the queue that the kernel holds.
    for (const g of this.guests)
      if (g.state === 'coming' && g.p.z < Z + 3.4) {
        g.state = 'waiting';
        crowd.arrive(g);
      }
    const { entered, evicted } = crowd.settle();
    for (const g of entered) Object.assign(g, { state: 'in', through: false, basin: g.i % BASINS.length });
    for (const g of evicted) Object.assign(g, { state: 'evicted', wait: time });
    if (entered.length) this.world.sound.play('drop');
    if (evicted.length) this.world.sound.play('stop');
    crowd.waiting.forEach((g, i) => (g.slot = i));

    this.guests.forEach(g => {
      const { i, p } = g;
      let goal = null;
      let speed = 6.5;
      if (g.state === 'coming') goal = V(X + (hash(i) - 0.5) * 3.6, 0.6, Z + 3);
      else if (g.state === 'waiting') goal = V(X + ((g.slot % 9) - 4) * 0.62, 0.45, Z + 2.2 + Math.floor(g.slot / 9) * 0.66);
      else if (g.state === 'in') {
        if (!g.through) {
          goal = V(X + (hash(i) - 0.5) * 3.4, 0.7, Z - 1.4);
          if (p.z < Z - 1) g.through = true;
        } else {
          const [x, z] = BASINS[g.basin];
          const [a, r] = [hash(i, 5) * 6.283, Math.sqrt(hash(i, 6)) * 0.5];
          goal = V(x + Math.cos(a) * r, 0.5 + (g.silent ? 0 : 0.07 * Math.sin(time * 2.2 + i)), z + Math.sin(a) * r);
        }
      } else if (time > g.wait) {
        goal = g.state === 'leaving' ? V(-8.6 + hash(i), 0.3, 16) : V(p.x + (p.x > X ? 3 : -3), 0.2, p.z + 1);
        speed = 5;
        g.a -= dt * (g.state === 'leaving' ? 0.75 : 1.4);
        if (g.a <= 0) g.gone = true;
      }
      if (g.state === 'coming' || g.state === 'waiting' || g.state === 'in') g.a = Math.min(1, g.a + dt * 3);
      if (!goal) return;
      const way = goal.sub(p);
      const far = way.length();
      if (far > 0.002) p.addScaledVector(way, Math.min(1, (Math.min(speed, far * 5) * dt) / far));
    });
    this.guests = this.guests.filter(g => !g.gone);
    for (let i = 0; i < POOL; i++) {
      const g = this.guests[i];
      if (g) this.drops.set(i, g.p.x, g.p.y, g.p.z, 0.15, g.silent ? SILENT : VISITOR, clamp(g.a));
      else this.drops.hide(i);
    }
    if (this.more) this.more.disabled = this.quiet.disabled = crowd.waiting.length >= MOST_WAITING;
  }

  #certificate(time) {
    if (this.order !== null) {
      const u = time - this.order;
      const from = V(X + 7, 1.6, Z + 6);
      const to = V(X, 3.62, Z + 0.3);
      const p = from.lerp(to, ss(u, 0, 1.4));
      p.y += Math.sin(ss(u, 0, 1.4) * Math.PI) * 1.4;
      this.ember.go(p, time);
      if (u > 1.4) {
        this.dates++;
        this.say();
        this.world.sound.play('chime');
        this.order = null;
        this.landed = time;
        if (this.replace) this.replace.disabled = false;
      }
    } else {
      const u = time - (this.landed ?? -9);
      this.ember.go(u < 0.5 ? V(X, 3.62, Z + 0.3) : null, time, 1 - u * 2);
    }

    if (time >= this.nextSession) {
      this.sessions.push({ i: this.born++, start: time });
      this.nextSession = time + 0.42;
    }
    for (const s of this.sessions) {
      const u = time - s.start;
      if (u > 1.9 && s.certificate === undefined) s.certificate = this.dates;
      if (u > 13) s.gone = true;
    }
    this.sessions = this.sessions.filter(s => time - s.start < 15);
    for (let i = 0; i < POOL; i++) {
      const s = this.sessions[i];
      if (!s) {
        this.drops.hide(i);
        continue;
      }
      const u = time - s.start;
      const side = (hash(s.i) - 0.5) * 3.2;
      const [x, z] = BASINS[s.i % BASINS.length];
      const door = V(X + side, 0.75, Z);
      const p =
        u < 1.9
          ? V(X + side * 1.6, 0.6, Z + 12).lerp(door, u / 1.9)
          : door.lerp(
              V(x + (hash(s.i, 3) - 0.5) * 0.7, 0.5 + 0.06 * Math.sin(time * 2 + s.i), z + (hash(s.i, 4) - 0.5) * 0.7),
              ss(u, 1.9, 4),
            );
      const c = s.certificate === undefined ? VISITOR : s.certificate === this.dates ? RENEWED : VISITOR;
      this.drops.set(i, p.x, p.y, p.z, 0.16, c, ss(u, 0, 0.5) * (1 - ss(u, 13, 14.6)));
    }
  }
}
