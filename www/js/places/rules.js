// The garden of rules: three terraces, PRE, TREE and POST. The drop tries the
// rules in the order Sōzu does, and `Router` tells what each one says.
import { C, V, ease, ss } from '../kit.js';
import { h, rich } from '../dom.js';
import { PATH_TYPES, POSITIONS, Router, RuleError } from '../router.js';
import { METHODS } from '../request.js';
import { number, t } from '../text.js';

const MID = 14.6; // the terraces are centred there, across the way
const STEP = 1.72; // between two gates of a terrace
/** The terraces: where the way in is, the hostnames of TREE, and the gates. */
const TERRACES = {
  PRE: { front: 10.6, back: 14.4, y: 0.42, gates: 12.2, most: 3 },
  TREE: { front: 14.4, back: 20.4, y: 1.14, gates: 18.1, names: 15.9, most: 5 },
  POST: { front: 20.4, back: 24.4, y: 1.86, gates: 22, most: 3 },
};
const WIDE = 9.4;

const RULE = {
  position: 'TREE',
  hostname: 'example.com',
  path: '/',
  pathType: 'PREFIX',
  method: null,
  priority: 0,
  cluster: 'site',
};
/** Each example is a set of rules, and the request that shows what they do. */
const EXAMPLES = {
  site: {
    url: 'https://example.com/api/orders',
    rules: [{}, { path: '/api', cluster: 'api' }, { hostname: 'blog.example.com', cluster: 'blog' }],
  },
  back: {
    url: 'https://shop.example.com/cart',
    rules: [{ hostname: 'shop.example.com', path: '/admin', cluster: 'admin' }, { hostname: '*.example.com' }],
  },
  pre: {
    url: 'http://example.com/.well-known/acme-challenge/token',
    rules: [
      { position: 'PRE', hostname: '*', path: '/.well-known/acme-challenge/', cluster: 'acme' },
      {},
      { path: '/api', cluster: 'api' },
    ],
  },
  post: {
    url: 'https://unknown.example.com/',
    rules: [
      {},
      { hostname: 'blog.example.com', cluster: 'blog' },
      { position: 'POST', hostname: '*', path: '', cluster: 'parking' },
    ],
  },
  deny: { url: 'https://example.com/admin/users', rules: [{}, { path: '/admin', cluster: null }] },
  priority: {
    url: 'https://example.com/api/orders',
    rules: [
      { cluster: 'maintenance', priority: 10 },
      { path: '/api', cluster: 'api' },
    ],
  },
};

const pathOf = rule => (rule.pathType === 'PREFIX' && !rule.path ? '' : rule.path);

export class Rules {
  constructor(k, world, ui) {
    Object.assign(this, { k, world, ui, time: 0, trip: null, shown: 0, told: [], result: null });
    for (const [name, { front, back, y }] of Object.entries(TERRACES)) this.#terrace(name, front, back, y);
    this.lost = k.label({ at: [TERRACES.POST.back + 1.4, 2.1, MID], title: '404', code: true });
    this.group = null;
    this.set(EXAMPLES.site.rules);
  }

  #terrace(name, front, back, y) {
    const { k } = this;
    k.slab((front + back) / 2, y / 2, MID, back - front, y, WIDE).renderOrder = -1;
    // Its name is carved on the step.
    k.word(name, {
      at: [front - 0.02, y - 0.25, MID - (name === 'PRE' ? 1.3 : 2.2)],
      h: 0.26,
      rot: [0, -Math.PI / 2, 0],
      font: 'Kode',
      color: C.line,
    });
  }

  /* ---------- the rules ---------- */

  /** Take these rules, and draw them. */
  set(rules) {
    this.router = new Router(rules.map(rule => ({ ...RULE, ...rule })));
    this.trip = null;
    this.result = null;
    this.told = [];
    this.#plant();
  }

  #sources() {
    return this.router.rules.map(r => r.source);
  }

  /** Draw a gate and a lantern for each rule. */
  #plant() {
    this.group?.removeFromParent();
    this.k.shared.labels = this.k.shared.labels.filter(l => l.into !== this.group);
    this.k.shared.rings = this.k.shared.rings.filter(r => r.into !== this.group);
    const k = this.k.zone('planted');
    this.group = k.into;
    this.spots = new Map();
    this.names = new Map();
    for (const position of POSITIONS) {
      const { y, gates, names, front } = TERRACES[position];
      let rules = this.router.rules.filter(r => r.position === position);
      const hostnames = [...new Set(rules.map(r => r.hostname.toLowerCase()))];
      // In TREE, the rules of a hostname stand side by side.
      if (names) rules = hostnames.flatMap(name => rules.filter(r => r.hostname.toLowerCase() === name));
      const z = i => MID + (i - (rules.length - 1) / 2) * STEP;
      rules.forEach((rule, i) => {
        const gate = k.gate(gates, z(i), { y, s: 0.58, curtain: rule.cluster ? 0 : 0.75 });
        const lantern = rule.cluster && k.lantern(gates + 1.35, z(i), { y, s: 0.62, on: 0.12, ring: false });
        const label = k.label({
          at: [gates, y + 2.35, z(i)],
          title: pathOf(rule) || t('rules.anyPath'),
          text: this.#answer(rule),
          code: true,
        });
        this.spots.set(rule, { position, rule, gate, lantern, label, at: V(gates, y + 0.62, z(i)), on: 0.12, z: z(i) });
      });
      if (names)
        for (const name of hostnames) {
          const mine = rules.filter(r => r.hostname.toLowerCase() === name).map(r => this.spots.get(r));
          const at = V(names, y + 0.3, (mine[0].z + mine.at(-1).z) / 2);
          k.stone(at.x, at.z, 0.27, { seed: 3, y: y - 0.04, ring: false });
          k.line(
            [V(front + 0.15, y + 0.05, MID), V((front + names) / 2, y + 0.05, at.z * 0.7 + MID * 0.3), V(at.x, y + 0.05, at.z)],
            { r: 0.022, base: 0.6 },
          );
          for (const s of mine)
            k.line([V(at.x, y + 0.05, at.z), V(at.x + 1, y + 0.05, s.z * 0.8 + at.z * 0.2), V(gates - 0.2, y + 0.05, s.z)], {
              r: 0.022,
              base: 0.6,
            });
          const label = k.label({ at: [at.x, y + 0.95, at.z], title: name, code: true });
          this.names.set(name, { at: at.setY(y + 0.62), label });
        }
    }
  }

  #answer(rule) {
    return rule.cluster ? rule.cluster : '401';
  }

  /** After a change of language. */
  say() {
    this.#plant();
    this.told = [];
    this.result = null;
  }

  /* ---------- following the drop ---------- */

  leave() {
    this.trip = null;
  }

  /** Follow the request through the rules. */
  play() {
    this.follow();
  }
  follow() {
    const { world, router } = this;
    world.answer = null;
    const { rule, read } = router.lookup(world.request);
    const stops = []; // {at, time, spot, why, tell}
    let last = V(TERRACES.PRE.front - 1.3, 1, MID + 0.4);
    const legs = [{ from: last, to: last, time: 0.01 }];
    const go = (to, time, extra = {}) => {
      legs.push({ from: last, to, time, ...extra });
      last = to;
    };
    for (const step of read) {
      const { front, back, y } = TERRACES[step.position];
      const name = step.hostname && this.names.get(step.hostname.toLowerCase());
      const root = V(front + 0.2, y + 0.62, MID);
      if (last.x < front) go(root, 0.75, { climb: true, tell: !step.tried.length && (() => this.#tellEmpty(step)) });
      else if (name) go(root, 0.5); // back to the root of the tree
      if (name) go(name.at, 0.5, { name });
      // The order in which the drop passes in front of the gates: that of Sōzu.
      for (const { rule: tried, why } of step.tried) {
        const spot = this.spots.get(tried);
        go(V(spot.at.x - 0.95, spot.at.y, spot.at.z), 0.42, { spot, why: tried === step.rule ? 'yes' : why, wait: 0.38 });
      }
      if (step.rule) {
        const spot = this.spots.get(step.rule);
        const before = V(spot.at.x - 0.95, spot.at.y, spot.at.z);
        if (last.distanceTo(before) > 0.1) go(before, 0.4);
        const end = step.rule.cluster ? V(spot.at.x + 0.9, spot.at.y, spot.at.z) : V(spot.at.x - 0.25, spot.at.y, spot.at.z);
        go(end, 0.7, { won: spot, tell: () => this.#tellFound(step), wait: 0.2 });
      } else if (step.tried.length) {
        const out = V(
          name ? name.at.x - 0.5 : back - 0.3,
          y + 0.62,
          name ? name.at.z : last.z > MID ? MID + WIDE / 2 - 0.5 : MID - WIDE / 2 + 0.5,
        );
        go(name ? out : V(out.x, out.y, (last.z + out.z) / 2), 0.45, { tell: () => this.#tellNone(step) });
      }
    }
    if (!rule) go(V(TERRACES.POST.back + 1.4, 1.5, MID), 0.9, { lost: true, wait: 0.3 });
    stops.push(...legs);
    this.trip = { legs, i: 0, start: this.time, rule, at: last.clone(), done: false };
    this.told = [];
    this.result = null;
    for (const s of this.spots.values()) {
      s.on = 0.12;
      s.verdict = null;
      s.gate.tint(C.line);
    }
    world.sound.play('drop');
    if (world.still) while (this.trip && !this.trip.done) this.#leg(true);
    this.#tell();
  }

  #tellEmpty({ position }) {
    return position === 'TREE' ? t('rules.treeNone') : t('rules.listEmpty', { list: position });
  }
  #tellNone({ position, hostname }) {
    return hostname ? t('rules.treeBack', { hostname }) : t('rules.listNone', { list: position });
  }
  #tellFound({ position, tried, rule }) {
    const path = pathOf(rule);
    const found = path
      ? t('rules.found', { list: position, hostname: rule.hostname, path })
      : t('rules.foundAny', { list: position, hostname: rule.hostname });
    const reason = this.#reason(position, tried, rule);
    return reason ? `${found} ${t(reason)}` : found;
  }

  /** Why this rule and not another that takes the request too. */
  #reason(position, tried, rule) {
    const { hostname } = rule;
    const rivals = this.router.rules.filter(
      r => r.position === position && (position !== 'TREE' || r.hostname.toLowerCase() === hostname.toLowerCase()),
    );
    if (rivals.some(r => r.priority < rule.priority)) return 'rules.byPriority';
    const taking = tried.filter(({ why, rule: r }) => !why && r !== rule).map(({ rule: r }) => r);
    if (!taking.length) return null;
    if (position !== 'TREE') return 'rules.byOrder';
    const whole = r => r.pathType !== 'PREFIX';
    if (whole(rule)) return rule.method ? 'rules.byMethod' : taking.some(whole) ? 'rules.byOrder' : 'rules.byWhole';
    return taking.every(r => !whole(r) && r.path.length < rule.path.length) ? 'rules.byPrefix' : 'rules.byOrder';
  }

  /** Go on with the next leg of the trip. */
  #leg() {
    const { trip, world } = this;
    const leg = trip.legs[trip.i];
    if (leg.spot) {
      const { spot, why } = leg;
      spot.verdict = why ?? 'yes';
      spot.gate.tint(why && why !== 'yes' ? C.line : C.ivory, why && why !== 'yes' ? 0.4 : 1.1);
      if (!world.still) world.sound.play(why && why !== 'yes' ? 'tok' : 'drop');
    }
    if (leg.won) {
      leg.won.won = true;
      leg.won.on = 1;
    }
    if (leg.tell) this.told.push(leg.tell);
    trip.i++;
    trip.start = this.time;
    if (trip.i >= trip.legs.length) {
      trip.done = true;
      trip.end = this.time;
      const { rule } = trip;
      this.result = rule;
      if (rule?.cluster) world.cluster = rule.cluster;
      else world.answer = { status: rule ? 401 : 404 };
      this.told.push(() => {
        if (!rule) return t('rules.notFound');
        return rule.cluster ? t('rules.answer', { name: rule.cluster }) : t('rules.denied');
      });
      world.sound.play(rule?.cluster ? 'chime' : 'stop');
      this.#rulesList?.replaceWith((this.#rulesList = this.#list()));
      this.ui.follow();
    }
    if (leg.tell || trip.done) this.#tell();
  }
  #rulesList = null;

  /** A request that no cluster gets pales, then goes out. */
  get life() {
    const { trip } = this;
    return trip?.done && !trip.rule?.cluster ? 1 - 0.85 * ss(this.time, trip.end, trip.end + 1.6) : 1;
  }

  /** The drop: on its way, or waiting in front of PRE. */
  lead() {
    if (this.world.moving) return null;
    const { trip } = this;
    if (trip && this.time - (trip.end ?? this.time) < 9) return trip.at;
    return V(TERRACES.PRE.front - 1.3, 1 + 0.1 * Math.sin(this.time * 1.7), MID + 0.4);
  }

  /** The camera walks behind the drop, then steps back to show the answer. */
  pose() {
    const { trip, world } = this;
    if (!trip || world.still) return null;
    if (this.time - (trip.end ?? this.time) > 9) return null;
    const { at } = trip;
    const z = at.z * 0.72 + MID * 0.28;
    const eye = V(at.x - 5.4, at.y + 2.5, z + 0.5);
    this.eye ||= V(4, 3.4, 16);
    const target = V(at.x + 1.3, at.y + 0.45, z * 0.5 + at.z * 0.5);
    return { position: this.eye, direction: target.sub(this.eye).normalize(), fov: 50, goal: eye };
  }

  update(time, dt) {
    this.time = time;
    const { trip, world } = this;
    if (trip && !trip.done) {
      const leg = trip.legs[trip.i];
      const u = (time - trip.start) / leg.time;
      const s = ss(u, 0, 1);
      trip.at.lerpVectors(leg.from, leg.to, s);
      if (leg.climb) trip.at.y += Math.sin(s * Math.PI) * 0.35;
      if (u >= 1 + (leg.wait ?? 0) / leg.time) this.#leg();
      else if (u >= 1 && leg.spot && leg.spot.verdict !== (leg.why ?? 'yes')) leg.spot.verdict = leg.why ?? 'yes';
    }
    const pose = this.pose();
    if (pose) this.eye.lerp(pose.goal, 1 - Math.exp(-dt / 0.42));
    else this.eye = null;

    const here = world.place?.id === 'rules' && !world.moving;
    this.shown = ease(this.shown, here ? 1 : 0, dt, 0.3);
    // Following the drop, only the terrace where it is has its words.
    const terrace = trip && POSITIONS.findLast(name => trip.at.x > TERRACES[name].front - 0.6);
    for (const s of this.spots.values()) {
      const lit = s.on;
      s.lit = ease(s.lit ?? 0.12, lit, dt, 0.25);
      if (s.lantern && Math.abs((s.seen ?? -1) - s.lit) > 0.004) s.lantern.on((s.seen = s.lit));
      s.label.title = pathOf(s.rule) || t('rules.anyPath');
      s.label.text =
        s.verdict && !(trip?.done && s.on === 1)
          ? t(s.verdict === 'yes' ? 'rules.yes' : `rules.no.${s.verdict}`)
          : this.#answer(s.rule);
      const dimmed = trip?.done && s.on !== 1 ? 0.4 : 1;
      s.label.show(!trip || s.position === terrace ? this.shown * dimmed : 0);
    }
    this.lost.show(trip?.done && !trip.rule ? this.shown : 0);
    for (const { at, label } of this.names.values())
      label.show(!trip || (terrace === 'TREE' && trip.at.x < at.x + 1.2) ? this.shown : 0);
  }

  /* ---------- the panel ---------- */

  panel(el) {
    this.trace = h('ul', { class: 'trace', role: 'status' });
    this.#rulesList = this.#list();
    const example = name =>
      h('button', { class: 'line', type: 'button', onclick: () => this.#example(name) }, t(`rules.${name}`));
    el.append(
      this.ui.requestForm(t('rules.try'), () => this.follow()),
      this.trace,
      h('div', { class: 'chips', role: 'group', 'aria-label': t('rules.examples') }, Object.keys(EXAMPLES).map(example)),
      this.#rulesList,
      h(
        'div',
        { class: 'row' },
        h('button', { class: 'line', type: 'button', onclick: () => this.#form(null) }, t('rules.add')),
        h('button', { class: 'line', type: 'button', onclick: () => this.#toml() }, t('rules.toml')),
      ),
    );
    this.#tell();
  }

  #tell() {
    if (!this.trace) return;
    this.trace.hidden = !this.told.length;
    this.trace.replaceChildren(...this.told.map(line => h('li', {}, ...rich(line()))));
  }

  #list() {
    const row = rule =>
      h(
        'li',
        {},
        h(
          'button',
          { type: 'button', class: rule === this.result ? 'won' : '', onclick: () => this.#form(rule) },
          h(
            'span',
            {},
            [rule.method, rule.hostname + (pathOf(rule) || ''), rule.pathType !== 'PREFIX' && rule.pathType]
              .filter(Boolean)
              .join(' '),
          ),
          h(
            'span',
            { class: `to${rule.cluster ? '' : ' deny'}` },
            this.#answer(rule) + (rule.priority ? ` (${number(rule.priority)})` : ''),
          ),
        ),
      );
    return h(
      'ul',
      { class: 'rules', 'aria-label': t('rules.list') },
      POSITIONS.flatMap(position => {
        const rules = this.router.rules.filter(r => r.position === position);
        return rules.length ? [h('li', {}, h('h3', {}, position)), ...rules.map(row)] : [];
      }),
    );
  }

  #example(name) {
    const { url, rules } = EXAMPLES[name];
    const { hostname, pathname, search } = new URL(url);
    this.set(rules);
    this.world.typed = url;
    this.world.setRequest({ method: 'GET', hostname, path: pathname + search, headers: [] });
    this.ui.panel();
    this.follow();
  }

  /** The form of a rule: a new one, or `rule` to change. */
  #form(rule) {
    const now = rule?.source ?? { ...RULE, hostname: this.world.request.hostname, path: '/' };
    this.ui.dialog(t(rule ? 'rules.change' : 'rules.add'), (body, close) => {
      const field = (name, control, hint) =>
        h('label', { class: 'field' }, h('span', {}, t(name)), control, hint && h('small', {}, ...rich(t(hint))));
      const select = (values, value, label = v => v) =>
        h(
          'select',
          { class: 'code' },
          values.map(v => h('option', { value: v ?? '', selected: v === value }, label(v))),
        );
      const input = (value, props) =>
        h('input', {
          class: 'code',
          type: 'text',
          value,
          autocapitalize: 'off',
          autocomplete: 'off',
          spellcheck: false,
          ...props,
        });
      const position = select(POSITIONS, now.position);
      const hostname = input(now.hostname);
      const pathType = select(PATH_TYPES, now.pathType);
      const path = input(now.path);
      const method = select([null, ...METHODS], now.method, m => m ?? t('rules.anyMethod'));
      const priority = input(String(now.priority), { type: 'number', step: 1 });
      const names = [...new Set(['site', 'api', 'blog', 'admin', 'maintenance', ...this.#sources().map(r => r.cluster)])].filter(
        Boolean,
      );
      const cluster = select([...names, null], now.cluster, c => (c ? c : t('rules.toDeny')));
      const problem = h('p', { class: 'say bad', role: 'alert', hidden: true });
      const others = this.#sources().filter(s => s !== rule?.source);
      const save = event => {
        event.preventDefault();
        const next = {
          position: position.value,
          hostname: hostname.value.trim(),
          path: path.value.trim(),
          pathType: pathType.value,
          method: method.value || null,
          priority: Math.trunc(+priority.value) || 0,
          cluster: cluster.value || null,
        };
        const refuse = text => {
          problem.hidden = false;
          problem.replaceChildren(...rich(text));
        };
        const { most } = TERRACES[next.position];
        if (others.filter(r => r.position === next.position).length >= most) return refuse(t('rules.full', { n: most }));
        if (!next.pathType.startsWith('REGEX') && next.path && !next.path.startsWith('/')) return refuse(t('error.path'));
        try {
          this.set(rule ? this.#sources().map(s => (s === rule.source ? next : s)) : [...others, next]);
        } catch (error) {
          if (!(error instanceof RuleError)) throw error;
          return refuse(t(`error.${error.code}`));
        }
        close();
        this.ui.panel();
        this.follow();
      };
      const remove = () => {
        this.set(others);
        close();
        this.ui.panel();
      };
      body.append(
        h(
          'form',
          { onsubmit: save },
          h('div', { class: 'row' }, field('rules.position', position), field('method', method)),
          field('rules.hostname', hostname, 'rules.hostnameHint'),
          h('div', { class: 'row' }, field('rules.pathType', pathType), field('rules.path', path)),
          h('div', { class: 'row' }, field('rules.cluster', cluster), field('rules.priorityField', priority)),
          h('p', { class: 'text' }, t('rules.priorityHint')),
          problem,
          h(
            'div',
            { class: 'row' },
            h('button', { class: 'go', type: 'submit' }, t('rules.save')),
            rule && h('button', { class: 'line', type: 'button', onclick: remove }, t('rules.remove')),
          ),
        ),
      );
    });
  }

  #toml() {
    this.ui.dialog(t('rules.toml'), body => {
      body.append(h('p', { class: 'text' }, t('rules.tomlText')), h('pre', {}, toToml(this.#sources())));
    });
  }
}

/** The rules as the configuration file of Sōzu holds them. */
export function toToml(rules) {
  const text = value => (value.includes('\\') ? `'${value}'` : JSON.stringify(value));
  // A rule that refuses belongs to a cluster too: that of its neighbour.
  const home = rules.find(r => r.cluster)?.cluster ?? 'site';
  const clusters = [...new Set(rules.map(r => r.cluster ?? home))];
  const one = (name, i) => {
    const frontends = rules
      .filter(r => (r.cluster ?? home) === name)
      .map(r => {
        const keys = [
          ['address', '"0.0.0.0:80"'],
          ['hostname', text(r.hostname)],
          r.path && ['path', text(r.path)],
          r.path && r.pathType !== 'PREFIX' && ['path_type', text(r.pathType)],
          r.method && ['method', text(r.method)],
          r.position !== 'TREE' && ['position', text(r.position)],
          r.priority && ['priority', r.priority],
          !r.cluster && ['redirect', '"unauthorized"'],
        ];
        return `  { ${keys
          .filter(Boolean)
          .map(([key, value]) => `${key} = ${value}`)
          .join(', ')} },`;
      });
    return `[clusters.${name}]\nprotocol = "http"\nfrontends = [\n${frontends.join('\n')}\n]\nbackends = [{ address = "192.0.2.${10 + i}:8080" }]\n`;
  };
  return clusters.map(one).join('\n');
}
