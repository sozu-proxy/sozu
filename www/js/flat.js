// The garden as a page of text: for a browser without WebGL, for a screen
// reader, and for whoever asks for it with `?flat`.
import { h, rich } from './dom.js';
import { feature, find } from './features.js';
import { PLACES } from './places/land.js';
import { language, t } from './text.js';

/** The places whose first sentence invites to touch the garden: they have another one here. */
const ALONE = ['gate', 'rules', 'lanterns', 'pavilion', 'workshop', 'moon', 'tomorrow'];

/** The licence, the code and who publishes the site. */
export const about = () => {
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

/** The button that goes to the other language. */
export const otherLanguage = (onclick, more = {}) =>
  h('button', { type: 'button', lang: language() === 'fr' ? 'en' : 'fr', onclick, ...more }, t('language'));

export function closeFlat() {
  document.documentElement.classList.remove('flat');
  document.getElementById('flat')?.remove();
}

/**
 * Write the page, or write it again in the other language. `features(id)` gives
 * the lines of a place, and `back()` shows the garden again. Without it, `asked`
 * tells a visitor who chose this page from one whose browser cannot draw the
 * garden.
 */
export function flatPage({ features, back, asked, switchLanguage }) {
  closeFlat();
  document.documentElement.classList.add('flat');
  // The hill only shows the others from above.
  const sections = PLACES.filter(({ id }) => id !== 'hill').map(({ id, n }) => {
    const list = h('ul', { class: 'features' });
    const count = h('summary', {});
    const all = h('details', {}, count, list);
    const node = h(
      'section',
      { id, tabindex: -1 },
      h('h2', {}, `${n}. ${t(`${id}.name`)}`),
      h('p', {}, ...rich(t(ALONE.includes(id) ? `flat.${id}` : `${id}.lead`))),
      all,
    );
    const show = words => {
      const found = find(features(id), words);
      list.replaceChildren(...found.map(feature));
      count.textContent = t(found.length === 1 ? 'feature.one' : 'features', { n: found.length });
      all.open = !!words;
      node.hidden = !found.length;
      return found.length;
    };
    return { id, node, show };
  });
  const said = h('p', { class: 'text', role: 'status' });
  const search = words => {
    const n = sections.reduce((sum, { show }) => sum + show(words), 0);
    said.textContent = !words ? '' : n ? t('hill.found', { n }) : t('feature.none');
  };
  search('');
  const title = h('h1', { tabindex: -1 }, t('title'));
  document.body.append(
    h(
      'main',
      { id: 'flat' },
      title,
      h('p', {}, t(back || asked ? 'flat.asked' : 'flat.cannot')),
      h(
        'div',
        { class: 'row' },
        back
          ? h('button', { class: 'line', type: 'button', onclick: back }, t('flat.garden'))
          : asked && h('a', { class: 'line', href: './' }, t('flat.garden')),
        otherLanguage(switchLanguage, { class: 'line' }),
      ),
      h(
        'nav',
        { 'aria-label': t('map') },
        h(
          'ol',
          {},
          sections.map(({ id }) => h('li', {}, h('a', { href: `#${id}` }, t(`${id}.name`)), h('small', {}, t(`${id}.sign`)))),
        ),
      ),
      h('input', {
        type: 'search',
        placeholder: t('hill.search'),
        'aria-label': t('hill.search'),
        oninput: e => search(e.target.value.trim()),
      }),
      said,
      sections.map(({ node }) => node),
      about(),
    ),
  );
  // A screen reader starts at the title, or at the place of the address.
  const here = document.getElementById(location.hash.slice(1));
  here?.scrollIntoView();
  (here ?? title).focus({ preventScroll: true });
}
