# Review 17, lens: schema and data model

Tree read: `.claude/worktrees/review16` (master e5d89f65). Branches read where a finding touches
them: r31-b / r33-rebuild (to 21daccfa). Binary run: `/scratch/tapectl-d343/review17/tapectl`
(`2.4.0 (v2.4.0-936-g5989c3fc-dirty)`), only with `TAPECTL_HOME` in a throwaway directory of my
own under the session scratchpad (removed at the end, 174 MB at its largest). No tape, no cargo.
I never ran `setup`; `~/.config/systemd/user` holds no tapectl unit and `~/tapectl-backups` does
not exist. States that need a drive (a sealed volume, a mount, a write) were put in with
`sqlite3`; each finding says so. "ran" = I ran it; "traced" = read in code; "judgement" = mine.

## 1. Verdict

The catalog is fit for its purpose: it is durable (WAL, full sync, one writer, a real busy
policy), it is honest about what a tape proves, and the parts built since October are tightly
typed. Its weakness is that the schema stopped moving at the v2.0.0 tag: `git diff v2.0.0..HEAD
-- src/db/migrations` is six comment lines, and every invariant found since then (stage set ids,
version numbers, one row per cartridge, one name per cartridge, "this catalog was rolled back")
was put into command code, a printed line or an `events` row. So the database accepts states the
code cannot survive, and its one checker, `db fsck`, calls them clean. Nothing here blocks 2.5.0.
The one thing I would change: write migration 002 now, while no production 2.x catalog exists,
carrying the cheap constraints and one typed table for pending marks, and give `db fsck` the
catalog's own invariants to check.

## 2. What is good and should be kept

- **Crash and two-process safety.** WAL with SQLite's default `synchronous=FULL` (no override in
  `src/`; libsqlite3-sys sets none), `busy_timeout` 5 s, `db::busy`'s five rules (readers never
  take the write lock, read-then-write is `BEGIN IMMEDIATE`, long writers retry ten minutes, exit
  75 is "busy", a lock error never discards staged work). Ran: with another process holding the
  write lock for 9 s, `status` (0.14 s) and `audit` (2.7 s) answered at once. The crash sweep at
  open is lock-aware (`db/mod.rs:553-668`) and selects before it writes.
- **`restate_status`** (`destructive/commit.rs:148`): every destructive status write is
  `UPDATE … WHERE id = ? AND status = <the status read>`. Keep it and spread it.
- **One owner of the copy predicates** (`policy/coverage.rs`, held by a source scan), and the
  split of `volumes.status` (the operator's) from `observed_condition` (the medium's).
- **The newer tables are the model**: `pending_rewrites` (partial unique indexes, a CHECK tying
  `finished_at` to `outcome`), `stage_files`, `stage_ids`, `snapshot_left_out`, `drives`,
  `cleaning_cartridges` all state their rules in the schema.
- **Catalog identity**: `application_id`, a 1.x file refused by name, a newer `user_version`
  refused before any write, the baseline pinned by the sha256 of `sqlite_master`
  (`db/mod.rs:1067`). `first-run.sh --upgrade` backs up before the first open and refuses with a
  session interrupted.
- **`db backup`** uses the online backup API, checks the copy, logs it; **`db import`** checks
  the source, keeps the replaced catalog with its `-wal`, syncs file and directory, and holds
  every session lock. This is careful work.
- **Across catalogs, things are matched by content or uuid**: a staging by its slices'
  ciphertext hashes, a unit and a volume by uuid. (The two exceptions are finding SM-5.)
- **Times are one form** (UTC, `YYYY-MM-DD HH:MM:SS`, milliseconds in two journals; RFC 3339
  only on tape, converted by `format::catalog_timestamp`). Sizes are bytes. I found no mixed column.
- **`tests/catalog_budget.rs`** (statements and full scans per command). At 200 units and
  200,000 files the commands it pins were fast when I ran them (section 3, SM-9).

## 3. Findings, most important first

### SM-1. A catalog put back from a backup does not know it was put back
- **Claim.** `db import` writes nothing into the catalog it installs. What it knows (which
  volumes it returned to service, that newer tapes are not in it) is printed once. A week later
  `audit`, `status` and the retire gates cannot say it.
- **Evidence (traced).** On r33-rebuild, `src/db/maintenance.rs` has one `log_event` call, the
  `db_fsck_repair` one (about line 1357); `src/cli/db.rs` logs `DB_BACKUP` only (114-119).
  `returned_to_service` appears in `maintenance.rs` and nowhere in `cli/audit.rs`,
  `cli/status.rs` or `destructive/`. Commits 314496a9 and d7d25f03 add consent facts, closing
  lines and a JSON key: all at the moment of the import.
- **Who meets it.** The operator, after the one recovery procedure every runbook sends him to,
  when the import was run by `first-run.sh`'s rollback, or the list scrolled away, or the live
  catalog could not be read ("not compared"). Then CP-2 is open again: a volume retired since
  the backup counts as a copy, and `volume retire` of the real last copy is Tier 2.
- **Why the ruling is not enough.** Q-IMP (a) made the import say it. A fact a destructive gate
  depends on should be a row, not a line of output. r33 already does this for a rebuild conflict
  (ruling 3: a pending mark, settled by a later rebuild, shown by `audit` and the retire family).
  The import needs the same mark, for the same reason.
- **Fix.** At import, record in the new catalog: when, from which file, the newest event time of
  each side, and each volume returned to service (or "not compared"). `audit` warns until each
  named volume has had a contact that reads it (rebuild or verify) or is given up again; the
  retire family shows it as a Tier-2 fact.
- **Severity:** fix before production data. **Cost:** one day with SM-6's table, two without.
  **Owner's decision:** yes (a new audit finding and consent fact).

### SM-2. `db fsck --repair` deletes the catalog's record of a copy, asks nothing, and does not name the way back
- **Evidence (ran; the orphan was made with `sqlite3`).** In a catalog of 201 units on volume V1,
  `sqlite3 tapectl.db "DELETE FROM snapshots WHERE id = 50"` (the sqlite3 shell has
  `foreign_keys` off: it printed 0). Then:
  `tapectl db fsck` → `issues=3`, exit 1 (file_versions, stage_sets, writes reference a missing
  snapshot). `tapectl db fsck --repair` → `repaired=1004`, exit 1, no question asked, no terminal
  needed: it deleted `writes rowid 50`, the stage set, its slice, its position and 1,000
  `file_versions` rows. After it: `report copies` → `show-0049: 0 copies, 0 locations`, `audit`
  → `show-0049: has 0 copies, needs 2: never archived`. The tape still holds that version. The
  output names rows by rowid ("deleted writes rowid 50"), not the unit or the volume, and never
  says `catalog rebuild --from-volume V1`, which would have put the snapshot, the staging and
  the write back. The `db_fsck_repair` event's `details` was 50,143 characters.
- **Also.** `docs/operator-guide.md:4137` lists `tapectl db fsck --repair` as the sample command
  under "Database Operations", beside `db backup` and `db stats`.
- **Who meets it.** The operator, only off the paved road (a hand edit, a future table-rebuilding
  migration, an imported foreign file). Rare. But that is exactly when the tool's one repair verb
  is the lossy one. It is the only command that deletes copy records without an ADR-0008 tier.
- **Fix.** Before deleting, say in the catalog's words what goes ("the record that V1 holds
  show-0049 v1"), ask as Tier 2, and print the rebuild command for each volume that loses a
  write. Take `--repair` out of the guide's sample block.
- **Severity:** fix this year (before production data if SM-4's migration lands, since table
  rebuilds are where orphans come from). **Cost:** a day. **Owner's decision:** yes (consent).

### SM-3. `db fsck` checks SQLite, not the catalog; and it misses a full-text index out of step
- **What it checks (traced, `maintenance.rs:780-860`):** `PRAGMA integrity_check` and
  `PRAGMA foreign_key_check`. Nothing else.
- **Ran, states put in with `sqlite3` (foreign keys ON), all accepted by the schema, then
  `tapectl db fsck` → `integrity=ok, issues=0`, exit 0:**
  two open mounts of one cartridge; a `sealed` volume with no `sealed_at`, no uuid and capacity
  -5; a cartridge whose barcode is another row's chip serial; two operator tenants; two active
  escrow keys; a `completed` write whose `snapshot_id` is not its stage set's; a position
  `'not-a-number'`; `slice_number = -3`; `num_slices = 99` with one slice row; `sealed_at =
  'yesterday'`; `ended_after = -9`; a deposit at a shelf; a cartridge `available` while its volume
  is `sealed`. With these in place `report copies` printed `u1: 3 copies (1 is a warehouse
  deposit…)`, `volume list` showed V3 `sealed  ok  -5 B`, and `catalog stats` died with
  `database error: Invalid column type Real at index: 1`. `audit` caught one of them
  (`completed_past_ending`); its four structural checks (`completed_past_ending`,
  `completed_without_every_slice`, `range_*`) are the only semantic checks there are.
- **Full-text index (ran).** `INSERT INTO paths_fts(paths_fts) VALUES('delete-all')` on a
  catalog of 200,000 paths. `tapectl db fsck` → clean, exit 0. `tapectl catalog search "Episode
  042"` → `no files matching "Episode 042"`, exit 0, for a file the catalog lists. FTS5's own
  check (`VALUES('integrity-check', 1)`) reports it at once; `integrity_check` does not compare
  an external-content index with its table. Nothing in `src/` runs that check or a `'rebuild'`.
  A silent "not found" from the command an operator asks "do I have this file" is the harm.
- **Fix.** A list of SELECTs that must return no row, run by `db fsck` (and by the backup timer,
  which already runs it): the states above, the two-location agreement (SM-10), a sealed volume
  with no completed or range write, a `current` version with no eligible copy and so on; plus
  the FTS check, with `'rebuild'` as its repair (lossless). Move `audit`'s four structural
  checks there, where "the catalog contradicts itself" belongs. It also gives every later review
  a positive control to run first.
- **Severity:** fix this year; the FTS check is an hour and worth doing before production data.
  **Cost:** two or three days. **Owner's decision:** no for the checks; yes for exit codes.

### SM-4. Invariants held only in code, and what recent defects did to them
The schema has not changed since v2.0.0 (ran: the diff above). What the code relies on and the
schema does not hold (each "accepted" is from the SM-3 run):

| Invariant | Held by | Broken by | Schema could hold it |
|---|---|---|---|
| a stage set id is never used twice | `meta.stage_set_id_high_water`, then (487e8a0c) also the highest id in staging file names; a rebuilt set still takes SQLite's id (r31b-delta2 item 1) | #465; review 16 CP-1 after `db import`; delta2 items 1 and 6 | no: the id leaves the catalog (SM-5) |
| a version number names one content | `MAX(version)+1`, `UNIQUE(unit_id, version)` | CP-1 (import, partial rebuild) | no (SM-5) |
| one row per physical cartridge | lookups by chip serial | TC-1 (a second row for a serial-less row's cartridge) | partly: unique serial is there; the NULL-serial case is not expressible |
| a name finds one cartridge | `find_cartridge`'s refusal | TC-2 (barcode = another row's serial); fixed in two commands (8497c054) | yes, a trigger |
| a volume label is a legal label | `validate_volume_label` at init | TC-3 (`volume import` skipped it) | yes, a CHECK (at least non-empty, no `/`) |
| one open mount per cartridge | `binding.rs:1611-1615` closes the others | none found | yes: unique index `WHERE unmounted_at IS NULL` |
| exactly one escrow identity, ever (ADR-0005) | `escrow_key_exists` then INSERT; readers use `LIMIT 1` with no order (`queries.rs:296,309`) | none found | yes: partial unique index |
| one operator tenant | `get_operator_tenant` `LIMIT 1` (`queries.rs:95`) | none found | yes: partial unique index |
| `sealed` has `sealed_at`; sizes are not negative | the writers | none found | yes: CHECKs |
| `writes.snapshot_id` is its stage set's | every INSERT repeats it | none found | yes: drop the column, or a composite key |
| a deposit is at a warehouse; a cartridge is never in one | `coverage::deposit_verdict`, `location.rs` | none found | yes: triggers |
| booleans are 0 or 1 | newer columns CHECK it; `is_operator`, `is_active`, `is_escrow`, `encrypted`, `write_verified`, `has_manifest`, `encrypt` do not | none found | yes |
| a unit is not inside another unit | `collection sync` (1b1a2ea0) | WP-2 | no |

- **Who meets it.** The maintainer: each of the five broken rows cost a review finding, a ruling
  and a fix in every command that writes the row, and the next writer can miss it again.
- **Fix.** Migration 002 with the "yes" rows. There is no production 2.x catalog (items
  235-238, 244), so nothing has to be cleaned first; after 2.5.0 is installed each constraint
  needs a data check on home2. It would also be the first time the 2.x migration path runs a
  real migration: today it is proven only by an empty test migration (`db/mod.rs:232-262`).
- **Severity:** fix before production data. **Cost:** two days with tests and the pin move.
  **Owner's decision:** yes (schema; the baseline pin moves with a numbered migration).

### SM-5. Two things that leave the catalog are named by catalog-local counters
- **Claim.** Units and volumes carry a uuid because they are on tape. Stage sets and versions are
  on tape too (`MANIFEST.toml`: `snapshot_version`, `stage_set_id`, `tables/{uuid8}_v{version}_
  s{stage_set_id}.tsv`, `volume-format-v3.md` §1.9) and in staging file names
  (`81990a415367_v1_s1.1.tar.age`, ran), and they are a rowid and a `MAX+1`. Every "reused
  after an import" defect is one of these two. The stage set counter now has three sources of
  truth (the `meta` row, the table, the staging directory's file names) and a fourth case open
  (rebuilt sets). Read-back clones are named by `stage_slices.id` (`recovery.rs:307`,
  `clean.rs:1116`), a third such counter, with no high-water mark at all.
- **Why now.** r33 settles "same number, other content" by comparing file lists, with an
  UNKNOWN class for lists without hashes, judged again at every rebuild. A uuid minted at
  `snapshot create` and at `stage create`, carried in `catalog.db` and the manifest, makes it
  one comparison with no UNKNOWN, and removes the counter repairs. A reader already ignores a
  manifest key it does not know (§1.2 rule 3) and `check_shape` ignores an extra column. Tapes
  written before it would stay in the UNKNOWN class for ever, and the first production tapes
  are about to be written.
- **I do not say r33 is wrong;** it is needed for any tape without the uuid. I say its priority
  is short by one step: the cheap, exact identity should go on the tapes before they exist.
- **Severity:** fix before production data, or accept the UNKNOWN class for good.
  **Cost:** days (two columns, two on-tape fields, pins, the rebuild's compare).
  **Owner's decision:** yes (on-tape bytes; a minor version by item 201).

### SM-6. `events` is the audit trail and also a store of state, with no schema for the state
- **Evidence (traced).** About 35 production statements read `events`. Facts that exist nowhere else:
  that a write completed (`figures.rs:154`); what an erase knew (`binding.rs:826`, JSON in
  `details`); when and how a write aborted (`session.rs:1828`, `write.rs:5436`); the early
  warning and the LBP refusals of a session (`session.rs:5941-5958`, `events.rs:27`); a pending
  unreadable seal and its settling (`rebuild.rs:2122-2190`); the last backup and the last heir
  kit (`events.rs:47`, `audit.rs:2069`); moves since the kit (`audit.rs:2126`); how many times a
  cleaning cartridge was used (`cleaning.rs:242`); read-error trends, joined through
  `json_extract(details, '$.session_id')` (`read_errors.rs:673`); feed ratios (`report.rs:2800`);
  and the status to return to on `unretire` (`destructive/volume.rs:307`,
  `cartridge.rs:784,1018,1049`). r33 adds a consent fact to the list.
- **What it costs.** (a) Readers match text: `d.contains("\"by\":\"volume rewrite\"")`
  (`destructive/volume.rs:326`); across `src/` (tests included) 33 distinct action literals are read and 13 are named constants. A
  misspelt action is a fact silently absent. (b) "Nothing has touched this volume since" is
  spelt `action NOT IN ('catalog_rebuild', 'catalog_rebuild_unchanged', 'verify_quarantined')`
  (`rebuild.rs:2183`): every new event kind on a volume changes that rule without anyone
  deciding it. (c) Nothing prevents a mark being raised twice; r33 has to test for it.
  (d) Entity ids have no foreign key, and `snapshots`, `stage_sets`, `stage_slices` and `writes`
  reuse rowids after a delete; today's fact readers key on volumes, cartridges and drives, whose
  rows are never deleted, so this is latent, not live. (e) Several decisions order by
  `MAX(timestamp)`, not by id; a clock stepped back reorders them.
- **Fix.** One table for pending marks, `(volume_id, kind, raised_at, detail, settled_at,
  settled_by)` with a unique index on open marks, used by the unreadable seal, r33's conflict
  and SM-1's import; `events` keeps logging them. Leave the rest until touched. Stop adding
  state to `events`.
- **Severity:** fix this year; the marks table before production data if SM-1 or SM-4 is done,
  since r33 is being built on `events` this week. **Cost:** two days. **Owner's decision:** yes
  (it reverses r33 ruling 3, "no schema change").

### SM-7. Two facts an heir or a rebuilt catalog will want are in the catalog only
- **When a version was taken.** The on-tape `snapshots` table has no date (`ontape_catalog.rs:
  83-91`; Appendix A.4); the manifest's `created_at` is the tape's; `units.tsv` has the volume's
  `sealed_at`. `rebuild.rs:2797` inserts without `created_at`, so a rebuilt version is dated the
  day of the rebuild, and `snapshot list`, `report` (`report.rs:3232`) and `volume`'s
  oldest/newest (`cli/volume.rs:4834`) show that date. CONTEXT.md says a version "names content,
  not a moment"; the catalog still shows a moment, and after a rebuild it is the wrong one.
- **What a version left out.** `snapshot_left_out` (which patterns kept which files out, item
  252) is not referenced by `src/volume/` or `src/staging/`: it never reaches a tape. An heir
  cannot tell a whole folder from one archived with `*.iso` excluded.
- **Fix.** `created_at` in the on-tape `snapshots` row; the left-out rows as one more table of
  `catalog.db` and a count in the tenant's manifest block.
- **Severity:** fix this year (cheapest with SM-5, same pin move). **Cost:** a day each.
  **Owner's decision:** yes (on-tape bytes).

### SM-8. Every tape prints SQL against the live schema, for a kit made years later
- **Evidence.** RECOVERY.md's "The Heir Kit's catalogue" (`volume/layout.rs:1700-1771`) gives two
  `sqlite3` queries over `volumes`, `cartridge_volumes`, `cartridges`, `locations`, `writes`,
  `write_positions`, `stage_slices`, `stage_sets`, `snapshots`, `units`, with status values
  spelt out. **Followed (ran):** both run against a 2.5-era catalog and give the right rows. A
  test parses and runs them against today's schema (`layout.rs:5548`).
- **The gap.** The text is frozen on each tape; the kit's catalogue is whatever schema is live
  when the kit is made. A tape of 2026 read beside a kit of 2036 runs 2026's SQL on 2036's
  schema. A renamed column fails loudly (the text says so). A new status that means "copy", as
  `range` was added, does not fail: it gives a wrong list.
- **Fix.** Two views, say `heir_tapes` and `heir_holdings`, made by a migration and kept by
  every later one; the tape text says `SELECT * FROM heir_tapes`. One rule in the plan: no
  migration changes what those views return.
- **Severity:** fix this year (RECOVERY.md's pin is ruled not to move for 2.5.0).
  **Cost:** a day. **Owner's decision:** yes (schema and on-tape text).

### SM-9. Scale: sound to 10x, and at 100x the weight is the copies, not the queries
- **Ran** on a synthesized catalog: 201 units, 200,008 file rows, one version, one staging each,
  100,000 events: 85.7 MiB. Per file: `paths` 73 B + its unique index 83 B + full text 43 B (once
  per path); `file_versions` 66 B + `stage_files` 73 B + its index 15 B (per version, per
  staging). So about 200 B a path and 154 B a file a version. One million files in ten versions
  is about 1.7 GB; ten million is 17 GB, copied whole by the daily backup, kept N times, and
  carried whole in the Heir Kit.
- Times at that size: `status` 0.18 s, `catalog list` 0.26 s, `report copies` 0.19 s, `audit`
  2.8 s (8 statements a unit, pinned), `db fsck` 9 to 13 s, `db backup` under 8 s, the first open
  after the bulk load 4.7 s (`PRAGMA optimize`), `catalog search title` (matches every path)
  2.4 s against 0.10 s for a narrow term: the search reads every match before its `--limit`.
- **Judgement.** Nothing breaks at 10x. At 100x: `audit` is minutes, a broad search is minutes,
  and the backup and kit are the real cost. The 32-byte hash is stored twice a file (snapshot
  and file table). Not worth a change now; write the two figures (200 B, 154 B) into the guide.
- **Severity:** nice to have. **Cost:** hours. **Owner's decision:** no.

### SM-10. Smaller
- **Location is stored twice** (`cartridges.location_id`, `volumes.location_id`), kept equal by
  one mover (`location.rs`, ADR-0011) and checked by nothing; the kit's SQL reads the volume's.
  A check in SM-3's list, or drop the volume's column for a join.
- **`volume_movements` is written and never read** in production (`location.rs:224`,
  `binding.rs:1681`); `audit` reads the same fact from `events 'moved'`.
- **`write_positions.position` is TEXT** and is cast in about 35 places
  (`CAST(wp.position AS INTEGER)`); one missed cast sorts '10' before '9'. I found none missed.
- **sha256 has two forms**: 64 hex characters in `stage_slices`, `write_positions`,
  `readback_checkpoints`, `volumes`, `drills`; 32 raw bytes in `file_versions`, `stage_files`.
- **The on-tape `catalog.db`'s `user_version` is copied from the main catalog**
  (`ontape_catalog.rs:664`), so the first main migration turns every new tape's stamp to 2 with
  the on-tape shape unchanged. The shape is really held by `check_shape` and the recorded-tape
  tests, which is enough; the stamp will mislead. Give the on-tape file its own number.
- **Comments cite migrations that no longer exist** (026, 030, 032, 038, 014, 007, `001_initial.sql`:
  `coverage.rs:11,238`, `maintenance.rs:1028`, `location.rs:58,73`, `binding.rs:1619`, `rebuild.rs:2417`). A reader looks
  for files that are gone.
- **`db::open` migrates with no copy of its own**; the safety is `first-run.sh --upgrade`'s. A
  copy beside the catalog before the first pending migration is ten lines.
- **Policy lives in three stores**: `config.toml` `[defaults]`, `archive_sets`, the dotfile (and
  `units.copies_at_frozen`). The backup timer does not copy `config.toml` (its header says so),
  so the copy floor that guards a retire can come back as the built-in default.

## 4. What I would cut, simplify or stop doing

- **Stop putting state in `events`** (SM-6). Cost to keep: each new mark is a string protocol
  with its own doubling test and its own "nothing since" rule.
- **Stop treating the schema as frozen.** "No schema change" is now a design constraint on every
  fix (r31's fence, r33 ruling 3). It was meant to protect catalogs in the field; there are none.
- **The three-source stage set counter** (`meta`, table, directory names). A uuid ends it (SM-5).
- **Dead schema** (traced: no writer in `src/`): `write_positions.status` `writing`,
  `sacrificed`, `verified`; `snapshot_type` `differential`, `incremental` with
  `base_snapshot_id` and `superseded_at`; `tenants.status` `inactive`; verification `partial`,
  `skipped`, `failed_decrypt`, `read_errors_corrected/uncorrected`; `cartridges.first_use`;
  the table `volume_movements`. `sacrificed` belongs to the end-of-tape salvage that was
  rejected outright. Each is a value the heir with `sqlite3`, and the next maintainer, must
  wonder about. Drop them in migration 002.
- **`db fsck --repair` as a sample command** in the operator guide (SM-2).
- **`file_versions.sha256` beside `stage_files.sha256`**: keep, but know it is 64 of every 154
  bytes a file costs.

## 5. What I could not check, and what I would check next

- `catalog rebuild` was not run (it needs a drive); SM-7's date and the rebuild's inserts are
  from reading. r33's conflict mark was not on the branch when I read it (21daccfa), so SM-6
  speaks of its ruling, not its code.
- No real two-writer race was run beyond one held write lock. `db import` against a process
  that already has the old file open and no session lock (a timer's `status` or `audit`) is
  listed open in ADR-0019; I did not test whether that reader's `-wal` can land beside the new
  file. I would test that next: it is the one place I see where a correct import could still
  leave a damaged catalog.
- With the write lock held, `db backup` took 7.9 s: the copy is a read, but its `db_backup` event
  is a write and waited. Under a lock held longer than 5 s I expect the copy made and the
  command failing; not run.
- I did not read `src/db/export.rs`, `stats.rs`, `snapshot_left_out.rs`, `phase_timings.rs`, or
  the journals' writers beyond their timestamp formats; `policy/coverage.rs` past line 800 only
  in outline.
- Whether the check-then-insert of the escrow key and of `volume init`'s label run inside
  `BEGIN IMMEDIATE` (a race would need two operators); SM-4's indexes make the question moot.
- The 100x figures are extrapolated from one 200,000-file catalog, not measured.
