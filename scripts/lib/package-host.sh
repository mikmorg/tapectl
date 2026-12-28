# shellcheck shell=bash
#
# package-host.sh: what package-mhvtl.sh and upgrade-mhvtl.sh share. Both work
# a real tapectl package on this machine, against mhvtl.
#
# Every command that touches the machine goes through run, run_to, refused, on_tty,
# makes or truth. With DRY=1 each of them prints what it would do and does nothing, so
# `--dry-run` prints the plan from the same lines a real run executes
# (tests/package_mhvtl_scenario.rs runs it with every such program stubbed, and
# parses each tapectl line it prints with this build's own command line).
#
# The caller sets SCENARIO (its name), DRY (0 or 1), RUN (its folder), DEVICE,
# REPO, and defines die().

TAPECTL=/usr/bin/tapectl
OP=/usr/bin/tapectl-op
# shellcheck disable=SC2034 # both scenarios read it
ETC=/etc/tapectl
SVC_USER=tapectl
TIMERS="tapectl-backup.timer tapectl-audit.timer tapectl-drive-poll.timer"

# show CMD...: the command as it could be typed.
show() {
    local w out='   $'
    for w in "$@"; do
        case "$w" in
            '' | *[!A-Za-z0-9_./:=@%+,\<\>-]*) out+=" '${w//\'/\'\\\'\'}'" ;;
            *) out+=" $w" ;;
        esac
    done
    printf '%s\n' "$out"
}
run() { show "$@"; [ "$DRY" = 1 ] || "$@"; }

# run_to FILE CMD...: its output, both streams, in FILE; shown when it fails.
run_to() {
    local out="$1" rc; shift
    show "$@"
    [ "$DRY" = 1 ] && return 0
    "$@" </dev/null >"$out" 2>&1; rc=$?
    [ "$rc" = 0 ] || { echo "exit $rc:"; tail -n 40 "$out"; }
    return "$rc"
}

# refused FILE TEXT CMD...: it must fail, and say TEXT.
refused() {
    local out="$1" text="$2" rc; shift 2
    show "$@"
    echo "     must be refused, saying: $text"
    [ "$DRY" = 1 ] && return 0
    "$@" </dev/null >"$out" 2>&1; rc=$?
    [ "$rc" != 0 ] || { echo "it was not refused:"; tail -n 20 "$out"; return 1; }
    grep -F -- "$text" "$out" >/dev/null || { echo "exit $rc, and it does not say so:"; tail -n 20 "$out"; return 1; }
}

# on_tty FILE RULES CMD...: on a terminal of its own, its questions answered by
# RULES (tests/common/script_tty.py).
on_tty() {
    local out="$1" rules="$2" rc; shift 2
    show "$@"
    [ "$DRY" = 1 ] && return 0
    python3 "$REPO/tests/common/script_tty.py" "$rules" "$@" >"$out" 2>&1; rc=$?
    [ "$rc" = 0 ] || { echo "exit $rc:"; tail -n 40 "$out"; }
    return "$rc"
}
# Enter at every question: the default, which never erases, mints or removes.
# (Read by both scenarios.)
# shellcheck disable=SC2034
ENTER='[["\\]: *$", [""]], ["\\] *$", [""]]]'

# truth WHAT CMD...: a look at the machine that must come out true.
truth() {
    local what="$1"; shift
    echo "     must hold: $what"
    [ "$DRY" = 1 ] || "$@" || { echo "it does not hold: $what"; return 1; }
}
says() { truth "$1 says: $2" grep -qF -- "$2" "$1"; }
# makes WHAT CMD...: files of this run's own folder.
makes() {
    local what="$1"; shift
    echo "     makes: $what"
    [ "$DRY" = 1 ] || "$@" || { echo "that failed: $what"; return 1; }
}

# in_group CMD...: as a login that already has the group setup put the operator
# in; this shell began before it did.
in_group() { sg tapectl-ops -c "$(printf '%q ' "$@")"; }
in_group_to() {
    local out="$1"; shift
    show "$@"
    [ "$DRY" = 1 ] && return 0
    in_group "$@" </dev/null >"$out" 2>&1 || { local rc=$?; echo "exit $rc:"; tail -n 40 "$out"; return "$rc"; }
}

# ---------- small looks ----------
installed_version() { dpkg-query -W -f='${Version}' tapectl 2>/dev/null; }
installed_is() { [ "$(installed_version)" = "$1" ] && "$TAPECTL" --version | grep -F "tapectl $1 " >/dev/null; }
is_there() { sudo ls -d -- "$1" >/dev/null 2>&1; }
is_gone() { ! is_there "$1"; }
timers_are() { # timers_are active|inactive
    local t
    for t in $TIMERS; do
        [ "$(systemctl is-active "$t")" = "$1" ] || { echo "$t is $(systemctl is-active "$t")"; return 1; }
    done
}
volume_is() { # volume_is LABEL STATUS
    [ "$("$OP" volume info "$1" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')" = "$2" ]
}
schema_of() { # the catalog's schema version, read only, as the service user
    sudo -u "$SVC_USER" -H python3 -c 'import sqlite3, sys
print(sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True, timeout=10).execute("PRAGMA user_version").fetchone()[0])' "$1"
}

# way_back_lines FILE: the commands `tapectl setup --system` printed under "To go
# back to X, ...", in its order.
way_back_lines() {
    awk '
        /To go back to / { on = 1; next }
        !on { next }
        { line = $0; sub(/\r$/, "", line); sub(/^[ \t]+/, "", line) }
        line ~ /^(sha256sum|sudo|tapectl-op|tapectl) / { print line; next }
        line ~ /^this one only if / { next }
        { exit }' "$1"
}

# ---------- preconditions ----------
# The three refusals both scenarios make before anything else, in this order.
refuse_all_but_mhvtl() {
    local f real is_mhvtl=0
    [ "${TAPECTL_MHVTL:-}" = 1 ] || die "TAPECTL_MHVTL=1 not set: this scenario installs a package, writes tapes and runs only against mhvtl"
    [ -n "$DEVICE" ] || die "--device not given: name the mhvtl drive (e.g. /dev/tape/by-id/scsi-XYZZY_A1-nst); there is no default"
    [ -e "$DEVICE" ] || die "$DEVICE does not exist"
    real="$(readlink -f "$DEVICE")"
    for f in /dev/tape/by-id/*XYZZY*-nst; do
        [ -e "$f" ] && [ "$(readlink -f "$f")" = "$real" ] && is_mhvtl=1
    done
    [ "$is_mhvtl" = 1 ] || die "$DEVICE ($real) is not an mhvtl drive (no /dev/tape/by-id/*XYZZY*-nst names it): refusing"
}
need_programs() {
    local bin
    for bin in "$@"; do command -v "$bin" >/dev/null || die "required program missing: $bin"; done
    sudo -n true 2>/dev/null || die "sudo needs a password here, and this scenario runs unattended"
}

# ---------- the package ----------
BUILD_LOCK=/scratch/tapectl-build.lock

# build_package CHECKOUT VERSION OUT: a debug build under the shared build lock,
# then the package made by that checkout's own build.sh.
build_package() {
    run env -C "$1" CARGO_TARGET_DIR="$TARGET" CARGO_PROFILE_DEV_DEBUG=0 \
        flock -w 1200 -E 99 "$BUILD_LOCK" cargo build --locked --quiet \
        || { echo "the build failed (exit 99: $BUILD_LOCK was not free in 20 minutes)"; return 1; }
    run "$1/packaging/build.sh" --binary "$TARGET/debug/tapectl" --version "$2" --out "$3" \
        ${AGE_DIR:+--age-dir "$AGE_DIR"} || return 1
    truth "$3/tapectl_$2_amd64.deb is there" test -s "$3/tapectl_$2_amd64.deb"
}
version_of() { sed -n 's/^version *= *"\(.*\)"/\1/p' "$1/Cargo.toml" | head -n 1; }

# ---------- the check harness (the gate's shape) ----------
declare -A RESULT
CHECKS=()
check() { # check NAME FUNCTION [ARGS...]: a failure ends the scenario
    local name="$1"; shift
    CHECKS+=("$name")
    if [ "$DRY" = 1 ]; then echo "[$name]"; "$@"; return 0; fi
    if "$@" >"$RUN/check-$name.txt" 2>&1; then RESULT[$name]=PASS; else RESULT[$name]=FAIL; fi
    echo "  [$name] ${RESULT[$name]}"
    if [ "${RESULT[$name]}" != PASS ]; then
        sed 's/^/      /' "$RUN/check-$name.txt"
        echo "$SCENARIO: RED at $name, check ${#CHECKS[@]}; what each check did is in $RUN/check-*.txt"
        exit 1
    fi
}
