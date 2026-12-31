// The lines of the inventory: how one is written, and how to find some.
import { h } from './dom.js';
import { language, t } from './text.js';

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

/** The lines that hold every word of `words`, in the language of the page. */
export function find(list, words) {
  const wanted = words.toLowerCase().split(/\s+/).filter(Boolean);
  return list.filter(f => {
    const { n, w, k = f.k } = f[language()];
    const text = `${n} ${w} ${k}`.toLowerCase();
    return wanted.every(word => text.includes(word));
  });
}
