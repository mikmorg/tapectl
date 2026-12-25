# Review 18, verifier B (2026-12-25)

Tree: `.claude/worktrees/review16` at `738756e6`. Program: review17's build (`746f7fd1`); review18's was not there.
From that build to the head `git diff` leaves alone the code behind my runs (audit, location, config, consent, setup, crypto,
`destructive/snapshot.rs`, release, signal, health); I read the head's own text of the parts of `rebuild.rs` and `maintenance.rs` I cite.
Throwaway homes only, both fake variables set. Tapes are sqlite3 rows (sealed volumes, `completed` writes, `written`
positions, `current` snapshots). No drive. **ran** = I ran it; **traced** = read through the callers.
Known-ness checked against: the 2026-12-22 review and its folder, the item 369 and 370 drafts, ADR-0012, the 2.5.0 notes,
issues 762, 662, 554, 549, 548, 444.

**Totals: 21 points. 18 CONFIRMED, 3 PARTLY (K7, F5, F10), none refuted. None is in a blocking class.**
Eight of the proposed fixes are incomplete or need a correction: F7, F4, K5, K4, UX-4, UX-2, UX-8, F10.
Nearest to a blocker: UX-4 and K4 (class 2), since no command replaces an escrow identity. They do not meet it: the way out is
a new home before anything is written, and home2 uses `first-run.sh`, which waits for `written`. F8 is not class 1: the copy exists.

| Finding | Verdict | How | Ruled or filed? | Blocks? | The fix |
|---|---|---|---|---|---|
| UX-2 one cartridge per unit after a lost tape | CONFIRMED | ran; `&&` traced | no (U3 was the staged case) | no | right; must allow for staging space and several source tapes |
| UX-4 setup scrolls the secret away | CONFIRMED | ran: 48, 41, 37 rows | principle ruled (370 Q3), setup not | no | incomplete: `init` and `key generate --escrow` print the same way |
| UX-5 location rename breaks `copies_at` | CONFIRMED | ran | reminder ruled (357 Q82, 155) | no | right; applies to home2 too |
| UX-8 Ctrl-C at a question | CONFIRMED | ran; erase traced | no | no | right in aim; say which of two fixes |
| K2 home2-prep names v2.4.0 | CONFIRMED | traced | no | no, but before the tag | right; two more stale lines |
| K4 setup does not wait for the paper | CONFIRMED | ran | C-2 filed; rest new | no | use the mark, not a fixed sentence; avoid asking twice |
| K5 nothing reads tape data with the static program | CONFIRMED | traced | G8, PROOF-E (#762) | no | half: CI part good but not under no-AVX; drill part needs three commands |
| K7 imported key's lost file | PARTLY | ran | the limit is in item 370 | no | right |
| K8 key copy not flushed or read back | CONFIRMED | traced | C-4 is the kit half | no | right |
| DES-2 no recorded 2.5.0 tape, no range | CONFIRMED | traced | no plan or issue found | no | right; do it after the drill if bytes may move |
| DES-3 envelopes never opened | CONFIRMED | traced; hashes ran | no | no | right |
| F1 drill criteria contradict | CONFIRMED | ran (kit sheet), traced | Q3/Q4 ordered criteria, not this wording | no | right |
| F4 five years of silence pings success | CONFIRMED | ran | the exit-1 ping is ruled and documented | no | **incomplete: it only ever fails; it must also ping success on 0** (systemd part ran) |
| F5 no plan for a missing drive | PARTLY | web + grep | DA-7 filed; 251 ruled | no | right; "likeliest" is judgement |
| F7 copies 3 and 4 | CONFIRMED | ran; release traced | no | no | **incomplete: copy 3 needs `--keep-staging` too** |
| F8 "offsite" while in the drive | CONFIRMED | traced | no | no | right |
| F10 rounds not converging | PARTLY | recounted from git | the stop rule is 370 Q1 | n/a | the rule is sound; the stated cause is only half the cause |
| T-2 bare input/output error | CONFIRMED (never-written tape NOT VERIFIED) | traced | refusals ruled, wording not | no | right |
| T-3 top folder keeps the wrong date | CONFIRMED | traced; tar's remarks ran | short of 369 Q-CON | no | right, but also moves the `--no-file-check` verdict |
| bugs-io F3 snapshot delete during a stage | CONFIRMED | ran | no | no | right |
| IO-6 counters above 2^30 | CONFIRMED | ran (`sg_logs --in`), traced | unfiled, as claimed | no | right; must saturate, not `as i64` |

## UX-2. CONFIRMED
- **Ran.** Four units, two tapes, staging released, `volume retire L6-0002`. `audit --action-plan` gave four lines
  `volume read-slices uN --from L6-0001 --version 1 && volume write <OTHER-LABEL> --init --full-confirm --move-to …`, each
  "for" one unit. `status` gives the first with "(3 more under-copied: u2, u3, u4)". With the unit still staged the plan is
  one line for all four, so only the released case is wrong.
- **Ran.** With L6-0002 quarantined and a failed full verify, `audit` and `status` do not name it. `volume list` does.
- **Traced.** `additional_copy_action` (`src/cli/audit.rs`) joins each unit's steps with `&&`, so no two units collapse. The
  last-copy refusal (`destructive/impacts.rs:422`) already prints the right shape.
- **Overstated.** The guide's page runs `audit --action-plan` to see what is short and then uses `stage for-location`; whoever
  reads the page is led right. Only the person who trusts the plan is not.
- **Fix.** Right. Two gaps: "every read-slices, then one write" needs staging room for a whole tape, and the units may lie on
  more than one surviving tape. By the guide `stage for-location PLACE --volume NEW` handles both
  (not run: it wants a drive), so name it first when a place is short.

## UX-4. CONFIRMED
- **Ran** in an 80x24 terminal: from the fingerprint's heading to "The first place [home]:" is 48 rows at 80 columns, 41 at
  100, 37 at 120. The secret starts 52 rows up. Same figures as the report.
- **Fix, incomplete.** `init` prints the same 1,971-character key and its next steps after the secret. Shorten it there too,
  or put the block that holds the secret last.

## UX-5. CONFIRMED
- **Ran** every step. After the rename `config check` says "valid", exit 0; audit has one `policy_unresolvable` per unit;
  `config set defaults.copies_at.nowhere 1` passes. After `location add home`: "no copy at required location home" for all.
- **Overstated.** While the units are staged the plan asks for ONE more tape, not one for each unit; one each comes only with
  UX-2. The message also says "or fix the name".
- **Worse than said (traced).** Renaming back works at first, but not after the printed remedy: `location add home` takes the name,
  and rename then refuses ("already exists"). There is no `location remove`. The way out is to edit `copies_at`.
- **Wider than said.** `first-run.sh` step 10 writes `copies_at` too, so home2 is affected, and its config is in
  `/srv/archive_meta/tapectl/home`, not `~/.tapectl` as the fix line says.
- **Fix.** Right. `config check` already reads the catalog for archive sets, so comparing names is a small addition.

## UX-8. CONFIRMED
- **Ran** (`unit remove`): Ctrl-C, then Enter: "aborted, not confirmed", exit 2. Ctrl-C, then `y`: removed, exit 0.
- **Traced.** `confirm_with` and `confirm_typed_with` never look at the signal, and `erase.rs` has no `signal::` call.
- **Fix.** The small one: refuse after the read when a signal came (still needs Enter). To end at once, the handler must know
  a question is open; exiting there skips clean-up, and `cartridge erase` asks inside a drive contact. Take the small one.

## K2. CONFIRMED
- `contrib/hosts/home2-prep.sh:253-254`. No test reads it. The handoff has v2.5.0 checked out before this script runs.
- Also stale: its next lines (`--to 6`, `--from 7 --to 12`) differ from the handoff's `--mint-escrow --to 12` and skip moving
  the old state aside; `home2.profile:24` says "first install is 2.4.0". Best fix: "go on with docs/handoff.md, step 3".

## K4. CONFIRMED
- **Ran.** Minted, Ctrl-C and Enter at the next question, ran again: "already done: the escrow identity is registered", nothing
  more. Line 2 of setup is the "Ctrl-C between steps is safe" text.
- **Fix.** A sentence at "already done" would show on every later run for ever; use `first-run.sh`'s mark, cleared at
  `written`. If `init` itself asks, `first-run.sh` must stop asking, or the owner is asked twice.

## K5. CONFIRMED
- **Traced.** `ci.yml` and `release.yml` run `--version` and one `init` with it. The handoff proves `init` on home2 as well. In
  `docs/runs` the only static release build that wrote or read a tape is 2.0.0's candidate; later records name the static
  build for clippy and the `init` proof only.
- **Fix, two corrections.** (1) `cargo test --release --target …musl` on the recorded tapes is a good check of the optimised
  build and the C decoders, but it runs on a CPU with AVX, so it does not extend the no-AVX proof; run that test program
  under the same emulator, or say so. (2) Drill (e): `restore unit` needs a catalog that knows the tape, so on a clean
  machine it is `init`, `catalog rebuild --from-volume --key`, then `restore unit --key`. The page must give all three.

## K7. PARTLY
- **Ran.** Imported pair, private file moved away: no `key_files` line. A minted key: warned.
- **Overstated.** Item 370 already says it: "a missing private half is named only where the catalog recorded that this home
  wrote it". What is new is that runbook C's own steps lead there with the file present. The fix is right and small.

## K8. CONFIRMED
- **Traced.** `copy_dir_all` (`src/db/maintenance.rs:1976`) is a plain copy: no sync, no compare. `check` covers the database
  only. The kit's `catalog.db.age` is truncated in place (`escrow_kit.rs`, `File::create(out_path)`). No page tells the
  operator to unmount before pulling the stick. Fix right.

## DES-2. CONFIRMED
- **Traced.** Two fixtures only; no 2.5.0 plan in the drafts, the handoffs or the issues. Both READMEs say no short seal.
- **"Writer and reader can move together" holds.** The schema test wants full equality for four tables only (`file_versions`,
  `stage_files`, `stage_ids`, `snapshot_left_out`). For the other six it asks only that each on-tape column exists in the catalog,
  so one could be dropped, or another catalog column added, with the test green.
- **Overstated a little.** The texts of a range block and a short seal are pinned in `on_tape_golden.rs`. What is missing is real bytes of a range and of the new facts.
- **Not verified:** that a small `capacity_override` gives a planned range on mhvtl.

## DES-3. CONFIRMED
- **Traced.** `materialize_envelope_streaming_inner` hashes and returns; the only production caller of `open_envelope` is
  `rebuild.rs:1983`. **Ran:** in recorded-2.2.0 files 4 and 8, 5 and 9, 6 and 7 have equal sha256.
- **Softened by** the drill and any heir-path restore, where RESTORE.sh must open an envelope. The data is not at risk.
- Fix right. It may move the `pass_budget` write pin, so expect that question.

## F1. CONFIRMED
- **Ran.** My kit's COVER.txt names only `--list` and `--restore … --all`; no `--info`, `--verify`, `--find-envelope`.
- **Traced.** (a) "you do not help" and "any step that needed you" fails; (c), (d) and (h) name steps the sheet does not.
- Fix right: a silent part, then a part the operator reads out. The owner decides, since the criteria are his.

## F4. CONFIRMED
- **Ran.** All dates five years back: 0 violations, 7 warnings, exit 1. `status` text has no backup line; the JSON says
  `age_days: 1826`.
- **Overstated.** With the pings on, a backup that stops is caught by its own check. The silent ones are the overdue verify and
  drill, a stale kit, and the drive warnings. The handoff and the checklist both say "a warning pings as success".
- **The fix is half there. Ran:** a transient user unit with `SuccessExitStatus=1` and `ExecStopPost=` saw `EXIT_STATUS=1`,
  `SERVICE_RESULT=success`. But a check that is only ever sent `/fail` never turns
  green again: the line must ping success on 0, `/fail` on 1 and nothing on 75. A separate check is right.

## F5. PARTLY
- Facts hold: LTO-6 reads only in LTO-6 and LTO-7 drives, and LTO-10 reads no older generation (vendor and reseller pages).
  No page covers a dead drive or when to leave LTO-6 (`troubleshooting.md:2100` only shows how to move a version).
- "The likeliest way to lose the archive" is judgement. Known: DA-7 filed, item 251 ruled that a second drive does not gate.
- Fix right, and cheap as a page. Buying a drive is the owner's.

## F7. CONFIRMED
- **Ran.** Two copies: "2 < 4". `stage create u1`: "no unstaged snapshot". `min_copies 4`: "2 < 8". `copies_at` 2 and 2: "2 < 8"
  and "needs 4 at each".
- **Traced.** `release_if_covered` releases at the floor, so a third write at floor 2 releases.
- **The fix as written fails at copy 3:** it puts `--keep-staging` on copy 2 only. Copies 2 AND 3 both need it (copy 4 may
  release). On home2, step 13 writes copy 2 and releases, so there it is `stage create UNIT --version N` first.
- Another way, ran: `mark-tape-only --yes` first makes the floor 4, keeps the staging, and the plan names both missing
  copies. Not for the page: UX-3 says the mark has no way back.

## F8. CONFIRMED
- `handoff.md:293` writes copy 2 with `--location offsite`; no line of the page carries it anywhere, and audit is clean at
  once. The copy exists, so this is not class 1. Minutes to fix; do it with F1.

## F10. PARTLY: the counts are right, the cause is half right
- **Recounted from git:** v2.4.0 to head 1,153 commits, `src` +88,000 / −45,204, 15 days. Since 12-22: 258 commits (252
  without merges), +24,052 / −12,756. RESTORE.sh with its `mod.rs`: 4,606, 5,199, 6,686. Six v2 tags before 2.5.0.
- **From the records:** 57, 32, 14, 14 (ADR-0012 items 347, 352 to 354). Round 15's REPORT: 190 confirmed, 57 merged, no high,
  about 30 medium. The table leaves out rounds 5 to 14, for which ADR-0012 gives no totals.
- **The rounds are not one series.** Round 1 had 5 finders, round 15 had 32 areas. A rising count there says little.
- **"Each round's fixes are the next round's findings" is only partly so.** Item 370 says most of the sweep's ten false
  COMPLETEs were older than the item; the two-stagings refusal dates from 1.1.0; this round's T-1, UX-2 and F3 are in v2.0.0
  or v2.4.0. Old defects are still being found by new METHODS, at class 1. So "severity fell" holds for reading, not for
  fault injection.
- **What follows.** The rule (no reading round before the drill; block only on what an upgrade cannot repair) is sound, with
  two conditions: keep the fault sweep and the recorded tapes running, and let "data destroyed" cover user files outside the
  archive (T-1), which rule 2's text does.

## T-2. CONFIRMED, one of its cases not verified
- **Traced.** `rebuild.rs:1063` and `:1166` pass the bare error; `read_small_bytes` uses its "front index" word for an oversized
  file only. The comment at `:1153` claims an unreadable File 3 is refused by name. It is not. `read_recovery_slices` passes a
  tape error on a slice up with `?`, with no slice named.
- **Not verified:** the cartridge that was never written, and the exact words printed (they need a drive or a stand-in).
- Fix right.

## T-3. CONFIRMED
- **Traced.** `cut_says_only_the_cut` accepts two lines only; anything else withholds the root. **Ran** GNU tar 1.35: a file
  dated 2040 or 1950 makes tar print a time-stamp remark on a run that is otherwise clean.
- It needs a damaged slice filled from another tape as well. A restoring computer whose clock is behind is the ordinary
  case. It is said, not silent. Fix right; match both remarks in full. The same
  function feeds `tar_failed_uncut`, which decides `--no-file-check`: such a restore would go from INCOMPLETE to restored
  there too. I think that is right, but it is a change of verdict and needs its own test.

## bugs-io F3. CONFIRMED
- **Ran**, with a tar wrapper that sleeps: delete answered "deleted (was: created)", exit 0, even without `--force`; the stage
  then ended "database error: Query returned no rows", exit 2. The next `snapshot create` and `stage create` worked.
- **Traced.** `delete_checks` counts only `staged` sets; `remove.rs:211` asks `stage_live`. Fix right: a dead stage's set
  stays deletable. Put it in the same transaction and before `--force`.

## IO-6. CONFIRMED, and unfiled as claimed
- **Ran:** `sg_logs --in` on hand-built page 0x03: 2^30 prints bare, 2^30+1 prints `1073741825 [1 GB]`.
- **Traced:** `extract_counter` (`health.rs:636`) parses the whole rest of the line, so that value is dropped and stays 0.
- No harm on the HP LTO-6 (parameter 5 counts data sets there). It matters with the second drive of #549. In the fix, a
  counter of 2^64-1 does not fit `i64`: saturate it.

## What I could not check
Anything on a drive; the four T-2 messages as printed; DES-2's small range; the release build. My scratch folder held the
kit for a minute and passed 200 MB (425 MB); removed since.
