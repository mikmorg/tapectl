# Review 18, lens: the catalog (schema, data model, policy)

Tree read: the 2.5.0 candidate at 738756e6. Program run: the build of 746f7fd1 (review17's; no newer one
was there). The code changed since in `src/db`, `src/policy`, `src/destructive` and `rebuild.rs` was read in
part as a diff; both main findings were read again in the source of 738756e6 and stand there. No drive.
"Ran" = I ran it; "traced" = read in the code; "judgement" = mine. Sealed volumes, their cartridges and
writes were put in with `sqlite3`, as a drive would have left them; everything done to them after that was
done by real commands. All timings are of a debug build.

## 1. Verdict

The catalog is fit for its purpose, and migration 002 closed most of what the last review found. I found
no way for the last-copy floor to be passed where tapectl knows of the doubt, and no crash or two-process run
that left a wrong catalog. One finding is class 1 by the owner's rule, with a small reach: an import brings
back a warehouse deposit that was given up, it counts as a copy, and nothing says so (C-2). The new
`unit remove` takes minutes to hours beside a large unit, holding the write lock (C-1). **The one thing to
change: before the tag, make the import say that deposits and places came back as they were; it is an hour.**

## 2. What is good and should be kept, and what was found sound

- **The import mark works (ran).** Backup; `volume retire` and `cartridge mark-erased` of tape 1; import the
  backup. The volume is named at the import, in `audit`, and in the refusal when tape 2 is then given up:
  Tier 3, `--yes` does not reach it. The printed remedy (retire tape 1 again, or verify, then settle) is
  right. Importing the kept `tapectl-replaced-*.db` back works too.
- **`db import` refuses well (ran):** a truncated file, the live catalog itself, a newer schema, a schema 1
  backup with an illegal label (by name, with a fix). It works over a newer live catalog.
- **A lost catalog (ran):** `init` refuses beside existing keys and names `db import`; that import is
  "not compared". A later `volume retire` warns, and `--yes` passes it: here it gave up the last real copy
  while the only other "copy" was on an erased tape. That is the ruled behaviour for an import with nothing
  to compare with (Tier 2 and a warning), and the closing lines tell the operator to say again what was
  retired. I do not reopen it.
- **Migration 002 (ran):** six processes opened a schema 1 home at once. All six succeeded, it migrated
  once, one event, `fsck` clean. An old schema 1 backup imports and migrates at the next command.
- **`db fsck` (ran):** clean on every state ordinary commands made here. An emptied search index is found
  and rebuilt. `--repair` now says what goes, refuses without a terminal or `--yes`, and names the volume
  to rebuild from.
- **Two at once (ran):** three `snapshot create` and three `stage create` of one unit: one wins, the rest
  say why. Killing `unit remove` in the middle rolled back whole.
- **`db backup` under a held lock (ran):** the copy was made at once, waited for its event, exit 0.
  `--keep` prunes only after a copy that passes its check.
- **Counting (traced):** least-covered slice, one stage set credited per tape, minimum over current
  versions, deposits only with their volume. One module, held by a scan. No miscount found in the SQL.
- **`restate_status` and the floor read again inside the transaction** (`src/destructive/commit.rs`), and
  `location rename` carrying the name into every policy map. Keep both.
- **On tape:** a fact not recorded is NULL, never a default, and old tapes are not asked for it.

**Cost at size (ran):** 2,004 units, 8,000 versions, 400 volumes, 16,000 writes, 320,000 file rows,
160,000 file-table rows.

| Command | Time | | Command | Time |
|---|---|---|---|---|
| `status` | 1.8 s | | `report copies` | 7 s |
| `audit` | 37 s (half the units: 14 s) | | `db stats` | 6.6 s |
| `audit --action-plan` | 41 s | | `volume list` | 3.2 s |
| `db fsck` | 17.5 s | | `stage create` | 2.6 s |
| `catalog search` / `locate` | 0.9 / 1.6 s | | `volume retire` | 1.5 s |

These are fine. `unit remove` is the one that is not.

## 3. The 2026-12-22 points of this lens

| Point | State |
|---|---|
| SM-1 import leaves no trace | Done, for volumes. Not for deposits and places: C-2. (Version numbers: the design lens's DES-1.) |
| SM-2 `fsck --repair` asks nothing | Done (ran). |
| SM-3 `fsck` checks only SQLite | Done, search index included. The three rules left out are rightly left out. |
| SM-4 invariants only in code | Half, and enough: one operator, one escrow, one open mount, legal labels. |
| SM-5 no uuid for a stage set or a version | Not done. A rebuild compares lists instead. Nice to have now. |
| SM-6 state kept in `events` | Half: marks have a table. The rest still reads `events`; leave it until touched. |
| SM-7 a version's day and what it left out, on tape | Done (traced). |
| SM-8 RECOVERY.md's SQL runs on a later kit's schema | Not done: no view exists. Still matters this year; see section 5. |
| SM-9 cost at 100x | The commands are measured above and fine. |
| SM-10 smaller | `config.toml` is still not in a backup, and says so. `db::open` still migrates with no copy of its own. |
| IO-2 quadratic `stage create` | Done (ran: 2.6 s on the large catalog). C-1 is a new case of the same kind. |
| IO-10 `db backup` exit 75 | Done (ran). |

## 4. Findings

### C-2. An import brings back a warehouse deposit that was given up, and calls the catalogs compared
- **Claim.** `db import` compares volumes only. A deposit removed since the backup counts as a copy and a
  place again, and no line, mark or audit finding names it.
- **Evidence (ran; every step after the sealed volume is a real command).** Unit b on one tape and one
  deposit: "2 copies (1 is a warehouse deposit), 2 locations". `db backup`. `volume deposit remove`: "it no
  longer counts as a copy"; `audit`: "has 1 copy, needs 2", a violation. `db import` of the backup: "2
  copies, 2 locations" again and the violation is gone. The import names nothing; the mark says "no volume
  it brought back into service counts as a copy now". `db settle-import`: "settled 1 import".
  Traced at 738756e6: `returned_to_service_by` (`src/policy/coverage.rs:611`) reads `volumes` and their
  cartridges, never `volume_deposits` or `location_id`. So a tape brought home from the offsite place
  since the backup is counted offsite again in the same silence.
- **What bounds it.** The last-copy floor does not trust a deposit once its volume goes: with the false
  deposit in place, `volume retire` and `cartridge mark-erased` of the one tape still refused (ran). But
  the same count feeds `snapshot mark-reclaimable` and `unit mark-tape-only` (traced), so an older version
  or the source folder can be let go one copy short.
- **Who, when.** An operator who uses a warehouse, or moves tapes back, and imports. Rare.
- **Not known or filed:** no word of it in the 370 draft, items 343-368, #762, #662 or the last review.
  The volume half of the same gap was class 1 in the last bounded review (item 370, (a)) and was fixed.
- **Severity: BLOCKS 2.5.0, class 1** (a copy counted that is not there), with a small reach: it needs a
  deposit removed, then an older backup. **My recommendation:** the one-hour line below before the tag, the
  comparison after it.
- **Smallest fix.** Now, one closing line of the import and one of `settle-import`: "a deposit removed or a
  tape moved since the backup is back as it was: check `volume deposit list` and `location info`" (an
  hour). Then compare both tables and name what came back (a day).
- **Owner decides:** yes: whether the line is enough for 2.5.0, or whether to waive it.

### C-1. `unit remove` scans every file record once or more for each path it deletes
- **Claim.** It takes minutes for a small unit and an hour or more for a big one, holds the write lock all that
  time, and shows nothing.
- **Evidence.** Traced: `apply_remove` (`src/destructive/remove.rs`) runs `DELETE FROM paths WHERE
  unit_id = ?1` with foreign keys on. Three columns point at `paths`: `file_versions.path_id`,
  `stage_files.path_id`, `stage_files.link_path_id`. None leads an index (`001_baseline.sql`: the keys are
  `(snapshot_id, path_id)`, `(stage_set_id, seq)`, `(stage_set_id, path_id)`), so SQLite scans both tables
  for each deleted path. Ran:
  - A 36 MB catalog: one unit with 200,000 files, one version, one staging (rows by `sqlite3`), and a real
    unit of 2,001 files. `unit remove` was still running at 202 s, when I ended it.
  - The same catalog with three indexes on those columns: 2.5 s.
  - Meanwhile `location add` failed after 5 s: `error: database error: database is locked`, exit 75.
    `db backup` waited 170 s for its event.
  - The first Ctrl-C (or `systemctl stop`) says "stopping at the next point the work can be resumed from" and
    does not stop it. The second does; nothing was changed.
- **How it is met.** The command is new in 2.5.0, "a unit registered by mistake". A mistake is often a big
  folder. Snapshot it, see the error, remove it. At the measured rate 100,000 files beside
  200,000 take over two hours; a release build should take about one (stock, optimised `sqlite3`: 50 ms a path at
  480,000 rows). A unit never snapshotted has no paths and is quick.
- **Who, when.** Operator, first year. No data is at risk: stopped, it rolls back whole. Not class 2: left
  alone it should complete. Until it does, every other command that writes fails or waits.
- **Not known or filed:** nothing in the 370 draft, the last review, or issues #762 and #662 (both read). No budget test covers
  the command (`tests/catalog_budget.rs`).
- **Severity:** fix before production data, best before the tag.
- **Smallest fix.** Inside the same transaction, create the three indexes, delete, drop them. No schema
  change. On 480,000 rows that took 0.45 s for 2,001 paths, making them included. Or put them in migration
  002 while it is unreleased; they then cost space on every file record for a rare command, so I would not.
  Add a budget test: a removal beside a large unit.
- **Cost:** hours. **Owner decides:** no, unless the indexes are permanent (schema).

### C-3. Deleting slices scans every verification result
- **Evidence.** `verification_results.stage_slice_id` and `.write_position_id` have no index either. Ran in
  `sqlite3`: 200 slices deleted beside 1,000,000 results took 22.6 s. `delete_version_rows`
  (`src/destructive/snapshot.rs`) and the clean-up of a failed stage (`src/staging/mod.rs`) delete slices so,
  under the write lock.
- **When.** Only with years of full verifies: 1,000,000 results is, say, 50 tapes of 1,000 slices verified 20
  times. Not in the first years.
- **Severity:** nice to have. **Fix:** one index on each column in the next migration. Hours.
  **Owner decides:** yes (schema), when a migration is made anyway.

### C-4. `volume retire` turns an erased volume into a retired one
- **Evidence (ran).** L6-0001 retired, its cartridge marked erased, volume `erased`. `volume retire L6-0001`:
  exit 0, status `retired`. The catalog no longer says the bytes are gone. `restore unit --from L6-0001` said
  "was erased; its bytes are gone" before, and now goes on to the drive. `volume unretire` still refuses,
  from the event. I found no test of retiring an erased volume, so I take it as not intended.
- **Harm.** No copy is counted. A wrong hint, and a true fact lost from the row.
- **Severity:** nice to have. **Fix:** `erased` is answered as "already erased, nothing to do". An hour.
  **Owner decides:** no (one exit text).

## 5. What to cut, simplify or stop doing

- **Do not add rules to the schema for their own sake.** 002 took the ones that matter.
- **Ask one question of every new DELETE:** which tables point at this one, and do they have an index? It
  is the third time (IO-2, C-1, C-3). A test that lists foreign keys with no leading index, with an allowed
  list and a reason for each, is an hour. Today's others are small tables: `unit_tags.tag_id`,
  `snapshots.base_snapshot_id`, `volume_movements`, `volume_deposits.location_id`,
  `cartridge_contacts.drive_id`, `health_logs.session_id`.
- **Indexes that repeat a UNIQUE column** (`idx_units_uuid`, `idx_cartridges_barcode`,
  `idx_cartridge_volumes_volume`) can go in the next migration. No gain worth its own.
- **SM-8, before the next RECOVERY.md change, not now:** two views the tape's text can name, so that a tape
  of 2026 can query a kit of 2036. The owner decides (schema and on-tape text).

## 6. What could not be checked

- `catalog rebuild`, `volume resume` and confirm were read, not run: they need a drive. Version conflicts, two
  stagings on one tape and purged versions rest on reading and on the tests in the tree.
- The fixes made after 746f7fd1 were not run. Their diff was read for `maintenance.rs`, `marks.rs`,
  `coverage.rs`, `destructive/unit.rs` and most of `rebuild.rs`; the result of the `tenancy.rs` and
  `reclaimable.rs` changes was read, not tested.
- Not read, or only skimmed: `src/db/export.rs`, `orphans.rs`, `stage_files.rs`, `src/volume/slice_holders.rs`,
  `src/policy/tape_alerts.rs`, `depth_check.rs`, and the display half of `evidence.rs`.
- A profile of `audit`: `perf` is not permitted here, and I did not look for a way round it.
- An import or a backup killed at each step. I killed neither. A backup killed in its copy may leave a
  short file under a dated name that `--keep` then counts; not tested.
- `db import` while a command without a session lock runs (a `snapshot create`): its commit could go to the
  replaced file. From reading only; rare.
- A release build's times: several times faster, the same shape.
