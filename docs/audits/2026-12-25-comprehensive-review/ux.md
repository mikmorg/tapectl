# Review 18, lens: the operator's experience

Reviewed 2026-12-25. Tree: the 2.5.0 candidate (738756e6), read only. Program run: `review17/tapectl` (746f7fd1), since
no newer build was there. Every finding was checked against the newer tree: `src/cli/audit.rs`, `location.rs`, `setup.rs`,
`consent.rs` and the `volume plan` code it rests on have not changed since, or were read in the new tree.

How: throwaway homes, with both fake variables, inside a sandbox (`bwrap`) that had no tape or `sg` device, so nothing
could reach the virtual drives of this machine. The drive was a by-id path that does not exist. Prompts were driven through
a real pseudo-terminal. States that need a tape (sealed, short-sealed, interrupted, quarantined) are rows I put in with
sqlite3; `db fsck` called each sealed and interrupted home clean. Such findings say **faked rows**: a real write reaches
the same state. "ran" = I ran it. "traced" = read in the code. "judgement" = opinion.

## 1. Verdict

This part is fit for its purpose, and much better than three days ago: a newcomer gets from nothing to "load a blank
cartridge" by answering about a dozen questions, consent is honest, and a lost catalog now leads by the hand to `db import`.
Nothing I found blocks 2.5.0. But the weekly page, `audit`, is wrong in the two weeks that matter most. It says **clean,
exit 0** while a unit's newest content is on no tape, and after a lost tape it proposes **one new cartridge per unit**, with
a command that cannot work on one drive. The one thing I would change: make `audit` name every newest version that no tape
holds, and give one plan per lost tape.

## 2. What is good and should be kept

- **`setup`** says what it will do, then what it did; asks again after a wrong answer; is safe to repeat; skips what is done.
  End-of-file at a question names the command that goes on. Enter at the question that mints the escrow key means no.
- **Consent (ran).** At `[y/N]`: Enter, `n` and end-of-file all refuse, exit 2; no terminal refuses and shows the same facts.
- **"No drive answers at …"** is now one message, the same in every command I tried, with a next command that works.
- **A lost catalog.** `status`, `init` and `setup` all stop and name `db import`. I followed it: import, `audit`,
  `db settle-import`, clean. It worked as printed, and says what it cannot know.
- **`status`'s `next:`** carries `--home`; a finished home says "nothing to write or verify" and what `audit` judges.
- **The last-copy refusal** is long but its recipe is right: all the `read-slices`, then ONE write.
- **`stage list`** says a set is not whole on disk, and the command that puts it right.
- **A volume or config key typed wrong** gets "did you mean".
- **Exit codes and `--json` (ran).** 15 reading commands each gave one valid document. The codes I tried match the table: 0/1/2/70
  of `audit`, 3 of `volume verify`, and the new 2s for an unknown location or volume.
- **Display.** Colour only on a terminal, off under `NO_COLOR` (ran on `config check`). `| head` does not crash. At 60 columns only `-h` wraps badly.
- **Two-layer help** is good: thirteen commands in `-h`, the rare ones in a second block.

## 3. The points of 2026-12-22

| Point | Now |
|---|---|
| U1 drive that is off | **Done** |
| U2 `status` as the one page | **Not done, filed.** (a) interrupted write only under `next:`; (b) a labelled, empty cartridge is in no screen; (d) no backup line; (f) failures fill `recent`: all still so (ran). Still matters |
| U3 two fixes for one copy | **Half done.** Right while the slices are staged. Wrong once they are released: UX-2 |
| U4 one page for "today", one telling of recovery | **Not done.** The guide grew from 42,600 to 44,900 words, troubleshooting from 39,300 to 43,200. Part of the growth is the new features |
| U5 labels | "did you mean" for volumes; nothing proposes the next label. Still matters |
| U6 surface | **Begun.** 123 leaf commands by my count, 127 then. The layered help is the bigger gain |
| U7 long answers, ruling numbers in output | **Not done.** 110 ADR, item or issue numbers in the help, as before |
| U8 `--dry-run` refused; `stage clean --force` asks nothing | **Not done.** UX-1 shows what it costs |
| U9 exit codes and JSON as a contract | **Done** |
| U10 one thing, several spellings | A dead flag gone; the rest as it was |
| U11 small things | **Some done** (volume names get a suggestion). Not done: unit names, removed spellings, long lines in `recent` |
| FR-1, FR-2 `first-run.sh` label and pause | **Done** (read, not run). `setup` has the same fault as FR-2: UX-4 |
| FR-3 halts that do not say how to go on | **Not done** (read): bare `die "stopped"` (`first-run.sh:2837`) and `die "volume init failed"` (`:2962`) are still there |
| FR-4 nothing stops before the first production tape | **Not done** (read): still a note (`:2578`) |
| FR-5 two installers, two sets of defaults | **Begun** (read): `first-run.sh` now writes `copies_at` as `setup` does (`:2307`). The rest not checked |
| FR-6 unseen root changes for the kit | **Not done** (read): still bare `sudo` (`:792-793`) |

## 4. Findings

### UX-1. `audit` says "clean" while a unit's newest version is on no tape, and says the opposite of the truth when its folder is gone
- **Evidence (ran, faked rows for the two tapes).** v1 on two tapes. I added files, then `snapshot create`: `audit` warns, "v2 … was
  never staged … no tape holds it". Then `stage create`: **`audit: clean`, exit 0**, and `report copies` says "2 copies". It stayed
  clean with the staged files moved away, and with the write marked interrupted.
- **Worse.** I moved the source folder away. `audit` then says "**the copies on tape are all there is of this unit**". That is
  false: v2 is in staging and nowhere else. `stage clean` prints "cleaned 0 stage sets", even with `--unit U --version 2`,
  and gives no reason. `stage clean --force` removed the slices with no question and no word that they were the only copy. After it,
  v2 is gone for good and `audit` prints the same sentence as before.
- **Why (traced).** `check_dirty` (`src/cli/audit.rs:1915`) handles `dirty`, `unstaged` and released-unwritten, not staged-unwritten.
  `check_source_missing` (`:2123`) asks only whether some version is on tape. The helper that knows,
  `staged_unwritten` (`src/destructive/remove.rs:225`), is used only for a unit with no copy at all.
- **Who, when.** The operator, after any stage whose write did not follow: drive off, Ctrl-C, "I will write it tomorrow". `collection run`
  leaves this state when it stages and the write then fails (traced, not run). `status` does show "staged 1, awaiting a write" and the
  next command; but the weekly timer runs `audit`, and exit 0 is silence.
- **Known?** #529 covered the never-staged version only. "`stage clean`'s line … does not say the slices may be the only copy" is
  filed; that `audit` tells the operator there is nothing in staging to lose is new, and raises its priority.
- **Severity.** Fix before production data. Not a blocker: no copy is counted for v2, and `--force` is consent. It is the nearest thing to one here.
- **Fix.** One warning, "v2, the newest version, is staged and on no tape", with the `volume write` line; the same words in `source_missing`
  in place of the false sentence; `stage clean` names what it kept and why; `--force` says which sets no tape holds. **Cost:** hours; a day with tests.
- **Owner decides:** a new check name in `audit`, and whether `--force` asks when it holds the only copy (I would: it is the one
  deletion with neither a preview nor a question).

### UX-2. After a lost or failed tape, the action plan asks for one new cartridge per unit, by a command that one drive cannot run
- **Evidence (ran, faked rows).** Eight small units on two tapes, staging released, then `volume retire L6-0002`. `audit --action-plan`: "10 fixes", eight of them
  `volume read-slices U --from L6-0001 --version 1 && volume write <OTHER-LABEL> --init --full-confirm --move-to offsite`, each "for" one unit.
  One cartridge is owed. `status` gives the first of the eight and "(7 more)" in the same form (seen with two units).
- **The `&&` cannot work with one drive.** `read-slices` needs L6-0001 loaded; the write then meets L6-0001 still in the drive, and
  `--init` refuses a sealed tape (traced; troubleshooting, "The cartridge already carries a SEALED volume"). That refusal is safe.
- **It also reads the only good tape, while the sources were on disk.** The guide's own page, "A tape failed or is lost", says to use
  `stage for-location`, which stages from the source. `audit` never names that page or that command.
- **And the failed tape is not named.** I marked L6-0002 quarantined and gave it a failed full verify (faked rows). `audit` and `status` say
  only "has 1 copy, needs 2". Neither names the tape, nor that it still waits to be retired (the guide's step 5). The new `last_verify_failed`
  check does not help: it lists only volumes that still count as copies (`src/policy/evidence.rs:353`), so the worse failure is the silent one.
- **Who, when.** The operator in the week a tape is lost: the week the plan is for. **Known?** U3 was fixed for staged units; this branch was not.
- **Severity.** Fix before production data. **Cost.** Hours to a day.
- **Fix.** Print it as the last-copy refusal already does: load L6-0001; every `read-slices`; change the tape; ONE write. Or name
  `stage for-location offsite --volume NEW`. One line for a quarantined volume still in service. **Owner decides:** no.

### UX-3. `unit mark-tape-only` has no way back
- **Evidence (ran, traced).** One `y` marks the unit. No command returns it to `active`: the only two places that set a unit active take a
  `missing` one (`src/unit/discovery.rs:170`, `src/collection/sync.rs:732`). I also ran `collection sync`, `unit discover` with the folder watched, and
  `unit init` with and without its dotfile: it stayed `tape_only`. The prompt, the help and the guide do not say it is one-way.
- **What follows.** At the default multiplier `audit` exits 2 every week until two more tapes are written. Worse, the folder is still there
  and still used: I added a file, and `audit`, `status`, `report dirty` and `collection plan` said nothing of it. Only `unit info U --dirty` did.
- **Who, when.** A slip of the unit's name; or a year later, when the family wants to add to that folder. Volumes, cartridges and keys each have their inverse.
- **Known?** That new content under a tape-only unit is named by nothing is filed (item 370). The missing inverse is in no record I found. Together
  they are worse than either: the operator cannot leave the state that hides the new files.
- **Severity.** Fix before the first tape-only unit. Not a blocker: nothing is deleted, `snapshot create` and `stage create` still work on such a unit
  (ran), so its new files can be archived by hand, and more copies satisfy `audit`. The operator is stuck with a wrong label, not with lost data. **Fix.** `unit mark-active U`: refused unless the folder is there. Until
  then, one sentence in the prompt, the help and the checklist. **Cost.** A day; the sentence, minutes. **Owner decides:** yes (a new command).

### UX-4. `setup` shows the one-time secret and scrolls it off the screen before the next question
- **Evidence (ran, in a terminal of 80 by 24).** After the secret come the fingerprint, the check instructions and then the public key: one line of 1,971
  characters. From the fingerprint's heading to the next question is 48 rows at 80 columns, 41 at 100, 37 at 120. So the secret is gone from
  the window when setup stops, at "The first place [home]:". Nothing asks whether it was written down.
- **Already ruled for the other installer.** Item 370 Q3 made `first-run.sh` wait for the word `written`. The quick start prints the key
  as `age1pq1r6mm0yx9…`; the program prints it whole.
- **What it costs.** The documents say a missed secret means starting over. Without scrollback (a bare console, a phone, some
  multiplexers) this happens to a careful person.
- **Who, when.** Every new `setup` user, once, at the only step that cannot be repeated. **Severity.** Fix before production data (home2 uses
  `first-run.sh`, so not a blocker). **Fix.** Shorten the key; wait for `written` as `first-run.sh` does. **Cost.** Hours. **Owner decides:** no (Q3 covers the principle).

### UX-5. `location rename` breaks every unit's policy, and the advice that follows leads to extra tapes
- **Evidence (ran).** `setup` now writes `copies_at = { home = 1, offsite = 1 }`. `location rename home shelf` exits 0 with "If config.toml's
  [defaults] copies_at names locations, change it there too". After it `audit` has a `policy_unresolvable` violation for every unit, `collection plan`
  refuses, and **`config check` says "valid", exit 0**. `config set defaults.copies_at.nowhere 1` passes both too.
- **The remedies are wrong.** "Register a location with `location add <name>`": I followed it, and `audit` then found "no copy at required
  location home" for both units and proposed a new tape for each, with both copies safe on the shelf (ran). The fix line names `~/.tapectl/config.toml`, a fixed text (`src/error.rs:1208`), though the home was elsewhere;
  on home2 that file is not the one.
- **Known?** The one-line reminder is ruled (item 155's "the config is not touched"). Its ground has moved: then a few operators wrote `copies_at` by hand; now setup writes it for all.
- **Who, when.** The operator who renames a shelf. **Severity.** This year; the wrong path in the fix line before home2. **Fix.** Rename prints the two exact `config`
  commands, or does the edit; `config check` compares the names with the catalog; the fix line names the real file. **Cost.** Hours. **Owner decides:** whether rename edits config.toml.

### UX-6. `volume plan` says one tape where two are needed
- **Evidence (ran).** For the same units at two copies: `collection plan` says "1 batch x 2 copies = 2 cartridges needed", `volume plan` says
  "x 2 = 1.2 MiB, **estimated tapes: 1**". It divides bytes times copies by one tape (`src/cli/volume.rs:3179`), but two copies never share a cartridge. The guide, the
  walkthrough and concepts.md print the wrong figure; the guide does so under "how many cartridges?".
- **Who, when.** The operator who buys or carries cartridges by it. Two copies of 1 TB on LTO-6: it says 1. **Severity.** This year.
  **Fix.** Tapes for one copy, times copies. **Cost.** An hour, with three samples. **Owner decides:** no.

### UX-7. Two documents say `setup` turns the timers on. It does not
- **Evidence (ran + read).** `docs/README.md:13`: setup "also arms the backup and audit timers"; `docs/walkthrough.md:11` the same. `setup` writes the files and
  prints a `systemctl` line under step 7. Its last page, "Next", does not repeat it on the first run (a second run does say it).
- **Who, when.** A new operator who trusts the index. No backup is ever made, and neither `status` nor `audit` says so (known: U2 d, G1).
- **Severity.** Fix before production data for the words. **Fix.** Correct two lines; repeat the line in step 10, beside the Heir Kit and the first
  `db backup --include-keys`, which step 10 does not name either. **Cost.** An hour. **Owner decides:** no.

### UX-8. One Ctrl-C at a question does not stop, and a `y` after it still acts
- **Evidence (ran).** At a prompt the first Ctrl-C prints "stopping at the next point the work can be resumed from" and goes on waiting. In `unit remove` I then typed `y`:
  the unit was removed; `volume retire` did the same. Enter refuses there; in `setup` Enter stops. `confirm_with` does not look at the signal after its read (`src/cli/consent.rs:109`). The typed word
  of `cartridge erase` has the same shape (`:225`), and nothing between it and opening the drive looks at the signal (traced: `src/volume/erase.rs:1340`).
- **Who, when.** Anyone who changes their mind at a question. An explicit `y`, or the typed label, is still needed, so nothing happens unasked. **Severity.** This year.
  **Fix.** At a question the first Ctrl-C is a no. **Cost.** Hours. **Owner decides:** no.

### UX-9. A collection that outgrows one tape: `status` promises the owed cartridges and does not name them
- **Evidence (ran, faked rows).** With a unit whose slices 1-4 of 6 are on L6-0002, `status` shows "staged 1", "under-copied 0" and the ordinary
  `volume write <NEW-LABEL>`: no word of a span, of slices 5-6, or of the generation the next cartridge must have. `audit` has all three, and says them well.
- **The promise.** `setup`'s last page says "more cartridges are owed, and `status` names each" (`src/setup.rs:2281`); `docs/quick-start.md:344` the same.
- **Who, when.** The operator with a full tape, choosing the next cartridge. The printed write is right, so nothing is lost. **Severity.** This year.
  **Fix.** One `status` line taken from `audit`'s `span_in_progress`, or send both texts to `audit`. **Cost.** Hours. **Owner decides:** no.

### UX-10. Smaller things (ran, unless marked)
- **Commands without `--home`.** `status` and `setup` print it; `audit`, its action plan, every error and `status --json`'s `next` do not. With a home named by `--home`,
  such a line pasted as it stands reaches the default home (traced, not run).
- **A place added by mistake cannot be removed.** `location` has no `remove`; `report needs` lists it under every unit for ever.
- **`restore unit WRONGNAME` with the drive off** says "no drive answers", though the catalog knows the name is wrong. `unit info` of a near miss gives no suggestion (known, U11).
- **`stage create U` with no snapshot at all** says "run `snapshot create` if the contents changed, or re-stage … `--version <N>`": there is no version.
- **`volume list` has a column "Min Copies"** that is the fewest copies any unit on it has. `min_copies` is the policy key. Call it "Fewest copies".
- **`key escrow-kit FILE`** (a file is there): "error: File exists (os error 17)", with no path.
- **A removed command** (`report fire-risk`, `quick-archive`, `volume rewrite`) is a bare usage error, with a tip that can mislead (`rewrite` → "retire"; known in part, U11). Troubleshooting has a section
  for 1.x spellings only. One table there would do.
- **`tapectl` alone** prints 23 names in one line. It should print the `-h` page.
- Severity: nice to have. Cost: an hour or two each. A `location remove` is the owner's.

### UX-11. Can one person find it? Mostly by searching for the error, not by reading
- I looked up 19 messages the program printed. 12 were in troubleshooting. Missing: the last-copy refusal ("LAST eligible copy"), "no unstaged snapshot", "NOT whole on disk", "cannot remove
  unit", "cleaned 0 stage sets", "is not supported by" (`--dry-run`), "copies_at names …", and how to undo a tape-only mark.
- By task it is better: "A tape failed or is lost", the yearly drill and the tape-only checklist are short, right and in order. They are the model.
- The routine is still taught by hand first (snapshot, stage, `volume plan`), while `setup` makes a collection and its "Next" page uses `collection run`. No routine says eject, sticker, carry.
- **Severity.** The one page for "today": before production data, since home2 will need it in its first month. The rest: this year. **Cost.** Half a day. **Owner decides:** no.

## 5. What I would cut, simplify or stop doing

1. **Write `docs/today.md`** (under 400 words) and make the guide start with the collection path. The by-hand path belongs in the walkthrough alone.
2. **Take the ruling numbers and the 1.x notes out of what an operator reads.** Lines that cite a ruling or an issue: 107 in the guide, 103 in troubleshooting, 53 in install.md; lines that name 1.x: 38 and 56 in the first two. No 1.x home can be upgraded.
3. **Fold `report needs` and `report copies`.** After UX-1 `report copies` misleads: it counts the current version and never says a newer one waits.
4. **Do not add new `audit` fixes as text in a second place.** The refusal had the right recipe and the plan the wrong one. One function should give "how to get a copy of these units".
5. **Leave the surface alone until after the drill.** The layered help did most of the work; I no longer think more removals should come first.

## 6. What I could not check

- Prompts driven: `setup`, `unit remove`, `unit mark-tape-only`, `volume retire`, `volume abort`, `cartridge retire`, `db import`, `db settle-import`. Not driven: those that need a drive.
- Anything with a drive: progress lines, the tape-change prompts, the typed label of `cartridge erase`, wrong-tape refusals, a real Ctrl-C in a write, and so whether UX-2's `&&` stops as traced.
- `setup`'s choice between real drives, `first-run.sh` run for real, `tapectl-op`, and timers under a real systemd.
- The newer build. If one appears, UX-1 to UX-6 take ten minutes to repeat.
- The three long documents end to end: I searched them by task and by error text.
