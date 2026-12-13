#!/usr/bin/env bash
# ROADMAP-2 goal 182: two release builds of the same commit, from two
# different directories, must give the same `pledge` binary on Linux.
#
#   scripts/repro-binary.sh <work-dir> [cargo build args...]
#
# Default build args: --release --locked -p pledgepack-cli. The committed
# tree (`git archive HEAD`, so local edits do not count) is unpacked twice,
# at paths of different lengths, and each copy is built with its own target
# dir. Paths that end up in the binary (panic locations, file!()) are
# remapped to fixed prefixes and SOURCE_DATE_EPOCH is the commit time, so
# the only allowed difference between the two copies is none. Exit 1 lists
# the two hashes when they differ; the binaries are kept in <work-dir> for
# diffoscope.
#
# Linux only: MSVC links embed a timestamp and the PDB path, and Mach-O
# binaries carry a UUID, so those platforms need their own flags first.
set -euo pipefail

if [ $# -lt 1 ]; then
  echo "usage: scripts/repro-binary.sh <work-dir> [cargo build args...]" >&2
  exit 2
fi
WORK="$1"
shift
ARGS=("$@")
if [ ${#ARGS[@]} -eq 0 ]; then
  ARGS=(--release --locked -p pledgepack-cli)
fi
# Output dir of the profile: `--profile X` builds into target/X, `dev` into
# target/debug, `--release` (the default here) into target/release.
PROFILE=debug
for ((i = 0; i < ${#ARGS[@]}; i++)); do
  [ "${ARGS[$i]}" = "--release" ] && PROFILE=release
done
for ((i = 0; i < ${#ARGS[@]}; i++)); do
  if [ "${ARGS[$i]}" = "--profile" ] && [ $((i + 1)) -lt ${#ARGS[@]} ]; then
    PROFILE="${ARGS[$((i + 1))]}"
  fi
done
[ "$PROFILE" = "dev" ] && PROFILE=debug

ROOT=$(cd "$(dirname "$0")/.." && pwd)
COMMIT=$(git -C "$ROOT" rev-parse HEAD)
SOURCE_DATE_EPOCH=$(git -C "$ROOT" log -1 --format=%ct HEAD)
export SOURCE_DATE_EPOCH
CARGO_HOME_DIR=${CARGO_HOME:-$HOME/.cargo}
RUSTUP_HOME_DIR=${RUSTUP_HOME:-$HOME/.rustup}

rm -rf "$WORK"
mkdir -p "$WORK"
WORK=$(cd "$WORK" && pwd)

build_copy() {
  local dir="$1"
  mkdir -p "$dir"
  git -C "$ROOT" archive --format=tar "$COMMIT" | tar -x -C "$dir"
  (
    cd "$dir"
    export CARGO_TARGET_DIR="$dir/target"
    export CARGO_INCREMENTAL=0
    export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$dir=/build/pledgepack --remap-path-prefix=$CARGO_HOME_DIR=/cargo --remap-path-prefix=$RUSTUP_HOME_DIR=/rustup"
    cargo build "${ARGS[@]}"
  )
}

A="$WORK/a/pledgepack"
B="$WORK/copy-b/nested/pledgepack"
echo "repro-binary: building $COMMIT in $A"
build_copy "$A"
echo "repro-binary: building $COMMIT in $B"
build_copy "$B"

BIN_A="$A/target/$PROFILE/pledge"
BIN_B="$B/target/$PROFILE/pledge"
cp "$BIN_A" "$WORK/pledge.a"
cp "$BIN_B" "$WORK/pledge.b"
HASH_A=$(sha256sum "$BIN_A" | cut -d' ' -f1)
HASH_B=$(sha256sum "$BIN_B" | cut -d' ' -f1)
echo "repro-binary: a $HASH_A ($(wc -c < "$BIN_A") bytes)"
echo "repro-binary: b $HASH_B ($(wc -c < "$BIN_B") bytes)"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "### Reproducible binary ($COMMIT)"
    echo "- a: \`$HASH_A\`"
    echo "- b: \`$HASH_B\`"
  } >> "$GITHUB_STEP_SUMMARY"
fi
if [ "$HASH_A" != "$HASH_B" ]; then
  echo "repro-binary: the two builds differ; compare $WORK/pledge.a and $WORK/pledge.b (diffoscope)" >&2
  exit 1
fi
echo "repro-binary: identical"
