#!/usr/bin/env bash
# ROADMAP goal 81 / SECURITY-100 #83: crates.io trusted publishing.
# Trades the GitHub Actions OIDC token for a short-lived crates.io publish
# token (no long-lived API token in secrets) and prints it for
# `CARGO_REGISTRY_TOKEN`. Needs `id-token: write`, and the crate must have
# this repository + workflow configured as a trusted publisher on
# crates.io first (a manual, owner-only step).
#   export CARGO_REGISTRY_TOKEN=$(bash scripts/crates-io-trusted-token.sh)
set -euo pipefail
: "${ACTIONS_ID_TOKEN_REQUEST_URL:?needs id-token: write}"
OIDC=$(curl -sSf -H "Authorization: Bearer ${ACTIONS_ID_TOKEN_REQUEST_TOKEN}" \
  "${ACTIONS_ID_TOKEN_REQUEST_URL}&audience=crates.io" | jq -r .value)
curl -sSf -X POST https://crates.io/api/v1/trusted_publishing/tokens \
  -H 'Content-Type: application/json' \
  -d "{\"jwt\":\"${OIDC}\"}" | jq -r .token
