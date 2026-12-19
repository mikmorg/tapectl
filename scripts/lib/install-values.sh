# shellcheck shell=bash
# shellcheck disable=SC2034  # IV_WHY, IO_* and IONICE_ARGS are the callers' to read
#
# install-values.sh — the one definition of the values the installer refuses
# (ADR-0012 Q109, review14 F1/F2; review13 A1).
#
# scripts/install-systemd.sh bakes the service user, the homes, the backup
# directory, the binary path and the tape-priority knobs into the systemd units
# and the wrapper tapectl-op. Some values cannot be carried there, and it
# refuses them. scripts/first-run.sh asks the same question before step 1,
# with the values it will hand step 14, so a value step 14 would refuse is
# refused before the home, the keys, the Heir Kit and the first tape are made
# with it (and before --upgrade swaps the binary). Both source this file, so
# the two cannot drift: first-run.sh's own copy of the ionice check had
# (review14 F2).
#
# install_values_check [--user NAME] [--svc-home DIR] [--home DIR]...
#                      [--backup-dir DIR] [--bin PATH] [--tape-priority NICE IONICE]
#   Every option is checked only when given; an empty value is "not given" and
#   passes (first-run.sh's BACKUP_DIR and TAPECTL are empty until chosen).
#   --home may be given more than once: each is a tapectl home, and the backup
#   directory may sit inside none of them. On the first refusal it sets
#   IV_WHY to the reason and returns 1; else it returns 0. --tape-priority
#   also sets IO_CLASS, IO_PRIO and IO_CLASS_NAME (ionice's numbers and
#   systemd's class name) and IONICE_ARGS, the normalised '-cN -nM'.
#
# It never exits and never calls die(): the caller refuses through its own
# (install-systemd.sh exits 1, first-run.sh's argument refusals exit 2). Call
# it in the caller's own shell, never inside $( ), or IO_* are lost. No `set
# -euo pipefail` prologue, so a test can source it directly.

IV_WHY=""
IO_CLASS=""; IO_PRIO=""; IO_CLASS_NAME=""; IONICE_ARGS=""

# What a refusal of a path says to do. A home or backup directory that already
# holds data under a refused name has to move: no unit can name it.
IV_PATH_REMEDY="Use a path without it. A tapectl home or backup directory that already exists under this name has to be moved to one first (docs/install.md §7)"

# iv_path WHAT PATH ABSOLUTE: one path's refusals. ABSOLUTE=1 requires a leading /.
iv_path() {
  local what="$1" p="$2" abs="$3"
  [ -n "$p" ] || return 0
  if [ "$abs" = 1 ]; then
    case "$p" in
      /*) ;;
      *) IV_WHY="$what '$p' must be an absolute path, starting with /: the units run from / and systemd ignores a relative path in ReadWritePaths=, so it would never be the directory meant (and tapectl refuses a relative home)"; return 1 ;;
    esac
  fi
  case "$p" in
    *[[:space:]]*) IV_WHY="$what '$p' contains whitespace, which systemd's Environment= and ReadWritePaths= would split. $IV_PATH_REMEDY"; return 1 ;;
  esac
  case "$p" in
    *\'* | *\"* | *%*) IV_WHY="$what '$p' contains a quote or %, which systemd reads in Environment= and ReadWritePaths= (quotes are stripped or drop the line, % expands as a specifier), and the wrapper tapectl-op bakes paths inside single quotes. $IV_PATH_REMEDY"; return 1 ;;
  esac
  case "$p" in
    *\|* | *\&* | *\\*) IV_WHY="$what '$p' contains | & or \\, which the unit rendering cannot carry (the installer substitutes it into the units with sed). $IV_PATH_REMEDY"; return 1 ;;
  esac
  return 0
}

# iv_name WHAT VALUE: the service user's and the binary path's refusals. Both
# are baked into tapectl-op as shell text and into the units.
iv_name() {
  local what="$1" v="$2"
  [ -n "$v" ] || return 0
  case "$v" in
    *[[:space:]]*) IV_WHY="$what '$v' contains whitespace, which systemd's Environment= would split. Use one without it"; return 1 ;;
  esac
  case "$v" in
    *\'* | *\"* | *%*) IV_WHY="$what '$v' contains a quote or %, which systemd reads in Environment= (quotes are stripped or drop the line, % expands as a specifier), and the wrapper tapectl-op bakes it as shell text. Use one without it"; return 1 ;;
  esac
  case "$v" in
    *\\* | *\$* | *\`* | *\|* | *\&*) IV_WHY="$what '$v' may not contain a backslash, \$, a backtick, | or &: it is baked into the wrapper tapectl-op as shell text and into the units with sed. Use one without them"; return 1 ;;
  esac
  return 0
}

# iv_tape_priority NICE IONICE: TAPE_NICE / --tape-nice and TAPE_IONICE /
# --tape-ionice in the shapes nice(1), ionice(1) and systemd all accept
# (issue #432). IONICE is read only when NICE raises: with NICE empty nothing
# is raised, and step 13 and tapectl-op never run ionice.
iv_tape_priority() {
  local nice="$1" ionice="$2" a words=()
  IO_CLASS=""; IO_PRIO=""; IO_CLASS_NAME=""; IONICE_ARGS=""
  case "$nice" in
    '' | [0-9] | 1[0-9] | -[0-9] | -1[0-9] | -20) ;;
    *) IV_WHY="TAPE_NICE / --tape-nice must be an integer from -20 to 19, or empty to turn the raise off; got '$nice'"; return 1 ;;
  esac
  { [ -n "$nice" ] && [ -n "$ionice" ]; } || return 0
  # Split on whitespace, never globbed: it is a list of ionice arguments.
  read -r -a words <<<"$ionice"
  set -- "${words[@]}"
  while [ $# -gt 0 ]; do
    a="$1"
    case "$a" in
      -c) [ $# -ge 2 ] || { IV_WHY="TAPE_IONICE / --tape-ionice: -c needs a class, in '$ionice'"; return 1; }; IO_CLASS="$2"; shift 2 ;;
      -c[0-9]) IO_CLASS="${a#-c}"; shift ;;
      -n) [ $# -ge 2 ] || { IV_WHY="TAPE_IONICE / --tape-ionice: -n needs a level, in '$ionice'"; return 1; }; IO_PRIO="$2"; shift 2 ;;
      -n[0-9]) IO_PRIO="${a#-n}"; shift ;;
      *) IV_WHY="TAPE_IONICE / --tape-ionice takes only -c CLASS and -n LEVEL (e.g. '-c2 -n0'), got '$a' in '$ionice'"; return 1 ;;
    esac
  done
  case "$IO_CLASS" in
    1 | 2 | 3) ;;
    *) IV_WHY="TAPE_IONICE / --tape-ionice needs -c 1 (realtime), 2 (best-effort) or 3 (idle), got '${IO_CLASS:-none}' in '$ionice'"; return 1 ;;
  esac
  case "$IO_PRIO" in
    '') [ "$IO_CLASS" = 3 ] || { IV_WHY="TAPE_IONICE / --tape-ionice class $IO_CLASS needs -n LEVEL (0-7), in '$ionice'"; return 1; } ;;
    [0-7]) [ "$IO_CLASS" != 3 ] || { IV_WHY="TAPE_IONICE / --tape-ionice: class 3 (idle) takes no -n level, in '$ionice'"; return 1; } ;;
    *) IV_WHY="TAPE_IONICE / --tape-ionice -n must be 0-7, got '$IO_PRIO' in '$ionice'"; return 1 ;;
  esac
  case "$IO_CLASS" in 1) IO_CLASS_NAME=realtime ;; 2) IO_CLASS_NAME=best-effort ;; 3) IO_CLASS_NAME=idle ;; esac
  IONICE_ARGS="-c$IO_CLASS${IO_PRIO:+ -n$IO_PRIO}"
  return 0
}

install_values_check() {
  local user="" svc_home="" backup="" bin="" homes=() h nice="" ionice="" prio=0
  IV_WHY=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --user) user="$2"; shift 2 ;;
      --svc-home) svc_home="$2"; shift 2 ;;
      --home) homes+=("$2"); shift 2 ;;
      --backup-dir) backup="$2"; shift 2 ;;
      --bin) bin="$2"; shift 2 ;;
      --tape-priority) prio=1; nice="$2"; ionice="$3"; shift 3 ;;
      *) IV_WHY="install_values_check: unknown option '$1'"; return 1 ;;
    esac
  done
  if [ "$prio" = 1 ]; then iv_tape_priority "$nice" "$ionice" || return 1; fi
  iv_name "the service user" "$user" || return 1
  iv_name "the tapectl binary path" "$bin" || return 1
  iv_path "the service user's home" "$svc_home" 0 || return 1
  for h in ${homes[@]+"${homes[@]}"}; do iv_path "the tapectl home" "$h" 1 || return 1; done
  iv_path "the backup directory" "$backup" 1 || return 1
  if [ -n "$backup" ]; then
    for h in ${homes[@]+"${homes[@]}"}; do
      h="${h%/}"
      [ -n "$h" ] || continue
      case "$backup" in
        "$h" | "$h"/*) IV_WHY="the backup directory $backup is inside the tapectl home $h: a backup on the disk that holds the original is not a backup. Put it outside the home, on a second disk (--backup-dir, or BACKUP_DIR in the profile)"; return 1 ;;
      esac
    done
  fi
  return 0
}
