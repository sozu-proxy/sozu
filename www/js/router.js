// The router of Sōzu, in JavaScript, for the garden of rules.
//
// `Router::lookup_with_headers` (`crates/proto/src/router/mod.rs`) is the
// reference. `www/test/router.test.mjs` replays here the cases that
// `crates/lib/tests/www_router_cases.rs` answers with that very code, so a
// change of the real router that this file does not follow turns a test red.
//
// Unlike the reference, `lookup` also tells what it read on the way, which is
// what the drop of the visitor acts out. Two things are left out: the names
// that need IDNA, and the check of the readings of a path that is not
// canonical (`crates/proto/src/router/canonical_path.rs`). `isPlainPath` tells
// which paths the garden accepts.

export const POSITIONS = ['PRE', 'TREE', 'POST'];
export const PATH_TYPES = ['PREFIX', 'EQUALS', 'REGEX', 'EQUALS_PATH', 'REGEX_PATH'];

/** Why a rule is refused. `code` is the key of a text of `js/text.js`. */
export class RuleError extends Error {
  constructor(code, field) {
    super(code);
    this.code = code;
    this.field = field;
  }
}

// The regex crate of Sōzu has neither look-around nor back-references: a
// pattern that needs them is refused there, so it is refused here.
const UNSUPPORTED = /\(\?(?:[=!]|<[=!])|(?:^|[^\\])(?:\\\\)*\\[1-9]/;

function anchored(source, field, flags = '') {
  if (UNSUPPORTED.test(source)) throw new RuleError('regex', field);
  try {
    // Compiled alone first: the group must not be what balances the pattern.
    new RegExp(source, flags);
    return new RegExp(`^(?:${source})$`, flags);
  } catch {
    throw new RuleError('regex', field);
  }
}

/** Cut a hostname at its dots, a `/regex/` segment counting for one label. */
function labelsOf(hostname) {
  const labels = [];
  let rest = hostname;
  for (;;) {
    const found = /^(?:\/([^/]*)\/|(\*)|([a-z0-9_-]+))(\.|$)/i.exec(rest);
    if (!found) throw new RuleError('hostname', 'hostname');
    const [whole, regex, star, name, dot] = found;
    if (regex !== undefined) labels.push({ kind: 'regex', text: regex, test: anchored(regex, 'hostname', 'i') });
    else if (star) labels.push({ kind: 'wildcard', text: '*' });
    else labels.push({ kind: 'exact', text: name.toLowerCase() });
    rest = rest.slice(whole.length);
    if (!dot) break;
  }
  // A star stands for the leftmost label, and for it alone.
  if (labels.slice(1).some(l => l.kind === 'wildcard')) throw new RuleError('wildcard', 'hostname');
  return labels;
}

/** Whether `hostname` is one a PRE or POST rule of these labels takes. */
function takesHostname(rule, hostname) {
  if (rule.hostname === '*') return true;
  const labels = hostname.split('.');
  if (rule.labels.some(l => l.kind === 'regex')) {
    // A regex rule is one pattern over the whole name.
    const source = rule.labels.map(l => (l.kind === 'regex' ? `(?:${l.text})` : l.text.replace(/[*-]/g, '\\$&')));
    return new RegExp(`^${source.join('\\.')}$`, 'i').test(hostname);
  }
  return (
    labels.length === rule.labels.length &&
    rule.labels.every((l, i) => (l.kind === 'wildcard' ? labels[i] !== '' : l.text === labels[i]))
  );
}

const withoutQuery = path => path.split('?', 1)[0];

/** How a path rule takes `path`: false, or what it weighs in a leaf. */
function takesPath(rule, path) {
  switch (rule.pathType) {
    case 'PREFIX':
      return path.startsWith(rule.path) && { prefix: rule.path.length };
    case 'EQUALS':
      return path === rule.path && { whole: true };
    case 'EQUALS_PATH':
      return withoutQuery(path) === rule.path && { whole: true };
    case 'REGEX':
      return rule.test.test(path) && { whole: true };
    default:
      return rule.test.test(withoutQuery(path)) && { whole: true };
  }
}

function takesHeaders(rule, headers) {
  return rule.headers.every(({ name, match, value, test }) => {
    const sent = headers.filter(([n]) => n.toLowerCase() === name.toLowerCase()).map(([, v]) => v);
    if (match === 'PRESENT') return sent.length > 0;
    return sent.some(v => (match === 'EXACT' ? v === value : test.test(v)));
  });
}

/** The first reason why `rule` does not take the request, or null. */
function refusal(rule, request, listed) {
  if (listed && !takesHostname(rule, request.hostname)) return 'hostname';
  if (!takesPath(rule, request.path)) return 'path';
  if (rule.method && rule.method !== request.method) return 'method';
  if (rule.headers.length && !takesHeaders(rule, request.headers)) return 'header';
  return null;
}

/** Hand `select` the rules of the highest priority, then those of the next. */
function byPriority(rules, select) {
  const priorities = [...new Set(rules.map(r => r.priority))].sort((a, b) => b - a);
  for (const priority of priorities) {
    const found = select(rules.filter(r => r.priority === priority));
    if (found) return found;
  }
  return null;
}

/** PRE and POST: the first rule that takes the request, one with header
 *  predicates before those without. */
function selectListed(rules, request, tried) {
  return byPriority(rules, sharing => {
    const taking = sharing.filter(rule => {
      const why = refusal(rule, request, true);
      tried.push({ rule, why });
      return !why;
    });
    return taking.find(r => r.headers.length) || taking[0] || null;
  });
}

/** One hostname of TREE: a whole match with its method wins at once, then the
 *  longest prefix, the last of two equal ones. */
function selectLeaf(rules, request, tried) {
  return byPriority(rules, sharing => {
    const classes = [{ length: 0 }, { length: 0 }];
    for (const rule of sharing) {
      const why = refusal(rule, request, false);
      tried.push({ rule, why });
      if (why) continue;
      const held = classes[rule.headers.length ? 0 : 1];
      if (held.decided) continue;
      const { whole, prefix } = takesPath(rule, request.path);
      if (whole && rule.method) Object.assign(held, { rule, decided: true });
      else if (whole) Object.assign(held, { rule, length: request.path.length });
      else if (prefix >= held.length) Object.assign(held, { rule, length: prefix });
    }
    return classes[0].rule || classes[1].rule || null;
  });
}

const newNode = () => ({ exact: new Map(), regex: [], wildcard: null, leaf: null });

export class Router {
  constructor(rules = []) {
    this.pre = [];
    this.post = [];
    this.tree = newNode();
    this.rules = [];
    for (const rule of rules) this.add(rule);
  }

  /** Check a rule and add it. Throws a `RuleError` where Sōzu refuses it. */
  add(config) {
    const { position = 'TREE', hostname, path = '', pathType = 'PREFIX', method = null } = config;
    const rule = {
      ...config,
      ...{ position, hostname, path, pathType, method: method || null, priority: config.priority || 0 },
      labels: labelsOf(hostname),
      headers: (config.headers || []).map(h => (h.match === 'REGEX' ? { ...h, test: anchored(h.value, 'headers') } : h)),
      source: config,
    };
    if (pathType.startsWith('REGEX')) rule.test = anchored(path, 'path');
    if (pathType === 'EQUALS_PATH' && path.includes('?')) throw new RuleError('equalsPath', 'path');

    const identity = r =>
      JSON.stringify([
        r.hostname.toLowerCase(),
        r.path,
        r.pathType,
        r.method,
        r.headers.map(h => [h.name.toLowerCase(), h.match, h.value]),
      ]);
    const same = this.rules.some(r => r.position === position && identity(r) === identity(rule));
    if (same) throw new RuleError('duplicate', 'hostname');

    if (position === 'PRE') this.pre.push(rule);
    else if (position === 'POST') this.post.push(rule);
    else this.#leafOf(rule.labels).push(rule);
    this.rules.push(rule);
    return rule;
  }

  #leafOf(labels) {
    let node = this.tree;
    for (let i = labels.length - 1; i >= 0; i--) {
      const { kind, text, test } = labels[i];
      if (kind === 'wildcard') return (node.wildcard ||= []);
      if (kind === 'exact') {
        if (!node.exact.has(text)) node.exact.set(text, newNode());
        node = node.exact.get(text);
      } else {
        let segment = node.regex.find(r => r.text === text);
        if (!segment) node.regex.push((segment = { text, test, node: newNode() }));
        node = segment.node;
      }
    }
    return (node.leaf ||= []);
  }

  /** The hostnames of TREE that take `labels`, in the order Sōzu tries them. */
  *#candidates(node, labels, length = labels.length) {
    if (length === 0) {
      if (node.leaf) yield { kind: 'exact', rules: node.leaf };
      return;
    }
    const label = labels[length - 1];
    const next = node.exact.get(label);
    if (next) yield* this.#candidates(next, labels, length - 1);
    for (const { test, node: child } of node.regex) if (test.test(label)) yield* this.#candidates(child, labels, length - 1);
    if (length === 1 && node.wildcard) yield { kind: 'wildcard', rules: node.wildcard };
  }

  /**
   * The rule that answers a request, or null for a 404.
   * `read` is what was looked at, in order: one entry per list and one per
   * hostname of TREE, with the rules tried and what each one refused.
   */
  lookup({ method, hostname, path, headers = [] }) {
    const name = hostname.toLowerCase().replace(/([^./])\.$/, '$1');
    const request = { method, hostname: name, path: path.startsWith('?') ? `/${path}` : path, headers };
    const read = [];
    const visit = (step, rules, select) => {
      const tried = [];
      const rule = select(rules, request, tried);
      read.push({ ...step, tried, rule });
      return rule;
    };

    const first = visit({ position: 'PRE' }, this.pre, selectListed);
    if (first) return { rule: first, read };

    const labels = name.split('.');
    let candidates = 0;
    if (labels[0] !== '')
      for (const { kind, rules } of this.#candidates(this.tree, labels)) {
        candidates++;
        const rule = visit({ position: 'TREE', kind, hostname: rules[0].hostname }, rules, selectLeaf);
        if (rule) return { rule, read };
      }
    if (!candidates) read.push({ position: 'TREE', tried: [], rule: null });

    return { rule: visit({ position: 'POST' }, this.post, selectListed), read };
  }
}

/** Whether every backend reads `path` the same way, so that the check of the
 *  readings, which the garden does not replay, changes nothing. */
export function isPlainPath(path) {
  const [segments] = path.split('?', 1);
  return /^\/[A-Za-z0-9/_.~!$&'()*+,;=:@-]*$/.test(segments) && !/\/\/|\/\.{1,2}(?:\/|$)/.test(segments) && !path.includes('#');
}
