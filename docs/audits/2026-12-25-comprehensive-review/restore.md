# Review 18, lens: getting data back (the heir, and tapectl), 2026-12-25

Tree read: 738756e6. Program run: 746f7fd1 (review17's; no newer build was there when I finished).
RESTORE.sh run: the tree's own (738756e6), with the real age 1.3.2 and GNU tar 1.35.
**ran** = I ran it. **traced** = read in the code. **judgement** = opinion.

**How the drive was stood in for.** For RESTORE.sh: the project's own fake `mt` and `dd`, and a device name
that does not exist. For tapectl: a Python script of mine that answers its open, read, write and tape calls
on a plain file name, and keeps each tape as a folder of files. Nothing was compiled. No real tape or `sg`
device was touched. It is not a drive: how a real one behaves at a bad block or at the end of data is only
approximated.

## 1. Verdict

1. The heir's path is fit for purpose: in 112 single faults and some dozens of other runs I got no false COMPLETE,
   no wrong file and no sound tape refused.
2. The guide on the tape works by hand as written, even with every envelope unreadable.
3. tapectl's restore, its fill from a second tape, `catalog rebuild` and runbooks C, D and F also work.
4. One restore option is unsafe: `--overwrite` can change files **outside** the folder it was given, and
   end with exit 0 (T-1).
5. The one thing to change: take that single word out of tapectl's call of `tar`, before the tag.

## 2. What is good, and what I checked and found sound

**The heir (all ran)**
- Both recorded tapes, restored whole by the tree's script and by each tape's own script: 30 of 30 paths right
  against `EXPECTED.toml`, checked by a small program of mine, not by the script.
- An awkward tree of 62 entries: names with a newline, tab, backslash or bytes that are not UTF-8; 650-byte
  paths; times before 1970 and after 2038, to the nanosecond; setuid, sticky, a read-only folder; extended
  attributes and ACLs; hard, dangling and absolute links; a pipe. Identical, except that sparse files come back
  full size (the format says so, `volume-format-v3.md:763`).
- 16 tape files x 7 faults (a changed byte at three places, a read error, zeroed, half, empty) = 112 runs. Every
  header or envelope fault still restored whole and right. Every one of the 35 slice faults gave INCOMPLETE. `--verify`
  failed on 110 of the 112; the two it passed are one changed byte in the seal's text (T-4).
- A unit across three tapes, in order, with a tape missing, with a foreign tape at the prompt, from the middle tape.
- A stopped run, a full disk (a library that refuses writes stood in for it), two copies damaged in different
  places: each printed command was followed and ended right.
- A key of another archive, a file that is no key, a public key: each refused, each with useful words.
- `--path`: odd names, a link, a pipe, a second name of a hard link. A folder restores only itself, and a NOTE says so.
- **By hand from File 1:** "Manual Recovery Steps", "One file", the zero-strip, and "When no envelope reads"; and
  RECOVERY.md's own blocks, plain and zstd. All gave the same trees as the script.

**tapectl (ran)**
- `restore unit`, `file` and `volume`, plain, zstd and across three tapes: identical trees.
- One or both copies damaged, second tape loaded at the prompt: every file filled and checked, exit 0, right.
  Without a terminal: exit 2, each file named, the other tape named.
- Damaged File 0, File 3 or seal with the catalog intact: the restore still works.
- Rebuild, restore and full verify for 80 faults on the recorded tape: no restore said success over a gap. Verify gave
  2 for bad bytes and 3 for "could not read"; it passed one, the same seal text as above (T-4).
- A tape whose seal does not read is recorded as no copy, and `restore` then finds nothing on it. The rebuild and
  troubleshooting both say so and name RESTORE.sh, which restored it whole. Right, and ruled.
- `restore raw-volume` on a tape with four faults: 47 good, 2 mismatched, 2 not read, exit 2, and the exact command to retry.
- `read-slices` of a sound tape, then a write: the new tape restores identically.
- A tenant's key is refused by `catalog rebuild`, with a recipe. Tapes rebuilt in any order; a second time changes nothing.

**Runbooks followed**
- **C:** with a Heir Kit, and from the escrow secret and tapes alone. Both ended in a clean catalog and identical restores.
- **D:** a lost catalog; a backup made between `volume init` and `volume write` (rebuild, verify, resume: sealed. My first try was
  refused because rebuild and verify fell in one second and `adopt_lost.rs:160` compares whole seconds; a real tape cannot do
  that); a version
  number taken twice (named as a conflict, exit 1, not counted).
- **F:** adopt both keys, rebuild five tapes. **A** and **B** in the course of the above. **E** read only.

**Traced, not run:** the new code in `rebuild.rs` (two stagings on one tape; a purged version) and the choice of
staging in `restore.rs`. I found nothing wrong.

## 3. The 2026-12-22 points of this lens

| Point | State |
|---|---|
| "When no envelope reads" in File 1 | **Done.** Followed by hand on a tape of mine: three units, all right |
| RESTORE.sh frozen but for a sound tape restored wrong | **Done and kept.** H-1 below does not meet that bar |
| "A read that fails is never the end of a list" | **Done** as far as tape reads go; no false COMPLETE in 112 faults. I did not make single tools fail |
| Two stagings of one version refuse a sound tape | **Done in the tree** (traced) |
| `db import` first when a home has keys and no catalog | **Done** (the message is right; I followed it) |
| G7, restore from a folder of dumped files | **Not done**, put off to 2.5.1 on purpose. I agree |
| #548 a whole restore on the real drive, #549 a second drive | **Not done.** Still the proof that matters most |
| `restore unit --overwrite` and a read-only folder, filed "from reading only" (item 367) | **Confirmed by running**, and it is part of something larger: T-1 |

## 4. Findings, most important first

### T-1. `restore --overwrite` writes through hard links: files outside the folder change, exit 0
- **Severity: BLOCKS 2.5.0, class 2** by its words (data destroyed without the consent promised). In every release
  since 2.0.0, so the owner may waive it; the fix is so small that I would not.
- **Evidence (ran).** The careful operator makes a safety copy first:
  ```
  cp -al photos photos.before        # photos/a holds "my edit today"
  tapectl restore unit hl --from T6 --to photos --overwrite
  restored "hl" v1 from T6 (1 slice) to photos          rc=0
  cat photos.before/a   ->  one                          # the edit is gone from both
  ```
- **Two more results of the same cause (ran).**
  - The folder holds an older version in which `a` and `b` were one file; the new version has two. After the restore
    both hold `b`'s bytes. The file check catches it (exit 2). With `--no-file-check`: "restored", exit 0, `a` wrong.
  - An ordinary user cannot replace a read-only (0444) file: "Permission denied", INCOMPLETE. Repeating it never helps.
- **Why (traced).** `src/volume/restore/reader.rs:1136` passes `--overwrite` to GNU tar, which opens the old file and writes
  into it. tar's default removes the old name first. RESTORE.sh uses the default, and got all three cases right on
  the same tapes (ran).
- **Commands:** `restore unit` and `restore volume` (both ran, both lost the outside file). `restore file` is safe: it
  renames a new file into place (ran).
- **The help promises less:** "Restore into a destination that already holds files, replacing any that collide."
- **Who, when.** The operator putting a folder back over itself, or a restore into a tree made by `cp -al` or
  `rsync --link-dest`. A symbolic link is not followed; I tried a file and a folder.
- **Smallest fix.** With `--overwrite` asked for, pass no such word to tar. Tried with tar alone: the outside file is kept
  and the 0444 file is replaced. Change the same words in `volume-format-v3.md` 7.1 (no tape byte moves), and
  `restore_tests.rs:1060`, `:1758` and `reader_tests.rs:864`, which expect the word. The step that sets the top folder's
  facts builds its tar call from the same list, so its tests must stay green. Add a test with a hard link that leads outside.
- **What it does not fix:** a file missing from, or left short in, a folder that is already 0555. tar still cannot make it (ran).
  This is the filed point, and it makes one printed remedy fail: after a full disk, tapectl says to run the
  same command with `--overwrite`, and `ro/file` stays empty, exit 2, every time (ran). An empty folder is the way out;
  the message should name it. RESTORE.sh opens such folders first and got it right.
- **Known?** Only the read-only-folder part (filed under item 367, from reading). I found the hard link and the 0444 file in
  no review, draft, ruling or issue.
- **Cost:** hours. **Owner decides:** yes, briefly: to amend 7.1's text, or to waive.

### H-1. RESTORE.sh sends the heir back to a tape that does not hold the slices
- **Severity:** fix before production data, **if** the script moves again. It does not meet the freeze's bar: no sound tape is
  restored wrong and nothing is called COMPLETE. Not a blocker.
- **Evidence (ran).** `wide` has 37 slices: tape T3 holds 1-2, T4 3-21, T5 22-37. Start on T3, then load T4. The prompt for slice 22:
  ```
  tape T3 (cartridge serial SERC): slices 1 to 37; the tape this restore started on
  ```
  T3 is loaded again and refused ("the tape ended after file 26"). The end then says that slices 22-37 "are on the
  tape T3", to load T3 and run the same command again. That is false, and T5 is never named.
- **Why (traced).** The index is written before the slices, so a tape's row for itself states the plan, 1 to 37. `--where`
  cuts that row at the seal. `holders_rows` and `start_holds` (`RESTORE.sh:2416-2463`) do not.
- **Who, when.** An heir with a unit on three or more tapes who does not know the order, or lacks the last tape.
  On two tapes it needs a wrong cartridge loaded at the prompt first (seen: a foreign tape, then the false line).
- **Way out today:** load the next tape anyway (the prompt accepts it), or run `--where UNIT` on the newest tape.
- **Smallest fix:** cut the row at the start tape's recorded end, as `--where` does. **Until then:** one sentence on the kit's cover
  sheet or in runbook B: "when a prompt names the tape you started on, try the next one, or ask `--where` on the
  newest". **Cost:** hours, and a pin. **Owner decides:** yes. My advice: hold it for whatever the drill makes you change.
- **Known?** I found it in no review, draft, ruling or open issue.

### T-2. Three failures on the disaster path say only "Input/output error"
- **Severity:** this year; the wording is cheap enough for 2.5.0. No blocker: each refusal is right or ruled.
- **Evidence (ran).** Exit 2 each time, and this is the whole message:
  - `catalog rebuild`, File 0 or File 3 unreadable: `error: tape I/O error: read: Input/output error (os error 5)`
  - `catalog rebuild`, File 3 damaged: `error: front index: no [index] marker found`, or a TOML error
  - `catalog rebuild` of a cartridge that was initialised and never written: `error: tape I/O error: ioctl op=1 count=2: ...`
    (seen on my stand-in only; a real drive may word it otherwise)
  - `volume read-slices`, one unreadable slice: `error: tape I/O error: read: Input/output error (os error 5)`
- **What is missing:** which file or slice, and the way on. The neighbours have both: a File 0 that does not parse, and an
  inconsistent File 3, each name `restore raw-volume` and RESTORE.sh.
- **Why (traced).** `rebuild.rs:1063` (`read_file0(store)?`) and `:1166` (`read.into_result()?`) pass the bare error up. The comment
  at `:1153` says an inconsistent File 3 is "refused by name, as an unreadable File 3 is". An unreadable one is not.
- **Who, when.** The operator at runbook C step 7 ("when in doubt, rebuild every cartridge"), who cannot tell a bad
  drive, a bad tape and an empty cartridge apart; or one who copies a failing tape's units while they still read.
- **Smallest fix:** wrap the three in the words already there. For a cartridge that ends after File 0: "initialised, never
  written: nothing to rebuild". For `read-slices`: the slice, its tape file, and `restore unit`, which saves the rest.
- **Cost:** hours. **Owner decides:** no.

### T-3. After a fill from a second tape, the top folder can keep the wrong date
- **Severity:** nice to have.
- **Evidence (ran, twice).** Every file was filled and checked, exit 0, but the top folder kept the time of the restore, with the line "the
  destination's own mode, owner and times were not set: tar ended with status 2".
- **Why (traced).** `cut_says_only_the_cut` (`reader.rs:941`) accepts only tar's two "cut short" lines. My tree has files dated 1950
  and 2040, and tar remarks on each. One harmless remark is enough to withhold the folder's facts. I did not
  repeat it with ordinary dates.
- **It falls short of item 369 Q-CON:** "a restore that ends whole applies the root's recorded metadata though a tar run ended non-zero".
- **Fix:** also accept tar's two time-stamp remarks. **Cost:** an hour. **Owner decides:** no.

### T-4. Small
- `restored "u2" v1 (4 slices)`, though the unit has 5: the last holds only padding and is not read. RESTORE.sh says 5. An
  operator who counts will wonder. Say "4 of 5 read; the last holds no file", or say 5. (ran)
- A full `volume verify` and `RESTORE.sh --verify` both pass a tape whose seal holds a spare map with one wrong byte (a digit of
  a slice's hash). Neither compares the spare map with File 3. A real drive gives a read error, not a wrong byte, so
  this matters only for a fault at writing. Nice to have, in tapectl's verify alone; leave the script. (ran)

## 5. What to cut, simplify or stop

- **Stop testing RESTORE.sh with made-up faults** (judgement). What remains is wording. The next defect is more likely to
  come from a real drive or a real person: #548 and #549.
- **Let both readers call tar the same way.** T-1 exists because two readers of one stream gave tar different words. After
  the fix, one test should hold tapectl's list and the script's list together.
- **Do not add an in-place repair to `restore unit`.** An empty folder is the simple, safe answer; say so more often than `--overwrite`.

## 6. What I could not check

- A real drive: speed, a bad block, end of data, block protection.
- Root: owners other than mine, and `security.*` and `trusted.*` attributes.
- The tree's own program. `rebuild.rs` and `restore.rs` changed since 746f7fd1; I read those changes and did not run them. The line
  that causes T-1 is the same in both.
- Another tar, an older age, another machine type, Ubuntu 26.04's tools.
- RESTORE.sh with single tools failing (reported done in the item 370 draft); I did not read all 6,674 lines.
- Big units: mine were under 10 MB.
- Runbook E, and D's case of a copy given up since the backup (the schema lens ran it).
- The full disk was a library that refuses writes, not a full disk.
