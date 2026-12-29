# Packaging research: a .deb and a plain tarball for a prebuilt static binary

Date: 2026-12-27. Scope: twelve questions on shipping a statically linked x86_64 musl
binary, with about fifteen support files, as a `.deb` and a tarball attached to each
GitHub release (no apt repository). Oldest target: Debian 10 (dpkg 1.19, systemd 241,
glibc 2.28).

How this was researched:

- Web sources were fetched with generic wording only. No project, person, host or
  address appears in any query or URL.
- Local man pages were read on the Ubuntu 26.04 builder: dpkg 1.23.7, systemd 259,
  init-system-helpers 1.69, adduser 3.153. Where a local page says "since dpkg X", that
  is the source for the version claim.
- Package versions per release come from the archive version tables
  (<https://qa.debian.org/madison.php>,
  <https://people.canonical.com/~ubuntu-archive/madison.cgi>, and
  <https://sources.debian.org/api/src/NAME/> for Debian 10, which is archived).
- No build was run. Anything inferred and not tested is marked "not confirmed", and
  the full list is at the end.

In the examples, `<pkg>` is the package, `<svc>` the service user and `<ops>` the
operators group.

Version table used throughout (from the archive tables above):

| Release | dpkg | systemd | tar | age | sudo | adduser | polkit | init-system-helpers |
|---|---|---|---|---|---|---|---|---|
| Debian 10 | 1.19.8 | 241 | 1.30 | none | 1.8.27 | 3.118 | 0.105 | 1.56+nmu1 |
| Debian 11 | 1.20.13 | 247 | 1.34 | 1.0.0~rc1 | 1.9.5p2 | 3.118 | 0.105 | 1.60 |
| Debian 12 | 1.21.23 | 252 | 1.34 | 1.1.1 | 1.9.13p3 | 3.134 | 122 | 1.65.2 |
| Debian 13 | 1.22.22 | 257 | 1.35 | 1.2.1 | 1.9.16p2 | 3.152 | 126 | 1.69 |
| Debian testing/unstable | 1.23.12 | 262/263 | 1.35 | 1.4.0 | 1.9.17p2 | 3.162 | 128 | 1.69 |
| Ubuntu 22.04 | 1.21.1ubuntu2 | 249 | 1.34 | 1.0.0 | 1.9.9 | 3.118 | 0.105 | 1.62 |
| Ubuntu 24.04 | 1.22.6ubuntu6 | 255 | 1.35 | 1.1.1 | 1.9.15p5 | 3.137 | 124 | 1.66 |
| Ubuntu 26.04 | 1.23.7ubuntu1 | 259 | 1.35 | 1.2.1 | 1.9.17p2 and sudo-rs 0.2.13 | 3.153 | 127 | 1.69 |

---

## 1. Building the .deb: cargo-deb, nfpm, or plain dpkg-deb

| | cargo-deb | nfpm | `dpkg-deb --build` with a hand-written `DEBIAN/` |
|---|---|---|---|
| Where the package is described | `[package.metadata.deb]` in `Cargo.toml` | one YAML file | a staged tree plus `DEBIAN/control` |
| Maintainer scripts | `maintainer-scripts = "dir"` holding `preinst`, `postinst`, `prerm`, `postrm`, `templates` | `scripts: preinstall / postinstall / preremove / postremove`; deb extras under `deb: scripts:` (`rules`, `templates`, `config`) | executable files `DEBIAN/preinst` and so on; `dpkg-deb` checks their permissions |
| Conffiles | everything under `/etc` automatically; others through `conf-files` | `type: config` on a contents entry | `DEBIAN/conffiles`, one absolute path a line; nothing is automatic |
| systemd units | `systemd-units` table; a port of `dh_installsystemd` that injects enable/start/stop fragments at a `#DEBHELPER#` token (which every script you supply must then contain); `enable` and `start` default to true; installs to `/usr/lib/systemd` since 3.3 | no helper documented: you list the unit as a file and write the `systemctl` calls yourself | you place the unit in the tree and write the fragments yourself |
| Man pages, completions | plain `assets` entries `[source, dest, mode]` | plain `contents` entries with `file_info` | plain files in the tree (gzip man pages yourself with `gzip -9n`) |
| Compression | xz by default; `-Z gz` or `-Z xz`; `--fast` lowers the level | **gzip by default**; `deb: compression: xz` (also `zstd`, `none`) | `-Zxz`; the default depends on the builder (see question 2) |
| `SOURCE_DATE_EPOCH` | read (`src/config.rs`) and used as the default timestamp; not mentioned in the README | `mtime` defaults to `$SOURCE_DATE_EPOCH`; documented | the ar timestamp, and tar mtimes clamped to it, since dpkg 1.18.8 |
| File ownership | root only | `file_info: owner / group` by name | on-disk owner, or all root with `--root-owner-group` (since 1.19.0), which removes the need for fakeroot |
| Status | active; 3.8.0 is the latest release; `main` needs Rust 1.85 | active; v2.49.2 this month; v2.49.0 carried two security advisories (a metadata name collision, and SRPM spec escaping) | part of dpkg itself |
| Extra things to install in CI | `cargo install cargo-deb` (a compile) | one Go binary to download and verify | nothing: it is on the runner and on the local builder |
| Can it also produce the tarball | no | no (it makes deb, rpm, apk, archlinux and others) | the same staged tree is the tarball |

Sources: cargo-deb README, `systemd.md`, `CHANGELOG.md`, `src/main.rs`, `src/config.rs`
(<https://github.com/kornelski/cargo-deb>); nfpm configuration and tips
(<https://nfpm.goreleaser.com/docs/configuration/>, <https://nfpm.goreleaser.com/docs/tips/>,
<https://github.com/goreleaser/nfpm/releases>); dpkg-deb(1)
(<https://man7.org/linux/man-pages/man1/dpkg-deb.1.html> and the local page);
deb-conffiles(5), deb-md5sums(5), deb-control(5) (local).

Things the hand-written route makes you do yourself, all small:

- `DEBIAN/control`: the mandatory fields are Package, Version, Architecture, Maintainer
  and Description. Add `Installed-Size` (KiB, `du -sk`), `Depends`, `Section`,
  `Priority: optional`, `Homepage`. A static binary has no shared-library dependencies,
  so `Depends` is hand-written whichever tool builds the package.
- `DEBIAN/md5sums` is optional: "If the control file does not exist in the binary
  package, dpkg(1) will generate the matching information at unpack time (since dpkg
  1.16.3)" (deb-md5sums(5)).
- Modes come from the staged tree, so stage under `umask 022` and set special modes
  (the sudoers file) explicitly.
- Run `lintian` on the result in CI as an advisory check. It will report the static
  binary and the bundled programs; those are expected for a package outside the archive.

Debian Policy 10.1 says binaries "must not be statically linked with the GNU C library".
The binary here links musl, and Policy binds packages in the Debian archive, not a
package attached to a release page; it is still the reason lintian will comment.
(<https://www.debian.org/doc/debian-policy/ch-files.html>)

Reproducibility: all three honour `SOURCE_DATE_EPOCH`. For `dpkg-deb`, mtimes are
clamped, not set, so files older than the epoch keep their own time: `touch` the whole
staged tree to the epoch first. Whether the xz output is independent of the builder's
thread count is not confirmed from a current primary source (a dpkg mailing-list thread
says dpkg always uses the multi-threaded encoder, with blocks sized from the dictionary,
which points to yes: <https://lists.debian.org/debian-dpkg/2016/10/msg00012.html>).
The cheap proof is a CI step that builds the package twice and compares the sha256.

**Recommendation for this situation.** Use plain `dpkg-deb` on one staged tree:
`SOURCE_DATE_EPOCH=<commit time> dpkg-deb --root-owner-group -Zxz --build stage/ out.deb`.
None of the three tools writes the hard parts for you (the service user, the sudoers
rule, the upgrade guards), so the maintainer scripts are hand-written in every case;
cargo-deb and nfpm then only replace a 15-line control file and a conffiles list, at
the price of a tool to install, pin and keep current, and neither produces the tarball.
The staged tree that `dpkg-deb` consumes is exactly the tree the tarball needs, which
is also the answer to question 10. cargo-deb is the reasonable second choice if
`Cargo.toml` should stay the single description; its `systemd-units` defaults (enable
and start at install) are the opposite of what question 4 recommends and would have to
be turned off. Confidence: high.

---

## 2. Compatibility traps for Debian 10

Compression:

- A `.deb` member may be `none`, `gzip`, `xz` or `zstd`. `data.tar.xz` is supported
  since dpkg 1.15.6, `control.tar.xz` since 1.17.6, and zstd for both only "since dpkg
  1.21.18" (deb(5), local; <https://manpages.debian.org/trixie/dpkg-dev/deb.5.en.html>).
- So dpkg 1.19 (Debian 10) and 1.20 (Debian 11) cannot unpack a zstd package. Upstream
  zstd support landed in 1.21.18 (<https://bugs.debian.org/892664>, "Fixed in version
  dpkg/1.21.18"); the dpkg maintainer wrote there that "Older dpkg-deb will either not
  understand the data.tar.zst or both the data.tar.zst and the control.tar.zst". Debian
  12 (1.21.23) is the first Debian release that reads it. The exact error text on
  Debian 10 was not reproduced here; bug reports quote "uses unknown compression for
  member 'control.tar.zst', giving up".
- Defaults on a current Ubuntu builder: Ubuntu's `dpkg-deb` has defaulted to **zstd**
  since 21.10 (dpkg 1.20.9ubuntu2, "Switch default dpkg-deb compression from xz to
  zstd", <https://bugs.launchpad.net/ubuntu/+source/dpkg/+bug/1923845>). The local
  Ubuntu 26.04 page says "(default is zstd)" where the upstream page says "(default is
  xz)". A package built on a GitHub Ubuntu runner, or locally, with no `-Z` is
  therefore refused by Debian 10 and 11. cargo-deb defaults to xz; nfpm defaults to gzip.
- Forcing xz: `dpkg-deb -Zxz` (use the short option: the long `--compression=` exists
  only since 1.22.9). Uniform compression is the default since 1.19.0, so the control
  member is xz too, which 1.19 reads. nfpm: `deb: compression: xz`. cargo-deb: nothing
  to do. A CI assertion makes it permanent: `ar t out.deb` must list `control.tar.xz`
  and `data.tar.xz`.

dpkg features newer than 1.19 (from the "since dpkg" notes in the local man pages):

| Feature | Since | What to do |
|---|---|---|
| zstd members | 1.21.18 | build with `-Zxz` |
| `remove-on-upgrade` flag in `DEBIAN/conffiles` | 1.20.6 | use `dpkg-maintscript-helper rm_conffile` in the scripts instead |
| `Protected:` field | 1.20.1 | not needed |
| `Static-Built-Using:` field | 1.21.3 | not needed |
| `DPKG_ROOT` as the default root for dpkg | 1.21.10 | not relied on |
| `--threads-max`, `DPKG_DEB_COMPRESSOR_TYPE` | 1.21.9, 1.21.10 | builder-side only |

Present in 1.19 and safe to use: the new version as the third argument of `preinst
upgrade` (since 1.18.5), `--root-owner-group` and uniform compression (1.19.0),
`SOURCE_DATE_EPOCH` (1.18.8), `dpkg --compare-versions`, `dpkg-maintscript-helper`.

Traps on Debian 10 that are not dpkg:

- adduser 3.118 has `--gecos` and no `--comment`; current adduser documents `--gecos`
  as deprecated (local adduser(8); <https://manpages.debian.org/buster/adduser/adduser.8.en.html>).
  A script that must run on both can simply pass neither.
- systemd 241 does not know the sysusers type `u!` (added in 257), `run0` (256),
  `ProtectClock=`, `ProtectKernelLogs=`, `ProtectHostname=`, `RestrictSUIDSGID=`,
  `ProtectProc=`, or the `StateDirectory=a:b` symlink form (see question 4).
- polkit is 0.105 on Debian 10 and 11 and Ubuntu 22.04: no JavaScript rules (question 5).
- GNU tar is 1.30 and there is no `age` package at all (questions 8 and 9).

**Recommendation for this situation.** Build with `-Zxz` always and assert the member
names in CI; write maintainer scripts in plain POSIX `sh` with `set -e`, using only
what the table marks as present in 1.19; then prove it by installing, upgrading and
purging the package in a Debian 10 container in CI (the image's apt sources point at
the archive host by now). Confidence: high for the compression facts, medium for the
completeness of the feature table (it is built from man-page version notes).

---

## 3. Creating the system user and the operators group

What Policy says (<https://www.debian.org/doc/debian-policy/ch-opersys.html>, Policy
4.7.4.1): for the dynamically allocated system range 100-999, packages "should use
`adduser --system` to create the group and/or user" (9.2.2); a new package's user name
"should start ... with an underscore" (9.2.1, added in Policy 4.5.0); the canonical
non-existent home is `/nonexistent` (9.2.3). Policy 10.10 adds that a file owned by a
dynamically allocated id must not be shipped with that owner: create the user in
`preinst` or `postinst` and chown there
(<https://www.debian.org/doc/debian-policy/ch-files.html>). Policy does not mention
`sysusers.d` anywhere (checked: chapter 9, chapter 10 and the upgrading checklist).

The adduser way:

```sh
adduser --system --group --home /var/lib/<svc> --no-create-home \
        --shell /usr/sbin/nologin <svc>
addgroup --system <ops>
install -d -o <svc> -g <svc> -m 0700 /var/lib/<svc>
```

- It is idempotent by design: exit 0 when "the user exists as specified", so no
  `getent` wrapper is needed (adduser(8); <https://wiki.debian.org/AccountHandlingInMaintainerScripts>).
- Pass `--home` always. In adduser 3.118 (Debian 10 and 11, Ubuntu 22.04) a system
  user's home follows the normal-user rules; only newer versions default to
  `/nonexistent`.
- When the home already exists, adduser "silently does not set the owner", hence the
  explicit `install -d`.
- adduser is priority `important`, not essential: the package needs `Depends: adduser`.

The sysusers way: ship `/usr/lib/sysusers.d/<pkg>.conf` and call
`systemd-sysusers <pkg>.conf` in `postinst`.

```
# /usr/lib/sysusers.d/<pkg>.conf
u <svc> - "archive service" /var/lib/<svc> /usr/sbin/nologin
g <ops> -
# example: the group that owns the tape device on this distribution
m <svc> tape
# /usr/lib/tmpfiles.d/<pkg>.conf
d /var/lib/<svc> 0700 <svc> <svc> -
```

- It works on systemd 241. The Debian 10 page documents the `u`, `g`, `m` and `r`
  types and the home and shell fields (the shell field arrived in 238), and that a
  bare file name is searched in the configuration directories
  (<https://manpages.debian.org/buster/systemd/sysusers.d.5.en.html>,
  <https://manpages.debian.org/buster/systemd/systemd-sysusers.8.en.html>).
- **Do not write `u!`.** The fully locked form was "Added in version 257"
  (sysusers.d(5), local); 241, 247, 252 and 255 do not know the type. It would also be
  wrong here: operators reach the account through `sudo -u`, and `u!` locks it against
  non-password authentication too.
- sysusers only records the home path: "To actually create the directory, consider
  adding a corresponding tmpfiles.d(5) fragment" (sysusers.d(5), local).
- It "will do nothing if the specified users or groups already exist" (Debian 10 page),
  so a host where the old install script already created the account is left alone.
- This is what debhelper itself now generates: `dh_installsysusers` installs the file
  to `/usr/lib/sysusers.d/`, adds a `postinst` line
  `systemd-sysusers ${DPKG_ROOT:+--root="$DPKG_ROOT"} <file>`, and adds
  `systemd | systemd-standalone-sysusers | systemd-sysusers` to the dependencies; it is
  in the default sequence from compat 14
  (<https://salsa.debian.org/debian/debhelper/-/blob/main/dh_installsysusers>,
  <https://salsa.debian.org/debian/debhelper/-/tree/main/autoscripts>,
  <https://manpages.debian.org/trixie/debhelper/debhelper-compat-upgrade-checklist.7.en.html>).
  The two alternative package names do not exist on Debian 10; plain `systemd` does,
  and the timers need it anyway.

On purge: neither Policy nor the wiki decides it. The wiki gives both sides: keeping
the account is "the easiest way to block uid/gid permanently" while logs and backups
still refer to it, and deleting it lets a purged package vanish "without a trace".
sysusers never removes anything. Here the state directory with the keys and the catalog
is deliberately kept (question 6), so its owner must stay too.

The operators group: create it empty (`g <ops> -` or `addgroup --system <ops>`). Who
belongs to it is the administrator's decision; a package must not add people to groups.
The `m` line is for the service user's own memberships, such as the group that owns the
tape device.

**Recommendation for this situation.** Declare the accounts in a `sysusers.d` file and
the directories in a `tmpfiles.d` file, both shipped under `/usr/lib`, and have
`postinst` run `systemd-sysusers <pkg>.conf` then `systemd-tmpfiles --create <pkg>.conf`.
Use `u`, never `u!`. The same two files serve the tarball's `install.sh`, which is the
deciding point: `adduser` exists only on Debian-family hosts and its option names have
drifted between the releases targeted. Keep the existing account names on hosts that
already have them (the underscore rule is a "should" for new names). On purge remove
neither the user, the groups nor `/var/lib/<svc>`; say so in the purge output. If
strict Policy wording is preferred over a single mechanism, the adduser block above is
equally correct on every target. Confidence: medium-high (the sysusers path is read
from the 241 man pages, not run on a Debian 10 host).

---

## 4. systemd on version 241

Directives. Every one asked about exists in 241:

| Directive | Added in | Source |
|---|---|---|
| `RuntimeDirectory=` | 211 | systemd.exec(5), local |
| `StateDirectory=`, `CacheDirectory=`, `LogsDirectory=`, `ConfigurationDirectory=` and their `...Mode=` | 235 (modes 234) | NEWS for 235; systemd.exec(5) |
| `ProtectSystem=strict` | 232 (the option itself 214) | NEWS for 232 |
| `ReadWritePaths=` | 231, renamed from `ReadWriteDirectories=` | NEWS for 231 |
| `SupplementaryGroups=` | old; documented on the Debian 10 page | Debian 10 systemd.exec(5) |

NEWS: <https://github.com/systemd/systemd/blob/v241/NEWS>. Debian 10 page:
<https://manpages.debian.org/buster/systemd/systemd.exec.5.en.html>. That page also
documents `ProtectHome=`, `PrivateTmp=`, `NoNewPrivileges=`, `LockPersonality=`,
`SystemCallFilter=` and `UMask=`, and does **not** have `ProtectClock=`,
`ProtectKernelLogs=`, `ProtectHostname=`, `RestrictSUIDSGID=`, `ProtectProc=` or the
`dir:symlink` form. Unknown keys are, by long-standing behaviour, logged and ignored;
that was not re-confirmed from a primary source, so run `systemd-analyze verify` on the
units in the Debian 10 container.

Two behaviours to know: except for `ConfigurationDirectory=`, the innermost directories
"will be owned by the user and group specified in" `User=`/`Group=`; and state, cache
and logs directories "are not removed when the unit is stopped" (only the runtime one
is). These directives act only when a unit starts. An operator running the program
through `sudo -u` gets none of them, so the directories must also exist independently:
that is the tmpfiles.d file from question 3. One owner for directory creation
(tmpfiles.d) with `ProtectSystem=strict` plus `ReadWritePaths=` in the units is simpler
than declaring the same paths twice.

Where units live:

- systemd 241 searches both. `src/shared/path-lookup.c` at v241 lists
  `/usr/local/lib/systemd/system`, then the build's data path, then
  `"/usr/lib/systemd/system"` unconditionally, then `/lib/systemd/system` on split-usr
  builds (<https://github.com/systemd/systemd/blob/v241/src/shared/path-lookup.c>).
  Debian 10's own systemd.unit(5) lists only `/lib/systemd/system`
  (<https://manpages.debian.org/buster/systemd/systemd.unit.5.en.html>); that is the
  page, not the search path. Whether Debian 10 patches the search path was not checked.
- Policy 10.1 (since 4.7.1): "Packages must not install files to paths" under `/bin`,
  `/lib`, `/lib*` and `/sbin`, because those are symlinks on a merged system and
  installing through them risks "undefined behaviour in dpkg"
  (<https://www.debian.org/doc/debian-policy/ch-files.html>). The Debian wiki: systemd
  units "must be moved from /lib to /usr/lib in all packages"
  (<https://wiki.debian.org/UsrMerge>). Debian 12 supports only the merged layout
  (<https://www.debian.org/releases/bookworm/amd64/release-notes/ch-information.en.html>,
  5.1.14). A Debian 10 host that was upgraded from an older release can still be
  unmerged; there `/usr/lib/systemd/system` is a real, separate directory that systemd
  still reads.
- `deb-systemd-helper` 1.56 (Debian 10) looks in `/etc/systemd`, `/lib/systemd` and
  `/usr/lib/systemd` in that order
  (<https://salsa.debian.org/debian/init-system-helpers/-/blob/debian/1.56/script/deb-systemd-helper>),
  so it finds `/usr/lib` units too. The wiki's remark that before Debian 13
  `dh_installsystemd` only handled `/lib/systemd` concerns debhelper, which is not used
  here.
- `sysusers.d` and `tmpfiles.d` files go in `/usr/lib/sysusers.d` and
  `/usr/lib/tmpfiles.d` on every release.

Enabling and starting from `postinst` without debhelper. The fragments debhelper
generates are the reference
(<https://salsa.debian.org/debian/debhelper/-/tree/main/autoscripts>:
`postinst-systemd-enable`, `postinst-systemd-start`, `prerm-systemd`,
`postrm-systemd-reload-only`, `postrm-systemd`). Condensed, with the two `postinst`
fragments joined under one condition:

```sh
# postinst, enabling variant
if [ "$1" = "configure" ] || [ "$1" = "abort-upgrade" ] || [ "$1" = "abort-deconfigure" ] || [ "$1" = "abort-remove" ] ; then
	deb-systemd-helper unmask UNIT >/dev/null || true
	if deb-systemd-helper --quiet was-enabled UNIT; then
		deb-systemd-helper enable UNIT >/dev/null || true
	else
		deb-systemd-helper update-state UNIT >/dev/null || true
	fi
	if [ -z "$DPKG_ROOT" ] && [ -d /run/systemd/system ]; then
		systemctl --system daemon-reload >/dev/null || true
		deb-systemd-invoke start UNITS >/dev/null || true
	fi
fi
# prerm
if [ -z "$DPKG_ROOT" ] && [ -d /run/systemd/system ]; then
	deb-systemd-invoke stop UNITS >/dev/null || true
fi
# postrm
if [ "$1" = remove ] && [ -d /run/systemd/system ] ; then
	systemctl --system daemon-reload >/dev/null || true
fi
if [ "$1" = "purge" ]; then
	deb-systemd-helper purge UNITS >/dev/null || true
fi
```

`deb-systemd-helper` exists so that "enable" happens once and an administrator's later
`disable` survives upgrades, and so that it works where systemd is not running;
`deb-systemd-invoke` asks `policy-rc.d` first (both man pages, local). debhelper also
has a "dont-enable" variant that only keeps existing state. init-system-helpers has
been marked essential since its 1.34 (Debian 9), so no dependency is needed for either
tool (<https://metadata.ftp-master.debian.org/changelogs/main/i/init-system-helpers/unstable_changelog>).

The other choice is to enable nothing at install. Then enablement belongs to the
administrator alone and the state-tracking helper has nothing to do:

- `postinst` (`configure` and the three `abort-*` cases): sysusers, tmpfiles, then if
  `/run/systemd/system` exists, `daemon-reload`, and start again each timer that
  `systemctl is-enabled` reports enabled. Never start or restart the service units.
  Handling `abort-upgrade` matters: it is how the old version's timers come back when
  an upgrade is refused (question 11).
- `prerm` (`remove`, `upgrade`, `deconfigure`): stop the timers, never a running job.
  On `remove` only, also `systemctl disable` them, while the unit files still exist.
- `postrm` (`remove`): `daemon-reload`. On `purge`: see question 6.

Traps when a host was installed by the old script: units in `/etc/systemd/system`
take precedence over packaged ones in `/usr/lib/systemd/system` (load-path order
above), a same-named file in `/etc/tmpfiles.d` overrides the packaged one, and
`/usr/local/bin` normally precedes `/usr/bin` on `PATH`. A first install of the package
over such a host silently keeps running the old units and the old binary until those
are removed. `preinst install` should detect them and stop with instructions, or the
package should carry a one-time migration.

**Recommendation for this situation.** Install units, sysusers and tmpfiles files under
`/usr/lib` on every target. Ship the three timers not enabled; the program's setup step
enables them once keys and catalog exist (`systemctl enable --now`), since a timer that
fires before setup only produces failures. Use the plain-`systemctl` scripts described
above, guarded by `[ -d /run/systemd/system ]`; `deb-systemd-helper` is only needed if
the package itself ever enables a unit. Keep the hardening set to directives that 241
has, and verify the units on Debian 10. Confidence: high for directive availability and
paths, medium for the hand-written script design (it follows debhelper's shape but is
not debhelper's code).

---

## 5. A file in /etc/sudoers.d

- Name: sudo reads each file in the directory, "skipping file names that end in '~' or
  contain a '.' character", to avoid package-manager and editor leftovers; files are
  "parsed in sorted lexical order" (<https://www.sudo.ws/docs/man/sudoers.man/>). So
  the file is `/etc/sudoers.d/<pkg>`, never `<pkg>.conf`. dpkg's own `.dpkg-old`,
  `.dpkg-dist` and `.dpkg-new` copies contain a dot and are skipped, which is the point
  of the rule.
- Owner and mode: Debian's README in that directory (Debian 10 version) says "all files
  in this directory should be mode 0440"
  (<https://sources.debian.org/src/sudo/1.8.27-1+deb10u3/debian/README/>), and lintian
  has an error for it: "Files in /etc/sudoers.d/ must be 0440 or sudo will refuse to
  parse them" (<https://lintian.debian.org/tags/bad-perm-for-file-in-etc-sudoers.d.html>).
  sudo itself has been laxer since 1.8.5: owned by the sudoers uid, "not world-writable
  and not writable by a group other than the sudoers GID"
  (<https://github.com/sudo-project/sudo/blob/main/NEWS>). Ship root:root 0440.
- Policy says nothing about sudoers (checked: chapters 9 and 10 and the upgrading
  checklist). The general rule applies: a configuration file under `/etc` is either a
  dpkg conffile or managed by maintainer scripts, and "These two styles ... must not be
  mixed" (Policy 10.7.3). A static rule file is a conffile: list it in
  `DEBIAN/conffiles`; local edits are then preserved and it is removed on purge.
- Validation: `visudo -c -f FILE` checks syntax and exits 1 on error. Owner and mode
  are checked by default only when no file is named; `-O` and `-P` add those checks
  (<https://www.sudo.ws/docs/man/visudo.man/>). Validate in CI, not on the customer's
  host: a bad file in this directory can cost the host its sudo (lintian's wording for
  the mode case is that sudo "will refuse to parse them"; how each sudo version treats
  a syntax error in a drop-in was not checked). If the rule ever has to be
  generated at setup time (configurable names), write it to a temporary file, run
  `visudo -cf` on it, then `install -m 0440` it into place.
- Ubuntu 25.10 and later use sudo-rs by default
  (<https://github.com/trifectatechfoundation/sudo-rs>). Its listed differences:
  wildcards "only supported in argument positions for a command as the final argument",
  `env_reset` always on, `sudo -E` and `INTERCEPT` unsupported, `logfile` unsupported.
  A plain rule of the form below avoids all of them. On the local 26.04 host the
  sudo-rs package has no `Provides: sudo`, so depend on `sudo | sudo-rs`.

```
%<ops> ALL=(<svc>) NOPASSWD: /usr/bin/<program>
```

A design point this rule raises: with no argument list, members may run the program
"with any arguments they choose". If any option or configuration key lets the caller
name a home directory or an external program to execute, a member of `<ops>` can run
arbitrary code as `<svc>` and read its keys. Either accept and document that operators
are trusted with the service account, or point the rule at a wrapper with a fixed
argument shape.

Alternatives:

- polkit and `pkexec`: `pkexec --user` exists and rules can test `subject.isInGroup()`
  and the `program` variable (<https://manpages.debian.org/trixie/polkitd/polkit.8.en.html>,
  <https://manpages.debian.org/trixie/pkexec/pkexec.1.en.html>). But rules are
  JavaScript only from polkit 0.106 on; Debian 10 and 11 and Ubuntu 22.04 ship 0.105,
  whose local rules are `.pkla` files, and Debian 12 calls those deprecated (release
  notes 5.1.13, link in question 4). Two rule formats across the targets, a daemon that
  minimal servers do not have, and `pkexec` "does no validation of the ARGUMENTS".
- `systemd-run --uid=`: for an unprivileged caller this needs polkit authorisation to
  start a transient unit, so it inherits the same split. `run0` is the modern form but
  was added in systemd 256: only Debian 13 and Ubuntu 26.04 among the targets.

**Recommendation for this situation.** Keep sudo: one static file
`/etc/sudoers.d/<pkg>`, root:root 0440, no dot in the name, listed as a conffile,
checked with `visudo -cf` in CI under both sudo and sudo-rs, with
`Depends: sudo | sudo-rs`. It is the only mechanism that behaves the same on all five
releases. Decide explicitly whether the rule names the program or a narrower wrapper.
Confidence: high.

---

## 6. Configuration the program creates itself: remove versus purge

What Policy requires (<https://www.debian.org/doc/debian-policy/ch-files.html>,
<https://www.debian.org/doc/debian-policy/ch-maintainerscripts.html>):

- 10.7.2: "Any configuration files created or used by your package must reside in
  /etc."
- 10.7.3: local changes "must be preserved during a package upgrade", and configuration
  files "must be preserved when the package is removed, and only deleted when the
  package is purged". A file the program generates is not a conffile; it is the
  maintainer-script kind, whose scripts "must be idempotent".
- 10.8: "Log files should be removed when the package is purged (but not when it is
  only removed)", in `postrm purge`.
- 6.8: on purge dpkg removes the conffiles it knows and their `.dpkg-*` copies, then
  runs `postrm purge`. Files the program created are unknown to dpkg, so only `postrm`
  can remove them. `postrm` may rely only on essential packages.
- 9.1.4: a package must not ship anything under `/run`.
- FHS 5.8.1: "Users must never need to modify files in /var/lib to configure a
  package's operation" (link in question 7). So a hand-edited configuration file
  belongs in `/etc/<pkg>/`, not in the state directory.

Policy has no sentence on application data in `/var/lib` at purge. Practice for
packages that hold valuable data is to ask and default to keeping: the MariaDB server
`postrm` removes its logs on purge, then asks a debconf question
(`postrm_remove_databases`) before touching the data directory, and removes the user
only after its files are gone
(<https://sources.debian.org/src/mariadb/> , `debian/mariadb-server.postrm`).

| Path | On `remove` | On `purge` |
|---|---|---|
| shipped files, units, sysusers and tmpfiles files | dpkg removes them | n/a |
| shipped conffiles (`/etc/sudoers.d/<pkg>`) | kept | dpkg removes them |
| `/etc/<pkg>/` files written by the setup step | kept | `postrm` removes them |
| `/var/log/<pkg>/` | kept | `postrm` removes it |
| `/var/cache/<pkg>/` | may be removed (it is regenerable by definition) | `postrm` removes it |
| `/run/<pkg>/` | removed | removed |
| timer enablement symlinks | removed in `prerm remove` (question 4) | already gone |
| `/var/lib/<svc>/`: private keys, the catalog database, its backups | **kept** | **kept**; `postrm` prints the path and the command to delete it by hand |
| the service user and the groups | kept | kept (they own what is kept) |

What must never be deleted automatically: private keys, the catalog database and its
backups, and anything else that cannot be regenerated from the package. A purge is easy
to type (`apt purge`, `apt autoremove --purge`) and has no confirmation of its own.

**Recommendation for this situation.** Put the editable configuration in `/etc/<pkg>/`
and everything irreplaceable in one directory under `/var/lib`, and make that directory
the single thing no maintainer script ever removes. `postrm purge` removes generated
configuration, logs and cache, then prints one line naming what it left and why. That
deviates from "a purged package leaves nothing", which is an archive quality goal and
not a Policy rule; for key material the deviation is the safe side. Confidence: high.

---

## 7. FHS 3.0 and file-hierarchy(7)

FHS 3.0 (read from the Debian-hosted copy,
<https://www.debian.org/doc/packaging-manuals/fhs/fhs-3.0.html>; the upstream site
<https://refspecs.linuxfoundation.org/FHS_3.0/fhs/index.html> refused the fetcher):

| Path | FHS 3.0 |
|---|---|
| `/usr/lib/<pkg>` | 4.6: `/usr/lib` "includes object files and libraries" and "may also include internal binaries that are not intended to be executed directly by users or shell scripts"; "Applications may use a single subdirectory under /usr/lib" |
| `/usr/libexec` | 4.7, optional: "internal binaries that are not intended to be executed directly by users or shell scripts"; an application picks either it or `/usr/lib` |
| `/var/lib/<name>` | 5.8: "state information pertaining to an application or the system", data that "pertains to one specific host"; it "should not be logging output, and should not be spooled data"; an application "must use a subdirectory of /var/lib for its data" |
| `/var/cache` | 5.5: "locally generated as a result of time-consuming I/O or calculation"; "The application must be able to regenerate or restore the data"; "the cached files can be deleted without data loss" |
| `/var/log` | 5.10: "Most logs must be written to this directory or an appropriate subdirectory" |
| `/var/spool` | 5.14: "data which is awaiting some kind of later processing" |
| `/run` | 3.15: data "describing the system since it was booted"; "must be cleared ... at the beginning of the boot process" |
| `/opt/<package>` | 3.13: "reserved for the installation of add-on application software packages", with `/etc/opt` and `/var/opt` beside it |

file-hierarchy(7): from systemd 259 the page is only a pointer to the UAPI group's
"Linux File System Hierarchy" specification
(<https://uapi-group.org/specifications/specs/linux_file_system_hierarchy/>). That
text:

- `/usr/lib/<package>/`: "Private static vendor resources of the package, including
  private binaries and libraries."
- `/usr/libexec/` is marked not recommended: "A secondary location for vendor binaries
  or other programs that are not regularly invoked from a shell"; packages should
  prefer a subdirectory of `/usr/lib/`.
- `/var/lib/`: "Persistent system data." `/var/cache/`: "non-essential data"; flushing
  it "should have no effect on operation of programs, except for increased runtimes".
  `/var/log/`: "Persistent system logs." `/run/`: a tmpfs; a package "must be able to
  create the necessary subdirectories in this tree on their own". `/etc/`:
  "System-specific configuration", and programs should fall back to defaults when it is
  missing. `/var/spool` is not covered.

The Debian 10 edition of the page could not be fetched (the connection dropped); the
statements above are from the current specification.

Does Debian use `/usr/libexec`? Yes, since 2018. Policy 4.1.5 moved Debian from FHS 2.3
to 3.0 and rewrote the exception list
(<https://www.debian.org/doc/debian-policy/upgrading-checklist.html>); the current list
in Policy 9.1.1 does not mention libexec, so it is permitted. From debhelper compat 12
the autoconf and meson build systems stop overriding `--libexecdir`, making
`/usr/libexec` the default
(<https://manpages.debian.org/trixie/debhelper/debhelper-compat-upgrade-checklist.7.en.html>).
Debian 10 postdates both changes.

Where things belong:

- The program an operator types: `/usr/bin`.
- Private helpers and the wrapper logic: `/usr/lib/<pkg>/`. Both standards allow it,
  the systemd side prefers it, and it exists on every target.
- Bundled third-party binaries (a private `tar`, a private `age`): also
  `/usr/lib/<pkg>/`, never `/usr/bin`. Installing a file that another package owns
  makes dpkg refuse the install, and shadowing the system's `tar` is not something a
  package may do. Their licence texts go in `/usr/share/doc/<pkg>/`.
- A tarball install on a host without dpkg: `/usr/local` (Policy 9.1.2 keeps packages
  out of it precisely because it is the administrator's), or `/opt/<pkg>` if the strict
  FHS add-on layout is wanted. Units then go in `/etc/systemd/system`, and sysusers and
  tmpfiles files in `/etc/sysusers.d` and `/etc/tmpfiles.d`.

**Recommendation for this situation.** `/usr/bin/<program>`; `/usr/lib/<pkg>/` for
helpers and bundled binaries; `/etc/<pkg>/` for configuration; `/var/lib/<svc>/` for
keys, catalog and its backups; `/var/log/<pkg>/` for session logs; `/var/cache/<pkg>/`
only for what can be rebuilt; `/run/<pkg>/` for locks, created by tmpfiles.d. Staging
data waiting to be written to tape is spool data in FHS terms, but its size makes its
location an administrator's choice, so keep it a configured path and not a packaged
directory. Confidence: high.

---

## 8. GNU tar 1.35

Which releases ship what (version table at the top):

| Release | tar |
|---|---|
| Debian 10 | 1.30+dfsg-6 |
| Debian 11 | 1.34+dfsg-1+deb11u1 |
| Debian 12 | 1.34+dfsg-1.2+deb12u1 |
| Debian 13 | 1.35+dfsg-3.1 |
| Ubuntu 22.04 | 1.34+dfsg-1ubuntu0.1.22.04.7 |
| Ubuntu 24.04 | 1.35+dfsg-3ubuntu0.5 |
| Ubuntu 26.04 | 1.35+dfsg-4ubuntu0.5 |

So Debian 13 and Ubuntu 24.04 and 26.04 meet the floor; Debian 10, 11 and 12 and Ubuntu
22.04 do not. On the local 26.04 host the packaged tar links `libacl.so.1` and
`libselinux.so.1`, and `libacl1` 2.3.2 depends on libc alone.

A static musl build with ACL and xattr support. Evidence that it is feasible:

- Alpine (musl) builds tar 1.35 from the upstream tarball with one unrelated patch.
  The recipe: `makedepends_host="acl-dev"`, a plain `./configure --prefix=/usr ...`
  with two cache variables preset (`gl_cv_func_gettimeofday_clobber=no`,
  `gl_cv_func_tzset_clobber=no`), then `make` and `make check`
  (<https://gitlab.alpinelinux.org/alpine/aports/-/blob/master/main/tar/APKBUILD>, read
  through the GitHub mirror of the same tree).
- tar 1.35's `configure.ac`: ACL support is on unless `--without-posix-acls`; it needs
  `sys/acl.h` and finds `acl_get_file`, `acl_set_file`, `acl_to_text` and the rest in
  `-lacl`, and if any is missing it **silently** turns ACL support off. xattr support
  (`--without-xattrs` to disable) checks `<sys/xattr.h>` first and searches the
  functions in libc before `-lattr`
  (<https://ftp.gnu.org/gnu/tar/tar-1.35.tar.xz>, `configure.ac` and `acinclude.m4`).
  On musl the xattr functions are in libc, so the only extra library is libacl.
- Alpine packages the static archives: `acl` has an `acl-static` subpackage (acl 2.3.2,
  "LGPL-2.1-or-later AND GPL-2.0-or-later") and `attr` an `attr-static` one (attr
  2.5.2, LGPL-2.1-or-later); acl's own build needs `attr-dev`
  (same repository, `main/acl/APKBUILD`, `main/attr/APKBUILD`).

So the recipe is: an Alpine container with `build-base acl-dev acl-static attr-dev
attr-static`, `./configure LDFLAGS=-static` with the two cache variables, `make`. This
was **not built here** (no builds were run). Because configure drops ACL support
silently, the result has to be tested, not trusted: create a file with an ACL entry,
archive it with `--acls --xattrs --numeric-owner`, and compare the pax headers with
what a distribution's 1.35 writes; then run the project's own tar probe and byte pins
against it. One known difference of any static musl binary: user and group names are
resolved from `/etc/passwd` and `/etc/group` only, with no NSS modules, which does not
matter when archives are written with numeric owners.

What GPLv3 asks of whoever puts that binary on a release page (text read from the local
copy of the licence, `/usr/share/common-licenses/GPL-3`, same as
<https://www.gnu.org/licenses/gpl-3.0.html>):

- Section 6 allows conveying object code only with the Corresponding Source, in one of
  five ways. (a) with the source on a physical medium; (b) with a written offer "valid
  for at least three years", for object code in a physical product; (c) passing on such
  an offer, "only occasionally and noncommercially"; (e) peer-to-peer. The one that
  fits a download page is **(d)**: "Convey the object code by offering access from a
  designated place ... and offer equivalent access to the Corresponding Source in the
  same way through the same place at no further charge. ... If the place to copy the
  object code is a network server, the Corresponding Source may be on a different
  server (operated by you or a third party) that supports equivalent copying
  facilities, provided you maintain clear directions next to the object code saying
  where to find the Corresponding Source. Regardless of what server hosts the
  Corresponding Source, you remain obligated to ensure that it is available for as long
  as needed to satisfy these requirements."
- Corresponding Source is "all the source code needed to generate, install, and (for an
  executable work) run the object code and to modify the work, including scripts to
  control those activities". For a static binary that means the tar source, the libacl
  source, the libc it was linked with, and the build recipe.
- FSF FAQ (<https://www.gnu.org/licenses/gpl-faq.html>): "If you make object code
  available on a network server, you have to provide the Corresponding Source on a
  network server as well. The easiest way to do this would be to publish them on the
  same server" and "The sources you provide must correspond exactly to the binaries"
  (#AnonFTPAndSendSources). A different site is allowed, "However, you must provide
  clear instructions people can follow to obtain the source, and you must take care to
  make sure that the source remains available for as long as you distribute the object
  code" (#SourceAndBinaryOnDifferentSites). Diffs against upstream are not enough
  (#DistributingSourceIsInconvenient). The source need not rebuild to the same hash
  (#MustSourceBuildToMatchExactHashOfBinary).
- libacl is LGPL and statically linked: "you must also provide your application in an
  object (not necessarily source) format, so that a user has the opportunity to modify
  the library and relink" (#LGPLStaticVsDynamic). Publishing the complete source and
  recipe of the whole binary satisfies that.
- The archiving tool keeps its own licence: programs that talk through `exec`, pipes
  and command-line arguments "normally are separate programs", and shipping them
  together is an aggregate (#MereAggregation).

In practice: attach to the same release one source archive holding the exact
`tar-1.35.tar.xz`, the acl and attr tarballs, the musl source or its exact version and
URL, and the build script; put a line beside the binary in the release notes saying
where that archive is; ship `COPYING` and the other licence texts in
`/usr/share/doc/<pkg>/`. Because the release that offers the binary is the same place
that offers the source, the "as long as you distribute" condition takes care of itself.

**Recommendation for this situation.** Build tar 1.35 once as a static musl binary in a
pinned Alpine container, install it as `/usr/lib/<pkg>/tar`, and let the program use it
when the system's tar fails its floor check (Debian 10, 11, 12 and Ubuntu 22.04), with
the system tar preferred where it passes. Attach the source bundle and recipe to every
release that carries the binary (GPLv3 6(d)). Treat the binary as unproven until it has
passed the ACL round-trip check and the project's own byte pins; if it cannot, the
fallback is to require Debian 13 or Ubuntu 24.04 and later on hosts that write. This is
not legal advice. Confidence: medium (feasibility is read from Alpine's recipe and
tar's configure script, not from a build).

---

## 9. The age CLI

- Licence: BSD 3-clause ("Redistribution and use in source and binary forms, with or
  without modification, are permitted provided that ... Redistributions in binary form
  must reproduce the above copyright notice, this list of conditions and the following
  disclaimer in the documentation and/or other materials provided with the
  distribution"; <https://github.com/FiloSottile/age/blob/main/LICENSE>).
- Upstream binaries: every release carries `age-<version>-linux-amd64.tar.gz` (also
  arm, arm64, macOS, Windows, FreeBSD). The release workflow builds with
  `CGO_ENABLED: 0` and `-trimpath`, so the Linux binaries are static, and it copies
  `LICENSE` (with the dependency licences appended) into the archive
  (<https://github.com/FiloSottile/age/blob/main/.github/workflows/build.yml>).
- Checksums and signatures: no SHA256SUMS file and no detached PGP signature. Instead
  each asset has a `.proof` file, a Sigsum proof, for "version v1.2.0+", verified with
  `sigsum-verify -k age-sigsum-key.pub -P <policy> FILE.proof < FILE`
  (<https://github.com/FiloSottile/age/blob/main/SIGSUM.md>); the same workflow also
  creates a GitHub build-provenance attestation; and the release page shows a SHA-256
  for each asset (<https://github.com/FiloSottile/age/releases>).
- Versions upstream: v1.4.0 (released this month; "age-keygen now defaults to
  post-quantum keys"), v1.3.2, v1.3.1, v1.3.0. "Support for post-quantum keys is built
  into age v1.3.0 and later" (README).
- Who ships 1.3 or later: of the targets, nobody. Debian 13 has 1.2.1, Debian 12 1.1.1,
  Debian 11 1.0.0~rc1, Debian 10 none; Ubuntu 26.04 has 1.2.1, 24.04 1.1.1, 22.04
  1.0.0. Only Debian testing and unstable have 1.4.0. Other distributions were not
  checked.

Is bundling acceptable? For a package in the Debian archive, no: Policy 4.13 says
packages "should not make use of these convenience copies" and that code not yet in
Debian "should be packaged separately as a prerequisite if possible", because duplicate
copies increase "the difficulty of handling security vulnerabilities in the duplicated
code" (<https://www.debian.org/doc/debian-policy/ch-source.html>). For a package
outside the archive the rule does not bind, and private bundled copies under
`/usr/lib/<pkg>` or `/opt` are ordinary practice; but the reason behind the rule still
holds: whoever bundles owns the security updates of the copy.

| Option | For | Against |
|---|---|---|
| Bundle the pinned upstream binary in `/usr/lib/<pkg>/` | install needs no network; the version is exactly the one tested; the licence allows it with its notice | a fix in age means a new package release |
| A separate `<pkg>-age` package | can be updated alone | a second package to build, version and attach for one file |
| A pinned-checksum download run by the administrator (today's way) | nothing third-party inside the package | needs network on the server; an extra step that can fail; lands in `/usr/local/bin`, where an older copy on `PATH` can shadow it |
| `Depends: age (>= 1.3)` | the distribution maintains it | unsatisfiable on every target today |

**Recommendation for this situation.** Bundle. In CI, download the pinned upstream
archive, check it against the sha256 already pinned in the source (optionally also its
Sigsum proof or `gh attestation verify`), and install `age` and `age-keygen` into
`/usr/lib/<pkg>/` with upstream's `LICENSE` in `/usr/share/doc/<pkg>/`. Have the
program and its restore drills call that path explicitly, so that a distribution's
older `age` on `PATH` can never be picked up. Keep one pin for the package and for the
kit handed to heirs. Confidence: high on the facts, medium-high on the choice.

---

## 10. The plain tarball

There is no standard for a binary tarball; these are conventions.

- The staged-install convention is `DESTDIR`: the variable "is prepended to each file
  path used for the program installation", unset by default, so that files are written
  into a temporary tree that mirrors the final file system
  (<https://www.debian.org/doc/manuals/maint-guide/modify.en.html>, citing the GNU
  Coding Standards section 7.2.4, "DESTDIR: Support for Staged Installs"; the GNU site
  itself timed out during this research). `PREFIX` chooses `/usr` or `/usr/local`.
- Where a non-packaged install goes: `/usr/local` or `/opt/<pkg>` (question 7), units
  in `/etc/systemd/system`, sysusers and tmpfiles files in `/etc/sysusers.d` and
  `/etc/tmpfiles.d`. systemd also reads `/usr/local/lib/systemd/system` (it is in the
  241 search path, question 4).

A layout that keeps both artifacts honest:

```
<pkg>-<version>-x86_64-linux/
  root/                 the staged tree, byte for byte what the .deb's data member holds
    usr/bin/<program>
    usr/lib/<pkg>/...   helpers, bundled tar and age, the shared setup script
    usr/lib/systemd/system/*.service *.timer
    usr/lib/sysusers.d/<pkg>.conf   usr/lib/tmpfiles.d/<pkg>.conf
    usr/share/man/man1/*.1.gz   usr/share/doc/<pkg>/...   completions
    etc/sudoers.d/<pkg>
  install.sh  uninstall.sh  MANIFEST  SHA256SUMS  README
```

- `install.sh` honours `DESTDIR` and `PREFIX`, copies `root/` with `install`, maps the
  three `/usr/lib` configuration directories to their `/etc` equivalents when the
  prefix is not `/usr`, records every path it wrote in an installed manifest, and then
  runs the same setup script the package's `postinst` runs. It refuses to run where
  dpkg already owns the program (`dpkg -S`), so the two install paths cannot overlap.
- `uninstall.sh` removes exactly what the installed manifest lists and nothing else,
  with the same never-delete rule as question 6.

Keeping the tarball and the `.deb` from drifting:

- One staging step produces `stage/`. `tar` archives it; `dpkg-deb --build` packs the
  same directory with `DEBIAN/` added. Nothing is listed twice.
- The maintainer scripts are thin: `postinst` and `install.sh` both call
  `/usr/lib/<pkg>/<setup-script> configure`, and `prerm`/`uninstall.sh` both call it
  with `remove`. The logic lives once, in the tree.
- CI compares the file lists (`dpkg-deb -c` against `tar -t`), and installs each
  artifact in a clean container, runs the program's self-check, and removes it.
- Tools that build several formats from one description (GoReleaser with nfpm, for
  example) follow the same idea: one set of built files, several packers.

**Recommendation for this situation.** Make the staged tree the product and both
artifacts views of it; keep `install.sh` and `uninstall.sh` to copying, a manifest and
one call into the shared setup script. Do not give the tarball features the package
lacks or the reverse. Confidence: medium-high (convention, not standard).

---

## 11. Upgrades

The order dpkg uses (dpkg(1), local; Policy 6.6,
<https://www.debian.org/doc/debian-policy/ch-maintainerscripts.html>):

1. `old-prerm upgrade new-version`.
2. `new-preinst upgrade old-version new-version`.
3. Unpack the new files; "Backups of the old files are kept temporarily".
4. `old-postrm upgrade new-version`. "This is the point of no return."
5. Old files not in the new version are removed; the backups are deleted.
6. Later, configuration: `postinst configure most-recently-configured-version`.

Exact arguments (deb-preinst(5), deb-postinst(5), deb-prerm(5), deb-postrm(5), local;
Policy 6.5):

| Script | Called as |
|---|---|
| preinst | `install` · `install old-version new-version` (was removed, configuration kept) · `upgrade old-version new-version` · `abort-upgrade new-version` (old script, after a failed upgrade) |
| postinst | `configure old-version` (empty on a first install) · `triggered "names"` · `abort-upgrade new-version` · `abort-remove` · `abort-deconfigure in-favour pkg version [removing pkg version]` · `abort-remove in-favour pkg version` |
| prerm | `remove` · `upgrade new-version` · `failed-upgrade old-version new-version` (new script) · `deconfigure in-favour ...` · `remove in-favour pkg version` |
| postrm | `remove` · `purge` · `upgrade new-version` · `failed-upgrade old-version new-version` · `disappear overwriter version` · `abort-install [old-version new-version]` · `abort-upgrade old-version new-version` |

The trailing new-version argument is passed "only since dpkg 1.18.5", so it is present
on Debian 10.

What `preinst upgrade` can do:

- It runs before the unpack, so the old version's files are still installed; Policy's
  warning is about the new files: "The package will not yet be unpacked, so the preinst
  script cannot rely on any files included in its package." Only essential packages and
  `Pre-Depends` may be assumed.
- So it can run the old binary, for instance as the service user with `runuser`
  (util-linux, essential), to back up a database first. A static binary has no
  dependencies that could be half-upgraded at that moment.
- Limits: the old `prerm` has already run, so timers are stopped; after an earlier
  failed upgrade the package can be half-installed and the old binary missing or
  already new, and the script is then re-run and must cope (Policy 6.2, idempotency);
  with `install old-version` (removed, not purged) there is no binary at all. The
  script must check that the binary exists and reports the version it expects.
- If `preinst` fails: dpkg runs `new-postrm abort-upgrade old-version new-version`
  and, if that succeeds, `old-postinst abort-upgrade new-version`; the old version
  stays installed (Policy 6.6 step 3). That is the clean way to abort: a clear message
  on stderr, `exit 1`, a new `postrm` that does nothing for `abort-upgrade`, and an old
  `postinst` that restarts the enabled timers for `abort-upgrade`.
- A guard in `prerm upgrade` can abort even earlier, but only if both versions carry
  it: when the old `prerm` fails, dpkg tries `new-prerm failed-upgrade old-version
  new-version`, and the upgrade is abandoned (with `old-postinst abort-upgrade`) only
  if that fails too. If the new script succeeds there, the upgrade goes on.
- A failing `postinst` cannot be undone: "No attempt is made to unwind after errors
  during configuration"; the package is left half-configured (Policy 6.7). Nothing that
  can fail on data, a schema migration above all, belongs there.

What dpkg leaves for a rollback: nothing. Its file backups exist only during the unpack
and are deleted at the end (Policy 6.6 step 11); old maintainer scripts are replaced;
only conffile copies (`.dpkg-old`, `.dpkg-dist`) and a line in `/var/log/dpkg.log`
remain. apt keeps packages it downloaded from a repository in `/var/cache/apt/archives`
"until they are cleaned" (<https://www.debian.org/doc/manuals/debian-reference/ch02.en.html>,
2.5.7); whether it keeps anything for a local file install was not confirmed, and a
release-page workflow should not count on it.

Downgrades: "Downgrading is not officially supported by the Debian by design" (same
document, 2.7.11). dpkg allows it by default with a warning, and "does not do any
dependency checking on downgrades" (dpkg(1), `--force-downgrade`); `--refuse-downgrade`
turns it off. To the scripts a downgrade looks like an upgrade whose `old-version` is
the higher one: `dpkg --compare-versions "$2" gt "$3"` in `preinst` detects it. How a
package with data handles it: the MariaDB server `preinst` reads a version flag file
kept in the data directory, stops the server (exiting 1 if it cannot), and on a
downgrade no longer aborts but moves the data directory aside and starts fresh
(<https://sources.debian.org/src/mariadb/>, `debian/mariadb-server.preinst`). The idea
to take from it is the version marker stored with the data, not the moving aside.

A design that supports "install the previous .deb again":

- The program, not the package, copies the database before it applies a forward-only
  migration, to a name that carries the from-version, and refuses to open a database
  whose schema is newer than it knows. Both install paths then behave the same, and it
  also covers a binary replaced by hand.
- `preinst` only guards: refuse when a job is running (unit active or the program's own
  lock held); refuse a downgrade unless the administrator has set an explicit override
  (a marker file under `/run/<pkg>/`, which a reboot clears); on a first install over a
  host set up by the old script, refuse or migrate (question 4).
- Rollback is then a documented procedure: stop the timers, restore the pre-migration
  copy, set the override, install the previous `.deb` from its release page. Each
  release's notes say whether it migrates the schema.

**Recommendation for this situation.** Keep maintainer scripts to checks that can only
refuse, and put the backup-before-migrate step in the program. `preinst` (and `prerm
upgrade`) refuse while a job runs and refuse a downgrade without the override;
`postinst` never migrates. Running the old binary from `preinst` to take a backup is
possible and aborts cleanly on failure, but it is the weaker design: it does nothing
for tarball installs, and it has to handle the half-installed cases. Confidence: high
on dpkg's behaviour, medium-high on the design.

---

## 12. Verifying downloads without an apt repository

Neither dpkg nor `apt install ./file.deb` checks a signature on a local file, so
verification has to happen before the install.

- **SHA256SUMS.** One file listing every asset, made with `sha256sum`, checked with
  `sha256sum -c SHA256SUMS --ignore-missing` (sha256sum(1), local). It proves the
  download is intact and matches what the release page says; it does not prove who made
  it, since it comes from the same place. GitHub also shows a SHA-256 for each release
  asset on the release page.
- **GitHub artifact attestations.** One workflow step (`actions/attest-build-provenance`
  or `actions/attest`) with `id-token: write`, `attestations: write` and
  `contents: read`; consumers run `gh attestation verify FILE -R OWNER/REPO`
  (<https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations/using-artifact-attestations-to-establish-provenance-for-builds>,
  <https://cli.github.com/manual/gh_attestation_verify>). The attestation is a signed
  record linking the file's digest to the workflow, repository, commit and triggering
  event; it gives SLSA v1.0 Build Level 2 and is "not a guarantee that an artifact is
  secure" (<https://docs.github.com/en/actions/concepts/security/artifact-attestations>).
  Public repositories sign through the public Sigstore instance and its transparency
  log. Verification needs the `gh` tool and normally network access; `--bundle` with a
  downloaded bundle works offline. Availability, as the documentation is summarised in
  search results (the plan note did not appear in the fetched page): public
  repositories on all current plans, private or internal ones only with GitHub
  Enterprise Cloud.
- **Immutable releases.** A repository setting: once published, "the assets and
  associated Git tag cannot be changed", and a release attestation is created; checked
  with `gh release verify TAG` and `gh release verify-asset TAG FILE`
  (<https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases>,
  <https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/verifying-the-integrity-of-a-release>).
  Assets must be attached while the release is still a draft.
- **minisign.** One small tool and one key pair: `minisign -Sm SHA256SUMS`, verified
  with `minisign -Vm SHA256SUMS -P <public key>`. Current minisign (2.0.1) defaults to
  a post-quantum signature and a `.minisig2` file; `-E` makes an Ed25519 key "which
  works with all versions", and distributions ship 0.11 or 0.12
  (<https://jedisct1.github.io/minisign/>). The cost is keeping a secret key: either on
  the maintainer's machine (a manual step per release) or in CI secrets (where it is
  worth less).
- **cosign.** Keyless signing through an OIDC identity, verified with
  `cosign verify-blob FILE --bundle FILE.sigstore.json --certificate-identity=...
  --certificate-oidc-issuer=...` (<https://docs.sigstore.dev/cosign/verifying/verify/>).
  For artifacts built in GitHub Actions it proves much the same as an artifact
  attestation, with one more tool for the consumer.

**Recommendation for this situation.** Three things, none needing a key to guard:
generate `SHA256SUMS` in the release workflow and attach it; add the attestation step
for the `.deb`, the tarball and `SHA256SUMS`; switch on immutable releases. The
install instructions then read: download, `sha256sum -c`, and optionally
`gh attestation verify`. If the repository is private, attestations need a plan a
single maintainer will not have; in that case sign `SHA256SUMS` with a minisign Ed25519
key kept offline and print the public key in the README. Confidence: medium-high (the
plan availability is the unconfirmed part).

---

## Not confirmed

- The static musl build of tar 1.35 with ACL support was not built or tested; it is
  inferred from Alpine's recipe and tar's configure script. tar's configure disables
  ACL support silently when libacl is not found, so only a round-trip test proves it.
- Whether `dpkg-deb`'s xz output is identical across builders with different CPU
  counts, and whether its member order is always sorted: one mailing-list thread says
  yes for threads; no current primary statement was found. Build twice and compare.
- The exact message dpkg 1.19 prints for a zstd package was not reproduced; the refusal
  itself is confirmed by deb(5) and the dpkg bug.
- systemd 241's unit search path was read from upstream source at the v241 tag; whether
  Debian 10 patches it was not checked, and nothing was run on a Debian 10 host.
- That systemd 241 ignores unknown unit keys with a warning: stated from general
  knowledge, not re-read in a primary source.
- Debian 10's release notes (merged `/usr` on fresh installs only) returned 404; the
  statement that upgraded Debian 10 hosts can be unmerged rests on the Debian 12
  release notes and the wiki.
- The Debian 10 edition of file-hierarchy(7) could not be fetched; the current UAPI
  specification was used.
- The FHS upstream site and the GNU site (Coding Standards) refused or timed out; the
  Debian-hosted FHS copy, the local GPL-3 text and the Debian maintainers' guide were
  used instead. The FSF FAQ was fetched successfully.
- GitHub's plan availability for artifact attestations comes from a search summary of
  the documentation, not from the fetched page.
- Whether apt caches a copy of a locally installed `.deb`.
- cargo-deb's release dates are shown without a year; "active" rests on 3.8.0 being the
  latest and on recent commits to `main`.
- Which other distributions (Alpine, Arch, Fedora and so on) ship age 1.3 or later.
- The image version behind GitHub's `ubuntu-latest` label today; both candidates
  default to zstd.
