#!/usr/bin/env bash
# package-mhvtl.sh: the tapectl package on a real machine, against mhvtl (the
# 2.6.0 plan's section 11, leg 4; docs/design/v2.6-install-plan.md). It replaces
# first-run-reentry-mhvtl.sh.
#
# What it does, in order:
#
#   build      a DEBUG build of HEAD and its package (--deb installs another one)
#   install    `sudo apt install` of the package: nothing is started
#   setup      `tapectl setup --system` with contrib/hosts/vm-desk1-mhvtl.toml, its
#              places moved into this run's folder: stopped at the escrow question
#              with nothing made; run again to the end, with the rehearsal on
#              cartridge T; run a third time, which changes nothing
#   rehearse   `tapectl rehearse` by hand on cartridge T
#   tapes      `collection run` to a sealed tape on cartridge P, a second copy on T,
#              and a rehearsal on T now refused by name
#   jobs       the three scheduled services, each fired once
#   wrapper    scripts/check-tapectl-op.sh on the installed tapectl-op
#   upgrade    scripts/upgrade-mhvtl.sh: to a stand-in next version, and back
#   teardown   the package purged, and what this run made removed
#
# IT CHANGES THIS MACHINE: it installs a package, makes accounts and groups,
# writes /etc/tapectl and enables timers. So it refuses to start where a tapectl
# package or an /etc/tapectl is there already, and the teardown removes only what
# was not there before it. After a failed check everything is left as it was then,
# for reading, but the timers, which are stopped; `--teardown RUN` cleans up.
#
# The escrow identity is adopted, never minted: a minted one's secret would be
# printed into this run's output. That the secret is printed once, and only to a
# terminal, is held by the tests of src/setup/system/steps/keys.rs.
#
# The rehearsal takes the tape lock (/run/tapectl/tape.lock), as the service user.
# This script holds it from before the build until the install has taken the
# developer's /run/tapectl away; the new one is the service user's.
#
# Usage:
#   TAPECTL_MHVTL=1 scripts/package-mhvtl.sh --device /dev/tape/by-id/scsi-XYZZY_A1-nst
#   scripts/package-mhvtl.sh --dry-run
#   scripts/package-mhvtl.sh --teardown RUN
#   options: --deb FILE        install this package instead of building HEAD's
#            --age-dir DIR     age and age-keygen for the package (default: downloaded)
#            --workspace DIR   (default /scratch/tapectl-pkg)
#            --target-dir DIR  (default /scratch/tapectl-target-package)
#            --keep            leave the package and the run's folder when green
#            --dry-run         print the plan, touch nothing; needs no device
#
# Needs: mhvtl with two cartridges of the drive's generation, sudo without a
# password, apt, cargo, git, python3, mtx, mt, lsscsi, sg3-utils, age-keygen 1.3+.
# Exit: 0 green, 1 a check failed, 2 a precondition failed (nothing was changed).
set -uo pipefail

# shellcheck disable=SC2034 # lib/package-host.sh reads it
SCENARIO=package-mhvtl
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEVICE="${TAPECTL_GATE_TAPE:-}"
WORKSPACE=/scratch/tapectl-pkg
TARGET=/scratch/tapectl-target-package
DEB="" AGE_DIR="" TEARDOWN="" KEEP=0 DRY=0
COLLECTION=keepsake

die() { echo "package-mhvtl: PRECONDITION FAILED: $*" >&2; exit 2; }
# shellcheck source=lib/tape-lock.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib/tape-lock.sh"
# shellcheck source=lib/package-host.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib/package-host.sh"

while [ $# -gt 0 ]; do
    case "$1" in
        --device) DEVICE="${2:-}"; shift 2 ;;
        --deb) DEB="${2:-}"; shift 2 ;;
        --age-dir) AGE_DIR="${2:-}"; shift 2 ;;
        --workspace) WORKSPACE="${2:-}"; shift 2 ;;
        --target-dir) TARGET="${2:-}"; shift 2 ;;
        --teardown) TEARDOWN="${2:-}"; [ -n "$TEARDOWN" ] || die "--teardown needs a run's folder"; shift 2 ;;
        --keep) KEEP=1; shift ;;
        --dry-run) DRY=1; shift ;;
        -h | --help) sed -n '2,/^set -uo pipefail/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        *) die "unknown argument: $1 (--help lists them)" ;;
    esac
done

# ---------- the teardown ----------
# The folders and accounts the package or setup makes outside $RUN. `before` in
# the run's folder names those that were there already.
made_here() { ! grep -Fx -- "$1" "$RUN/before" >/dev/null; }
OUTSIDE="/etc/tapectl /var/lib/tapectl /var/log/tapectl /var/backups/tapectl"
teardown() {
    local thing
    # shellcheck disable=SC2086 # three names
    run sudo systemctl stop $TIMERS
    if [ "$DRY" = 1 ] || dpkg-query -W tapectl >/dev/null 2>&1; then
        run_to "$RUN/purge.out" sudo apt-get purge -y tapectl || return 1
    fi
    for thing in $OUTSIDE; do
        if [ "$DRY" = 1 ] || made_here "$thing"; then run sudo rm -rf "$thing" || return 1; fi
    done
    if [ "$DRY" = 1 ] || made_here user:tapectl; then
        if [ "$DRY" = 1 ] || getent passwd tapectl >/dev/null; then run sudo userdel tapectl || return 1; fi
    fi
    if [ "$DRY" = 1 ] || made_here group:tapectl-ops; then
        if [ "$DRY" = 1 ] || getent group tapectl-ops >/dev/null; then run sudo groupdel tapectl-ops || return 1; fi
    fi
    # The purge took /run/tapectl away; the other mhvtl harnesses use it.
    [ "$DRY" = 1 ] || tape_lock_mkdir "$TAPE_LOCK"
}
if [ -n "$TEARDOWN" ]; then
    RUN="$(readlink -f "$TEARDOWN")"
    [ -f "$RUN/before" ] || die "$TEARDOWN is not a run's folder of this script (there is no file 'before' in it)"
    if [ "$DRY" = 0 ] && is_there "$ETC/config.toml"; then
        sudo grep -F "$RUN/state" "$ETC/config.toml" >/dev/null || die "$ETC/config.toml does not place its archive in $RUN: it is not that run's, so nothing is removed"
    fi
    teardown || die "the teardown did not finish (above)"
    run sudo rm -rf "$RUN"
    exit 0
fi

# The mhvtl acceptances hold their own drive's lock, tape.lock.<st node>, and not
# the global one, in the same folder.
no_drive_lock_held() {
    local f
    for f in "$TAPE_LOCK".*; do
        [ -e "$f" ] || continue
        flock -n "$f" true || { echo "another process holds $f: an acceptance is using that drive" >&2; return 1; }
    done
}

# ---------- preconditions: fail closed before anything opens a device ----------
if [ "$DRY" = 1 ]; then
    echo "package-mhvtl: the plan. Nothing is run, and <NAMES> are found out by a real run."
    DEVICE="${DEVICE:-<DEVICE>}"
    CHG_SG="<CHANGER>" DTE=0 GEN=L8 DRIVE_SG="<DRIVE-SG>" T_SERIAL="<T-SERIAL>"
    RUN="$WORKSPACE/run-<TIME>"
else
    refuse_all_but_mhvtl
    need_programs apt-get dpkg-query sudo cargo git flock python3 mtx mt lsscsi sg_read_attr age-keygen sg systemctl
    [ -z "$(installed_version)" ] || die "a tapectl package is installed here already ($(installed_version)): this scenario installs and purges its own"
    for f in "$ETC" /usr/local/bin/tapectl /usr/local/bin/tapectl-op /usr/local/lib/tapectl; do
        is_gone "$f" || die "$f is there already: this host has a tapectl of its own, and nothing here may touch it"
    done
    if [ -n "$DEB" ]; then
        [ -f "$DEB" ] || die "--deb $DEB is not a file"
        DEB="$(readlink -f "$DEB")"
    fi
    [ -z "$(git -C "$REPO" status --porcelain)" ] || die "$REPO has uncommitted changes: the package and its upgrade are HEAD as committed, so commit first"
    tape_lock_mkdir "$TAPE_LOCK"
    [ "$TAPE_LOCK" = "$TAPE_LOCK_DIR_DEFAULT/tape.lock" ] || die "TAPECTL_TAPE_LOCK names $TAPE_LOCK: this scenario takes $TAPE_LOCK_DIR_DEFAULT away, so it holds the lock in there and no other. Unset it"
    # Held through the build: step_install lets it go.
    tape_lock_take 9 "$TAPE_LOCK" "a gate or a rehearsal is using a drive; wait for it"
    no_drive_lock_held || die "wait for that run to end (above)"
    DISCOVERY="$("$REPO/scripts/mhvtl-device.sh" --tape "$DEVICE" --ensure-media)" || die "device discovery failed (above)"
    eval "$DISCOVERY"
    RUN="$WORKSPACE/run-$(date +%Y%m%d-%H%M%S)"
    { mkdir -p "$RUN" && chmod 0755 "$WORKSPACE" "$RUN"; } || die "cannot make $RUN"
    {
        for f in $OUTSIDE; do if is_there "$f"; then echo "$f"; fi; done
        if getent passwd tapectl >/dev/null; then echo user:tapectl; fi
        if getent group tapectl-ops >/dev/null; then echo group:tapectl-ops; fi
    } >"$RUN/before"
fi
if [ -n "$DEB" ]; then
    VERSION="$(basename "$DEB")"; VERSION="${VERSION#tapectl_}"; VERSION="${VERSION%_amd64.deb}"
else
    VERSION="$(version_of "$REPO")"
    DEB="$RUN/release/tapectl_${VERSION}_amd64.deb"
    BUILD=1
fi
on_exit() {
    local rc=$?
    if [ "$rc" = 1 ] && [ "$DRY" = 0 ]; then
        # shellcheck disable=SC2086 # three names
        sudo systemctl stop $TIMERS >/dev/null 2>&1
        echo "package-mhvtl: the package and $RUN are left for reading; the timers are stopped. To clean up: scripts/package-mhvtl.sh --teardown $RUN"
    fi
}
trap on_exit EXIT
echo "package-mhvtl: tapectl $VERSION, drive $DEVICE, folder $RUN"

# ---------- the cartridges ----------
other_slot() { # the first full slot with a cartridge of the drive's generation
    mtx -f "$CHG_SG" status | grep -E "Storage Element [0-9]+:Full" | grep "VolumeTag=[EF][0-9]*$GEN" \
        | head -n 1 | sed -n 's/.*Storage Element \([0-9]*\):Full.*/\1/p'
}
home_slot() { mtx -f "$CHG_SG" status | sed -n "s/.*Data Transfer Element $DTE:Full (Storage Element \([0-9]*\) Loaded).*/\1/p"; }
chip_serial() { sg_read_attr "$DRIVE_SG" 2>/dev/null | sed -n 's/^[[:space:]]*[Mm]edium serial number:[[:space:]]*\([^[:space:]]*\).*/\1/p' | head -n 1; }
step_cartridges() {
    if [ "$DRY" = 1 ]; then T_SLOT="<T-SLOT>" P_SLOT="<P-SLOT>"; else
        T_SLOT="$(home_slot)"; P_SLOT="$(other_slot)"; T_SERIAL="$(chip_serial)"
    fi
    truth "cartridge T is loaded, from a slot the changer names" test -n "$T_SLOT" || return 1
    truth "a second $GEN cartridge, P, is in a slot" test -n "$P_SLOT" || return 1
    truth "the chip of T gives its serial" test -n "$T_SERIAL"
}
swap() { # swap FROM-SLOT TO-SLOT, and blank what is loaded
    run mtx -f "$CHG_SG" unload "$1" "$DTE" && run mtx -f "$CHG_SG" load "$2" "$DTE" \
        && run mt -f "$DEVICE" rewind && run mt -f "$DEVICE" erase
}

# ---------- the package and its install ----------
step_build() {
    run mkdir -p "$RUN/release" && build_package "$REPO" "$VERSION" "$RUN/release"
}
# The package gives the folder /run/tapectl to the service user, but not a lock
# file that is in it already. One of the developer's own harnesses left there
# would refuse the rehearsal, which runs as the service user. So the folder goes,
# while this script holds the tape lock and once no drive's own lock is held (the
# build can take long, so that is looked at again here). The lock is let go only
# then, by name: a child of the build may still have the descriptor. The teardown
# makes the folder again.
step_install() {
    [ "$DRY" = 1 ] || no_drive_lock_held || return 1
    run sudo rm -rf "$TAPE_LOCK_DIR_DEFAULT" || return 1
    [ "$DRY" = 1 ] || { flock -u 9 && exec 9>&-; } || return 1
    run_to "$RUN/install.out" sudo apt-get install -y "$DEB" || return 1
    says "$RUN/install.out" "next: tapectl setup --system" || return 1
    truth "tapectl $VERSION is installed" installed_is "$VERSION" || return 1
    truth "no timer was started" timers_are inactive
}

# ---------- the setup ----------
# The dev VM's answers, with every place and the drive moved to this run's.
write_answers() {
    sed -e "s#/scratch/fr-home#$RUN/state#; s#/scratch/fr-#$RUN/#" \
        -e "s#^device = .*#device = \"$DEVICE\"#; s#^generation = .*#generation = \"LTO-${GEN#L}\"#" \
        -e "s#^operator = .*#operator = \"$(id -un)\"#" \
        "$REPO/contrib/hosts/vm-desk1-mhvtl.toml" >"$RUN/answers.toml"
}
make_sources() {
    local u
    for u in a b; do
        mkdir -p "$RUN/src/keepsake/$u" && head -c 4194304 /dev/urandom >"$RUN/src/keepsake/$u/payload.bin" || return 1
    done
    age-keygen -pq -o "$RUN/escrow.key" 2>/dev/null && age-keygen -y "$RUN/escrow.key" >"$RUN/escrow.pub"
}
step_answers() {
    makes "$RUN/answers.toml, the dev VM's answers with every place in $RUN" write_answers || return 1
    makes "two units and an escrow key pair in $RUN" make_sources || return 1
    truth "no answer is left that names a place outside $RUN" no_other_place
}
no_other_place() { ! grep -v '^#' "$RUN/answers.toml" | grep -F /scratch/fr- >/dev/null; }

SETUP=("$TAPECTL" setup --system --answers "$RUN/answers.toml" --no-operator-sudo)
step_setup_stops() {
    local rc=0
    on_tty "$RUN/setup-1.out" "$ENTER" "${SETUP[@]}" || rc=$?
    [ "$DRY" = 1 ] || [ "$rc" != 0 ] || { echo "Enter at both escrow questions went on"; return 1; }
    says "$RUN/setup-1.out" "Paper ready? Mint a new escrow identity now" || return 1
    says "$RUN/setup-1.out" "Adopt the public key of an escrow identity you already hold?" || return 1
    truth "no catalog was made" is_gone "$RUN/state/tapectl.db"
}
step_setup() {
    # The run's folder is not the service user's, and setup takes no folder over:
    # this is the line its refusal names for a --kit-out that is not there.
    run sudo install -d -m 2750 -o tapectl -g tapectl-ops "$RUN/kit" || return 1
    in_group_to "$RUN/setup-2.out" "${SETUP[@]}" --yes --escrow-public-key "$RUN/escrow.pub" --rehearse-serial "$T_SERIAL" || return 1
    says "$RUN/setup-2.out" "passed on cartridge $T_SERIAL" || return 1
    truth "the catalog is there" is_there "$RUN/state/tapectl.db" || return 1
    truth "the timers run" timers_are active
}
# What setup may change on a host: the files it writes, their owners and modes.
fingerprint() {
    sudo find /etc/tapectl /etc/default/tapectl /etc/sudoers.d /etc/systemd/system \
        -printf '%p %y %m %u %g %s %T@ %l\n' | LC_ALL=C sort
    getent group tapectl-ops
    sudo sha256sum /etc/tapectl/config.toml /etc/default/tapectl
}
step_setup_again() {
    [ "$DRY" = 1 ] || fingerprint >"$RUN/host-before.txt" || return 1
    in_group_to "$RUN/setup-3.out" "${SETUP[@]}" --yes || return 1
    says "$RUN/setup-3.out" "already done:" || return 1
    [ "$DRY" = 1 ] || fingerprint >"$RUN/host-after.txt" || return 1
    truth "the run changed no file, owner or mode of the host" diff "$RUN/host-before.txt" "$RUN/host-after.txt"
}
step_rehearse() {
    in_group_to "$RUN/rehearse.out" "$TAPECTL" rehearse --device "$DEVICE" --serial "$T_SERIAL" --yes || return 1
    truth "the timers run again" timers_are active
}

# ---------- the tapes ----------
# The poll must not open the drive while a cartridge is changed.
step_first_tape() {
    run sudo systemctl stop tapectl-drive-poll.timer || return 1
    swap "$T_SLOT" "$P_SLOT" || return 1
    run_to "$RUN/tape-1.out" "$OP" collection run "$COLLECTION" --label "$GEN-0001" --init --full-confirm --move-to fr-rack --yes || return 1
    truth "$GEN-0001 is sealed" volume_is "$GEN-0001" sealed
}
step_second_copy() {
    swap "$P_SLOT" "$T_SLOT" || return 1
    run_to "$RUN/tape-2.out" "$OP" volume write "$GEN-0002" --init --full-confirm --move-to fr-offsite --yes || return 1
    run sudo systemctl start tapectl-drive-poll.timer || return 1
    truth "$GEN-0002 is sealed" volume_is "$GEN-0002" sealed
}
step_rehearsal_refused() {
    show "$TAPECTL" rehearse --device "$DEVICE" --serial "$T_SERIAL" --yes
    echo "     must be refused, as a cartridge of this archive"
    [ "$DRY" = 1 ] && return 0
    if in_group "$TAPECTL" rehearse --device "$DEVICE" --serial "$T_SERIAL" --yes </dev/null >"$RUN/rehearse-2.out" 2>&1; then
        echo "a rehearsal ran on a cartridge the catalog knows"; return 1
    fi
    says "$RUN/rehearse-2.out" "is a cartridge of this archive" || { tail -n 20 "$RUN/rehearse-2.out"; return 1; }
    truth "$GEN-0002 still reads" "$OP" volume verify "$GEN-0002" --yes
}

# ---------- the scheduled jobs ----------
# fired NAME STATUS...: start it once; its program must end with one of STATUS.
fired() {
    local unit="tapectl-$1.service" rc want; shift
    run sudo systemctl start "$unit" || true
    echo "     must hold: it ran, and exited with one of: $*"
    [ "$DRY" = 1 ] && return 0
    [ "$(systemctl show -p ConditionResult --value "$unit")" = yes ] || { echo "$unit was not run"; return 1; }
    rc="$(systemctl show -p ExecMainStatus --value "$unit")"
    for want in "$@"; do [ "$rc" != "$want" ] || return 0; done
    echo "$unit exited $rc"; sudo journalctl -u "$unit" -n 30 --no-pager; return 1
}
a_backup_is_there() { sudo find "$RUN/backups" -maxdepth 1 -name 'tapectl-2*.db' -size +0 | grep . >/dev/null; }
step_jobs() {
    fired backup 0 || return 1
    truth "a dated copy is in $RUN/backups" a_backup_is_there || return 1
    # 1 and 2 are the audit's warnings and violations: the job ran.
    fired audit 0 1 2 && fired drive-poll 0
}
step_wrapper() { run "$REPO/scripts/check-tapectl-op.sh"; }

# ---------- the run ----------
check cartridges step_cartridges
[ -z "${BUILD:-}" ] || check build step_build
check install step_install
check answers step_answers
check setup_stops_at_the_escrow_question step_setup_stops
check setup_goes_on_to_the_end step_setup
check setup_again_changes_nothing step_setup_again
check rehearse_by_hand step_rehearse
check first_tape step_first_tape
check second_copy step_second_copy
check rehearsal_refuses_a_known_cartridge step_rehearsal_refused
check scheduled_jobs step_jobs
check wrapper step_wrapper

UPGRADE=("$REPO/scripts/upgrade-mhvtl.sh" --device "$DEVICE" --deb "$DEB" --answers "$RUN/answers.toml" --volume "$GEN-0002" --run-dir "$RUN" --target-dir "$TARGET")
[ -z "$AGE_DIR" ] || UPGRADE+=(--age-dir "$AGE_DIR")
[ "$DRY" = 0 ] || UPGRADE+=(--dry-run)
show "${UPGRADE[@]}"
"${UPGRADE[@]}" || exit 1

if [ "$KEEP" = 1 ]; then
    echo "package-mhvtl: GREEN, ${#CHECKS[@]} checks and the upgrade's; the package and $RUN are kept (--keep). To clean up: scripts/package-mhvtl.sh --teardown $RUN"
    exit 0
fi
check teardown teardown
run sudo rm -rf "$RUN"
[ "$DRY" = 1 ] || echo "package-mhvtl: GREEN, ${#CHECKS[@]} checks and the upgrade's"
