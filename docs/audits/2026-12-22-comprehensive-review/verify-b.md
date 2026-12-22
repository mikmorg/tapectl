# Review 17, verifier batch 2: SM-1, SM-2, SM-3, SM-4, SM-7, SM-10, IO-1, IO-2, IO-3, IO-4, IO-5, IO-10

Tree read: `.claude/worktrees/review16` (master e5d89f65). Branch tips read with git only: r31-a
0bda4517, r33-rebuild 21daccfa, r32-heir c609768d. Binary run:
`/scratch/tapectl-d343/review17/tapectl` (`2.4.0 (v2.4.0-936-g5989c3fc-dirty)`; 5989c3fc is on
r31-a, so it carries WP-12 and the other r31-a fixes, and none of r33-rebuild's). Every run was
`env HOME=<dir>/fakehome XDG_CONFIG_HOME=<dir>/fakehome/.config tapectl --home <dir>/<h>`, homes made
with `init`, never `setup`. No drive, no cargo, no docker, no sudo. "ran" = I ran it. "traced" = read
in code. "by hand" = a state put in with `sqlite3` in a throwaway home.

Known-ness was checked for every item against `review16/*.md`, `r31`-`r34` rulings,
`r31b-delta2.md`, `adr-369-draft.md`, ADR-0012, issues 762 and 662 (fetched, grepped), and a diff of
the three branches over the files each finding names.

## Summary

| # | Finding | Verdict | Known / ruled / fixed | Real command path reaches it | True severity (mine) |
|---|---|---|---|---|---|
| 1 | SM-1 import leaves no row | CONFIRMED (ran on master-line binary; traced on r33-rebuild) | The print-only shape is what Q-IMP (a) ruled (r32-rulings.md:70-73, ADR-369 draft). Not fixed on any branch | yes: `db backup`, later changes, `db import` | medium; a ruling to revisit, not a defect against the ruling |
| 2 | SM-2 `fsck --repair` asks nothing | CONFIRMED on consent, output and the guide's sample. PARTLY on "then 0 copies": the orphan already shows 0 copies before the repair | Not known. Item 249 and item 357 (Q83) rule other things about it; no ruling on consent | the orphan: no tapectl command makes one. `db import` of a file that holds one is accepted (ran) | low to medium; the guide line is a five-minute fix |
| 3 | SM-3 fsck checks SQLite only | CONFIRMED for the three states and the full-text index. `catalog stats` crash NOT reproduced from the listed states; it needs a non-integer `snapshots.total_size` | Not known, no ruling | none of the states I tested is reachable by a real command | low; the FTS check is cheap and worth having |
| 4 | SM-4 one escrow identity | PARTLY. The readers are `LIMIT 1` with no order (true). "Count then insert" is inside one `BEGIN IMMEDIATE`, and the alias is UNIQUE: two rows cannot arise by real commands (ran a two-process race) | The transaction is review 15 #38 (B6-1), already on master | no | low; defence in depth only |
| 5 | SM-7 taken-date not on tape | CONFIRMED (traced) | Not known, no ruling. Review 16 WP-12's verdict notes `snapshots.created_at` can be untrue of the bytes | yes: any `catalog rebuild` | low to medium; on-tape bytes, the owner's call |
| 6 | SM-10 config.toml; `volume_movements` | CONFIRMED both (ran; traced) | config.toml is documented as by design (keys-and-recovery.md:306-312, 354-357; the backup wrapper's header line 27). `volume_movements` not known | yes | low, both |
| 7 | IO-1 a TapeAlert during a command | CONFIRMED (traced only) | Not known. ADR-0013 and ADR-0012 items 29 and 347 Q23 rule "journal it, readers read the journal"; nothing rules that the command stays silent | yes, on a real drive; not run | medium to high: the one I would fix first |
| 8 | IO-2 quadratic finalize | CONFIRMED (ran, two sizes, a control, a lock probe). The planner's own plan NOT VERIFIED (no STAT4 sqlite3 here) | Not known. No test sees it | yes: the second unit of any home | medium to high; hours to fix |
| 9 | IO-3 same-second edit | CONFIRMED (ran). PARTLY on the cost: no golden pin holds an mtime value | Root noted as a "Detail" in review 16's WP-12 verdict (verdict-v4.md:302-303); not ruled. WP-12 on r31-a does not touch it (the binary I ran has WP-12) | yes | low likelihood; the "decide before the fresh start" point is fair |
| 10 | IO-4 unreadable file | CONFIRMED (ran, remedy followed) | Not known | yes, as uid 1000 | medium: nothing lost, but the operator is sent the wrong way |
| 11 | IO-5 poll exits 0 with 0x2E unread | CONFIRMED (traced only) | Not known, no ruling | needs a drive that fails one page; not run | low to medium |
| 12 | IO-10 backup exits 75 after a full copy | CONFIRMED (ran) | Not known | yes | low to medium; made common by IO-2 |

None is fixed on r31-a, r33-rebuild or r32-heir.

## 1. SM-1: `db import` leaves no event or row in the catalog it installs

**Verdict: CONFIRMED.**

- Ran (home `h`): `db backup bk/b1.db` (events then: 4 `created`, 1 `db_backup`); `location add
  shelf1`; `--yes db import bk/b1.db` (exit 0, three lines printed). The installed catalog:
  `SELECT … FROM events` gives the four `created` rows of `init` and nothing else; `meta` is empty;
  `locations` has 0 rows; `logs/` is empty (no session log either). `status` and `audit` after it:
  `audit: clean`, no word of an import. The only trace is the file
  `tapectl-replaced-<stamp>.db` beside the catalog, which no code reads
  (`git grep tapectl-replaced` outside `maintenance.rs`: one help line).
- Traced, r33-rebuild (21daccfa): `src/db/maintenance.rs` has one `log_event`, at :1357, the
  `db_fsck_repair` one. `git diff e5d89f65..r33-rebuild -- src/cli/db.rs` adds
  `returned_to_service` to the consent facts, the closing lines and the JSON, all printed.
  `returned_to_service` occurs in no file of audit, status or `destructive/`.
- So no command can know afterwards: `audit`, `status`, `volume retire`, `cartridge erase` read
  the catalog, and the catalog holds nothing.
- **r33's rebuild-conflict mark** (r33-rulings.md rulings 3 to 6). It is ruled, not yet on the
  branch (no such code at 21daccfa). It will cover: a tape whose file list for a version DIFFERs or
  is UNKNOWN against the catalog's, and a unit a rebuild refuses. It is an `events` row, read beside
  `seal_unreadable_pending`, shown by `audit` (advisory, exit 1) and as a Tier-2 fact through
  `retire_impacts`; settled by a later SAME rebuild or by giving the volume up. It does NOT cover:
  an import at all; the volumes an import returned to service; "this catalog is older than the one
  it replaced"; and by ruling 6 nothing shows in `status` or `report copies`.
- **Known / ruled:** the behaviour is the ruling. Q-IMP (a) (r32-rulings.md:70-73, ADR-369 draft)
  asked for the list before and after, as consent facts and closing lines. The reviewer argues the
  ruling is not enough. That is a question for the owner, not a defect against the ruling.
- **Real path:** yes, the documented recovery (`db import`), and `first-run.sh`'s rollback.
- **Severity:** medium. Review 16 CP-2 showed the harm is real (a retired tape counts again, a
  last-copy retire drops to Tier 2). The import now says so once; after that nothing does.

## 2. SM-2: `db fsck --repair` deletes copy records with no consent

**Verdict: CONFIRMED** for: no consent in any tier, rows named by rowid, no rebuild hint, the guide's
sample. **PARTLY** for "after it `report copies` shows 0 copies": that is already so before the repair.

- State (home `h2`): unit `y` snapshotted and staged by real commands; a sealed volume V1, its
  cartridge, mount, a `completed` write and one position put in **by hand**. `report copies`: `y: 1
  copy, 1 location [V1]`. Then by hand `DELETE FROM snapshots WHERE id = 1` (the sqlite3 shell has
  foreign keys off).
- Ran: `db fsck` → `issues=3`, exit 1. `db fsck --repair </dev/null`, no `--yes`, no terminal →
  `repaired=6`, exit 1, nothing asked:
  `deleted writes rowid 1`, `deleted file_versions (snapshot_id, path_id)=(1, 1)` and `(1, 2)`,
  `deleted stage_sets rowid 1`, `deleted write_positions rowid 1`, `deleted stage_slices rowid 1`.
  No unit, no volume, no `catalog rebuild --from-volume`. V1 stays `sealed` with no write.
- Consent, traced: `src/cli/db.rs:211-218` calls `db_fsck(conn, *repair, dry_run)` directly; the only
  `consent::confirm` in that file is `db import`'s (:410). `--dry-run` does preview (ran). The one
  refusal is a failed integrity check (`maintenance.rs:800-826`).
- **The part that is overstated.** With the orphan in place and before any repair, `report copies`
  already says `y: 0 copies` and `audit` already says `never archived` (ran, after importing a file
  holding the orphan). The copy is lost to the reports by the missing snapshot row, not by the
  repair. What the repair removes is the way back by hand: before it, re-inserting one row restores
  everything; after it, only `catalog rebuild --from-volume` does.
- **Can a real sequence leave such an orphan?** Not by tapectl's own writes: every connection sets
  `foreign_keys=ON` (`src/db/mod.rs:216`), the deletes in `destructive/snapshot.rs:340-353` go
  children first in one transaction, and a crash rolls a transaction back whole. Three ways remain:
  (a) a hand edit; (b) `db import` of a file that holds one: it checks `integrity_check` only
  (ran: imported, exit 0; the guide says so at operator-guide.md:4188, "It validates no foreign
  keys of its own, so run `db fsck`"); (c) a future table-rebuilding migration, whose refusal text
  is `run tapectl db fsck --repair to remove the orphaned rows` (`src/error.rs:414-417`). Today
  there is one migration, the baseline, so (c) cannot happen yet. So an operator meets the offer in
  the guide, in `--help`, and one day in that error.
- **The guide:** `docs/operator-guide.md:4137` lists `tapectl db fsck --repair` in the sample block
  under "Database Operations", between `db backup /backup` and `db stats`. Confirmed.
- **ADR:** item 249 (#530): `--repair` refuses on a failed integrity check. Item 357 (Q83): the event
  counts cascades. ADR-0008 and ADR-0019 do not mention fsck. No ruling on consent for it.
- **Severity:** low to medium. Rare, and the catalog is already wrong when it is offered. But it is
  the one deleting command with no question, and its sample line in the guide invites it.

## 3. SM-3: `db fsck` checks SQLite, not the catalog

**Verdict: CONFIRMED** for the three states and the full-text index. **`catalog stats` crash: NOT
reproduced from the states the report lists.**

- Traced: `db_fsck` (`maintenance.rs:780-860`) runs `PRAGMA integrity_check` and
  `pragma_foreign_key_check`, nothing else.
- Ran (home `h3`, all **by hand** with `PRAGMA foreign_keys=ON`; the schema took each insert):

  | State | `db fsck` |
  |---|---|
  | two open mounts of cartridge 1 (V1 and V2, both `unmounted_at IS NULL`) | `integrity=ok, issues=0`, exit 0 |
  | V3 `sealed`, no `sealed_at`, no uuid, capacity -5 | clean, exit 0 (`volume list`: `V3 sealed ok LTO-6 -5 B`) |
  | two operator tenants and two active escrow keys | clean, exit 0 (`key list` shows two ESCROW rows) |

- `catalog stats`: with those, plus `sealed_at='yesterday'`, `ended_after=-9`, `num_slices=99`,
  position `'not-a-number'` and `slice_number=-3`, it printed normally, exit 0. It fails only when
  `snapshots.total_size` holds a REAL (I set 1.5): `database error: Invalid column type Real at
  index: 1, name: COALESCE(SUM(total_size), 0)` (`src/cli/catalog.rs:1396-1400`). That state is not
  in the report's list; the reviewer's hand-built catalog must have held one. fsck calls it clean too.
- Full-text index: by hand `INSERT INTO paths_fts(paths_fts) VALUES('delete-all')`. `db fsck` →
  clean, exit 0. `catalog search f` → `no files matching "f"`, exit 0, while `catalog list y` shows
  `f`. FTS5's own check (`VALUES('integrity-check', 1)`) fails at once (`database disk image is
  malformed`); `PRAGMA integrity_check` says `ok`. No `'rebuild'` or `integrity-check` anywhere in
  `src/`.
- **Real paths:**
  - two open mounts: none found. `src/volume/binding.rs:1611-1615` closes the others before a bind.
  - negative capacity: none. `volume import NEG1 --generation LTO-6 --capacity=-5G` is refused
    (ran). A `sealed` row with no `sealed_at`: none found; `volume import` makes `active` (ran).
  - two operators: only `init` inserts an operator. Two escrow keys: see item 4, no.
  - emptied full-text index: none. The index is kept by triggers on `paths`, in the same
    transaction as the row. Hand edit or file damage only.
- **Known:** no. No ruling says fsck is meant to stop at SQLite's checks.
- **Severity:** low. The finding is "the checker is narrow", which is true, and none of its example
  states has a way in. The FTS check plus `'rebuild'` is the piece worth doing: a wrong "no files
  matching" is silent.

## 4. SM-4: "exactly one escrow identity", and the invariant table

**Verdict: PARTLY.** The readers are as described. A second escrow row cannot arise by real commands.

- Traced: `escrow_key_exists` is a COUNT (`src/db/queries.rs:294-301`); `escrow_public_key` reads
  `… WHERE is_escrow = 1 AND is_active = 1 LIMIT 1` with no ORDER (:307-315). True.
- But the check and the insert are one `BEGIN IMMEDIATE` transaction:
  `adopt_escrow_recipient` (`src/cli/key.rs:1032-1041`, "Review 15 #38 (B6-1): one transaction, as
  `create_escrow_recipient`"). And the alias is always `<operator>-escrow` (:1066), under
  `encryption_keys.alias … UNIQUE`: the schema refuses a second one even without the transaction.
- Ran: home `h4` made with `init --no-escrow`; two `key import --escrow` with different keys started
  together. One: `escrow recipient "op-escrow" registered`, exit 0. The other: `error: an escrow
  recipient is already registered …`, exit 2. One escrow row. A third try later: refused.
- The reviewer listed this race as unchecked (section 5 of the report); it is closed.
- **Three other rows spot-checked, all accurate:**
  - "one open mount per cartridge, held by binding.rs:1611-1615": true (`src/volume/binding.rs`);
    the schema has `UNIQUE(volume_id)` only, no index on open mounts per cartridge.
  - "one operator tenant, `get_operator_tenant` `LIMIT 1` (queries.rs:95)": true (:91-95), and
    `is_operator` has no constraint (baseline :54). Accepted two by hand (item 3).
  - "booleans are 0 or 1: newer columns CHECK it, the named seven do not": true. `continues`,
    `with_staged`, `ok` have `CHECK(… IN (0, 1))` (baseline :271, :579, :706); `is_operator` :54,
    `is_active` :69, `is_escrow` :72, `encrypt` :96/:126, `encrypted` :239, `has_manifest` :391,
    `write_verified` :477 have none.
- **Severity:** low. Constraints would be defence in depth, and cheap now; nothing is broken.

## 5. SM-7: a version's taken-date is not on tape; `snapshot_left_out` never reaches a tape

**Verdict: CONFIRMED (traced; `catalog rebuild` needs a drive and was not run).**

- The on-tape `snapshots` table: `id, unit_id, version, snapshot_type, source_path, total_size,
  file_count` (`src/db/ontape_catalog.rs:83-91`; `volume-format-v3.md` Appendix A.4). No date.
  On-tape `stage_sets` has no date either.
- The rebuild's insert (`src/volume/rebuild.rs:2796-2809`) names no `created_at`, so the column's
  default `datetime('now')` dates the version at the rebuild. `report age` reads that column
  (`src/cli/report.rs:3232`), as does `snapshot list`.
- **What date information a tape carries, exactly:**
  - File 0: `created_at`, the volume's (`volume-format-v3.md` :107).
  - each envelope's `MANIFEST.toml`: `[manifest] created_at`, when that envelope was built at the
    write (§1.9, :514). The `[[units]]` block has name, uuid, `snapshot_version`, `stage_set_id`,
    sizes, hashes: no time.
  - the seal: `sealed_at` (:965). `index/units.tsv`: the holding volume's `sealed_at` (:349).
  - each file's mtime: in the tar header (tar's own precision) and in `catalog.db`
    `file_versions.mtime_ns` (whole seconds, see item 9).
  - So for "when was v3 taken" a tape gives an upper bound only (the write), and the files' own
    mtimes. Not the snapshot time, not the staging time.
- `snapshot_left_out`: no reference in `src/volume/` or `src/db/ontape_catalog.rs`; the spec lists it
  among main-catalog tables only (:1680). It never reaches a tape. One slip in the report: it IS
  read in `src/staging/mod.rs` (:1195, :1868-1880), but only to print notices at `stage create`.
- **Known:** no ruling. CONTEXT.md:168 says a version "names content, not a moment". Review 16's
  WP-12 verdict already showed `snapshots.created_at` can be untrue of the bytes
  (verdict-v4.md:283).
- **Severity:** low to medium. An heir is not blocked; a rebuilt catalog shows a wrong date with no
  mark that it is the rebuild's. Fixing it changes generated on-tape bytes: the owner's decision.

## 6. SM-10 (two items)

**Verdict: CONFIRMED, both.**

- **config.toml.** Ran: `db backup bk2` wrote one file, `tapectl-<stamp>.db`. `db backup bk3
  --include-keys` wrote that and `<stamp>.keys/` with the five key files. No `config.toml` either
  way. `[defaults] min_copies` and `min_locations` live in `config.toml` (the home's own shows
  them). **Known and documented as intended:** `docs/keys-and-recovery.md:306-312` (a table with a
  `config.toml` column: "no" for both forms, the timer and the kit) and :354-357; the timer
  wrapper's header, `contrib/systemd/tapectl-scheduled-backup.sh:27` ("NOT config.toml … keep it in
  the same place you keep the keys"). The consequence the reviewer draws (a rebuilt home gets the
  built-in floors) is true, and `init` keeps a `config.toml` it finds.
- **`volume_movements`.** Traced: written at `src/location.rs:224` and `src/volume/binding.rs:1681`.
  Every other reference is in a `mod tests` (`binding.rs` after :2480, `cli/location.rs` after
  :695) or a comment. `db export` dumps it with every table; nothing judges or shows it.
- **Severity:** low, both. The first is a documented choice; the second is dead weight.

## 7. IO-1: a TapeAlert or uncorrected error raised during a write, verify or restore

**Verdict: CONFIRMED by trace. Nothing here was run on a drive.**

- **Where the post-command sweep's result goes** (`src/tape/contact_runner.rs:138-156`,
  `contact_runner/sweep.rs:60-290`):
  - RECORDED: one `log_page_journal` row per page, raw and decoded, against the contact
    (`log_pages::record_sweep`); one `health_logs` row with the counters, `tape_alerts` and the
    uncorrected totals among them (`health::record`); the drive attached to the contact.
  - ANNOUNCED: nothing. `collect_health_best_effort` returns only `Swept::{Taken, Unattributed,
    Unpaired}`; its `warn!` lines are about a drive with no backend or a failed insert. The runner
    then calls `after_sweep(&r, contact_id)` and returns `r` unchanged (:154-156). The write's
    `after_sweep` prints only the feed-ratio warning (`src/volume/write.rs:1525-1551`). No file
    under `src/volume/` contains "TapeAlert" or `tape_alert` (grep: 20 files have it, none there).
  - EXIT CODE: the command's own; the sweep cannot change it.
- **What later commands show from it:**
  - `audit`: yes. `tape_alert` finding (`src/cli/audit.rs:454-456, 2573`;
    `src/policy/tape_alerts.rs`), a WARNING, exit 1, until a passed full verify starts after the
    sighting (or a recorded cleaning, for flags 20 and 21). The weekly wrapper treats exit 1 as
    "warnings only (advisory — not a failure)" and pings success
    (`contrib/systemd/tapectl-scheduled-audit.sh:71-74`; timer `Mon 09:00`).
  - `report health`: yes, every sighting (`src/cli/report.rs`, `alert_sightings`).
  - the next `volume write`'s pre-flight and `cartridge info`: medium-class flags of that same
    cartridge, plus the chip's flags and page 0x17 (`src/tape/wear.rs` header). A drive-class flag
    seen on another cartridge is not shown.
  - `status`: nothing (no reference to alerts or health in `src/cli/status.rs`).
  - `drive status`: nothing; it reads no journal ("Nothing is written: no contact, no journal
    row", and no log page; `src/cli/drive.rs:880-905`).
  - `drive poll` (daily, 06:30): judges only its own sweep (`src/tape/poll.rs:393-396`, verdict at
    :213-219). It does not look at sightings journalled since the last poll.
- **What the ADRs intended:** ADR-0013 "Two hazards": each page read once per contact, journalled,
  "every consumer reads the journal rather than the drive"; its 2026-09-23 amendments: every contact
  sweeps, and "If 0x2E proves to be read-to-clear, a restore now consumes the TapeAlert flags.
  Nothing is lost, because they are journalled". ADR-0012 2026-10-07 item 29: the poll `/fail`s on a
  raised flag, "a read-to-clear page read by a poll is not lost: the journal holds it". Item 347
  Q23: flags sorted by class in `audit`. ADR-0012 line 870: read-to-clear "stays unanswered".
  So "record, and let readers read" is ruled. That the command itself says nothing, and that the
  poll ignores sightings other contacts journalled, is ruled nowhere: it is a gap, not an intent.
  The rulings' own premise (the flags may be gone after the first read) is what makes the gap matter.
- **Not verified:** whether the HP drive clears 0x2E on read. The silence of the write does not
  depend on it; whether the next poll still sees the flag does.
- **Severity:** medium to high. The evidence is kept, so nothing is lost for a later diagnosis. But
  the only prompt alarm (the poll) can miss it, the weekly one calls it advisory, and the operator at
  the terminal sees a clean write. One stderr line after the sweep is hours of work.

## 8. IO-2: `stage create`'s finalize is quadratic for a unit the statistics have not seen

**Verdict: CONFIRMED (shape, cause by control, and the held write lock). The bundled planner's own
plan: NOT VERIFIED.**

- Ran, debug binary, files of 1.5 KB (10 bytes for `ug`, `uh`, `ui`), `finalize` from each session log:

  | Home | Unit | Files | `paths` rows at the finalize / `sqlite_stat1` for `paths` | Finalize |
  |---|---|---|---|---|
  | `hs` | ua, first | 2,000 | 2,012 / gathered at this command's open (`2011 2011 1`) | 124 ms |
  | `hs` | ub, second | 2,000 | 4,024 / `2011 2011 1` (stale) | 3.4 s |
  | `hs` | uc, third | 4,000 | 8,046 / `2011 2011 1` (stale) | 10.6 s |
  | `hf` fresh | fc, first | 4,000 | 4,022 / gathered at this command's open (`4021 4021 1`) | 213 ms |
  | `hc1` = copy of `hs`, `sqlite_stat4` rows for `paths` deleted by hand | ud | 4,000 | 12,068 / `2011 2011 1` | 388 ms |
  | `hs`, after a re-analysis (below) | ug, registered after it | 2,000 | 33,105 / `31094 6219 1` | 2.7 s |
  | `hs` | uh | 4,000 | 37,128 / the same | 10.5 s |
  | `hs` | ui | 4,000 | 41,150 / the same | 10.4 s |

  Twice the files, about three times the time (3.4 → 10.6 s; 2.7 → 10.4 s); the reviewer's 6,000
  gave 23.8 s. The time follows the unit's own file count, not the table's size (ub at 4 k rows
  and ug at 33 k rows take the same). That is the shape of one N-by-N loop.
- **Cause, by control:** same catalog, same kind of unit, only the `paths` histogram removed: 388 ms
  against 10.6 s. `backfill_checksums` does not read `paths`, so the slow statement is one of the
  two in `stage_files::insert` (`src/db/stage_files.rs:91-112`).
- **EXPLAIN QUERY PLAN.** The system `sqlite3` (3.46.1) is built without STAT4 and ignores the
  histogram. On a copy of `hs`'s catalog it gives the good plan for both statements:
  `SCAN t` / `SEARCH p USING COVERING INDEX sqlite_autoindex_paths_1 (unit_id=? AND path=?)` /
  `SEARCH lp … LEFT-JOIN`, and for the first statement `CORRELATED SCALAR SUBQUERY … SEARCH p USING
  COVERING INDEX … (unit_id=? AND path=?)`. I could not ask the bundled SQLite (STAT4 on; it made
  the `sqlite_stat4` table) for its plan: no cargo, and no STAT4 `sqlite3` of this project's on the
  machine. So which statement, and its exact bad plan, is inferred, not seen.
- **What gathers the statistics and when.** `PRAGMA optimize=0x10002` at every `db::open`
  (`src/db/mod.rs:44`, :183-203), best effort, busy timeout 0. Nothing else: no `ANALYZE` in
  production code. Ran: `paths` was analysed at the open of the first `stage create` (2,011 rows).
  It was NOT re-analysed at 4,024, 8,046 or 21,073 rows (10.5 times); it WAS at the first open after
  31,094 rows (15.5 times): `sqlite_stat1` became `31094 6219 1`. So SQLite re-analyses after roughly
  tenfold growth. And that does not cure it: unit `ug`, registered after that re-analysis, took
  2.7 s again. The histogram never holds a unit that does not exist yet, so every new unit after the
  first meets it.
- **The write lock.** Traced: the finalize is one `busy::immediate_tx` (`src/staging/mod.rs`
  :1557-1603). Ran: during `ui`'s finalize, `location add lockprobe` → `error: database error:
  database is locked`, exit 75 after 5.09 s; `status` answered in 1.0 s.
- **Would the tests see it?** No. `tests/catalog_budget.rs` builds its catalog with INSERTs and
  budgets `audit`, `collection status` and reports; it never runs `stage create`.
  `tests/performance.rs` `perf_many_files_single_unit` stages the first unit of a fresh home (the
  fast case) under a 10-minute ceiling. The in-module pin `backfill_checksums_searches_the_indexes`
  (`src/staging/mod.rs:7127`) covers the backfill statement only. `tests/pass_budget.rs` counts
  hash passes.
- **Debug build:** `Cargo.toml` raises the opt level in dev for the crypto crates only, so this
  binary's SQLite is unoptimized C. A release build will be several times faster with the same
  curve; I could not measure one.
- **Known:** no. The house already has the fix's shape: `INDEXED BY idx_stage_files_path` in
  `src/db/files.rs:298`, pinned by a test.
- **Severity:** medium to high. No data is harmed. Every new unit pays it, it grows with the
  square, and it blocks every other writer while it runs. Hours to fix.

## 9. IO-3: a same-size edit in the same second is "unchanged", and `check-integrity` says BITROT

**Verdict: CONFIRMED (ran). PARTLY on what a fix costs.**

- Ran (home `h`, the r31-a binary, so with WP-12):
  ```
  printf AAAA > y/f; touch -d '2026-12-01 10:00:00.100' y/f
  snapshot create y   -> snapshot created: y v1 (2 files, 166 B)
  stage create y      -> staged: y (1 slice …)
  printf BBBB > y/f; touch -d '2026-12-01 10:00:00.900' y/f     (stat: …00.900000000, 4 bytes)
  snapshot create y   -> unit "y" is unchanged since v1; no snapshot created   exit 0
  unit info y --dirty -> unit "y": clean                                       exit 0
  unit check-integrity y -> BITROT: 1   f — BITROT                             exit 1
  ```
  The catalog row: `f | 4 | 1796119200000000000`, whole seconds times 10^9.
- Traced: `mtime_ns_from_secs(meta.mtime())` at `src/staging/mod.rs:3431-3434`,
  `collection/fingerprint.rs:207`, `staging/validate.rs:371`, `cli/unit.rs:1025-1030`. BITROT here
  is item 208's rule ("BITROT only when [the mtime] did not [move]") meeting a one-second clock.
- **What the tape holds.** The tar header: tar's own mtime, with its fraction (pax; the writer
  deletes only atime and ctime, `src/tar/writer.rs:30`; review 16 saw `14:43:51.315` in a staged
  header; I did not decrypt a slice myself). The operator envelope's `catalog.db`:
  `file_versions.mtime_ns` copied from the catalog (`src/db/ontape_catalog.rs:321`), so whole
  seconds in a column the tape's own text calls "Unix time in nanoseconds". The file table
  (`tables/*.tsv`) has no mtime.
- **Does a fix move a golden pin?** I find none that would. `tests/on_tape_golden.rs` pins texts
  (File 0, MANIFEST, front index, seal, file table, id map, File 1, RECOVERY.md) and RESTORE.sh by
  hash; `catalog.db`'s rows are in no pin, and the pinned sentence about `mtime_ns` stays true. What
  does change is a generated on-tape value (item 201's question, the owner's), and every catalog
  or tape already recorded at whole seconds would need a compare rule: the two recorded tapes hold
  such rows, and r33 ruling 1 makes equal `mtime_ns` part of "SAME".
- **WP-12 (r31-a 961b2773):** does not touch it. It makes a moved mtime DIRTY on a first stage, by
  the same whole-second compare. Review 16's own verdict says so: "Neither fix sees an edit inside
  the same whole second as the recorded mtime: the walk records seconds" (verdict-v4.md:302-303).
  So the root is **known as a detail**, never ruled, and the BITROT consequence is new.
- **Real path:** yes, real commands only. It needs a same-size rewrite that lands in the recorded
  second and no later write.
- **Severity:** low by likelihood. The harm when it happens is real (new content never archived,
  and called damage). The reviewer's timing point holds: it is cheapest to decide before home2's
  first catalog exists.

## 10. IO-4: tar cannot open a file; the refusal names the wrong thing

**Verdict: CONFIRMED (ran as uid 1000; the remedy followed).**

- Ran (home `h`): unit `u` with `a1 a2 a3`, `mode000` (chmod 000) and a 4 MB `zbig`.
  `snapshot create u` → `snapshot created: u v1 (6 files, 3.8 MiB)`, no word of the file.
  `stage create u` → exit 2:
  `error: unit "u" is not staged: the tar stream is refused at byte 11264, "zbig": a member is not
  the next entry of the list: the member is `f` "./zbig"; the list's next entry is `f` "mode000". …
  nothing was staged.` "Permission denied" appears nowhere in the output.
  `tar_create_reports`: `failed | (no exit code) | /usr/bin/tar: ./mode000: Cannot open: Permission
  denied`. So tar's line is kept in the catalog and not shown.
- Traced: `stream_refused` (`src/staging/mod.rs:1806-1828`) leaves out tar's stderr when tar died
  of SIGPIPE (#591).
- The remedy: `docs/troubleshooting.md:1263`, for "a member is not the next entry of the list":
  "a file changed or appeared under tar: stage again once the source is quiet, or from a snapshot".
  Followed: the second `stage create u` gave the identical error. The file has no row for an
  unreadable file (grep).
- **Known:** no. Review 16's WP-13 test used "one unreadable file" to make a stage fail, and did not
  remark on the message.
- **Severity:** medium. Nothing is lost and nothing wrong is staged. But a home run as an ordinary
  user will hold such a file one day, the unit then never stages, and both the message and the
  manual point at the wrong cause. Hours to fix.

## 11. IO-5: `drive poll` exits 0 when the TapeAlert page could not be read

**Verdict: CONFIRMED by trace. Not run (no drive, and the fake source is test-only).**

- `exit_code` (`src/cli/drive.rs:556-583`): an error only for `unrecorded` rows or `pages_read ==
  0`; otherwise 1 when `drive_reported_problem()`, else 0.
- With 0x2E unread: `raised_alerts` is empty (`src/tape/poll.rs:393-396`, `.unwrap_or_default()`),
  `tape_alerts` is `None`, and `drive_reported_problem()` is `tape_alerts.unwrap_or(0) > 0 || … ||
  uncorrected.unwrap_or(0) > 0` (:215-219): false. The same `unwrap_or(0)` makes an unread 0x02 or
  0x03 count as zero uncorrected errors.
- The CLI prints `TapeAlert: page 0x2E was not read` (`drive.rs:660`) and exits 0. The wrapper on 0:
  `drive poll: recorded; the drive reported nothing` and a success ping
  (`contrib/systemd/tapectl-scheduled-drive-poll.sh:57-60`). Its header's contract: "0 = reading
  recorded, the drive reported nothing".
- **Known / ruled:** no. Item 29 rules what a raised flag does, not an unread page.
- **Severity:** low to medium. A monitor that is green while blind; it needs one page to fail while
  another reads (a second drive model, or a tool change as in #619). An exit code moves: the
  owner's decision.

## 12. IO-10: `db backup` writes a whole copy, exits 75, and the rerun is refused

**Verdict: CONFIRMED (ran).**

- Ran (home `h`): a Python process held `BEGIN IMMEDIATE` for 12 s. `db backup bk/held.db` →
  `error: database error: database is locked`, exit 75, after 5.1 s. `bk/held.db`: 557,056 bytes,
  mode 0600, `PRAGMA integrity_check` → `ok`. Again, lock gone: `error: db backup refuses:
  …/held.db exists: name another file (a backup never overwrites one), or a directory …`, exit 2.
  No `db_backup` event was written.
- Traced: the event is written after the copy with `?` (`src/cli/db.rs:106-131`, item 250). The
  comment at `src/db/maintenance.rs:318-322` promises a failed copy removes its file so a rerun is
  not refused; this failure comes after that scope.
- The timer's wrapper removes its file on 75 (`tapectl-scheduled-backup.sh:104-110`), so the timer
  loses a good backup for that day and does not get stuck. By hand, the operator is told a good
  backup failed and then cannot repeat the command with the same name.
- **Known:** no. Not changed on r33-rebuild (its `cli/db.rs` diff touches `import` only).
- **Severity:** low to medium on its own; IO-2 makes a long write lock an everyday thing.

## Tripped over (one line each, not verified further)

- A catalog put back by `db import` has no `db_backup` event for the backup it came from (the event
  is written after the copy), so "newest backup" reads as none or older after every import (ran:
  events held only `init`'s four rows).
- The schema review's line that `snapshot_left_out` is "not referenced by `src/staging/`" is wrong in
  the letter (`staging/mod.rs:1195` reads it to print notices); its point stands.
- `db import` accepts a file that fails `foreign_key_check` (ran). The guide says to run `db fsck`
  after; the command's own closing lines do not.

## How this was run

- Read-only outside my one directory (`…/scratchpad/verify17b`). Largest use: 199 MB. No
  `setup`. The device paths in every config were the commented template; no `/dev/nst*` or
  `/dev/sg*` was named.
- By hand (`sqlite3`): the sealed volume, mount and write in `h2`; the bad states and the emptied
  full-text index in `h3`; the deleted histogram rows in `hc1`; one deleted snapshot row. Each is
  marked above. Everything else used real commands.
- One measuring script was cut short by a shell glob error; I let its background `stage create`
  finish, checked no process of mine was left, and ran it again under bash.
