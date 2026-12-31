// The request of the visitor.
import { isPlainPath } from './router.js';

export const METHODS = ['GET', 'POST', 'PUT', 'DELETE'];

/** Read what a visitor typed as their browser would. Returns `{request}`, or
 *  `{error}`, the key of a text. */
export function readRequest(method, typed) {
  const text = typed.trim();
  let url;
  try {
    url = new URL(/^[a-z][a-z0-9+.-]*:\/\//i.test(text) ? text : `https://${text}`);
  } catch {
    return { error: 'invalidUrl' };
  }
  if (!/^https?:$/.test(url.protocol)) return { error: 'invalidScheme' };
  if (!url.hostname) return { error: 'invalidUrl' };
  const path = url.pathname + url.search;
  if (!isPlainPath(path)) return { error: 'ambiguousPath' };
  return { request: { method, hostname: url.hostname, path, headers: [] } };
}

export const address = ({ hostname, path }) => hostname + path;
export const summary = request => `${request.method} ${address(request)}`;

/** What Sōzu tells the backend about where a request comes from: the headers it
 *  adds by default, in its order. The addresses are those of the examples. */
export const provenance = () => [
  'X-Forwarded-For: 198.51.100.7',
  'Forwarded: proto=https;for="198.51.100.7:50596";by=192.0.2.1',
  'X-Forwarded-Port: 443',
  'X-Forwarded-Proto: https',
  `X-Request-Id: ${REQUEST_ID}`,
  `Sozu-Id: ${REQUEST_ID}`,
];
export const REQUEST_ID = '01MB5R80WGSPKEEMM1YNJF26D4';
