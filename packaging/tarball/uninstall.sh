#!/bin/sh
# uninstall.sh: take off what install.sh put on.
#
#   sudo ./uninstall.sh            what `apt remove` does
#   sudo ./uninstall.sh --purge    then what `apt purge` does
#   --root DIR                     below DIR, as install.sh
#
# It removes the files install.sh recorded and runs the package's own scripts.
# Neither form removes the config, the state folder with its keys, the logs, a
# backup or an account: --purge prints the lines that do.
set -eu

die() {
	echo "uninstall.sh: $*" >&2
	exit 1
}

ROOT='' STAGED=no PURGE=no
while [ $# -gt 0 ]; do
	case $1 in
	--root)
		[ -n "${2:-}" ] || die "--root needs a folder"
		ROOT=$2 STAGED=yes
		shift 2
		;;
	--purge)
		PURGE=yes
		shift
		;;
	*) die "usage: uninstall.sh [--purge] [--root DIR]" ;;
	esac
done
if [ "$STAGED" = yes ]; then
	[ -d "$ROOT" ] || die "$ROOT is not a folder"
	ROOT=$(cd "$ROOT" && pwd)
	[ "$ROOT" != / ] || die "--root / is an uninstall without --root"
else
	[ "$(id -u)" = 0 ] || die "run it as root: sudo ./uninstall.sh"
	# The package's install is dpkg's to take off; a purge here would take the
	# settings from under it.
	if command -v dpkg-query >/dev/null 2>&1; then
		# shellcheck disable=SC2016  # dpkg-query's own format, not the shell's
		case $(dpkg-query -W -f '${db:Status-Status}' tapectl 2>/dev/null) in
		'' | not-installed | config-files) ;;
		*) die "the tapectl package is installed on this host, and nothing was removed: apt remove tapectl, or apt purge tapectl" ;;
		esac
	fi
fi
export TAPECTL_PKG_ROOT="$ROOT"
HERE=$(cd "$(dirname "$0")" && pwd)
LIB=$ROOT/usr/lib/tapectl
RECORD=$LIB/INSTALLED-FILES

if [ -f "$RECORD" ]; then
	if ! "$HERE/maintainer/prerm" remove; then
		"$HERE/maintainer/postinst" abort-remove || :
		die "nothing was removed"
	fi
	# A copy, since the record lies in a folder that goes.
	files=$(mktemp)
	trap 'rm -f "$files"' EXIT
	cp "$RECORD" "$files"
	while IFS= read -r f; do
		case $f in
		*..* | *//*) continue ;;
		usr/*) ;;
		*) continue ;;
		esac
		rm -f "$ROOT/$f"
	done <"$files"
	rm -f "$RECORD" "$LIB/VERSION"
	# tapectl's own folders, the deepest first, and only when empty.
	for d in "$LIB/rehearsal/lib" "$LIB/rehearsal" "$LIB" \
		"$ROOT/usr/share/doc/tapectl/examples/hosts" \
		"$ROOT/usr/share/doc/tapectl/examples" \
		"$ROOT/usr/share/doc/tapectl/releases" "$ROOT/usr/share/doc/tapectl"; do
		if [ -d "$d" ]; then rmdir "$d" 2>/dev/null || echo "uninstall.sh: $d is not empty, and stays" >&2; fi
	done
	"$HERE/maintainer/postrm" remove
elif [ "$PURGE" = no ]; then
	die "no install.sh has installed tapectl here ($RECORD is not there)"
elif [ -e "$ROOT/usr/bin/tapectl" ]; then
	# After an uninstall there is no program, and a purge may still follow.
	die "$ROOT/usr/bin/tapectl is there and no install.sh put it there ($RECORD is not there), so its settings stay: nothing was removed"
fi
[ "$PURGE" = no ] || "$HERE/maintainer/postrm" purge
