// Replays in `js/router.js` the cases that the router of Sōzu answered in
// `router-cases.txt`. `crates/lib/tests/www_router_cases.rs` writes that file,
// describes its lines and holds it to the code of Sōzu.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { Router, RuleError, isPlainPath } from '../js/router.js';

const HEADER = 'X-Canary';
const lines = readFileSync(new URL('router-cases.txt', import.meta.url), 'utf8')
  .trimEnd()
  .split('\n');
const value = field => (field === '-' ? null : field === '""' ? '' : field);

function ruleOf([position, hostname, pathType, path, method, priority, header], cluster) {
  const [match, expected] = header === '-' ? [] : header.split('=');
  const headers = match ? [{ name: HEADER, match: match.toUpperCase(), value: expected }] : [];
  return { position, hostname, pathType, path: value(path), method: value(method), priority: Number(priority), headers, cluster };
}

test('the router of the site answers like the router of Sōzu', () => {
  let router;
  let index;
  const seen = { '=': 0, '+': 0, '!': 0, '?': 0 };
  lines.forEach((line, i) => {
    const at = `router-cases.txt, line ${i + 1}: ${line}`;
    const [kind, ...fields] = line.split(' ');
    seen[kind]++;
    if (kind === '=') {
      router = new Router();
      index = 0;
    } else if (kind === '+') router.add(ruleOf(fields, String(index++)));
    else if (kind === '!') assert.throws(() => router.add(ruleOf(fields, String(index++))), RuleError, at);
    else {
      const [method, hostname, path, header, answer] = fields;
      const headers = header === '-' ? [] : [[HEADER.toLowerCase(), header]];
      const { rule, read } = router.lookup({ method, hostname, path, headers });
      assert.equal(rule ? rule.cluster : '-', answer, at);
      // What the drop acts out ends where the answer is, and only there.
      assert.equal(read.at(-1).rule, rule, at);
      assert.ok(
        read.slice(0, -1).every(step => step.rule === null),
        at,
      );
    }
  });
  assert.ok(seen['?'] > 3000 && seen['+'] > 1000 && seen['!'] > 50, JSON.stringify(seen));
});

test('a path that a backend could read another way is told apart', () => {
  for (const path of ['/', '/a', '/a/b.js?x=//', '/.well-known/x', '/a/..b']) assert.ok(isPlainPath(path), path);
  for (const path of ['', 'a', '//a', '/a//b', '/a/../b', '/a/..', '/./a', '/%61', '/a#b', '/a\\b'])
    assert.ok(!isPlainPath(path), path);
});
