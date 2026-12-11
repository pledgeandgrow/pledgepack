#!/usr/bin/env bash
# ROADMAP goal 84 / SECURITY-100 #86: a crate version newly added to
# Cargo.lock (vs the base ref) must have been published at least
# MIN_AGE_DAYS days ago — fresh releases are the window in which a
# compromised publish is usually caught and yanked.
#   scripts/check-dependency-age.sh <base-ref> [min-age-days]
set -euo pipefail
BASE="${1:-origin/main}"
MIN_AGE_DAYS="${2:-7}"
pkgs() { awk '/^name = /{n=$3} /^version = /{print n"@"$3}' | tr -d '"' | sort -u; }
NEW=$(comm -13 <(git show "$BASE:Cargo.lock" 2>/dev/null | pkgs) <(pkgs < Cargo.lock))
[ -z "$NEW" ] && { echo "no new crate versions"; exit 0; }
now=$(date -u +%s)
bad=0
for nv in $NEW; do
  name=${nv%@*}; ver=${nv#*@}
  # Workspace crates are not on crates.io.
  case "$name" in pledgepack-*|test-plugin-guest) continue ;; esac
  created=$(curl -sSf -A "pledgepack-ci (dependency-age check)" \
    "https://crates.io/api/v1/crates/$name/$ver" | jq -r '.version.created_at // empty') || created=""
  if [ -z "$created" ]; then echo "?? $nv: not found on crates.io"; bad=1; continue; fi
  age=$(( (now - $(date -u -d "$created" +%s)) / 86400 ))
  if [ "$age" -lt "$MIN_AGE_DAYS" ]; then
    echo "TOO NEW $nv: published $age day(s) ago (< $MIN_AGE_DAYS)"; bad=1
  else
    echo "ok $nv ($age days)"
  fi
done
exit $bad
