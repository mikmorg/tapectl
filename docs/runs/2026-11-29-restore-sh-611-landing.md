# 2026-11-29: RESTORE.sh's fixes for #611 land on `master` (ADR-0012 item 313)

The CTO's go for item 313 was "Build, prove, land": fix every finding of #611 in the heir's
script before the tag, with C-4 (the final per-file check split across the machine's cores),
and move RESTORE.sh's pin in commits of its own. The tag stays the CTO's. This record is the
landing: what was built, how it was proven, what the independent reads found, and what is
left as found.

- **Landed:** `master` fast-forwarded from `b5578ff3` to
  `2cfe266b30028192a5b25675fb8f3021ffdc09d9`, the tip of the branch `s7-heirfix` (PR #614,
  61 commits), on 2026-11-29 about 06:20Z.
- **RESTORE.sh:** sha256 `60218f017920846641cab60119628e0d341427ce76f49c362e4bafae828b4552`,
  4,597 lines, 203,977 bytes. It was `b26d9595…` before the work (the candidate `7c53108e`).
- **Files changed** (item 314: RESTORE.sh, its tests and its pin, and the record): RESTORE.sh;
  `tests/heir_restore.rs`, `heir_restore_s6.rs`, `heir_orphans.rs`, `recorded_tape.rs`,
  `common/heir/mod.rs`; the pin in `tests/on_tape_golden.rs`; ADR-0012 items 313 to 321;
  `docs/design/volume-format-v3.md` §7.2 (DI-4). Plus one test fixture outside item 314's
  letter, below. No production line of tapectl outside RESTORE.sh changes. No other pin moves.
- **Host:** vm-desk1, mhvtl only (A1 and A2 ULT3580-TD8, A3 ULT3580-TD6). The production host
  and its drive were not touched.

## The pin moved six times, each in a commit of its own

`e3d94879` (the fixes of #611), `d901aed2` (D-4's follow-up), `a93f85f1` (the first read's
fixes), `4d5ec342` (the second read's fixes and C-4's deal by size), `fe7924e8` (the check
reads no list it did not make), `56230241` (a list cut inside its last row; the lists of what
was left out). Each changes one constant and cites item 313.

## The proof on the landed commit

The whole chain ran on `2cfe266b`, the commit that landed, from 04:33Z to 06:16Z.

| Leg | Result |
|---|---|
| `cargo fmt --check` | ok |
| `cargo clippy -D warnings`: gnu, musl, `--features research` | ok, ok, ok |
| `cargo test --no-fail-fast` | 4,976 passed, 0 failed, 31 ignored |
| `docs/man` and `docs/cli` regenerated | no drift |
| `scripts/check-docs.py` | 40 files, 0 findings |
| mhvtl gate (TD8 A2, TD6 A3) | **GREEN**, 84 of 84 checks, each judged by name |
| first-run reentry (A1) | **GREEN**, 35 checks, 0 failed |
| short seal `--mhvtl` (A3) | **PASS** |
| span `--mhvtl` (A3) | **PASS** |
| plaintext scan | **PASS** |
| lifecycle `--all` (A2) | **GREEN**, 487 checks: 472 passed, 0 failed, 15 skipped |
| `first-run.sh`'s rehearsal (step 12, A1) | **GREEN**; then stopped at step 13 as designed (exit 1: `--auto` refuses the first real write without the label typed) |
| u26 as uid 1000, no `--init`: `heir_restore`, `heir_orphans`, `heir_restore_s6`, `file1_as_written`, `recorded_tape` | 179, 4, 71, 14 and 7 passed, 0 failed (run twice: alone before the chain, and as its last leg) |
| CI on PR #614 at this commit (run 46224266050) | success |

Tools: age 1.1.1, GNU tar 1.35, rustc 1.94.1, a debug build. The heir tests added by the work
each printed `ok` by name, in the cargo run and in the container.

Logs on vm-desk1 (scratch, not kept): `/scratch/tapectl-u26/l3/heirfix-2cfe266b/`,
`/scratch/tapectl-u26/l3/heirfix-u26only-2cfe266b/`, the gate's
`/scratch/tapectl-gate/run-20261129-050659/`.

Each fix had a test seen failing on its parent commit before the fix. In the later rounds each
guard of the fix, taken out alone, was seen to turn a named test red (the mutant tables are in
the workers' reports, and the coordinator re-ran the counts' mutants without cargo).

## The coordinator's own runs on the scripts (no cargo)

Run on stand-in `mt` and `dd` with the real age and GNU tar, the recorded tape and the
review's damaged copies of it (`t1`, `t1b`, `t2`, `t3`, `t12` to `t15`).

- **The fixes against the candidate `7c53108e`**, on the script of 2026-11-27:
  - `--verify` of `t1` and `t1b` now fails the damaged file (DI-3);
  - a tenant restore of `t2` is complete with the right tree where it ended FATAL (DI-4);
  - an unreadable File 0 (`t12`) is a damaged File 0, and every mode works (DI-1);
  - `t14` gives a verdict where it gave none;
  - with the escrow key and `--all`, `t2` restores 3 units where the candidate said "2 unit(s)", one missing silently.
  - Every other tape and mode is as before.
- **Each later round against the one before it:** every output and every restored tree were the same. That was 54 whole restores of nine tapes in four modes, and 18 `--all` restores at 1 and 16 pieces. The only differences were the work directory's name and the states each round meant to change.
- **The split check, timed on vm-desk1** (16 cores, cold cache, under other builds' load), one piece against eight:
  - a mixed 8 GiB tree: 65.1 s against 12.3 s;
  - a large file every eighth row (4 GiB): 41.7 s against 4.6 s.
  
  The damaged file was the one listed in each run.
- **The last round's faults:**
  - The 60 states of a list cut inside its last row under a file-size limit (three awks, five shapes, 1 and 4 pieces, the signal at its default and ignored): all 60 end with a FATAL and no verdict. At the round's parent, 40 gave a wrong verdict. With both new counts taken out, the parent's 40 come back.
  - The left-out lists made unwritable between units (`t15`, 1 and 4 pieces): the truth, 6 damaged paths, where the parent listed 12.
  - On files that are really damaged, the new counts never fire: 63 runs over three awks, 1, 4 and 8 pieces and every branch of the check, the same as the parent.

## The independent reads

The go asks for an independent read of the fix's own diff. Each round got one, by an agent
(Claude Opus) that had not written the lines it read, with the stop rule that a finding of
Medium or worse IN the lines read stops the landing and goes to the CTO. There were six reads.
Each found something.

1. **Read 1** (F1 to F10), of the first fixes: fixed in the next round (`a93f85f1`), except F7
   and F8, recorded.
2. **Read 2** (G1 to G10), of the second half of the fixes: fixed (`4d5ec342`), except G5, G6,
   G8 and G10, recorded. It also found three defects older than the work, which "Fix all before
   tag" was read to cover (item 313): a file-table row with an empty field, the check's lists
   cut short in a full work directory, and a second signal during the cleanup.
3. **Read 3** (H1 to H6), of the fixes of F1 to F10: H1, a Medium (the seal marker's first check had no test that could fail), stopped the
   landing. **The CTO:** "Go ahead with your recommendation: add the two test cases for the
   first seal-claims check, and land the change on master once the final read and the proofs
   are clean. Leave the four lows recorded and unfixed." (`d260f10d`.)
4. **Read 4** (J1 to J7), of the fourth round: J1 (a check could read a list the unit before
   left in the work directory) and J5 (the cleanup's waits end only by themselves or by KILL)
   stopped it. **The CTO:** "Flow with both recommendations": one more round for J1 with a read
   of it alone, and the cleanup kept as it is (J5 ruled).
5. **Read 5** (K1 to K6), of that round alone: K1, a High IN its lines (an awk status above 128
   was left to the count, and a list cut inside its last row passed the count: a damaged file
   reported whole). It also found K2 (the same under BusyBox awk, older) and K3 (three lists outside the check read stale, older). **The CTO (2026-11-28):** "Go with the recommendation": one
   round that counts the lists' lines against the table's rows and makes the three lists each
   unit's own, a read of it alone, and a stopping rule: an older fault that needs the work
   directory to fail during a run is recorded for 2.0.1 and starts no further round.
6. **Read 6** (L1 to L5), of that round alone: no wrong result, and nothing older outside the
   stopping rule. L1 was Medium by the read's own rule: a guard no committed test could fail
   (the status let through after grep where a continued unit's list is read). By outcome it was
   Low. **The CTO (2026-11-29):** "Option 1: add the missing test, then land the RESTORE.sh
   fix. Go". The test leg is `1362ddf5`, seen green on the script and red with the guard
   loosened. The script did not change, so there was no further read. L2 (a sentence of item
   313 that overstated the fix) is corrected in `2cfe266b`.

## Corrections to the commits' own messages

The commits cannot be amended; the corrections are recorded here.
- **`d4389f3b`** says of its ten new tests "each but three seen failing" on its parent. Six fail there and four pass.
- **`b09c3b23`** says a failed write of the three lists ends the run by `die_io`. Under BusyBox awk a failed write of the list of the paths left out ends 0 and the list is short. That is older and stays, by the stopping rule (item 313's text is corrected).
- **`b62e0646` and `b09c3b23`** compile but fail `clippy -D warnings` on their own. `0b27faca` clears it before the pin.

## One fixture outside item 314's letter

`940a2df8`: `budget()`, in the tests of `src/volume/write.rs`, set a fill ceiling by a division,
and the budget made from it came to the figure asked or one byte under it, by the size of the
volume's own files. File 2 grew from 49 to 50 blocks of 4 KiB, and a test that holds the budget
to the figure then failed in most runs. The fixture now sets the ceiling that gives the figure
itself; no assertion changed. Its module ran 40 times in a row green after it. Disclosed to the
CTO and recorded in item 313.

## Left as found

Listed whole on #611, for 2.0.1 (#613) or later. By kind:
- **Older faults that need the work directory to fail during a run** (the stopping rule). The heaviest is in the merge of a continued unit's damaged-file list: its lists are written unchecked, and a failed open there can put the unit before's paths on a unit's list. Then:
  - three more lines that swallow a failed write;
  - BusyBox awk's 0 after a failed write;
  - a row altered inside its line with its newline kept, which no count sees.
- **Wordings:** `die_io`'s "full, or not writable" in contrived states (K4, L5); raw lines around the FATALs (K5); H2, H3, H5, J6.
- **Branches no test can fail, or tells only by the words:** H4, G5, L3, L4.
- **Signals and processes:**
  - a signal between starting a background job and recording its id (G6);
  - J7;
  - the cleanup's scrub after a FATAL (K6);
  - a fault of bash 5.2 itself;
  - bash older than 5.2, not measured.
- **Other:** F7, F8, G8, G10, H6, J4.

## What this run does not show

- **The real drive.** No run of this script on home2's drive is part of the landing. A one-against-many timing of the split check on home2 is owed before the tag (item 313).
- **A destination limited by one disk** for the split check.
- **The reads' own probes under uutils.** The committed tests ran under uutils as uid 1000; the reads' probes ran on GNU coreutils only.
- **bash before 5.2**, and a real transient full disk.
