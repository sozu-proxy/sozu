// The pavilion: what Sōzu says of what it does. The line it wrote for the
// request of the visitor, the panes of `sozu top`, and the thread of a trace.
import { V, clamp } from '../kit.js';
import { check, choice, h, rich, steps, tabs } from '../dom.js';
import { CLIENT, FIELDS, follow, line } from '../journal.js';
import { t } from '../text.js';
import { grid, rowsOf } from '../type.js';
import { pavilion } from './land.js';

const AT = V(27.2, 3, 0.9);
const TURN = -1.224; // the board looks at the path
const FACE = V(Math.sin(TURN), 0, Math.cos(TURN));
const RIGHT = V(Math.cos(TURN), 0, -Math.sin(TURN));
const BOARD = { w: 5.3, h: 4.15, px: 1200 };
/** The columns and the rows of a text on the board, and those of a terminal. */
const TEXT = [38, 14];
const TERMINAL = [50, 20];
const MARGIN = 0.02;

export const PANES = ['overview', 'clusters', 'backends', 'listeners', 'certs', 'h2', 'events'];
const FRAME = 0.5; // seconds between two pictures of the recording

const seenFrom = (far, up) => ({
  position: AT.clone().addScaledVector(FACE, far).setY(up),
  direction: FACE.clone()
    .negate()
    .setY((AT.y - up) / far)
    .normalize(),
  fov: 50,
});
const WIDE = seenFrom(6.9, 2.7);
const TALL = seenFrom(9.8, 2.7);

const INKS = {
  ...Object.fromEntries(FIELDS.map(field => [field, ['#a9c6bb']])),
  request: ['#eef3ec'],
  picked: ['#0a2a31', '#eef3ec'],
  // The trace, and what goes with it.
  plain: ['#a9c6bb'],
  mute: ['#5f8d82'],
  id: ['#eef3ec', 'rgba(207,238,221,.3)'],
  span: ['#0a2a31', '#74dfe6'],
  parent: ['#eef3ec', 'rgba(79,174,147,.5)'],
};

/** The size of a cell, for so many columns and rows. */
const cell = (W, H, [columns, rows]) => ({
  left: W * MARGIN,
  top: H * MARGIN,
  wide: (W * (1 - 2 * MARGIN)) / columns,
  line: (H * (1 - 2 * MARGIN)) / rows,
});

export class Pavilion {
  constructor(k, world, ui) {
    Object.assign(this, { world, ui, tab: 'line', time: 0, field: null, pane: 'overview', since: 0, traced: true, seed: 1 });
    pavilion(k, AT.x, AT.z, 1.72, TURN);
    for (const side of [-1, 1]) {
      const at = AT.clone()
        .addScaledVector(RIGHT, side * 5)
        .addScaledVector(FACE, 1.6);
      k.lantern(at.x, at.z, { s: 0.9, on: 0.9 });
    }
    this.board = k.board({
      ...BOARD,
      at: AT.toArray(),
      rot: [0, TURN, 0],
      draw: (g, W, H, state) => this.#draw(g, W, H, state),
      background: 'rgba(4,24,30,.93)',
    });
    this.board.show({});
    this.drop = AT.clone();
    fetch('data/top.json')
      .then(r => r.json())
      .then(top => (this.top = top))
      .catch(() => {}); // The board stays empty, and the rest works.
  }

  enter() {
    this.field = null;
    this.since = this.time;
    if (!this.world.still) this.world.sound.play('page');
  }
  play() {
    this.#open('line');
  }
  get intro() {
    return this.tab === 'line' && !this.field;
  }
  pose() {
    return this.world.tall > 0.5 ? TALL : WIDE;
  }

  /* ---------- what the board shows ---------- */

  #draw(g, W, H, { pane, frame, rows, picked, shown }) {
    if (pane) {
      const { inks, rows: all, screens } = this.top;
      const page = grid(g, cell(W, H, TERMINAL));
      screens[pane][frame].forEach((n, row) => {
        let column = 0;
        for (const [ink, text] of all[n]) {
          page.put(text, column, row, ...inks[ink]);
          column += text.length;
        }
      });
    }
    if (!rows) return;
    const page = grid(g, cell(W, H, TEXT));
    let left = shown;
    rows.forEach((row, i) => {
      for (const [kind, text, column] of row) {
        page.put(text.slice(0, Math.max(0, left)), column, i + this.#top(rows), ...INKS[kind === picked ? 'picked' : kind]);
        left -= text.length;
      }
    });
  }
  #top(rows) {
    return Math.max(0, (TEXT[1] - rows.length) / 2);
  }

  #rows() {
    const { world, tab } = this;
    if (tab === 'line')
      return rowsOf(
        line(world).map(([field, text]) => [field ?? 'plain', text]),
        TEXT[0],
      );
    const { trace, span, parent } = this.#trace();
    const header = (id, by) => [
      ['plain', 'traceparent: 00-'],
      ['id', trace],
      ['plain', '-'],
      [by, id],
      ['plain', '-01'],
    ];
    return rowsOf(
      [
        ['mute', `${t('pavilion.fromClient')}\n`],
        ...(parent ? header(parent, 'parent') : [['plain', t('pavilion.noTrace')]]),
        ['mute', `\n\n${t('pavilion.toBackend')}\n`],
        ...header(span, 'span'),
        ['mute', `\n\n${t('pavilion.inLine')}\n`],
        ['id', trace],
        ['plain', ' '],
        ['span', span],
        ['plain', ' '],
        [parent ? 'parent' : 'plain', parent ?? '-'],
      ],
      TEXT[0],
    );
  }
  #trace() {
    let n = this.seed * 7919;
    const draw = () => ((n = (n * 48271) % 2147483647) % 9973) / 9973;
    return follow(this.traced ? CLIENT : null, draw);
  }

  /** The point of the garden at a column and a row of a text on the board. */
  #spot(column, row) {
    const { left, top, wide, line: tall } = cell(1, BOARD.h / BOARD.w, TEXT);
    const x = (left + column * wide - 0.5) * BOARD.w;
    const y = BOARD.h / 2 - (top + (row + 0.5) * tall) * BOARD.w;
    return AT.clone()
      .addScaledVector(RIGHT, x)
      .setY(AT.y + y)
      .addScaledVector(FACE, 0.12);
  }

  /* ---------- the drop ---------- */

  /** It stays beside what the visitor reads. */
  lead() {
    if (this.world.moving) return null;
    let [column, row] = [-0.6, TEXT[1] + 0.3];
    if (this.tab === 'line' && this.field && this.rows) {
      const at = this.rows.findIndex(r => r.some(([field]) => field === this.field));
      if (at >= 0) row = at + this.#top(this.rows);
    }
    return this.drop.lerp(this.#spot(column, row), 0.12).clone();
  }

  /* ---------- each frame ---------- */

  update(time) {
    this.time = time;
    const { world, tab, top } = this;
    const here = world.place?.id === 'pavilion';
    if (tab === 'top' || !here) {
      if (!top) return;
      const frames = top.screens[this.pane].length;
      const frame = here && !world.still ? Math.floor((time - this.since) / FRAME) % frames : 0;
      return void this.board.show({ pane: this.pane, frame });
    }
    this.rows = this.#rows();
    const length = this.rows.flat().reduce((sum, [, text]) => sum + text.length, 0);
    const shown = world.still ? length : clamp(Math.round((time - this.since) * 300), 0, length);
    this.board.show({ rows: this.rows, picked: this.field, shown });
  }

  /** A field of the line, or the next pane: touch them on the board. */
  touch(eye, ray) {
    const far = AT.clone().sub(eye).dot(FACE) / ray.dot(FACE);
    const p = eye.clone().addScaledVector(ray, far).sub(AT);
    const [x, y] = [p.dot(RIGHT) / BOARD.w + 0.5, 0.5 - p.y / BOARD.h];
    if (far < 0 || Math.abs(x - 0.5) > 0.5 || Math.abs(y - 0.5) > 0.5) return false;
    if (this.tab === 'top') this.#pane(PANES[(PANES.indexOf(this.pane) + 1) % PANES.length]);
    if (this.tab !== 'line' || !this.rows) return true;
    const column = ((x - MARGIN) / (1 - 2 * MARGIN)) * TEXT[0];
    const row = Math.floor(((y - MARGIN) / (1 - 2 * MARGIN)) * TEXT[1] - this.#top(this.rows));
    // The nearest field of the row that was touched.
    const away = ([, text, from]) => Math.max(from - column, column - from - text.length, 0);
    const fields = (this.rows[clamp(row, 0, this.rows.length - 1)] ?? []).filter(([field]) => FIELDS.includes(field));
    if (fields.length) this.#pick(fields.reduce((a, b) => (away(a) <= away(b) ? a : b))[0]);
    return true;
  }

  /* ---------- the panel ---------- */

  #open(tab) {
    this.tab = tab;
    this.field = null;
    this.since = this.time;
    this.world.sound.play('page');
    this.ui.panel();
  }
  #pick(field) {
    this.field = field;
    this.world.sound.play('tok');
    this.ui.panel();
  }
  #pane(pane) {
    this.pane = pane;
    this.since = this.time;
    this.world.sound.play('tok');
    this.ui.panel();
  }

  panel(el) {
    el.append(
      tabs(
        ['line', 'top', 'trace'].map(id => [id, t(`pavilion.${id}`)]),
        this.tab,
        tab => this.#open(tab),
      ),
      ...{ line: () => this.#line(), top: () => this.#dashboard(), trace: () => this.#thread() }[this.tab](),
    );
  }

  #line() {
    const { field, world } = this;
    const { status = 200 } = world.answer ?? {};
    const next = FIELDS[(FIELDS.indexOf(field) + 1) % FIELDS.length];
    const why = status !== 200 && ({ 444: 'silent', 503: 'failed' }[status] ?? 'refused');
    return [
      h('p', { class: 'say', role: 'status' }, ...rich(t(field ? `pavilion.says.${field}` : 'pavilion.lineText'))),
      h(
        'div',
        { class: 'row' },
        choice(
          t('pavilion.fields'),
          [...(field ? [] : [[null, '…']]), ...FIELDS.map(f => [f, t(`pavilion.field.${f}`)])],
          field,
          f => f && this.#pick(f),
        ),
        h(
          'button',
          { class: 'go', type: 'button', onclick: () => this.#pick(next) },
          t(field ? 'pavilion.nextField' : 'pavilion.read'),
        ),
      ),
      ...(why ? [h('p', { class: 'text' }, ...rich(t(`pavilion.${why}`)))] : []),
      h('p', { class: 'text' }, t('pavilion.examples')),
    ];
  }

  #dashboard() {
    const { pane } = this;
    return [
      steps(
        t('pavilion.panes'),
        PANES.map((id, i) => [id, i + 1]),
        pane,
        id => this.#pane(id),
      ),
      h(
        'p',
        { class: 'say', role: 'status' },
        h('b', { class: 'code' }, pane.toUpperCase()),
        ' ',
        ...rich(t(`pavilion.pane.${pane}`)),
      ),
      h('p', { class: 'text' }, ...rich(t('pavilion.topText'))),
    ];
  }

  #thread() {
    return [
      h('p', { class: 'say', role: 'status' }, ...rich(t(this.traced ? 'pavilion.kept' : 'pavilion.started'))),
      check(t('pavilion.traced'), this.traced, on => {
        this.traced = on;
        this.#open('trace');
      }),
      h(
        'button',
        {
          class: 'go',
          type: 'button',
          onclick: () => {
            this.seed++;
            this.#open('trace');
          },
        },
        t('pavilion.another'),
      ),
      h('p', { class: 'text' }, ...rich(t('pavilion.traceText'))),
    ];
  }
}
