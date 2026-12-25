# Review 18, lens: GAPS AND PRAGMATIC USE (2026-12-25)

Tree: `.claude/worktrees/review16` at `738756e6`. Program: `/scratch/tapectl-d343/review17/tapectl` (746f7fd1;
the review18 build was not there yet), only in a throwaway home with both fake variables. No drive. The two
"sealed, read back" copies I used were made with `sqlite3`; so was the passing of five years. Each finding says
**ran**, **traced** or **judgement**.

## 1. Verdict

The tape side is fit: a tape, a paper secret and stock tools are the archive, and nothing I found blocks 2.5.0.
The project around it is not yet fit to hold an only copy, and it knows it: no 2.x tape has been written for
production, no person but the author has restored one, and every read so far used one drive.
Effort is still going to the wrong place: 1,153 commits in the 15 days since 2.4.0, none of them run on
the real drive (last run there: 2026-11-29), while the drill has not been run.
The drill as written will probably fail on its own wording: it says "the paper alone", then asks for steps the
paper sheet does not name (F1).
The one thing I would change: stop reviewing, correct the drill page, run the script on the real drive for a few
minutes before the tag, and hold the drill on copy 1 before the second old tape is erased.

## 2. What is good, and what I found sound

- **The checklist `before-tape-only.md`.** Right idea, right length, and it keeps the originals until the end.
- **The three-class stop rule** (item 370 Q1) and the freeze of RESTORE.sh and File 1. Keep both; F10 narrows them.
- **The pings step** in `docs/handoff.md` step 7: three dead-man checks and a proof that an alert arrives. It is
  the best hour in the whole handoff.
- **`audit` over time (ran).** With every date moved back five years it named both unread tapes, the old drill
  and the exact commands. The facts are right; F4 is about who hears them.
- **`mark-tape-only` refuses a unit short of copies (ran)**, and names the numbers.
- **File 1's "Start here"** is a good eight-step page for a stranger, better than the paper sheet.
- **The run records.** Real times and a "Not covered" list. All the hours below come from them.

## 3. The 2026-12-22 points of this lens

| Point | State | Still matters? |
|---|---|---|
| P-1 stop the loop | half: rule made, one bounded pass run, then this review | yes, F10 |
| P-2, G2, G6 drill, second person, second drive | written into the handoff, not run | the most, F1 to F3 |
| G3 pass criteria for the drill | done, but two of them contradict each other | F1 |
| P-3 lost catalog names `db import`; `init` refuses a home with keys | done (traced) | no |
| P-4, G1 nobody is told | half: pings documented; a warning still pings as success; backup age in no text | yes, F4 |
| P-5 kit in two parts; P-6 one-page card | not done. Sheet is 494 lines, first restore command on line 213 (ran) | wait for the drill's list |
| P-7, G7 restore from dumped files | not done, set for 2.5.1 | yes, this year |
| P-8 when is a write worth two cartridges | not found in the pages I read | small |
| P-9, G10 drive's death, new generation | not done, filed as DA-7 | priority too low, F5 |
| G8 `--locked` | done | no |
| G9 keys off the host | half: in the checklist, not in the handoff (`grep include-keys docs/handoff.md`: none) | small |
| G13 a real medium error | not done | this year, one spare cartridge |

## 4. Findings, ranked by what most changes the chance of reading the data in 2050

### F1. The drill's pass criteria contradict each other: done as written, it is likely to fail
- **Evidence (ran, traced).** `docs/handoff.md:352-411`: (a) "Another person, the paper alone … you do not
  help"; "It FAILS on … any step that needed you". But (c) requires `--info`, `--verify`, `--find-envelope` and
  `--list` under `time`; (d) requires `--verify`; (h) requires one unit by File 1's hand steps. In the sheet my
  kit made (`escrow_kit.rs` is the same in the tree), `grep -E -- '--(info|verify|find-envelope)' COVER.txt`
  prints nothing. The sheet does say the tape holds a guide, and the guide has all the modes; but a person who
  follows the sheet to its end has no reason to run (c)'s other modes, or (h), unless told.
- **Who meets it.** The owner and the second person, on the day. Either the owner prompts (a FAIL by its own
  words) or quietly looks away, and then the verdict that makes the tapes production means less.
- **Severity:** fix before production data. **Fix:** split the page in two. Part 1, silent: envelope, tape, drive;
  pass = everything restored and equal. Part 2, the operator reads out the rest: `--verify`, the by-hand unit,
  copy 2. **Cost:** an hour, handoff only. **Owner decides:** yes, the criteria are the owner's.

### F2. The drill page leaves out the hardware and the hours
- **Evidence (traced).** The page never mentions a SAS adapter (`grep -iE 'hba|SAS|adapter' docs/handoff.md`:
  none), though (a) needs "a Linux machine that has never held tapectl" that can drive a tape. It does not say
  which drive reads copy 1: with home2's drive, that drive must move to the clean machine. It says "agree on a day".
- **The hours, from the run records' rates, for 1.20 TiB** (my arithmetic): `--verify` 2 h 20; restore 5 h; the
  final check on one external disk 2 to 3 h; `diff -r` on home2 2 to 3 h; copy 2's `--verify` 2 h 20, plus a
  unit. About 15 to 18 machine hours. That is a weekend, not a day, and the person is idle for most of it.
- **Fix:** get the second drive (LTO-6 or LTO-7), an adapter and a cable FIRST, and read both tapes in it on the
  clean machine. One setup then covers (a) to (e) and #549, and the drive is the spare afterwards. Give the
  schedule in the page. **Severity:** fix before production data. **Cost:** an hour of writing; the drive (F5).
  **Owner decides:** the purchase.

### F3. The order of work skips the project's own cheapest test, and gives up the old copy too early
- **Evidence (traced).** Item 268 rules the order: tag "when the build is complete and proven on test cartridges",
  install, both cartridges, drill. 2.0.0 met that with a real-drive run BEFORE its tag
  (`docs/runs/2026-11-24-2.0.0-real-drive.md`). For 2.5.0 the handoff forbids home2 until the tag
  (`handoff.md:3-5`), so the first real-drive contact is step 12, after the install. The last heir script run on
  that drive was 4,606 lines with its module; it is 6,686 now. No post-quantum tape has been written on a real
  drive. That record's Run 1 took **two minutes** (its line 32: 00:57 to 00:59, 53 of 53 checks).
- **Change 1 (within item 268's words).** Before the tag: that same `first-year` run on home2's test cartridge, with a static build in a
  scratch home. A fault found then costs a commit; found at step 12 it costs a tag, a release and a new handoff.
- **Change 2 (against item 268, which writes both and then drills).** Hold the drill's silent part on copy 1 BEFORE
  erasing L6-0002. Until then an old, read-back copy still exists. The originals stay on disk either way, so this
  is a second line of safety and a saving of time, not a rescue. If the drill fails, one tape is rewritten instead of two (about 5 h of drive
  time), and the only tapes are not all of a format that has just failed. Its cost: 1.2 TiB stays staged some days.
- **Severity:** fix before production data. **Cost:** minutes and a reordering. **Owner decides:** yes (home2's
  hold must be lifted for change 1; item 268 must be amended for change 2).
- The rest of the order is right. **What the merge still needs:** CI on `r40-250` was red on its last two runs
  (48664dac and 9935575f; at 48664dac `catalog_budget`: Locate's pinned scan set was out of date). The tree I read
  has that pin corrected (`tests/catalog_budget.rs:366`), but CI had not run on it when I looked.

### F4. After five years of silence the monitor still says "all well"
- **Evidence (ran + traced).** Every date moved back five years: `audit` gave "0 violations, 5 warnings (exit 1)":
  both tapes unread for 1,826 days, the last drill 1,826 days ago. `tapectl-scheduled-audit.sh` sends the same
  success ping for 1 as for 0. The last catalog backup was also 1,826 days old: only `status --json` says so
  (`age_days: 1826`); `status` text and `audit` say nothing. By their own table, `last_verify_failed` and
  `tape_alert` are warnings too. No age ever turns a warning into something louder.
- **Known (P-4, G1), but the answer given is a habit:** "read `status` and `audit` once a week". That is 52 times
  a year for decades. It is the first thing a busy, ill or bored person drops, and nothing notices.
- **Who meets it.** The operator in year three; the family if the operator has died, since every alert goes to
  the operator. **Severity:** this year, and before the first tape-only unit.
- **Smallest fix, no release:** a fourth check in handoff step 7, a systemd drop-in on the audit unit whose
  `ExecStopPost=` pings `/fail` when `$EXIT_STATUS` is 1. The wrapper ends with `exit "$rc"`, so systemd sees the 1
  although `SuccessExitStatus=1 75` calls it success (traced, not run). Or one variable in the wrapper. Name a
  second person on the alerts. Later, put the backup's age in `audit`. **Cost:** an hour. **Owner decides:** yes;
  it goes against "a warning is not a failure", so use a separate check that may stay red for a week.

### F5. The likeliest way to lose the archive is a missing drive, and it is filed under "later"
- **Evidence (web + traced).** An LTO-6 tape reads only in LTO-6 and LTO-7 drives (`docs/keys-and-recovery.md:1557`). The
  newest generation, LTO-10, reads only LTO-10 (https://www.lto.org/lto-10/), so the industry has stopped carrying old media forward.
  Refurbished LTO-6 SAS drives had asking prices of about $825 to $1,145 in shop listings of early 2026. By 2050 any such drive
  is 25 to 35 years old. `docs/` has no page for a dead drive, a new generation, or when to leave LTO-6 (grep).
  `before-tape-only.md` asks for one READ in a second drive (line 21), not that a second drive stays at hand.
- **Filed as DA-7; the priority is wrong.** Four copies in two places do not help if no drive reads any of them.
  This, not a defect, decides 2050.
- **Fix:** one page, "the archive's life": buy one spare drive now and test it (it is F2's); every five years ask
  "can I still buy a drive that reads these?"; move to a newer generation by year 10 to 12, or when the spare
  becomes the only working drive; the commands for the move (`volume read-slices`, `volume write`). One more line
  in the checklist: "a second working drive is mine, or I accept in writing that it is not". And one copy that
  needs no drive at all: a real cloud deposit of one volume, already documented, never tried with a provider.
- **Severity:** this year, and before the first tape-only unit. **Cost:** a day and about $1,000. **Owner decides:** yes.

### F6. The kit has programs for one kind of machine and no source
- **Evidence (ran).** My kit held `age`, `age-keygen` and `tapectl` for x86-64 Linux, and web addresses for the
  rest. No source of age, no copy of its file format, no source of tapectl. File 1 also points to GitHub and says
  the address "may move over decades". Since every key is post-quantum, only age 1.3 or later, or the matching Rust
  library, opens a tape; before 2.2.0 any age did.
- **Known in part** (HEIR-7, listed in #762 as "not established either way"). Raise it: the choice of new
  cryptography was made for 2050, so the means to rebuild it should be there too.
- **Smallest fix, no code:** put four more files on each stick by hand: age 1.3.2's source with its libraries, the
  age format text, a `git bundle` of tapectl with its vendored crates, and the arm64 build of age. The kit
  command already leaves files it does not know alone and names them. Say so in the handoff's "Finish".
- **Severity:** this year. **Cost:** hours. **Owner decides:** no, unless `key escrow-kit` is to do it.

### F7. The checklist asks for four copies, and nothing says how to make them; the natural way asks for eight
- **Evidence (ran, `docs/before-tape-only.md:7-14, 22-23`).** Two copies, floor 2, staging released: `audit: clean`, and `status` offers no next copy.
  `mark-tape-only`: "insufficient copies: 2 < 4". `stage create UNIT`: "no unstaged snapshot"; only with
  `--version 1` does it stage. So I raised the floor to get four: `config set defaults.min_copies 4`, and
  `mark-tape-only` said **"2 < 8 required"**. The same with `copies_at` 2 and 2, plus "needs 4 at each".
  By its help, `volume write` releases the staging at once when the floor is met, so after a re-stage the third
  write would release it and the fourth copy would need another staging (traced, not run).
- **Who meets it.** Every operator at the checklist's fourth line. The easy ways out are `--yes`, or the page's own
  offer to set the multiplier to 1: both end with fewer copies of an only copy.
- **Severity:** this year, and before the first tape-only unit. **Fix:** five lines in `before-tape-only.md`: write copy 2 with
  `--keep-staging`, then copies 3 and 4 from the same slices (two at each place; by its help "the write takes every staged set", so the floor does not stop it), then
  `stage clean`; do not raise
  `min_copies`, since it is doubled. If the staging is gone, `stage create UNIT --version N` first. Prove it once
  on mhvtl. **Cost:** hours. **Owner decides:** no.

### F8. The second tape is "offsite" in the catalog from the moment it is written, and no step takes it there
- **Evidence (traced + ran).** Copy 2's command has `--location offsite` (`handoff.md:293`); the move is recorded as
  soon as the write is confirmed, with the tape still in the drive. The handoff says to seal the PAPER in two
  failure domains (line 110), but I found no line that carries L6-0002 to the second place, before or after the
  drill. With the catalog saying so, `audit` is clean. The checklist does ask for "two places", and gives
  `report copies` as the way to see it, which is the same record and not the shelf.
- **Who meets it.** The owner after the drill, with both tapes on one desk and every light green; then one fire.
- **Severity:** fix before production data. **Fix:** a last step in the handoff ("take L6-0002 to the second place,
  its tab set to read-only; write the date"), and the checklist line: "I have seen two copies at each place this
  month". **Cost:** minutes. **Owner decides:** no.

### F9. "There is no USB … tape drive" is not true
- **Evidence (web).** The sheet and File 1 say it (`escrow_kit.rs:1598`, `layout.rs:401`). Fujifilm sells UNITEX
  drives with a USB 3.0 port, LTO-6 to LTO-9 across its pages; one says "Support Windows, Mac and Linux"
  (https://www.fujifilm.com/au/en/business/data-management/datastorage/lto-tape-drive).
  Another lists only Windows and Mac software, and I found no independent Linux test.
- **Why it matters.** For a family with a laptop and no desktop computer this may be the easiest drive to hire.
- **Severity:** nice to have. **Fix:** the sheet only: "USB drives exist but are rare; check that Linux lists it
  under /dev/tape". File 1 is frozen; leave it. **Cost:** minutes. **Owner decides:** no.

### F10. The reviews are not converging, because the code does not hold still
| Fact | Number |
|---|---|
| Confirmed, rounds 1 to 4 (12-22 review, section 2) | 57, 32, 14, 14 |
| Round 15, 32 areas (its REPORT.md, section 5) | 190 confirmed, 57 after merging; none high, about 30 medium |
| Round 16 (12-22 review, section 2) | about 50, none a release blocker |
| The fault sweep after it (item 370 draft, line 48) | ten more failed reads that ended in a false COMPLETE, PASSED or "whole" |
| The 12-22 review | 30 claims tested, 24 confirmed, 6 partly |
| The one bounded pass (same draft, line 81) | 5, in the three classes; two are in the import marks built that week, one dates from 1.1.0 |
| v2.4.0 to now | 1,153 commits in 15 days, `src` +88,000 / −45,204 lines |
| Since the 12-22 review alone | 258 commits, `src` +24,052 / −12,756 |
| RESTORE.sh and its module | 4,606 lines (v2.0.0), 5,199 (v2.4.0), 6,686 now |
| Releases tagged and installed on no host | 6 (2.0.0 to 2.4.0) |

- **Reading them.** Severity fell: high findings stopped early. The count did not fall, and follows new code: each
  round's fixes are the next round's findings. The best late catch, the fault sweep, came from a new method,
  not another reading. More reading will find more, for ever. (Judgement.)
- **The rule I would set:**
  1. No review before the drill after this one. No new feature between the tag and the drill's verdict.
  2. A finding blocks the tag only if **an upgrade of tapectl cannot repair it later**: wrong bytes or a wrong
     script on a tape; data or the last copy destroyed; a copy counted that is not there. A sound tape that only
     tapectl refuses is repaired by the next patch, and does not block. This is narrower than item 370's class 3.
  3. It must be reached by ordinary commands on the path of the first two tapes, and reproduced.
  4. Fixes under this rule are read once, by their diff, and not by a new round.
  5. After the drill, review only what changed, and at most once a release.
- **Severity:** decide now; it is what holds back production. **Cost:** a ruling. **Owner decides:** yes.

## 5. Ten and thirty years, and a normal year

| Event | What happens today | Gap |
|---|---|---|
| Catalog dead | backup, kit or tapes bring it back; well covered | none of weight |
| New host | documented, never rehearsed on hardware | rehearse once with the spare drive |
| Drive dies | archive waits for a drive | F5 |
| House fire | copy 2 plus envelope B are enough, if they are really there | F8 |
| Owner away or dead | the sheet starts with block sizes and adapters; alerts go to the owner | a half-page letter with the will: what the envelope is, where, whom to ask |
| Escrow paper fades or is miscopied | checked once, when written | read one envelope a year at the drill, and take the OTHER one next year |
| age or the new keys break | the hybrid keeps the old strength; the media are in your hands | low risk; F6 for the means to read |
| LTO-6 obsolete | nothing prompts a move | F5 |

**A normal year** (1.2 TiB, one session; machine times from the runs, the rest my estimate): attention 12 to 15
hours: weekly look 4, session and kit 2, the trip 2, verifies 1, the drill 4 to 5. Machine about 30 hours. Money:
two cartridges at $30 to $50, plus the spare drive once (F5). The upkeep is modest. The code is not:

**The code's own cost.** 375,800 lines in `src`, of which about 175,000 are not tests and 47,600 of those are
comments; 93,000 more in `tests`; 6,092 tests; 309 crates; CI 15 to 25 minutes; 760,000 words under `docs`, about
185,000 of them for operators. One person without an AI helper could not review a change to it. That is acceptable
only because the tapes do not need it, which is one more reason to finish F6 and the drill.

**Beside other tools.** Bacula or Bareos: schedules, incrementals and changers, but its extract tool does not open
encrypted volumes, by its users' reports, and a restore needs that suite. Amanda is the nearest: a text header,
then `dd | tar`; no per-person keys or paper kit that I know of. LTFS: the easiest for an heir, but unencrypted
names and its own software. borg and restic: far better for data that changes; no tape. tapectl's format earns its place.
**Overbuilt:** health journals and verdicts, six knobs for "how many copies where" (F7 is their bill), the second
installer, the growth of RESTORE.sh. **Missing:** a reader for dumped tape files, a plan for old media, a louder warning.

## 6. What I would stop or cut

- Review rounds before the drill (F10), and tags that no host installs.
- The first 80 lines of `docs/handoff.md`: they are release history. Whoever follows it needs the steps.
- "This write is expected to end full … If the drive's early warning ends it anyway": "full" reads as "the tape
  is full". Say "is expected to hold everything".
- New conveniences in RESTORE.sh, for good. New ones go into tapectl, which can be patched.

## 7. The order I would follow

1. Green CI, merge. 2. Two-minute real-drive run in a scratch home. 3. Tag. 4. Buy the second drive, adapter and
cable. 5. Install; copy 1. 6. The silent drill on copy 1, in the second drive. 7. Only then erase L6-0002, write
copy 2, read it in the second drive. 8. Take copy 2 and envelope B away. 9. The checklist, with F5, F7 and F8 in it.

## 8. What I could not check

Anything on a drive, home2 itself, the review18 build, a real third or fourth copy (F7's route is traced, not run),
F4's drop-in, whether CI passes on the tree I read, whether USB drives work with Linux's `st` driver and 512 KiB blocks, `first-run.sh` end to end, and
the full text of `operator-guide.md`. The rounds' counts come from the project's own records, not a recount.
