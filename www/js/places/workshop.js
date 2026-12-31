// The workshop: change the version of a Sōzu that serves, choose what its
// binary holds, and see what is kept of a configuration.
import { C, V, ease, hash, seg, ss } from '../kit.js';
import { check, choice, h, rich, shell, tabs } from '../dom.js';
import { CRYPTO, DEFAULT, PARTS, command } from '../recipe.js';
import { number, t } from '../text.js';
import { Guests } from './guests.js';
import { pavilion } from './land.js';

/* The upgrade: a gate, and a Sōzu on each side of the way behind it. */
const GATE = V(-19.5, 0, -20.6);
const DOOR = GATE.clone().setY(1.1);
const SPRING = V(-19.5, 0.5, -15.6);
const SITES = [-22.1, -16.9].map((x, i) => {
  const out = i ? 1 : -1;
  return {
    main: V(x + 0.3 * out, 0, -27.6),
    workers: [V(x - 0.5 * out, 0, -23.6), V(x + 1.5 * out, 0, -24.4)],
  };
});
/** When each step of an upgrade happens, in seconds. */
const [PROBE, MAIN, GONE, NEXT, PASS, END] = [1.2, 2, 4.4, 5, 6.6, 7.4];

/* The pile: a flat stone for each part of the binary. */
const PILE = V(-27.4, 0, -21.6);
const BASE = 0.86; // how high the first stone goes
const STEP = 0.4;

/* The three shelves of the configuration. */
const SHELVES = ['file', 'live', 'saved'];
const SHELF = SHELVES.map((_, i) => V(-24, 0.34 + 0.62 * i, -34.4 - 2.3 * i));
const BACKENDS = ['garden-1', 'garden-2', 'garden-3', 'garden-4'];
const spot = (shelf, i) => SHELF[shelf].clone().add(V(-2.1 + 1.4 * i, 0.12, 0));

const look = (position, target) => ({ position, direction: target.clone().sub(position).normalize(), fov: 50 });
const VIEWS = {
  swap: [look(V(-13.6, 9, -12.4), V(-20.6, 0.2, -24.2)), look(V(-19.5, 15.4, -9), V(-19.5, 0, -22.2))],
  build: [look(V(-22.6, 4.4, -13.6), V(-28.6, 2.4, -21.6)), look(V(-27, 6.4, -9.4), V(-27, 2, -21.6))],
  config: [look(V(-20.6, 7.4, -26.4), V(-25.6, 0.9, -36)), look(V(-24, 9.6, -24.4), V(-24, 0.6, -36.4))],
};
const over = (from, to, u, rise = 1.2) => {
  const p = from.clone().lerp(to, u);
  p.y += Math.sin(u * Math.PI) * rise;
  return p;
};

export class Workshop {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, time: 0, seen: 0, tab: 'swap', touched: false });
    pavilion(k, -32.8, -35.4, 1.05, 0.45);

    this.gate = k.gate(GATE.x, GATE.z, { rot: Math.PI / 2, w: 2.6, h: 2.4 });
    this.gateLabel = k.label({ at: GATE.clone().add(V(0, 0.1, 1.5)) });
    let id = 0;
    this.sites = SITES.map(({ main, workers }, i) => ({
      i,
      version: i,
      up: i ? 0 : 1, // how much of its main process is there
      at: main,
      main: k.stone(main.x, main.z, 1.3, { seed: 5 }),
      label: k.label({ at: main.clone().setY(2.6) }),
      workers: workers.map((at, j) => ({
        at,
        r: 0.72,
        id: i ? null : id++,
        up: i ? 0 : 1,
        stone: k.stone(at.x, at.z, 0.72, { seed: j + 1 }),
        label: k.label({ at: at.clone().setY(1.5), code: true }),
      })),
    }));
    this.ids = id;
    this.version = 1;
    this.sites[0].version = 1;
    this.main = this.live = 0; // where the main process is, and the workers that serve
    this.guests = new Guests(k, {
      most: 22,
      spring: SPRING,
      every: 0.3,
      stay: 3.4,
      // Through the gate, always.
      way: (from, to, u) => (u < 0.5 ? from.clone().lerp(DOOR, u * 2) : over(DOOR, to, u * 2 - 1, 0.4)),
    });
    this.embers = [k.ember({ r: 0.15 }), k.ember({ r: 0.15 })];
    this.keys = k.drops(2, { color: C.lume, k: 1.5 }); // the listening sockets

    // The pile.
    k.stone(PILE.x, PILE.z, 1.75, { seed: 6, flat: 0.5 });
    this.has = [...DEFAULT];
    this.pile = [...CRYPTO, ...PARTS].map((name, i) => {
      const r = CRYPTO.includes(name) ? 1.36 : 1.2 - 0.045 * (i - CRYPTO.length);
      const [x, z] = [PILE.x + 0.24 * (hash(i, 3) - 0.5), PILE.z + 0.24 * (hash(i, 4) - 0.5)];
      return {
        name,
        r,
        stone: k.stone(x, z, r, { seed: i % 9, flat: 0.3, ring: false }),
        label: k.label({ at: V(PILE.x + 1.7, 0, z), title: name, code: true, side: 'right' }),
        y: 0,
        up: DEFAULT.includes(name) ? 1 : 0,
      };
    });

    // The shelves.
    SHELF.forEach(({ x, y, z }) => k.slab(x, y / 2, z, 6.4, y, 1.9));
    this.lamps = SHELVES.map((_, s) =>
      BACKENDS.map((_, i) => k.lantern(spot(s, i).x, spot(s, i).z, { y: spot(s, i).y, s: 0.62, ring: false })),
    );
    this.shelfLabels = SHELVES.map((_, s) => k.label({ at: SHELF[s].clone().add(V(0, 0.1, 1.15)) }));
    this.config = { file: [1, 1, 0, 0], live: [1, 1, 0, 0], saved: null };
    this.moves = [];
    this.carry = BACKENDS.map(() => k.ember({ r: 0.12, tail: 8 }));
    this.lit = SHELVES.map(() => BACKENDS.map(() => 0));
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

  /* ---------- the upgrade ---------- */

  #swap() {
    if (this.move) return;
    this.touched = true;
    const { sites, main, live } = this;
    // The main process and the workers do not have to change sides together:
    // an upgrade may have stopped halfway.
    this.move = {
      at: this.time,
      step: 'probe',
      old: sites[main],
      fresh: sites[1 - main],
      from: sites[live],
      to: sites[1 - live],
    };
    this.move.fresh.version = this.version + 1;
    this.ended = null;
    this.world.sound.play('order');
    this.ui.panel();
  }
  #step(name, sound = 'tok') {
    this.move.step = name;
    this.world.sound.play(sound);
    this.ui.panel();
  }
  #end(how, sound) {
    Object.assign(this, { ended: how, move: null });
    this.world.sound.play(sound);
    this.ui.panel();
  }

  #upgrade(dt) {
    const { move, sites, time, guests } = this;
    const u = move ? time - move.at : 0;
    let open = this.sites[this.live].workers;
    let [first, second] = [null, null];
    if (move) {
      const { from, to } = move;
      const [old, fresh] = [move.old, move.fresh].map(site => site.at.clone().setY(1.9));
      if (u < PROBE) first = over(old, fresh, ss(u, 0, PROBE), 0.8);
      if (move.step === 'probe' && u > PROBE) {
        if (this.stranger) return this.#end('refused', 'stop');
        this.#step('main', 'rise');
      }
      if (u > MAIN && u < GONE - 0.8) {
        // The state crosses: configuration, clients, orders under way.
        const v = (u - MAIN) % 0.8;
        first = over(old, fresh, v / 0.8, 0.8);
      }
      if (move.step === 'main' && u > GONE) {
        Object.assign(this, { version: move.fresh.version, main: move.fresh.i });
        this.#step('workers', 'chime');
      }
      if (move.step === 'workers' && u > NEXT && to.workers[0].id === null) for (const w of to.workers) w.id = this.ids++;
      if (u > NEXT + 0.3 && u < PASS - 0.4) {
        const v = seg(u, NEXT + 0.3, PASS - 0.4);
        [first, second] = to.workers.map(w => over(fresh, w.at.clone().setY(1.2), v, 0.6));
      }
      if (move.step === 'workers' && u > PASS) {
        if (this.fails) {
          // The old workers listen again, under the new main process.
          for (const w of to.workers) w.id = null;
          return this.#end('back', 'stop');
        }
        this.#step('drain', 'drop');
      }
      if (move.step === 'drain') {
        if (u > END) open = to.workers;
        else open = [];
        for (const w of from.workers)
          if (w.id !== null && u > END && !guests.of(w).length) {
            w.id = null;
            this.world.sound.play('tok');
          }
        if (from.workers.every(w => w.id === null)) {
          this.live = to.i;
          this.#end('done', 'chime');
        }
      }
    }
    this.embers[0].go(first, time);
    this.embers[1].go(second, time);
    // The listening sockets, from the old workers to the new ones.
    for (let i = 0; i < 2; i++) {
      const v = move && this.move ? seg(u, PASS, END) : 0;
      if (!v || v === 1) {
        this.keys.hide(i);
        continue;
      }
      const [a, b] = [move.from, move.to].map(site => site.workers[i].at.clone().setY(1.2));
      const p = v < 0.5 ? over(a, DOOR.clone().setY(2.2), v * 2, 0.4) : over(DOOR.clone().setY(2.2), b, v * 2 - 1, 0.4);
      this.keys.set(i, p.x, p.y, p.z, 0.17);
    }
    // The main process: the one that rises, the one that leaves.
    for (const site of sites) {
      const { from, fresh, step } = this.move ?? {};
      const want = site.i === this.main || (site === fresh && step === 'main') ? 1 : 0;
      site.up = Math.abs(site.up - want) < 0.01 ? want : ease(site.up, want, dt, want ? 0.35 : 0.25);
      site.main.grow(site.up);
      site.main.dim(0.4 + 0.6 * site.up);
      for (const w of site.workers) {
        const on = w.id === null ? 0 : 1;
        w.up = Math.abs(w.up - on) < 0.01 ? on : ease(w.up, on, dt, 0.3);
        w.stone.grow(w.up);
        const leaves = this.move?.step === 'drain' && site === from;
        w.stone.dim(leaves ? 0.5 : 0.4 + 0.6 * w.up);
      }
    }
    guests.update(time, dt, open);
  }

  /* ---------- the binary ---------- */

  #pick(name, on) {
    this.touched = true;
    this.has = [...CRYPTO, ...PARTS].filter(f => (f === name ? on : this.has.includes(f)));
    this.world.sound.play('tok');
    this.ui.panel();
  }
  #cipher(name) {
    this.touched = true;
    this.has = [name, ...this.has.filter(f => !CRYPTO.includes(f))];
    this.world.sound.play('tok');
    this.ui.panel();
  }
  #stack(dt) {
    let y = BASE;
    const shown = this.tab === 'build' ? this.seen : 0;
    for (const part of this.pile) {
      const on = this.has.includes(part.name);
      // A new stone comes from above, one that is left out goes back there.
      part.up = ease(part.up, on ? 1 : 0, dt, 0.16);
      if (Math.abs(part.up - on) < 0.004) part.up = +on;
      part.y = part.up < 0.02 ? y : ease(part.y, y, dt, 0.12);
      if (on) y += STEP;
      part.stone.visible = part.up > 0.01;
      part.stone.position.y = part.y + 2.4 * (1 - part.up) + part.r * 0.08;
      part.stone.dim(part.up);
      part.label.at.y = part.y + 0.1;
      part.label.show(shown * (on ? part.up : 0));
    }
  }

  /* ---------- the configuration ---------- */

  #carry(from, to, which) {
    this.moves = which.map(i => ({ i, from: from === null ? null : spot(from, i), to: spot(to, i), at: this.time }));
  }
  #edit(shelf, i) {
    const row = this.config[shelf];
    if (!row || shelf === 'saved') return;
    this.touched = true;
    row[i] = 1 - row[i];
    const at = `192.0.2.${11 + i}:8080`;
    const id = `--id garden --backend-id ${BACKENDS[i]} --address ${at}`;
    this.said =
      shelf === 'live'
        ? [row[i] ? 'added' : 'removed', `sozu backend ${row[i] ? 'add' : 'remove'} ${id}`]
        : ['edited', 'sozu config check'];
    this.world.sound.play(shelf === 'live' ? 'order' : 'tok');
    this.ui.panel();
  }
  #save() {
    const { config } = this;
    config.saved = [...config.live];
    this.#carry(
      1,
      2,
      BACKENDS.map((_, i) => i).filter(i => config.live[i]),
    );
    this.#say('kept', 'sozu state save --file /var/lib/sozu/state.json', 'chime');
  }
  #reload() {
    const { config } = this;
    config.live = config.live.map((on, i) => (on || config.file[i] ? 1 : 0));
    this.#carry(
      0,
      1,
      BACKENDS.map((_, i) => i).filter(i => config.file[i]),
    );
    const more = config.live.some((on, i) => on && !config.file[i]);
    this.#say(more ? 'reloadedMore' : 'reloaded', 'sozu reload', 'order');
  }
  #restart() {
    const { config } = this;
    config.live = config.file.map((on, i) => (on || config.saved?.[i] ? 1 : 0));
    this.#carry(
      0,
      1,
      BACKENDS.map((_, i) => i).filter(i => config.file[i]),
    );
    this.lit[1].fill(0);
    this.#say(config.saved ? 'restarted' : 'restartedBare', 'sozu start', 'rise');
  }
  #say(key, line, sound) {
    this.touched = true;
    this.said = [key, line];
    this.world.sound.play(sound);
    this.ui.panel();
  }
  #shelves(dt) {
    const { config, time, lit } = this;
    SHELVES.forEach((shelf, s) =>
      BACKENDS.forEach((_, i) => {
        const move = this.moves.find(m => m.i === i && m.to.equals(spot(s, i)));
        const waits = move && time - move.at < 0.7;
        const want = config[shelf]?.[i] && !waits ? 1 : 0;
        lit[s][i] = ease(lit[s][i], want, dt, 0.15);
        this.lamps[s][i].on(lit[s][i]);
      }),
    );
    BACKENDS.forEach((_, i) => {
      const move = this.moves.find(m => m.i === i);
      const v = move ? seg(time, move.at, move.at + 0.8) : 1;
      this.carry[i].go(
        v < 1 ? over(move.from.clone().setY(move.from.y + 0.8), move.to.clone().setY(move.to.y + 0.8), v, 0.8) : null,
        time,
      );
    });
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const { world, tab, move } = this;
    const here = world.place?.id === 'workshop' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    this.#upgrade(dt);
    this.#stack(dt);
    this.#shelves(dt);
    const swap = tab === 'swap' ? this.seen : 0;
    this.gateLabel.say(t('workshop.ports'), t('workshop.open')).show(swap);
    for (const site of this.sites) {
      site.label.say(t('workshop.version', { n: site.version })).show(swap * site.up);
      for (const w of site.workers) {
        const n = this.guests.of(w).length;
        if (w.id !== null) w.label.say(`WRK-${String(w.id).padStart(2, '0')}`, t('stone.guests', { n }));
        w.label.show(swap * (w.id === null ? 0 : w.up));
      }
    }
    if (move?.step === 'drain' && this.rest)
      this.rest.textContent = number(move.from.workers.reduce((n, w) => n + this.guests.of(w).length, 0));
    const config = tab === 'config' ? this.seen : 0;
    this.shelfLabels.forEach((label, s) => label.say(t(`workshop.${SHELVES[s]}`)).show(config));
  }

  touch(eye, ray) {
    if (this.tab !== 'config') return false;
    let best = [0.6, null];
    for (const s of [0, 1])
      BACKENDS.forEach((_, i) => {
        const to = spot(s, i)
          .add(V(0, 0.7, 0))
          .sub(eye);
        const far = to.addScaledVector(ray, -to.dot(ray)).length();
        if (far < best[0]) best = [far, [SHELVES[s], i]];
      });
    if (best[1]) this.#edit(...best[1]);
    return !!best[1];
  }

  /* ---------- the panel ---------- */

  panel(el) {
    this.rest = null;
    const parts = { swap: () => this.#swapPanel(), build: () => this.#buildPanel(), config: () => this.#configPanel() };
    el.append(
      tabs(
        Object.keys(parts).map(tab => [tab, t(`workshop.${tab}`)]),
        this.tab,
        tab => this.#open(tab),
      ),
      ...parts[this.tab]().filter(Boolean),
    );
  }

  #swapPanel() {
    const { move, ended } = this;
    const key = move ? move.step : (ended ?? 'ready');
    const said = h('p', { class: 'say', role: 'status' }, ...rich(t(`workshop.${key}`, { n: this.version })));
    const tick = (name, text) =>
      check(t(text), !!this[name], on => {
        this[name] = on;
        this.world.sound.play('tok');
      });
    if (move?.step === 'drain') this.rest = h('b', {}, '');
    return [
      shell('sozu upgrade'),
      h('button', { type: 'button', class: 'go', disabled: !!move, onclick: () => this.#swap() }, t('workshop.start')),
      said,
      this.rest && h('p', { class: 'text' }, `${t('workshop.rest')} `, this.rest),
      tick('stranger', 'workshop.stranger'),
      tick('fails', 'workshop.fails'),
      h('p', { class: 'text' }, ...rich(t('workshop.swapText'))),
    ];
  }

  #buildPanel() {
    const crypto = CRYPTO.find(name => this.has.includes(name));
    return [
      shell(command(this.has)),
      choice(
        t('workshop.cipher'),
        CRYPTO.map(name => [name, t(`workshop.${name}`)]),
        crypto,
        name => this.#cipher(name),
      ),
      h(
        'div',
        { class: 'parts' },
        PARTS.map(name =>
          h(
            'label',
            { class: 'check part' },
            h('input', { type: 'checkbox', checked: this.has.includes(name), onchange: e => this.#pick(name, e.target.checked) }),
            h('span', {}, h('code', {}, name), h('small', {}, ...rich(t(`workshop.${name}`)))),
          ),
        ),
      ),
      h('p', { class: 'text' }, ...rich(t('workshop.buildText'))),
    ];
  }

  #configPanel() {
    const { config, said } = this;
    const button = (name, press, kind = 'line') =>
      h('button', { type: 'button', class: kind, onclick: press }, t(`workshop.${name}`));
    return [
      h(
        'div',
        { class: 'shelves' },
        SHELVES.flatMap(shelf => [
          h('span', {}, t(`workshop.${shelf}`)),
          ...BACKENDS.map((name, i) =>
            h(
              'button',
              {
                type: 'button',
                class: 'lamp',
                disabled: shelf === 'saved',
                'aria-pressed': String(!!config[shelf]?.[i]),
                'aria-label': `${t(`workshop.${shelf}`)}, ${name}`,
                onclick: () => this.#edit(shelf, i),
              },
              h('i', {}, String(i + 1)),
            ),
          ),
        ]),
      ),
      h(
        'div',
        { class: 'row' },
        button('save', () => this.#save()),
        button('reload', () => this.#reload()),
        button('restart', () => this.#restart()),
      ),
      said && shell(said[1]),
      h('p', { class: 'say', role: 'status' }, ...rich(t(`workshop.${said?.[0] ?? 'configHint'}`))),
      h('p', { class: 'text' }, ...rich(t('workshop.configText'))),
    ];
  }
}
