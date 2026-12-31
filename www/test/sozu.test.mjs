// The code of Sōzu that runs in the page. `GARDEN_WASM` names another build
// than the one that is committed: CI gives one that it has just made, so that
// both are held to the same answers.
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { test } from 'node:test';
import { ALGORITHMS, clearing, firstWrong, open, pond, readMessage, storm, weave } from '../js/sozu.js';

await open(await readFile(process.env.GARDEN_WASM ?? new URL('../lib/garden.wasm', import.meta.url)));

const REQUEST =
  'POST /api/orders HTTP/1.1\r\nHost: example.com\r\nCookie: a=1; b=2\r\nContent-Length: 5\r\nX-Old: yes\r\n\r\nhello';
const sent = ({ http1 }) => http1.map(piece => piece.text).join('');

test('kawa reads a request where it is, and sends it on', () => {
  const read = readMessage(REQUEST);
  assert.ok(read.head && read.whole && !read.error);
  assert.equal(sent(read), REQUEST);
  const body = read.http1.at(-1);
  assert.deepEqual([body.text, body.added], ['hello', false], 'the body is not copied');
});

test('the edits change what is sent, and nothing else', () => {
  const read = readMessage(REQUEST, ['X-Forwarded-Proto: https', 'x-old:', ':path: /v2/orders', ':authority: api.internal']);
  assert.equal(
    sent(read),
    'POST /v2/orders HTTP/1.1\r\nHost: api.internal\r\nCookie: a=1; b=2\r\nContent-Length: 5\r\nX-Forwarded-Proto: https\r\n\r\nhello',
  );
  assert.deepEqual(
    read.http2.map(([type]) => type),
    [1, 0, 0],
    'HEADERS, then DATA',
  );
});

test('nothing leaves before the end of the headers, nor from a bad request', () => {
  assert.deepEqual(readMessage('GET /a HTTP/1.1\r\nHost: a\r\n').http1, []);
  const twice = readMessage('GET /a HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n');
  assert.ok(twice.error);
  assert.deepEqual(twice.http1, []);
});

const order = streams =>
  weave(streams.map(([urgency, incremental, frames]) => ({ urgency, incremental, frames })))
    .filter(([type, , length]) => type === 0 && length)
    .map(([, stream]) => stream)
    .join('');

test('the most urgent response goes first, incremental ones take turns', () => {
  assert.equal(order([[3, false, 2], [3, false, 2], [0, false, 2]]), '551133'); // prettier-ignore
  assert.equal(order([[3, true, 2], [3, true, 2], [3, true, 2]]), '135135'); // prettier-ignore
  assert.equal(order([[3, true, 2], [3, false, 2], [3, true, 2]]), '331515'); // prettier-ignore
});

test('each algorithm chooses a lit lantern', () => {
  for (const algorithm of ALGORITHMS) {
    clearing.start(algorithm, [100, 100, 100, 100, 100]);
    for (let i = 0; i < 50; i++) assert.notEqual(clearing.pick([true, false, true, true, false], `203.0.113.${i}`), 1);
    assert.equal(clearing.pick([false, false, false, false, false], '203.0.113.7'), null);
  }
  const picks = (n, address = () => '203.0.113.7') =>
    Array.from({ length: n }, (_, i) => clearing.pick([true, true, true], address(i))).join('');
  clearing.start('ROUND_ROBIN', [5, 1, 1]);
  assert.equal(picks(7), '0010200');
  clearing.start('LEAST_LOADED', [100, 100, 100]);
  [3, 1, 2].forEach((n, i) => clearing.load(i, n));
  assert.equal(picks(3), '111');
  for (const algorithm of ['HRW', 'MAGLEV']) {
    clearing.start(algorithm, [100, 100, 100]);
    assert.match(picks(9), /^(.)\1+$/, 'one client, one backend');
    assert.equal(new Set(picks(60, i => `203.0.113.${i}`)).size, 3);
  }
});

test('a seed always gives the same storm, and the wrong version is found', () => {
  assert.deepEqual(storm(2027), storm(2027));
  assert.notDeepEqual(storm(2027), storm(2028));
  assert.equal(firstWrong(0, 3000, false), null, 'the right version holds');
  const seed = firstWrong(0, 3000, true);
  assert.notEqual(seed, null);
  const { right, events } = storm(seed, true);
  assert.equal(right, false);
  assert.equal(events.at(-1)[0], 'wrong');
  assert.ok(storm(seed).right, 'the same seed, on the right version');
});

test('the licences name every crate of the module', async () => {
  const lock = await readFile(new URL('../wasm/Cargo.lock', import.meta.url), 'utf8');
  const texts = await readFile(new URL('../lib/garden.LICENSE.txt', import.meta.url), 'utf8');
  // Those that the target leaves out, and the module itself. The version of
  // kawa is that of Sōzu, and changes at each release.
  const others = ['sozu-garden', 'getrandom', 'libc', 'r-efi', 'cpufeatures'];
  for (const [, name, version] of lock.matchAll(/name = "([^"]+)"\nversion = "([^"]+)"/g)) {
    if (others.includes(name)) continue;
    assert.ok(texts.includes(name === 'kawa' ? '\nkawa ' : `\n${name} ${version}\n`), `${name} ${version}`);
  }
});

test('the pond opens a flow for each client, and closes it', () => {
  const all = [true, true, true];
  const kinds = ({ events }) => events.map(([kind]) => kind);
  pond.start({ flows: 3, backends: 3, idle: 5, responses: 0 });
  const first = pond.send(1, all, 0);
  assert.equal(first.flows.length, 1);
  const { id, backend, talk } = first.flows[0];
  assert.equal(talk, false, 'one datagram is not a conversation');
  assert.equal(pond.reply(id, 100).flows.length, 1);
  // The same client keeps its flow, and its backend.
  const again = pond.send(1, all, 200);
  assert.deepEqual(
    again.flows.map(f => [f.id, f.backend, f.talk]),
    [[id, backend, true]],
  );
  // Silence ends it, and nothing else does.
  assert.equal(pond.tick(5100).flows.length, 1);
  assert.equal(pond.tick(5300).flows.length, 0);

  pond.start({ flows: 3, backends: 3, idle: 5, responses: 1 });
  const [only] = pond.send(1, all, 0).flows;
  assert.equal(pond.reply(only.id, 50).flows.length, 0, 'one response was all it waited for');

  pond.start({ flows: 3, backends: 3, idle: 5, responses: 0 });
  for (let client = 1; client <= 3; client++) pond.send(client, all, client);
  const full = pond.send(4, all, 10);
  assert.equal(full.flows.length, 3, 'the table never holds more than its size');
  assert.ok(kinds(full).length > 0);
  assert.equal(
    pond.send(5, [false, false, false], 20).flows.some(f => f.client === 5),
    false,
    'no backend, no flow',
  );
});
