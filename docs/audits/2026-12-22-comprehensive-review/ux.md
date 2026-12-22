# Review 17, lens: user experience of the operator's tool

Reviewed 2026-12-22/23. Tree: `.claude/worktrees/review16` (master e5d89f65). Binary:
`/scratch/tapectl-d343/review17/tapectl`, which says `2.4.0 (v2.4.0-936-g5989c3fc-dirty)`.

How I worked. I used the binary as a new operator, with only the documents, in throwaway
homes under my scratchpad (`HOME` and `XDG_CONFIG_HOME` pointed there too, so `setup`'s
timer files and backup directory stayed inside it; I checked that the real
`~/.config/systemd/user` holds no `tapectl-*` file and that `~/tapectl-backups` does not
exist). No drive was touched: the configured drive was a by-id path that does not exist.
States that need a tape (a sealed volume, a second copy, an interrupted write) were made
with `sqlite3` in a copy of the throwaway home; each finding that rests on such rows says
"faked rows". Two helpers read the long texts for me: one read `scripts/first-run.sh`
whole with `install.md` and `handoff.md`, one read the operator documents. Their counts are
marked (helper). "ran" = I ran it and quote what it printed. "traced" = read in the code.
"judgement" = my opinion.

---

## 1. Verdict

The tool is safe and honest, and it is fit for its purpose in the hands of the person who
built it. It will not let one command destroy the last copy, it asks for a typed label
before an erase, and `setup` takes a newcomer from a bare binary to "load a blank
cartridge" in one command and about eight answers. But it is far too large for one person
with one drive: 22 top-level commands, 127 leaf commands, about 290 flag uses (118 distinct names),
24,900 words of `--help`, and about 150,000 words of operator documents, for a month's
work that needs six commands. That weight lands on the operator at the worst moments: a
drive that is switched off is explained three wrong ways, a refusal is 330 words long, and
the weekly audit proposes two tapes where one is owed. The one thing I would change: make
`tapectl status` the single page a tired person reads (every waiting state named, the
audit's verdict, and next commands with the real label and place filled in), and make
every other screen agree with it.

---

## 2. What is good and should be kept

- **`tapectl setup`** (ran). Each step says what it will do, then what it did. It stops
  with one clear line when an answer is missing (`pass --device PATH`, `pass
  --mint-escrow`), keeps what it made, and the next run finishes it. `--yes` never mints
  the permanent escrow key unasked. It never runs sudo. A second home on the same account
  is told the truth at step 7: "not done: ... run tapectl for another home".
- **The consent tiers** (ran, faked rows). `volume retire`, `cartridge retire`,
  `cartridge mark-erased` and `unit mark-tape-only` all refuse to give up a last copy, and
  neither `--yes` nor `--force` reaches the refusal. The Tier 2 form prints the facts and,
  with no terminal, refuses with "re-run with --yes". A dry run shows the same facts.
  `cartridge erase` wants the label read from the tape typed back, and `--yes` never
  gives that.
- **Several errors are models** (ran, remedies followed and they worked): the "not
  initialized" message (names the home, why it was chosen, `setup` or `init`, and warns
  that `init` mints a new escrow); `location "garage" not found (known locations: home,
  offsite)`; `staging is a table: get one of its keys (...)`; `no unstaged snapshot ...
  run snapshot create X, or stage create X --version N`; the staged-set-not-whole
  refusal, which says the drive was not touched and gives a one-line remedy.
- **`drive status` and `drive eject`** say a missing drive in one line: "no drive answers
  at ...". (Every other command should say it this way: finding U1.)
- **Progress and logs** (traced, `src/progress.rs:1-40`; operator-guide.md:780-830).
  Phases, any wait over 5 s named, a `stall:` line after 60 s without bytes, one line per
  tape file with where the time went, a session log whether or not anything was shown,
  and `status` shows the last sessions with phase timings. The first Ctrl-C says "stopping
  at the next point the work can be resumed from" (`src/signal.rs:83-87`).
- **`status` is honest about its limit**: with nothing owed it says "nothing to write or
  verify; `tapectl audit` judges places, keys, drills and tapes" (`src/cli/status.rs:1007`).
- **`--json` errors** are one document on stdout with the exit code, and all exit codes
  are in one table (`docs/cli/README.md`, "Exit codes").
- **The top-level help** is grouped by job (Set up / Sources / Stage and write / Check /
  Restore ...), global options are printed once, and most commands end with examples. The
  2026-11-04 CLI review asked for these; they were done.
- **The documents name no command that does not exist** (helper: about 380 `tapectl`
  lines checked against `--help` at every level, zero misses).

---

## 3. Findings, most important first

### U1. A drive that is off or unplugged is explained three wrong ways, and two of the remedies make things worse
- **Evidence (ran).** The drive in a home is usually switched off. Its by-id link is then
  absent. What the operator is told depends on the config and the command:
  - Config with no `device_sg` (what `setup` writes, and `first-run.sh:2197` on purpose).
    `volume write`, `volume init`, `volume resume`, `collection run`, `cartridge erase`
    and `drive poll` all print: `configuration error: refusing to resolve an LTO drive
    for a write: drive "lto6": device_sg is not set and cannot be derived ... (is the
    drive attached?) ... Set device_sg = "/dev/sgN" in this [[backends.lto]] entry`
    (`src/config.rs:2482`). The cause is in a bracket; the headline is "configuration
    error"; the remedy is to edit the config to a `/dev/sgN` number that moves at every
    boot. `drive poll` is not a write.
  - Config with `device_sg` set. `volume write L6-0001 --init` prints 15 lines, eight of
    them timestamped `WARN`, and ends: `this drive reports no medium serial, so tapectl
    cannot tell which physical cartridge is loaded. Name it: tapectl volume init <label>
    --device <dev> --cartridge <barcode>`. There is no drive, and the advice is to name
    the cartridge by hand. `drive poll` ends "Is the service user in the group that owns
    the sg node?". Both runs also left a row in `cartridge_contacts` (0 → 2) for a drive
    that never answered.
  - Read commands (`restore unit`, `restore file`, `volume identify`, `volume verify`,
    `volume read-slices`): four or five `WARN` lines, three of them the same 500-character
    line, then `tape I/O error: open /dev/tape/by-id/...: No such file or directory (os
    error 2)`.
  - `drive status` and `drive eject` get it right in one line.
- **Who, when.** The operator, at the start of any session where the drive was left off.
  Also the first evening after install. Not in any earlier review or ruling I could find;
  troubleshooting.md:739 has a table row for the raw `os error 2` only.
- **Severity.** Fix before production data. **Cost.** Hours: one check where a contact
  opens ("no drive answers at X: is it switched on and cabled? `tapectl drive status`"),
  before the config pairing check and before the MAM read. **Owner decision.** One small
  one: whether a contact row is wanted for an open that found no drive (ADR-0013 may want
  it; then mark it as such).

### U2. `status` is not yet the one page: three waiting states are missing or disguised
`status` is good. These are the gaps between it and "what do I do today" (ran; (a) and
(b) on faked rows):
- **(a) An interrupted write is not a state.** With a `writes` row `interrupted` on an
  `initialized` volume, `status` shows "running: nothing", the unit table, and only then
  `tapectl volume resume L6-0003` as the first line under `next:`. There is no line that
  says a tape is half written. `audit` says nothing about it at all.
- **(b) A labelled, never-written cartridge is invisible.** After `volume abort
  L6-0003` the abort says "`tapectl volume write L6-0003` writes this volume again", but
  `status` then says `tapectl volume write <NEW-LABEL> --init ...`. The cartridge that is
  already labelled L6-0003 is in no screen but `volume list`.
- **(c) Placeholders where the tool knows the answer.** `next:` prints `--label
  <NEW-LABEL> ... --move-to <LOCATION>`. `setup` printed `L6-0001` and `home`. `audit`
  knows the short place ("no copy at required location offsite") and `status` does not
  use it. See U5 for the label.
- **(d) The catalog backup's age is known and not shown.** `--json status` carries
  `last_backup` (with `age_days` and a `check`); the text screen has no backup line
  (`src/cli/status.rs:541`, printed only at 1075 in the JSON). Issue 762's R9 (no backup
  reminder after a write) is the same gap from the other side.
- **(e) The audit's verdict is nowhere but the journal.** The weekly timer runs `tapectl
  audit`; a violation "fails the unit: journalctl --user -u tapectl-audit" (the unit file
  `setup` wrote). Nobody reads a user journal. `status` could carry one line: "audit, 3
  days ago: 4 violations, 5 warnings".
- **(f) "recent" fills with typos.** Every command that fails after parsing counts as a
  session: `volume verify L6-0001` on an unknown label, a `restore` with the drive off.
  After ten minutes of mistakes the five "recent" lines were five failures, three of them
  the 500-character line of U1, and the unit table had scrolled off. Each also left a
  file in `logs/` (18 files in 15 minutes).
- **(g) Known, still open:** `status` counts "under-copied" without the never-archived
  units and `collection status` with them (ran: "0 under-copied" beside "3 under-copied";
  issue 762). I would raise its priority: it is the first thing a new operator sees.
- **Who, when.** The operator, every session. **Severity.** (a), (b), (d): fix before
  production data. The rest: fix this year. **Cost.** 1 to 2 days. **Owner decision.**
  None for (a), (b), (d), (f); (e) is a small trade-off (status would read the last audit
  from the catalog or run it).

### U3. `audit --action-plan` gives two fixes for one missing copy, and disagrees with `status`
- **Evidence (ran).** Three never-archived units in one collection: `ACTION PLAN (6
  fixes)`. Each unit gets two lines, one per finding (`copy_count`,
  `location_presence`), and both are the same act: `tapectl snapshot create U && tapectl
  stage create U && tapectl volume write <NEW-LABEL> --init --full-confirm --move-to
  <location>` and the same again with `--move-to home (then the same again ... for:
  offsite)`. With one copy of two (faked rows): `tapectl volume write <OTHER-LABEL>
  --init --full-confirm --move-to <location>` and then the same with `--move-to offsite`.
  Followed as printed, each line is a new cartridge. For the same home `status` gives the
  right single command, `tapectl collection run photos ...`. `--json audit` carries the
  same duplicates in `findings[].action`, so a script inherits them.
- **Who, when.** The operator who reads the weekly audit and does what it says.
- **Severity.** Fix before production data. **Cost.** Hours: one fix per act, not per
  finding; units of a collection folded into its `collection run` line; the place filled
  in. **Owner decision.** None. Not in the earlier reviews (the 11-04 review's F4 was a
  different fault in the same plan, since fixed).

### U4. There is no page for "what do I do today", and the recovery is told three times
(helper, with line numbers checked against the binary's `--help`)
- The operator owns about 139,700 words in eleven documents, plus `install.md` (13,100)
  and the generated command reference (44,200). The operator guide is 42,600 words, the
  troubleshooting page 39,300.
- The routine session is told five times (operator-guide.md:403, :1094, :1134;
  walkthrough.md:317; quick-start.md:313). The nearest thing to a checklist is
  operator-guide.md:417-439: twelve commands, 400 lines into the file, for the by-hand
  path that a `setup` home does not use. It never says eject, sticker or carry.
- Rebuilding after the machine is lost is told three times with different step numbers
  (operator-guide.md:4355, six steps; keys-and-recovery.md:882, ten steps; install.md:733).
  operator-guide.md:4271 says the other one holds.
- Cleaning the drive, `drive eject` and `drive poll` are fourth-level headings under
  "What a reporting tool reads" (operator-guide.md:3014-3167) and in no table of
  contents. The troubleshooting contents list 11 entries for 124 sections.
- Lines that cite an ADR, an item or an issue: 108 in the operator guide, 104 in
  troubleshooting, 53 in install.md. Lines that name a 1.x version: 63, 79, 31 (keys).
  No 1.x home can be upgraded, so none of that helps an operator.
- **Who, when.** The operator six months on; whoever takes over from the owner.
- **Severity.** The one-page routine and the single recovery telling: fix before
  production data. The rest: fix this year. **Cost.** Half a day for `docs/today.md`
  (under 400 words: status; collection sync; collection plan; load; collection run;
  eject, sticker, shelve; load; volume write; eject, sticker, carry; audit; kit; backup;
  and four "if it stopped" lines). Two to three hours to cut the operator guide's
  recovery chapter to a pointer. One day to strip the citations and the 1.x notes.
  **Owner decision.** None.

### U5. A volume label is free text, typed by hand, and written to the tape for good
- **Evidence.** `validate_volume_label` is "a single path segment" and nothing else
  (`src/naming.rs:133`, traced). `l6-0001`, `L6-001` and `L8-0003` on an LTO-6 drive all
  pass. `collection run` requires `--label`; `volume write` takes it as a positional;
  nothing proposes the next one. Only `setup`'s last lines print a real label, once.
  `volume verify L6-0O01` answers `volume not found` with no "did you mean" and no list.
- **Who, when.** The operator at every new tape. A mistyped label with `--init` is in
  File 0, on the sticker's mismatch, and in the heir's index.
- **Severity.** Fix this year. **Cost.** A day: the next label in the series printed by
  `status`, `collection plan` and the write's refusal; a warning (not a refusal) when a
  label breaks the series or names another generation. **Owner decision.** Yes: whether
  a label has a pattern at all, and whether `--label` may be left out to take the next.

### U6. The command surface is five times what the work needs
- **Numbers (ran, from walking `--help`).** 22 top-level commands (plus `completions` and
  `help`; 18 of them are nouns with subcommands), 127 leaf commands, 285 flag uses beside 7 global flags, 118 distinct flag
  names. `--help` is 24,900 words in all; `volume write --help` is 1,386 words with 29
  ADR, item or issue references; 110 such references across the help. For scale, restic
  and borg each have about 30 commands (from memory, not checked).
- **What a normal month uses (judgement, from the quick start and the guide):** `status`,
  `collection run`, `volume write`, `drive eject`; `audit` and `db backup` run from
  timers. Each year add `volume verify`, `key escrow-kit`, `drill record`; after a
  failure `volume resume`, `restore unit|file`. That is about 12 of 127.
- **What exists for one rare case:** the five-command compaction family plus `volume
  rewrite` and three helpers; `volume deposit` (3) for a warehouse store that is a
  documented rclone procedure; `archive-set` (5 commands, 28 flags) as a third policy
  level; `tenant` (5) and half of `key` for more than one tenant; `volume import`, `unit
  export`, `db export`, `unit discover`, `unit init-bulk`, `stage for-location`.
- **What overlaps (ran):** six views of "which units are short" (`status`, `audit`,
  `collection status`, `report needs`, `report copies`, `report fire-risk`); `volume
  move` and `cartridge move` each move both; four ways to register a unit; `report
  health` and `report cartridge-health`; `unit info` shows no copies while `catalog
  locate UNIT` shows them.
- **Known:** the 2.2.0 review's UX-16 and ADR-0012 items 339 and 341 put "the
  overlapping reports and the command surface" after the drill. **I think that order is
  wrong.** 2.5.0 is a fresh start on home2: no operator habits, no scripts but
  `first-run.sh`, and a removed spelling costs only a minor version (item 201). Every
  month of production after that turns spellings into habits, handoff lines and timer
  units. The cheap moment is now, or at the latest before the first production tape.
- **Severity.** Fix this year (the hiding can be done at once: see section 4). **Cost.**
  Days for a two-level help; weeks for removals. **Owner decision.** Yes (flags and
  commands removed).

### U7. Right answers that are too long to read
- **Evidence (ran).** The last-copy refusal is about 330 words. It gives five commands,
  one of which (`snapshot mark-reclaimable ... --force`) gives the data up, and the same
  block prints for three commands. The sentence the operator needs ("write another copy
  first: `tapectl volume write <OTHER-LABEL> ...`") is in the middle. `catalog locate`
  appends a 90-word note on every run. `config check` on a new home prints five notes,
  two citing ADR items. `setup` step 4 prints the 1,900-character post-quantum public key
  on one line (`key list` already shortens it). `cartridge erase --help` runs its six
  numbered steps together as one 600-word paragraph.
- **Who, when.** The operator, at a refusal, which is when attention is shortest.
- **Severity.** Fix this year. **Cost.** Days, mechanical: three lines (what happened,
  what state things are in, one command), then "more: `tapectl help <topic>`" or a link.
  Strip ADR, item and issue numbers from output and help; keep them in the code.
  **Owner decision.** None.

### U8. The catalog's deletions have the weakest preview
- **Evidence (ran).** 48 commands honour `--dry-run` and about 26 refuse it
  (`tests/dry_run_contract.rs`). The refusal always ends "Drop the flag to run it for
  real" (`src/cli/mod.rs:950`), including for `stage clean`, `unit mark-tape-only` and
  `snapshot mark-reclaimable`. Only `volume abort`'s adds the useful hint (run it without
  `--yes` and read the prompt). `stage clean --force` has no prompt at all: it released
  the only staged copy of a never-written unit and printed one line. That is regenerable
  while the source is on disk, but it is the one deletion with neither a preview nor a
  question. `config set defaults.min_copies 1` lowered every unit's floor with no
  warning; `audit` then goes quiet.
- **Known in part:** the 11-04 review's F6 asked for a real `stage clean --dry-run`
  through a rolled-back transaction. It was not done and still matters; issue 762 lists
  "`stage clean --force` on an only copy" as not established. It is established now.
- **Severity.** Fix this year. **Cost.** Hours for the wording ("run it without --yes:
  it shows the facts and asks") and a list of what `--force` would release; a day for the
  rolled-back preview. **Owner decision.** Whether `stage clean --force` should ask.

### U9. Exit codes and JSON are documented but not a contract a script can lean on
- **Evidence (ran, and `docs/cli/README.md` "Exit codes").** Code 2 has four meanings in
  the table (error; a verdict; refused, medium untouched; usage). "Medium proven bad" is
  2 from `volume verify` and 6 from a write. An unknown label is 2 from `volume info`,
  3 from `volume verify`; an uninitialized home is 2 from `status` and 70 from `audit`.
  JSON lists are bare arrays and reports are objects; no document carries a schema or
  version field; `status.next` is strings with `<PLACEHOLDERS>` and `&&` in them;
  `audit.findings[].action` is prose with a command inside.
- **Who, when.** Whoever writes the next timer, wrapper or monitor; `first-run.sh` and
  `tapectl-op` today.
- **Severity.** Fix this year. **Cost.** A day to add `"schema": 1`, to state in one
  paragraph what is stable, and to give `next` and `action` a machine form (`argv` plus
  the missing values by name). **Owner decision.** Yes, if any code is renumbered
  (I would not renumber; I would freeze and say so).

### U10. The same thing is spelled several ways
- **Evidence (ran, from the flag table).** `--to` means a directory (`restore`, `unit
  export`), a place (`volume move`, `cartridge move`, `deposit add`), a volume
  (`compact`, `compact-write`) and a tenant (`tenant reassign`). A place is `--to`,
  `--move-to`, `--for-location` or `--location`. A volume is a positional, `--label`,
  `--volume`, `--from`, `--to` or `--from-volume`. `collection run --label L` but
  `volume write L`. `key rotate --tenant T` but `tenant info T`. `catalog locate` takes
  a unit and `catalog search` a file. Flags that do nothing: `restore unit --scratch`
  ("Not used by a restore of a unit"), `volume verify --full` ("the default"), `--unit`
  beside the positional.
- **Known:** UX-16, deferred with U6. Same argument on timing. **Severity.** Fix this
  year. **Cost.** Days. **Owner decision.** Yes.

### U11. Smaller things (ran unless marked)
- `restore unit` of a unit with no copy on any tape goes to the drive instead of saying
  so from the catalog.
- `unit info 2019-italy` and `unit info photos/2019-itly`: "unit not found", no
  suggestion, though the name is one edit or one prefix away.
- `stage info`, `snapshot delete` and `snapshot mark-reclaimable` require `--version`
  even when the unit has one version.
- `db backup` requires a path though the home's timer already names the backup directory.
- An empty folder under a collection becomes a unit (`photos/2021-empty`) and two audit
  violations.
- `report events` prints `path_change.current_path: X → X` for every new unit.
- `drill record L6-0001` recorded a drill with no question and no evidence, and the
  `drill_age` warning went away (the host's tool versions part is the known UX-17).
- Removed spellings: `tapectl staging clean` gets a tip, `tapectl backend add` gets none.
- `setup --dry-run --yes` with several drives prints "no drive is attached at
  <--device>" and `collection run <COLLECTION>`: placeholders leaking into a preview.
- Severity: nice to have. Cost: hours each. No decision.

### FR. The guided path, `scripts/first-run.sh`
Read whole by a helper, not run. I checked every line cited below myself. FR =
`scripts/first-run.sh`.

Numbers (helper): 3,206 lines of bash; 14 numbered steps and 13 more for `--upgrade`; 32
options; 206 `die` sites. A fresh interactive install asks about 38 questions: about 16
need a typed `y` (every confirm is `[y/N]`, Enter means no, and no usually halts), 19 are
free text, 2 are a typed word (the test cartridge's serial, the volume's label). Ten
things to have ready (install.md:48-60). The first hour ends at step 13's first
question; the first tape motion is step 12 (the rehearsal, 2 to 3 minutes of tape);
step 13, the first production tape, is hours to days.

What is good: consent before a tape is touched is strong. Step 12 wants the test
cartridge's chip serial typed and refuses a cartridge the catalog knows. Step 13 wants
the label typed, and `--auto` writes only with `--label`, erases only with a matching
`--erase-label`, mints only with `--mint-escrow`. Step 13 re-enters by the volume's
state. The step numbers and order agree across the script, install.md and handoff.md.

- **FR-1. Step 13's default label is the first label even when that volume is sealed.**
  Traced: `ask LABEL "volume label" "${LABEL:-L6-0001}"` (FR:2580; home2's profile sets
  `LABEL=L6-0001`, `contrib/hosts/home2.profile:111`). A sealed label goes to "already
  sealed, going on to the steps after the write" (FR:2689) and, with a full readback on
  record, straight to `volume move "$LABEL" --to "$LOCATION"` (FR:3092). So a copy-2 run
  with `--location offsite` and Enter at the label question writes nothing, records
  tape 1 at the offsite place, and ends "done". The handoff's own line passes `--label
  L6-0002` (handoff.md:251-252), so this needs a slip; `audit` would then show it. It is
  the same root as U5: the tool never proposes the next label. Operator, at copy 2.
  Fix this year, and cheap enough to do before home2's copy 2. Hours (default to the
  next unused label; refuse a `--location` that would move a sealed tape without a
  question). No decision.
- **FR-2. Step 7 shows the escrow secret and goes straight on.** Traced: `run_nolog tc
  init`, then `note "Written down? It will not be shown again."` (a note, not a
  question), then `config check`, `db fsck` and the staging question (FR:1985-2010).
  The banner says to check the paper copy "before doing anything else", but the script
  holds the terminal and keeps printing. Nothing at step 7 says "not under `script` or
  `tee`"; handoff.md and the quick start do, install.md only in a comment (:211).
  `first-run.sh ... 2>&1 | tee log` puts the secret in a file. Partly known: the 2.2.0
  review's UX-14 covered tmux scrollback; the missing pause is not in the records I
  searched. Operator, once per archive. Hours: one "press Enter when the paper copy is
  checked; Ctrl-C here is safe" and one line on scrollback. Do it before home2's
  install or rely on the handoff's warning. No decision (an unattended mint printing
  to a non-terminal is ruled, item 320; this is the interactive path).
- **FR-3. Most halts do not say how to go on.** Helper: 92 of the 150 fresh-install
  halts name no re-entry, and the 58 that do use six spellings. Weakest, checked:
  `die "stopped"` (FR:2742), `die "snapshot failed for $u"` (FR:2745), `die "volume
  init failed"` (FR:2960). About 17 commands can end the script under `set -e` with no
  closing line at all. The printed re-entries leave out what a re-run needs: step 14's
  next command carries `--profile` but not `--device` (FR:3155-3161), and on a host
  without a profile it halts at "no device chosen" (FR:609); the `die` re-entries carry
  no `--profile`, and a profile host then refuses them (FR:374, with a clear message).
  Operator, at the first failure. Fix this year. Half a day to a day: one helper that
  ends every halt with the full re-entry command, and an ERR trap. No decision.
- **FR-4. Nothing stops between the rehearsal and the first production tape.** The
  sealed test cartridge is still in the drive after step 12; FR:2517 is a note ("Eject
  the test cartridge ... and load the production one"). Step 13 finds the wrong
  cartridge only after the staging, which is hours. Fix this year. An hour or two: a
  question, or a `drive status` check, at the top of step 13 before staging. No decision.
- **FR-5. Two installers with different defaults.** `tapectl setup` makes two places
  and `copies_at`, a collection, user timers, asks `[Y/n]` (Enter means yes) and has a
  whole-install `--dry-run`. An interactive `first-run.sh` makes one place and no
  `copies_at`, root timers, asks `[y/N]` (Enter means no) and has no preview. Steps 7
  to 11 are about 600 lines of bash doing again what `setup` does. So `audit` judges
  two hosts differently depending on which installer made them. Fix this year. Three to
  five days to have `first-run.sh` call `tapectl setup --yes ...` as the service user
  and keep only the host work (user, groups, units, rehearsal). Owner decision: yes
  (which defaults win).
- **FR-6. Two root changes are made without being shown.** `kit_prepare` gives the
  service user traverse rights on the operator's home and every directory above the kit,
  and runs `sudo chown -R` on the kit directory, with a bare `sudo` that is neither
  echoed nor logged (FR:770-780). Every other system change in the script is announced.
  Nice to have. Minutes: route them through `run`.
- Known and not repeated: CSD-1 and CSD-2 (step 13 and step 14 re-entry), OPS-4 (a
  failed kit passed over).

---

## The five changes that would most reduce operator error
1. **One "no drive answers" message** before any command opens the drive (U1).
2. **`status` as the one page:** interrupted and waiting cartridges as named states, the
   last audit's verdict, the backup's age, and next commands with the real label and
   place (U2, U5).
3. **One fix per act** in `audit --action-plan`, and the same command `status` gives (U3).
4. **A one-page `docs/today.md`** with the physical acts in it, linked first, and one
   telling of the recovery (U4).
5. **Three-line refusals** (what happened, what state things are in, one command), with
   the long text behind a help topic, and no ADR or issue numbers in output (U7).

---

## 4. What I would cut, simplify or stop doing

What it costs to keep a leaf command: its help, a man page, a `docs/cli` entry, a
dry-run contract row, a line in `tapectl-op`'s lists, tests, and a place in two 40,000-word
documents that each review round finds out of step with the binary (round 16: CSD-6, 7, 8).

**At once, with no spelling removed (days):** a two-level help. `tapectl --help` shows
about twelve everyday commands; `tapectl help all` shows the rest. Nothing breaks and no
minor version moves.

**Before the first production tape, while a removal is cheap (owner's decision):**
- The four coverage reports (`report needs`, `copies`, `fire-risk`, `tape-only`): one
  `report coverage`, or fold them into `audit` with a `--unit` filter. `report dirty`
  repeats `status`. `report health` and `report cartridge-health`: one.
- The compaction family: keep `volume rewrite` or `volume compact`, not `compact-read`,
  `compact-write`, `compact-finish`, `compact` and `rewrite` together.
- `volume move`: keep `cartridge move` (a cartridge is what moves).
- `unit init-bulk` and `unit discover`: collections do this.
- `stage for-location`, `volume write --for-location`, `--keep-staging-for-locations`:
  one way to make a copy for a place is enough (`--move-to`).
- The do-nothing flags named in U10.
- This does not argue from how little data there is (item 281). It argues from what one
  person can keep true, test and remember.

**Stop doing:**
- Putting ADR, item and issue numbers in help, output and operator documents (U4, U7).
- Keeping 1.x history in operator documents; move it to the release notes.
- Telling one procedure in two documents. Pick the owner of each and link.
- Counting a failed lookup as a session (U2 f).

**Move out of the operator guide (helper's list, about half its words):** "Testing with a
virtual tape library" to development.md; "Scripting against tapectl" and "Warehouse
Copies" to pages of their own; "Initial Setup" and "first-run.sh stopped" to install.md;
"Disaster Recovery" to keys-and-recovery.md.

---

## 5. What I could not check, and what I would check next

- **Anything with a tape.** The live progress line, the words printed when a write is
  interrupted and resumed, the wrong-tape refusals, `--full-confirm`'s summary, the
  erase's typed-label prompt. I read the code and the guide for these; I did not see
  them. Next: one write, one Ctrl-C, one resume and one wrong tape on mhvtl, reading
  only what the terminal shows.
- **The interactive prompts.** I had no terminal, so I saw the non-interactive refusals
  and the dry runs, not the questions themselves.
- **The faked states.** The sealed, second-copy and interrupted states were rows I
  inserted. A real write sets more columns; U2 (a) and (b) should be confirmed on mhvtl.
- **The service-user view** (`tapectl-op`, the `[ops] group` account's `status`), and
  `first-run.sh` itself, which was read and not run. Its counts are the helper's; I
  checked the cited lines of FR-1 to FR-6, not the counts.
- **Whether `collection run` registers new folders first.** `status` lists `collection
  run` above `collection sync` when a new folder exists; I did not establish whether the
  run syncs.
- **JSON stability across versions** and the shell completions.
- **Peer tools' numbers** are from memory.

Numbers in one place: 22 top-level commands; 127 leaf commands; 285 flag uses, 118 distinct names, 7
global; 24,900 words of help; 110 internal references in help; about 139,700 words in
eleven operator documents (helper), 13,100 more in install.md; 57 terms in CONTEXT.md, 67
with the concepts glossary, about 35 met before the first tape (helper); first tape from a
bare machine: 9 typed commands and about 7 physical acts (helper); routine session: 7
commands by the collection path, 12 by hand, plus about 9 physical acts (helper); over 40
errors and refusals sampled, remedies followed where one was printed.
