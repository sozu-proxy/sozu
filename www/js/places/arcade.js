// The walk of gates: what a route does with a request before it chooses a
// backend. Each gate is one of its settings, in the order Sōzu reads them.
import { C, V, clamp, curve, ease, ss } from '../kit.js';
import { choice, h, rich } from '../dom.js';
import { NEIGHBOURS, message, toToml, walk } from '../route.js';
import { ready, readMessage } from '../sozu.js';
import { t } from '../text.js';

/** The gates along the path: `[x, z, how far they turn]`. */
const GATES = [
  [9.5, -1.5, 0.5],
  [7.2, -5.4, 0.55],
  [4.6, -9.2, 0.62],
  [1.6, -12.6, 0.7],
];
const NAMES = ['redirect', 'password', 'change', 'limit'];
const WAY = curve([V(10.7, 1.1, 2.6), ...GATES.map(([x, z]) => V(x, 1.1, z)), V(-0.9, 1.1, -15.4)]);
const LONG = WAY.getLength();
/** How far along the way each gate stands, in metres. */
const AT = GATES.map(([x, z]) => {
  let best = 0;
  for (let s = 0; s <= LONG; s += 0.05) {
    const near = p => Math.hypot(p.x - x, p.z - z);
    if (near(WAY.getPointAt(s / LONG)) < near(WAY.getPointAt(best / LONG))) best = s;
  }
  return best;
});
const BEFORE = 1.25; // where the drop waits for its answer, in front of a gate
const SPEED = 3.4;
const REFUSED = C.lume.clone().multiplyScalar(1.1);
const NEIGHBOUR = C.aqua.clone().multiplyScalar(0.95);

const place = s => WAY.getPointAt(clamp(s / LONG));

export class Arcade {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, time: 0, seen: 0, trip: null, told: null });
    this.gates = GATES.map(([x, z, turn], i) => ({
      gate: k.gate(x, z, { rot: Math.PI / 2 + turn, s: 0.95, curtain: 0 }),
      label: k.label({ at: [x, 2.12, z] }),
      name: NAMES[i],
      veil: 0,
      lit: 0,
    }));
    // The connections that the neighbours already hold, behind the last gate.
    this.neighbours = k.drops(NEIGHBOURS);
    this.network = k.label({ at: place(AT[3] + 1.6).add(V(0.75, -0.1, 0.2)), title: '198.51.100.0/24', code: true });
  }

  leave() {
    this.trip = null;
  }
  play() {
    this.follow();
  }
  get intro() {
    return !this.told;
  }

  /** Which gates have something to do. */
  #active() {
    const { redirect, auth, change, limit } = this.world.route;
    return [redirect, auth, change, limit].map(Boolean);
  }

  /* ---------- following the drop ---------- */

  follow() {
    const { world } = this;
    const result = walk(world.route, world.request);
    const last = result.status ? result.steps.at(-1).gate : 3;
    // Legs in metres along the way: up to each gate, then through it.
    const legs = [];
    let at = 0;
    for (let gate = 0; gate <= last; gate++) {
      const stop = AT[gate] - BEFORE;
      legs.push({ from: at, to: stop, gate, wait: this.#active()[gate] ? 0.55 : 0 });
      at = stop;
    }
    if (!result.status) legs.push({ from: at, to: LONG, gate: 4, wait: 0 });
    this.trip = { legs, i: 0, start: this.time, at, s: 0, result, last };
    this.told = { result, upTo: -1 };
    world.answer = null;
    world.sound.play('drop');
    if (world.still) {
      this.trip.i = legs.length;
      this.trip.s = at;
      this.#end();
    }
    this.ui.panel();
  }

  #leg() {
    const { trip, world } = this;
    const leg = trip.legs[trip.i];
    if (leg.wait) {
      const out = trip.result.status && leg.gate === trip.last;
      this.told.upTo = leg.gate;
      world.sound.play(out ? 'stop' : 'tok');
      this.#tell();
    }
    trip.i++;
    trip.start = this.time;
    if (trip.i === trip.legs.length) this.#end();
  }
  #end() {
    const { trip, world } = this;
    trip.end = this.time;
    this.told.upTo = 4;
    world.answer = trip.result.status ? { status: trip.result.status, cluster: trip.result.cluster } : null;
    if (!trip.result.status) world.sound.play('chime');
    this.ui.panel();
  }

  get #over() {
    const { trip } = this;
    return trip?.end !== undefined && this.time - trip.end > 8;
  }
  lead() {
    const { trip } = this;
    if (this.world.moving) return null;
    if (!trip || this.#over) return place(0.4).setY(1.1 + 0.08 * Math.sin(this.time * 1.7));
    return place(trip.s).setY(1.1 + 0.05 * Math.sin(this.time * 2.4));
  }
  /** A request that a gate stops pales, then goes out. */
  get life() {
    const { trip } = this;
    if (!trip?.end || this.#over || !trip.result.status) return 1;
    return 1 - 0.85 * ss(this.time, trip.end + 0.3, trip.end + 1.8);
  }

  /** The camera walks behind the drop. */
  pose() {
    const { trip, world } = this;
    if (!trip || world.still || this.#over) return null;
    const along = WAY.getTangentAt(clamp(trip.s / LONG));
    const at = place(trip.s);
    // Low enough to go under the beams, as the drop does.
    const goal = place(trip.s - 5.4).setY(1.75);
    if (trip.s < 5.4) goal.addScaledVector(WAY.getTangentAt(0), trip.s - 5.4);
    this.eye ||= goal.clone();
    this.goal = goal;
    const target = at.addScaledVector(along, 2).setY(1.5);
    return { position: this.eye, direction: target.sub(this.eye).normalize(), fov: 50 };
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const { trip, world } = this;
    if (trip && trip.end === undefined) {
      const leg = trip.legs[trip.i];
      const length = (leg.to - leg.from) / SPEED;
      const u = time - trip.start;
      trip.s = leg.from + (leg.to - leg.from) * (leg.wait ? ss(u, 0, length * 1.15) : clamp(u / length));
      if (u > (leg.wait ? length * 1.15 + leg.wait : length)) this.#leg();
    }
    if (this.pose()) this.eye.lerp(this.goal, 1 - Math.exp(-dt / 0.4));
    else this.eye = null;

    const here = world.place?.id === 'arcade' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    const active = this.#active();
    const running = trip && !this.#over;
    this.gates.forEach((g, i) => {
      const asked = running && this.told.upTo >= i && active[i] && i <= trip.last;
      const out = asked && trip.result.status && trip.last === i;
      g.lit = ease(g.lit, active[i] ? 1 : 0, dt, 0.25);
      g.veil = ease(g.veil, out ? 1 : asked ? 0 : active[i] ? 0.42 : 0, dt, 0.16);
      g.gate.curtain(g.veil, REFUSED).tint(asked && !out ? C.ivory : C.line, 0.3 + 0.75 * g.lit);
      const name = t(`arcade.${g.name}`);
      if (out) g.label.say(String(trip.result.status), name);
      else g.label.say(name, asked ? t(i === 2 ? 'arcade.changed' : 'arcade.passes') : this.#state(i));
      // On the way, only the gate in front of the drop has its name.
      const near = !running || (trip.s > AT[i] - 4.2 && trip.s < AT[i] + 1.6);
      g.label.show(near ? this.seen : 0);
    });
    const counted = active[3] ? 1 : 0;
    this.counted = ease(this.counted ?? 0, counted, dt, 0.3);
    for (let i = 0; i < NEIGHBOURS; i++) {
      const p = place(AT[3] + 1.4 + 0.5 * i);
      this.neighbours.set(i, p.x + 0.75, 0.55 + 0.07 * Math.sin(time * 2 + i * 2), p.z + 0.2, 0.17, NEIGHBOUR, this.counted);
    }
    this.network.show(active[3] && running && trip.s > AT[3] - 3.5 && trip.s < AT[3] + 0.6 ? this.seen : 0);
  }

  #state(i) {
    const { redirect, auth, change, limit } = this.world.route;
    const said = [
      redirect,
      auth && 'required_auth',
      change && t(`arcade.${change}Short`),
      limit && t('arcade.atMost', { n: limit }),
    ];
    return said[i] || t('arcade.open');
  }
  /* ---------- the panel ---------- */

  panel(el) {
    const { route } = this.world;
    const setting = (name, label, values) =>
      choice(t(label), values, route[name], value => {
        route[name] = value;
        this.trip = this.told = null;
        this.world.sound.play('tok');
        this.ui.panel();
      });
    this.trace = h('ul', { class: 'trace', role: 'status' });
    this.out = h('div', { class: 'stack' });
    el.append(
      h(
        'div',
        { class: 'grid' },
        setting('redirect', 'arcade.redirect', [
          [null, t('arcade.none')],
          ['permanent', '301'],
          ['found', '302'],
          ['permanent_redirect', '308'],
          ['silent_close', t('arcade.silence')],
        ]),
        setting('auth', 'arcade.password', [
          [null, t('arcade.notAsked')],
          ['known', t('arcade.known')],
          ['unknown', t('arcade.unknown')],
        ]),
        setting('change', 'arcade.change', [
          [null, t('arcade.none')],
          ['header', t('arcade.headerShort')],
          ['path', t('arcade.pathShort')],
          ['both', t('arcade.bothShort')],
        ]),
        setting('limit', 'arcade.limit', [
          [null, t('arcade.none')],
          [2, t('arcade.atMost', { n: 2 })],
          [10, t('arcade.atMost', { n: 10 })],
        ]),
      ),
      h('button', { class: 'go', type: 'button', onclick: () => this.follow() }, t('rules.try')),
      this.trace,
      this.out,
      h('button', { class: 'line', type: 'button', onclick: () => this.#toml() }, t('rules.toml')),
    );
    this.#tell();
  }

  #tell() {
    if (!this.trace) return;
    const { told } = this;
    const result = told?.result;
    const over = told?.upTo === 4;
    const lines = (result?.steps ?? [])
      .filter(step => step.gate <= told.upTo)
      .map(({ says, values }) => t(`arcade.says.${says}`, values));
    if (over && !result.status) lines.push(t('arcade.out'));
    this.trace.hidden = !lines.length;
    this.trace.replaceChildren(...lines.map(line => h('li', {}, ...rich(line))));
    const seen = over && (result.answer ? [h('pre', {}, result.answer)] : result.edits && ready() && this.#sent(result.edits));
    this.out.hidden = !seen;
    this.out.replaceChildren(...(seen || []));
  }

  /** What the backend gets, with what Sōzu wrote in it. */
  #sent(edits) {
    const { route, request } = this.world;
    const { http1 } = readMessage(message(route, request), edits);
    const pieces = http1.map(({ text, added }) => (added && /[^\s:]{2}/.test(text) ? h('mark', {}, text) : text));
    return [h('pre', { class: 'sent' }, pieces)];
  }

  #toml() {
    this.ui.dialog(t('rules.toml'), body => {
      body.append(
        h('p', { class: 'text' }, t('arcade.tomlText')),
        h('pre', {}, toToml(this.world.route, this.world.request, this.world.cluster)),
      );
    });
  }
}
