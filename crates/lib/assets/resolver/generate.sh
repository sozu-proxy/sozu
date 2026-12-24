#!/bin/sh
# Regenerate the certificates of this directory, which overlap on purpose:
# they share names, cover each other with wildcards, and expire on the same
# days. `crates/testing/sim/tests/certificate_walk.rs` states the names and the
# date of each one again, and fails when they differ from the files.
#
# Throwaway material for tests only: nothing outside the test suites loads
# it, and every private key here is public on purpose. Run from anywhere:
#
#     sh crates/lib/assets/resolver/generate.sh
#
# Requires OpenSSL >= 3.0. `openssl ca` rather than `openssl x509`, which takes
# a start and an end date from OpenSSL 3.4 only.
set -eu

cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

START=20250101000000Z

: >"$work/index.txt"
cat >"$work/ca.cnf" <<END
[ca]
default_ca = CA_default
[CA_default]
database = $work/index.txt
new_certs_dir = $work
rand_serial = yes
unique_subject = no
default_md = sha256
policy = any_name
[any_name]
commonName = supplied
END

issue() { # <name> <end date> <common name> <key file> <extension>...
    name=$1 end=$2 common_name=$3 key=$4
    shift 4
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -keyout "$key" -out "$work/$name.csr" -subj "/CN=$common_name" 2>/dev/null
    printf '%s\n' "$@" >"$work/$name.ext"
    openssl ca -batch -notext -config "$work/ca.cnf" $selfsign \
        -keyfile "$work/ca-key.pem" -cert ca-cert.pem \
        -startdate "$START" -enddate "$end" -extfile "$work/$name.ext" \
        -in "$work/$name.csr" -out "$name-cert.pem" 2>/dev/null
}

leaf() { # <name> <end date> <common name> [subjectAltName]
    issue "$1" "$2" "$3" "$1-key.pem" \
        "basicConstraints = critical,CA:FALSE" \
        "keyUsage = critical,digitalSignature" \
        "extendedKeyUsage = serverAuth" \
        ${4:+"subjectAltName = $4"}
}

# The issuer, which a certificate may carry as its chain. Its key is not kept.
selfsign=-selfsign
issue ca 21250101000000Z sozu-test-resolver-ca "$work/ca-key.pem" \
    "basicConstraints = critical,CA:TRUE" \
    "keyUsage = critical,keyCertSign"
selfsign=

leaf apex-2035 20350101000000Z example.test \
    "DNS:example.test,DNS:www.example.test"
# Its renewal.
leaf apex-2036 20360101000000Z example.test \
    "DNS:example.test,DNS:www.example.test"
leaf wildcard-2035 20350101000000Z "*.example.test" \
    "DNS:*.example.test,DNS:example.test"
# Upper case, a name written twice, and a common name that the alternative
# names make void (RFC 6125, section 6.4.4).
leaf api-2036 20360101000000Z common-name.test \
    "DNS:API.Example.Test,DNS:api.example.test,DNS:*.API.Example.Test"
# A common name alone.
leaf deep-2035 20350101000000Z a.api.example.test
leaf wide-2036 20360101000000Z "*.example.test" \
    "DNS:*.test,DNS:*.example.test,DNS:www.example.test,DNS:api.example.test,DNS:a.api.example.test"
