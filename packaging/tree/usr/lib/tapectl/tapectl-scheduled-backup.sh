#!/usr/bin/env bash
#
# tapectl scheduled catalog backup (ADR-0012, 2026-09-24 amendment, item 5:
# "a timer-driven `db backup` to a second disk after every session").
#
# Copies the live catalog (`tapectl.db`) to a timestamped file in
# $TAPECTL_BACKUP_DIR with `tapectl db backup`, keeps the newest
# $TAPECTL_BACKUP_KEEP copies, and reports. Both come from the host's values,
# /etc/default/tapectl, which the unit reads (EnvironmentFile=); without them
# the defaults below hold. Same wrapper shape as
# tapectl-scheduled-audit.sh: a timer decides *when*; nothing here touches a
# tape, a cartridge or a device node (the unit sets PrivateDevices=true).
#
# What this backs up, and what it does not:
#
#   - The CATALOG ONLY. `db backup` is SQLite's online backup API, so the copy
#     is consistent even while another tapectl command holds the database.
#   - NOT the private keys. `db backup --include-keys` exists but is opt-in
#     (issue #40): a key copy turns the backup destination into a key-escrow
#     point, and a catalog without keys is useless to a thief. The escrow
#     key's backup is the Heir Kit (`key escrow-kit`) with its hand-written
#     secret; the kit holds no private key. The operator's and the tenants'
#     private keys are backed up only by a copy of the home you make on
#     purpose: `tapectl db backup DIR --include-keys` to media as secret as
#     the home, or a copy of the home itself (docs/keys-and-recovery.md,
#     "What your backups contain"; docs/install.md, "Moving to a new host").
#     TAPECTL_BACKUP_INCLUDE_KEYS=1 turns it on if you have decided that the
#     destination is as secret as the home itself.
#   - NOT config.toml. It is small and hand-editable; keep it in the same
#     place you keep the keys.
#
# The copy is checked for the SQLite header before it counts (a zero-byte or
# non-database file is a failure, not a backup), and `db fsck` runs against
# the LIVE database afterwards so a corrupt catalog is reported the same day
# it is backed up — a backup of a corrupt database is still worth having,
# but the failure must be visible in `systemctl status`.
#
# Retention is skipped when that fsck failed (any exit but 0 and 75): the
# older copies may be the only ones from before the damage.
#
# Retention prunes ONLY files this script named (tapectl-<UTC stamp>.db),
# newest first by name, which sorts by time because the stamp is ISO-8601
# basic. Anything else in the directory is left alone. The copy this run just
# wrote is never pruned and counts toward $TAPECTL_BACKUP_KEEP (#470): with a
# clock that went backwards (a dead CMOS battery, a timer firing before NTP)
# it would otherwise sort last and be deleted by its own run. A copy named
# later than this run's stamp is reported, since it holds a retention slot.
#
# Exit status: nonzero if the backup failed its header check, or fsck
# reported problems. 75 (with no /fail ping) if the catalog was busy — another
# tapectl command held its write lock past tapectl's wait (issue #377); that
# is "retry later", not a failure. Pruning failures are logged, never fatal.
#
# Optional healthchecks.io-style pinging: TAPECTL_HEALTHCHECK_URL, fail-open,
# same rule as the audit wrapper (monitoring must never break the thing it
# monitors).

set -uo pipefail
# NOTE: deliberately no `set -e`. Exit codes are data here, captured and
# reported; `-e` would abort before the report.

TAPECTL=${TAPECTL_BIN:-tapectl}
# Every tapectl call below is given the system config by name, so which archive
# this run works on never depends on $HOME or on a stray ~/.tapectl (the
# file's [paths] table says where the catalog and the logs are).
CONFIG=/etc/tapectl/config.toml
DIR=${TAPECTL_BACKUP_DIR:-/var/backups/tapectl}
KEEP=${TAPECTL_BACKUP_KEEP:-14}
INCLUDE_KEYS=${TAPECTL_BACKUP_INCLUDE_KEYS:-0}
HC=${TAPECTL_HEALTHCHECK_URL:-}

ping_hc() {
	# $1: path suffix ("/start", "/fail", "" for success)
	[ -n "$HC" ] || return 0
	command -v curl >/dev/null 2>&1 || return 0
	curl -fsS -m 10 --retry 3 -o /dev/null "${HC}${1}" || true
}

fail() {
	echo "backup: FAILED — $*" >&2
	ping_hc /fail
	exit 1
}

# At least 1: with 0 the prune below would delete the copy just written.
case "$KEEP" in
'' | *[!0-9]* | 0) fail "TAPECTL_BACKUP_KEEP must be an integer >= 1, got '$KEEP'" ;;
esac

ping_hc /start

# The unit's ProtectSystem=strict makes the directory read-only unless it is
# in ReadWritePaths, and `tapectl setup --system` creates it before the first
# run. A directory that is not there is refused, never made, as `db backup`
# refuses it: a backup disk that is not mounted would otherwise quietly grow
# the directory on the filesystem below, where nobody looks for the copies.
[ -d "$DIR" ] || fail "the backup directory $DIR does not exist. Is its filesystem mounted? Nothing was created: making it would put the copies on the filesystem below the mount. Mount it (or create the directory yourself, if it belongs there), then run this again"
[ -w "$DIR" ] || fail "$DIR is not writable by $(id -un)"

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="$DIR/tapectl-$STAMP.db"

echo "== tapectl db backup $OUT =="
if [ "$INCLUDE_KEYS" = 1 ]; then
	"$TAPECTL" --config "$CONFIG" db backup "$OUT" --include-keys
else
	"$TAPECTL" --config "$CONFIG" db backup "$OUT"
fi
rc=$?
if [ "$rc" -eq 75 ]; then
	# Issue #377: another tapectl command held the catalog past tapectl's
	# wait. Not a broken catalog, so not /fail; no backup this run, and the
	# next timer run (or a manual `systemctl start`) tries again.
	rm -f "$OUT"
	echo "backup: catalog busy — another tapectl command holds the catalog; no backup this run, retry later" >&2
	exit 75
fi
[ "$rc" -eq 0 ] || fail "tapectl db backup exited $rc"

# A backup that is not a SQLite database is not a backup. The header is the
# 16 bytes "SQLite format 3\0"; checking it needs no sqlite3 binary.
if [ ! -s "$OUT" ] || [ "$(head -c 15 "$OUT" 2>/dev/null)" != "SQLite format 3" ]; then
	rm -f "$OUT"
	fail "$OUT is not a SQLite database (removed)"
fi
chmod 0600 "$OUT" || true
echo "backup: $OUT ($(stat -c %s "$OUT") bytes)"

echo
echo "== tapectl db fsck (live database) =="
"$TAPECTL" --config "$CONFIG" db fsck
fsck_rc=$?

echo
if [ "$fsck_rc" -ne 0 ] && [ "$fsck_rc" -ne 75 ]; then
	# The live catalog failed its check: every older copy is kept, since
	# those from before the damage may be the only good ones left.
	echo "retention: skipped — the live catalog failed db fsck (exit $fsck_rc); older copies kept"
	echo "backup: written, but db fsck reported problems (exit $fsck_rc) — the LIVE catalog needs attention" >&2
	ping_hc /fail
	exit "$fsck_rc"
fi
echo "== retention: keep newest $KEEP in $DIR =="
# Newest first by name (the stamp sorts chronologically); everything after
# the first $KEEP is pruned. `-maxdepth 1` and the exact glob mean nothing
# this script did not write is ever a candidate.
n=1 # the copy just written, always kept
pruned=0
while IFS= read -r f; do
	[ "$f" = "$OUT" ] && continue
	[[ "$(basename "$f")" > "$(basename "$OUT")" ]] \
		&& echo "retention: $(basename "$f") is named later than this run's copy: the clock was ahead when it was written, or is behind now" >&2
	n=$((n + 1))
	[ "$n" -le "$KEEP" ] && continue
	if rm -f -- "$f"; then
		pruned=$((pruned + 1))
		# A --include-keys sibling (`<name>.keys/`) goes with its database.
		[ -d "${f%.db}.keys" ] && rm -rf -- "${f%.db}.keys"
	else
		echo "retention: could not remove $f" >&2
	fi
done < <(find "$DIR" -maxdepth 1 -type f -name 'tapectl-[0-9]*T[0-9]*Z.db' -print | sort -r)
echo "retention: $((n - pruned)) kept, $pruned pruned"
[ -f "$OUT" ] || fail "the copy just written ($OUT) is gone after retention"

if [ "$fsck_rc" -eq 75 ]; then
	echo "backup: ok; db fsck skipped — catalog busy (another tapectl command holds it), retry later" >&2
	ping_hc ""
	exit 0
fi
if [ "$fsck_rc" -ne 0 ]; then
	echo "backup: written, but db fsck reported problems (exit $fsck_rc) — the LIVE catalog needs attention" >&2
	ping_hc /fail
	exit "$fsck_rc"
fi
echo "backup: ok"
ping_hc ""
exit 0
