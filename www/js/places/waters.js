// The open waters: a TCP stream between two basins, one for each way, and a UDP
// pond whose flows the manager of Sōzu keeps.
import { C, V, clamp, ease, hash, lerp, ss } from '../kit.js';
import { check, h, meter, rich, steps, tabs } from '../dom.js';
import { pond, ready } from '../sozu.js';
import { number, t } from '../text.js';

const look = (position, target) => ({ position, direction: target.clone().sub(position).normalize(), fov: 50 });

/* ---------- the stream ---------- */

const CLIENT = V(-26.6, 0, 19.4);
const BACKEND = V(-26.6, 0, 9.4);
/** The two ways: where each runs, and which end drinks from its basin. */
const WAYS = [
  { x: -25.1, from: CLIENT, to: BACKEND, end: 'backend' },
  { x: -28.1, from: BACKEND, to: CLIENT, end: 'client' },
];
const MIDDLE = 14.4;
const BUFFER = 16_393; // `buffer_size`, by default
const FILL = 3.4; // seconds to fill a basin that nobody empties
const QUIET = 30; // seconds without a byte: the shorter of the two timeouts
const BEADS = 7; // drops on each half of a way

/* ---------- the pond ---------- */

const POND = V(-36.4, 0, 7.4);
const FLOWS = 4;
const CLIENTS = 6;
const ANSWER = 1.1; // seconds a backend takes
const onPond = (x, z, y = 0.55) => POND.clone().add(V(x, y, z));
const SHORE = Array.from({ length: CLIENTS }, (_, i) => {
  const turn = lerp(0.12, 1.45, i / (CLIENTS - 1));
  return onPond(5.1 * Math.cos(turn), 5.1 * Math.sin(turn), 0.3);
});
const LAMPS = [
  [-1.6, -4.9],
  [-3.9, -3.3],
  [-5, -0.9],
].map(([x, z]) => onPond(x, z, 0));
const RINGS = [
  [1.1, 0.9],
  [-0.9, 1.3],
  [0.8, -1.2],
  [-1.3, -0.8],
].map(([x, z]) => onPond(x, z));

const VIEWS = {
  tcp: [look(V(-18, 7, 15.4), V(-26.8, 0.4, 14.2)), look(V(-26.4, 12, 27.5), V(-26.6, 0.4, 13.9))],
  udp: [look(V(-27.6, 7.2, 15.6), V(-37.2, 0.4, 6.2)), look(V(-29, 11.6, 17.4), V(-37, 0, 6))],
};

export class Waters {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, time: 0, seen: 0, tab: 'tcp', touched: false });
    // The stream.
    k.stone(CLIENT.x, CLIENT.z, 0.95, { seed: 3, flat: 0.55 });
    this.server = k.lantern(BACKEND.x, BACKEND.z - 0.4, { s: 1.35, on: 1 });
    this.ways = WAYS.map(way => {
      const { x, from, to } = way;
      const side = Math.sign(to.z - from.z);
      const reach = (a, b) => [
        [a.x + (x - a.x) * 0.62, a.z + side * 0.9],
        [x, lerp(a.z, b.z, 0.55)],
        [x, b.z],
      ];
      const middle = V(x, 0, MIDDLE);
      const [near, far] = [middle.clone(), middle.clone()];
      near.z -= side * 1.15;
      far.z += side * 1.15;
      const into = k.river(reach(from, near), { w: 0.62, op: 0.85 });
      const out = k.river(
        [
          [x, far.z],
          [x, lerp(far.z, to.z, 0.45)],
          [to.x + (x - to.x) * 0.62, to.z - side * 0.9],
        ],
        { w: 0.62, op: 0.85 },
      );
      const gate = k.slab(lerp(x, to.x, 0.2), 0.4, to.z - side * 2, 1.1, 0.8, 0.14);
      return {
        ...way,
        into,
        out,
        gate,
        basin: k.basin(x, MIDDLE, 1.05, { h: 0.6, fill: 0.2 }),
        label: k.label({ at: V(x, 1.35, MIDDLE), code: true }),
        level: 0,
        closed: 0,
        rates: [1, 1], // how fast the water goes, before and after the basin
        phases: [hash(x), hash(x, 1)],
      };
    });
    this.ends = [
      k.label({ at: CLIENT.clone().setY(1.2), title: 'client' }),
      k.label({ at: BACKEND.clone().setY(3.3), title: 'backend' }),
    ];
    this.stream = k.drops(BEADS * 4);
    this.stuck = { client: false, backend: false };
    this.open = true;
    this.still = 0; // seconds without a byte

    // The pond.
    this.basin = k.basin(POND.x, POND.z, 3.6, { h: 0.5, fill: 0.9 });
    this.lamps = LAMPS.map((at, i) => ({
      at,
      lamp: k.lantern(at.x, at.z, { s: 1.15, on: 1 }),
      label: k.label({ at: at.clone().setY(3), title: String(i + 1), code: true }),
      flash: -9,
    }));
    this.shore = SHORE.map((at, i) => {
      k.stone(at.x, at.z, 0.42, { seed: i, flat: 0.4, ring: false });
      return k.label({ at: at.clone().setY(0.95), code: true });
    });
    // A flow is a circle on the water, which closes as its time runs out.
    this.rings = RINGS.map(at => {
      const circle = Array.from({ length: 49 }, (_, i) => {
        const turn = (i / 48) * Math.PI * 2;
        return at.clone().add(V(0.72 * Math.sin(turn), 0, 0.72 * Math.cos(turn)));
      });
      return {
        at,
        line: k.line(circle, { r: 0.028, color: C.aqua, base: 1.5 }).op(0),
        label: k.label({ at: at.clone().setY(0.95), code: true }),
        shown: 0,
      };
    });
    this.drops = k.drops(48);
    this.lit = LAMPS.map(() => true);
    this.idle = 10;
    this.once = false;
    if (ready()) this.#start();
  }

  #start() {
    pond.start({ flows: FLOWS, backends: LAMPS.length, idle: this.idle, responses: +this.once });
    this.born = this.time;
    Object.assign(this, { flows: [], flying: [], due: [], coming: [], told: null });
  }

  leave() {
    this.coming = [];
  }
  get intro() {
    return !this.touched;
  }
  pose() {
    return VIEWS[this.tab][this.world.tall > 0.5 ? 1 : 0];
  }

  /* ---------- the stream ---------- */

  #plug(end) {
    this.touched = true;
    this.stuck[end] = !this.stuck[end];
    this.world.sound.play('tok');
    this.ui.panel();
  }
  #connect() {
    Object.assign(this, { open: true, still: 0, stuck: { client: false, backend: false } });
    for (const way of this.ways) way.level = 0;
    this.world.sound.play('rise');
    this.ui.panel();
  }

  #flow(dt) {
    let moved = false;
    let i = 0;
    for (const way of this.ways) {
      const stuck = this.stuck[way.end];
      const drinks = this.open && !stuck;
      way.level = clamp(way.level + (dt / FILL) * (this.open ? (stuck ? 1 : -1.6) : 0));
      const brings = this.open && !(stuck && way.level >= 1);
      moved ||= drinks || brings;
      way.closed = ease(way.closed, stuck ? 1 : 0, dt, 0.14);
      way.gate.position.y = lerp(1.35, 0.32, way.closed);
      way.gate.visible = way.closed > 0.02;
      way.basin.fill(0.22 + 0.72 * way.level);
      [brings, drinks].forEach((on, half) => {
        way.rates[half] = ease(way.rates[half], on ? 1 : 0, dt, 0.25);
        way.phases[half] = (way.phases[half] + dt * 0.36 * way.rates[half]) % 1;
        const path = (half ? way.out : way.into).speed(way.rates[half]).curve;
        const bytes = this.open ? 1 : 0;
        for (let j = 0; j < BEADS; j++, i++) {
          const u = (j / BEADS + way.phases[half]) % 1;
          // Below the gate there is no water left to carry.
          const dry = half ? 1 - way.closed : 1;
          const p = path.getPointAt(u);
          this.stream.set(i, p.x, 0.2, p.z, 0.1, undefined, bytes * dry * Math.min(1, u * 8, (1 - u) * 8));
        }
      });
      const n = number(Math.round((way.level * BUFFER) / 10) * 10 > BUFFER - 10 ? BUFFER : Math.round(way.level * BUFFER));
      way.label.say(t('waters.octets', { n }));
      way.label.show(this.tab === 'tcp' && this.open ? this.seen : 0);
    }
    if (!this.open) return;
    const before = this.still;
    this.still = moved ? 0 : this.still + dt;
    if (this.still >= QUIET) {
      this.open = false;
      this.world.sound.play('stop');
      this.ui.panel();
    } else if (!!before !== !!this.still) this.ui.panel();
    else if (this.wait) this.wait.set(t('waters.seconds', { n: number(Math.ceil(QUIET - this.still)) }), 1 - this.still / QUIET);
  }

  /* ---------- the pond ---------- */

  get ms() {
    return (this.time - this.born) * 1000;
  }
  #send(client) {
    if (!ready()) return;
    this.touched = true;
    const before = this.flows;
    this.#act(pond.send(client, this.lit, this.ms), { client, before });
    this.world.sound.play('drop');
    this.ui.panel();
  }

  /** Play what the manager asks for. `client` is the one who sent, if any. */
  #act({ events, flows }, { client, before = this.flows } = {}) {
    const { time } = this;
    this.flows = flows;
    let changed = false;
    const fly = (from, to, start, more) => this.flying.push({ from, to, start, ...more });
    const known = before.find(f => f.client === client);
    for (const [what, a, why] of events) {
      if (what === 'close') {
        const old = before.find(f => f.id === a);
        changed = true;
        if (old) this.#say(why === 'idle' ? 'idleEnd' : why, { client: old.client });
      }
      if (what === 'drop') {
        this.#say(why === 'NoBackend' ? 'nobody' : 'shed', { client });
        fly(SHORE[client], POND, time, { lost: true, client });
      }
      if (what === 'sent') {
        const flow = flows.find(f => f.client === client) ?? known;
        const middle = RINGS[flow.id];
        fly(SHORE[client], middle, time, { client });
        fly(middle, LAMPS[flow.backend].clone().setY(1.4), time + 0.55, { client, lamp: flow.backend });
        this.due.push({ at: time + 0.55 + ANSWER, flow: flow.id, client });
        const gone = events.some(e => e[2] === 'displaced');
        if (!gone) this.#say(known ? (flow.talk ? 'talk' : 'again') : 'open', { client, backend: flow.backend });
      }
      if (what === 'back') {
        const flow = before.find(f => f.client === a);
        const middle = RINGS[flow.id];
        fly(LAMPS[flow.backend].clone().setY(1.4), middle, time, { client: a, back: true });
        fly(middle, SHORE[a], time + 0.5, { client: a, back: true });
        this.lamps[flow.backend].flash = time;
      }
    }
    return changed || events.length > 0;
  }
  #say(what, { client, backend }) {
    this.told = { what, client, backend };
  }

  #rain(dt) {
    if (!ready()) return;
    const { time } = this;
    let changed = false;
    while (this.coming.length && this.coming[0].at <= time) this.#send(this.coming.shift().client);
    while (this.due.length && this.due[0].at <= time) {
      const { flow, client } = this.due.shift();
      // The flow may have ended, and its slot may be someone else's.
      const live = this.flows.find(f => f.id === flow && f.client === client);
      if (live && this.lit[live.backend]) changed = this.#act(pond.reply(flow, this.ms)) || changed;
    }
    const { events, flows } = pond.tick(this.ms);
    if (events.length) changed = this.#act({ events, flows }) || changed;
    this.flows = flows;
    if (changed) this.ui.panel();

    this.rings.forEach((ring, id) => {
      const flow = flows.find(f => f.id === id);
      ring.shown = ease(ring.shown, flow ? 1 : 0, dt, 0.16);
      ring.line.op(ring.shown * (flow?.talk ? 1 : 0.6));
      if (flow) {
        ring.line.head(clamp(flow.left / (this.idle * 1000)));
        ring.line.color(flow.talk ? C.lume : C.aqua);
        ring.label.say(this.#name(flow.client), t('waters.seconds', { n: number(Math.ceil(flow.left / 1000)) }));
      }
      ring.label.show(this.tab === 'udp' && flow ? this.seen : 0);
    });

    this.flying = this.flying.filter(f => time - f.start < (f.lost ? 1.1 : 0.55));
    let i = 0;
    for (const f of this.flying) {
      if (f.client === 0 || time < f.start || i >= 48) continue;
      const { p, a } = this.#where(f);
      this.drops.set(i++, p.x, p.y, p.z, 0.13, undefined, a);
    }
    for (; i < 48; i++) this.drops.hide(i);
  }
  #where({ from, to, start, lost }) {
    const u = clamp((this.time - start) / 0.55);
    const p = from.clone().lerp(to, ss(u, 0, 1));
    p.y = lerp(from.y, to.y, u) + Math.sin(u * Math.PI) * 0.9;
    return { p, a: lost ? 1 - ss(this.time - start, 0.4, 1.1) : 1 };
  }
  #name(client) {
    return `:${50_000 + client}`;
  }

  /** The drop of the visitor is their datagram. In the stream it steps aside. */
  lead() {
    if (this.world.moving || this.tab === 'tcp') return null;
    const mine = this.flying?.find(f => !f.client && this.time >= f.start);
    if (mine) return this.#where(mine).p;
    const rest = this.due?.find(d => !d.client);
    const flow = rest && this.flows.find(f => f.id === rest.flow);
    if (flow) return LAMPS[flow.backend].clone().setY(1.4);
    return SHORE[0].clone().setY(0.62 + 0.05 * Math.sin(this.time * 1.7));
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const { world, tab } = this;
    const here = world.place?.id === 'waters' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    this.#flow(dt);
    this.#rain(dt);
    for (const end of this.ends) end.show(tab === 'tcp' ? this.seen : 0);
    this.lamps.forEach((l, i) => {
      l.lamp.on((this.lit[i] ? 0.9 : 0) + 0.45 * (1 - ss(time - l.flash, 0, 0.6)));
      l.label.show(tab === 'udp' ? this.seen : 0);
    });
    this.shore.forEach((label, i) => {
      label.say(this.#name(i), i ? '' : t('waters.you'));
      label.show(tab === 'udp' ? this.seen : 0);
    });
  }

  touch(eye, ray) {
    if (this.tab !== 'udp') return false;
    const far = at => {
      const to = at.clone().sub(eye);
      return to.addScaledVector(ray, -to.dot(ray)).length();
    };
    const near = SHORE.reduce((a, b, i) => (far(b) < far(SHORE[a]) ? i : a), 0);
    if (far(SHORE[near]) > 0.8) return false;
    this.#send(near);
    return true;
  }

  /* ---------- the panel ---------- */

  panel(el) {
    const names = ['tcp', 'udp'].map(tab => [tab, t(`waters.${tab}`)]);
    const open = tab => {
      this.tab = tab;
      this.world.sound.play('page');
      this.ui.panel();
    };
    this.wait = null;
    el.append(tabs(names, this.tab, open), ...(this.tab === 'tcp' ? this.#tcpPanel() : this.#udpPanel()));
  }

  #tcpPanel() {
    const { stuck, open } = this;
    const say = !open
      ? 'closed'
      : stuck.client && stuck.backend
        ? 'both'
        : stuck.client
          ? 'client'
          : stuck.backend
            ? 'backend'
            : 'free';
    if (this.still) this.wait = meter(t('waters.quiet'));
    return [
      h('p', { class: `say${open ? '' : ' bad'}`, role: 'status' }, ...rich(t(`waters.${say}Text`))),
      ...(open
        ? [
            check(t('waters.stuckClient'), stuck.client, () => this.#plug('client')),
            check(t('waters.stuckBackend'), stuck.backend, () => this.#plug('backend')),
          ]
        : [h('button', { class: 'go', type: 'button', onclick: () => this.#connect() }, t('waters.connect'))]),
      this.wait,
      h('p', { class: 'text' }, ...rich(t('waters.tcpText'))),
    ].filter(Boolean);
  }

  #udpPanel() {
    if (!ready()) return [h('p', { class: 'say' }, t('noSozu'))];
    const { told, idle } = this;
    const change = act => {
      act();
      this.#start();
      this.world.sound.play('tok');
      this.ui.panel();
    };
    const line = told && {
      client: this.#name(told.client),
      backend: told.backend === undefined ? '' : told.backend + 1,
      s: number(idle),
    };
    const throwOne = client =>
      h(
        'button',
        { class: `line code${client ? '' : ' chip'}`, type: 'button', onclick: () => this.#send(client) },
        this.#name(client),
      );
    return [
      h('p', { class: 'say', role: 'status' }, ...rich(told ? t(`waters.${told.what}`, line) : t('waters.throw'))),
      h(
        'div',
        { class: 'chips', role: 'group', 'aria-label': t('waters.clients') },
        SHORE.map((_, i) => throwOne(i)),
      ),
      h(
        'button',
        {
          class: 'line',
          type: 'button',
          onclick: () => {
            for (let i = 1; i < CLIENTS; i++) this.coming.push({ at: this.time + i * 0.7 - 0.7, client: i });
          },
        },
        t('waters.all'),
      ),
      steps(
        t('waters.idle'),
        [5, 10, 30].map(s => [s, t('waters.seconds', { n: s })]),
        idle,
        s => change(() => (this.idle = s)),
      ),
      check(t('waters.once'), this.once, on => change(() => (this.once = on))),
      h('p', { class: 'text' }, ...rich(t('waters.udpText', { n: FLOWS }))),
    ];
  }
}
