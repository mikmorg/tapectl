# The retire family and its floors: what may give up a copy, the consent each act asks, and the last-copy floor no flag passes

Status: Accepted, 2026-12-04. A gathering of ruled items; it decides nothing new.

Which commands give up a copy or a version, what consent each asks, the last-copy floor, how
that floor is read again at the commit, and the one shape the code holds them in were ruled in
ADR-0008, ADR-0011 and the amendments of ADR-0012, each amending the ones before. This record
gathers them into one current decision, so that a reader does not have to read them in order.
ADR-0012 is not edited, and where this record and an item differ, the item wins. Items
numbered below 36 are cited with the date of the amendment that numbers them; the unnumbered
amendments are cited by date and issue.

## Context

ADR-0008 tiered destructive consent and set a ceiling on `--force`. The review of
2026-09-13 found that `volume retire`, `cartridge retire` and `volume compact-finish` had
shipped the tiers inverted, prompting only at zero and letting `--force` through (ADR-0012
body, #147); `cartridge mark-erased` was found later to share it (2026-09-21 amendment, fact
correction of 2026-09-22, #289). The review of 2026-11-26 found the floor read only before the
prompt (A-2 with LC-1; item 323) and named R3, one module with one shape (items 319, 329).
R3 (#618) built it in `src/destructive/` (`src/destructive/mod.rs:1-19`), with item 331's two
changes of behaviour. ADR-0015 holds the counts the floor reads; ADR-0016 holds the cartridge
lifecycle and `cartridge erase`.

## Decision

**Consent has three tiers, and `--force` stops below the top one** (ADR-0008). Tier 1 is the
age of the evidence: shown wherever a destructive act consumes coverage, never a gate
(ADR-0004). Tier 2 is degraded but non-zero coverage: the facts are shown, a terminal asks,
and `--yes` or `--force` confirms in advance. Tier 3 is zero coverage: refused, and no flag
passes it. Without a terminal and without `--yes`, a Tier-2 question refuses at once and never
reads stdin (ADR-0008; `src/cli/consent.rs:65`, `:69`, `:101`). A Tier-3 check takes no
`force` argument and never calls `confirm`, so no caller can pass it by mistake
(`src/destructive/impacts.rs:146-160`, `:176`; `src/cli/consent.rs:12-18`). The ladder governs
acts that give something up; a precondition failure is not on it (2026-09-22 amendment, #286).
A Tier-3 message says why no flag exists in the retire family, where an operator expects one
(2026-09-22 amendment). A `--force` that passes the floor with a scarier prompt was rejected
(ADR-0012 body).

**The last-copy floor is Tier 3, defined by what the act removes** (ADR-0012 body). It fires
when the thing given up is now an eligible copy of a version and the last one; "last" is per
version, so v2 held only here is at zero even with v1 elsewhere (ADR-0012 body). Giving up a
quarantined, unsealed or already retired volume removes nothing and is not Tier 3 (ADR-0012
body; `src/destructive/impacts.rs:37-39`). The subject is wider than a copy: a volume sealed
but not yet confirmed holds bytes, and a write that reached the tape (`completed`, `range`,
`in_progress`, `interrupted`) counts, while the count left after it stays the copy count
(2026-09-18 amendment, #260; 2026-09-21 amendment, #276, #277; item 121;
`src/policy/coverage.rs:330`, `:390`, `:2519`). A version still spanning is at stake when the
volume alone holds one of its slices (items 127, 128; `src/policy/coverage.rs:2519-2566`,
`:2678`); since item 289 one unit lies across the end of every full tape, and item 321 keeps
that. A `reclaimable` or `purged` version is not counted for any floor (item 315). The floor's
escapes are commands: make another copy (`volume read-slices`, then `volume write`), give the
version up with `snapshot mark-reclaimable`, or, for a tape that does not read, let `volume
verify` quarantine it, after which giving it up is Tier 2 at most (ADR-0012 body; 2026-09-17
amendment, #234). Only a checksum mismatch proves the medium bad; a read or transport error
quarantines nothing (2026-09-17 amendment, correction #239; `src/store.rs:439-450`).

**The commands, each with its tiers.**

- `volume retire`: the floor, then Tier 2 when a unit is read as left with no copy or a version
  is left below its resolved policy, else no question (ADR-0012 body, #147;
  `src/destructive/volume.rs:89-103`; `src/cli/operations.rs:472`, `:497`, `:520`). Retiring
  the last live volume on a cartridge moves it to `pending_erase` (ADR-0011;
  `src/destructive/cartridge.rs:47-87`).
- `volume compact-finish`: two Tier-3 gates, every live slice held by another eligible volume
  (`sole_slices`) and the floor, then Tier 2 as `volume retire` (ADR-0012 body; items 288 over
  133; `src/destructive/compact.rs:61`, `:79`; `src/volume/write.rs:9207`, `:9248`). Under
  `volume compact` a consent refused at this step is a warning and exit 0; a Tier-3 refusal
  stays an error (item 33 of 2026-10-07; `src/cli/volume.rs:3980`).
- `cartridge retire`: the floor per volume, then Tier 2; it retires every volume on the
  cartridge in the same transaction, and a retired cartridge is never bound again (ADR-0011;
  `src/destructive/cartridge.rs:364-378`, `:409-482`).
- `cartridge mark-erased`: refused outright for a `retired_permanent` cartridge (ADR-0011;
  `src/destructive/cartridge.rs:525-540`); the floor per mounted volume, before any consent
  (2026-09-22 fact correction, #289); Tier 2 when the cartridge is not `pending_erase`
  (`src/destructive/cartridge.rs:634-642`). It marks the volumes `erased` and closes the mounts
  (ADR-0011; `src/destructive/cartridge.rs:145-229`).
- `volume unretire`: returns only a volume `volume retire` retired, to the status its retirement
  recorded, and a cartridge the retirement freed to `in_use`; refused once the cartridge is
  erased or marked erased, `available` or `retired_permanent`, or an erase was recorded after
  the retirement (items 316, 326, 327's readings; `src/destructive/volume.rs:277-431`).
  ADR-0011's lifecycle draws `pending_erase` to `in_use` for `volume init` alone; `volume
  unretire` writes that edge too (item 327's reading; `src/destructive/volume.rs:235-244`), and
  no item names ADR-0011 as amended by it.
- `cartridge unretire`: Tier 1, restoring the cartridge's and its volumes' prior statuses
  (ADR-0011; ADR-0012 body; `src/destructive/cartridge.rs:711-890`).
- `unit mark-tape-only`: Tier 3 when no version still in service has a copy on a tape that
  counts; the remedy is a tape write, not `snapshot create` (items 310, 315;
  `src/destructive/unit.rs:162-212`). Tier 2 for a copy or place shortfall against the
  tape-only floor, a dirty unit, and a newest version on no tape (items 43, 46, 47, 310; items
  15 and 34 of 2026-10-07; `src/cli/operations.rs:1479-1590`).
- `snapshot mark-reclaimable`: a failed precondition is Tier 2; releasing a version no current
  version supersedes passes only on `--force`, never `--yes` or a prompt (item 4 of 2026-09-29;
  `src/cli/operations.rs:1878-1922`).
- `snapshot purge`: only a `reclaimable` version; it removes the file list and keeps the row as
  `purged` (`src/destructive/snapshot.rs:425-499`).
- `snapshot delete`: refused, with no flag, when a write holds the version on tape or a session
  can still take it up; staged data needs `--force`, a precondition and not consent
  (`src/destructive/snapshot.rs:39-138`, `:155-156`, `:202`).
- `volume rewrite`'s retirement: the one command the floor is amended for. With every live
  slice copied elsewhere it is Tier 2 when a version is left below its policy; with a slice
  nowhere else it proceeds only after every staged slice is re-read, and on the source's label
  typed (`--only-copy-on-staging LABEL` unattended), which `--yes` and `--force` do not reach
  (item 106; item 290's D21; `src/cli/consent.rs:221`; `src/volume/rewrite.rs:1696-1708`).
- `cartridge erase` gives up nothing the catalog has not given up: a volume not `retired` or
  `erased` is refused, naming `volume retire` (item 51; `src/volume/erase.rs:20-25`). Before
  the typed label it lists each version on the tape with no other copy that counts now (items
  315, 316; `src/volume/erase.rs:1116-1140`).

**The floor is read again at the commit** (item 323, A-2 with LC-1). `volume retire`,
`cartridge retire`, `cartridge mark-erased` and `volume compact-finish` open an IMMEDIATE
transaction after the prompt and run the same floor inside it; a floor that moved refuses,
says the catalog changed since the question was answered, and changes nothing
(`src/destructive/commit.rs:70-104`; `src/destructive/compact.rs:145-155`). `volume rewrite`
reads again what the source alone holds and refuses a version the consent did not name (item
326's readings; `src/volume/rewrite.rs:1732-1768`). `unit mark-tape-only` reads its Tier 3
again inside an IMMEDIATE transaction (item 331; `src/destructive/unit.rs:453-461`). Tier-2
facts are read once, before the prompt (items 323, 331).

**Every write restates the status it read** (item 331). The retires, the unretires, `cartridge
mark-erased`, `record_cartridge_erased`, compaction's finish, `mark-tape-only`, `snapshot
mark-reclaimable` and `snapshot purge` write `… WHERE id = ? AND status = <read>` and refuse,
exit 2, when no row changed (item 331; `src/destructive/commit.rs:148-183`). The cartridge's
own release to `pending_erase` is written only over `in_use`, read in the same transaction
(`src/destructive/cartridge.rs:84`). `volume rewrite` retires its source only while it is still
eligible (`src/volume/rewrite.rs:1772-1784`). `cartridge erase`'s record step restates too, and
a mismatch there is a warning that the catalog was not updated, never a reversal of the erase
and never exit 2 (item 331's reading; item 33 of 2026-10-07;
`src/destructive/commit.rs:126-139`; `src/volume/erase.rs:1398-1415`, `:1302-1320`).

**Locks and transactions.** A command that changes a volume's status takes that volume's
session lock without waiting and refuses while a live session holds it, exit 75; a dry run
takes none (#461; `src/staging/lock.rs:234-243`; `src/destructive/volume.rs:55-63`). `volume
unretire` takes the retire family's lock (item 326; `src/destructive/volume.rs:182-191`), and
`cartridge unretire` takes the lock of each volume mounted on the cartridge, held through its
commit (item 339, DELTA-2; `src/destructive/cartridge.rs:753-767`). `cartridge erase` reads
again, under its locks, that each volume is still given up (item 339;
`src/volume/erase.rs:909-929`). The floor's re-reads run in IMMEDIATE transactions (item 323;
`src/db/busy.rs:146`), and so does `snapshot delete`, whose checks are read inside the
transaction that deletes (#613, A-5; `src/destructive/snapshot.rs:172`). `cartridge unretire`,
`snapshot purge`, `snapshot mark-reclaimable` and the erase's record step use a deferred
transaction, with the restated status as their guard (`src/destructive/cartridge.rs:854`;
`src/destructive/snapshot.rs:468`, `:565`; `src/volume/erase.rs:1463`). Each status change and
its audit row are one transaction (`src/destructive/volume.rs:110-156`;
`src/destructive/unit.rs:441-488`).

**Refusals under `--json` are one document** (item 212). A refusal carries its facts in the
error, and `main` prints one object, the payload's keys with `error` and `exit_code`
(`src/error.rs:340`, `:697`, `:908`). The retire family's payload names the volume, the affected
units, the units at risk, `consent: "refused"` and the reason (`src/destructive/json.rs:67-80`);
`last_copy_versions` is the one field that answers the Tier-3 question
(`src/destructive/json.rs:38-56`). An ordinary refusal exits 2 (`src/error.rs:14`).

**The shape** (items 329, 330, 331). Each command is a `plan` that reads the facts, takes the
locks and decides the tier, writing nothing, and an `apply` that commits; the CLI keeps every
print, the `--json` and the prompt (`src/destructive/mod.rs:11-19`). R3 changed behaviour only
in item 331's two commits, each asked first (items 329, 331). Compaction's finish, the
rewrite's retirement and the erase's record step live outside `src/cli/operations.rs` (item
331's corrections). R3 ships in 2.1.1 (item 333).

**`db import` is in ADR-0008's list and outside the family.** It replaces the whole catalog,
always behind Tier-2 consent (ADR-0008; `src/cli/operations.rs:2300-2305`, `:2493`). Its
guard against a concurrent writer is its lock set: the staging admission lock, every drive
lock and every volume and stage-set lock, held across the replace, refused while one is held
(item 326's reading; `src/cli/operations.rs:2482`, `:2583-2598`). Its closing line names
`catalog rebuild --from-volume` for a tape written after the backup (item 316;
`src/cli/operations.rs:2636-2651`). It has no rows and no transaction of its own, which is
why R3 left it in place (#618).

## Consequences

- An operator meets no flag at the last copy; the remedies are named in the refusal
  (`src/destructive/impacts.rs:390-440`).
- Two retirements of a unit's last two copies, run together, cannot both pass (item 323).
- A row changed by another command between the question and the write is never written over
  (item 331).

## Open, by the items

- No item names `volume unretire`'s tier; the code asks nothing (`src/cli/operations.rs:607`).
- No item after ADR-0008 tiers `snapshot delete`; the code's refusals take no flag and its
  `--force` is a precondition for staged data (`src/destructive/snapshot.rs:155-156`).
- `db import` leaves open, by item 327: a process that opened the catalog before the import;
  `stage create`'s admission, which waits; a contact past the drive lock after 60 s; writers
  that take no lock; a drive with no lockfile yet; a dry run.

## Items gathered

ADR-0004, ADR-0008, ADR-0011 as it bears on retirement. ADR-0012: the body (2026-09-14) and
its amendments of 2026-09-17 (#234, #239), 2026-09-18 (#260), 2026-09-21 (#276, #277, #289)
and 2026-09-22 (#286); item 4 of 2026-09-29; items 15, 33 and 34 of 2026-10-07; items 43, 46,
47, 51, 106, 121, 127, 128, 212, 288, 289, 290, 310, 315, 316, 319, 321, 323, 326, 327,
329, 330, 331 and 333. ADR-0008 is amended by the body (the tiers restored), by item 106 (the
rewrite's exception) and by item 310 (the escape from Tier 3 is a tape write, not `snapshot
create`). Superseded within ADR-0012 and read only through later items: the body's "a failed
verify quarantines the volume" (by the 2026-09-17 amendment, #234, #239), item 43's "cannot"
(read "not without consent" by item 47), item 127's floor of `current` versions only (by item
128), item 310's count of every version (by 315), item 133's refusal of a range (by 288), and
item 329's account of where the commands live (by 331).

## Where the code and the rulings differ (for the coordinator)

- **The floor's refusal says an unreadable block quarantines.** `src/destructive/impacts.rs:432-434`
  tells the operator that `volume verify` quarantines on "a checksum mismatch, or a block it
  cannot read where the layout says data lives". The 2026-09-17 correction (#239) removed that
  second clause: an unreadable block is `ContentUnreadable`, which quarantines nothing
  (`src/store.rs:445`). Corrected in `54d73d53`: the text now names what quarantines (a checksum
  mismatch, or a front index that disagrees with the seal, with itself or with where the data
  lies).
- **`cartridge retire` always asks.** ADR-0011 says: "When nothing loses coverage there is
  nothing to consent to and it asks for nothing." The code makes it Tier 2 every time
  (`src/destructive/cartridge.rs:371-378`). No item found amends ADR-0011's sentence.
- **`db import` is not in `src/destructive/`.** Item 329 names it among the commands R3 moves
  into one module, and item 330 lets that reading stand; the code keeps it at
  `src/cli/operations.rs:2327`. The reason is recorded on #618, not in an item.
- **A rewrite refused at the commit writes no new copy.** Item 326's reading says that for
  `volume rewrite` "the new copy stays written and the source is neither retired nor erased".
  The code reads the floor again at step 5, before the erase and before any new volume is
  written on that cartridge, and the refusal restores staging and abandons the rewrite
  (`src/volume/rewrite.rs:1619-1629`, `:1732-1768`).

Superseded texts: none; ADR-0012 items 4 of 2026-09-29, 15, 33 and 34 of 2026-10-07, and 43,
46, 47, 51, 106, 121, 127, 128, 212, 288, 289, 290, 310, 315, 316, 319, 321, 323, 326, 327,
329, 330, 331 and 333 remain the authority.
