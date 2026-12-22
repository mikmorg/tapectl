# Review 17, lens: PRAGMATIC USE (2026-12-22)

Tree: `.claude/worktrees/review16` (master e5d89f65). Binary: `/scratch/tapectl-d343/review17/tapectl`
(`tapectl 2.4.0 (v2.4.0-936-g5989c3fc-dirty)`), run only against throwaway homes with a drive path that
does not exist (`/dev/nonexistent-prag`). No tape device, no cargo, no docker, no sudo.
Each finding says **ran** (I ran it and quote it), **traced** (read in source or docs) or **judgement**.

**Two things I did that you must know.**
1. My first `setup --yes --home <throwaway>` wrote OUTSIDE the throwaway home: it made
   `~/tapectl-backups` and four unit files in `~/.config/systemd/user/` (`tapectl-backup.service/.timer`,
   `tapectl-audit.service/.timer`). setup said "made" and "wrote" for each, which it prints only for files
   that were not there, and neither timer was enabled. I checked that each named my throwaway home, removed
   the four files and the empty directory, and used `--no-timers` after. That is finding P-10.
2. The session scratchpad is shared and old. My first `key escrow-kit` went into an existing `kit/` folder
   there (files of 2026-12-21) and the command changed that folder's mode 0775 -> 0700. I moved my eight
   files out and set the mode back to 0775. Nothing of the older content was changed.

---

## 1. Verdict

The tape is fit for an heir: one slice is `age -d | tar x`, the script and the guide ride on every tape,
and nothing on the tape needs tapectl to survive. The operator's routine is also fit: two commands a
session, a good `status` screen, a runbook D that worked when I followed it. What is not fit is the path
to production: six releases (2.1.0 to 2.5.0) were each put "ahead of home2", sixteen review rounds have
run since 2026-12-13, round 16 still found about 50 defects, and the stop rule ("one clean round") cannot
be met by a system of this size read by fresh adversarial readers. Meanwhile the one test that decides
the matter, a restore by a person who is not the author, on the real drive, from the paper in the
envelope (#548), has never been run on any release. **The one change: stop the loop by rule now, freeze
RESTORE.sh and File 1, tag, and spend the next effort on the drill, not on round 17's fixes.**

## 2. What is good and should be kept

- **The tape does not need the tool.** File 1's "The short way" is seven commands and they are right
  (recorded 2.2.0 tape, `file-001` lines 3-29, read as an heir). Keep it at the top.
- **`tapectl status`** as the home screen: it named the right next command in every state I made
  (never archived, staged, dirty, after a failed write, after `db import`). ran.
- **`tapectl setup`**: ten steps, each says what it will do and did, safe to re-run, refuses to mint the
  escrow unasked. A non-expert gets through it. ran.
- **Runbook D** (`docs/keys-and-recovery.md:1218`): I deleted the catalog and followed it;
  `db import`, `db fsck`, `audit`, `stage list` all came back right, and the import named what a
  later tape needs (`catalog rebuild --from-volume`). ran.
- **The write is resumable and says so.** Ctrl-C, SIGHUP, a drive error and a power cut all end in one
  instruction, `volume resume <label>`, and a full readback continues where it stopped
  (`docs/troubleshooting.md:1969-2137`). traced.
- **`collection run` refuses before staging when the drive is not there** (exit 2 at once, not after
  hours of staging). ran.
- **The measured facts in `docs/runs/`.** They are what let me put real hours on every life below.
- **The kit carries its own `age`, `RESTORE.sh` and a tapectl**, each with a sha256 on the sheet.

## 3. The six lives, counted

Real figures are home2's (two Xeon L5640, HP LTO-6): `docs/runs/2026-11-09-handoff-i-1.9.2-and-copies.md`,
`2026-11-24-2.0.0-real-drive.md`, `2026-11-25-restore-sh-speed.md`. "Full tape" figures are
extrapolated from them and marked so.

| Life | Commands by hand | Decisions | Attention | Machine time | Where a careful non-expert stops |
|---|---|---|---|---|---|
| 1. Day one, own account (`quick-start.md`) | 12 to 20: install (2), maybe build tar 1.35 (8 lines), age 1.3.2 (1), `setup` (1, ten questions), root block (up to 4), enable timers (1), kit (1), key backup (1), plan + 2 writes (3) | drive, staging disk, 2 places, collection folder, backup dir, mint escrow | 1.5 to 2 h, most of it the 77-character secret copied and checked by hand, twice | 1.20 TiB: stage 3 h 51 m (before 2.1.1's speed-up), each copy 2 h 19 m write + 2 h 18 m readback: about 13 h. A full LTO-6: about 24 h (extrapolated) | Debian 12 / Ubuntu 22.04: must build tar from source. Debian 13 / Ubuntu 26.04: distro `age` is 1.2.1, too old. `setup` writes the timers and does not enable them; nothing later says they are off (P-4) |
| 1b. Day one, service user (`handoff.md` + `first-run.sh`) | about 25 for home2's fresh start | 14 steps, a profile file | half a day | the same, plus a release build (16 min measured) and the rehearsal | the handoff is 402 lines for one host; the real run shows two slips: `--from 13` with the test cartridge still loaded, and new dotfiles deleted in mistake for old (run record 2026-11-09) |
| 2. An ordinary month | 2 (`collection run … --init --full-confirm --move-to home`, `volume write … --move-to offsite`), + kit (1; 3 on a service-user host: chown, kit, chown, `handoff.md:292-294`), + print, 2 envelopes, 1 trip | when a change is worth two cartridges (nobody says: P-8) | 20 to 30 min at the machine, plus the kit paper and the trip | 100 GB: about 1 h. A full tape: about 24 h | every session seals two cartridges however little changed; the kit refresh is the step that will be skipped (P-5) |
| 3. Trouble | 1 to 3 each | few | minutes | a resume re-reads only what is left | see the table below |
| 4. Yearly drill + verify | 8 (`operator-guide.md:3470`) | which tape, which envelope | 1 h | whole-tape restore: about 15 h on home2 for a full LTO-6 (extrapolated from 505 GB in 10,829 s); needs scratch the size of the tape. A full verify: 4.5 to 5 h a tape | not an evening; overnight. Nothing reminds you it is due unless you run `audit` (P-4) |
| 5. The heir | about 15 on the short path | finding a drive | days to weeks to get a drive and a SAS card; then 15 h a full tape | as the drill | the hardware (P-9); 8 pages of sheet before the first restore command (P-6); no script path from a firm's raw copy (P-7) |
| 6. The maintainer | the chain: about 20 legs | every pin | 2 h 17 m wall for the 2.4.0 chain, in a booked window (`docs/runs/2026-12-10-…`), plus a real-drive day when tape bytes move | | 365,000 lines of Rust with tests, 21,000 of shell, a 5,919-line decision record; see section 4 |

**Trouble, each followed in `docs/troubleshooting.md`:**

| Case | Does the operator reach a good state alone? | Evidence |
|---|---|---|
| Write fails half way; power cut during a write | Yes: `volume resume`, same cartridge | `:1969`, `:2055`, `:2111`; traced, no drive |
| Tape fails its readback | Yes: quarantined, "write the data to another one", staging is still held by the copy loop | `:2421`, `:2547`; traced |
| Cartridge will not load / drive not ready | Yes for what software can say (`no cartridge loaded`, the OS error table) | `:1405`, `:729`; ran the no-device forms |
| Lost catalog, backup exists (runbook D) | Yes, if they find runbook D. The tool's own error does not name it (P-3) | ran |
| Lost catalog, no backup (runbook C) | Probably: 336 lines, but step 3 worked as printed; the tool then prints a new archive's next steps | ran `init --escrow-public-key` |
| Dead drive, or a new one | No runbook. I found the way by trial: `drive add`, then `config remove 'backends.lto[old]'` (P-9) | ran |
| Full staging disk | Documented (`:1060`, "asked about"); not run, I could not fill a disk within the rules | traced |

## 4. Findings, most important first

### P-1. The release loop has no reachable end, and it is what keeps production data off the format
- **Evidence (traced).** ADR-0012 item 346: "review rounds continue until one comes back clean … no
  verified defect". Confirmed findings by round: 57, 32, 14, 14 (items 347-354), then rounds 5 to 15,
  then round 16: "About 50 defects, none refuted, none called a release blocker. Not a clean round, so
  another follows" (`adr-369-draft.md`). `git log v2.0.0..HEAD`: 1,239 commits in 22 days.
  RESTORE.sh: 4,118 lines on 2026-11-26, 4,597 at v2.0.0, 5,190 at v2.4.0, 6,265 now, a 52% growth
  after the 2026-11-26 review asked for "a ceiling and an admission rule" (its RD-6). Five moves of its pin were ruled in three
  days: items 366, 367 (twice), 368 ("the final move") and 369 ("beyond item 368's final move"). The round-16
  rulings say of one area: "the mode-keeping code that has regressed in every round" (`r32-rulings.md`).
  `v2.1.1`, `v2.2.0`, `v2.3.0`, `v2.4.0` are "tagged and installed nowhere" (`docs/handoff.md:3-14`).
- **Why it matters.** Each round's fixes are new code read by nobody but their author, which is where
  the next round finds its defects. The count is not falling to zero and will not. The data meanwhile
  sits on two Layout 2 tapes ruled "test articles" and on disk.
- **Who meets it.** The owner, now. **Severity:** it is the thing that blocks 2.5.0 in practice.
  **Cost:** a ruling. **Owner's decision:** yes.
- **What I would rule.** (a) Stop at this round: land what is in flight, no round 17 before the tag.
  (b) After the tag, RESTORE.sh, File 0 and File 1 change only for a defect that loses or misreports
  data on a sound tape with GNU tar, or one the drill finds. bsdtar, BusyBox tar, read-only roots,
  nested unit roots and wording go to File 1's text or to tapectl, which can be patched. (c) The next
  whole-code review is after the drill, and is asked one question: "what would have hurt the drill?"

### P-2. The script that will be on the production tapes has never run on a real drive, and no person but the author has ever restored anything
- **Evidence (traced).** The last real-drive runs are 2026-11-23 to 11-29, with scripts `1aa02316…`
  and `ddce81da…` (`docs/runs/2026-11-24…`, `2026-11-25…`). The script is now `eabe1268…` (item 368)
  and moves again (369): about 2,100 lines newer, with post-quantum keys since 2.2.0. mhvtl is its only
  proof. #548 (the drill, severity high) is open since November. #549 (read one tape in a second
  drive) is open and deferred: "all copies share that drive. An heir's drive will be a different one."
  No file in `docs/runs/` records a drill.
- **Who meets it.** The heir. **Severity:** fix before production data. **Cost:** two days of the
  operator's time, one borrowed or bought LTO-6/7 drive for #549. **Decision:** who the second person is.
- **Make the drill a real one:** another person at the keyboard, the secret typed from the OFF-SITE
  envelope's paper, the kit copied from the envelope's stick, a machine with no tapectl home, the
  sheet and File 1 as the only instructions, the author silent and taking notes. Every question that
  person asks is a finding worth more than a review round.

### P-3. A lost catalog's first error offers three ways to start over and not the one command that brings it back
- **Evidence (ran).** With `tapectl.db` deleted from a home whose keys, config and backups were intact:
  `error: tapectl is not initialized at …: there is no catalog … To start a new archive there:
  `tapectl setup` …, or `tapectl init` … which mints a NEW escrow identity … To read tapes of an
  existing archive … `init --operator NAME --escrow-public-key KEY``. `db import` is not named
  (`src/startup.rs:422`; the same text on r31-a at `:473`). Following the first remedy:
  `setup --yes --mint-escrow --no-timers` made a new EMPTY catalog ("made …: the catalog tapectl.db,
  keys/; kept the config.toml") and then stopped: `refused: …/keys/<op>-primary.age.key already
  exists — tenant "<op>" has no row, so that file is left over from an earlier home; move it out of
  keys/ first`. So the tool's own words lead a careful person to an empty catalog and to moving the
  archive's real keys aside. The keys were not overwritten (checked by sha256).
- **Who meets it.** The operator, on the worst day. **Severity:** fix before production data.
  **Cost:** hours. **Decision:** no (words), unless you want setup to refuse outright.
- **Fix.** When the home has `keys/` or `config.toml` and no catalog, say so first: "this home had a
  catalog: `tapectl db import <newest backup>` (runbook D), or runbook C". `setup` on such a home
  should refuse at step 1 with the same line, before it makes a catalog. After
  `init --escrow-public-key`, print the rebuild's next steps, not a new archive's (ran: it prints
  `tenant add`, `drive add`, `collection add`; the doc at `keys-and-recovery.md:927` apologises for it).

### P-4. Nothing tells the operator that a year has passed
- **Evidence (traced, part ran).** `setup` writes the two timers and prints a line to enable them
  ("setup writes the files only"); if that line is skipped nothing later says so: `status` and `audit`
  in my home, with no timer enabled and no backup ever made, said nothing about either (ran). The
  audit's check list has no backup-age check (`src/cli/audit.rs`: `drill_age`, `verify_age`,
  `escrow_kit_stale`, … and none for the catalog backup or the key copy). The weekly audit unit counts
  exit 1 as success (`SuccessExitStatus=1 75`, `src/setup.rs:1021`), and `drill_age`, `verify_age` and
  `escrow_kit_stale` are warnings, so a drill a year late, a tape never verified and a stale kit all
  end as a green unit in a journal nobody reads. The service-user install has an optional
  healthchecks ping, off by default; the `setup` install has none.
- **Who meets it.** The operator in year two. **Severity:** fix this year (before the first drill is
  due). **Cost:** a day. **Decision:** small (a config key and a default).
- **Fix.** One `[notify]` command or URL that the timers call with the audit's one-line summary on any
  finding, warnings included. Two audit checks: newest catalog backup older than N days, and "keys
  changed since the last `db backup --include-keys`". `status` says when the timers are not active.

### P-5. The Heir Kit asks for the most work after every write, and the audit measures the wrong thing
- **Evidence (traced + ran).** "Re-run it after every write session", then "Print the new COVER.txt and
  replace the one in each envelope, with the new catalog.db.age, the kit's RESTORE.sh, age, age-keygen
  and the binaries on the media" (`docs/handoff.md:298-300`, `operator-guide.md:3582`). That is two
  tamper-evident envelopes in two buildings, opened after every session. `escrow_kit_stale` clears when
  the files are regenerated on the host's own disk; whether any envelope was refreshed is unknown to
  it. The real run shows the result: "Open for the operator … print the new COVER.txt and replace it in
  each envelope" was still open when the record closed (`docs/runs/2026-11-09…`, last lines).
- **Why it is less bad than it looks.** A stale kit loses convenience, not data: the secret opens every
  tape, and each tape carries the cross-volume index (`--where --all`). The sheet says so in CUSTODY.
- **Who meets it.** The operator monthly; the heir if the place list is stale. **Severity:** fix this
  year. **Cost:** days. **Decision:** yes (ADR-0009/0017 list the kit's contents).
- **Fix.** Split the kit in two. A permanent part, made once: the secret's sheet, the one-page card
  (P-6), `age`, `RESTORE.sh`. A refreshable part: the tape list with places, and `catalog.db.age`.
  Only a new place or a new cartridge generation changes what the heir must know; say that a refresh
  is owed then, not after every write. Add `key escrow-kit --deposited <place>` (a record, like
  `drill record`) so the audit can say "the copy at offsite is 14 months and 9 tapes old".

### P-6. There is no one-page path on paper
- **Evidence (ran).** The `COVER.txt` my kit made is 487 lines, about 8 printed pages. The first restore
  command is on line 208, in the sixth section, about the fourth page. File 1 is 1,922 lines and about 19,500 words on the
  recorded 2.2.0 tape (115,756 bytes now). File 1's "The short way" is one page and good, but it is on
  the tape: the heir reads it only after the drive works.
- **Who meets it.** The heir, first hour. **Severity:** fix before production data (it is cheap and it
  is the first thing they hold). **Cost:** hours. **Decision:** the sheet's text (not an on-tape pin).
- **Fix.** Page 1 of the sheet is a card: what you need (a Linux PC, a drive of generation N or N+1,
  a SAS card; or a firm), then the ten lines: copy the kit, PATH, type the secret, check the
  fingerprint, `setblk`, `fsf 2`, `dd`, `--info`, `--restore --all`, the closing check, and "a full
  tape takes most of a day". Everything else follows as reference.

### P-7. The heir with no drive is sent to a firm for "a raw copy of each tape file", and from there has only the by-hand steps
- **Evidence (traced).** Sheet, WHAT TO DO FIRST 2: "Ask the firm for a raw copy of each tape file and
  decrypt the copies yourself (the guide on each tape, its File 1, says how)." File 1 (2.2.0, lines
  452-459) points at "Manual Recovery Steps". RESTORE.sh has no mode that reads a folder of dumped
  files; tapectl's `restore` has `unit`, `volume`, `file` and `raw-volume`, all from a drive (ran `--help`). A full LTO-6 is about 2,400
  slices (run record: 2,339 to 2,386 files). The same gap faces a warehouse deposit
  (`operator-guide.md:2689`: per-slice by hand).
- **Who meets it.** The heir most likely to exist: no drive, some money. **Severity:** fix this year.
  **Cost:** days. **Decision:** yes (where it goes).
- **Fix, without growing the script on tape:** give tapectl (which the kit carries and which can be
  patched) `restore volume --from-dump DIR`, the reverse of `restore raw-volume`. Until then the sheet
  should say honestly that a raw copy means the manual steps, slice by slice.

### P-8. The operating model for data that changes is never told to the operator
- **Evidence (traced + ran).** No append (ADR-0003), full-only units (`design-errata.md:50`), so a
  changed file means the whole unit again, on two fresh cartridges, sealed however little is on them.
  ADR-0003 answers with "batching discipline"; no operator document says what that is. I found no
  sentence in `quick-start.md`, `concepts.md` or the operator guide that says when a write is worth
  two cartridges, or that tape is for finished things. `collection plan` printed the largest unit as a
  share of the tape, not the batch (ran: "largest unit … 0.0% of the tape's 2.21 TiB budget").
- **Who meets it.** The operator, month two, holding a 20 GB change and a 2.5 TB cartridge.
  **Severity:** fix this year. **Cost:** hours. **Decision:** no.
- **Fix.** Half a page in the Quick start: "Tape is for folders that have stopped changing. Shape units
  so that most never change again (a year, a project, a trip). Keep live data on an ordinary disk
  backup. Write when the pending batch is worth a cartridge, or once a year." And one line in
  `status` and `collection plan`: "pending: 14 GiB, 0.6% of a cartridge".

### P-9. The largest risk to the heir is hardware, and the tool has no runbook for it
- **Evidence (web + traced).** An LTO-6 cartridge is read only by LTO-6 and LTO-7 drives (lto.org
  generation table). IBM withdrew LTO-6 drives and media in December 2022, and a reseller's notice
  gives 2026-03-31 as IBM's last LTO-7 shipment. So in ten years the heir needs a 15 to 25 year old drive. In the docs I found
  no runbook for "the drive died" and none for "move the archive to a newer generation" (grep over
  `docs/*.md`); replacing a drive is `drive add` then `config remove 'backends.lto[NAME]'`, which I
  found by trial (ran). The 2026-11-12 intent review's D6 (a third copy in a cold cloud, about $15 a
  year, "a medium that needs no drive") was never done; the deposit path exists and was rehearsed on
  mhvtl only (`docs/runs/2026-11-20-warehouse-write-back.md`).
- **Who meets it.** The operator when the drive fails; the heir always. **Severity:** fix this year.
  **Cost:** a day of writing, a spare drive's price. **Decision:** yes (buy a spare; do D6).
- **Fix.** Two runbooks ("the drive is dead", "a new generation"), a spare LTO-6 or LTO-7 drive kept
  with the kit's place written on the sheet, and one real deposit of one real volume.

### P-10. `tapectl --home DIR setup` writes outside DIR without asking under `--yes`
- **Evidence (ran, to my cost).** See the note at the top: `~/tapectl-backups` made, four user unit
  files written naming the throwaway home. The review brief itself assumed `--home` was a fence.
  A second run for the real home then says "timers … serve another home" (`src/setup.rs`, `timers()`).
- **Who meets it.** Anyone trying tapectl in a scratch home first, which the walkthrough invites.
  **Severity:** nice to have, but cheap. **Cost:** hours. **Decision:** a default.
- **Fix.** With a home that is not the account's default, `--yes` skips the timers and says so;
  `--timers` asks for them.

### P-11. `audit --action-plan` prints three overlapping fixes for one job
- **Evidence (ran).** Two staged units, one of them dirty: fix 1 "volume write <NEW-LABEL> … for 2
  units", fix 2 "volume write <NEW-LABEL> … --move-to home (then the same again … offsite) for 2
  units", fix 3 "snapshot create … && stage create … && volume write …". Read literally that is more
  cartridges than the two the job needs. `status` on the same home gave the right two lines.
- **Severity:** nice to have. **Cost:** hours. **Decision:** no. Simplest: the action plan ends with
  "or see `tapectl status` for the one next step".

### P-12. The drill record proves nothing about what was done
- **Evidence (ran `drill record --help`).** It stores the label, the script's sha256, this host's tar
  and age versions and a note. Not which key, whose hands, which envelope, how long, or the verdict.
- **Severity:** nice to have. **Cost:** hours. **Decision:** no. `--key-from paper|file`, `--by NAME`,
  `--envelope PLACE`, `--hours N` as free fields would make next year's drill pick the other envelope.

**Known items whose priority I think is wrong.**
- **#549 (second drive) is "deferred". It should sit beside #548** as a condition of calling the tapes
  production. It is the only check of the claim the whole design rests on: someone else's drive.
- **R9 (#610/#762, "no `db backup` reminder in the write output") is filed as small.** With P-4 it is
  the operator's only prompt at the right moment; build it with P-4.
- **Item 365 Q24-Q26 (remove `volume rewrite`, freeze LBP, merge health verdicts "after the drill")**
  is right, and round 16 still spent verified findings on `volume rewrite` (WP-1, WP-3). Until it is
  removed, mark it experimental in `--help` and stop reviewing it.

## 5. The plain comparison

**Against the simplest thing (tar, age, `mt`, a text file of what is where).**
tapectl's tape IS the simplest thing plus a map: that is its best property. What tapectl adds on top:
a plan before the write so a tape never ends by surprise; identical copies from one staging, each read
back in full; a catalog that can be rebuilt from the tapes; one file restored without reading the
tape; no file name in the clear; per-person keys with one escrow key on every tape; an audit of copies
and places. What the simple way has that tapectl lacks: a person can hold all of it in their head, and
fix it in an afternoon after three years away. The 2026-11-12 review priced a tested tool with a
catalog and readback at 3,000 to 6,000 lines; tapectl is about sixty times that with its tests.

**Against existing tools** (facts checked on the web today, no project detail sent):

| Tool | State | What it gives that tapectl lacks | What it lacks for this purpose |
|---|---|---|---|
| Bareos / Bacula | Bareos 26.0.0 on 2026-12-16; Bacula 15.0.3 in 2025 | incrementals and differentials, schedules, spanning, copy jobs, a community that fixes it for you | its own block format, not tar; without the catalog you need `bls`/`bextract`, and "bextract cannot restore encrypted files"; paths and owners are not encrypted; a database and three daemons |
| Amanda | last release 3.5.4 in July 2023, no commits since | the nearest in spirit: a 32k text header on each dump names the `dd | tar` command | dormant; encryption is wrapper scripts; no catalog rebuild command found |
| LTFS, plain files | reference 2.4.9.1 on 2026-11-11, LTO-5 to 9 | the easiest heir path there is, if unencrypted: mount, copy | needs the LTFS software and FUSE (builds listed only up to Ubuntu 20.04 / RHEL 8); no software encryption; names in a plain index; an interrupted unmount can cost the index |
| restic / borg to disk, tape as second tier | restic 0.20.0, borg 1.4.5, both live | the right tool for data that changes: dedup, cheap daily runs | tape is not a backend; the heir needs the tool and one shared password; no per-person keys, no escrow |

**Is the gap worth owning a custom tool?** For the FORMAT, yes without doubt: no existing tool gives an
heir a restore with stock tools, no database and no names in the clear, and once written a tape costs
nothing to own. For the TOOL, yes for its core (plan, stage once, write, read back, catalog, audit,
rebuild) and no for its edges. The risk of owning it is low exactly because the tapes do not need it:
if tapectl were never built again the archive would still restore. So the cost that matters is not
"will it rot" but hours of the owner's attention, and those are being spent on the tool, not on the
archive. Use restic or borg for live data beside it; do not teach tapectl incrementals.

## 6. What I would cut, simplify or stop

| Stop or cut | What it costs to keep |
|---|---|
| Whole-code review rounds before the tag | about 50 verified findings a round, each a fix that needs its own review; five pin moves ruled in three days |
| Growth of RESTORE.sh (6,265 lines, 225 functions) for non-GNU tars, read-only roots, nested roots, repeat runs | every line is on every tape for ever and cannot be patched; the heir's main path is GNU tar on Linux with the kit's age |
| `volume rewrite`, compaction, the `research` feature, overlapping reports | already ruled out "after the drill" (items 339, 341, 365); until then they draw review findings and chain legs (a third clippy target, the shaping leg) |
| A second installer | `first-run.sh` is 3,206 lines for one host's shape, with its own re-entry and upgrade harnesses; `tapectl setup` covers the common case. Keep first-run for home2, stop generalising it |
| The handoff's history | `docs/handoff.md` spends its first 80 lines on which tags were never installed; the operator needs the 25 commands |
| JSON key and exit-code tidying before there is a second consumer | each is a "contract" ruling and a harness edit |
| Docs volume | 1.2 MB of user-facing markdown; the operator guide is 4,736 lines. Nobody will read it in year three. A 2-page routine card (month, year, trouble: one line each with the section to open) would be used |

**The maintainer, three years on.** Can they fix a bug safely? A bug that touches no tape byte: yes.
`cargo test` (about 5,900 tests), the byte pins and the recorded tapes will catch a format slip, and
`docs/development.md` (169 lines) is short enough to read. A bug in RESTORE.sh: only with the whole
rig (the u26 container as uid 1000, mhvtl with TD8 and TD6 drives, the pinned age, a PR's CI), which
is why that file should now stand still. The chain's 2 h 17 m is proportionate for a release that
writes tapes; it is not proportionate five times in a month for releases nobody installs.
What is missing for that person is one page: "after a long break: these ten commands prove the tree;
these files never change without the owner; this is the smallest safe fix."

## 7. The three lists the owner asked for

**The five changes that would most improve real-world use**
1. End the loop by rule, freeze the heir's script, tag (P-1).
2. Run the drill with a second person and the off-site envelope, and read one tape in a second drive
   (P-2); record hours and every question asked.
3. Make the system speak first: a notify hook, backup-age and timers-off checks, warnings that reach a
   person (P-4), and `db import` named where a lost catalog is first met (P-3).
4. A one-page card on the sheet, and a kit split into a part made once and a part refreshed (P-5, P-6).
5. Tell the operator the operating model, and prepare for the drive's death: half a page on what
   belongs on tape and when to write, two runbooks, a spare drive, one real cold deposit (P-8, P-9).

**Before production data depends on it**
- The drill as in P-2 passes, on the tagged release's own tapes.
- One tape read in a second drive (#549), or the owner rules in writing that the risk is taken.
- `db backup --include-keys` taken to a medium off the host, and runbook D followed once from it on
  another home (it took me four commands).
- The timers are enabled and something pings a person when they fail or warn.
- The originals stay on disk until both copies have read back and the drill has passed (the handoff
  already says so: keep it).
- P-3's words fixed: they are met on the worst day.
- The sheet's page-one card (P-6): the heir's first hour.

**What to stop polishing**
- RESTORE.sh, File 0, File 1, RECOVERY.md: stop at this pin.
- Commands ruled for removal after the drill.
- Exit codes, JSON keys, help wording, refusal texts for states only sqlite can make.
- The decision record's completeness. ADR-0014 to 0019 gather it well; item 370 and up should be rare.
- The harnesses' own edge cases.

## 8. What I could not check, and what I would check next

- **Anything with a drive.** Every write, resume, readback, verify, rebuild-from-tape and RESTORE.sh
  run is from documents and run records. I ran RESTORE.sh only for `--help`, with `TAPE_DEVICE` set to
  a path that does not exist.
- **A full staging disk, a power cut, a second signal**: read, not run.
- **The current File 1.** I read the recorded 2.2.0 tape's copy; the present one is about 3 KB longer.
- **`first-run.sh` end to end** (sudo). I read its header and the handoff; CSD-1 and CSD-2 of review 16
  already cover its step 13.
- **Times on a modern host.** All hours are home2's Westmere; a CPU with SHA extensions would shorten
  the restore's check (3,935 s of 10,829 s there).
- **Whether a non-expert can really type and verify the 77-character secret** first time. Only the drill
  says.
- **Next:** I would sit beside the second person at the drill and write down every hesitation. Then I
  would time one ordinary month on home2 with a stopwatch, the envelope trip included.
