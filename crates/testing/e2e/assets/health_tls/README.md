# `crates/testing/e2e/assets/health_tls/`: backends of TLS health checks

Throwaway certificates for the backends that the TLS health check tests spin up:
`crates/testing/e2e/src/tests/health_check_tls_tests.rs`, `crates/bin/tests/system_roots_e2e.rs`
and the simulation `crates/testing/sim/tests/health_check_walk.rs`. No build of Sōzu embeds them, and no
deployment may use them: the key is public.

All the leaves share `key.pem`. It is an RSA key, whose signatures all have one length: two
runs of a seed of the simulation send as many bytes. The keys of the two authorities are not
here, because nothing loads them.

| File | Signed by | Subject alternative names | Purpose |
|---|---|---|---|
| `ca.pem` | itself | | The authority that the checks trust |
| `other-ca.pem` | itself | | An authority that they do not |
| `app.pem` | `ca.pem` | `DNS:app.internal` | A backend verified by its name |
| `other-name.pem` | `ca.pem` | `DNS:other.internal` | A backend with another name |
| `stranger.pem` | `other-ca.pem` | `DNS:app.internal` | The right name, from the wrong authority |
| `expired.pem` | `ca.pem` | `DNS:app.internal` | The right name, until 2021-01-01 |
| `address-1.pem` | `ca.pem` | `IP:127.0.0.1` | A backend verified by its address |
| `address-2.pem` | `ca.pem` | `IP:127.0.0.2` | Another one |
| `address-as-dns.pem` | `ca.pem` | `DNS:127.0.0.1` | An address given as a name |
| `address-as-cn.pem` | `ca.pem` | `DNS:app.internal` (`CN=127.0.0.1`) | An address given as a common name |
| `simulated.pem` | `ca.pem` | `DNS:app.internal`, `IP:10.0.0.1` to `IP:10.0.2.3` | The name and the addresses of every backend of the simulation |

Everything is valid from 2020-01-01 to 2120-01-01, except `expired.pem`.

## Regenerating

Run this with OpenSSL 3.4 or later in an empty directory, then copy the files of the table
and `key.pem` here. Change all of them together.

```bash
from=20200101000000Z
to=21200101000000Z

authority() { # file, common name
  openssl req -x509 -newkey rsa:2048 -nodes -sha256 -keyout "$1.key" -out "$1.pem" \
    -not_before $from -not_after $to -subj "/O=sozu-e2e-test/CN=$2" \
    -addext "keyUsage=critical,keyCertSign,cRLSign"
}
authority ca sozu-e2e-health-ca
authority other-ca sozu-e2e-health-other-ca
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out key.pem

leaf() { # file, authority, common name, subject alternative names, end
  openssl req -new -key key.pem -subj "/CN=$3" -out "$1.csr"
  printf '%s\n' "subjectAltName=$4" "keyUsage=digitalSignature,keyEncipherment" \
    "extendedKeyUsage=serverAuth" "basicConstraints=CA:false" > "$1.ext"
  openssl x509 -req -in "$1.csr" -CA "$2.pem" -CAkey "$2.key" -sha256 \
    -not_before $from -not_after "${5:-$to}" -extfile "$1.ext" -out "$1.pem"
}
leaf app ca app.internal DNS:app.internal
leaf other-name ca other.internal DNS:other.internal
leaf stranger other-ca app.internal DNS:app.internal
leaf expired ca app.internal DNS:app.internal 20210101000000Z
leaf address-1 ca app.internal IP:127.0.0.1
leaf address-2 ca app.internal IP:127.0.0.2
leaf address-as-dns ca app.internal DNS:127.0.0.1
leaf address-as-cn ca 127.0.0.1 DNS:app.internal
leaf simulated ca app.internal "DNS:app.internal$(printf ',IP:%s' 10.0.{0,1,2}.{1,2,3})"
```
