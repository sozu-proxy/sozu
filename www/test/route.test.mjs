// The walk of gates: the order of the checks, and the answers of Sōzu.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { ROUTE, message, toToml, walk } from '../js/route.js';

const REQUEST = { method: 'GET', hostname: 'example.com', path: '/api/orders?x=1' };
const go = change => walk({ redirect: null, auth: null, change: null, limit: null, ...change }, REQUEST);

test('a redirect comes before the password, and carries the new path', () => {
  const { status, answer, steps } = go({ redirect: 'found', auth: 'unknown', change: 'path', limit: 2 });
  assert.equal(status, 302);
  assert.equal(answer.split('\n')[1], 'Location: https://www.example.com/v2/api/orders?x=1');
  assert.equal(steps.length, 1);
});

test('without the password nothing goes further', () => {
  const { status, answer, edits } = go({ auth: 'unknown', change: 'both', limit: 2 });
  assert.deepEqual([status, edits], [401, undefined]);
  assert.match(answer, /^HTTP\/1\.1 401 Unauthorized\n[^]*\nWWW-Authenticate: Basic realm="Garden"\n/);
});

test('the limit counts the neighbours of the same network, after the changes', () => {
  const { status, answer, steps } = go({ change: 'both', limit: 2 });
  assert.equal(status, 429);
  assert.match(answer, /\nRetry-After: 60\n/);
  assert.deepEqual(
    steps.map(s => s.gate),
    [2, 2, 3],
  );
  assert.equal(go({ limit: 10 }).status, undefined);
});

test('the changes come after what Sōzu adds by itself', () => {
  const { edits } = go({ change: 'both' });
  assert.equal(edits[0], ':path: /v2/api/orders?x=1');
  assert.equal(edits.at(-1), 'X-Garden: yes');
  assert.equal(edits.length, 8);
});

test('the message and the configuration say the same thing', () => {
  assert.match(message({ auth: 'known' }, REQUEST), /^GET \/api\/orders\?x=1 HTTP\/1\.1\r\n[^]*Authorization: [^]*\r\n\r\n$/);
  const toml = toToml({ ...ROUTE, redirect: 'permanent', auth: 'known' }, REQUEST);
  for (const key of ['redirect', 'rewrite_host', 'rewrite_path', 'required_auth', 'headers', 'max_connections_per_subnet'])
    assert.match(toml, new RegExp(`^${key} = `, 'm'));
});
