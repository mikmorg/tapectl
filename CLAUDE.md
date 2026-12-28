# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

**Coordinating the tapectl 2.0.0 build (Layout Version 3)? Start at
`docs/coordinator-handoff.md`**: what is ruled, the order of work, who settles what, and which
older texts no longer hold. **The go was given on 2026-11-17 (ADR-0012 item 292): the build is
under way**, stage by stage on each stage's "Starts when" line. The tasks
are in `docs/design/v3-implementation-plan.md`.

## Project Overview

tapectl is a Rust CLI tool for managing long-term archival storage across LTO tape and exportable encrypted directories (Blu-ray, USB). It archives with GNU tar (a pax stream cut into slices of whole members, each compressed alone when asked and age-encrypted), uses the `age` crate (from the rage project) for age encryption, and SQLite for catalog/inventory/policy/audit.

**The on-tape format is Layout Version 3** (tapectl 2.0.0; ADR-0014, which gathers ADR-0012
items 239 onward). For anything touching tape bytes or the write path, the normative set is,
in authority order: `docs/design/volume-format-v3.md` (the byte format) → the "Layout 3"
section of `docs/design/layout-session.md` → ADR-0012 items 239 onward (a later item amends
an earlier one) → `docs/design/v3-implementation-plan.md` (the build plan). Layout 2's texts
(`volume-format-v2.md`, `v2-open-questions.md`, `v2-implementation-plan.md`) are history:
2.0.0 neither reads nor writes Layout 2 (item 242). Where a line below disagrees with that
set, the set wins.

`tapectl-design-v4_0.md` remains the reference for everything those do NOT cover,
read **together with `docs/design-errata.md`** (the complete list of superseded/recast
sections, brought to ADR-0012 item 309 and Layout 3 — note §2.6/§8.1–§8.8 are superseded
wholesale by Layout 3 (`volume-format-v3.md`), dar wherever v4.0 names it by GNU tar, and
§2.9/Appendix C end-of-tape salvage is rejected outright). `CONTEXT.md` is the vocabulary.

## Where the history is, and the rules it left

What each milestone, release and ruling did is recorded, not repeated here:
- `docs/coordinator-handoff.md`: the 2.0.0 build (what is ruled, the order of work, who
  settles what, which older texts no longer hold); the tasks are in
  `docs/design/v3-implementation-plan.md`.
- `docs/adr/0012-*.md`: every CTO ruling as a numbered item (a later item amends an earlier
  one). `docs/releases/<version>.md`: what each release changed, for the operator.
- `docs/runs/`: dated run records, never edited. `docs/audits/` and `docs/research/`: the
  reviews and measurements. `docs/handoff.md`: the operator's steps on home2.

Rules that outlived the history:
- **Production is home2** (`contrib/hosts/home2.toml`, its answers file); its drive is not on this VM. The
  tapes L6-0001 and L6-0002 and home2's catalog are test articles (ADR-0012 items 235-238).
- **A byte pin** (`tests/on_tape_golden.rs`) that fails means the on-tape format changed: a
  CTO decision, never an agent's re-pin, and a pin moves only in a commit of its own.
- **Never argue a design choice from what `keepsake` holds** (item 281), and never bend the
  format to home2's older tools (item 273). Weigh a format choice by what one slice gives
  the stock tools alone, with no file table.
- **The recorded tapes** (`tests/fixtures/recorded-2.0.0/` and, from 2.2.0, `recorded-2.2.0/`,
  and from 2.5.0 `recorded-2.5.0/`, two tapes with one unit across them, item 371; read by
  `tests/recorded_tape.rs`, `recorded_tape_2_2_0.rs` and `recorded_tape_2_5_0.rs` in plain `cargo test`;
  #552, ADR-0012 item 336): tapes 2.0.0 (X25519), 2.2.0 and 2.5.0 (post-quantum) wrote on mhvtl,
  restored, rebuilt and verified by every later build, each one's own RESTORE.sh included. A
  build that cannot read one is a format break, the CTO's decision; none is ever re-recorded
  to make a test pass.
- **Prove a RESTORE.sh change** in the `tapectl-u26` container (`/scratch/tapectl-u26`) as
  uid 1000, and in a PR's CI: Ubuntu 26.04's uutils hang on `tail -c 1 <fifo` and enlarge
  pipes to 1 MiB where GNU coreutils do not (item 184), and root hides it.
- **Version rule** (items 201 and 372): the minor moves when generated on-tape bytes change,
  a command or flag spelling is removed, or the way a host is installed or where its files
  live changes; the patch for any other build installed on a
  production host; a change to scripts alone is no release. Each release is tagged
  `vX.Y.Z` on the commit it is built from.
- **Units are never split by hand** (#12's differential shape is the answer). Back up the
  catalog at the end of every write session.
- **Capacity is decided once, at `volume init`,** from the detected medium, and no path
  reads it from config after (ADR-0010). `--device` has no default.
- Real LTO-6 validation is done (2026-09-10, `docs/lto6-session-journal-2026-09-10.md`);
  `scripts/lifecycle-suite.sh` is the permutation suite built from it.

## Build Commands

Default to `check`/debug. Release builds (`--release`) are only for publishing or the
gated performance suite — don't produce release artifacts unless asked.

```bash
cargo check --all-targets     # fast compile verification (preferred while iterating)
cargo build                   # debug binary at target/debug/tapectl
cargo clippy --all-targets    # must stay warning-clean
cargo fmt --check
```

CI (`.github/workflows/ci.yml`) runs `fmt --check`, `clippy -D warnings`, `cargo test`
(with GNU tar and the decompressors), a `docs/man` drift check and a blocking `cargo audit` (item 323) — but only
on pushes and PRs to `master`. Run `clippy`, `fmt --check`, and `cargo test` locally
before committing; nothing checks a push to any other branch.

The crate is a **dual lib + bin target**: `src/main.rs` is a thin wrapper and all logic
lives in the `tapectl` library crate (`src/lib.rs`). Integration tests import `tapectl::`
directly, so keep command logic in library modules, not `main.rs`.

Regenerate both command references after any CLI (clap) change:

```bash
cargo run --example gen_man      # writes docs/man/*.1
cargo run --example gen_cli_md   # writes docs/cli/*.md (tests/cli_md_fresh.rs fails while stale)
```

User-facing docs are checked against the binary: `scripts/check-docs.py` (every
`tapectl …` line in a shell block must name real subcommands and flags; whole
`config.toml` examples must pass `config check`; `--self-test` is its positive
control). Run it with clippy/fmt before committing a docs or CLI change.

## Testing

Default `cargo test` runs unit + integration + tenant-isolation + failure-mode tests;
none need tape hardware or mhvtl.

**GNU tar and `gzip`, `xz` and `zstd` must be on `PATH` (issue #43).** The ungated suite is
*not* hermetic: staging runs the real GNU tar (the writer's floor is 1.35 built with ACL
support, ADR-0012 item 274), and the tests that read a slice back run each carried
decompressor. `tests/test_dependencies.rs` names each tool once, loudly; run
`cargo test --test test_dependencies` when the suite fails in ways that look unrelated.

```bash
cargo test                              # everything ungated
cargo test --lib                        # unit tests only (in-module)
cargo test --test integration           # one integration file
cargo test test_volume_write_positions  # a single test by name (substring match)
```

**Budget suites (issue #416)** pin what a path COSTS, not what it returns — every
production slowdown passed a correctness suite. All ungated:

```bash
cargo test --lib cost_budget        # tape motions per read path, FakeTape at 150-slice scale
cargo test --test catalog_budget    # statements and full-table scans per catalog command
cargo test --test pass_budget       # sha256 bytes and staging reads per write / stage create (four layers)
```

A budget pin moves only on purpose, with the reason in the commit message; a pin that
fails is a cost change to explain, never a number to refresh. `pass_budget` reads
process-wide counters (`src/pass_count.rs`, test-only by ADR-0012 2026-10-12 item 45),
so it stays its own test binary; production hashing goes through
`pass_count::Sha256`, never `sha2::Sha256` directly, or its passes drop out of the count
(the budgets' 0.95 floor catches that).

Four suites are gated (they skip at runtime unless the env var is set):

```bash
# mhvtl end-to-end round-trip + on-tape tenant isolation. Tests are #[ignore], so
# pass --ignored.
#
# DEVICE NUMBERING IS NOT STABLE: the real LTO-6 may be lent to this VM (production
# owns it from home2 since 2026-09-28; ADR-0012), and a reboot can hand it /dev/nst0.
# A restart of mhvtl's tape daemons renumbers the mhvtl drives too (needrestart did it
# after an apt upgrade on 2026-10-23). So never hard-code /dev/nstN: resolve it from
# /dev/tape/by-id at the start of every run, and always set TAPECTL_GATE_TAPE. Discovery
# fails closed on a non-mhvtl device, so an unset value aborts rather than writing to
# the real drive — but do not rely on that. scsi-HUJ808A5L4-nst is the REAL drive;
# scsi-XYZZY_A* are mhvtl. The gate and mhvtl_e2e want an LTO-8 emulation (ULT3580-TD8,
# `lsscsi`): A1 and A2 are TD8, A3 and A4 TD6, whose LTO-6 media the gate's LTO-8
# backend refuses. Pass the /dev/nstN spelling the link resolves to, not the by-id path:
# one of the gate's steps needs that spelling in its config.
TAPECTL_GATE_TAPE="$(readlink -f /dev/tape/by-id/scsi-XYZZY_A2-nst)" TAPECTL_MHVTL=1 \
    cargo test --test mhvtl_e2e -- --ignored --nocapture

# TapeStore's own command count held to the kernel's other_cnt (#416 item 12). Same
# gating; it writes the loaded cartridge. The gate runs it as its rust_motions leg.
TAPECTL_GATE_TAPE="$(readlink -f /dev/tape/by-id/scsi-XYZZY_A2-nst)" TAPECTL_MHVTL=1 \
    cargo test --test mhvtl_motions -- --ignored --nocapture

# Logical Block Protection through the tape layer (#388): arming and the probe, protected
# writes and reads, the corrupt-block hook and item 174's return to the file's start, the
# close's page clear, a leftover cleared at the next open. It needs a TD6 drive (A3 or A4:
# Reed-Solomon; the TD8s speak CRC32C and fall back) and runs the library at a 262,144-byte
# payload, since mhvtl cannot carry the 524,292-byte wire block in one command. Same gating
# on its own variable, resolved by-id; it writes that drive's cartridge and leaves it at
# 524288 with the page at method 0. The gate runs it as rust_lbp, and the gate itself now
# needs TAPECTL_GATE_TAPE_TD6 too (unless TAPECTL_GATE_SPAN_ONLY is set).
TAPECTL_GATE_TAPE_TD6="$(readlink -f /dev/tape/by-id/scsi-XYZZY_A3-nst)" TAPECTL_MHVTL=1 \
    cargo test --test mhvtl_lbp -- --ignored --nocapture

# Performance scenarios (100k-file unit, 2 GiB write, 184k-file rebuild); ~3 min. The one
# case a release build is expected.
TAPECTL_PERF_TESTS=1 cargo test --test performance --release -- \
    --ignored --nocapture --test-threads=1
```

**The upgrade by package has its own mhvtl harness**, `scripts/upgrade-mhvtl.sh`: the previous
release's package installed and set up, then the candidate's package and the finish of
`tapectl setup --system`. It needs a committed HEAD and two cartridges of the drive's
generation; its header says what it installs on this host and what it does not cover.
**2.6.0 has no predecessor to upgrade from** (item 372: it does not take over a host the shell
installer set up; as 2.0.0, item 244, and 2.2.0, item 337, had none), so the harness is not
part of 2.6.0's chain and runs again from 2.6.1 on, from the `v2.6.0` tag. The install itself
is proven on mhvtl with `contrib/hosts/vm-desk1-mhvtl.toml` (`docs/development.md`).

```bash
TAPECTL_MHVTL=1 bash scripts/upgrade-mhvtl.sh \
    --device "$(readlink -f /dev/tape/by-id/scsi-XYZZY_A1-nst)"
```

**Layout 3's on-tape bytes are held twice in plain `cargo test`:** `tests/on_tape_golden.rs`
pins every plaintext file and envelope text a build generates (File 0, File 1, RESTORE.sh by
sha256, MANIFEST, the front index, the seal, RECOVERY.md, the file table and id map), and
`tests/recorded_tape.rs`, `recorded_tape_2_2_0.rs` and `recorded_tape_2_5_0.rs` read the tapes 2.0.0, 2.2.0 and 2.5.0 wrote
(rebuild, restores, verify, and each tape's own RESTORE.sh under the heir harness).

**The heir path's only test with real tools is the mhvtl gate** (ADR-0012 item 70,
#457). `tests/heir_restore.rs` (with `heir_restore_s6.rs`) runs RESTORE.sh with `mt`, `dd` and `age` faked (CI's
main job has no age CLI); only the gate's RESTORE.sh legs (`heir_*`) and home2's real-drive
proof run it with the real `age`, `mt`, `tar` and decompressors. (`tests/recorded_tape_2_2_0.rs`
also decrypts that tape's envelopes and a slice with a real age ≥ 1.3 when one is on PATH; it
skips loudly without one, and fails instead under `TAPECTL_REQUIRE_HEIR_TOOLS=1`; CI's heir job installs the pinned
age v1.3.2 and runs it that way, with `heir_restore`, `heir_restore_s6` and `file1_as_written`, item 339.) A release is not proven on
the heir path until the gate has run; each run record names the age version it used
(`age --version`). The gate has one heir leg per RESTORE.sh mode (`heir_*`), each
compression included (`heir_gzip_*`, `heir_xz_*`, `heir_zstd_*`). The gate's Rust legs pass only when every test they name ran and
said `ok`, and a gate run turns an on-media skip into a failure (#471).

## Architecture

**Three-phase pipeline:** `snapshot create` (fast metadata) → `stage create` (tar + sha256 + compress + encrypt) → `volume write` (tape I/O)

**Key subsystems:**
- **CLI layer** (`src/cli/`): clap derive-based subcommands (tenant, unit, snapshot, stage, volume, catalog, restore, audit, etc.); each command lives with its noun (item 347 A6 deleted `operations.rs`: its cross-command tests and the fixtures the noun modules' tests share live in `cli/test_support.rs`)
- **Database** (`src/db/`): SQLite with WAL mode, forward-only numbered migrations, full audit trail; `ontape_catalog.rs` is the operator envelope's `catalog.db` — schema, generation probe, read and write in one place; `maintenance.rs` is `db backup`, `db import` and `db fsck` (item 347 A6)
- **Unit management** (`src/unit/`): archival entities tracked via `.tapectl-unit.toml` dotfiles in each directory
- **tar** (`src/tar/`): the GNU tar writer (`writer.rs`), the pax stream reader and its checks (`pax.rs`, `stream.rs`), the version probe (`probe.rs`)
- **Staging** (`src/staging/`): sha256 beside tar's single read of the source; the stream cut at member starts into slices (`cut.rs`), each compressed alone (`pack.rs`) and age-encrypted in memory (no plaintext on the staging device, #370), then read back before it is kept: decrypted with the file key noted at encryption, decoded, hashed and compared with its cut, one thread a stage (`reread.rs`; the header's half is `crypto/sealing.rs`); the file table and id map (`files.rs`); `release.rs` is the policy gate in front of `clean_staging`, shared by `collection run`, `volume write` and `volume resume` (#440); `post_seal.rs` is the follow-through after a seal, the move then the release, written once and called by `volume write`, `volume resume` and `collection run` (item 343; the CLI only prints what it did)
- **Volume management** (`src/volume/`): Layout 3's self-describing layout (`volume-format-v3.md`), the typestate write session (`session.rs`), the write family's one request per command (`request.rs`: `InitRequest`/`WriteRequest`/`ResumeRequest`, one `WriteFlags`, and `WriteDrive`, the drive or a `Store` (item 343); `volume_init`/`volume_write`/`volume_resume` are the only entry points), Layout build/materialize (`build.rs`), front-index/seal/ID-thunk parsers (`format.rs`), the tape map (`tape_map.rs`: File 0, the front index and the seal read and judged by §1.2 in one place, rule 6 spelled once, item 343; held by `tests/tape_map_owns_its_reads.rs`), `MANIFEST.toml` in both directions (`manifest.rs`), envelope read-back (`envelope.rs`), the heir's RESTORE.sh (`src/volume/heir/`), tapectl's one restore reader (`restore/`; one request per command: `restore` takes a `RestoreRequest` for a unit or a file, `restore_units` a `RestoreSetRequest` for a volume's units, and both reach the drive through `RestoreDrive`, item 347 A2), catalog rebuild (`rebuild.rs`), raw dump (`raw.rs`), verify and identify (`verify.rs`), read-slices and compaction (`recovery.rs`), the quarantine family (`quarantine.rs`) and the catalog's per-volume queries (`recorded.rs`), each moved out of `write.rs` by item 347 A5 (their events keep `tapectl::volume::write` as their log target)
- **Tape I/O** (`src/tape/`): kernel st driver via ioctl, fixed 512KB block mode; `contact_runner.rs` (with its sealed `sweep.rs`) owns every drive contact: the contact row, the open at the MAM read, the one post-command health sweep, the health record and the phase timings. A read path opens its drive only through `ReadCheck` (the no-medium check, then the pre-store MAM read, then the read-only store; held by `only_the_read_check_opens_a_read_paths_drive`, item 347 A1). A command supplies its in-contact body and its kind of contact, never opens, closes or sweeps a contact itself (held by `only_the_contact_runner_opens_closes_and_sweeps`). Every contact closes, then sweeps (#650 D1, ADR-0012 item 345): the runner closes the slot family's contacts too, so an entry point never calls `finish_result`
- **Crypto** (`src/crypto/`): age multi-recipient encryption, per-tenant key isolation
- **Policy** (`src/policy/`): 3-level resolver (dotfile > archive_set > defaults), advisory audit; `coverage.rs` owns the copy/location SQL, every `volumes.status` predicate and every `observed_condition` one (`quarantined`; held by `tests/coverage_owns_volume_status.rs`, a source scan: an exemption is named there with its reason, and a new predicate anywhere else fails it), `coverage.rs` also owns a spanning set's owed run the predicate "a range row on a sealed volume" (item 343; the same scan holds it) and the deposit verdict both `volume deposit add` and `volume move`'s warehouse hint ask (`deposit_verdict`, item 347 T12), `escrow.rs` owns escrow coverage (verdict AND query) — never inline either again. A copy floor is always `copy_floor(config, resolved.copy_floor_base(), status)`, never `min_copies` read directly (1.7.1)
- **Store trait** (`src/store.rs`): built (ADR-0006) — `capacity`/`execute`/`confirm`/`read_file`, streaming so RAM tracks block size not slice size. `TapeStore` and `MemStore` share one chain-walk implementation, so MemStore-based tests exercise the real confirm path. `WarehouseStore`/`ExportStore` stay ADR-0006 peers but are unbuilt and untracked: #72 (closed) rescoped warehouse copies to a documented rclone/aws-cli procedure over sealed volumes (`docs/design-errata.md`), #73 (closed) is the warehouse-location model, and no issue tracks an `ExportStore` — `export` does not go through the trait
- **Cross-volume index** (`src/volume/index.rs`, `policy::coverage::index_versions_for_ranges`): `index/units.tsv` and `index/paths.tsv` built in the home work dir, streamed into each envelope by `build()` after `catalogs/`; RESTORE.sh's `--where`/`--find` read it; `catalog rebuild` reads the operator map as a to-do list and never imports it (`volume-format-v3.md` §1.5)
- **Location** (`src/location.rs`): the one mover of volumes and cartridges between locations (`move_volume`, `move_cartridge`), in the library since item 345; `cli::location` re-exports it
- **Setup** (`src/setup.rs`, the single-user mode; `src/setup/system/`, `setup --system`): an operator's process that reaches the machine only through `host::Host` (sudo; `FakeHost` in tests) and the archive only by running tapectl as the service user, the hidden `setup-service` included; one file a step in `steps/`, the finish of an upgrade in `upgrade.rs`. A test never runs sudo
- **Rehearsal** (`src/rehearse.rs`): `tapectl rehearse`, the lifecycle suite's `first-year` on a cartridge named by its serial, and the record that this build passed
- **Package** (`packaging/`): `build.sh` makes the `.deb` and the tarball from one tree; the units, wrappers and maintainer scripts live there (`packaging/README.md`), never in a user's checkout
- **Collection** (`src/collection/`): `[[collections]]` config → `collection sync|status|plan|run`; folder-per-unit registration, alphabetical next-fit batch selector, stage-once/write-N-copies/release

**Design principles:**
- Volumes are self-describing — full data restore without the database or tapectl, and catalog rebuild with the operator/escrow key; what that does and does not promise is defined in `docs/design/volume-format-v3.md` §2 ("Self-describing: what that promises")
- Strict tenant isolation — zero content metadata in plaintext on tape; tenant envelopes use age trial-decryption
- Multi-tenant bin-packing on shared volumes
- Physical cartridges tracked separately from logical volumes (cartridges can be erased/reused)
- Policy audit is advisory, never blocking (exit codes: 0=clean, 1=warn, 2=violation, 70=error)

## External Dependencies

- GNU `tar` ≥ 1.35 built with ACL support on every host that writes (ADR-0012 item 274); `gzip`, `xz`, `zstd` for the heir and the tests (tapectl compresses in-process)
- `sg3-utils` — drive health pages (read by `sg_raw` since #619, ADR-0012 item 332: sg3-utils
  1.48's `sg_logs --raw` drops page bytes; `sg_logs` decodes them), the cartridge's MAM (`sg_read_attr`), drive identity (`sg_inq`), and since 1.7.2 the Control Data Protection mode page that arms and clears Logical Block Protection (`sg_modes` reads it, `sg_wr_mode` writes it; `src/tape/lbp.rs`, #388)
- `mhvtl` — virtual tape library for development/testing
- `lsscsi`, `mt-st` — only `tapectl rehearse`'s suite and the heir run them, but the package
  depends on both, along with `acl` and `attr`; `mtx` and `python3` (the suite's) are recommended
- the `age` CLI **1.3 or later** — not used by the binary (it uses the `age` crate), but the
  on-tape RESTORE.sh (the heir path) refuses to run without it, `tar` or `mt`, and needs the
  decompressor of a compressed staging. From 2.2.0 every key is post-quantum
  (`mlkem768x25519`, ADR-0012 item 336), which only age 1.3+ reads: Ubuntu 26.04's and
  Debian 13's age 1.2.1 refuses such a key file ("unknown identity type"). RESTORE.sh checks
  the version on a 2.2.0 tape; the Heir Kit carries the pinned static v1.3.2
  (`src/crypto/heir_age.rs`, the one pin; `packaging/build.sh` reads it), and the package puts
  that build in `/usr/lib/tapectl`. On vm-desk1 the
  gate's age is `~/.local/bin/age`, that pinned build; `/usr/bin/age` is 1.2.1. The u26
  container has no age: a real-age leg there mounts the pinned one

## Key Rust Dependencies

- `age`/`rage` 0.13 is pinned (from 2.2.0, ADR-0012 item 336; 0.11 before): its pre-1.0 API is unstable

## Configuration

- One folder by default, `~/.tapectl`. On a host with a service user the config is
  `/etc/tapectl/config.toml`, whose `[paths]` puts the state in `/var/lib/tapectl`, the logs in
  `/var/log/tapectl` and the work folder in `/var/cache/tapectl`; `/etc/default/tapectl` holds
  what the timers and `tapectl-op` read. `src/startup.rs` alone builds `TapectlPaths`: never
  join a name onto the home elsewhere
- Config: `~/.tapectl/config.toml` (`[tar] binary`, backends, defaults incl. exclusions and copy policy, archive sets, staging, collections, host check); locations are catalog rows from `location add`, not config — a `[locations]` table is refused
- Database: `~/.tapectl/tapectl.db`
- Session logs: `~/.tapectl/logs/<UTC>-<command>-<pid>.log`, one per long operation
  (issue #386, `src/progress.rs`): phases, waits over 5 s, stalls, and the INFO tracing
  tee. Library code calls `progress::phase`/`wait`/`add_bytes` unconditionally — they
  are no-ops on a thread with no session; phase durations land in `phase_timings`
  (migration 028). Progress goes to stderr only; `--quiet` silences it.
- Per-unit config: `.tapectl-unit.toml` in each archival directory
