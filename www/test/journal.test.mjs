// The line of the pavilion has the shape of those that a real Sōzu wrote.
import assert from 'node:assert/strict';
import test from 'node:test';
import { CLIENT, FIELDS, follow, line } from '../js/journal.js';
import { ROUTE } from '../js/route.js';

const request = { method: 'GET', hostname: 'example.com', path: '/api/orders' };
const write = (answer, more = {}) =>
  line({ route: ROUTE, request, cluster: 'api', answer, ...more })
    .map(([, text]) => text)
    .join('');

// Copied from the access log of Sōzu: served, refused by a password, then by
// the limit of a cluster. Only the kinds of values count.
const REAL = [
  [
    { status: 200, cluster: true, backend: 0 },
    '2026-12-31T09:52:56.426324Z 1798710776426324113 12492 INFO-ACCESS  WRK-00 [01MB5R8MK7D5RJQT6DZCSC8CPA 01MB5R8MK75D0WB1FCT5635C35 api api-0-127.0.0.1:18081] 127.0.0.1:42472 127.0.0.1:18081 2899μs/1081μs/1575μs/25μs/19μs 94 474 [user-agent=Garden/1.0] None http example.com GET /api/orders 200 | H1::Complete',
  ],
  [
    { status: 401 },
    '2026-12-31T09:52:56.437112Z 1798710776437112000 12492 INFO-ACCESS  WRK-00 [01MB5R8MKK4TBH5REE555P1308 01MB5R8MKK9MKP7V4KWBJ7WFFA - -] 127.0.0.1:42474 - 695μs/408μs/-/19μs/- 83 555 [user-agent=curl/8.5.0] None http example.com GET /private/x 401 | H1::Complete',
  ],
  [
    { status: 429, cluster: true },
    '2026-12-31T10:10:09.963151Z 1798711809963151000 12492 INFO-ACCESS  WRK-00 [01MB5S7TNBDTSJKC6NMGZV9QRM 01MB5S7TNB2JC4V6ARD1QA4G5M api -] 127.0.0.1:51794 - 1130μs/921μs/-/12μs/- 39 716 [user-agent=curl/8.5.0] None http f.example.com GET / 429 | H1::Complete',
  ],
];
/** The kind of each value: an address, a number, a duration, an identifier. */
const shape = text =>
  text
    .replace(/\d{4}-\d\d-\d\dT[\d:.]+Z/, 'DATE')
    .replace(/\b[0-9A-HJKMNP-TV-Z]{26}\b/g, 'ULID')
    .replace(/\d+\.\d+\.\d+\.\d+:\d+/g, 'ADDRESS')
    .replace(/\b\d+μs/g, 'DURATION')
    .replace(/user-agent=[^\]]+/, 'AGENT')
    .replace(/https? \S+ GET \S+/, 'REQUEST')
    .replace(/\b\d{4,}\b/g, 'NUMBER')
    .replace(/\b\d+ \d+ \[/, 'BYTES [');

test('the line has the shape of the real ones', () => {
  for (const [answer, real] of REAL) assert.equal(shape(write(answer)), shape(real));
});

test('a request closed without an answer says so, and every field is there', () => {
  assert.match(write({ status: 444 }), / 0 \[.* 444 \| silent_close$/);
  const pieces = line({ route: ROUTE, request, cluster: 'api', answer: null });
  assert.deepEqual(pieces.map(([field]) => field).filter(Boolean), FIELDS);
});

test('a trace keeps its identifier and its parent, a new one has none', () => {
  let n = 0;
  const draw = () => (n = (n + 0.37) % 1);
  const kept = follow(CLIENT, draw);
  assert.equal(kept.trace, CLIENT.trace);
  assert.equal(kept.parent, CLIENT.span);
  assert.match(kept.span, /^[0-9a-f]{16}$/);
  assert.notEqual(kept.span, CLIENT.span);
  const started = follow(null, draw);
  assert.match(started.trace, /^[0-9a-f]{32}$/);
  assert.equal(started.parent, null);
});
