// The workshop writes a command of cargo: its features have to be those of
// the binary.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { CRYPTO, DEFAULT, PARTS, command } from '../js/recipe.js';

const manifest = readFileSync(new URL('../../crates/bin/Cargo.toml', import.meta.url), 'utf8');
const section = manifest
  .split(/^\[features\]$/m)[1]
  .split(/^\[/m)[0]
  .replace(/^\s*#.*$/gm, '');
const features = new Map(
  [...section.matchAll(/^([\w-]+) = \[([^\]]*)\]/gm)].map(([, name, list]) => [
    name,
    [...list.matchAll(/"([^"]+)"/g)].map(([, item]) => item),
  ]),
);

test('the workshop offers every feature of the binary', () => {
  // `unstable` holds nothing, and a parser that is more tolerant is not
  // something to propose to a visitor.
  const kept = [...features.keys()].filter(name => !['default', 'unstable', 'tolerant-http1-parser'].includes(name));
  // An optional dependency is a feature too.
  assert.match(manifest, /^\[?.*jemallocator.*\boptional = true/m);
  assert.deepEqual([...CRYPTO, ...PARTS].sort(), [...kept, 'jemallocator'].sort());
  assert.deepEqual([...DEFAULT].sort(), [...features.get('default')].sort());
  assert.ok(features.get('fips').includes('crypto-aws-lc-rs'));
});

test('the command names what the default build does not have', () => {
  const build = 'cargo build -p sozu --release --locked';
  assert.equal(command(DEFAULT), build);
  assert.equal(command([...DEFAULT, 'tui', 'splice']), `${build} --features tui,splice`);
  assert.equal(command([...DEFAULT.filter(f => f !== 'crypto-aws-lc-rs'), 'fips']), `${build} --features fips`);
  assert.equal(
    command(['crypto-ring', 'simd', 'jemallocator']),
    `${build} --no-default-features --features crypto-ring,simd,jemallocator`,
  );
  assert.equal(command(['crypto-openssl']), `${build} --no-default-features --features crypto-openssl`);
});
