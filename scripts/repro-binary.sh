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

# The remap flags name the copy's directory, so they must not go through
# RUSTFLAGS: cargo hashes RUSTFLAGS into each crate's -C metadata, which
# feeds symbol hashes and TypeIds, and the two copies would differ by
# construction. A rustc wrapper (one path for both copies) adds them
# instead, out of cargo's sight. C code built by cc-rs gets the same
# remapping through CFLAGS (file paths in __FILE__ and friends).
WRAPPER="$WORK/rustc-remap.sh"
cat > "$WRAPPER" <<'WRAP'
#!/usr/bin/env bash
rustc="$1"
shift
exec "$rustc" "$@" \
  "--remap-path-prefix=$REPRO_SRC_DIR=/build/pledgepack" \
  "--remap-path-prefix=$REPRO_CARGO_HOME=/cargo" \
  "--remap-path-prefix=$REPRO_RUSTUP_HOME=/rustup"
WRAP
chmod +x "$WRAPPER"

build_copy() {
  local dir="$1"
  mkdir -p "$dir"
  git -C "$ROOT" archive --format=tar "$COMMIT" | tar -x -C "$dir"
  (
    cd "$dir"
    export CARGO_TARGET_DIR="$dir/target"
    export CARGO_INCREMENTAL=0
    export RUSTC_WRAPPER="$WRAPPER"
    export REPRO_SRC_DIR="$dir" REPRO_CARGO_HOME="$CARGO_HOME_DIR" REPRO_RUSTUP_HOME="$RUSTUP_HOME_DIR"
    local prefix_map="-ffile-prefix-map=$dir=/build/pledgepack -ffile-prefix-map=$CARGO_HOME_DIR=/cargo"
    export CFLAGS="${CFLAGS:-} $prefix_map" CXXFLAGS="${CXXFLAGS:-} $prefix_map"
    # The native library the way release.yml builds it. Left to
    # native-sys's build script, `zig build` runs in Debug mode, whose
    # self-hosted backend does not give byte-identical code across runs.
    "${ZIG_EXECUTABLE:-zig}" build -Doptimize=ReleaseFast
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
  # Where they differ, so the log alone points at the cause: differing
  # bytes per ELF section, and strings found in only one binary.
  if command -v readelf >/dev/null 2>&1 && command -v python3 >/dev/null 2>&1; then
    readelf -W -S "$BIN_A" > "$WORK/sections.txt" || true
    python3 - "$BIN_A" "$BIN_B" "$WORK/sections.txt" >&2 <<'PY' || true
import re, sys
a, b = open(sys.argv[1], 'rb').read(), open(sys.argv[2], 'rb').read()
secs = []
for line in open(sys.argv[3]):
    m = re.match(r'\s*\[\s*\d+\]\s+(\S+)\s+\S+\s+[0-9a-f]+\s+([0-9a-f]+)\s+([0-9a-f]+)', line)
    if m:
        secs.append((m.group(1), int(m.group(2), 16), int(m.group(3), 16)))
hits, first = {}, {}
for i in range(min(len(a), len(b))):
    if a[i] != b[i]:
        name = next((n for n, o, z in secs if o <= i < o + z), '(no section)')
        hits[name] = hits.get(name, 0) + 1
        first.setdefault(name, i)
print('repro-binary: differing bytes by section:')
for name, n in sorted(hits.items(), key=lambda kv: -kv[1]):
    o = first[name]
    print(f'  {name}: {n} byte(s), first at {o:#x}: a={a[o:o+32].hex()} b={b[o:o+32].hex()}')
PY
  fi
  diff <(strings -n 8 "$BIN_A" | sort -u) <(strings -n 8 "$BIN_B" | sort -u) | head -40 >&2 || true
  exit 1
fi
echo "repro-binary: identical"
