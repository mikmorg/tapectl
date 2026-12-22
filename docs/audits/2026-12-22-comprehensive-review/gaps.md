# Review 17, lens: GAPS (what is missing)

Tree read: `.claude/worktrees/review16` at `e5d89f65`. Branches `r31-a`, `r32-heir`, `r33-rebuild`
checked for each finding: none of them touches `docs/handoff.md`, `docs/design/threat-model.md`,
`.github/`, `contrib/` or the build lines cited below. Binary run: `/scratch/tapectl-d343/review17/tapectl`
(`2.4.0, v2.4.0-936-g5989c3fc-dirty`), only with `--home` in the scratchpad. Each finding says
**ran**, **traced** or **judgement**.

"Production data depends on the system" has two moments, and I use both:
- **Gate A**: the drill's verdict makes L6-0001 and L6-0002 production (item 268). The originals
  are still on home2's disk. Tape is a second and third copy.
- **Gate B**: the first unit is marked tape-only, or the originals disk is the thing that failed.
  From then on the tapes are the data.

Most gaps below must close before Gate B, not before Gate A. That is the main message.

---

## 1. Verdict

The tool is better proven than most archives I have seen, and the tape-only gate is conservative
(4 copies in 2 places by default, a hard refusal with no copy on tape).
What is missing is almost all **around** the tool: nobody is told when a timer fails or a yearly
job falls due, every proof so far shares one drive, one host and one author, and the release that
goes to production has never touched a real drive.
None of this needs a new feature; most of it is a page, a checklist, three drop-in files or one
bought drive.
The one thing I would change: write a one-page **"before the first tape-only"** checklist and hold
Gate B on it (a ping that reaches a phone, a second-drive read, a drill with written pass
criteria run by someone other than the author, an off-host copy of the keys).
Until that page is ticked, treat the tapes as copies and keep the originals.

---

## 2. What is good and should be kept

- **The tape-only gate.** `unit mark-tape-only` holds a unit to twice its copy floor and refuses
  outright when no tape holds it (`docs/operator-guide.md:2066-2156`). This is where data starts to
  depend on the system, and it is the most careful command in the tool.
- **The 2.0.0 real-drive series** (`docs/runs/2026-11-24-2.0.0-real-drive.md`): 2.28 TiB to the real
  early warning with LBP armed, a 505 GB unit cut across two cartridges and restored identical by
  the heir's script, a rebuild from tape. Real size, real tools, with a "Not covered here" list.
- **Run records that say what they did not prove.** Every record ends with "Not covered". Keep it.
- **The heir's hardware pages.** File 1 and the cover sheet tell the heir which drive generations
  read the tape, SAS and HBA, "not a RAID controller", and not to hand the sheet to a recovery firm
  (`src/volume/layout.rs:354-476`, COVER.txt generated in a throwaway home, **ran**).
- **Pins where a download is trusted:** age by tarball sha256 (`scripts/first-run.sh:1700`), GNU tar
  by sha256 (`contrib/hosts/home2-prep.sh:192`), `--locked` in CI, a blocking `cargo audit` with an
  empty ignore list (`.cargo/audit.toml`), the toolchain pinned.
- **The heir CI job** turns a skipped tool into a failure (`TAPECTL_REQUIRE_HEIR_TOOLS=1`) and runs
  the real Go age against tapectl's ciphertext (`.github/workflows/ci.yml`, job `heir-script`).
- **Clocks in `audit`:** `verify_age`, `no_full_verify`, `drill_age`, `escrow_kit_stale`,
  `collection_unsynced`. The facts are there. What is missing is delivery (G1).
- **The ping in the wrappers works.** I ran `tapectl-scheduled-audit.sh` against a throwaway home
  with `TAPECTL_HEALTHCHECK_URL` on a local listener: it sent `/start` then the bare URL on a clean
  audit, and `/start` then `/fail` on a violation (**ran**).
- **The threat model is honest** on integrity versus authenticity and on the unaudited
  post-quantum code (`docs/design/threat-model.md` §1, §1.2).

---

## 3. The proof table (group 1)

Columns: T = plain `cargo test` (fakes, MemStore, stand-in age unless noted). G = mhvtl gate, real
`age`/`mt`/`tar`/`dd` on a virtual tape. U = Ubuntu 26.04 container as uid 1000. R = recorded tapes
2.0.0 and 2.2.0. D = a real drive run in `docs/runs/`.

| # | Promise (where made) | T | G | U | R | D | Never proven |
|---|---|---|---|---|---|---|---|
| P1 | Data comes back with stock tools, no tapectl (README; format §2 item 1; File 1; sheet) | yes | yes | yes | yes, each tape's own script | **2.0.0's script only**: a 505 GB unit with a tenant key; small units with the primary, backup and escrow keys of a throwaway home (Run 1); X25519, 2026-11-23/25 | 2.5.0's script on a real drive; a post-quantum key on a real drive; the escrow secret typed from paper; a whole tape; another person; another drive |
| P2 | File 1's by-hand steps work as printed (File 1) | `file1_as_written`, stand-ins | no leg (#762 R7, known) | yes | no | no | on any tape device |
| P3 | Catalog rebuild from tape with the escrow key (format §2 item 2) | yes | yes | - | yes | single tapes, 2.0.0 Run 3 step 6, Run 4 step 3 | a whole archive rebuilt on a new host from kit plus tapes on real hardware |
| P4 | No content metadata in plaintext (format §2) | yes | leak scan | - | - | lifecycle first-year check, 2.0.0 Run 1 | fine |
| P5 | Short seal and a unit continued at the real early warning (README; format §5) | hook | span and short-seal scripts, outside the gate (#762, known) | - | no short tape recorded | 2.0.0 Runs 3 and 4 | not since 2.0.0 |
| P6 | The drive checks every block (README) | yes | TD6 leg | - | - | 1.8.0 acceptance; 2.0.0 Run 3 `"write_lbp": "on"` | fine |
| P7 | "Readable for decades", in the heir's drive (sheet; File 1 drive table) | - | - | - | - | one drive, the one that wrote; oldest tape under 3 months and about to be erased | a second drive (#549, deferred by item 251); time |
| P8 | The Heir Kit works: catalog opens with the secret, pinned age runs, static binary runs anywhere (keys-and-recovery; sheet) | yes | first-run harnesses | yes | - | 1.x kits only | a 2.x kit opened from the paper secret on a machine that is not home2 or vm-desk1 |
| P9 | Post-quantum files open with stock age 1.3 (release notes 2.2.0) | C2SP vectors; real age in CI heir job | yes | yes | yes | no (low risk: not drive-dependent) | independent audit of the `pq` code (written down) |
| P10 | Upgrade in place from 2.2.0 on (README "Upgrading") | yes | `upgrade-mhvtl.sh`, 2.2.0→2.3.0, 2.3.0→2.4.0 | - | - | **never** | the first real upgrade will run on the production catalog |
| P11 | Timers back up daily and audit weekly; audit names what is short (guide; handoff) | yes | - | yes | - | 1.x on home2 | that anyone is told (G1) |
| P12 | Catalog back from `db backup`, the kit, or the tapes; move to a new host (install §8, §9; runbooks C, D, E) | yes | partly | - | rebuild | rebuild from one tape | host loss rehearsed on real hardware; §9 has no test and no run record (grep of `tests/`, `scripts/`, `docs/runs/`: nothing) |
| P13 | A warehouse (cold cloud) copy can be brought back (guide "Getting the bytes back") | - | one rehearsal, 3.3 MiB, mhvtl, **no provider** (`docs/runs/2026-11-20-warehouse-write-back.md`) | - | - | no | against a real bucket, at size, after a thaw |
| P14 | A bad slice is left out and the other copy fills it (format §7; File 1) | injection | hooks | - | - | **never**: "a read error cannot be made to order" (`docs/audits/2026-11-26-…:520`) | a real medium error; spacing past an unreadable block on the HP |
| P15 | The release's static binary is the tag's source (handoff "Finish"; sheet) | - | - | - | - | - | provenance: see G5 |
| P16 | The installed binary behaves as the tested one | every suite but the three perf scenarios is a **debug** build; the gate and lifecycle suite run `cargo build --quiet` (`mhvtl-verify-gate.sh:167`, `lifecycle-suite.sh:338`) | debug | debug | debug | 2.0.0 series used a release build; step 12 rehearsal at install (53 checks) | 2.5.0 in release profile, before the production write: see G8 |

**Proven only by the same drive, host and person that wrote it:** everything in column D. Every
real-drive run is the HP `HUJ808A5L4`, on home2 or lent to vm-desk1 (a VM on home2), driven by the
owner or by an agent that had the repository. No tape has been read in another drive, on another
machine, or by a person who did not write the tool.

**What CI does not run that a release depends on:** the mhvtl gate (the only real-tool test of the
heir path on a tape device), the lifecycle suite, the span and short-seal acceptance, the upgrade
harness, the u26 container as uid 1000, the perf suite, any real drive. `release.yml` runs no test
and does not ask that the tagged commit's CI was green (**traced**, the workflow). The proof of a
release is a Markdown record written by the agent that ran the chain; the raw logs are on
`/scratch`, which is not backed up (`/scratch/tapectl-gate/run-20261210-173455` still exists today,
**ran** `ls`). That is acceptable for one developer, as long as it is known.

**After real time:** nothing can be proven yet. No tapectl tape older than November 2026 exists,
and those two are erased by the fresh start. 2.x has zero production hours: 2.1.1, 2.2.0, 2.3.0 and
2.4.0 were tagged and installed nowhere. `git describe` on the review binary reads `v2.4.0-936`:
the review binary is 936 commits past the last tag, twelve days on. The review loop is the
only brake. That argues for Gate B being a date, not a feeling (G3).

---

## 4. Findings, most important first

### G1. Nobody is told. The ping exists; the production install never sets it.
- **Claim.** On home2 as the handoff installs it, a failed backup, an audit violation and a
  TapeAlert reach the journal only. An overdue verify, an overdue drill and a stale Heir Kit are
  warnings, which the wrapper reports as success, so they reach nobody even with a ping set.
- **Evidence.** `docs/handoff.md`: no line names `TAPECTL_HEALTHCHECK_URL` (grep, **ran**).
  `contrib/hosts/home2.profile` has no such key. `contrib/systemd/tapectl-scheduled-audit.sh`: exit
  1 takes the same `ping_hc ""` as exit 0 (**traced**); I ran it on a throwaway home and saw
  `GET /hc/start`, `GET /hc` on clean and `GET /hc/fail` on a violation (**ran**). No unit has
  `OnFailure=`. `audit` has no check for the age of the last `db backup`; `status --json` carries
  `last_backup`, text `status` does not (review 16, known).
- **The ruling.** Item 250: "no notification is built in … a failed scheduled job reaches nobody
  until such a tool exists." I do not ask to reverse it. I say its consequence is being carried
  into production by omission. Setting a URL in three drop-ins builds nothing, and item 250 itself
  says "the optional ping the scheduled wrappers already carry is left as it is".
- **Who meets it.** The owner, in year two or three: a backup timer that died at a reboot, a
  verify fourteen months old, both tapes rotting unread. This is the stated top risk of the whole
  design ("future-self failure") and it is the one with no machinery pointed at a human.
- **Severity.** Fix before production data (Gate A). **Cost.** One hour.
- **Cheapest adequate close.** (1) A handoff step after step 14: three drop-ins with a
  healthchecks-style URL (audit, backup, drive poll). A dead-man check on that service also covers
  "the timer never fired", "home2 is off" and the silent exit 75. (2) Two recurring entries in the
  owner's own calendar: "tapectl: verify both tapes" and "tapectl: heir drill", yearly. That
  delivers the warnings without making the advisory audit blocking. (3) One sentence in the
  handoff: "without step N, nothing tells you".
- **Owner's decision.** Yes: the channel. No code.

### G2. Every copy and every proof share one drive. The heir's drive will be another one.
- **Claim.** Both production tapes will be written by the one drive that has ever read a tapectl
  tape. After a house fire the surviving tape must be read by a drive that never has. There is also
  no written plan for the day the HP dies.
- **Evidence.** #549 open and `deferred`; item 251 "A second LTO drive does not gate production".
  All records in `docs/runs/` name `scsi-HUJ808A5L4`. Operator docs: grep for a spare, a second or a
  replacement drive in `operator-guide.md`, `troubleshooting.md`, `install.md`, `concepts.md`,
  `keys-and-recovery.md` returns nothing (**ran**). **Judgement** on the risk.
- **Where I disagree with the ruling.** Item 251 is right that it should not gate the install. It
  is wrong as a standing deferral. LTO interchange is very reliable, so the chance is small; but
  the failure is common-mode (it takes both copies) and it is invisible to every check tapectl has,
  because every check uses the same head. The whole product promise is "read by someone else,
  later". This is the only part of that promise no test environment can ever prove. A second drive
  also answers "the last drive died" and makes the yearly offsite verify possible without bringing
  the offsite tape home.
- **Who meets it.** The heir, or the owner after a fire.
- **Severity.** Fix this year, and before Gate B. **Cost.** A used LTO-6 or LTO-7 drive, or one
  visit to someone who has one, plus a day: `RESTORE.sh --info` and `--verify` of one production
  tape there, recorded under `docs/runs/` with the drive's identity (#549's own criteria).
- **Owner's decision.** Yes (money, and amending item 251 from "deferred" to "before tape-only").

### G3. The drill that makes the tapes production has no written pass criteria.
- **Claim.** Item 268 hangs the largest verdict in the project on the drill. The handoff says to
  run five modes "and compare". It does not say on which machine, with which key, by whom, what is
  compared with what, or what a pass is. The record keeps none of that.
- **Evidence.** `docs/handoff.md` "The drill": "a whole-tape restore at real scale with the kit's
  keys … into a scratch destination, and compare". The plan's Stage 7 step 4 has the same sentence
  and no more (`docs/design/v3-implementation-plan.md:2844`). The operator guide's yearly drill is
  sharper (a machine with no tapectl, the secret typed from the sheet) but says "compare a few of
  its files" (`docs/operator-guide.md:3470-3512`). #548 asked for every file checked, hours and
  versions recorded, "by someone other than the operator where possible, on a machine that is not
  the host": none of that reached the handoff. `drill record` stores a label, the script hash, two
  version lines and a free note (`drills` table, **ran** `.schema`); `drill_age` is one clock for
  the whole archive, satisfied by any drill of any tape with any key. (**traced**)
- **Why it matters now.** The acceptance drill is the one moment an independent, complete
  comparison is possible: all 1.2 TiB of originals are on the same host. RESTORE.sh's own file
  check compares the restore with the tape's own table, which is the tool agreeing with itself.
- **Who meets it.** The owner at the verdict; the heir if the verdict was easier than it looked.
- **Severity.** Fix before production data (Gate A). **Cost.** One hour, a page.
- **Cheapest adequate close.** Ten lines in the handoff: (1) the secret is typed from the paper,
  and the fingerprint checked, before anything else; (2) the kit's age first on PATH, no tapectl on
  PATH; (3) `--restore --all`; (4) an independent compare of every restored file against the
  originals (`sha256sum` manifests of both trees, as Run 4 did), files changed since the snapshot
  listed apart; (5) one unit by File 1's by-hand steps on the device (closes P2); (6) pass = zero
  differences and exit 0 in every mode; (7) the note given to `drill record` carries who, which
  machine, which key, file count, hours. Then, within the first year, the same drill by another
  person (G6).
- **Owner's decision.** Yes: the criteria are the owner's to set.

### G4. The threat model does not name the largest way in: the development VM and its agents.
- **Claim.** vm-desk1 holds an ssh path to home2, and on home2 the operator account may run
  anything as the service user with no password. Every agent session on vm-desk1 (three projects,
  auto mode) therefore stands one command away from every private key and from the home. The
  protection is a sentence ("the production host is the operator's"), not a control. The threat
  model does not mention it.
- **Evidence.** `contrib/hosts/home2-prep.sh:215`: `RULE="$(id -un) ALL=($SVC) NOPASSWD: ALL"`
  (**traced**). The development machine is set up to reach home2 over ssh (I did not connect). Run records: "driven from
  vm-desk1 over ssh" (`2026-11-24-2.0.0-real-drive.md:5`, `2026-11-25-restore-sh-speed.md:7`).
  Keys are plain files, mode 0600. `docs/design/threat-model.md` §1 lists five parties; none is a
  process on the operator's own machines. Also stale in that file and **not** in the errata row
  (`docs/design-errata.md:93`): §5 "One cartridge, one recovery unit … no tape needs another to be
  read", which item 288 ended.
- **Also unwritten.** home2 is the hypervisor of the VM the agents run in, and runs a 4.19 kernel
  with glibc 2.28 and coreutils 8.30 (`docs/runs/2026-11-29-split-check-home2.md`): a distribution
  past its security support holds the keys. I could not check its exposure. Item 273 brought the
  host up to the design by building tar; nothing brings the host's own patch state up.
- **What can go wrong.** Not a spy: an accident. An agent tidying, a script run against the wrong
  home, a leaked key file. `cartridge erase` wants a typed label and the tape must be in the drive,
  so the tapes are safe. The keys and the home are not; the escrow paper would still recover the
  data, but a copied key file reads every tape for as long as the tapes exist
  (`docs/keys-and-recovery.md:503`).
- **Who meets it.** The owner. **Severity.** Fix before production data (Gate A).
  **Cost.** Hours.
- **Cheapest adequate close.** (1) Narrow the sudoers rule to what unattended work needs
  (`tapectl status`, `audit`, `report …`) and let everything else ask for the password; or keep the
  rule and give agents no key to home2 once production starts. (2) A row in the threat model's
  table: "a process on the operator's workstation or the development VM", with the stance chosen.
  (3) One line on the host's OS: accepted, or a date to move.
- **Owner's decision.** Yes (a trade-off between convenience and exposure).

### G5. The static binary that goes into the Heir Kit has no provenance, and the tag is the only chance to fix it for 2.5.0.
- **Claim.** The handoff tells the operator to download the release's static binary, check it
  against a `SHA256SUMS` from the same release, and put it in the kit that an heir will run with
  the escrow secret. That check proves a clean download and nothing else.
- **Evidence (ran).** I followed the handoff's steps on v2.4.0: `gh release download`,
  `sha256sum -c SHA256SUMS` → OK, `--version` → `tapectl 2.4.0 (v2.4.0, 2026-12-10)`, `init` in a
  scratch home → works. Then: `git tag -v v2.4.0` → "error: no signature found".
  `gh api …/branches/master/protection` → 404 "Branch not protected"; rulesets `[]`.
  `…/immutable-releases` → `{"enabled":false}`. `…/actions/permissions` →
  `"allowed_actions":"all","sha_pinning_required":false`. Attestations for the asset's digest → 404.
  The release's author is `github-actions[bot]`. `release.yml` holds `contents: write` and uses
  `actions/checkout@v4` and `dtolnay/rust-toolchain@stable`, both moving references; `SHA256SUMS`
  is made in the same step as the binary.
- **Known, and I think mis-ranked.** #762 lists "Release workflow actions on moving tags" under
  "Small". It is small in effort. But the upload has no `--clobber`, so the 2.5.0 asset is made
  once; the kit made from it is meant to last decades; and the cover sheet then prints that
  binary's sha256 as the thing to trust. After the tag this cannot be done for 2.5.0.
- **Who meets it.** The heir, who runs a program from an envelope with the key to everything.
- **Severity.** Blocks 2.5.0 in the narrow sense that it is tag-time work: do it or accept it in
  writing. **Cost.** One hour.
- **Cheapest adequate close.** Pin the actions by commit SHA and switch on "require SHA
  pinning"; switch on immutable releases; write the asset's sha256 into `docs/releases/2.5.0.md`
  after the release job (a second place to compare against, in git). Optional: sign the tag.
  The stronger alternative needs no trust in CI at all: build the musl binary from the tag on
  vm-desk1 and compare digests; if the build is not reproducible, put the locally built one in the
  kit with `--static-binary`.
- **Owner's decision.** Yes, small (repository settings).

### G6. The heir path has only ever been walked by its author, and by agents holding the repository.
- **Claim.** "Read back decades later, by someone else, without tapectl" (README, line 3) has
  never been tried by someone else.
- **Evidence.** Every heir run on record is the owner's or an agent's. #548's own text asked for
  "someone other than the operator where possible, on a machine that is not the host"; the handoff
  drill is "you", on home2, which has tapectl, the catalog and every tool already installed.
  (**traced**; **judgement** on weight.)
- **What it would find.** Not bugs in RESTORE.sh: those are hunted well. It finds what the author
  cannot see: that the envelope is not where the heir thinks, that the stick is unreadable, that
  step 2 of the sheet assumes a word, that nobody told the heir the kit exists. Grep for any
  instruction to tell the heir, or an executor, that the kit exists and where: nothing in `docs/`
  or the sheet (**ran**).
- **Who meets it.** The heir. **Severity.** Fix this year, before Gate B. **Cost.** One day of
  another person's time.
- **Cheapest adequate close.** Hand the sealed envelope and one tape to a technical friend or the
  heir, with the drive attached to a clean Linux install and no other help. Watch, do not speak.
  Record what they asked. Also: a half-page letter kept with the will, saying what the envelope is,
  where both copies are, and who can help.
- **Owner's decision.** Yes (it involves another person).

### G7. A recovery firm's copy, a cloud copy and a disk copy all end in a by-hand loop over thousands of files.
- **Claim.** Neither RESTORE.sh nor tapectl can restore from a folder of dumped tape files. The
  sheet and File 1 both name a data-recovery firm as the fallback when no drive can be found, and
  tell the heir to "ask for the raw content of each tape file and decrypt it yourself".
- **Evidence.** RESTORE.sh's options (`--info --verify --find-envelope --list --restore --where
  --find --path --paths-from --key --to --unit --all …`): none takes a directory; it drives `mt`
  (**ran** grep of the script). `tapectl restore` has `unit`, `volume`, `file`, `raw-volume`, each
  with `--device` (**ran** `--help`). File 1: `src/volume/layout.rs:456-463`. The warehouse way
  back is the same manual sequence (`docs/operator-guide.md:2689-2830`). A full LTO-6 held 2,370
  files in the real-drive run. The `Store` trait already has two implementations sharing one reader.
- **Why it is a gap and not a taste.** It is the path for the likeliest bad day: the HP is dead,
  LTO-6 drives are scarce, a firm returns a disk of files. It is also what makes any disk or cloud
  copy restorable by a person. Without it those copies are evidence, not backups.
- **Who meets it.** The heir. **Severity.** Fix this year. **Cost.** Days for a directory store
  behind `restore … --from-dump DIR` in tapectl (the kit carries tapectl); hours for a documented
  40-line shell loop in `keys-and-recovery.md` and the kit folder, which moves no byte on tape.
- **Owner's decision.** Yes: a new flag under the feature freeze (item 319), or the document.
  I found no record that this was considered and declined.

### G8. Everything is tested as a debug build; production runs a release build made on home2 without `--locked`.
- **Claim.** The 4,600 tests, the gate, the lifecycle suite and the u26 container all run debug
  builds (the three perf scenarios aside). home2 runs `cargo build --release` (lto, no overflow checks, no debug assertions). The
  only release-profile proof of 2.5.0 before the production write is step 12's rehearsal.
- **Evidence.** `scripts/first-run.sh:1040` `cargo build --release` with no `--locked` (same on all
  three branches, **ran** `git grep`); CI and `release.yml` use `--locked`. `Cargo.toml`
  `[profile.release]`: `lto = true`, `strip = true`, nothing else. Gate: `cargo build --quiet`.
  16 `debug_assert` sites in `src/` vanish in release (**ran** count). The 2.0.0 real-drive series
  did use a release build, so the habit was right once.
- **Who meets it.** The owner, at the first production write. **Severity.** Fix before production
  data (tag-time: the script at the tag is what home2 runs). **Cost.** Minutes for `--locked`;
  hours to run the gate once against a release build of the candidate.
- **Owner's decision.** Only for `overflow-checks = true` in the release profile (a small speed
  cost for a loud failure instead of a wrapped offset). I recommend it.

### G9. Off-host state is asked for once, in the installer's last screen, and tracked nowhere.
- **Claim.** After the handoff, the operator's and the tenants' private keys and `config.toml`
  exist only on home2. The daily backup goes to a second disk in the same machine and leaves the
  keys out. Nothing checks that a key-bearing copy exists off the host.
- **Evidence.** `docs/keys-and-recovery.md:306-386` says it plainly ("Somewhere off this machine
  there must be a copy that includes the keys … the daily backup timer does not make it").
  `scripts/first-run.sh:3196` prints the reminder at the end. `docs/handoff.md` has no such step
  (grep `include-keys`: none, **ran**). `BACKUP_DIR=/srv/local_backup/tapectl` in the profile.
  `config.toml` is in no backup but a home tarball. No `audit` check covers it.
- **What a house fire leaves.** L6-0002 and the offsite envelope: every byte recoverable with the
  paper secret. Lost: the tenants' independent access (all keys rotate), the config (drive figures,
  collections, `copies_at`), and every fact recorded since the kit was last carried offsite. Not
  data loss. But note the single thread: the handwritten secret, and a tape no other drive has
  read (G2).
- **Who meets it.** The owner after host loss. **Severity.** Fix this year (before Gate B).
  **Cost.** One hour: a handoff step in "Finish" (`db backup … --include-keys` to a stick that goes
  with the offsite envelope, plus a copy of `config.toml`), and a line in the yearly list.
- **Owner's decision.** No.

### G10. There is no plan for the media's and the drive's old age.
- **Claim.** The heir is told which drives read LTO-6. The operator is told nothing about when to
  leave LTO-6, how to move an archive to new media, or what to buy when the drive fails.
- **Evidence.** Grep of the operator docs for migration to a new generation, media age, or drive
  replacement: nothing (**ran**). The mechanism exists (`volume read-slices` then `volume write`,
  compaction, more than one configured drive). The project's own table says only LTO-6 and LTO-7
  drives read LTO-6 (`src/volume/layout.rs:523`), so the reading window is already closing.
- **Who meets it.** The owner in five to ten years; the heir if the owner never got to it.
- **Severity.** Fix this year. **Cost.** Hours: one page, "the archive's life". Yearly full verify
  of each tape (exists). Copy a tape off when `read_error_trend` rises (exists). A named trigger to
  migrate (for example: when a working LTO-6 or LTO-7 drive can no longer be bought for a set
  price, or at year N). The procedure with two drives and with one. Where spare cartridges and the
  cleaning cartridge are.
- **Owner's decision.** Yes: the trigger.

### G11. The first in-place upgrade will run on the production catalog, and no fixture holds the production tapes' own script.
- **Claim.** `first-run.sh --upgrade` has only run on mhvtl in throwaway clones. And after Gate A
  the tapes on the shelf carry 2.5.0's RESTORE.sh, which no test will run again once the script
  moves: the recorded tapes are 2.0.0's and 2.2.0's.
- **Evidence.** `docs/runs/2026-12-09…` and `…12-10…`: "upgrade (`scripts/upgrade-mhvtl.sh`, A1)".
  home2 has never been upgraded within 2.x. `tests/fixtures/`: `recorded-2.0.0`, `recorded-2.2.0`
  only; no ruling or draft mentions a 2.5.0 recording (grep, **ran**). Ubuntu 26.04's uutils already
  broke one heir-script idiom (item 184), so "a frozen script on tomorrow's tools" is a live risk,
  and the recorded tapes are the only guard that runs each tape's own script.
- **Who meets it.** The owner at 2.5.1; the heir of a 2.5.0 tape. **Severity.** Fix this year
  (before the first release after production). **Cost.** Hours: record a third tape with
  `scripts/record-recorded-tape.sh` at the production tag; add to the upgrade steps "copy the home
  with `db backup`, open the copy with the new binary, run `db fsck` and `audit` on it" before the
  real one.
- **Owner's decision.** No.

### G12. The escrow envelope and a tape will sit in the same box, and the threat model assumes they do not.
- **Claim.** The cover sheet opens with "Somewhere with this sheet there are one or more magnetic
  tape cartridges". The threat model's thief "has the tape, nothing else". With one envelope at
  each of two places and one tape at each, one burglary gives everything, for every tenant.
- **Evidence.** COVER.txt (generated, **ran**); `docs/design/threat-model.md` table in §1; no
  guidance on keeping the envelope apart from the tapes (grep, **ran**). **Judgement.**
- **Who meets it.** The owner and the tenants. **Severity.** Nice to have, but decide it once.
  **Cost.** Minutes: one line in the threat model saying which was chosen (together: the heir finds
  both; apart: a thief finds one).
- **Owner's decision.** Yes.

### G13. A real medium error has never been seen by either reader.
- **Claim.** The reason for two copies is a damaged tape. Every damage test is an injection. No
  record shows the HP drive, the st driver, RESTORE.sh or tapectl meeting a block that will not
  read, or spacing past one.
- **Evidence.** `docs/audits/2026-11-26-pragmatic-design-and-defect-review.md:519-521`: "One thing
  no run on record shows, on mhvtl or the HP: the drive spacing past a block it cannot read. A read
  error cannot be made to order." Grep of `docs/runs/` for a medium error or a damaged cartridge:
  nothing (**ran**).
- **I think it can be made to order**, at the price of one cartridge: write a full test volume,
  then damage a short stretch of tape (a strong magnet against one side of the reel ruins data and
  servo there). Run `volume verify`, `restore`, and `RESTORE.sh --verify` and `--restore` with a
  second copy to hand. I have not done this and it should be weighed against any risk to the
  drive; a recovery firm or the drive's manual can say.
- **Who meets it.** The heir, on the worst day. **Severity.** Fix this year or accept in writing.
  **Cost.** A cartridge and half a day. **Owner's decision.** Yes.

### G14. The program describes itself as doing something it does not do.
- **Claim.** `tapectl --help` and `Cargo.toml` say "LTO tape and exportable encrypted directories".
  There is no export.
- **Evidence (ran).** `tapectl export --help` → "error: unrecognized subcommand 'export'".
  `Cargo.toml:5`. `docs/design-errata.md:53` still says "Export output becomes a store".
  `CLAUDE.md` notes "no issue tracks an `ExportStore`".
- **Severity.** Nice to have; do it at the tag since the line is in the binary and the man pages.
  **Cost.** Minutes. **Owner's decision.** No.

---

## 5. Group 4 in one table: expected features, and whether their absence is written down

| Feature | State | Sound? | Written? |
|---|---|---|---|
| Cloud copy | by hand: deposit records, rclone procedure | yes for a rare path | yes (#72, guide "Warehouse Copies", with caveats); unproven against a provider (P13) |
| Disk or optical copy ("export") | absent | defensible | **no**; the help line still advertises it (G14) |
| Restore from dumped tape files | absent | **no** (G7) | no |
| Search and browse | `catalog search/list/locate`; `RESTORE.sh --find/--where/--list` | yes | yes |
| Partial restore | `restore file`; `RESTORE.sh --path/--paths-from` | yes | yes |
| Notifications | absent by item 250; optional ping exists | the ruling yes, leaving it unset in production no (G1) | yes |
| Changer or library | absent, "permanent" | yes for one drive | yes (guide "Cadence") |
| More than one drive | configurable; every tape command then needs `--device` | yes | yes |
| Deduplication | absent | yes (it would tie tenants' data together) | only in passing in ADR-0012; one line in `concepts.md` would do |
| Incremental versions | rejected "for now", full only | yes for mostly-still units | yes (errata row for §2.3, #12) |
| Verify rotation picker | a human reads `report verify-status` | yes | yes |
| A machine other than x86-64 Linux for the heir | absent | yes | yes (the sheet names the machine type) |

---

## 6. What I would cut, simplify or stop doing

- **Stop tagging releases nobody installs.** 2.1.1, 2.2.0, 2.3.0 and 2.4.0 each cost a whole
  chain, release notes, a static asset and a rewrite of the handoff's opening. The price is in the
  handoff today: an operator must read some sixty lines of version history before the first
  command of the most delicate day. Candidates can be commits with a run record. Tag what a host
  installs.
- **Cut the handoff to its steps.** Move the history to the release notes. One page the owner can
  follow at the rack beats a complete one. Add the three things it lacks (G1, G3, G9).
- **Mark the warehouse path "unproven against a provider"** in the guide, or prove it once with one
  real bucket and one thaw. Under item 281 I do not argue from what the owner stores. I argue from
  trust: a recovery path documented at length and exercised once at 3.3 MiB with no cloud reads as
  more than it is. It also carries a command family and an audit check that must be kept right.
- **One open list.** The proof gaps live in #548, #549, #762, the errata and three audits. A single
  "before tape-only" checklist in the handoff replaces the hunt.

Keep, do not cut: the gate, the recorded tapes, the u26 leg, the "Not covered" sections. Each has
caught something the others missed.

---

## 7. What I could not check, and what I would check next

- **home2 itself.** Whether a healthcheck drop-in already exists there, whether the ssh key from
  vm-desk1 has a passphrase, how exposed the host is, where the two envelopes physically are,
  whether a key-bearing copy already sits off the host. Each is a five-minute look by the owner.
- **Whether the static build is reproducible** (G5's stronger close). One local musl build of
  `v2.4.0` compared with the release's digest `4a6c6cfc…1c21c3` would say.
- **The 2.5.0 chain.** Not run yet. I would read its record for: a release-profile leg (G8), the
  upgrade leg from v2.4.0, and the age version each heir leg names.
- **Secrets in logs.** I read that step 7 is kept off `tee` and that #762 lists the harnesses'
  secret patterns as incomplete; I did not trace every path a key line can take into
  `first-run.log` or a session log.
- **`install.md` §9, moving to a new host.** I found no test or record; I did not follow it (it
  needs sudo and a second host).
- **The gate's 85 legs one by one.** I took the run records' word for what each proves.
- **Writes outside `--home`.** I never ran `tapectl setup`. I ran `init`, `tenant add`, `unit init`,
  `audit`, `status`, `key escrow-kit` and the scheduled-audit wrapper, all against one folder of my
  own in the scratchpad, since removed. `~/.config/systemd/user/` holds no tapectl unit and
  `~/tapectl-backups` does not exist (checked after the runs).
- **Market facts** (the price and supply of LTO-6 and LTO-7 drives). G2 and G10 need them; I did
  not search, to keep the review's requests free of project detail.
