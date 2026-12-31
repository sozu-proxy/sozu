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
