#!/usr/bin/env bash
# RESTORE.sh -- the heir's script for a tapectl volume of Layout 3.
# File 2 of the tape: the script of the tapectl release that wrote it, which
# reads this tape and every older Layout 3 tape. What differs between tapes
# (the label, the plan, the units) is read from the tape when this runs.
#
# It restores data from this tape WITHOUT tapectl: it needs the tape drive,
# mt, dd, age, tar and sha256sum (and gzip, xz or zstd for a unit that was
# compressed), and your age key file. A tape whose File 0 requires
# mlkem768x25519 (every tape tapectl 2.2.0 or later writes) needs age 1.3 or
# later: its files are sealed to post-quantum keys.
#
# Usage:
#   RESTORE.sh --info                          what this tape is (no key)
#   RESTORE.sh --verify                        read every file and check its
#                                              hash against the front index
#                                              (no key)
#   RESTORE.sh --find-envelope --key K         which envelope your key opens,
#                                              and its units
#   RESTORE.sh --list --key K [--unit U] [--version N]
#                                              a unit's files, from its file
#                                              table; no data slice is read
#   RESTORE.sh --restore --key K --to DIR --all
#   RESTORE.sh --restore --key K --to DIR --unit U [--unit U2 ...] [--version N]
#                                              whole units; with more than one
#                                              unit each goes to DIR/UNIT
#   RESTORE.sh --restore --key K --to DIR --unit U [--version N] --path P [--path P2 ...]
#                                              only those files of one unit, by
#                                              its file table: the slices that
#                                              hold them are read, no others.
#                                              P is written as --list prints it:
#                                              escaped, so a backslash in a name
#                                              is typed \\, a TAB \t, a newline
#                                              \n, a carriage return \r, and a
#                                              byte that is not UTF-8, or a
#                                              control byte, \xHH (two
#                                              lowercase hex digits)
#   RESTORE.sh --restore --key K --to DIR --paths-from LIST
#                                              the one repair: LIST is the
#                                              .tapectl-damaged-files.txt of an
#                                              earlier restore, DIR the unit's
#                                              own folder (DIR/UNIT after a
#                                              restore of several units), and
#                                              this tape is another copy of the
#                                              same unit and version; only the
#                                              listed paths are restored (and
#                                              overwritten)
#   RESTORE.sh --where UNIT --key K            every version of a unit and the
#   RESTORE.sh --where --all --key K           tapes that hold it; every unit
#   RESTORE.sh --find TEXT --key K             paths containing TEXT, with their
#                                              unit, version and tapes (TEXT is
#                                              written as P is)
#                                              (all three read the index this
#                                              tape carries, as of its writing)
#   Also: [--key K2 ...] repeats a key; --work DIR puts the work directory
#   there (the default is inside --to); --no-space-check; --overwrite (--to
#   need not be empty); --no-file-check; --any-filesystem (restore onto FAT,
#   exFAT or NTFS, which is refused without it: such a disk holds no
#   symbolic link, no Unix permission and, FAT, no file of 4 GiB).
#   The tape is TAPE_DEVICE in the environment, /dev/nst0 when it is not set.
#
# A unit may continue on another cartridge. A restore reads its slices in
# order; when the next slice is not on the cartridge in the drive it asks for
# the cartridge that holds it (after telling you to eject the one in the
# drive), waits for as long as you take, and goes on in the same tar run.
# Press ENTER once the cartridge is loaded; type done and ENTER (or end the
# input) if you do not have it: the restore goes on with what it has and
# lists the rest with the tapes that hold it; type quit and ENTER to stop.
# A restore may start on any tape of a span and takes the files that tape
# holds whole. A later run into the same --to, from another tape of the same
# unit, adds that tape's files and leaves alone those that already pass.
#
# The tape is read forward from one rewind: every read leaves the head at the
# start of the next file, and the script rewinds only for a file behind it.
#
# A restore reads each slice, checks it against the front index and the
# manifest, decrypts it (and decompresses it, for a compressed unit) into the
# work directory, checks it again, and only then gives it to tar. One slice
# rests in the work directory at a time. A slice that is not on this tape (a
# short tape, or a unit continued on another cartridge), or fails a check, is
# left out; its files are listed and everything else is restored. Nothing is
# ever filled in with zeros. After the restore every regular file is hashed
# on disk against the unit's file table: that check, never tar's exit status,
# decides what was restored. The files that fail it, or that were left out,
# are written to .tapectl-damaged-files.txt in the restored directory.

set -euo pipefail
export LC_ALL=C
unset TAR_OPTIONS POSIXLY_CORRECT XZ_DEFAULTS XZ_OPT || true

DEVICE="${TAPE_DEVICE:-/dev/nst0}"
BLOCK=524288 # 512 KiB, the fixed block size of the tape

# ---- the tool table: the one list the tool checks are drawn from ----
# Each mode checks only the tools it runs, before the first read of the tape.
# mt is checked on its own (mt-st sets the block size; GNU cpio's mt cannot).
# The everyday text tools (awk, sed, grep, tr, cat, tee, wc, ls, df, mktemp,
# sort) are not checked for.
TOOLS_READ=(dd head sha256sum)
TOOLS_ENVELOPE=(dd head sha256sum age tar)
TOOLS_LIST=(dd head sha256sum age tar)
TOOLS_RESTORE=(dd head sha256sum age tar)
TOOLS_INDEX=(dd head sha256sum age tar)
# What a path restore or the repair adds: members are cut from a slice with it.
# A continuation (a restore into a directory holding its unit's list) cuts
# them too, and checks for it itself, once it knows it is one.
TOOLS_PATHS=(tail)
# What a unit that states `compression` needs, and only such a unit:
# algorithm=tool, one per line.
DECOMPRESSORS="
gzip=gzip
xz=xz
zstd=zstd
"

MODE=""
KEYS=()
UNITS=()
PATHS=()
PATHS_FROM=""
WHERE_UNIT=""
FIND_TEXT=""
ALL=0
VERSION=""
TO=""
WORK_ARG=""
NO_SPACE_CHECK=0
OVERWRITE=0
NO_FILE_CHECK=0
WITHOUT=""       # what "the same command" is given without, after --no-file-check
ANY_FS=0

WORK=""
WORK_MADE_IN=""
# The cartridge in the drive, as far as this run knows: it is the one the run
# started on until a cartridge is taken (HOME_CART 0). A cartridge offered and
# refused changes none of this (FOREIGN_LOADED, below).
HOME_CART=1
LOADED_UUID=""
LOADED_F0SHA="" # the hash of File 0 as read, for a cartridge whose File 0 states no uuid
START_LABEL=""  # the label of the tape the run started on
# 1 while the cartridge in the drive is one a probe refused: the facts above
# and below still describe the last cartridge taken (or the one the run
# started on), which is not in the drive now (#576).
FOREIGN_LOADED=0
GAVE_UP=0        # 1 once the heir said "I do not have it" for this unit
QUIT=0           # 1 once the heir typed quit
TO_HELD_LIST=0   # 1 when --to held an earlier run's damaged-file list
TAR_FAILED=0     # how many times tar ended non-zero under --no-file-check: no check judges it, so the run is incomplete (item 301)
DEST_FULL=""     # the destination tar said is full, once it has (HEIR-3)
DEST_FULL_TEXT="" # tar's words for it
NOT_MADE_N=0     # of them, the unit's being restored
NOT_MADE_TOTAL=0 # folders, links and special files read whole and not in the destination (HEIR-10)
UNSET_N=0        # folders, links and special files tar was given and killed before it finished (not_set), of the unit being restored
UNSET_TOTAL=0    # and of every unit
UNSET_UNIT_LIST=() # the units of them
FULL_SAID=0      # 1 once a full (or unwritable) work directory or destination has been named
VERDICT_SAID=0   # 1 once the run said its RESTORE ... verdict
WORK_ON_DEST=0   # 1 when the work directory is on the destination's disk (always, without --work): a full work directory is a full destination (HEIR-9)
NOT_BEGUN=""     # the units of a restore of several not begun after the one it stopped in, for showing
STOP_UNITS=()    # the unit a restore of several stopped in, and those not begun after it
EACH_OWN=0       # 1 when each unit of the restore goes to DIR/NAME (a restore of several)
BEGUN=0          # how many units of chosen.txt a restore of whole units has begun
CUR_UNIT=""      # the name of the one it began last
# What the units a restore of several finished left on their lists, said
# again at its end when a later unit stopped it (item 363, Q2).
DONE_DAMAGED=0        # paths damaged or left out
DONE_NOT_MADE=0       # of them, read whole and not made in the destination
DONE_UNSET=0          # of them, folders, links and special files tar was killed before it finished
DONE_UNSET_UNIT_LIST=()
DONE_OTHER_UNITS=""   # the units that left them, of the paths a decompressor did not
DONE_REPAIR_UNITS=()  # the units whose way on repair_lines gives
MISDIRECTED=""        # the unit's own folder, when a repair was given its list and a --to above it
DONE_TAR_FAILED=""    # the units tar ended non-zero for under --no-file-check
# Of them, the paths a decompressor that failed here left out, and their
# units and decompressors (r25-delta heir-sh-1).
DONE_DECOMP_LEFT=0
DONE_DECOMP_UNITS=""
DONE_DECOMP_NAMES=""
DONE_DECOMP_UNIT_LIST=()
DRIVE_HOLDS=""   # the slice the last "done" probe found the cartridge in the drive does hold
ABSENT_HOW=fresh # which restore says what to do about slices not in the drive: fresh, continue, path or repair
ABSENT_DEST=""
RUN_UNITS=1      # how many units this run restores
TAR_OPEN=0       # 1 while tar's input (fd 4) is open
TAR_RAN=0        # 1 once tar was started on the destination: it may hold files of this run
TAR_FROM=""      # the byte of the unit's stream the tar run is fed from
FED_TO=0         # the byte up to which that run was given all it was fed
TAR_FED=0        # 1 once that run was given anything: tar's words for an empty input ("This does not look like a tar archive", status 2) say nothing
FEEDING=0        # the slice being prepared or fed
SENT_K=()        # the slices of the unit open whose bytes this run began to give tar
INFLIGHT_DEST="" # where, and from which table, a signal's cleanup looks for a partial member
INFLIGHT_TABLE=""
# The read ahead (one slice, on the cartridge in the drive): the slice and tape
# file it reads, the process id of its job while it is not yet waited for, and
# 1 when the drive could not be brought to the file.
AHEAD_K=""
AHEAD_POS=""
AHEAD_PID=""
AHEAD_SEEK=0
AHEAD_SHARED=1 # 0 when the work directory is known to be on another file system than the unit's files
NEXT_WANT="" # the slice the caller asks for after this one, when it is good
# The caller's umask, for the folders made in the destination and tar's run
# (review 15 B10-4); the script's own files keep 077.
CALLER_UMASK=$(umask)
umask 077 # decrypted plaintext is not world-readable

# ---- messages and the way out ----

die() {
  echo "FATAL: $*" >&2
  exit 1
}
warn() { echo "WARNING: $*" >&2; }
note() { echo "NOTE: $*" >&2; }
say() {
  case $* in "RESTORE "*) VERDICT_SAID=1 ;; esac
  printf '%s\n' "$*"
}

# Under sudo, PATH is the system's (sudo's secure_path replaces it), so a newer
# age put first on PATH (the Heir Kit's) is not the one found (review 15 UX4-4).
sudo_path_hint() {
  [ -n "${SUDO_USER:-}" ] || return 0
  printf ' %s' "Under sudo, PATH is the system's (sudo replaces yours), so an age you put first on PATH is not the one found: give your PATH after sudo, with sudo env PATH=\"\$PATH\" TAPE_DEVICE=$DEVICE_WORD $SCRIPT ..."
}

# A folder of the destination is made with the caller's umask, never the
# script's 077 (review 15 B10-4).
dest_mkdir() { # <directory>
  (
    umask "$CALLER_UMASK"
    mkdir -p -- "$1"
  )
}

# Folders under a destination that an earlier tar run gave a recorded mode
# without owner write and search (review 15 B10-1): as a user who is not root,
# the next tar run, the repair, a partial file's removal and the damaged-file
# list cannot write into them. Each is recorded and opened to its owner, and
# given its recorded mode back (reseal) when the unit is done, or by the
# cleanup. Root writes anywhere, and nothing is changed for it.
SEALED=()
SEALED_MODE=()
open_dir() { # <folder>: opened to its owner, its mode kept for reseal
  local m
  m=$(stat -L -c %a -- "$1" 2>/dev/null) || return 1
  # Kept before the change, both at once: a signal between finds the mode.
  SEALED+=("$1") SEALED_MODE+=("$m")
  chmod u+wx -- "$1" 2>/dev/null
}
unseal() { # <destination>
  [ "$EUID" != 0 ] || return 0
  [ -d "$1" ] || return 0
  local d root
  case $1 in -*) root=./$1 ;; *) root=$1 ;; esac
  # -H: a --to (or a unit's folder) that is a symbolic link to a folder is
  # followed, and its mode is the folder's (stat -L), never the link's 777
  # (review 15 r24-delta heir-sh-4). GNU, uutils and BusyBox find take -H.
  while IFS= read -r -d '' d; do
    open_dir "$d" || continue
  done < <(find -H "$root" -type d ! -perm -300 -print0 2>/dev/null || true)
}
reseal() {
  local i idx=("${!SEALED[@]}") # tar_set_modes leaves gaps
  for ((i = ${#idx[@]} - 1; i >= 0; i--)); do
    chmod -- "${SEALED_MODE[${idx[$i]}]}" "${SEALED[${idx[$i]}]}" 2>/dev/null || true
  done
  SEALED=()
  SEALED_MODE=()
}

# A folder tar has set has the mode the archive records. The mode kept for it
# above is an older one, of another version restored there before or of --to
# itself, and is dropped, so that reseal never lays it over the recorded one
# (r27-delta heir-perm-2). tar sets a folder's mode late, all of them as it ends
# (GNU tar by --delay-directory-restore, bsdtar by itself): a tar that was
# killed, or did not get a folder's bytes whole, may not have set it, and the
# kept mode stands, or the folder would stay open (r28-delta modes-1). So a
# mode is dropped only for a folder of the table that this run was fed (from
# the byte TAR_FROM), and only when its last byte was given and
# tar ended by itself (a status of its own: at most 128), or when the folder no
# longer has the mode it was opened to, which only tar changes. A tar with no
# -p here (BusyBox: TAR_FLAGS is empty) leaves the mode of a folder that is
# there alone, as an ordinary user: the modes kept stand.
tar_set_modes() {
  [ ${#SEALED[@]} -gt 0 ] && [ ${#TAR_FLAGS[@]} -gt 0 ] && [ ${#SENT_K[@]} -gt 0 ] || return 0
  is_uint "$TAR_FROM" && [ -n "$INFLIGHT_TABLE" ] && [ -f "$INFLIGHT_TABLE" ] || return 0
  local i esc d to=0 whole now IFS=' '
  local -A kept=()
  if tar_ended; then to=$FED_TO; fi
  for i in "${!SEALED[@]}"; do kept["=${SEALED[$i]}"]="${kept["=${SEALED[$i]}"]-} $i"; done
  while IFS=$'\t' read -r whole esc; do
    unesc "$esc"
    if [ "$REPLY" = . ]; then d=$INFLIGHT_DEST; else d=${INFLIGHT_DEST%/}/$REPLY; fi
    for i in ${kept["=$d"]-}; do
      if [ "$whole" = 0 ]; then
        now=$(stat -L -c %a -- "$d" 2>/dev/null) || continue
        [ $((8#$now)) -ne $((8#${SEALED_MODE[$i]} | 8#300)) ] || continue
      fi
      unset "SEALED[$i]" "SEALED_MODE[$i]"
    done
  done < <(fed_rows '^d$' "$to" || true)
  return 0
}

# The rows of the table, of the kinds $1 matches, that the tar run just ended
# was fed (from the byte TAR_FROM, in a slice it was given): each path, with 1
# before it when its last byte is one of the first $2, else 0.
fed_rows() { # <kinds> <byte>
  local IFS=' '
  awk -F'\t' -v kinds="$1" -v from="$TAR_FROM" -v to="$2" -v sent="${!SENT_K[*]}" '
    BEGIN { ns = split(sent, s, " "); for (i = 1; i <= ns; i++) given[s[i] + 0] = 1 }
    $1 ~ kinds && $3 + 0 >= from + 0 && (($2 + 0) in given) { print ($4 + 0 <= to + 0) "\t" $7 }
  ' "$INFLIGHT_TABLE"
}

# Did the tar run just ended end by itself (a status of its own: at most 128)?
# One that was killed, or whose end was not learned, set no folder: GNU tar
# does that as it ends (--delay-directory-restore).
tar_ended() {
  local rc=""
  { IFS= read -r rc <"$WORK/tar.rc"; } 2>/dev/null || rc=""
  is_uint "$rc" && [ "${#rc}" -le 3 ] && [ "$rc" -le 128 ]
}

# After each tar run of a unit: a run that did not end by itself leaves the
# folders it was fed at the mode tar makes them with (0700), and nothing later
# would see it, since a folder is judged by being there. A symbolic link whose
# target begins with / or holds .. is an empty file until GNU tar ends, and a
# link then. Both, and the special files it may not have come to, are kept in unset.paths, for the damaged-file list (not_set): the next run gives them to
# tar again (r29-2).
tar_unset() {
  [ ${#SENT_K[@]} -gt 0 ] && is_uint "$TAR_FROM" && ! tar_ended || return 0
  write_held "$WORK/unset.run" "the list of the folders, links and special files tar did not finish" unset_rows
  cat "$WORK/unset.run" >>"$WORK/unset.paths" || die_io "could not write the list of the folders, links and special files tar did not finish" "$WORK/unset.paths"
}
unset_rows() { fed_rows '^[dlpcb]$' 0 | cut -f2-; }

# A run that ends with a status other than 0 having said no verdict and named
# no full disk ended where a write failed: under set -e, a write into the work
# directory (tr, awk, a redirection) that a disk with no room refused ends the
# script with only the tool's words ("tr: write error: No space left on
# device"). Before the work directory is removed, its disk is measured: with
# less than 256 KiB free it is named as full, the destination when the work
# directory is on the destination's disk (HEIR-9), never anything on the tape.
# A signal's end (129, 130, 143) is not judged.
full_at_exit() { # <exit status>
  local rc=$1 free dir
  [ "$rc" != 0 ] && [ "$FULL_SAID" = 0 ] && [ "$VERDICT_SAID" = 0 ] || return 0
  case $rc in 129 | 130 | 143) return 0 ;; esac
  [ -n "$WORK" ] && [ -d "$WORK" ] || return 0
  if work_on_dest; then dir=$TO; else dir=$WORK; fi
  free=$(free_kb "$dir")
  is_uint "$free" && [ "$free" -lt 256 ] || return 0
  echo "FATAL: the run ended at a write that failed (status $rc), and $dir has $free KiB free." >&2
  if work_on_dest; then
    echo "       The work directory $WORK is on the destination's disk: the destination $(safe_str "$TO") is full." >&2
    if stopped_in_several; then
      echo "       Nothing on the tape is wrong. Free space there, or give --work DIR on another disk, then go on with:" >&2
      continue_lines "       " >&2
    else
      echo "       Nothing on the tape is wrong. Free space there, or give --work DIR on another disk, and $(rerun_words)." >&2
    fi
  elif stopped_in_several; then
    echo "       The work directory $WORK is full. Nothing on the tape is wrong. Free space there, or give --work DIR" >&2
    echo "       on a larger disk, then go on with:" >&2
    continue_lines "       " >&2
  else
    echo "       The work directory $WORK is full. Nothing on the tape is wrong. Free space there, or give --work DIR" >&2
    echo "       on a larger disk, and $(rerun_words)." >&2
  fi
  if stopped_in_several; then done_damage fatal; fi
}

# A restore of several units (each in DIR/NAME) that has begun one: a FATAL
# that ends it names the command that goes on from that unit (item 363, Q1),
# never "the same command", which is refused at the units it finished, or
# --overwrite with it, which restores them again.
stopped_in_several() {
  [ "$MODE" = restore ] && [ "$EACH_OWN" = 1 ] && [ "$BEGUN" -gt 0 ] && [ -n "$CUR_UNIT" ]
}

# How the command of a run that stopped is given again. Once tar was started
# the destination is not empty, and a rerun is refused there without
# --overwrite, unless the damaged-file list of the unit is in it, or the run is
# the repair, whose list names what it replaces. Said outright: the refusal is
# not one the heir can wait for, since a root recorded read-only with no list
# in it is refused before it, in other words.
rerun_words() {
  if [ "$MODE" != restore ] || [ "$TAR_RAN" = 0 ] || [ -n "$PATHS_FROM" ]; then
    printf 'run the same command again'
  elif [ ${#PATHS[@]} -eq 0 ] && own_list "$TO"; then
    printf 'run the same command again%s' "$WITHOUT"
  else
    printf 'run the same command again with --overwrite%s' "$(unit_for_all)"
  fi
}

# With --overwrite, --all is given up for the one unit it restores straight
# into --to: a run given --all opens no --to that is read-only (open_to), and
# the unit's root may be.
unit_for_all() {
  if [ "$ALL" = 1 ] && [ "$EACH_OWN" = 0 ]; then printf ', and with --unit NAME in place of --all'; fi
}

cleanup() {
  local rc=$?
  # A second signal must not stop the cleanup halfway (the work directory,
  # with the decrypted envelopes, left in --to): the three are ignored, not
  # handled, so that what the cleanup runs (rm, chmod) ignores a terminal's
  # Ctrl-C too. A read ahead that runs already keeps its own.
  trap '' INT HUP TERM
  trap - EXIT
  full_at_exit "$rc" || true
  # Order: a read ahead is stopped, tar's input is closed and tar ends, a
  # member it had begun is removed (the member being fed when a signal came),
  # then the work directory.
  [ -z "$AHEAD_PID" ] || ahead_kill || true
  tar_close 300 || true
  scrub_inflight || true
  if [ -n "$WORK" ] && [ -d "$WORK" ]; then
    # The work directory is made in --to by default, and taking it out moves
    # that directory's modification time: tar has just given the unit's root
    # its recorded one (ADR-0012 item 303). A reference file keeps it, made
    # INSIDE the work directory (nothing is written outside it: #561, item
    # 271) and held open on fd 8 while the directory is removed; touch then
    # reads it through /proc/self/fd/8, as the last step, to the nanosecond.
    # The work directory is removed whether or not the time can be kept, and
    # when it is not kept a NOTE says why (lost).
    local held=0 lost=""
    chmod -R u+rwx "$WORK" 2>/dev/null || true
    if [ -n "$WORK_MADE_IN" ] && [ -d "$WORK_MADE_IN" ]; then
      if [ ! -d /proc/self/fd ]; then
        lost="there is no /proc/self/fd here to keep it by"
      elif touch -r "$WORK_MADE_IN" "$WORK/.mtime.ref" 2>/dev/null &&
        { exec 8<"$WORK/.mtime.ref"; } 2>/dev/null; then
        held=1
      else
        lost="the file that keeps it could not be made in the work directory"
      fi
    fi
    if ! rm -rf "$WORK" 2>/dev/null; then
      # The restored root may have been given a mode that forbids it: opened
      # for the removal, and given that mode back after it.
      local made_mode
      made_mode=$(stat -L -c %a -- "$WORK_MADE_IN" 2>/dev/null || true)
      chmod u+w "$WORK_MADE_IN" 2>/dev/null || true
      [ -z "$made_mode" ] || SEALED+=("$WORK_MADE_IN") SEALED_MODE+=("$made_mode")
      if ! rm -rf "$WORK" 2>/dev/null && [ "$held" = 1 ]; then
        # A file held open is not removed on some file systems (an NFS client
        # keeps it as .nfsXXXX in its directory until it is closed): it is let
        # go, and the directory removed without it.
        exec 8<&-
        held=0
        lost="the work directory could not be removed while the file that keeps it was open (a network file system?)"
      fi
      [ ! -d "$WORK" ] || rm -rf "$WORK" 2>/dev/null || warn "could not remove the work directory $WORK"
    fi
    if [ "$held" = 1 ]; then
      touch -r /proc/self/fd/8 "$WORK_MADE_IN" 2>/dev/null || lost="touch could not set it"
      exec 8<&-
    fi
    # Said where the work directory was in --to, whose time is the unit root's,
    # and was removed: one that could not be removed changed nothing of it.
    if [ -n "$lost" ] && [ "$MODE" = restore ] && [ "$WORK_MADE_IN" = "$TO" ] && [ ! -d "$WORK" ]; then
      note "the work directory's removal changed the modification time of $TO, and it is not set back: $lost."
    fi
  fi
  reseal || true
  exit "$rc"
}
# The cleanup is the EXIT trap from the main part on (the end of the script),
# once every function it calls is defined: an exit before that (--help, a
# usage error, a missing tool) has made nothing to clean.
trap 'exit 130' INT
trap 'exit 129' HUP
trap 'exit 143' TERM

usage() {
  sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

die_usage() {
  echo "FATAL: $*" >&2
  echo "       For the modes, run: $SCRIPT --help" >&2
  exit 2
}

# Spellings of Layout 2's script that Layout 3 does not have (item 255).
removed_option() {
  die_usage "$1 is not in this RESTORE.sh: Layout 3 has one repair, --paths-from LIST --to DIR (LIST is the .tapectl-damaged-files.txt of an earlier restore and DIR the unit's own folder, given on a tape that holds the same unit and version), and a unit across cartridges asks for the next cartridge at its own prompt."
}

is_uint() { case ${1:-} in '' | *[!0-9]*) return 1 ;; *) return 0 ;; esac }

# A number off a plain-text file of the tape (File 0, the front index), before
# it is bash's arithmetic or head's argument: decimal digits, at most 18 (no
# overflow), left in REPLY read as base 10, so that a leading zero is never
# octal. Returns 1 for anything else: a damaged line.
tape_uint() { # <text>
  is_uint "${1:-}" && [ "${#1}" -le 18 ] || return 1
  REPLY=$((10#$1))
}

# Text that came off a tape, made safe to show. One longer than 120 bytes is
# shown by its two ends with ... between them: a path's end names the file or
# the unit it is.
safe_str() {
  local t=$1
  [ "${#t}" -le 120 ] || t="${t:0:57}...${t: -60}"
  printf '%s' "$t" | tr -c 'A-Za-z0-9 ._/:=,+-' '?'
}

# A word of a command this script prints, in REPLY, as a shell reads it back
# (item 363, Q4): the word itself when every byte of it is one no shell reads
# as anything else, otherwise in single quotes (a quote in it written '\''),
# never cut. safe_str is for showing text, and a command it passed through
# did not run (a space in --to split it, a ? globbed). A word that holds a
# control byte, which no terminal shows as it is typed, is not printed:
# REPLY is empty, and it returns 1.
qword() { # <word>
  REPLY=""
  case $1 in *[[:cntrl:]]*) return 1 ;; esac
  case $1 in
  '' | =* | *[!A-Za-z0-9._/:=,+-]*) REPLY="'${1//\'/\'\\\'\'}'" ;;
  *) REPLY=$1 ;;
  esac
}
# The script, as every command it prints starts: run by bash, which works
# however it was started (as `bash RESTORE.sh`, or with no execute bit, the
# bare name is not found or not allowed: r27-delta heir-verdict-3). SCRIPT is
# that alone (--help, and the sudo lines, which put the device themselves);
# SELF is the start of a command that reads the tape, with the device in front
# when it is not the default one, which such a command would read without it.
if qword "$0"; then SCRIPT="bash $REPLY"; else SCRIPT="bash RESTORE.sh"; fi
if qword "$DEVICE"; then DEVICE_WORD=$REPLY; else DEVICE_WORD=/dev/nstN; fi
SELF=$SCRIPT
[ "$DEVICE" = /dev/nst0 ] || SELF="TAPE_DEVICE=$DEVICE_WORD $SCRIPT"

# ---- arguments ----

need_arg() { [ "$#" -ge 2 ] || die_usage "$1 needs a value"; }
set_mode() {
  [ -z "$MODE" ] || [ "$MODE" = "$1" ] || die_usage "$1 and --$MODE are different modes: give one"
  MODE=$1
}

while [ $# -gt 0 ]; do
  case $1 in
  --info) set_mode info ;;
  --verify) set_mode verify ;;
  --find-envelope) set_mode find-envelope ;;
  --list) set_mode list ;;
  --restore) set_mode restore ;;
  --where)
    need_arg "$@"
    set_mode where
    WHERE_UNIT=$2
    shift
    ;;
  --find)
    need_arg "$@"
    set_mode find
    FIND_TEXT=$2
    shift
    ;;
  --path)
    need_arg "$@"
    PATHS+=("$2")
    shift
    ;;
  --paths-from)
    need_arg "$@"
    PATHS_FROM=$2
    shift
    ;;
  --key)
    need_arg "$@"
    KEYS+=("$2")
    shift
    ;;
  --to)
    need_arg "$@"
    TO=$2
    shift
    ;;
  --unit)
    need_arg "$@"
    UNITS+=("$2")
    shift
    ;;
  --all) ALL=1 ;;
  --version)
    need_arg "$@"
    is_uint "$2" || die_usage "--version needs a whole number"
    VERSION=$((10#$2))
    shift
    ;;
  --work)
    need_arg "$@"
    WORK_ARG=$2
    shift
    ;;
  --no-space-check) NO_SPACE_CHECK=1 ;;
  --overwrite) OVERWRITE=1 ;;
  --no-file-check) NO_FILE_CHECK=1 WITHOUT=" without --no-file-check" ;;
  --any-filesystem) ANY_FS=1 ;;
  --slices-from | --swap-tapes | --fill-from | --stream-tapes)
    removed_option "$1"
    ;;
  --scratch) die_usage "--scratch is now --work DIR" ;;
  -h | --help)
    usage
    exit 0
    ;;
  *) die_usage "unknown option: $(safe_str "$1")" ;;
  esac
  shift
done

# --to and --work as absolute paths, once: the per-file check runs inside the
# destination (cd), where a path as typed (./out) would name something else.
# Only a path not already absolute is prefixed, with the directory the script
# was started in, so that no tool needs to resolve a directory that does not
# exist yet (#575).
absolute_path() { # <path>: the path, from the root
  case $1 in
  /*) REPLY=$1 ;;
  *) REPLY="$PWD/$1" ;;
  esac
}
if [ -n "$TO" ]; then
  absolute_path "$TO"
  TO=$REPLY
fi
if [ -n "$WORK_ARG" ]; then
  absolute_path "$WORK_ARG"
  WORK_ARG=$REPLY
fi

[ -n "$MODE" ] || die_usage "no mode given (--info, --verify, --find-envelope, --list, --restore, --where or --find)"
case $MODE in
find-envelope | list | restore | where | find) [ ${#KEYS[@]} -gt 0 ] || die_usage "--$MODE needs your age key file: --key FILE" ;;
esac
if [ "$MODE" = find ] && [ -z "$FIND_TEXT" ]; then die_usage "--find needs the text to look for"; fi
if [ "$MODE" = where ] && [ -z "$WHERE_UNIT" ]; then die_usage "--where needs a unit name, or --all"; fi
if [ "$MODE" != restore ] && { [ ${#PATHS[@]} -gt 0 ] || [ -n "$PATHS_FROM" ]; }; then
  die_usage "--path and --paths-from go with --restore"
fi
if [ "$MODE" = restore ] && [ ${#PATHS[@]} -gt 0 ] && [ -n "$PATHS_FROM" ]; then
  die_usage "--path and --paths-from are two ways to name paths: give one"
fi
if [ ${#PATHS[@]} -gt 0 ]; then
  [ "$ALL" = 0 ] && [ ${#UNITS[@]} -eq 1 ] || die_usage "--path names files of ONE unit: give exactly one --unit NAME (and not --all)"
fi
if [ -n "$PATHS_FROM" ]; then
  [ "$ALL" = 0 ] && [ ${#UNITS[@]} -le 1 ] || die_usage "--paths-from restores the paths of ONE unit, the one its list names: give no --all and at most that --unit"
fi
if [ "$MODE" = restore ]; then
  [ -n "$TO" ] || die_usage "--restore needs a destination: --to DIR"
fi
if [ "$ALL" = 1 ] && [ ${#UNITS[@]} -gt 0 ]; then die_usage "--all and --unit are two ways to choose: give one"; fi
case $MODE in
restore | list | find-envelope | where | find) : ;;
*) if [ ${#KEYS[@]} -gt 0 ] || [ ${#UNITS[@]} -gt 0 ] || [ -n "$TO" ]; then die_usage "--$MODE takes no --key, --unit or --to"; fi ;;
esac

# ---- the tool check, before the first tape read ----

tools_of_mode() {
  case $1 in
  info | verify) echo "${TOOLS_READ[*]}" ;;
  find-envelope) echo "${TOOLS_ENVELOPE[*]}" ;;
  where | find) echo "${TOOLS_INDEX[*]}" ;;
  list) echo "${TOOLS_LIST[*]}" ;;
  restore)
    echo "${TOOLS_RESTORE[*]}"
    if [ ${#PATHS[@]} -gt 0 ] || [ -n "$PATHS_FROM" ]; then echo "${TOOLS_PATHS[*]}"; fi
    ;;
  esac
}

MT=mt
require_tools() {
  local tool missing=""
  command -v mt >/dev/null 2>&1 || command -v mt-st >/dev/null 2>&1 || missing="mt (package mt-st)"
  for tool in $(tools_of_mode "$MODE"); do
    command -v "$tool" >/dev/null 2>&1 || missing="${missing:+$missing, }$tool"
  done
  [ -n "$missing" ] || return 0
  case ", $missing," in
  *", age,"*) missing="$missing. age must be 1.3 or later (it reads the post-quantum keys of a tape tapectl 2.2.0 or later wrote): the Heir Kit carries one beside its RESTORE.sh; otherwise a release of 1.3.0 or later from https://github.com/FiloSottile/age/releases.$(sudo_path_hint)" ;;
  esac
  die "missing required tool(s): $missing"
}
require_tools

# The decompressor of an algorithm, which a unit that states one needs.
decompressor_for() { # <algorithm>
  while IFS='=' read -r alg tool; do
    [ -n "$alg" ] || continue
    if [ "$alg" = "$1" ]; then
      echo "$tool"
      return 0
    fi
  done <<EOF
$DECOMPRESSORS
EOF
  return 1
}

require_key_files() {
  local k
  for k in "${KEYS[@]}"; do
    [ -f "$k" ] && [ -r "$k" ] || die "key file '$(safe_str "$k")' does not exist or cannot be read"
  done
}
AGE_ARGS=()
if [ ${#KEYS[@]} -gt 0 ]; then
  require_key_files
  for k in "${KEYS[@]}"; do AGE_ARGS+=(-i "$k"); done
fi

# ---- the work directory ----

die_io() { # <what failed> <text the tool printed> <directory written to>
  local what=$1 text=${2:-} dir=${3:-$WORK}
  FULL_SAID=1
  echo "FATAL: $what: $(printf '%s' "$text" | head -n 1)" >&2
  echo "       The work directory $dir cannot take it: it is full, or not writable." >&2
  if work_on_dest; then
    # The work directory is on the destination's disk (inside --to unless
    # --work puts it elsewhere): what it cannot take, the destination cannot
    # take either, and the heir is told so (HEIR-9).
    echo "       It is on the destination's disk: the destination $(safe_str "$TO") is full, or not writable." >&2
    if stopped_in_several; then
      echo "       Nothing on the tape is wrong. Free space there, or give --work DIR on another disk, then go on with:" >&2
      continue_lines "       " >&2
    else
      echo "       Nothing on the tape is wrong. Free space there, or give --work DIR on another disk, and $(rerun_words)." >&2
    fi
  elif stopped_in_several; then
    echo "       Nothing on the tape is wrong. Free space there, or give --work DIR on a larger disk" >&2
    echo "       (a directory on a file system that holds files and directories), then go on with:" >&2
    continue_lines "       " >&2
  else
    echo "       Nothing on the tape is wrong. Free space there, or give --work DIR on a larger disk" >&2
    echo "       (a directory on a file system that holds files and directories), and $(rerun_words)." >&2
  fi
  if stopped_in_several; then done_damage fatal; fi
  : >"$WORK/fatal.flag" 2>/dev/null || true
  exit 1
}

# The same, for the destination: the restored files and the damaged-file list
# are written there, never in the work directory (HEIR-3).
die_dest_io() { # <what failed> <text the tool printed> <destination>
  FULL_SAID=1
  echo "FATAL: $1: $(printf '%s' "${2:-}" | head -n 1)" >&2
  echo "       The destination $(safe_str "$3") cannot take it: it is full, or not writable." >&2
  if stopped_in_several; then
    echo "       Nothing on the tape is wrong. Free space there (or make it writable), then go on with:" >&2
    continue_lines "       " >&2
    done_damage fatal
  else
    echo "       Nothing on the tape is wrong. Free space there (or make it writable) and $(rerun_words)." >&2
  fi
  : >"$WORK/fatal.flag" 2>/dev/null || true
  exit 1
}

is_full_text() {
  case $(printf '%s' "$1" | tr 'A-Z' 'a-z') in
  *"no space left"* | *"disk quota"* | *"read-only file system"* | *"permission denied"* | *"not permitted"* | *"cannot create"*) return 0 ;;
  esac
  return 1
}

# Does age's text say the file is not sealed to the key given? Go age says
# "no identity matched any of the file's recipients"; rage (the Rust age
# crate) says "No matching keys found". Anything else, after a key matched,
# is damage (#578).
not_a_recipient() { # <age's words>
  printf '%s' "$1" | grep -i -e 'no identity matched' -e 'no matching keys found' >/dev/null 2>&1
}

# age reads every key file it is given before the file it decrypts, and stops
# at the first it cannot read. Go age (1.2 and 1.3) then says 'reading "KEY":
# failed to read "KEY": ...': "unknown identity type" (an age older than 1.3
# on a post-quantum key, or a key line not typed as the paper shows it),
# "malformed secret key: invalid character data part" (a B, I or O
# miscopied), "invalid checksum" or "mixed case" (another character
# miscopied), "no identities found" (no key line). That is a fault in the key
# file, never in the tape (HEIR-1): one stop, naming the file and age's words,
# and no envelope or slice is called damaged. Returns 0, with the words of the
# stop in REPLY, when age's words are about a key file.
key_file_fault() { # <age's words>
  local rest reason k named=""
  case $1 in
  *'failed to read "'* | *'error: reading "'*) ;;
  *) return 1 ;;
  esac
  for k in ${KEYS[@]+"${KEYS[@]}"}; do
    case $1 in
    *"reading \"$k\": "*)
      named=$k
      break
      ;;
    esac
  done
  case $1 in
  *'failed to read "'*) rest=${1#*'failed to read "'} ;;
  *) rest=${1#*'error: reading "'} ;;
  esac
  rest=${rest%%$'\n'*}
  reason=${rest#*'": '}
  if [ -n "$named" ]; then
    named="the key file '$(safe_str "$named")'"
  else
    named="one of the key files given"
  fi
  REPLY="age cannot read $named. age says: $(safe_str "$reason")
       This is about the key file, not the tape: nothing on the tape has been called damaged.
       Check two things, then run the same command again:
       - \`age --version\` must say 1.3 or later: an older age cannot read a post-quantum key file, and says \"unknown identity type\";
       - the key line in that file must be typed exactly as the paper shows it, in capitals, starting AGE-SECRET-KEY-PQ-1
         (AGE-SECRET-KEY-1 for a key made before tapectl 2.2.0), with nothing else on its line.
       age stops at the first key file it cannot read: give only files that are keys."
  return 0
}

# Is the work directory on the destination's disk? Without --work it is
# inside --to, so always; with --work, when df names the same file system
# and the same mount point for both (two tmpfs share a name, never a mount
# point). Set once the work directory is made (make_work_for_restore).
work_on_dest() {
  [ "$MODE" = restore ] || return 1
  [ -z "$WORK_ARG" ] || [ "$WORK_ON_DEST" = 1 ]
}

disk_id() { # <directory>: df's file system and mount point, or nothing
  { df -Pk -- "$1" 2>/dev/null | awk 'NR == 2 { $2 = $3 = $4 = $5 = ""; print }'; } || true
}

# Has the work directory's disk no room left (under 256 KiB)? A status or
# a word a tool wrote there may then be lost, so what they would have said
# is no verdict on the tape (HEIR-9).
work_full() {
  local f
  f=$(free_kb "$WORK")
  is_uint "$f" && [ "$f" -lt 256 ]
}

free_kb() { # <directory>: free KiB, or nothing when df cannot say
  { df -Pk -- "$1" 2>/dev/null | awk 'NR == 2 { print $4 }'; } || true
}

fs_id() { { df -Pk -- "$1" 2>/dev/null | awk 'NR == 2 { print $1 }'; } || true; }

make_work() {
  local parent
  if [ -n "$WORK_ARG" ]; then
    parent=$WORK_ARG
  elif [ "$MODE" = restore ]; then
    parent=$TO
  else
    parent=${TMPDIR:-/tmp}
  fi
  if [ "$parent" = "$TO" ]; then
    dest_mkdir "$parent" 2>/dev/null || die "cannot create the directory $(safe_str "$parent")"
  else
    mkdir -p -- "$parent" 2>/dev/null || die "cannot create the directory $(safe_str "$parent")"
  fi
  WORK_MADE_IN=$parent
  WORK="$(mktemp -d "$parent/.tapectl-work.XXXXXX" 2>/dev/null)" ||
    die_io "cannot make a work directory in $(safe_str "$parent")" "" "$parent"
  # Whose it is: a later run removes one whose process is gone (review 15 B10-2).
  { echo "$$" >"$WORK/.pid"; } 2>/dev/null || true
  # Every temporary file of the run goes into the work directory from here
  # on: bash's here-documents (made as files when large, or always by an older
  # bash) and sort's spill files. TMPDIR decides nothing for a restore (#561).
  export TMPDIR="$WORK"
}

# Is there room for $2 bytes in $1 (and $4 more in $3)? One message, naming
# the directory, the need, and the way out.
check_space() { # <what> <dir> <bytes> [<dir2> <bytes2>]
  [ "$NO_SPACE_CHECK" = 0 ] || return 0
  local what=$1 dir=$2 need=$3 dir2=${4:-} need2=${5:-0} free free2 f1 f2
  free=$(free_kb "$dir")
  if ! is_uint "$free"; then
    warn "cannot measure the free space of $dir (df failed); continuing without the check"
    return 0
  fi
  if [ -n "$dir2" ]; then
    f1=$(fs_id "$dir")
    f2=$(fs_id "$dir2")
    if [ -n "$f1" ] && [ "$f1" = "$f2" ]; then
      need=$((need + need2))
    else
      free2=$(free_kb "$dir2")
      if is_uint "$free2" && [ $((free2 * 1024)) -lt "$need2" ]; then
        die "$what: $dir2 has $((free2 * 1024)) bytes free and this needs about $need2. Nothing has been read from a slice yet. Free space there or choose --work DIR; --no-space-check skips this check."
      fi
    fi
  fi
  if [ $((free * 1024)) -lt "$need" ]; then
    die "$what: $dir has $((free * 1024)) bytes free and this needs about $need. Nothing has been read from a slice yet. Free space there, or choose a larger disk with --to or --work DIR; --no-space-check skips this check."
  fi
}

# ---- the tape ----

# The user's access to the device, not the drive (review 15 UX4-3).
die_tape_group() { # <what opening it said>
  die "cannot open $DEVICE: $1
       This user may not use the drive: the tape device belongs to a group, usually tape (ls -l $DEVICE_WORD shows it). Nothing is wrong with the tape or the drive.
       Add yourself to that group, then log out and in again: sudo usermod -aG tape \$USER
       Or run this under sudo, giving your PATH (sudo replaces it) and the device after it: sudo env PATH=\"\$PATH\" TAPE_DEVICE=$DEVICE_WORD $SCRIPT ..."
}

# mt-st can set the block size; GNU cpio's mt (plain `mt` on Debian without
# mt-st) cannot.
tape_init() {
  if command -v mt-st >/dev/null 2>&1; then MT=mt-st; fi
  local ver why real
  # A rewinding device (/dev/stN) rewinds at every close: each positioning is
  # undone and every read starts again at File 0, which looks like a damaged
  # tape and is not (review 15 UX4-5).
  real=$(readlink -f -- "$DEVICE" 2>/dev/null || true)
  [ -n "$real" ] || real=$DEVICE
  case ${real##*/} in
  st[0-9]*)
    die "$DEVICE is a REWINDING tape device${real:+ ($real)}: it rewinds the tape each time a command ends, so every move along the tape is undone and every read starts again at File 0, which looks like a damaged tape and is not. Nothing has been read.
       Use the non-rewinding device of the same drive: /dev/n${real##*/}, or in ls -l /dev/tape/by-id/ the entry whose name ends -nst."
    ;;
  esac
  # A device this user cannot read is the user's access, whatever mt is
  # installed: GNU cpio's mt refuses setblk before it opens the device, and
  # the mt calls after it say nothing (r24-delta heir-sh-2). The script
  # writes nothing to the tape, so reading is all it needs.
  if [ -e "$DEVICE" ] && [ ! -r "$DEVICE" ]; then
    die_tape_group "Permission denied (this user may not read it)"
  fi
  ver=$("$MT" --version 2>&1 | head -n 1 || true)
  if "$MT" -f "$DEVICE" setblk "$BLOCK" 2>"$WORK/mt.err"; then
    return 0
  fi
  why=$(head -n 1 "$WORK/mt.err" 2>/dev/null || true)
  case $why in
  *"Permission denied"*) die_tape_group "$why" ;;
  esac
  case "$ver $why" in
  *mt-st*)
    # mt-st's setblk answers "No medium found" while a cartridge still loads,
    # where a rewind waits for the load (measured on an HP LTO-6, heir2-C2):
    # one rewind, and the setblk once more.
    case $why in
    *"No medium found"*)
      note "$DEVICE has no cartridge ready: waiting once for one still loading (mt rewind)."
      "$MT" -f "$DEVICE" rewind 2>/dev/null || true
      if "$MT" -f "$DEVICE" setblk "$BLOCK" 2>"$WORK/mt.err"; then return 0; fi
      why=$(head -n 1 "$WORK/mt.err" 2>/dev/null || true)
      ;;
    esac
    die "cannot set the block size on $DEVICE: ${why:-mt failed}
       mt-st itself refused, so the device is the problem: is $DEVICE a tape drive with a cartridge loaded?
       List the drives: ls -l /dev/tape/by-id/"
    ;;
  *"GNU cpio"* | *"invalid argument"* | *setblk*)
    warn "'$MT' is not mt-st (${ver:-unknown version}) and cannot set the block size."
    echo "         Reading $DEVICE in whatever mode the drive is in. In variable-block mode, the" >&2
    echo "         st driver's default, dd bs=512k reads each 512 KiB tape block whole and this" >&2
    echo "         works. If a read fails, install mt-st (apt install mt-st) and run again." >&2
    ;;
  *)
    die "cannot set the block size on $DEVICE with '$MT' (${ver:-unknown version}): ${why:-mt failed}
       Is $DEVICE a tape drive with a cartridge loaded? ls -l /dev/tape/by-id/"
    ;;
  esac
}

# CUR is the tape file the head sits at the START of, or empty when that is
# not known for certain. It is 0 after a rewind and pos+1 after a read that
# took file pos through its filemark; a failed mt or dd, or a read that
# stopped inside a file, empties it. seek_to moves only forward from a known
# CUR and rewinds whenever it is unknown or behind the target, so any doubt
# costs a rewind and never a read of the wrong file.
CUR=""
MT_STATUS_WARNED=0

mt_position() {
  "$MT" -f "$DEVICE" status 2>/dev/null | awk '
    { l = tolower($0) }
    l ~ /file number *=/  { s = l; sub(/.*file number *= */, "", s); sub(/[^-0-9].*/, "", s); f = s }
    l ~ /block number *=/ { s = l; sub(/.*block number *= */, "", s); sub(/[^-0-9].*/, "", s); b = s }
    END { if (f ~ /^-?[0-9][0-9]*$/ && b ~ /^-?[0-9][0-9]*$/) print f, b }
  ' || true
}

seek_to() { # <tape file>: the head at its start, or 1
  local pos=$1 from=$CUR here
  CUR=""
  if [ -n "$from" ]; then
    here=$(mt_position)
    if [ -z "$here" ]; then
      if [ "$MT_STATUS_WARNED" = 0 ]; then
        note "'$MT status' gave no file number this script can read; rewinding before every read (slower, still correct)."
        MT_STATUS_WARNED=1
      fi
      from=""
    elif [ "$here" != "$from 0" ]; then
      note "the drive reports file/block $here, not the start of file $from; rewinding to be sure."
      from=""
    fi
  fi
  if [ -n "$from" ] && [ "$pos" -eq "$from" ]; then
    :
  elif [ -n "$from" ] && [ "$pos" -gt "$from" ]; then
    "$MT" -f "$DEVICE" fsf $((pos - from)) 2>/dev/null || return 1
  else
    "$MT" -f "$DEVICE" rewind 2>/dev/null || return 1
    if [ "$pos" -gt 0 ]; then
      "$MT" -f "$DEVICE" fsf "$pos" 2>/dev/null || return 1
    fi
  fi
  CUR=$pos
}

dd_detail() { # [file of dd's words]
  { grep -v -e 'records in$' -e 'records out$' -e 'bytes.*copied' "${1:-$WORK/dd.err}" 2>/dev/null | tail -n 2; } || true
}

# Read tape file $1 into file $2, at most $3 bytes of it (all of it when $3 is
# empty), or, with $3 empty, no more than $4 blocks of it: dd stops there and
# reads no further. Returns 1 when the tape cannot give it. A work directory
# that cannot take it ends the run, saying that.
fetch() { # <tape file> <out> [<bytes>] [<blocks>]
  local pos=$1 out=$2 size=${3:-} blocks=${4:-} msg="" rc=0
  seek_to "$pos" || return 1
  CUR=""
  if [ -n "$size" ]; then
    msg=$({ dd if="$DEVICE" bs="$BLOCK" 2>"$WORK/dd.err" | {
      head -c "$size" >"$out"
      cat >/dev/null
    }; } 2>&1) || rc=$?
  else
    msg=$({ dd if="$DEVICE" bs="$BLOCK" ${blocks:+"count=$blocks"} 2>"$WORK/dd.err" | cat >"$out"; } 2>&1) || rc=$?
  fi
  # The copy is written by head, whose status the group's last command (cat)
  # hides: what head said is read from its words.
  if is_full_text "$msg $(cat "$WORK/dd.err" 2>/dev/null || true)"; then
    die_io "reading tape file $pos into the work directory failed" "$msg" "$WORK"
  fi
  if [ "$rc" -ne 0 ] || [ -n "$msg" ]; then
    note "reading tape file $pos failed: ${msg:-$(dd_detail)}"
    return 1
  fi
  [ -s "$out" ] || return 1
  # A read cut at its count may have stopped inside the file: the head's
  # place is not known. A shorter file was read whole, filemark and all.
  if [ -n "$blocks" ] && [ "$(($(wc -c <"$out")))" -ge $((blocks * BLOCK)) ]; then return 0; fi
  CUR=$((pos + 1))
}

# File 0 and the front index are read no further than 16 MiB, as tapectl's own
# reader holds them (SMALL_FILE_CAP): a longer file is neither, and only one
# block past that is read, to know it. 0: read into $2; 1: not read; 2: longer.
SMALL_MAX_BLOCKS=32
SMALL_MAX_BYTES=$((SMALL_MAX_BLOCKS * BLOCK))
fetch_small() { # <tape file> <out>
  fetch "$1" "$2" "" $((SMALL_MAX_BLOCKS + 1)) || return 1
  [ "$(($(wc -c <"$2")))" -gt "$SMALL_MAX_BYTES" ] || return 0
  return 2
}

# Read tape file $1 into file $2, its first $3 bytes, as fetch does, and hash
# the same bytes as they are written: a slice is read once, never read back
# to be hashed. The hash of the bytes as they streamed is left in FETCH_SHA
# and the length of the copy in FETCH_GOT; the caller trusts the hash only
# for a copy that holds every byte. Returns 1 when the tape cannot give it.
# A work directory that cannot take it ends the run, saying that.
FETCH_SHA=""
FETCH_GOT=""
fetch_hashed() { # <tape file> <out> <bytes>
  local pos=$1 out=$2 size=$3
  FETCH_SHA=""
  FETCH_GOT=""
  rm -f "$WORK/stream.sha"
  seek_to "$pos" || return 1
  CUR=""
  read_hashed "$size" "$out" "$WORK/dd.err" "$WORK/stream.sha"
  judge_hashed "$pos" "$out" "$WORK/dd.err" "$WORK/stream.sha"
}

# The read itself, from the head (at the start of the file): its first $1
# bytes into $2 and their hash into $4 as they stream, dd's words in $3. What
# the tools said is left in FH_MSG and the pipeline's status in FH_RC. The
# read ahead runs this alone, in a job of its own.
FH_MSG=""
FH_RC=0
read_hashed() { # <bytes> <out> <file for dd's words> <file for the hash>
  FH_MSG=""
  FH_RC=0
  FH_MSG=$({ dd if="$DEVICE" bs="$BLOCK" 2>"$3" | {
    head -c "$1" | tee "$2" | sha256sum >"$4"
    cat >/dev/null
  }; } 2>&1) || FH_RC=$?
}

# fetch_hashed's verdict on what read_hashed left (FH_MSG, FH_RC and the
# files), wherever it ran.
judge_hashed() { # <tape file> <out> <file of dd's words> <file of the hash>
  local pos=$1 out=$2 sum=""
  # The copy is written by tee, whose status (and head's) the group's last
  # command (cat) hides: what they said is read from their words.
  if is_full_text "$FH_MSG $(cat "$3" 2>/dev/null || true)"; then
    die_io "reading tape file $pos into the work directory failed" "$FH_MSG" "$WORK"
  fi
  if [ "$FH_RC" -ne 0 ] || [ -n "$FH_MSG" ]; then
    note "reading tape file $pos failed: ${FH_MSG:-$(dd_detail "$3")}"
    return 1
  fi
  [ -s "$out" ] || return 1
  CUR=$((pos + 1))
  sum=$(cat "$4" 2>/dev/null || true)
  sum=${sum%% *}
  FETCH_SHA=${sum#\\}
  FETCH_GOT=$({ wc -c <"$out"; } 2>/dev/null | tr -d ' ' || true)
}

# ---- the read ahead: the next slice comes off the tape while one decrypts ----

# One slice ahead, only on the cartridge in the drive, and only where the
# work directory has room for it (ahead_room): once slice k's encrypted copy
# has passed its hash, the slice the caller asks for next is read into
# slice.enc.next by a job of its own while k is decrypted and fed
# (ahead_next). Without the room, nothing is read ahead and nothing is said:
# the space check asks for one slice twice, and that is enough. When that slice is asked for, the job is waited for and its
# read is judged by the same words as a read made then (ahead_take). Any
# other slice asked for, the end of a feed, and every prompt find the job
# waited for and its copy removed first (ahead_drop), so no tape device is
# open and no slice file waits at a prompt; the way out stops it (ahead_kill).
# The job writes only its own files: what its tools said (ahead.msg), dd's
# words (ahead.dd), the hash (ahead.sha), and last its slice and status
# (ahead.rc). The drive is brought to the file here, before the job starts,
# so CUR and seek_to's notes stay in this shell.
ahead_job() { # <slice> <bytes>
  trap - EXIT INT HUP TERM
  read_hashed "$2" "$WORK/slice.enc.next" "$WORK/ahead.dd" "$WORK/ahead.sha"
  printf '%s' "$FH_MSG" >"$WORK/ahead.msg"
  echo "$1 $FH_RC" >"$WORK/ahead.rc"
}

ahead_clear() {
  rm -f "$WORK/slice.enc.next" "$WORK/ahead.msg" "$WORK/ahead.dd" "$WORK/ahead.sha" "$WORK/ahead.rc"
  AHEAD_K=""
  AHEAD_POS=""
  AHEAD_SEEK=0
}

# Is the work directory on the file system of the unit's files ($1)? Then
# what tar has not yet written counts against a read ahead's room (ahead_room).
# Unknown is taken as the same.
ahead_disk() { # <destination>
  local f1 f2
  f1=$(fs_id "$WORK")
  f2=$(fs_id "$1")
  AHEAD_SHARED=1
  if [ -n "$f1" ] && [ -n "$f2" ] && [ "$f1" != "$f2" ]; then AHEAD_SHARED=0; fi
}

# Has the work directory room, now, for slice $1's plain cut about to be
# written, slice $2's encrypted copy and a block? The free space is measured
# as check_space measures it, by df, just before the read would begin: it
# already counts slice $1's encrypted copy and the files tar has written. On
# the file system of the unit's files, two blocks more are kept free for what
# tar's pipe may still hold of the slice before (up to 1 MiB under uutils).
# When df cannot say, there is no room. Without the room nothing is read
# ahead; the restore reads one slice at a time, as the space check allows.
ahead_room() { # <slice being decrypted> <slice to read ahead>
  local k=$1 n=$2 free need
  is_uint "${SL_SIZE[$k]:-}" && is_uint "${SL_ENC[$n]:-}" || return 1
  free=$(free_kb "$WORK")
  is_uint "$free" || return 1
  need=$((SL_SIZE[k] + SL_ENC[n] + BLOCK))
  if [ "$AHEAD_SHARED" = 1 ]; then need=$((need + 2 * BLOCK)); fi
  [ $((free * 1024)) -ge "$need" ]
}

# Begin reading slice $2, NEXT_WANT as the caller set it, while slice $1 is
# decrypted, when the caller will ask for it next and a read then would
# reach the tape: it is on the cartridge in the drive, not already found
# bad, and its file is the one the manifest and the front index agree on
# (prepare_slice's checks before a read); and when the work directory has
# room for it. Never more than one, and never once quit was answered.
ahead_next() { # <slice being decrypted> <slice>
  local k=$1 n=${2:-} p
  [ -z "$AHEAD_K" ] && [ "$QUIT" = 0 ] && is_uint "$n" && [ "$n" -ge 1 ] && [ "$n" -le "$NSL" ] || return 0
  p=${SL_HERE[$n]:-}
  [ -n "$p" ] || return 0
  if awk -F'|' -v k="$n" '($1 + 0) == (k + 0) { f = 1 } END { exit f ? 0 : 1 }' "$WORK/bad.slices" 2>/dev/null; then
    return 0
  fi
  [ "$(file_type_at "$p" "$FILES_TXT")" = data_slice ] &&
    [ "$(file_size_at "$p" "$FILES_TXT")" = "${SL_ENC[$n]}" ] &&
    [ "$(file_hash_at "$p" "$FILES_TXT")" = "${SL_SHAE[$n]}" ] || return 0
  ahead_room "$k" "$n" || return 0
  ahead_clear
  AHEAD_K=$n
  AHEAD_POS=$p
  if ! seek_to "$p"; then
    # The verdict of a read that cannot begin, kept for when it is asked for.
    AHEAD_SEEK=1
    return 0
  fi
  CUR=""
  # A process group of its own (set -m), so that the way out can stop the job
  # and every tool in it. It holds no descriptor of tar's input (4) or of the
  # unit list (3), and reads nothing from the heir.
  set -m
  (ahead_job "$n" "${SL_ENC[$n]}") </dev/null >/dev/null 2>/dev/null 3<&- 4>&- &
  AHEAD_PID=$!
  set +m
}

# Wait for the job; 0 when it left the outcome of slice $1's read.
ahead_wait() { # <slice>
  local rc=0 got="" st=""
  [ -n "$AHEAD_PID" ] || return 1
  wait "$AHEAD_PID" 2>/dev/null || rc=$?
  AHEAD_PID=""
  if [ -f "$WORK/ahead.rc" ]; then read -r got st <"$WORK/ahead.rc" || true; fi
  [ "$rc" = 0 ] && [ "$got" = "$1" ] && is_uint "$st" || return 1
  FH_RC=$st
  FH_MSG=$(cat "$WORK/ahead.msg" 2>/dev/null || true)
}

# The read ahead is not wanted (another slice is asked for, a feed ends, a
# prompt comes): it is waited for and its copy removed. The head is where the
# read left it: after the file when it read whole, unknown otherwise.
ahead_drop() {
  [ -n "$AHEAD_K" ] || return 0
  CUR=""
  if ahead_wait "$AHEAD_K" && [ "$FH_RC" = 0 ] && [ -z "$FH_MSG" ] && [ -s "$WORK/slice.enc.next" ]; then
    CUR=$((AHEAD_POS + 1))
  fi
  ahead_clear
}

# Slice $1, asked for, from its read ahead: fetch_hashed's verdict, in the
# same words. A job that left no outcome (it could not write one) is no
# verdict: the slice is read again here, as it would have been.
ahead_take() { # <slice> <tape file>
  local k=$1 pos=$2 rc=0
  FETCH_SHA=""
  FETCH_GOT=""
  CUR=""
  if [ "$AHEAD_SEEK" = 1 ]; then
    ahead_clear
    return 1
  fi
  if ! ahead_wait "$k" || { [ -e "$WORK/slice.enc.next" ] && ! mv -f "$WORK/slice.enc.next" "$WORK/slice.enc" 2>/dev/null; }; then
    ahead_clear
    rm -f "$WORK/slice.enc"
    fetch_hashed "$pos" "$WORK/slice.enc" "${SL_ENC[$k]}"
    return
  fi
  judge_hashed "$pos" "$WORK/slice.enc" "$WORK/ahead.dd" "$WORK/ahead.sha" || rc=$?
  ahead_clear
  return "$rc"
}

# The way out: the job and every tool in its process group are stopped, and
# waited for until none is left running, before the work directory is
# removed. Its process id is one this shell has not yet waited for, so it is
# still the job's own.
# Is a process of the job's group still running? The kill orphans the job's
# tools, and where nothing reaps orphans (a container whose first process does
# not) each stays a zombie, which still answers kill -0 for the group but has
# closed every file it had, the tape included: a zombie is not running. Read
# from /proc/PID/stat (the state, then the parent, then the group, after the
# name's last ") "); kill -0 only where /proc cannot be read.
ahead_running() {
  local f st rest state grp
  if [ ! -r /proc/self/stat ]; then
    kill -0 -- "-$AHEAD_PID" 2>/dev/null
    return
  fi
  for f in /proc/[0-9]*/stat; do
    st=""
    read -r st 2>/dev/null <"$f" || [ -n "$st" ] || continue
    rest=${st##*) }
    state=${rest%% *}
    rest=${rest#* }
    rest=${rest#* }
    grp=${rest%% *}
    if [ "$grp" = "$AHEAD_PID" ] && [ "$state" != Z ] && [ "$state" != X ]; then return 0; fi
  done
  return 1
}

ahead_kill() {
  local n=0
  if [ -n "$AHEAD_PID" ]; then
    kill -TERM -- "-$AHEAD_PID" 2>/dev/null || kill -TERM "$AHEAD_PID" 2>/dev/null || true
    wait "$AHEAD_PID" 2>/dev/null || true
    while ahead_running && [ "$n" -lt 600 ]; do
      sleep 0.1 2>/dev/null || sleep 1
      n=$((n + 1))
    done
    AHEAD_PID=""
  fi
  AHEAD_K=""
}

# sha256 of tape file $1, its first $2 bytes (all when empty), hashed as it
# streams off the tape. The hash is left in TAPE_SHA. Returns 1 when the file
# cannot be reached or yields no bytes.
EMPTY_SHA256=e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
TAPE_SHA=""
hash_tape_file() { # <tape file> [<bytes>]
  local pos=$1 size=${2:-} sum
  TAPE_SHA=""
  seek_to "$pos" || return 1
  CUR=""
  if [ -n "$size" ]; then
    sum=$(dd if="$DEVICE" bs="$BLOCK" 2>"$WORK/dd.err" | {
      head -c "$size" | sha256sum
      cat >/dev/null
    }) || {
      note "reading tape file $pos failed: $(dd_detail)"
      return 1
    }
  else
    sum=$(dd if="$DEVICE" bs="$BLOCK" 2>"$WORK/dd.err" | sha256sum) || {
      note "reading tape file $pos failed: $(dd_detail)"
      return 1
    }
  fi
  sum=${sum%% *}
  sum=${sum#\\}
  [ -n "$sum" ] && [ "$sum" != "$EMPTY_SHA256" ] || return 1
  CUR=$((pos + 1))
  TAPE_SHA=$sum
}

sha_of_file() { # <file>
  local s
  s=$(sha256sum <"$1") || return 1
  s=${s%% *}
  printf '%s' "${s#\\}"
}

# ---- text helpers ----

# The value of `key = value` in a TOML text, the first match, quotes taken off.
toml_val() { # <file> <key>
  awk -v k="$2" '
    ($1 "") == (k "") && $2 == "=" { v = $0; sub(/^[^=]*= */, "", v); sub(/^"/, "", v); sub(/"[ \t]*$/, "", v); print v; exit }
  ' "$1"
}

AWK_FILES='
/^\[\[files\]\]/ { if (p != "") print p "|" t "|" s "|" h; p = ""; t = ""; s = ""; h = "" }
/^position = /         { p = $3 }
/^type = /             { t = $3; gsub(/"/, "", t) }
/^size_bytes = /       { s = $3 }
/^sha256_encrypted = / { h = $3; gsub(/"/, "", h) }
END { if (p != "") print p "|" t "|" s "|" h }
'

# A front index (or the seal's copy of it) is a total, ordered map: positions
# 0, 1, 2 ... with no gap, one front_index entry at 3, one seal_marker entry
# and it last, and (when `total` is given, as the seal's own count is) exactly
# `total` entries; File 3 is not held to File 0's count (volume-format-v3.md
# section 1.2: a damaged File 0 never becomes a hard stop). A position is written
# as a plain decimal number, with no leading zero: bash would read one as octal.
AWK_CONSISTENT='
BEGIN { FS = "|" }
{
  if ($1 !~ /^(0|[1-9][0-9]*)$/) bad = "a position is not a non-negative integer, written plainly"
  else if (($1 + 0) != NR - 1) bad = "positions are not contiguous from 0"
  if (($2 "") == "front_index") { fi++; if (($1 + 0) != 3) bad = "the front_index entry is not at position 3" }
  if (($2 "") == "seal_marker") { sm++; smrow = NR }
}
END {
  if (NR == 0) bad = "the list is empty"
  else if (fi != 1) bad = "expected one front_index entry, found " fi + 0
  else if (sm != 1 || smrow != NR) bad = "the seal_marker entry is not the one last entry"
  else if (total != "" && NR != total + 0) bad = "it has " NR " entries and the plan has " total
  if (bad != "") { print bad > "/dev/stderr"; exit 1 }
}
'

file_field() { # <field: 2 type, 3 size, 4 hash> <position> <list file>
  awk -F'|' -v f="$1" -v p="$2" '($1 + 0) == (p + 0) && $1 != "" { print $f; exit }' "$3"
}
file_type_at() { file_field 2 "$1" "$2"; }
file_size_at() { file_field 3 "$1" "$2"; }
file_hash_at() { file_field 4 "$1" "$2"; }

# ---- File 0, the front index, the seal ----

LABEL="" UUID="" TOTAL_FILES="" FRONT_INDEX=3 SEAL_MARKER="" TAPECTL_VERSION="" MEDIA_TYPE="" CREATED_AT=""
FILES_TXT="" FILES_SOURCE=""
# The seal marker's own copy of the map, where File 3 reads and the two ends of
# the tape disagree (learn_end): neither vouches for the other, so an envelope
# is looked for through both (volume-format-v3.md 7.2 steps 3 and 4).
ALT_TXT=""
ENDED_AFTER="" SEAL_STATE="" SEAL_BINDS="" SEAL_FILE_COUNT="" SEAL_SEALED_AT=""
FRONT_INDEX_HASH=""
LABEL_FROM="" # where the label came from, when File 0 gave none (label_from_map)

# The way on from a refusal on File 0's word. The refusal stays (volume-
# format-v3.md 1.2 rule 1); its words are $1 unless the seal marker reads and
# states Layout 3 and no feature. Then File 0 may be the damaged one, and the
# RESTORE.sh in this tape's File 2 is this same script: the words say what the
# seal states and point to File 1's steps by hand (ADR-0012 item 313).
file0_way_on() { # <the way on otherwise>
  local lv=""
  if read_seal; then lv=$(toml_val "$WORK/seal.toml" layout_version || true); fi
  if [ "$lv" = 3 ] && [ -z "$(unknown_features "$(requires_of "$WORK/seal.toml" || true)")" ]; then
    printf '%s' "But the seal marker at the end of this tape states layout_version = 3 and requires no feature this script does not know, which is what this script reads: File 0 may be damaged. This script refuses on File 0's word all the same, and so does the RESTORE.sh in this tape's File 2 if it is this script.
       Restore by hand, by the steps of File 1: mt -f $DEVICE_WORD rewind; mt -f $DEVICE_WORD fsf 1; dd if=$DEVICE_WORD bs=512k | tr -d '\\0' | less"
  else
    printf '%s' "$1"
  fi
}

die_other_layout() { # <magic> <layout_version>
  die "this is a tapectl volume of Layout $(safe_str "${2:-unknown}") (magic $(safe_str "${1:-none}")), label $(safe_str "$LABEL"). This RESTORE.sh reads Layout 3 only.
       $(file0_way_on "Read it with the tapectl that wrote it, or with the RESTORE.sh in its own File 2:
         mt -f $DEVICE_WORD rewind; mt -f $DEVICE_WORD fsf 2; dd if=$DEVICE_WORD bs=512k | tr -d '\\0' > RESTORE-OLD.sh")"
}

# $1 is a TOML text with a `requires` list; the feature names it holds.
requires_of() {
  local v
  v=$(toml_val "$1" requires)
  printf '%s' "$v" | tr -d '[]",' | tr -s ' ' | sed 's/^ //; s/ $//'
}

# The features this script knows (volume-format-v3.md 1.2): mlkem768x25519,
# every age file on the tape sealed to post-quantum keys (tapectl 2.2.0 and
# later; ADR-0012 item 336). A tape tapectl 2.0 or 2.1 wrote requires none.
KNOWN_FEATURES="mlkem768x25519"

# $1 is a feature list as requires_of gives it; the features in it this
# script does not know, in its order.
unknown_features() {
  local f out="" feats=()
  read -r -a feats <<<"${1:-}" || true
  for f in ${feats[@]+"${feats[@]}"}; do
    case " $KNOWN_FEATURES " in
    *" $f "*) ;;
    *) out="${out:+$out }$f" ;;
    esac
  done
  printf '%s' "$out"
}

# 1 once File 0 or a seal marker of this run requires mlkem768x25519
# (check_requires; PQ_WHAT names the first that did), or a key file given
# holds a post-quantum key (PQ_KEYFILE, below).
PQ_TAPE=0
PQ_WHAT=""
AGE_CHECKED=0

# A key file that holds a post-quantum key line (AGE-SECRET-KEY-PQ-1) asks the
# age its version too, whatever the tape states: where neither File 0 nor the
# seal marker reads, nothing else would, and an age older than 1.3 cannot read
# such a key file (HEIR-1). PQ_KEYFILE names the first.
PQ_KEYFILE=""
key_holds_pq() { # <key file>
  local line
  while IFS= read -r line || [ -n "$line" ]; do
    case $line in AGE-SECRET-KEY-PQ-1*) return 0 ;; esac
  done <"$1" 2>/dev/null
  return 1
}
for k in ${KEYS[@]+"${KEYS[@]}"}; do
  if key_holds_pq "$k"; then
    PQ_KEYFILE=$k
    PQ_TAPE=1
    break
  fi
done

# A feature this script does not know is refused by name. One it knows is
# noted: mlkem768x25519 is what check_age asks the age for.
check_requires() { # <what> <file>
  local all feats way="Use a newer tapectl, the tapectl that wrote this tape, or the RESTORE.sh in this tape's own File 2."
  all=$(requires_of "$2")
  case " $all " in
  *" mlkem768x25519 "*)
    [ -n "$PQ_WHAT" ] || PQ_WHAT=$1
    PQ_TAPE=1
    ;;
  esac
  feats=$(unknown_features "$all")
  [ -n "$feats" ] || return 0
  [ "$1" != "File 0" ] || way=$(file0_way_on "$way")
  die "$1 requires feature(s) this RESTORE.sh does not know: $(safe_str "$feats").
       $way"
}

# Only age 1.3 or later reads a file sealed to a post-quantum key (ADR-0012
# item 336). On a tape that requires mlkem768x25519, before age runs on
# anything, and only in a mode that runs it, the age on PATH is asked its
# version: one below 1.3 is refused, naming it and where it is. A version this
# cannot read (a build from source says "(devel)") is warned about and the run
# goes on: an heir is never stopped by the words a working age prints. A tape
# that requires nothing (tapectl 2.0 and 2.1 wrote it) is not checked.
# An age that cannot run on this computer (built for another machine, or for
# a loader this one lacks) is said to be that, never damage on the tape
# (review 15 B10-3): asked once, in every mode that runs age, whatever the
# tape requires. AGE_CANNOT is the FATAL's text.
AGE_RAN=0
AGE_CANNOT=""
age_cannot_run() { # <status> <words>
  local path machine words bit="chmod +x on it"
  path=$(command -v age 2>/dev/null || echo age)
  if qword "$path"; then bit="chmod +x $REPLY"; fi
  machine=$(uname -m 2>/dev/null || echo unknown)
  words=$(printf '%s' "$2" | head -n 1)
  # No execute bit, or a noexec mount (a stick a desktop mounted): bash finds
  # the file all the same, and running it ends 126 "Permission denied"
  # (r24-delta heir-sh-7). That is not a build for another computer.
  case "$1 $words" in
  "126 "*[Pp]"ermission denied"*)
    AGE_CANNOT="the age at $(safe_str "$path") may not be run here (status 126: $(safe_str "${words:0:160}")): the file has no execute bit, or it lies on a file system mounted noexec (a USB stick as a desktop mounts it often is). Nothing on the tape has been called damaged.
       Give it the execute bit ($bit), or copy it to this computer's own disk and give it the bit there (cp it into ~/kit, then chmod 755 ~/kit/age); put its directory first on PATH (PATH=/that/directory:\$PATH) and run the same command again.$(sudo_path_hint)"
    return 0
    ;;
  esac
  AGE_CANNOT="the age at $(safe_str "$path") cannot run on this computer (status $1: $(safe_str "${words:0:160}")); \`uname -m\` says $machine. Nothing on the tape has been called damaged.
       Use an age built for this computer: a release of 1.3.0 or later for it from https://github.com/FiloSottile/age/releases (the Heir Kit's is built for x86_64 Linux). Put its directory first on PATH (PATH=/that/directory:\$PATH) and run the same command again.$(sudo_path_hint)"
}
age_runs() {
  [ "$AGE_RAN" = 0 ] || return 0
  case " $(tools_of_mode "$MODE") " in
  *" age "*) ;;
  *) return 0 ;;
  esac
  AGE_RAN=1
  local out rc=0
  out=$(age --version 2>&1 </dev/null) || rc=$?
  case "$rc $out" in
  "126 "* | "127 "* | *"Exec format error"* | *"cannot execute"*)
    age_cannot_run "$rc" "$out"
    die "$AGE_CANNOT"
    ;;
  esac
}

check_age() {
  age_runs
  { [ "$PQ_TAPE" = 1 ] && [ "$AGE_CHECKED" = 0 ]; } || return 0
  case " $(tools_of_mode "$MODE") " in
  *" age "*) ;;
  *) return 0 ;;
  esac
  AGE_CHECKED=1
  local path out shown word major rest minor why get
  path=$(command -v age 2>/dev/null || true)
  out=$(age --version 2>&1 </dev/null | head -n 1 || true)
  shown=$(printf '%s' "${out:0:120}" | tr -c 'A-Za-z0-9 ._/:=,+()-' '?')
  word=${out%% *}
  word=${word#v}
  major=${word%%.*}
  rest=${word#*.}
  minor=${rest%%[!0-9]*}
  if [ -n "$PQ_WHAT" ]; then
    why="this tape's files are sealed to post-quantum keys ($PQ_WHAT requires mlkem768x25519), which only age 1.3 or later can read"
  else
    why="the key file '$(safe_str "$PQ_KEYFILE")' holds a post-quantum key (AGE-SECRET-KEY-PQ-1...), which only age 1.3 or later can read"
  fi
  get="age 1.3 or later: if you have the Heir Kit, the \`age\` in the Heir Kit, beside the Heir Kit's RESTORE.sh; otherwise a release of 1.3.0 or later from https://github.com/FiloSottile/age/releases (its Linux build needs no installation). The age that Ubuntu 26.04 and Debian 13 (trixie) install, 1.2.1, is too old. Put the directory that holds the newer age first on PATH (PATH=/that/directory:\$PATH) and run the same command again.$(sudo_path_hint)"
  if [ "$major" = "$word" ] || ! is_uint "$major" || ! is_uint "$minor" || [ "${#major}" -gt 9 ] || [ "${#minor}" -gt 9 ]; then
    warn "the age this script runs ($(safe_str "${path:-age}")) gives a version this script cannot read ('$shown'), and $why. Going on: if this age is older than 1.3 it cannot read the files: it refuses a post-quantum key file as \"unknown identity type\", as any age does a key line not typed as the paper shows it (in capitals, starting AGE-SECRET-KEY-PQ-1), and this script then stops, naming the key file. If it does, check the key line, and use $get"
    return 0
  fi
  if [ $((10#$major)) -lt 1 ] || { [ $((10#$major)) -eq 1 ] && [ $((10#$minor)) -lt 3 ]; }; then
    die "$why, and the age this script runs is version $(safe_str "$word") ($(safe_str "${path:-age}")). Nothing of this tape's envelopes or slices has been read.
       Use $get"
  fi
}

# The seal marker's own claims. A layout_version other than 3 is another
# layout, refused by name (volume-format-v3.md 1.2 rule 1). Where File 0
# states no magic or no layout_version (it is damaged, or did not read), the
# seal's decides in its place (rule 2), whether the seal keeps its parse rules
# or not. Where File 0 states Layout 3, a seal that keeps them ($1 is valid:
# seal_valid passed) is refused all the same; one that does not is no seal,
# and states nothing. Then the seal's `requires`, whatever File 0 states.
check_seal_claims() { # [valid]
  local lv
  lv=$(toml_val "$WORK/seal.toml" layout_version)
  if [ -n "$lv" ] && [ "$lv" != 3 ]; then
    if [ -z "$(toml_val "$WORK/file0.txt" magic)" ] || [ -z "$(toml_val "$WORK/file0.txt" layout_version)" ]; then
      die "the seal marker at the end of this tape states layout_version $(safe_str "$lv"), and File 0 states no magic or no layout_version: this is read as a tapectl volume of Layout $(safe_str "$lv"). This RESTORE.sh reads Layout 3 only.
       Read it with the tapectl that wrote it, or with the RESTORE.sh in its own File 2:
         mt -f $DEVICE_WORD rewind; mt -f $DEVICE_WORD fsf 2; dd if=$DEVICE_WORD bs=512k | tr -d '\\0' > RESTORE-OLD.sh"
    elif [ "${1:-}" = valid ]; then
      die "the seal marker at the end of this tape states layout_version $(safe_str "$lv"), and File 0 states Layout 3: the two ends of the tape disagree. This RESTORE.sh refuses a tape whose seal marker states another layout, and reads Layout 3 only.
       If it is a tapectl volume of Layout $(safe_str "$lv"), read it with the tapectl that wrote it. If the seal marker is the damaged file, restore by hand, by the steps of File 1: mt -f $DEVICE_WORD rewind; mt -f $DEVICE_WORD fsf 1; dd if=$DEVICE_WORD bs=512k | tr -d '\\0' | less"
    fi
  fi
  check_requires "the seal marker" "$WORK/seal.toml"
}

# 1 when File 0 gave nothing (a read error, or no bytes) or more than a File 0
# can be (fetch_small). Nothing it states is
# needed to restore, so that is a damaged File 0 and never a hard stop
# (volume-format-v3.md 1.2 rule 2): the run goes on with no File 0 facts, as
# for a File 0 that reads and states nothing. Whether a cartridge is loaded at
# all is asked only when nothing after it reads either (establish).
FILE0_UNREAD=0

bootstrap() {
  tape_init
  local magic lv why got=0
  fetch_small 0 "$WORK/file0.raw" || got=$?
  if [ "$got" != 0 ]; then
    FILE0_UNREAD=1
    : >"$WORK/file0.raw"
    why=$(dd_detail)
    why="cannot be read from $DEVICE${why:+ ($why)}"
    [ "$got" = 1 ] || why="on $DEVICE is longer than 16 MiB, more than a tapectl File 0 can be: no more of it is read"
    warn "File 0 $why. Going on without it, as for a damaged File 0: this is read as a Layout 3 tape, and if a seal marker reads, its own claims decide."
  fi
  tr -d '\0' <"$WORK/file0.raw" >"$WORK/file0.txt"
  magic=$(toml_val "$WORK/file0.txt" magic)
  lv=$(toml_val "$WORK/file0.txt" layout_version)
  LABEL=$(toml_val "$WORK/file0.txt" label)
  if [ -n "$magic" ] && [ "$magic" != tapectl-volume-v3 ]; then die_other_layout "$magic" "$lv"; fi
  if [ -n "$lv" ] && [ "$lv" != 3 ]; then die_other_layout "$magic" "$lv"; fi
  if [ "$FILE0_UNREAD" = 0 ] && { [ -z "$magic" ] || [ -z "$lv" ]; }; then
    warn "File 0 states no magic or no layout_version (a damaged File 0?). Going on as a Layout 3 tape; if a seal marker reads, its own claims decide."
  fi
  check_requires "File 0" "$WORK/file0.txt"
  file0_fields
}

# The facts File 0 states, from $WORK/file0.txt.
file0_fields() {
  LABEL=$(toml_val "$WORK/file0.txt" label)
  UUID=$(toml_val "$WORK/file0.txt" uuid)
  TAPECTL_VERSION=$(toml_val "$WORK/file0.txt" tapectl_version)
  MEDIA_TYPE=$(toml_val "$WORK/file0.txt" media_type)
  CREATED_AT=$(toml_val "$WORK/file0.txt" created_at)
  FRONT_INDEX=$(toml_val "$WORK/file0.txt" front_index)
  SEAL_MARKER=$(toml_val "$WORK/file0.txt" seal_marker)
  TOTAL_FILES=$(toml_val "$WORK/file0.txt" total_files)
  if tape_uint "$FRONT_INDEX"; then FRONT_INDEX=$REPLY; else FRONT_INDEX=3; fi
  if tape_uint "$SEAL_MARKER"; then SEAL_MARKER=$REPLY; else SEAL_MARKER=""; fi
  if tape_uint "$TOTAL_FILES"; then TOTAL_FILES=$REPLY; else TOTAL_FILES=""; fi
}

# Rung 1: File 3. Leaves the parsed map in $WORK/files_from_index.txt.
try_front_index() {
  local got=0
  fetch_small "$FRONT_INDEX" "$WORK/front_index.raw" || got=$?
  [ "$got" != 2 ] || note "the front index is not consistent: tape file $FRONT_INDEX is longer than 16 MiB, more than a tapectl front index can be, and no more of it is read."
  [ "$got" = 0 ] || return 1
  tr -d '\0' <"$WORK/front_index.raw" >"$WORK/front_index.stripped"
  grep '^\[index\]' "$WORK/front_index.stripped" >/dev/null 2>&1 || return 1
  sed -n '/^\[index\]/,$p' "$WORK/front_index.stripped" >"$WORK/index.toml"
  write_held "$WORK/files_from_index.txt" "the front index's map" awk "$AWK_FILES" "$WORK/index.toml"
  [ -s "$WORK/files_from_index.txt" ] || return 1
  awk "$AWK_CONSISTENT" "$WORK/files_from_index.txt" 2>"$WORK/consistent.err" || {
    note "the front index is not consistent: $(head -n 1 "$WORK/consistent.err")"
    return 1
  }
  FRONT_INDEX_HASH=$(sha_of_file "$WORK/front_index.stripped")
}

# The seal marker: the last file before end of data (mt eod, then back over
# two filemarks; GNU mt spells end of data eom), else its planned position:
# File 0's pointer, or $1, the map's seal_marker entry, where File 0 gives
# none (volume-format-v3.md 1.2 rule 6). It is
# found by filemarks, never by READ POSITION or LOCATE. Sets SEAL_* and leaves
# the seal's copy of the map in $WORK/files_from_seal.txt on success.
# The most a seal read takes of the last tape file: 64 MiB, 128 blocks. A seal is
# a short header and one entry of about 170 bytes for each tape file, and
# tapectl holds it to 16 MiB (volume-format-v3.md 5.2 W8: a slice and the seal
# fit in half the room past the early warning; 98,000 entries); the cap is four
# times that. The last file of an unsealed tape is its last data slice, up to
# GiBs, and no more of it than this is read.
SEAL_MAX_BLOCKS=128

read_seal() { # [the planned position by the map]
  local ok=0 at=${SEAL_MARKER:-${1:-}}
  CUR=""
  rm -f "$WORK/seal.raw" "$WORK/seal.stripped"
  if { "$MT" -f "$DEVICE" eod 2>/dev/null || "$MT" -f "$DEVICE" eom 2>/dev/null; } &&
    "$MT" -f "$DEVICE" bsfm 2 2>/dev/null; then
    # What is read is stripped of its zero padding as it comes: one copy, of at
    # most the cap.
    if dd if="$DEVICE" bs="$BLOCK" count="$SEAL_MAX_BLOCKS" 2>"$WORK/dd.err" | tr -d '\0' >"$WORK/seal.stripped" &&
      [ -s "$WORK/seal.stripped" ]; then ok=1; fi
  fi
  if [ "$ok" = 0 ] && [ -n "$at" ]; then
    if fetch "$at" "$WORK/seal.raw" "" "$SEAL_MAX_BLOCKS"; then
      tr -d '\0' <"$WORK/seal.raw" >"$WORK/seal.stripped"
      rm -f "$WORK/seal.raw"
      ok=1
    fi
  fi
  CUR=""
  [ "$ok" = 1 ] || return 1
  grep '^\[seal\]' "$WORK/seal.stripped" >/dev/null 2>&1 || return 1
  sed -n '/^\[seal\]/,$p' "$WORK/seal.stripped" >"$WORK/seal.toml"
  return 0
}

# Does the seal read as a seal, by its parse rules (S1, S2, S4, S5)? A seal
# that breaks one is no seal and the tape reads as unsealed.
seal_valid() {
  local ea fc
  ea=$(toml_val "$WORK/seal.toml" ended_after)
  fc=$(toml_val "$WORK/seal.toml" file_count)
  if ! is_uint "$ea" || ! is_uint "$fc" || [ "${#ea}" -gt 15 ] || [ "${#fc}" -gt 15 ]; then
    note "the seal marker states ended_after = $(safe_str "$ea") and file_count = $(safe_str "$fc"): not a valid seal (rule S2); the tape is read as unsealed."
    return 1
  fi
  if [ $((10#$ea + 2)) -ne $((10#$fc)) ]; then
    note "the seal marker's ended_after is not file_count - 2 (rule S1); it is not a valid seal and the tape is read as unsealed."
    return 1
  fi
  write_held "$WORK/files_from_seal.txt" "the seal marker's map" awk "$AWK_FILES" "$WORK/seal.toml"
  if ! awk -v total="$((10#$fc))" "$AWK_CONSISTENT" "$WORK/files_from_seal.txt" 2>"$WORK/consistent.err"; then
    note "the seal marker's copy of the front index is not consistent ($(head -n 1 "$WORK/consistent.err")); the tape is read as unsealed."
    return 1
  fi
  if [ "$(file_type_at "$((10#$ea))" "$WORK/files_from_seal.txt")" != data_slice ]; then
    note "the seal marker says the tape ended after file $((10#$ea)), which is not a data slice (rule S5); the tape is read as unsealed."
    return 1
  fi
  SEAL_FILE_COUNT=$((10#$fc))
  ENDED_AFTER=$((10#$ea))
  SEAL_SEALED_AT=$(toml_val "$WORK/seal.toml" sealed_at)
}

learn_end() {
  ENDED_AFTER=""
  SEAL_STATE=unsealed
  SEAL_BINDS=""
  # The map is File 3's here: its last entry is the seal_marker one.
  if ! read_seal "$(last_planned)"; then
    warn "no seal marker found as the last file: the tape is read as unsealed. A planned file that is not on the tape fails when it is read."
    return 0
  fi
  check_seal_claims
  if ! seal_valid; then
    ENDED_AFTER=""
    warn "the last file is not a valid seal marker: the tape is read as unsealed."
    return 0
  fi
  check_seal_claims valid
  local want
  want=$(toml_val "$WORK/seal.toml" front_index_sha256)
  if [ -n "$FRONT_INDEX_HASH" ]; then
    if [ "$want" = "$FRONT_INDEX_HASH" ]; then SEAL_BINDS=yes; else SEAL_BINDS=no; fi
  fi
  # A seal that does not bind File 3, or that counts more files than the plan,
  # is not trusted (volume-format-v3.md 7.2 step 3, R2): the tape reads as
  # unsealed, its ended_after is not used, and the two ends are said to disagree.
  if [ "$SEAL_BINDS" = no ]; then
    warn "the two ends of the tape disagree: the seal marker binds front_index_sha256 $(safe_str "$want"), and File 3's hash is $FRONT_INDEX_HASH. The tape is read as unsealed; the seal's ended_after is not used. Every file is still checked against File 3's hashes as it is read; an envelope that differs from File 3's is tried by the seal marker's copy of the map too."
    SEAL_STATE=disagrees
    ALT_TXT="$WORK/files_from_seal.txt"
    ENDED_AFTER=""
    return 0
  fi
  # The plan's count is File 0's. Where File 0 does not give it (it is damaged,
  # or did not read), it is the front index's own: File 3 lists every file the
  # write planned, and it is the map here.
  local plan=$TOTAL_FILES whose="File 0"
  if [ -z "$plan" ]; then
    plan=$(($(wc -l <"$FILES_TXT")))
    whose="the front index"
  fi
  if [ "$SEAL_FILE_COUNT" -gt "$plan" ]; then
    warn "the two ends of the tape disagree: the seal marker counts $SEAL_FILE_COUNT files and the plan ($whose) has $plan. The tape is read as unsealed; the seal's ended_after is not used."
    SEAL_STATE=disagrees
    ALT_TXT="$WORK/files_from_seal.txt"
    SEAL_BINDS=no
    ENDED_AFTER=""
    return 0
  fi
  if [ "$SEAL_FILE_COUNT" -lt "$plan" ]; then
    SEAL_STATE=short
  else
    SEAL_STATE=full
  fi
}

# Where File 0 gives no label (it is damaged, or did not read), the volume's
# label as the front index states it, else a valid seal marker (volume-format-
# v3.md 4 and 5): LABEL_FROM says which. It names the tape in words only; a
# cartridge is never known by its label. No file but File 0 states the uuid.
label_from_map() {
  LABEL_FROM=""
  [ -z "$LABEL" ] || return 0
  if [ "$FILES_TXT" = "$WORK/files_from_index.txt" ]; then
    LABEL=$(toml_val "$WORK/index.toml" volume)
    LABEL_FROM="the front index"
  fi
  case $SEAL_STATE in
  full | short | disagrees)
    if [ -z "$LABEL" ]; then
      LABEL=$(toml_val "$WORK/seal.toml" volume)
      LABEL_FROM="the seal marker"
    fi
    ;;
  esac
  [ -n "$LABEL" ] || LABEL_FROM=""
}

# The files of the plan up to the end of the tape, the seal last (R3: no read
# is ever sent past it).
on_tape() { # <position>: is it on this tape?
  [ -z "$ENDED_AFTER" ] || [ "$1" -le "$ENDED_AFTER" ]
}

establish() {
  bootstrap
  [ -n "$LOADED_UUID" ] || LOADED_UUID=$UUID
  # A File 0 with no readable uuid cannot be recognised by it again: its bytes
  # as read now are what the same cartridge gives later.
  LOADED_F0SHA=$(sha_of_file "$WORK/file0.raw")
  # A File 0 that did not read is no bytes to know the cartridge by (any
  # cartridge whose File 0 fails gives none): its front index stands in.
  [ "$FILE0_UNREAD" = 0 ] || LOADED_F0SHA=""
  if try_front_index; then
    [ "$FILE0_UNREAD" = 0 ] || LOADED_F0SHA="fi:$FRONT_INDEX_HASH"
    FILES_TXT="$WORK/files_from_index.txt"
    FILES_SOURCE="front index (File $FRONT_INDEX)"
    learn_end
    label_from_map
    START_LABEL=$LABEL
    check_age
    return 0
  fi
  warn "the front index (file $FRONT_INDEX) is unreadable or inconsistent: falling back to the seal marker's own copy of it. The front of the tape may be damaged; treat this recovery as degraded."
  if read_seal && seal_valid; then
    check_seal_claims valid
    FILES_TXT="$WORK/files_from_seal.txt"
    FILES_SOURCE="the seal marker's copy of the front index"
    SEAL_STATE=$([ -n "$TOTAL_FILES" ] && [ "$SEAL_FILE_COUNT" -lt "$TOTAL_FILES" ] && echo short || echo full)
    SEAL_BINDS=""
    label_from_map
    START_LABEL=$LABEL
    check_age
    return 0
  fi
  local none="neither the front index nor the seal marker can be read, so there is no map of the tape."
  if [ "$FILE0_UNREAD" = 1 ]; then
    # Whether the tape gave any bytes at all decides the question to ask.
    if [ -s "$WORK/front_index.raw" ] || [ -s "$WORK/seal.stripped" ]; then
      none="File 0 gives nothing this script can use, and what the front index and the seal marker give is no map of the tape (no consistent front index, no valid seal marker): both ends of the tape are damaged, or this is not a tapectl tape."
    else
      none="nothing can be read from $DEVICE (not File 0, the front index or the seal marker): is a cartridge loaded and is $DEVICE the right drive? If it is, both ends of the tape are damaged and there is no map of the tape."
    fi
  fi
  die "$none
       The manual way, with no script: mt -f $DEVICE_WORD rewind; then for each file
       mt -f $DEVICE_WORD fsf N; dd if=$DEVICE_WORD bs=512k | tr -d '\\0' | less
       File 1 (mt fsf 1) is the system guide that says how to go on."
}

not_on_tape_line() {
  local first=$((ENDED_AFTER + 1)) last=$1
  printf 'NOT ON TAPE  files %d to %d  (planned; the tape ended after file %d, and its seal marker is file %d)\n' "$first" "$last" "$ENDED_AFTER" "$((ENDED_AFTER + 1))"
}

last_planned() { awk -F'|' 'END { print $1 }' "$FILES_TXT"; }

# ---- --info ----

# The front index and the seal marker hold no size for themselves in the index
# (it cannot hold its own), so the row says what is true: the size of what was
# read from this tape, or where the size is.
info_own_size() { # <type>
  local f n
  case $1 in
  front_index) f="$WORK/front_index.stripped" ;;
  seal_marker)
    if [ "$SEAL_STATE" = full ] || [ "$SEAL_STATE" = short ]; then f="$WORK/seal.stripped"; fi
    ;;
  *) return 0 ;;
  esac
  if [ -n "${f:-}" ] && [ -s "$f" ]; then
    n=$(wc -c <"$f")
    printf '%s bytes' "$((n + 0))"
  else
    printf '%s' "(its size is not in the index, and it was not read from this tape)"
  fi
}

do_info() {
  establish
  local pos type size hash last lab uu
  lab=$(safe_str "$LABEL")
  if [ -n "$LABEL_FROM" ]; then
    lab="$lab (File 0 gives no label: this one is $LABEL_FROM's)"
  elif [ -z "$LABEL" ]; then
    lab="not known (File 0 gives no label, and neither the front index nor a valid seal marker states one)"
  fi
  uu=$(safe_str "$UUID")
  [ -n "$UUID" ] || uu="not known (File 0 gives none)"
  say "Tape: $lab   uuid $uu"
  say "Layout 3, written by tapectl $(safe_str "$TAPECTL_VERSION") on $(safe_str "$MEDIA_TYPE") media, $(safe_str "$CREATED_AT")"
  say "The map is read from the $FILES_SOURCE"
  case $SEAL_STATE in
  full) say "Seal marker: present (file $((ENDED_AFTER + 1))), sealed $(safe_str "$SEAL_SEALED_AT"): the tape is complete, every planned file is on it." ;;
  short) say "Seal marker: present (file $((ENDED_AFTER + 1))), sealed $(safe_str "$SEAL_SEALED_AT"): this tape ended EARLY, after file $ENDED_AFTER. A unit with a slice after it is on this tape in part only." ;;
  disagrees) say "Seal marker: present but NOT TRUSTED: it does not agree with the front index (see the WARNING). The tape is read as unsealed; trailing files may be missing." ;;
  *) say "Seal marker: NOT FOUND. The tape is unsealed (an interrupted write) or damaged: trailing files may be missing." ;;
  esac
  case $SEAL_BINDS in
  yes) say "The seal binds the front index: its sha256 is the seal's front_index_sha256." ;;
  no) say "The seal does NOT bind the front index: the two disagree (see the WARNING)." ;;
  esac
  say "Files on the map (position, kind, bytes on tape):"
  last=$(last_planned)
  while IFS='|' read -r pos type size hash; do
    if [ -n "$ENDED_AFTER" ] && [ "$pos" -gt "$((ENDED_AFTER + 1))" ]; then break; fi
    if [ -n "$ENDED_AFTER" ] && [ "$pos" -eq "$((ENDED_AFTER + 1))" ]; then
      printf '  %4d  %-24s %s\n' "$pos" "seal_marker" "$(info_own_size seal_marker)"
      break
    fi
    if [ -n "$size" ]; then size="$(safe_str "$size") bytes"; else size=$(info_own_size "$type"); fi
    printf '  %4d  %-24s %s\n' "$pos" "$(safe_str "$type")" "$size"
  done <"$FILES_TXT"
  if [ -n "$ENDED_AFTER" ] && [ "$SEAL_STATE" = short ]; then
    printf '  %s\n' "$(not_on_tape_line "$last")"
  fi
  say "Next: --verify checks every file against the front index with no key; --find-envelope --key KEY finds your units."
}

# ---- --verify ----

do_verify() {
  establish
  local pos type size hash fails=0 passed=0 bound="" fi_hash last stop map="the front index" rows=0
  # The map the files are judged against, for a mismatch and for the last
  # line: File 3 itself, or the seal marker's copy of it when File 3 did not
  # read (establish).
  [ -n "$FRONT_INDEX_HASH" ] || map=$FILES_SOURCE
  last=$(last_planned)
  stop=$last
  [ -z "$ENDED_AFTER" ] || stop=$ENDED_AFTER
  while IFS='|' read -r pos type size hash; do
    rows=$((rows + 1))
    if ! [ "$pos" -le "$stop" ] || [ "$type" = seal_marker ]; then
      rows=""
      break
    fi
    if [ "$type" = front_index ]; then
      fi_hash=$FRONT_INDEX_HASH
      local want
      want=$(toml_val "$WORK/seal.toml" front_index_sha256 2>/dev/null || true)
      if [ -z "$fi_hash" ]; then
        # File 3 is a file of the tape as any other: one that did not read, or
        # did not read as a front index, is a FAIL (File 1 says so of --verify).
        printf 'FAIL  %4d  front_index          not read, or not a consistent front index: the map here is the seal marker'"'"'s copy of it\n' "$pos"
        fails=$((fails + 1))
      elif [ "$SEAL_BINDS" = no ]; then
        printf 'FAIL  %4d  front_index          the seal marker binds another hash\n' "$pos"
        fails=$((fails + 1))
      elif [ "$SEAL_BINDS" = yes ]; then
        printf 'PASS  %4d  front_index          bound by the seal marker\n' "$pos"
        passed=$((passed + 1))
      else
        printf 'PASS  %4d  front_index          (no seal to bind it; it read and is consistent)\n' "$pos"
        passed=$((passed + 1))
      fi
      continue
    fi
    # A kind and a hash are the map's own text, shown as text off a tape is.
    type=$(safe_str "$type")
    if ! tape_uint "$size" || [ -z "$hash" ]; then
      printf 'FAIL  %4d  %-18s its line of the map gives no size that is a number, or no hash (a damaged line?)\n' "$pos" "$type"
      fails=$((fails + 1))
      continue
    fi
    size=$REPLY
    if hash_tape_file "$pos" "$size" && [ "$TAPE_SHA" = "$hash" ]; then
      printf 'PASS  %4d  %-18s %s bytes\n' "$pos" "$type" "$size"
      passed=$((passed + 1))
    elif [ -n "$TAPE_SHA" ]; then
      printf 'FAIL  %4d  %-18s hash %s, %s says %s\n' "$pos" "$type" "$TAPE_SHA" "$map" "$(safe_str "$hash")"
      fails=$((fails + 1))
    else
      printf 'FAIL  %4d  %-18s cannot be read from the tape\n' "$pos" "$type"
      fails=$((fails + 1))
      # On a tape with no seal a file that does not read may be the end of the
      # data, and the walk stops there. A file before the front index is not:
      # the front index, after it, was read to get this map.
      if [ -z "$ENDED_AFTER" ] && [ "$pos" -gt "$FRONT_INDEX" ]; then
        printf 'NOTE  the tape has no seal, so its end is not known: nothing after file %d was tried.\n' "$pos"
        rows=""
        break
      fi
    fi
  done <"$FILES_TXT"
  [ -z "$rows" ] || rows_read "$rows" "$FILES_TXT" "the list of the files on the map"
  if [ -n "$ENDED_AFTER" ]; then
    if [ "$SEAL_STATE" = short ]; then not_on_tape_line "$last"; fi
    if [ "$SEAL_BINDS" = no ]; then bound=" (but it does not bind File 3)"; fi
    printf 'PASS  %4d  seal_marker          %s seal%s\n' "$((ENDED_AFTER + 1))" "$SEAL_STATE" "$bound"
  else
    printf 'NOTE  there is no seal marker: this verification proves each file read, not that the tape is complete.\n'
  fi
  if [ "$fails" -eq 0 ] && [ -n "$ENDED_AFTER" ]; then
    say "VERIFY PASSED: $passed file(s) match the front index."
    return 0
  fi
  if [ "$fails" -eq 0 ]; then
    say "VERIFY INCOMPLETE: $passed file(s) match, and the tape is unsealed."
    return 1
  fi
  say "VERIFY FAILED: $fails file(s) differ from $map or cannot be read; $passed match."
  return 1
}

# ---- envelopes ----

AWK_UNITS='
function val(s) { sub(/^[^=]*= */, "", s); sub(/^"/, "", s); sub(/"[ \t]*$/, "", s); return s }
function flush() { if (n > 0) print pos "|" n "|" name "|" ver "|" sset "|" uuid "|" comp "|" sb "|" ft "|" idm "|" ns }
/^\[\[units\]\]/ { flush(); n++; name = ver = sset = uuid = comp = sb = ft = idm = ""; ns = 0; mode = 1; next }
/^\[\[units\.slices\]\]/ { if (n > 0) { ns++; mode = 2 } ; next }
/^\[/ { mode = 0; next }
mode == 1 && /^name = /             { name = val($0) }
mode == 1 && /^uuid = /             { uuid = val($0) }
mode == 1 && /^snapshot_version = / { ver = val($0) }
mode == 1 && /^stage_set_id = /     { sset = val($0) }
mode == 1 && /^stream_bytes = /     { sb = val($0) }
mode == 1 && /^file_table = /       { ft = val($0) }
mode == 1 && /^id_map = /           { idm = val($0) }
mode == 1 && /^compression = /      { comp = val($0) }
END { flush() }
'

# The slices of the unit block numbered `want` in one manifest:
# number|position|size_bytes|encrypted_bytes|sha256_plain|sha256_encrypted|continues
AWK_SLICES='
function val(s) { sub(/^[^=]*= */, "", s); sub(/^"/, "", s); sub(/"[ \t]*$/, "", s); return s }
function emit() { if (have) print num "|" tp "|" sz "|" en "|" sp "|" se "|" co; have = 0 }
/^\[\[units\]\]/ { emit(); n++; mode = 0; next }
/^\[\[units\.slices\]\]/ { emit(); if (n == want + 0) { mode = 2; have = 1; num = tp = sz = en = sp = se = co = "" } else mode = 0; next }
/^\[/ { emit(); mode = 0; next }
mode == 2 && /^number = /           { num = val($0) }
mode == 2 && /^tape_position = /    { tp = val($0) }
mode == 2 && /^size_bytes = /       { sz = val($0) }
mode == 2 && /^encrypted_bytes = /  { en = val($0) }
mode == 2 && /^sha256_plain = /     { sp = val($0) }
mode == 2 && /^sha256_encrypted = / { se = val($0) }
mode == 2 && /^continues = /        { co = val($0) }
END { emit() }
'

envelope_list() {
  awk -F'|' '($2 == "tenant_envelope" || $2 == "operator_envelope") && !seen[$1]++ { print $1 "|" $2 }' "$FILES_TXT" ${ALT_TXT:+"$ALT_TXT"}
}

# The backup of the primary at $1, by the map $2: the *_backup entry with the
# same ciphertext hash (never found by position arithmetic).
backup_of() { # <position> <map>
  local h
  h=$(file_hash_at "$1" "$2")
  [ -n "$h" ] || return 1
  BACKUP_HASH="$h" awk -F'|' '$2 ~ /_backup$/ && ($4 "") == (ENVIRON["BACKUP_HASH"] "") { print $1; exit }' "$2"
}

# Try one envelope file. Echo-free: results in globals.
#   0  opened, extracted into $WORK/env.<primary>
#   2  not for the key given (age: no identity matched; rage: No matching keys found)
#   3  damaged or unreadable
try_envelope_at() { # <position of this copy> <primary position> <true bytes> <hash> [<whose they are>]
  local pos=$1 primary=$2 size=$3 hash=$4 dir="$WORK/env.$2" arc="" trc="" text
  rm -rf "$dir"
  mkdir -p "$dir" || die_io "cannot make $dir" "" "$WORK"
  if ! on_tape "$pos"; then
    note "the copy of envelope $primary at file $pos is after the end of this tape; not read."
    return 3
  fi
  if ! tape_uint "$size"; then
    note "the line ${5:-the front index} has for envelope file $pos gives no size that is a number: a damaged line of the map."
    return 3
  fi
  size=$REPLY
  if ! fetch "$pos" "$WORK/envelope.enc" "$size"; then
    note "envelope file $pos cannot be read from the tape."
    return 3
  fi
  if [ "$(sha_of_file "$WORK/envelope.enc")" != "$hash" ]; then
    # It is called damaged once no map is left to try it by: where the two ends
    # of the tape disagree, File 3's line may be the damaged one (open_envelopes).
    if [ -z "${5:-}" ] && [ -n "$ALT_TXT" ]; then
      note "envelope file $pos differs from the hash File 3's line gives it; the seal marker's copy of the map is tried before it is called damaged."
    else
      note "envelope file $pos differs from ${5:-the front index}'s hash: damaged."
    fi
    rm -f "$WORK/envelope.enc"
    return 3
  fi
  rm -f "$WORK/age.rc" "$WORK/tar.rc"
  {
    {
      rc=0
      age -d "${AGE_ARGS[@]}" <"$WORK/envelope.enc" 2>"$WORK/age.err" || rc=$?
      echo "$rc" >"$WORK/age.rc"
    } | {
      rc=0
      tar -x -f - -C "$dir" 2>"$WORK/tar.err" || rc=$?
      echo "$rc" >"$WORK/tar.rc"
    }
  } || true
  rm -f "$WORK/envelope.enc"
  arc=$(cat "$WORK/age.rc" 2>/dev/null || true)
  trc=$(cat "$WORK/tar.rc" 2>/dev/null || true)
  text="$(cat "$WORK/age.err" "$WORK/tar.err" 2>/dev/null || true)"
  # The file passed its hash: a status the work directory did not keep, or a
  # failure on a work directory with no room, is the work directory's.
  if [ -z "$arc" ] || [ -z "$trc" ]; then
    die_io "unpacking the envelope at file $pos into the work directory failed" "the work directory did not keep the status of age or tar${text:+: $text}" "$WORK"
  fi
  case $arc in
  126 | 127)
    age_cannot_run "$arc" "$(cat "$WORK/age.err" 2>/dev/null || true)"
    rm -rf "$dir"
    die "$AGE_CANNOT"
    ;;
  esac
  if [ "$arc" != 0 ] && key_file_fault "$(cat "$WORK/age.err" 2>/dev/null || true)"; then
    rm -rf "$dir"
    die "$REPLY"
  fi
  if [ "$arc" != 0 ] && not_a_recipient "$text"; then
    rm -rf "$dir"
    return 2
  fi
  if [ "$arc" = 0 ] && [ "$trc" = 0 ] && [ -f "$dir/MANIFEST.toml" ]; then return 0; fi
  if is_full_text "$text" || work_full; then
    die_io "unpacking the envelope at file $pos into the work directory failed" "${text:-the work directory has no room left}" "$WORK"
  fi
  warn "a key matched the envelope at file $pos, but the envelope is DAMAGED: $(printf '%s' "$text" | head -n 2 | tr '\n' ' ')"
  rm -rf "$dir"
  return 3
}

DAMAGED_ENVELOPES=0
UNSEARCHED=0 # of them, the tenants', whose paths --find then does not see
OPENED="" # positions of the primaries that opened, space separated

# Walk the primaries; open each the key opens. A copy that is damaged is
# replaced by its backup (§1.3); a backup whose primary opened is never read.
# Where the two ends of the tape disagree (ALT_TXT), an envelope no copy of
# which passes by File 3's lines is tried again by the seal marker's: a wrong
# line in a plain-text map costs a try, and age authenticates what it opens.
open_envelopes() {
  local list pos type size hash bpos rc map by
  list=$(envelope_list)
  [ -n "$list" ] || die "the front index lists no envelope: this tape has nothing a key can open."
  OPENED=""
  DAMAGED_ENVELOPES=0
  UNSEARCHED=0
  while IFS='|' read -r pos type; do
    rc=3
    by=""
    for map in "$FILES_TXT" ${ALT_TXT:+"$ALT_TXT"}; do
      [ "$rc" = 3 ] || break
      if [ "$map" != "$FILES_TXT" ]; then
        by="the seal marker's copy of the front index"
        note "the two ends of the tape disagree: trying the envelope at file $pos by $by."
      fi
      size=$(file_size_at "$pos" "$map")
      hash=$(file_hash_at "$pos" "$map")
      rc=0
      try_envelope_at "$pos" "$pos" "$size" "$hash" "$by" || rc=$?
      if [ "$rc" = 3 ]; then
        bpos=$(backup_of "$pos" "$map" || true)
        if [ -n "$bpos" ]; then
          note "reading the backup copy of the envelope at file $pos: file $bpos."
          rc=0
          try_envelope_at "$bpos" "$pos" "$size" "$hash" "$by" || rc=$?
        fi
      fi
    done
    case $rc in
    0) OPENED="$OPENED $pos" ;;
    3)
      DAMAGED_ENVELOPES=$((DAMAGED_ENVELOPES + 1))
      # The operator's lists no path (index/paths.tsv): --find loses nothing.
      [ "$type" = operator_envelope ] || UNSEARCHED=$((UNSEARCHED + 1))
      ;;
    esac
  done <<EOF
$list
EOF
  if [ -z "$OPENED" ]; then
    if [ "$DAMAGED_ENVELOPES" -gt 0 ]; then
      die "no envelope opened with the key given, and $DAMAGED_ENVELOPES envelope(s) on this tape are DAMAGED (see the WARNING and NOTE lines above). Another copy of this volume, or the operator or escrow key, may still recover the data."
    fi
    die "no envelope on this tape ($(safe_str "$LABEL")) opens with the key given. Is it the right key, and the right tape?
       File 1 of this tape, \"Which file is your key\", says what to try: every other key you hold (--key may be given more than once), and the check of a key against the fingerprint on the cover sheet. With a tenant's key, a tape that holds none of that tenant's units opens nothing, and that is normal."
  fi
}

# Space for the envelopes, before any is unpacked.
envelope_space_check() {
  local total=0 biggest=0 pos size
  while IFS='|' read -r pos _; do
    size=$(file_size_at "$pos" "$FILES_TXT")
    tape_uint "$size" || continue
    size=$REPLY
    total=$((total + size))
    [ "$size" -le "$biggest" ] || biggest=$size
  done <<EOF
$(envelope_list)
EOF
  check_space "the envelopes are unpacked into the work directory $WORK, which needs room for them" "$WORK" $((total + biggest + BLOCK))
}

units_rows() {
  local pos
  for pos in $OPENED; do
    awk -v pos="$pos" "$AWK_UNITS" "$WORK/env.$pos/MANIFEST.toml" || return
  done
}
collect_units() {
  write_held "$WORK/units.txt" "the list of the units in the envelopes" units_rows
}

# The versions an opened envelope lists that this tape holds only some of
# (a range), in $WORK/range.versions: uuid TAB version TAB first TAB last TAB
# slices (see AWK_RANGE_VERSIONS). The tape's own seal and manifest say which.
collect_ranges() {
  local pos
  : >"$WORK/range.versions"
  for pos in $OPENED; do note_range_versions "$WORK/env.$pos"; done
}

# What this tape holds of version $2 of the unit with uuid $1 when it is only
# part of it: "first last slices" (first and last empty when none), or nothing.
range_of() { # <unit uuid> <version>
  RANGE_UUID="$1" RANGE_VER="$2" awk -F'\t' '
    ($1 "") == (ENVIRON["RANGE_UUID"] "") && ($2 + 0) == (ENVIRON["RANGE_VER"] + 0) { print $3 "|" $4 "|" $5; exit }
  ' "$WORK/range.versions"
}

# The words for a range, from range_of's answer.
range_words() { # <first|last|slices>
  local first last n
  IFS='|' read -r first last n <<<"$1"
  if [ -z "$first" ]; then
    printf 'this tape holds none of its %s slices (it ended before them)' "$n"
  else
    printf 'this tape holds only slices %s-%s of its %s' "$first" "$last" "$n"
  fi
}

# ---- --find-envelope ----

do_find_envelope() {
  establish
  envelope_space_check
  open_envelopes
  local pos nunits
  for pos in $OPENED; do
    say "The key opens the envelope at file $pos ($(safe_str "$(file_type_at "$pos" "$FILES_TXT")"))."
  done
  collect_units
  collect_ranges
  say "Units in the envelope(s) your key opened (unit, version, slices, bytes of stream, compression):"
  # One line per unit and version, though each envelope that lists it (the
  # tenant's, the operator's) gives a row: the line names those envelopes.
  awk -F'|' '
    {
      k = ($6 != "" ? $6 : $3) SUBSEP $4
      if (!(k in at)) { order[++n] = k; line[k] = sprintf("  %s  version %s  %s slice(s)  %s bytes%s", $3, $4, $11, $8, ($7 != "" ? "  compressed with " $7 : "")); at[k] = $1; cnt[k] = 1 }
      else { at[k] = at[k] ", " $1; cnt[k]++ }
    }
    END { for (i = 1; i <= n; i++) { k = order[i]; printf "%s  (%s at file%s %s)\n", line[k], (cnt[k] > 1 ? "envelopes" : "envelope"), (cnt[k] > 1 ? "s" : ""), at[k] } }
  ' "$WORK/units.txt"
  local row r name ver uuid ft
  while IFS= read -r row <&3; do
    IFS='|' read -r _ _ name ver _ uuid _ _ ft _ <<<"$row"
    [ -n "$ft" ] || continue
    r=$(range_of "$uuid" "$ver")
    [ -z "$r" ] || say "  PART: unit $(safe_str "$name") version $ver: $(range_words "$r"); the rest is on another tape."
  done 3<"$WORK/units.txt"
  nunits=$(awk -F'|' '$9 != "" { n[$3 ""] = 1 } END { c = 0; for (k in n) c++; print c }' "$WORK/units.txt")
  if [ "${nunits:-0}" -gt 1 ]; then
    say "To restore one, run: $SELF --restore --key KEY --to DIR --unit NAME   (or --all for every unit, each in DIR/NAME)"
  else
    say "To restore, run: $SELF --restore --key KEY --to DIR --all"
  fi
}

# ---- choosing units ----

# $WORK/chosen.txt: one units.txt row for each unit to restore or list. With
# "listing", several units are not refused; with "whole" (a restore of whole
# units), a named unit that is lost is left to lost_units, which names it;
# "path" is a restore of named paths.
choose_units() { # listing|whole|path
  local u n
  : >"$WORK/want.txt"
  for u in ${UNITS[@]+"${UNITS[@]}"}; do printf '%s\n' "$u" >>"$WORK/want.txt"; done
  awk -F'|' -v ver="$VERSION" -v nw="${#UNITS[@]}" '
    FILENAME == ARGV[1] { want[$0 ""] = 1; next }
    $9 == "" { next }
    {
      name = $3 ""
      v = $4 + 0; s = $5 + 0
      if (nw > 0 && !(name in want)) next
      if (ver != "" && v != ver + 0) next
      if (!(name in bv) || v > bv[name] || (v == bv[name] && s > bs[name])) { bv[name] = v; bs[name] = s; row[name] = $0 }
    }
    END { for (n in row) print row[n] }
  ' "$WORK/want.txt" "$WORK/units.txt" | sort -t'|' -k3,3 >"$WORK/chosen.txt"
  # A unit the envelopes list that no envelope the key opened gives a file
  # table for is lost, never "not in" them: the operator envelope lists it
  # (item 360, Q103).
  find_lost_units
  for u in ${UNITS[@]+"${UNITS[@]}"}; do
    if ! WANT_UNIT="$u" awk -F'|' '($3 "") == (ENVIRON["WANT_UNIT"] "") { f = 1 } END { exit f ? 0 : 1 }' "$WORK/chosen.txt"; then
      if WANT_UNIT="$u" awk '($0 "") == (ENVIRON["WANT_UNIT"] "") { f = 1 } END { exit f ? 0 : 1 }' "$WORK/lost.units"; then continue; fi
      echo "FATAL: unit '$(safe_str "$u")'${VERSION:+ version $VERSION} is not in the envelope(s) your key opened. Units there:" >&2
      awk -F'|' '$9 != "" { printf "         %s  version %s\n", $3, $4 }' "$WORK/units.txt" >&2
      exit 1
    fi
  done
  if [ -n "$LOST_UNITS" ] && { [ ! -s "$WORK/chosen.txt" ] || { [ ${#UNITS[@]} -gt 0 ] && [ "${1:-}" != whole ]; }; }; then
    die "$(lost_words "$1")"
  fi
  if [ ! -s "$WORK/chosen.txt" ]; then
    die "the envelope(s) your key opened hold no unit${VERSION:+ of version $VERSION}."
  fi
  # A copy where a unit is lost is refused as a copy where it opens is: the
  # lost units count (item 363, Q108).
  n=$(units_listed) || die_io "could not count the units the envelopes list" "$WORK/chosen.txt"
  if [ "${1:-}" != listing ] && [ "$ALL" = 0 ] && [ ${#UNITS[@]} -eq 0 ] && [ "$n" -gt 1 ]; then
    echo "FATAL: multiple units found; specify one with --unit NAME, or --all. Units:" >&2
    awk -F'|' '{ printf "         %s  version %s\n", $3, $4 }' "$WORK/chosen.txt" >&2
    while IFS= read -r u; do
      echo "         $(safe_str "$u")  (no file table on this tape)" >&2
    done < <(sort "$WORK/lost.units")
    exit 1
  fi
}

# How many units the envelopes the key opened list: the distinct names chosen
# (each with a file table) and lost (with none), never their rows (an
# operator or escrow key opens a unit's tenant envelope and the operator
# envelope, which both list it, and versions repeat a name). A damaged copy
# counts what a good copy counts (item 363, Q108).
units_listed() {
  cat "$WORK/chosen.txt" "$WORK/lost.units" | wc -l | tr -d ' '
}

# ---- --list ----

unit_table_path() { # <pos> <file_table value>
  printf '%s/env.%s/%s' "$WORK" "$1" "$2"
}

do_list() {
  establish
  envelope_space_check
  open_envelopes
  collect_units
  collect_ranges
  choose_units listing
  local pos name ver uuid comp sb ft idm ns table r rows=0
  while IFS='|' read -r pos _ name ver _ uuid comp sb ft idm ns; do
    rows=$((rows + 1))
    table=$(unit_table_path "$pos" "$ft")
    [ -f "$table" ] || die "the envelope has no file table for unit $(safe_str "$name") at $(safe_str "$ft")"
    say "Unit $(safe_str "$name")  version $ver  ($ns slice(s), $sb bytes of stream${comp:+, compressed with $comp})"
    r=$(range_of "$uuid" "$ver")
    [ -z "$r" ] || say "  PART: $(range_words "$r"). A file in a slice this tape does not hold is not on it."
    say "  Paths are written escaped: a backslash in a name is \\\\, a TAB \\t, a newline \\n, a carriage"
    say "  return \\r, and a byte that is not UTF-8, or a control byte, \\xHH. Give --path and --paths-from a path as it is"
    say "  printed here."
    say "  kind  slice  bytes  path"
    awk -F'\t' "$AWK_INDEX_COMMON"'
      /^#/ { next }
      { printf "  %s  %5s  %s  %s%s\n", $1, $2, $5, vis($7), ($1 == "h" ? "  -> " vis($8) : "") }
    ' "$table"
  done <"$WORK/chosen.txt"
  rows_read "$rows" "$WORK/chosen.txt" "the list of the units chosen"
}

# ---- the next cartridge of a unit (R5, R7, R8, R9; volume-format-v3.md 5.3, 7.4) ----

# The tapes the index in the envelope this unit came from names as holders of
# this version of this unit, other than the loaded tape, one a line in
# $WORK/holders.txt: volume, first slice, last slice, state, chip serial
# (TAB-separated). With $1, only those whose run holds that slice. Returns 1
# when the envelope has no index or names none.
# Is the tape the run started on the cartridge in the drive now? Once another
# cartridge was taken, or a refused one is in the drive, it is not.
start_tape_in_drive() {
  [ "$HOME_CART" = 1 ] && [ "$FOREIGN_LOADED" = 0 ]
}

# Does the index say the tape the run started on holds slice $1 of this unit?
start_holds() { # <slice>
  local f="$WORK/env.$U_POS/index/units.tsv"
  [ -f "$f" ] || return 1
  U_ID="$U_UUID" U_V="$U_VER" U_K="$1" awk -F'\t' '
    NR == 1 { for (i = 1; i <= NF; i++) col[$i] = i; ok = ("unit_uuid" in col) && ("version" in col) && ("state" in col) && ("first_slice" in col) && ("last_slice" in col); next }
    !ok { next }
    ($(col["unit_uuid"]) "") == (ENVIRON["U_ID"] "") && ($(col["version"]) + 0) == (ENVIRON["U_V"] + 0) && $(col["state"]) == "this-tape" && $(col["first_slice"]) ~ /^[0-9]+$/ && $(col["last_slice"]) ~ /^[0-9]+$/ && (ENVIRON["U_K"] + 0) >= ($(col["first_slice"]) + 0) && (ENVIRON["U_K"] + 0) <= ($(col["last_slice"]) + 0) { f = 1 }
    END { exit f ? 0 : 1 }
  ' "$f"
}

holders_of() { # [slice]
  local f="$WORK/env.$U_POS/index/units.tsv"
  : >"$WORK/holders.txt"
  [ -f "$f" ] || return 1
  write_held "$WORK/holders.txt" "the list of the tapes that hold the unit" holders_rows "$f" "${1:-}"
  [ -s "$WORK/holders.txt" ]
}
holders_rows() { # <units.tsv> [slice]
  U_START_IN=$(start_tape_in_drive && echo 1 || echo 0) U_ID="$U_UUID" U_V="$U_VER" U_K="${2:-}" awk -F'\t' '
    NR == 1 {
      for (i = 1; i <= NF; i++) col[$i] = i
      ok = ("unit_uuid" in col) && ("version" in col) && ("state" in col) && ("first_slice" in col) && ("last_slice" in col) && ("volume" in col)
      next
    }
    !ok { next }
    {
      if (($(col["unit_uuid"]) "") != (ENVIRON["U_ID"] "")) next
      if (($(col["version"]) + 0) != (ENVIRON["U_V"] + 0)) next
      st = $(col["state"])
      if (st == "this-tape" && ENVIRON["U_START_IN"] == "1") next
      f = $(col["first_slice"]); l = $(col["last_slice"])
      if (f !~ /^[0-9]+$/ || l !~ /^[0-9]+$/) next
      k = ENVIRON["U_K"]
      if (k != "" && (k + 0 < f + 0 || k + 0 > l + 0)) next
      ser = ("cartridge_serial" in col) ? $(col["cartridge_serial"]) : ""
      printf "%s\t%s\t%s\t%s\t%s\n", $(col["volume"]), f, l, st, ser
    }
  ' "$1"
}

# $WORK/holders.txt as lines of words, each starting with $1.
print_holders() { # <prefix>
  local lab f l st ser
  while IFS=$'\t' read -r lab f l st ser; do
    printf '%s  tape %s (cartridge serial %s): slices %s to %s%s%s\n' "$1" "$(safe_str "$lab")" "${ser:-not recorded}" "$f" "$l" "$([ "$st" = quarantined ] && echo '; QUARANTINED: a verify proved it bad, it may still read in part')" "$([ "$st" = this-tape ] && echo '; the tape this restore started on')"
  done <"$WORK/holders.txt"
}

eject_first() {
  echo ">>> First eject the cartridge now in the drive: its eject button, or mt -f $DEVICE_WORD offline in another" >&2
  echo ">>> terminal, which is safe while this waits (no tape device is held open)." >&2
}

# The command that says which tapes hold the unit, in REPLY, its name quoted
# whole as a shell reads it back (a name may be 200 bytes, and safe_str cuts
# at 120: r28-delta printed-3). A name with a control byte is not printed as
# a command, as continue_command prints none.
where_command() { # <unit>
  if qword "$1"; then
    REPLY="$SELF --where $REPLY --key KEY"
  else
    REPLY="(no command is printed: the unit's name holds a control byte, which a terminal does not show as it was typed) --where with the name of unit $(safe_str "$1"), and --key KEY,"
  fi
}

# What the prompt for the next cartridge says: the slice needed, the tapes the
# index names for it, how to answer.
ask_cartridge() { # <slice>
  local k=$1 f="$WORK/env.$U_POS/index/units.tsv" where
  where_command "$U_NAME"
  where=$REPLY
  {
    echo ""
    echo ">>> Unit $(safe_str "$U_NAME") (version $U_VER) needs slice $k of $NSL next: ${SL_ENC[$k]} bytes, sha256 ${SL_SHAE[$k]}"
    if holders_of "$k"; then
      echo ">>> The index in this tape's envelope names these tapes as holding slice $k:"
      print_holders ">>>"
    elif [ -f "$f" ]; then
      echo ">>> No tape the index in this tape's envelope names holds slice $k (an index never names a tape"
      echo ">>> written after its own tape): $where on the newest tape you hold names them."
    else
      echo ">>> This tape's envelope carries no index, so no tape is named: $where"
      echo ">>> on the newest tape you hold may name them."
    fi
    eject_first
    echo ">>> Load the cartridge that holds slice $k into $DEVICE, wait until the drive is ready, then press ENTER."
    echo ">>> A cartridge is taken only when its front index lists that sha256 at a position its seal marker covers:"
    echo ">>> its label is never taken for it. This waits for as long as you take."
    echo ">>> Type done and ENTER (or end the input) if you do not have it: the restore goes on with what it has and"
    echo ">>> lists the rest with the tapes that hold it. Type quit and ENTER to stop the restore."
  } >&2
}

# Read the cartridge now in the drive, in a subshell of its own that reports
# through files in $1, so that nothing it refuses ends the restore (#521).
# Exit 0: it gives slice $2 (its facts are in $1/vars); 3: it is the cartridge
# already in the drive; anything else: refused, and the words say why.
# File 0 is no part of the rule a cartridge is taken by (its front index lists
# the slice's sha256 at a position its own seal marker covers, R8). One that
# does not read, or states nothing, is warned about (f0), and that rule
# decides; the seal marker's layout_version and `requires` are the fences
# then (check_seal_claims).
probe_cartridge() { # <dir> <slice>
  trap - EXIT
  local dir=$1 k=$2 rc=0 magic lv label uuid pos feats v h16 f0="" fi=""
  WORK=$dir
  tape_init
  CUR=""
  seek_to 0 || {
    echo "NOTE: this cartridge is unreadable: the drive cannot reach its first file. Nothing is taken from it." >&2
    exit 2
  }
  dd if="$DEVICE" bs="$BLOCK" count=$((SMALL_MAX_BLOCKS + 1)) of="$WORK/file0.raw" 2>"$WORK/dd.err" || rc=$?
  CUR=1
  if [ "$rc" -ne 0 ]; then
    CUR=""
    f0="its first file cannot be read ($(dd_detail))"
    : >"$WORK/file0.raw"
  elif [ ! -s "$WORK/file0.raw" ]; then
    echo "NOTE: this cartridge is blank: nothing can be read at its first file. Nothing is taken from it." >&2
    exit 2
  elif [ "$(($(wc -c <"$WORK/file0.raw")))" -gt "$SMALL_MAX_BYTES" ]; then
    # dd stopped inside it (fetch_small). It is no File 0, to know the
    # cartridge by or to read: as one that does not read.
    rc=1
    CUR=""
    f0="its first file is longer than 16 MiB, more than a tapectl File 0 can be (no more of it is read)"
    : >"$WORK/file0.raw"
  fi
  tr -d '\0' <"$WORK/file0.raw" >"$WORK/file0.txt"
  magic=$(toml_val "$WORK/file0.txt" magic)
  lv=$(toml_val "$WORK/file0.txt" layout_version)
  label=$(toml_val "$WORK/file0.txt" label)
  uuid=$(toml_val "$WORK/file0.txt" uuid)
  if [ -z "$f0" ] && [ -z "$magic$lv$label$uuid" ]; then
    f0="its first file states no magic, layout_version, label or uuid"
  fi
  [ -z "$f0" ] || echo "WARNING: this cartridge: $f0 (a damaged File 0?). Its front index and its seal marker decide whether it is taken." >&2
  # Its own facts, before a refusal: file0_way_on reads ITS seal marker.
  file0_fields
  if { [ -n "$magic" ] && [ "$magic" != tapectl-volume-v3 ]; } || { [ -n "$lv" ] && [ "$lv" != 3 ]; }; then
    echo "NOTE: this cartridge is a tapectl volume of Layout $(safe_str "${lv:-unknown}") (magic $(safe_str "${magic:-none}")), label $(safe_str "$label"); this RESTORE.sh reads Layout 3 only, so nothing is taken from it. $(file0_way_on "Read it with the tapectl that wrote it or with the RESTORE.sh in its own File 2.")" >&2
    exit 2
  fi
  feats=$(requires_of "$WORK/file0.txt")
  case " $feats " in
  *" mlkem768x25519 "*)
    [ "$PQ_TAPE" = 1 ] || PQ_WHAT="this cartridge's File 0"
    PQ_TAPE=1
    ;;
  esac
  feats=$(unknown_features "$feats")
  if [ -n "$feats" ]; then
    echo "NOTE: this cartridge requires feature(s) $(safe_str "$feats"), which this RESTORE.sh does not know, so nothing is taken from it. $(file0_way_on "Use a newer tapectl, the tapectl that wrote this tape, or the RESTORE.sh in this tape's own File 2.")" >&2
    exit 2
  fi
  F0SHA=$(sha_of_file "$WORK/file0.raw")
  if [ "$rc" -ne 0 ]; then
    # No File 0 to know it by: its front index stands in, as in establish. A
    # cartridge is never the one in the drive because its File 0 fails too.
    F0SHA=""
    fi=0
    if try_front_index; then
      fi=1
      F0SHA="fi:$FRONT_INDEX_HASH"
    fi
  fi
  if { [ -n "$uuid" ] && [ "$uuid" = "$LOADED_UUID" ]; } ||
    { [ -z "$LOADED_UUID" ] && [ -n "$LOADED_F0SHA" ] && [ "$F0SHA" = "$LOADED_F0SHA" ]; }; then
    # The cartridge the facts describe, back in the drive after a refusal.
    if [ "$FOREIGN_LOADED" = 1 ]; then exit 4; fi
    echo "NOTE: this is the same cartridge as the one already in the drive (label $(safe_str "$label")), which does not hold slice $k. Eject it and load the cartridge that does." >&2
    exit 3
  fi
  if [ "$fi" = 1 ] || { [ -z "$fi" ] && try_front_index; }; then
    FILES_TXT="$WORK/files_from_index.txt"
    FILES_SOURCE="front index (File $FRONT_INDEX)"
    learn_end
  elif read_seal && seal_valid; then
    echo "WARNING: the front index of this cartridge is unreadable: using the seal marker's copy of it." >&2
    check_seal_claims valid
    FILES_TXT="$WORK/files_from_seal.txt"
    FILES_SOURCE="the seal marker's copy of the front index"
    SEAL_STATE=$([ -n "$TOTAL_FILES" ] && [ "$SEAL_FILE_COUNT" -lt "$TOTAL_FILES" ] && echo short || echo full)
    SEAL_BINDS=""
  else
    case $f0 in
    *"cannot be read"*) echo "NOTE: this cartridge is unreadable: $f0, and neither its front index nor its seal marker reads. Nothing is taken from it." >&2 ;;
    ?*) echo "NOTE: this cartridge is not a tapectl volume: $f0, and it has no front index and no seal marker that reads. Nothing is taken from it." >&2 ;;
    *) echo "NOTE: neither the front index nor the seal marker of this cartridge can be read, so nothing is taken from it." >&2 ;;
    esac
    exit 2
  fi
  if [ -z "$ENDED_AFTER" ] || { [ "$SEAL_STATE" != full ] && [ "$SEAL_STATE" != short ]; }; then
    echo "NOTE: Its seal marker cannot be read (or the tape is not sealed), so nothing is taken from it: a cartridge gives a slice only at a position its seal marker says the tape holds (R8)." >&2
    exit 2
  fi
  # A cartridge that requires mlkem768x25519 where the run's first did not.
  check_age
  h16=${NEED_HASH:0:16}
  pos=$(NEED_HASH="$NEED_HASH" NEED_SIZE="$NEED_SIZE" awk -F'|' '$2 == "data_slice" && ($4 "") == (ENVIRON["NEED_HASH"] "") && ($3 "") == (ENVIRON["NEED_SIZE"] "") { print $1; exit }' "$FILES_TXT")
  if [ -z "$pos" ]; then
    echo "NOTE: This cartridge (label $(safe_str "$label")) lists no data slice with the sha256 of slice $k ($h16...) in its front index, so it does not hold that slice. Nothing is taken from it." >&2
    exit 2
  fi
  if [ "$pos" -gt "$ENDED_AFTER" ]; then
    echo "NOTE: This cartridge (label $(safe_str "$label")) lists slice $k (sha256 $h16...) at tape file $pos, but the tape ended after file $ENDED_AFTER (its seal marker says so): that slice is not on it. Nothing is taken from it." >&2
    exit 2
  fi
  label_from_map
  {
    for v in F0SHA LABEL LABEL_FROM UUID FILES_TXT FILES_SOURCE ENDED_AFTER SEAL_STATE SEAL_BINDS SEAL_FILE_COUNT TOTAL_FILES FRONT_INDEX SEAL_MARKER; do
      printf '%s=%q\n' "$v" "${!v-}"
    done
  } >"$dir/vars"
  exit 0
}

CART_SEQ=0
# Is the cartridge now in the drive one that gives slice $1 (R8)? On success
# it is the loaded cartridge: its facts are taken, and SL_HERE says which of
# the unit's slices it holds.
accept_cartridge() { # <slice>
  local k=$1 sub rc=0 a b j from=""
  CART_SEQ=$((CART_SEQ + 1))
  sub="$WORK/cart.$CART_SEQ"
  mkdir -p "$sub" || die_io "cannot make a directory for the cartridge" "" "$WORK"
  CUR=""
  NEED_HASH=${SL_SHAE[$k]} NEED_SIZE=${SL_ENC[$k]}
  (probe_cartridge "$sub" "$k") 2>"$sub/err" || rc=$?
  CUR=""
  sed 's/^FATAL: /NOTE: /' "$sub/err" >&2 || true
  # What the probe read of a cartridge that is not taken is not kept.
  { [ "$rc" = 0 ] && [ -f "$sub/vars" ]; } || rm -rf "$sub" || true
  if [ "$rc" = 3 ]; then
    return 1
  fi
  if [ "$rc" = 4 ]; then
    # The cartridge the run's facts describe is back in the drive.
    FOREIGN_LOADED=0
    locate_here
    if [ -n "${SL_HERE[$k]:-}" ]; then
      echo "This is the cartridge the run had before ($(safe_str "$LABEL")): it gives slice $k." >&2
      return 0
    fi
    echo "NOTE: this is the cartridge the run had before, and it does not hold slice $k. Eject it and load the cartridge that does." >&2
    return 1
  fi
  if [ "$rc" != 0 ] || [ ! -f "$sub/vars" ]; then
    # Another cartridge is in the drive now, one this run cannot use. What the
    # run knows of the cartridge it took last is kept: that one may come back
    # (a refusal never costs the run its tape, #576).
    FOREIGN_LOADED=1
    SL_HERE=()
    return 1
  fi
  # shellcheck disable=SC1090
  . "$sub/vars"
  HOME_CART=0
  FOREIGN_LOADED=0
  LOADED_UUID=$UUID
  LOADED_F0SHA=$F0SHA
  locate_here
  [ -n "${SL_HERE[$k]:-}" ] || return 1
  a=$k
  b=$k
  for ((j = k + 1; j <= NSL; j++)); do
    [ -n "${SL_HERE[$j]:-}" ] || break
    b=$j
  done
  [ -z "$LABEL_FROM" ] || from=" (its File 0 gives no label: this one is its ${LABEL_FROM#the }'s)"
  echo "This cartridge identifies as: $(safe_str "${LABEL:-a tape whose File 0 gives no label}")$from" >&2
  echo "It gives slice(s) $a to $b of $(safe_str "$U_NAME"): its front index lists each one's sha256, at positions its seal marker covers." >&2
  return 0
}

# Ask for the cartridge that gives slice $1, until one does or the heir
# answers. The answer is read from standard input with no time limit, and no
# tape device is open while it waits (every mt and dd opens it by itself).
# done, or the end of the input, is "I do not have it": the restore goes on
# with what it has. quit ends the restore.
# After "done", whatever came before: what is in the drive now? The cartridge
# the run's facts describe (exit 3 or 4: the heir may have reloaded it, or never
# changed it): what it holds is restored. Anything else, another cartridge, a
# blank one or an empty drive: nothing is read from it, and the slices the
# described cartridge holds are said to be on a cartridge that is not in the
# drive (#576).
recheck_drive() { # <slice asked for>
  local sub rc=0
  CART_SEQ=$((CART_SEQ + 1))
  sub="$WORK/cart.$CART_SEQ"
  mkdir -p "$sub" || return 0
  CUR=""
  NEED_HASH=${SL_SHAE[$1]} NEED_SIZE=${SL_ENC[$1]}
  (probe_cartridge "$sub" "$1") 2>/dev/null || rc=$?
  CUR=""
  rm -rf "$sub" || true
  DRIVE_HOLDS=""
  if [ "$rc" = 3 ] || [ "$rc" = 4 ]; then
    FOREIGN_LOADED=0
  else
    FOREIGN_LOADED=1
    # Another cartridge that holds the slice asked for is in the drive: the
    # heir typed done before it was taken.
    if [ "$rc" = 0 ]; then DRIVE_HOLDS=$1; fi
  fi
  locate_here
  return 0
}

swap_for() { # <slice>: 0 when the cartridge in the drive now holds it
  [ "$GAVE_UP" = 0 ] || return 1
  local reply part rc
  while :; do
    ask_cartridge "$1"
    # The answer is read a second at a time. bash 5.3 runs a trap whose
    # signal came between the prompt and the read only when the read
    # returns: one long read would hold Ctrl-C until the next ENTER (#627).
    # What a second's read took of a line typed slowly is kept, and the end
    # of the input is "done", as it always was.
    reply=""
    while :; do
      part=""
      rc=0
      IFS= read -r -t 1 part || rc=$?
      if [ "$rc" = 0 ]; then
        reply=$reply$part
        break
      fi
      if [ "$rc" -le 128 ]; then
        reply="done"
        break
      fi
      reply=$reply$part
    done
    case $reply in
    done | Done | DONE)
      GAVE_UP=1
      recheck_drive "$1"
      echo "NOTE: going on without it: what the cartridges read so far hold is restored, and the rest is listed with the tapes that hold it." >&2
      return 1
      ;;
    quit | Quit | QUIT | q | Q)
      GAVE_UP=1
      QUIT=1
      echo "NOTE: stopping the restore at your request. The files restored and checked so far stay; a file tar had begun is removed." >&2
      return 1
      ;;
    esac
    if accept_cartridge "$1"; then return 0; fi
  done
}

# SL_HERE[k]: the tape file of slice k on the cartridge in the drive, or
# nothing. On the cartridge the run started on, the manifest's tape_position
# at or before the seal's ended_after; on any other, the file its front index
# lists with the slice's sha256 and size at or before ITS ended_after (R8).
SL_HERE=()
SL_DESC=() # the slices the cartridge the run's facts describe holds, in the drive or not
locate_here() {
  local k
  locate_described
  SL_DESC=()
  for k in "${!SL_HERE[@]}"; do SL_DESC[$k]=${SL_HERE[$k]}; done
  [ "$FOREIGN_LOADED" = 0 ] || SL_HERE=()
}
locate_described() {
  local k p num pos
  SL_HERE=()
  if [ "$HOME_CART" = 1 ]; then
    for ((k = 1; k <= NSL; k++)); do
      p=${SL_POS[$k]:-}
      if is_uint "$p" && on_tape "$((10#$p))"; then SL_HERE[$k]=$((10#$p)); fi
    done
    return 0
  fi
  [ -n "$FILES_TXT" ] && [ -f "$FILES_TXT" ] && is_uint "$ENDED_AFTER" || return 0
  for ((k = 1; k <= NSL; k++)); do printf '%s|%s|%s\n' "$k" "${SL_ENC[$k]}" "${SL_SHAE[$k]}"; done >"$WORK/slices.want"
  write_held "$WORK/slices.here" "the list of the slices on the cartridge in the drive" awk -F'|' -v end="$ENDED_AFTER" '
    FILENAME == ARGV[1] { if ($2 == "data_slice" && $1 ~ /^[0-9]+$/ && $1 + 0 <= end + 0 && !(($4 "|" $3) in at)) at[$4 "|" $3] = $1; next }
    { key = $3 "|" $2; if (key in at) print $1 "|" at[key] }
  ' "$FILES_TXT" "$WORK/slices.want"
  while IFS='|' read -r num pos; do SL_HERE[$num]=$pos; done <"$WORK/slices.here"
}

# ---- restoring whole units ----

TAR_NAME=""
TAR_FLAGS=()
TAR_LOSES=""
tar_init() {
  local v
  v=$(tar --version 2>&1 | head -n 1 || true)
  TAR_NAME=$v
  case $v in
  *"GNU tar"*)
    if tar --numeric-owner -p --xattrs --acls --version >/dev/null 2>&1; then
      TAR_FLAGS=(--numeric-owner -p --xattrs --acls)
      TAR_LOSES="owner and group only when this script runs as root; of the extended attributes only user.* are restored, even as root (security.* and trusted.* are on the tape and not set, silently); an ACL or extended attribute the destination file system will not take is reported by tar and not restored"
    elif tar --numeric-owner -p --version >/dev/null 2>&1; then
      TAR_FLAGS=(--numeric-owner -p)
      TAR_LOSES="this GNU tar has no --xattrs or --acls: no ACL and no extended attribute is restored; owner and group only as root"
    else
      TAR_LOSES="owner and group only as root; no ACL and no extended attribute"
    fi
    # The stream is in byte order, so a file can stand between a folder and
    # what is in it (z, z.txt, z/h). GNU tar is then done with z at z.txt,
    # and z/h moves its time, or cannot be made in it (z recorded without
    # owner write, an ordinary user), unless it is told to set every folder's
    # mode and time as it ends. bsdtar does so by itself, but not for the
    # time of a folder that already exists.
    if tar --delay-directory-restore --version >/dev/null 2>&1; then
      TAR_FLAGS+=(--delay-directory-restore)
    else
      TAR_LOSES="$TAR_LOSES; this GNU tar has no --delay-directory-restore, so where a name stands between a folder and its contents in the archive, the folder's time is not restored, silently, and an ordinary user does not get the files of a folder recorded without write permission"
    fi
    ;;
  *bsdtar* | *libarchive*)
    TAR_FLAGS=(-p)
    TAR_LOSES="owner and group, and the extended attributes other than user.*, only when this script runs as root; an ACL or extended attribute it cannot set is reported by tar and not restored; the time of a folder that already exists, silently, so the unit's top folder gets the time of the restore; for an ordinary user a setuid or setgid bit too, silently, where the recorded owner or group is not theirs"
    ;;
  *[Bb]usy[Bb]ox*)
    TAR_LOSES="no ACL, no extended attribute, no sub-second time, and no time of a folder that something is put in afterwards, silently; as root a symbolic link is left owned by root, silently; owner, group and the whole permission bits only when this script runs as root (as an ordinary user a new file or folder gets its recorded permission bits less your umask, and not setuid or setgid, and a folder that was there keeps its own; this tar also stops at a file in a folder recorded without write permission)"
    ;;
  *)
    TAR_NAME="${v:-a tar that does not say its version (BusyBox?)}"
    TAR_LOSES="not known for this tar: count on file CONTENT only, not on the owner, permission bits, times, ACLs or extended attributes"
    ;;
  esac
}

# A run killed outright (SIGKILL, the OOM killer, a power cut) could not run
# its cleanup: its work directory, with the envelopes it decrypted, is still in
# --to, or in its --work DIR (review 15 B10-2). One whose process is gone is
# removed, and said; one whose run is still going is left alone. Every restore
# mode sweeps (make_work_for_restore: r24-delta heir-sh-3). One whose run
# cannot be told (no .pid, or one this user cannot read: another user's run,
# or one between its mktemp and its .pid) is never removed: it is said, with
# the way to remove it by hand (heir-sh-6).
sweep_dead_work() { # <directory>
  [ -d "$1" ] || return 0
  local d pid
  for d in "$1"/.tapectl-work.*; do
    [ -d "$d" ] && [ ! -L "$d" ] || continue
    pid=$(head -n 1 "$d/.pid" 2>/dev/null || true)
    if ! is_uint "$pid"; then
      if qword "$d"; then pid="rm -rf -- $REPLY"; else pid="rm -rf -- with the directory's name"; fi
      warn "$(safe_str "$d") is a work directory of this script whose run cannot be told: it holds no process id this user can read (.pid), so it is left alone. It may be a run still going, or one that ended without its cleanup and holds what it decrypted. Once no run is using it, remove it by hand: $pid"
      continue
    fi
    if [ "${#pid}" -le 9 ] && { kill -0 "$pid" 2>/dev/null || [ -d "/proc/$pid" ]; }; then
      note "$(safe_str "$d") is the work directory of a run still going (process $pid): left alone."
      continue
    fi
    chmod -R u+rwx -- "$d" 2>/dev/null || true
    if rm -rf -- "$d" 2>/dev/null; then
      note "removed $(safe_str "$d"), the work directory of an earlier run that was killed before it could clean up (it held what that run decrypted; it is no part of what was restored, unless the archive itself holds a folder of that name: then restore that again)."
    else
      warn "could not remove $(safe_str "$d"), the work directory of an earlier run that was killed: remove it yourself. It holds what that run decrypted and is never part of the restore."
    fi
  done
}

# Whether directory $1 holds an entry other than a work directory of this
# script (the sweep, after this, leaves only a live run's or one it cannot
# tell).
dest_has_entries() { # <directory>
  (
    shopt -s dotglob nullglob
    for e in "$1"/*; do
      case ${e##*/} in
      .tapectl-work.*) if [ -d "$e" ] && [ ! -L "$e" ]; then continue; fi ;;
      esac
      exit 0
    done
    exit 1
  )
}

# Check the destination before anything is made in it.
check_destination() {
  if [ -e "$TO" ] && [ ! -d "$TO" ]; then die "--to $(safe_str "$TO") exists and is not a directory"; fi
  local root
  if [ -d "$TO" ] && dest_has_entries "$TO" && [ "$OVERWRITE" = 0 ]; then
    # A destination that holds the damaged-file list of an earlier run is one a
    # later run from another tape adds to (whether it is the same unit and
    # version is judged when the unit is read).
    # The list lies in the directory of its unit, $TO/<unit name>, and a unit
    # name may hold slashes (tv/breaking-bad/s01): no one-level glob finds it
    # (#577). The units of this run are not known yet, so any depth is looked
    # at; each unit's own directory is judged when that unit is restored.
    # The walk is find's where there is one (it stops at the first list, and
    # needs 0.4 s for a tree of 1,000,000 entries that holds none; bash's **
    # builds the whole list in memory and took 9 s for it, #596 heir-C1).
    if
      if command -v find >/dev/null 2>&1; then
        case $TO in -*) root=./$TO ;; *) root=$TO ;; esac # find reads a leading - as an option
        [ -n "$(find -H "$root" -name .tapectl-damaged-files.txt -print 2>/dev/null | head -n 1)" ]
      else
        (
          shopt -s globstar nullglob
          set -- "$TO"/**/.tapectl-damaged-files.txt # ** also matches no directory at all: $TO itself
          [ $# -gt 0 ]
        )
      fi
    then
      TO_HELD_LIST=1
      return 0
    fi
    die "--to $(safe_str "$TO") is not empty, and no damaged-file list is in it. Restore into an empty or new directory, or give --overwrite to replace files that are there. To finish a restore that stopped: of one unit, run the same command with --overwrite$(unit_for_all); of several, run the command its last lines printed, or, where it was stopped (Ctrl-C, kill) and printed none, the same command with --overwrite (it restores again the units it finished)."
  fi
}

# The destination's file system (HEIR-10): FAT, exFAT and NTFS hold no
# symbolic link and no Unix permission, FAT no file of 4 GiB or more; tar
# cannot make what they do not hold, and a restore there loses links. Such a
# disk is refused, unless --any-filesystem. The kind is stat's number for it
# (%t): its name differs between GNU, uutils and BusyBox stat (BusyBox names
# no exFAT), the number does not. FUSE's number is every FUSE file system's
# (sshfs too): one is refused only when the kernel's table of mounts says
# fuseblk, ntfs-3g's and exfat-fuse's kind. A stat that cannot say (or no
# stat) refuses nothing.
check_dest_fs() {
  [ "$ANY_FS" = 0 ] || return 0
  command -v stat >/dev/null 2>&1 || return 0
  local d=$TO hex name="" mp
  while [ ! -e "$d" ]; do d=$(dirname -- "$d"); done
  hex=$(stat -f -c %t -- "$d" 2>/dev/null) || return 0
  case $hex in
  4d44) name="FAT (msdos/vfat)" ;;
  2011bab0) name="exFAT" ;;
  5346544e | 7366746e) name="NTFS" ;;
  65735546)
    mp=$({ df -P -- "$d" 2>/dev/null | awk 'NR == 2 { s = $6; for (i = 7; i <= NF; i++) s = s " " $i; print s }'; } || true)
    if [ -n "$mp" ] && [ -r /proc/self/mounts ] &&
      [ "$(MP="$mp" awk '{ m = $2; gsub(/\\040/, " ", m) } m == ENVIRON["MP"] { t = $3 } END { print t }' /proc/self/mounts 2>/dev/null || true)" = fuseblk ]; then
      name="a FUSE block file system (fuseblk: NTFS or exFAT, by ntfs-3g or exfat-fuse)"
    fi
    ;;
  esac
  [ -n "$name" ] || return 0
  die "--to $(safe_str "$TO") is on $name, which cannot hold what the archive holds: it keeps no symbolic link and no Unix permission or owner (FAT no file of 4 GiB or more), and a restore there loses links without a word.
       Restore to a Linux file system (ext4 or xfs), and copy the result to that disk afterwards if you must.
       To restore there anyway, knowing what it loses, give --any-filesystem: the links and files it cannot make are then named as not made."
}

# One slice per entry, 1-based: the manifest's claims for the unit chosen.
SL_POS=() SL_SIZE=() SL_ENC=() SL_SHAP=() SL_SHAE=() SL_CONT=() SL_OFF=()
NSL=0
COMP=""

# SL_OFF[k] is where slice k's cut begins in the unit's stream: the sum of the
# plain lengths before it (the slices joined are the stream, rule 13).
load_slices() { # <pos> <idx>
  local num tp sz en sp se co off=0
  SL_POS=() SL_SIZE=() SL_ENC=() SL_SHAP=() SL_SHAE=() SL_CONT=() SL_OFF=()
  NSL=0
  while IFS='|' read -r num tp sz en sp se co; do
    is_uint "$num" || continue
    NSL=$((NSL + 1))
    [ "$num" -eq "$NSL" ] || die "the manifest's slices are not numbered 1, 2, 3 ... in order (found $(safe_str "$num") where $NSL belongs)"
    SL_POS[$NSL]=$tp
    SL_SIZE[$NSL]=$sz
    SL_ENC[$NSL]=$en
    SL_SHAP[$NSL]=$sp
    SL_SHAE[$NSL]=$se
    SL_CONT[$NSL]=$co
    SL_OFF[$NSL]=$off
    if is_uint "$sz"; then off=$((off + sz)); fi
  done <<EOF
$(awk -v want="$2" "$AWK_SLICES" "$WORK/env.$1/MANIFEST.toml")
EOF
}

# A line added to a list of the unit's (in the feed, set -e is off): a lost
# one ends the run.
add_line() { # <list> <line> <what the list is>
  printf '%s\n' "$2" >>"$1" || die_io "could not add to the list of $3" "$1"
}

mark_bad() { # <slice> <why>
  add_line "$WORK/bad.slices" "$1|$2" "the slices left out"
}

# Whether slice $1 of this unit was left out because the decompressor failed
# on this computer (decomp.broke: slice, decompressor, unit, a line each; reset
# for each unit): its cause is this computer's, never the tape's (r24-delta
# heir-sh-1).
decomp_slice() { # <slice>
  awk -F'\t' -v k="$1" '($1 + 0) == (k + 0) { f = 1 } END { exit f ? 0 : 1 }' "$WORK/decomp.broke" 2>/dev/null
}

# A slice left out with slice $2 (a later piece of a long member whose piece
# $2 failed, or the run's first slice, which a later piece broke) shares its
# cause.
decomp_follows() { # <slice> <the slice it is left out with>
  decomp_slice "$2" || return 0
  add_line "$WORK/decomp.broke" "$1"$'\t'"$DECOMP"$'\t'"$U_NAME" "the slices the decompressor left out"
}

feeder_fatal() {
  echo "FATAL: $1" >&2
  : >"$WORK/fatal.flag" 2>/dev/null || true
  exit 1
}

# Slice $1 is not on the cartridge in the drive and none that holds it was
# given: it is left out, and its files are listed. Said as it is: not on this
# cartridge (never damage), by the manifest's position or by the hash.
absent_slice() { # <slice number>
  local k=$1 p why
  p=${SL_POS[$k]:-}
  if [ "$DRIVE_HOLDS" = "$k" ]; then
    why="the cartridge in the drive does hold it, but done was answered before it was taken: nothing was read from it (ask again and press ENTER to take it)"
  elif [ "$FOREIGN_LOADED" = 1 ] && [ -n "${SL_DESC[$k]:-}" ]; then
    why="it is on the tape $(safe_str "${LABEL:-the run started on}"), which is not in the drive now: load that tape again and its slices are restored"
    printf '%s\n' "$k" >>"$WORK/outdrive.slices"
  elif [ "$HOME_CART" = 0 ] && start_holds "$k"; then
    why="it is on the tape $(safe_str "${START_LABEL:-the run started on}"), which this restore started on and which is not in the drive now: load that tape again and its slices are restored"
    printf '%s\n' "$k" >>"$WORK/outstart.slices"
  elif [ "$HOME_CART" = 1 ] && is_uint "$p" && [ -n "$ENDED_AFTER" ] && [ "$((10#$p))" -gt "$ENDED_AFTER" ]; then
    why="file $((10#$p)) is after the end of this tape (it ended after file $ENDED_AFTER)"
  elif [ "$HOME_CART" = 1 ]; then
    why="this tape's plan does not hold it (it is on another cartridge)"
  elif [ "$FOREIGN_LOADED" = 1 ]; then
    why="it is on a cartridge that is not in the drive (nothing was read from the one that is)"
  else
    why="the cartridge in the drive does not hold it (it is on another cartridge)"
  fi
  if [ "$QUIT" = 1 ]; then
    why="$why; you stopped the restore"
  elif [ "$GAVE_UP" = 1 ] && [ "$DRIVE_HOLDS" != "$k" ]; then
    why="$why; no cartridge that holds it was given"
  fi
  add_line "$WORK/absent.slices" "$k" "the slices not on this cartridge"
  mark_bad "$k" "$why"
}

# Slice $1 is absent because slice $2, the first of its long member's run, is.
absent_follows() { # <slice> <slice it follows>
  if [ -z "${SL_HERE[$1]:-}" ] && grep -x "$2" "$WORK/absent.slices" >/dev/null 2>&1; then
    add_line "$WORK/absent.slices" "$1" "the slices not on this cartridge"
    if grep -x "$2" "$WORK/outdrive.slices" >/dev/null 2>&1 && [ -n "${SL_DESC[$1]:-}" ]; then
      printf '%s\n' "$1" >>"$WORK/outdrive.slices"
    elif grep -x "$2" "$WORK/outstart.slices" >/dev/null 2>&1 && start_holds "$1"; then
      printf '%s\n' "$1" >>"$WORK/outstart.slices"
    fi
  fi
}

# Check slice $1 from the tape and leave its plain cut in slice.plain, or mark
# it bad and return 1. A slice is checked against the front index (hash of
# the file as written), then against the manifest after decryption (length
# and hash of the cut, after decompression). Each hash is taken as the bytes
# stream into the work directory, and each copy's length is checked beside
# it. Nothing the tape or age or a decompressor says about its own exit
# status is the verdict; the lengths and hashes are. Once the encrypted copy
# has passed, the slice the caller asks for next (NEXT_WANT) is read ahead
# while this one decrypts.
prepare_slice() { # <slice number>
  local k=$1 pos="${SL_HERE[$1]:-}" enc=${SL_ENC[$1]} arc="" drc="" got="" text="" why="" want_h rc=0 msg="" sum="" next=${NEXT_WANT:-}
  NEXT_WANT=""
  rm -f "$WORK/slice.enc" "$WORK/slice.plain" "$WORK/age.rc" "$WORK/decomp.rc"
  FEEDING=$k
  # A read ahead of another slice (or of this one where it no longer is) is
  # not wanted: it ends here, before any prompt.
  if [ -n "$AHEAD_K" ] && { [ "$AHEAD_K" != "$k" ] || [ "$AHEAD_POS" != "$pos" ] || [ "$QUIT" = 1 ]; }; then
    ahead_drop
  fi
  if [ -z "$pos" ] && [ "$QUIT" = 0 ]; then
    # The cartridge in the drive does not hold it: ask for the one that does.
    swap_for "$k" || true
    pos="${SL_HERE[$k]:-}"
  fi
  if [ "$QUIT" = 1 ] && [ -n "$pos" ]; then
    # quit stops: nothing more is fetched or fed, and what was not reached is
    # listed as such (the cartridge in the drive may not even be this one).
    mark_bad "$k" "not reached: you stopped the restore"
    return 1
  fi
  if [ -z "$pos" ]; then
    absent_slice "$k"
    return 1
  fi
  if [ "$(file_type_at "$pos" "$FILES_TXT")" != data_slice ] ||
    [ "$(file_size_at "$pos" "$FILES_TXT")" != "$enc" ] ||
    [ "$(file_hash_at "$pos" "$FILES_TXT")" != "${SL_SHAE[$k]}" ]; then
    ahead_drop
    mark_bad "$k" "the manifest and the front index disagree about file $pos"
    return 1
  fi
  if [ -n "$AHEAD_K" ]; then
    # It was read ahead: its verdict is the read's, as if it were made now.
    if ! ahead_take "$k" "$pos"; then
      mark_bad "$k" "the tape could not be read at file $pos"
      return 1
    fi
  elif ! fetch_hashed "$pos" "$WORK/slice.enc" "$enc"; then
    mark_bad "$k" "the tape could not be read at file $pos"
    return 1
  fi
  want_h=${SL_SHAE[$k]}
  if [ "$FETCH_SHA" != "$want_h" ]; then
    mark_bad "$k" "file $pos differs from the front index's hash"
    rm -f "$WORK/slice.enc"
    return 1
  fi
  # The tape gave the right bytes; a copy that does not hold them all was cut
  # short by the work directory, never by the tape.
  if [ "$FETCH_GOT" != "$enc" ]; then
    die_io "writing slice $k into the work directory failed" "the copy holds ${FETCH_GOT:-no} of the $enc bytes read from tape file $pos" "$WORK"
  fi
  ahead_next "$k" "$next"
  # The plain cut is written by tee and hashed as it streams: slice.plain is
  # not read back to be hashed. tee's and sha256sum's words (a work directory
  # that cannot take the cut) are in msg; age's and the decompressor's in
  # their files, as before.
  rm -f "$WORK/stream.sha"
  if [ -z "$COMP" ]; then
    msg=$({
      {
        rc=0
        age -d "${AGE_ARGS[@]}" <"$WORK/slice.enc" 2>"$WORK/age.err" || rc=$?
        echo "$rc" >"$WORK/age.rc"
      } | tee "$WORK/slice.plain" | sha256sum >"$WORK/stream.sha"
    } 2>&1) || true
  else
    msg=$({
      {
        rc=0
        age -d "${AGE_ARGS[@]}" <"$WORK/slice.enc" 2>"$WORK/age.err" || rc=$?
        echo "$rc" >"$WORK/age.rc"
      } | {
        rc=0
        "$DECOMP" -dc 2>"$WORK/decomp.err" || rc=$?
        echo "$rc" >"$WORK/decomp.rc"
      } | tee "$WORK/slice.plain" | sha256sum >"$WORK/stream.sha"
    } 2>&1) || true
  fi
  rm -f "$WORK/slice.enc"
  arc=$(cat "$WORK/age.rc" 2>/dev/null || true)
  if [ -z "$arc" ]; then
    die_io "writing slice $k into the work directory failed" "the work directory did not keep the status of age" "$WORK"
  fi
  text="$(cat "$WORK/age.err" "$WORK/decomp.err" 2>/dev/null || true)"
  [ -z "$msg" ] || text="${text:+$text
}$msg"
  case $arc in
  126 | 127)
    age_cannot_run "$arc" "$(cat "$WORK/age.err" 2>/dev/null || true)"
    rm -f "$WORK/slice.plain"
    feeder_fatal "$AGE_CANNOT"
    ;;
  esac
  if [ "$arc" != 0 ] && key_file_fault "$(cat "$WORK/age.err" 2>/dev/null || true)"; then
    rm -f "$WORK/slice.plain"
    feeder_fatal "$REPLY"
  fi
  if is_full_text "$text"; then
    FULL_SAID=1
    if work_on_dest && stopped_in_several; then
      feeder_fatal "writing slice $k into the work directory failed: $(printf '%s' "$text" | head -n 1). The work directory $WORK is full or not writable. It is on the destination's disk: the destination $(safe_str "$TO") is full, or not writable. Nothing on the tape is wrong: free space there, or give --work DIR on another disk, then go on with:
$(continue_lines "       ")$(also=$(done_damage fatal 2>&1); [ -z "$also" ] || printf '\n%s' "$also")"
    elif work_on_dest; then
      feeder_fatal "writing slice $k into the work directory failed: $(printf '%s' "$text" | head -n 1). The work directory $WORK is full or not writable. It is on the destination's disk: the destination $(safe_str "$TO") is full, or not writable. Nothing on the tape is wrong: free space there, or give --work DIR on another disk, and $(rerun_words)."
    elif stopped_in_several; then
      feeder_fatal "writing slice $k into the work directory failed: $(printf '%s' "$text" | head -n 1). The work directory $WORK is full or not writable. Nothing on the tape is wrong: free space there or give --work DIR on a larger disk, then go on with:
$(continue_lines "       ")$(also=$(done_damage fatal 2>&1); [ -z "$also" ] || printf '\n%s' "$also")"
    fi
    feeder_fatal "writing slice $k into the work directory failed: $(printf '%s' "$text" | head -n 1). The work directory $WORK is full or not writable. Nothing on the tape is wrong: free space there or give --work DIR on a larger disk, and $(rerun_words)."
  fi
  # age ended 0, and tee or sha256sum said something that is not a full disk (a
  # file too large for the work directory's file system, an I/O error): the
  # work directory did not take the cut, and the slice is not judged by it. An
  # age that did not end 0 is the slice's verdict, below (bash's own "Killed"
  # for an age the system killed lands in msg too).
  # The decompressor failed while age gave it authenticated bytes (age 0, or
  # 141, or age's own words for a write that failed, when the decompressor's
  # early end broke age's pipe): this computer's decompressor, never the tape
  # (review 15 B10-5).
  drc=""
  [ -z "$COMP" ] || drc=$(cat "$WORK/decomp.rc" 2>/dev/null || true)
  if [ -n "$drc" ] && [ "$drc" != 0 ] && ! work_full &&
    case "$arc $(cat "$WORK/age.err" 2>/dev/null || true)" in "0 "* | "141 "* | *[Bb]"roken pipe"* | *"failed to write"*) true ;; *) false ;; esac; then
    why=$(head -n 1 "$WORK/decomp.err" 2>/dev/null || true)
    why=${why//|/ }
    # A file, not a variable: this runs in the feeder's subshell. Which
    # slice, which decompressor, which unit (r24-delta heir-sh-1).
    add_line "$WORK/decomp.broke" "$k"$'\t'"$DECOMP"$'\t'"$U_NAME" "the slices the decompressor left out"
    mark_bad "$k" "the decompressor ($DECOMP) failed on this computer (status $drc${why:+: ${why:0:120}}); age decrypted and authenticated what it was given, so the tape is not at fault and another copy will not help: use a $DECOMP that works here"
    rm -f "$WORK/slice.plain"
    return 1
  fi
  if [ -n "$msg" ] && [ "$arc" = 0 ]; then
    die_io "writing slice $k into the work directory failed" "$msg" "$WORK"
  fi
  if [ "$arc" != 0 ] && ! not_a_recipient "$text" && work_full; then
    die_io "writing slice $k into the work directory failed" "${text:-the work directory has no room left}" "$WORK"
  fi
  if [ "$arc" != 0 ]; then
    if not_a_recipient "$text"; then
      why="no key given opens it (a slice can be sealed to an older key than the envelope: give each key with --key)"
    else
      why=${text%%$'\n'*}
      why="age could not decrypt it: ${why:0:100}"
    fi
    mark_bad "$k" "$why"
    rm -f "$WORK/slice.plain"
    return 1
  fi
  got=$(wc -c <"$WORK/slice.plain" | tr -d ' ')
  if [ "$got" != "${SL_SIZE[$k]}" ]; then
    mark_bad "$k" "its decoded length is $got bytes and the manifest says ${SL_SIZE[$k]}${COMP:+ (decompressed with $COMP)}"
    rm -f "$WORK/slice.plain"
    return 1
  fi
  sum=$(cat "$WORK/stream.sha" 2>/dev/null || true)
  sum=${sum%% *}
  if [ "${sum#\\}" != "${SL_SHAP[$k]}" ]; then
    mark_bad "$k" "its plain cut does not match the manifest's sha256"
    rm -f "$WORK/slice.plain"
    return 1
  fi
  return 0
}

# A tool that gives tar a slice's bytes ended with status $1 and said $2. When
# its reader stopped, it ends by SIGPIPE, or, where that is ignored (nohup),
# with an error whose words are "Broken pipe" (GNU, uutils, BusyBox). Any other
# error is of a part tar did not get, and tar would not know.
only_unread() { # <status> <words>
  case "$1:$2" in
  0:* | 141:* | *": Broken pipe"*) ;;
  *) die_io "could not read a slice back from the work directory" "${2:-status $1}" ;;
  esac
}

# Give slice $1's plain cut to tar (our standard output). Returns non-zero
# when tar stopped reading.
send_slice() { # <slice number>
  local rc=0 said
  SENT_K[$1]=1
  TAR_FED=1
  said=$(cat "$WORK/slice.plain" 2>&1 >&4) || rc=$?
  only_unread "$rc" "$said"
  [ "$rc" != 0 ] || FED_TO=$((SL_OFF[$1] + SL_SIZE[$1]))
  rm -f "$WORK/slice.plain"
  return "$rc"
}

# Feed the slices from $1 on. Runs on the left of the pipe into tar. A slice
# is a run of its own, except that a long member's slices (the later ones
# state continues = true) are one run: they are fed piece by piece, each
# checked first. If a piece fails, nothing more is fed, so tar's input ends
# and that tar run ends; the run's partial file is removed, the member is
# listed, and the next tar run starts at the slice after the run.
feed_from() { # <slice number>
  local i=$1 a b k
  while [ "$i" -le "$NSL" ]; do
    a=$i
    b=$a
    while [ $((b + 1)) -le "$NSL" ] && [ "${SL_CONT[$((b + 1))]}" = true ]; do b=$((b + 1)); done
    k=$a
    while [ "$k" -le "$b" ]; do
      # Slice k+1 is the one asked for next, whether k ends a run or not.
      NEXT_WANT=$((k + 1))
      if prepare_slice "$k"; then
        if ! send_slice "$k"; then
          feed_end "gone $k"
          return 0
        fi
      else
        local j
        if [ "$k" -eq "$a" ]; then
          # The run's first slice is bad: the member never begins.
          for ((j = a + 1; j <= b; j++)); do
            mark_bad "$j" "part of the long member whose first slice is bad"
            absent_follows "$j" "$a"
            decomp_follows "$j" "$a"
          done
          k=$b
        else
          for ((j = k + 1; j <= b; j++)); do
            mark_bad "$j" "part of a long member with a bad piece"
            absent_follows "$j" "$k"
            decomp_follows "$j" "$k"
          done
          feed_end "resume $((b + 1)) $a"
          return 0
        fi
      fi
      k=$((k + 1))
    done
    i=$((b + 1))
  done
  feed_end "done"
}

# The end of a feed: a read ahead still running is waited for and its copy
# removed, then the feed's state and the head's place are left for the caller.
feed_end() { # <state>
  ahead_drop
  echo "$1" >"$WORK/feed.state"
  printf '%s\n' "$CUR" >"$WORK/feed.cur"
}

# A path as the file table writes it (volume-format-v3.md 1.5) is escaped: a
# backslash is \\, a TAB \t, a newline \n, a carriage return \r, and each byte
# that is not part of a valid UTF-8 sequence \xHH (two lowercase hex digits). The
# name on disk is the bytes. This ONE awk program reads the escaped text from its
# standard input (never through -v, which would process the backslashes) and
# writes the bytes, each by its code: not printf %b, which reads other escapes
# (\c stops the output). Run under LC_ALL=C by every awk the script supports,
# it writes a byte as a byte. A backslash that is not one of these escapes is
# kept as it stands. A NUL byte is never written (a name has none). The index
# programs' bytes() is this decoder as an awk function.
AWK_UNESC='
BEGIN { hex = "0123456789abcdef" }
{
  s = $0
  while ((p = index(s, "\\")) > 0) {
    printf "%s", substr(s, 1, p - 1)
    d = substr(s, p + 1, 1)
    if (d == "t") { printf "\t"; s = substr(s, p + 2) }
    else if (d == "n") { printf "\n"; s = substr(s, p + 2) }
    else if (d == "r") { printf "\r"; s = substr(s, p + 2) }
    else if (d == "\\") { printf "\\"; s = substr(s, p + 2) }
    else if (d == "x" && substr(s, p + 2, 2) ~ /^[0-9a-f][0-9a-f]$/) {
      v = (index(hex, substr(s, p + 2, 1)) - 1) * 16 + (index(hex, substr(s, p + 3, 1)) - 1)
      if (v > 0) printf "%c", v
      s = substr(s, p + 4)
    }
    else { printf "\\"; s = substr(s, p + 1) }
  }
  printf "%s", s
}
'

# The name on disk of an escaped path: unesc <escaped text>; the result is in
# REPLY. A sentinel byte is written after the bytes and taken off again, so a
# name that ends in a newline survives the command substitution. A path with no
# backslash is its own bytes, and is given back with no process started: a unit
# may have as many folders as it likes, and each is asked for.
unesc() {
  case $1 in *\\*) ;; *) REPLY=$1; return 0 ;; esac
  REPLY=$(
    printf '%s' "$1" | awk "$AWK_UNESC"
    printf x
  )
  REPLY=${REPLY%x}
}

# What tar's non-zero status means to the heir: the per-file check decides what
# was restored, and under --no-file-check no check runs, so nothing does.
# A tar that ended non-zero, saying the destination has no room: the run
# stops after this unit's check and list (HEIR-3).
# tar's words for a destination that has no room: only these. tar's "Cannot
# change mode" or "Cannot create symlink" ("Operation not permitted") on a file
# system that keeps no Unix permissions is no full disk: the per-file check
# judges the files, and the restore goes on.
# GNU tar says "Wrote only N of M bytes" (no errno) for the write a disk
# filled part way: a short write, which only the destination's file system
# makes (full, a quota, or a file larger than it holds), never the stream.
# tar's status file made and empty is the work directory refusing two bytes:
# when that directory is on the destination's disk, the destination is full;
# elsewhere, the work directory is.
dest_full_check() { # <destination> <tar's status as read>
  local text line
  if [ -z "${2-x}" ]; then
    work_on_dest || die_io "could not write tar's status into the work directory" "it holds an empty tar.rc" "$WORK"
    DEST_FULL=$1
    DEST_FULL_TEXT="the work directory in it could not take even the status of tar, two bytes, so the words of tar are lost"
    rm -f "$WORK/slice.plain"
    return 0
  fi
  text=$(cat "$WORK/tar.err" 2>/dev/null || true)
  line=$(printf '%s\n' "$text" | awk '{ l = tolower($0) } l ~ /no space left|disk quota|read-only file system|wrote only [0-9]+ of [0-9]+ bytes/ { print; exit }' || true)
  [ -n "$line" ] || return 0
  DEST_FULL=$1
  DEST_FULL_TEXT=$line
  # Nothing more is fed: the cut no longer needed gives its room back.
  rm -f "$WORK/slice.plain"
}

tar_status_note() { # <status>
  local st=${1:-"not known (its status file in the work directory is empty)"}
  if [ "$NO_FILE_CHECK" = 1 ]; then
    TAR_FAILED=$((TAR_FAILED + 1))
    note "tar ended with status $st: $(head -n 3 "$WORK/tar.err" 2>/dev/null | tr '\n' ' '). --no-file-check: no check runs, so nothing says what was restored, and the run is incomplete."
  else
    note "tar ended with status $st: $(head -n 3 "$WORK/tar.err" 2>/dev/null | tr '\n' ' '). The per-file check below decides what was restored."
  fi
}

# A list the run writes again for each unit in its one work directory is
# removed before it is written, so that where its open fails the list the
# unit before left is never read as this unit's; one still there (a link
# too) ends the run.
fresh_list() { # <a list in the work directory>
  rm -f -- "$1" 2>/dev/null || true
  if [ -e "$1" ] || [ -L "$1" ]; then die_io "could not remove a list the unit before left" "$1"; fi
}

# Write a list by a command, and hold its lines to the same command counted
# through a pipe: BusyBox awk ends 0 after a failed write, and a row cut
# inside loses its newline. Any failure, or a short list, ends the run.
write_held() { # <list> <what the list is> <command...>
  local list=$1 what=$2 n have
  shift 2
  "$@" >"$list" || die_io "could not write $what" "$list"
  n=$("$@" | wc -l | tr -d ' ') || die_io "could not count what belongs in $what" "the count ended with status $?"
  have=$(wc -l <"$list" | tr -d ' ') || die_io "could not read back $what" "$list"
  [ "$have" = "$n" ] || die_io "$what was cut short in the work directory" "it holds $have whole line(s) where the count is $n"
}

# A read error ends a `read` loop as the end of its list does: the lines the
# loop read are held to the lines the list has.
rows_read() { # <lines read> <list> <what the list is>
  local n
  n=$(wc -l <"$2" | tr -d ' ') || die_io "could not count $3" "$2"
  [ "$1" = "$n" ] || die_io "could not read $3 to its end" "$1 of its $n line(s) were read"
}

# The paths a damaged-file list names: its lines after the header, the empty
# ones left out. grep ends 1 when it names no path, and that alone passes.
listed_lines() { # <damaged-file list>
  sed -n '2,$p' "$1" | { grep -v '^$' || [ "$?" -eq 1 ]; }
}
# How many they are, in LIST_LEFT. A list that cannot be read is never an
# empty one.
count_listed() { # <damaged-file list>
  LIST_LEFT=$(listed_lines "$1" | wc -l | tr -d ' ') ||
    die_io "could not count the paths the damaged-file list names" "the count ended with status $?"
}

# The paths (escaped) of every member of a table that begins in the slices
# listed in $WORK/bad.numbers, or the file $2 (one number a line): a folder is a member
# like another and is listed too. A listed folder brings back its own entry
# (its mode, owner and times) and nothing under it: the repair reads members
# by their offsets and never extracts by name. A hard-linked name whose first
# name begins in one of those slices is listed too: tar cannot make it, and a
# run with no file check must never leave it silently missing. Its caller
# writes it with write_held.
members_in_slices() { # <table> [numbers]
  awk -F'\t' '
    FILENAME == ARGV[1] { bad[$1 ""] = 1; next }
    /^#/ { next }
    { n++; kind[n] = $1; sl[n] = $2 ""; path[n] = $7; tgt[n] = $8; at[$7] = $2 "" }
    END {
      for (i = 1; i <= n; i++) {
        if (sl[i] in bad) print path[i]
        else if (kind[i] == "h" && (tgt[i] in at) && (at[tgt[i]] in bad)) print path[i]
      }
    }
  ' "${2:-$WORK/bad.numbers}" "$1"
}

# Remove the partial file of a long member whose run broke (its row is the
# one that begins in slice $2). Its rows come through a pipe, as
# scrub_inflight's do.
# tar sealed a folder recorded without owner write at its run's end: it is
# opened first (review 15 B10-1). A file that could not be removed is named in
# partial.left, and the NOTE says so instead of "removed".
remove_partial() { # <table> <first slice of the run> <dest>
  local esc
  rm -f "$WORK/partial.left"
  unseal "$3"
  awk -F'\t' -v s="$2" '!/^#/ && ($2 + 0) == (s + 0) && $1 == "f" { print $7 }' "$1" |
    while IFS= read -r esc; do
      unesc "$esc"
      rm -f -- "$3/$REPLY" 2>/dev/null || true
      if [ -e "$3/$REPLY" ] || [ -L "$3/$REPLY" ]; then printf '%s\n' "$esc" >>"$WORK/partial.left"; fi
    done || true
}

# How many pieces the check of $1 rows is cut into (REPLY): the machine's
# cores, from nproc, or getconf where there is no nproc, at most 8 and never
# more than the rows; 1 when the count is not known.
check_pieces() { # <rows>
  local n=""
  if command -v nproc >/dev/null 2>&1; then
    n=$(nproc 2>/dev/null || true)
  elif command -v getconf >/dev/null 2>&1; then
    n=$(getconf _NPROCESSORS_ONLN 2>/dev/null || true)
  fi
  if tape_uint "$n"; then n=$REPLY; else n=1; fi
  [ "$n" -le 8 ] || n=8
  [ "$n" -le "$1" ] || n=$1
  [ "$n" -ge 1 ] || n=1
  REPLY=$n
}

# The job of a split check: one sha256sum -c --strict on each piece at once,
# each writing its own lines and its status, all in the job's process group.
check_job() { # <destination> <pieces>
  trap - EXIT INT HUP TERM
  local i
  for ((i = 1; i <= $2; i++)); do
    {
      rc=0
      (cd "$1" && sha256sum -c --strict "$WORK/check.fast.$i" 2>/dev/null) >"$WORK/check.out.$i" || rc=$?
      echo "$rc" >"$WORK/check.rc.$i"
    } &
  done
  wait
}

# check.fast dealt into $2 pieces, checked at once, and their lines joined
# back in the rows' order into check.out, as one sha256sum over the whole
# list writes them. Each row goes to the piece with the fewest bytes so far:
# its size (check.size, the table's; one that is not all digits counts as 0)
# plus 1, so that rows of no size spread too; a tie goes to the lowest
# piece. A table in path order keeps big files together, so pieces cut by
# row count could leave one of them nearly all the bytes. With $2 no more
# than the rows every piece gets a row: a piece given nothing has load 0 and
# each row dealt adds at least 1, so the first $2 rows go one to each.
# check.piece names each row's piece, in order, and the join takes the next
# line of the piece each row names. A piece is held to its own count: one
# whose sha256sum did not print one line for each of its rows gives, for
# each, a blank line, which is no pass, so its rows are hashed alone and no
# other row's pairing moves. A piece's output missing or short at the join
# ends it early, and file_check, counting check.out's lines, then hashes
# every row alone. The reads of a piece that is not there are quiet, and so
# is the join's open of check.out: file_check, which removed it first, ends
# the run when it is not there. The job runs in a process group of its own,
# as the read ahead's does, and its id is kept in AHEAD_PID while it runs, so
# that the way out stops every piece (ahead_kill). The piece files are
# removed once joined, so the split holds no more room than the one check
# while the rest is hashed. Returns 0 when every piece ended 0 and gave its
# count.
check_split() { # <destination> <pieces>
  local n=$2 i rc given got frc=0
  rm -f "$WORK"/check.fast.* "$WORK"/check.out.* "$WORK"/check.rc.* "$WORK/check.piece"
  CHECK="$WORK/check" awk -v n="$n" '
    BEGIN { for (i = 1; i <= n; i++) load[i] = 0 }
    {
      s = 0
      if ((getline s < (ENVIRON["CHECK"] ".size")) <= 0 || s !~ /^[0-9]+$/) s = 0
      p = 1
      for (i = 2; i <= n; i++) if (load[i] < load[p]) p = i
      load[p] += s + 1
      print > (ENVIRON["CHECK"] ".fast." p)
      print p > (ENVIRON["CHECK"] ".piece")
    }
  ' "$WORK/check.fast"
  set -m
  (check_job "$1" "$n") </dev/null >/dev/null 2>/dev/null 3<&- 4>&- &
  AHEAD_PID=$!
  set +m
  wait "$AHEAD_PID" 2>/dev/null || true
  AHEAD_PID=""
  for ((i = 1; i <= n; i++)); do
    rc=""
    { read -r rc <"$WORK/check.rc.$i"; } 2>/dev/null || true
    [ "$rc" = 0 ] || frc=1
    given=$({ wc -l <"$WORK/check.fast.$i"; } 2>/dev/null | tr -d ' ' || true)
    got=$({ wc -l <"$WORK/check.out.$i"; } 2>/dev/null | tr -d ' ' || true)
    if [ -z "$given" ] || [ "$got" != "$given" ]; then
      frc=1
      { awk '{ print "" }' "$WORK/check.fast.$i" >"$WORK/check.out.$i"; } 2>/dev/null || true
    fi
  done
  CHECK="$WORK/check" awk '
    { if ((getline line < (ENVIRON["CHECK"] ".out." $1)) > 0) print line; else exit }
  ' "$WORK/check.piece" 2>/dev/null >"$WORK/check.out" || true
  rm -f "$WORK"/check.fast.* "$WORK"/check.out.* "$WORK"/check.rc.* "$WORK/check.piece" "$WORK/check.size"
  return "$frc"
}

# Hash every regular file the table lists, on disk. Writes the escaped paths
# that are missing or differ to $3. Prints nothing; the counts are in
# CHECK_ROWS and CHECK_FAILED.
CHECK_ROWS=0
CHECK_FAILED=0
file_check() { # <table> <destination> <out: escaped paths that fail>
  local table=$1 dest=$2 out=$3 h esc path sum passed=0 f
  : >"$out"
  CHECK_ROWS=0
  CHECK_FAILED=0
  # Every list read below is this call's own: check.fast, check.size,
  # check.slow, check.out, and check_split's check.piece, check.fast.N,
  # check.out.N and check.rc.N. A list an earlier check left (the unit
  # before's), read where this call's could not be opened, would judge this
  # unit by that unit's rows and OK lines; so all are removed first, and one
  # still there ends the run. ($out is emptied above, or set -e ends it.)
  rm -f -- "$WORK"/check.* 2>/dev/null || true
  for f in "$WORK"/check.*; do
    if [ -e "$f" ] || [ -L "$f" ]; then die_io "the per-file check could not remove a list an earlier check left" "$f"; fi
  done
  # Rows with no backslash in the path: one sha256sum -c --strict over the
  # list, or over each of its pieces at once (check_split). No name is ever
  # read back from its output (uutils' sha256sum quotes a name with a space
  # or a non-ASCII byte under LC_ALL=C, GNU's does not):
  # --strict prints exactly one line per entry, in order, so the k-th line
  # ending ": OK" is the k-th row's pass. The rest are done one by one.
  # The lists are files in the work directory, and a write to one can fail
  # (a full disk). gawk then ends non-zero and mawk ends 2, but mawk may
  # abort with 134 instead (the awk with two outputs), and BusyBox awk ends
  # 0. A list whose open fails, or an awk that ends non-zero up to 128, ends
  # the run there; a status above 128 is left to the trap (a signal) and to
  # the counts. The counts catch what no status shows (mawk's abort,
  # BusyBox awk's 0, an awk killed alone by a file-size limit or the
  # out-of-memory killer): a list cut short loses a newline, and one cut
  # inside its last row loses only that one, while sha256sum and awk still
  # read the row, under a cut hash or name. So the rows are counted through
  # a pipe, the lines of the two lists must be that count, the lines of
  # check.slow after the append what it held plus the fast rows that did not
  # pass, and the rows passed plus the rows listed as failing that count
  # (below). No count sees a row altered inside its line with no newline
  # lost. Each fast row's size goes to check.size, by which check_split
  # deals the rows.
  CHECK="$WORK/check" awk -F'\t' '!/^#/ && ($1 == "f" || $1 == "h") && $6 ~ /^[0-9a-f]+$/ && index($7, "\\") == 0 { print $6 "  ./" $7; print $5 > (ENVIRON["CHECK"] ".size") }' "$table" >"$WORK/check.fast" ||
    [ "$?" -gt 128 ] || die_io "the per-file check could not write its list of the files to hash" "$WORK/check.fast"
  awk -F'\t' '!/^#/ && ($1 == "f" || $1 == "h") && $6 ~ /^[0-9a-f]+$/ && index($7, "\\") > 0 { print $6 "\t" $7 }' "$table" >"$WORK/check.slow" ||
    [ "$?" -gt 128 ] || die_io "the per-file check could not write its list of the files to hash one by one" "$WORK/check.slow"
  CHECK_ROWS=$(awk -F'\t' '!/^#/ && ($1 == "f" || $1 == "h") && $6 ~ /^[0-9a-f]+$/ { n++ } END { print n + 0 }' "$table")
  local nfast nslow
  nfast=$(wc -l <"$WORK/check.fast" | tr -d ' ')
  nslow=$(wc -l <"$WORK/check.slow" | tr -d ' ')
  [ $((nfast + nslow)) -eq "$CHECK_ROWS" ] ||
    die_io "the per-file check's lists were cut short in the work directory" "they hold $((nfast + nslow)) whole line(s) for the $CHECK_ROWS regular file(s) the table lists"
  if [ -s "$WORK/check.fast" ]; then
    # A file counts as checked only when sha256sum SAID it matches: what the
    # check did not positively pass is damaged, so a sha256sum that printed
    # nothing, or too little, or exited non-zero for all-OK output, cannot
    # make a restore look whole. When the output is not one line per row, no
    # row is trusted and every one is hashed alone.
    local frc=0 flines=0
    check_pieces "$(wc -l <"$WORK/check.fast" | tr -d ' ')"
    if [ "$REPLY" -gt 1 ]; then
      check_split "$dest" "$REPLY" || frc=$?
    else
      (cd "$dest" && sha256sum -c --strict "$WORK/check.fast" 2>/dev/null) >"$WORK/check.out" || frc=$?
    fi
    # Removed above, check.out is missing only when its open failed.
    [ -f "$WORK/check.out" ] || die_io "the per-file check could not write sha256sum's lines" "$WORK/check.out"
    flines=$(wc -l <"$WORK/check.out" | tr -d ' ')
    if [ "$flines" -ne "$(wc -l <"$WORK/check.fast" | tr -d ' ')" ]; then
      frc=2
      : >"$WORK/check.out" || die_io "the per-file check could not empty sha256sum's lines" "$WORK/check.out"
    fi
    passed=$(grep -c ': OK$' "$WORK/check.out" || true)
    if [ "$frc" -eq 0 ] && [ "$passed" -eq "$flines" ]; then
      : # every fast row passed
    else
      # Pair each row with its line by position; a row whose line does not
      # end ": OK" (or that has no line) is hashed alone, as the slow path.
      awk -F'\t' '
        FILENAME == ARGV[1] { ok[FNR] = ($0 ~ /: OK$/); next }
        { p = $0; sub(/^[0-9a-f]+  \.\//, "", p); if (ok[FNR] != 1) print substr($0, 1, index($0, "  ") - 1) "\t" p }
      ' "$WORK/check.out" "$WORK/check.fast" >>"$WORK/check.slow" ||
        [ "$?" -gt 128 ] || die_io "the per-file check could not add to its list of the files to hash one by one" "$WORK/check.slow"
      # The append gives each of the nfast rows whose line in check.out does
      # not end ": OK", and passed counts the lines that do: nfast - passed
      # rows. check.out holds nfast lines (frc 0 with fewer passes, or frc
      # not 0), or was emptied for a wrong count and passed is 0 (every row).
      [ "$(wc -l <"$WORK/check.slow" | tr -d ' ')" -eq $((nslow + nfast - passed)) ] ||
        die_io "the per-file check's lists were cut short in the work directory" "the list of the files to hash one by one does not hold the $((nfast - passed)) row(s) the fast pass did not pass"
    fi
  fi
  if [ -s "$WORK/check.slow" ]; then
    while IFS=$'\t' read -r h esc; do
      unesc "$esc"
      path=$REPLY
      sum=""
      if [ -f "$dest/$path" ]; then sum=$(sha_of_file "$dest/$path" 2>/dev/null || true); fi
      if [ "$sum" = "$h" ]; then
        passed=$((passed + 1))
      else
        printf '%s\n' "$esc" >>"$out" || die_io "the per-file check could not write its list of the files that fail it" "$out"
      fi
    done <"$WORK/check.slow"
  fi
  CHECK_FAILED=$(wc -l <"$out" | tr -d ' ')
  [ $((passed + CHECK_FAILED)) -eq "$CHECK_ROWS" ] ||
    die_io "the per-file check's lists were cut short in the work directory" "$((passed + CHECK_FAILED)) of the $CHECK_ROWS regular file(s) the table lists were checked"
}

# Extract one tar run's stream from our standard input. It runs as a process
# substitution (tar_open), so a signal for it is answered with an rc file the
# waiting shell can read.
# tar's words and status are held in memory while it runs, never written
# beside it: the work directory is on the destination's disk unless --work
# moves it, and a file written there while tar fills that disk loses the very
# words that say so ("No space left on device", HEIR-9). Once tar has ended,
# the room tar_open kept (tar.room) is given back and they are written. Only
# the first 40 lines are kept, and the first later line that names a disk
# without room: a file system that keeps no ACL makes one line a file.
AWK_TAR_WORDS='
match($0, /@tar-status [0-9]+$/) { st = substr($0, RSTART + 12); $0 = substr($0, 1, RSTART - 1); if ($0 == "") next }
n < 40 { print; n++; next }
!f { l = tolower($0); if (l ~ /no space left|disk quota|read-only file system|wrote only/) { print; f = 1 } }
END { print "@tar-status " st }
'
# A signal of the terminal's (Ctrl-C to the whole group, a hang-up) is not
# tar's to die of: it sets the folders it was given as it ends, and killed it
# would leave them at 0700 (r29-3). tar and its awk ignore the three. The way
# out closes tar's input, and tar then ends by itself, in the middle of a
# member too ("Unexpected EOF"), the folders set; no other program holds that
# input then (the read ahead closes its copy, and every other tool is waited
# for before the way out runs).
tar_extract() { # <destination>
  local rc=0 out=""
  umask "$CALLER_UMASK"
  trap '' TERM HUP INT
  # Said again inside: bash 5.3 gives the tools of a process substitution
  # SIGINT's default back, whatever the substitution itself ignores.
  out=$(trap '' TERM HUP INT; {
    tar -x -f - -C "$1" ${TAR_FLAGS[@]+"${TAR_FLAGS[@]}"} 2>&1 >/dev/null || rc=$?
    echo "@tar-status $rc"
  } | awk "$AWK_TAR_WORDS") || true
  rc=${out##*@tar-status }
  is_uint "$rc" || rc="?"
  case $out in
  *$'\n'*) out=${out%$'\n'*} ;;
  *) out="" ;;
  esac
  rm -f "$WORK/tar.room"
  if [ -n "$out" ]; then { printf '%s\n' "$out" >"$WORK/tar.err"; } 2>/dev/null || true; fi
  # Its appearing says tar has ended, so it appears with the status in it: made
  # under another name and moved. An empty one says the disk refused two bytes.
  { echo "$rc" >"$WORK/tar.rc.new"; } 2>/dev/null || true
  mv -f -- "$WORK/tar.rc.new" "$WORK/tar.rc" 2>/dev/null || { echo "$rc" >"$WORK/tar.rc"; } 2>/dev/null || true
}

# One tar run takes its input on fd 4, written by this shell: the prompt for a
# cartridge must be read here (a trap waits for a foreground pipeline, so a
# prompt read in the left side of one would not answer a signal), and what a
# run learns of the cartridge in the drive must stay here. No FIFO file is
# made, and no process id is remembered.
wait_tar() { # [tenths of a second to wait]
  local n=0 max=${1:-6000}
  until [ -e "$WORK/tar.rc" ]; do
    sleep 0.1 2>/dev/null || sleep 1
    n=$((n + 1))
    if [ "$n" -ge "$max" ]; then
      warn "tar did not report its end; going on."
      return 0
    fi
  done
}

tar_open() { # <destination> <the byte of the stream it is fed from, or nothing past the last slice>
  rm -f "$WORK/tar.rc" "$WORK/tar.err"
  TAR_RAN=1
  TAR_FROM=$2
  FED_TO=0
  TAR_FED=0
  unseal "$1"
  # 64 KiB kept for tar's words and status, given back when tar ends
  # (tar_extract): bash's own printf, so no tool's failure stops the run. A
  # disk that cannot take it now is no reason to stop: it is left out.
  { printf '%65536s' '' >"$WORK/tar.room"; } 2>/dev/null || rm -f "$WORK/tar.room"
  exec 4> >(tar_extract "$1")
  TAR_OPEN=1
}

tar_close() { # [tenths of a second to wait for tar]
  [ "$TAR_OPEN" = 1 ] || return 0
  exec 4>&-
  wait_tar "${1:-6000}"
  tar_set_modes
  # Last: a signal in the wait makes the way out wait for tar too, before it
  # removes, reseals or deletes anything. Closing and waiting again is harmless.
  TAR_OPEN=0
}

# A signal, or a failure, while a unit is being fed: the member tar was
# extracting may be partial. Every regular member of the rows being fed (the
# unit's table, or a path restore's wanted rows) whose slices include the
# slice being prepared or fed, or the one before it, is looked at, and one that
# is not whole (its length or its sha256 differs from the table) is removed; a
# file that is whole stays, so a file an earlier run restored and checked is
# never lost. The one before it too: slice k's cat has returned when slice k+1
# is being prepared, but tar may still hold the last 64 KiB (1 MiB under
# uutils) of k in its pipe, and its input ends inside a member of k.
# Only a member this run wrote is looked at: one whose first slice it began to
# give tar (SENT_K). A file in the destination the run never gave tar (not
# asked for, or in a slice not yet reached: Ctrl-C at a cartridge prompt) is
# never removed, whatever its bytes (ADR-0012 item 359, Q93).
# The rows come through a pipe, never a here-document: bash writes one of more
# than 64 KiB (any, for an older bash) to a file in TMPDIR, the work directory,
# which may be the full disk that ended the run (#611). The loop is the pipe's
# last command, a subshell: it sets nothing the cleanup reads after it.
scrub_inflight() {
  [ -n "$INFLIGHT_TABLE" ] && [ -f "$INFLIGHT_TABLE" ] && [ -n "$WORK" ] && [ -f "$WORK/slices.off" ] || return 0
  [ "$FEEDING" -gt 0 ] && [ ${#SENT_K[@]} -gt 0 ] || return 0
  # tar, its input closed, may have sealed a folder recorded without owner
  # write as it ended: opened here, in this shell (the loop below is a
  # subshell), and given its mode back by the cleanup's reseal (r24-delta
  # heir-sh-5). A partial file that cannot be removed is said.
  unseal "$INFLIGHT_DEST"
  # The slice numbers joined by spaces whatever IFS holds where the run ended.
  local sz sha esc f own IFS=' '
  awk -F'\t' -v at="$FEEDING" -v sent="${!SENT_K[*]}" '
    BEGIN { ns = split(sent, s, " "); for (i = 1; i <= ns; i++) given[s[i] + 0] = 1 }
    FILENAME == ARGV[1] { n++; off[$1 + 0] = $2 + 0; sz[$1 + 0] = $3 + 0; next }
    /^#/ { next }
    $1 == "f" {
      b = $2 + 0
      if (b > at || !(b in given)) next
      last = b
      while (last < n && off[last] + sz[last] < $4 + 0) last++
      if (last >= (at > 1 ? at - 1 : at)) print $5 "\t" $6 "\t" $7
    }
  ' "$WORK/slices.off" "$INFLIGHT_TABLE" |
    while IFS=$'\t' read -r sz sha esc; do
      [ -n "$esc" ] || continue
      unesc "$esc"
      f="$INFLIGHT_DEST/$REPLY"
      [ -f "$f" ] || continue
      # This run's list, where tar has not put the unit's own file yet.
      # One that cannot be read may be it.
      if [ "$esc" = .tapectl-damaged-files.txt ]; then
        own=0
        own_list "$INFLIGHT_DEST" || own=$?
        [ "$own" = 1 ] || continue
      fi
      if [ "$(wc -c <"$f" | tr -d ' ')" != "$sz" ] || [ "$(sha_of_file "$f" 2>/dev/null || true)" != "$sha" ]; then
        rm -f -- "$f" 2>/dev/null || true
        if [ -e "$f" ] || [ -L "$f" ]; then
          warn "a partial file tar had begun could not be removed ($(visible_text "$esc") in $(safe_str "$INFLIGHT_DEST")): it is cut short and is not the file. Remove it before you use what was restored, or restore the unit again over it."
        fi
      fi
    done
}

DAMAGED_TOTAL=0
UNITS_DONE=0
# The paths left out because a decompressor failed on this computer, and
# the units and decompressors of them (r24-delta heir-sh-1).
DECOMP_LEFT=0
DECOMP_UNITS=""
DECOMP_NAMES=""
DECOMP_UNIT_LIST=()
DECOMP_U_NAMES="" # the decompressors of the unit decomp_tally counted last

# Of this unit's damaged paths ($2), those the decompressor left out (the
# members of the slices decomp.broke names, for a whole unit; the paths
# decomp.left names, for named paths), counted apart, with the unit and the
# decompressor named.
decomp_tally() { # <whole|paths> <damaged paths>
  DECOMP_U_NAMES=""
  [ -s "$WORK/decomp.broke" ] || return 0
  local n name
  fresh_list "$WORK/decomp.paths"
  if [ "$1" = whole ]; then
    fresh_list "$WORK/decomp.numbers"
    write_held "$WORK/decomp.numbers" "the numbers of the slices the decompressor left out" cut -f1 "$WORK/decomp.broke"
    write_held "$WORK/decomp.paths" "the list of the paths the decompressor left out" members_in_slices "$U_TABLE" "$WORK/decomp.numbers"
  else
    write_held "$WORK/decomp.paths" "the list of the paths the decompressor left out" decomp_named "$U_TABLE"
  fi
  n=$(awk 'FILENAME == ARGV[1] { d[$0 ""] = 1; next } (($0 "") in d) { n++ } END { print n + 0 }' "$WORK/decomp.paths" "$2")
  [ "$n" -gt 0 ] || return 0
  DECOMP_LEFT=$((DECOMP_LEFT + n))
  DECOMP_UNIT_LIST+=("$U_NAME")
  DECOMP_UNITS="${DECOMP_UNITS:+$DECOMP_UNITS, }$(safe_str "$U_NAME")"
  while IFS=$'\t' read -r _ name _; do
    DECOMP_NAMES=$(name_added "$DECOMP_NAMES" "$name")
    DECOMP_U_NAMES=$(name_added "$DECOMP_U_NAMES" "$name")
  done <"$WORK/decomp.broke"
}

# A list of names ("a, b") with $2 added when it is not in it.
name_added() { # <list> <name>
  case ", $1, " in
  *", $2, "*) printf '%s' "$1" ;;
  *) printf '%s' "${1:+$1, }$2" ;;
  esac
}

# The paths decomp.left names (the named paths a decompressor left out) and,
# as members_in_slices counts them for a whole unit, each hard-linked name of
# the table $1 whose first name is one of them: tar cannot make it, and it was
# the decompressor that lost it (r25-delta heir-sh-2).
decomp_named() { # <table>
  awk -F'\t' '
    FILENAME == ARGV[1] { left[$0 ""] = 1; print; next }
    /^#/ { next }
    $1 == "h" && (($8 "") in left) { print $7 }
  ' "$WORK/decomp.left" "$1" | sort -u
}

# A file-table path is written under the destination only when it stays there
# and is written as volume-format-v3.md 1.5 writes one: the four checks of
# tapectl's filetable::check_member_path, in its order, on each path and on
# each hard link's target. The first row that fails one is printed as its
# words, a TAB, and the path as the table writes it; nothing is printed for a
# table whose every path passes. tesc() is 1.5's escape: a backslash, a TAB, a
# newline and a carriage return written out, and each byte that is not part
# of a well-formed UTF-8 sequence \xHH. Before them, the row: a NUL byte is in
# no name, and bash drops one from a path before it is used (..<NUL>/x would
# be ../x), so a row that holds one is refused, shown with it written \x00.
# gawk and mawk see the NUL; BusyBox awk ends the row at it, so the row it sees
# has not the eight fields every row has (volume-format-v3.md 1.6), and is
# refused for that. A row with an empty field among the first seven is refused
# too: tapectl writes none (a letter, four numbers, a hash or -, a path, the
# root .), and bash's IFS=$'\t' read takes two TABs for one, so a later reader
# would take a field for the one after it (field 8 for the path). Field 8,
# when it is not empty, is held to the path rule whatever the row's kind, as
# tapectl's own reader holds it.
AWK_TABLE_PATHS='
BEGIN { for (i = 1; i < 256; i++) ord_of[sprintf("%c", i)] = i; nul = sprintf("%c", 0) }
function nul_shown(s,    out, i) {
  out = ""
  while ((i = index(s, nul)) > 0) { out = out substr(s, 1, i - 1) "\\x00"; s = substr(s, i + 1) }
  return out s
}
function tesc(s,    out, i, n, c, b, k, need, lo, hi, j, ok) {
  out = ""
  n = length(s)
  i = 1
  while (i <= n) {
    c = substr(s, i, 1)
    b = ord_of[c]
    if (c == "\\") { out = out "\\\\"; i++; continue }
    if (c == "\t") { out = out "\\t"; i++; continue }
    if (c == "\n") { out = out "\\n"; i++; continue }
    if (c == "\r") { out = out "\\r"; i++; continue }
    if (b < 128) { out = out c; i++; continue }
    need = 0; lo = 128; hi = 191
    if (b >= 194 && b <= 223) need = 1
    else if (b == 224) { need = 2; lo = 160 }
    else if ((b >= 225 && b <= 236) || b == 238 || b == 239) need = 2
    else if (b == 237) { need = 2; hi = 159 }
    else if (b == 240) { need = 3; lo = 144 }
    else if (b >= 241 && b <= 243) need = 3
    else if (b == 244) { need = 3; hi = 143 }
    ok = (need > 0 && i + need <= n)
    for (j = 1; ok && j <= need; j++) {
      k = ord_of[substr(s, i + j, 1)]
      if (j == 1) { if (k < lo || k > hi) ok = 0 }
      else if (k < 128 || k > 191) ok = 0
    }
    if (ok) { out = out substr(s, i, need + 1); i += need + 1 }
    else { out = out sprintf("\\x%02x", b); i++ }
  }
  return out
}
function refused(p,    d, t, nd, np) {
  d = bytes(p)
  if (substr(d, 1, 1) == "/") return "it begins with /"
  if (("/" d "/") ~ /\/\.\.\//) return "it has a .. component"
  t = d; nd = gsub(/\//, "", t)
  t = p; np = gsub(/\//, "", t)
  if (nd > np) return "a / in it is written \\x2f"
  if ((index(p, "\\") > 0 || p !~ /^[ -~]*$/) && tesc(d) != p) return "it is not written as a path is written (volume-format-v3.md 1.5)"
  return ""
}
/^#/ { next }
{
  if (nul != "" && index($0, nul) > 0) { print "its row holds a NUL byte\t" nul_shown($7); exit }
  if (NF != 8) { print "its row has " NF " fields, not eight\t" $7; exit }
  for (i = 1; i <= 7; i++) if ($i == "") { print "its row\047s field " i " is empty\t" $7; exit }
  w = refused($7)
  if (w != "") { print w "\t" $7; exit }
  if ($8 != "") {
    w = refused($8)
    if (w != "") { print "its " ($1 == "h" ? "hard link\047s" : "link") " target: " w "\t" $8; exit }
  }
}
'

# The unit chosen, from its row of units.txt: its file table and its slices
# are read, and the decompressor its staging needs is found.
U_POS="" U_IDX="" U_NAME="" U_VER="" U_UUID="" U_COMP="" U_SB="" U_FT="" U_IDM="" U_NS="" U_TABLE=""
U_REFUSED=""     # the words that refuse the unit open's file table, or nothing
U_REFUSED_AWK=0  # 1 when awk failed on the table's paths: the table was not judged
U_LIST_MEMBER=0  # 1 when the unit's own root holds a .tapectl-damaged-files.txt: this run's list lies over it and names it
U_WORK_MEMBER=0  # 1 when its root holds a folder named as this script names its work directory
TABLE_REFUSED="" # the units a whole restore refused by their tables
AWK_REFUSED=""   # the units a whole restore refused because awk failed on their tables (HEIR-8)
unit_open() { # <chosen row>
  IFS='|' read -r U_POS U_IDX U_NAME U_VER _ U_UUID U_COMP U_SB U_FT U_IDM U_NS <<<"$1"
  U_TABLE=$(unit_table_path "$U_POS" "$U_FT")
  [ -f "$U_TABLE" ] || die "the envelope has no file table for unit $(safe_str "$U_NAME") at $(safe_str "$U_FT")"
  # A table with a path that would leave the destination (or is not written
  # as 1.5 writes one) is refused before anything is removed, made or linked
  # (#606 C-2): the caller says so and writes nothing of the unit.
  # An awk that fails here has judged nothing: the unit is refused, never
  # written unchecked (HEIR-8).
  local bad own="" rc=0
  U_REFUSED=""
  U_REFUSED_AWK=0
  U_LIST_MEMBER=0
  U_WORK_MEMBER=0
  # own: d and w, where the unit's root holds a file or folder with one of
  # this script's own two names (a folder archived after a restore stopped in it).
  { bad=$(awk -F'\t' "$AWK_INDEX_COMMON $AWK_TABLE_PATHS" "$U_TABLE" 2>"$WORK/awk.err") &&
    own=$(awk -F'\t' '!/^#/ && $7 ~ /^\.tapectl-(damaged-files\.txt|work\.[^\/]*)$/ { print substr($7, 10, 1) }' "$U_TABLE" 2>"$WORK/awk.err"); } || rc=$?
  if [ "$rc" != 0 ]; then
    U_REFUSED="awk could not check the paths of the file table of unit $(safe_str "$U_NAME") (it ended with status $rc: $(safe_str "$(head -n 1 "$WORK/awk.err" 2>/dev/null || true)")), so they are not known to stay inside the destination. Nothing of this unit was written. This is the awk of this computer, not the tape: put another awk (gawk, mawk or BusyBox awk) first on PATH and restore the unit again (--unit NAME --to DIR)."
    U_REFUSED_AWK=1
    return 0
  fi
  if [ -n "$bad" ]; then
    U_REFUSED="the file table of unit $(safe_str "$U_NAME") holds a path this script will not write: $(visible_text "${bad#*$'\t'}") (${bad%%$'\t'*}). The envelope is damaged; try another copy of this tape. Nothing of this unit was written."
    return 0
  fi
  case $own in *d*) U_LIST_MEMBER=1 ;; esac
  case $own in *w*) U_WORK_MEMBER=1 ;; esac
  COMP=$U_COMP
  DECOMP=""
  if [ -n "$COMP" ]; then
    DECOMP=$(decompressor_for "$COMP" || true)
    [ -n "$DECOMP" ] || die "unit $(safe_str "$U_NAME") states compression '$(safe_str "$COMP")', which this RESTORE.sh does not know (it knows gzip, xz and zstd). Use a newer tapectl or RESTORE.sh."
    command -v "$DECOMP" >/dev/null 2>&1 ||
      die "unit $(safe_str "$U_NAME") was compressed with $COMP and needs the tool '$DECOMP', which is not installed (package: $DECOMP, or xz-utils for xz). Nothing has been read from a slice."
  fi
  load_slices "$U_POS" "$U_IDX"
  [ "$NSL" -gt 0 ] || die "the manifest lists no slice for unit $(safe_str "$U_NAME")"
  # Where each slice's cut begins in the stream, for the cleanup of a member
  # a signal left partial.
  local k
  for ((k = 1; k <= NSL; k++)); do printf '%s\t%s\t%s\n' "$k" "${SL_OFF[$k]}" "${SL_SIZE[$k]}"; done >"$WORK/slices.off"
  : >"$WORK/absent.slices"
  : >"$WORK/outdrive.slices"
  : >"$WORK/outstart.slices"
  FEEDING=0
  SENT_K=()
  GAVE_UP=0
  DRIVE_HOLDS=""
  locate_here
}

# The damaged-file list of a unit's restored directory (volume-format-v3.md
# 1.7): the header, then one path a line, escaped as the index escapes.
# It is written beside the list and moved over it, so a run that ends inside
# the write leaves the list that was there: what it names is known nowhere else.
# A unit archived after a restore stopped in it holds a file of that name
# itself: the list lies over it and names it, so that the run that finishes the
# list restores it.
write_damaged_list() { # <destination> <file of paths>
  local list="$1/.tapectl-damaged-files.txt"
  rm -f -- "$list.new" 2>/dev/null || true
  {
    [ ! -d "$list" ] || { echo "Is a directory" >&2; false; } && {
      list_header && echo && cat "$2" && { [ "$U_LIST_MEMBER" = 0 ] || grep -qxF .tapectl-damaged-files.txt "$2" || echo .tapectl-damaged-files.txt; }
    } >"$list.new" && mv -f -- "$list.new" "$list"
  } 2>"$WORK/list.err" || { rm -f -- "$list.new" 2>/dev/null || true; false; } || die_dest_io "cannot write the damaged-file list $(safe_str "$list")" "$(cat "$WORK/list.err" 2>/dev/null || true)" "$1"
}

# Nothing is left on the list of $1: it goes, and the unit's own file stays.
LIST_GONE="is removed"
drop_list() { # <destination>
  if [ "$U_LIST_MEMBER" = 0 ]; then
    LIST_GONE="is removed"
    rm -f -- "$1/.tapectl-damaged-files.txt"
  else
    LIST_GONE="is finished with (the unit holds a file of that name itself, which stays)"
  fi
}

print_damaged() { # <file of paths> <count> <list path>
  if [ -n "$DEST_FULL" ]; then
    say "NOT RESTORED: $2 path(s) were not written whole, the destination being full, or failed the check. They are listed in $3:"
  elif [ "$UNSET_N" -ge "$2" ]; then
    say "NOT RESTORED WHOLE: $2 folder(s), link(s) or special file(s) may not be as the archive records them (NOT SET, above). They are listed in $3:"
  elif [ "$NOT_MADE_N" -ge "$2" ]; then
    say "NOT RESTORED: $2 path(s) were not made in the destination (NOT MADE, above). They are listed in $3:"
  else
    say "DAMAGED: $2 path(s) were left out or failed the check. They are listed in $3:"
  fi
  awk "$AWK_INDEX_COMMON"' NR <= 40 { print "  " vis($0) }' "$1"
  if [ "$2" -gt 40 ]; then say "  ... and $(($2 - 40)) more, in the list."; fi
  if [ "$U_LIST_MEMBER" = 1 ]; then
    note "the unit holds a file named .tapectl-damaged-files.txt itself. This run's list lies in its place and names it too: the run that finishes the list restores it."
  fi
}

# Who the ids were: the id map of the staging, shown and never acted on.
print_id_map() { # <envelope position> <id map name>
  local ids="$WORK/env.$1/$2"
  if [ -n "$2" ] && [ -f "$ids" ]; then
    say "Who the ids were (the stream carries owners by number; a restore never remaps them by name):"
    awk -F'\t' '/^#/ { next } { printf "  %s %s  %s\n", ($1 == "u" ? "user " : "group"), $2, ($3 == "" ? "(no name known)" : $3) }' "$ids"
  fi
}

# The first line of the damaged-file list of the unit and version open.
list_header() {
  printf '#tapectl-damaged-files\t1\tunit=%s\tuuid=%s\tversion=%s' "$U_NAME" "$U_UUID" "$U_VER"
}

# Does directory $1 hold the damaged-file list of the unit and version open?
# Another unit's list there, or another version's, is none: no command that
# goes on from it, and no repair of it, is this unit's. Nor is a list archived
# in the unit's own root, once restored there: it says nothing of this restore.
# 2 is "it could not be told", which no caller that writes or removes a list
# takes for a no.
own_list() { # <directory>
  local list="$1/.tapectl-damaged-files.txt" sha first
  [ -f "$list" ] || return 1
  first=$(head -n 1 "$list" 2>/dev/null) || return 2
  [ "$first" = "$(list_header)" ] || return 1
  sha=$(awk -F'\t' '$7 == ".tapectl-damaged-files.txt" { print $6 }' "$U_TABLE") || return 2
  [ -n "$sha" ] || return 0
  first=$(sha_of_file "$list") || return 2
  [ "$first" != "$sha" ]
}

# The same of any unit of this run, by its row of chosen.txt. In a restore of
# several, a folder of a unit this run did not choose is judged by the name.

# Does directory $1 hold the list of another restore, neither of the unit and
# version open nor a file of the unit itself? Its words are in REPLY.
other_list() { # <directory>
  local first
  first=$(head -n 1 "$1/.tapectl-damaged-files.txt" 2>/dev/null || true)
  case $first in "#tapectl-damaged-files"$'\t'*) ;; *) return 1 ;; esac
  [ "$first" != "$(list_header)" ] || return 1
  [ "$(awk -F'\t' '$7 == ".tapectl-damaged-files.txt" { print $6 }' "$U_TABLE")" != "$(sha_of_file "$1/.tapectl-damaged-files.txt")" ] || return 1
  first=${first#*$'\t'*$'\t'}
  REPLY="the damaged-file list in it is not this unit's and version's, but another restore's ($(safe_str "${first//$'\t'/, }"))"
}

has_list() { # <unit>
  local U_NAME=$1 U_UUID="" U_VER="" U_TABLE row p n v u ft dir=$TO
  [ "$EACH_OWN" = 0 ] || dir=$TO/$1
  while IFS= read -r row; do
    IFS='|' read -r p _ n v _ u _ _ ft _ <<<"$row"
    if [ "$n" = "$1" ]; then U_VER=$v U_UUID=$u U_TABLE=$(unit_table_path "$p" "$ft"); break; fi
  done <"$WORK/chosen.txt"
  if [ -n "$U_UUID" ]; then own_list "$dir"; return; fi
  case $(head -n 1 "$dir/.tapectl-damaged-files.txt" 2>/dev/null || true) in
  "#tapectl-damaged-files"$'\t'1$'\t'"unit=$1"$'\t'*) ;;
  *) return 1 ;;
  esac
}

# What a unit read in more than one run, or with some of its slices on other
# cartridges, loses (measured, T0.7 and #567): said once when it happens.
say_run_limits() {
  note "A unit read in more than one run has two limits, both measured: a folder's modification time is that of the last run that touched the folder, and a hard-linked name whose first name was not read is not made until that name is (the repair makes it once the tape that holds the first name has been read)."
}

# The slices left out because they were on another cartridge: where the rest
# of the unit is, from this tape's MANIFEST (which gives those slices no
# position here) and the index in its envelope (which names the tapes), and the
# hard-linked names whose first name is among them.
ranges_of() { # <file of slice numbers>: 1-3, 5
  sort -n -u "$1" | awk '
    { n = $1 + 0; if (have && n == last + 1) { last = n; next } if (have) printf "%s%s", (c++ ? ", " : ""), (first == last ? first : first "-" last); first = last = n; have = 1 }
    END { if (have) printf "%s%s", (c++ ? ", " : ""), (first == last ? first : first "-" last) }'
}

# What to do once the tape holding slices that were not in the drive is loaded,
# by the mode of the restore that left them out: only a whole-unit restore and a
# repair have a continuation (the same command), and a restore of several units
# refuses the directory of one that came out whole (it holds no list).
absent_remedy() {
  local d
  case $ABSENT_HOW in
  path)
    if [ "$NO_FILE_CHECK" = 0 ] && own_list "$ABSENT_DEST"; then
      repair_command "$ABSENT_DEST" || true
      printf 'give the damaged-file list to --paths-from (%s): --path has no continuation, and the same command is refused, its files are already there. The files of those slices are on the damaged-file list.' "$REPLY"
    else
      printf 'run the same command again%s with --overwrite: the named paths are restored again.' "${WITHOUT:+$WITHOUT and}"
    fi
    ;;
  repair) printf 'run the same command again: the paths of those slices are still on the damaged-file list, and the repair restores them.' ;;
  *)
    if [ "$RUN_UNITS" -gt 1 ]; then
      if qword "$TO"; then d=$REPLY; else d="DIR (the directory you gave)"; fi
      printf 'run the command again for only the units that did not come out whole, each as --unit NAME --to %s/NAME (the same command is refused for a unit that did: its directory holds no damaged-file list). The files of those slices are on the damaged-file list, and the continuation restores them.' "$d"
    else
      printf 'run the same command again: the files of those slices are on the damaged-file list, and the continuation restores them.'
    fi
    ;;
  esac
}

report_absent() { # <damaged paths file>
  [ -s "$WORK/absent.slices" ] || return 0
  local ranges nh
  # Slices the tape the run's facts describe holds, while another cartridge (or
  # none) is in the drive: they are not on a tape the heir lacks.
  if [ -s "$WORK/outdrive.slices" ]; then
    say "NOT IN THE DRIVE: slices $(ranges_of "$WORK/outdrive.slices") of $NSL of unit $(safe_str "$U_NAME") (version $U_VER) are on the tape $(safe_str "${LABEL:-the run started on}"), which is not in the drive now (another cartridge, or none, is). Nothing was read from what is in the drive. Load $(safe_str "${LABEL:-that tape}") and $(absent_remedy)"
  fi
  if [ -s "$WORK/outstart.slices" ]; then
    say "NOT IN THE DRIVE: slices $(ranges_of "$WORK/outstart.slices") of $NSL of unit $(safe_str "$U_NAME") (version $U_VER) are on the tape $(safe_str "${START_LABEL:-the run started on}"), the one this restore started on, which is not in the drive now. Nothing was read from what is in the drive. Load $(safe_str "${START_LABEL:-that tape}") and $(absent_remedy)"
  fi
  cat "$WORK/outdrive.slices" "$WORK/outstart.slices" >"$WORK/outall.slices"
  write_held "$WORK/absent.other" "the list of the slices not on this cartridge" \
    awk 'FILENAME == ARGV[1] { o[$1 + 0] = 1; next } !(($1 + 0) in o)' "$WORK/outall.slices" "$WORK/absent.slices"
  if [ -s "$WORK/absent.other" ]; then
    ranges=$(ranges_of "$WORK/absent.other")
    say "NOT ON THIS CARTRIDGE: slices $ranges of $NSL of unit $(safe_str "$U_NAME") (version $U_VER). Read from this tape's MANIFEST: it gives those slices no place on this tape, or a place after the end its seal marker states. Their files are on the damaged-file list."
    local where
    where_command "$U_NAME"
    where=$REPLY
    if holders_of; then
      say "The index in this tape's envelope names these other tapes as holding the unit, with the slices each holds:"
      print_holders "  "
      # The slices no named tape holds.
      local none
      none=$(sort -n -u "$WORK/absent.other" | U_H="$WORK/holders.txt" awk '
        BEGIN { while ((getline l < ENVIRON["U_H"]) > 0) { split(l, f, "\t"); for (i = f[2] + 0; i <= f[3] + 0; i++) held[i] = 1 } }
        { if (!(($1 + 0) in held)) printf "%s%s", (c++ ? ", " : ""), $1 }')
      if [ -n "$none" ]; then
        say "No tape the index names holds slice(s) $none (an index never names a tape written after its own tape): $where on the newest tape you hold names them."
      fi
    elif [ -f "$WORK/env.$U_POS/index/units.tsv" ]; then
      say "No tape the index in this tape's envelope names holds the slices (an index never names a tape written after its own tape): $where on the newest tape you hold names them."
    else
      say "This tape's envelope carries no index, so no tape is named: $where on the newest tape you hold may name them."
    fi
  fi
  # Hard-linked names whose first name lies in a slice not read: the first 20
  # go to a file and awk counts them all, so no pipe is cut short under
  # pipefail however many there are.
  local hp ht sl
  nh=$(ABSENT_OUT="$WORK/hardlinks.absent" awk -F'\t' '
    BEGIN { out = ENVIRON["ABSENT_OUT"] }
    FILENAME == ARGV[1] { gone[$1 + 0] = 1; next }
    FILENAME == ARGV[2] { want[$0] = 1; next }
    /^#/ { next }
    { at[$7] = $2 + 0; if ($1 == "h") { hp[++n] = $7; ht[n] = $8 } }
    END {
      printf "" > out
      for (i = 1; i <= n; i++) if ((hp[i] in want) && (ht[i] in at) && (at[ht[i]] in gone)) { if (++c <= 20) print hp[i] "\t" ht[i] "\t" at[ht[i]] > out }
      close(out)
      print c + 0
    }
  ' "$WORK/absent.slices" "$1" "$U_TABLE")
  # The file holds the first 20 the count names, as write_held holds a list.
  if is_uint "$nh" && [ "$(wc -l <"$WORK/hardlinks.absent" | tr -d ' ')" != "$((nh < 20 ? nh : 20))" ]; then
    die_io "the list of the hard-linked names whose first name was not read was cut short in the work directory" "the count is $nh"
  fi
  if is_uint "$nh" && [ "$nh" -gt 0 ]; then
    say "Hard-linked names whose first name is in a slice that was not read (restored by the repair once that tape has been read):"
    while IFS=$'\t' read -r hp ht sl; do
      say "  $(visible_text "$hp") -> first name $(visible_text "$ht"), slice $sl"
    done <"$WORK/hardlinks.absent"
    if [ "$nh" -gt 20 ]; then
      say "  and $((nh - 20)) more, each on the damaged-file list"
    fi
  fi
  say_run_limits
}

# The units a run into --to can go on with, and the command that does (item
# 363, Q110 and C's gap), after a newline, or nothing: the units whose
# directories under --to hold a damaged-file list (a unit that stopped short)
# and, with "absent" (a restore of several, refused at a unit it finished),
# the units this run chose whose directory is empty or does not exist yet (the
# units a run that stopped did not begin). --unit NAME --to TO/NAME for one,
# --unit A --unit B --to TO for several.
CHECKS="checks every file of the unit, on the list or not, and restores each that is missing or differs"
units_left() { # [absent]
  local n row names=() shown=""
  while IFS= read -r n; do
    has_list "$n" || continue
    names+=("$n")
    shown="${shown:+$shown, }$(safe_str "$n") (its directory holds a damaged-file list)"
  done < <(
    shopt -s globstar nullglob
    for f in "$TO"/**/.tapectl-damaged-files.txt; do
      n=${f#"$TO"/}
      n=${n%/.tapectl-damaged-files.txt}
      [ "$n" != ".tapectl-damaged-files.txt" ] || continue
      printf '%s\n' "$n"
    done
  )
  if [ "${1:-}" = absent ]; then
    while IFS= read -r row; do
      n=${row#*|}
      n=${n#*|}
      n=${n%%|*}
      ! unit_name_refused "$n" || continue
      [ -z "$(ls -A -- "$TO/$n" 2>/dev/null)" ] && [ ! -L "$TO/$n" ] || continue
      names+=("$n")
      shown="${shown:+$shown, }$(safe_str "$n") (not begun)"
    done <"$WORK/chosen.txt"
  fi
  [ ${#names[@]} -gt 0 ] || return 0
  local how=new
  case $shown in *"holds a damaged-file list"*) how=list ;; esac
  continue_command "$how" "${names[@]}" || true
  printf '\n       The unit(s) left to restore here: %s. To go on with them:\n       %s' "$shown" "$REPLY"
  if [ "$how" = list ] && [ "$NO_FILE_CHECK" = 1 ]; then printf '\n       It is given without --no-file-check: it %s.' "$CHECKS"; fi
}

restore_one() { # <chosen row> <destination>
  local dest=$2 table pos name ver uuid idm ns sb
  unit_open "$1"
  if [ -n "$U_REFUSED" ]; then
    warn "$U_REFUSED"
    if [ "$U_REFUSED_AWK" = 1 ]; then
      AWK_REFUSED="${AWK_REFUSED:+$AWK_REFUSED, }$(safe_str "$U_NAME")"
    else
      TABLE_REFUSED="${TABLE_REFUSED:+$TABLE_REFUSED, }$(safe_str "$U_NAME")"
    fi
    return 0
  fi
  table=$U_TABLE pos=$U_POS name=$U_NAME ver=$U_VER uuid=$U_UUID idm=$U_IDM ns=$U_NS sb=$U_SB
  if [ "$dest" != "$TO" ]; then
    open_to || true
    unseal_above "$dest"
  fi
  if ! dest_mkdir "$dest"; then
    # With --work elsewhere, --to may be one this user owns and cannot write.
    folder_above "$dest"
    if [ ! -w "$REPLY" ] || [ ! -x "$REPLY" ]; then die "cannot create $(safe_str "$dest") in $(safe_str "$REPLY"): $NOT_WRITABLE"; fi
    die "cannot create $(safe_str "$dest")"
  fi
  if own_list "$dest"; then
    continue_unit "$dest"
    return 0
  fi
  if other_list "$dest"; then
    [ "$OVERWRITE" = 1 ] || die "$(safe_str "$dest") is not empty, and $REPLY. Restore into an empty or new directory.$(units_left)"
    warn "$(safe_str "$dest"): $REPLY. --overwrite puts version $ver of unit $(safe_str "$name") over it: that list is gone, and a file only that restore held stays among this unit's."
  elif [ "$OVERWRITE" = 0 ] && { [ "$dest" = "$TO" ] && [ "$TO_HELD_LIST" = 1 ] || { [ "$dest" != "$TO" ] && [ -n "$(ls -A -- "$dest" 2>/dev/null)" ]; }; }; then
    die "$(safe_str "$dest") is not empty and holds no damaged-file list of this unit and version. A run that restored a unit whole leaves none, and neither does one that was stopped (Ctrl-C, kill), or whose tar failed under --no-file-check: its unit is then only partly restored. Restore into an empty or new directory, or give --overwrite to replace files that are there.$(units_left)"
  fi
  # Space: the unit's files, and one slice twice (the cut, and its plain form).
  local files_bytes biggest=0 k
  files_bytes=$(awk -F'\t' '!/^#/ && $1 == "f" { s += $5 } END { printf "%.0f", s }' "$table")
  for ((k = 1; k <= NSL; k++)); do
    if is_uint "${SL_SIZE[$k]}" && [ "${SL_SIZE[$k]}" -gt "$biggest" ]; then biggest=${SL_SIZE[$k]}; fi
    if is_uint "${SL_ENC[$k]}" && [ "${SL_ENC[$k]}" -gt "$biggest" ]; then biggest=${SL_ENC[$k]}; fi
  done
  check_space "unit $(safe_str "$name") needs its files, and the work directory one slice twice" "$dest" "$files_bytes" "$WORK" $((2 * biggest + BLOCK))
  ahead_disk "$dest"
  say ">>> Unit $(safe_str "$name") version $ver: $NSL slice(s), $sb bytes of stream, into $dest"
  : >"$WORK/bad.slices"
  fresh_list "$WORK/unset.paths"
  : >"$WORK/unset.paths"
  : >"$WORK/decomp.broke"
  rm -f "$WORK/fatal.flag"
  INFLIGHT_DEST=$dest
  INFLIGHT_TABLE=$table
  local resume=1 state="" tarrc partial_first
  while :; do
    rm -f "$WORK/feed.state" "$WORK/tar.rc" "$WORK/feed.cur"
    tar_open "$dest" "${SL_OFF[$resume]-}"
    feed_from "$resume" || true
    tar_close
    if [ -e "$WORK/fatal.flag" ]; then exit 1; fi
    tar_unset
    CUR=$(cat "$WORK/feed.cur" 2>/dev/null || true)
    state=$(cat "$WORK/feed.state" 2>/dev/null || echo "gone ?")
    tarrc=$(cat "$WORK/tar.rc" 2>/dev/null || echo "?")
    if [ "$tarrc" != 0 ]; then
      [ "$TAR_FED" = 0 ] || tar_status_note "$tarrc"
      dest_full_check "$dest" "$tarrc"
    fi
    case $state in
    done) break ;;
    resume*)
      # shellcheck disable=SC2086
      set -- $state
      resume=$2
      partial_first=$3
      remove_partial "$table" "$partial_first" "$dest"
      mark_bad "$partial_first" "a long file's run broke at one of its later slices"
      for ((k = partial_first + 1; k < resume; k++)); do
        if decomp_slice "$k"; then
          decomp_follows "$partial_first" "$k"
          break
        fi
      done
      if [ -s "$WORK/partial.left" ]; then
        warn "a long file's run broke at a bad slice; its partial file could not be removed ($(visible_text "$(head -n 1 "$WORK/partial.left")")): it is listed, and is not the file. Reading on with slice $resume."
      else
        note "a long file's run broke at a bad slice; its partial file was removed and the file is listed. Reading on with slice $resume."
      fi
      ;;
    gone*)
      # shellcheck disable=SC2086
      set -- $state
      if [ "$tarrc" = 0 ] && [ "${2:-}" = "$NSL" ]; then break; fi
      warn "tar stopped reading at slice ${2:-?} (tar: $(head -n 2 "$WORK/tar.err" 2>/dev/null | tr '\n' ' ')); the slices from there on were not given to it."
      for ((k = ${2:-1}; k <= NSL; k++)); do mark_bad "$k" "tar stopped reading before it${DEST_FULL:+: the destination is full}"; done
      break
      ;;
    *) break ;;
    esac
    [ -z "$DEST_FULL" ] || break
  done
  # The last run sealed what it was given: open for the lists, sealed again at
  # the unit's end (review 15 B10-1).
  unseal "$dest"
  # What was left out, and why.
  local nbad
  nbad=$(wc -l <"$WORK/bad.slices" | tr -d ' ')
  if [ "$nbad" -gt 0 ]; then
    warn "$nbad slice(s) of unit $(safe_str "$name") were left out; their files are listed as damaged:"
    awk -F'|' '{ printf "         slice %s: %s\n", $1, $2 }' "$WORK/bad.slices" >&2
  fi
  fresh_list "$WORK/left.out"
  fresh_list "$WORK/bad.numbers"
  cut -d'|' -f1 "$WORK/bad.slices" >"$WORK/bad.numbers" || die_io "could not write the numbers of the slices left out" "$WORK/bad.numbers"
  write_held "$WORK/left.out" "the list of the paths in the slices left out" members_in_slices "$table"
  : >"$WORK/failed.paths"
  NOT_MADE_N=0
  if [ "$NO_FILE_CHECK" = 0 ]; then
    file_check "$table" "$dest" "$WORK/failed.paths"
    if [ "$CHECK_ROWS" -eq 0 ]; then
      say "File check: the unit's table lists no regular file, so none was checked."
    elif [ "$CHECK_FAILED" -eq 0 ]; then
      say "File check: all $CHECK_ROWS regular file(s) match the sha256 in the unit's file table."
    else
      say "File check: $CHECK_FAILED of $CHECK_ROWS regular file(s) are missing or differ from the file table."
    fi
    not_set "$WORK/failed.paths" "$dest"
    others_missing "$table" "$dest" "$WORK/other.missing"
    not_made "$WORK/other.missing" "$WORK/left.out" "$WORK/failed.paths" "$dest"
  else
    note "--no-file-check: the restored files were not checked against the file table."
    not_set "$WORK/failed.paths" "$dest"
  fi
  INFLIGHT_TABLE=""
  sort -u "$WORK/left.out" "$WORK/failed.paths" >"$WORK/damaged.paths"
  local ndam
  ndam=$(wc -l <"$WORK/damaged.paths" | tr -d ' ')
  local list="$dest/.tapectl-damaged-files.txt"
  if [ "$ndam" -gt 0 ]; then
    write_damaged_list "$dest" "$WORK/damaged.paths"
    print_damaged "$WORK/damaged.paths" "$ndam" "$list"
    DAMAGED_TOTAL=$((DAMAGED_TOTAL + ndam))
    decomp_tally whole "$WORK/damaged.paths"
    ABSENT_HOW=fresh ABSENT_DEST=$dest
    report_absent "$WORK/damaged.paths"
  else
    drop_list "$dest"
    if [ "$NO_FILE_CHECK" = 0 ]; then DEST_FULL=""; fi
  fi
  if [ "$U_WORK_MEMBER" = 1 ]; then
    note "the unit holds a folder of its own named .tapectl-work.*, as this script names its work directory. A later run of this script straight into $dest may take it for the work directory of a run that was killed, and remove it (it says so when it does): give it another name before such a run."
  fi
  reseal
  print_id_map "$pos" "$idm"
  UNITS_DONE=$((UNITS_DONE + 1))
}

# The folders, links and special files of table $1 that are not in $2, as
# their escaped paths, to $3. The per-file check hashes regular files alone;
# these are judged by being there (HEIR-10: a file system that holds no
# symbolic link drops one without a word from the check), a link by being a
# link (a tar that was killed leaves an empty file for some, tar_unset), a FIFO
# or a device by being one itself, not a link to one.
others_missing() { # <table> <destination> <out> [named: the rows are the named paths']
  local esc kind there rows=0
  if [ "${4:-}" = named ]; then
    write_held "$WORK/other.rows" "the list of the folders, links and special files named" \
      awk -F'\t' '$1 !~ /^[fh]$/ { print $1 "\t" $7 }' "$1"
  else
    write_held "$WORK/other.rows" "the list of the unit's folders, links and special files" \
      awk -F'\t' '!/^#/ && $1 != "f" && $1 != "h" { print $1 "\t" $7 }' "$1"
  fi
  fresh_list "$3"
  : >"$3" || die_io "could not write the list of the folders, links and special files not made" "$3"
  while IFS=$'\t' read -r kind esc; do
    rows=$((rows + 1))
    unesc "$esc"
    there=1
    case $kind in
    l) [ -L "$2/$REPLY" ] || there=0 ;;
    p) [ -p "$2/$REPLY" ] && [ ! -L "$2/$REPLY" ] || there=0 ;;
    c) [ -c "$2/$REPLY" ] && [ ! -L "$2/$REPLY" ] || there=0 ;;
    b) [ -b "$2/$REPLY" ] && [ ! -L "$2/$REPLY" ] || there=0 ;;
    *) [ -e "$2/$REPLY" ] || [ -L "$2/$REPLY" ] || there=0 ;;
    esac
    if [ "$there" = 0 ]; then
      printf '%s\n' "$esc" >>"$3" || die_io "could not write the list of the folders, links and special files not made" "$3"
    fi
  done <"$WORK/other.rows"
  rows_read "$rows" "$WORK/other.rows" "the list of the folders, links and special files"
}

# Of the paths in $1 (others_missing's), those not in $2 (the paths of slices
# left out, or not on this tape), nor among those a killed tar did not finish
# (not_set), were read whole and tar did not make them:
# said as NOT MADE, never as damage on the tape, and added to $3 (the paths
# that fail the check). With the destination full they are its doing, and
# said as that.
not_made() { # <others missing> <paths not read> <failed paths> <destination>
  local n
  fresh_list "$WORK/notmade.paths"
  write_held "$WORK/notmade.paths" "the list of the folders, links and special files not made" \
    awk 'FILENAME == ARGV[1] || FILENAME == ARGV[2] { left[$0 ""] = 1; next } !(($0 "") in left)' "$2" "$WORK/notset.paths" "$1"
  cat "$1" >>"$3" || die_io "the per-file check could not write its list of the files that fail it" "$3"
  [ -z "$DEST_FULL" ] || return 0
  n=$(wc -l <"$WORK/notmade.paths" | tr -d ' ')
  [ "$n" -gt 0 ] || return 0
  NOT_MADE_N=$n
  NOT_MADE_TOTAL=$((NOT_MADE_TOTAL + n))
  say "NOT MADE: $n folder(s), link(s) or special file(s) were read whole from the tape, but tar did not make them in $(safe_str "$4") (see tar's words above: a file system that holds no symbolic link, a device file, which only root can make, or a folder that stands where one of them belongs):"
  awk "$AWK_INDEX_COMMON"' NR <= 10 { print "  " vis($0) }' "$WORK/notmade.paths"
  if [ "$n" -gt 10 ]; then say "  ... and $((n - 10)) more, in the damaged-file list."; fi
  if [ ${#PATHS[@]} -gt 0 ]; then
    say "  A second name of a symbolic link cannot be made alone while its first name is not here: tar's words name the first, so give that with --path too."
  fi
}

# The folders, links and special files tar was given and killed before it
# finished (unset.paths), but for
# those listed already ($WORK/left.out, and $1): said as NOT SET, never as
# damage on the tape, and added to $1 (the paths that fail the check), so that
# they are on the damaged-file list and the run is not complete.
not_set() { # <failed paths> <destination>
  UNSET_N=0
  fresh_list "$WORK/notset.paths"
  : >"$WORK/notset.paths"
  [ -s "$WORK/unset.paths" ] || return 0
  sort -u "$WORK/left.out" "$1" >"$WORK/listed.already" || die_io "could not write the list of the paths left out" "$WORK/listed.already"
  write_held "$WORK/notset.paths" "the list of the folders, links and special files tar did not finish" \
    awk 'FILENAME == ARGV[1] { no[$0 ""] = 1; next } !(($0 "") in no)' "$WORK/listed.already" "$WORK/unset.paths"
  UNSET_N=$(wc -l <"$WORK/notset.paths" | tr -d ' ')
  [ "$UNSET_N" -gt 0 ] || return 0
  cat "$WORK/notset.paths" >>"$1" || die_io "could not write the list of the folders, links and special files tar did not finish" "$1"
  UNSET_TOTAL=$((UNSET_TOTAL + UNSET_N))
  UNSET_UNIT_LIST+=("$U_NAME")
  say "NOT SET: tar was killed before it finished $UNSET_N folder(s), link(s) or special file(s) in $(safe_str "$2") (as it ends it gives each folder its mode, owner and time, and makes the links whose target begins with / or holds ..):"
  awk "$AWK_INDEX_COMMON"' NR <= 10 { print "  " vis($0) }' "$WORK/notset.paths"
  if [ "$UNSET_N" -gt 10 ]; then say "  ... and $((UNSET_N - 10)) more, in the damaged-file list."; fi
}

# A destination that holds the damaged-file list of this unit and version is an
# earlier run's: this run adds to it. Only the rows this tape holds whole that
# do not already pass their sha256 are restored (the members are fed one by
# one, by their offsets, as a path restore feeds them), so a file that passes
# is never rewritten, and the list follows the merge rule of the repair.
continue_unit() { # <destination>
  local dest=$1 asked="restored again (the cartridge a file needs is asked for, as the repair asks)" how
  # An earlier run's tar sealed what it was given (review 15 B10-1).
  unseal "$dest"
  how="Only the files that do not already pass the table's sha256 are ${asked/ again/}; a file that passes is left alone."
  if [ "$NO_FILE_CHECK" = 1 ]; then how="With --no-file-check nothing says which files are whole, so every file the list names is $asked."; fi
  note "$(safe_str "$dest") holds the damaged-file list of an earlier run of unit $(safe_str "$U_NAME") version $U_VER: this run adds to it. $how"
  : >"$WORK/failed.paths"
  NOT_MADE_N=0
  if [ "$NO_FILE_CHECK" = 0 ]; then file_check "$U_TABLE" "$dest" "$WORK/failed.paths"; fi
  # A folder, a link or a special file is wanted when it is not there; one the
  # list names is wanted though it is there: being there says nothing of the
  # mode, owner and time a folder was to be given (tar_unset), nor of which
  # version a link is. Without the check nothing says which files pass, so
  # each the list names is fed again too, and what this run does not read stays
  # on the list (#574).
  others_missing "$U_TABLE" "$dest" "$WORK/other.missing"
  fresh_list "$WORK/listed.others"
  write_held "$WORK/listed.others" "the list of the paths of the unit the damaged-file list names" \
    awk -F'\t' -v all="$NO_FILE_CHECK" 'FILENAME == ARGV[1] { if (FNR > 1) on[$0 ""] = 1; next } (all + 0 || $1 ~ /^[dlpcb]$/) && (($7 "") in on) { print $7 }' "$dest/.tapectl-damaged-files.txt" "$U_TABLE"
  sort -u "$WORK/failed.paths" "$WORK/other.missing" "$WORK/listed.others" >"$WORK/want.paths"
  # With the check on, every listed file that passes it is whole whether or not this run fed it: it leaves the list.
  : >"$WORK/passes.paths"
  if [ "$NO_FILE_CHECK" = 0 ]; then
    # grep ends 1 when the list names no path, and that alone is let through.
    fresh_list "$WORK/listed.paths"
    sed -n '2,$p' "$dest/.tapectl-damaged-files.txt" | { grep -v '^$' || [ "$?" -eq 1 ]; } | sort -u >"$WORK/listed.paths" ||
      die_io "could not write the list of the paths the damaged-file list names" "$WORK/listed.paths"
    write_held "$WORK/passes.paths" "the list of the listed paths that pass" \
      awk 'FILENAME == ARGV[1] { no[$0 ""] = 1; next } !(($0 "") in no)' "$WORK/want.paths" "$WORK/listed.paths"
  fi
  if [ ! -s "$WORK/want.paths" ] && [ "$NO_FILE_CHECK" = 1 ]; then
    note "--no-file-check: the restored files were not checked against the file table, and the damaged-file list in $dest names no path to restore: it is kept."
    count_listed "$dest/.tapectl-damaged-files.txt"
    DAMAGED_TOTAL=$((DAMAGED_TOTAL + LIST_LEFT))
    reseal
    print_id_map "$U_POS" "$U_IDM"
    UNITS_DONE=$((UNITS_DONE + 1))
    return 0
  fi
  if [ ! -s "$WORK/want.paths" ]; then
    drop_list "$dest"
    say "File check: every file the unit's table lists is here and passes; the damaged-file list in $dest $LIST_GONE: nothing is left to restore."
    reseal
    print_id_map "$U_POS" "$U_IDM"
    UNITS_DONE=$((UNITS_DONE + 1))
    return 0
  fi
  # Members are cut from a slice with tail, as a path restore cuts them:
  # checked before a slice is read (item 359, Q96).
  command -v tail >/dev/null 2>&1 || die "missing required tool(s): tail"
  say_run_limits
  restore_listed "$dest" continue
}

# ---- named paths and the one repair (volume-format-v3.md 7.2 "One file", 1.7) ----

# The wanted members, in stream order: what to cut from which slices.
M_START=() M_END=() M_SLICE=() M_LAST=() M_PATH=()
NM=0
ABSENT_LEFT=0 # the members left out because a slice is not on the cartridge

# Load the rows of $1 (table rows, stream order) as the members to feed, each
# with the slice it begins in and the slice its last byte is in. A member whose
# slices are not all on this tape is fed too: the cartridge is asked for.
load_members() { # <rows file>
  local slice start end path last
  M_START=() M_END=() M_SLICE=() M_LAST=() M_PATH=()
  NM=0
  while IFS=$'\t' read -r _ slice start end _ _ path _; do
    is_uint "$slice" && is_uint "$start" && is_uint "$end" || die "the file table of unit $(safe_str "$U_NAME") has a row with a number that is not one (path $(safe_str "$path"))"
    slice=$((10#$slice)) start=$((10#$start)) end=$((10#$end))
    if [ "$slice" -lt 1 ] || [ "$slice" -gt "$NSL" ] || [ "$start" -lt "${SL_OFF[$slice]}" ] ||
      [ "$start" -ge $((SL_OFF[$slice] + SL_SIZE[$slice])) ] || [ "$end" -le "$start" ]; then
      die "the file table and the manifest of unit $(safe_str "$U_NAME") disagree about $(safe_str "$path"): it begins at byte $start in slice $slice. The envelope is damaged; try another copy of this tape."
    fi
    last=$slice
    while [ $((SL_OFF[last] + SL_SIZE[last])) -lt "$end" ]; do
      [ "$last" -lt "$NSL" ] || die "the file table of unit $(safe_str "$U_NAME") puts $(safe_str "$path") past the last slice. The envelope is damaged; try another copy of this tape."
      last=$((last + 1))
    done
    NM=$((NM + 1))
    M_START[$NM]=$start
    M_END[$NM]=$end
    M_SLICE[$NM]=$slice
    M_LAST[$NM]=$last
    M_PATH[$NM]=$path
  done <"$1"
  rows_read "$NM" "$1" "the list of the rows to feed"
}

# The slice a member's part is cut from, prepared and still in slice.plain.
HAVE_SLICE=""
HAVE_RC=1
need_slice() { # <slice number> <member>: 0 when its plain cut is in slice.plain
  local k=$1
  if [ "$HAVE_SLICE" = "$k" ]; then return "$HAVE_RC"; fi
  rm -f "$WORK/slice.plain"
  HAVE_SLICE=$k
  HAVE_RC=1
  # A slice found bad by an earlier tar run is not read again.
  if awk -F'|' -v k="$k" '($1 + 0) == (k + 0) { f = 1 } END { exit f ? 0 : 1 }' "$WORK/bad.slices"; then
    return 1
  fi
  next_wanted "$k" "$2"
  if prepare_slice "$k"; then HAVE_RC=0; fi
  return "$HAVE_RC"
}

# NEXT_WANT: the slice need_slice is asked for after slice $1, member $2 being
# fed, when $1 is good: the next slice of that member, or the first slice
# after $1 of the next member that reaches past it (the members are in stream
# order; those that end in $1 are cut from it as it is).
next_wanted() { # <slice> <member>
  local k=$1 j=$2
  NEXT_WANT=""
  while [ "$j" -le "$NM" ]; do
    if [ "${M_LAST[$j]}" -gt "$k" ]; then
      if [ "${M_SLICE[$j]}" -gt "$k" ]; then NEXT_WANT=${M_SLICE[$j]}; else NEXT_WANT=$((k + 1)); fi
      return 0
    fi
    j=$((j + 1))
  done
}

# Give tar the part of member $1 that lies in slice $2: bytes [from, to) of
# the stream, cut from the slice's plain file by offset, as a pipeline of its
# own (head stops tail: only_unread). Returns non-zero when tar stopped reading.
emit_part() { # <member> <slice>
  local j=$1 k=$2 off from to rc=0 said st
  off=${SL_OFF[$k]}
  from=${M_START[$j]}
  to=${M_END[$j]}
  [ "$from" -ge "$off" ] || from=$off
  [ "$to" -le $((off + SL_SIZE[k])) ] || to=$((off + SL_SIZE[k]))
  SENT_K[$k]=1
  TAR_FED=1
  said=$({
    tail -c +$((from - off + 1)) "$WORK/slice.plain" | head -c $((to - from)) >&4
    echo "@${PIPESTATUS[*]}"
  } 2>&1) || true
  st=${said##*@}
  rc=${st#* }
  if [ "$rc" = 0 ]; then
    only_unread "${st% *}" "${said%@*}"
    FED_TO=$to
  fi
  return "${rc:-1}"
}

mark_left() { # <member>
  add_line "$WORK/left.out" "${M_PATH[$1]}" "the paths left out"
}

# Feed the wanted members from member $1 on, in stream order, to our standard
# output (the left of the pipe into tar). Each member is cut from its slice or
# slices by its offsets and given whole, never named to tar. A member in a long
# member's run is fed piece by piece, each piece checked first. When its first
# slice is bad the member never begins and the next one is fed; when a later
# piece is bad nothing more is fed, so tar's input ends and that run ends: the
# partial file is removed by the caller, the member is listed, and the next run
# starts at the next member.
feed_members() { # <member number>
  local j=$1 a b k
  HAVE_SLICE=""
  HAVE_RC=1
  while [ "$j" -le "$NM" ]; do
    a=${M_SLICE[$j]}
    b=${M_LAST[$j]}
    for ((k = a; k <= b; k++)); do
      if ! need_slice "$k" "$j"; then
        mark_left "$j"
        if decomp_slice "$k"; then add_line "$WORK/decomp.left" "${M_PATH[$j]}" "the paths the decompressor left out"; fi
        if grep -x "$k" "$WORK/absent.slices" >/dev/null 2>&1; then ABSENT_LEFT=$((ABSENT_LEFT + 1)); fi
        if [ "$k" -gt "$a" ]; then
          feed_end "resume $((j + 1)) $j"
          return 0
        fi
        break
      fi
      if ! emit_part "$j" "$k"; then
        feed_end "gone $j"
        return 0
      fi
    done
    j=$((j + 1))
  done
  feed_end "done"
}

# $1 is the wanted paths (escaped, one a line, sorted) and $2 the unit's table.
# Writes $WORK/wanted.rows (the table rows of those paths, plus the first name
# of each hard link among them, in stream order), $WORK/brought.paths (the
# paths brought only as a hard link's first name) and $WORK/missing.paths (the
# wanted paths the table does not have). With count=1 it writes nothing and
# prints the lines each of the three should hold, for write_held's rule.
resolve_paths() { # <wanted paths file> <table> [count=1]
  ROWS_OUT="$WORK/wanted.rows" BROUGHT_OUT="$WORK/brought.paths" MISSING_OUT="$WORK/missing.paths" awk -F'\t' -v "${3:-count=0}" '
    BEGIN { rows = ENVIRON["ROWS_OUT"]; brought = ENVIRON["BROUGHT_OUT"]; missing = ENVIRON["MISSING_OUT"] }
    FILENAME == ARGV[1] { want[$0 ""] = 1; next }
    /^#/ { next }
    { n++; line[n] = $0; path[n] = $7 ""; kind[n] = $1; target[n] = $8 ""; at[$7 ""] = n }
    END {
      for (i = 1; i <= n; i++) if (path[i] in want) { take[i] = 1; found[path[i]] = 1 }
      for (i = 1; i <= n; i++) if (take[i] == 1 && kind[i] == "h" && (target[i] in at) && !take[at[target[i]]]) take[at[target[i]]] = 2
      if (count) {
        for (i = 1; i <= n; i++) if (take[i]) { r++; if (take[i] == 2) b++ }
        for (w in want) if (!(w in found)) m++
        print r + 0, b + 0, m + 0
        exit
      }
      for (i = 1; i <= n; i++) if (take[i]) { print line[i] > rows; if (take[i] == 2) print path[i] > brought }
      for (w in want) if (!(w in found)) print w > missing
      close(rows); close(brought); close(missing)
    }
  ' "$1" "$2"
}

# The paths of list.old that stay on the list, the run asked for $1.
keep_paths() { # <requested and brought paths file>
  if [ "$NO_FILE_CHECK" = 1 ]; then
    # Nothing is checked, so no path is known to be whole: none leaves the
    # list. A run with the check (or the repair) removes each that passes.
    cat "$WORK/list.old" && if [ "$ADD_ASKED" = 1 ]; then cat "$1"; fi
  else
    awk 'FILENAME == ARGV[1] { drop[$0 ""] = 1; next } !(($0 "") in drop)' "$1" "$WORK/list.old"
  fi
}
# What the damaged-file list of this unit names is read before tar runs
# (list.old): tar may write the unit's own file of that name over the list. The
# folders this run is about to give tar go on the list first: tar makes each at
# 0700 and sets it only as it ends, and a run that goes on from the list must
# find them there though this one is killed whole, or the power fails. The merge
# at its end takes them off.
list_ahead() { # <destination>
  local list="$1/.tapectl-damaged-files.txt"
  fresh_list "$WORK/ahead.folders"
  : >"$WORK/ahead.folders"
  fresh_list "$WORK/list.old"
  : >"$WORK/list.old"
  LIST_EXISTED=0
  own_list "$1" || {
    [ "$?" -eq 1 ] || die_io "could not read the damaged-file list" "$list"
    return 0
  }
  LIST_EXISTED=1
  write_held "$WORK/list.old" "the list of the paths the damaged-file list names" listed_lines "$list"
  write_held "$WORK/ahead.folders" "the list of the folders to give tar" \
    awk -F'\t' 'FILENAME == ARGV[1] { on[$0 ""] = 1; next } $1 == "d" && !(($7 "") in on) { print $7 }' "$list" "$WORK/wanted.rows"
  if [ -s "$WORK/ahead.folders" ]; then
    sort -u "$WORK/list.old" "$WORK/ahead.folders" >"$WORK/list.new" || die_io "could not write the damaged-file list with the folders to give tar" "$WORK/list.new"
    unseal "$1"
    write_damaged_list "$1" "$WORK/list.new"
  fi
}
# Merge this run into the destination's damaged-file list. The list keeps what
# an earlier restore of THIS unit and version left damaged, less the paths this
# run was asked for (whole now, or still damaged: the latter are in
# damaged.paths), plus what is still damaged. Another unit's list, or a file of
# that name that is the unit's own, is never touched where no list of this unit
# was (returns 2). The list is removed when nothing is left.
LIST_LEFT=0
LIST_EXISTED=0 # 1 when the destination held this unit's list before the run
ADD_ASKED=0    # 1 for a repair under --no-file-check: what it asked for was not checked, so it goes on the list
merge_damaged_list() { # <destination> <requested and brought paths file>
  local list="$1/.tapectl-damaged-files.txt"
  # set -e is off here (the caller reads the 2): each list is made anew and
  # checked, never one the unit before left (fresh_list).
  fresh_list "$WORK/list.kept"
  fresh_list "$WORK/list.new"
  if [ "$LIST_EXISTED" = 0 ] && [ -f "$list" ]; then
    note "$list is the damaged-file list of another unit or version, or a file of the unit itself, and is left alone; this run's damaged paths are only printed."
    return 2
  fi
  write_held "$WORK/list.kept" "the list of the paths the damaged-file list keeps" keep_paths "$2"
  sort -u "$WORK/list.kept" "$WORK/damaged.paths" >"$WORK/list.new" ||
    die_io "could not write the merged damaged-file list" "$WORK/list.new"
  if [ -s "$WORK/list.new" ]; then
    write_damaged_list "$1" "$WORK/list.new"
    count_listed "$list"
  else
    drop_list "$1"
    LIST_LEFT=0
  fi
}

# restore_paths into $1, which may hold this unit's list where the unit's own
# file of that name belongs: that file is given to tar last, when the list
# names nothing else, so a run killed before that leaves the list whole.
restore_listed() { # <destination> <how>
  local own=.tapectl-damaged-files.txt named=0 d0=$DAMAGED_TOTAL ours=1
  if [ "$U_LIST_MEMBER" = 1 ]; then
    ours=0
    own_list "$1" || ours=$?
    [ "$ours" -le 1 ] || die_io "could not read the damaged-file list" "$1/$own"
  fi
  if [ "$ours" = 1 ]; then
    restore_paths "$@"
    return
  fi
  # grep ends 1 when it finds none, and that alone passes.
  if grep -xF "$own" "$WORK/want.paths" >/dev/null; then named=1; elif [ "$?" -ne 1 ]; then
    die_io "could not read the list of the named paths" "$WORK/want.paths"
  fi
  count_listed "$1/$own"
  if grep -vxF "$own" "$WORK/want.paths" >"$WORK/want.rest"; then
    mv -f -- "$WORK/want.rest" "$WORK/want.paths"
    restore_paths "$@"
    UNITS_DONE=$((UNITS_DONE - 1))
    U_IDM="" # shown once
  elif [ "$?" -ne 1 ]; then
    die_io "could not write the list of the named paths" "$WORK/want.rest"
  fi
  if [ "$LIST_LEFT" -le 1 ]; then
    printf '%s\n' "$own" >"$WORK/want.paths"
    restore_paths "$@"
    return
  fi
  UNITS_DONE=$((UNITS_DONE + 1))
  if [ "$named" = 1 ] && [ "$DAMAGED_TOTAL" = "$d0" ]; then DAMAGED_TOTAL=$((d0 + 1)); fi
}

# A hard-linked name whose member was not read (its slices are on a cartridge
# not given) but whose first name is here: the name is made from the first
# name. A hard link has no data of its own, so nothing is lost by it; the
# per-file check that follows judges the result.
make_links() { # <destination>
  local dest=$1 kind p t pe te
  : >"$WORK/linked.paths"
  [ -s "$WORK/wanted.rows" ] || return 0
  while IFS=$'\t' read -r kind _ _ _ _ _ p t; do
    [ "$kind" = h ] || continue
    pe=$p te=$t
    unesc "$p"
    p=$REPLY
    unesc "$t"
    t=$REPLY
    if [ -e "$dest/$p" ] || [ -L "$dest/$p" ] || [ ! -f "$dest/$t" ]; then continue; fi
    dest_mkdir "$(dirname -- "$dest/$p")" 2>/dev/null || continue
    if ln -- "$dest/$t" "$dest/$p" 2>/dev/null; then
      note "made the hard-linked name $(visible_text "$pe") from its first name $(visible_text "$te") (its own member was not read)."
      printf '%s\n' "$pe" >>"$WORK/linked.paths"
    fi
  done <"$WORK/wanted.rows"
}

# Restore the paths of $WORK/want.paths from the unit open (unit_open) into
# $1, by the file table; $2 is "repair" for --paths-from, "path" for --path.
restore_paths() { # <destination> <how>
  local dest=$1 how=$2 npaths nm k p files_bytes biggest=0 ndam
  dest_mkdir "$dest" || die "cannot create $(safe_str "$dest")"
  # A path holding a raw control byte is printed with it written \xHH
  # (--list, --find): that printed form names the table's own text. Every other
  # path is matched as it is given.
  write_held "$WORK/want.canon" "the list of the named paths" awk -F'\t' "$AWK_INDEX_COMMON"'
    FILENAME == ARGV[1] { if (!/^#/ && $7 ~ /[[:cntrl:]]/) canon[vis($7)] = $7; next }
    { print ((($0 "") in canon) ? canon[$0 ""] : $0) }
  ' "$U_TABLE" "$WORK/want.paths"
  sort -u "$WORK/want.canon" >"$WORK/want.sorted"
  npaths=$(wc -l <"$WORK/want.sorted" | tr -d ' ')
  : >"$WORK/wanted.rows"
  : >"$WORK/brought.paths"
  : >"$WORK/missing.paths"
  resolve_paths "$WORK/want.sorted" "$U_TABLE" || die_io "could not write the lists of the named paths" "the awk ended with status $?"
  # The three lists held to their counts, as write_held holds one.
  local counts held
  counts=$(resolve_paths "$WORK/want.sorted" "$U_TABLE" count=1) ||
    die_io "could not count what belongs in the lists of the named paths" "the count ended with status $?"
  held="$(wc -l <"$WORK/wanted.rows" | tr -d ' ') $(wc -l <"$WORK/brought.paths" | tr -d ' ') $(wc -l <"$WORK/missing.paths" | tr -d ' ')" ||
    die_io "could not read back the lists of the named paths" "$WORK"
  [ "$held" = "$counts" ] ||
    die_io "the lists of the named paths were cut short in the work directory" "rows, brought and missing hold $held whole line(s) where the count is $counts"
  if [ -s "$WORK/missing.paths" ]; then
    echo "FATAL: $(wc -l <"$WORK/missing.paths" | tr -d ' ') path(s) are not in the file table of unit $(safe_str "$U_NAME") version $U_VER on this tape (a path is written as '$0 --list' shows it, relative to the unit's root):" >&2
    sort "$WORK/missing.paths" | awk 'NR <= 10' | while IFS= read -r p; do printf '         %s\n' "$(safe_str "$p")" >&2; done
    echo "       Nothing has been read from a slice and nothing was changed.$(maybe_own)" >&2
    exit 1
  fi
  local seen=0
  if [ "$how" = path ] && [ "$OVERWRITE" = 0 ]; then
    while IFS= read -r p; do
      seen=$((seen + 1))
      unesc "$p"
      if [ -e "$dest/$REPLY" ] || [ -L "$dest/$REPLY" ]; then
        WANT_PATH="$p" awk -F'\t' '($7 "") == (ENVIRON["WANT_PATH"] "") && $1 == "d" { f = 1 } END { exit f ? 0 : 1 }' "$U_TABLE" ||
          die "$(visible_text "$p") is already in $(safe_str "$dest"). Give --overwrite to replace the named files (nothing has been read from a slice)."
      fi
    done <"$WORK/want.sorted"
    rows_read "$seen" "$WORK/want.sorted" "the list of the named paths"
  fi
  # A hard-linked name brings the first name of its file, which is restored
  # first and replaces what is there. Without --overwrite a first name that is
  # here and is not the file the table holds is refused (item 359, Q95). It is
  # hashed here, with the file check or without it. One that is the file is
  # not fed again (item 360, Q102): tar would unlink it to write it anew, and
  # a later slice of it that failed its hash would leave it removed.
  : >"$WORK/skip.paths"
  if [ "$how" = path ] && [ "$OVERWRITE" = 0 ] && [ -s "$WORK/brought.paths" ]; then
    local bk bsz bsha
    fresh_list "$WORK/brought.rows"
    write_held "$WORK/brought.rows" "the list of the first names brought" \
      awk -F'\t' 'FILENAME == ARGV[1] { b[$0 ""] = 1; next } (($7 "") in b) { print $1 "\t" $5 "\t" $6 "\t" $7 }' "$WORK/brought.paths" "$WORK/wanted.rows"
    seen=0
    while IFS=$'\t' read -r bk bsz bsha p; do
      seen=$((seen + 1))
      unesc "$p"
      [ -e "$dest/$REPLY" ] || [ -L "$dest/$REPLY" ] || continue
      if [ "$bk" != f ] || [ -L "$dest/$REPLY" ] || [ ! -f "$dest/$REPLY" ] ||
        [ "$(wc -c <"$dest/$REPLY" | tr -d ' ')" != "$bsz" ] ||
        [ "$(sha_of_file "$dest/$REPLY" 2>/dev/null || true)" != "$bsha" ]; then
        die "$(visible_text "$p") is already in $(safe_str "$dest") and is not the file the table holds: it is the first name of a hard-linked path named, which is restored first and would replace it. Give --overwrite to replace it (nothing has been read from a slice)."
      fi
      printf '%s\n' "$p" >>"$WORK/skip.paths"
    done <"$WORK/brought.rows"
    rows_read "$seen" "$WORK/brought.rows" "the list of the first names brought"
  fi
  # A folder names its own entry only: its mode, owner and times, nothing under it.
  nm=$(awk -F'\t' 'FILENAME == ARGV[1] { want[$0 ""] = 1; next } /^#/ { next } $1 == "d" && (($7 "") in want) { n++ } END { print n + 0 }' "$WORK/want.sorted" "$U_TABLE")
  if [ "$nm" -gt 0 ]; then
    note "$nm of the paths is a folder: a folder names only its own entry (its mode, owner and times), never what lies under it. Name each file under it to restore those."
  fi
  if [ "$how" = continue ] && [ -s "$WORK/brought.paths" ]; then
    # A first name that is already here and passes is not fed again.
    while IFS= read -r p; do
      unesc "$p"
      if [ -f "$dest/$REPLY" ]; then printf '%s\n' "$p" >>"$WORK/skip.paths"; fi
    done <"$WORK/brought.paths"
  fi
  if [ -s "$WORK/skip.paths" ]; then
    write_held "$WORK/wanted.rows.new" "the list of the rows to feed" \
      awk -F'\t' 'FILENAME == ARGV[1] { skip[$0] = 1; next } !(($7 "") in skip)' "$WORK/skip.paths" "$WORK/wanted.rows"
    mv "$WORK/wanted.rows.new" "$WORK/wanted.rows"
  fi
  load_members "$WORK/wanted.rows"
  files_bytes=$(awk -F'\t' '$1 == "f" { s += $5 } END { printf "%.0f", s }' "$WORK/wanted.rows")
  for ((k = 1; k <= NSL; k++)); do
    if is_uint "${SL_SIZE[$k]}" && [ "${SL_SIZE[$k]}" -gt "$biggest" ]; then biggest=${SL_SIZE[$k]}; fi
    if is_uint "${SL_ENC[$k]}" && [ "${SL_ENC[$k]}" -gt "$biggest" ]; then biggest=${SL_ENC[$k]}; fi
  done
  check_space "the named paths of unit $(safe_str "$U_NAME") need their files, and the work directory one slice twice" "$dest" "$files_bytes" "$WORK" $((2 * biggest + BLOCK))
  ahead_disk "$dest"
  say ">>> Unit $(safe_str "$U_NAME") version $U_VER: $npaths path(s) by the file table, into $dest"
  if [ -s "$WORK/brought.paths" ]; then
    note "$(wc -l <"$WORK/brought.paths" | tr -d ' ') hard link(s) among them are made from the first name of the file, which is restored first and is checked too."
  fi
  : >"$WORK/bad.slices"
  fresh_list "$WORK/unset.paths"
  : >"$WORK/unset.paths"
  : >"$WORK/left.out"
  : >"$WORK/decomp.broke"
  : >"$WORK/decomp.left"
  ABSENT_LEFT=0
  rm -f "$WORK/fatal.flag"
  INFLIGHT_DEST=$dest
  list_ahead "$dest"
  # Only the rows asked for (and the first names they bring): a file of the
  # unit the run was not asked for is never the scrub's (item 359, Q93).
  INFLIGHT_TABLE="$WORK/wanted.rows"
  local resume=1 state="" tarrc
  while [ "$resume" -le "$NM" ]; do
    rm -f "$WORK/feed.state" "$WORK/tar.rc" "$WORK/feed.cur"
    tar_open "$dest" "${M_START[$resume]}"
    feed_members "$resume" || true
    tar_close
    if [ -e "$WORK/fatal.flag" ]; then exit 1; fi
    tar_unset
    CUR=$(cat "$WORK/feed.cur" 2>/dev/null || true)
    state=$(cat "$WORK/feed.state" 2>/dev/null || echo "gone ?")
    tarrc=$(cat "$WORK/tar.rc" 2>/dev/null || echo "?")
    if [ "$tarrc" != 0 ]; then
      [ "$TAR_FED" = 0 ] || tar_status_note "$tarrc"
      dest_full_check "$dest" "$tarrc"
    fi
    case $state in
    done) break ;;
    resume*)
      # shellcheck disable=SC2086
      set -- $state
      resume=$2
      unesc "${M_PATH[$3]}"
      unseal "$dest"
      rm -f -- "${dest:?}/${REPLY:?}" 2>/dev/null || true
      if [ -e "$dest/$REPLY" ] || [ -L "$dest/$REPLY" ]; then
        warn "a long file's run broke at a bad slice; its partial file could not be removed ($(visible_text "${M_PATH[$3]}")): it is listed, and is not the file. Reading on with the next path."
      else
        note "a long file's run broke at a bad slice; its partial file was removed and the file is listed. Reading on with the next path."
      fi
      ;;
    *)
      # shellcheck disable=SC2086
      set -- $state
      warn "tar stopped reading at path number ${2:-?} (tar: $(head -n 2 "$WORK/tar.err" 2>/dev/null | tr '\n' ' ')); the paths from there on were not given to it."
      for ((k = ${2:-1}; k <= NM; k++)); do mark_left "$k"; done
      break
      ;;
    esac
    [ -z "$DEST_FULL" ] || break
  done
  # The last run sealed what it was given: open for the links and the lists,
  # sealed again at the end (review 15 B10-1).
  unseal "$dest"
  # Counted: a path left out for a slice that failed its check is not one.
  if [ -s "$WORK/absent.slices" ] && [ "$ABSENT_LEFT" -gt 0 ]; then
    note "$ABSENT_LEFT of the paths lie in slices this tape does not hold whole (a unit across cartridges, or a tape that ended early): they were not read and stay on the list."
  fi
  local nbad
  nbad=$(wc -l <"$WORK/bad.slices" | tr -d ' ')
  if [ "$nbad" -gt 0 ]; then
    warn "$nbad slice(s) of unit $(safe_str "$U_NAME") were left out; the paths in them are listed as damaged:"
    awk -F'|' '{ printf "         slice %s: %s\n", $1, $2 }' "$WORK/bad.slices" >&2
  fi
  make_links "$dest"
  : >"$WORK/failed.paths"
  NOT_MADE_N=0
  if [ "$NO_FILE_CHECK" = 0 ]; then
    file_check "$WORK/wanted.rows" "$dest" "$WORK/failed.paths"
    if [ "$CHECK_ROWS" -eq 0 ]; then
      say "File check: the named paths hold no regular file, so none was checked."
    elif [ "$CHECK_FAILED" -eq 0 ]; then
      say "File check: all $CHECK_ROWS regular file(s) named match the sha256 in the unit's file table."
    else
      say "File check: $CHECK_FAILED of $CHECK_ROWS regular file(s) named are missing or differ from the file table."
    fi
    sort -u "$WORK/left.out" >"$WORK/notread.early"
    not_set "$WORK/failed.paths" "$dest"
    others_missing "$WORK/wanted.rows" "$dest" "$WORK/other.missing" named
    not_made "$WORK/other.missing" "$WORK/notread.early" "$WORK/failed.paths" "$dest"
  else
    note "--no-file-check: the restored files were not checked against the file table."
    not_set "$WORK/failed.paths" "$dest"
    # A hard-linked name whose first name is not here is neither made nor
    # checked: nothing else would list it.
    local hk hp rows=0
    while IFS=$'\t' read -r hk _ _ _ _ _ hp _; do
      rows=$((rows + 1))
      [ "$hk" = h ] || continue
      unesc "$hp"
      if [ ! -e "$dest/$REPLY" ] && [ ! -L "$dest/$REPLY" ]; then printf '%s\n' "$hp" >>"$WORK/failed.paths"; fi
    done <"$WORK/wanted.rows"
    rows_read "$rows" "$WORK/wanted.rows" "the list of the rows fed"
  fi
  INFLIGHT_TABLE=""
  # A name made from its first name is whole if the check passed it (a name it
  # failed is in failed.paths and stays).
  sort -u "$WORK/left.out" >"$WORK/notread.paths"
  if [ -s "$WORK/linked.paths" ]; then
    write_held "$WORK/notread.new" "the list of the paths not read" \
      awk 'FILENAME == ARGV[1] { made[$0] = 1; next } !(($0 "") in made)' "$WORK/linked.paths" "$WORK/notread.paths"
    mv "$WORK/notread.new" "$WORK/notread.paths"
  fi
  sort -u "$WORK/notread.paths" "$WORK/failed.paths" >"$WORK/damaged.paths"
  ndam=$(wc -l <"$WORK/damaged.paths" | tr -d ' ')
  sort -u "$WORK/want.sorted" "$WORK/brought.paths" >"$WORK/asked.paths"
  if [ "$how" = continue ]; then cat "$WORK/passes.paths" >>"$WORK/asked.paths"; fi
  local merged=0 counted=$ndam
  ADD_ASKED=0
  if [ "$NO_FILE_CHECK" = 1 ] && [ "$how" = repair ]; then ADD_ASKED=1; fi
  merge_damaged_list "$dest" "$WORK/asked.paths" || merged=$?
  if [ "$NO_FILE_CHECK" = 1 ] && [ "$how" != path ] && [ "$merged" = 0 ] && [ "$LIST_LEFT" -gt "$ndam" ]; then
    counted=$LIST_LEFT
  fi
  if [ "$ndam" -gt 0 ]; then
    if [ "$merged" = 0 ]; then
      print_damaged "$WORK/damaged.paths" "$ndam" "$dest/.tapectl-damaged-files.txt"
    else
      # No list of this unit is written: every path is printed, the only record.
      say "DAMAGED: $ndam path(s) were left out or failed the check:"
      awk "$AWK_INDEX_COMMON"' { print "  " vis($0) }' "$WORK/damaged.paths"
    fi
    ABSENT_HOW=$how ABSENT_DEST=$dest
    report_absent "$WORK/damaged.paths"
  fi
  DAMAGED_TOTAL=$((DAMAGED_TOTAL + counted))
  [ "$ndam" -eq 0 ] || decomp_tally paths "$WORK/damaged.paths"
  if [ "$ndam" -eq 0 ] && [ "$NO_FILE_CHECK" = 0 ]; then DEST_FULL=""; fi
  if [ "$NO_FILE_CHECK" = 1 ] && [ "$how" != path ] && [ "$merged" = 0 ] && [ "$LIST_LEFT" -gt 0 ]; then
    held="written with $LIST_LEFT path(s): --no-file-check checked none of them, so none is known whole"
    if [ "$LIST_EXISTED" = 1 ]; then held="kept with $LIST_LEFT path(s): --no-file-check judges nothing, so no path leaves it"; fi
    say "The damaged-file list in $dest is $held. The same run without --no-file-check removes each path that passes."
  elif [ "$ndam" -eq 0 ] && [ "$how" != path ] && [ "$merged" = 0 ]; then
    if [ "$LIST_LEFT" -eq 0 ]; then
      if [ "$LIST_EXISTED" = 1 ]; then say "The damaged-file list in $dest $LIST_GONE: nothing is left to repair."; fi
    else
      say "The damaged-file list in $dest is kept with the $LIST_LEFT path(s) this run did not restore."
    fi
  fi
  reseal
  print_id_map "$U_POS" "$U_IDM"
  UNITS_DONE=$((UNITS_DONE + 1))
}

# --restore --unit U --path P [--path P2 ...]
# A path is given as --list prints it, and as the damaged-file list writes it:
# escaped (volume-format-v3.md 1.5), so a backslash in a name is typed \\, a TAB
# \t, a newline \n, a carriage return \r, and a byte that is not UTF-8 \xHH. It
# is matched against the file table's own text, with no conversion.
do_paths() {
  local p
  : >"$WORK/want.paths"
  for p in "${PATHS[@]}"; do
    case $p in
    *$'\t'* | *$'\n'* | *$'\r'*)
      die_usage "--path takes a path as --list prints it: a TAB, a newline or a carriage return in a name is written \\t, \\n or \\r, and a backslash \\\\"
      ;;
    esac
    p=${p#./}
    while [ "${#p}" -gt 1 ] && [ "${p%/}" != "$p" ]; do p=${p%/}; done
    [ -n "$p" ] || p=.
    printf '%s\n' "$p" >>"$WORK/want.paths"
  done
  unit_open "$(head -n 1 "$WORK/chosen.txt")"
  [ -z "$U_REFUSED" ] || die "$U_REFUSED"
  restore_paths "$TO" path
}

# The list --paths-from names: its header says which unit and version it is
# for; its other lines are the paths (escaped), written to $WORK/want.paths.
LIST_UNIT="" LIST_UUID="" LIST_VER=""
read_repair_list() {
  local first tag fmt f1 f2 f3
  [ -f "$PATHS_FROM" ] && [ -r "$PATHS_FROM" ] || die "--paths-from $(safe_str "$PATHS_FROM"): the file does not exist or cannot be read$(maybe_own)"
  first=$(head -n 1 "$PATHS_FROM" 2>/dev/null || true)
  IFS=$'\t' read -r tag fmt f1 f2 f3 <<<"$first" || true
  [ "${tag:-}" = "#tapectl-damaged-files" ] ||
    die "--paths-from $(safe_str "$PATHS_FROM") is not a damaged-file list: its first line is not '#tapectl-damaged-files' (the list a restore writes in the restored directory as .tapectl-damaged-files.txt). To restore named paths, give each with --path under --unit.$(maybe_own)"
  [ "${fmt:-}" = 1 ] || die "the damaged-file list $(safe_str "$PATHS_FROM") is of format $(safe_str "${fmt:-?}"), which this RESTORE.sh does not know."
  LIST_UNIT=${f1:-}
  LIST_UUID=${f2:-}
  LIST_VER=${f3:-}
  case $LIST_UNIT in unit=?*) LIST_UNIT=${LIST_UNIT#unit=} ;; *) LIST_UNIT="" ;; esac
  case $LIST_UUID in uuid=?*) LIST_UUID=${LIST_UUID#uuid=} ;; *) LIST_UUID="" ;; esac
  case $LIST_VER in version=?*) LIST_VER=${LIST_VER#version=} ;; *) LIST_VER="" ;; esac
  { [ -n "$LIST_UNIT" ] && [ -n "$LIST_UUID" ] && is_uint "$LIST_VER"; } ||
    die "the damaged-file list $(safe_str "$PATHS_FROM") has a header this RESTORE.sh cannot read (it names the unit, its uuid and its version).$(maybe_own)"
  LIST_VER=$((10#$LIST_VER))
  write_held "$WORK/want.paths" "the list of the paths the damaged-file list names" listed_lines "$PATHS_FROM"
}

# Choose the unit the list is for: the row with its uuid and version, by what
# the envelope says. Another version or another unit is refused, naming it,
# and the list is left as it is.
choose_repair_unit() {
  write_held "$WORK/chosen.txt" "the list of the unit chosen" env LIST_ID="$LIST_UUID" awk -F'|' -v ver="$LIST_VER" '
    $9 == "" { next }
    ($6 "") == (ENVIRON["LIST_ID"] "") && ($4 + 0) == (ver + 0) { if (!n++ || ($5 + 0) > best) { best = $5 + 0; row = $0 } }
    END { if (n) print row }
  ' "$WORK/units.txt"
  [ -s "$WORK/chosen.txt" ] && return 0
  local others same
  others=$(LIST_ID="$LIST_UUID" awk -F'|' '$9 != "" && ($6 "") == (ENVIRON["LIST_ID"] "") { printf "%s ", $4 }' "$WORK/units.txt")
  same=$(LIST_NAME="$LIST_UNIT" awk -F'|' '$9 != "" && ($3 "") == (ENVIRON["LIST_NAME"] "") { n++ } END { print n + 0 }' "$WORK/units.txt")
  if [ -n "$others" ]; then
    die "this tape holds unit $(safe_str "$LIST_UNIT") only as version(s) ${others% }, and the list is for version $LIST_VER. Another version is not a copy of the files the list names: the list is left as it is. Load a tape that holds version $LIST_VER."
  elif [ "$same" -gt 0 ]; then
    die "this tape holds a unit named $(safe_str "$LIST_UNIT"), but it is another unit than the list's (its uuid is not $(safe_str "$LIST_UUID")): the list is left as it is. Load a tape that holds the same unit."
  fi
  die "unit $(safe_str "$LIST_UNIT") (uuid $(safe_str "$LIST_UUID")) is not in the envelope(s) your key opened on this tape: the list is left as it is. Is it the right key, and the right tape?$(maybe_own)"
}

# A repair stopped at its very end leaves the unit's own file, or none, where
# the list was.
maybe_own() {
  [ "${PATHS_FROM##*/}" != .tapectl-damaged-files.txt ] || [ ! "$(dirname -- "$PATHS_FROM")" -ef "$TO" ] ||
    printf '\n       If a repair of this folder was stopped at its end, the list may be finished with, and the unit hold a file of that name itself. To make sure, restore the unit into the folder once more: --restore --key KEY --unit NAME --to %s --overwrite (and --version N, if what you restored there was version N and not the newest on this tape)' "$(safe_str "$TO")"
}

# After a restore of several units each unit's list lies in its own folder,
# DIR/NAME. Given with --to DIR, the folder above, the repair writes the listed
# paths into DIR itself, and DIR/NAME stays as it was: said before the tape is
# read, and again with the verdict. The folder is known by its name, the unit's,
# and by the list in it, that unit's too: the list given may be a copy.
look_above_list() {
  [ -d "$TO" ] || return 0
  local first name
  first=$(head -n 1 "$PATHS_FROM" 2>/dev/null || true)
  case $first in "#tapectl-damaged-files"$'\t'*) ;; *) return 0 ;; esac
  name=${first#*$'\t'unit=}
  name=${name%%$'\t'*}
  ! unit_name_refused "$name" &&
    [ "$(head -n 1 "${TO%/}/$name/.tapectl-damaged-files.txt" 2>/dev/null || true)" = "$first" ] || return 0
  MISDIRECTED="${TO%/}/$name"
  repair_command "$MISDIRECTED" || true
  warn "the list given is the one of the folder $MISDIRECTED, and --to is $TO, the folder above it. This run writes the listed paths into $TO itself, and does NOT repair $MISDIRECTED. To repair it, stop this run (Ctrl-C) and run this instead:
       $REPLY"
}
misdirected_words() {
  repair_command "$MISDIRECTED" || true
  printf 'The listed path(s) went into %s itself, NOT into the folder %s, which was NOT repaired: its damaged-file list still says what is missing there. To repair it:\n  %s' "$TO" "$MISDIRECTED" "$REPLY"
}
say_misdirected() { [ -z "$MISDIRECTED" ] || say "$(misdirected_words)"; }

# --restore --paths-from LIST: the one repair.
do_repair() {
  read_repair_list
  if [ ${#UNITS[@]} -eq 1 ] && [ "${UNITS[0]}" != "$LIST_UNIT" ]; then
    die_usage "--unit ${UNITS[0]} is not the list's unit ($(safe_str "$LIST_UNIT")): give no --unit, or the list's"
  fi
  if [ -n "$VERSION" ] && [ "$VERSION" != "$LIST_VER" ]; then
    die_usage "--version $VERSION is not the list's version ($LIST_VER): give no --version, or the list's"
  fi
  choose_repair_unit
  unit_open "$(head -n 1 "$WORK/chosen.txt")"
  [ -z "$U_REFUSED" ] || die "$U_REFUSED"
  if [ ! -s "$WORK/want.paths" ]; then
    say "The damaged-file list names no path: nothing to restore."
    return 0
  fi
  restore_listed "$TO" repair
}

# A restore of several units makes each unit's directory under --to of its
# name (DIR/UNIT), so the name is held to the rule tapectl names a unit by
# (validate_unit_name): components between slashes, none empty and none
# longer than 64 bytes, each of letters, digits, dots, underscores and dashes
# and beginning with neither a dot nor a dash (so neither . nor ..), and the
# whole at most 200 bytes. It is the name as bash holds it, the one that is
# joined to --to (a NUL byte, which bash drops, is not in it). Returns 0, with
# the rule the name breaks in REPLY, when it breaks one.
NAME_REFUSED="" # the units a restore of several refused by their names
unit_name_refused() { # <name>
  local s=$1 seg
  REPLY=""
  if [ -z "$s" ]; then
    REPLY="it is empty"
  elif [ "${#s}" -gt 200 ]; then
    REPLY="it is longer than 200 bytes"
  fi
  while [ -z "$REPLY" ]; do
    seg=${s%%/*}
    case $seg in
    '') REPLY="it has an empty component" ;;
    .* | -*) REPLY="a component of it begins with a dot or a dash" ;;
    *[!A-Za-z0-9._-]*) REPLY="it holds a byte that is not a letter, a digit, a dot, an underscore, a dash or a slash" ;;
    *) [ "${#seg}" -le 64 ] || REPLY="a component of it is longer than 64 bytes" ;;
    esac
    [ "$seg" != "$s" ] || break
    s=${s#*/}
  done
  [ -n "$REPLY" ]
}

# The units the envelopes list (the operator envelope lists every one) that
# no envelope the key opened gives a file table for: a tenant envelope and its
# backup that did not open (both DAMAGED). Nothing of them can be restored from
# this tape; they are named, and the run is incomplete (item 108; item 359,
# Q94; item 360, Q103). The same --unit and --version as choose_units.
LOST_UNITS=""
find_lost_units() {
  local u rows=0
  LOST_UNITS=""
  fresh_list "$WORK/lost.units"
  write_held "$WORK/lost.units" "the list of the units no envelope opened gives a file table for" awk -F'|' -v ver="$VERSION" -v nw="${#UNITS[@]}" '
    FILENAME == ARGV[1] { want[$0 ""] = 1; next }
    { name = $3 "" }
    nw > 0 && !(name in want) { next }
    ver != "" && $4 + 0 != ver + 0 { next }
    $9 != "" { has[name] = 1; next }
    { listed[name] = 1 }
    END { for (u in listed) if (!(u in has)) print u }
  ' "$WORK/want.txt" "$WORK/units.txt"
  fresh_list "$WORK/lost.sorted"
  write_held "$WORK/lost.sorted" "the list of the lost units" sort "$WORK/lost.units"
  while IFS= read -r u; do
    rows=$((rows + 1))
    LOST_UNITS="${LOST_UNITS:+$LOST_UNITS, }$(safe_str "$u")"
  done <"$WORK/lost.sorted"
  rows_read "$rows" "$WORK/lost.sorted" "the list of the lost units"
}

# What is said of the units in LOST_UNITS, by the mode that meets them. A
# whole-unit run that goes on with the others names a directory of their own:
# --to holds what it restored, and is refused (item 360, Q103). A run they
# stop before anything is done is the same command on another copy: a fresh
# run or a continuation, of whole units or of named paths; a listing can also
# name only the other units (item 361).
lost_words() { # going|whole|path|listing
  local damaged=""
  if [ "$DAMAGED_ENVELOPES" -gt 0 ]; then damaged=" ($DAMAGED_ENVELOPES envelope(s) on this tape are DAMAGED: see the WARNING and NOTE lines above)"; fi
  printf '%s' "unit(s) $LOST_UNITS are listed in the envelope(s) your key opened, but no envelope your key opened holds their file table$damaged: "
  case $1 in
  going) printf '%s' "nothing of them can be restored from this tape. Restore each from another copy of this tape into a new or empty directory, or the one where an earlier run of it stopped short (it continues from the damaged-file list there): --unit NAME --to DIR/NAME." ;;
  path) printf '%s' "none of their files can be restored from this tape, and nothing was restored. Run the same command on another copy of this tape: it restores the named path(s)." ;;
  listing)
    printf '%s' "their files cannot be listed from this tape, and nothing was listed. Run the same command on another copy of this tape"
    if [ -s "$WORK/chosen.txt" ]; then printf '%s' ", or name only the other unit(s) here."; else printf '%s' "."; fi
    ;;
  *) printf '%s' "nothing of them can be restored from this tape, and nothing was restored. Run the same command on another copy of this tape: it restores them, or continues from the damaged-file list of a run of them that stopped short." ;;
  esac
}

# The WARNING of a whole-unit run that goes on with the units that are here
# (choose_units found LOST_UNITS just before).
lost_units() {
  [ -n "$LOST_UNITS" ] || return 0
  warn "$(lost_words going)"
}

do_restore() {
  tar_init
  check_dest_fs
  if [ ${#PATHS[@]} -gt 0 ] || [ -n "$PATHS_FROM" ]; then
    # A named path or a repair goes into a directory a restore made.
    if [ -e "$TO" ] && [ ! -d "$TO" ]; then die "--to $(safe_str "$TO") exists and is not a directory"; fi
    [ -z "$PATHS_FROM" ] || look_above_list
  else
    check_destination
  fi
  # The work directory is made once the destination is known to be usable.
  make_work_for_restore
  establish
  envelope_space_check
  open_envelopes
  collect_units
  local n row name dest
  if [ -n "$PATHS_FROM" ]; then
    do_repair
  elif [ ${#PATHS[@]} -gt 0 ]; then
    choose_units path
    [ "$(wc -l <"$WORK/chosen.txt" | tr -d ' ')" -eq 1 ] || die "--path names files of one unit: more than one unit matched"
    do_paths
  else
    choose_units whole
    lost_units
    RUN_UNITS=$(wc -l <"$WORK/chosen.txt" | tr -d ' ') || die_io "could not count the units chosen" "$WORK/chosen.txt"
    n=$(units_listed) || die_io "could not count the units the envelopes list" "$WORK/chosen.txt"
    # Each unit goes to DIR/UNIT when the envelopes list more than one (the
    # units lost on this copy count, item 363, Q108), or more than one was
    # named: a unit that is lost does not move the others into --to itself
    # (item 361), and --all puts a unit where a good copy's --all does.
    EACH_OWN=0
    if [ "$n" -gt 1 ] || [ ${#UNITS[@]} -gt 1 ]; then EACH_OWN=1; fi
    # A unit directory that is not empty and holds no list is refused before
    # any unit is touched, while the lists of its siblings are still there to
    # be named (a unit continued first would have removed its own). It is one
    # an earlier run restored whole, was stopped in, or whose tar failed under
    # --no-file-check: its files are hashed, with that flag or without, so that
    # each that is short is named, with the command, and none that is whole is
    # restored again.
    if [ "$EACH_OWN" = 1 ] && [ "$OVERWRITE" = 0 ]; then
      local short=() held="" pos ft rows=0
      while IFS= read -r row; do
        rows=$((rows + 1))
        IFS='|' read -r pos _ name U_VER _ U_UUID _ _ ft _ <<<"$row"
        dest=$TO/$name U_NAME=$name
        ! unit_name_refused "$name" && [ -n "$(ls -A -- "$dest" 2>/dev/null)" ] || continue
        U_TABLE=$(unit_table_path "$pos" "$ft")
        ! own_list "$dest" || continue
        if other_list "$dest"; then
          REPLY="$REPLY. It is left as it is: restore this unit into another directory"
        else
          say "Checking the files in $dest against the file table of unit $(safe_str "$name")..."
          unseal "$dest"
          file_check "$U_TABLE" "$dest" "$WORK/failed.paths"
          others_missing "$U_TABLE" "$dest" "$WORK/other.missing"
          reseal
          REPLY="whole: every file passes its check"
          if [ -s "$WORK/failed.paths" ] || [ -s "$WORK/other.missing" ]; then
            short+=("$name")
            REPLY="NOT whole: a run was stopped in it, or its tar failed, or it is another version"
          fi
        fi
        held="$held
         $(safe_str "$name"): $REPLY"
      done <"$WORK/chosen.txt"
      rows_read "$rows" "$WORK/chosen.txt" "the list of the units chosen"
      if [ -n "$held" ]; then
        REPLY=""
        if [ ${#short[@]} -gt 0 ]; then
          continue_command check "${short[@]}" || true
          REPLY="
       This restores what is not whole, over what is there (first move aside a directory that holds another version: this would mix the two):
       $REPLY"
        fi
        die "$(safe_str "$TO") holds unit(s) of this restore in a directory that is not empty and holds no damaged-file list of this unit and version:$held$REPLY$(units_left absent)"
      fi
    fi
    # fd 3, so that nothing a unit's restore runs can read the list from stdin.
    BEGUN=0
    while IFS= read -r row <&3; do
      IFS='|' read -r _ _ name _ <<<"$row"
      [ "$QUIT" = 0 ] || break
      [ -z "$DEST_FULL" ] || break
      BEGUN=$((BEGUN + 1))
      CUR_UNIT=$name
      if [ "$EACH_OWN" = 0 ]; then
        dest=$TO
      elif unit_name_refused "$name"; then
        warn "unit $(safe_str "$name") is not restored: a restore of several units makes each one's directory under --to of its name, and this name is not one tapectl gives a unit ($REPLY), so its directory might not be under --to. The envelope is damaged, or was not made by tapectl. Nothing of this unit was written; to restore it alone, into a directory of its own: --unit NAME --to DIR."
        NAME_REFUSED="${NAME_REFUSED:+$NAME_REFUSED, }$(safe_str "$name")"
        continue
      else
        dest="$TO/$name"
      fi
      local d0=$DAMAGED_TOTAL m0=$NOT_MADE_TOTAL u0=$UNSET_TOTAL t0=$TAR_FAILED c0=$DECOMP_LEFT nm nother=0
      restore_one "$row" "$dest"
      # A unit this run finished (not the one a full destination or a quit
      # stopped it in): what it left on its list is said again at the end, so
      # that a later unit's stop does not hide it (item 363, Q2).
      if [ -z "$DEST_FULL" ] && [ "$QUIT" = 0 ]; then
        if [ "$DAMAGED_TOTAL" -gt "$d0" ]; then
          DONE_DAMAGED=$((DONE_DAMAGED + DAMAGED_TOTAL - d0))
          DONE_NOT_MADE=$((DONE_NOT_MADE + NOT_MADE_TOTAL - m0))
          if [ "$UNSET_TOTAL" -gt "$u0" ]; then
            DONE_UNSET=$((DONE_UNSET + UNSET_TOTAL - u0))
            DONE_UNSET_UNIT_LIST+=("$name")
          fi
          # A decompressor that failed here keeps its own verdict for the
          # paths it left out (r25-delta heir-sh-1).
          if [ "$DECOMP_LEFT" -gt "$c0" ]; then
            DONE_DECOMP_LEFT=$((DONE_DECOMP_LEFT + DECOMP_LEFT - c0))
            DONE_DECOMP_UNIT_LIST+=("$name")
            DONE_DECOMP_UNITS="${DONE_DECOMP_UNITS:+$DONE_DECOMP_UNITS, }$(safe_str "$name")"
            for nm in ${DECOMP_U_NAMES//,/ }; do DONE_DECOMP_NAMES=$(name_added "$DONE_DECOMP_NAMES" "$nm"); done
          fi
          nother=$((DAMAGED_TOTAL - d0 - (DECOMP_LEFT - c0) - (UNSET_TOTAL - u0)))
          if [ "$nother" -gt 0 ]; then
            DONE_OTHER_UNITS="${DONE_OTHER_UNITS:+$DONE_OTHER_UNITS, }$(safe_str "$name")"
          fi
        fi
        # Paths read whole and not made are no other copy's to mend, and a unit
        # with a way on of its own (a decompressor, a killed tar) names its
        # repair at the end of that.
        if [ "$TAR_FAILED" -gt "$t0" ]; then
          DONE_TAR_FAILED="${DONE_TAR_FAILED:+$DONE_TAR_FAILED, }$(safe_str "$name")"
          DONE_REPAIR_UNITS+=("$name")
        elif [ "$nother" -gt $((NOT_MADE_TOTAL - m0)) ] &&
          { [ "$NO_FILE_CHECK" = 1 ] || [ $((DECOMP_LEFT - c0 + UNSET_TOTAL - u0)) -eq 0 ]; }; then
          DONE_REPAIR_UNITS+=("$name")
        fi
      fi
    done 3<"$WORK/chosen.txt"
    # Every unit chosen was begun, or the run was stopped.
    [ "$QUIT" = 1 ] || [ -n "$DEST_FULL" ] || [ "$BEGUN" = "$RUN_UNITS" ] ||
      die_io "could not read the list of the units chosen to its end" "$BEGUN of its $RUN_UNITS line(s) were read"
  fi
  say "The tar used: ${TAR_NAME:-unknown}. What it does not restore: $TAR_LOSES."
  if [ -n "$TABLE_REFUSED" ]; then
    say "RESTORE INCOMPLETE: the file table of unit(s) $TABLE_REFUSED holds a path that would leave the destination or is not written as a path is written, so nothing of it was restored: restore it from another copy of this tape."
  fi
  if [ -n "$AWK_REFUSED" ]; then
    say "RESTORE INCOMPLETE: awk could not check the paths of the file table of unit(s) $AWK_REFUSED, so nothing of them was restored (see the WARNING): put another awk first on PATH and restore each again, --unit NAME --to DIR."
  fi
  if [ -n "$LOST_UNITS" ]; then
    say "RESTORE INCOMPLETE: unit(s) $LOST_UNITS are listed in the envelope(s) your key opened, but no envelope your key opened holds their file table, so nothing of them was restored (see the WARNING): restore each from another copy of this tape into a new or empty directory, or the one where an earlier run of it stopped short (it continues from the damaged-file list there), --unit NAME --to DIR/NAME."
  fi
  if [ -n "$NAME_REFUSED" ]; then
    say "RESTORE INCOMPLETE: unit(s) $NAME_REFUSED have a name that is not one tapectl gives a unit, so nothing of them was restored under --to (see the WARNING): restore each alone, --unit NAME --to DIR."
  fi
  # A quit is said after the units refused above, and names the units it
  # did not begin and the command that goes on (item 363, Q110 R2).
  if [ "$QUIT" = 1 ]; then
    if [ "$EACH_OWN" = 1 ] && [ "$BEGUN" -gt 0 ]; then
      stop_units
      say "RESTORE STOPPED at your request: the files restored and checked so far stay, a file tar had begun was removed, and what was left out is on the damaged-file list. It stopped in unit $(safe_str "$CUR_UNIT")${NOT_BEGUN:+, and did not begin unit(s) $NOT_BEGUN}. To go on:"
      continue_lines "  "
    else
      say "RESTORE STOPPED at your request: the files restored and checked so far stay, a file tar had begun was removed, and what was left out is on the damaged-file list."
      tar_failed_verdict verdict
    fi
    done_damage verdict
    say_misdirected
    return 1
  fi
  if [ -n "$DEST_FULL" ]; then
    say_dest_full
    done_damage verdict
    say_misdirected
    return 1
  fi
  # Said first, and whether or not paths are listed: a file tar did not write
  # is on no list, so a repair alone would end complete without it.
  tar_failed_verdict verdict
  if [ "$DAMAGED_TOTAL" -gt 0 ]; then
    damage_verdicts verdict "$DAMAGED_TOTAL" "$NOT_MADE_TOTAL" "$DECOMP_LEFT" "$DECOMP_UNITS" "$DECOMP_NAMES" "" ${DECOMP_UNIT_LIST[@]+"${DECOMP_UNIT_LIST[@]}"}
    say_misdirected
    return 1
  fi
  if [ "$TAR_FAILED" -gt 0 ]; then
    say_misdirected
    return 1
  fi
  [ -z "$TABLE_REFUSED" ] && [ -z "$NAME_REFUSED" ] && [ -z "$AWK_REFUSED" ] && [ -z "$LOST_UNITS" ] || return 1
  if [ ${#PATHS[@]} -gt 0 ] || [ -n "$PATHS_FROM" ]; then
    say "RESTORE COMPLETE: the named path(s) of unit $(safe_str "$U_NAME") are restored into $TO.${MISDIRECTED:+ $(misdirected_words)}"
  else
    say "RESTORE COMPLETE: $UNITS_DONE unit(s) restored into $TO."
  fi
}

# The end of a run whose destination filled (HEIR-3): nothing on the tape is
# wrong, and the way on is the command that continues from the damaged-file
# list this run left: the same command for one unit or a repair, the named
# paths again with --overwrite, and for several units the one that filled with
# the units not begun after it (continue_lines).
say_dest_full() {
  local listed=0 of="" n full
  FULL_SAID=1
  # With the unit's list there a run goes on from it (--overwrite or not), and
  # with the file check that run restores every file that is missing, on the
  # list or not; with none the unit is restored again over what is there.
  if has_list "$U_NAME"; then listed=1; fi
  if [ "$EACH_OWN" = 1 ]; then of=" for unit $(safe_str "$CUR_UNIT")"; fi
  full="RESTORE INCOMPLETE: the destination $(safe_str "$DEST_FULL") is full: $(safe_str "$DEST_FULL_TEXT"). Nothing on the tape is wrong$of"
  # The slices left out for a reason of their own, not because tar stopped.
  n=$(awk -F'|' '$2 !~ /^tar stopped reading/ { n++ } END { print n + 0 }' "$WORK/bad.slices" 2>/dev/null || true)
  if is_uint "$n" && [ "$n" -gt 0 ]; then
    say "$full with the files that found no room. But $n slice(s) of the unit were left out for another reason (see the WARNING above): room alone does not bring back the files in them, which are listed above."
  elif [ "$EACH_OWN" = 1 ]; then
    say "$full: its files not restored are not damaged on the tape, they found no room."
  else
    say "$full: the files not restored are not damaged on the tape, they found no room."
  fi
  say "Free space there: a unit of many small files takes more room than its bytes (allow at least 4 KiB more for each file). Then:"
  same_command_lines "$listed" "$DEST_FULL" || continue_lines "  "
}

# The way on, when it is the same command (a path run, a repair, one unit
# whose damaged-file list is in $2 when $1 is 1): said, or 1 for a restore of
# several, whose command its caller gives. A full destination and a
# decompressor that failed here share it.
same_command_lines() { # <listed 0|1> <directory>
  if [ ${#PATHS[@]} -gt 0 ]; then
    say "  run the same command again with --overwrite: the named paths are restored again."
  elif [ -n "$PATHS_FROM" ]; then
    say "  run the same command again: the repair restores again what the list names."
  elif [ "$EACH_OWN" = 0 ] && [ "$1" = 1 ]; then
    say "  run the same command again$WITHOUT: it continues from the damaged-file list in $(safe_str "$2"), $CHECKS."
  elif [ "$EACH_OWN" = 0 ]; then
    say "  run the same command again with --overwrite$(unit_for_all): the unit is restored again over what is there (no damaged-file list names every file not restored)."
  else
    return 1
  fi
}

# The verdicts on the paths a restore left on its list(s), one builder for
# both ends of a run (r25-delta heir-sh-1): at its end (verdict), and, when a
# later unit stopped a restore of several, for the units it finished before
# (finished: RESTORE INCOMPLETE lines; fatal: lines of the FATAL, on standard
# error). The paths a decompressor left out because it failed on this
# computer are not the tape's fault: their way on is a decompressor that works
# here and the command that goes on with those units alone (never the units
# that came out whole, at which the same command is refused). The others keep
# the ordinary verdict: read whole and not made, or damaged on the tape.
# Nothing is written: a full disk calls this.
damage_verdicts() { # <verdict|finished|fatal> <damaged> <not made> <decompressor's> <its units, shown> <decompressors> <the other units, shown> [the decompressor's units]...
  local how=$1 dam=$2 made=$3 dl=$4 dshown=$5 dnames=$6 oshown=$7
  local others when="" of="" other="" use made_too="" listed=0
  local names_them="the damaged-file list names them"
  shift 7
  [ "$dam" -gt 0 ] || return 0
  if [ "$how" != verdict ]; then
    when=", which this run finished before it stopped,"
  fi
  if [ "$EACH_OWN" = 1 ]; then names_them="the damaged-file list in each unit's directory names them"; fi
  if [ "$dl" -gt 0 ]; then
    case $dnames in
    *", "*) use="Use a working one of each ($dnames) here" ;;
    *) use="Use a $dnames that works here" ;;
    esac
    damage_line "$how" "$dl path(s) of unit(s) $dshown$when are left out because the decompressor ($dnames) failed on this computer (see the slice reasons above): the tape is not at fault for them, and another copy will not help. $use, then:"
    if has_list "$U_NAME"; then listed=1; fi
    { [ "$how" = verdict ] && same_command_lines "$listed" "$TO"; } || way_lines "$how" decomp_lines "$@"
    other="other "
  fi
  local uns=$UNSET_TOTAL units=(${UNSET_UNIT_LIST[@]+"${UNSET_UNIT_LIST[@]}"})
  if [ "$how" != verdict ]; then
    uns=$DONE_UNSET
    units=(${DONE_UNSET_UNIT_LIST[@]+"${DONE_UNSET_UNIT_LIST[@]}"})
  fi
  if [ "$uns" -gt 0 ]; then
    use="To set them:"
    if [ "$NO_FILE_CHECK" = 1 ]; then use="The run above sets them."; fi
    damage_line "$how" "$uns folder(s), link(s) or special file(s)$when may not be as the archive records them: tar was killed before it finished them (NOT SET, above). The tape is not at fault for them, and another copy will not help. $use"
    [ "$NO_FILE_CHECK" = 1 ] || way_lines "$how" unset_lines "${units[@]}"
    other="other "
  fi
  others=$((dam - dl - uns))
  [ "$others" -gt 0 ] || return 0
  [ "$how" = verdict ] || of=" of unit(s) $oshown$when"
  if [ "$made" -ge "$others" ]; then
    damage_line "$how" "$others ${other}path(s)$of were read whole from the tape but could not be made in the destination (NOT MADE, above). Nothing on the tape is wrong, and another copy will not help: restore to a Linux file system (ext4 or xfs), as root for a device file, and move away a folder that stands where one belongs; $names_them."
    return 0
  fi
  if [ "$made" -gt 0 ]; then made_too=" $made of them were read whole but could not be made in the destination (NOT MADE, above): another copy will not help those."; fi
  damage_line "$how" "$others ${other}path(s)$of are damaged or left out; restore them from another copy$(repair_how $((dl + uns)))$made_too"
  way_lines "$how" repair_lines
}

# The lines of a verdict's way on, by the function $2, each after an indent.
way_lines() { # <verdict|finished|fatal> <function> [its units]...
  local how=$1 way=$2
  shift 2
  if [ "$how" = fatal ]; then "$way" "       " "$@" >&2; else "$way" "  " "$@"; fi
}

# tar ended non-zero under --no-file-check (item 301): the files it did not
# write are on no list. Said first, with the run that checks (checked_run).
tar_failed_verdict() { # verdict|finished|fatal
  local of=""
  if [ "$EACH_OWN" = 1 ]; then
    [ -n "$DONE_TAR_FAILED" ] || return 0
    of=" for unit(s) $DONE_TAR_FAILED"
    if [ "$1" != verdict ]; then of="$of, which this run finished before it stopped"; fi
  fi
  [ "$TAR_FAILED" -gt 0 ] || return 0
  damage_line "$1" "tar ended with a status other than 0$of, and --no-file-check runs no check to say what it restored. $(checked_run)"
  way_lines "$1" repair_lines
  CHECKED_SAID=1
}

# The one way on from what a run under --no-file-check left short, whichever of
# its verdicts comes first: a list written without the check does not name
# every file that is missing, so its repair could end complete without them. No
# repair is named: the run with the check names it.
CHECKED_SAID=0
checked_run() {
  local it=$CHECKS
  if [ ${#PATHS[@]} -gt 0 ]; then
    it="restores the named paths again, and checks them"
  elif [ -n "$PATHS_FROM" ]; then
    it="restores again what the list names, and checks it"
  fi
  it="it $it. It then names the repair of what is still missing"
  if [ "$EACH_OWN" = 1 ]; then
    printf '%s' "Run this, without --no-file-check: $it:"
  else
    printf '%s' "Run the same command again without --no-file-check and with --overwrite$(unit_for_all): $it."
  fi
}

# How another copy restores what this run left damaged: each unit's list, given
# to --paths-from with that unit's own folder as --to (a restore of several
# units has a command for each). Where no list of the unit was written (another
# unit's lies in its folder), the way is the same command on another copy, and
# where a way on is given above, that run comes first and names the repair.
# Nothing is written: a full disk calls these.
repair_how() { # <the paths with a way on above>
  if [ -n "$MISDIRECTED" ]; then
    printf '%s' ", by the last command below, on a tape that holds the same version."
  elif [ "$NO_FILE_CHECK" = 1 ] && [ "$CHECKED_SAID" = 0 ]; then
    printf '%s' " only if this leaves them. $(checked_run)"
  elif [ "$NO_FILE_CHECK" = 1 ] || { [ "$1" -gt 0 ] && { [ "$EACH_OWN" = 0 ] || [ ${#DONE_REPAIR_UNITS[@]} -eq 0 ]; }; }; then
    printf '%s' " only if the run above leaves them: it then names the repair."
  elif [ "$EACH_OWN" = 1 ]; then
    if [ "$1" -gt 0 ]; then REPLY=" (a unit named above: only if the run above leaves them)."; else REPLY="."; fi
    printf '%s' ", each unit by its own command, on a tape that holds it at the same version$REPLY"
  elif own_list "$TO"; then
    printf '%s' ", by this command, on a tape that holds the same version."
  elif [ -n "$PATHS_FROM" ]; then
    printf '%s' " (the list you gave still names them): run the same command again on a tape that holds the same version."
  else
    printf '%s' " (no damaged-file list of them is written; they are printed above): run the same command again with --overwrite on a tape that holds the same version."
  fi
}
repair_lines() { # <indent>
  local u
  if [ "$NO_FILE_CHECK" = 1 ]; then
    [ "$EACH_OWN" = 1 ] && [ "$CHECKED_SAID" = 0 ] || return 0
    continue_command check "${DONE_REPAIR_UNITS[@]}" || true
    printf '%s%s\n' "$1" "$REPLY"
  elif [ "$EACH_OWN" = 1 ]; then
    for u in ${DONE_REPAIR_UNITS[@]+"${DONE_REPAIR_UNITS[@]}"}; do
      if has_list "$u"; then repair_command "$TO/$u" || true; else continue_command over "$u" || true; fi
      printf '%s%s\n' "$1" "$REPLY"
    done
  elif [ -z "$MISDIRECTED" ] && [ $((DECOMP_LEFT + UNSET_TOTAL)) -eq 0 ] && own_list "$TO"; then
    repair_command "$TO" || true
    printf '%s%s\n' "$1" "$REPLY"
  fi
}

# The repair of the folder $1, which holds its unit's damaged-file list, in
# REPLY, as continue_command prints a command. It carries no --no-file-check,
# under which no path leaves the list.
repair_command() { # <folder>
  local cmd
  if qword "$0" && qword "$DEVICE" && qword "${1%/}/.tapectl-damaged-files.txt"; then
    cmd="$SELF --restore --key KEY --paths-from $REPLY"
    if qword "$1"; then
      cmd="$cmd --to $REPLY"
      if run_options; then
        REPLY="$cmd$REPLY"
        return 0
      fi
    fi
  fi
  REPLY="(no command is printed: the path of this script, TAPE_DEVICE, --to or --work holds a control byte, which a terminal does not show as it was typed. Run this script with --restore --key KEY, --paths-from the .tapectl-damaged-files.txt in $(safe_str "$1"), --to that folder, and the other options of this run but --no-file-check.)"
  return 1
}

# The options of this run that shape the next, but --version and those the
# commands judge themselves, in REPLY; 1 when --work cannot be printed.
run_options() {
  local o=""
  if [ -n "$WORK_ARG" ]; then
    qword "$WORK_ARG" || return 1
    o=" --work $REPLY"
  fi
  if [ "$NO_SPACE_CHECK" = 1 ]; then o="$o --no-space-check"; fi
  if [ "$ANY_FS" = 1 ]; then o="$o --any-filesystem"; fi
  REPLY=$o
}

# The command that gives tar again what of units $2... it was killed before it
# finished: it is on the damaged-file list of each, which a run goes on from.
unset_lines() { # <indent> <unit>...
  if [ "$EACH_OWN" = 1 ]; then
    decomp_lines "$@"
  else
    printf '%srun the same command again%s: it gives tar those again.\n' "$1" "$([ ${#PATHS[@]} -eq 0 ] || echo ' with --overwrite')"
  fi
}

# One verdict of damage_verdicts: a RESTORE INCOMPLETE line, or a FATAL's
# "Also:" line.
damage_line() { # <verdict|finished|fatal> <text>
  if [ "$1" = fatal ]; then
    echo "       Also: $2" >&2
  else
    say "RESTORE INCOMPLETE: $2"
  fi
}

# The command that goes on with the units of a restore of several that a
# decompressor failed in (each in DIR/NAME), and what it does, by
# continue_command, as continue_lines gives a stopped run's.
decomp_lines() { # <indent> <unit>...
  local ind=$1 how=list u
  shift
  for u; do has_list "$u" || how=over; done
  continue_command "$how" "$@" || true
  printf '%s%s\n' "$ind" "$REPLY"
  goes_on "$ind" "$how" "each of those units" ""
}

# What the command above does with units $3: goes on from a list, and restores
# what comes after ($4), or restores them.
goes_on() { # <indent> <list|over> <units> <more>
  if [ "$2" = list ]; then
    printf '%sIt continues %s from the damaged-file list in its directory%s.%s It %s.\n' "$1" "$3" "$4" "${WITHOUT:+ It is given$WITHOUT.}" "$CHECKS"
  else
    printf '%sIt restores %s again over what is there%s. A unit that holds its damaged-file list is continued from it.\n' "$1" "$3" "$4"
  fi
}

# What the units a restore of several finished left on their lists, when a
# later unit stopped it (a full destination, a quit, a FATAL): the verdicts
# the run would have said for them (item 363, Q2), as RESTORE INCOMPLETE
# lines (verdict) or, after a FATAL, as lines of it (fatal). Nothing is
# written: a full disk calls this.
done_damage() { # verdict|fatal
  local how=finished
  [ "$1" = verdict ] || how=fatal
  [ "$EACH_OWN" = 0 ] || tar_failed_verdict "$how"
  damage_verdicts "$how" "$DONE_DAMAGED" "$DONE_NOT_MADE" "$DONE_DECOMP_LEFT" "$DONE_DECOMP_UNITS" "$DONE_DECOMP_NAMES" "$DONE_OTHER_UNITS" ${DONE_DECOMP_UNIT_LIST[@]+"${DONE_DECOMP_UNIT_LIST[@]}"}
}

# The units of a restore of several from the one it stopped in (CUR_UNIT,
# row BEGUN of chosen.txt): that unit and the units after it, which it did
# not begin, in STOP_UNITS, and those after it, for showing, in NOT_BEGUN. A
# name unit_name_refused refuses is left out (no restore of several restores
# it). Nothing is written: a full disk calls this.
stop_units() {
  local row name i=0
  STOP_UNITS=("$CUR_UNIT")
  NOT_BEGUN=""
  [ -f "$WORK/chosen.txt" ] || return 0
  while IFS= read -r row; do
    i=$((i + 1))
    [ "$i" -gt "$BEGUN" ] || continue
    name=${row#*|}
    name=${name#*|}
    name=${name%%|*}
    ! unit_name_refused "$name" || continue
    STOP_UNITS+=("$name")
    NOT_BEGUN="${NOT_BEGUN:+$NOT_BEGUN, }$(safe_str "$name")"
  done <"$WORK/chosen.txt"
}

# The command that goes on with a restore of several units (each in
# DIR/NAME) from the unit it stopped in, and what it does, each line after
# $1 (item 363, Q110; R1): --unit NAME --to DIR/NAME when no unit is left
# after that one, --unit A --unit B ... --to DIR for more. The first unit's
# directory decides --overwrite: with this unit's damaged-file list in it the
# command continues from it, with none it restores the unit again.
continue_lines() { # <indent>
  local how=over
  stop_units
  if has_list "$CUR_UNIT"; then how=list; fi
  continue_command "$how" "${STOP_UNITS[@]}" || true
  printf '%s%s\n' "$1" "$REPLY"
  goes_on "$1" "$how" "unit $(safe_str "$CUR_UNIT")" "${NOT_BEGUN:+, and restores the unit(s) after it, which this run did not begin}"
}

# The command that restores units $2... of a restore of several, each in
# DIR/NAME, in REPLY: --unit NAME --to DIR/NAME for one, --unit A --unit B
# --to DIR for more (item 363, Q110). It carries the device (SELF) and every
# option of this run that shapes the next (--version, run_options). $1 says
# what the units' folders hold, and so what else it carries:
#   list   the damaged-file list of (at least) the first: it is gone on from,
#          and without --no-file-check (checked_run);
#   over   files, and no list or not in each: --overwrite, under which a list
#          is gone on from all the same, and --no-file-check as given;
#   new    nothing: --no-file-check as given;
#   check  as over, without --no-file-check.
# --overwrite is carried too when this run was given it. Each word is quoted
# as a shell reads it back (Q4). A word that holds a control byte is not
# printed: REPLY says so instead, and it returns 1. It writes nothing: a full
# disk calls it.
continue_command() { # <list|over|new|check> <unit>...
  local how=$1 cmd u
  shift
  { qword "$0" && qword "$DEVICE"; } || { continue_unprintable "$@"; return 1; }
  cmd="$SELF --restore --key KEY"
  for u; do
    qword "$u" || { continue_unprintable "$@"; return 1; }
    cmd="$cmd --unit $REPLY"
  done
  if [ $# -eq 1 ]; then u=$TO/$1; else u=$TO; fi
  qword "$u" || { continue_unprintable "$@"; return 1; }
  cmd="$cmd --to $REPLY"
  if [ -n "$VERSION" ]; then cmd="$cmd --version $VERSION"; fi
  run_options || { continue_unprintable "$@"; return 1; }
  cmd="$cmd$REPLY"
  case $how in over | new) if [ "$NO_FILE_CHECK" = 1 ]; then cmd="$cmd --no-file-check"; fi ;; esac
  case $how in over | check) cmd="$cmd --overwrite" ;; *) if [ "$OVERWRITE" = 1 ]; then cmd="$cmd --overwrite"; fi ;; esac
  REPLY=$cmd
}

continue_unprintable() { # <unit>...
  local u them="" to="--to as you gave it"
  for u; do them="${them:+$them, }$(safe_str "$u")"; done
  if [ $# -eq 1 ]; then to="--to as you gave it, followed by /$(safe_str "$1")"; fi
  REPLY="(no command is printed: the path of this script, TAPE_DEVICE, --to, --work or a unit's name holds a control byte, which a terminal does not show as it was typed. Run this script with --restore --key KEY, --unit for each of $them, $to, and the other options of this run.)"
}

# A --to that is the root of a unit an earlier run of this script restored
# short (its damaged-file list is in it) may have been given a recorded mode
# without owner write: it is opened to its owner, for the work directory and
# the sweep, and given that mode back (reseal) at the unit's end, or by the
# cleanup (r25-delta heir-res-1). So is one this user owns when the run writes
# straight into it: named paths, a repair, or one unit with --overwrite, which
# are the commands this script prints for a unit that has no list. No other
# --to is opened (r27-delta heir-verdict-1): not for --all, nor for several
# units, for which it is only the parent. A run of several units into such a folder opens it again
# for each, since each unit's end gives the mode back. Returns 1 when --to
# cannot be written.
open_to() {
  [ ! -w "$TO" ] || [ ! -x "$TO" ] || return 0
  local f there=0
  # The name is looked for by a glob too: a folder that may be read and not
  # searched shows it, and nothing in it can be tested.
  for f in "${TO%/}"/.tapectl-damaged-files.tx[t]; do
    [ "$f" = "${TO%/}/.tapectl-damaged-files.tx[t]" ] || there=1
  done
  [ "$there" = 1 ] || [ -f "$TO/.tapectl-damaged-files.txt" ] || { [ -O "$TO" ] && writes_into_to; } || return 1
  open_dir "$TO"
}

# Does this run write straight into --to, over what may be there? With no
# --unit and no --all the envelope must hold one unit, or the run is refused.
writes_into_to() {
  [ ${#PATHS[@]} -eq 0 ] && [ -z "$PATHS_FROM" ] || return 0
  [ "$OVERWRITE" = 1 ] && [ "$ALL" = 0 ] && [ ${#UNITS[@]} -le 1 ]
}

# The nearest folder above $1 that is there, --to at the last, in REPLY.
folder_above() { # <a path below --to>
  REPLY=${1%/*}
  while [ "$REPLY" != "$TO" ] && [ ! -e "$REPLY" ]; do REPLY=${REPLY%/*}; done
}

# A unit may be named under another (tv, then tv/s01), and is restored after
# it (the names are sorted) into a folder of the first one's root. That root,
# recorded without owner write, is opened to its owner for the new folder,
# and given its mode back (reseal) at the unit's end (r27-delta). --to itself
# is open_to's.
unseal_above() { # <the unit's folder, below --to>
  folder_above "$1"
  if [ "$REPLY" != "$TO" ] && [ -d "$REPLY" ] && { [ ! -w "$REPLY" ] || [ ! -x "$REPLY" ]; }; then open_dir "$REPLY" || true; fi
}

NOT_WRITABLE="the folder is not writable by this user, so give another --to, or make it writable first (chmod u+wx, by its owner)."

make_work_for_restore() {
  local m
  if ! dest_mkdir "$TO" 2>/dev/null; then
    # A --to not there yet, below a folder this user cannot write: one unit
    # alone into its place in a restore of several, for one, under a unit
    # whose root is recorded read-only (r29-5).
    m=${TO%/*}
    while [ -n "$m" ] && [ ! -e "$m" ]; do m=${m%/*}; done
    m=${m:-/}
    if [ -d "$m" ] && { [ ! -w "$m" ] || [ ! -x "$m" ]; }; then die "cannot create --to $(safe_str "$TO") in $(safe_str "$m"): $NOT_WRITABLE"; fi
    die "cannot create --to $(safe_str "$TO")"
  fi
  # Refused before anything is read from the tape: a --to this user cannot
  # write, unless an earlier run left it so (open_to). With --work on another
  # directory the work directory needs no room here, and a --to this user owns
  # is opened by the unit's restore (unseal).
  if ! open_to && { [ "${WORK_ARG:-$TO}" = "$TO" ] || [ ! -O "$TO" ]; }; then
    if [ "${WORK_ARG:-$TO}" = "$TO" ]; then m="cannot make a work directory in"; else m="cannot restore into"; fi
    die "$m $(safe_str "$TO"): $NOT_WRITABLE"
  fi
  sweep_dead_work "$TO"
  if [ -n "$WORK_ARG" ] && [ "$WORK_ARG" != "$TO" ]; then sweep_dead_work "$WORK_ARG"; fi
  make_work
  local a b
  if [ -z "$WORK_ARG" ]; then
    WORK_ON_DEST=1
  else
    a=$(disk_id "$WORK")
    b=$(disk_id "$TO")
    if [ -n "$a" ] && [ "$a" = "$b" ]; then WORK_ON_DEST=1; fi
  fi
}

# ---- the cross-volume index (--where, --find; volume-format-v3.md 1.5) ----

# Each envelope carries, as its last members, index/units.tsv (the tenant's
# units: every version and every tape holding it; the operator's: every
# tenant's) and, in a tenant envelope, index/paths.tsv (every path of those
# versions). Both are tab-separated text with a header naming the columns, and
# are read here with awk. The index is as of the moment its own tape was
# written: it never names a tape written after it, and a tape it names may
# since have been retired or erased. A column is found by its header name and a
# column this script does not know is ignored.

# The functions the index programs share: the escapes of 1.5 decoded by ONE
# left-to-right scan (never chained substitutions, which turn the escaped text
# of a backslash followed by t into a TAB), a printable form of a value (a path
# may hold a real newline, which would break one-row-per-line output and could
# forge a row: only what is printed is made visible; the match is on the
# decoded text), a human size, and the header-name column lookup.
AWK_INDEX_COMMON='
function unesc(s,    out, i, n, c, d) {
  if (index(s, "\\") == 0) return s
  out = ""
  n = length(s)
  for (i = 1; i <= n; i++) {
    c = substr(s, i, 1)
    if (c == "\\" && i < n) {
      d = substr(s, i + 1, 1)
      if (d == "t")  { out = out "\t"; i++; continue }
      if (d == "n")  { out = out "\n"; i++; continue }
      if (d == "r")  { out = out "\r"; i++; continue }
      if (d == "\\") { out = out "\\"; i++; continue }
    }
    out = out c
  }
  return out
}
function show(s,    out, i, n, c) {
  s = unesc(s)
  if (s !~ /[[:cntrl:]]/) return s
  out = ""
  n = length(s)
  for (i = 1; i <= n; i++) {
    c = substr(s, i, 1)
    if (c == "\t") out = out "\\t"
    else if (c == "\n") out = out "\\n"
    else if (c == "\r") out = out "\\r"
    else if (c ~ /[[:cntrl:]]/) out = out "?"
    else out = out c
  }
  return out
}
# The bytes of an escaped path (1.5): the decoder of AWK_UNESC, as a
# function. A backslash that is not one of the escapes is kept as it stands.
# A NUL byte is never made.
function bytes(s,    out, p, d, v) {
  if (index(s, "\\") == 0) return s
  out = ""
  while ((p = index(s, "\\")) > 0) {
    out = out substr(s, 1, p - 1)
    d = substr(s, p + 1, 1)
    if (d == "t") { out = out "\t"; s = substr(s, p + 2) }
    else if (d == "n") { out = out "\n"; s = substr(s, p + 2) }
    else if (d == "r") { out = out "\r"; s = substr(s, p + 2) }
    else if (d == "\\") { out = out "\\"; s = substr(s, p + 2) }
    else if (d == "x" && substr(s, p + 2, 2) ~ /^[0-9a-f][0-9a-f]$/) {
      v = (index("0123456789abcdef", substr(s, p + 2, 1)) - 1) * 16 + (index("0123456789abcdef", substr(s, p + 3, 1)) - 1)
      if (v > 0) out = out sprintf("%c", v)
      s = substr(s, p + 4)
    }
    else { out = out "\\"; s = substr(s, p + 1) }
  }
  return out s
}
# An escaped path as it is printed: a control byte that is still raw (1.5
# escapes only a TAB, a newline and a carriage return of them) is written
# \xHH, so none reaches the terminal, and --path takes the printed form back.
function vis(s,    out, i, n, c) {
  if (s !~ /[[:cntrl:]]/) return s
  if (!vis_ready) {
    for (i = 1; i < 32; i++) vis_code[sprintf("%c", i)] = i
    vis_code[sprintf("%c", 127)] = 127
    vis_ready = 1
  }
  out = ""
  n = length(s)
  for (i = 1; i <= n; i++) {
    c = substr(s, i, 1)
    if (c ~ /[[:cntrl:]]/) out = out sprintf("\\x%02x", vis_code[c])
    else out = out c
  }
  return out
}
# A path as the index writes it, which is as the file table writes it:
# already escaped (a backslash is \\, a TAB \t, a newline \n, a carriage
# return \r, a byte that is not UTF-8 \xHH), so it is printed as it stands,
# but for a raw control byte, written \xHH (vis), as --list writes it.
function showpath(s) {
  return vis(s)
}
function human(b) {
  if (b !~ /^[0-9]+$/) return "size not known"
  if (b + 0 >= 1073741824) return sprintf("%.1f GiB", b / 1073741824)
  if (b + 0 >= 1048576) return sprintf("%.1f MiB", b / 1048576)
  return sprintf("%.1f KiB", b / 1024)
}
function header(line, names,    n, f, i) {
  n = split(line, f, "\t")
  for (i = 1; i <= n; i++) names[f[i]] = i
  return n
}
function val(f, names, key) {
  if (!(key in names)) return ""
  return f[names[key]]
}
function nk(s) {
  return (s == "") ? "not known" : s
}
function range_here(row, names,    f, line, q, key) {
  if (!range_read) {
    range_read = 1
    f = ENVIRON["INDEX_RANGE"]
    if (f != "") {
      while ((getline line < f) > 0) {
        split(line, q, "\t")
        rangev[q[1] "\t" q[2]] = q[3] "\t" q[4]
      }
      close(f)
    }
  }
  if (val(row, names, "state") != "this-tape") return ""
  key = val(row, names, "unit_uuid") "\t" val(row, names, "version")
  return (key in rangev) ? rangev[key] : ""
}
function partial(first, last, count) {
  if (first !~ /^[0-9]+$/ || last !~ /^[0-9]+$/ || count !~ /^[0-9]+$/) return 0
  return (first + 0 != 1 || last + 0 != count + 0)
}
function note_partial(    f) {
  f = ENVIRON["INDEX_PARTIAL"]
  if (f == "" || partial_noted) return
  partial_noted = 1
  print "1" >> f
  close(f)
}
function holder(row, names,    state, sealed, first, last, count, st, s, run, q, part) {
  state = show(val(row, names, "state"))
  sealed = show(val(row, names, "sealed_at"))
  first = show(val(row, names, "first_slice"))
  last = show(val(row, names, "last_slice"))
  count = show(val(row, names, "num_slices"))
  run = range_here(row, names)
  if (run != "") { split(run, q, "\t"); first = q[1]; last = q[2] }
  part = (run != "" || partial(first, last, count))
  if (state == "this-tape") st = "this tape"
  else if (state == "sealed") st = (sealed == "") ? "sealed" : "sealed " sealed
  else if (state == "quarantined") {
    st = "QUARANTINED: a verify proved this medium bad, it may still read in part"
    if (sealed != "") st = st "; sealed " sealed
  }
  else st = (state == "") ? "state not known" : "state " state
  if (part) { st = st ", a range: not the whole version"; note_partial() }
  s = "    tape " nk(show(val(row, names, "volume"))) "  (" st ")"
  if (first != "" && last != "") s = s "  slices " first "-" last (count == "" ? "" : " of " count)
  else if (run != "") s = s "  no slice of it is on this tape (it ended before them)"
  s = s "\n        volume uuid " nk(show(val(row, names, "volume_uuid")))
  s = s "; cartridge serial " nk(show(val(row, names, "cartridge_serial")))
  s = s "; generation " nk(show(val(row, names, "generation")))
  return s
}
'

# The versions an envelope MANIFEST.toml lists that this tape holds only some
# of (a range; every unit continues, so a version can end on this tape's seal),
# by which of each block's slices the tape holds: a slice with no
# tape_position is on another tape, one whose tape_position is after k (the
# seal's ended_after, or empty) is not on this one, the others are here. Each
# such version is appended to the file RANGE_OUT as: uuid TAB version TAB first
# TAB last TAB slices (the first and last slice number here, empty when none,
# and how many slices the block lists). uuid and snapshot_version are read in
# the [[units]] head only.
AWK_RANGE_VERSIONS='
function slice_done() {
  if (in_s && num != "") {
    n++
    if (tp == "") away++
    else if (k != "" && tp + 0 > k + 0) past++
    else { here++; if (first == "") first = num; last = num }
  }
  num = ""; tp = ""
}
function done_block() {
  slice_done()
  if (inblk && id != "" && away + past > 0 && rf != "") printf "%s\t%s\t%s\t%s\t%s\n", id, v, first, last, n >> rf
  inblk = 0; id = ""; v = ""; in_s = 0
  n = 0; here = 0; away = 0; past = 0; first = ""; last = ""
}
BEGIN { rf = ENVIRON["RANGE_OUT"] }
/^\[\[units\]\]/ { done_block(); inblk = 1; in_head = 1; next }
/^\[\[units\.slices\]\]/ { slice_done(); in_head = 0; in_s = inblk; next }
/^\[/ { slice_done(); in_head = 0; in_s = 0 }
in_head && /^uuid = / { id = $3; gsub(/"/, "", id) }
in_head && /^snapshot_version = / { v = $3 + 0 }
in_s && /^number = / { num = $3 }
in_s && /^tape_position = / { tp = $3 }
END { done_block(); if (rf != "") close(rf) }
'

# --where UNIT over one index/units.tsv: every row for the unit, grouped by
# version, with the slice range and count, the bytes, and each holding tape.
# The unit name comes in through WHERE_UNIT in the environment, never -v, which
# would process the backslashes of an escaped name; it is compared with the
# DECODED unit column. Every unit name seen is appended to the file WHERE_KNOWN,
# so a miss can list what the index does hold. WHERE_TENANT names the tenant of
# a tenant envelope, whose rows carry no tenant column. Exit status 0 when the
# unit has rows, 1 when it has none, 2 when the file lacks the unit or version
# column.
AWK_INDEX_WHERE='
BEGIN {
  FS = "\t"
  want = ENVIRON["WHERE_UNIT"]
  known = ENVIRON["WHERE_KNOWN"]
  tenant = ENVIRON["WHERE_TENANT"]
}
NR == 1 {
  header($0, h)
  if (!("unit" in h) || !("version" in h)) { bad = 1; exit 2 }
  next
}
{
  split($0, f, "\t")
  u = unesc(val(f, h, "unit"))
  if (!(u in seen)) { seen[u] = 1; print show(val(f, h, "unit")) >> known }
  # Text compared as text: a field that looks like a number would otherwise
  # be compared as one (7 and 007, 1.1 and 1.10 equal under gawk and mawk).
  if ((u "") != (want "")) next
  found = 1
  t = ("tenant" in h) ? val(f, h, "tenant") : tenant
  if (!started || (t "") != (lastt "")) {
    if (started) print ""
    print "Unit " show(val(f, h, "unit")) (t == "" ? "" : " (tenant " show(t) ")") ":"
    started = 1; lastt = t; lastv = ""; vseen = 0
  }
  v = val(f, h, "version")
  if (!vseen || (v "") != (lastv "")) {
    print ""
    print "  Version " show(v) ": " show(val(f, h, "num_slices")) " slice(s), " human(val(f, h, "version_bytes")) " (" show(val(f, h, "version_bytes")) " bytes); unit uuid " nk(show(val(f, h, "unit_uuid")))
    lastv = v; vseen = 1
  }
  print holder(f, h)
}
END {
  if (bad) exit 2
  exit(found ? 0 : 1)
}
'

# --where --all over one index/units.tsv: EVERY unit the index names, with no
# limit, so an heir can enumerate a box. The whole file is read before anything
# is printed, and no row order is relied on: a unit deleted and made again under
# one name is two units with two uuids whose rows interleave, so a unit is keyed
# by tenant, name AND unit uuid, in the order first seen, and its newest version
# is the highest by NUMBER (never by text, where 9 follows 10). For each unit it
# prints the newest version, whether this tape holds it whole, and every version
# with each tape that holds it. ALL_TENANT names the tenant of a tenant
# envelope. Two files are written for the caller, who prints a summary before the
# listing: ALL_COUNTS gets "UNITS ON_THIS_TAPE", and ALL_ABSENT gets, appended,
# one line for each unit whose newest version this tape does not hold whole,
# with the tapes that do. Exit status 0 when the file has units, 1 when it has
# none, 2 when it lacks the unit or version column.
AWK_INDEX_ALL='
function holders_of(k,    j, r, s, lab, st, run, q) {
  s = ""
  for (j = 1; j <= rows[k]; j++) {
    split(row[k, j], r, "\t")
    lab = nk(show(val(r, h, "volume")))
    st = val(r, h, "state")
    run = range_here(r, h)
    if (run != "") {
      split(run, q, "\t")
      lab = lab (q[1] == "" ? " (this tape: no slice of it)" : " (this tape: slices " q[1] "-" q[2] " only)")
    }
    else if (st == "this-tape") lab = lab " (this tape)"
    else if (st == "quarantined") lab = lab " (QUARANTINED)"
    if (st != "this-tape" && partial(val(r, h, "first_slice"), val(r, h, "last_slice"), val(r, h, "num_slices")))
      lab = lab " (slices " show(val(r, h, "first_slice")) "-" show(val(r, h, "last_slice")) " only)"
    s = s (s == "" ? "" : ", ") lab
  }
  return (s == "") ? "no tape the index lists" : s
}
BEGIN {
  FS = "\t"
  tenant = ENVIRON["ALL_TENANT"]
  counts = ENVIRON["ALL_COUNTS"]
  absent = ENVIRON["ALL_ABSENT"]
}
NR == 1 {
  header($0, h)
  if (!("unit" in h) || !("version" in h)) { bad = 1; exit 2 }
  next
}
$0 == "" { next }
{
  split($0, f, "\t")
  t = ("tenant" in h) ? val(f, h, "tenant") : tenant
  id = val(f, h, "unit_uuid")
  g = unesc(t) SUBSEP unesc(val(f, h, "unit")) SUBSEP id
  if (!(g in gnum)) { gnum[g] = ++ng; gten[ng] = t; gunit[ng] = val(f, h, "unit") }
  n = gnum[g]
  v = val(f, h, "version") + 0
  k = n SUBSEP v
  if (!(k in rows)) {
    rows[k] = 0
    nver[n]++
    ver[n, nver[n]] = v
    vtext[k] = val(f, h, "version")
    vslices[k] = val(f, h, "num_slices")
    vbytes[k] = val(f, h, "version_bytes")
    vuuid[k] = id
  }
  rows[k]++
  row[k, rows[k]] = $0
  if (val(f, h, "state") == "this-tape" && range_here(f, h) == "") here[k] = 1
}
END {
  if (bad) exit 2
  for (n = 1; n <= ng; n++) {
    c = nver[n]
    for (i = 1; i <= c; i++) vs[i] = ver[n, i]
    for (i = 2; i <= c; i++) {
      x = vs[i]
      for (j = i - 1; j >= 1 && vs[j] > x; j--) vs[j + 1] = vs[j]
      vs[j + 1] = x
    }
    newest = vs[c]
    kn = n SUBSEP newest
    who = (gten[n] == "") ? "" : " (tenant " show(gten[n]) ")"
    onhere = (kn in here)
    if (onhere) tothere++
    print "Unit " show(gunit[n]) who ": newest version " show(vtext[kn]) ", " (onhere ? "on this tape" : "NOT on this tape (whole)")
    if (!onhere) printf "    %s%s, version %s, unit uuid %s: %s\n", show(gunit[n]), who, show(vtext[kn]), nk(show(vuuid[kn])), holders_of(kn) >> absent
    for (i = 1; i <= c; i++) {
      k = n SUBSEP vs[i]
      if (i > 1) print ""
      print "  Version " show(vtext[k]) (vs[i] == newest ? " (newest)" : "") ": " show(vslices[k]) " slice(s), " human(vbytes[k]) " (" show(vbytes[k]) " bytes); unit uuid " nk(show(vuuid[k]))
      for (j = 1; j <= rows[k]; j++) {
        split(row[k, j], r, "\t")
        print holder(r, h)
      }
    }
    print ""
  }
  print ng + 0, tothere + 0 > counts
  close(counts)
  close(absent)
  exit(ng > 0 ? 0 : 1)
}
'

# --find TEXT over one tenant envelope: FIND_UNITS is its index/units.tsv (or
# /dev/null), the program input its index/paths.tsv. Prints the rows whose
# path, decoded to its bytes (bytes(): 1.5's one escape), contains the text in
# FIND_TEXT decoded the same way, so TEXT is written as --list prints a path
# (index(), not a pattern),
# at most FIND_LIMIT of them, each as unit, version, kind, size and path, then
# the tapes holding each printed version. FIND_WHO names the envelope. The
# numbers printed and matched are written to the file FIND_COUNTS, so the
# caller can say how many matches it did not print and share one limit across
# envelopes. Exit status 2 when paths.tsv lacks a unit, version or path column.
AWK_INDEX_FIND='
BEGIN {
  FS = "\t"
  needle = bytes(ENVIRON["FIND_TEXT"])
  # A text that decodes to nothing (\x00 alone) is in no path.
  none = (needle == "" && ENVIRON["FIND_TEXT"] != "")
  limit = ENVIRON["FIND_LIMIT"] + 0
  uf = ENVIRON["FIND_UNITS"]
  cf = ENVIRON["FIND_COUNTS"]
  who = ENVIRON["FIND_WHO"]
  if ((getline line < uf) > 0) {
    header(line, uh)
    while ((getline line < uf) > 0) {
      split(line, r, "\t")
      k = unesc(val(r, uh, "unit")) SUBSEP val(r, uh, "version")
      nh[k]++
      hold[k, nh[k]] = line
    }
  }
  close(uf)
}
NR == 1 {
  header($0, ph)
  if (!("unit" in ph) || !("version" in ph) || !("path" in ph)) { bad = 1; exit 2 }
  next
}
{
  p = $(ph["path"])
  if (none || index(bytes(p), needle) == 0) next
  total++
  if (shown >= limit) next
  shown++
  if (shown == 1) print "In the index of " who ":"
  us = $(ph["unit"])
  vs = $(ph["version"])
  printf "  %s  v%s  %s  %s bytes  %s\n", show(us), show(vs), (("kind" in ph) ? show($(ph["kind"])) : "?"), (("size_bytes" in ph) ? show($(ph["size_bytes"])) : "?"), showpath(p)
  k = unesc(us) SUBSEP vs
  if (!(k in want)) { want[k] = 1; order[++nord] = k; dunit[k] = show(us); dver[k] = show(vs) }
}
END {
  if (bad) exit 2
  for (i = 1; i <= nord; i++) {
    k = order[i]
    print ""
    print "  Tapes holding " dunit[k] " version " dver[k] ":"
    if (nh[k] + 0 == 0) print "    none is listed in this envelope"
    for (j = 1; j <= nh[k]; j++) {
      split(hold[k, j], r, "\t")
      print holder(r, uh)
    }
  }
  print shown + 0, total + 0 > cf
  close(cf)
}
'

INDEX_OPENED=0
INDEX_HAD=0

# The versions an opened envelope lists that this tape holds only some of, to
# $WORK/range.versions (see AWK_RANGE_VERSIONS). The index programs never print
# the loaded tape as a holder of the whole of such a version.
note_range_versions() { # <envelope dir>
  [ -f "$1/MANIFEST.toml" ] || return 0
  RANGE_OUT="$WORK/range.versions" awk -v k="$ENDED_AFTER" "$AWK_RANGE_VERSIONS" "$1/MANIFEST.toml"
}

# The line after a listing that printed a holder of only some slices of a
# version.
note_range_holders() {
  [ -s "$WORK/partial.flag" ] || return 0
  say "A holder marked 'a range' holds only the slices it names of that version, and is not a copy of it"
  say "on its own: a restore of the whole version needs every slice, 1 to the last, in slice order, from the"
  say "tapes that hold them. That tape alone restores the files whose slices it holds whole and lists the rest."
}

index_banner() {
  say ""
  say "Index read from tape: $(safe_str "${LABEL:-<unreadable>}") (written $(safe_str "${CREATED_AT:-unknown}"))"
  say "An index is as of the moment its own tape was written. It never names a tape written"
  say "after it, and a tape it names may since have been retired or erased. The newest tape"
  say "you hold has the most complete index: if this is not it, run this on that one."
}

# A tape with no index says so and points at what it can do. Exit 1: the answer
# is not on this tape.
die_no_index() {
  say ""
  say "This tape carries no index, and nothing on this tape says where a unit's other versions"
  say "or copies are. What this tape can tell you about itself:"
  say "  $SELF --find-envelope --key KEY     the units, versions and slices it holds"
  say "  $SELF --list --key KEY              the files of a unit (add --unit NAME)"
  say "For another tape, load it and run its own RESTORE.sh the same way; a tape written later"
  say "can answer for all the tapes written before it."
  exit 1
}

# The envelopes the key opened: collect each one's units.tsv (the operator's
# lists every tenant's units, so it alone is read when it opened) and note the
# versions of the loaded tape that are only a range.
WHERE_FILES=()
WHERE_TENANTS=()
WHERE_OPERATOR=""
collect_index_files() {
  local pos d ty who
  WHERE_FILES=()
  WHERE_TENANTS=()
  WHERE_OPERATOR=""
  : >"$WORK/range.versions"
  rm -f "$WORK/partial.flag"
  for pos in $OPENED; do
    d="$WORK/env.$pos"
    INDEX_OPENED=$((INDEX_OPENED + 1))
    note_range_versions "$d"
    ty=$(file_type_at "$pos" "$FILES_TXT")
    if [ -f "$d/index/units.tsv" ]; then
      INDEX_HAD=$((INDEX_HAD + 1))
      case $ty in
      operator_envelope*) WHERE_OPERATOR="$d/index/units.tsv" ;;
      *)
        who=$(toml_val "$d/MANIFEST.toml" tenant 2>/dev/null || true)
        WHERE_FILES+=("$d/index/units.tsv")
        WHERE_TENANTS+=("$who")
        ;;
      esac
    fi
  done
  if [ -n "$WHERE_OPERATOR" ]; then
    WHERE_FILES=("$WHERE_OPERATOR")
    WHERE_TENANTS=("")
  fi
}

# --where --all: every unit the index names, with no limit. The awk reads each
# index file whole and writes the totals and the units whose newest version this
# tape does not hold to two files, so the summary can come before the listing.
where_every_unit() {
  local i f rc n a total=0 here=0
  : >"$WORK/all.absent"
  : >"$WORK/all.out"
  for ((i = 0; i < ${#WHERE_FILES[@]}; i++)); do
    f=${WHERE_FILES[$i]}
    : >"$WORK/all.counts"
    rc=0
    ALL_TENANT="${WHERE_TENANTS[$i]}" ALL_COUNTS="$WORK/all.counts" ALL_ABSENT="$WORK/all.absent" \
      INDEX_RANGE="$WORK/range.versions" INDEX_PARTIAL="$WORK/partial.flag" \
      awk "$AWK_INDEX_COMMON $AWK_INDEX_ALL" "$f" >>"$WORK/all.out" || rc=$?
    case "$rc" in
    0 | 1)
      n="" a=""
      read -r n a <"$WORK/all.counts" || true
      if is_uint "$n" && is_uint "$a"; then
        total=$((total + n))
        here=$((here + a))
      fi
      ;;
    *) warn "an index in this tape's envelopes has no unit or version column, so this script cannot read it." ;;
    esac
  done
  if [ "$total" -eq 0 ]; then
    say "This index names no unit."
    exit 1
  fi
  say "$total unit(s) in this index; this tape holds the newest version of $here of them whole."
  if [ -s "$WORK/all.absent" ]; then
    say ""
    say "The newest version of these is NOT on this tape whole (unit, version, unit uuid, the tapes that hold it):"
    cat "$WORK/all.absent"
  fi
  say ""
  say "Every unit the index names, with every version and every tape that holds it:"
  say ""
  cat "$WORK/all.out"
  say "A holder marked 'this tape' is the tape you have loaded. For any other, find the cartridge"
  say "by its label or its chip serial, load it, and use the RESTORE.sh stored on that tape."
  note_range_holders
}

do_where() {
  establish
  envelope_space_check
  open_envelopes
  collect_index_files
  local i rc f found=0
  index_banner
  say ""
  [ "$INDEX_HAD" -gt 0 ] || die_no_index
  if [ "$WHERE_UNIT" = --all ]; then
    where_every_unit
    return 0
  fi
  : >"$WORK/where.known"
  for ((i = 0; i < ${#WHERE_FILES[@]}; i++)); do
    f=${WHERE_FILES[$i]}
    rc=0
    WHERE_UNIT="$WHERE_UNIT" WHERE_KNOWN="$WORK/where.known" WHERE_TENANT="${WHERE_TENANTS[$i]}" \
      INDEX_RANGE="$WORK/range.versions" INDEX_PARTIAL="$WORK/partial.flag" \
      awk "$AWK_INDEX_COMMON $AWK_INDEX_WHERE" "$f" || rc=$?
    case "$rc" in
    0) found=1 ;;
    1) ;;
    *) warn "an index in this tape's envelopes has no unit or version column, so this script cannot read it." ;;
    esac
  done
  if [ "$found" = 0 ]; then
    say ""
    say "No unit named '$(safe_str "$WHERE_UNIT")' is in this index."
    if [ -s "$WORK/where.known" ]; then
      say "It names these units (all of them; each one's newest version and holders:"
      say "  $SELF --where --all --key KEY):"
      sort -u "$WORK/where.known" | sed 's/^/    /'
    fi
    if [ -z "$WHERE_OPERATOR" ]; then
      say "A tenant's key opens that tenant's index only; the operator or escrow key opens the"
      say "index of every tenant."
    fi
    exit 1
  fi
  say ""
  say "A holder marked 'this tape' is the tape you have loaded. For any other, find the cartridge"
  say "by its label or its chip serial, load it, and use the RESTORE.sh stored on that tape."
  note_range_holders
}

# The text given, with a TAB, newline or carriage return written out, so a
# message about it stays on its own line, and any other control byte written
# \xHH, as --list writes it, so none reaches the terminal raw.
visible_text() { # <text>
  local t=$1 out="" c i
  t=${t//$'\t'/\\t}
  t=${t//$'\n'/\\n}
  t=${t//$'\r'/\\r}
  case $t in
  *[[:cntrl:]]*) ;;
  *)
    printf '%s' "$t"
    return 0
    ;;
  esac
  for ((i = 0; i < ${#t}; i++)); do
    c=${t:i:1}
    case $c in
    [[:cntrl:]]) printf -v c '\\x%02x' "'$c" ;;
    esac
    out+=$c
  done
  printf '%s' "$out"
}

# --find: the matches of each tenant envelope's paths.tsv, kept in a file so
# the banner can come first. One limit is shared by every envelope.
FIND_LEFT=50
FIND_SHOWN=0
FIND_TOTAL=0
find_in_envelope() { # <position>
  local pos=$1 d="$WORK/env.$1" u who shown total
  INDEX_OPENED=$((INDEX_OPENED + 1))
  note_range_versions "$d"
  if [ -f "$d/index/units.tsv" ] || [ -f "$d/index/paths.tsv" ]; then
    INDEX_HAD=$((INDEX_HAD + 1))
  fi
  if [ -f "$d/index/paths.tsv" ]; then
    u="$d/index/units.tsv"
    [ -f "$u" ] || u=/dev/null
    who=$(toml_val "$d/MANIFEST.toml" tenant 2>/dev/null || true)
    : >"$WORK/find.counts"
    FIND_TEXT="$FIND_TEXT" FIND_LIMIT="$FIND_LEFT" FIND_UNITS="$u" FIND_COUNTS="$WORK/find.counts" \
      FIND_WHO="tenant $(safe_str "$who")" INDEX_RANGE="$WORK/range.versions" INDEX_PARTIAL="$WORK/partial.flag" \
      awk "$AWK_INDEX_COMMON $AWK_INDEX_FIND" "$d/index/paths.tsv" >>"$WORK/find.out" || {
      warn "the index in the envelope at file $pos has no unit, version or path column, so this script cannot read it."
      : >"$WORK/find.counts"
    }
    shown=0
    total=0
    read -r shown total <"$WORK/find.counts" || true
    if is_uint "$shown" && is_uint "$total"; then
      FIND_SHOWN=$((FIND_SHOWN + shown))
      FIND_TOTAL=$((FIND_TOTAL + total))
      FIND_LEFT=$((FIND_LEFT - shown))
    fi
  fi
}

# A tenant's envelope no copy of which is whole was not searched, so what was
# found, or not, is not the whole answer. Whether the key given would have
# opened it is not known.
note_unsearched() {
  [ "$UNSEARCHED" -gt 0 ] || return 0
  say ""
  say "$UNSEARCHED envelope(s) on this tape are DAMAGED (see the WARNING and NOTE lines above), and the paths listed in them were"
  say "NOT searched. If one of them may hold the unit you look for, run this again on another copy of this tape."
}

do_find() {
  local pos
  : >"$WORK/find.out"
  : >"$WORK/range.versions"
  rm -f "$WORK/partial.flag"
  establish
  envelope_space_check
  open_envelopes
  for pos in $OPENED; do find_in_envelope "$pos"; done
  index_banner
  [ "$INDEX_HAD" -gt 0 ] || die_no_index
  if [ "$FIND_TOTAL" -eq 0 ]; then
    say ""
    say "No path in this index contains '$(visible_text "$FIND_TEXT")'. (The text is matched as it stands, not as a"
    say "pattern, and capitals matter. A path is relative to its unit's root.)"
    note_unsearched
    exit 1
  fi
  say ""
  say "Paths containing '$(visible_text "$FIND_TEXT")' (unit, version, kind, size, path; kind is d directory,"
  say "f file, l symlink, s special). A path is written as --list writes it, which is the form --path"
  say "takes: a backslash is \\\\, a TAB \\t, a newline \\n, a carriage return \\r, and a byte that is not UTF-8, or a control"
  say "byte, \\xHH. TEXT is matched in that form too."
  say ""
  cat "$WORK/find.out"
  say ""
  if [ "$FIND_TOTAL" -gt "$FIND_SHOWN" ]; then
    say "$((FIND_TOTAL - FIND_SHOWN)) more match(es) are not shown: this prints the first $FIND_SHOWN. Give more of"
    say "the path to narrow it."
  fi
  note_range_holders
  say "To restore one of these from the tape that holds it:"
  say "  $SELF --restore --key KEY --unit UNIT --path PATH --to /your/destination"
  note_unsearched
}

# ---- main ----

trap cleanup EXIT
case $MODE in
restore) do_restore ;;
*)
  make_work
  case $MODE in
  info) do_info ;;
  verify) do_verify ;;
  find-envelope) do_find_envelope ;;
  list) do_list ;;
  where) do_where ;;
  find) do_find ;;
  esac
  ;;
esac
