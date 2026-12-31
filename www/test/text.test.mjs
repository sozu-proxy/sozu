// What the site says: the same texts in both languages, and an inventory whose
// keys and commands exist in the code of Sōzu.
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { TEXTS } from '../js/text.js';

const www = fileURLToPath(new URL('..', import.meta.url));
const read = path => readFileSync(join(www, path), 'utf8');
const scripts = readdirSync(join(www, 'js'), { recursive: true }).filter(f => f.endsWith('.js'));
const inventory = JSON.parse(read('data/inventory.json'));

test('each text is in French and in English, with the same blanks to fill', () => {
  const [fr, en] = [TEXTS.fr, TEXTS.en];
  assert.deepEqual(Object.keys(fr), Object.keys(en));
  const blanks = text => (String(text).match(/\{\w+\}/g) ?? []).sort();
  for (const key of Object.keys(fr)) {
    assert.deepEqual(blanks(fr[key]), blanks(en[key]), key);
    assert.equal(String(fr[key]).split('`').length % 2, 1, `${key}: an odd backquote`);
  }
});

test('the scripts ask only for texts that exist', () => {
  for (const file of scripts)
    for (const [, key] of read(join('js', file)).matchAll(/\bt\('([\w.]+)'/g)) assert.ok(key in TEXTS.fr, `${file}: ${key}`);
});

test('the sentences keep the voice of the garden', () => {
  const said = [
    ...Object.entries(TEXTS.fr),
    ...Object.entries(TEXTS.en),
    ...inventory.flatMap(f => [
      [f.fr.n, f.fr.w],
      [f.en.n, f.en.w],
    ]),
  ];
  for (const [key, text] of said)
    assert.doesNotMatch(String(text), /[—→]|\w'\w/, `${key}: a long dash, an arrow or a straight apostrophe`);
});

test('each line of the inventory is whole', () => {
  const places = [...read('js/places/land.js').matchAll(/\bid: '(\w+)',\s*sign:/g)].map(([, id]) => id);
  assert.equal(places.length, 13);
  for (const f of inventory) {
    assert.ok(places.includes(f.p), `${f.en.n}: no place ${f.p}`);
    assert.ok(['', 'config', 'cargo', 'dev', 'coming'].includes(f.st), `${f.en.n}: ${f.st}`);
    for (const lang of ['fr', 'en']) assert.ok(f[lang].n && f[lang].w, f.en.n);
  }
});

/** The files of the repository whose name ends with one of `ends`. */
function* sources(folder, ends) {
  for (const entry of readdirSync(folder, { withFileTypes: true })) {
    if (entry.name === 'target' || entry.name === 'node_modules') continue;
    const path = join(folder, entry.name);
    if (entry.isDirectory()) yield* sources(path, ends);
    else if (ends.some(end => entry.name.endsWith(end))) yield readFileSync(path, 'utf8');
  }
}

test('each key and each command of the inventory is in the code of Sōzu', () => {
  const root = join(www, '..');
  const ends = ['.rs', '.proto', '.toml', '.service', '.spec', '.yml', '.py'];
  const code = [...sources(join(root, 'crates'), ends), ...sources(join(root, 'os-build'), ends)];
  const github = ['.github/workflows', '.github/scripts'].flatMap(f => [...sources(join(root, f), ends)]);
  const docker = readFileSync(join(root, 'Dockerfile'), 'utf8');
  // Each word once, one per line: a key can be a part of a longer name.
  const words = [...new Set([...code, ...github, docker].join('\n').match(/\w+(?:-\w+)*/g))].join('\n');
  // What the code builds piece by piece, or what belongs to another program.
  const built = new Set(['bucket_000', 'bucket_255', 'build-arg']);
  const missing = [];
  for (const f of inventory) {
    if (f.st === 'coming' || /gateway/i.test(f.en.n)) continue; // not in this repository
    // The words made of several parts: max_connections, health-check. Rust
    // spells some of the options of the command line another way.
    // The French line has its own when it holds words to translate.
    for (const word of `${f.k} ${f.fr.k ?? ''}`.match(/[A-Za-z]\w*(?:-\w+)*/g) ?? []) {
      if (!/[_-]/.test(word) || built.has(word)) continue;
      const pascal = word.replaceAll(/(?:^|-)(\w)/g, (_, c) => c.toUpperCase());
      if (![word, word.replaceAll('-', '_'), pascal].some(w => words.includes(w))) missing.push(`${word} (${f.en.n})`);
    }
  }
  assert.deepEqual(missing, []);
});
