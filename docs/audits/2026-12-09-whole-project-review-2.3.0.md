# Whole-project review of 2.3.0 — 2026-12-09

**Asked for:** "Do another code review for bugs, gaps, UX, etc", by the CTO on 2026-12-09.
Master `620d77d6`, the `v2.3.0` tag (ADR-0012 items 339-340). Nothing is installed on home2
yet; its fresh start on 2.3.0 (`docs/handoff.md`) and then the drill (#548) are the operator's
next acts.

**What this is.** The last review (`2026-12-08-whole-project-review-2.2.0.md`, #631) read 2.2.0;
2.3.0 built its rulings. This review reads 2.3.0's own changes (about 4,900 lines, written by four
parallel workers and read by nobody else), walks the operator's path with the released binary,
and goes where the last review's §10 ("Not reached") said it did not. It fixes nothing in the
code, moves no pin and changes no ruling. Its decisions for the CTO are in §8, numbered RX-1 to
RX-7, so they cannot be confused with RV-1 to RV-6 (item 339) or RD-1 to RD-9.

**Method.** Seven finders, one lens each, read-only on `620d77d6`, under the rules of §10.

| Lens | Asks |
|---|---|
| delta | 2.3.0's changed code (`v2.2.0..v2.3.0 -- src`): did a simplification drop a behaviour; the new code's edges |
| heir | RESTORE.sh as 2.3.0 writes it, run whole on the recorded 2.2.0 tape with the real age; FAT, tmpfs, uutils, three awks; the kit's sheet |
| ux | the operator's path, walked with the released binary in throwaway homes |
| atomic | the last review's §10: session kill points, manifest, store, MAM journal, `log_event`, damaged-input readers |
| proof | do 2.3.0's tests fail on revert; can the new CI jobs pass vacuously; are the docs true |
| simplify | what can go, measured; the config fields §10 left open |
| ops | `first-run.sh`, the host profile, the systemd units and the handoff, step by step against the code |

Unlike 2.2.0's, **the released 2.3.0 asset runs on this VM**, whose CPU has no AVX: the
coordinator checked its sha256 against `SHA256SUMS` and ran `init` in a throwaway home (exit 0);
a finder staged gzip, xz and zstd units with it. Every finder ran that asset only, in homes
under `/scratch/tapectl-review-1209/` with `HOME` pointed into them. No cargo ran, no tape device
was touched. The heir finder loop-mounted FAT32 and tmpfs images under its own directory; the
coordinator checked they are unmounted.

The coordinator re-read the cited lines of every (a) and (b) finding below, and re-ran the probes
for PROOF-A (age 1.3.2 on miscopied keys) and KIT-1 (the kit deleting its `--static-binary`).
"CONFIRMED" means a probe showed it; "TRACED" means read and not run.

## 1. The result

One finding stops home2's fresh start part-way (OPS-1), with a clean recovery by hand. Fifteen
are for the next release, among them three on the heir's path (HEIR-9, HEIR-10, HEIR-11), the
Heir Kit deleting its own inputs (KIT-1/KIT-2/KIT-3), a gap in RV-3's new guard (RV3-1), and a
sentence File 1 puts on every tape that names the wrong age message (PROOF-A). Everything 2.3.0
was built to fix holds in the released binary (§7).

## 2. Blocking the fresh start

**OPS-1 (a, TRACED; coordinator re-read). Step 13 never offers `cartridge erase` for the
Layout 2 cartridges; it dies.** `docs/handoff.md:217-222` (copy 1) and `:234-236` (copy 2) say
step 13's `volume init` refuses the 1.9.2 volume and "offers `cartridge erase`: type `L6-0001`".
- `volume init` → `check_fresh_write_contact_on` (`src/volume/write.rs:620`) →
  `session::contact_report`, which returns `ContactOutcome::OtherLayout` once File 0 is
  recognised, before any seal is read (`src/volume/session.rs:1269-1270`).
- The refusal (`write.rs:6680-6685`): "holds a volume of another layout: … `tapectl cartridge
  erase` reads it, asks for its label and erases it".
- `scripts/first-run.sh` step 13 routes only "already exists", "cannot tell which physical
  cartridge", "is not the drive device_tape", "device_sg is not set", "already carries a SEALED
  volume" and the `--force` phrases; `grep -E 'another layout|Layout 2' scripts/first-run.sh`
  finds nothing. It falls to `die "volume init refused for a reason no flag overrides…"`
  (`:2800`). `tests/first_run_refusal_phrases.rs:63-68` pins the routed set, without this one.
- **When:** after hours of staging, `volume plan`, the host check and the typed `WRITE …
  L6-0001`, on both copies.
- **Recovery by hand:** `tapectl-op cartridge erase --device /dev/tape/by-id/scsi-HUJ808A5L4-nst`
  (type `L6-0001`), then `first-run.sh … --from 13 …`. An unchanged unit's `snapshot create`
  exits 0 "unchanged", so nothing is staged again (probed); the new `volume init` passes on the
  catalog's verified-erase proof.
- **Fix:** route the other-layout phrase to the erase branch (`erase.rs:626` already reads a
  Layout 2 tape's label), with a test. The handoff checks out `v2.3.0`, so a script fix on master
  does not reach home2 without a new tag: RX-1.

## 3. Next release (b)

### The heir's path

**HEIR-9 (b, CONFIRMED). HEIR-3's fix does not fire in the default setup.** Without `--work`, the
work directory is inside `--to` (`RESTORE.sh:550-553`). `tar_extract` writes tar's stderr and
status into it (`:3027-3028`), so when the destination fills, tar's "No space left" words are
lost too; `dest_full_check` (`:2739`) reads an empty `tar.err` and never sets `DEST_FULL`.
- Whole script on the recorded 2.2.0 tape, real age 1.3.2, a tmpfs `--to` filled mid-unit:
  "NOTE: tar ended with status : .", "DAMAGED: 7 path(s)", "RESTORE INCOMPLETE … restore them
  from another copy". With the disk left full, the run instead stops naming the work directory
  as full (the misdirection HEIR-3 named). With `--work` on another disk (positive control), it
  names the destination as intended.
- Also: GNU tar reports the first overflowing file as `Wrote only N of 10240 bytes`, with no
  errno text, so a fill on the last data member is missed even with `--work` elsewhere.
- The suite's `full_tar` fake (`tests/heir_restore.rs:2017`) writes its words to a disk that is
  not full.
- File 1 promises RESTORE.sh "names a full disk when it happens" (`layout.rs:1139`). No data is
  lost: the list and the continuation work.
- **Remedy** (moves the RESTORE.sh pin): keep tar's stderr off the destination (a pipe), or judge
  by `free_kb "$dest"` when tar ends non-zero or its files are empty; match `Wrote only` with a
  df check; one test on a real small filesystem.

**HEIR-10 (b, CONFIRMED). On a FAT destination, symlinks are dropped with "RESTORE COMPLETE",
hard links are called DAMAGED.** On a loop-mounted FAT32: `link-to-notes` is in neither the
destination, the damaged list nor the output, and a `--path link-to-notes` restore exits 0
"RESTORE COMPLETE"; `hard-b.txt` is DAMAGED, "restore them from another copy" (which fails the
same way).
- `file_check` hashes `f` and `h` rows only (`RESTORE.sh:2954-2958`); `l`/`d`/`s` rows are checked
  only in `continue_unit` (`:3534-3540`).
- File 1 says to use ext4/xfs (`layout.rs:770`, `:1112`); the cover sheet's restore section never
  names the filesystem, and most heirs' external drives are exFAT or NTFS.
- **Remedy** (moves the RESTORE.sh pin): `check_destination` reads `stat -f -c %T "$TO"` and
  refuses or warns on `msdos|vfat|exfat|fuseblk|ntfs*`; fresh and `--path` restores test
  `l`/`d`/`s` rows as `continue_unit` does; one line on the sheet.

**HEIR-11 (b, CONFIRMED). The cover sheet says `./tapectl-2.3.0` where the heir is told not to
be.** "HOW TO CHECK THE PAIR" says to work in a folder of your own, not the kit's, with the kit
first on PATH (`escrow_kit.rs:1684-1697`); step 5 says "run it as ./tapectl-2.3.0"
(`:2047-2050`, `:2061`, `:2072`). From that folder: `./tapectl-2.3.0` → rc 127. The sheet's bare
`tapectl …` lines also resolve to nothing. Since 2.2.0; a test pins the wrong text. **Remedy:**
`"$KIT/tapectl-2.3.0"` throughout. No on-tape pin.

**PROOF-A (b, CONFIRMED by the coordinator; on-tape: RX-2).** File 1
(`layout.rs:946-947`), the kit's cover sheet (`escrow_kit.rs:1434-1435`) and
`docs/keys-and-recovery.md:545` say a miscopied key character is refused with "invalid
checksum". With age 1.3.2 (`age-keygen -y` on a PQ key with one character changed): B, I and O
give "malformed secret key: invalid character data part"; Q gives "invalid checksum". B, I and O
are what 8, 1 and 0 are miscopied as. RESTORE.sh's `key_file_fault` handles both; only the
advice is wrong. Fixing File 1 moves the `FILE_1_*` pins.

### The Heir Kit

**KIT-1 (b, CONFIRMED by the coordinator). UX-4's tidy deletes the kit's own inputs.**
`generate_with_programs` runs `tidy_folder` (`escrow_kit.rs:544`, body `:744-790`) before it
copies the running program (`:562`) or the `--static-binary` (`:569`); it unlinks every
`tapectl-*` not in `writes`.
- `key escrow-kit kit --static-binary kit/tapectl-static` exits 0 with "note: removed
  tapectl-static … tapectl programs an earlier kit left"; the file is gone.
- A static tapectl run from inside its kit folder deletes itself and exits 2 with a half kit.
- A `--static-binary` in the download folder used as the kit folder is deleted the same way, and
  an existing folder is silently made 0700 (`:525`).

**KIT-2 (b, TRACED; since 2.2.0). The kit copies a program onto itself.** `copy_and_hash`
(`:830-837`) has no same-file guard. The kit's own `tapectl-2.3.0` run on its folder fails
"Text file busy", and `copy_program`'s cleanup (`:820-822`) then removes the running program,
after `catalog.db.age` and `RESTORE.sh` were rewritten (CONFIRMED). A dynamic program given
`--static-binary KIT/tapectl-2.3.0-x86_64-linux-musl` (the name the kit writes) is a same-file
`fs::copy`, which std documents as likely to truncate (CONCERN: home2's dynamic build settles it).

**KIT-3 (b, TRACED; for the CTO with RV-1). The static build the handoff adds drops off at the
next routine regeneration.** Step 13 (`first-run.sh:2934`) and audit's action (`audit.rs:1956`)
pass no `--static-binary`, and `tidy_folder` removes `tapectl-2.3.0-x86_64-linux-musl` as "an
earlier kit left". The kit stays true to its sheet, but the build proven on home2 leaves the media.

One remedy covers KIT-1 to KIT-3: canonicalize the running program and `--static-binary`; never
tidy or copy over either; refuse a source inside `out_dir` or keep a present
`tapectl-<this version>-x86_64-linux-musl` that passes `check_static_binary`.

**OPS-2 (b, TRACED). The handoff's "add the static build" step fails on permissions.**
`handoff.md:249-255` runs `key escrow-kit … --static-binary FILE` as `tapectl-op` (the catalog
is the service user's), but `~/tapectl-heir-kit` is the operator's (`first-run.sh:768`) and
0700 (`escrow_kit.rs:525`). Steps 9 and 13 wrap this with `kit_prepare` (`:758-767`); the hand
step does not. **Fix:** the three commands in the handoff, or a pass-through in step 9.

### Retirement

**RV3-1 (b, TRACED). RV-3's guard misses a cartridge row with no serial.** A volume bound by
barcode (`write.rs:288-290`, `:1047`) has a cartridge row with no `serial_number`. The erase's
contact opens with `cartridge_id` from `cartridge_for_serial(serial)`: NULL
(`tape/contact.rs:684-690`, `:1006-1021`). A part-way erase (`EraseIncomplete`,
`erase.rs:1269-1275`) records nothing, and `refuse_an_unrecorded_erase` filters on
`cc.cartridge_id = ?1` (`destructive/volume.rs:479`), so `volume unretire` and `cartridge
unretire` return the volume over a partly erased tape — the outcome RV-3 closes. Tests cover a
cartridge with `SERIAL` only. The guard also rests on best-effort rows (`mam_journal.rs:227-241`,
`contact.rs:722-728`): RX-5. **Remedy:** record the matched volumes on the erase's contact or an
"erase begun" row before the first write, and refuse to erase without a contact id.

### Operator

**KEY-1 (b, CONFIRMED). The escrow box tells the operator to put the secret in a file.**
`src/cli/key.rs:1248-1254` (printed by `init`, `setup`, `key generate --escrow`): "type it …
on one line of a file escrow.key …, then run `age-keygen -y escrow.key | sha256sum` … Then delete
escrow.key". On home2, `rm` does not scrub and backups may catch it. age 1.3.2 reads stdin:
`age-keygen -y | sha256sum`, the key typed, Ctrl-D, prints the same FINGERPRINT. Text change
plus the docs UX-7's commit edited.

**SETUP-1 (b, CONFIRMED). `setup` exits 0 when its collection sync failed.** After
quick-start §3's start-over with another `--operator`, the sync refuses both units ("its
.tapectl-unit.toml names tenant "mikmorg", which does not exist"); setup prints "the sync had
warnings", offers `collection run …`, exits 0. `collection status` then shows "0 pending" and no
error. `src/setup.rs:1655-1669` treats any non-zero sync code as warnings. **Fix:** exit 2,
name the fix, point to `collection sync`; quick-start §3 says to delete the dotfiles.

**OPS-3 (b, CONCERN). Nothing checks `zstd` (or `gzip`, `xz`) before step 4's `cargo test` on
home2.** `tests/test_dependencies.rs` fails without them; step 2 checks other tools
(`first-run.sh:1565`), `home2-prep.sh:169` installs no zstd, and 1.x never needed it. Settled by
`command -v zstd gzip xz` on home2. **Fix:** add them to step 2 and its apt line.

**RAW-1 (b, TRACED; coordinator re-read). `restore raw-volume` dumps nothing on a damaged File 0
or front index; DI-2 never reached it.** `raw.rs:202` reads File 0 with `?`; a File 0 that reads
but does not parse passes `check_id_thunk_readable` ("a damaged File 0, which this tapectl reads
on", `format.rs:903-951`) and is then refused by the strict `parse_id_thunk_identity` and
`parse_id_thunk_layout_pointers` (`raw.rs:206-207`). File 3 is read and parsed with `?`
(`:219-222`), even for `--only restore_sh`. Restore, verify, `read-slices` and RESTORE.sh all go
on. **Remedy:** identity and pointers optional on a damaged File 0, File 3 at 3 by format, the
seal's own copy of the front index as fallback; two `MemStore` tests.

### Docs and proof

**PROOF-B (b, CONFIRMED).** `README.md:44-53` says "2.2.0 is the current release";
`docs/operator-guide.md:3380` lists `--static-binary`'s checks without the catalog-open one, and
`:562` names the v2.2.0 asset URL. `contrib/hosts/home2.profile:23` says home2's first install is
2.2.0; `home2-prep.sh`'s "Next" says `git pull`, which fails on the detached `v2.3.0` checkout.

## 4. Later (c)

- **ATOMIC-4 (TRACED).** A crash between `seal_with_retry` returning (`write.rs:4353`) and the
  `sealed_at` UPDATE (`:4390`), then `volume abort` (catalog-only; its text says "left unsealed …
  can be erased"), leaves a good sealed tape that only `cartridge erase` reaches. `volume resume`
  handles the case (`session.rs:1500-1520`). Abort's text should name resume first.
- **ATOMIC-5 (CONCERN).** The frozen session directory (`layout.json`, zones) is written without
  fsync (`build.rs:752-755`, `:1012-1015`, `:1315`) before durable rows point at it. A power cut
  in the writeback window means abort and rewrite. `staging::make_durable` exists.
- **HEIR-12 (TRACED).** `say_dest_full` (`RESTORE.sh:4225-4262`) returns before the
  `DAMAGED_TOTAL` summary, hiding an earlier unit's damage, and gives `--to TO` for a last single
  unit (`--to TO/A` is meant; with `--no-file-check` it adds `--overwrite`).
- **RV3-2 (TRACED).** RV-3's remedy loops: `volume verify` continues an interrupted full
  readback, which keeps its old `started_at` (`session.rs:1570-1600`, `:1719`); it passes, and
  unretire refuses again with the same text.
- **OPS-4 (TRACED).** Step 13's kit regeneration (`first-run.sh:2934`, `run … && note`) can fail
  and the script still ends "done"; step 9 dies instead (`:2106-2107`).
- **KEY-2 (CONFIRMED).** `key list`'s "Fingerprint" is the key's prefix (`cli/key.rs:209`), not
  the sheet's FINGERPRINT (UX-7's third part, deliberately left by 7856857b).
- **PROOF-C/D.** "`requires` is empty on every Layout 3 tape" in `docs/design-errata.md:34` and
  `layout.rs:2561-2562`; "skips loudly" in `CLAUDE.md:209` and the 2.2.0 fixture README (an
  `eprintln!` libtest captures).
- **PROOF-E (CONCERN).** The no-AVX proof runs only `init`. The asset holds ymm/BMI2/LZCNT code
  (presumably CPUID-dispatched); staging each compressor under qemu costs seconds.
- **PROOF-F.** `tests/heir_restore.rs:12531`, `:12838` call `host_tool("busybox")`, not
  `optional_tool`, so `TAPECTL_REQUIRE_HEIR_TOOLS=1` does not fail them without busybox.
- **PROOF-G.** `check-docs.py` skips `docs/handoff.md` by default; `--help` needs a binary; short
  flags and missing values are not checked.
- **SIMPLIFY-3.** Five test files (`dry_run_contract`, `collection_hook`, `cli_smoke_tape`,
  `key_custody`, `dry_run_global`) clear `HOME` but not `TAPECTL_HOME`; a shell export to an empty
  folder would be filled with test homes (an initialised home refuses).
- **UX lows.** `status` and `collection status` count under-copied units differently
  (`status.rs:711`); unit creation logs a no-op `path_change X → X`; `restore raw-volume --help`
  says "no database needed" but needs a home; the printed `$0 --restore …` lines drop
  `TAPE_DEVICE=` and `--work`; a key file with a UTF-8 BOM gives age's "unknown identity type"
  and the key message could name it.
- **Harness extraction.** The four scripts' `grep -oE 'AGE-SECRET-KEY-PQ-1[A-Z0-9]{58}'` is
  right (77 characters, measured) but fails open: a box missing one cell borrows the `F` of
  "FINGERPRINT". Check `age-keygen -y | sha256sum` against the printed FINGERPRINT.

## 5. Simplification

None touches tape bytes, a pin or the restore path.
- **I-1 (b).** 10 of 14 structs in `src/db/models.rs` are referenced nowhere (about 180 lines),
  hidden by `#[allow(dead_code)]` on `pub mod models` (`db/mod.rs:6`); two `TapectlError`
  variants are never built (`error.rs:697`, `:700`); `config::write_private_file` is dead.
- **I-2 (b).** About 210 production lines of `pub fn` with no production caller
  (`signal::clear_interrupted`, `queries::check_nesting_conflict`,
  `files::mtime_ns_from_rfc3339`, `config::max_slice_size_within`, `rewrite::hold_on`,
  `wear::preflight_lines`); test-only accessors to move under `#[cfg(test)]`.
- **I-3 (b, tests only).** 34 test files spawn the binary, 2 use `tests/common`; 22 helpers are
  re-implemented 77 times (1,177 lines). One `tests/common/cli.rs` cuts about 500 and closes
  SIMPLIFY-3.
- **I-4/I-5 (c).** A `restore_as` helper in `heir_restore.rs` (about −300, after the drill);
  moving `write.rs`'s 21,648-line `mod tests` to sibling files (navigation only).
- **Config (§10's question):** no dead field. `dirty_on_metadata_change` is write-only (known,
  #347); `encrypt` is read only to warn (RX-6).

## 6. For the CTO

- **`catalog rebuild --from-volume` refuses a File 0 that does not read** (`rebuild.rs:887-905`),
  under item 258(d), written for a File 0 that parses without `[media]`. A home whose catalog is
  lost cannot rebuild from such a tape, though its operator envelope carries `catalog.db`;
  RESTORE.sh still restores the data. Not checked: whether `catalog.db` carries what a lenient
  rebuild would need.
- **RV-3 makes advisory rows a safety gate.** `mam_journal` and `cartridge_contacts` writes are
  best-effort by design ("bookkeeping never refuses a tape command", `contact.rs:938`).
- **`report`'s `Summary`** (`cli/report.rs:533-688`, about 340 lines with tests) is read by nothing
  outside tests; items 209 and 213 meant `status` to show it.

## 7. What held

- **2.3.0's simplifications changed no behaviour.** S1-S6, SIMPLIFY-1/2: each removed function had
  no production caller; S2's `recovery_source` keeps each command's order, texts, logs, signals
  and undo; all 36 `delegate_store!` wrappers are pure forwards, none lost or added; the binding
  scan's `calls >= 3` is exactly the production count.
- **Every 2.3.0 fix is in the released binary** and has a test that fails on revert: HEIR-1 (run
  whole with a lowercase key, also under uutils; every age miscopy matches `key_file_fault`, no
  real damage does), HEIR-3's unit tests, RV-3, DELTA-2 (non-blocking flocks, no deadlock), RV-1,
  PQ-3, UX-4 to UX-11, UX-13, UX-14, UX-16. 149 help pages are clean.
- **CI.** The heir job ran 212 + 76 + 12 tests with age v1.3.2 under `REQUIRE=1`, none skipped;
  `release.yml` proves the asset before it attaches it, and the control must die by SIGILL.
- **The heir's script** restores all three recorded units green under BusyBox awk 1.37, mawk
  1.3.4, gawk and uutils 0.10.0 as uid 1000; cleanup removes the work directory after every `die`.
- **Kill points.** Confirm, the seal transaction, quarantine, plan and supersede, staging
  release, and `snapshot` deletes keep their rows and events consistent across a crash.
- **No escrow secret on disk** after `init`, `setup`, `key generate --escrow` or `stage create`.
- **Install.** `AGE_SHA256` agrees in `first-run.sh`, `heir_age.rs` and `ci.yml`; the asset and
  `SHA256SUMS` match; the rendered systemd units are consistent; `bash -n` and `shellcheck` are
  clean on the install and harness scripts; `--upgrade` refuses 2.0 and 2.1 homes.

## 8. Decisions for the CTO

- **RX-1. When home2 starts.** OPS-1 stops step 13 on both copies, with a clean recovery by hand.
  *Recommended:* one more release before home2's fresh start, carrying the (b) findings of §3,
  as 2.3.0 carried 2.2.0's. Since HEIR-9, HEIR-10 and PROOF-A change generated on-tape bytes, it
  is **2.4.0** (item 201). *Alternative:* start now on 2.3.0, with a handoff note to erase each
  1.9.2 cartridge by hand before step 13, and leave §3 for later.
- **RX-2. File 1's "invalid checksum" sentence (PROOF-A).** *Recommended:* correct it in that
  release, moving `FILE_1_LTO8` and `FILE_1_LTO6` in commits of their own, before home2's tapes
  carry it for good.
- **RX-3. RESTORE.sh for HEIR-9 and HEIR-10.** *Recommended:* yes, with `RESTORE_SH_SHA256` moved
  in its own commit, each proven in the u26 container as uid 1000 and with a real small
  filesystem.
- **RX-4. A File 0 that does not read, for `catalog rebuild` (§6).** *Recommended:* keep item
  258(d) for now; reopen after the drill if `catalog.db` carries what a lenient rebuild needs.
- **RX-5. RV-3's evidence (RV3-1).** *Recommended:* the erase refuses to write unless its contact
  row and the recheck journal row exist, so the guard no longer rests on a best-effort write.
- **RX-6. `encrypt` and `report`'s `Summary`.** *Recommended:* after the drill; removing
  `encrypt` is a refused key and a removed flag spelling (a minor), and `Summary` is either built
  into `status` or deleted.
- **RX-7. Simplifications I-1 to I-3.** *Recommended:* into the same release; I-4 and I-5 after the
  drill.

## 9. Not reached

- bash 4.4, 5.0 and 5.2 (only 5.3.9 here; a scan of the constructs found nothing beyond a
  here-string on a full work disk); an NFS destination; mawk 1.3.3; exFAT and NTFS (reasoned to
  act as FAT for links).
- A run of `first-run.sh` steps 5-14 (sudo and a device); `upgrade-mhvtl.sh`; the interactive
  `setup`; anything that needs a tape, including decompression on a no-AVX CPU.
- `supply.rs` beyond `SliceOut`; the restore reader's decode bounds; `store.rs` past the start of
  `chain_walk`; about 100 of the 117 `log_event` sites.
- A dynamic build of the kit (KIT-2's truncation).

## 10. Finder rules (as given)

The 2026-12-08 rules (§11 there), with these: each finder read this review's predecessor and
items 339-340 and was told the 2.2.0 lows 2.3.0 did not build (DELTA-4, DELTA-5, ATOMIC-2,
PQ-4/5/6, UX-12/15/17, HEIR-6/7) and the open issues (#548, #549, #444, #482, #559), to report
only a new instance of those. It could run the released 2.3.0 asset in a throwaway home (never
`--device`), and probes under its own directory; no cargo, no docker, no edits. Bins: (a) blocks
home2's fresh start or the drill, (b) the next release, (c) later. Finding IDs here are the
coordinator's (OPS, HEIR-9 onward, KIT, RV3, KEY, SETUP, RAW, PROOF-A onward, ATOMIC-4 onward), so
none collides with the 2026-12-08 review's.
