# Review 17, verifier A: eighteen findings tested

Tree read: `.claude/worktrees/review16` (master e5d89f65). Binary run: `/scratch/tapectl-d343/review17/tapectl`
(2.4.0, v2.4.0-936-g5989c3fc-dirty), every run as `env HOME=<mine>/fakehome XDG_CONFIG_HOME=... tapectl --home
<mine>/<h>`. No drive: every device path named a file that does not exist (`/dev/tape/by-id/scsi-NOSUCH-nst`, and
for `device_sg` a path under my own folder). Where catalog rows were made with sqlite3 it says so. "ran" = I ran it;
"traced" = read in the code. Known-status was searched in `review16/*.md`, `r31..r34-rulings.md`,
`r31b-delta2.md`, `adr-369-draft.md`, `docs/audits/`, ADR-0012, issue 762 and the nine open issues, and in the
branches r31-a (45 commits), r33-rebuild (23), r32-heir (21) as they stood at about 23:20 UTC.

Summary: 15 CONFIRMED, 3 PARTLY, 0 REFUTED, 0 NOT VERIFIED. Two confirmed ones are ruled choices (DA-4, C-2 in
part); four are known in part (DA-3, DA-6, C-4, U8). None is fixed on a branch.

---

## 1. P-3: lost catalog, the error never names `db import` — CONFIRMED (ran)

- Copied a `setup`-made home, deleted `tapectl.db*`, keys and config intact. `status` printed: "tapectl is not
  initialized at …: there is no catalog … To start a new archive there: `tapectl --home … setup` …, or `… init` …
  which mints a NEW escrow identity … To read tapes of an existing archive … `init --operator NAME
  --escrow-public-key KEY`." No `db import`. Source: `src/startup.rs:416-428`; `grep -c 'db import'
  src/startup.rs` = 0 on master and on all three branches.
- Followed the first remedy: `setup --yes --mint-escrow --no-timers --operator op` printed "made …: the catalog
  tapectl.db, keys/; kept the config.toml that was there", then exit 2: "refused: …/keys/op-primary.age.key
  already exists — tenant "op" has no row, so that file is left over from an earlier home; move it out of keys/
  first". The home now holds an empty catalog (`key list`: "no keys found"), and `status`'s next step is `setup`
  again. Key files unchanged (sha256sum -c: all OK).
- Worse than reported when the operator name is not given: without `--operator`, setup took the login name, made
  a second operator AND minted a second escrow identity beside the old key files, exit 0 (ran, under `--yes
  --mint-escrow`; interactively the mint is a question).
- Known / ruled / fixed: not found anywhere. r31-a's CSD-4 changes these files only to carry `--home` in the
  next-lines.
- Severity: fix before production data. It is words plus one refusal, and it is met on the worst day.

## 2. P-10: `setup --home X` writes outside X — CONFIRMED (ran)

- `setup --yes --mint-escrow --device … --collection-root …` with `--home <mine>/h2` wrote, outside h2:
  `$HOME/tapectl-backups/` and four files in `$XDG_CONFIG_HOME/systemd/user/` (`tapectl-backup.service/.timer`,
  `tapectl-audit.service/.timer`), each with `Environment=TAPECTL_HOME=<mine>/h2`. Under my fake HOME they landed
  in `fakehome/`; with the real HOME they would be the account's. Source: `src/setup.rs:98,143` (the unit
  directory), `--backup-dir` default `~/tapectl-backups`.
- What tells the operator: step 7 prints "made …/tapectl-backups" and each "wrote …" path; `setup --help` says
  "systemd user units (files only)" and "Default: ~/tapectl-backups"; `docs/quick-start.md:199-206` shows the
  paths. Nothing says that `--home` does not fence them, and under `--yes` nothing asks. The fences that exist
  are `--no-timers` and `--backup-dir`.
- Known / ruled / fixed: not in any record I searched (the review brief itself assumed `--home` was a fence).
- Severity: nice to have for the owner's real install (there the default home is meant); real for anyone trying
  a scratch home, which the walkthrough invites. Hours.

## 3. P-4 / G1: timers not enabled, warnings pinged as success, no ping on home2 — CONFIRMED (ran + traced)

- Timers: setup prints the enable line once ("turn them on (setup writes the files only)"). Afterwards `status`
  and `audit` in that home say nothing about timers or backups (ran). A second `setup` run says "7. … already
  done: tapectl-backup.timer and tapectl-audit.timer in …" though they were never enabled: setup never asks
  systemd (no `is-enabled`/`is-active` in `src/setup.rs`). `audit` has no backup-age check (grep of
  `src/cli/audit.rs`).
- This half is about the `setup` install only. home2 is installed by `first-run.sh` step 14, whose
  `scripts/install-systemd.sh:514` does `systemctl enable [--now]`.
- Exit 1: `contrib/systemd/tapectl-scheduled-audit.sh:72-75`: exit 1 → "warnings only (advisory — not a
  failure)" and `ping_hc ""`, the same success ping as exit 0. Units: `SuccessExitStatus=1 75`
  (`contrib/systemd/tapectl-audit.service:32`, `src/setup.rs:1031`). `drill_age`, `verify_age`,
  `no_full_verify`, `escrow_kit_stale` are all warnings (ran: a home with four never-read tapes and no drill gave
  "0 violations, 7 warnings (exit 1)").
- Ping never configured: `grep HEALTHCHECK docs/handoff.md contrib/hosts/home2.profile scripts/first-run.sh` =
  nothing. It is documented only in `docs/install.md:587-604` and as a commented line in the unit files. No unit
  has `OnFailure=`. The `setup`-written units have no ping at all.
- Item 250 (ADR-0012:2908): "No notification is built in … tapectl gains no ping address, mail or `OnFailure=`
  of its own; its command line is made sufficient for reporting tools written on top, later and separately
  (#535). The optional ping the scheduled wrappers already carry is left as it is. By this ruling a failed
  scheduled job reaches nobody until such a tool exists." So "nobody is told" is the RULED state, in the CTO's
  words. Not ruled: that the existing optional ping is left unset on home2, and that a warning counts as a
  success ping. G1's close (three drop-ins in the handoff) builds nothing and does not reverse item 250.
- Severity: fix before production data for the handoff step (one hour, the owner's choice of channel); the
  exit-1 ping and a "timers not active" line are this year.

## 4. C-1: key rows are never compared with key files — CONFIRMED, with one correction (ran)

- (a) Tenant alice's `alice-*.age.key` moved out of `keys/`: `stage create alice/two` exit 0, no word. That
  slice opens with stock age 1.3.2 using `op-primary`, `op-backup` (the operator is a recipient of every slice),
  the moved alice keys, and the escrow secret. So "only the escrow can open it" is true only when the
  operator's files are gone too. I then moved the operator's two files away as well: `stage create alice/three`
  still exit 0, and then nothing on the host opens the slice. The reviewer's own text says "alice's and the
  operator's"; the short form of the claim overstates it.
- (b) Put a fresh `age-keygen -pq` key at `keys/op-primary.age.key` and another tenant's key at
  `keys/op-backup.age.key`. `audit` (copy findings only), `status`, `db fsck` ("integrity=ok, issues=0"),
  `config check` ("config: valid"), `key list`: all silent. `stage create` exit 0; the new slice does not open
  with the file now named op-primary ("no identity matched any of the recipients").
- Traced: no `age-keygen -y`-style derive-and-compare in `src/cli/audit.rs`, `status.rs`, `config.rs`,
  `src/db/maintenance.rs`.
- Known / ruled / fixed: not found. (Issue 762's "C-1" is a different item of review #610.)
- Severity: fix this year for a `key check`; the runbook C sentence before production data. Silent for years,
  then met at a restore.

## 5. C-2 / FR-2: the escrow is minted with the secret seen by nobody — CONFIRMED; partly a ruled choice (ran + traced)

- `tapectl init --operator op 2>/dev/null`: exit 0; stdout says "(the SECRET was printed above — transcribe it
  now …)"; `key list` shows the escrow active; `audit: clean (exit 0)`.
- Stream: stderr only. `init … </dev/null 2>&1 >/dev/null | grep -c AGE-SECRET-KEY` = 1; with `2>/dev/null` and
  stdout kept = 0. Print site `src/cli/key.rs:1343` (`print_escrow_secret_warning`).
- Terminal: none required. `init` ran with stdin, stdout and stderr all not a terminal. `setup` needs `--yes`
  without a terminal and then `--mint-escrow` (ran with stderr to a file: exit 0, escrow registered).
- first-run.sh (traced, `scripts/first-run.sh:1983-1990`): BEFORE the mint there is a real stop: `note "PAPER
  READY? …"` and `confirm "Run init now? (type y …)"`. AFTER it: `run_nolog tc init`, then `note "Written down?
  It will not be shown again."` (a note, no question), then `config check`, `db fsck`, an explanation, and the
  first stop is the staging-directory question (`ask SD_NEW`, :2010). So FR-2 is right that nothing waits for
  the paper check; it is not quite "goes straight on" to more work, since the terminal does stop a screen or two
  later at an unrelated question (with `--auto` it does not stop). `run_nolog` keeps the secret out of the
  script's log.
- docs/handoff.md:99-110,130,181: paper ready; check with `age-keygen -y | sha256sum` against the FINGERPRINT;
  "never run step 7 … under `script` or `tee`"; clear tmux scrollback. All advice; nothing records that the check
  was done.
- Known / ruled: item 188 (`first-run.sh --auto` mints only with `--mint-escrow`) and item 320 (`setup --yes`
  the same) rule that an unattended mint needs a flag, and the help says the secret goes to stderr "terminal or
  not". Plain `init` minting by default with no terminal test is not covered by either. UX-14 (2.2.0 review)
  covered tmux scrollback. No command replaces an escrow identity (ADR-0005, #139). The typed-back proof is new.
  Not on a branch.
- Severity: fix before production data, or accept knowingly and do the handoff's check with care. It is the one
  mistake that loses every tape for the heir while every report is green; it can only be made on install day.

## 6. C-3: `key rotate` during a running `stage create` — CONFIRMED (ran both together, twice)

- No lock stops it. `stage create` holds `locks/stage-<id>.lock` and briefly `stage-admission.lock`; `key rotate`
  takes neither. Both commands exit 0.
- Run 2 (the reviewer's case): tar slowed 30 s by a wrapper named in `[tar] binary`. While the row was
  `stage_sets 6|staging|key_fingerprints NULL`, `key rotate --tenant alice` printed only "rotated keys … 2
  deactivated, 2 new keys generated" and named no set. The staging ended "staged: alice/big2", exit 0. Its slice
  opens with the just-retired `alice-rotated-primary-2`, not with the new key, and with `op-primary`. `audit`
  says nothing.
- Run 1: the rotate landed during the tar probe, before the stage set row existed at all. Same result (slice
  sealed to the retired keys, set not among the four the rotate named).
- When recipients are fixed (traced): computed and parsed at `src/staging/mod.rs:1088-1105`, before the tar
  probe (:1184) and before the INSERT (:1266, `insert_stage_set` :1711 writes no list); the list is stored at
  finalize (:1563). `policy/tenancy.rs:203` selects `staging` rows, and `:225-232` drops a row with no list;
  `staged_sets_unreadable_after_reassign` (:254) reads the same rows, so `tenant reassign` has the same hole
  (traced, not run).
- Note on the proposed fix: writing the list at the INSERT closes the hours-long window, not the short one
  between :1098 and the INSERT (normally under a second).
- Known / ruled / fixed: item 365 Q20 built the notice; this gap is not recorded. Not on a branch.
- Severity: fix this year. Hours. It matters only when a key is rotated because it leaked.

## 7. C-4: a failed kit refresh leaves a new catalog beside the old sheet — CONFIRMED (ran + traced); known in part

- Good kit made (`--without-age`): COVER.txt says "571182 bytes". Then three tenants added, and a directory
  named `tapectl-2.4.0` put in the kit folder so the program copy fails. `key escrow-kit` exit 2: "could not
  copy the tapectl program … Is a directory". Left behind: `catalog.db.age` 628,552 bytes with a new time (sha256
  changed), `RESTORE.sh` rewritten, `COVER.txt` and `escrow-kit.html` old and still saying 571182. One
  `escrow_kit_generated` event only (the first). The error does not say the kit is now mixed.
- Traced: order is catalog (`src/crypto/escrow_kit.rs:657`) → RESTORE.sh → program → sheet (:794-795). The
  catalog is written with `fs::File::create(out_path)` (:1110), which truncates the good one first. Only the
  program goes by `.partial` and rename (:1023-1027). `grep sync_all|sync_data|fsync` in the file: none.
  The cut-off catalog on a full stick is traced, not run.
- Known: ADR-0012 item 358 (line 5543) lists as "Filed with: the escrow kit's stale COVER.txt and
  escrow-kit.html after a failed run" (filed, not built). The in-place truncation and the missing fsync are not
  in that note. Not on a branch.
- Severity: fix this year. Hours.

## 8. C-6: COVER.txt says "see GENERATED" and GENERATED holds only a count — CONFIRMED (ran)

- The kit's COVER.txt, lines 456 and 462-464: "…existed when this kit was made (see GENERATED)" and
  "GENERATED / Sealed cartridges known at generation time: 0". `grep -c '2026\|UTC' COVER.txt` = 0. The only
  date fields are the hand-written "Written by: ____ Date: ____" lines. Source `src/crypto/escrow_kit.rs`
  about :1861-1867; the same on all three branches.
- Known / ruled: no ruling against a date found in ADR-0009, 0017 or 0012. Not recorded before.
- Severity: fix this year; an hour; the sheet is not on tape, so no pin moves.

## 9. DA-3: nothing decrypts what staging encrypted before the copy counts — CONFIRMED (traced); known as #548's premise

- Decrypt sites outside tests: `src/volume/envelope.rs:303` (envelopes), `src/volume/rebuild.rs:1650` (the
  escrow attest: one slice HEADER per stage set, at `catalog rebuild` with the escrow key, never payload),
  `src/crypto/chunks.rs:205` (used only by `src/volume/restore.rs` and `restore/supply.rs`). None in
  `src/staging/` or the write path. `src/volume/verify.rs` has no decrypt call and loads no key.
- What does prove the round trip, and when:
  - `cargo test`: staging tests decrypt and compare (`src/staging/tar_stage_tests.rs:155`, `archive.rs:1256`);
    `tests/recorded_tape*.rs` restore the recorded tapes. Test data, debug build.
  - The mhvtl gate per release: restore legs and the `heir_*` legs with the real age. Test data, debug build.
  - `first-run.sh` step 12 on the production host, required before the first write: the lifecycle suite on the
    test cartridge with the INSTALLED binary, "every restore path including the heir script off the tape".
  - The drill (#548, handoff step 4): a whole-tape restore of a production tape with the kit's keys. Once, then
    yearly (`drill_age`).
- A silent fault in one production staging (a flipped bit between the plaintext hash and the AEAD, or a
  data-dependent defect in the age crate): NOT caught by `stage create` (uncompressed), the write, the quick or
  full confirm, `volume verify`, `RESTORE.sh --verify` (all compare ciphertext sha256), or `audit`; and it is on
  every copy, since all copies are written from one staging. CAUGHT by any restore of that unit: `tapectl
  restore` and `RESTORE.sh --restore` both check each file's sha256 against the file table after decrypting, so
  the failure is loud, but late. A compressed staging has one more check (v3 §3.5: decode and compare with
  `sha256_plain`), which sits before the encryption, not after it.
- Known: issue #548's own text: "nothing decrypts what was encrypted … Both copies of a unit come from one
  staging … decryption is the missing evidence." The ruled answer is the drill, which gates "production" (items
  248, 262, 268). That covers the first tapes on the day of the drill. It does not cover each later staging,
  which is the reviewer's point and is not ruled either way. Not on a branch.
- Severity: fix before any production unit becomes tape-only. A `restore` to scratch before staging is released
  closes it with no code.

## 10. DA-4: `unit mark-tape-only` passes on copies never read back — CONFIRMED (ran); a RULED choice

- Reproduced (four sealed volumes, `completed` writes with `write_verified = 0`, their `written` positions and
  the snapshot's `current` status made with sqlite3; the unit really staged):
  `tapectl unit mark-tape-only c2u </dev/null` → exit 0: "unit "c2u" marked tape-only (4 copies, 2 locations) …
  coverage for unit "c2u" rests on 4 copies; weakest is V4, never verified". No `--yes`, no `--force`, no
  terminal. `audit` after: "0 violations, 7 warnings (exit 1)" with `no_full_verify` ×4 and `verify_age`.
  `--dry-run` is refused for this command.
- What "never verified" means (`src/policy/evidence.rs:36-45,69-73`): no PASSED FULL readback of that volume. A
  write's own `--full-confirm` readback DOES count; the default quick confirm does not ("it reads File 0, the
  front index and the seal, none of the volume's data").
- Ruled: ADR-0004, whole text: "seal status alone decides eligibility. Evidence age … is *displayed* … but it
  never blocks and never requires --force", with "evidence-freshness gating" listed as considered and rejected.
  The quick confirm as default: 2026-10-06 item 1, kept by item 161 ("the quick confirm stays the default …
  `no_full_verify` still names the volume until its first full readback"). The floors a tape-only unit is held
  to are items 43, 46, 47 and 310. So the behaviour is exactly as ruled; the reviewer says so and argues that
  "never read" is no evidence rather than old evidence. That argument is not answered in ADR-0004.
- Severity: fix before production data becomes tape-only, as a ruling. In practice every documented flow passes
  `--full-confirm`, so home2 as handed off does not reach this state.

## 11. DA-8: File 1 says there is no way without an envelope; the format gives one — CONFIRMED (ran on a copy of recorded-2.2.0)

- With only `file-003` (the front index), the keys, and stock `age` 1.3.2, `tar`, `gzip`, `zstd`: for each
  `data_slice` row, `head -c size_bytes file-0NN` matched `sha256_encrypted` (5 of 5), `age -d` opened it
  (operator, escrow, and the owning tenant's key; not the other tenant's), and `tar -x` of each slice ALONE
  exited 0. Compared with `EXPECTED.toml`: 30 of 30 paths present, every file's sha256 equal, for all three
  units. No MANIFEST, no file table, no envelope read.
- What the front index gives: each tape position, its type (`data_slice`, envelopes, …), its exact byte length
  (to strip the block padding) and the sha256 of its ciphertext. Its own header says it holds "NO content
  metadata".
- What it does NOT give: unit names, tenants, which slices belong to one unit, slice numbers, compression,
  whether a slice continues a long member (`continues` is only in MANIFEST.toml), whether a unit continues on
  another cartridge, and any per-file hash.
- What the slices themselves give: the first slice of a unit holds `./.tapectl-unit.toml` (name, uuid, tenant:
  seen at positions 10, 13, 14); positions 11 and 12 have none and follow 10, and v3 §1 (line 78) says "One
  staging's slices on one tape are contiguous and in slice order". Compression shows in the first bytes (`1f8b`,
  `28b52ffd`). Which key opens a slice tells the tenant.
- What stays hard, so File 1 must not over-promise: a member larger than `slice_size` needs its run joined in
  tape order (a continuation slice alone is not a tar archive; v3 §3.3 lines 782-798) — not in this fixture, so
  NOT tested; a tape that begins with the tail of a unit begun on another cartridge has slices with no dotfile
  before them; a hard link whose first name is in another slice is not made; no per-file check is possible; two
  versions of one unit on one tape look alike except by order.
- File 1's text (`src/volume/layout.rs:2448-2452`): "nothing else on the tape says which of them belong to which
  unit or in what order … this guide gives no way to assemble the slices without it". The first half is true of
  what the tape STATES; "gives no way" is false for every slice that begins at a member's start, which is the
  format's own rule. Same text on r31-a, r33-rebuild and r32-heir (:2460), pinned at :6474/:6483.
- Known / ruled: not found. Honest promise: "each slice that is a whole tar archive restores alone, in tape
  order, unchecked; a long file needs its neighbours".
- Severity: fix with the File 1 move already ruled (Q-PIN5); hours. Otherwise it waits for the next pin move.

## 12. DA-6 sentence: "same version AND same unit uuid on two tapes … the same content" — CONFIRMED false after `db import` (version reuse ran; the two tapes traced)

- Ran: unit at v1, `db backup`; file changed, `snapshot create` → v2 (172 B); `db import` of the backup; file
  changed again, `snapshot create` → "snapshot created: d6u v2 (2 files, 182 B)". Same unit uuid, same version
  number, other content. With the first v2 already on a tape and the second written to another, File 1's
  sentence (`layout.rs:1687-1689`) is false for those two tapes, for good. (No drive, so the two tapes are
  traced.) The same run hit CP-1: `stage create` failed with "File exists" on `…_v2_s2.1.tar.age`.
- What the branches do: r31's stop-gap is runbook text ("rebuild from every tape written or changed since the
  backup BEFORE any snapshot"); r33-rebuild has 487e8a0c and 69cb5ca8 (stage set ids and the cleanup, CP-1),
  314496a9 and d7d25f03 (`db import` lists the volumes it returns to service). `r33-rulings.md` (Q-REB1 warn and
  ask, Q-REB2 in 2.5.0) makes `catalog rebuild` compare file rows and refuse to count a tape whose (unit,
  version) differs. All of that is in the catalog. None stops the version number being minted again, and none
  touches the sentence: `git grep 'same version AND'` finds it unchanged on r31-a, r33-rebuild and r32-heir.
- So after those fixes the sentence is still wrong, for an heir who has no catalog. The reviewer's item 2 (say
  "when their slice hashes agree") is right and costs one line in a File 1 that is moving anyway.
- Known: yes as CP-1/CP-2 (review 16) and the rulings above; the File 1 sentence itself is not in them.
- Severity: fix before production data, inside Q-PIN5.

## 13. U1: a drive that is off is explained three wrong ways — CONFIRMED (ran, all three)

- No `device_sg` (what `setup` writes): `volume write L6-0001 --init`, `volume init`, `collection run … --init`
  and `drive poll` all print "error: configuration error: refusing to resolve an LTO drive for a write: drive
  "lto6": device_sg is not set and cannot be derived … (is the drive attached?) … Set device_sg = "/dev/sgN" …",
  exit 2. `drive poll` is not a write.
- `device_sg` set (to a path that does not exist): `volume write L6-0001 --init` prints nine WARN lines and ends
  "this drive reports no medium serial, so tapectl cannot tell which physical cartridge is loaded. Name it:
  tapectl volume init <label> --device <dev> --cartridge <barcode>". `drive poll` ends "Is the service user in
  the group that owns the sg node, and is device_sg this drive's?" and says "recorded as contact 2".
  `cartridge_contacts` went 0 → 2 for a drive that never answered.
- Read commands (`volume identify`, `restore unit`): WARN lines, then "error: tape I/O error: open
  /dev/tape/by-id/scsi-NOSUCH-nst: No such file or directory (os error 2)".
- `drive status`: "tape node: no drive answers — No such file or directory", and `drive eject`: "no drive
  answers at …". (With no `device_sg`, `drive status` also prints the "Set device_sg" WARN first.)
- Known / fixed: `docs/troubleshooting.md:739` has a row for the raw os error 2 only. "no drive answers" is in
  `src/cli/drive.rs` only, on master and on all three branches. Not ruled.
- Severity: fix before production data; hours. The drive on home2 is switched off between sessions.

## 14. U3: `audit --action-plan` prints two fixes for one missing copy — CONFIRMED (ran)

- Two never-archived units: "ACTION PLAN (4 fixes)". Each unit gets one line for `copy_count` ("… volume write
  <NEW-LABEL> --init --full-confirm --move-to <location>") and one for `location_presence` ("… --move-to home
  (then the same again, one new copy each, for: offsite)"). Followed as printed, the first line is a cartridge
  the second line already covers. `status` in the same home gives the one right command: `collection run photos
  --label <NEW-LABEL> --init --full-confirm --move-to <LOCATION>`.
- Not run: the "one copy of two" case and `--json` (the reviewer's).
- Known: earlier audits (2026-09-17 #3, 2026-09-18, 2026-11-04 F4) found other faults in the same plan, since
  fixed. This one is not recorded. Not on a branch.
- Severity: fix before production data; hours. The weekly audit is the page the operator acts on.

## 15. U8: `stage clean --force`, and `config set defaults.min_copies 1` — PARTLY

- `stage clean --force` — confirmed (ran): `stage clean --unit alice/one --force` on a staged, never-written
  unit → "cleaned 1 stage set, 2 files removed", exit 0, no question, no terminal. Without `--force` it kept
  the set. `--dry-run` is refused ("Drop the flag to run it for real"). But this is documented consent, not a
  hole: the help says "--force: Release unwritten sets and units below their copy floor too". Known: review 16
  `catalog-policy.md:204` ("releases the staging of a version with no eligible copy with no prompt: `--force` is
  its documented consent"); issue 762 lists it as "not established". It is established now. The data is
  regenerable while the source is on disk.
- `config set defaults.min_copies 1` — partly (ran): it prints "set defaults.min_copies = 1 (was 2)" and no
  word on what that does. In a home made by `init` alone the audit then reads "needs 1". In a home made by
  `setup` or `first-run.sh`, which set `copies_at = { home = 1, offsite = 1 }`, the floor is the larger of the
  two and stays 2 (ran: still "needs 2"). `min_copies 0` is refused. So "lowers every unit's floor" is false for
  the homes the installers make, home2 included.
- Severity: nice to have. The useful part is the refusal wording and a list of what `--force` would release.

## 16. FR-1: step 13's default label is the first label even when it is sealed — CONFIRMED (traced; not run, as asked)

- `scripts/first-run.sh:2580` `ask LABEL "volume label" "${LABEL:-L6-0001}"`; `contrib/hosts/home2.profile:111`
  `LABEL=L6-0001`. With `--auto` the default is taken with no question (`ask`, :490-495).
- :2689-2691 `sealed)` → "already sealed — going on to the steps after the write". :3005-3022: with a passed
  full readback on record it is "not read again here". :3092: `if [ -n "$LOCATION" ]; then run tc volume move
  "$LABEL" --to "$LOCATION" || true; fi`. `volume move` of a sealed volume asks nothing (ran in a throwaway
  home: `volume "V1" moved to "offsite"`, exit 0). Then `audit` and the kit.
- So `--from 13 --location offsite` with Enter at the label writes nothing and records L6-0001 at offsite. The
  loaded cartridge is never compared with the label on that path.
- It needs a slip: `docs/handoff.md:251-252` passes `--label L6-0002`, and the script's own closing lines print
  the next command with `next_label`. Before the label there is one question (:2530, "Write another tape now,
  or finish one an interrupted run left (same label)?"), which a copy-2 operator answers yes. `audit` right
  after would show the unit short at home.
- Known / fixed: not found. Review 16 `verdict-v3.md:226` cites the same lines for another point.
- Severity: fix this year, cheap enough to do before home2's copy 2.

## 17. G8: tests run a debug build; home2 builds release without `--locked` — CONFIRMED, with two limits (traced)

- `scripts/first-run.sh:1040` `cargo build --release` (no `--locked`; also the prompts at :1359, :1745).
  `docs/handoff.md:179`: "step 3 builds the release binary from the v2.5.0 checkout". Gate:
  `scripts/mhvtl-verify-gate.sh:167` `cargo build --quiet`; lifecycle suite :338 and re-entry :196 the same;
  CI `cargo test --locked` (debug). `Cargo.toml` `[profile.release]`: `lto = true`, `strip = true` only.
  `grep -rn debug_assert src | wc -l` = 16.
- `release.yml`: trigger is the tag push alone; it builds `--release --locked` for musl, checks static, version
  and not-dirty, runs `scripts/prove-static-asset.sh` (`init --no-escrow` under qemu as a Westmere) and uploads.
  No `cargo test`, no `needs:` on CI, no check that CI is green for the commit.
- Limit 1: release builds are not unproven everywhere. CI builds the same static release on every PR and push
  and runs that `init` (ci.yml:180-214). The 2.0.0 real-drive run used a static release build
  (`docs/runs/2026-11-24…:10`). On home2, step 12's rehearsal runs the lifecycle suite with the installed
  release binary before the first write, and the handoff makes it required. What has never run is the gate or
  the test suite against a release build of the candidate.
- Limit 2: `Cargo.lock` is committed, so on a clean tagged checkout `cargo build --release` resolves the same
  versions; `--locked` only turns a silent lock update into an error. Cheap and right, small risk.
- Known: issue 762 has "Release workflow actions on moving tags" only. Not recorded otherwise; not on a branch.
- Severity: `--locked` before the tag (minutes, since the script at the tag is what home2 runs); one gate run on
  a release build is worth its hours; `overflow-checks` is the owner's.

## 18. P-1 / DA-1 numbers — PARTLY (most are right; two need correcting)

- Confirmed findings per round, from ADR-0012: round 1 = 57 (line 5138; `docs/audits/2026-12-13-review-round-1.md:15`
  "66 findings: 57 confirmed, 4 plausible, 3 already ruled, 2 already tracked"); round 2 = 32 (:5334); round 3
  = 14 (:5382); round 4 = 14 (:5403). Rounds 5 to 14: the ADR gives NO count ("confirmed findings from four
  finders and refuted none"). Round 15: 27 questions (item 364). Round 16: "About 50 defects, none refuted, none
  called a release blocker. Not a clean round" (`adr-369-draft.md:3`). So "57, 32, 14, 14, …, about 50" is
  right, and "the count is not falling" rests on three known points (14, 14, about 50), not on a series.
- RESTORE.sh lines (`git show <rev>:src/volume/heir/RESTORE.sh | wc -l`): 2026-11-19 end of day 3,225;
  2026-11-26 4,118 at the start of the day and 4,190 at its end; v2.0.0 (11-30) 4,597; v2.1.0 4,672; v2.2.0
  4,770; v2.3.0 4,968; v2.4.0 (12-10) 5,190; 2026-12-13 5,190; master now 6,265 (294,718 bytes); r32-heir
  6,546. Growth since the 11-26 review: 52% from 4,118, as P-1 says; 94% since 11-19.
- RESTORE.sh pin moves since 2026-12-13 (`git log e5d89f65 --since=2026-12-13 -G'const RESTORE_SH_SHA256' --
  tests/on_tape_golden.rs`): 15 commits on master, each a new sha256: 12-17 (1), 12-18 (1), 12-19 (2), 12-21
  (4), 12-22 (7). One more on r32-heir (c609768d, Q-PIN5). P-1's "five moves ruled in three days" counts
  RULINGS (items 366, 367 twice, 368, 369) and is right as that; the commits behind those rulings on 12-21 and
  12-22 are 11 on master, 12 with r32-heir. The script changed in 44 commits on master since 12-13.
- Commits: `v2.0.0..master` = 1,239 (right). Since 2026-12-13: 695 commits, `git diff --shortstat` over `src
  tests scripts` = 68,077 insertions, 32,337 deletions (right). `v2.4.0..master` = 895; the binary's "936" is a
  branch ahead of master.
- Last real-drive run record: `docs/runs/2026-11-29-heir2-c2-load.md` (2026-11-29, `mt` against the HP drive
  while a cartridge loads; `2026-11-29-split-check-home2.md` is home2's disk, no tape). The last record where
  RESTORE.sh restored from the real drive is `2026-11-25-restore-sh-speed.md` (11-24 to 11-25), and the last
  whole candidate run is `2026-11-24-2.0.0-real-drive.md` (11-23 to 11-24). Every record from 2026-12-01 on says
  "mhvtl only". So P-2's "2026-11-23 to 11-29" is right; DA-1's "the last real-drive run record is 2026-11-24"
  is five days early but right in substance. No record in `docs/runs/` is a drill.
- Severity: the numbers hold up. Stated most plainly: sixteen pin moves of the heir's script in six days, and no
  real-drive restore with any of them.

---

## Tripped over (one line each, not verified further)

- `setup` on a home whose catalog is gone, run without `--operator` on an account whose login is not the old
  operator's name, makes a second operator and (asked, or under `--yes --mint-escrow`) a second escrow identity
  beside the old keys, exit 0 (ran; see 1).
- `setup` run again reports "7. … already done" for timers that were never enabled; it tests for the files only
  (ran; see 3).
- C-3's proposed fix leaves the window between `staging/mod.rs:1098` and the INSERT open (ran; see 6).
- `drive status` with no drive and no `device_sg` adds "note: no backend is configured for this node" when one
  is configured (ran; see 13).
