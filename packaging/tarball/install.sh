#!/bin/sh
# install.sh: tapectl's package on a host without dpkg.
#
#   sudo ./install.sh              install, or upgrade what an install.sh put here
#   ./install.sh --root DIR        the same below DIR, for a test or a staged tree
#
# It copies root/ into place and runs the package's own four scripts with the
# arguments dpkg gives them, in dpkg's order, a refusal unwound as dpkg unwinds
# it (docs/design/v2.6-install-plan.md 4.1 and 7.1). It installs no other
# package: docs/install.md lists the tools tapectl needs.
#
# With --root the files and folders go below DIR, but the account tools are the
# ones on PATH and act on THIS host.
#
# What is recorded, both in /usr/lib/tapectl: VERSION, so the next install.sh
# knows what it upgrades, and INSTALLED-FILES, so an upgrade and uninstall.sh
# remove exactly what was put here.
set -eu
umask 022

die() {
	echo "install.sh: $*" >&2
	exit 1
}

ROOT='' STAGED=no
while [ $# -gt 0 ]; do
	case $1 in
	--root)
		[ -n "${2:-}" ] || die "--root needs a folder"
		ROOT=$2 STAGED=yes
		shift 2
		;;
	*) die "usage: install.sh [--root DIR]" ;;
	esac
done
if [ "$STAGED" = yes ]; then
	[ -d "$ROOT" ] || die "$ROOT is not a folder"
	ROOT=$(cd "$ROOT" && pwd)
	[ "$ROOT" != / ] || die "--root / is an install without --root"
else
	[ "$(id -u)" = 0 ] || die "run it as root: sudo ./install.sh"
	# Two installs of one program: the package's upgrade would know nothing of
	# this one.
	if command -v dpkg-query >/dev/null 2>&1; then
		# shellcheck disable=SC2016  # dpkg-query's own format, not the shell's
		case $(dpkg-query -W -f '${db:Status-Status}' tapectl 2>/dev/null) in
		'' | not-installed | config-files) ;;
		*) die "the tapectl package is installed on this host: upgrade it with the .deb" ;;
		esac
	fi
fi
export TAPECTL_PKG_ROOT="$ROOT"

HERE=$(cd "$(dirname "$0")" && pwd)
{ [ -d "$HERE/root/usr" ] && [ -f "$HERE/VERSION" ]; } ||
	die "$HERE is not an unpacked tapectl tarball"
script() {
	name=$1
	shift
	"$HERE/maintainer/$name" "$@"
}
is_version() {
	case $1 in
	*[!0-9.]* | .* | *. | *..*) return 1 ;;
	*.*.*.*) return 1 ;;
	*.*.*) return 0 ;;
	*) return 1 ;;
	esac
}

NEW=$(cat "$HERE/VERSION")
is_version "$NEW" || die "$HERE/VERSION does not hold a version"
LIB=$ROOT/usr/lib/tapectl
OLD=''
if [ -e "$LIB/VERSION" ]; then
	OLD=$(cat "$LIB/VERSION")
	is_version "$OLD" || die "$LIB/VERSION does not hold a version, so what is installed here is not known"
fi

FILES=$(mktemp)
COPIED=no
# Until the first file is replaced, any way out leaves the host as it was.
unwind() {
	rc=$?
	trap - EXIT
	if [ "$rc" != 0 ] && [ "$COPIED" = no ]; then
		while IFS= read -r f; do rm -f "$ROOT/$f.tapectl-new"; done <"$FILES"
		if [ -n "$OLD" ]; then
			script postrm abort-upgrade "$OLD" "$NEW" || :
			script postinst abort-upgrade "$NEW" || :
		else
			script postrm abort-install || :
		fi
		echo "install.sh: nothing was installed" >&2
	elif [ "$rc" != 0 ]; then
		echo "install.sh: it stopped part way: run it again" >&2
	fi
	rm -f "$FILES"
	exit "$rc"
}
trap unwind EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

(cd "$HERE/root" && find usr -type f | LC_ALL=C sort) >"$FILES"
if [ -n "$OLD" ]; then
	script prerm upgrade "$NEW"
	script preinst upgrade "$OLD" "$NEW"
else
	script preinst install
fi

# Every file beside its place first, then each renamed over the old one: a full
# disk stops the first half with nothing changed, and a program that is running
# is replaced and not written into. The owner is who runs this, root; the mode is
# said, since an unpacked tarball has the owner and umask of who unpacked it.
while IFS= read -r f; do
	mkdir -p "$(dirname "$ROOT/$f")"
	cp "$HERE/root/$f" "$ROOT/$f.tapectl-new"
	if [ -x "$HERE/root/$f" ]; then mode=0755; else mode=0644; fi
	chmod "$mode" "$ROOT/$f.tapectl-new"
done <"$FILES"
COPIED=yes
while IFS= read -r f; do mv -f "$ROOT/$f.tapectl-new" "$ROOT/$f"; done <"$FILES"

# What the old version had and this one has not. A line that is not a file
# below usr/ is never followed.
if [ -f "$LIB/INSTALLED-FILES" ]; then
	while IFS= read -r f; do
		case $f in
		*..* | *//*) continue ;;
		usr/*) ;;
		*) continue ;;
		esac
		grep -Fx -e "$f" "$FILES" >/dev/null || rm -f "$ROOT/$f"
	done <"$LIB/INSTALLED-FILES"
fi
cp "$FILES" "$LIB/INSTALLED-FILES.tapectl-new"
chmod 0644 "$LIB/INSTALLED-FILES.tapectl-new"
mv -f "$LIB/INSTALLED-FILES.tapectl-new" "$LIB/INSTALLED-FILES"
echo "$NEW" >"$LIB/VERSION.tapectl-new"
chmod 0644 "$LIB/VERSION.tapectl-new"
mv -f "$LIB/VERSION.tapectl-new" "$LIB/VERSION"

script postinst configure "$OLD"
