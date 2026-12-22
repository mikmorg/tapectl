# Review 17, lens: design and architecture

Tree read: `.claude/worktrees/review16` (master e5d89f65). Branches r31-a, r31-b/r33-rebuild and
r32-heir were sized and spot-read, not reviewed. Binary run: `/scratch/tapectl-d343/review17/tapectl`
("2.4.0 (v2.4.0-936-g5989c3fc-dirty)"), only against throwaway homes. No tape drive: where a state
needed sealed volumes, I made the rows with sqlite3 and say so.

Each finding says **ran** (I ran it and quote the output), **traced** (read in code or docs, with
the line), or **judgement**.

---

## 1. Verdict

The design is fit for its purpose at its centre: a tape, a key and stock tools are the archive, and
I proved that again on the recorded 2.2.0 tape with nothing but `head`, `age` and `tar`. The risk
is no longer in the format. It is in three places around it: a heir script that doubled in five
weeks and is still changing days before it is frozen onto production tapes; one hop (encryption)
that nothing ever checks by decrypting; and a proof by someone other than the author, on the real
drive, that has been owed since 2026-11-12 and has been pushed behind seven releases no host runs.
The system is larger than its promise needs, and the surplus is where the review rounds keep
finding defects. **The one thing I would change: stop the review loop, tag, install on home2 and
run the drill (#548), and from that day treat RESTORE.sh as frozen except for a defect that makes a
sound tape restore wrong.**

---

## 2. What is good and should be kept

These are right. I would never reopen them.

1. **The tape does not need tapectl.** §2's promise is stated in three clauses, and the third says
   what the tape does *not* carry. That honesty is rare and it is what makes the size of the tool a
   cost and not a threat.
2. **A slice is whole tar members, compressed alone, encrypted alone** (items 283, 284). Ran, on
   `tests/fixtures/recorded-2.2.0`, with the front index and the escrow key and **no envelope**:
   `head -c SIZE file-0NN | age -d -i escrow.key > s.dec; tar -xf s.dec` gave rc 0 and 4, 2, 8, 4
   and 4 files for the five slices, the gzip and zstd ones included (GNU tar 1.35 detects them).
   Item 273's test ("what one slice gives the stock tools alone") holds on real bytes.
3. **The same ciphertext on every copy.** It gives a keyless verify, repair by hash, and a move to
   a new media generation without any key. It also has one cost: see DA-3.
4. **Plan first, seal last, no append, sealed is immutable** (ADR-0002, 0003, 0007). The seal's
   embedded copy of the front index and "refuse what you do not know, by name" (`requires`, §1.2)
   are the right way for a format to grow.
5. **The short seal, and every unit continuing at the warning** (item 288). It removed an opt-in
   and two kinds of tape. The rare path became the ordinary end of every full tape, so it is
   exercised every time. Keep it exactly as it is.
6. **The catalog holds claims; the tape corrects them** (ADR-0001). Only a hash mismatch
   quarantines; a drive error proves nothing about the medium.
7. **One permanent escrow recipient on every write, its secret never stored** (ADR-0005), and
   post-quantum hybrid keys (item 336). Ran: `init` printed the 77-character secret once; with
   age-keygen 1.3.2, `age-keygen -y | sha256sum` on it printed the sheet's FINGERPRINT exactly.
8. **The verdict of a restore is the per-file sha256**, never an exit status, and no zero-fill.
9. **Byte pins only the owner moves, and recorded tapes never re-recorded.**
10. **Consent tiers with no flag past a last copy, and the floor read again at the commit.**
11. **Two readers written apart**, each the other's check on what the format means.
12. **The contact runner, the tape map and the Store seam** with one chain walk shared by the real
    store and the test store. These are deep modules with small faces.

---

## 3. Findings, most important first

### DA-1. The review loop cannot end by its own rule, and it stands in front of the only proof that matters

- **Claim.** The stop rule is "one clean round" (item 346). Round 16 found about 50 defects, "none
  called a release blocker", and the draft of item 369 says "Not a clean round, so another follows".
  A rule that does not tell a blocker from a nit never stops on a tree this size.
- **Evidence (traced, counted).**
  - Confirmed findings per round: 57, 32, 14, 14 (items 347, 352, 353, 354); round 15 brought 27
    questions and then 22 and 28 more from the reviews of its own fixes (items 365 to 367); round
    16 about 50 (`adr-369-draft.md`). The count is not falling.
  - Since the loop began on 2026-12-13: 695 commits; `git diff --shortstat` over `src tests
    scripts` says 68,077 insertions and 32,337 deletions. The binary calls itself
    `v2.4.0-936-g5989c3fc`: 936 commits past a tag that is twelve days old.
  - `docs/handoff.md:3-13`: "`v2.1.1`, `v2.2.0`, `v2.3.0` and `v2.4.0` are tagged as tested
    releases that no host installs". home2 still runs 1.9.2 and its two cartridges are "test
    articles". The last real-drive run record is `docs/runs/2026-11-24-2.0.0-real-drive.md`.
    Post-quantum keys, 1,239 commits and a heir script twice the size have come since.
  - #548 (the drill: a whole-tape restore with the kit's keys, File 1's steps on a real cartridge,
    by someone who is not the operator) is open and labelled high. The 2026-11-12 intent review
    asked for it "before anything else is built" (its D4).
- **Why it is a design matter.** Every round is the same kind of reader as the author. The drill
  and the real drive are the two checks that are not. Each further round also changes the thing the
  drill will prove (DA-2), so the proof gets less current the longer it waits.
- **Who meets it.** The household: its data has no production copy in the format being perfected.
  The owner: weeks of rulings, most of them "ratify all".
- **Severity.** Fix before production data (it is a decision, and it comes first).
- **Cost.** Nothing to build. The drill is days of the owner's time.
- **Owner's decision.** Yes: it amends item 346. Proposed rule: a round is clean when it finds no
  defect of three classes (a false COMPLETE or a false "copy"; a tape or catalog state with no way
  out; a refusal of a sound tape). Round 16 had a handful of those and they are being fixed.
  Everything else is filed and does not hold a tag. Then: land r31 to r34, tag, home2, #548.

### DA-2. RESTORE.sh has not converged, and it does more than the promise asks of it

- **Claim.** The one program that can never be patched is the one changing fastest, and most of its
  growth serves three conveniences that §2 does not promise.
- **Evidence (ran `git`, traced).**
  - Lines of `src/volume/heir/RESTORE.sh` by date: 3,225 (11-19), 4,190 (11-26), 4,672 (12-01),
    4,770 (12-08), 5,190 (12-13), 5,266 (12-18), **6,265** (12-22), **6,546** on `r32-heir`. 124
    commits to the file since 11-19, 44 since 12-13. 225 functions, 15 `trap` lines.
  - Its pin moved four times on 12-21 and 12-22 (items 366 to 368: 254,682 to 294,718 bytes), item
    368 called that "the final move", and Q-PIN5 moves it a fifth time (308,482 bytes).
  - By region: whole-unit restore 1,668 lines (:2775-4443), named paths and the repair 1,122
    (:4443-5565), the cross-volume index 684, the next-cartridge prompt 400, the way out 327, the
    read-ahead 223.
  - Round 16's seven heir-core findings (H1 to H7) are all in the same place: a run that continues
    from a list, the repair, `--overwrite`, `--no-file-check`, and modes of folders. `r32-rulings.md`
    says of it: "the mode-keeping code that has regressed in every round". Nearly every "Filed, not
    built" line of items 366 to 368 is there too.
- **Is it the design's fault? Yes (judgement).** §2 promises: every unit restorable with a key and
  stock tools. That needs one write mode: whole units into an empty directory, a true list of what
  is missing, and "run it again into a new directory". The script instead also (a) continues an
  earlier run in place from the damaged-file list, (b) repairs in place from another copy and
  restores named paths, and (c) keeps and gives back folder modes on read-only roots across
  stopped runs. Each multiplies the others' states (first run or continuing; list there or not;
  root read-only or not; tar ended, killed or signalled; three tars, three awks, GNU or uutils).
  The findings come from the products of those states, not from the reading of a tape.
- **Not done from earlier reviews and still right.** 2026-11-12 improvement 9 (a core script and a
  second file for repair) and 2026-11-26 R2 (a ceiling and an admission rule). Item 318 ruled "no
  new mode" but a fix may add lines, and it added 2,400.
- **Who meets it.** The heir, in 2040, on an OS whose `tail`, `awk` and `bash` are not today's. It
  already met a changed substrate twice in one month (items 145, 184).
- **Severity.** Fix before production data, for the part that is a rule. Fix this year for the split.
- **Cost.** The rule: hours. The split: weeks, at the next on-tape authorization.
- **Owner's decision.** Yes (pin, File 2's contents).
- **What I would do.**
  1. Now: land Q-PIN5, then write the rule down: after 2.5.0 the script moves only for a defect that
     makes a sound tape restore wrong, falsely COMPLETE, or not at all. Metadata niceties on a
     second run, hints and wording do not move it. They go to the kit's tapectl and to the docs.
  2. At the next authorization: File 2 becomes the core (`--info`, `--verify`, whole units into an
     empty directory, the cartridge prompt, the per-file check, `--list`). Continuing in place, the
     in-place repair, `--path`, `--overwrite`, the index modes and the read-ahead leave the tape and
     live in the kit's tapectl, which has each of them in Rust with tests. By position alone that
     is over 2,000 lines (paths and the repair 1,122, the index 684, the read-ahead 223), before the
     continuation and mode-keeping code inside the whole-unit region is counted.
  3. Until then, File 1 already tells the heir the kit carries a newer script. Good; keep saying it.

### DA-3. Nothing ever decrypts what staging encrypts, and the same ciphertext goes on every copy

- **Claim.** One hop of the pipeline has no check, and a fault there is on every copy and passes
  every verify for ever.
- **Evidence (traced).** In production code `age::Decryptor` appears in three places only:
  `src/volume/envelope.rs:303`, `src/volume/rebuild.rs:1650` and `src/crypto/chunks.rs:205` (the
  restore reader). None is in `src/staging/` or the write path; the decrypt calls in
  `staging/archive.rs:1256` and `staging/files.rs:1183, 1501` are tests. Compression has the check
  this hop lacks (`volume-format-v3.md` §3.5, "The check at staging": decode and compare with
  `sha256_plain`). Confirm and verify compare ciphertext hashes only (§6). #548 says the same of
  the tapes: "nothing decrypts what was encrypted".
- **How it goes wrong.** A bit flipped in the buffer after `sha256_plain` is taken and before the
  AEAD; or a defect in the age crate's `pq` module, which "has had no independent audit"
  (`docs/design/threat-model.md` §1). `sha256_encrypted` is then the hash of wrong ciphertext, so
  the chain, confirm, `volume verify`, RESTORE.sh `--verify` and every copy agree. The first reader
  to notice is a restore, possibly the heir's. The drill samples one tape on one day; it is not a
  check on each staging.
- **Defended in depth?** No. This is the only hop between the source and the shelf with one layer.
- **Who meets it.** Operator or heir, at the worst time.
- **Severity.** Fix before any production unit becomes tape-only; fix this year at the latest.
- **Cost.** Days. After a slice is sealed, read it back from staging, decrypt it with the operator
  identity on the host, decompress, compare with `sha256_plain`. It proves the payload and the
  operator's stanza; it cannot prove the escrow stanza (the paper check and the drill do that).
- **Owner's decision.** Yes: `pass_budget` moves (one more read of staging and one decrypt pass),
  and staging gets slower. A cheaper second-best with no pin: `volume verify --decrypt`, a restore
  to nowhere with the operator key, run once per stage set before its staging is released.

### DA-4. `unit mark-tape-only` says yes on tapes that were never read back, with no question

- **Claim.** The one act that lets the source be deleted counts copies the catalog has never seen
  read, and asks nothing.
- **Evidence (ran; the four sealed volumes and their `completed` writes with `write_verified = 0`
  were inserted with sqlite3, the unit was really staged).**
  ```
  $ tapectl unit mark-tape-only u1 </dev/null          # no --yes, no --force, no terminal
  unit "u1" marked tape-only (4 copies, 2 locations)
    version 1 of 1 current versions has the fewest copies: 4
    coverage for unit "u1" rests on 4 copies; weakest is V4, never verified
  ```
  `audit` in the same home: "0 violations", with `no_full_verify` for all four volumes,
  `escrow_kit_missing` and `drill_age` as warnings. `--dry-run` is refused for this command.
- **Why.** ADR-0004: evidence age is shown, never a gate. The default write confirm reads the seal
  and the front index, not the data (item 1 of 2026-10-06; item 161 kept it). Both are ruled. I
  disagree for this one act: "never read" is not an age, it is no evidence, and with DA-3 it means
  no byte of the only remaining copies was ever read by anything but the drive's own head.
- **Who meets it.** The operator in the bulk campaign, using plain `volume write` or `collection
  run` instead of the installer's `--full-confirm`.
- **Severity.** Fix before production data becomes tape-only.
- **Cost.** Hours to a day: for the tape-only floors only, a copy counts when its write was fully
  read back or a full verify passed (`write_verified`, or `coverage::slice_read_back_holder`, which
  `volume rewrite` already uses, `src/policy/coverage.rs:2885`).
- **Owner's decision.** Yes (it amends ADR-0004 for one command). Also worth a ruling: every
  documented flow passes `--full-confirm`, so the default is the tier nobody is told to use. I
  would make the full readback the default and `--quick-confirm` the opt-down.

### DA-5. A volume that is not in a tape drive has no reader but the hand steps

- **Claim.** The format is medium-independent; both readers are bound to `/dev/nstN`. The two cases
  where an heir has files instead of a tape are exactly the hard ones.
- **Evidence.**
  - Ran: `tapectl restore unit --help` offers `--from` (a label) and `--device`; `catalog rebuild`
    needs `--from-volume --device`. Traced: `RESTORE.sh:88` `DEVICE="${TAPE_DEVICE:-/dev/nst0}"`
    and no directory source. `Store` has two implementations, `TapeStore` and `MemStore`
    (`src/store.rs:2633`, `:3138`); the recorded-tape tests load the files into a MemStore
    (`tests/common/recorded/mod.rs:486`).
  - `docs/operator-guide.md:2583`: the deposit's `rclone` and `aws` lines "were **not** run when
    this was written"; the way back (:2690-2790) is by hand, slice by slice, or a write-back to a
    blank cartridge, which needs the drive the deposit was meant to replace.
  - `docs/keys-and-recovery.md:1401` and File 1 (`src/volume/layout.rs:456`) tell the heir a
    data-recovery firm can copy the tape. The firm hands back files. Nothing reads them.
- **Who meets it.** The heir with no working LTO-6 or LTO-7 drive; the operator after a fire with
  only a deposit. 6,500 lines of script serve the easy case and none serve this one.
- **Severity.** Fix this year (before any deposit is relied on).
- **Cost.** Days: a read-only directory store over `restore raw-volume`'s output, behind the
  existing trait (`RestoreDrive::over` already takes a `Store`, `restore/request.rs:173`), and
  `--from-dir DIR` on `restore unit|volume|file` and `catalog rebuild`. No on-tape byte. For the
  script, a `TAPE_DIR` source belongs to DA-2's split.
- **Owner's decision.** A flag: yes. It is also the only way to drill a deposit.

### DA-6. What names a version on tape is a number the catalog mints; the stop-gap for a restored catalog is a paragraph

- **Known as CP-1 and CP-2; r33 (Q-REB1, Q-REB2) builds the rebuild's comparison. I think the
  ruling is right and one level too low.**
- **Evidence (traced).** `snapshots` has `UNIQUE(unit_id, version)` and no uuid and no content hash
  (`001_baseline.sql`); the tape names a staging by unit uuid, `snapshot_version` and
  `stage_set_id`, a SQLite row id that is even in a member's file name (§1.6, §1.9). File 1 tells
  the heir: "A unit that appears at the same version AND with the same unit uuid on two tapes ...
  they are the same content" (`layout.rs:1687`). After `db import` of an older backup that sentence
  can be false on tapes that exist for ever. r31's fix for the window is text in the runbooks;
  Q-IMP (a) lists the volumes an import returns to service only "when the live catalog opens",
  which after a lost host it does not.
- **What I would add.**
  1. Now, no schema change: on master `db import` leaves no mark in the catalog it installs
     (`src/db/maintenance.rs:489-640` copies, renames and prints; the file's only event is
     `db_fsck_repair`). Let it write one `events` row, as r33 does for its conflicts. While that
     row is newer than the operator's word that every tape written or given up since the backup
     has been rebuilt or accounted for, `snapshot create`, `stage create`, the retire family and
     `cartridge erase` refuse and name the one command that gives that word. A gate, not a
     paragraph. Days.
  2. In Q-PIN5, since File 1 moves anyway: that sentence should say the two tapes hold the same
     content when their slice hashes agree, which is what the script itself trusts (§5.3 R8).
  3. At the next authorization: one additive MANIFEST key, the sha256 of the staging's file table.
     Rule 3 of §1.2 lets a reader ignore it. It names a version by content for good.
- **Who meets it.** The operator after a lost host; the heir sorting a box.
- **Severity.** 1 and 2: fix before production data. 3: nice to have.
- **Owner's decision.** Yes (a refusal; File 1 text; a format key).

### DA-7. The design says how to survive a fire, and not how to get through thirty years

- **Claim.** No document says what the custodian does in year 5, 10 or 20.
- **Evidence (ran `grep`).** `grep -i migrat docs/operator-guide.md docs/concepts.md
  docs/keys-and-recovery.md` finds one unrelated line. No text names a spare drive, a drive's
  death, or when to move to a new generation. The pieces exist: `volume read-slices` then `volume
  write` carries ciphertext to new media with no key; ADR-0010 makes generation a cartridge
  property; the kit carries a static tapectl and a pinned age. Nobody is told to use them on a date.
- **What ages, and what the design answers:**
  | Thing | Risk in 10 to 30 years | Answered? |
  |---|---|---|
  | LTO-6 media | fine on the shelf | yes |
  | A drive that reads LTO-6 (LTO-6 or LTO-7 only) | the real limit; used market only | File 1 warns the heir; no plan for the operator |
  | The one HP drive | writes out of tolerance, every tape shares it (#549) | deferred by item 251 |
  | bash, awk, coreutils under a 6,500-line script | already broke twice on uutils | kit's script and tapectl; DA-2 |
  | age | one small project; 1.3 is newer than today's distros carry | kit carries v1.3.2 static, linux/amd64 only |
  | ML-KEM-768 + X25519, SHA-256, ChaCha20-Poly1305 | sound; hybrid floor | yes |
  | GNU tar pax | the safest choice there is | yes |
  | The static tapectl in the kit | x86-64 Linux ABI: good for decades | never re-tested on a newer OS |
  | The escrow paper | ink, fire, one hand copy | two places; the drill proves it once |
- **Severity.** Fix this year.
- **Cost.** One or two days of writing, no code: a two-page "custodian's calendar" in the operator
  guide and on the kit's sheet. Yearly: one full verify per copy set, the drill, the kit. Every
  five years: run the kit's tapectl and age on a current OS; read one tape in a second drive. At a
  named trigger (the last drive generation that reads the media leaves the new market, or the
  spare is gone): read-slices and write to the current generation.
- **Owner's decision.** I disagree with item 251 in one respect only: a second drive need not gate
  production, but one tape should be read in a second drive before the first unit goes tape-only.

### DA-8. File 1's last resort says there is no way when the format gives one

- **Claim.** "When no envelope reads ... this guide gives no way to assemble the slices without it"
  (`src/volume/layout.rs:2448`, still so on `r32-heir`). The format's best property contradicts it.
- **Evidence (ran).** See §2 item 2: with the front index and a key, each slice alone restored its
  files, no MANIFEST, no file table. A unit's first slice holds its root and, near the start, its
  `.tapectl-unit.toml` (it was in the first slice I opened), and one staging's slices are
  contiguous and in order (§1), so even the grouping into units can be read off the tape. Only a long file's run needs its neighbours joined, and no per-file check is
  possible.
- **Who meets it.** The heir whose envelopes are both bad (they sit within a few megabytes of each
  other at the start of the tape, see §5).
- **Severity.** Fix before production data, only because File 1's pin is moving this week.
- **Cost.** Hours: ten lines of File 1 and a `file1_as_written` test that runs them.
- **Owner's decision.** Yes (File 1 text, inside Q-PIN5).

### DA-9. The catalog has no seam; its interface is the schema

- **Claim.** This is the structural cause of the "rule decided twice" class (ARCH-2, ARCH-3, T11,
  T12, the retire family's history, CP-2).
- **Evidence (counted, a line scan).** About 1,200 SQL call sites in 107 production files; 199 of
  them (17%) are in `src/db/`. `src/volume/` has 362 and `src/cli/` 235. The 2026-11-26 review
  counted 85 caller files. The answer so far has been tests that scan production source for a
  predicate (`tests/coverage_owns_volume_status.rs`, `tape_map_owns_its_reads.rs`), which hold a
  rule after the fact instead of making the wrong call impossible.
- **Severity.** Fix this year, after the drill. Not now: it is exactly the churn DA-1 argues against.
- **Cost.** Weeks. Not a repository layer. Only this: each status column (`volumes.status`,
  `observed_condition`, `writes.status`, `snapshots.status`, `cartridges.status`) has one module
  that writes it, with one function per transition that restates what it read (item 331's shape,
  already built for the retire family).
- **Owner's decision.** No.

### DA-10. The record is written as amendments, and its gatherings are already stale

- **Evidence (traced).** `docs/design/layout-session.md` (918 lines) is Layout 2's text with a
  Layout 3 section on top that says which paragraphs below it replaces; it still describes `cut`,
  `may_span` and migrations 038 and 039 in 17 places, none of which exists.
  `docs/design/threat-model.md:11` names `volume-format-v2.md` as the normative format and its
  party table gives the heir `dar`. ADR-0017 (2026-12-04) says the escrow key "is one X25519
  identity"; item 336 made it post-quantum three days later. ADR-0012 is 5,919 lines and 369
  items; `src/` cites "item N" about 2,765 times.
- **Who meets it.** The maintainer, and any agent told to read it. A reader who trusts the page in
  front of him gets Layout 2's write session.
- **Severity.** Fix this year. **Cost.** Days: rewrite those two design documents as the current
  state; close ADR-0012 at the tag and rule in topic records from then on (2026-11-12 improvement
  10, never done). **Owner's decision.** No.

### DA-11. A failed job reaches nobody, by ruling

- **Evidence (traced).** Item 250: "By this ruling a failed scheduled job reaches nobody until such
  a tool exists." No `OnFailure=` in `contrib/` or `scripts/`; the ping URL is a hand-made drop-in.
- **Why I would reopen it.** The intent statement names future-self failure as a threat. Every
  clock the design has (`verify_age`, `drill_age`, `escrow_kit_stale`, `collection_unsynced`) is
  read only when someone runs `audit`. Over decades, silence is the likeliest failure of all, and
  the reporting tool "on top" does not exist.
- **Severity.** Fix this year. **Cost.** Hours: the installer asks for a mail address or ping URL
  once and writes the drop-in. **Owner's decision.** Yes (it reverses item 250).

---

## 4. What I would cut, simplify or stop

| What | What it costs to keep |
|---|---|
| **The review loop as defined** (DA-1) | 695 commits and 100,000 changed lines in nine days; a tag that recedes; the owner's rulings by the dozen |
| **In-place continuation, in-place repair, `--path`, `--overwrite` in the on-tape script** (DA-2) | where every round's heir findings are; carried by every tape for ever |
| **`volume rewrite`** | already ruled out after the drill (item 365 Q24). I agree. It is the one command that erases a last copy by design; make its removal the first change after the tag |
| **Adding example tests as the answer to a finding** | see below |
| **Remedy text that prescribes a state-changing command** | by my count of round 16's titles, about 22 of 55 findings were a hint, message or document that was false or named a command that fails. Each printed remedy is a claim that must stay true in every state. Name the command that *shows* the state (`status`, `volume info`), and prescribe less |
| **Six knobs for "how many copies, where"** (`min_copies`, `min_locations`, `copies_at`, `required_locations`, `warehouse_copies`, the tape-only multiplier) | ran: a fresh `config.toml` says `min_locations = 2`, and `audit` is silent on two copies in one place, because the key binds tape-only units alone. Both installers now write `copies_at`, which is the real control. One map and one multiplier would do; a rename is a minor version, so after the drill |
| **Operator text by the thousand lines** (operator guide 4,736, troubleshooting 3,962, File 1 1,922) | every line is checked by nobody or by a harness that must be fed. One person needs the routine on one page |
| **`research`, `pipeline_trace.rs`, the overlapping reports** | already deferred by ruling; agree |

**On the ratio of test and harness code to product.** By a line scan: about 170,000 lines of
production Rust (roughly 105,000 without comments), 195,000 of in-module tests, 86,000 under
`tests/`, about 20,000 of harness scripts. RESTORE.sh's 6,265 lines have 21,500 lines of tests and
3,500 of harness. That is about 2.8 lines of proof for each line of code.

What it buys: nothing ruled is skipped; a generated byte cannot move unseen; a real tape of two
past releases is read by every build. Keep the pins, the recorded tapes, the gate and the budgets.

What it does not buy: each round still confirms 14 to 57 defects that 5,887 passing tests did not
see. The tests are examples written by the author of the code, and many pin a message or an exit
code. That makes every change wider (`r32-rulings.md`: "for EVERY changed exit code, JSON value,
key or message, grep scripts/ ... and fix the reader in the same commit"), which is why a fix
round adds thousands of lines. The two places that keep regressing are state machines (the
script's run states; the restore's tar deaths), and r32 had to ask a worker to "FIRST write the
state table" by hand. That table should be the test: one table-driven suite that crosses the
states, in place of the next hundred examples. After the drill.

---

## 5. The questions, answered plainly

- **Never reopen:** §2's twelve.
- **Most risk of silent loss or an unrestorable tape, and its defence:**
  | Risk | Layers today | Verdict |
  |---|---|---|
  | Wrong bytes encrypted, same on every copy | none after the plaintext hash | **one layer short (DA-3)** |
  | Source deleted on unread tapes | a warning after the fact | **one layer short (DA-4)** |
  | A restored old catalog counts dead copies or reuses a version | r33's comparison; a runbook | thin (DA-6) |
  | The heir's script wrong on a future OS | kit's script, kit's tapectl, File 1 by hand, slice alone | deep, if the script stops moving (DA-2) |
  | Envelopes lost | backup copy, other copy's envelopes, kit catalogue, slice alone (unsaid: DA-8) | deep |
  | Tape ends early | short seal, range, per-slice coverage | deep and exercised |
  | A drive that writes badly | none; one drive ever | open (#549) |
  | Escrow paper wrong | fingerprint check (ran), the drill (not run) | waits on DA-1 |
- **More complex than the promise needs:** the heir script's conveniences; the policy knobs; the
  observation and report surface; the operator text. The cost shows in where findings land.
- **Single points of failure:** one drive (and no second-drive read); one host holding the catalog,
  its backups (another array, same machine) and every secret but the paper; one paper secret, which
  after a fire is the only key to the data *and* to the kit's catalogue; one script on each tape;
  one maintainer, softened by the tapes not needing the tool; and, today, zero drills.
- **Ages badly:** the drive first, the shell second, a single-vendor `age` binary third. DA-7.
- **Starting again, knowing what the ADR knows:** the same format. A core script half the size or
  less, with everything else in the kit. A content hash naming each version on tape. A decrypt
  check at staging. A full readback by default. A directory reader from day one, so that tape is
  one store of two. One policy map. And the drill on the first tape, before the second feature.
  Still worth doing now: the rule in DA-2, DA-3, DA-4, DA-5, DA-6 (1) and (2), DA-7, DA-8.

---

## 6. What I could not check, and what I would check next

- **No drive.** Nothing here ran on tape. DA-4's volumes are sqlite3 rows; DA-8's slices are the
  recorded fixture's files.
- **The fix branches** (r31-a, r31-b/r33-rebuild, r32-heir): sized and grepped only. I did not
  check whether any of DA-3 to DA-8 is touched there; DA-8's sentence is unchanged on r32-heir.
- **Not traced:** `session.rs`'s catalog transitions; `policy/coverage.rs`'s SQL; the rewrite;
  crash points. I relied on the 12-08 and 12-09 reviews' kill-point reads and round 16's.
- **DA-3's cost** (the time a decrypt pass adds to `stage create`) is not measured.
- **A judgement I could not test:** an envelope and its backup are a few megabytes apart at the
  start of the tape (§1.3). I believe one bad stretch of tape can take both, since a drive spreads
  a few megabytes over one short length; the backup then defends against a bad block, not a bad
  place. The other copy's envelopes and DA-8 cover it. If the owner wants more, a second backup
  written just before the seal is a format change to weigh, not a recommendation.
- **Not run:** `key escrow-kit`, the kit's tapectl on another OS, RESTORE.sh on a damaged tape.
- **Next, in order:** the drill; one tape in a second drive; a measured prototype of DA-3; the
  state table for RESTORE.sh's runs as a test.

**Housekeeping.** I never ran `tapectl setup`. I checked: no `tapectl-*` unit in
`~/.config/systemd/user/` and no `~/tapectl-backups`. Before I made my own directory I ran `--help`,
`status`, one read-only sqlite3 query and one `init` (refused: "already initialized") against the
shared `scratchpad/home` of another reviewer; nothing there was changed. My own work was in
`scratchpad/design/`, removed at the end.
