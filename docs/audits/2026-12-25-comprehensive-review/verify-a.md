# Review 18, verifier A, 2026-12-25

Tree: `738756e6`, read only. Program: `review17/tapectl` (746f7fd1; the review18 build was not there), in a sandbox with an
empty `/dev`. Where a finding was run on that build, the code it rests on was read again at the head. Sealed volumes and
interrupted writes are rows put in with `sqlite3`; everything after them is a real command. **ran** / **traced** as in the brief.
"r53 Rn" is the fix list already written (`r53-fixes.md`); I judge those fixes too. It has **no entry for T-1, H-1 or UX-3**.

| Id | Verdict | Blocking class? | Reached by ordinary commands? | The proposed fix |
|---|---|---|---|---|
| F1 | CONFIRMED (ran) | Yes, class 2, by the precedent of item 370 (b) | Yes, narrow: a write that stopped before its first slice, and the source gone | Right; r53 R1 is wider and better |
| F2 | CONFIRMED (ran) | No | Yes | Right; compare the target only, through the same escaping |
| UX-1 | CONFIRMED (ran) | No, but nearest to one | Yes, very | Right (R1) |
| UX-3 | CONFIRMED (ran, traced) | No | Yes, one `y` | Right; the sentence now, the command later |
| C-2 | CONFIRMED, worse than written (ran) | **Yes, class 1** | Yes, rare | The one line is not enough. R9 is right, no dead end; two corrections |
| C-1 | CONFIRMED (ran, in SQLite) | No | Yes | Right: schema identical after commit and after rollback |
| T-1 | CONFIRMED, with a limit (tar ran; tapectl's call traced) | Class 2 by its words | Yes | Right, but **not free of harm**: one case that works today stops working |
| H-1 | CONFIRMED (its functions ran) | No: **no sound tape is restored wrong** | Yes: three or more tapes | Hold it. Reloading the named tape at the prompt does not correct the words; running the command again with it does |
| K1 | CONFIRMED (ran) | No | Yes: the handoff's own next commands | Right, but one sentence it prints can be false by then |
| K3 | CONFIRMED, worse than written (ran) | No | Yes | Right; it must also cover `status` |
| DES-1 | CONFIRMED (ran) | No | Yes | Right, but R6's printed command is refused as it stands |

Nothing was refuted. Class met: C-2 plainly; F1 by precedent; T-1 by the words of the class.

## T-1. `--overwrite` writes through hard links: CONFIRMED, with a limit
- **Evidence.** tar 1.35 with the exact argument list of `reader.rs:1126-1141` (ran). I did not run tapectl's own restore: it needs a drive.
  Both callers pass the list unchanged (traced). A file hard-linked from outside the folder: with `--overwrite` the outside name got the new bytes;
  without it, it kept its own.
- **Overstated.** It holds only for a member with **no extended attribute and no ACL**. For one with either, tar makes the
  file first and unlinks the old name, so the outside file is safe in both modes (ran, one variable at a time).
- **What dropping the word changes (ran, ordinary user):**

  | In the destination | with `--overwrite` (today) | without |
  |---|---|---|
  | hard link leading outside | outside file changed | outside file kept |
  | two names that were one file, now two files | both end with the second's bytes | both right |
  | read-only file (0444), writable folder | "Permission denied", old bytes stay | replaced |
  | old xattr on a file whose member has none | **stays on the restored file** | gone |
  | EMPTY folder where a file is wanted | "Is a directory" | folder removed, file made |
  | NON-empty folder where a file is wanted | fails, folder kept | fails, folder kept |
  | folder wanted, symbolic link there | link replaced, its target untouched | the same |
  | existing folder: mode, time, xattrs, ACL, default ACL | set as recorded; an old extra xattr stays | the same |
  | hard links inside the unit | linked | linked |
  | file missing from a 0555 folder | cannot be made | the same |
  | **writable file already in a 0555 folder** | **replaced** | **"File exists", old bytes stay** |

- **The new harm is the last row,** and the report does not have it. For a user who is not root, a restore over a tree with a
  read-only folder that holds writable files works today and would not after. It is not silent: a file that differs is INCOMPLETE,
  and a second tape can fill it (the repair opens folders). A file with the same bytes passes its check.
- **Shared callers.** Only `apply_root` (`reader.rs:965`) uses the same branch: the `./` member alone gave the same mode, time and
  attributes with and without the word (ran). The repair passes `overwrite: false` into its own folder and moves files in by rename (traced).
- **Best fix.** Drop the word AND open sealed folders of the destination before the first tar run, when `--overwrite` was given.
  `Opened::open_tree` exists, but `reader.rs:355` calls it only from the second run on. Mind: `Opened::close` puts back the
  mode a folder had when opened. Before the first run that is the OLD mode, so a folder tar has set must be `forget`-ed, or
  its recorded mode is lost. This also closes the filed 0555 point and the remedy that fails after a full disk.
  If only the word goes, it is still a net gain; then say "an empty folder" in that remedy.
- **Tests.** The three named ones change in their argument check only (the folder in `reader_tests.rs:828` is not empty). Add: an outside
  hard link, a writable file in a 0555 folder, an old xattr. `volume-format-v3.md` 7.1 and `design-errata.md:68` name the word.
- **Class.** The consent is "replacing any that collide", in that folder. A file outside it was never named, so class 2 by its words.
  It is in every 2.x release and needs a link leading out, so a waiver is defensible; I would fix it.

## C-2. An import brings a removed deposit back: CONFIRMED, and worse than written
- **Ran.** Tape and deposit; backup; `volume deposit remove`: "has 1 copy, needs 2". `db import`: "2 copies, 2 locations", the
  violation gone, no line naming the deposit, the mark saying "no volume it brought back into service counts as a copy now".
- **Worse.** Before the import `unit mark-tape-only` asked ("insufficient copies: 1 < 2", "insufficient locations"). After it, settled or
  not, it said **"marked tape-only (2 copies, 2 locations)", exit 0, no question, no terminal**: the source may go, with one real copy.
  (Multiplier set to 1, which `before-tape-only.md` documents.) The head's new refusal in `destructive/unit.rs` does not catch it: it asks
  about returned volumes only (traced).
- **A tape's place too (ran):** moved home after the backup, "offsite" again after the import, no word.
- **Bounded.** `volume retire` of the one tape still refuses (ran).
- **Class 1: yes, plainly.**
- **"Not compared in full": can it leave a state with no way out? No (ran at 746f7fd1, traced at the head).** I made a not-compared import. `mark-tape-only` asks and
  `--yes` answers it; `volume deposit remove` corrects the count; `db settle-import` clears the mark; the violation is back. A second
  import over the unsettled one also ends with one settle, `fsck` clean. At the head: in the give-up commands the flag adds a warning,
  never a refusal (`impacts.rs:167-186`); `mark-tape-only` refuses only when every copy is on a volume that came back (`EveryCopy`), and an import merely not
  compared asks (`NotKnown`, `destructive/unit.rs:296`); `snapshot mark-reclaimable` asks, and `--force` or `--yes` answers (`snapshot.rs:808`); `settle_imports` settles every open import without a condition.
- **The report's smallest fix (one closing line) is not enough:** it leaves the silent pass above. R9 is the right one.
- **Two corrections to R9.** (1) It matches by location NAME. A warehouse renamed since the backup would read as a removed deposit, and the
  printed way (`deposit remove`) would drop a true one. That errs to the safe side, but say "removed, or its place renamed" where the replaced catalog has no
  place of that name. (2) The mark's present words, "cannot say which volumes came back", are untrue for this case, and every unit asks until it is settled. Name the deposit in the sentence.

## F1. `unit remove`'s printed way on: CONFIRMED
- **Ran, each printed command followed.** `unit remove --dry-run` says THE STAGED FILES MAY BE THE ONLY COPY. With an interrupted write that
  put nothing on tape, the refusal prints `volume abort`, `snapshot delete --force`, `unit remove`. Followed: "snapshot gone v1 deleted
  (was: staged)", no question, no such sentence; `unit remove` then finds "0 staged files". `snapshot delete --force --dry-run` is silent too.
- **Fair to the program.** Without `--force`, `snapshot delete` says the version has staged data; `--force`'s help says it goes too; before
  the abort it names `volume resume`. What is missing is that this may be the only copy.
- **Reached without sqlite3 (traced).** Only a slice entry touches `write_positions` (`session.rs:5113`), and a slice that failed to send is put
  back to `pending` when the session stays resumable (`:5148`), so even a fault AT the first slice qualifies. The next command marks a dead session
  `interrupted` (`db/mod.rs:670-684`). I faked that row only.
- **Class 2:** yes, by item 370 (b)'s precedent, and because the same command promises the sentence.
- **Fix.** Right. R1 also covers `volume abort`'s closing line and `stage clean --force`. After an abort the slices are still `staged` and `volume write` takes them (the
  `volume abort` output I ran says so, and two tests by name, `write.rs:14935`, `:15015`), so the advice is true. For an open session name `volume resume` first.

## UX-1. `audit` and the version that is only in staging: CONFIRMED
- **Ran.** v1 on two tapes, v2 staged: no line of `audit` names v2; `report copies` says 2 copies. Folder gone: "the copies on tape are all there is of this unit", false. `stage
  clean --unit --version 2`: "cleaned 0 stage sets", no reason. `--force`: removed, no word; `audit` then prints the same sentence.
- **Two points for the scale.** `audit --action-plan` answers the false sentence with `unit mark-tape-only`; that command does catch it ("v2 is staged and not
  yet written, so it is on no tape") and asks. And `status` says "staged 1, awaiting a write". So two neighbours tell the truth.
- **Class.** None: no copy of v2 is counted, and `--force` was typed.
- **Fix (R1).** Right. `audit` then exits 1 between each stage and its write; that is correct, and the release notes should say it.

## UX-3. No way back from tape-only: CONFIRMED
- **Traced:** in non-test code a unit's row becomes `active` in two updates, `discovery.rs:170` and `sync.rs:732`, both for a `missing` unit, and when it is
  first inserted (a new unit, or a `catalog rebuild` into an empty catalog, which so forgets the mark). `destructive/unit.rs:567` sets `tape_only` only. **Ran:** `unit init` refuses. A new file is named by `unit
  info --dirty` alone; `audit` and `report dirty` are silent. `snapshot create` and `stage create` work on the unit.
- **Class.** By its letter "a state with no way out", but no data is stuck, and `audit` can be satisfied (more copies, or the multiplier). I would not block.
- That nothing names new content under such a unit is already filed (item 370 draft). The missing way back is not ruled or filed that I found. **Fix.** The sentence in the prompt and in `before-tape-only.md` now. `unit mark-active` later, the owner's to decide; it
  should ask nothing about copies and refuse only a missing folder.

## C-1. The cost of `unit remove`: CONFIRMED
- **Ran** in SQLite on the real schema: 500 paths beside 40,000 files 17 s, beside 80,000 42 s; 1,000 beside 80,000 89 s: linear in
  both. With the three indexes made and dropped inside the transaction: 0.07 to 0.16 s. A second small
  test: after a real commit, and after a rollback while an index still existed, `sqlite_master` was unchanged and the integrity check was ok.
- **Not in the report:** a running tape session retries a locked catalog for ten minutes only (`db/busy.rs`). A removal longer than that would
  stop a `volume write` in progress (traced). That is a reason to fix it before the tag.
- **Class:** none. **Fix:** right, with no harm found. `snapshot delete` does not delete `paths`, so it lacks this shape; it has C-3's.

## H-1. The prompt with a unit over three tapes: CONFIRMED, not a blocker
- **Plainly: no sound tape is restored wrong, none is refused, and nothing false is called COMPLETE.** The prompt takes any cartridge whose front
  index lists the slice's hash, whatever it named.
- **Ran** the script's own functions on such an index: `tape T3 ...: slices 1 to 37; the tape this restore started on`. The format says
  this row is the plan, "which the seal's `ended_after` may end sooner" (`volume-format-v3.md:359`, `:1146`). `--where` obeys that; `holders_rows` and `start_holds` do not.
- **A second effect (traced).** Those slices go to `outstart.slices`, so the advice to ask `--where` on the newest tape is not printed.
- **How far the false words lead (traced).** Reload the start tape at the PROMPT: it is refused and the words stay false to the end of that run, because
  another cartridge was taken (`HOME_CART=0`, `:2675`, never set back). Do what the ENDING says, load it and run the command again:
  the new run leaves that tape's own row out, says no tape it knows holds the slice, and gives the `--where` advice (function ran, path traced). So a way out exists.
- **Fix.** Right, and `heir_restore_s6.rs:878` must stay true. It does not meet the freeze. Put the sentence in runbook B now.

## K1. The unconfirmed escrow secret: CONFIRMED
- **Ran** the tree's script on a pseudo-terminal: with the mark there, `--from 10 --to 10` ended in exit 0 without a word and the mark
  stayed; `--auto --from 7` refuses rightly. `docs/handoff.md:200` and `:273` give `--from 14` and `--from 13`.
- **Fix (R2).** Right. **One correction:** after five refusals `escrow_on_paper` says "nothing is written to it yet, so move the home aside".
  Asked at step 13 or 14, tapes may have been written, by hand or by an older script. Say that only when the catalog has no written volume.
- **Class:** none by the letter. It is on home2's path and no command replaces an escrow key, so before the tag.

## K3. `--key` given the secret itself: CONFIRMED, and worse than written
- **Ran.** `restore unit --key AGE-SECRET-KEY-PQ-1...`: the whole secret on screen, in `--json`, and in the session log.
- **Not in the report: `tapectl status` then prints it** under "recent:", once for each such run, and in `status --json`, while the run is among the recent ones. That is a
  command people run weekly and paste into messages.
- Also echoed by `catalog rebuild --key`, `tenant add --adopt-key` and `init --operator-key`. Nothing in the database; the log does not record the
  command line (ran).
- **Fix (R4).** Right. One check before the path is opened, in both readers of `crypto/keys.rs`, covers those four. Check `key import`'s path too (not tested). No class.
- A log already written keeps the secret: the refusal cannot help there, so the release note should say to look.

## F2. A changed symbolic link: CONFIRMED
- **Ran.** The same version staged twice: `./link -> one`, then `./link -> two`; exit 0, no word. A changed file is refused as DIRTY.
- **Class.** None; no file's bytes are wrong. But two copies counted as one version can differ, against the rule that copies are identical.
- **Fix (R5).** Right, with care: compare the target only, not the link's time; use the same escaping as the snapshot (`staging/mod.rs`
  stores a target that is not UTF-8 as `\xfe...`), or a sound source is refused; NULL says nothing.

## DES-1. Settling an import without "rebuild first": CONFIRMED
- **Ran.** v3 on a tape, then an import of a backup that ends at v2. `audit`'s fix: `tapectl db settle-import`. The settle question does not mention rebuilding.
  `snapshot create` made another v3 and `stage create` staged it, both silent. `way_on` at the head returns the bare command (`marks.rs`, traced).
- **Fair.** The import's own closing lines say it clearly, once.
- **Class.** None: no false copy; a later rebuild names the conflict.
- **Fix (R6).** Right, but **its printed command, `tapectl catalog rebuild --device <DEVICE>`, is refused: `--from-volume` is required**
  (ran). Use the closing line's form: `catalog rebuild --from-volume --device <DEVICE> --key <KEY>`.

## What I could not check
A restore or a write by tapectl itself (no drive); any command on the head's own build; root. The states of F1, UX-1 and C-2 begin from rows, not from a real tape.
