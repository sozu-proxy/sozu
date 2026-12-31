// What a route does with a request before it chooses a backend, in the order of
// Sōzu: the redirect, the password, the changes, then the limit. The answers
// are those of a real Sōzu, headers included.
import { REQUEST_ID, provenance } from './request.js';

export const REDIRECTS = {
  permanent: '301 Moved Permanently',
  found: '302 Found',
  permanent_redirect: '308 Permanent Redirect',
};
/** Connections that other visitors of the same /24 already hold. */
export const NEIGHBOURS = 2;
const CREDENTIALS = 'YWRhOnNlbmNoYQ=='; // ada:sencha

/** The route of the garden. `auth` is null, 'known' or 'unknown', depending on
 *  what the visitor knows; `change` is null, 'header', 'path' or 'both'. */
export const ROUTE = { redirect: null, auth: null, change: 'both', limit: 10 };

const newPath = ({ change }, path) => (change === 'path' || change === 'both' ? `/v2${path}` : path);

const page = (status, ...more) =>
  [
    `HTTP/1.1 ${status}`,
    'Cache-Control: no-cache',
    'Content-Type: text/html; charset=utf-8',
    'X-Content-Type-Options: nosniff',
    'Connection: close',
    ...more,
    `Sozu-Id: ${REQUEST_ID}`,
  ].join('\n');

/**
 * What happens to `request` on this route. `steps` holds one line for each gate
 * the request came to: `{gate, says, values}`. Then either `status` and
 * `answer`, what the client gets, or `edits`, what changes for the backend.
 */
export function walk(route, request) {
  const steps = [];
  const say = (gate, says, values = {}) => steps.push({ gate, says, values });
  const path = newPath(route, request.path);

  if (route.redirect === 'silent_close') {
    say(0, 'silent');
    return { steps, status: 444, answer: null };
  }
  if (route.redirect) {
    const status = REDIRECTS[route.redirect];
    const location = `https://www.${request.hostname}${path}`;
    say(0, route.auth ? 'redirectedFirst' : 'redirected', { code: +status.slice(0, 3), location });
    return {
      steps,
      status: +status.slice(0, 3),
      answer: `HTTP/1.1 ${status}\nLocation: ${location}\nConnection: close\nSozu-Id: ${REQUEST_ID}`,
    };
  }
  if (route.auth === 'unknown') {
    say(1, 'unknown');
    return { steps, status: 401, answer: page('401 Unauthorized', 'WWW-Authenticate: Basic realm="Garden"') };
  }
  if (route.auth) say(1, 'known');
  const edits = [];
  if (path !== request.path) {
    edits.push(`:path: ${path}`);
    say(2, 'path', { path });
  }
  edits.push(...provenance(request));
  if (route.change === 'header' || route.change === 'both') {
    edits.push('X-Garden: yes');
    say(2, 'header');
  }
  if (route.limit && NEIGHBOURS >= route.limit) {
    say(3, 'limited', { n: NEIGHBOURS });
    return { steps, status: 429, cluster: true, answer: page('429 Too Many Requests', 'Retry-After: 60') };
  }
  if (route.limit) say(3, 'under', { n: NEIGHBOURS, limit: route.limit });
  return { steps, edits };
}

/** The request as the visitor sends it, with their password if they have one. */
export const message = ({ auth }, { method, hostname, path }) =>
  [
    `${method} ${path} HTTP/1.1`,
    `Host: ${hostname}`,
    auth === 'known' && `Authorization: Basic ${CREDENTIALS}`,
    'User-Agent: Garden/1.0',
    '',
    '',
  ]
    .filter(line => line !== false)
    .join('\r\n');

/** The route as the configuration file of Sōzu holds it. */
export function toToml(route, { hostname }, cluster = 'garden') {
  const frontend = [
    'address = "0.0.0.0:443"',
    `hostname = "${hostname}"`,
    route.redirect && `redirect = "${route.redirect}"`,
    REDIRECTS[route.redirect] && `rewrite_host = "www.${hostname}"`,
    newPath(route, '') && 'rewrite_path = "/v2/$PATH[1]"',
    route.auth && 'required_auth = true',
    (route.change === 'header' || route.change === 'both') &&
      'headers = [{ position = "request", key = "X-Garden", value = "yes" }]',
  ].filter(Boolean);
  const lines = [
    route.limit && 'subnet_ipv4_prefix = 24\n',
    `[clusters.${cluster}]`,
    'protocol = "http"',
    route.limit && `max_connections_per_subnet = ${route.limit}`,
    route.auth && 'www_authenticate = "Basic realm=\\"Garden\\""',
    // `sozu config hash-password --username ada` wrote it.
    route.auth &&
      'authorized_hashes = ["ada:$hmac-sha256$12cc17ea0dd6a1abf3e259de45c6dde3$77c478a86d6d0336ef37b454db0471e672703e4339d82f17432e98617078e30e"]',
    'backends = [{ address = "192.0.2.10:8080" }]',
    `\n[[clusters.${cluster}.frontends]]`,
    ...frontend,
  ];
  return `${lines.filter(Boolean).join('\n')}\n`;
}
