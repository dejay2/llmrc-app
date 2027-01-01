#!/usr/bin/env bash
# Makes a key for updates that is only for this test run. The first line is built
# into llmrc in place of the owner's, and the second one is for the tests to sign
# with:
#   eval "$(tests/throwaway-key.sh)" && cargo test -- --include-ignored
set -euo pipefail
openssl=${OPENSSL:-openssl}
der=$(mktemp)
trap 'rm -f "$der"' EXIT
hex() { tail -c 32 | od -An -v -tx1 | tr -d ' \r\n'; }
"$openssl" genpkey -algorithm ed25519 -outform DER -out "$der"
echo "export LLMRC_UPDATE_PUBLIC=$("$openssl" pkey -inform DER -in "$der" -pubout -outform DER | hex)"
echo "export LLMRC_TEST_UPDATE_KEY=$(hex < "$der")"
