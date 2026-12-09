#!/usr/bin/env bash
# Prove a tapectl binary runs on a CPU without AVX (ADR-0012 item 339, the 2026-12-08
# review's REL-1). Every release asset up to 2.2.0 died with SIGILL at the first command
# that opens a catalog on such a CPU (home2's Westmere is one), and `--version`, the only
# thing the release job ran, never reaches that code. This runs the binary under qemu's
# user-mode emulator as a Westmere (SSE4.2, AES, no AVX) and has it open a catalog: `init`
# in a throwaway home.
#
#   scripts/prove-static-asset.sh BIN                 # must succeed
#   scripts/prove-static-asset.sh --expect-sigill BIN # must die with SIGILL (the control)
#
# The control is the v2.2.0 asset: the probe that passes a good build must fail it, or the
# emulator is not refusing AVX and the pass proves nothing.
set -euo pipefail

expect=ok
if [ "${1:-}" = --expect-sigill ]; then
  expect=sigill
  shift
fi
[ $# -eq 1 ] || { echo "usage: $0 [--expect-sigill] BIN" >&2; exit 2; }
bin=$1
[ -x "$bin" ] || { echo "$0: $bin is not an executable file" >&2; exit 2; }

qemu=$(command -v qemu-x86_64-static || command -v qemu-x86_64 || true)
[ -n "$qemu" ] || { echo "$0: needs qemu-x86_64 (apt install qemu-user)" >&2; exit 2; }

home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
rc=0
HOME="$home" TAPECTL_HOME_POINTER=/nonexistent \
  timeout 600 "$qemu" -cpu Westmere "$bin" --home "$home/h" \
  init --operator probe --no-escrow >"$home/out" 2>&1 || rc=$?
# qemu reports the guest's SIGILL as its own death by signal 4 (exit 132), or as
# "uncaught target signal 4" with a core-dump status.
sigill=0
if [ "$rc" = 132 ] || grep -F 'target signal 4' "$home/out" >/dev/null; then
  sigill=1
fi

case "$expect" in
  ok)
    if [ "$rc" != 0 ]; then
      echo "::error::$bin failed on an emulated Westmere (no AVX): exit $rc"
      [ "$sigill" = 0 ] || echo "::error::it executed an instruction that CPU lacks (SIGILL)"
      tail -5 "$home/out"
      exit 1
    fi
    [ -f "$home/h/tapectl.db" ] || { echo "::error::init exited 0 but made no catalog"; exit 1; }
    echo "ok: $bin opened a catalog on an emulated Westmere (no AVX)"
    ;;
  sigill)
    if [ "$sigill" != 1 ]; then
      echo "::error::the control $bin did not die with SIGILL (exit $rc): the emulator is not refusing AVX, so a pass would prove nothing"
      tail -5 "$home/out"
      exit 1
    fi
    echo "ok: the control $bin dies with SIGILL on an emulated Westmere, as it should"
    ;;
esac
