#!/usr/bin/env bash
# Install the pinned Zig toolchain after verifying its sha256 (ROADMAP-2
# goal 178). Pins live in toolchain/zig.sha256.
#
#   scripts/install-zig.sh [dest]          download, verify, extract, put on PATH
#   scripts/install-zig.sh --verify FILE KEY   only check FILE against KEY's pin
#
# Downloads are HTTPS-only. A hash mismatch exits 1 and installs nothing.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
pins="$here/toolchain/zig.sha256"

sha256() {
  # Git Bash's sha256sum prefixes the hash with `\` when the path holds a
  # backslash (Windows temp dirs); strip it so the pin comparison works.
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1 | tr -d '\\'
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

pin_for() { # key -> "sha file"
  local line
  line="$(grep -E "^$1 " "$pins" || true)"
  [ -n "$line" ] || { echo "install-zig: no pin for $1 in toolchain/zig.sha256" >&2; exit 1; }
  echo "$line" | cut -d' ' -f2,3
}

verify() { # file key
  local want got
  want="$(pin_for "$2" | cut -d' ' -f1)"
  got="$(sha256 "$1")"
  if [ "$got" != "$want" ]; then
    echo "install-zig: sha256 mismatch for $2: got $got, pinned $want" >&2
    exit 1
  fi
  echo "install-zig: $2 verified ($got)"
}

if [ "${1:-}" = "--verify" ]; then
  verify "$2" "$3"
  exit 0
fi

version="$(grep -E '^ZIG_VERSION ' "$pins" | cut -d' ' -f2)"
case "$(uname -m)" in
  x86_64|amd64) arch=x86_64 ;;
  arm64|aarch64) arch=aarch64 ;;
  *) echo "install-zig: unsupported arch $(uname -m)" >&2; exit 1 ;;
esac
case "$(uname -s)" in
  Linux) os=linux ;;
  Darwin) os=macos ;;
  MINGW*|MSYS*|CYGWIN*|Windows_NT) os=windows ;;
  *) echo "install-zig: unsupported OS $(uname -s)" >&2; exit 1 ;;
esac
key="$arch-$os"
file="$(pin_for "$key" | cut -d' ' -f2)"
dest="${1:-${RUNNER_TEMP:-/tmp}/zig}"
mkdir -p "$dest"
curl --proto '=https' --tlsv1.2 -fsSL -o "$dest/$file" "https://ziglang.org/download/$version/$file"
verify "$dest/$file" "$key"
case "$file" in
  *.zip)
    # Windows runners' Git Bash ships no unzip; 7-Zip is preinstalled there.
    if command -v unzip >/dev/null 2>&1; then unzip -q -o "$dest/$file" -d "$dest"
    elif command -v 7z >/dev/null 2>&1; then 7z x -y -bd -o"$dest" "$dest/$file" >/dev/null
    else powershell.exe -NoProfile -Command "Expand-Archive -Force -LiteralPath '$dest/$file' -DestinationPath '$dest'"
    fi ;;
  *) tar -xJf "$dest/$file" -C "$dest" ;;
esac
bin="$dest/${file%.tar.xz}"
bin="${bin%.zip}"
"$bin/zig" version | grep -qx "$version" || { echo "install-zig: extracted zig is not $version" >&2; exit 1; }
if [ -n "${GITHUB_PATH:-}" ]; then echo "$bin" >> "$GITHUB_PATH"; fi
echo "install-zig: zig $version at $bin"
