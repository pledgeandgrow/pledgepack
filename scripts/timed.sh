#!/usr/bin/env bash
# ROADMAP-2 goal 149: run a command and fail when it takes longer than a
# threshold. CI's `release-build-time` job wraps the release build with it,
# so the build time is tracked against the limit on every run instead of
# only being noticed when a job times out.
#
#   scripts/timed.sh --max-seconds N [--label NAME] [--record FILE] -- cmd [args...]
#
# Exit status: the command's own status when it fails; 3 when it succeeded
# but took longer than N seconds; 0 otherwise. The elapsed time is printed,
# appended to $GITHUB_STEP_SUMMARY when set, and appended as one
# `label<TAB>seconds<TAB>max<TAB>status` line to --record FILE.
set -euo pipefail

max=""
label="command"
record=""
while [ $# -gt 0 ]; do
  case "$1" in
    --max-seconds) max="$2"; shift 2 ;;
    --label) label="$2"; shift 2 ;;
    --record) record="$2"; shift 2 ;;
    --) shift; break ;;
    *) echo "timed.sh: unknown option $1" >&2; exit 2 ;;
  esac
done
if ! [[ "$max" =~ ^[0-9]+$ ]] || [ $# -eq 0 ]; then
  echo "usage: scripts/timed.sh --max-seconds N [--label NAME] [--record FILE] -- cmd [args...]" >&2
  exit 2
fi

start=$(date +%s)
set +e
"$@"
code=$?
set -e
elapsed=$(( $(date +%s) - start ))

status="ok"
if [ "$code" -ne 0 ]; then
  status="failed ($code)"
elif [ "$elapsed" -gt "$max" ]; then
  status="over limit"
fi
line="$label: ${elapsed}s (limit ${max}s) — $status"
echo "timed.sh: $line"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  echo "- $line" >> "$GITHUB_STEP_SUMMARY"
fi
if [ -n "$record" ]; then
  printf '%s\t%s\t%s\t%s\n' "$label" "$elapsed" "$max" "$status" >> "$record"
fi
if [ "$code" -ne 0 ]; then
  exit "$code"
fi
if [ "$elapsed" -gt "$max" ]; then
  echo "timed.sh: $label took ${elapsed}s, over the ${max}s limit" >&2
  exit 3
fi
