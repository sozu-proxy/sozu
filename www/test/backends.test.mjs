// What surrounds the choice of a backend: tries, and backends put aside.
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { test } from 'node:test';
import { Backends } from '../js/backends.js';
import { open } from '../js/sozu.js';

await open(await readFile(process.env.GARDEN_WASM ?? new URL('../lib/garden.wasm', import.meta.url)));
const three = more => new Backends({ weights: [100, 100, 100], draw: () => 0.99, ...more });

test('a request that finds a backend dark goes to another one', () => {
  const b = three({ lit: [false, true, true] });
  const { failed, chosen } = b.connect('203.0.113.1', 0);
  assert.deepEqual(failed, [0]);
  assert.notEqual(chosen, 0);
  assert.ok(b.aside(0, 0.9) && !b.aside(0, 1), 'one second after the first failure');
  assert.deepEqual(b.connect('203.0.113.2', 0.5).failed, [], 'nobody tries it meanwhile');
});

test('each failure in a row can put it aside for longer, up to 63 seconds', () => {
  const b = three({ lit: [false, false, false] });
  let time = 0;
  const waits = [];
  for (let i = 0; i < 9; i++) {
    b.connect('203.0.113.1', time);
    waits.push(b.state[0].wait);
    time = Math.max(...b.state.map(s => s.until));
  }
  assert.deepEqual(waits, [1, 1, 3, 7, 15, 31, 63, 63, 63]);
});

test('with no lantern lit the answer is a 503, and one that is lit again is forgiven', () => {
  const b = three({ lit: [false, false, false] });
  const { failed, chosen } = b.connect('203.0.113.1', 0);
  assert.deepEqual([failed.sort(), chosen], [[0, 1, 2], null]);
  assert.deepEqual(b.connect('203.0.113.1', 0.5), { failed: [], chosen: null, stuck: false });
  b.lit.fill(true);
  const again = b.connect('203.0.113.1', 1);
  assert.notEqual(again.chosen, null);
  assert.equal(b.state[again.chosen].failures, 0);
});

test('a cookie leads back to its backend while that one answers', () => {
  const b = three();
  for (let i = 0; i < 4; i++) assert.deepEqual(b.connect('203.0.113.1', 0, 2), { failed: [], chosen: 2, stuck: true });
  b.lit[2] = false;
  const { failed, chosen } = b.connect('203.0.113.1', 0, 2);
  assert.deepEqual(failed, [2]);
  assert.notEqual(chosen, 2);
});
