// The garden of tomorrow: what is not there yet, drawn with dots.
import { C, V, clamp, ease, lerp, seg, ss } from '../kit.js';
import { h, meter, rich, steps, tabs } from '../dom.js';
import { feature } from '../features.js';
import { number, t } from '../text.js';
import { PLACES } from './land.js';

/* One process: the stones of today meet in a single one. */
const ONE = V(-8, 0, -57);
const TODAY = [
  [0, -2.2, 1.35],
  [-3.4, -0.8, 0.8],
  [-1.7, 2.4, 0.8],
  [1.7, 2.4, 0.8],
  [3.4, -0.8, 0.8],
].map(([x, z, r]) => ({ at: V(ONE.x + x, 0, ONE.z + z), r }));
const THREADS = 4;
const AROUND = 5; // connections of each worker, then of each thread
const BELT = [2.9, 2.75, 2.45, 2];

/* The modules, from the network to the application. */
const LAYERS = ['transport', 'cipher', 'http'];
const TOWER = V(11, 3.3, -57);
const SWAP = 1.8; // seconds to change one

/* A lost packet. */
const LANES = 3;
const [FAR, MOUTH] = [-68, -53.4];
const TCP = [-0.9, -0.4, 0.1];
const QUIC = [3, 4.1, 5.2];
const TRIP = 3; // seconds from one end to the other
const PACE = 0.34; // between two packets
const LOST = 0.45; // where a packet is lost, along its way
const RESENT = LOST * TRIP + 0.9; // when it leaves again
const KEPT = 48;

const look = (position, target) => ({ position, direction: target.clone().sub(position).normalize(), fov: 50 });
const VIEWS = {
  h3: [look(V(-3.6, 7.6, -43.6), V(0.4, 0.2, -57)), look(V(2.2, 14.4, -39.4), V(2.2, 0, -56.6))],
  one: [look(V(-13, 8.4, -44.6), V(-10.6, 0.6, -57)), look(V(-8, 14.4, -39.4), V(-8, 0, -56.4))],
  modules: [look(V(5.6, 6.4, -44.4), V(8.6, 3.2, -57)), look(V(11.6, 8.6, -41.6), V(11.6, 2.6, -57))],
  works: [look(V(-7, 9, -36), V(-1.4, 0.8, -57)), look(V(2, 21, -30), V(2, 0, -56))],
};

export class Tomorrow {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, time: 0, seen: 0, tab: 'h3', touched: false });
    k.gate(2, -73, { rot: Math.PI / 2, w: 7, h: 6.6, ghost: true, curtain: 0 });

    // One process.
    this.stones = TODAY.map(({ at, r }, i) => k.stone(at.x, at.z, r, { seed: i + 1 }));
    this.big = k.stone(ONE.x, ONE.z, 2.5, { seed: 5, ghost: true, step: 0.14 });
    this.belts = BELT.map((r, i) =>
      k.stream(
        Array.from({ length: 49 }, (_, j) => {
          const turn = (j / 48) * Math.PI * 2;
          return V(ONE.x + Math.cos(turn) * r, 0.45 + 0.62 * i, ONE.z + Math.sin(turn) * r);
        }),
        { r: 0.025, color: C.lume, flow: 0.2, base: 0.8, ghost: true },
      ),
    );
    this.guests = k.drops(THREADS * AROUND);
    this.oneLabels = TODAY.map(({ at, r }) => k.label({ at: at.clone().setY(r * 1.9) }));
    this.bigLabel = k.label({ at: ONE.clone().setY(3.9) });
    this.merged = 0;
    this.future = false;

    // The modules.
    this.tower = k.crystal(TOWER.x, TOWER.y, TOWER.z, { s: 1.75, floors: LAYERS.length, ghost: true });
    this.tower.open(0.45);
    this.home = this.tower.parts.map(part => part.position.y);
    this.layerLabels = LAYERS.map((_, i) =>
      k.label({ at: V(TOWER.x + 1.7, TOWER.y + 1.75 * (this.home[i] + (i - 1) * 0.98), TOWER.z), side: 'right' }),
    );
    this.versions = LAYERS.map(() => 1);
    this.change = null;

    // Two ways for the same packets.
    k.river(
      [
        [TCP[1], FAR],
        [TCP[1], MOUTH],
      ],
      { w: 1.7, op: 0.8 },
    );
    for (const x of QUIC)
      k.river(
        [
          [x, FAR],
          [x, MOUTH],
        ],
        { w: 0.62, ghost: true },
      );
    this.sides = [
      { lanes: TCP, one: true, label: k.label({ at: V(TCP[1], 0.2, MOUTH + 3) }) },
      { lanes: QUIC, one: false, label: k.label({ at: V(QUIC[1], 0.2, MOUTH + 3) }) },
    ];
    for (const side of this.sides) {
      Object.assign(side, {
        drops: k.drops(KEPT),
        bowls: side.lanes.map((x, i) =>
          k.basin(side.one ? TCP[1] + (i - 1) * 1.15 : x, MOUTH + 1.5, 0.46, { h: 0.4, fill: 0, ghost: !side.one }),
        ),
        full: [0, 0, 0],
        shown: [0, 0, 0],
      });
    }
    Object.assign(this, { packets: [], sent: 0, next: 0, wants: false });
  }

  leave() {}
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
    this.world.sound.play('page');
    this.ui.panel();
  }

  /* ---------- HTTP/3 ---------- */

  #lose() {
    this.touched = true;
    this.wants = true;
    this.world.sound.play('tok');
  }

  #send(dt) {
    const { time } = this;
    this.next -= dt;
    if (this.next <= 0) {
      this.next += PACE;
      const lost = this.wants;
      if (lost) {
        this.wants = false;
        this.lostAt = time + LOST * TRIP;
      }
      const lane = this.sent % LANES;
      const packet = { seq: this.sent++, lane, start: time, lost, there: time + (lost ? RESENT : 0) + TRIP, given: [] };
      // TCP gives its bytes in order, whatever the stream they belong to. QUIC
      // orders each stream on its own.
      this.sides.forEach((side, s) => {
        const before = this.packets.findLast(p => side.one || p.lane === lane);
        packet.given[s] = Math.max(packet.there, before?.given[s] ?? 0);
      });
      this.packets = [...this.packets, packet].slice(-KEPT + 4);
    }
    this.sides.forEach((side, s) => this.#lay(side, s, dt));
    const waits = this.sides.map((_, s) => this.packets.filter(p => p.there <= time && p.given[s] > time).length);
    this.most = [0, 1].map(s => Math.max(waits[s], (this.most?.[s] ?? 0) - dt * 6));
    this.queues?.forEach((queue, s) => queue.set(number(waits[s]), Math.min(1, waits[s] / 8), waits[s] > 0));
    if (this.told) {
      const lost = this.packets.findLast(p => p.lost);
      const u = lost ? time - lost.start : 99;
      const key =
        this.wants || u < LOST * TRIP
          ? 'leaves'
          : u < RESENT
            ? 'gone'
            : time < lost?.there
              ? 'again'
              : u < 12
                ? 'arrived'
                : 'flows';
      if (key !== this.key) {
        this.key = key;
        this.told.replaceChildren(...rich(t(`tomorrow.${key}`)));
      }
    }
  }

  #lay(side, s, dt) {
    const { time } = this;
    const queue = [0, 0, 0];
    let i = 0;
    const put = (x, y, z, a = 1, r = 0.13) => a > 0.01 && i < KEPT && side.drops.set(i++, x, y, z, r, undefined, a);
    for (const p of this.packets) {
      const x = side.lanes[p.lane];
      const u = time - p.start;
      const bowl = side.bowls[p.lane];
      if (p.lost && u < RESENT) {
        // It goes off its way, and never arrives.
        const away = ss(u, LOST * TRIP, LOST * TRIP + 0.7);
        put(
          x - 0.7 * away,
          0.25 + 0.5 * away,
          lerp(FAR, MOUTH, Math.min(u / TRIP, LOST + 0.04)),
          ss(u, 0, 0.3) * (1 - away),
          0.13,
        );
        continue;
      }
      if (time < p.there) {
        const v = clamp(1 - (p.there - time) / TRIP);
        const z = lerp(FAR, MOUTH, v);
        // The ones that wait at the end hold the others back.
        put(x, 0.25, Math.min(z, MOUTH - queue[p.lane] * 0.36), ss(v, 0, 0.1), p.lost ? 0.18 : 0.13);
        continue;
      }
      const v = seg(time, p.given[s], p.given[s] + 0.45);
      if (v === 0) {
        put(x, 0.25, MOUTH - 0.36 * queue[p.lane]++);
        continue;
      }
      if (!p.done?.[s] && v === 1) {
        (p.done ??= [])[s] = true;
        side.full[p.lane] = side.full[p.lane] >= 6 ? 1 : side.full[p.lane] + 1;
      }
      if (v < 1)
        put(lerp(x, bowl.position.x, v), 0.25 + 0.7 * Math.sin(v * Math.PI), lerp(MOUTH, bowl.position.z, v), 1 - ss(v, 0.8, 1));
    }
    while (i < KEPT) side.drops.hide(i++);
    side.bowls.forEach((bowl, lane) => {
      side.shown[lane] = ease(side.shown[lane], side.full[lane] / 6, dt, 0.12);
      bowl.fill(side.shown[lane]);
    });
  }

  /* ---------- one process ---------- */

  #merge(dt) {
    const { time } = this;
    this.merged = ease(this.merged, this.future ? 1 : 0, dt, 0.35);
    const m = this.merged;
    TODAY.forEach(({ at, r }, i) => {
      const u = ss(m, 0, 0.7);
      const stone = this.stones[i];
      stone.position.x = lerp(at.x, ONE.x, u);
      stone.position.z = lerp(at.z, ONE.z, u);
      stone.scale.setScalar(r * (1 - 0.5 * u));
      stone.visible = u < 0.98;
      stone.dim(1 - u);
      Object.assign(stone.R, { x: stone.position.x, z: stone.position.z });
    });
    this.big.grow(ss(m, 0.35, 1));
    this.belts.forEach((belt, i) => belt.op(0.9 * ss(m, 0.6 + 0.06 * i, 0.85 + 0.05 * i)));
    for (let w = 0; w < THREADS; w++) {
      const { at, r } = TODAY[w + 1];
      for (let j = 0; j < AROUND; j++) {
        const turn = (j / AROUND) * 6.28 + time * (0.7 + 0.12 * w);
        const u = ss(m, 0.2, 0.8);
        const [cx, cz] = [lerp(at.x, ONE.x, u), lerp(at.z, ONE.z, u)];
        const R = lerp(r * 1.4, BELT[w], u);
        this.guests.set(w * AROUND + j, cx + Math.cos(turn) * R, lerp(0.6, 0.45 + 0.62 * w, u), cz + Math.sin(turn) * R, 0.1);
      }
    }
  }

  /* ---------- the modules ---------- */

  #replace(i) {
    if (this.change) return;
    this.touched = true;
    this.change = { i, at: this.time };
    this.world.sound.play('rise');
    this.ui.panel();
  }
  #slide() {
    const { change, time, tower } = this;
    if (change) {
      const u = (time - change.at) / SWAP;
      // It leaves on one side, its replacement comes from the other.
      if (u > 0.5 && !change.new) {
        change.new = true;
        this.versions[change.i]++;
      }
      const x = u < 0.5 ? 3.4 * ss(u, 0, 0.5) : -3.4 * (1 - ss(u, 0.5, 1));
      const part = tower.parts[change.i];
      part.position.x = u >= 1 ? 0 : x;
      part.visible = Math.abs(x) < 3.3;
      part.rotation.y = x * 0.4;
      if (u >= 1) {
        this.last = change.i;
        this.change = null;
        part.visible = true;
        this.world.sound.play('chime');
        this.ui.panel();
      }
    }
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const { world, tab } = this;
    const here = world.place?.id === 'tomorrow' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    this.#send(dt);
    this.#merge(dt);
    this.#slide();
    const on = name => (tab === name ? this.seen : 0);
    this.sides.forEach((side, s) =>
      side.label.say(t(s ? 'tomorrow.quic' : 'tomorrow.tcp'), t(s ? 'tomorrow.coming' : 'tomorrow.today')).show(on('h3')),
    );
    const parted = on('one') * (1 - ss(this.merged, 0, 0.3));
    this.oneLabels.forEach((label, i) => label.say(t(i ? 'tomorrow.worker' : 'stone.main')).show(parted));
    this.bigLabel.say(t('tomorrow.single'), t('tomorrow.threads', { n: THREADS })).show(on('one') * ss(this.merged, 0.7, 1));
    this.layerLabels.forEach((label, i) =>
      label
        .say(t(`tomorrow.${LAYERS[i]}`), t('tomorrow.module', { n: this.versions[i] }))
        .show(on('modules') * (this.change?.i === i ? 0.4 : 1)),
    );
  }

  touch(eye, ray) {
    if (this.tab !== 'modules') return false;
    const far = label => {
      const to = label.at.clone().sub(eye);
      return to.addScaledVector(ray, -to.dot(ray)).length();
    };
    const i = this.layerLabels.reduce((best, label, i, all) => (far(label) < far(all[best]) ? i : best), 0);
    if (far(this.layerLabels[i]) > 1.6) return false;
    this.#replace(i);
    return true;
  }

  /* ---------- the panel ---------- */

  panel(el) {
    this.queues = this.told = this.key = null;
    const parts = {
      h3: () => this.#h3Panel(),
      one: () => this.#onePanel(),
      modules: () => this.#modulesPanel(),
      works: () => this.#worksPanel(),
    };
    el.append(
      tabs(
        Object.keys(parts).map(tab => [tab, t(`tomorrow.${tab}`)]),
        this.tab,
        tab => this.#open(tab),
      ),
      ...parts[this.tab]().filter(Boolean),
    );
  }

  #h3Panel() {
    this.told = h('p', { class: 'say', role: 'status' });
    this.queues = [meter(t('tomorrow.waitTcp')), meter(t('tomorrow.waitQuic'))];
    return [
      h('button', { type: 'button', class: 'go', onclick: () => this.#lose() }, t('tomorrow.lose')),
      this.told,
      ...this.queues,
      h('p', { class: 'text' }, ...rich(t('tomorrow.h3Text'))),
      this.#link('HTTP/3'),
    ];
  }
  /** The issue where this work is followed. */
  #link(name) {
    const line = this.world.features('tomorrow').find(f => f.u && f.en.n.includes(name));
    return line && h('p', { class: 'text' }, h('a', { href: line.u, target: '_blank', rel: 'noopener' }, t('feature.issue')));
  }

  #onePanel() {
    return [
      steps(
        t('tomorrow.when'),
        [
          ['now', t('tomorrow.now')],
          ['then', '2027'],
        ],
        this.future ? 'then' : 'now',
        when => {
          this.touched = true;
          this.future = when === 'then';
          this.world.sound.play(this.future ? 'rise' : 'tok');
          this.ui.panel();
        },
      ),
      h('p', { class: 'say', role: 'status' }, ...rich(t(this.future ? 'tomorrow.oneThen' : 'tomorrow.oneNow'))),
      h('p', { class: 'text' }, ...rich(t('tomorrow.oneText'))),
    ];
  }

  #modulesPanel() {
    const { change, last } = this;
    const said = change
      ? t('tomorrow.changes', { name: t(`tomorrow.${LAYERS[change.i]}`) })
      : last === undefined
        ? t('tomorrow.modulesHint')
        : t('tomorrow.changed', { name: t(`tomorrow.${LAYERS[last]}`) });
    return [
      h(
        'div',
        { class: 'row' },
        LAYERS.map((layer, i) =>
          h(
            'button',
            { type: 'button', class: 'line', disabled: !!change, onclick: () => this.#replace(i) },
            t(`tomorrow.${layer}`),
          ),
        ).reverse(),
      ),
      h('p', { class: 'say', role: 'status' }, ...rich(said)),
      h('p', { class: 'text' }, ...rich(t('tomorrow.modulesText'))),
    ];
  }

  #worksPanel() {
    const { world } = this;
    const coming = PLACES.map(place => [place, world.features(place.id).filter(f => f.st === 'coming')]).filter(
      ([place, list]) => place.id !== 'hill' && list.length,
    );
    const all = coming.reduce((n, [, list]) => n + list.length, 0);
    const moon = PLACES.find(place => place.id === 'moon');
    return [
      h('p', { class: 'say' }, ...rich(t('tomorrow.worksText', { n: all }))),
      h('button', { type: 'button', class: 'line', onclick: () => world.visit(moon) }, t('tomorrow.moon')),
      // Those of this place first.
      ...coming
        .sort(([a], [b]) => (b.id === 'tomorrow') - (a.id === 'tomorrow'))
        .map(([place, list]) =>
          h('section', {}, h('h3', { class: 'where' }, t(`${place.id}.name`)), h('ul', { class: 'features' }, list.map(feature))),
        ),
    ];
  }
}
