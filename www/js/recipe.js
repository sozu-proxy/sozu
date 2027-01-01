// How to build one's own Sōzu: the features of `crates/bin/Cargo.toml`, and
// the command that asks for them. `test/recipe.test.mjs` compares the two.

/** The library that ciphers. One is needed. */
export const CRYPTO = ['crypto-aws-lc-rs', 'crypto-ring', 'crypto-openssl', 'fips'];
/** What can be added or left out. */
export const PARTS = [
  'simd',
  'jemallocator',
  'connector-pki',
  'connector-pulsar',
  'exporter-prometheus',
  'exporter-pulsar',
  'connector-acme',
  'connector-http',
  'connector-admin',
  'tui',
  'splice',
  'opentelemetry',
  'logs-debug',
  'logs-trace',
];
/** What a build without any option holds. */
export const DEFAULT = [
  'crypto-aws-lc-rs',
  'simd',
  'jemallocator',
  'connector-pki',
  'connector-pulsar',
  'exporter-prometheus',
  'exporter-pulsar',
];

/** The command that builds these features, one of `CRYPTO` among them. */
export function command(features) {
  // `fips` brings `crypto-aws-lc-rs` by itself.
  const has = name => features.includes(name) || (name === 'crypto-aws-lc-rs' && features.includes('fips'));
  const whole = DEFAULT.every(has);
  const named = [...CRYPTO, ...PARTS].filter(name => features.includes(name) && !(whole && DEFAULT.includes(name)));
  return [
    'cargo build -p sozu --release --locked',
    !whole && '--no-default-features',
    named.length && `--features ${named.join(',')}`,
  ]
    .filter(Boolean)
    .join(' ');
}
