# Review 18, lens: KEYS, SETUP, SCRIPTS AND THE RELEASE (2026-12-25)

Tree: `.claude/worktrees/review16` at `738756e6`. Program run: `/scratch/tapectl-d343/review17/tapectl` (746f7fd1;
the review18 build was not there), only in throwaway homes with both fake variables. Scripts are the tree's own.
`first-run.sh` ran on a pseudo-terminal with stand-ins for sudo, systemctl, mt, sg_* and the rest in my own folder
(the stand-in sudo logs a call and runs none as root). Real age 1.3.2. Each finding says **ran**, **traced** or
**judgement**.

## 1. Verdict

Key handling is fit for purpose: tenant isolation holds on real bytes, and the last review's worst key gap (a key file
that is not the recorded key) is closed. The way onto the host looks fit as far as it can be tried without a drive or real
sudo: steps 5 and 7 to 11 of `first-run.sh` ran to the end against stand-ins, and the handoff's registration commands
print what the page says. Nothing I found blocks 2.5.0. The weak spot is one kind of moment: the escrow secret is shown
once, and three paths around that moment can still lose it, or write it down where it must never be. The one thing to
change is on home2's own path and must be in before the tag, since the script at the tag is the one that runs: the
installer must not walk past a secret nobody confirmed (K1), and its helper must not send the owner to v2.4.0 (K2).

## 2. What is good, and what I checked and found sound

- **Isolation (ran).** Two tenants staged; every key file and the escrow secret tried on every slice with the real age.
  Own keys, the operator's and the escrow open a slice; the other tenant's do not. 16 of 16 as expected.
- **Secrets at rest (ran).** I searched four homes, two kits and the installer's log for anything shaped like a whole
  secret key. The search found the 19 key files in `keys/` (the control). Outside it found only the two logs of K3, and a
  string inside the pinned `age-keygen` program itself. Key files, catalog and backups 0600, `X.keys/` 0700.
- **The paper check (ran).** `age-keygen -y | sha256sum` on the secret, and `key export op-escrow | sha256sum`, both
  give the FINGERPRINT that `init` prints.
- **Lost and wrong key files (ran, traced).** `audit` names a minted key whose file is gone; `stage create` names keys
  it could not prove; a wrong file refuses the stage. `key rotate` names the sets still sealed to the old keys, and now
  reads them inside its own transaction.
- **`first-run.sh` read whole; steps 5 and 7-11 ran** in the service-user form. The service user was a stand-in with my
  own uid; `chown`, `setfacl` and `usermod` were logged, not run. Step 14 ran only to the installer's refusal. Step 7: Ctrl-C at the `written` question, then
  `--from 7`, asks again, and after five wrong answers prints a way out that names every flag of the run.
- **The scripts call commands that exist (ran).** Every `tapectl` line in first-run.sh, install-systemd.sh, the wrappers
  and `tapectl-op` checked against the binary's own help: no removed command, no unknown flag.
- **Upgrade and rollback (ran, without the drive).** With the real 2.2.0, 2.3.0 and 2.4.0 programs: the preflight, the
  backup with the old program, the move to schema 2, then `db import` of the backup with the new program and `db fsck`
  with the old one. All pass, but with the 746f7fd1 build: `db import` changed since (what it compares and says), so run
  this once more on the final build. The mhvtl harness starts from the newest tag unless told otherwise, and I found no
  run record from 2.2.0 or 2.3.0 to this candidate.
- **systemd units (ran).** Rendered and passed through `systemd-analyze verify`: only the not-installed scripts named.
- Pinned and checked: age 1.3.2 by sha256, GNU tar 1.35 by sha256, Rust 1.94.1, `--locked` in the host's build line.
- Keep: consent to mint only on the command line, the tape-lock checks, the refusal to take over a backup folder.

## 3. The 2026-12-22 points of this lens

| Point | State | Still matters? |
|---|---|---|
| C-1 key file against its row | done; one gap left (K7) | small |
| C-2 escrow registered with its secret seen by nobody | half: `first-run.sh` waits for `written`; `init 2>/dev/null` still exits 0 and `audit` is clean (ran); `setup` does not wait (K4). Filed | yes |
| C-3 rotation while a stage runs | done (traced) | no |
| C-4 kit refreshed in place, never flushed | not done, filed. Ran again, one home and one kit: exit 2, a new catalog of 604,014 bytes beside a sheet that says 571,151 | yes, K8 |
| C-5 the kit warning watches the command, not the envelope | not done | this year |
| C-6 the sheet has no date | not done, filed. It takes an hour and paper cannot be patched: do it before the production sheets are printed | yes |
| C-7 nothing says the key backup is behind | not done: `keys_included` is still written and never read | this year |
| C-8 a lost or leaked paper has no way forward | not done | this year |
| G1 pings | done in the handoff | no |
| G5 origin of the static binary; actions on moving tags | not done, filed | this year |
| G8 `--locked` / a test of the release build | first half done; second half not | yes, K5 |
| G9 key copy off the host | half: in the checklist and in step 14's last lines, not in the handoff | yes, K6 |
| P-3 keys and no catalog | done | no |
| P-10 `--home DIR setup` writes outside DIR | not done, filed | small |
| FR-1, FR-2 | done; FR-2 has a side door (K1) | yes, K1 |

The threat model still describes Layout 2 in places. `docs/design-errata.md:93` lists them. Known; not repeated.

## 4. Findings

### K1. The unconfirmed-secret mark is read by step 7 only
- **Evidence (ran).** Stopped at the `written` question, then `--from 8 --to 10` (which makes the Heir Kit) and
  `--from 14 --to 14`: both exit 0 without a word, and `escrow-not-confirmed` is still there after. `audit` and `status` are clean too.
  `scripts/first-run.sh:1907-1928`: the check sits inside step 7, which `--from 8` skips.
- **It is a hole in a ruling:** item 370 Q3 says the word is "asked again on a re-run that was stopped at the question".
- **How it is met.** Stop at step 7, come back, resume at the step after. The handoff's own next commands are
  `--from 14` and `--from 13`. The drill would find it, because it types from the paper, but after both tapes are written.
- **Who:** the owner. **Severity:** fix before the tag: home2 runs the script of the tag. **Fix:** test the mark before the steps start, for any
  `--from` above 7: stop and name `--from 7`. **Cost:** under an hour with its test. **Owner decides:** no.

### K2. `home2-prep.sh` ends by telling the owner to check out v2.4.0
- **Evidence (traced).** `contrib/hosts/home2-prep.sh:253-254`: `git checkout v2.4.0`, "must read v2.4.0". The handoff
  runs this script as step 2 of the fresh start, and step 5 then installs from the checkout. v2.4.0 is the release
  the handoff says home2 never installs. No test reads the line; the handoff already says 2.5.0, so the two differ now.
- **How it is met.** Follow the last thing the screen said. Step 5's `tapectl --version` would show it, after the build.
- **Who:** the owner. **Severity:** fix before the tag (the script at the tag is the one run). **Fix:** take the version
  from `Cargo.toml`, or say "the tag docs/handoff.md names". **Cost:** minutes. **Owner decides:** no.

### K3. `--key` followed by the secret itself, not a file, writes the escrow secret into a log on the host
- **Evidence (ran).** `restore unit fam/u1 --from L --to DIR --key AGE-SECRET-KEY-PQ-1...` answers `--key: cannot read
  <the whole secret>: No such file or directory`. The same line is then in `<home>/logs/<stamp>-restore-unit-....log`.
  With `[ops] group` set, as `home2.profile` sets it, that log is 0640: the operators' group can read it (ran).
  `src/crypto/keys.rs:442`; `catalog rebuild --key` and `tenant add --adopt-key` (`:225`, `:236`) repeat it on
  the screen. `init --escrow-public-key` does this right: "that is a secret key, not a public key", no echo.
- **How it is met.** Runbook C or the kit's own steps, on a bad day: the paper is in hand, the option is called
  `--key`, and the person types the key. ADR-0005 says this secret is never on the machine; it opens every tape.
  The last review said no secret reaches a log. This is the case it did not try.
- **What the fix cannot do:** a secret typed as an argument is also in the shell's history, in the process list while
  the command runs, and usually in sudo's own log through `tapectl-op`. The log in the home is only the copy tapectl makes.
- **Who:** operator or heir. **Severity:** fix before production data (no blocking class).
- **Fix:** where a key file cannot be read, if the text given starts with `AGE-SECRET-KEY` in any case, say "that is a
  secret key, not a file: put it alone on a line of a file. It is now in this
  shell's history: treat it as seen" and do not repeat it. One helper for the three places, one
  test that reads the log. **Cost:** an hour or two. **Owner decides:** no.

### K4. `tapectl setup` still has the hole that was closed in `first-run.sh`: it does not wait for the paper, and calls Ctrl-C safe
- **Known in part:** C-2 names `setup` and is filed (item 370). New here: the line that calls Ctrl-C safe, the silent
  "already done", and that `first-run.sh` got the cure and `setup` did not.
- **Evidence (ran).** setup's second line: "Ctrl-C between steps is safe: run setup again to finish." I minted at step 4
  and pressed Ctrl-C at the next question. The second run said "already done: the escrow identity is registered" and
  went on. Nothing said that the secret had been shown once and might be on no paper.
  `src/setup.rs:1435-1575`: no question after the secret, no mark.
- **How it is met.** A dropped ssh session, a phone call, Enter pressed through the next three questions.
- **Who:** a `setup` user, then the heir. Not home2, which uses `first-run.sh`. **Severity:** fix before production
  data for anyone on `setup`; for this owner, this year.
- **Fix:** after the secret, the same `written` question. At "already done", one sentence: "its secret was shown once;
  if it is not on paper, start a new home before anything is written". Correct the Ctrl-C line. Better: put the question
  in the program once, for `init`, `key generate --escrow` and `setup`, asked only on a terminal.
  **Cost:** hours. **Owner decides:** yes, if `init` itself is to ask.

### K5. Nothing planned for 2.5.0 reads tape data with the static program that goes in the envelope, and the drill repeats the check that already missed a fatal defect
- **Evidence (traced).** The static binary goes into the envelope as the heir's tool for a damaged slice. `release.yml`
  and `ci.yml` run `--version` and one `init` with it. The gate and the suites use debug builds. The drill's point (e)
  runs `--version` (`docs/handoff.md`, "The drill"). `prove-static-asset.sh`'s own header says why that is not enough:
  the assets up to 2.2.0 passed `--version` and died at the first catalog.
- **Known in part:** G8 and backlog #762 (PROOF-E). I think it is ranked too low: the C decoders and the whole
  optimised build are compiled differently from what the suites test, and only the heir would find out.
  (A static release build did run the 2.0.0 real-drive series, `docs/runs/2026-11-24-2.0.0-real-drive.md`; none since that I found.)
- **Who:** the heir. (home2's own release build gets the step 12 rehearsal.) **Severity:** fix before production data.
- **Fix:** in the static job, also run `cargo test --release --locked --target x86_64-unknown-linux-musl` for
  `--test recorded_tape --test recorded_tape_2_2_0`: no drive needed. In drill (e), restore one
  unit with the kit's static binary and `--key escrow.key`. **Cost:** hours. **Owner decides:** no.

### K6. The handoff never tells the owner to copy the keys off home2
- **Known:** G9, ranked "this year". I rank it higher: it is one line, and the page is followed once.
- **Evidence (ran).** `grep include-keys docs/handoff.md`: nothing. It is in `before-tape-only.md`, `install.md` §12 and
  step 14's closing list (screen only). The handoff's daily backup leaves keys out and is on the same machine.
- **Who:** the owner, after losing the host: every tenant key is gone, and the paper is the only way in.
- **Severity:** fix before production data. **Fix:** one line with its command in "Finish", and `config.toml` beside it.
  **Cost:** minutes. **Owner decides:** no.

### K7. A key registered with `key import` is never missed when its file is lost, even when the file was there
- **Evidence (ran).** A pair in `keys/`, registered with `key import --alias rotated-primary-2 .../X.age.pub` as runbook C
  says after a rebuild from tapes. I moved the private file away: `audit: clean`. The same with a minted key: `[key_files]`
  warning. `src/cli/key.rs:590` always records "elsewhere"; `src/crypto/keys.rs:648` stays silent for that.
- **What softens it:** `stage create` does print a NOTE naming the key.
- **Who:** the operator after a rebuild. **Severity:** this year. **Fix:** at import, if `keys/<alias>.age.key` is there
  and is that key's private half, record it as on this host. **Cost:** an hour or two. **Owner decides:** no.

### K8. The two things carried away on a stick are never flushed to it or read back
- **Known in part:** the kit half is C-4, filed. The key copy is new.
- **Evidence.** Traced: `db backup --include-keys` copies `keys/` with a plain copy (`src/db/maintenance.rs`,
  `copy_dir_all`): no sync, no compare; `check: ok` in the report is about the database alone, though the event says
  `keys_included: true`. The kit is the same and writes its catalog over the old one (`escrow_kit.rs:1110`).
- **How it is met.** Copy, read "private keys copied to ...", pull the stick. The key files can be empty, and are
  wanted years later. **Who:** the operator. **Severity:** this year; before the first unit is tape-only.
- **Fix:** sync each file and the folder; read each key file back and compare; kit files as `.partial`, renamed at the
  end, sheet last. Say "you can remove the medium now". **Cost:** hours. **Owner decides:** no.

### K9. Step 14 that installed nothing ends in "done" and exit 0
- **Evidence (ran).** A backup folder of the wrong mode: the installer refused, 40 lines of next steps followed,
  then `done`, exit 0. No backup, no audit, no wrapper. `scripts/first-run.sh:3233-3235`; only `--upgrade` treats
  this as a failure. On home2 the handoff's next line (`tapectl-op status`) shows it at once.
- **Severity:** nice to have. **Fix:** end with "NOT done: the timers and the wrapper are not installed", exit 1.
  **Cost:** under an hour. **Owner decides:** no.

### K10. Small ones
- The notes say the backup job "refuses a backup folder that is missing". Under systemd it does not get that far:
  `ReadWritePaths=` names the folder without a leading `-`, so the unit fails before the script, with systemd's own
  words and no failure ping (traced, not run). The missing success ping still raises the alarm. A `-` in front fixes it.
- `setup` step 6 asks for a folder and Enter only asks again: with no folder yet there is no way on but Ctrl-C, and the
  backup timers of step 7 are then never written (the loop ran; the rest traced). Offer "Enter: later".
- Ctrl-C at a `setup` question prints "stopping at the next point" and then waits for Enter (ran).

## 5. What to cut, simplify or stop

- **One place for the escrow moment.** Three commands and a script each show or guard the secret in their own way, and
  K1, K3 and K4 are the differences. One function in the program, and the script's mark can go.
- **Versions written by hand in scripts** (K2). Read them from `Cargo.toml` or do not print them.
- **The handoff's history.** Its first 80 lines are why seven releases were not installed. The steps start at line 129.
  Move the history away; the owner follows this page with a drive waiting.
- **Stop adding to `first-run.sh`** (3,348 lines). After home2 is installed, freeze it.

## 6. What I could not check

- Steps 1-4, 6, 12 and 13 of `first-run.sh`, and `--upgrade` as a whole: a build, sudo or a drive. I read them.
- `docs/install.md`: I read §1 to §5 and §10 to §12, not every line, and did not follow it end to end.
  `src/crypto/escrow_kit.rs`, `src/setup.rs` and `src/policy/escrow.rs`: the parts named here only. The two mhvtl
  harnesses (upgrade, re-entry): the first half of one, none of the other.
- Real sudo, a real service user, ACLs, real systemd, the pings, `check-tapectl-op.sh` (needs sudo), and `home2-prep.sh`
  (it refuses any other host). Read only.
- The escrow receipts and attestation: unchanged since the last review; I did not repeat its work.
- The program I ran is older than the tree. `src/crypto`, `src/setup.rs` and `first-run.sh` are the same in both;
  `src/db/maintenance.rs` is not (`db import`), so the rollback result is for the older build. The two rulings in
  `q1q2.patch` do not touch this lens.
- One call of mine was denied by a safety check: a set-up script that contained `rm`. I did not run it another way; I
  rebuilt the set-up with no removal in it.
