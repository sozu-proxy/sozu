// Small helpers to write the page.

/** `h('button', { class: 'go', onclick }, 'Enter')` */
export function h(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (value === undefined || value === null || value === false) continue;
    if (name.startsWith('on')) node.addEventListener(name.slice(2), value);
    else if (name in node && name !== 'list' && name !== 'form') node[name] = value;
    else node.setAttribute(name, value === true ? '' : value);
  }
  if (props.class) node.className = props.class;
  node.append(...children.flat().filter(c => c !== null && c !== undefined && c !== false));
  return node;
}

/** A text whose words between backquotes are code. */
export const rich = text => text.split('`').map((part, i) => (i % 2 ? h('code', {}, part) : part));

/** A command, whose words are never cut where a line ends. */
export const shell = line =>
  h(
    'pre',
    { class: 'sent' },
    line.split(' ').flatMap((word, i) => [i ? ' ' : '', h('span', {}, word)]),
  );

/** Tabs. `names` holds `[id, text]`. */
export const tabs = (names, current, open) =>
  h(
    'div',
    { class: 'tabs', role: 'tablist' },
    names.map(([id, text]) =>
      h('button', { type: 'button', role: 'tab', 'aria-selected': String(id === current), onclick: () => open(id) }, text),
    ),
  );

/** Buttons side by side, one of them held down. `names` holds `[id, text]`. */
export const steps = (label, names, current, press) =>
  h(
    'div',
    { class: 'steps', role: 'group', 'aria-label': label },
    names.map(([id, text]) =>
      h('button', { type: 'button', 'aria-pressed': String(id === current), onclick: () => press(id) }, text),
    ),
  );

/** A list under its name. `values` holds `[value, text]`. */
export const choice = (name, values, current, change, props = {}) =>
  h(
    'label',
    { class: 'field' },
    h('span', {}, ...rich(name)),
    h(
      'select',
      { ...props, onchange: e => change(values[e.target.selectedIndex][0]) },
      values.map(([value, text]) => h('option', { selected: value === current }, text)),
    ),
  );

/** A box to tick. */
export const check = (text, checked, change) =>
  h(
    'label',
    { class: 'check' },
    h('input', { type: 'checkbox', checked, onchange: e => change(e.target.checked) }),
    h('span', {}, ...rich(text)),
  );

/** How full something is. `set(value, most)` writes it. */
export function meter(name) {
  const [value, bar] = [h('b', {}), h('i', {})];
  return Object.assign(h('div', { class: 'meter' }, h('span', {}, ...rich(name)), value, bar), {
    set(text, part, full = false) {
      value.textContent = text;
      bar.style.setProperty('--v', part);
      this.classList.toggle('full', full);
    },
  });
}

const PATHS = {
  map: 'M9 4 3.5 6v14L9 18l6 2 5.5-2V4L15 6 9 4Zm0 0v14m6-12v14',
  sound: 'M4 9.5v5h3.5L12 18V6L7.5 9.5H4Zm11.5-1a5 5 0 0 1 0 7m2.5-9.5a9 9 0 0 1 0 12',
  mute: 'M4 9.5v5h3.5L12 18V6L7.5 9.5H4Zm11.5 0 5 5m0-5-5 5',
  close: 'm6 6 12 12M18 6 6 18',
  down: 'm6 9.5 6 6 6-6',
  up: 'm6 14.5 6-6 6 6',
};
export function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  path.setAttribute('d', PATHS[name]);
  svg.append(path);
  return svg;
}
