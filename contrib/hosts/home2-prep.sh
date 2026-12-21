#!/usr/bin/env bash
# contrib/hosts/home2-prep.sh — the one-time host preparation that must happen
# on home2 BEFORE `scripts/first-run.sh --profile contrib/hosts/home2.profile`.
#
# Everything here was decided with the operator on 2026-09-28 (the answers are
# in contrib/hosts/home2.profile). In order:
#
#   1  the drive belongs to home2: detach the LTO-6's SCSI hostdev from
#      vm-desk1 (live + persistent). The two hosts share no tape lock, so a
#      drive visible to both is a drive two writers can open.
#   2  the pre-redesign home of the 2026-09-13 attempt is deleted — only after
#      proving its catalog holds no volume (no tape was ever written with its
#      escrow identity) — with the Sep 12 binary and the old first-run log
#   3  the service user's home moves off /var (95% full) to
#      /srv/archive_meta/tapectl
#   4  /srv/acache is given back to root:root (the 2026-09-13 run chowned the
#      whole volume to tapectl); staging becomes /srv/acache/tapectl-staging
#   5  the catalog-backup directory /srv/local_backup/tapectl
#   6  packages: mtx (the lifecycle suite checks for it) and GNU tar's build deps
#   7  GNU tar 1.35 built from the upstream release into /usr/local with ACL
#      support (so buster's tar 1.30 is left exactly as it is), and proved to
#      write ACL entries by number (ADR-0012 items 274, 275; #563)
#   8  a sudoers rule letting YOU run commands AS the service user without a
#      password (and nothing else): first-run.sh drives every tapectl command
#      through `sudo -u tapectl`, and the verify that follows a days-long write
#      would otherwise sit at a password prompt nobody is there to answer
#   9  NOT a step: the optional host-side lever for the drive's feed (lowering
#      vm-desk1's CPU and disk weight) is PRINTED, never applied (issue #432)
#
# DRY RUN BY DEFAULT: it prints every command it would run (`would:`) and
# changes nothing. `--apply` does it, asking before each part; the deletion
# additionally needs the word typed. Idempotent: a part already done says so.
# Run it as mikmorg, in a terminal (sudo asks for the password).
set -euo pipefail

APPLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1; shift ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

SVC=tapectl
OLD_HOME_DIR=/var/lib/tapectl
NEW_HOME_DIR=/srv/archive_meta/tapectl
ACACHE=/srv/acache
STAGING=/srv/acache/tapectl-staging
BACKUP=/srv/local_backup/tapectl
VM=vm-desk1
HOSTDEV_XML="$(cd "$(dirname "$0")" && pwd)/home2-lto6-hostdev.xml"
TAR_VER=1.35
# sha256 of tar-1.35.tar.xz from https://ftp.gnu.org/gnu/tar/ (the same value
# the signature file's release carries; verified against the GNU keyring on
# 2026-11-17, docs/research/2026-11-17-t02-gnu-tar-built-on-debian-10.md).
TAR_SHA256=4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16
TAR_URL="https://ftp.gnu.org/gnu/tar/tar-$TAR_VER.tar.xz"
WORK="${XDG_CACHE_HOME:-$HOME/.cache}/tapectl"
STATE="${XDG_STATE_HOME:-$HOME/.local/state}/tapectl"

if [ -t 1 ]; then B=$'\e[1m'; D=$'\e[2m'; R=$'\e[0m'; Y=$'\e[33m'; G=$'\e[32m'; RD=$'\e[31m'; else B=""; D=""; R=""; Y=""; G=""; RD=""; fi
hdr()  { printf '\n%s== %s ==%s\n' "$B" "$*" "$R"; }
ok()   { printf '   %s✓ %s%s\n' "$G" "$*" "$R"; }
note() { printf '   %s%s%s\n' "$Y" "$*" "$R"; }
die()  { printf '   %s✗ %s%s\n' "$RD" "$*" "$R" >&2; exit 1; }
# run: in --apply, echo and execute; otherwise only say what would run.
run() {
  if [ "$APPLY" = 1 ]; then printf '   %s$ %s%s\n' "$B" "$*" "$R"; "$@"
  else printf '   %swould: %s%s\n' "$D" "$*" "$R"; fi
}
# part "question": in --apply, ask; in a dry run, always walk through it.
part() {
  [ "$APPLY" = 1 ] || return 0
  local ans; read -r -p "   $1 [y/N] " ans </dev/tty || true
  [[ "$ans" =~ ^[Yy] ]]
}

[ "$(hostname)" = home2 ] || die "this script prepares home2 only (this is $(hostname))"
[ "$(id -un)" != root ] || die "run it as your own user; it uses sudo where it must"
printf '%shome2 preparation%s — %s\n' "$B" "$R" "$([ "$APPLY" = 1 ] && echo "APPLYING (asks before each part)" || echo "dry run: nothing is changed; --apply to do it")"
id "$SVC" >/dev/null 2>&1 || die "no $SVC user — scripts/first-run.sh step 5 creates it (with this profile, at $NEW_HOME_DIR); run that first, then this"

# ------------------------------------------------------------------ 1
hdr "1  The drive belongs to home2"
if virsh -c qemu:///system dumpxml "$VM" 2>/dev/null | grep "adapter name='scsi_host4'" >/dev/null; then
  # Checked only when there is something to detach (#470): on a prepared
  # host a renumbered nst0 is no reason to stop before parts 2-9.
  NST_DEV="$(readlink -f /sys/class/scsi_tape/nst0/device 2>/dev/null || true)"
  case "$NST_DEV" in
    */4:0:4:0) ok "the LTO-6 is nst0 at 4:0:4:0 here — scsi_host4 target 4 unit 0, as $HOSTDEV_XML says" ;;
    *) die "nst0 is not at 4:0:4:0 (${NST_DEV:-absent}) — the SCSI numbering moved; fix $HOSTDEV_XML (lsscsi -g) before detaching" ;;
  esac
  note "$VM still has the drive as a hostdev: two hosts can open it, and they share no tape lock"
  note "before detaching: nothing on $VM may be using it (no gate, lifecycle suite, fill or tapectl run)"
  if part "Detach the LTO-6 from $VM now (live and persistent)?"; then
    run virsh -c qemu:///system detach-device "$VM" "$HOSTDEV_XML" --live --config
    [ "$APPLY" = 1 ] && { virsh -c qemu:///system dumpxml "$VM" | grep "adapter name='scsi_host4'" >/dev/null && die "still attached — read virsh's output"; ok "detached"; }
  fi
else ok "$VM does not have the drive"; fi

# ------------------------------------------------------------------ 2
hdr "2  The 2026-09-13 home, the Sep 12 binary and the old log"
OLD_TH="$OLD_HOME_DIR/.tapectl"
# $OLD_HOME_DIR is 0755, so the 0700 home inside it is visible without sudo.
if [ -e "$OLD_TH" ]; then
  if [ "$APPLY" = 1 ]; then
    # The premise of deleting it: no tape carries this home's escrow identity.
    NVOL="$(sudo -u "$SVC" python3 -c 'import sqlite3,sys
c=sqlite3.connect("file:"+sys.argv[1]+"?mode=ro", uri=True)
print(c.execute("select count(*) from volumes").fetchone()[0])' "$OLD_TH/tapectl.db")" || die "could not read $OLD_TH/tapectl.db — not deleting what I cannot inspect"
    [ "$NVOL" = 0 ] || die "$OLD_TH's catalog records $NVOL volume(s): tapes carry its escrow identity. NOT deleting — stop and look"
    ok "its catalog records 0 volumes: no tape was written with its escrow identity"
    run sudo du -sh "$OLD_TH"
    ans=""; read -r -p "   Type 'delete' to remove $OLD_TH for good (its keys, catalog and config): " ans </dev/tty || true
    if [ "$ans" = delete ]; then run sudo rm -rf "$OLD_TH"; ok "deleted"; else note "kept — the service home cannot move until it is gone or moved by hand"; fi
  else
    run sudo -u "$SVC" python3 -c '<count the volumes in the old catalog; refuse unless 0>'
    run sudo rm -rf "$OLD_TH"
  fi
else ok "no tapectl home at $OLD_TH"; fi
# Only the pre-redesign binary: it predates build identity, so its --version
# has no "(<commit>, <date>)". The one first-run step 3 installs has it and
# must never be offered for removal on a re-run of this script.
if [ -e /usr/local/bin/tapectl ] && ! /usr/local/bin/tapectl --version 2>/dev/null | grep '(' >/dev/null; then
  note "/usr/local/bin/tapectl is $(/usr/local/bin/tapectl --version 2>/dev/null || echo '?'), built $(stat -c %y /usr/local/bin/tapectl | cut -d' ' -f1) — first-run step 3 installs the current one"
  if part "Remove it, so nothing pre-redesign can run by accident?"; then run sudo rm -f /usr/local/bin/tapectl; fi
fi
# Once only: after the first set-aside, first-run.log is the current run's log.
if [ -e "$STATE/first-run.log" ] && [ ! -e "$STATE/first-run.log.pre-2026-09-28" ]; then
  if part "Set the old first-run log aside (first-run.log.pre-2026-09-28)?"; then run mv "$STATE/first-run.log" "$STATE/first-run.log.pre-2026-09-28"; fi
fi

# ------------------------------------------------------------------ 3
hdr "3  The service user's home: $NEW_HOME_DIR"
CUR_HOME="$(getent passwd "$SVC" | cut -d: -f6)"
if [ "$CUR_HOME" = "$NEW_HOME_DIR" ]; then ok "$SVC's home is already $NEW_HOME_DIR"
else
  mountpoint -q /srv/archive_meta || die "/srv/archive_meta is not mounted"
  if pgrep -u "$SVC" >/dev/null; then die "$SVC has running processes — stop them first (pgrep -u $SVC -a)"; fi
  note "$SVC's home is $CUR_HOME, on $(df --output=target "$CUR_HOME" | tail -1) ($(df -h --output=avail "$CUR_HOME" | tail -1 | tr -d ' ') free)"
  [ -e "$NEW_HOME_DIR" ] && die "$NEW_HOME_DIR already exists — usermod -m will not move onto it; look at it, then remove or rename it"
  if part "Move it to $NEW_HOME_DIR (usermod -d -m)?"; then
    if [ "$APPLY" = 1 ] && sudo test -e "$CUR_HOME/.tapectl"; then die "$CUR_HOME/.tapectl still exists — part 2 first"; fi
    # /srv/archive_meta is root 0750: the service user needs traverse only.
    run sudo setfacl -m "u:$SVC:x" /srv/archive_meta
    run sudo usermod -d "$NEW_HOME_DIR" -m "$SVC"
    [ "$APPLY" = 1 ] && { [ "$(getent passwd "$SVC" | cut -d: -f6)" = "$NEW_HOME_DIR" ] && sudo -u "$SVC" test -w "$NEW_HOME_DIR" || die "the move did not take — read usermod's output"; ok "home is $NEW_HOME_DIR"; }
  fi
fi

# ------------------------------------------------------------------ 4
hdr "4  Staging: $STAGING, and /srv/acache back to root"
if [ "$(stat -c %U "$ACACHE")" != root ]; then
  note "$ACACHE is owned by $(stat -c %U:%G "$ACACHE") (mode $(stat -c %a "$ACACHE")) — the 2026-09-13 run chowned it; it was root:root"
  if part "chown root:root $ACACHE (mode stays $(stat -c %a "$ACACHE"))?"; then run sudo chown root:root "$ACACHE"; fi
else ok "$ACACHE is owned by root"; fi
if part "Create $STAGING (tapectl, 0700) and give $SVC traverse on $ACACHE?"; then
  run sudo setfacl -m "u:$SVC:x" "$ACACHE"
  run sudo install -d -o "$SVC" -g "$SVC" -m 0700 "$STAGING"
fi

# ------------------------------------------------------------------ 5
hdr "5  The catalog-backup directory: $BACKUP"
if part "Create $BACKUP (tapectl, 0700)?"; then run sudo install -d -o "$SVC" -g "$SVC" -m 0700 "$BACKUP"; fi

# ------------------------------------------------------------------ 6
hdr "6  Packages"
# gzip, xz-utils and zstd: the decompressors step 4's `cargo test` runs (tests/test_dependencies.rs)
# and the heir's RESTORE.sh needs for a compressed staging; 1.x never needed zstd (ADR-0012 item 341, OPS-3).
PKGS=(mtx build-essential libacl1-dev libattr1-dev gzip xz-utils zstd acl attr python3)
MISSING=(); for p in "${PKGS[@]}"; do dpkg-query -W -f='${Status}' "$p" 2>/dev/null | grep "ok installed" >/dev/null || MISSING+=("$p"); done
if [ "${#MISSING[@]}" = 0 ]; then ok "all present"
elif part "apt-get install ${MISSING[*]}?"; then run sudo apt-get install -y "${MISSING[@]}"; fi

# ------------------------------------------------------------------ 7
hdr "7  GNU tar $TAR_VER in /usr/local (ACL support)"
# The version alone is not the proof (#563): a tar built without libacl prints
# the same version and writes no ACL at all. So the check is a real ACL entry.
tar_acl_proof() {
  local dir out; dir="$(mktemp -d "$WORK/tar-proof.XXXXXX")"
  ( cd "$dir" && : > f && setfacl -m u:1:r,g:2:r f ) || { rm -rf "$dir"; return 2; }
  out="$( cd "$dir" && /usr/local/bin/tar --format=pax --numeric-owner --xattrs --acls --xattrs-exclude='system.posix_acl_*' -cf - f | tr -c '[:print:]\n' '\n' | grep -a '^user:' || true )"
  rm -rf "$dir"
  case "$out" in *"user:1:r--"*) return 0 ;; *) return 1 ;; esac
}
if [ -x /usr/local/bin/tar ] && /usr/local/bin/tar --version </dev/null 2>&1 | head -1 | grep "tar (GNU tar) $TAR_VER" >/dev/null; then ok "/usr/local/bin/tar is $TAR_VER"
elif part "Download, verify, build and install GNU tar $TAR_VER (a few minutes)?"; then
  run mkdir -p "$WORK"
  run curl -fsSL -o "$WORK/tar-$TAR_VER.tar.xz" "$TAR_URL"
  if [ "$APPLY" = 1 ]; then
    echo "$TAR_SHA256  $WORK/tar-$TAR_VER.tar.xz" | sha256sum -c - || die "checksum mismatch — not building"
  fi
  run rm -rf "$WORK/tar-$TAR_VER"
  run tar -xJf "$WORK/tar-$TAR_VER.tar.xz" -C "$WORK"
  # The --with- switches are tar's defaults: a missing libacl-dev does NOT fail
  # configure (tar 1.35 configure.ac sets with_posix_acls=no), so the ldd check
  # and the ACL proof below are what catch it. /usr/local leaves /bin/tar (1.30)
  # alone: the system keeps its own tar, tapectl's [tar] binary names this one.
  run bash -c "cd '$WORK/tar-$TAR_VER' && FORCE_UNSAFE_CONFIGURE=1 ./configure --prefix=/usr/local --with-posix-acls --with-xattrs --with-selinux=no"
  run make -C "$WORK/tar-$TAR_VER" -j"$(nproc)"
  run sudo make -C "$WORK/tar-$TAR_VER" install
  if [ "$APPLY" = 1 ]; then
    /usr/local/bin/tar --version </dev/null 2>&1 | head -1 | grep "tar (GNU tar) $TAR_VER" >/dev/null || die "/usr/local/bin/tar is not $TAR_VER after install"
    ldd /usr/local/bin/tar | grep libacl >/dev/null || die "/usr/local/bin/tar does not link libacl — it was built without ACL support"
    /bin/tar --version </dev/null 2>&1 | head -1 | grep "tar (GNU tar) $TAR_VER" >/dev/null && die "/bin/tar changed: the system's tar must stay as it was"
    tar_acl_proof || die "/usr/local/bin/tar $TAR_VER does not write ACL entries by number (or the proof could not run on $WORK's filesystem)"
    ok "GNU tar $TAR_VER installed, linked to libacl, and it writes ACL entries by number; /bin/tar is untouched"
  fi
fi

# ------------------------------------------------------------------ 8
hdr "8  You may act as $SVC without a password"
SUDOERS=/etc/sudoers.d/tapectl-operator
RULE="$(id -un) ALL=($SVC) NOPASSWD: ALL"
if sudo -n -u "$SVC" true 2>/dev/null; then ok "$(id -un) can already run commands as $SVC without a password"
elif part "Install $SUDOERS: '$RULE' (validated with visudo first)?"; then
  # Scoped to the service user only: root-level sudo (setfacl, install,
  # usermod, systemctl) still asks, and those happen with you at the keyboard.
  TMP_RULE="$(mktemp)"; printf '%s\n' "$RULE" > "$TMP_RULE"
  run sudo visudo -cf "$TMP_RULE"
  run sudo install -m 0440 -o root -g root "$TMP_RULE" "$SUDOERS"
  rm -f "$TMP_RULE"
  [ "$APPLY" = 1 ] && { sudo -k; sudo -n -u "$SVC" true 2>/dev/null && ok "no password needed as $SVC" || die "the rule did not take — sudo -l shows what is in force"; }
fi

# ------------------------------------------------------------------ 9
hdr "9  Host levers for the drive's feed: what works here (printed, never applied)"
cat <<EOF
   tapectl raises its own tape commands' priority (TAPE_NICE / TAPE_IONICE in
   home2.profile, issue #432). On this host as configured, neither reaches what
   competes with a write (measured 2026-10-20, issue #488; research note
   docs/research/2026-10-20-write-shaping.md §5.7):
   - nice ranks tapectl only among tasks in its own cgroup. $VM's vCPU
     threads run in system.slice/libvirtd.service and docker's java in
     another, and the kernel shares a CPU between cgroups by group weight.
   - ionice changes nothing: the staging disks use mq-deadline, which on this
     kernel (4.19) does not act on I/O priority.
   - The libvirt weights this section used to print (virsh schedinfo
     cpu_shares, virsh blkiotune) write $VM's machine cgroup, which holds none
     of its vCPU threads here; blkiotune also needs cfq or bfq. As placed
     today, neither changes anything, so they are no longer suggested.

   The lever that does work is CPU affinity: virsh vcpupin and emulatorpin for
   $VM (the cpuset controller places its threads correctly) and taskset for
   tapectl. Whether to pin, and which cores, is a HOST decision between the
   CTO and homorg's founder, whose work runs in $VM, and it waits for #488's
   measurements. This script does not do it.
EOF

hdr "Next"
cat <<EOF
   cd ~/devel/git/tapectl && git fetch --tags && git checkout v2.4.0
   git describe --tags        # must read v2.4.0 (a tag checkout is detached: never git pull on it)
   tmux new -s tapectl        # staging, writing and verifying run for days
   scripts/first-run.sh --profile contrib/hosts/home2.profile --to 6
   ... read what steps 1-6 found, then, with paper ready for the escrow secret:
   scripts/first-run.sh --profile contrib/hosts/home2.profile --from 7 --to 12
   ... after writing the secret down: tmux clear-history (it is in the scrollback)
   ... after the rehearsal: unload EW7VWMVKF6 (mt -f <dev> offline), load a production cartridge
   scripts/first-run.sh --profile contrib/hosts/home2.profile --from 13
EOF
