// The gate lets connections in as Sōzu does with its defaults.
import assert from 'node:assert/strict';
import test from 'node:test';
import { Crowd } from '../js/crowd.js';

const call = (crowd, n, silent = false) => {
  for (let i = 0; i < n; i++) crowd.arrive({ silent });
  return crowd.settle();
};

test('the buffers run out first with the defaults: 500 sessions', () => {
  const crowd = new Crowd();
  call(crowd, 60);
  assert.equal(crowd.connections, 500);
  assert.equal(crowd.buffers, 1000);
  assert.equal(crowd.waiting.length, 10);
  assert.equal(crowd.closed, 'buffers');
});

test('a gate closed for want of buffers opens as soon as one session leaves', () => {
  const crowd = new Crowd();
  call(crowd, 60);
  crowd.leave(crowd.inside[0]);
  assert.equal(crowd.settle().entered.length, 1);
  assert.equal(crowd.connections, 500);
});

test('a gate closed by the cap of connections opens under nine tenths of it', () => {
  const crowd = new Crowd({ maxConnections: 400, maxBuffers: 2000 });
  call(crowd, 41);
  assert.equal(crowd.closed, 'connections');
  for (let i = 0; i < 4; i++) crowd.leave(crowd.inside[0]);
  assert.equal(crowd.connections, 360);
  assert.equal(crowd.settle().entered.length, 0);
  crowd.leave(crowd.inside[0]);
  assert.equal(crowd.settle().entered.length, 1);
});

test('silent connections make room, the oldest first, and only when it runs out', () => {
  const crowd = new Crowd();
  call(crowd, 5, true);
  assert.equal(call(crowd, 45).evicted.length, 0);
  const oldest = crowd.inside[0];
  const { evicted, entered } = call(crowd, 1);
  assert.deepEqual(evicted, [oldest]);
  assert.equal(entered.length, 1);
  assert.equal(crowd.closed, null);
  assert.equal(crowd.evicted, 10);
});
