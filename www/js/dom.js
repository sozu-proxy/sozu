// Three small helpers to write the page.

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
