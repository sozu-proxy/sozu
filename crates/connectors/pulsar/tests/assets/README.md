# `crates/connectors/pulsar/tests/assets/` — broker TLS fixtures

Static, throwaway certificates consumed only by the broker certificate
verification tests in `crates/connectors/pulsar/src/svc/messaging/connector.rs`,
which run a local TLS listener posing as a Pulsar broker. Nothing at runtime
loads them.

| File | Subject / SAN | Purpose |
|---|---|---|
| `ca-cert.pem` | CN=`sozu-pulsar-connector-test-ca` | Trust anchor passed as `tls-trust-certs` |
| `broker-cert.pem` / `broker-key.pem` | SAN=`DNS:localhost`, `IP:127.0.0.1` | The fake broker's own certificate, signed by the CA |

The CA key is deliberately not checked in.

## Regenerating

```bash
openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 3650 \
  -keyout ca-key.pem -out ca-cert.pem \
  -subj "/O=sozu-pulsar-connector-test/CN=sozu-pulsar-connector-test-ca" \
  -addext "basicConstraints=critical,CA:true" \
  -addext "keyUsage=critical,keyCertSign,cRLSign"
openssl req -newkey rsa:2048 -nodes -sha256 \
  -keyout broker-key.pem -out broker.csr -subj "/CN=localhost"
printf '%s\n' 'basicConstraints=critical,CA:false' \
  'keyUsage=critical,digitalSignature,keyEncipherment' \
  'extendedKeyUsage=serverAuth' \
  'subjectAltName=DNS:localhost,IP:127.0.0.1' > ext.cnf
openssl x509 -req -in broker.csr -CA ca-cert.pem -CAkey ca-key.pem \
  -CAcreateserial -days 3650 -sha256 -extfile ext.cnf -out broker-cert.pem
```

The current set expires on 2036-12-11.
