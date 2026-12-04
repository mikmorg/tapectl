# The host and releases: production on home2, the version rule, the chain before a tag, and the host's tools

Status: Accepted, 2026-12-04. A gathering of ruled items; it decides nothing new.

Where production runs, how that host is described and installed, what a release is and how its
number moves, what must pass before a tag, which tools the host must have, and which units run
on a schedule were ruled across some sixty items of ADR-0012, each amending the ones before.
This record gathers them into one current decision, so that a reader does not have to read
ADR-0012 in order. ADR-0012 is not edited, and where this record and an item differ, the item
wins. Items numbered below 36 are cited with the date of the amendment that numbers them.

## Context

Production was first to run on `vm-desk1` with the drive passed through (item 7 of
2026-09-23), and moved to home2 five days later. home2 has since been set up, upgraded and
started fresh several times (items 36 to 49, 193 to 197), and its catalog and tapes were ruled
test articles before production began (item 237). Layout 3 made production a fresh start on
2.x (items 242, 244, 258) and was tagged as `v2.0.0` and `v2.1.0` (items 322, 328).

## Decision

**Production is home2** (item 1 of 2026-09-28, which replaces item 7 of 2026-09-23). home2 is
the Dom-0 (Debian 10, kernel 4.19). The drive belongs to one host: its SCSI hostdev is detached
from `vm-desk1`, which keeps mhvtl, and a real-drive session there re-attaches it and detaches
it before the next production contact (item 1 of 2026-09-28). The tapectl home is
`/srv/archive_meta/tapectl/home`, outside the service user's `~/.tapectl` (item 197); staging
is on `/srv/acache/tapectl-staging`, an unencrypted RAID0, which holds no plaintext (items 198,
199); the catalog backup is on `/srv/local_backup/tapectl`, another array, and holds the
catalog only, never keys (item 3 of 2026-09-28). L6-0001, L6-0002 and home2's catalog are test
articles (item 237). The production run is a fresh start with new keys (item 244), its first
run is the acceptance, and the drill decides whether its cartridges are production (items 263,
268). It waits for 2.1.1, which carries the queue item 333 names (item 333, amending item 328's
"done with `v2.1.0`", which had ended item 324's hold). A second LTO drive does not gate it
(item 251).

**The host's profile is `contrib/hosts/home2.profile`, and the host remembers it** (items 187,
200). The profile names the drive by its by-id path, `POST_WARNING_BYTES=99008M`,
`STAGING_JOBS=2`, `VERIFY_INTERVAL_DAYS=365`, the contender processes with `java`, the home,
staging and backup directories, `TAR_BIN=/usr/local/bin/tar` and `OPS_GROUP=tapectl-ops`
(items 18 of 2026-10-07, 53, 55, 66, 197, 200, 275; `contrib/hosts/home2.profile:12-136`). The
escrow public key is read from a local file outside the repository (item 50;
`contrib/hosts/home2.profile`). It configures no collection (item 204). A `first-run.sh` run
records the profile it was given, and a later run without `--profile` refuses and names it
(item 187).

**One installer, `scripts/first-run.sh`, resumable and idempotent** (item 6 of 2026-09-24;
items 192, 228). `docs/install.md` lists what it creates and how to remove it (item 6 of
2026-09-24). Under `--auto` it never mints an escrow identity without `--mint-escrow` and
never accepts a step that drops configuration (items 188, 189). Its step-12 rehearsal stops the
drive-poll timer and starts it again (item 190). `first-run.sh --upgrade` is the in-place
upgrade: preflight, a catalog backup with the old binary, the old binary kept, build and
install, the migrations, step 14, the rehearsal and the kit (item 192). There is no upgrade
from 1.x: 2.x starts fresh and the upgrade tool starts from 2.0.0 (item 258(c)). A rollback
across a wrapper change is recorded uncovered by the upgrade harness (item 330).
`first-run.sh` stays home2's path; anyone else uses `tapectl setup`, whose default is the
user's own account with user timers (items 227 to 229, 231).

**A binary change on the production host is a new artifact** (item 3 of 2026-09-30). The
step-12 rehearsal runs again on the rebuilt binary before the first write, and a binary is
installed only between sessions, never while a stage, write or confirm runs (item 3 of
2026-09-30). `tapectl --version`, every journal row's `tapectl_version` and the rehearsal
marker name the commit the binary was built from (item 1 of 2026-09-24;
`build.rs:10`, `:66`).

**The version rule** (item 2 of 2026-09-30, amended by item 201). The minor version moves when
generated on-tape bytes change, or when a command or flag spelling is removed; the patch moves
for any other build installed on a production host. A change to scripts alone is no release,
and its run record names the commit the scripts ran from (item 201). The version string and
the schema level stamped into the on-tape `catalog.db` are not on-tape changes (item 2 of
2026-09-30). A build no production host installs is no release, so 2.0.1's work shipped in
2.1.0 (item 324). A renamed command loses its old spelling at once (item 203).

**Tags and release binaries** (item 2 of 2026-09-30; items 230, 268). Each release installed on
a production host is tagged `vX.Y.Z` on the commit it is built from, an annotated tag pushed
once (item 2 of 2026-09-30; items 322, 328). A fix after a tag is a new release, never a
re-pushed tag (item 268). CI builds each release's static binary from its tag; that is the
CTO's standing permission for one release build per tag, and every other build stays debug or
check (item 230; `.github/workflows/release.yml:11-13`). Each release's notes,
`docs/releases/<version>.md`, keep only its own steps (item 192), and dated records keep their
words (item 221).

**The chain before a tag** (items 70, 136, 268; the plan's T6.5). On the commit to be tagged,
with nothing left to land, the whole chain runs: `cargo test`, clippy for the gnu and musl
targets, `check-docs.py`, the mhvtl gate with every check, the rehearsal, the lifecycle suite,
the erase proof, the plaintext scan, the short-seal and span acceptances, `mhvtl_lbp` on a TD6
drive, the heir suite in the `tapectl-u26` container as uid 1000, and the pull request's CI;
the run record names the age and tar versions (`docs/design/v3-implementation-plan.md:2797-2805`).
From 2.0.1 on, `scripts/upgrade-mhvtl.sh` from the previous tag is part of it (item 323, #604).
The gate is judged by test name (item 136), and it is the heir path's only test with the real
`age`, `mt` and `dd` (item 70). A change to RESTORE.sh is proven under Ubuntu 26.04's uutils as
well (item 184) and by a failing test first, the container, the gate's heir legs, the pull
request's CI and an independent read of its diff (item 313). The order for a release that
touches the real drive is the real-drive proof, then the tag, then the install (items 146, 183,
268). For `v2.0.0` and `v2.1.0` the chain ran on a commit before the tag and the commits after
it changed documentation only (items 322, 328); item 333 puts R5, the candidate frozen before
its chain and one run record for the tagged commit, in 2.1.1. After `v2.0.0` no new capability
is built without a ruling naming its need (item 319), and item 333 lifts that for #601 alone.

**The host's tools have floors, and the standard is not lowered to the host** (items 273, 274,
275). Every host that writes needs GNU tar 1.35 or later built with ACL support; tapectl refuses
to stage with a tar below it, and checks the stream itself for a name or a lost ACL (item 274;
`src/tar/probe.rs:18-19`). The production host's tar is built from the upstream release into
`/usr/local`, leaving the system's (item 275); it was there for the 2.0.0 real-drive run
(`docs/runs/2026-11-24-2.0.0-real-drive.md:24`). Where the design needs what a host's tool does
not do, the host is brought up to the design; the heir's readers stay as wide as they were
(item 273 and its readings). Log pages are read with `sg_raw` (item 332). The host check warns
of contenders, load and short memory, and asks; it never refuses (item 7 of 2026-09-24; item 7
of 2026-09-28; item 55). No CPU is reserved for tape commands (item 173). The broker notice
before each copy asks for home2 quiet from `volume init` to the end of the full readback (item
202).

**Scheduled units and the operator wrapper** (item 6 of 2026-09-24; item 29 of 2026-10-07).
The installer installs the audit timer, the catalog-backup timer and the drive-poll timer, and
`tapectl-op` (item 6 of 2026-09-24; item 29 of 2026-10-07). The backup runs daily, the audit
weekly and the drive poll daily (`contrib/systemd/tapectl-backup.timer:19`,
`tapectl-audit.timer:8`, `tapectl-drive-poll.timer:10`). The audit unit has
`PrivateDevices=true`; the drive poll may open `/dev/sg*` and nothing else (item 29 of
2026-10-07; `contrib/systemd/tapectl-audit.service:37`,
`contrib/systemd/tapectl-drive-poll.service:51`). `tapectl-op` raises tape commands to
priority as root and drops to the service user; the units set `Nice=` and
`IOSchedulingClass=` themselves (items 58, 196). Settings in an installed unit live in a
drop-in (item 191). As root, tapectl ignores the ops-group home pointer and names `tapectl-op`
(items 62, 213). tapectl builds in no notification; the wrappers' optional ping stays as it is
(item 250).

## Consequences

- A tape names its format generation and its writer by its version (item 2 of 2026-09-30).
- A fix to RESTORE.sh is a minor release, since File 2 is generated on-tape bytes (items 201,
  323).
- Every production host's tar must meet the floor before it writes (item 274).
- A failed drill leaves a published release that never held production (item 268).

## Items gathered

ADR-0012: item 7 of 2026-09-23; items 1, 5, 6 and 7 of 2026-09-24; items 1, 3 and 7 of
2026-09-28; items 2 and 3 of 2026-09-30; items 18 and 29 of 2026-10-07; items 50, 53, 55, 58,
62, 66, 70, 136, 146, 173, 183, 184, 187 to 192, 196 to 204, 213, 221, 227 to 231, 237, 244,
250, 251, 258, 263, 268, 273 to 275, 313, 319, 322 to 324, 328, 330, 332 and 333.
Superseded within ADR-0012 and read only through later items: item 7 of 2026-09-23 (by item 1
of 2026-09-28); the 2026-09-28 home on `/srv/archive_meta` with a hidden `.tapectl` (by item
197); the first version rule (by item 201); the reading under item 263 (by item 268); item
243's end at the install (by item 268); item 323's 2.0.1 (by item 324); item 328's production
run with `v2.1.0` (by item 333).

## Where the code and the rulings differ (for the coordinator)

None found. The backup timer runs daily, and its own comment reads item 5 of 2026-09-24's
"after every session" as within a day, with a manual start for at once
(`contrib/systemd/tapectl-backup.timer:5-10`).

Superseded texts: none; ADR-0012 items 7 of 2026-09-23, 1, 5, 6 and 7 of 2026-09-24, 1, 3 and
7 of 2026-09-28, 2 and 3 of 2026-09-30, 18 and 29 of 2026-10-07, and 50, 53, 55, 58, 62, 66,
70, 136, 146, 173, 183, 184, 187 to 192, 196 to 204, 213, 221, 227 to 231, 237, 244, 250, 251,
258, 263, 268, 273 to 275, 313, 319, 322 to 324, 328, 330, 332 and 333 remain the authority.
