# Handoff: tapectl 2.5.0 on home2, and what only you can do

> **Wait for the tag.** These steps are for `v2.5.0`, which is not tagged yet. Until the
> coordinator tags it and says so, do not run them on home2. On 2026-12-07 the CTO required
> everything tapectl writes to be post-quantum (ADR-0012 items 336 and 337): that is 2.2.0. On
> 2026-12-08 the CTO put the fixes of the review of 2.2.0 ahead of home2 (item 339): that is
> 2.3.0. On 2026-12-09 the CTO put the fixes of the review of 2.3.0 ahead of home2 too (item
> 341): that is 2.4.0. On 2026-12-10 and 2026-12-13 the CTO put item 343's deepenings, #636's
> fix and the review rounds' fixes ahead of home2 as well (items 343, 346 and 347): home2's
> first install is the next release, 2.5.0, a fresh start with a NEW post-quantum escrow
> paper. It is a minor release, not the patch 2.4.1: RESTORE.sh's text changed (items 357
> Q78 and 359), and that changes the bytes a write generates (item 359 Q97, item 201). `v2.1.1`, `v2.2.0`, `v2.3.0`
> and `v2.4.0` are tagged as tested releases that no host installs, and the tag does not lift
> home2's hold: the CTO lifts it separately.

Rewritten for tapectl 2.0.0 (Layout Version 3), brought to 2.1.1, 2.2.0, 2.3.0, 2.4.0 and then
2.5.0, the release the production run is done with (ADR-0012 items 324, 333, 336, 337, 339,
341, 343, 346, 347 and 359). The earlier versions, which carried the
1.x installs and upgrades of home2 (the fresh start on 1.1.0, the in-place upgrades to 1.5.0
and 1.8.0, and the fresh start on 1.8.1), are in git history (`git log -- docs/handoff.md`),
and what each run did is in `docs/runs/`. The file answers one question: **which remaining
work needs a person, and which does not?** What 2.0.0 changes is in
[releases/2.0.0.md](releases/2.0.0.md), what 2.1.0 changes after it in
[releases/2.1.0.md](releases/2.1.0.md), what 2.1.1 changes after that in
[releases/2.1.1.md](releases/2.1.1.md), what 2.2.0 changes after that (post-quantum keys) in
[releases/2.2.0.md](releases/2.2.0.md), what 2.3.0 changes after that (the review's fixes) in
[releases/2.3.0.md](releases/2.3.0.md), what 2.4.0 changes after that (the second review's
fixes) in [releases/2.4.0.md](releases/2.4.0.md), and what 2.5.0 changes last in
[releases/2.5.0.md](releases/2.5.0.md); what each step creates on the host is in
[install.md](install.md).

## History: the 1.x steps

This file's earlier lettered steps are in git (`git show v1.9.2:docs/handoff.md`) and their
records are in `docs/runs/`: (a) the 1.1.0 real-drive proof and (c) its fresh start
(`2026-10-12-1.1.0-real-drive-proof.md`), (f) the upgrade to 1.5.0
(`2026-10-20-1.5.0-step12-rehearsal.md`), (g) the 1.6.0 acceptance
(`2026-10-21-1.6.0-acceptance.md`), (h) the upgrade to 1.8.0
(`2026-10-29-1.8.0-handoff-h.md`) and (i) the fresh start on 1.8.1 with copies on 1.9.2
(`2026-11-02-1.8.1-handoff-i.md`, `2026-11-09-handoff-i-1.9.2-and-copies.md`). Scripts that cite
"handoff.md (i) step 8" mean that file's copy-2 step: this file's "Copy 2" below is its
2.0.0 form. None of them applies to 2.0.0.

## The state, in one paragraph

tapectl 2.0.0 writes Layout Version 3 and reads and writes nothing else (ADR-0012 item 242;
ADR-0014 gathers the rulings). Production is **home2**
(`contrib/hosts/home2.profile`); its drive is not on the development VM. Until the acceptance
run below passes, **the cartridges L6-0001 and L6-0002 and home2's catalog are test articles**
(items 235 to 238): they hold Layout 2 volumes of `keepsake` written by 1.9.2, and home2 runs
1.9.2. **There is no upgrade from 1.x** (item 258): 2.x reaches home2 by a fresh start (item
244), with 2.5.0 (items 336, 337, 339, 341, 343, 346, 347 and 359), and the order of the acceptance run is item 268. Production is
gated on the whole of the build, the drill and the reads (items 248 and 262); the real-drive
runs are the operator's, and `docs/design/v3-implementation-plan.md` (Stage 7) is the plan
this file carries out on home2.

## The release: 2.5.0

On 2026-11-30 the CTO held the production run for 2.1.0 (ADR-0012 item 324): 2.1.0 carries
RESTORE.sh's last fixes, so that the production cartridges carry the fixed script. `v2.1.0` was
tagged on 2026-12-01 (item 328). On 2026-12-04 the CTO put the whole remaining queue ahead of
the production run (item 333), and 2.1.1 carries it: the destructive commands' re-checks at
the commit, staging about twice as fast, and the tape lock in `/run/tapectl`
([releases/2.1.1.md](releases/2.1.1.md)). On 2026-12-07 the CTO required everything tapectl
writes to be post-quantum (item 336): 2.1.1 was tagged and is installed nowhere, and 2.2.0
carries 2.1.1 with every key post-quantum (age's `mlkem768x25519`), the tapes fenced against
older readers, and the Heir Kit carrying age 1.3.2 ([releases/2.2.0.md](releases/2.2.0.md)).
A 2.x home is never carried forward (item 337). On 2026-12-08 the CTO put the fixes of the
review of 2.2.0 ahead of home2 (item 339): 2.3.0 carries 2.2.0 with the heir's texts and
RESTORE.sh's fixes, a static build that runs without AVX, and the kit's and the operator's
fixes ([releases/2.3.0.md](releases/2.3.0.md)). On 2026-12-09 the CTO put the fixes of the
review of 2.3.0 ahead of home2 as well (item 341): 2.4.0 carries 2.3.0 with step 13 offering
`cartridge erase` for the Layout 2 tapes, the heir's and the kit's fixes, the escrow box's
check from stdin and the decompressors checked at step 2
([releases/2.4.0.md](releases/2.4.0.md)). `v2.4.0` was tagged and is installed nowhere: on
2026-12-10 the CTO put item 343's six deepenings and #636's fix ahead of home2 as the patch
2.4.1 (item 343, since ruled 2.5.0), and on 2026-12-13 the review loop's fixes with them (items 346 and 347);
RESTORE.sh's text changed with items 357 and 359, so the release is 2.5.0, not 2.4.1 (item 359 Q97). Steps 2 to 4
are done with `v2.5.0`. `v2.0.0`, `v2.1.0`, `v2.1.1`, `v2.2.0`, `v2.3.0` and `v2.4.0` stay
tagged and released; home2 installs none of them.

## Who does what

| | Step | Who |
|---|---|---|
| 1 | Tag `v2.5.0`, once the review loop has come back clean and the one release chain has passed (item 346); CI builds the static binary and proves it runs without AVX. Before the tag, the candidate writes and restores one small tape on home2's drive (the owner's ruling of 2026-12-25). The CTO then lifts home2's hold, separately. (`v2.4.0` was tagged on 2026-12-10 and is never installed, items 343 and 346; `v2.3.0` was tagged on 2026-12-09 and is never installed, item 341; `v2.2.0` was tagged on 2026-12-08 and is never installed, item 339; `v2.1.1` was tagged on 2026-12-07 and is never installed, item 336; `v2.1.0` on 2026-12-01, item 328; `v2.0.0` on 2026-11-30, item 322) | the coordinator |
| 2 | The fresh start on home2: the host's tar, the old state aside, `first-run.sh` | **you** (sudo, the escrow paper, the cartridges) |
| 3 | Erase L6-0001 with the typed label and write copy 1 at real scale; copy 2 on L6-0002 only once copy 1 has passed part 1 of the drill | **you** |
| 4 | The drill: a second person restores from the paper alone, copy 1 whole, then a part of copy 2, against written pass criteria; record it | **you, and someone who is not you** |
| 5 | The verdict: a pass makes the cartridges production and ends the on-tape authorization (item 268) | the CTO |

## Before you start

- **Work inside tmux, on home2, with `v2.5.0` checked out.** `git fetch --tags && git checkout
  v2.5.0`; `git describe --tags` must read `v2.5.0`.
- **A new escrow paper.** The old escrow identity is X25519, and 2.2.0 writes to none (item
  336): step 7 mints a NEW post-quantum escrow. Take the old key out of the local profile
  first, or step 7 refuses it by name:

  ```bash
  grep -n ESCROW_PUBLIC_KEY ~/.config/tapectl/home2.local.profile   # a key not starting age1pq1 is the old one
  ```

  Delete or comment that line, and pass `--mint-escrow` (below). Have the paper ready: step 7
  prints the new secret, `AGE-SECRET-KEY-PQ-1…` (77 characters), once, and nothing on the host
  keeps it. Write it by hand, check it against the FINGERPRINT step 7 prints beside it (and the
  cover sheet's, once step 9 has made the kit) without putting it in a file: run
  `age-keygen -y | sha256sum` (age 1.3 or later, the one step 2 installs), type the secret
  from the paper without the spaces, press Enter, then Ctrl-D ([Keys and
  recovery](keys-and-recovery.md) says how), and seal it in two failure domains. Then clear tmux's scrollback (`tmux clear-history`), which still holds the secret.
  Before step 9, move the 1.9.2 kit aside, so the new kit is made in an empty folder and the old
  one stays whole until the tidy: `mv ~/tapectl-heir-kit ~/tapectl-heir-kit-1.9.2`. No command replaces an escrow identity later (ADR-0005). The old paper and kits
  stay until the old tapes are erased, and are destroyed at the tidy.
- **age 1.3.** Every key 2.2.0 makes is post-quantum, which only age 1.3 or later reads.
  `first-run.sh` step 2 requires `age` and `age-keygen` 1.3 or later and installs the pinned
  upstream v1.3.2 into `/usr/local/bin` when the one it finds is older (Debian's is older, or
  missing). The Heir Kit (step 9) carries that same v1.3.2 and refuses any other build, so let
  step 2 install it rather than bringing another 1.3.x.
- **Nothing is owed to the old tapes.** L6-0001 and L6-0002 can be rewritten whenever (item
  245), and `keepsake`'s originals stay on disk. The cartridges are reused one at a time, so
  while copy 1 is written L6-0002 still holds the Layout 2 copy, and it is erased only once
  another person has restored copy 1 (part 1 of the drill). That copy is read with tapectl 1.9.2 and the old keys, so both are
  kept aside until the tidy; tapectl 2.x knows such a tape by its label and reads nothing else
  of it (item 269).
- **Keep the development VM quiet.** It shares home2's CPUs: no builds there while a tape
  write or its read-back runs. Tell the coordinator ahead of each write.

## The fresh start (item 244)

In this order. Never run step 7 of `first-run.sh` under `script` or `tee`: if you mint an
escrow identity, its secret prints there once.

1. **Stop the timers:** `scripts/install-systemd.sh --uninstall`, then `pgrep -a -u tapectl`
   (nothing may be running). Step 14 installs them again.
2. **Build the host's tar** (items 274, 275). home2's tar is GNU tar 1.30, below the writer's
   floor of 1.35 built with ACL support. `contrib/hosts/home2-prep.sh --apply` builds the
   upstream 1.35 into `/usr/local`, checks that it writes ACL entries by number and leaves
   `/bin/tar` alone (most of its other parts report "already done"); `home2.profile` names
   `TAR_BIN=/usr/local/bin/tar`, which step 7 writes into `[tar] binary`.
   [install.md](install.md) ("The writer's tar") says what the build proves.
3. **Move the old state aside, not deleted,** until the new copies read back in full. The home
   is `/srv/archive_meta/tapectl/home` and holds the old catalog, keys and config; the daily
   backups are in `/srv/local_backup/tapectl` (and `/var/backups/tapectl` for the 2026-10 ones).
   The directories stay, their contents move:

   ```bash
   sudo mv /srv/archive_meta/tapectl/home /srv/archive_meta/tapectl/home-1.9.2
   for d in /srv/local_backup/tapectl /var/backups/tapectl; do
     sudo mkdir -p "$d-old" && sudo find "$d" -mindepth 1 -maxdepth 1 -exec mv -t "$d-old" {} +
   done
   sudo find /srv/acache/tapectl-staging -mindepth 1 -delete
   ```

   Keep tapectl 1.9.2 as well, before step 5 replaces the installed binary:
   `sudo cp -p /usr/local/bin/tapectl /usr/local/bin/tapectl-1.9.2`.

   The move is required: a 1.x catalog is refused by name, and `first-run.sh` runs `init`
   when the home has no catalog.
4. **Delete the keepsake dotfiles,** so that `collection sync` mints new unit identities. A
   `[policy]` table in one is a setting made by hand (`collection sync` writes none); note
   it before deleting, because the key it sets may be gone (`allow_spanning` is):

   ```bash
   D=/srv/keepsake/original-data
   sudo find "$D" -name .tapectl-unit.toml | wc -l
   sudo find "$D" -name .tapectl-unit.toml -exec grep -l '^\[policy' {} +
   sudo find "$D" -name .tapectl-unit.toml -delete
   ```

5. **Install 2.5.0 and build the new home:**

   ```bash
   scripts/first-run.sh --profile contrib/hosts/home2.profile --mint-escrow --to 12
   ```

   - **step 2** checks the tar against the floor and refuses an older one, and requires age
     1.3 (installing the pinned v1.3.2, as above);
   - **step 3** builds the release binary from the `v2.5.0` checkout with
     `cargo build --release --locked`, the dependencies CI tested, and installs it;
     `tapectl --version` reads `tapectl 2.5.0 (v2.5.0, <date>)`;
   - **step 5** creates the service user's home, **step 7** mints the new post-quantum escrow
     (write its secret on the paper now; never run this step under `script` or `tee`; it goes
     no further until you type `written`) and the new operator key, writes `[tar] binary`, and with `OPS_GROUP` writes `[ops] group` again;
   - **step 8** registers the drive with `post_warning_bytes = 99008M` from the profile;
   - **step 9** generates the Heir Kit in `~/tapectl-heir-kit` (empty, once the 1.9.2 kit is
     moved aside as above), with a copy of the installed tapectl and
     the pinned `age` and `age-keygen` v1.3.2 (and `age-LICENSE`), which it finds on the
     service user's PATH in `/usr/local/bin`. If it refuses the age it finds, its message says
     why: install the pinned one there, or run the kit by hand with `--age-dir`;
   - **step 10** creates the profile's locations, `home2-rack` and `offsite`, and writes them to
     `[defaults] copies_at`, one copy at each, as `tapectl setup` does; **step 11** mints
     new keys for `parents` and `family`;
   - **step 12** is the rehearsal on the test cartridge EW7VWMVKF6, with the installed binary:
     type its serial. It is required before the first write.

   Step 1 removed the timers and `tapectl-op`, and `--to 12` stops before step 14 installs
   them. Install them now, so the commands below and the drive-poll timer exist:

   ```bash
   scripts/first-run.sh --profile contrib/hosts/home2.profile --from 14 --to 14
   cat /etc/tapectl/home                    # /srv/archive_meta/tapectl/home
   tapectl-op status
   tapectl-op tenant list                   # the operator, parents, family
   tapectl-op location list                 # home2-rack and offsite
   tapectl-op config get post_warning_bytes # "99008M"
   ```

6. **Register keepsake.** `home2.profile` names no collection (ADR-0012 item 204), so step 11
   made the tenants and not the collection, and step 13 writes only registered units:

   ```bash
   tapectl-op collection add keepsake /srv/keepsake/original-data --tenant family
   tapectl-op collection sync --dry-run   # collection "keepsake" (dry run): would create 27; ...
   tapectl-op collection sync
   tapectl-op collection status           # collection "keepsake": 27 pending (27 never archived) ...
   ```

   `collection add` checks the service user's access, prints any `setfacl` line it lacks and
   writes the `[[collections]]` table. Exit 1 of the sync is a warning (a folder refused for
   its name, an entry outside every unit): read it, it stops nothing. Exit 2 is an error: fix
   what it names first.
7. **Turn on the pings.** A scheduled job that fails tells nobody unless its ping is set: the
   units carry one, off by default. Make four checks at a healthchecks.io-style service, one
   for the daily backup, two for the weekly audit (whether it ran and found no violation, and
   whether it is clean of warnings too) and one for the daily drive poll, each with
   that period and a day of grace, and give each check an alert that reaches you. Then, with
   the four URLs in place of the examples:

   ```bash
   command -v curl                        # without it a unit pings nothing, and does not say so
   ping_dropin() {
     sudo install -d "/etc/systemd/system/tapectl-$1.service.d"
     printf '[Service]\nEnvironment=%s=%s\n' "$2" "$3" \
       | sudo tee "/etc/systemd/system/tapectl-$1.service.d/$2.conf" >/dev/null
   }
   ping_dropin backup     TAPECTL_HEALTHCHECK_URL       https://hc-ping.com/BACKUP-UUID
   ping_dropin audit      TAPECTL_HEALTHCHECK_URL       https://hc-ping.com/AUDIT-UUID
   ping_dropin audit      TAPECTL_WARNINGS_HEALTHCHECK_URL https://hc-ping.com/WARNINGS-UUID
   ping_dropin drive-poll TAPECTL_DRIVE_HEALTHCHECK_URL https://hc-ping.com/DRIVE-UUID
   sudo systemctl daemon-reload
   ```

   They are drop-ins, which a re-run of step 14 leaves alone and
   `install-systemd.sh --uninstall` removes; the URLs are kept out of `home2.profile`, which is
   in git. Check that each fired once, with no other tapectl command running. The test
   cartridge comes out first: a poll records the loaded cartridge in the production catalog,
   and step 12 then refuses to rehearse on it.

   ```bash
   tapectl-op drive eject
   for u in backup audit drive-poll; do sudo systemctl start "tapectl-$u.service"; done
   systemctl list-timers 'tapectl-*'      # three timers, each with a NEXT
   ```

   Each check's page must now show a start and an end. A failure ping counts as fired: the
   audit sends one while a unit is short of its copies, and `systemctl start` then says the job
   failed. A check that shows only a start is a job that found the catalog or the drive busy;
   start it again. Then prove that an alert reaches you: `curl -fsS
   https://hc-ping.com/AUDIT-UUID/fail`, wait for the alert, and start the audit again.

   **A warning is not a failure.** An audit that only warns (a verify or the drill overdue, a
   stale Heir Kit) pings its first check as success, and turns the second red until it is
   clean. The second has no start ping, and is red from the first tape until the drill is
   recorded. `tapectl-op audit` says what it is about.

## The cartridges (step 3 of the plan)

Each cartridge is erased with `cartridge erase` and its typed label, then written. They are
written one at a time, with the drive-poll timer stopped, and L6-0002, which holds the old
copy, is erased only once another person has restored the new one (the owner's ruling of
2026-12-25).

1. **Copy 1.** With the test cartridge out, load L6-0001 and run:

   ```bash
   sudo systemctl stop tapectl-drive-poll.timer
   scripts/first-run.sh --profile contrib/hosts/home2.profile --from 13 --label L6-0001 --location home2-rack
   sudo systemctl start tapectl-drive-poll.timer
   ```

   Step 13 snapshots every keepsake unit, stages them (two at a time), shows `stage list` and
   `volume plan`, checks that the host is quiet and asks you to type `L6-0001` before it
   writes. Its `volume init` refuses the Layout 2 volume on the tape, which it names (`this is a
   tapectl volume of Layout 2, label "L6-0001"; read it with the tapectl that wrote it, or with
   the RESTORE.sh in its own file 2`), and offers `cartridge erase`: type
   `L6-0001`. The erase registers the cartridge by its chip serial and the `volume init`
   after it gives it the volume's label as its barcode. The write ends with `sealed and
   confirmed: …; full readback passed` and moves the tape to `home2-rack`. Every unit stays
   staged: one copy is short of the copy floor of two.

   **Every unit continues on the next cartridge at the drive's early warning** (item 288).
   `keepsake` held 1.20 TiB per cartridge under 1.9.2, well inside an LTO-6, so this write is
   expected to end full. If the drive's early warning ends it anyway, the unit it ends is a
   range on this tape and its tail is written first on the next. That is not a failure: the
   seal says where the tape ended, and `tapectl-op stage list --owing` shows what is owed.
   **Now part 1 of the drill, on this tape** ([below](#the-drill-step-4-of-the-plan-548)). Make the
   envelope first (3, "Finish", says how); its sheet lists one tape until copy 2 is written.
   If part 1 fails, stop here: L6-0002 is untouched.
2. **Copy 2.** Eject L6-0001 (`tapectl-op drive eject`), load L6-0002, tell the coordinator
   first, and run the same command with `--label L6-0002 --location offsite`. Step 13 notes
   `1 volume(s) already in the catalog`: answer yes to writing another tape. (Without
   `--label` it offers none, the profile's L6-0001 being sealed, and asks for one.) Its
   `volume init` offers the erase for the old volume as for copy 1. If the refusal instead
   names a sealed volume of THIS catalog, L6-0001 is still in the drive: nothing is erased,
   so eject it, load L6-0002 and run the command again. This write completes the copy policy,
   so it releases each unit's staging.
   The catalog says `offsite` from here on, and `audit` believes it, but the tape is in your
   hand: keep it for the drill, which reads it, and carry it there after ("The verdict", below).
3. **Finish.**

   ```bash
   tapectl-op audit                          # keepsake: 2 copies, 2 places (and drill_age, until step 4)
   tapectl-op cartridge list                 # L6-0001 and L6-0002, each with its chip serial
   sudo systemctl start tapectl-backup.service
   ```

   Copy 2's step 13 regenerated the Heir Kit with both tapes in its catalog. It holds a copy
   of the installed binary, `tapectl-2.5.0`, which needs this host's C library, and the
   static `age` and `age-keygen` v1.3.2 the tapes need. Add the release's static build
   (`key escrow-kit … --static-binary FILE`; step 9 does not pass that flag) only once it has
   opened a catalog on home2. The release builds up to 2.2.0 die on a CPU without AVX, home2's
   Westmere included; 2.3.0's and later are built and proven to run without it (ADR-0012 item
   339; [Keys and recovery](keys-and-recovery.md#the-heir-kit) says what the flag does).
   Download it and its `SHA256SUMS`, check it, and prove it here first:

   ```bash
   D="$(mktemp -d)" && chmod 0755 "$D"            # 0755: the service user reads the file
   U=https://github.com/mikmorg/tapectl/releases/download/v2.5.0
   curl -fL -o "$D/tapectl-2.5.0-x86_64-linux-musl" "$U/tapectl-2.5.0-x86_64-linux-musl"
   curl -fL -o "$D/SHA256SUMS" "$U/SHA256SUMS"
   (cd "$D" && sha256sum -c SHA256SUMS)             # tapectl-2.5.0-x86_64-linux-musl: OK
   chmod 0755 "$D/tapectl-2.5.0-x86_64-linux-musl"
   "$D/tapectl-2.5.0-x86_64-linux-musl" --home "$(mktemp -d)" init --operator probe --no-escrow
   ```

   The last line must succeed (the kit makes the same check and refuses a build that fails
   it). The kit is then run as the service user, which owns the catalog, while
   `~/tapectl-heir-kit` is yours and 0700: hand the folder over for the command and take it
   back after, as steps 9 and 13 do (their `kit_prepare`; step 9 already gave the service
   user traverse on your home):

   ```bash
   sudo chown -R tapectl ~/tapectl-heir-kit
   tapectl-op key escrow-kit ~/tapectl-heir-kit --static-binary "$D/tapectl-2.5.0-x86_64-linux-musl"
   sudo chown -R "$USER" ~/tapectl-heir-kit
   ```

   A later regeneration without the flag (step 13's, after a write) keeps the static build
   while it passes the same check. Print the new
   `COVER.txt` and replace the one in each envelope, with the new `catalog.db.age`, the
   kit's `RESTORE.sh`, `age`, `age-keygen` and the binaries on the media; the handwritten
   secret stays. For the next rebuild, keep the new escrow's public half, which needs no
   secret typed again: `tapectl-op key export OPERATOR-escrow > escrow.pub` (OPERATOR is the
   profile's operator name; `tapectl-op key list` shows the alias), check `sha256sum
   escrow.pub` against the sheet's FINGERPRINT, and point the local profile's
   `ESCROW_PUBLIC_KEY` at that file (`ESCROW_PUBLIC_KEY=/path/to/escrow.pub`).

   **Copy the private keys off home2.** The daily backup leaves them out and the kit holds
   none, so with the host gone the paper alone opens the tapes. Write them to a medium the
   service user can write, with the configuration beside them, and keep it as safe as the
   paper; again after each `key rotate` or `tenant add`:

   ```bash
   tapectl-op db backup /media/usb/tapectl.db --include-keys   # and the keys in /media/usb/tapectl.keys/
   sudo cp /srv/archive_meta/tapectl/home/config.toml /media/usb/
   ```

## The drill (step 4 of the plan; #548)

The tapes are not production until someone other than you has restored them from the paper.
The drill is that restore, at real scale, and this is what it must show. Agree on a day, have
an external disk with room for a whole tape, made ext4 or xfs (exFAT and NTFS keep no modes, and
the comparison would fail), and plan how that person's machine gets a drive: there is one, so
home2's, with its SAS card and cable, moves to it for each part (a second drive is put off, the
owner's ruling of 2026-12-25). Or that machine is home2 itself, started from a live Linux on a
USB stick with none of its own disks mounted, so that nothing of tapectl is there. It has two parts: in the first you say nothing, in the second
you read out what to do. It passes when every one of (a) to (h) is true.

**Part 1: the paper alone, before copy 2 is written**

- **(a) Another person, the paper alone.** Someone who did not write tapectl or this archive
  does this part, with one sealed envelope (the sheet and its medium), the tape, a drive, and a
  Linux machine that has never held tapectl, its catalog or its keys. They follow the sheet to
  its end. You watch and write; you do not help.
- **(b) The secret is typed from the paper** into `escrow.key`, and its fingerprint is the
  sheet's (HOW TO CHECK THE PAIR). It is not copied from a file.
- **(c) Copy 1, L6-0001, is restored whole and equals the originals.** The sheet's
  `--restore … --all`, onto the external disk, ends without `RESTORE INCOMPLETE`. The comparison
  below, on home2, prints no difference. You write down the hours, by your own clock.
- **(g) Every place the person hesitated, guessed or asked is written down,** with the page or
  the line they were at. Each becomes a finding, whether or not they got past it. In part 2 too.

**Part 2: you read it out, once both tapes are written**

The sheet asks for none of this, so the person is told what to run, in this order, on the same
machine:

- **RESTORE.sh's other modes,** on copy 1, each without a `FAIL` or an error, `--verify` under
  `time` (the first two need no key). `KIT` and `PATH` are as the sheet set them:

  ```bash
  export TAPE_DEVICE=/dev/nst0                     # the drive, as in part 1
  "$KIT/RESTORE.sh" --info
  time "$KIT/RESTORE.sh" --verify
  "$KIT/RESTORE.sh" --find-envelope --key escrow.key
  "$KIT/RESTORE.sh" --list --key escrow.key --unit UNIT
  ```
- **(h) One unit is taken off by hand,** by the steps of the tape's own guide (File 1), with
  `mt`, `dd`, `age` and `tar`.
- **(d) Copy 2, L6-0002, is read too:** `RESTORE.sh --verify` of the whole tape, and one unit
  restored and compared the same way. In another drive than the one that wrote it, if you ever
  can (#549, put off): then write down its make, model and serial (`sg_inq`).
- **(e) The kit's own programs run on that machine:** its `age` and `age-keygen`, first on
  PATH as the sheet says (`age --version` reads `v1.3.2`), and its static tapectl, which reads
  a tape there: with no catalog on that machine it needs a home, then the tape's rows, then the
  unit. `escrow.key` is the secret typed in (b):

  ```bash
  T="$KIT/tapectl-2.5.0-x86_64-linux-musl"
  age-keygen -y escrow.key > escrow.pub            # its sha256sum is the sheet's FINGERPRINT
  "$T" --home ~/drill-home init --operator drill --escrow-public-key escrow.pub
  "$T" --home ~/drill-home catalog rebuild --from-volume --key escrow.key --device "$TAPE_DEVICE"
  "$T" --home ~/drill-home restore unit UNIT --key escrow.key --device "$TAPE_DEVICE" --to ~/drill-unit
  ```

  UNIT is a name part 1's `--list` printed, as `unit list` now does too. The rebuild ends without
  `conflict:` or `disagrees:`, the restore prints `restored "UNIT" v1 from …`, and each exits 0.
- **(f) It is recorded,** with the commands below.

The comparison, with the disk attached to home2 (here at `/mnt/drill`, the restore in `out`).
A restore as an ordinary user makes the files that user's, so owners are not compared. Nor are
each unit folder's own mode and time (the list starts inside it), hard links, ACLs and
extended attributes:

```bash
A=/srv/keepsake/original-data B=/mnt/drill/out/keepsake
sudo diff -r --no-dereference "$A" "$B"; echo "contents: $?"            # 0
list() { sudo find "$1" -mindepth 2 -printf '%P\t%y\t%m\t%T@\t%l\n' | LC_ALL=C sort; }
diff <(list "$A") <(list "$B"); echo "types, modes, times, links: $?"   # 0
```

A file changed or added on disk since its snapshot differs for that reason: `tapectl-op unit
check-integrity UNIT` names it as `CHANGED`. Leave the originals alone from the snapshot to the
drill, and there is none to explain. An `Only in` line for something in the collection's own
folder that belongs to no unit is not a difference: `tapectl-op collection sync --dry-run` names
it as outside every unit, and it was never archived. For the one unit of (d), give both paths one folder deeper
and `-mindepth 1`.

Record both tapes:

```bash
tapectl-op drill record L6-0001 --note "whole tape, by NAME, escrow secret from envelope A, HOURS h, 0 differences"
tapectl-op drill record L6-0002 --note "verify and unit UNIT, by NAME, escrow secret from envelope A, drive MODEL SERIAL"
```

**It FAILS on any difference, any refusal or damage RESTORE.sh or tapectl reports, and any
step of part 1 that needed you.** Then the tapes stay test articles, and the originals stay where they are. Keep
the output, and read it before anything writes that cartridge again: it is the evidence. Send
the coordinator the output and the list of (g), pass or fail. Until it passes, no unit is
marked tape-only: [the checklist for that](before-tape-only.md) starts with this drill, and asks
besides for a tape read in a second drive.

The record names the volume and the sha256 of the `RESTORE.sh` it carries, and starts the
yearly clock: `audit` warns (`drill_age`) when the newest record is older than `[defaults]
drill_interval_days`.

## The verdict (item 268)

If the drill passes, the cartridges are production and the on-tape authorization ends there:
after it, a failing byte pin in `tests/on_tape_golden.rs` is a CTO decision, never an agent's
re-pin. If it fails, they are test articles again, the fix is a new release (never a re-pushed
tag; the minor moves if on-tape bytes move), and the run is repeated by another fresh start
with new keys and a new kit.

**Carry copy 2 to the second place.** After the drill both tapes are on one desk while the
catalog says `offsite`. Slide L6-0002's tab to read-only, take it there with the second
envelope, and write down the date. `tapectl-op report copies` shows the record, not the shelf:
look at the shelf.

**Tidy, once the new L6-0002 has read back in full:**

- delete the old state:
  `sudo rm -rf /srv/archive_meta/tapectl/home-1.9.2 /srv/local_backup/tapectl-old /var/backups/tapectl-old`;
- delete the rollback binaries of 1.x that no catalog survives for;
- give `parents` and `family` their new key files, since the old ones open only the erased
  tapes;
- destroy the old X25519 escrow paper and the old kits: they open only the erased tapes.

Send the coordinator the session's output (step 7's excepted) for the run record.

## Decisions already ratified: do not re-litigate

- ADR-0012 and its amendments, whole, and ADR-0014, which gathers items 239 onward into the
  record of Layout Version 3. The items a handoff most needs: 242 (no reverse compatibility),
  244 (a production run is a fresh start), 245 (the cartridges can be rewritten), 248 and 262
  (production waits for the whole build, the drill and the reads), 263 and 268 (the first
  production run is the acceptance, and its order), 269 (a Layout 2 cartridge), 273 to 275
  (the standard is not lowered to home2's toolchain: home2 gets a tar that meets the floor),
  281 (the design is not sized to `keepsake`), 288 and 289 (every unit continues at the
  early warning, and the queue is filled to it), and 336 and 337 (everything written is
  post-quantum, and 2.2.0 is a fresh start), 339 (the review's fixes come first: 2.3.0),
  341 (the second review's fixes come first too: 2.4.0), and 343, 346 and 347 (the
  deepenings, #636's fix and the review loop's fixes come first as well), and 359 (Q97: that
  release is 2.5.0, not 2.4.1).
- The process rules: `.claude/skills/unattended-run/SKILL.md` and the autopilot policy block.

## Records

| What | Where |
|---|---|
| What 2.0.0 changes, for an operator | [releases/2.0.0.md](releases/2.0.0.md) |
| What 2.1.0 changes after it | [releases/2.1.0.md](releases/2.1.0.md) |
| What 2.1.1 changes after that | [releases/2.1.1.md](releases/2.1.1.md) |
| What 2.2.0 changes after that (post-quantum keys) | [releases/2.2.0.md](releases/2.2.0.md) |
| What 2.3.0 changes after that (the review's fixes) | [releases/2.3.0.md](releases/2.3.0.md) |
| What 2.4.0 changes after that (the second review's fixes) | [releases/2.4.0.md](releases/2.4.0.md) |
| What 2.5.0 changes last (the deepenings and the review loop's fixes; the production release) | [releases/2.5.0.md](releases/2.5.0.md) |
| The format, byte by byte | `docs/design/volume-format-v3.md` |
| The build, task by task, and the acceptance run | `docs/design/v3-implementation-plan.md` (Stage 7) |
| The coordinator's own entry | `docs/coordinator-handoff.md` |
| Hardware facts from the first LTO-6 session | `docs/lto6-session-journal-2026-09-10.md` |
| The forensics record: every contact sweeps and journals verbatim | ADR-0013 and its amendments |
| The install procedure | `scripts/first-run.sh`; [install.md](install.md) |
| What each 1.x run did on home2 | `docs/runs/` |

## Hazards to keep in mind

- **Device numbers move across reboots.** The real drive is
  `/dev/tape/by-id/scsi-HUJ808A5L4-nst`, and the mhvtl drives are `scsi-XYZZY_A*`. Every
  harness and `first-run.sh` refuse to default to a device.
- **The drive belongs to home2.** Lending it to the development VM means attaching
  `contrib/hosts/home2-lto6-hostdev.xml` there. The two hosts share no tape lock, so detach it
  again before any production contact.
- **The rehearsal and the writes run on the production host.** Run them only while no
  production tapectl process runs, and keep the rehearsal on EW7VWMVKF6. Nothing enforces
  that: the scripts' tape lock (`/run/tapectl/tape.lock`) is taken by scripts only, and the
  binary's drive lock lives under each catalog's home. Check `tapectl-op drive status` (it
  names a holder's pid) and stop the drive-poll timer, which opens the sg node daily, for the
  duration. The audit and backup timers never open the drive.
- **A sealed tape is erased in the drive with `tapectl cartridge erase`,** never with a
  degausser, and a Layout 2 tape is erased with its typed label like any other.
- **MAM's "remaining capacity" is not host-writable space.** The drive stops host writes at
  its early-warning point with about 107 GB still "remaining". tapectl plans against the
  generation table times the fill ceiling (`fill_ceiling`, 97% by default), and past it to the
  early warning on a drive that declares `post_warning_bytes`.
- **A bursty host feed costs tape** (1.48 native bytes per data byte measured); a steady one
  does not. Keep the host quiet (`tapectl host check`).
- **The write's confirm is quick by default.** `first-run.sh` step 13 writes with
  `--full-confirm`, whose read-back of every file is the tape's first full verify.
