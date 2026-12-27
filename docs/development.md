# Development

How to build, test and change tapectl from a checkout. [CLAUDE.md](../CLAUDE.md) is
the maintained source for the exact invocations of the gated suites
([its "Testing" section](../CLAUDE.md#testing)); this page says what each suite is
for and what it needs, and links there rather than copying the command lines.

## Build and check

```bash
cargo check --all-targets       # fast compile verification
cargo build                     # debug binary at target/debug/tapectl
cargo test                      # about 5,700 tests; needs GNU tar 1.35 on PATH, no tape hardware
cargo clippy --all-targets      # must stay warning-clean
cargo fmt --check
scripts/check-docs.py           # `tapectl …` examples: subcommands and long flags must exist
```

The crate is a library with a thin binary: all logic lives in `src/lib.rs`'s modules,
and the integration tests import `tapectl::` directly.

`cargo test` is not hermetic: the staging pipeline, the tar writer and several
command tests run the real GNU tar, found on `PATH`, and it must meet the writer's
floor (1.35, built with ACL support). Without it the run fails with panics that do not
name tar; `cargo test --test test_dependencies` says what is missing. It names the
other tools the suite runs too: `gzip`, `xz` and `zstd`, `setfacl` (acl), `setfattr` and
`getfattr` (attr), and `python3` (on Debian and Ubuntu, `apt install acl attr gzip python3
xz-utils zstd`).

After a CLI change, regenerate the two command references:

```bash
cargo run --example gen_man       # man pages, docs/man/*.1
cargo run --example gen_cli_md    # Markdown, docs/cli/*.md (tests/cli_md_fresh.rs fails while stale)
# tests/man_fresh.rs fails while docs/man is stale, byte for byte
```

`scripts/check-docs.py` checks every `tapectl …` line in a shell block of the
user-facing documents against the binary (subcommands and long flags must exist),
runs `config check` on every whole `config.toml` example, and refuses a hard-coded
`--device /dev/nstN`. `--self-test` is its positive control. Run it with clippy and
fmt before committing a change to the docs or the CLI.

CI runs fmt, clippy, `cargo test` (with a GNU tar at the floor installed; `man_fresh` and
`cli_md_fresh` hold docs/man and docs/cli to the binary), `scripts/check-docs.py`,
a blocking `cargo audit` (ADR-0012 item 323), the heir job (`RESTORE.sh` under `bash -n` and
`shellcheck`, its awk programs under gawk, mawk and BusyBox awk, and the heir suites and the
recorded 2.2.0 tape with the pinned real `age`), the static-asset job (the release's musl build,
run on an emulated CPU without AVX; item 339) and, from 2.6.0, a job that builds the package
from the debug program and runs `shellcheck` over `packaging/`, on pushes and pull requests to `master` only. Its runner
is GitHub's `ubuntu-latest`, Ubuntu 26.04 as of 1.8.0, whose coreutils are uutils, so
a change to `RESTORE.sh` should pass
`tests/heir_restore.rs` in an `ubuntu:26.04` container as an ordinary user (root
hides a pipe-size difference), or in a pull request's CI, before it reaches `master`.

CI is not the whole proof of a release. What runs on the commit to be tagged, the
mhvtl gate, the rehearsal, the lifecycle suite and the rest, is
[ADR-0018, "The chain before a tag"](adr/0018-the-host-and-releases.md).

**Byte pins.** `tests/on_tape_golden.rs` is where the pins of the plaintext on-tape
documents go (`RESTORE.sh`, `MANIFEST.toml`). Layout 2's pins were removed when the
layout changed. Layout 3's have been pinned since 2.0.0, and each move since is an ADR-0012
item, so every one holds
today. Once pinned, a failure means the on-tape format changed: that is a decision
recorded in an ADR, never a pin refreshed to make a test pass. No pin holds the bytes of
a data slice: two tar versions write different streams.

**Budget suites** pin what a path costs (tape motions, catalog statements, sha256
passes), not what it returns. A pin moves only on purpose, with the reason in the
commit message; CLAUDE.md, "Testing", has the three commands.

## Suites that need a virtual tape library

The mhvtl suites and the verification gate need a virtual tape library: setting one up
is in the operator guide,
["Testing with a virtual tape library"](operator-guide.md#testing-with-a-virtual-tape-library).
They skip unless their variables are set, and the Rust ones are `#[ignore]`d, so they
run with `-- --ignored`.

**Find the drives at the start of every run.** `/dev/nstN` numbering is not stable: a
reboot can renumber the drives, and so can a restart of mhvtl's tape daemons (an
`apt upgrade` that restarts services does it). Never hard-code `/dev/nstN`. Resolve
it from `/dev/tape/by-id/`, where the `scsi-XYZZY_A*` links are mhvtl's, and pass the
`/dev/nstN` spelling the link resolves to (one of the gate's steps needs that
spelling in its config):

```bash
ls -l /dev/tape/by-id/ | grep XYZZY                    # the mhvtl drives; a real drive's link has its own serial
lsscsi                                                 # which emulate an LTO-8 (ULT3580-TD8) and which an LTO-6 (TD6)
readlink -f /dev/tape/by-id/scsi-XYZZY_A2-nst          # the /dev/nstN to pass
```

Their discovery refuses anything that is not mhvtl, so an unset or wrong variable
aborts rather than writes to a real drive, but do not rely on that.

| Suite | What it proves | Needs |
|---|---|---|
| `tests/mhvtl_e2e.rs` | the round trip on tape and on-tape tenant isolation | `TAPECTL_GATE_TAPE` (an LTO-8 emulation), `TAPECTL_MHVTL=1` |
| `tests/mhvtl_motions.rs` | the tape layer's command count against the kernel's | the same |
| `tests/mhvtl_lbp.rs` | Logical Block Protection through the tape layer | `TAPECTL_GATE_TAPE_TD6` (an LTO-6 emulation: Reed-Solomon LBP), `TAPECTL_MHVTL=1` |
| `scripts/mhvtl-verify-gate.sh` | the operator-level verification gate: the Rust legs above, and every heir leg with the real `age`, `mt` and `tar` | `TAPECTL_GATE_TAPE` and `TAPECTL_GATE_TAPE_TD6` (two different drives), `TAPECTL_MHVTL=1` |
| `tests/performance.rs` | the performance baselines ([perf-baselines.md](perf-baselines.md)) | `TAPECTL_PERF_TESTS=1`, a release build |

The gate is the heir path's only test with the real tools: `tests/heir_restore.rs`
runs `RESTORE.sh` with `mt`, `dd` and `age` faked. A release is not proven on the heir
path until the gate has run. From 2.2.0 every tape is sealed to post-quantum keys, so
the gate's `age` must be 1.3 or later: RESTORE.sh refuses an older one by name before it
decrypts anything (Ubuntu 26.04's and Debian 13's package is 1.2.1).

## The lifecycle suite

`scripts/lifecycle-suite.sh` simulates years of use in minutes
([lifecycle-suite.md](lifecycle-suite.md); `--list` names its scenarios). It takes an
mhvtl drive of any generation. On a drive that is not mhvtl it switches to a
real-drive mode that runs only with `--erase short`, `--single-cartridge` and
`--i-will-lose-the-cartridge SERIAL`, and erases that cartridge. Its `first-year`
scenario is what `tapectl rehearse` runs on a host: the package ships the suite whole, with
the helpers it sources, in `/usr/lib/tapectl/rehearsal/`, so the script and its helpers must
find each other by their own folder and need nothing from a checkout.

## The plaintext scan

Staging writes no plaintext to the staging device (ADR-0012). `cargo test` audits a
real stage with inotify. `scripts/plaintext-scan.sh <tapectl binary>` (needs sudo, no
tape) stages a marker tree onto a `sync,nodiscard` loop-mounted image and scans the
raw image for the marker, with a deleted canary as its positive control.

## The package

From 2.6.0 a host is installed from a package, not from a checkout
([install.md](install.md); the design is
[v2.6-install-plan.md](design/v2.6-install-plan.md)). Everything a host gets beside the
program is in `packaging/`:

- `packaging/tree/` holds the files as they are installed: the three services and timers
  under `usr/lib/systemd/system/`, the scheduled wrappers under `usr/lib/tapectl/`,
  `usr/bin/tapectl-op`, `usr/lib/tmpfiles.d/tapectl.conf` and
  `usr/share/doc/tapectl/build-gnu-tar.sh`. The units are generic: fixed paths,
  `--config /etc/tapectl/config.toml`, `EnvironmentFile=-/etc/default/tapectl`, and no
  host's values. `tests/scheduled_backup.rs`, `scheduled_audit.rs`,
  `scheduled_drive_poll.rs` and the wrapper's tests read them from there.
- `packaging/debian/` holds the control file and the maintainer scripts (`preinst`,
  `postinst`, `prerm`, `postrm`): POSIX sh, clean under `shellcheck`, and held to Ubuntu
  26.04's uutils. They never ask a question, never touch a tape and never delete a key, a
  catalog or a backup. Each takes a root prefix from `TAPECTL_PKG_ROOT` and its tools from
  `PATH`, so `tests/packaging_scripts.rs` runs them against a temporary root with stub
  tools. The tarball's `install.sh` and `uninstall.sh` call the same scripts.
- `packaging/build.sh` lays out one tree and makes both files from it, so they cannot
  drift:

  ```bash
  packaging/build.sh --binary target/debug/tapectl --version 2.6.0 --out /tmp/pkg
  ```

  It adds the program, the man pages from `docs/man/`, both completions, the release
  notes and the docs, the rehearsal suite, and upstream's static `age` and `age-keygen`
  (downloaded and checked against the pin in `src/crypto/heir_age.rs`, or taken from
  `--age-dir DIR` and checked the same way). It writes `tapectl_X.Y.Z_amd64.deb`
  (`dpkg-deb`, compressed with xz, because Debian 10's dpkg cannot unpack zstd) and
  `tapectl-X.Y.Z-x86_64-linux.tar.gz`, and prints each file's sha256.
  `SOURCE_DATE_EPOCH` gives every file's time. `tests/packaging_tree.rs` builds one with a
  stub program and holds the file list, owners, modes and control fields.

<!-- 2.6.0-check: this section against packaging/ as built: the folder names, build.sh's flags, and the tests' file names -->

The guided setup is `src/setup/system/` and the rehearsal `src/rehearse.rs`; every step
of the setup is unit-tested against a recording fake of the host, so no test needs root.

## The install's acceptance on a virtual tape library

What only a real host and a tape can show is proven on mhvtl, for real, with sudo, before
a release: the package installed, `tapectl setup --system --answers
contrib/hosts/vm-desk1-mhvtl.toml`, a second run that changes nothing, a run stopped at
the escrow question and resumed, `tapectl rehearse` on a test cartridge, `collection run`
to a sealed tape, each timer fired once, the wrapper's checks
(`scripts/check-tapectl-op.sh`), then an upgrade from package to package and its way
back. It takes the place of the re-entry acceptance of the shell installer, which is
retired with it.

**The upgrade leg starts again from 2.6.1.** `scripts/upgrade-mhvtl.sh` installs the
previous release and upgrades it to the candidate. 2.6.0 does not take over a host that
the shell installer set up, so it has no predecessor to upgrade from, as 2.0.0 and 2.2.0
had none: the harness is not part of 2.6.0's chain, and runs again from 2.6.1 on, package
to package, from the `v2.6.0` tag.

## Releases are never replaced

From 2.6.0 a release has three assets, all from the one release build (ADR-0012 item
230): the static program `tapectl-X.Y.Z-x86_64-linux-musl` with its `SHA256SUMS`, the
package `tapectl_X.Y.Z_amd64.deb` and the tarball `tapectl-X.Y.Z-x86_64-linux.tar.gz`.
**`SHA256SUMS` stays the one line it is**, the bare
program's: the Heir Kit's paper says `sha256sum -c SHA256SUMS`, and a list that named
files an heir did not download would fail that check. Each new asset has its own
`<asset>.sha256`, checked the same way (`sha256sum -c <asset>.sha256`). `release.yml`
proves the static program first, then runs `packaging/build.sh` with that same file, and
sends every file up in one upload.

<!-- 2.6.0-check: the count of files on the release page (the plan's 4.1 says five; three assets, SHA256SUMS and one .sha256 for each of the package and the tarball make six) -->

A release's binary and `SHA256SUMS` are the only check an heir has on a downloaded
tapectl, so `release.yml` uploads without `--clobber` and fails when the release
already holds the asset. A tag is never pushed twice, never deleted and pushed again.
A bad release is withdrawn by a fix in a new release (a new patch version); the old
one stays, marked as superseded in its notes.

## A map of the code

- `src/cli/`: the commands (clap derive), thin over the library modules.
  `src/cli/renamed.rs` is the one table of the spellings 1.9.0 removed: each old
  spelling is refused by name, naming the new one (exit 2), and stays in the clap
  tree only as a hidden stub, so nothing generated from the tree shows it.
- `src/render.rs`: the output helpers every command shares (tables, UTC times,
  plurals, human sizes, verdict words, the `--json` error document).
- `src/startup.rs`: which archive a command works on, and from 2.6.0 the layout a
  `config.toml` with a `[paths]` table gives it. `TapectlPaths` is built there and nowhere
  else, and no other code joins a child's name onto the home for the config, the logs, the
  work folder or the default staging folder.
- `src/setup.rs`: the single-user `tapectl setup`. `src/setup/system/` is
  `setup --system`: the driver, one file a step, the answers file, and `host.rs`, the one
  way a step reaches the machine (through sudo on a host, a recording fake in a test).
  `src/rehearse.rs` is `tapectl rehearse`.
- `src/db/`: the SQLite catalog and its forward-only migrations; `ontape_catalog.rs`
  is the operator envelope's `catalog.db`. From 2.6.0 `open` copies an existing catalog to
  `tapectl.db.before-schema-<n>` before the first migration that changes it.
- `src/tar/`: the writer's floor and probe, the pax stream's reader and its checks.
- `src/staging/`: tar's stream, read as it passes, cut at member starts into slices,
  compressed and age-encrypted in memory.
- `src/volume/`: the Layout 3 layout, the write session (`session.rs`), the format parsers,
  `MANIFEST.toml` and `RESTORE.sh`, verify, restore, and catalog rebuild.
- `src/tape/`: the st driver's ioctls, the cartridge's chip, Logical Block Protection.
- `src/policy/`: copies, locations and escrow coverage, and the audit.
- `src/collection/`: folder-per-unit sources.
- `src/store.rs`: the Store trait and the chain walk shared by the tape and the
  in-memory store.

Design records: [docs/adr/](adr/), [docs/design/](design/) (the on-tape format is
[volume-format-v3.md](design/volume-format-v3.md); Layout 2's is
[volume-format-v2.md](design/volume-format-v2.md), history), and [CONTEXT.md](../CONTEXT.md),
the vocabulary.
