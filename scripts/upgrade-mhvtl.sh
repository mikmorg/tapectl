#!/usr/bin/env bash
# upgrade-mhvtl.sh: a package-to-package upgrade and its way back, on a real
# machine against mhvtl (the 2.6.0 plan's sections 7.1 and 11, leg 4;
# docs/design/v2.6-install-plan.md). scripts/package-mhvtl.sh runs it as its last
# part; it works on the host that script set up (`--keep` leaves one).
#
# What it does, in order:
#
#   stand-in   a throwaway CLONE of HEAD, stamped as the installed version's
#              X.Y.(Z+1), with one more catalog migration and a release note of
#              its own; a DEBUG build of it, and its package. Nothing is pushed,
#              and this checkout is not changed
#   install    `sudo apt install` of the stand-in: the mark is there, the timers
#              are stopped, and a scheduled job started by hand is skipped
#   finish     `tapectl setup --system` finishes the upgrade: the catalog is
#              copied, then migrated; the mark goes; the timers run
#   downgrade  the old package is refused without root's word for it
#   way back   the lines the finish printed, each run as it was printed: the old
#              program is back, on the catalog from before the migration, and it
#              reads its tape
#
# Usage:
#   TAPECTL_MHVTL=1 scripts/upgrade-mhvtl.sh --device DEVICE --deb FILE \
#       --answers FILE --volume LABEL --run-dir DIR
#   scripts/upgrade-mhvtl.sh --dry-run
#   options: --deb FILE        the installed version's package, for the way back
#            --answers FILE    the answers file this host was set up with
#            --volume LABEL    a sealed volume, its cartridge in the drive
#            --run-dir DIR     where the clone and the logs go
#            --age-dir DIR     age and age-keygen for the package (default: downloaded)
#            --target-dir DIR  (default /scratch/tapectl-target-package)
#            --dry-run         print the plan, touch nothing; needs no device
#
# Exit: 0 green, 1 a check failed, 2 a precondition failed (nothing was changed).
set -uo pipefail

# shellcheck disable=SC2034 # lib/package-host.sh reads it
SCENARIO=upgrade-mhvtl
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEVICE="${TAPECTL_GATE_TAPE:-}"
TARGET=/scratch/tapectl-target-package
DEB="" ANSWERS="" VOLUME="" RUN="" AGE_DIR="" DRY=0

die() { echo "upgrade-mhvtl: PRECONDITION FAILED: $*" >&2; exit 2; }
# shellcheck source=lib/tape-lock.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib/tape-lock.sh"
# shellcheck source=lib/package-host.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib/package-host.sh"

# DEVICE, TARGET and AGE_DIR are read by lib/package-host.sh.
# shellcheck disable=SC2034
while [ $# -gt 0 ]; do
    case "$1" in
        --device) DEVICE="${2:-}"; shift 2 ;;
        --deb) DEB="${2:-}"; shift 2 ;;
        --answers) ANSWERS="${2:-}"; shift 2 ;;
        --volume) VOLUME="${2:-}"; shift 2 ;;
        --run-dir) RUN="${2:-}"; shift 2 ;;
        --age-dir) AGE_DIR="${2:-}"; shift 2 ;;
        --target-dir) TARGET="${2:-}"; shift 2 ;;
        --dry-run) DRY=1; shift ;;
        -h | --help) sed -n '2,/^set -uo pipefail/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        *) die "unknown argument: $1 (--help lists them)" ;;
    esac
done

# ---------- preconditions: fail closed before anything is changed ----------
if [ "$DRY" = 1 ]; then
    echo "upgrade-mhvtl: the plan. Nothing is run, and <NAMES> are found out by a real run."
    DEB="${DEB:-<PACKAGE>}" ANSWERS="${ANSWERS:-<ANSWERS>}" VOLUME="${VOLUME:-<LABEL>}" RUN="${RUN:-<RUN>}"
    OLD="$(version_of "$REPO")"
else
    refuse_all_but_mhvtl
    need_programs apt-get dpkg-query sudo cargo git flock python3 sg systemctl
    for given in "deb:$DEB" "answers:$ANSWERS" "volume:$VOLUME" "run-dir:$RUN"; do
        [ -n "${given#*:}" ] || die "--${given%%:*} not given"
    done
    [ -f "$DEB" ] || die "--deb $DEB is not a file"
    [ -f "$ANSWERS" ] || die "--answers $ANSWERS is not a file"
    [ -d "$RUN" ] || die "--run-dir $RUN is not a folder"
    OLD="$(installed_version)"
    [ -n "$OLD" ] || die "no tapectl package is installed here: scripts/package-mhvtl.sh installs one and runs this"
    [ "$(basename "$DEB")" = "tapectl_${OLD}_amd64.deb" ] || die "--deb is not the installed version's package, tapectl_${OLD}_amd64.deb"
    # Only an archive placed in the run's own folder is upgraded and rolled back.
    sudo grep -F "$RUN/state" "$ETC/config.toml" >/dev/null 2>&1 || die "$ETC/config.toml does not place its archive in $RUN: this is not a host package-mhvtl.sh set up"
    [ -z "$(git -C "$REPO" status --porcelain)" ] || die "$REPO has uncommitted changes: the stand-in is a clone of HEAD, so commit first"
    # As the service user, whose folder it is once the package is installed.
    sudo -u "$SVC_USER" -H flock -n "$TAPE_LOCK" true 2>/dev/null || die "another process holds $TAPE_LOCK: a gate or a rehearsal is using a drive; wait for it"
fi
NEW="$(echo "$OLD" | awk -F. '{ printf "%d.%d.%d", $1, $2, $3 + 1 }')"
CLONE="$RUN/stand-in" OUT="$RUN/stand-in-release" DB="$RUN/state/tapectl.db"
echo "upgrade-mhvtl: $OLD to a stand-in $NEW, and back"

# ---------- the stand-in ----------
# The version, one migration, and a release note, in the clone alone.
stamp() {
    python3 - "$1" "$2" "$3" <<'PY'
import pathlib, re, sys
root, new, script = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
def edit(name, pattern, by):
    p = root / name
    text, n = re.subn(pattern, by, p.read_text(), count=1, flags=re.M)
    assert n == 1, f"{name}: nothing matches {pattern}"
    p.write_text(text)
edit("Cargo.toml", r'^version = ".*"$', f'version = "{new}"')
edit("Cargo.lock", r'^name = "tapectl"\nversion = ".*"$', f'name = "tapectl"\nversion = "{new}"')
edit("src/db/mod.rs", r'^    ms\.extend\(pending_test_migration\(\)\);$',
     '    ms.push(M::up("CREATE TABLE upgrade_stand_in (id INTEGER PRIMARY KEY);"));\n'
     '    ms.extend(pending_test_migration());')
(root / "docs/releases" / f"{new}.md").write_text(
    f"# tapectl {new}: a stand-in made by {script}\n\nNever a release.\n\n"
    "## Upgrading\n\nThe catalog's schema changes. There is nothing to do by hand.\n")
PY
}
step_stand_in() {
    run git clone --quiet --no-hardlinks "$REPO" "$CLONE" || return 1
    makes "the clone $NEW, with one more migration and a release note of its own" stamp "$CLONE" "$NEW" scripts/upgrade-mhvtl.sh || return 1
    run git -C "$CLONE" add -A || return 1
    run git -C "$CLONE" -c user.name=upgrade-mhvtl -c user.email=upgrade-mhvtl@localhost commit --quiet -m "the stand-in $NEW, in this clone only" || return 1
    run mkdir -p "$OUT" && build_package "$CLONE" "$NEW" "$OUT"
}

# ---------- the upgrade ----------
MARK="$ETC/upgrade-pending"
job_is_skipped() {
    sudo systemctl start tapectl-audit.service
    [ "$(systemctl show -p ConditionResult --value tapectl-audit.service)" = no ]
}
SCHEMA=""
step_install() {
    [ "$DRY" = 1 ] || SCHEMA="$(schema_of "$DB")" || return 1
    run_to "$RUN/upgrade.out" sudo apt-get install -y "$OUT/tapectl_${NEW}_amd64.deb" || return 1
    says "$RUN/upgrade.out" "upgrade not finished: run tapectl setup --system" || return 1
    truth "tapectl $NEW is installed" installed_is "$NEW" || return 1
    truth "$MARK is there" is_there "$MARK" || return 1
    truth "the timers are stopped" timers_are inactive || return 1
    truth "a scheduled job started now is skipped" job_is_skipped || return 1
    [ "$DRY" = 1 ] || [ "$(schema_of "$DB")" = "$SCHEMA" ] || { echo "the install itself migrated the catalog"; return 1; }
}
schema_went_up() { [ "$(schema_of "$DB")" = $((SCHEMA + 1)) ]; }
step_finish() {
    in_group_to "$RUN/finish.out" "$TAPECTL" setup --system --answers "$ANSWERS" --no-operator-sudo --yes || return 1
    truth "$MARK is gone" is_gone "$MARK" || return 1
    truth "the timers run" timers_are active || return 1
    truth "the catalog has one more migration" schema_went_up || return 1
    truth "the copy from before it is beside the catalog" is_there "$DB.before-schema-${SCHEMA:-<SCHEMA>}" || return 1
    truth "$VOLUME is still sealed" volume_is "$VOLUME" sealed
}
step_downgrade_refused() {
    refused "$RUN/downgrade.out" "$OLD is older than the installed $NEW" sudo apt-get install -y --allow-downgrades "$DEB" || return 1
    says "$RUN/downgrade.out" "/etc/tapectl/allow-downgrade" || return 1
    truth "tapectl $NEW is still installed" installed_is "$NEW"
}

# ---------- the way back, as printed ----------
# On a terminal, from a folder with the old package and its .sha256: Enter at
# apt's and setup's questions, and y at the import's.
IMPORT='[["proceed\\? \\[y/N\\] *$", ["y"]]]'
way_back_files() {
    mkdir -p "$RUN/way-back" && cp "$DEB" "$RUN/way-back/" \
        && (cd "$RUN/way-back" && sha256sum "$(basename "$DEB")" >"$(basename "$DEB").sha256")
}
step_way_back() {
    local line n=0 rules
    makes "$RUN/way-back, with the old package and its .sha256" way_back_files || return 1
    if [ "$DRY" = 1 ]; then
        echo "     then each line $RUN/finish.out printed after \"To go back to $OLD\", from that folder, as it was printed"
        return 0
    fi
    while IFS= read -r line; do
        n=$((n + 1))
        case "$line" in *"db import "*) rules="$IMPORT" ;; *) rules="$ENTER" ;; esac
        on_tty "$RUN/way-back-$n.out" "$rules" sg tapectl-ops -c "PATH=/usr/bin:\$PATH && cd '$RUN/way-back' && $line" || return 1
    done < <(way_back_lines "$RUN/finish.out")
    # The checksum, root's word, the package, the import, the check, the setup.
    [ "$n" = 6 ] || { echo "$n lines were printed, not 6:"; way_back_lines "$RUN/finish.out"; return 1; }
}
schema_is_back() { [ "$(schema_of "$DB")" = "$SCHEMA" ]; }
step_is_back() {
    truth "tapectl $OLD is installed" installed_is "$OLD" || return 1
    truth "the catalog is the one from before the migration" schema_is_back || return 1
    truth "$MARK is gone" is_gone "$MARK" || return 1
    truth "/etc/tapectl/allow-downgrade is gone" is_gone "$ETC/allow-downgrade" || return 1
    truth "the timers run" timers_are active || return 1
    run_to "$RUN/verify.out" "$OP" volume verify "$VOLUME" --yes
}

check stand_in step_stand_in
# SCHEMA is set in a check and read in later ones: check runs them in this shell.
check install step_install
check finish step_finish
check downgrade_refused_without_roots_word step_downgrade_refused
check way_back_as_printed step_way_back
check the_old_program_is_back step_is_back
[ "$DRY" = 1 ] || echo "upgrade-mhvtl: GREEN, ${#CHECKS[@]} checks: $OLD to $NEW and back"
