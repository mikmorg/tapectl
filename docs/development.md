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
recorded 2.2.0 tape with the pinned real `age`) and the static-asset job (the release's musl build,
run on an emulated CPU without AVX; item 339), on pushes and pull requests to `master` only. Its runner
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
`--i-will-lose-the-cartridge SERIAL`, and erases that cartridge. It is what the
installer's step-12 rehearsal runs.

## The plaintext scan

Staging writes no plaintext to the staging device (ADR-0012). `cargo test` audits a
real stage with inotify. `scripts/plaintext-scan.sh <tapectl binary>` (needs sudo, no
tape) stages a marker tree onto a `sync,nodiscard` loop-mounted image and scans the
raw image for the marker, with a deleted canary as its positive control.

## The installer's re-entry acceptance

`scripts/first-run-reentry-mhvtl.sh` is issue #414's acceptance. It drives
`scripts/first-run.sh` itself (a throwaway home, `--auto`, a profile of its own)
through the step-12 rehearsal, kills the step-13 write part-way, and checks that
re-entering with `--from 13` resumes the write and finishes the verify, audit, shelf
move and Heir Kit. It takes an mhvtl drive by its by-id name and refuses any other:

```bash
TAPECTL_MHVTL=1 scripts/first-run-reentry-mhvtl.sh --device /dev/tape/by-id/scsi-XYZZY_A1-nst
```

## Releases are never replaced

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
- `src/db/`: the SQLite catalog and its forward-only migrations; `ontape_catalog.rs`
  is the operator envelope's `catalog.db`.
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
