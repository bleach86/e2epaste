#!/bin/sh
# Makes the certificates the TLS tests in src/api.rs use: ca.pem, which
# signed server.pem (for 127.0.0.1, its key in server.key), and other-ca.pem,
# which signed nothing here. They're valid for 100 years. The CA keys aren't
# kept. Run it from this directory.
set -e
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT
ca() {
    openssl req -x509 -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -keyout "$tmp/$1.key" -out "$1.pem" -days 36500 -subj "/CN=$2" \
        -addext basicConstraints=critical,CA:TRUE \
        -addext keyUsage=critical,keyCertSign,cRLSign
}
ca ca "e2ep test CA"
ca other-ca "e2ep other test CA"
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -keyout server.key -out "$tmp/server.csr" -subj "/CN=127.0.0.1"
openssl x509 -req -in "$tmp/server.csr" -CA ca.pem -CAkey "$tmp/ca.key" \
    -out server.pem -days 36500 -extfile /dev/stdin <<EOF
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1
EOF
