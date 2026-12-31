// The search of the hill, over the real inventory.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { find } from '../js/features.js';

const inventory = JSON.parse(readFileSync(new URL('../data/inventory.json', import.meta.url), 'utf8'));

test('a search holds every word, in any case and any order', () => {
  const one = find(inventory, 'maglev');
  assert.ok(one.length > 0 && one.length < 12);
  assert.deepEqual(find(inventory, '  MAGLEV '), one);
  const two = find(inventory, 'udp maglev');
  assert.ok(two.length > 0 && two.length < one.length);
  assert.deepEqual(find(inventory, 'maglev udp'), two);
  assert.ok(two.every(f => one.includes(f)));
});

test('a search with nothing in it finds everything, one without an answer nothing', () => {
  assert.equal(find(inventory, ' ').length, inventory.length);
  assert.deepEqual(find(inventory, 'maglev xyzzy'), []);
});
