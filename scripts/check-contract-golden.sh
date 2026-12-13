#!/usr/bin/env bash
# ROADMAP-2 goal 196 (CONTRACT-V3 §8): the Contract v3 golden files are the
# same bytes in both repos. Checks this repo's files against the pinned
# hashes in tests/fixtures/contract-v3/SHA256SUMS and, given a pledgejs
# checkout, that its copies under
# packages/bundler-pledgepack/test/fixtures/contract-v3/ are byte-identical.
#
#   scripts/check-contract-golden.sh [PLEDGEJS_DIR]
#
# Exit 1 on any difference (or a missing pledgejs copy when a pledgejs dir
# is given). CI's `contract-v3-golden` job runs it with pledgejs checked out.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
dir="$here/tests/fixtures/contract-v3"

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

fail=0
while read -r want name; do
  [ -n "${name:-}" ] || continue
  got="$(sha256 "$dir/$name")"
  if [ "$got" != "$want" ]; then
    echo "check-contract-golden: $name is $got, SHA256SUMS pins $want" >&2
    fail=1
  else
    echo "check-contract-golden: $name matches its pin"
  fi
  if [ -n "${1:-}" ]; then
    theirs="$1/packages/bundler-pledgepack/test/fixtures/contract-v3/$name"
    if [ ! -f "$theirs" ]; then
      echo "check-contract-golden: pledgejs has no $name" >&2
      fail=1
    elif ! cmp -s "$dir/$name" "$theirs"; then
      echo "check-contract-golden: pledgejs's $name differs from pledgepack's" >&2
      fail=1
    else
      echo "check-contract-golden: pledgejs's $name is byte-identical"
    fi
  fi
done < "$dir/SHA256SUMS"
exit "$fail"
