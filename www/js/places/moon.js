// The moon basin: a small garden on the water, and a storm that a seed draws.
// The same seed gives the same storm, to the last drop. `www/wasm/src/storm.rs`
// runs it, and this file plays what it answers.
import { C, THREE, V, clamp, ease, hash, lerp, ss } from '../kit.js';
import { h, rich, steps } from '../dom.js';
import { firstWrong, ready, storm } from '../sozu.js';
import { number, t } from '../text.js';

const O = V(-25, 0, -52);
const WATER = 0.44;
const on = (x, z, y = WATER) => O.clone().add(V(x, y, z));
const LANTERNS = [
  [-3, -0.7],
  [-1.15, -2.7],
  [1.15, -2.7],
  [3, -0.7],
].map(([x, z]) => on(x, z));
const STONE = on(0, 0.35);
const SOURCE = on(0, 3.3);
const REQUESTS = 4;
const SEARCH = 2_000; // storms
const RAIN = 110;

const look = (position, target) => ({ position, direction: target.clone().sub(position).normalize(), fov: 50 });
const WIDE = look(on(0.7, 9.6, 6.6), on(0, -0.5, 0.7));
const TALL = look(on(0.4, 11.4, 9.6), on(0, -0.5, 0.4));

/** How long each event is shown, in seconds. */
const LASTS = {
  arrived: 0.13,
  read: 0.3,
  chosen: 0.35,
  nobody: 0.3,
  sent: 0.16,
  out: 0.4,
  lit: 0.3,
  lost: 0.7,
  answered: 0.8,
  wrong: 1.4,
};

/** A number that says whether two storms are the same: FNV-1a. */
export function print(events) {
  let n = 0x811c9dc5;
  for (const c of JSON.stringify(events)) n = Math.imul(n ^ c.charCodeAt(0), 0x01000193);
  return (n >>> 0).toString(16).padStart(8, '0');
}

const octets = n => t(n === 1 ? 'river.octet' : 'river.octets', { n: number(n) });

/** What the water shows of the sky. */
function drawNight(g, W) {
  const middle = [W / 2, W / 2];
  const wash = (radius, ...stops) => {
    const shade = g.createRadialGradient(...middle, 0, ...middle, radius);
    stops.forEach(([at, color]) => shade.addColorStop(at, color));
    g.fillStyle = shade;
    g.fillRect(0, 0, W, W);
  };
  wash(W / 2, [0, 'rgba(4,24,32,.9)'], [0.82, 'rgba(4,24,32,.84)'], [1, 'rgba(4,24,32,0)']);
  for (let i = 0; i < 46; i++) {
    const [far, turn] = [W * 0.44 * Math.sqrt(hash(i, 5)), hash(i, 6) * Math.PI * 2];
    g.fillStyle = `rgba(207,238,221,${0.2 + 0.5 * hash(i, 7)})`;
    g.beginPath();
    g.arc(middle[0] + far * Math.cos(turn), middle[1] + far * Math.sin(turn), 0.8 + 1.5 * hash(i, 8) ** 2, 0, 7);
    g.fill();
  }
  g.translate(0, W * 0.04);
  wash(W * 0.26, [0, 'rgba(160,214,204,.5)'], [0.62, 'rgba(110,180,176,.2)'], [1, 'rgba(110,180,176,0)']);
  g.fillStyle = '#bcd8cd';
  g.beginPath();
  g.arc(...middle, W * 0.14, 0, 7);
  g.fill();
  // Its seas, raked as the sand is.
  g.strokeStyle = 'rgba(70,120,118,.35)';
  g.lineWidth = 2;
  for (let i = 1; i < 6; i++) {
    g.beginPath();
    g.arc(...middle, W * 0.024 * i, 0, 7);
    g.stroke();
  }
}

export class Moon {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, time: 0, seen: 0, seed: 27, broken: false, played: 0, wind: 0 });
    this.basin = k.basin(O.x, O.z, 5, { h: 0.5, fill: 0.9 });
    // The night lies on the water: the moon, and a few stars.
    const night = k.board({
      at: on(0, 0, WATER + 0.02).toArray(),
      w: 9,
      h: 9,
      px: 720,
      rot: [-Math.PI / 2, 0, 0],
      background: null,
      draw: drawNight,
    });
    night.show(1).renderOrder = 0;
    k.stone(STONE.x, STONE.z, 0.52, { seed: 2, ring: false, y: WATER - 0.06, step: 0.05 });
    this.lanterns = LANTERNS.map((at, i) => {
      const high = at.clone().setY(8);
      const zigzag = [high];
      for (let j = 1; j < 6; j++)
        zigzag.push(at.clone().add(V((hash(i, j) - 0.5) * 0.9, 7.5 - j * 1.02 - WATER, (hash(j, i) - 0.5) * 0.6)));
      zigzag.push(at.clone().setY(2.1));
      return {
        at,
        lamp: k.lantern(at.x, at.z, { s: 0.84, y: WATER - 0.04, on: 1, ring: false }),
        label: k.label({ at: at.clone().setY(3.05), code: true }),
        bolt: k.line(zigzag, { r: 0.022, color: C.pale, base: 1.5 }).op(0),
        glow: 1,
        struck: -9,
      };
    });
    this.source = k.label({ at: SOURCE.clone().setY(0.3), side: 'mid' });
    this.drops = k.drops(24);
    this.bytes = []; // the bytes on their way: `{from, to, start, size}`
    this.drop = SOURCE.clone().setY(1.1);
    this.rain = new THREE.InstancedMesh(
      new THREE.BoxGeometry(0.014, 0.4, 0.014),
      new THREE.MeshBasicMaterial({ color: C.aqua, transparent: true, opacity: 0, depthWrite: false }),
      RAIN,
    );
    this.rain.frustumCulled = false;
    k.add(this.rain);
    this.#reset();
  }

  play() {
    this.#storm();
  }
  leave() {
    this.now = null;
    this.#reset();
  }
  get intro() {
    return !this.played;
  }
  pose() {
    return this.world.tall > 0.5 ? TALL : WIDE;
  }

  /* ---------- a storm ---------- */

  #reset() {
    Object.assign(this, { lit: LANTERNS.map(() => true), lantern: null, sent: 0, arrived: 0, current: 0, answered: null });
    this.story = [];
    this.bytes = [];
  }

  #storm() {
    if (!ready()) return;
    const { seed, broken, now: last } = this;
    const { right, events } = storm(seed, broken);
    let at = 0.6;
    const times = events.map(([what]) => (at += LASTS[what]) - LASTS[what]);
    this.#reset();
    this.now = {
      seed,
      broken,
      right,
      events,
      times,
      i: 0,
      start: this.time,
      print: print(events),
      last: last?.seed === seed && last,
    };
    this.found = null;
    this.played++;
    this.world.sound.play('rise');
    if (this.world.still) while (this.now.i < events.length) this.#event(events[this.now.i++]);
    if (this.now.i === events.length) this.now.end = this.time;
    this.ui.panel();
  }

  #event([what, lantern, bytes]) {
    const { world, time } = this;
    const lamp = this.lanterns[lantern];
    if (what === 'arrived') {
      if (!this.arrived) this.answered = null;
      this.arrived += bytes;
      this.bytes.push({ from: SOURCE, to: STONE, start: time, size: bytes });
    }
    if (what === 'chosen') Object.assign(this, { lantern, sent: 0 });
    if (what === 'sent') {
      this.sent += bytes;
      this.bytes.push({ from: STONE, to: lamp.at, start: time, size: bytes });
    }
    if (what === 'out' || what === 'lit') this.lit[lantern] = what === 'lit';
    if (what === 'out') {
      lamp.struck = time;
      if (!world.still) world.sound.play('tok');
    }
    if (what === 'lost') this.lantern = null;
    if (what === 'answered') {
      Object.assign(this, { lantern: null, sent: 0, arrived: 0, current: this.current + 1, answered: lantern });
      if (!world.still) world.sound.play('chime');
    }
    if (what === 'wrong') {
      this.now.wrong = { lantern, request: this.current + 1 };
      if (!world.still) world.sound.play('stop');
    }
    const line = t(`moon.${what}`, { l: lantern + 1, n: octets(bytes), r: this.current + (what === 'answered' ? 0 : 1) });
    this.story = [...this.story, line].slice(-4);
  }

  #search() {
    // From the seed after the last one found, to find another.
    const from = this.found?.seed ? this.found.seed + 1 : 1;
    const seed = firstWrong(from, SEARCH, this.broken);
    this.leave();
    if (seed !== null) {
      this.seed = seed;
      this.#storm();
    } else this.world.sound.play('chime');
    this.found = { seed, n: seed === null ? SEARCH : seed - from + 1 };
    this.ui.panel();
  }

  /* ---------- the drop ---------- */

  lead() {
    return this.world.moving ? null : this.drop.clone();
  }
  /** The request that went wrong pales. */
  get life() {
    const { now } = this;
    return now?.end !== undefined && !now.right ? 1 - 0.85 * ss(this.time, now.end, now.end + 1.4) : 1;
  }
  #goal() {
    const { lantern, answered, arrived, sent } = this;
    const front = i => this.lanterns[i].at.clone().lerp(STONE, 0.3).setY(1.35);
    if (answered !== null) return front(answered);
    if (lantern !== null)
      return STONE.clone()
        .setY(1.3)
        .lerp(front(lantern), 0.25 + 0.75 * clamp(sent / 78));
    return arrived ? STONE.clone().setY(1.3) : SOURCE.clone().setY(1.05 + 0.06 * Math.sin(this.time * 1.7));
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const { world, now } = this;
    const here = world.place?.id === 'moon' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    if (now && now.end === undefined) {
      const before = now.i;
      while (now.i < now.events.length && time - now.start > now.times[now.i]) this.#event(now.events[now.i++]);
      if (now.i === now.events.length) {
        now.end = time;
        this.ui.panel();
      } else if (now.i !== before) this.#tell();
    }
    const blows = now && now.end === undefined && !world.still;
    this.wind = ease(this.wind, blows ? 1 : 0, dt, blows ? 0.4 : 1.1);
    this.drop.lerp(this.#goal(), 1 - Math.exp(-dt / 0.13));
    this.#weather(time);

    this.lanterns.forEach((l, i) => {
      l.glow = ease(l.glow, this.lit[i] ? 1 : 0, dt, 0.12);
      const flash = world.still ? 0 : 1 - ss(time - l.struck, 0.04, 0.3);
      l.bolt.op(flash * 0.9);
      l.lamp.on(l.glow * (this.lantern === i ? 1.25 : 0.85));
      const wrong = now?.wrong?.lantern === i;
      const text = wrong ? t('moon.missing') : !this.lit[i] ? t('lanterns.out') : this.lantern === i ? octets(this.sent) : '';
      l.label.say(String(i + 1), text);
      l.label.show(this.seen);
    });
    this.source.say(t('moon.request', { n: Math.min(this.current + 1, REQUESTS), of: REQUESTS }));
    this.source.show(now ? this.seen : 0);

    this.bytes = this.bytes.filter(b => time - b.start < 0.5);
    for (let i = 0; i < 24; i++) {
      const b = this.bytes[i];
      if (!b) {
        this.drops.hide(i);
        continue;
      }
      const u = ss(time - b.start, 0, 0.5);
      const p = b.from.clone().lerp(b.to, u);
      this.drops.set(i, p.x, 0.95 + 0.5 * Math.sin(u * Math.PI), p.z, 0.05 + 0.012 * Math.sqrt(b.size));
    }
  }

  #weather(time) {
    const { rain, wind, basin } = this;
    basin.hit(1.6 * Math.sin(time * 0.7), 1.4 * Math.cos(time * 0.9), 0.15 + 0.85 * wind);
    rain.visible = wind > 0.01;
    if (!rain.visible) return;
    rain.material.opacity = 0.5 * wind;
    const m = new THREE.Matrix4();
    for (let i = 0; i < RAIN; i++) {
      const far = 5.6 * Math.sqrt(hash(i, 1));
      const turn = hash(i, 2) * Math.PI * 2;
      const fall = (time * (1.1 + 0.4 * hash(i, 3)) + hash(i, 4)) % 1;
      rain.setMatrixAt(i, m.makeTranslation(O.x + far * Math.cos(turn), lerp(7.5, 0.4, fall), O.z + far * Math.sin(turn)));
    }
    rain.instanceMatrix.needsUpdate = true;
  }

  /* ---------- the panel ---------- */

  panel(el) {
    if (!ready()) return void el.append(h('p', { class: 'say' }, t('noSozu')));
    const { now, broken } = this;
    const typed = h('input', {
      class: 'code',
      type: 'number',
      inputMode: 'numeric',
      min: 0,
      max: 999_999,
      'aria-label': t('moon.seed'),
      value: this.seed,
      oninput: () => (go.textContent = t('moon.start')),
    });
    const submit = e => {
      e.preventDefault();
      this.seed = clamp(Math.floor(+typed.value) || 0, 0, 999_999);
      typed.blur();
      this.#storm();
    };
    const go = h(
      'button',
      { class: 'go', type: 'submit' },
      t(now?.seed === this.seed && now.broken === broken ? 'moon.again' : 'moon.start'),
    );
    this.told = h('ul', { class: 'trace' });
    this.#tell();
    el.append(
      ...(now?.end !== undefined || this.found ? [this.#result()] : []),
      this.told,
      h('form', { class: 'row', onsubmit: submit }, h('label', { class: 'field' }, h('span', {}, t('moon.seed')), typed), go),
      steps(
        t('moon.version'),
        [
          [false, t('moon.right')],
          [true, t('moon.broken')],
        ],
        broken,
        value => {
          this.broken = value;
          this.found = null;
          this.world.sound.play('tok');
          this.ui.panel();
        },
      ),
      h('p', { class: 'text' }, t(broken ? 'moon.brokenText' : 'moon.rightText')),
      h('button', { class: 'line', type: 'button', onclick: () => this.#search() }, t('moon.search', { n: number(SEARCH) })),
      h('p', { class: 'text' }, t('moon.model')),
      h('p', { class: 'text' }, t('moon.sozu')),
    );
  }

  #tell() {
    if (!this.told) return;
    const over = this.now?.end !== undefined;
    this.told.hidden = !this.story.length || over;
    this.told.replaceChildren(...this.story.map(line => h('li', {}, line)));
  }

  #result() {
    const { now, found } = this;
    const say = (key, values, bad) => h('p', { class: `say${bad ? ' bad' : ''}`, role: 'status' }, ...rich(t(key, values)));
    if (found && now?.end === undefined)
      return found.seed === null
        ? say('moon.none', { n: number(found.n) })
        : say('moon.found', { n: number(found.n), seed: found.seed });
    const { seed, print: same, events, wrong, last, right } = now;
    if (!right) return say('moon.fault', { seed, l: wrong.lantern + 1, r: wrong.request, print: same }, true);
    if (last && !last.right) return say('moon.fixed', { seed });
    if (last && last.print === same) return say('moon.same', { seed, print: same });
    return say('moon.whole', { seed, n: number(events.length), print: same });
  }
}
