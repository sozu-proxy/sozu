// The quay: what comes to Sōzu from elsewhere, and what leaves it. Orders
// come through a Pulsar topic, certificates from a directory, and the events
// of the backends leave for another topic.
import { C, V, ease, seg, ss } from '../kit.js';
import { check, h, meter, rich, tabs } from '../dom.js';
import { number, t } from '../text.js';

const STONE = V(21.2, 0, -17.4);
const HEAD = STONE.clone().setY(1.9);
const DECK = V(24.9, 0.3, -17.2);
const LOT = V(24.9, 1, -19.4); // where the connector gathers a batch
const PIER = V(24.9, 0.9, -14.9); // where the exporter sends the events from

const FULL = 6; // orders in a batch, 10 000 in the file given as an example
const QUIET = 2.5; // seconds without a new one, 15 in the same file
const AGAIN = 2.2; // seconds before the connector is started again
const MOST = 24; // orders on the water at once

const NAMES = ['shop.example.com', 'api.example.com', 'www.example.com'];
const EVERY = 5; // seconds between two passes, 30 in the same file
const HOOKS = [18.7, 21.2, 23.7].map(x => V(x, 2.7, -21.6));

const BACKENDS = ['garden-1', 'garden-2', 'garden-3'];
const LAMPS = [17.4, 19.4, 21.4].map((x, i) => V(x, 0, -12.8 + 0.5 * (i % 2)));
const EVENTS = 20;

const look = (position, target) => ({ position, direction: target.clone().sub(position).normalize(), fov: 50 });
const VIEWS = {
  pulsar: [look(V(25, 8, -5.6), V(23.6, 0.6, -17.6)), look(V(25.2, 14, -2.2), V(24.6, 0, -17.2))],
  pki: [look(V(22, 6.2, -8.4), V(19.8, 1.5, -19)), look(V(21.2, 9.6, -5.4), V(21.2, 0.8, -18.4))],
  events: [look(V(23, 8, -3.6), V(21.4, 0.4, -15)), look(V(22, 14.6, 0), V(22, 0, -15))],
};
const over = (from, to, u, rise = 1.2) => {
  const p = from.clone().lerp(to, u);
  p.y += Math.sin(u * Math.PI) * rise;
  return p;
};

export class Quay {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, time: 0, seen: 0, tab: 'pulsar', touched: false });
    this.stone = k.stone(STONE.x, STONE.z, 1.5, { seed: 4 });
    this.stoneLabel = k.label({ at: STONE.clone().setY(3), title: 'Sōzu' });
    k.slab(DECK.x, DECK.y - 0.12, DECK.z, 2.5, 0.24, 7);
    this.water = k.river(
      [
        [130, -30],
        [46, -22],
        [31, -21],
        [27.6, -17.2],
        [31, -13],
        [46, -9],
        [130, 2],
      ],
      { w: 1.9, op: 0.6 },
    );
    for (const [x, z, seed] of [
      [29.6, -25.4, 5],
      [33.4, -15.4, 3],
      [16, -25, 6],
    ])
      k.stone(x, z, 1.05, { seed });
    this.near = this.#nearest(LOT);
    this.far = this.#nearest(PIER);

    // Orders, from a topic to a batch, then to Sōzu.
    this.basin = k.basin(LOT.x, LOT.z, 0.85, { h: 0.62, fill: 0.2 });
    this.basin.position.y += 0.24;
    this.lotLabel = k.label({ at: V(LOT.x, 2.3, LOT.z - 0.2) });
    this.orders = k.drops(MOST, { color: C.verm, k: 1.8 });
    this.acks = k.drops(FULL, { color: C.lume, k: 1.2 });
    this.ember = k.ember({ r: 0.2 });
    Object.assign(this, { mail: [], count: 0, applied: 0, stopped: false, turn: { step: 'gather', at: 0 } });

    // Certificates, hung as votive tablets.
    this.beam = k.line([HOOKS[0].clone().add(V(-1.4, 1, 0)), HOOKS[2].clone().add(V(1.4, 1, 0))], { r: 0.05, base: 1 });
    this.posts = [HOOKS[0].x - 1.2, HOOKS[2].x + 1.2].map(x => k.line([V(x, 0, -21.6), V(x, 3.95, -21.6)], { r: 0.05, base: 1 }));
    this.tablets = HOOKS.map(at =>
      k.board({
        at: at.toArray(),
        w: 2.2,
        h: 1.5,
        px: 330,
        frame: false,
        draw: (g, W, H, state) => this.#draw(g, W, H, state),
      }),
    );
    this.certs = NAMES.map((name, i) => ({ name, disk: i ? 1 : 0, sozu: i ? 1 : 0 }));
    this.pass = EVERY;
    this.news = [];

    // Events, from a worker to a topic.
    this.lamps = LAMPS.map(({ x, z }) => k.lantern(x, z, { s: 0.85 }));
    this.lampLabels = LAMPS.map((at, i) => k.label({ at: at.clone().setY(2.3), title: BACKENDS[i], code: true }));
    this.lit = [true, true, true];
    this.pierLabel = k.label({ at: PIER.clone().setY(1.6) });
    this.boats = k.drops(EVENTS, { color: C.lume, k: 1.3 });
    Object.assign(this, { events: [], sequence: 40, log: [] });
  }

  #nearest(to) {
    let best = [Infinity, 0];
    for (let i = 0; i <= 400; i++) {
      const far = this.water.curve.getPointAt(i / 400).distanceTo(to);
      if (far < best[0]) best = [far, i / 400];
    }
    return best[1];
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

  /* ---------- orders, by Pulsar ---------- */

  #publish(n) {
    this.touched = true;
    for (let i = 0; i < n && this.mail.length < MOST; i++)
      this.mail.push({ n: this.count++, at: null, wait: i * 0.25, in: 'topic', slot: 0 });
    this.world.sound.play('order');
    this.ui.panel();
  }
  get batch() {
    return this.mail.filter(m => m.in === 'lot');
  }

  #gather(dt) {
    const { mail, turn, time, water } = this;
    const { near } = this;
    let line = 0;
    let lot = this.batch.length;
    const lap = 9 / water.len; // how much of the water an order covers in a second
    mail.forEach((m, i) => {
      m.wait -= dt;
      if (m.in === 'topic' && m.wait <= 0) {
        // On the water: each behind the one before it.
        m.s ??= near - 26 / water.len;
        const end = near - (line * 0.8) / water.len;
        m.s = Math.min(end, m.s + Math.min(lap, (end - m.s) * 3 + 0.02) * dt);
        if (m.s > end) m.s = end;
        m.at = water.curve.getPointAt(m.s).setY(0.3);
        const ready = turn.step === 'gather' && lot < FULL;
        if (ready && m.s > near - 0.6 / water.len) {
          Object.assign(m, { in: 'lot', slot: lot, since: time, from: m.at.clone() });
          lot++;
          turn.last = time;
          this.world.sound.play('drop');
          this.ui.panel();
        } else line++;
      } else if (m.in === 'lot') {
        const turn = (m.slot / FULL) * 6.28;
        const seat = V(LOT.x + Math.cos(turn) * 0.42, 1.02, LOT.z + Math.sin(turn) * 0.42);
        m.at = over(m.from, seat, ss(time - m.since, 0, 0.5), 0.7);
      }
      if (m.at)
        this.orders.set(
          i,
          m.at.x,
          m.at.y,
          m.at.z,
          0.15,
          undefined,
          m.in === 'topic' ? ss(m.s, near - 25 / water.len, near - 20 / water.len) : 1,
        );
      else this.orders.hide(i);
    });
    for (let i = mail.length; i < MOST; i++) this.orders.hide(i);

    const step = (step, sound) => {
      Object.assign(turn, { step, at: time });
      this.world.sound.play(sound);
      this.ui.panel();
    };
    const u = time - turn.at;
    if (turn.step === 'gather' && lot && (lot >= FULL ? time - turn.last > 0.6 : time - turn.last > QUIET)) step('send', 'order');
    else if (turn.step === 'send' && u > 1) {
      turn.n = lot;
      if (this.stopped) {
        // Nothing was acknowledged: the broker still has every order.
        for (const m of this.batch) Object.assign(m, { in: 'topic', s: near - (3 + m.slot) / water.len, wait: 0 });
        step('failed', 'stop');
      } else {
        this.mail = mail.filter(m => m.in !== 'lot');
        this.applied += lot;
        step('loaded', 'chime');
      }
    } else if (turn.step === 'failed' && u > AGAIN) step('gather', 'tok');
    else if (turn.step === 'loaded' && u > 1.2) step('gather', 'tok');
    this.ember.go(turn.step === 'send' && u < 1 ? over(LOT.clone().setY(1.3), HEAD, ss(u, 0, 1), 1) : null, time);
    for (let i = 0; i < FULL; i++) {
      const v = turn.step === 'loaded' && i < turn.n ? seg(u, 0.12 * i, 1.6 + 0.12 * i) : 0;
      if (!v) {
        this.acks.hide(i);
        continue;
      }
      const p = water.curve.getPointAt(near - (v * 12) / water.len);
      this.acks.set(i, p.x, 0.3, p.z, 0.1, undefined, 1 - v);
    }
    this.fill = ease(this.fill ?? 0, 0.15 + 0.7 * Math.min(1, lot / FULL), dt, 0.2);
    this.basin.fill(this.fill);
  }

  /* ---------- certificates, in a directory ---------- */

  #put(cert, version) {
    this.touched = true;
    cert.disk = version;
    this.world.sound.play('tok');
    this.ui.panel();
  }
  #scan(dt) {
    const { certs, time } = this;
    this.pass -= dt;
    if (this.pass <= 0) {
      this.pass = EVERY;
      const news = certs.filter(c => c.disk !== c.sozu);
      if (news.length) {
        this.news = news.map(c => ({
          name: c.name,
          i: certs.indexOf(c),
          order: !c.sozu ? 'AddCertificate' : c.disk ? 'ReplaceCertificate' : 'RemoveCertificate',
          to: c.disk,
        }));
        this.sent = time;
        this.world.sound.play('order');
        this.ui.panel();
      }
    }
    const u = time - (this.sent ?? -9);
    if (this.news.length && u > 1 && this.sent) {
      for (const { i, to } of this.news) certs[i].sozu = to;
      this.sent = null;
      this.world.sound.play('chime');
      this.ui.panel();
    }
    const from = this.news[0] && HOOKS[this.news[0].i];
    if (this.tab === 'pki') this.ember.go(this.sent && u < 1 ? over(from, HEAD, ss(u, 0, 1), 0.8) : null, time);
    this.left?.set(t('waters.seconds', { n: number(Math.max(1, Math.ceil(this.pass))) }), 1 - this.pass / EVERY);
    certs.forEach((c, i) => {
      this.tablets[i].show([c.name, c.disk, c.sozu]);
      this.tablets[i].op(0.35 + 0.65 * this.seen);
    });
  }
  #draw(g, W, H, [name, disk, sozu]) {
    // A votive tablet: a board with a roof.
    const roof = H * 0.2;
    g.clearRect(0, 0, W, H);
    g.beginPath();
    g.moveTo(5, roof);
    g.lineTo(W / 2, 5);
    g.lineTo(W - 5, roof);
    g.lineTo(W - 5, H - 5);
    g.lineTo(5, H - 5);
    g.closePath();
    g.lineWidth = 4;
    g.strokeStyle = disk ? (sozu === disk ? '#cfeedd' : '#e4502f') : 'rgba(143,201,177,.5)';
    if (!disk) g.setLineDash([12, 10]);
    g.fillStyle = 'rgba(4,24,30,.86)';
    g.fill();
    g.stroke();
    g.textAlign = 'center';
    g.fillStyle = disk ? '#eef3ec' : 'rgba(169,198,187,.7)';
    const [host, ...rest] = name.split('.');
    g.font = '500 46px Kode, monospace';
    g.fillText(host, W / 2, H * 0.5);
    g.font = '400 27px Kode, monospace';
    g.fillText(`.${rest.join('.')}`, W / 2, H * 0.66);
    if (disk) g.fillText(`.crt .key  ${disk}`, W / 2, H * 0.86);
  }

  /* ---------- events of the backends ---------- */

  #toggle(i) {
    this.touched = true;
    const { lit } = this;
    const none = lit.every(on => !on);
    lit[i] = !lit[i];
    const [kind, whole] = lit[i]
      ? ['BACKEND_UP', none && 'CLUSTER_RECOVERED']
      : ['BACKEND_DOWN', lit.every(on => !on) && 'NO_AVAILABLE_BACKENDS'];
    // Each worker sees it by itself, and says it.
    for (const worker of [0, 1]) {
      const at = this.time + 0.2 + worker * 0.7;
      this.events.push({ kind, i, worker, at });
      if (whole) this.events.push({ kind: whole, i, worker, at: at + 0.3 });
    }
    this.events.sort((a, b) => a.at - b.at).splice(0, Math.max(0, this.events.length - EVENTS));
    this.world.sound.play(lit[i] ? 'chime' : 'stop');
    this.ui.panel();
  }
  #sail() {
    const { time, water, far, events } = this;
    for (const e of events) {
      if (e.sequence || time < e.at + 0.7) continue;
      e.sequence = ++this.sequence;
      this.log = [...this.log, e].slice(-5);
      this.ui.panel();
    }
    for (let i = 0; i < EVENTS; i++) {
      const e = events[i];
      const u = e ? time - e.at : -1;
      if (u < 0 || u > 6) {
        this.boats.hide(i);
        continue;
      }
      const head = LAMPS[e.i].clone().setY(1.4);
      let p;
      if (u < 0.7) p = over(head, HEAD, ss(u, 0, 0.7), 0.7);
      else if (u < 1.6) p = over(HEAD, PIER, ss(u, 0.7, 1.6), 0.9);
      else {
        const s = far + ((u - 1.6) * 5) / water.len;
        p = water.curve.getPointAt(Math.min(1, s)).setY(0.3);
        p = PIER.clone().lerp(p, ss(u, 1.6, 2.1));
      }
      this.boats.set(i, p.x, p.y, p.z, 0.14, undefined, 1 - ss(u, 5, 6));
    }
    this.events = events.filter(e => time - e.at < 6.5);
  }

  /* ---------- each frame ---------- */

  update(time, dt) {
    this.time = time;
    const { world, tab, turn } = this;
    const here = world.place?.id === 'quay' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    this.#gather(dt);
    this.#scan(dt);
    this.#sail();
    this.dark = ease(this.dark ?? 0, this.stopped ? 1 : 0, dt, 0.2);
    this.stone.dim(1 - 0.65 * this.dark);
    this.basin.dim?.(turn.step === 'failed' ? 0.4 : 1);
    this.lamps.forEach((lamp, i) => lamp.on(this.lit[i] ? 1 : 0));
    const [v, has] = [this.seen, this.certs.filter(c => c.sozu).length];
    const said = {
      pulsar: this.stopped ? t('quay.stopped') : t('quay.applied', { n: number(this.applied) }),
      pki: t('quay.serves', { n: has }),
      events: t('quay.workers'),
    };
    this.stoneLabel.say('Sōzu', said[tab]).show(v);
    this.lotLabel.say(t('quay.connector'), t('quay.lot', { n: this.batch.length })).show(tab === 'pulsar' ? v : 0);
    this.pierLabel.say(t('quay.exporter'), t('quay.key')).show(tab === 'events' ? v : 0);
    this.lampLabels.forEach((label, i) =>
      label.say(BACKENDS[i], this.lit[i] ? '' : t('quay.off')).show(tab === 'events' ? v : 0),
    );
  }

  touch(eye, ray) {
    const far = at => {
      const to = at.clone().sub(eye);
      return to.addScaledVector(ray, -to.dot(ray)).length();
    };
    const pick = (spots, most) => {
      const i = spots.reduce((best, at, i) => (far(at) < far(spots[best]) ? i : best), 0);
      return far(spots[i]) < most ? i : null;
    };
    if (this.tab === 'events') {
      const i = pick(
        LAMPS.map(at => at.clone().setY(1)),
        1.2,
      );
      if (i !== null) this.#toggle(i);
      return i !== null;
    }
    if (this.tab === 'pki') {
      const i = pick(HOOKS, 1.2);
      if (i !== null) this.#put(this.certs[i], this.certs[i].disk ? 0 : 1);
      return i !== null;
    }
    return false;
  }

  /* ---------- the panel ---------- */

  panel(el) {
    this.left = null;
    const parts = { pulsar: () => this.#pulsarPanel(), pki: () => this.#pkiPanel(), events: () => this.#eventsPanel() };
    el.append(
      tabs(
        Object.keys(parts).map(tab => [tab, t(`quay.${tab}`)]),
        this.tab,
        tab => this.#open(tab),
      ),
      ...parts[this.tab]().filter(Boolean),
    );
  }

  #pulsarPanel() {
    const { turn, mail } = this;
    const lot = this.batch.length;
    const full = mail.length > MOST - FULL;
    const key = turn.step !== 'gather' ? turn.step : lot ? 'gathering' : mail.length ? 'reading' : 'empty';
    const size = meter(t('quay.size'));
    size.set(`${lot} / ${FULL}`, lot / FULL, lot === FULL);
    return [
      h(
        'div',
        { class: 'row' },
        h('button', { type: 'button', class: 'go', disabled: full, onclick: () => this.#publish(1) }, t('quay.one')),
        h('button', { type: 'button', class: 'line', disabled: full, onclick: () => this.#publish(FULL) }, t('quay.six')),
      ),
      h('p', { class: 'say', role: 'status' }, ...rich(t(`quay.${key}`, { n: turn.n }))),
      size,
      check(t('quay.stop'), this.stopped, on => {
        this.stopped = on;
        this.world.sound.play(on ? 'stop' : 'chime');
      }),
      h('p', { class: 'text' }, ...rich(t('quay.pulsarText', { n: FULL, s: number(QUIET) }))),
    ];
  }

  #pkiPanel() {
    this.left = meter(t('quay.next'));
    const last = this.news.map(({ order, name }) => `${order} ${name}`).join('\n');
    return [
      h(
        'div',
        { class: 'stack' },
        this.certs.map(c =>
          h(
            'div',
            { class: 'cert' },
            h('code', {}, c.name),
            c.disk
              ? h('button', { type: 'button', class: 'line', onclick: () => this.#put(c, c.disk + 1) }, t('quay.renew'))
              : null,
            h(
              'button',
              { type: 'button', class: c.disk ? 'line' : 'go', onclick: () => this.#put(c, c.disk ? 0 : 1) },
              t(c.disk ? 'quay.remove' : 'quay.drop'),
            ),
          ),
        ),
      ),
      this.left,
      last ? h('pre', { class: 'sent' }, last) : h('p', { class: 'say' }, t('quay.same')),
      h('p', { class: 'text' }, ...rich(t('quay.pkiText', { s: EVERY }))),
    ];
  }

  #eventsPanel() {
    return [
      h(
        'div',
        { class: 'row' },
        BACKENDS.map((name, i) =>
          h(
            'button',
            { type: 'button', class: 'line', 'aria-pressed': String(this.lit[i]), onclick: () => this.#toggle(i) },
            t(this.lit[i] ? 'quay.putOut' : 'quay.light', { n: i + 1 }),
          ),
        ),
      ),
      this.log.length
        ? h(
            'ul',
            { class: 'trace', role: 'status' },
            this.log.map(e =>
              h(
                'li',
                {},
                h('code', {}, `${e.sequence} ${e.kind}`),
                ` ${t('quay.by', { backend: BACKENDS[e.i], worker: `WRK-0${e.worker}` })}`,
              ),
            ),
          )
        : h('p', { class: 'say' }, t('quay.eventsHint')),
      h('p', { class: 'text' }, ...rich(t('quay.eventsText'))),
    ];
  }
}
