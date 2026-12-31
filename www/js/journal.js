// The line that Sōzu writes in its access log for the request of the visitor,
// in the text format. The shape of each line is that of a real Sōzu; the
// durations and the bytes sent are examples.
import { REQUEST_ID } from './request.js';
import { message } from './route.js';

const SESSION_ID = '01MB5R80WGK2V7C9TQ4XHN8EAB';
/** Bytes sent to the client, by status: those of the pages of Sōzu. */
const SENT = { 200: 474, 301: 132, 302: 132, 308: 132, 401: 555, 404: 540, 429: 716, 444: 0, 503: 527 };

/** What the visitor can point at in the line, in its order. */
export const FIELDS = ['time', 'process', 'context', 'addresses', 'durations', 'bytes', 'tags', 'trace', 'request', 'end'];

/**
 * The line, in pieces: `[field, text]`, where the field of a space is null.
 * `cluster` is the name of the one that the rules chose, and `answer` what
 * became of the request: `{status, cluster, backend}`.
 */
export function line({ route, request, cluster: named, answer }, trace = 'None') {
  const { status, cluster, backend } = answer ?? { status: 200, cluster: true, backend: 0 };
  const served = status === 200;
  const reached = backend !== null && backend !== undefined;
  const address = reached ? `192.0.2.${11 + backend}:8080` : '-';
  const name = reached ? `${named}-${backend}-${address}` : '-';
  const pieces = [
    '2026-12-31T09:52:36.243118Z 1798710756243118204',
    '12492 INFO-ACCESS  WRK-00',
    `[${SESSION_ID} ${REQUEST_ID} ${cluster ? named : '-'} ${name}]`,
    `198.51.100.7:50596 ${address}`,
    served ? '2899μs/1081μs/1575μs/25μs/19μs' : '695μs/408μs/-/25μs/-',
    `${message(route, request).length} ${SENT[status]}`,
    '[user-agent=Garden/1.0]',
    trace,
    `https ${request.hostname} ${request.method} ${request.path} ${status}`,
    `| ${status === 444 ? 'silent_close' : 'H1::Complete'}`,
  ];
  return pieces.flatMap((text, i) => [...(i ? [[null, ' ']] : []), [FIELDS[i], text]]);
}

/* ---------- traces ---------- */

const hex = (n, draw) => Array.from({ length: n }, () => '0123456789abcdef'[Math.floor(draw() * 16)]).join('');

/** What a client that already follows a trace sends: the example of W3C. */
export const CLIENT = { trace: '4bf92f3577b34da6a3ce929d0e0e4736', span: '00f067aa0ba902b7' };

/**
 * What a Sōzu built with `opentelemetry` does with the trace of a request: it
 * keeps the trace and its parent, or starts one, and draws a span of its own.
 */
export function follow(client, draw) {
  const trace = client?.trace ?? hex(32, draw);
  return { trace, span: hex(16, draw), parent: client?.span ?? null };
}
