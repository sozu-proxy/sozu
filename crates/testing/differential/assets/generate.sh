#!/bin/sh
# Make the certificate again that the hosts of `sozu-differential` share, and its key.
#
# Throwaway material: nothing but these tests loads it, and its key is public on purpose.
# The key is one of RSA, whose signatures all have one length, so that two runs of a seed
# send as many bytes.
#
#     sh crates/testing/differential/assets/generate.sh
set -eu

cd "$(dirname "$0")"
openssl req -x509 -newkey rsa:2048 -nodes -days 36500 -subj "/CN=served" \
    -keyout served-key.pem -out served.pem \
    -addext "subjectAltName=DNS:served,DNS:refused-0,DNS:refused-1,DNS:refused-2,DNS:refused-3,DNS:unknown"
