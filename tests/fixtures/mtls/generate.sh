#!/usr/bin/env bash
# Regenerates the throwaway test PKI used by tests/integration_mqtt_tls.rs.
# None of these keys protect anything; the CA key is discarded after signing.
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
days=3650

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days $days \
  -subj "/CN=ilagent-mtls-test-ca" -keyout "$work/ca.key" -out ca.pem \
  -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign"

sign() { # name, eku, [san]
  local ext="$work/$1.ext"
  printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=%s\n' "$2" > "$ext"
  [ -n "${3:-}" ] && echo "subjectAltName=$3" >> "$ext"
  openssl req -new -key "$work/$1.key" -subj "/CN=ilagent-$1" -out "$work/$1.csr"
  openssl x509 -req -in "$work/$1.csr" -CA ca.pem -CAkey "$work/ca.key" -CAcreateserial \
    -days $days -sha256 -extfile "$ext" -out "$1.pem"
}

# broker certificate
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out "$work/server.key"
sign server serverAuth "DNS:localhost,IP:127.0.0.1"
cp "$work/server.key" server.key

# client certificates, one per private key encoding customers commonly have
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out "$work/client-pkcs8.key"
sign client-pkcs8 clientAuth
cp "$work/client-pkcs8.key" client-pkcs8.key            # BEGIN PRIVATE KEY

openssl genrsa -traditional -out "$work/client-rsa.key" 2048 2>/dev/null
sign client-rsa clientAuth
cp "$work/client-rsa.key" client-rsa.key                # BEGIN RSA PRIVATE KEY

openssl ecparam -name prime256v1 -genkey -noout -out "$work/client-sec1.key"
sign client-sec1 clientAuth
cp "$work/client-sec1.key" client-sec1.key              # BEGIN EC PRIVATE KEY

# a CA nobody signed the broker certificate with
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days $days \
  -subj "/CN=ilagent-mtls-unrelated-ca" -keyout "$work/other.key" -out other-ca.pem \
  -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign"
rm -f ca.srl
