#!/usr/bin/env bash
# ROADMAP goal 87 / SECURITY-100 #89: verify the release binary's hardening.
#   Linux:   PIE (ELF type DYN), full RELRO (GNU_RELRO + BIND_NOW), NX stack
#   macOS:   PIE flag in the Mach-O header
#   Windows: Control Flow Guard + DYNAMIC_BASE + NX_COMPAT in the PE header
#            (CFG comes from `-C control-flow-guard`, set in release.yml)
#   scripts/check-hardening.sh <binary>
set -euo pipefail
BIN="$1"
fail() { echo "hardening: $*" >&2; exit 1; }
case "$(uname -s)" in
  Linux)
    readelf -h "$BIN" | grep -q 'Type:.*DYN' || fail "not PIE"
    readelf -l "$BIN" | grep -q GNU_RELRO || fail "no RELRO segment"
    readelf -d "$BIN" | grep -Eq 'BIND_NOW|FLAGS.*NOW' || fail "partial RELRO (no BIND_NOW)"
    readelf -lW "$BIN" | grep GNU_STACK | grep -vq 'RWE' || fail "executable stack"
    ;;
  Darwin)
    otool -hv "$BIN" | grep -q PIE || fail "not PIE"
    ;;
  MINGW*|MSYS*|CYGWIN*)
    python - "$BIN" <<'PY' || fail "PE flags"
import struct, sys
d = open(sys.argv[1], 'rb').read()
pe = struct.unpack_from('<I', d, 0x3C)[0]
opt = pe + 24
dll = struct.unpack_from('<H', d, opt + 70)[0]
need = {0x0040: 'DYNAMIC_BASE', 0x0100: 'NX_COMPAT', 0x4000: 'GUARD_CF'}
missing = [n for bit, n in need.items() if not dll & bit]
if missing:
    sys.exit('missing ' + ', '.join(missing))
PY
    ;;
esac
echo "hardening OK: $BIN"
