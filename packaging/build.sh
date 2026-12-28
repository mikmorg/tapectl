#!/usr/bin/env bash
# build.sh: tapectl's package and its tarball, both from one tree.
#
#   packaging/build.sh --binary PATH --version X.Y.Z --out DIR [--age-dir DIR]
#
# docs/design/v2.6-install-plan.md 4.1 and 4.3. It builds no program: PATH is
# the release's static one (ADR-0012 item 230, one release build), and the
# version it reports must be X.Y.Z. Made in DIR:
#
#   tapectl_X.Y.Z_amd64.deb
#   tapectl-X.Y.Z-x86_64-linux.tar.gz
#
# The age the package carries is the release src/crypto/heir_age.rs pins. It is
# downloaded, or taken from --age-dir (`age` and `age-keygen`), and checked
# against those pins either way.
#
# SOURCE_DATE_EPOCH, when set, is every file's time, so the same inputs give the
# same two files.
#
# TAPECTL_BUILD_AGE_PINS is a TEST SEAM (tests/packaging_tree.rs): another file
# to read the pins from, spelled as heir_age.rs spells them. No release sets it.
set -euo pipefail
umask 022
export LC_ALL=C

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
PINS=${TAPECTL_BUILD_AGE_PINS:-$REPO/src/crypto/heir_age.rs}

die() {
	echo "build.sh: $*" >&2
	exit 1
}
usage() {
	echo "usage: packaging/build.sh --binary PATH --version X.Y.Z --out DIR [--age-dir DIR]" >&2
	exit 2
}

BINARY='' VERSION='' OUT='' AGE_DIR=''
while [ $# -gt 0 ]; do
	[ $# -ge 2 ] || usage
	case $1 in
	--binary) BINARY=$2 ;;
	--version) VERSION=$2 ;;
	--out) OUT=$2 ;;
	--age-dir) AGE_DIR=$2 ;;
	*) usage ;;
	esac
	shift 2
done
{ [ -n "$BINARY" ] && [ -n "$VERSION" ] && [ -n "$OUT" ]; } || usage

[[ $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--version $VERSION is not X.Y.Z"
for tool in dpkg-deb tar gzip xz sha256sum; do
	command -v "$tool" >/dev/null || die "$tool is not on PATH"
done
{ [ -f "$BINARY" ] && [ -x "$BINARY" ]; } || die "--binary $BINARY is not a program"
BINARY=$(realpath "$BINARY")
# The upgrade's finish shows these notes, and stops without them.
[ -f "$REPO/docs/releases/$VERSION.md" ] ||
	die "there are no release notes docs/releases/$VERSION.md: this tree is not the release $VERSION"
EPOCH=${SOURCE_DATE_EPOCH:-$(date +%s)}
[[ $EPOCH =~ ^[0-9]+$ ]] || die "SOURCE_DATE_EPOCH=$EPOCH is not a number of seconds"
export SOURCE_DATE_EPOCH=$EPOCH

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
STAGE=$WORK/stage
mkdir "$STAGE" "$WORK/home"

# The program, in a home of its own: it must see no archive of this account.
program() { env -u TAPECTL_HOME HOME="$WORK/home" "$BINARY" "$@"; }
said=$(program --version) || die "$BINARY --version failed"
[[ $said == "tapectl $VERSION "* ]] || die "$BINARY says \"$said\", not tapectl $VERSION"

# put MODE SOURCE DEST: one file of the tree. The modes are said here, never
# taken from a checkout, whose group bits follow the builder's umask.
put() { install -D -m "$1" "$2" "$STAGE/$3"; }

# ---- the tree's own files, and the program
while IFS= read -r -d '' f; do
	mode=0644
	[ ! -x "$REPO/packaging/tree/$f" ] || mode=0755
	put "$mode" "$REPO/packaging/tree/$f" "$f"
done < <(cd "$REPO/packaging/tree" && find . -type f -printf '%P\0')
put 0755 "$BINARY" usr/bin/tapectl

# ---- man pages and completion
for page in "$REPO"/docs/man/*.1; do
	put 0644 "$page" "usr/share/man/man1/${page##*/}"
done
gzip -9n "$STAGE"/usr/share/man/man1/*.1

COMPLETION=$WORK/completion
program completions bash >"$COMPLETION" || die "$BINARY completions bash failed"
grep '^_tapectl()' "$COMPLETION" >/dev/null || die "$BINARY completions bash printed no _tapectl function"
cat >>"$COMPLETION" <<'OPCOMPLETE'

# tapectl-op runs tapectl as the service user: the same words, the same function.
if [[ "${BASH_VERSINFO[0]}" -eq 4 && "${BASH_VERSINFO[1]}" -ge 4 || "${BASH_VERSINFO[0]}" -gt 4 ]]; then
    complete -F _tapectl -o nosort -o bashdefault -o default tapectl-op
else
    complete -F _tapectl -o bashdefault -o default tapectl-op
fi
OPCOMPLETE
# bash loads a completion by the command's name, so each has a file.
for name in tapectl tapectl-op; do
	put 0644 "$COMPLETION" "usr/share/bash-completion/completions/$name"
done

# ---- the docs a host needs without a checkout
DOC=usr/share/doc/tapectl
for f in install.md operator-guide.md keys-and-recovery.md configuration.md; do
	put 0644 "$REPO/docs/$f" "$DOC/$f"
done
put 0644 "$REPO/LICENSE" "$DOC/LICENSE"
# What a program or a printed command reads is not under share/doc: a minimal
# Ubuntu installs nothing there (dpkg's path-exclude), and an upgrade's finish
# needs the notes.
SHARE=usr/share/tapectl
for f in "$REPO"/docs/releases/*.md; do put 0644 "$f" "$SHARE/releases/${f##*/}"; done
examples=0
for f in "$REPO"/contrib/hosts/*.toml; do
	[ -f "$f" ] || continue
	put 0644 "$f" "$SHARE/hosts/${f##*/}"
	examples=1
done
[ "$examples" = 1 ] || echo "build.sh: note: contrib/hosts/ holds no answers file, so the package has no example of one" >&2

# ---- the rehearsal suite: the script, and the two it finds beside itself
for f in lifecycle-suite.sh mhvtl-device.sh; do
	put 0755 "$REPO/scripts/$f" "usr/lib/tapectl/rehearsal/$f"
done
put 0644 "$REPO/scripts/lib/tape-lock.sh" usr/lib/tapectl/rehearsal/lib/tape-lock.sh

# ---- age, at the pins
# pin NAME: the one quoted value of NAME in the pinned release's constant. The
# value may stand on the line after its name.
pin() {
	local v
	v=$(sed -n '/^pub const HEIR_AGE:/,/^};/p' "$PINS" | tr '\n' ' ' |
		grep -oE "[ {]$1: *\"[^\"]*\"" | sed 's/.*"\(.*\)"$/\1/') || :
	[ -n "$v" ] && [ "$(wc -l <<<"$v")" = 1 ] || die "$PINS does not pin $1 once"
	printf '%s' "$v"
}
# check_pin FILE NAME: FILE's sha256 is the pin NAME.
check_pin() {
	local want got
	want=$(pin "$2")
	[[ $want =~ ^[0-9a-f]{64}$ ]] || die "$PINS: $2 is not a sha256"
	got=$(sha256sum <"$1") || die "cannot read $1"
	got=${got%% *}
	[ "$got" = "$want" ] || die "$1 has sha256 $got, not the pin $want ($2)"
}
if [ -z "$AGE_DIR" ]; then
	url=$(pin tarball_url)
	mkdir "$WORK/age"
	echo "build.sh: downloading $url" >&2
	curl -fsSL -o "$WORK/age.tar.gz" "$url" || die "the download of $url failed"
	check_pin "$WORK/age.tar.gz" tarball_sha256
	tar -xzf "$WORK/age.tar.gz" -C "$WORK/age" --no-same-owner
	AGE_DIR=$WORK/age/age
fi
for t in age:age_sha256 age-keygen:keygen_sha256; do
	[ -f "$AGE_DIR/${t%%:*}" ] || die "$AGE_DIR has no ${t%%:*}"
	put 0755 "$AGE_DIR/${t%%:*}" "usr/lib/tapectl/${t%%:*}"
	# The copy is what is checked, so nothing can change in between.
	check_pin "$STAGE/usr/lib/tapectl/${t%%:*}" "${t##*:}"
done
put 0644 "$REPO/src/crypto/age-LICENSE" usr/lib/tapectl/age-LICENSE
check_pin "$STAGE/usr/lib/tapectl/age-LICENSE" license_sha256

# ---- the tarball: the tree, the maintainer scripts, and their two callers
NAME=tapectl-$VERSION-x86_64-linux
TOP=$WORK/tar/$NAME
mkdir -p "$TOP/maintainer"
cp -R "$STAGE" "$TOP/root"
for s in preinst postinst prerm postrm; do
	install -m 0755 "$REPO/packaging/debian/$s" "$TOP/maintainer/$s"
done
install -m 0755 "$REPO/packaging/tarball/install.sh" "$REPO/packaging/tarball/uninstall.sh" "$TOP/"
echo "$VERSION" >"$TOP/VERSION"
find "$WORK/tar" -exec touch -h -d "@$EPOCH" {} +
tar -C "$WORK/tar" --sort=name --format=gnu --owner=0 --group=0 --numeric-owner \
	-cf - "$NAME" | gzip -9n >"$WORK/$NAME.tar.gz"

# ---- the package: the same tree, with DEBIAN/ in it
# KiB, each file rounded up, so the figure is the tree's and not the disk's.
size=$(find "$STAGE" -type f -printf '%s\n' | awk '{ n += int(($1 + 1023) / 1024) } END { print n }')
mkdir "$STAGE/DEBIAN"
sed -e "s/@VERSION@/$VERSION/" -e "s/@INSTALLED_SIZE@/$size/" \
	"$REPO/packaging/debian/control.in" >"$STAGE/DEBIAN/control"
for s in preinst postinst prerm postrm; do
	install -m 0755 "$REPO/packaging/debian/$s" "$STAGE/DEBIAN/$s"
done
find "$STAGE" -exec touch -h -d "@$EPOCH" {} +
DEB=tapectl_${VERSION}_amd64.deb
# xz by name: Debian 10 and 11 cannot unpack the zstd Ubuntu's dpkg-deb picks.
dpkg-deb --root-owner-group -Zxz --build "$STAGE" "$WORK/$DEB" >&2

mkdir -p "$OUT"
mv -f "$WORK/$DEB" "$WORK/$NAME.tar.gz" "$OUT/"
cd "$OUT"
sha256sum "$DEB" "$NAME.tar.gz"
