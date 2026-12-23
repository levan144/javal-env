#!/bin/sh
# Signs a version list with openssl alone, so that nothing which was built or
# downloaded for the build ever sees the official key.
#
#   KEY=<hex> scripts/sign-registry.sh <index.json>
#
# KEY is what `jve registry keygen` wrote. Writes <index.json>.sig, the same
# as `jve registry sign` does.
set -eu
umask 077
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

# An Ed25519 private key in DER is this header and the 32 bytes.
printf '302e020100300506032b657004220420%s' "$KEY" | tr -d "[:space:]" | tr a-f A-F | basenc --base16 -d |
    openssl pkey -inform DER -out "$dir/key.pem"
id=$(openssl pkey -in "$dir/key.pem" -pubout -outform DER | tail -c 32 | sha256sum | cut -c1-16)
openssl pkeyutl -sign -rawin -inkey "$dir/key.pem" -in "$1" -out "$dir/signature"
printf '{"signatures":[{"key_id":"%s","signature":"%s"}]}\n' \
    "$id" "$(od -An -v -tx1 "$dir/signature" | tr -d ' \n')" >"$1.sig"
