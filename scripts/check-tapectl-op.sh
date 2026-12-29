#!/usr/bin/env bash
# check-tapectl-op.sh: issue #432's proof for the tapectl-op wrapper, with NO
# tape, no mhvtl and no real tapectl: it copies the installed wrapper, changes
# the one line that names the program to a probe that reports its own CPU and I/O
# priority, and runs the copy through the real sudo.
#
# What it proves, each with its own PASS/FAIL line:
#
#   copy       the copy differs from the installed wrapper in that one line
#   raised     every tape command (volume write/resume/verify/..., restore ...,
#              cartridge erase, collection run, drive poll) runs at the host
#              file's nice value and I/O class, wherever the global options stand
#   plain      every other command, and a LABEL that merely equals a tape
#              subcommand's name (`volume info write`), runs at the caller's own
#              priority. This is the positive control for "raised"
#   off        an empty TAPECTL_TAPE_NICE in the host's file never raises
#   config     every command, raised or plain, is given --config
#              /etc/tapectl/config.toml, unless the operator names an archive
#              with --home or --config; and the caller's TAPECTL_HOME reaches none
#   parity     a raised command runs as the same user with the same HOME, USER,
#              LOGNAME and groups as `sudo -u tapectl -H` (the groups open the drive)
#   fallback   with root's sudo unavailable a tape command still RUNS, at normal
#              priority, and says so on stderr
#   names      every tape subcommand the wrapper names exists in the installed
#              tapectl, and --config and --home are its only global options that
#              take a value
#
# Needs: the tapectl package (or --wrapper and --tapectl), sudo without a
# password, the service user `tapectl`, runuser and ionice (util-linux). It
# writes only under a temporary directory it removes.
#
# Usage: scripts/check-tapectl-op.sh [--wrapper FILE] [--tapectl BINARY] [--keep]
#        scripts/check-tapectl-op.sh --list    print each command it would run
# Run it from a shell at NORMAL priority (it refuses otherwise: "plain" and
# "raised" would be the same).
# Exit: 0 all pass, 1 a check failed, 2 a precondition failed.
set -uo pipefail

SVC_USER=tapectl
WRAPPER=/usr/bin/tapectl-op
BIN=/usr/bin/tapectl
CONFIG=/etc/tapectl/config.toml
NICE=-10
IONICE="-c2 -n0"
KEEP=0 LIST=0
die() { echo "check-tapectl-op: PRECONDITION FAILED: $*" >&2; exit 2; }
while [ $# -gt 0 ]; do
  case "$1" in
    --wrapper) WRAPPER="${2:-}"; shift 2 ;;
    --tapectl) BIN="${2:-}"; shift 2 ;;
    --keep) KEEP=1; shift ;;
    --list) LIST=1; shift ;;
    -h|--help) sed -n '2,/^set -uo pipefail/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1 (--help lists them)" ;;
  esac
done

# Every command line the checks give the wrapper, and what each must come out as.
RAISED=(
  "volume write L1 --device /dev/x --yes"
  "volume resume L1"
  "volume verify L1 --full --json"
  "volume read-slices u --from L1"
  "volume compact-read L1"
  "volume init L1 --device /dev/x"
  "volume init write"
  "volume identify --device /dev/x"
  "restore unit u"
  "restore file u f"
  "restore volume L1"
  "restore raw-volume L1 /out"
  "cartridge erase --device /dev/x"
  "collection run keepsake"
  "drive poll"
  "drive eject"
  "catalog rebuild --from-volume --key /k --device /dev/x"
  "--home /x --quiet volume write L1"
  "--home=/x volume write L1"
  "-qy volume write L1"
  "--json --home /x -v volume verify L1"
  "--config /c/config.toml volume resume L1"
  "volume --json write L1"
  "volume -q verify L1"
  "--dry-run collection run c"
)
PLAIN=(
  "status"
  "unit list"
  "unit info u"
  "stage list"
  "stage list --owing"
  "stage clean"
  "drive add"
  "catalog list u"
  "collection add c /x"
  "audit"
  "catalog stats"
  "tenant list"
  "volume info write"
  "volume info resume"
  "volume list"
  "volume plan"
  "volume abort verify"
  "volume retire write"
  "volume move run"
  "drive status"
  "drive cleaned"
  "catalog locate eject"
  "collection sync"
  "collection status"
  "collection plan"
  "cartridge list"
  "cartridge info erase"
  "restore --help"
  "stage create write"
  "snapshot create volume"
  "tenant add run"
  "catalog search volume write"
  "location add poll"
  "key list"
  "host check"
  "db backup"
  "--home write status"
  "--home volume --quiet status"
  "--config volume volume list"
  "-q volume info write"
  "help volume write"
  "volume --help"
  "--version"
  "write"
  "run"
  "quick-archive vol /some/path"
)
if [ "$LIST" = 1 ]; then
  printf 'raised: tapectl-op %s\n' "${RAISED[@]}"
  printf 'plain: tapectl-op %s\n' "${PLAIN[@]}"
  exit 0
fi

[ -r "$WRAPPER" ] || die "$WRAPPER is not here: install the tapectl package, or name a wrapper with --wrapper"
[ -x "$BIN" ] || die "$BIN is not a program: install the tapectl package, or name one with --tapectl"
command -v sudo >/dev/null || die "sudo is required"
sudo -n true 2>/dev/null || die "sudo needs a password here; the probe runs through sudo non-interactively"
id "$SVC_USER" >/dev/null 2>&1 || die "no '$SVC_USER' user: the package makes it"
command -v runuser >/dev/null || [ -x /usr/sbin/runuser ] || die "runuser (util-linux) is required"
command -v ionice >/dev/null || die "ionice is required"
REAL_SUDO="$(command -v sudo)"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/check-tapectl-op.XXXXXX")" || die "cannot make a temp dir"
chmod 0755 "$WORK"   # the service user must be able to run the probe from here
cleanup() { [ "$KEEP" = 1 ] || rm -rf "$WORK"; }
trap cleanup EXIT

# The probe stands in for tapectl: one line with its own priority and identity.
# nice is field 19 of /proc/PID/stat, counted after the ")" that ends the
# command name (the name may contain spaces, so a plain split would drift).
cat >"$WORK/probe" <<'EOF'
#!/bin/sh
a=$(printf '%s,' "$@")
set -- $(sed 's/^.*) //' "/proc/$$/stat")
nice=${17}
# Values carry no spaces (spaces become _ or ,), so a line splits into fields.
# thome is TAPECTL_HOME (unset: the word unset); args are the probe's own, joined by ,.
printf 'nice=%s io=%s uid=%s gid=%s groups=%s home=%s user=%s logname=%s thome=%s args=%s\n' \
  "$nice" "$(ionice -p $$ | tr -d '\n' | tr ' ' _)" "$(id -u)" "$(id -g)" "$(id -G | tr ' ' ,)" "$HOME" "$USER" "$LOGNAME" \
  "${TAPECTL_HOME-unset}" "$a"
EOF
chmod 0755 "$WORK/probe"
sudo -u "$SVC_USER" -H /bin/bash -c 'test -x "$1"' _ "$WORK/probe" || die "$SVC_USER cannot execute $WORK/probe (is TMPDIR traversable?)"

# The copy: the installed wrapper with its one TAPECTL= line naming the probe.
sed "s#^TAPECTL=/usr/bin/tapectl\$#TAPECTL=$WORK/probe#" "$WRAPPER" >"$WORK/tapectl-op" && chmod 0755 "$WORK/tapectl-op" \
  || die "cannot copy $WRAPPER"
printf 'TAPECTL_TAPE_NICE=%s\nTAPECTL_TAPE_IONICE="%s"\n' "$NICE" "$IONICE" >"$WORK/on"
printf 'TAPECTL_TAPE_NICE=\nTAPECTL_TAPE_IONICE="%s"\n' "$IONICE" >"$WORK/off"
# op FILE ARGS...: the copy, reading the priorities of $WORK/FILE.
op() { local f="$1"; shift; TAPECTL_OP_DEFAULTS="$WORK/$f" "$WORK/tapectl-op" "$@"; }

# Expected I/O field for the knobs: ionice prints '<class>: prio <n>', which
# the probe reports with its spaces as underscores.
want_io() {
  local c="" n="" w
  # shellcheck disable=SC2086
  set -- $IONICE
  while [ $# -gt 0 ]; do
    case "$1" in -c) c="$2"; shift 2 ;; -c?) c="${1#-c}"; shift ;; -n) n="$2"; shift 2 ;; -n?) n="${1#-n}"; shift ;; *) shift ;; esac
  done
  case "$c" in 1) w=realtime ;; 2) w=best-effort ;; 3) w=idle ;; *) w=none ;; esac
  if [ "$c" = 3 ]; then echo "idle"; else echo "$w:_prio_${n:-0}"; fi
}
WANT_IO="$(want_io)"

# The caller's own priority, measured the way the plain cases are: `sudo -u`, the
# same probe. Also the baseline of the 'parity' check.
BASE="$(sudo -u "$SVC_USER" -H "$WORK/probe")" || die "'sudo -u $SVC_USER -H probe' failed"
field() { printf '%s\n' "$2" | tr ' ' '\n' | sed -n "s/^$1=//p" | head -1; }
BASE_NICE="$(field nice "$BASE")"
BASE_IO="$(field io "$BASE")"
if [ "$BASE_NICE" = "$NICE" ] || [ "$BASE_IO" = "$WANT_IO" ]; then
  die "this shell already runs at nice $BASE_NICE / '$BASE_IO', which is what a raised command gets: run it from a shell at normal priority"
fi
echo "check-tapectl-op: knobs nice $NICE, ionice '$IONICE' (expect '$WANT_IO'); the caller's own priority: nice $BASE_NICE, '$BASE_IO'"

FAILED=0; N=0
pass() { N=$((N + 1)); printf '  [PASS] %s\n' "$1"; }
fail() { N=$((N + 1)); FAILED=$((FAILED + 1)); printf '  [FAIL] %s\n' "$1"; shift; [ $# -eq 0 ] || printf '         %s\n' "$@"; }

changed="$(diff "$WRAPPER" "$WORK/tapectl-op" | grep '^[<>]')"
want="$(printf '< TAPECTL=/usr/bin/tapectl\n> TAPECTL=%s/probe' "$WORK")"
if [ "$changed" = "$want" ]; then pass "copy: the installed wrapper but for the program it names"; else fail "copy: more or less than one line differs" "$changed"; fi

# expect KIND FILE ARGS...: run the wrapper, judge its one line.
expect() {
  local kind="$1" file="$2" out err line n io label; shift 2
  label="$kind: tapectl-op $*"
  out="$(op "$file" "$@" 2>"$WORK/err")"; err="$(cat "$WORK/err")"
  line="$out"; n="$(field nice "$line")"; io="$(field io "$line")"
  case "$kind" in
    raised)
      if [ "$n" = "$NICE" ] && [ "$io" = "$WANT_IO" ]; then pass "$label"; else fail "$label" "got nice=$n io='$io' (want $NICE / '$WANT_IO')" "stdout: $line" "stderr: $err"; fi ;;
    plain)
      if [ "$n" = "$BASE_NICE" ] && [ "$io" = "$BASE_IO" ]; then pass "$label"; else fail "$label" "got nice=$n io='$io' (want $BASE_NICE / '$BASE_IO')" "stdout: $line" "stderr: $err"; fi ;;
  esac
}

echo "raised: every tape command, with global options anywhere before the subcommand"
for args in "${RAISED[@]}"; do
  # shellcheck disable=SC2086
  expect raised on $args
done

echo "plain: everything else, and labels that equal a tape subcommand's name"
for args in "${PLAIN[@]}"; do
  # shellcheck disable=SC2086
  expect plain on $args
done
expect plain on   # no arguments at all

echo "off: an empty TAPECTL_TAPE_NICE never raises"
expect plain off volume write L1
expect plain off drive poll

echo "config: the host's config, unless the operator names an archive; never the caller's TAPECTL_HOME"
# config_expect KIND given|named ARGS...: the verdict of expect, plus the words
# tapectl got and the TAPECTL_HOME it saw.
config_expect() {
  local kind="$1" how="$2" out th a want=""; shift 2
  [ "$how" = named ] || want="--config,$CONFIG,"
  want="$want$(printf '%s,' "$@")"
  out="$(TAPECTL_HOME=/nowhere op on "$@" 2>/dev/null)"
  th="$(field thome "$out")"; a="$(field args "$out")"
  if [ "$th" = unset ] && [ "$a" = "$want" ]; then pass "config ($kind, $how): tapectl-op $*"
  else fail "config ($kind, $how): tapectl-op $*" "got thome=$th args=$a (want unset, $want)" "stdout: $out"; fi
  expect "$kind" on "$@"
}
config_expect raised given volume write L1
config_expect plain given status
config_expect raised named --home /x volume verify L1 --full
config_expect plain named --home /x volume info write
config_expect raised named volume write L1 --config=/c/config.toml
config_expect plain named status --config /c/config.toml

echo "parity: a raised command runs as the same user, groups and home as the sudo -u -H form"
GOT="$(op on volume write L1 2>/dev/null)"
parity_ok=1
for f in uid gid groups home user logname; do
  if [ "$(field "$f" "$GOT")" != "$(field "$f" "$BASE")" ]; then parity_ok=0; fail "parity: $f differs" "raised: $GOT" "sudo -u: $BASE"; fi
done
[ "$parity_ok" = 1 ] && pass "parity: uid, gid, groups ($(field groups "$GOT")), HOME ($(field home "$GOT")), USER, LOGNAME match"
[ "$(field uid "$GOT")" = "$(id -u "$SVC_USER")" ] && pass "parity: it runs as $SVC_USER, not root" || fail "parity: it does not run as $SVC_USER" "$GOT"

echo "fallback: root's sudo unavailable -> the command still runs, at normal priority, and says so"
mkdir -p "$WORK/shim"
cat >"$WORK/shim/sudo" <<EOF
#!/bin/sh
# Stands in for a sudoers rule that lets the operator run commands AS the
# service user but not as root: refuses the wrapper's probes and a password prompt.
case "\$1" in -n | -v) exit 1 ;; esac
exec $REAL_SUDO "\$@"
EOF
chmod 0755 "$WORK/shim/sudo"
out="$(PATH="$WORK/shim:$PATH" op on volume write L1 2>"$WORK/err")"; err="$(cat "$WORK/err")"
n="$(field nice "$out")"
if [ "$n" = "$BASE_NICE" ] && [ "$(field uid "$out")" = "$(id -u "$SVC_USER")" ]; then pass "fallback: ran as $SVC_USER at the caller's priority (nice $n)"; else fail "fallback: did not run plain as $SVC_USER" "stdout: $out" "stderr: $err"; fi
case "$err" in *"NORMAL priority"*) pass "fallback: said so on stderr" ;; *) fail "fallback: no notice on stderr" "stderr: $err" ;; esac
out="$(PATH="$WORK/shim:$PATH" op on status 2>"$WORK/err")"; err="$(cat "$WORK/err")"
if [ -z "$err" ] && [ "$(field nice "$out")" = "$BASE_NICE" ]; then pass "fallback: a non-tape command says nothing"; else fail "fallback: a non-tape command was noisy or raised" "stdout: $out" "stderr: $err"; fi
out="$(TAPECTL_HOME=/nowhere PATH="$WORK/shim:$PATH" op on volume write L1 2>/dev/null)"
if [ "$(field thome "$out")" = unset ] && [ "$(field args "$out")" = "--config,$CONFIG,volume,write,L1," ]; then pass "fallback: the host's config at normal priority too"; else fail "fallback: the config was lost at normal priority" "stdout: $out"; fi

echo "names: the wrapper's words against $BIN"
# commands_of ARGS...: the subcommands `tapectl ARGS --help` lists, under every
# heading after the Usage line that is not an option, argument or example one
# (the top level groups its commands by job, ADR-0012 item 211).
commands_of() {
  "$BIN" "$@" --help 2>&1 | awk '
    /^Usage:/ { usage = 1; next }
    usage && /^[A-Z][A-Za-z ,]*:$/ { on = ($0 != "Arguments:" && $0 != "Options:" && $0 != "Global options:" && $0 != "Examples:"); next }
    on && /^  [a-z]/ { print $1 }'
}
top="$(commands_of)"
# The top level lists every option, global ones included, under its option headings.
valued="$("$BIN" --help 2>&1 | awk '/^(Global options|Options):$/ { on = 1 } on' | sed -n 's/^ *\(-[a-zA-Z], \)\{0,1\}--\([a-z-]*\) <.*/\2/p' | sort | tr '\n' ' ')"
[ "$valued" = "config home " ] && pass "names: --config and --home are the only global options that take a value" \
  || fail "names: global options that take a value are '$valued', the wrapper skips only 'config home'"
# quick-archive was removed (ADR-0012 item 365, Q23): the wrapper no longer
# raises it, and the binary must not list it. The positive control: the same
# parse finds a command that is there, so an empty list cannot pass.
printf '%s\n' "$top" | grep -x volume >/dev/null && pass "names: volume is a top-level command (the parse's positive control)" || fail "names: no top-level volume: the command list did not parse"
printf '%s\n' "$top" | grep -x quick-archive >/dev/null && fail "names: quick-archive is still a top-level command" || pass "names: quick-archive is not a command"
for pair in "volume write" "volume resume" "volume verify" "volume read-slices" "volume compact-read" \
            "volume init" "volume identify" "restore unit" "restore file" "restore volume" "restore raw-volume" "cartridge erase" "collection run" \
            "catalog rebuild" "drive poll" "drive eject"; do
  set -- $pair
  if commands_of "$1" | grep -x "$2" >/dev/null; then pass "names: $1 $2 exists"; else fail "names: '$1 $2' is not a subcommand of $BIN"; fi
done

echo
echo "check-tapectl-op: $N checks, $FAILED failed"
[ "$FAILED" -eq 0 ] && { echo "check-tapectl-op: GREEN"; exit 0; }
echo "check-tapectl-op: RED"; KEEP=1; echo "workspace kept: $WORK"; exit 1
