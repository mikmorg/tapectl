# Review 18, lens: design and architecture

Tree read: the 2.5.0 candidate at 738756e6. Program run: the build of 746f7fd1 (three "ran" results
below depend on it; each was read again in the source of 738756e6). No tape drive. "Ran" = I ran it and
quote it; "traced" = read in the code; "judgement" = mine.

## 1. Verdict

The design is fit for its purpose. A tape, a key and stock tools are the archive, and I proved it again
by hand on the recorded 2.2.0 tape. The biggest hole of the last review (nothing ever decrypted what
staging encrypted) is closed, in the right place and honestly described. Nothing in my lens blocks
2.5.0. What is left is around the new work: the import mark covers one of the two dangers it was made
for, envelopes do not get the check slices now get, and no build is held to reading a tape 2.5.0
writes. **The one thing I would change: record a 2.5.0 tape, with a range and an exclusion on it, as the
third fixture before the first production tape is written.**

## 2. What is good and should be kept

- **The format opens with stock tools alone (ran).** On `tests/fixtures/recorded-2.2.0`, with only
  `tr`, `head`, `awk`, `sha256sum`, `age` 1.3.2, GNU tar 1.35, `gzip` and `zstd`: File 3's hash equals
  the seal's; all 14 listed files match File 3; the escrow and operator keys open every envelope, each
  tenant's key only its own; the three units restore, and all 14 + 4 + 4 files pass the file table's
  sha256. One middle slice given alone to `tar` lists two whole files. No RESTORE.sh, no tapectl.
- **Growth of the format.** `requires` refuses by name what would be misread; keys it does not name are
  ignored. 2.5.0 used it as meant: only additive keys, no fence. I ran the manifest selectors of the
  2.2.0 tape's own script and of today's on a block with the new keys and a `[[units.left_out]]` table
  whose pattern reads `name = *.iso`: the same lines as without them.
- **"Not recorded is never guessed" (§1.4, §1.9).** The right rule for a fact added late.
  `tapectl_version` per staging is the fact most worth having: it will say which tapes a staging bug hit.
- **The decrypt check at staging** (`src/staging/reread.rs`, `src/crypto/sealing.rs`).
  - It proves: the very blocks that go to the file and to `sha256_encrypted` decrypt, decode and hash to
    the cut; the header has one stanza for each recipient; each secret on the host yields the same file
    key (compared, not assumed).
  - The place is right: before the slice is kept, in memory, no plaintext on disk, no key needed for the
    payload. A check after staging would read the disk again; one at the write would be too late.
  - It says what it does not prove (the escrow stanza). Ran: `stage info` prints "opened with 4 of its 5
    keys; not proved: ... (the escrow key: its secret is on paper)". A swapped key file refuses before
    the source is read; a missing one is a NOTE. The real `age` opened the staged slice.
- **`src/destructive/`.** Plan, then apply; the floor read again inside the transaction; every write
  restates the status it read. Every file is short enough to read in one sitting. This is the shape the
  rest of the program should grow towards.
- **Marks.** One table, one module, one open mark for one thing, settled by a word and not worked out
  from a log. Much better than the `events` row I would have accepted. CONTEXT.md has the words.
- **`policy::coverage` really is the one owner of what a copy is.** The scan tests hold it, name each
  exemption with a reason, and fail on a stale one. `sound()` was added beside `eligible()` without
  moving any count, which is right.
- **Checked and found sound:** the 370 draft files "`stage clean` and the automatic release count
  returned volumes as copies". I tested whether that is really class 2 (data deleted without consent).
  It is not: the retire family refuses the last copy and never counts staging as one, so I found no
  ordinary way for staged slices to be the only copy while a returned volume meets the floor. Its filed
  priority is right.

## 3. The 2026-12-22 points of this lens

| Point | State |
|---|---|
| DA-1 the review loop's end | Rule done (three classes). The drill and the real drive are still owed: the last real-drive records are of November 2026, before post-quantum keys. Still first. |
| DA-2 RESTORE.sh | Freeze ruled. It grew from 6,265 to 6,674 lines (314,127 bytes) before it. The split into a core and a kit part is not done; still right for the next on-tape change, not now. |
| DA-3 nothing decrypts | Done for slices. Not for envelopes: DES-3. |
| DA-4 tape-only on unread tapes | Half: `docs/before-tape-only.md` asks for it, the command does not. The page says tapectl "cannot check the rest", but whether each copy was read back in full IS in the catalog (`audit`'s `no_full_verify` reads it). One more fact in the consent, hours. Decide it before the first tape-only unit, as filed. |
| DA-5 no reader for a dumped volume | Not done; ruled for 2.5.1. Keep that date: it is the only reader an heir without a drive can have. |
| DA-6 version numbers after an import | Half: the mark exists; see DES-1. File 1's sentence is corrected. A content hash of a version on tape: not done, nice to have. |
| DA-7 a custodian's calendar | Not done, filed. A page of writing; this year. |
| DA-8 File 1's last resort | Done, and tested as written. |
| DA-9 status columns with one writer | Half: the retire family. Elsewhere not. See DES-6. |
| DA-10 stale records | Not done, and worse: DES-4. |
| DA-11 a failed job reaches nobody | Half: pings in the hand-off for home2. A `tapectl setup` install still sends none, and its page says so. |

## 4. Findings

### DES-1. The import mark covers one danger of an old backup and drops the other
- **Claim.** `db import` names two dangers: a tape given up counts again, and "a version made now can
  take a number a later tape already holds". Only the first is in the mark, `audit`, `db settle-import`
  or any command. After an import that brought no volume back, the printed fix is just "settle it".
- **Evidence (ran, 746f7fd1; then traced at 738756e6).** Snapshot v2; `db backup`; change a file,
  `snapshot create` and `stage create` make v3; `db import` of the backup; change the file again:
  `snapshot create` says "snapshot created: photos v3", `stage create` stages it, neither says a word.
  Two different v3 of one unit uuid now exist. `audit`: "the import is not settled: no volume it
  brought back into service counts as a copy now", `fix: tapectl db settle-import`. `db settle-import
  --yes`: "settled 1 import", and the warning is gone. No step after the import itself says "rebuild
  from the tapes written since".
  Source: `UnsettledImports::way_on` (`src/db/marks.rs`) returns the bare command when nothing came
  back; no use of the marks in `src/staging/mod.rs`, `src/cli/snapshot.rs` (outside a test) or
  `src/collection/`; the warning is one closing line (`src/db/maintenance.rs:1217-1229`).
  `returned_to_service_by` compares both catalogs and reports volumes only the backup has
  (`unrecorded`), never those only the replaced catalog has, which are exactly the tapes to rebuild from.
- **How it is met.** The operator puts back last week's backup after a bad day, reads `audit` the next
  morning, follows its fix, runs `collection run`. If a tape was written in that week, two tapes say
  "same unit, same version" for ever with different content.
- **Harm, bounded.** No false copy: a later `catalog rebuild` finds the conflict and does not count the
  second tape; readers join tapes by hash. But it cannot be undone on tape, and an heir sorts it by hand.
- **Who, when.** Operator, after any import. **Severity:** fix before production data.
- **Smallest fix.** (a) `way_on` and the settle question always begin with "rebuild from every tape
  written since the backup"; hours. (b) Name those tapes: the sealed volumes the replaced catalog has
  and the imported one lacks, kept in the import's record; about a day, no schema change. (c)
  `snapshot create` and `collection run` print one NOTE while an import is open.
- **Owner decides:** only whether (c) should ask instead of telling.

### DES-2. No build is held to reading a 2.5.0 tape, nor any tape that ends as a full tape ends
- **Claim.** The recorded tapes are the only proof that a LATER build reads what an EARLIER one wrote.
  They stop at 2.2.0, and both are whole units under a full seal.
- **Evidence (traced).** `tests/fixtures/` has `recorded-2.0.0` and `recorded-2.2.0` only. 2.5.0 adds
  MANIFEST keys, a table and six columns in `catalog.db`, and nanosecond times. `on_tape_golden.rs` pins the
  texts, but nothing pins `catalog.db`: its schema is held to the main catalog's columns
  (`the_on_tape_schema_is_the_catalogs_own`, `src/db/ontape_catalog.rs:1292`), so writer and reader can
  move together and stay green. The fixture's README: "No short-sealed tape was recorded". Yet by items
  288 and 289 a range is how every full production tape ends. The recorder's source trees exclude
  nothing, so even a new recording would not carry a left-out list. I found no plan or issue for one.
- **How it is met.** A maintainer changes the reader in 2.7; every test passes; the first production
  tapes rebuild with a refusal or silently without the facts. Found at a disaster.
- **Severity:** fix before production data. **Fix:** after the tag, run
  `scripts/record-recorded-tape.sh` with one excluded pattern added, plus a small two-tape span. The
  script's note says a real short seal is too large to keep; a planned range under a full seal should
  be small (on a drive with no `post_warning_bytes` the plan stops inside a unit at the fill ceiling, so a
  small `capacity_override` gives one; judgement, not tried), and needs the same range reading but for the short seal itself. **Cost:** a day, on mhvtl. **Owner decides:** yes (a new recorded tape is his word).

### DES-3. Envelopes are sealed and never opened, and the backup is the same bytes
- **Claim.** The reason given for the slices' check holds for envelopes, and they do not have it.
- **Evidence.** Traced: `materialize_envelope_streaming_inner` (`src/volume/build.rs`, from :1337)
  hashes the ciphertext and returns; the only decrypts in that file are tests; `volume::envelope`'s
  opener is called in production by `catalog rebuild` alone, never by the write, confirm or verify.
  Ran on the recorded tape: files 4 and 8, 5 and 9, 6 and 7 have the same `sha256_encrypted`. §1.3's
  backup guards against a bad spot on the medium, not against a bad seal: both copies are then bad and
  every verify passes.
- **What is lost.** On that tape: the manifest, the file table, the hashes, the ids; for the operator
  envelope, the rebuild. **What is not:** the data. Each tape seals its own envelopes, so another copy's
  is independent, and File 1's last resort restores without one. So it is not a blocker.
- **Who, when.** Heir or operator, years later. **Severity:** this year (before production data if it
  is cheap). **Fix:** after the seal, read each envelope file back from the session folder with the
  noted key, hash the tar against the bytes that went in, and prove the header with the host's keys,
  as `sealing::Noting` and `Opener` already do. Megabytes, not terabytes. **Cost:** a day.
  **Owner decides:** no, unless a `pass_budget` pin moves.
- **Beside it, one sentence to correct.** `reread.rs:5-7` lists "a fault in the age library" among what the check
  catches. The same crate seals and opens, so a fault that agrees with
  itself passes. What covers that is the published test vectors and the legs with the real `age`; say so.

### DES-4. Records that claim to be the current decision contradict 2.5.0
- **Evidence (traced).**
  - `docs/adr/0019-...` ("gathers them into one current decision"): `:100` calls `volume rewrite` "the
    one command the floor is amended for", and `:104, :114-126, :158, :216-220` cite
    `src/volume/rewrite.rs`, which is deleted. The release notes say "The last-copy floor has no
    exception left". It also lacks the new refusal over an unsettled import. This is the safety rule's own record.
  - `docs/adr/0014-...`: "no `requires` entry on a Layout 3 tape (D1)"; every tape since 2.2.0 has one.
    It also has `volume rewrite` carry a range.
  - `docs/adr/0017-...:25`: the escrow key "is one X25519 identity"; it is post-quantum.
  - `docs/design/threat-model.md:11` names `volume-format-v2.md` as the normative format, and the
    heir's tools include `dar`. The errata say so; the page itself does not.
  - `docs/design/layout-session.md`: `cut`, `may_span` and migrations 038 and 039 are still in the
    body, under a section that says which paragraphs it replaces.
  - `docs/coordinator-handoff.md`, "start here" in CLAUDE.md: "Where things stand" is of 2026-12-08
    and has the production run waiting on `v2.3.0`.
  - `volume-format-v3.md:3-6` says it specifies what "tapectl 2.0.0 writes" under items 239 to 296,
    and then cites items 336 to 365. Its body does agree with the code where I compared them.
- **Who, when.** The maintainer, and every agent told to read them: this is how a removed exception comes
  back. **Severity:** ADR-0019, ADR-0014 and ADR-0017 with the tag (one dated paragraph each, an hour in all); the two
  design pages this year (days). **Owner decides:** no.

### DES-5. The tape now says how old a version is and what it left out, and tells no heir
- **Evidence (traced).** `left_out_files` and `snapshot_taken_at` are read by no line of RESTORE.sh, File
  1, RECOVERY.md (nothing in `src/volume/layout.rs` or `build.rs`) or the kit's sheet
  (`src/crypto/escrow_kit.rs`). Only `docs/keys-and-recovery.md:898-908` explains them, and says
  "RESTORE.sh does not print it: open the envelope by hand". `RESTORE COMPLETE` is said of a unit whose
  own manifest records files that were never archived.
- **Harm.** None to the data; COMPLETE is true of the tape. An heir who misses a folder cannot tell "never archived" from "lost".
- **Severity:** nice to have; do it at the next RECOVERY.md change. The script and File 1 stay frozen.
  **Fix:** three lines in RECOVERY.md, which lies beside the manifest and moves its own pin only; and
  one sentence on the kit's sheet. **Cost:** hours. **Owner decides:** yes (a pin).

### DES-6. The hard-to-change parts are the same four, and the library still calls the CLI
- **Evidence (counted, test code left out as well as a line scan can).** About 169,000 lines of
  production Rust (113,000 without comments and blank lines) and 207,000 of in-source tests.
  `volume/write.rs` 6,700, `volume/session.rs` 6,000, `cli/volume.rs` 5,200, `volume/rebuild.rs` 5,100.
  Thirteen functions pass 400 lines; the ones that are logic and not a text or a list of subcommands are
  `stage_create_inner` (638), `run_entries` (581), `resume_rechecking_blank` (521),
  `build_with_plan_bound` (473) and `rebuild`'s `insert_all` (407). About four in five SQL call sites are outside `src/db/`.
  `src/destructive/mod.rs` says the library "no longer calls up into the CLI for them", and its own files
  call `crate::cli::not_found_or_db_error`; there are about 13 such calls in the library, and the consent
  prompt is asked from `volume/`, `staging/` and `db/`.
- **Judgement.** The scan tests are the right tool for one maintainer: cheap, and they name the rule. But
  each holds a rule after the fact. `coverage` now has over 90 public functions and seven near names for
  "is there another copy" (`versions_at_stake`, `versions_with_no_other_copy`, `sole_slices`,
  `copies_in_doubt`, `has_a_copy_...`, `has_a_sound_copy_...`, `short_of_...`). The next caller will pick by name.
- **Severity:** this year, after the drill, never before it. **Fix, in order:** move
  `not_found_or_db_error` and `consent` out of `cli/` (hours); a table at the head of `coverage.rs`:
  question, function, does it count deposits, does it see doubt (hours); then give `rebuild` the
  destructive family's shape, plan then apply, because it is where the last class 3 defect was (weeks).
  **Owner decides:** no.

## 5. What I would cut, simplify or stop

- **Tagging releases no host installs.** 2.1.1 to 2.4.0 are such, and 2.5.0 carries migration 002's data
  rules, a harness-tested upgrade path, finishing an unfinished `volume rewrite`, and pages of upgrade
  text for them, while the one production host starts fresh. Keep what exists; from the install on, a
  tag means home2 runs it.
- **ADR-0012.** 5,919 lines, 368 items and two drafts; the source cites "item N" about 2,700 times. Close it
  at the tag. New rulings go into the topic records, edited in place, which also cures DES-4.
- **Further on-tape facts.** Enough is there. Next should be the reader for a dumped volume, not more keys.
- **Comments as history.** 47,000 of 160,000 non-blank production lines are comments. Many tell what an
  issue once was. When a file is next touched, keep the rule and drop the story.

## 6. What I could not check

- Nothing here ran on a tape. The new MANIFEST and `catalog.db` were read in the source and tests only.
- 2.2.0's and today's manifest selectors were run on a hand-made block; a whole 2.5.0 tape under a
  2.2.0 to 2.4.0 program, as the release notes promise, was not.
- The staging slowdown (about 5 to 8%) is the draft's figure; I did not measure it.
- RESTORE.sh's and the schema's own correctness are other reviewers'.
- No command was denied.
