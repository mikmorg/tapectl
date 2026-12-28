#!/usr/bin/env bash
# build-gnu-tar.sh — build GNU tar 1.35 with ACL support into /usr/local, for a
# host whose own tar is below tapectl's floor. Part of the tapectl package.
#
# tapectl writes every archive with GNU tar, and holds it to a floor: 1.35 or
# later, built with ACL support (ADR-0012 items 274 and 275; #563). Below 1.35
# --numeric-owner does not reach an ACL entry, so a name would be written into
# the stream; a 1.35 built without libacl prints the same version and writes no
# ACL at all. Debian 13 and Ubuntu 24.04 and later ship a tar that passes;
# Debian 10 to 12 and Ubuntu 22.04 do not. `tapectl setup --system` names this
# script where the host's tar fails. Only a host that WRITES is held to the
# floor: any tar reads a tape.
#
# What it does, in order:
#
#   1  refuses to run as root, and names every build tool that is missing
#      (it installs no package itself)
#   2  downloads tar-1.35.tar.xz from ftp.gnu.org and checks it against the
#      sha256 pinned below: a file that does not match is never unpacked
#   3  builds it in your own cache folder
#   4  proves the BUILT tar before anything is installed: the version, that it
#      links libacl, and a real ACL entry written into a pax stream by number
#      and read back out of it
#   5  asks, then runs `sudo make install` into /usr/local (--yes answers yes)
#   6  runs the same three proofs on /usr/local/bin/tar, and checks that the
#      system's own tar is byte for byte what it was
#
# The system's tar is never touched: /usr/local/bin/tar is a second tar, which
# tapectl uses once its config names it (the last lines this script prints).
# A /usr/local/bin/tar that already passes is left as it is.
#
# Usage: bash /usr/share/doc/tapectl/build-gnu-tar.sh [--yes]
set -euo pipefail

TAR_VER=1.35
# sha256 of tar-1.35.tar.xz from https://ftp.gnu.org/gnu/tar/ (the same value
# the release's signature file carries; verified against the GNU keyring on
# 2026-11-17). A new TAR_VER needs a new pin.
TAR_SHA256=4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16
TAR_URL="https://ftp.gnu.org/gnu/tar/tar-$TAR_VER.tar.xz"
PREFIX=/usr/local
DEST="$PREFIX/bin/tar"
WORK="${XDG_CACHE_HOME:-${HOME:-/nonexistent}/.cache}/tapectl"
YES=0

if [ -t 1 ]; then B=$'\e[1m'; R=$'\e[0m'; Y=$'\e[33m'; G=$'\e[32m'; RD=$'\e[31m'; else B=""; R=""; Y=""; G=""; RD=""; fi
hdr() { printf '\n%s== %s ==%s\n' "$B" "$*" "$R"; }
ok() { printf '   %s✓ %s%s\n' "$G" "$*" "$R"; }
note() { printf '   %s%s%s\n' "$Y" "$*" "$R"; }
die() {
  printf '   %s✗ %s%s\n' "$RD" "$*" "$R" >&2
  exit 1
}
# run: say the command, then do it.
run() {
  printf '   %s$ %s%s\n' "$B" "$*" "$R"
  "$@"
}

usage() {
  # The header above, from its first line to the Usage line.
  sed -n '2,/^# Usage:/p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

# confirm QUESTION: yes under --yes; otherwise asked on the terminal, and no
# terminal is never a yes.
confirm() {
  local ans=""
  [ "$YES" = 1 ] && return 0
  ( : </dev/tty ) 2>/dev/null || die "no terminal to ask on. Run this in a terminal, or with --yes to answer yes to: $1"
  read -r -p "   $1 [y/N] " ans </dev/tty || true
  [[ "$ans" =~ ^[Yy] ]]
}

# tar_is_the_version TAR: its first --version line is exactly this release's.
tar_is_the_version() {
  local v
  v="$("$1" --version </dev/null 2>&1 || true)"
  [ "${v%%$'\n'*}" = "tar (GNU tar) $TAR_VER" ]
}

# links_libacl TAR: it was linked against libacl. configure does not fail
# without libacl's headers (tar 1.35's configure.ac then sets
# with_posix_acls=no), so this and acl_proof are what catch such a build.
links_libacl() {
  ldd "$1" 2>/dev/null | grep libacl >/dev/null
}

# acl_proof TAR DIR: the version alone is not the proof (#563). A file under
# DIR is given a real ACL, TAR writes it into a pax stream, and the entry is
# read back out of the stream. Status:
#   0  the entry is there, by number (user:1:r--)
#   1  no ACL entry at all: TAR was built without ACL support
#   2  no ACL could be put on a file under DIR (the filesystem, or setfacl)
#   3  the entry is there with a name in it: --numeric-owner did not reach it
acl_proof() {
  local tar="$1" dir out
  dir="$(mktemp -d "$2/tar-proof.XXXXXX")" || return 2
  ( cd "$dir" && : >f && setfacl -m u:1:r,g:2:r f ) 2>/dev/null || {
    rm -rf "$dir"
    return 2
  }
  out="$(cd "$dir" && "$tar" --format=pax --numeric-owner --xattrs --acls --xattrs-exclude='system.posix_acl_*' -cf - f 2>/dev/null | tr -c '[:print:]\n' '\n' | grep -a '^user:' || true)"
  rm -rf "$dir"
  case "$out" in
    *"user:1:r--"*) return 0 ;;
    "") return 1 ;;
    *) return 3 ;;
  esac
}

# What acl_proof's status 2 says: the proof was not made, which is not a pass.
NO_PROOF="the ACL proof could not run: no ACL could be put on a file under $WORK (is setfacl installed, and does that filesystem carry ACLs?). Set XDG_CACHE_HOME to a folder on one that does and run this again"

# prove TAR WHAT: the three proofs, each failure by its own name. WHAT is how
# the messages call it ("the built tar", "/usr/local/bin/tar").
prove() {
  local tar="$1" what="$2" rc=0
  tar_is_the_version "$tar" || die "$what is not GNU tar $TAR_VER (it says: $("$tar" --version </dev/null 2>&1 | head -1 || true))"
  links_libacl "$tar" || die "$what does not link libacl: it was built without ACL support. Install libacl's headers (Debian and Ubuntu: libacl1-dev) and run this again"
  acl_proof "$tar" "$WORK" || rc=$?
  case "$rc" in
    0) ;;
    1) die "$what wrote no ACL entry for a file that has one: it was built without ACL support" ;;
    2) die "$NO_PROOF" ;;
    *) die "$what wrote an ACL entry with a name in it: --numeric-owner did not reach the ACL" ;;
  esac
}

# verify_source FILE: FILE is the pinned release, by sha256.
verify_source() {
  echo "$TAR_SHA256  $1" | sha256sum -c - >/dev/null 2>&1
}

# system_tar_sums: the sha256 of each tar the system itself has, one a line,
# taken before and after the install to show none of them moved.
system_tar_sums() {
  local f real seen=""
  for f in /bin/tar /usr/bin/tar; do
    [ -e "$f" ] || continue
    real="$(readlink -f "$f")"
    case " $seen " in *" $real "*) continue ;; esac
    seen="$seen $real"
    sha256sum "$real"
  done
}

# check_tools: everything the build and its proofs run, named at once.
check_tools() {
  local missing=() t
  for t in cc make curl xz sha256sum setfacl ldd sudo; do
    command -v "$t" >/dev/null 2>&1 || missing+=("$t")
  done
  if command -v cc >/dev/null 2>&1; then
    printf '#include <sys/acl.h>\nint main(void) { return acl_get_file("/", ACL_TYPE_ACCESS) == 0; }\n' \
      | cc -x c - -o /dev/null -lacl >/dev/null 2>&1 || missing+=("libacl's headers (sys/acl.h)")
  fi
  [ "${#missing[@]}" = 0 ] && return 0
  local IFS=,
  die "missing: ${missing[*]}. Debian and Ubuntu: sudo apt-get install build-essential libacl1-dev libattr1-dev xz-utils acl curl ca-certificates sudo. Then run this again"
}

# fetch_source: the release in $WORK, checked. A copy kept from an earlier run
# is used only when it still matches the pin.
fetch_source() {
  local src="$WORK/tar-$TAR_VER.tar.xz"
  if [ -f "$src" ] && verify_source "$src"; then
    ok "$src is here already and matches the pinned sha256"
    return 0
  fi
  run curl -fsSL -o "$src.part" "$TAR_URL" || {
    rm -f "$src.part"
    die "the download of $TAR_URL failed"
  }
  verify_source "$src.part" || {
    rm -f "$src.part"
    die "checksum mismatch: what $TAR_URL sent is not the pinned release (sha256 $TAR_SHA256). It was removed; nothing was unpacked or built"
  }
  mv "$src.part" "$src"
  ok "tar-$TAR_VER.tar.xz matches the pinned sha256"
}

# build: unpack, configure, make. The --with- switches are tar's defaults: a
# missing libacl-dev does NOT fail configure, so prove() is what catches it.
build() {
  local tree="$WORK/tar-$TAR_VER"
  run rm -rf "$tree"
  run tar -xJf "$WORK/tar-$TAR_VER.tar.xz" -C "$WORK"
  printf '   %s$ cd %s && ./configure --prefix=%s --with-posix-acls --with-xattrs --with-selinux=no%s\n' "$B" "$tree" "$PREFIX" "$R"
  (cd "$tree" && ./configure --prefix="$PREFIX" --with-posix-acls --with-xattrs --with-selinux=no)
  run make -C "$tree" -j"$(nproc)"
}

# install_built TREE: the one step that changes the host, and the one that asks.
install_built() {
  local tree="$1"
  confirm "Install it into $PREFIX (sudo make -C $tree install)? The system's own tar is not touched" \
    || die "not installed. The built tar is $tree/src/tar; nothing outside $WORK was changed"
  run sudo make -C "$tree" install
}

next_steps() {
  cat <<EOF

   Tell tapectl to write with it. In /etc/tapectl/config.toml (or a home's config.toml):

       [tar]
       binary = "$DEST"

   or:  tapectl-op config set tar.binary $DEST
   Then:  tapectl-op config check
EOF
}

main() {
  local before tree rc
  while [ $# -gt 0 ]; do
    case "$1" in
      --yes | -y) YES=1; shift ;;
      -h | --help) usage; exit 0 ;;
      *)
        echo "unknown option: $1" >&2
        echo "usage: bash build-gnu-tar.sh [--yes]" >&2
        exit 2
        ;;
    esac
  done
  [ "$(id -u)" != 0 ] || die "run this as your own user, not as root: it builds as you, and uses sudo for the one install step"
  case "$WORK" in
    /nonexistent/*) die "no cache folder to build in: set HOME or XDG_CACHE_HOME to a folder of yours" ;;
  esac

  hdr "GNU tar $TAR_VER in $PREFIX (ACL support)"
  mkdir -p "$WORK"
  if [ -x "$DEST" ] && tar_is_the_version "$DEST"; then
    rc=1
    if links_libacl "$DEST"; then
      rc=0
      acl_proof "$DEST" "$WORK" || rc=$?
    fi
    case "$rc" in
      0)
        ok "$DEST is $TAR_VER already, links libacl, and writes ACL entries by number: nothing to do"
        next_steps
        exit 0
        ;;
      2) die "$NO_PROOF" ;;
      *) note "$DEST is $TAR_VER but was built without working ACL support: building it again" ;;
    esac
  fi

  check_tools
  fetch_source
  build
  tree="$WORK/tar-$TAR_VER"
  prove "$tree/src/tar" "the built tar"
  ok "the built tar is $TAR_VER, links libacl, and writes ACL entries by number"

  before="$(system_tar_sums)"
  install_built "$tree"

  prove "$DEST" "$DEST"
  [ "$(system_tar_sums)" = "$before" ] || die "the system's own tar changed during the install: it must stay as it was. Before: $before"
  ok "GNU tar $TAR_VER installed as $DEST, linked to libacl, and it writes ACL entries by number; the system's tar is untouched"
  next_steps
}

# Run only when executed: a test sources this file and calls one function.
if [ "${BASH_SOURCE[0]:-$0}" = "$0" ]; then
  main "$@"
fi
