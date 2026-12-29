# shellcheck shell=bash
#
# tape-lock.sh — the tape lock every tapectl harness takes, and the directory
# it lives in (issue #603, ADR-0012 item 333).
#
# One tape user at a time, across processes (#9): the mhvtl gate, the
# lifecycle suite, the acceptance scripts and the profiler each take an flock on
# one file before they touch a drive. That file
# was the fixed name /tmp/tapectl-tape.lock, in a directory every account can
# write, so another account could create it first and hold every tape script
# out. It is now /run/tapectl/tape.lock, and /run/tapectl belongs to the
# account that runs the scripts, mode 0700:
#   - on a host with the tapectl package that is the service user, whom
#     `tapectl rehearse` runs the suite as; /usr/lib/tmpfiles.d/tapectl.conf
#     makes it at every boot. A developer's harness there names a lock of its
#     own with TAPECTL_TAPE_LOCK;
#   - on the dev VM the mhvtl harnesses make it when it is missing
#     (tape_lock_mkdir, below: sudo install -d, never a password prompt).
# An mhvtl rehearsal takes its drive's own lock beside the global one,
# tape.lock.<st node>, in the same directory and under the same checks.
#
# Every check comes before the open, and each refusal goes through the
# caller's own die(), so it reads (and exits) as that script's refusal: the
# directory missing, a symbolic link, not a directory, not the caller's, or
# writable by group or others; the lock itself a symbolic link (#543: `exec
# 9>` would follow it and truncate its target as the invoker).
#
# TAPECTL_TAPE_LOCK names another lock file. It is a test seam, as
# TAPECTL_INSTALL_BIN is (and `tapectl rehearse`'s, in a home of one's own):
# the ungated tests point it into a directory of their
# own, so they never hold the lock a gate on the same host needs, and never
# touch /run. Its directory is checked exactly as /run/tapectl is, and is
# never made by tape_lock_mkdir.
#
# Sourced by every script that takes the lock (tests/script_tape_lock.rs
# names them). No `set -euo pipefail` prologue, so a test can source it
# directly; every function but tape_lock_free (whose status is its answer)
# ends in `return 0`, so a false `[ ]` as its last word never ends a caller
# under `set -e` (#506).

TAPE_LOCK_DIR_DEFAULT=/run/tapectl
# shellcheck disable=SC2034  # read by the scripts that source this file
TAPE_LOCK="${TAPECTL_TAPE_LOCK:-$TAPE_LOCK_DIR_DEFAULT/tape.lock}"

# tape_lock_check LOCK — refuse (the caller's die) unless LOCK's directory is
# a real directory the caller owns that no group or other account can write,
# and LOCK is not a symbolic link. Bash's own tests (-L before -d: -d follows
# a link), never /usr/bin/test (uutils on Ubuntu 26.04, #617).
tape_lock_check() {
    local lock="$1" dir mode me
    dir="$(dirname "$lock")"
    me="$(id -un 2>/dev/null || id -u)"
    if [ -L "$dir" ]; then
        die "$dir, the tape lock's directory, is a symbolic link: it is not followed. Look at who made it, remove it, and run again"
    fi
    if [ ! -e "$dir" ]; then
        die "$dir, the tape lock's directory, does not exist. On a host with the tapectl package it is the service user's, and sudo systemd-tmpfiles --create tapectl.conf makes it; elsewhere it is yours, mode 0700: sudo install -d -m 0700 -o $me -g $(id -gn) $dir"
    fi
    if [ ! -d "$dir" ]; then
        die "$dir, the tape lock's directory, is not a directory. Look at what it is, remove it, and run again"
    fi
    if [ ! -O "$dir" ]; then
        die "$dir, the tape lock's directory, belongs to $(stat -c %U "$dir" 2>/dev/null || echo 'another account'), not to $me: only the operator who runs the tape scripts may own it, or another account could hold the lock. On a host with the tapectl package it is the service user's: run tapectl rehearse, or name a lock of your own, TAPECTL_TAPE_LOCK=DIR/tape.lock with DIR yours and mode 0700. Elsewhere, look at who made $dir and why"
    fi
    mode="$(stat -c %a "$dir" 2>/dev/null)" || mode=""
    case "$mode" in
        '' | *[!0-7]*) die "cannot read the mode of $dir, the tape lock's directory (stat -c %a)" ;;
    esac
    if (( (8#$mode & 8#022) != 0 )); then
        die "$dir, the tape lock's directory, is mode $mode: group or others can write it, so another account could hold the lock or replace it. chmod 0700 $dir, and run again"
    fi
    if [ -L "$lock" ]; then
        die "$lock is a symbolic link: it is not followed. Look at who made it, remove it, and run again"
    fi
    return 0
}

# tape_lock_mkdir LOCK — the mhvtl harnesses' half: when LOCK's directory is
# /run/tapectl and missing, make it (the operator's, mode 0700) with sudo,
# which these harnesses use already; -n, so a sudo that wants a password
# refuses with the command to type rather than waiting on a prompt. A
# directory TAPECTL_TAPE_LOCK names is never made. Then tape_lock_check.
tape_lock_mkdir() {
    local lock="$1" dir me grp
    dir="$(dirname "$lock")"
    if [ "$dir" = "$TAPE_LOCK_DIR_DEFAULT" ] && [ ! -e "$dir" ] && [ ! -L "$dir" ]; then
        me="$(id -un)"; grp="$(id -gn)"
        echo "the tape lock's directory $dir is missing: making it (sudo install -d -m 0700 -o $me -g $grp $dir)" >&2
        sudo -n install -d -m 0700 -o "$me" -g "$grp" "$dir" \
            || die "could not make $dir, the tape lock's directory, without a password prompt: run  sudo install -d -m 0700 -o $me -g $grp $dir  and run again"
    fi
    tape_lock_check "$lock"
    return 0
}

# tape_lock_take FD LOCK [WHY] — tape_lock_check, then open LOCK on file
# descriptor FD (one digit) in THIS shell and hold it (flock -n), or refuse:
# "another process holds the tape lock (LOCK)", then WHY when given.
tape_lock_take() {
    local fd="$1" lock="$2" why="${3:-}"
    case "$fd" in
        [0-9]) ;;
        *) die "tape_lock_take: the file descriptor must be one digit, got '$fd'" ;;
    esac
    tape_lock_check "$lock"
    eval "exec $fd>\"\$lock\"" \
        || die "cannot open the tape lock $lock: it belongs to $(stat -c %U "$lock" 2>/dev/null || echo 'another account'), not to $(id -un). If no tape script is running, remove it (sudo rm $lock) and run again"
    flock -n "$fd" || die "another process holds the tape lock ($lock)${why:+ — $why}"
    return 0
}

# tape_lock_free LOCK — tape_lock_check, then succeed when no process holds
# LOCK, without holding it: for a harness whose child (the lifecycle
# suite) takes it itself, since a parent holding it would deadlock
# the child (flock is per open file description).
tape_lock_free() {
    local lock="$1"
    tape_lock_check "$lock"
    ( flock -n 9 || exit 1 ) 9>"$lock"
}
