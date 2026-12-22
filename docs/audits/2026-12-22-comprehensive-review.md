# Comprehensive review, 2026-12-22: design, schema, UX, defects, gaps, pragmatic use

The owner asked for "a comprehensive review of this project, including design, schema, UX, bugs,
gaps, pragmatic use". Seven independent reviewers each took one lens, read-only, on master
`e5d89f65` (2.4.0 plus review rounds 1 to 15), knowing what round 16 had already found and what
the open fix branches hold. Two verifiers then tried to refute the 30 claims that matter most.
The seven reports and the two verification records are beside this file, in
`2026-12-22-comprehensive-review/`, unedited but for one sentence about a host's ssh settings.

**Verification: 30 claims tested, 24 confirmed, 6 partly true, none refuted.** None was fixed on
a branch at the time. A claim below is marked **ran** (reproduced), **traced** (read in the code)
or **ruled** (the behaviour is a recorded decision, so it is a question, not a defect).

No drive was used. Tape states were made with `sqlite3` where a real command could not make
them; each such finding says so in its lens report.

## 1. Verdict

**The archive is sound; the way to production is not.**

- **The format is right and should not be reopened.** A tape, a key and stock tools are the
  archive. No existing tool gives a restore with stock tools, no database and no file names in
  the clear (Bareos/Bacula, Amanda, LTFS, restic and borg were compared; `pragmatic.md` §
  comparison).
- **The pipeline is sound.** The I/O reviewer found no way for bytes to reach staging or tape
  different from what the catalog records without a check catching it first, and no crash,
  signal or race that left a wrong catalog, a lost slice or a stuck lock. A 56-entry unit of
  awkward files round-tripped exactly through stock age and tar.
- **The cryptography is sound.** Tenant isolation held under stock age; no secret was found in
  any home, kit, backup, log or message.
- **The catalog is durable and honest**, careful about two processes at once.

**What is weak sits around that core, in five places:**

1. **The work has not converged, and the decisive test has not been run.** Four reviewers
   reached this separately. Section 2.
2. **Nobody is told, and custody is unchecked.** A failed timer, a drive alert during a write, a
   stale backup, a wrong key file and an escrow secret nobody saw all pass in silence. Section 3.
3. **The catalog accepts states the code cannot survive**, and a restored catalog does not know
   it was restored. Section 4.
4. **The surface is too large for one operator**: 127 commands, about twelve used in a year.
   Section 5.
5. **There is no plan for years 10 to 30**: one drive has written and read everything. Section 6.

## 2. Convergence, and the test that decides

**The review loop cannot end by its own rule** (ADR-0012 item 346: one clean round).

| Fact | Value |
|---|---|
| Confirmed findings, rounds 1 to 4 | 57, 32, 14, 14 |
| Round 16 | about 50, none a release blocker |
| Commits since 2026-12-13 | 695, +66,900 / −31,800 lines in `src tests scripts` |
| RESTORE.sh lines | 3,225 (11-19), 4,597 (v2.0.0), 5,190 (v2.4.0), 6,265 (master), 6,546 (r32-heir) |
| Commits moving the RESTORE.sh pin since 12-13 | 15 on master, 1 more on r32-heir |
| Last real-drive restore | 2026-11-24/25, the 2.0.0 candidate |
| Releases tagged since, installed on no host | 2.1.0 to 2.4.0 |

- Each review of a fix batch finds defects the fixes made. Today's: a re-run command printed by a
  fix of this evening drops `--location` and moves the tape just written (r31-a delta, F1).
- By one reviewer's count, about 22 of round 16's 55 findings were a false hint, message or
  document, not wrong behaviour. Round 16's RESTORE.sh findings all sit in conveniences
  (continue in place, repair in place, `--overwrite`, mode keeping) that the format's promise
  does not need.
- **The test that decides has never run on any release**: a restore on the real drive by someone
  who is not the author, from the paper in the envelope (#548), and a tape read in a second
  drive (#549). Post-quantum keys and every RESTORE.sh change since November have never met a
  real drive.

**Recommended:** finish the batch that is open, then stop by rule. A round is "clean" when it has
no finding of three classes: a false COMPLETE or a copy counted that is not there; a state with
no way out; a sound tape refused. After the open pin move, RESTORE.sh and File 1 change only for
a sound tape restored wrong, or for what the drill finds. Tag, install, run the drill.

## 3. Watching and custody

| Id | Finding | Evidence | Fix |
|---|---|---|---|
| IO-1 | A TapeAlert or uncorrected error raised during a write, verify or restore is journalled and announced nowhere; the exit code is unchanged. `status` and `drive status` show nothing. | traced | hours |
| G1 / P-4 | The ping exists and is not configured for home2. A warning (overdue verify or drill, stale kit) pings as success. `setup` writes timers, does not enable them, and says "already done" on a re-run. Item 250 ruled no built-in notification; it did not rule these. | ran | an hour of settings; hours for the wrapper |
| DA-3 | Nothing decrypts what staging encrypted. The same ciphertext goes on every copy. Only a restore would catch a silent encryption fault: not staging, the write, either confirm, `volume verify`, `RESTORE.sh --verify` or `audit`. The drill is the ruled answer. | traced | days; moves `pass_budget` |
| C-1 | Key rows are never compared with key files. Missing files: `stage create` exits 0 (the operator's keys still open the slice; with those gone too, only the escrow). A different key under the same name is noticed by nothing. | ran | a day |
| C-2 | `init` prints the escrow secret to stderr only and needs no terminal: `2>/dev/null` mints a permanent escrow nobody saw. `first-run.sh` stops before the mint, not after. | ran | hours; a prompt or flag |
| C-3 | `key rotate` or `tenant reassign` during a running `stage create` misses that set: it is sealed to the retired keys, exit 0. No lock stops the two. | ran twice | hours |
| C-4, C-6 | A failed kit refresh leaves a new catalog beside an old cover sheet, truncates in place first, syncs nothing. The cover sheet has no date. | ran | hours |
| P-3 | With the catalog lost from an intact home, the error offers `setup` and `init`, never `db import`. Followed, it makes an empty catalog. | ran | hours (in work) |
| IO-5 | `drive poll` exits 0 when a health page could not be read. | traced | an hour |

## 4. The catalog

| Id | Finding | Evidence | Fix |
|---|---|---|---|
| IO-2 | `stage create`'s last step is quadratic in the unit's file count for every unit but a home's first, and holds the write lock: 2,000 files 124 ms first, 3.4 s second; 4,000 files 213 ms first, 10.6 s later. Other commands exit 75 meanwhile. No test stages a second unit. | ran, re-measured | hours |
| SM-1 / DA-6 | `db import` leaves nothing in the catalog it installs. Its printed list of tapes returned to service is the only trace. Print-only is what was ruled (Q-IMP (a)). | ran | a ruling |
| SM-2 | `db fsck --repair` deletes rows with no question, names them by rowid and gives no rebuild hint. No tapectl command makes such an orphan; an imported file can hold one. The guide lists `--repair` as a sample. | ran (by hand) | hours; consent |
| SM-3 | `db fsck` checks SQLite, not the catalog: two open mounts of a cartridge, a sealed volume with no seal date, two operators and an emptied search index are all "clean". No real command path to these was found. | ran (by hand) | days |
| SM-4 | Thirteen invariants are held only in code; five were broken by defects of recent rounds; eight could be a constraint. The schema has not moved since v2.0.0. | traced | a migration |
| SM-7 | The date a version was taken is not on tape (a rebuilt version is dated the rebuild's day), nor is what a snapshot left out. | traced | on-tape bytes |
| IO-3 | A same-size edit in the same second as the recorded mtime is "unchanged" for ever, and `unit check-integrity` calls it bit rot. The catalog holds whole seconds. | ran | a day; a schema column and a generated value |
| IO-4 | When tar cannot open a file, the refusal says "a member is not the next entry"; tar's "Permission denied" is dropped, and the documented remedy fails the same way. | ran | hours |
| IO-10 | `db backup` writes a complete copy, then exits 75 when its event row cannot get the lock; the retry is refused as "exists". | ran | an hour |

## 5. The operator's tool

- **Size.** 22 top-level commands, 127 leaf commands, 118 distinct flags, about 140,000 words of
  operator documents, 67 defined terms with about 35 met before the first tape. About twelve
  commands cover a normal year.
- **U1 (ran).** A drive that is switched off is explained three wrong ways: "Set device_sg", a
  request for `--cartridge`, and a raw `os error 2`. `drive status` already says it in one line.
- **U2.** `status` is not yet the one page: an interrupted write is only a `next:` line, the
  backup's age and the weekly audit's verdict are not in the text. Partly from hand-made rows.
- **U3 (ran).** `audit --action-plan` prints two fixes for one missing copy; followed, two
  cartridges.
- **FR-1 (traced).** `first-run.sh` step 13 offers the first label as the default on a second-copy
  run; Enter writes nothing and records tape 1 at the offsite place. The handoff passes the label.
- **FR-2.** The escrow secret is printed and the script goes straight on.
- **P-10 (ran).** `setup --home X` writes systemd units and a backup directory outside X.
- **No "what do I do today" page**; the recovery is told three times with different step numbers.
- **Kept:** the consent tiers (a last-copy refusal cannot be reached by `--yes` or `--force`),
  the typed label at an erase, the session logs, `setup`'s resumability. Documents name no
  command that does not exist (about 380 lines checked).

## 6. Proof and the long term

- **Every copy and every proof share one drive, one host and one author.** After a house fire the
  surviving tape must be read by a drive that never has (G2, #549).
- **The acceptance drill has no written pass criteria** (G3).
- **CI does not run** the gate, the lifecycle suite, the upgrade harness or the Ubuntu 26.04 leg;
  `release.yml` runs no test and does not wait for CI. Home2's build line lacks `--locked`
  (low risk: `Cargo.lock` is committed).
- **The Heir Kit's static binary has no provenance** beyond a checksum made by the same job (G5).
- **A volume that is not in a drive has no reader** but hand steps: a recovery firm's dump, a
  warehouse deposit (DA-5, G7, P-7; three reviewers).
- **File 1's last resort is wrong (ran):** "When no envelope reads" says the guide gives no way.
  On the recorded 2.2.0 tape the front index, a key, `age` and `tar` restored all 30 files of
  three units with matching sha256. The front index gives position, kind, length and sha256
  only; grouping comes from each unit's `.tapectl-unit.toml` in its first slice. A member larger
  than a slice was not tested.
- **File 1's "same uuid and version is the same content"** is false after an old catalog is
  imported and work goes on, and stays false after the fixes in work.
- **No plan for years 10 to 30:** LTO-6 is read only by LTO-6 and LTO-7 drives; no runbook for a
  dead drive or a new generation; no calendar for re-testing the kit (DA-7, G10, P-9).
- **The threat model leaves out the development machine's standing access to production** (G4)
  and still names the v2 format and `dar`.
- **Real hours (home2's records):** a full LTO-6 is about 24 h for two copies, 4.5 to 5 h a
  verify, about 15 h for an heir's whole-tape restore. The yearly drill is overnight.

## 7. Ruled choices the reviewers would reopen

| Ruling | What the reviewer says | This review's view |
|---|---|---|
| Item 346, one clean round | cannot be met at this size | reopen: section 2 |
| Item 250, no notification | silence is the likeliest failure over decades | configure the ping that exists; keep the ruling |
| ADR-0004, evidence never a gate (`mark-tape-only` accepts unverified copies) | count a full readback for the tape-only floors only | every documented flow passes `--full-confirm`; decide with the tape-only checklist |
| Item 251, second drive deferred | right for the install, wrong as a standing deferral | read one tape in a second drive before the first tape-only unit |
| Items 339, 341, surface cuts after the drill | a removal is cheapest before production | keep the order; decide the list right after the drill |
| Q-REB2, marks in `events`, no schema change | one typed table for pending marks | right for 2.5.0; revisit in the first migration |

## 8. What to do, in order

**A. Now, in 2.5.0, with the batch that is open** (small, no flag, JSON key or exit code):
the lost-catalog message (P-3, in work); one "no drive answers" message (U1); one fix per act in
the action plan (U3); tar's own line in the refusal (IO-4); the quadratic step (IO-2); a line at
the end of a command whose sweep found an alert (IO-1, exit code unchanged); step 13's default
label and a pause after the secret (FR-1, FR-2); `--locked` in the handoff's build line; the ping
settings and the drill's pass criteria in `docs/handoff.md` (G1, G3). File 1's two corrections,
if the owner agrees, inside the open pin move.

**B. Then stop:** merge, one full suite, the mhvtl gate, one bounded pass under the three-class
rule, tag 2.5.0, install on home2, run the drill (#548) with a second person, and read one tape
in a second drive (#549).

**C. Between the drill and the first tape-only unit**, as one decided bundle while every tape is
still a test article: the first schema migration (cheap constraints, a marks table, the import
mark, sub-second mtimes), `db fsck` for the catalog's own invariants, a key check, a decrypt
check at staging or in verify, the on-tape additions if wanted (snapshot date, what was left
out, an id minted at staging), the surface cuts, a reader for a dumped volume.

**D. A one-page checklist, "before the first tape-only unit"**: the drill passed on the tagged
release's tapes; a second drive read one; an off-host backup with keys restored once; timers on
with a ping; the kit sealed and dated; originals kept until then.

**Stop polishing:** RESTORE.sh, File 0, File 1 and RECOVERY.md beyond the rule above; refusal
texts and exit codes for states only `sqlite3` makes; releases nobody installs; the volume of
operator documents.

## 9. Not checked

Anything on a drive or mhvtl; home2 itself; a full staging disk; a real medium error; the
interactive prompts; `first-run.sh` end to end; a release build's constant for IO-2; the fix
branches beyond their commit lists; whether the static build is reproducible.
