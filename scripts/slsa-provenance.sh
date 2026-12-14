#!/usr/bin/env bash
# ROADMAP goal 79 / SECURITY-100 #81: write a SLSA v1 provenance predicate
# for every release artifact in <dir> and attach it with cosign (keyless,
# GitHub OIDC). Runs only inside the release workflow; it needs
# `id-token: write`, the GITHUB_* env and an installed cosign.
#   scripts/slsa-provenance.sh <artifacts-dir>
set -euo pipefail
DIR="$1"
: "${GITHUB_REPOSITORY:?run inside GitHub Actions}"
PRED="$(mktemp)"
subjects=""
for f in "$DIR"/*; do
  case "$f" in *.sha256|*.sig|*.pem|*.intoto.jsonl|*.bundle) continue ;; esac
  sum=$(sha256sum "$f" | cut -d' ' -f1)
  subjects="$subjects{\"name\":\"$(basename "$f")\",\"digest\":{\"sha256\":\"$sum\"}},"
done
cat > "$PRED" <<JSON
{
  "buildDefinition": {
    "buildType": "https://github.com/${GITHUB_REPOSITORY}/.github/workflows/release.yml",
    "externalParameters": {
      "workflow": { "ref": "${GITHUB_REF}", "repository": "${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}", "path": ".github/workflows/release.yml" }
    },
    "resolvedDependencies": [
      { "uri": "git+${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}@${GITHUB_REF}", "digest": { "gitCommit": "${GITHUB_SHA}" } }
    ]
  },
  "runDetails": {
    "builder": { "id": "${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}/.github/workflows/release.yml@${GITHUB_REF}" },
    "metadata": { "invocationId": "${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}/attempts/${GITHUB_RUN_ATTEMPT}" }
  }
}
JSON
for f in "$DIR"/*; do
  case "$f" in *.sha256|*.sig|*.pem|*.intoto.jsonl|*.bundle) continue ;; esac
  cosign attest-blob --yes --type slsaprovenance1 --predicate "$PRED" \
    --bundle "$f.intoto.bundle" "$f"
done
echo "subjects: [${subjects%,}]"
