# Review 18, lens: defects on the way to tape (snapshot, staging, write, verify, cartridges), 2026-12-25

Tree: `.claude/worktrees/review16` at `738756e6`. Program: `/scratch/tapectl-d343/review17/tapectl` (`746f7fd1`; the
review18 build was not there when I looked), only in a throwaway home with both fake variables. For each "ran"
finding I checked that the code concerned is the same at the head. No tape drive. Labels: **ran**, **traced**
(read through the callers), **judgement**.

## 1. Verdict

The way to tape is fit for purpose, with one fault I would fix before the tag: the way out that the new `unit remove`
prints deletes staged files that may be the only copy, and drops the warning that same command promises (F1).
I found no false COMPLETE, no copy counted that is not there, and no sound tape refused.
I fed staging a tree of 74 awkward entries under each of the four compression settings; real age 1.3.2 and GNU tar
1.35 gave the source back exactly, except the one socket, which the program had named.
Files that changed while tar read them were refused each time; a symbolic link changed BEFORE the stage is archived
without a word, so two copies of one version can differ (F2).
The one thing to change is F1's text: about an hour.

## 2. What is good and should be kept

**Ran, and found sound**

- **The round trip.** Names with a newline, tab, backslash, bytes that are not UTF-8, a leading dash,
  `--checkpoint-action=...`, `#`, `@` and glob signs; 255-byte names; a 3.4 kB path; hard links across folders; a
  FIFO; sparse and all-hole files; text, binary and oddly named attributes; access and default ACLs; setuid,
  sticky and read-only folders; dates from 1901 to 2300; a 4,000-byte link target. 4 MiB slices with none, gzip, xz
  and zstd. Every slice decrypted with real age, joined, extracted with GNU tar: times to the nanosecond and link
  groups equal.
- **30,001 files at 64 KiB slices:** 919 slices, 72 s on a debug build, no stall. The last step is no longer
  quadratic.
- **A tree that changes under tar:** append, shrink, same-size overwrite with the old time put back, replaced by
  a rename, deleted, link changed DURING tar. All refused, exit 2, nothing left in staging.
- **Stops:** Ctrl-C (clean), `kill -9` (the next command marks the set failed, `stage clean` removes the slices),
  two stages of one unit (the second refused by name), `stage clean --force` and `unit remove` beside a running stage.
- **A write that fails for size (`RLIMIT_FSIZE`, my stand-in for a full disk):** exit 2, the slice named,
  nothing left, the next stage works.
- **An exclusion added between snapshot and stage:** refused, naming the files and the way on; the way on works.
- **Collections:** a renamed folder is followed, a copied folder refused, a loose file and a linked folder named, an
  unreadable file refused with the commands that fix it, an empty unit stages.

**Traced, and found sound**

- **The new reread** (`src/staging/reread.rs`). It decrypts from the very blocks that go to the file and compares
  length, hash and packed size with the cut. Its memory budgets are separate from the writer's, and one slice's blocks
  are all sent before the next begins, so it cannot deadlock.
- **Resume** (`session.rs:2749-3560`). An unreadable File 0 or seal is refused, never taken for blank; a recorded seal
  only re-enters the confirm; the tape's own file count wins over the catalog's when it is less; after a recorded
  early warning no new data is sent.
- **Confirm** (`session.rs:4346-4720`). A copy counts only after the readback passed, inside one transaction that
  checks the write rows and the volume did not move meanwhile. I found no path to a copy that is not there.
- **Compact finish, volume and cartridge moves, erase, release.** Floors are read again inside the transaction that
  acts; a cartridge and its volumes move together; an erase re-reads File 0 and the chip just before, and reads
  back after.
- **Drive errors on write** (`ioctl.rs:140-260`, `:760-1010`). A full tape, a source fault and a drive fault are
  told apart; a filemark is never retried; a refused block is retried a bounded number of times.

## 3. The 2026-12-22 points of this lens

| Point | State | Still matters? |
|---|---|---|
| IO-1 TapeAlert after a command unseen | done: the command's own sweep prints it | no |
| IO-2 last staging step quadratic | done (ran) | no |
| IO-3 same-second edit unseen | done: nanosecond times | no |
| IO-4 tar's own words dropped | done (ran) | no |
| IO-5 `drive poll` exits 0 with the alert page unread | not done, filed (item 370 draft) | yes, this year: a blind monitor that pings success |
| IO-6 counters above 2^30 read as 0 | **not done and not filed** (`tape/health.rs:636-641` unchanged) | yes, before a second drive is trusted; an hour |
| IO-7 `synchronous` not set | done: FULL, set and tested | no |
| IO-8 ENOSPC on a read taken as end of file | not done, not filed (`ioctl.rs:1055`, `:1099`) | little: every caller I followed checks a hash or size |
| IO-9 small ones | not done, not filed: the chip's alert flags still parsed as `i64`; `db backup` still does not sync its folder (`maintenance.rs:569` is called by the import only); "HPE" gets no page 0x34 | little |
| IO-10 `db backup` fails after a good copy | done | no |
| IO-11 a stopped stage recorded as a crash | not done, not filed (ran) | little: noise after each Ctrl-C |

IO-6, IO-8, IO-9 and IO-11 are named in neither the item 369 and 370 drafts nor #762. I found no ruling on them: they look dropped.

## 4. Findings, most important first

### F1. `unit remove`'s printed way out deletes staged files that may be the only copy, and never says so

- **Severity: BLOCKS 2.5.0, class 2** (data deleted without the consent promised), by the precedent of item 370 Q1 (b).
  There `key rotate` and `tenant reassign` advised `stage clean --force` for a set whose source was gone; it was found by a
  review held to the three classes, and fixed before the release. This is the same fault. `unit remove` and this
  text are both new in 2.5.0.
- **The case against, in one line:** `--force`'s help says "its staged data goes too", and the operator has just asked to
  remove the unit. The owner may weigh it so; the first half was as true of item 370's case.
- **What is promised (ran).** A unit staged, never on tape, its source folder gone. `unit remove gone --dry-run`: "its folder
  is not there, so THE STAGED FILES MAY BE THE ONLY COPY of its data (v1): `tapectl volume write` puts them on a tape
  instead". The operator guide: "It drops the unit, its snapshots and its staged slices, says so, and asks first."
- **What happens (ran, each printed command followed; the `writes` row was made with sqlite3).** The same unit, with a
  write that stopped before its first slice:
  ```
  unit remove gone       -> refused. "None of these writes put a slice of it on tape, so the way on is ...":
                              tapectl volume abort TAPE1
                              tapectl snapshot delete gone --version 1 --force
                              tapectl unit remove gone
  volume abort TAPE1 --yes                   -> "... The staged slices stay pinned until `tapectl stage clean --unit gone
                                                 --version 1 --force`"                                   exit 0
  snapshot delete gone --version 1 --force   -> snapshot gone v1 deleted (was: staged)                    exit 0, no question
  unit remove gone --yes                     -> removed from the catalog, with 0 snapshots and 0 staged files
  ```
  Before the files are gone, no line says how many files or bytes go, that the folder is missing, or that this may be the only copy. When `unit
  remove` runs at last nothing is staged, so its own warning can never appear.
- **How the state is met without sqlite3 (traced).** `volume write`, then Ctrl-C or a drive fault before the first data
  slice. Ctrl-C is honoured between tape files, and File 0, the front index and the envelopes all come before the first
  slice. The positions stay `pending` (`session.rs:5085-5160`), the next command sweeps the rows to `interrupted`
  (`db/mod.rs:684`), and `volume abort` changes the rows' status and nothing else (`write.rs:3475-3495`). The source folder
  has been deleted since the stage.
- **Why (traced).** `destructive/remove.rs:88-140` (`way_on`) adds `--force` whenever the version is staged. It does not ask
  `staged_unwritten`, which stands in the same file (`:225`) and which the plan asks later (`:269`).
- **Who and when:** the operator, clearing up after a failed first write with the source gone.
- **Smallest fix (the part that blocks):** where `staged_unwritten` is not empty and the folder is gone, `way_on` says the
  only-copy sentence first, and names `volume write` (or `volume resume`) before the commands that delete. **Cost:**
  about an hour with its test. **Owner decides:** whether it blocks. No flag, format or JSON changes.
- **The siblings (do not block, this year).** `snapshot delete --force`, its `--dry-run`, and `stage clean --force` are as
  silent on such a unit when typed by hand (ran, exit 0 each; `stage clean` says "1 file removed"), and so is `volume
  abort`'s closing line above. Print the files, the bytes and the same sentence. Hours. The owner decides only if they
  are to ask. `stage clean --force` on an only copy is in #762 as "not established": it is now.

### F2. A symbolic link changed after the snapshot is archived without a word, so two copies of one version can differ

- **Evidence (ran).** `link -> one` at the snapshot; then:
  ```
  stage create ln --version 1     -> staged, exit 0      slice, by real age and tar:  ./link -> one
  stage clean --unit ln --force ; ln -sfn two src/ln/link
  stage create ln --version 1     -> staged, exit 0      slice, by real age and tar:  ./link -> two
  catalog, file list of v1        -> link | one          (both times)
  ```
  No warning. `unit check-integrity` says OK for its two regular files and does not mention the link. Only
  `report dirty` counts "1 modified".
- **Why (traced).** `staging/archive.rs:150-215` compares the kind of every entry, but the size of regular files
  only; `staging/validate.rs:165` and `:270` leave out everything that is not a regular file. The recorded
  `link_target` and time of a link are never compared. The recheck around tar catches a change DURING tar, not before.
- **What goes wrong.** The catalog, and the `catalog.db` written on the tape from it, name a target the archive does
  not hold. A second copy staged later can hold another target under the same version. The project's rule is that
  copies are identical content, and for a regular file the same change is refused. A rebuild cannot notice: both
  tapes carry the catalog's old target.
- **Ordinary steps.** Snapshot; a link such as `current -> 2026-12` is moved by its owner; stage. Or: copy 1 written
  and released, the link moved, the version staged again for copy 2.
- **Who and when:** operator at staging; the heir on restore, who gets a link that points elsewhere.
- **Known?** Seen in passing in round 15 (`review15/found-B6.md:265`); its verifier wrote "worth a look" and did
  not judge it. It is in no issue, ruling or release note that I found.
- **A new helper has the same gap (traced).** `staging/validate.rs` `first_change` (added for item 370 Q1 (b)) skips links
  too, so `key rotate` may advise "clean it and stage it again" for a version whose link has moved.
- **Severity:** fix before production data. It blocks nothing: no copy is missing and no file's bytes are wrong.
- **Smallest fix:** in `scan`, read a link's target and refuse with the same `DIRTY: ... take a new snapshot` when it
  is not the recorded one. **Cost:** hours, with one test. **Owner decides:** tell them: a stage that passes
  today would exit 2. No format change.

### F3. `snapshot delete` removes a version while a stage of it is running, and the stage then fails with a database error

- **Evidence (ran).** With `stage create race` in tar, `snapshot delete race --version N --yes` (no `--force`)
  answered "deleted (was: created)", exit 0. The stage ended, exit 2, with "database error: FOREIGN KEY constraint
  failed" (or "Query returned no rows", when it was still probing tar).
- **Why (traced).** `delete_checks` (`destructive/snapshot.rs:150-195`) refuses a live WRITE session and a `staged` set.
  A set in state `staging` passes both. `unit remove` does ask (`destructive/remove.rs:211`, `stage_live`).
- **What goes wrong:** hours of staging lost, and a message that says nothing. No data is harmed.
- **Who and when:** an operator with two terminals. **Severity:** this year. **Smallest fix:** the same `stage_live`
  question, with `unit remove`'s words. **Cost:** an hour. **Owner decides:** no.

### F4. `collection sync` refuses a copied folder and leaves out the way on that people want

- **Evidence (ran).** `cp -a B B2` under a collection's root: "refused: its .tapectl-unit.toml carries the uuid ... this
  is a copy (a restore, say), not a move. Remove the copy or move it out of the scanned roots; if the unit really moved
  here, move B away first." Deleting `B2/.tapectl-unit.toml` and running sync again registered B2 as its own unit.
- **Why it matters.** People start a new project by copying an old folder. Until it is resolved, B2 is on no tape. The
  refusal is right, and exit 1 shows it on every sync, but each way it names means giving the folder up or moving it.
- **Text at** `src/unit/identity.rs:57-62`. I found the way on in neither the operator guide nor troubleshooting.
- **Severity:** nice to have. **Fix:** one clause: "or, to archive it as a unit of its own, delete the .tapectl-unit.toml
  in it and sync again". **Cost:** minutes. **Owner decides:** no.

### F5. Small ones around a stage that is running (ran each)

- **`stage create U --version N` while N is being staged** says it "already has a stage set with live slices" and offers
  `volume write` and `stage clean --force`. Without `--version` the same moment gives the right answer, "is being staged
  right now". The check at `src/cli/stage.rs:1090` runs before the one at `staging/mod.rs:2769`. Following the advice
  does no harm. An hour. Nice to have.
- **A file that grows or shrinks under tar** is refused rightly, but that message, unlike its sisters, does not say
  "take a new snapshot and stage that". Minutes.
- **A stop with Ctrl-C is still recorded as a crash** by the next command (old IO-11), and prints a WARN line in front of
  an unrelated command. An hour. Nice to have.

## 5. What to cut, simplify or stop doing

- **Stop adding cases to resume.** `resume_rechecking_blank` and what it calls are the hardest code in the lens, about
  800 lines, most of it refusal text. It is right today. Another case should have to replace one. (judgement)
- **Drop the ENOSPC arm of the two read loops** (IO-8), and `ReadEnd::EndOfMedium` with it: it serves a thing the kernel
  does not do.
- **One rule for "these staged files may be the only copy".** `unit remove` and `audit` ask it in one place; `snapshot
  delete`, `stage clean --force` and `way_on` do not. One function that returns the sentence, called by every command
  that unlinks a slice, closes F1 and its siblings for good, and is cheaper than finding them one at a time.
- **No more staging tests of odd names.** That side is well covered. The untested side is the real drive.

## 6. What could not be checked, and what I did not read

- **Anything on a drive.** What a real drive does at the early warning, after a reset in mid-write, or at a filemark
  refused with EIO is by reading only. One known gap: the format text (W6) says a refused filemark aborts, and with the
  kernel's EIO the session is `interrupted` instead. A test states this and nobody has ruled. `volume abort` is the way
  out, so it is no dead end.
- **The head's own build.** It was not there at my last look. My program is `746f7fd1`. `git diff 746f7fd1..HEAD` leaves
  `remove.rs`, `destructive/snapshot.rs`, `archive.rs`, `identity.rs`, `cli/stage.rs` and `write.rs` as they were. It adds to
  `staging/mod.rs` (a refusal for a missing source folder; its advice deletes only a version never staged),
  `validate.rs` (`first_change`, above) and `cli/snapshot.rs` (a test). None changes F1 to F5; I have not run them on it.
- **Read in full or nearly:** the staging modules, resume, seal, confirm, erase, release, compact finish, `unit
  remove`, `snapshot delete`, moves, and the write half of `ioctl.rs`.
- **Read only as the changes since `e5d89f65`:** verify, the contact runner and its sweep, health pages, chip reads and
  drive identity, the collection code, `binding.rs`, `build.rs`. **In part:** `recovery.rs` (compact read), `write.rs`, `lbp.rs`
  (the calls into it only). **Not read:** `quarantine.rs`, and the proofs of spanning and carried ranges
  (`span_proofs.rs`, `range_carry_proofs.rs`). My silence on these is not a finding that they are sound.
- **Not run:** `collection run`, compaction, spanning sets, verify, identify, erase: each needs a tape.
- **A disk that is really full, or slow.** I used a file size limit; no small file system was to be had without root.
- **F1's `writes` row** was made with sqlite3; that a real stopped write leaves that row is by reading. The deletions
  themselves also ran with no such help.
- **Files over 8 GiB, device nodes, `security.*` and `trusted.*` attributes:** they need root or much disk.
