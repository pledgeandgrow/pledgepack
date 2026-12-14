#!/usr/bin/env bash
# ROADMAP goal 38 / CONTRACT §7: build the reproducibility fixture with the
# given `pledge` binary into <out>. Used by CI on two OSes; the trees are
# then compared with `pledge verify-dist <a> --against <b>`.
#   scripts/repro-build.sh <pledge-binary> <out-dir>
set -euo pipefail
PLEDGE="$1"
OUT="$2"
WORK=$(mktemp -d)
cp -R "$(dirname "$0")/../tests/fixtures/repro/." "$WORK/"
# Normalize line endings so a CRLF checkout builds the same bytes.
find "$WORK" -type f \( -name '*.ts' -o -name '*.tsx' -o -name '*.json' -o -name '*.css' \) \
  -exec sed -i.bak 's/\r$//' {} \; -exec rm -f {}.bak \;
export SOURCE_DATE_EPOCH=0
(cd "$WORK" && "$PLEDGE" --policy .pledge/build-policy.json build)
rm -rf "$OUT"
mkdir -p "$(dirname "$OUT")"
cp -R "$WORK/dist" "$OUT"
