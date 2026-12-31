// The hill: the whole garden from above, a star for each feature over the
// place that shows it, and a search that leads to all of them.
import { V, ease, hash, lerp, ss } from '../kit.js';
import { h, meter, rich } from '../dom.js';
import { feature, find } from '../features.js';
import { number, t } from '../text.js';
import { PLACES } from './land.js';

const TOP = V(20, 0, 29);
const MOST = 12; // results on the page
const [DARK, LIT, FOUND] = [0.75, 2.2, 4]; // sizes of a star, from the hill
const CLOSE = 0.12; // and how much of it is left for the one who walks below
// The furthest place first: it is at the top of the picture, where a name has the least room.
const shown = PLACES.filter(place => place.id !== 'hill').sort((a, b) => a.map[1] - b.map[1]);

const look = (position, target) => ({ position, direction: target.clone().sub(position).normalize(), fov: 50, clear: true });
const VIEWS = [look(V(8, 46, 66), V(-4, 0, -8)), look(V(3, 92, 70), V(-1, 0, -5))];

export class Hill {
  constructor(k, world, ui) {
    Object.assign(this, { k, world, ui, seen: 0, words: '', found: new Set() });
    k.stone(TOP.x, TOP.z, 4.6, { seed: 8, flat: 0.5, step: 0.11 });
    this.labels = shown.map(({ map: [x, z] }) => k.label({ at: V(x, 3, z) }));
  }

  /** Once the inventory is there: a star for each of its lines. */
  #sow() {
    const list = this.world.features('hill');
    if (!list.length) return;
    this.list = list;
    const count = {};
    const places = new Map(PLACES.map(place => [place.id, place]));
    this.spots = list.map((f, i) => {
      const [x, z] = places.get(f.p).map;
      const n = (count[f.p] = (count[f.p] ?? 0) + 1);
      const [turn, r] = [n * 2.4, 1.1 + 0.55 * Math.sqrt(n)];
      return V(x + Math.cos(turn) * r, 7 + 5 * hash(i, 3), z + Math.sin(turn) * r);
    });
    this.counts = shown.map(({ id }) => count[id] ?? 0);
    this.stars = this.k.points(list.length, i => [...this.spots[i].toArray(), DARK], { size: 1, op: 0.95, color: '#cfeedd' });
    this.sizes = list.map(() => DARK);
  }

  leave() {
    this.found.clear();
    this.words = '';
  }
  get intro() {
    return true;
  }
  pose() {
    return VIEWS[this.world.tall > 0.5 ? 1 : 0];
  }
  lead() {
    return null;
  }

  update(time, dt) {
    const { world } = this;
    if (!this.stars) this.#sow();
    if (!this.stars) return;
    const here = world.place?.id === 'hill' && !world.moving;
    this.seen = ease(this.seen, here ? 1 : 0, dt, 0.3);
    this.list.forEach((f, i) => {
      const want = this.found.has(f) ? FOUND + 0.5 * Math.sin(time * 4 + i) : world.discovered.has(f) ? LIT : DARK;
      this.sizes[i] = Math.abs(this.sizes[i] - want) < 0.01 ? want : ease(this.sizes[i], want, dt, 0.2);
      this.stars.size(i, this.sizes[i] * lerp(CLOSE, 1, this.seen));
    });
    if (this.seen > 0.01) {
      const read = {};
      for (const f of world.discovered) read[f.p] = (read[f.p] ?? 0) + 1;
      this.labels.forEach((label, i) => {
        const { id } = shown[i];
        label.say(t(`${id}.name`), `${read[id] ?? 0} / ${this.counts[i]}`);
      });
    }
    for (const label of this.labels) label.show(ss(this.seen, 0.6, 1));
  }

  /** Touch a place, and go there. */
  touch(eye, ray) {
    if (ray.y >= -0.01) return false;
    const ground = eye.clone().addScaledVector(ray, -eye.y / ray.y);
    const far = ({ map: [x, z] }) => Math.hypot(x - ground.x, z - ground.z);
    const near = shown.reduce((a, b) => (far(a) < far(b) ? a : b));
    if (far(near) > 9) return false;
    this.world.visit(near);
    return true;
  }

  /* ---------- the panel ---------- */

  panel(el) {
    const { world } = this;
    const all = world.features('hill');
    const lit = meter(t('hill.lit'));
    const results = h('ul', { class: 'features' });
    const said = h('p', { class: 'text', role: 'status' });
    const count = () =>
      lit.set(`${number(world.discovered.size)} / ${number(all.length)}`, world.discovered.size / (all.length || 1));
    const fill = words => {
      this.words = words;
      this.found = new Set(words.trim() ? find(all, words) : []);
      const list = [...this.found].slice(0, MOST);
      results.replaceChildren(
        ...list.map(f => {
          const line = feature(f);
          line.append(
            h(
              'button',
              {
                type: 'button',
                class: 'line',
                onclick: () => {
                  world.discover([f]);
                  world.visit(PLACES.find(place => place.id === f.p));
                },
              },
              t('hill.go', { place: t(`${f.p}.name`) }),
            ),
          );
          return line;
        }),
      );
      said.replaceChildren(
        ...rich(
          !words.trim()
            ? t('hill.text')
            : !this.found.size
              ? t('feature.none')
              : t(this.found.size > MOST ? 'hill.some' : 'hill.found', { n: number(this.found.size), most: MOST }),
        ),
      );
    };
    el.append(
      h('input', {
        type: 'search',
        value: this.words,
        placeholder: t('hill.search'),
        'aria-label': t('hill.search'),
        oninput: e => fill(e.target.value),
        // A result is read once the visitor stops typing.
        onchange: () => {
          if (this.found.size <= MOST) world.discover([...this.found]);
          count();
        },
      }),
      lit,
      said,
      results,
    );
    count();
    fill(this.words);
  }
}
