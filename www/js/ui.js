// What is written over the garden: the bar, the panel of a place, the names of
// the places, the labels of the objects, and the dialogs.
import { V, clamp } from './kit.js';
import { h, icon, rich } from './dom.js';
import { PLACES, TRIP } from './places/land.js';
import { METHODS, address, readRequest, summary } from './request.js';
import { language, t } from './text.js';

const $ = id => document.getElementById(id);
const at = V(0, 0, 0);

export class Ui {
  /** `world` holds the state and what one can ask for: see `main.js`. */
  constructor(world) {
    this.world = world;
    this.folded = false;
    this.covered = { left: 0, bottom: 0 };
    this.signs = new Map(
      PLACES.map(place => [place, h('button', { class: 'sign', type: 'button', onclick: () => world.visit(place) })]),
    );
    $('signs').append(...this.signs.values());
    this.labels = new Map();
    new ResizeObserver(() => this.#measure()).observe($('panel'));
    addEventListener('resize', () => this.#measure());
  }

  /** The part of the picture that the panel covers. */
  #measure() {
    const { width, height, left } = $('panel').getBoundingClientRect();
    const beside = width < innerWidth * 0.8;
    this.covered = beside
      ? { left: this.folded ? 0 : clamp((left + width) / innerWidth, 0, 0.5), bottom: 0 }
      : { left: 0, bottom: clamp(height / innerHeight, 0, 0.6) };
  }

  /** Write everything again: at the start, and when the language changes. */
  render() {
    this.#top();
    for (const [place, sign] of this.signs) {
      sign.title = t(`${place.id}.name`);
      sign.replaceChildren(h('i', {}, place.n), h('span', {}, sign.title));
    }
    $('signs').setAttribute('aria-label', t('map'));
    this.panel();
  }

  #top() {
    const { world } = this;
    const square = (name, label, props) =>
      h('button', { class: 'square', type: 'button', title: label, 'aria-label': label, ...props }, icon(name));
    $('top').replaceChildren(
      h('button', { class: 'home', type: 'button', 'aria-label': t('home'), onclick: () => world.visit(PLACES[0]) }, 'Sōzu'),
      h(
        'button',
        {
          class: 'chip',
          type: 'button',
          'aria-label': `${t('yourRequest')} : ${summary(world.request)}`,
          onclick: () => this.request(),
        },
        h('span', { class: 'code' }, address(world.request)),
      ),
      h('span', { class: 'space' }),
      square('map', t('map'), { 'aria-pressed': String(world.map), onclick: () => world.showMap(!world.map) }),
      square(world.sound.on ? 'sound' : 'mute', t('sound'), {
        'aria-pressed': String(world.sound.on),
        onclick: () => world.setSound(!world.sound.on),
      }),
      h(
        'button',
        {
          class: 'square code',
          type: 'button',
          lang: language() === 'fr' ? 'en' : 'fr',
          'aria-label': t('languageLabel'),
          onclick: () => world.switchLanguage(),
        },
        language() === 'fr' ? 'EN' : 'FR',
      ),
    );
  }
  /** The bar shows the request, the map and the sound: write it again. */
  top() {
    const focused = [...$('top').children].indexOf(document.activeElement);
    this.#top();
    if (focused >= 0) $('top').children[focused].focus();
  }

  fold(folded) {
    this.folded = folded;
    this.panel();
  }

  /** The panel: the map, the place where the visitor is, or how to walk. */
  panel() {
    const { world } = this;
    const { place, moving } = world;
    const panel = $('panel');
    const folded = this.folded || (moving && !world.map);
    const title = world.map ? t('map') : place ? t(`${place.id}.name`) : t('title');
    const body = h('div', { class: 'body' });
    panel.classList.toggle('folded', folded);
    panel.replaceChildren(
      h(
        'header',
        {},
        place && !world.map && h('span', { class: 'n' }, `${place.n}/13`),
        h('h2', {}, title),
        world.map
          ? h('button', { type: 'button', 'aria-label': t('closeMap'), onclick: () => world.showMap(false) }, icon('close'))
          : h(
              'button',
              {
                type: 'button',
                'aria-label': t(folded ? 'open' : 'hide'),
                'aria-expanded': String(!folded),
                onclick: () => this.fold(!this.folded),
              },
              icon(folded ? 'up' : 'down'),
            ),
      ),
      body,
    );
    if (folded) return;
    if (world.map) return void body.append(h('p', { class: 'text' }, t('mapHint')), this.#places(), about());
    if (!place) {
      body.append(h('p', { class: 'text' }, t(matchMedia('(pointer: coarse)').matches ? 'walkHintTouch' : 'walkHintKeys')));
      return;
    }
    if (world.places[place.id]?.intro !== false) body.append(h('p', { class: 'lead' }, ...rich(t(`${place.id}.lead`))));
    const content = h('div', { class: 'stack', style: 'display:grid;gap:12px' });
    if (world.places[place.id]) {
      world.places[place.id].panel(content);
      body.append(content);
    } else body.append(h('p', { class: 'text' }, t('notReady')));
    const n = world.features(place.id).length;
    body.append(
      h(
        'div',
        { class: 'foot' },
        (this.next = this.#next(place)),
        h(
          'button',
          { class: 'line', type: 'button', onclick: () => this.features(place) },
          n === 1 ? t('oneFeature') : t('features', { n: n || '…' }),
        ),
      ),
    );
  }

  /** Where to go from here: after the request, or to the next place. */
  #next(place) {
    const { world } = this;
    const go = (key, next, done) =>
      h(
        'button',
        { class: `line${done ? ' chip' : ''}`, type: 'button', onclick: () => world.visit(next, done) },
        h('span', {}, t(key, { place: t(`${next.id}.name`) })),
      );
    const at = TRIP.indexOf(place.id);
    if (at >= 0 && at < TRIP.length - 1) {
      // A request that was refused goes no further: its line is all that is left.
      const refused = at >= 2 && (world.answer?.status ?? 200) !== 200;
      const id = refused ? TRIP.at(-1) : TRIP[at + 1];
      return go(
        'follow',
        PLACES.find(p => p.id === id),
        () => world.places[id].play(),
      );
    }
    const others = [...PLACES.slice(place.n), ...PLACES.slice(0, place.n)];
    return go(
      'next',
      others.find(p => world.places[p.id]),
    );
  }
  /** What became of the request changed: so did where it goes. */
  follow() {
    const { place } = this.world;
    if (place && this.next?.isConnected) this.next.replaceWith((this.next = this.#next(place)));
  }

  #places() {
    const { world } = this;
    const one = place =>
      h(
        'li',
        {},
        h(
          'button',
          { type: 'button', onclick: () => world.visit(place) },
          h('i', {}, place.n),
          t(`${place.id}.name`),
          !world.places[place.id] && h('small', {}, t('soon')),
        ),
      );
    return h('ul', { class: 'places' }, PLACES.map(one));
  }

  /* ---------- dialogs ---------- */

  /** Open a dialog. `fill(body, close)` writes what it holds. */
  dialog(title, fill) {
    const body = h('div', { class: 'stack' });
    const close = () => dialog.close();
    const dialog = h(
      'dialog',
      { 'aria-label': title, onclose: () => dialog.remove(), onclick: e => e.target === dialog && close() },
      h(
        'header',
        {},
        h('h2', {}, title),
        h('button', { type: 'button', 'aria-label': t('close'), onclick: close }, icon('close')),
      ),
      body,
    );
    document.body.append(dialog);
    fill(body, close);
    dialog.showModal();
    this.world.sound.play('page');
    return dialog;
  }

  /** The form of the request. `done` is called once it is read. */
  requestForm(button, done) {
    const { world } = this;
    const { method, hostname, path } = world.request;
    const problem = h('p', { class: 'say bad', role: 'alert', hidden: true });
    const pick = h(
      'select',
      { class: 'code', 'aria-label': t('method') },
      METHODS.map(m => h('option', { selected: m === method }, m)),
    );
    const typed = h('input', {
      class: 'code',
      type: 'text',
      inputMode: 'url',
      autocapitalize: 'off',
      autocomplete: 'off',
      spellcheck: false,
      'aria-label': t('address'),
      value: world.typed ?? `https://${hostname}${path}`,
    });
    const submit = event => {
      event.preventDefault();
      const { request, error } = readRequest(pick.value, typed.value);
      problem.hidden = !error;
      if (error) return void problem.replaceChildren(...rich(t(error)));
      typed.blur();
      world.typed = typed.value.trim();
      world.setRequest(request);
      done();
    };
    return h(
      'form',
      { onsubmit: submit, class: 'stack', style: 'display:grid;gap:10px' },
      h('div', { class: 'row' }, h('div', { class: 'slim' }, pick), typed),
      problem,
      h('button', { class: 'go', type: 'submit' }, button),
    );
  }

  request() {
    this.dialog(t('yourRequest'), (body, close) => {
      const { world } = this;
      const place = world.place && world.places[world.place.id];
      body.append(
        h('p', { class: 'text' }, t('gate.requestText')),
        this.requestForm(t('rules.try'), () => {
          close();
          // Where the request is followed, it leaves at once.
          if (place?.follow) place.follow();
          else world.visit(PLACES[2], () => world.places.rules.follow());
        }),
      );
    });
  }

  features(place) {
    const { world } = this;
    const list = world.features(place.id);
    this.dialog(t(`${place.id}.name`), body => {
      const items = h('ul', { class: 'features' });
      const fill = words => {
        const wanted = words.toLowerCase().split(/\s+/).filter(Boolean);
        const kept = list.filter(f => {
          const text = `${f[language()].n} ${f[language()].w} ${f[language()].k ?? f.k}`.toLowerCase();
          return wanted.every(w => text.includes(w));
        });
        items.replaceChildren(...kept.map(feature));
        if (!kept.length) items.append(h('li', {}, t('feature.none')));
      };
      if (list.length > 12)
        body.append(
          h('input', {
            type: 'search',
            placeholder: t('feature.filter'),
            'aria-label': t('feature.filter'),
            oninput: e => fill(e.target.value),
          }),
        );
      body.append(items);
      fill('');
    });
  }

  /* ---------- over the picture ---------- */

  /** Put `node` at a point of the garden. Returns its place in pixels, or null
   *  where it is not in the picture. */
  #project(point, { camera, width, height }) {
    at.set(...point).applyMatrix4(camera.matrixWorldInverse);
    const depth = -at.z;
    at.applyMatrix4(camera.projectionMatrix);
    if (depth < 0.5 || Math.abs(at.x) > 1.1 || Math.abs(at.y) > 1.1) return null;
    return { x: ((at.x + 1) / 2) * width, y: ((1 - at.y) / 2) * height, depth };
  }

  /** The names of the places, those that have the room for it. */
  drawSigns(view) {
    const { world } = this;
    const small = view.width < 860;
    const most = world.map ? PLACES.length : small ? 4 : 7;
    const bottom = view.height * (1 - this.covered.bottom) - 26;
    document.body.classList.toggle('map', world.map);
    const taken = [];
    const wanted = PLACES.map(place => {
      const [x, z] = place.map;
      const spot = this.#project(world.map ? [x, 0, z] : place.sign, view);
      return { place, spot, sign: this.signs.get(place) };
    }).sort((a, b) => (a.spot?.depth ?? 1e9) - (b.spot?.depth ?? 1e9));
    for (const { place, spot, sign } of wanted) {
      let shown = spot && taken.length < most && spot.y < bottom && spot.y > 60;
      if (shown && !world.map) shown = place !== world.place && spot.depth > 5 && spot.depth < 62 && !world.busy;
      if (shown) {
        // The width does not change while the text stays: measured once.
        const key = `${language()}${world.map}`;
        if (sign.dataset.key !== key) {
          sign.dataset.key = key;
          sign.hidden = false;
          sign.dataset.width = sign.offsetWidth;
        }
        const w = +sign.dataset.width;
        const x = clamp(spot.x - w / 2, 8, view.width - w - 8);
        const y = spot.y - 22;
        const box = [x, y, x + w, y + 44];
        shown = world.map || !taken.some(o => box[0] < o[2] + 6 && box[2] > o[0] - 6 && box[1] < o[3] + 4 && box[3] > o[1] - 4);
        if (shown) {
          taken.push(box);
          sign.style.transform = `translate(${x.toFixed(1)}px,${y.toFixed(1)}px)`;
          sign.classList.toggle('here', place === world.place);
        }
      }
      if (sign.hidden === !!shown) sign.hidden = !shown;
    }
  }

  drawLabels(garden, view) {
    // The labels of what is no longer in the garden go with it.
    for (const [label, node] of this.labels)
      if (!garden.shared.labels.includes(label)) {
        node.remove();
        this.labels.delete(label);
      }
    const taken = [];
    for (const label of garden.shared.labels) {
      let node = this.labels.get(label);
      let into = label.into;
      let shown = label.shown > 0.01 && !this.world.map;
      while (shown && into) {
        shown = into.visible;
        into = into.parent;
      }
      const spot = shown && this.#project([label.at.x, label.at.y, label.at.z], view);
      if (!spot || spot.y > view.height * (1 - this.covered.bottom)) {
        if (node) node.hidden = true;
        continue;
      }
      if (!node) {
        node = h('div', { class: `label${label.code ? ' code' : ''}` }, h('b', {}), h('small', {}));
        this.labels.set(label, node);
        $('labels').append(node);
      }
      node.hidden = false;
      const [title, text] = node.children;
      if (title.textContent !== label.title || text.textContent !== label.text) {
        [title.textContent, text.textContent] = [label.title, label.text];
        [node.dataset.width, node.dataset.height] = [node.offsetWidth, node.offsetHeight];
      }
      const [w, tall] = [+node.dataset.width, +node.dataset.height];
      const x = spot.x - w * { left: 1, right: 0, mid: 0.5 }[label.side];
      let y = spot.y - tall / 2;
      // Two names that would cover each other: the second one goes above.
      const under = () => taken.find(o => x < o.x + o.w + 6 && x + w + 6 > o.x && y < o.y + o.tall && y + tall > o.y);
      for (let other = under(), tries = 0; other && tries < 4; other = under(), tries++) y = other.y - tall;
      taken.push({ x, y, w, tall });
      node.style.opacity = label.shown;
      node.style.transform = `translate(${x.toFixed(1)}px,${y.toFixed(1)}px)`;
    }
  }
}

/** The licence, the code and who publishes the site. */
const about = () => {
  const link = (href, text) => h('a', { href }, t(text));
  return h(
    'p',
    { class: 'text' },
    `${t('about')} `,
    link('https://github.com/sozu-proxy/sozu', 'source'),
    '. ',
    link('https://www.sozu.io/legal-notice/', 'legal'),
    '.',
  );
};

/** One line of the inventory. */
export function feature(f) {
  const { n, w, k = f.k } = f[language()];
  const mark = { coming: 'feature.coming', dev: 'feature.next', cargo: 'feature.build' }[f.st];
  return h(
    'li',
    { class: f.st === 'coming' ? 'coming' : '' },
    h('h3', {}, n, mark && h('em', {}, t(mark))),
    h('p', {}, w),
    k && h('code', {}, k),
    f.u && h('a', { href: f.u, target: '_blank', rel: 'noopener' }, t('feature.issue')),
  );
}

/** The page of a browser without WebGL: the places and what each one does. */
export function flatPage(features) {
  document.documentElement.classList.add('flat');
  $('flat')?.remove();
  const section = ({ id, n }) =>
    h(
      'section',
      { id: `flat-${id}` },
      h('h2', {}, `${n}. ${t(`${id}.name`)}`),
      h('p', {}, ...rich(t(`${id}.lead`))),
      h(
        'details',
        {},
        h('summary', {}, t('features', { n: features(id).length })),
        h('ul', { class: 'features' }, features(id).map(feature)),
      ),
    );
  document.body.append(
    h('main', { id: 'flat' }, h('h1', {}, t('title')), h('p', {}, t('noWebgl')), PLACES.map(section), about()),
  );
}
