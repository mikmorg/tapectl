# Comprehensive review, 2026-12-25: the 2.5.0 candidate

The owner asked for "another full comprehensive review of project". Seven independent reviewers each took one lens, read-only, on
the 2.5.0 candidate (48664dac with the owner's two rulings of that morning), and formed their own view before they read the
earlier reports. Two verifiers then tried to refute 32 points. The seven reports and the two verification records are beside this
file, in `2026-12-25-comprehensive-review/`, unedited.

**Verification: 32 points tested, 29 confirmed, 3 partly true, none refuted.** The verifiers corrected about a dozen of the
proposed fixes. The coordinator read the code of the four blockers and of the setup and import findings as well.

No drive was used. The programs that were run were built at 746f7fd1; what changed after it was read. States that need a drive were
made with `sqlite3`, or with a stand-in, and each finding says so.

## 1. Verdict

**The archive is sound. Four things tapectl says or does around it are not, and they block 2.5.0. What decides now is the drill.**

- **The tape and the heir's path hold.** 112 single faults on the recorded 2.2.0 tape gave no false COMPLETE from RESTORE.sh, and 80
  gave no success over a gap from tapectl. Both recorded tapes restore whole, by script and by hand with stock tools. Runbooks
  C, D and F worked as written.
- **The way to tape holds.** 74 awkward entries came back exactly under all four compressions with the real age and GNU tar, but
  for one socket the program had named. The new decrypt check proves what it claims.
- **The catalog holds.** No crash or two-process run left it wrong, and no way was found past the last-copy floor where tapectl
  knows of the doubt.
- **The keys hold.** 16 of 16 key and slice pairs opened, or did not, as they should.
- **Not proven:** nobody but the author has restored a tape, every real read used one drive, and no post-quantum tape and no
  RESTORE.sh later than 2.0.0's has met a real drive.

## 2. What blocks 2.5.0 (the three classes of ADR-0012 item 370)

| Id | Finding | Class | Since |
|---|---|---|---|
| CAT-2 (`schema.md` C-2) | `db import` counts a warehouse deposit again that was removed since the backup, and says nothing. `audit`'s shortfall disappears and `unit mark-tape-only` stops asking. | 1 | the deposit half of a fault fixed for tapes a day earlier |
| IO-1 (`bugs-io.md` F1) | `unit remove` prints commands that delete staged slices which may be the only copy, without saying so. | 2 | 2.5.0 |
| RST-1 (`restore.md` T-1) | `restore unit` and `restore volume --overwrite` write through hard links: a safety copy made with `cp -al` is changed too, exit 0. Not where the file carries attributes or an ACL. RESTORE.sh is right. | 2 | 2.0.0 |
| UX-1 (`ux.md`) | With the newest version only in staging, `audit` says "clean"; with the source folder gone it says the copies on tape are all there is. The verifier puts it just outside the classes; the coordinator treats it as class 1. | 1 | 2.0.0 |

## 3. Before the tag, or with the blockers

| Id | Finding | Fix |
|---|---|---|
| K1 | `first-run.sh --from 8` or later goes on without a word past an escrow secret nobody confirmed writing down. | ask at every start |
| K2 | `contrib/hosts/home2-prep.sh` ends by telling the owner to check out v2.4.0. | name no version |
| K3 | `--key` given the secret itself prints it, logs it (readable by the ops group), and `status` shows it again. | refuse unread, unechoed |
| CAT-1 | `unit remove` costs paths times catalog rows, holding the write lock: 1,000 paths beside 80,000 files took 89 s, 0.15 s with lookups. | index inside the transaction |
| IO-2 | A symbolic link changed after the snapshot is archived without a word: two copies of one version can differ. | refuse as DIRTY |
| DES-1 | After an import, `audit` says only "settle it"; a version made then can reuse a number a later tape holds. | "rebuild first" |
| IO-3 | `snapshot delete` removes a version while it is being staged. | `unit remove`'s own check |
| UX-8 | After Ctrl-C at a question, a `y` still acts. | refuse the answer |
| GAP-1 | The drill's criteria contradict each other: "the paper alone", then commands the paper does not name. | two lists |
| GAP-8, K6, UX-7, GAP-7 | Documents: carry copy 2 offsite; copy the keys off the host; `setup` does not start timers; how copies 3 and 4 are made. | text |

## 4. After the tag, in no tape's way

- **UX-2:** a lost tape gives one new cartridge per unit in the action plan, by a command one drive cannot run. `stage for-location`
  is right and is not named.
- **UX-3:** a tape-only unit cannot be made active again. The sentence that says so goes in now; the command is the owner's.
- **UX-4, K4:** `setup` shows the escrow secret, scrolls it away and does not wait. `first-run.sh`, which home2 uses, waits.
- **UX-5:** `location rename` breaks the `copies_at` that setup writes; its printed remedy then stops the way back.
- **DES-3:** nothing opens an envelope after it is encrypted; both copies on a tape are the same bytes. No data at risk.
- **K5:** no test reads tape data with the static program of the Heir Kit.
- **DES-2:** the recorded tapes stop at 2.2.0, and none ends inside a unit as a full tape does.
- **K7, K8, T-2, T-3, IO-6, C-3, C-4:** small; each is in its report.
- **H-1, only if RESTORE.sh moves again:** with a unit over three tapes, started on the first, the prompt sends the heir back to that
  tape and does not name the third. Never a false COMPLETE. A sentence in runbook B until then.

## 5. The long term

- **A missing drive** is, in the reviewer's judgement, the likeliest way to lose the archive. No page covers a dead drive or a move
  to a newer generation.
- **Silence reads as health.** With every date moved five years back, `audit` gave warnings only, and the weekly job pings success.
- **The kit** has programs for x86-64 only, and no source.
- **Convergence.** Rounds 1 to 4 confirmed 57, 32, 14 and 14; round 15, 190 in 32 areas; this one found four blockers after a bounded
  pass that found five. The code moves (1,153 commits since v2.4.0), and new methods find old faults: RST-1, UX-2 and IO-3 are old
  code. The verifier's view: stop the reading rounds until the drill, and keep the automatic fault runs.

## 6. The review of 2026-12-22, looked at again

Done: the lost-catalog message, `init` over old keys, tar's own words, the slow staging step, times to the nanosecond, the drive alert
line, key files checked, a decrypt check of every slice, facts about a version on tape, `db fsck`'s catalog rules, File 1's last
resort, the drill's criteria (but GAP-1). Not done and still wanted: a reader for dumped tape files (2.5.1), the drill (#548) and
the second drive (#549), a plan for old age, a one-page routine for the operator, the cover sheet's date.

## 7. Not checked

Anything on a real or virtual drive; home2; real systemd timers and pings; `first-run.sh` steps that need a drive or root; a full disk
under staging; units of hundreds of gigabytes; root-only metadata on a restore; whether USB LTO drives work under Linux.
