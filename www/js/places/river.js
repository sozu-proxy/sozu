// The kawa river: a message is cut where it lies, a slow client holds the water
// back, and three responses share one connection.
import { C, V, clamp, ease, lerp, seg, ss } from '../kit.js';
import { check, choice, h, meter, rich, steps, tabs } from '../dom.js';
import { provenance } from '../request.js';
import { ready, readMessage, weave } from '../sozu.js';
import { number, t } from '../text.js';
import { grid, rowsOf } from '../type.js';

const BASIN = V(-13.4, 0, 10.2);
const TURN = 0.35; // how far the text on the water turns towards the path
const RIGHT = V(Math.cos(TURN), 0, -Math.sin(TURN));
const UP = V(-Math.sin(TURN), 0, -Math.cos(TURN));
/** A point of the water: metres to the right of the middle, and up the page. */
const onWater = (right, up, y = 0.75) => BASIN.clone().addScaledVector(RIGHT, right).addScaledVector(UP, up).setY(y);

const look = (position, target, fov = 50) => ({ position, direction: target.clone().sub(position).normalize(), fov });
const VIEWS = {
  message: look(onWater(0.1, -5.5, 7.2), onWater(0, 0.62, 0.5)),
  patience: look(onWater(6.4, -8.4, 5.6), onWater(1.3, 0.9, 1)),
  weave: look(V(-12.3, 7, 11), V(-13.6, 0.2, 1.4)),
};

/* ---------- a message on the water ---------- */

const PAGE = { w: 4.7, h: 4.7, px: 1024, low: 0.3 };
/** How the text is set: `[columns, rows]`, the largest letters first. */
const SETTINGS = [
  [26, 11],
  [31, 13],
  [37, 15],
];
/** What each kind of piece looks like: its ink, and the wash behind it. */
const INKS = {
  raw: ['#eef3ec'],
  mute: ['#a9c6bb'],
  line: ['#eef3ec', 'rgba(238,243,236,.2)'],
  name: ['#a7dcc6', 'rgba(143,201,177,.2)'],
  value: ['#eef3ec', 'rgba(116,223,230,.2)'],
  cookie: ['#eef3ec', 'rgba(207,238,221,.26)'],
  size: ['#74dfe6', 'rgba(116,223,230,.12)'],
  body: ['#eef3ec', 'rgba(116,223,230,.34)'],
  kept: ['#b9d6cc'],
  joint: ['#cfeedd'],
  added: ['#0a2a31', 'rgba(207,238,221,.92)'],
};

/** The rows of a text, in the largest letters that fit: `{rows, columns, most}`. */
function pageOf(pieces) {
  for (const [columns, most] of SETTINGS) {
    const rows = rowsOf(pieces, columns);
    if (rows.length <= most) return { rows, columns, most };
  }
  const [columns, most] = SETTINGS.at(-1);
  const rows = rowsOf(pieces, columns);
  const more = [['mute', t('river.more', { n: rows.length - most + 1 }), 0]];
  return { rows: [...rows.slice(0, most - 1), more], columns, most };
}

/** What kawa made of each byte: `[kind, text]`, in the order of the buffer. */
function cut({ bytes, blocks }) {
  const kinds = new Array(bytes.length).fill('mute');
  const paint = (kind, start, end) => kinds.fill(kind, start, end);
  // A block holds pairs of places, one for a name and one for its value.
  for (const [kind, ...places] of blocks)
    for (let i = 0; i < places.length; i += 2) {
      const name = kind === 'header' && i === 0;
      paint({ header: name ? 'name' : 'value', cookies: 'cookie' }[kind] ?? kind, places[i], places[i + 1]);
    }
  const text = new TextDecoder('latin1').decode(bytes);
  // `Host` goes with the request line: its block says nothing of its place.
  const host = /^(host):[ \t]*([^\r\n]*)/im.exec(text);
  if (host && blocks.some(([kind]) => kind === 'host')) {
    paint('name', host.index, host.index + 4);
    paint('value', host.index + host[0].length - host[2].length, host.index + host[0].length);
  }
  const pieces = [];
  for (let start = 0, i = 1; i <= bytes.length; i++)
    if (kinds[i] !== kinds[start]) {
      pieces.push([kinds[start], new TextDecoder().decode(bytes.subarray(start, i))]);
      start = i;
    }
  return pieces;
}

const FRAMES = { 0: 'DATA', 1: 'HEADERS', 9: 'CONTINUATION' };

function drawPage(g, W, H, { rows, columns, most, shown, read }) {
  // A shadow under the text: the water moves too much to read on it.
  g.save();
  g.translate(W / 2, H / 2);
  g.scale(1, H / W);
  const shade = g.createRadialGradient(0, 0, W * 0.25, 0, 0, W * 0.5);
  shade.addColorStop(0, 'rgba(4,26,33,.86)');
  shade.addColorStop(0.75, 'rgba(4,26,33,.74)');
  shade.addColorStop(1, 'rgba(4,26,33,0)');
  g.fillStyle = shade;
  g.fillRect(-W / 2, -W / 2, W, W);
  g.restore();
  const line = H / most;
  const top = Math.max(0, (most - rows.length) / 2.6) * line;
  const page = grid(g, { left: W * 0.03, top, wide: (W * 0.94) / columns, line });
  rows.slice(0, shown).forEach((row, i) => {
    for (const [kind, text, column] of row) page.put(text, column, i, ...INKS[i < read ? kind : 'raw']);
  });
}

/** The examples: what stands behind the request line and `Host`. */
const EXAMPLES = {
  mine: null,
  send: { method: 'POST', head: 'Content-Type: application/json\nContent-Length: {n}\n', body: '{"tea":"sencha","cups":2}' },
  pieces: { method: 'POST', head: 'Transfer-Encoding: chunked\n', body: '7\nlantern\n5\nwater\n0\n\n' },
  cookies: { method: 'GET', head: 'Cookie: theme=night; lang=fr; cart=42\nAccept: text/html\n', body: '' },
  bad: { method: 'GET', head: 'Host: other.example.com\nAccept: */*\n', body: '' },
};
function write(example, { method, hostname, path }) {
  const body = method === 'POST' || method === 'PUT' ? 'hello' : '';
  const own = { method, head: `User-Agent: Garden/1.0\n${body && 'Content-Length: {n}\n'}`, body };
  const { method: verb, head, body: water } = EXAMPLES[example] ?? own;
  return `${verb} ${path} HTTP/1.1\nHost: ${hostname}\n${head.replace('{n}', water.length)}\n${water}`;
}

/* ---------- a slow client ---------- */

const BUFFER = 16_393; // `buffer_size`, by default
const RESPONSE = 160_000;
const BACKEND = 26_000; // bytes in a second of the garden, when Sōzu reads
const CLIENT = { fast: 21_000, slow: 3_600, stopped: 0 };

/* ---------- three responses on one connection ---------- */

const STREAMS = [
  { name: 'style.css', urgency: 1, incremental: false, frames: 3 },
  { name: 'plan.jpg', urgency: 4, incremental: true, frames: 7 },
  { name: 'photo.jpg', urgency: 4, incremental: true, frames: 7 },
];
const TINTS = [C.aqua, C.line, C.pale].map((c, i) => c.clone().multiplyScalar([1.05, 0.8, 1][i]));
const SOURCES = [V(-16.2, 0, -1.6), V(-13.9, 0, -2.4), V(-11.6, 0, -1.6)];
const MEET = V(-13.8, 0.3, 1.7);
const CONNECTION = [MEET, V(-13.7, 0.3, 3.6), V(-12.6, 0.3, 5.3), V(-10.4, 0.3, 6), V(-8, 0.3, 6.2)];
const BEAT = 0.34; // between two frames

export class River {
  constructor(k, world, ui) {
    Object.assign(this, { k, world, ui, tab: 'message', time: 0, seen: 0 });
    this.basin = k.basin(BASIN.x, BASIN.z, 3.3, { h: 0.5, fill: 0.2 });
    const mouth = onWater(-1.3, 2.15);
    this.bamboo = k.bamboo(mouth.x, mouth.z, { rot: 2.36 - 0.35, landY: 0.5 });
    this.mouth = mouth.clone().setY(2.3);
    this.outlet = k.river(
      [onWater(3.05, -0.4), onWater(4.1, -0.55), onWater(5.2, -0.9), onWater(6.8, -1.9)].map(p => [p.x, p.z]),
      { w: 0.8, op: 0.8 },
    );
    this.page = k.board({
      at: onWater(0, -PAGE.low, 0.62).toArray(),
      ...PAGE,
      rot: [-Math.PI / 2, 0, TURN],
      draw: drawPage,
      background: null,
    });
    this.page.op(0);
    this.fill = 0.2;

    // Message.
    this.text = null; // what the visitor wrote, or null: their request
    this.step = null; // 'arrived', 'read', 'sent' or 'http2'
    this.start = null; // when the pouring began, while it goes by itself

    // Patience.
    this.client = 'fast';
    this.held = 0; // bytes in the buffer
    this.left = RESPONSE; // bytes that the backend still has
    this.reading = true;
    this.labels = {
      backend: k.label({ at: onWater(-1.6, 3.4, 3.4) }),
      buffer: k.label({ at: onWater(0, 0, 1.15), code: true }),
      client: k.label({ at: onWater(4.4, -0.6, 0.8) }),
    };

    // Weave.
    this.streams = STREAMS.map(s => ({ ...s }));
    this.sources = SOURCES.map((p, i) => ({
      at: p,
      basin: k.basin(p.x, p.z, 0.75, { fill: 0.9 }),
      label: k.label({ at: p.clone().setY(1.25), code: true }),
      way: k.stream([p.clone().setY(0.3), p.clone().lerp(MEET, 0.55).setY(0.28), MEET], { r: 0.05, color: TINTS[i], op: 0.5 }),
    }));
    this.connection = k.stream(CONNECTION, { r: 0.09, color: C.line, op: 0.45, base: 0.35 });
    this.drops = k.drops(18);
    this.order = [];
    this.round = 0; // when the first frame of this round left
    this.say();
  }

  say() {
    const { labels } = this;
    labels.backend.say(t('river.backend'));
    labels.client.say(t('river.client'));
    if (this.step) this.#lay();
    this.#label();
  }

  enter() {
    this.round = this.time;
  }
  leave() {
    if (this.tab !== 'message') this.#open('message');
  }
  /** On a guided visit, the request of the visitor falls in the basin. */
  play() {
    this.tab = 'message';
    this.text = null;
    this.#pour();
  }

  get intro() {
    return this.tab === 'message' && !this.step;
  }
  pose() {
    return VIEWS[this.tab];
  }

  /** The drop falls from the bamboo, reads, then goes down to the river. */
  lead() {
    if (this.tab !== 'message' || !this.step) return null;
    const u = this.start === null ? Infinity : this.time - this.start;
    const { arrived, read, sent } = this.times;
    const bob = 0.06 * Math.sin(this.time * 2);
    const { rows, most } = this.laid;
    const line = i =>
      onWater(2.12, PAGE.h * (0.5 - (Math.max(0, (most - rows.length) / 2.6) + i + 0.5) / most) - PAGE.low, 0.85 + bob);
    if (this.step === 'arrived')
      return this.mouth
        .clone()
        .lerp(line(0), ss(u, 0, 0.9))
        .setY(lerp(2.3, 0.85, seg(u, 0, 0.9) ** 2));
    if (this.step === 'read') return line(Math.min(rows.length - 1, seg(u, arrived, read) * rows.length));
    const from = line(rows.length - 1);
    if (this.message.error || u === Infinity) return onWater(1.3, -2.75, 0.85 + bob);
    const away = ss(u, sent, sent + 2.2);
    return away <= 0 ? from : from.lerp(this.outlet.curve.getPointAt(away * 0.95), ss(away, 0, 0.3)).setY(lerp(0.85, 0.35, away));
  }
  /** A message that kawa refuses pales with its drop. */
  get life() {
    if (!this.message?.error || this.step === 'arrived') return 1;
    return this.start === null
      ? 0.15
      : 1 - 0.85 * ss(this.time, this.start + this.times.read, this.start + this.times.read + 1.4);
  }

  /* ---------- the panel ---------- */

  panel(el) {
    const names = ['message', 'patience', 'weave'].map(tab => [tab, t(`river.${tab}`)]);
    el.replaceChildren(
      tabs(names, this.tab, tab => this.#open(tab)),
      ...this[`${this.tab}Panel`](),
    );
    this.shown = null;
  }

  #open(tab) {
    if (tab === this.tab) return;
    this.tab = tab;
    this.round = this.time;
    if (tab === 'patience') Object.assign(this, { held: 0, left: RESPONSE, reading: true });
    this.world.sound.play('page');
    if (this.world.place?.id === 'river') this.ui.panel();
  }

  messagePanel() {
    if (!ready()) return [h('p', { class: 'say' }, t('noSozu'))];
    const typed = h('textarea', {
      class: 'code',
      rows: 6,
      spellcheck: false,
      autocapitalize: 'off',
      autocomplete: 'off',
      'aria-label': t('river.text'),
      value: this.text ?? write('mine', this.world.request),
      oninput: () => (this.text = typed.value),
    });
    const example = name =>
      h(
        'button',
        {
          class: 'line',
          type: 'button',
          onclick: () => {
            this.text = name === 'mine' ? null : write(name, this.world.request);
            this.#pour();
          },
        },
        t(`river.${name}`),
      );
    this.told = h('p', { class: 'say', role: 'status' });
    const names = ['arrived', 'read', 'sent', 'http2'].map(step => [step, t(`river.${step}`)]);
    return [
      this.step && !this.message.error && steps(t('river.steps'), names, this.step, step => this.#show(step)),
      this.step && this.told,
      h('div', { class: 'chips', role: 'group', 'aria-label': t('rules.examples') }, Object.keys(EXAMPLES).map(example)),
      typed,
      h('button', { class: this.step ? 'line' : 'go', type: 'button', onclick: () => this.#pour() }, t('river.pour')),
    ].filter(Boolean);
  }

  patiencePanel() {
    this.meters = { held: meter(t('river.held')), left: meter(t('river.left')) };
    this.told = h('p', { class: 'say', role: 'status' });
    const names = Object.keys(CLIENT).map(name => [name, t(`river.${name}`)]);
    return [
      h('p', { class: 'text' }, t('river.patienceText')),
      steps(t('river.clientReads'), names, this.client, name => {
        this.client = name;
        this.world.sound.play('tok');
        this.ui.panel();
      }),
      this.told,
      this.meters.held,
      this.meters.left,
    ];
  }

  weavePanel() {
    if (!ready()) return [h('p', { class: 'say' }, t('noSozu'))];
    const urgencies = Array.from({ length: 8 }, (_, i) => [i, `u=${i}`]);
    const change = (stream, name, value) => {
      stream[name] = value;
      this.world.sound.play('tok');
      this.#weave();
      this.ui.panel();
    };
    if (!this.order.length) this.#weave();
    const last = this.streams.map((_, i) => number(this.order.lastIndexOf(i) + 1));
    return [
      h('p', { class: 'text' }, t('river.weaveText')),
      ...this.streams.map((s, i) =>
        h(
          'div',
          { class: `stream s${i}` },
          h('span', { class: 'code' }, s.name),
          h(
            'select',
            {
              class: 'code',
              'aria-label': t('river.urgency', { name: s.name }),
              onchange: e => change(s, 'urgency', e.target.selectedIndex),
            },
            urgencies.map(([value, text]) => h('option', { selected: value === s.urgency }, text)),
          ),
          check(t('river.incremental'), s.incremental, on => change(s, 'incremental', on)),
        ),
      ),
      h(
        'ol',
        { class: 'frames', 'aria-label': t('river.order') },
        this.order.map(i => h('li', { class: `s${i}`, title: this.streams[i].name })),
      ),
      h('p', { class: 'say', role: 'status' }, ...rich(t('river.woven', { a: last[0], b: last[1], c: last[2] }))),
    ];
  }

  /* ---------- the message ---------- */

  #pour() {
    const { world } = this;
    const text = (this.text ?? write('mine', world.request)).replace(/\r?\n/g, '\r\n');
    this.message = readMessage(text, provenance(world.request));
    this.step = 'arrived';
    this.start = this.time;
    this.#lay();
    const n = this.laid.rows.length;
    const arrived = 0.7 + n * 0.09;
    const read = arrived + 0.5 + n * 0.14;
    this.times = { arrived, read, sent: read + 1.6 };
    world.sound.play('drop');
    if (world.still) this.#show(this.message.error ? 'read' : 'sent');
    else this.ui.panel();
  }

  /** Set the page of the step that is shown. */
  #lay() {
    const { message, step } = this;
    // Sōzu writes the marks between two pieces too: they are not worth a wash.
    const joint = text => !/[^\s:]{2}/.test(text);
    if (step === 'sent')
      this.laid = pageOf(message.http1.map(({ added, text }) => [!added ? 'kept' : joint(text) ? 'joint' : 'added', text]));
    else if (step === 'http2') {
      const rows = message.http2.map(([type, , length]) => [
        [type ? 'added' : 'body', ` ${FRAMES[type] ?? type} `, 0],
        ['mute', t('river.octets', { n: number(length) }), 11],
      ]);
      this.laid = { rows, columns: 26, most: 11 };
    } else this.laid = pageOf(message.bytes.length ? cut(message) : [['raw', '…']]);
  }

  #show(step) {
    this.start = null;
    this.step = step;
    this.#lay();
    this.world.sound.play('tok');
    this.ui.panel();
  }

  #tell() {
    const { message, step } = this;
    const { error, head, whole, blocks, http1, http2, bytes } = message;
    const n = number(bytes.length);
    if (step === 'arrived') return t('river.arrivedText', { n });
    if (error) return t('river.refused');
    if (!head) return t('river.noHead');
    if (step === 'read') return `${t('river.readText', { n: number(blocks.length) })} ${whole ? '' : t('river.noEnd')}`.trim();
    const size = added =>
      http1.filter(p => p.added === added).reduce((sum, p) => sum + new TextEncoder().encode(p.text).length, 0);
    const [kept, added] = [size(false), size(true)];
    if (step === 'sent') return t('river.sentText', { n: number(kept + added), kept: number(kept), added: number(added) });
    return t('river.http2Text', { n: number(http2.length) });
  }

  #message(time) {
    const { start, times } = this;
    let [shown, read] = [99, 99];
    if (start !== null && times) {
      const u = time - start;
      const n = this.laid.rows.length;
      if (this.step === 'arrived') {
        shown = Math.floor(seg(u, 0.7, times.arrived) * n);
        read = 0;
        if (u > times.arrived) this.#next('read');
      } else if (this.step === 'read') {
        read = Math.floor(seg(u, times.arrived, times.read) * (n + 0.999));
        if (u > times.sent) {
          if (this.message.error || !this.message.http1.length) this.start = null;
          else this.#next('sent');
        }
      } else if (u > times.sent + 2.6) this.start = null;
      this.bamboo.tilt(ss(u, 0, 0.35) - ss(u, 1.7, 2.2)).stream(ss(u, 0.2, 0.7), ss(u, 1.5, 2));
    } else this.bamboo.tilt(0).stream(0);
    this.page.show({ ...this.laid, shown, read });
    if (this.told) {
      const text = this.#tell();
      if (text !== this.shown) this.told.replaceChildren(...rich((this.shown = text)));
      this.told.classList.toggle('bad', this.message.error && this.step !== 'arrived');
    }
  }
  #next(step) {
    this.step = step;
    this.#lay();
    this.world.sound.play(this.message.error ? 'stop' : step === 'sent' ? 'chime' : 'tok');
    this.ui.panel();
  }

  /* ---------- the slow client ---------- */

  #patience(dt) {
    // Sōzu reads the backend only while there is room in the buffer.
    if (this.held >= BUFFER * 0.995) this.reading = false;
    else if (this.held < BUFFER * 0.45 || this.client === 'fast') this.reading = true;
    if (this.reading && this.left > 0) {
      const n = Math.min(BACKEND * dt, this.left, BUFFER - this.held);
      this.held += n;
      this.left -= n;
    }
    this.held = Math.max(0, this.held - CLIENT[this.client] * dt);
    if (this.left <= 0 && this.held <= 0) this.left = RESPONSE; // the next response
    const pours = this.reading && this.left > 0;
    this.pouring = ease(this.pouring ?? 0, pours ? 1 : 0, dt, 0.18);
    if (pours) this.drained = 0;
    else this.drained = Math.min(1, (this.drained ?? 0) + dt * 3);
    this.bamboo.tilt(this.pouring).stream(ss(this.pouring, 0.3, 0.9), pours ? 0 : this.drained);
    const run = this.held > 0 ? CLIENT[this.client] / CLIENT.fast : 0;
    this.run = ease(this.run ?? 1, run, dt, 0.4);
    this.labels.buffer.say(`${number(Math.round(this.held))} / ${number(BUFFER)}`);
    if (!this.meters || this.tab !== 'patience') return;
    this.meters.held.set(`${number(Math.round(this.held))} / ${number(BUFFER)}`, this.held / BUFFER, this.held > BUFFER * 0.97);
    this.meters.left.set(number(Math.round(this.left)), this.left / RESPONSE);
    const state = this.client === 'stopped' && !this.reading ? 'full' : this.client;
    if (state !== this.shown) this.told.replaceChildren(...rich(t(`river.${(this.shown = state)}Text`)));
  }

  /* ---------- the weave ---------- */

  #weave() {
    this.order = weave(this.streams)
      .filter(([type, , length]) => type === 0 && length)
      .map(([, stream]) => (stream - 1) / 2);
    this.round = this.time + 0.4;
    this.#label();
  }
  #label() {
    this.sources.forEach(({ label }, i) => {
      const { name, urgency, incremental } = this.streams[i];
      label.say(name, `u=${urgency}${incremental ? ', i' : ''}`);
    });
  }

  #frames(time) {
    const { order } = this;
    const u = time - this.round;
    const gone = [0, 0, 0];
    order.forEach((i, n) => {
      const age = u - n * BEAT;
      if (age > 0) gone[i]++;
      const { at } = this.sources[i];
      const p =
        age < 0.9
          ? at
              .clone()
              .setY(0.55)
              .lerp(MEET, seg(age, 0, 0.9))
          : this.connection.curve.getPointAt(clamp((age - 0.9) / 4.2));
      const a = age <= 0 ? 0 : ss(age, 0, 0.15) * (1 - ss(age, 4.7, 5.1));
      if (a > 0.01) this.drops.set(n, p.x, p.y + 0.08, p.z, 0.17, TINTS[i], a);
      else this.drops.hide(n);
    });
    this.sources.forEach(({ basin }, i) => basin.fill(0.12 + 0.78 * (1 - gone[i] / this.streams[i].frames)));
    if (u > order.length * BEAT + 6) this.round = time;
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const here = this.world.place?.id === 'river' && !this.world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    const { tab } = this;
    if (tab === 'message' && this.step) this.#message(time);
    if (tab === 'patience') this.#patience(dt);
    if (tab === 'weave' && this.order.length) this.#frames(time);
    else this.drops.hideAll();

    this.written = ease(this.written ?? 0, tab === 'message' && this.step ? 1 : 0, dt, 0.25);
    this.page.op(this.written * this.seen);
    const wanted = tab === 'patience' ? this.held / BUFFER : this.step ? 0.86 : 0.3;
    this.fill = ease(this.fill, wanted, dt, tab === 'patience' ? 0.08 : 0.7);
    if (Math.abs(this.fill - (this.filled ?? -1)) > 0.003) this.basin.fill((this.filled = this.fill));
    this.basin.hit(-1.3 * RIGHT.x - 0.8, -2 * RIGHT.x, tab === 'patience' ? (this.pouring ?? 0) : 0.25);
    this.outlet.speed(tab === 'patience' ? 2.4 * this.run : 1).op(tab === 'patience' ? 0.25 + 0.6 * this.run : 0.7);
    for (const label of Object.values(this.labels)) label.show(tab === 'patience' ? this.seen : 0);
    for (const { label } of this.sources) label.show(tab === 'weave' ? this.seen : 0);
  }
}
