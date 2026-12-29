# Handoff: tapectl 2.6.0 on home2, and what only you can do

> **Only from the release, and only with the owner.** These steps are for `v2.6.0`: the
> package on its release page, `tapectl_2.6.0_amd64.deb`. On 2026-12-07 the CTO required
> everything tapectl writes to be post-quantum (ADR-0012 items 336 and 337): that is 2.2.0. On
> 2026-12-08 the CTO put the fixes of the review of 2.2.0 ahead of home2 (item 339): that is
> 2.3.0. On 2026-12-09 the CTO put the fixes of the review of 2.3.0 ahead of home2 too (item
> 341): that is 2.4.0. On 2026-12-10 and 2026-12-13 the CTO put item 343's deepenings, #636's
> fix and the review rounds' fixes ahead of home2 as well (items 343, 346 and 347): that is
> 2.5.0, whose RESTORE.sh text changed (items 357 Q78 and 359). On 2026-12-27 the owner put
> 2.6.0 ahead of the rest of home2's fresh start (item 372): a package, a guided setup in the
> program, and standard places. The fresh start on 2.5.0 had stopped that day with the
> program installed and the service user made, before `init`: no home, no escrow identity,
> nothing permanent. It goes on here, with 2.6.0 and a NEW post-quantum escrow paper. 2.6.0
> changes nothing that reaches a tape; it is a minor release because the way a host is
> installed, and where its files live, change (item 372 amends item 201). `v2.1.1`, `v2.2.0`,
> `v2.3.0`, `v2.4.0` and `v2.5.0` are tagged as tested releases that no host holds an archive
> of, and the tag of `v2.6.0` does not start home2's run: the owner does, and is there for it.

Rewritten for tapectl 2.0.0 (Layout Version 3), brought to 2.1.1, 2.2.0, 2.3.0, 2.4.0, 2.5.0
and then 2.6.0, the release the production run is done with (ADR-0012 items 324, 333, 336,
337, 339, 341, 343, 346, 347, 359 and 372). The earlier versions, which carried the
1.x installs and upgrades of home2 (the fresh start on 1.1.0, the in-place upgrades to 1.5.0
and 1.8.0, and the fresh start on 1.8.1), are in git history (`git log -- docs/handoff.md`),
and what each run did is in `docs/runs/`. The file answers one question: **which remaining
work needs a person, and which does not?** What 2.0.0 changes is in
[releases/2.0.0.md](releases/2.0.0.md), what 2.1.0 changes after it in
[releases/2.1.0.md](releases/2.1.0.md), what 2.1.1 changes after that in
[releases/2.1.1.md](releases/2.1.1.md), what 2.2.0 changes after that (post-quantum keys) in
[releases/2.2.0.md](releases/2.2.0.md), what 2.3.0 changes after that (the review's fixes) in
[releases/2.3.0.md](releases/2.3.0.md), what 2.4.0 changes after that (the second review's
fixes) in [releases/2.4.0.md](releases/2.4.0.md), what 2.5.0 changes after that in
[releases/2.5.0.md](releases/2.5.0.md), and what 2.6.0 changes last (how tapectl is
installed, and where its files live) in [releases/2.6.0.md](releases/2.6.0.md); what the
package and each step of the setup make on the host is in [install.md](install.md).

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
(`contrib/hosts/home2.toml`, its answers for the setup); its drive is not on the development
VM. Until the acceptance run below passes, **the cartridges L6-0001 and L6-0002 are test
articles** (items 235 to 238): they hold Layout 2 volumes of `keepsake` written by 1.9.2.
home2 has no archive: its old home was deleted on 2026-12-26, and its fresh start on 2.5.0
stopped before `init` (item 372). **There is no upgrade from 1.x** (item 258): 2.x reaches
home2 by a fresh start (item 244), with 2.6.0 (items 336, 337, 339, 341, 343, 346, 347, 359
and 372), and the order of the acceptance run is item 268. Production is
gated on the whole of the build, the drill and the reads (items 248 and 262); the real-drive
runs are the operator's, and `docs/design/v3-implementation-plan.md` (Stage 7) is the plan
this file carries out on home2.

## The release: 2.6.0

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
RESTORE.sh's text changed with items 357 and 359, so that release is 2.5.0, not 2.4.1 (item 359 Q97).
`v2.5.0` was tagged on 2026-12-26 and home2's fresh start began with it. On 2026-12-27 the
owner stopped that start before `init` and ordered 2.6.0 first (item 372): 2.6.0 carries
2.5.0 with a `.deb` and a tarball on the release page, the guided `tapectl setup --system`
in place of the shell installer, `tapectl rehearse`, and the catalog, the keys, the config
and the logs each in a standard place that a host may change
([releases/2.6.0.md](releases/2.6.0.md)). No on-tape byte, not `RESTORE.sh` and not File 1
changes with it. Steps 2 to 4 are done with `v2.6.0`. `v2.0.0`, `v2.1.0`, `v2.1.1`, `v2.2.0`,
`v2.3.0`, `v2.4.0` and `v2.5.0` stay tagged and released; home2 holds an archive of none of
them.

## Who does what

| | Step | Who |
|---|---|---|
| 1 | Tag `v2.6.0`, on the owner's word, once the whole proof of `docs/design/v2.6-install-plan.md` (section 11) has passed; the release carries the package and the tarball, each with its own `.sha256`, and the static program with its one-line `SHA256SUMS`. (`v2.5.0` was tagged on 2026-12-26 and its fresh start on home2 stopped before `init`, item 372; `v2.4.0` was tagged on 2026-12-10 and is never installed, items 343 and 346; `v2.3.0` was tagged on 2026-12-09 and is never installed, item 341; `v2.2.0` was tagged on 2026-12-08 and is never installed, item 339; `v2.1.1` was tagged on 2026-12-07 and is never installed, item 336; `v2.1.0` on 2026-12-01, item 328; `v2.0.0` on 2026-11-30, item 322) | the coordinator |
| 2 | The fresh start on home2: the package, `tapectl setup --system`, the rehearsal | **you** (sudo, the escrow paper, the cartridges) |
| 3 | Erase L6-0001 with the typed label and write copy 1 at real scale; copy 2 on L6-0002 only once copy 1 has passed part 1 of the drill | **you** |
| 4 | The drill: a second person restores from the paper alone, copy 1 whole, then a part of copy 2, against written pass criteria; record it | **you, and someone who is not you** |
| 5 | The verdict: a pass makes the cartridges production and ends the on-tape authorization (item 268) | the CTO |

Whether the candidate is first proven on home2's real drive, as item 371 Q2 did for
2.5.0, is the owner's to rule before row 1.

## Before you start

- **Work inside tmux, on home2.** Everything comes from the release page: the package carries
  the program and home2's answers file, `/usr/share/tapectl/hosts/home2.toml`.
  No checkout is needed on home2.
- **A new escrow paper.** The old escrow identity is X25519, and 2.2.0 and later write to none
  (item 336): step 5 of the setup mints a NEW post-quantum escrow, because you pass
  `--mint-escrow` (below). `home2.toml` names no escrow key, and an answers file cannot carry
  that consent. Have the paper ready: step 5
  prints the new secret, `AGE-SECRET-KEY-PQ-1…` (77 characters), once, and nothing on the host
  keeps it. Write it by hand, check it against the FINGERPRINT step 5 prints beside it (and the
  cover sheet's, once step 9 has made the kit) without putting it in a file: run
  `/usr/lib/tapectl/age-keygen -y | sha256sum` (the package's age 1.3.2), type the secret
  from the paper without the spaces, press Enter, then Ctrl-D ([Keys and
  recovery](keys-and-recovery.md) says how). Do that in a second tmux window, while step 5
  waits. Never paste the secret, photograph it, or store it on any machine: it is on paper
  only. Then type `written`: step 5 goes no further until you do. Then clear the scrollback of
  both windows (`tmux clear-history`), and close the second. The papers are sealed in two
  failure domains, with the kit (step 9), at the end.
  The new kit is made in `/var/cache/tapectl/heir-kit`, so an older kit in your own home is not
  touched by it. No command replaces an escrow identity later (ADR-0005). The old paper and kits
  stay until the old tapes are erased, and are destroyed at the tidy.
- **age 1.3.** Every key 2.2.0 and later make is post-quantum, which only age 1.3 or later
  reads, and Debian's is older, or missing. The package carries the pinned upstream `age` and
  `age-keygen` v1.3.2 in `/usr/lib/tapectl/`; step 2 checks them, and the rehearsal and the
  Heir Kit (step 9) use those two files. Nothing is downloaded on the host, and an `age` in
  `/usr/local/bin` is neither needed nor used.
- **home2 is Debian 10.** Its dpkg (1.19.8) and systemd (241) can take the
  package. `apt` fetches what it depends on and home2 lacks from the package sources home2
  has; if it cannot find one, that is the thing to put right, and nothing was installed.
- **Nothing is owed to the old tapes.** L6-0001 and L6-0002 can be rewritten whenever (item
  245), and `keepsake`'s originals stay on disk. The cartridges are reused one at a time, so
  while copy 1 is written L6-0002 still holds the Layout 2 copy, and it is erased only once
  another person has restored copy 1 (part 1 of the drill). That copy is read with tapectl 1.9.2
  and the old keys, or, where the old home is gone, with the tape's own `RESTORE.sh` and the old
  escrow paper: keep what is left of them aside until the tidy; tapectl 2.x knows such a tape
  by its label and reads nothing else of it (item 269).
- **Keep the development VM quiet.** It shares home2's CPUs: no builds there while a tape
  write or its read-back runs. Tell the coordinator ahead of each write.

## The fresh start (item 244)

> **Where home2 stands (2026-12-29).** Steps 1 to 6 are done, with an unpublished 2.6.0
> ([the record](runs/2026-12-29-2.6.0-home2-trial.md)): the archive, its keys and the escrow
> paper are the real ones, and stay. Once `v2.6.0` is tagged, do only this, and go on at step 7:
>
> 1. step 5 again, with the released package: `apt install ./tapectl_2.6.0_amd64.deb` puts it
>    over the other, and `tapectl --version` must then say `(v2.6.0, …)`;
> 2. the rehearsal of that program, with EW7VWMVKF6 loaded:
>    `tapectl rehearse --device /dev/tape/by-id/scsi-HUJ808A5L4-nst`;
> 3. the Heir Kit again, with that program in it: the `key escrow-kit` and `setfacl` lines of
>    "Finish", below.

In this order. Never run the setup under `script` or `tee`: when its step 5 mints an escrow
identity, the secret prints there once.

```bash
ssh home2
tmux new -s tapectl
```

1. **Clear what the stopped 2.5.0 start left.** home2 has, of tapectl, this: the
   2.5.0 program in `/usr/local/bin/tapectl`; the pointer `/etc/tapectl/home`, in an
   `/etc/tapectl` that is root's; the sudoers rule `/etc/sudoers.d/tapectl-operator`;
   `/run/tapectl`; and the service user `tapectl` (uid 996), whose home is
   `/srv/archive_meta/tapectl`, on the encrypted volume. It has no unit, no wrapper and no
   archive. The package refuses to install beside the old program, which would be found
   before the new one. So look, then remove that one file:

   ```bash
   pgrep -a -u tapectl                                   # nothing may be running
   ls -d /usr/local/bin/tapectl* /usr/local/lib/tapectl /etc/tmpfiles.d/tapectl.conf
   ls /etc/systemd/system/ | grep '^tapectl-'            # must list nothing
   sudo rm -f /usr/local/bin/tapectl /etc/tmpfiles.d/tapectl.conf
   hash -r
   ```

   The first `ls` lists `/usr/local/bin/tapectl` and says "No such file" of what is not there.
   If it lists a `tapectl-op` or `/usr/local/lib/tapectl`, or the second lists a unit, remove
   them as [install.md](install.md) §10, "A host the old script installed", step 4, does: the
   package refuses beside each of them. A `tapectl-1.9.2` kept in `/usr/local/bin` for the old
   tapes may stay. Leave the pointer, the sudoers rule and `/etc/tapectl` as they are: step 1
   of the setup names each and removes or corrects it after a yes (6, below). The
   service user stays: the package finds it and leaves it as it is, its home too.
2. **Check the host's tar** (items 274, 275). home2's own tar is GNU tar 1.30, below the
   writer's floor of 1.35 built with ACL support, and the package carries no tar. The upstream
   1.35 was built into `/usr/local` on this host, leaving `/bin/tar` alone:

   ```bash
   /usr/local/bin/tar --version | head -1     # tar (GNU tar) 1.35
   ldd /usr/local/bin/tar | grep libacl       # built with ACL support
   ```

   `home2.toml` names `tar = "/usr/local/bin/tar"`; step 2 of the setup proves a real ACL
   through it and step 6 writes it into `[tar] binary`. If it is missing, install the package
   first (5, below) and run its build script, as [install.md](install.md) ("The writer's tar")
   says, before the setup.
3. **Check that no old state is in the way.** home2's old home was deleted on 2026-12-26, and
   the 2.5.0 start made none. The setup makes the archive in the folders `home2.toml` names
   (item 372 keeps everything of tapectl on a shared disk in one folder there): the state in
   `/srv/archive_meta/tapectl`, the logs in `/srv/archive_meta/tapectl-logs`, staging in
   `/srv/acache/tapectl/staging`, the daily backups in `/srv/local_backup/tapectl`. None may
   hold an older catalog, key or backup. The three filesystems must be mounted:

   ```bash
   findmnt /srv/archive_meta; findmnt /srv/acache; findmnt /srv/local_backup     # one line each
   sudo ls -la /srv/archive_meta/tapectl /srv/local_backup/tapectl /var/backups/tapectl
   for d in /srv/local_backup/tapectl /var/backups/tapectl; do
     [ -d "$d" ] && sudo mkdir -p "$d-old" && sudo find "$d" -mindepth 1 -maxdepth 1 -exec mv -t "$d-old" {} +
   done
   sudo find /srv/acache/tapectl-staging -mindepth 1 -delete   # the old staging folder, no longer used
   ```

   A folder that is not there is fine: `ls` and `find` say so. What the setup uses must be the
   service user's alone. It refuses another owner or mode and never changes it for you, so look
   now:

   ```bash
   sudo stat -c '%U:%G %a %n' /srv/archive_meta/tapectl /srv/local_backup/tapectl
   ```

   Each line that is printed must begin `tapectl:tapectl 700`. For one that does not:

   ```bash
   sudo chown tapectl:tapectl /srv/archive_meta/tapectl
   sudo chmod 0700 /srv/archive_meta/tapectl
   ```

   What is left of an older home in `/srv/archive_meta/tapectl` (a `tapectl.db`, a `keys/`
   folder, a `config.toml`, or a `.tapectl` that holds them) is moved aside, not
   deleted, until the new copies read back in full:
   `sudo mv /srv/archive_meta/tapectl/NAME /srv/archive_meta/tapectl-old-NAME`. The move is required: a 1.x catalog is
   refused by name, and a state folder that holds keys and no catalog is refused as a lost
   catalog.
4. **Delete the keepsake dotfiles,** so that `collection sync` mints new unit identities. A
   `[policy]` table in one is a setting made by hand (`collection sync` writes none); note
   it before deleting, because the key it sets may be gone (`allow_spanning` is). A count of 0
   says it is done already:

   ```bash
   D=/srv/keepsake/original-data
   sudo find "$D" -name .tapectl-unit.toml | wc -l
   sudo find "$D" -name .tapectl-unit.toml -exec grep -l '^\[policy' {} +
   sudo find "$D" -name .tapectl-unit.toml -delete
   ```

5. **Install the package.** Download it and its `.sha256`, check it, and install
   it ([install.md](install.md) §2 says what installing does: no question, no tape, no timer
   enabled):

   ```bash
   U=https://github.com/mikmorg/tapectl/releases/download/v2.6.0
   curl -fLO "$U/tapectl_2.6.0_amd64.deb"
   curl -fLO "$U/tapectl_2.6.0_amd64.deb.sha256"
   sha256sum -c tapectl_2.6.0_amd64.deb.sha256  # tapectl_2.6.0_amd64.deb: OK
   sudo apt install ./tapectl_2.6.0_amd64.deb
   type tapectl                                 # tapectl is /usr/bin/tapectl
   tapectl --version                            # tapectl 2.6.0 (v2.6.0, <date>)
   ```

   If the install stops with "an install made without this package is still on this host", it
   lists the files it found, and nothing was installed: remove them as in 1, and install again.
   On home2 its scripts make the group `tapectl-ops` if it is missing, make empty
   `/var/lib/tapectl`, `/var/log/tapectl` and `/var/cache/tapectl`, and leave the account, its
   home and `/etc/tapectl` as they are.

   The program is the release's static build, the one CI proved to run without AVX (ADR-0012
   item 339): no compiler and no build on home2. The install ends with
   `next: tapectl setup --system`.
6. **Set the host up.** As yourself, never as root, with the paper ready:

   ```bash
   tapectl setup --system --answers /usr/share/tapectl/hosts/home2.toml --mint-escrow
   ```

   To see first what it would do, run the same line with `--dry-run` at its end: it changes
   nothing. sudo asks for your password.

   It shows each root command before it runs it, and asks. Enter takes the answer in capitals.
   What its thirteen steps do on home2, and what to type ([install.md](install.md) §3 has each
   in full):

   - **step 1** first deals with what the older installs left, each by itself. It shows the
     `chown` and `chmod` that give the root-owned `/etc/tapectl` to the service user: Enter.
     It says that the folder the pointer `/etc/tapectl/home` names is not there (that home was
     deleted on 2026-12-26), and offers to remove the pointer: type `y`, Enter is **no** here.
     If it says instead that the pointer names a folder with an archive in it, stop: something
     was left in the state folder, and 3 above moves it aside. Then it asks "Let them?":
     whether the operators may run tapectl as the service user without a password. `home2.toml`
     does not answer that one, and Enter is **no**: type `y`, because the verify that follows a
     days-long write must not wait at a password prompt. "Do this, as root?" then adds your login to `tapectl-ops` and installs
     `/etc/sudoers.d/tapectl-ops`: Enter. Last it offers to remove the older, wider rule
     `/etc/sudoers.d/tapectl-operator`: `y`;
   - **step 2** checks the tar against the floor and proves an ACL through it, checks the
     package's `age`, and names any missing program with the `apt-get install` line for it;
   - **step 3** takes the four folders from the answers file, shows every line, and asks "Do all
     this?": Enter. It makes what is missing (`/srv/acache/tapectl` is root's, the folders in it
     the service user's), and puts the traverse-only ACLs on `/srv/archive_meta`,
     `/srv/acache` and `/srv/local_backup` where the service user cannot pass, with one for
     `tapectl-ops` on `/srv/archive_meta`, for the logs. It writes
     `[paths]`, `[staging] directory` and `[ops] group` into `/etc/tapectl/config.toml`, the
     units' drop-ins and `/etc/default/tapectl`. A folder it refuses for its owner or mode is
     corrected with the lines it prints;
   - **step 4** registers the drive, `/dev/tape/by-id/scsi-HUJ808A5L4-nst`, with
     `post_warning_bytes = 99008M` from the answers file;
   - **step 5** runs `init`: the new operator key, and the new post-quantum escrow. Write its
     secret on the paper now and check it, as above; the step goes no further until you type
     `written`. If the session dies before that, run the setup again: it asks once more. If the
     secret was not written down by then, answer nothing else: the step stops after five
     tries and prints the one command that moves this new, empty archive aside, so that the
     setup can make another. Run that command, and the setup again;
   - **step 6** writes `[tar] binary`, `[staging] jobs`, the verify interval, the contender
     list, the priority of the tape commands and the rehearsal's folder;
   - **step 7** creates the answers file's locations, `home2-rack` and `offsite`, and writes
     them to `[defaults] copies_at`, one copy at each;
   - **step 8** mints new keys for `parents` and `family`. `home2.toml` names no collection
     (ADR-0012 item 204), so it registers none: "Register keepsake", below, does;
   - **step 9** generates the Heir Kit in `/var/cache/tapectl/heir-kit`, with a copy of the
     installed program, which is static, and the package's `age` and `age-keygen` v1.3.2 (and
     `age-LICENSE`), and asks whether `tapectl-ops` may read it: Enter;
   - **step 10** enables the three timers; **step 11** runs `config check`, `db fsck` and
     `status`;
   - **step 12** asks "Is a test cartridge loaded, and may it be erased now?". Load the test
     cartridge EW7VWMVKF6 first, then type `y`, and its serial when it is asked for. It runs
     `tapectl rehearse`, which stops the drive-poll timer for its
     length, checks the serial you typed against the cartridge's chip, refuses a cartridge
     the archive has used, and records a green run in the state folder. Its throwaway homes go
     to `/srv/acache/tapectl/rehearsal`, which `home2.toml` names (`rehearse-work`). Take the
     cartridge out when it is done: `tapectl-op drive eject`;
   - **step 13** prints the first tape's commands. They are the ones below.

   A step that stops says why. Run the same command again: a step that is done is skipped, and
   once the escrow exists `--mint-escrow` mints no second one.
   The host remembers its answers file (the path goes into `/etc/default/tapectl`), and a
   later run of the setup without `--answers` is refused and names it. To run the rehearsal
   later, or again (it uses the work folder the setup recorded):

   ```bash
   tapectl rehearse --device /dev/tape/by-id/scsi-HUJ808A5L4-nst
   ```

   Until this build has a green rehearsal on home2, `tapectl-op status` says so (`audit` does
   not); nothing else stops a write. **Do not write a tape before it is green.** Then end
   tmux (`exit` in each of its windows: a running one keeps your old groups), log out and in
   again (your new group: `id -nG` lists `tapectl-ops`), start tmux again, and look:

   ```bash
   tapectl-op status                        # no rehearsal owed, no escrow secret unconfirmed
   tapectl-op config check                  # home: /srv/archive_meta/tapectl, placed by the config; its logs
   tapectl-op tenant list                   # the operator, parents, family
   tapectl-op location list                 # home2-rack and offsite
   tapectl-op config get post_warning_bytes # "99008M"
   tapectl status                           # as a member of tapectl-ops, without sudo
   sudo ls /etc/tapectl/home /etc/sudoers.d/tapectl-operator   # both gone, after your two `y`s in step 1
   ```

7. **Register keepsake.** The setup made the tenants and not the collection, and a
   `collection run` writes only registered units:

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
8. **Turn on the pings.** A scheduled job that fails tells nobody unless its ping is set: the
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

   They are drop-ins of your own, which the package, an upgrade and a second run of the setup
   leave alone; the URLs are kept out of `home2.toml`, which is in git. Check that each fired
   once, with no other tapectl command running and the test cartridge out of the drive.

   ```bash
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

The first production tape is not the setup's: it is written as every later one is, by
`collection run`, through `tapectl-op` (the setup's step 13 prints the same commands). Each
cartridge is erased with `cartridge erase` and its typed label, then written. They are
written one at a time, inside tmux, with the drive-poll timer stopped, and L6-0002, which
holds the old copy, is erased only once another person has restored the new one (the owner's
ruling of 2026-12-25).

1. **Copy 1.** With the test cartridge out, load L6-0001. Look at how the units pack, then
   erase the old volume and write:

   ```bash
   tapectl-op status                         # this build's rehearsal is green; nothing interrupted
   tapectl-op collection plan                # keepsake's units, packed into tapes
   sudo systemctl stop tapectl-drive-poll.timer
   tapectl-op cartridge erase                # names the Layout 2 volume: type L6-0001
   tapectl-op collection run keepsake --label L6-0001 --init --full-confirm --move-to home2-rack
   sudo systemctl start tapectl-drive-poll.timer
   ```

   `cartridge erase` identifies the tape first, read-only. It is a volume this catalog does
   not hold, a tapectl volume of Layout 2 labelled `L6-0001`, of which tapectl 2.x reads
   nothing else (item 269), and it asks for that label: type
   `L6-0001`. The erase registers the cartridge by its chip serial and the `volume init`
   after it (the run's `--init`) gives it the volume's label as its barcode. Without the erase
   the init refuses the tape and names it (`this is a
   tapectl volume of Layout 2, label "L6-0001"; read it with the tapectl that wrote it, or with
   the RESTORE.sh in its own file 2`).

   `collection run` snapshots every keepsake unit and stages them (two at a time), checks that
   the host is quiet, as every write does, and asks before it goes on when it is not. The
   write ends with `sealed and
   confirmed: …; full readback passed` and moves the tape to `home2-rack`. Every unit stays
   staged: one copy is short of the copy floor of two. The run's last lines name the next
   copy's command.

   If it stops, `tapectl-op volume info L6-0001` says where: an interrupted write is resumed
   on the same cartridge with `tapectl-op volume resume L6-0001`, which keeps the full readback
   and the shelf (item 215); [install.md](install.md) §3, "The first tape is not the setup's",
   has the other cases.

   **Every unit continues on the next cartridge at the drive's early warning** (item 288).
   `keepsake` held 1.20 TiB per cartridge under 1.9.2, well inside an LTO-6, so this write is
   expected to end full. If the drive's early warning ends it anyway, the unit it ends is a
   range on this tape and its tail is written first on the next. That is not a failure: the
   seal says where the tape ended, and `tapectl-op stage list --owing` shows what is owed.
   **Now part 1 of the drill, on this tape** ([below](#the-drill-step-4-of-the-plan-548)). Make the
   envelope first (3, "Finish", says how); its sheet lists one tape until copy 2 is written.
   If part 1 fails, stop here: L6-0002 is untouched.
2. **Copy 2.** Eject L6-0001 (`tapectl-op drive eject`), load L6-0002, tell the coordinator
   first, and write the same staged units to it:

   ```bash
   sudo systemctl stop tapectl-drive-poll.timer
   tapectl-op cartridge erase                # type L6-0002
   tapectl-op volume write L6-0002 --init --full-confirm --move-to offsite
   sudo systemctl start tapectl-drive-poll.timer
   ```

   A `collection run` writes one copy; each further copy of what it staged is a `volume write`
   on the next cartridge. If `cartridge erase` instead
   names a sealed volume of THIS catalog and refuses, L6-0001 is still in the drive: nothing
   is erased, so eject it, load L6-0002 and run the commands again. This write completes the
   copy policy, so it releases each unit's staging.
   The catalog says `offsite` from here on, and `audit` believes it, but the tape is in your
   hand: keep it for the drill, which reads it, and carry it there after ("The verdict", below).
3. **Finish.** After each of the two writes, start the backup and write the Heir Kit again,
   so that its catalog lists the new tape (nothing does that for you, and
   `tapectl-op audit` names a kit older than the last sealed tape):

   ```bash
   tapectl-op audit                          # keepsake: 2 copies, 2 places (and drill_age, until step 4)
   tapectl-op cartridge list                 # L6-0001 and L6-0002, each with its chip serial
   sudo systemctl start tapectl-backup.service
   tapectl-op key escrow-kit /var/cache/tapectl/heir-kit --age-dir /usr/lib/tapectl
   sudo runuser -u tapectl -- setfacl -R -m g:tapectl-ops:rX /var/cache/tapectl/heir-kit
   ```

   The first command closes the folder to all but the service user each time; the last one lets
   you, as a member of `tapectl-ops`, read it again.

   The kit holds a copy of the installed program, `tapectl-2.6.0`, and the static `age` and
   `age-keygen` v1.3.2 the tapes need. From 2.6.0 the installed program **is** the release's
   static build: it needs no library of the host it runs on, and it has opened this catalog
   on home2 at every step above, which is the proof a kit's program is asked for (ADR-0012
   item 339; the release builds up to 2.2.0 died on a CPU without AVX, home2's Westmere
   included). So no second build is added to the kit with `--static-binary`.

   Print the new
   `/var/cache/tapectl/heir-kit/COVER.txt` and replace the one in each envelope, with the new
   `catalog.db.age`, the
   kit's `RESTORE.sh`, `age`, `age-keygen` and the program on the media; the handwritten
   secret stays. For the next rebuild, keep the new escrow's public half, which needs no
   secret typed again: `tapectl-op key export OPERATOR-escrow > escrow.pub` (OPERATOR is the
   answers file's operator name; `tapectl-op key list` shows the alias), check `sha256sum
   escrow.pub` against the sheet's FINGERPRINT, and keep the file: a rebuild gives it to the
   setup with `--escrow-public-key /path/to/escrow.pub`.

   **Copy the private keys off home2.** The daily backup leaves them out and the kit holds
   none, so with the host gone the paper alone opens the tapes. Write them to an ext4 or xfs
   medium, mounted by root at `/media/usb`, with the configuration beside them, and keep it as
   safe as the paper; again, under another name, after each `key rotate` or `tenant add`:

   ```bash
   sudo install -d -m 0700 -o tapectl -g tapectl /media/usb/tapectl
   tapectl-op db backup /media/usb/tapectl/tapectl.db --include-keys   # and the keys in tapectl.keys/ beside it
   sudo cp /etc/tapectl/config.toml /media/usb/tapectl/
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
  T="$KIT/tapectl-2.6.0"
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

- delete what is left of the old state (the old home itself was deleted on 2026-12-26):
  `sudo rm -rf /srv/local_backup/tapectl-old /var/backups/tapectl-old`, the emptied
  `/srv/acache/tapectl-staging`, and whatever the fresh start's step 3 moved aside;
- delete the rollback binaries of 1.x that no catalog survives for;
- give `parents` and `family` their new key files, since the old ones open only the erased
  tapes;
- destroy the old X25519 escrow paper and the old kits: they open only the erased tapes.

Send the coordinator the setup's log, `/var/log/tapectl/setup.log` (it never
holds the escrow secret), and the session's output (the terminal's own record of the setup's
step 5 excepted) for the run record.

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
  deepenings, #636's fix and the review loop's fixes come first as well), 359 (Q97: that
  release is 2.5.0, not 2.4.1), and 372 (2.6.0 comes before the rest of the fresh start: the
  package and `tapectl setup --system` are the one entry point, the shell installer and its
  profiles are retired, and nothing that reaches a tape changes).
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
| What 2.5.0 changes after that (the deepenings and the review loop's fixes) | [releases/2.5.0.md](releases/2.5.0.md) |
| What 2.6.0 changes last (the package, the guided setup, the standard places; the production release) | [releases/2.6.0.md](releases/2.6.0.md) |
| The format, byte by byte | `docs/design/volume-format-v3.md` |
| The build, task by task, and the acceptance run | `docs/design/v3-implementation-plan.md` (Stage 7) |
| The coordinator's own entry | `docs/coordinator-handoff.md` |
| Hardware facts from the first LTO-6 session | `docs/lto6-session-journal-2026-09-10.md` |
| The forensics record: every contact sweeps and journals verbatim | ADR-0013 and its amendments |
| The install procedure | [install.md](install.md); its design, `docs/design/v2.6-install-plan.md` |
| home2's answers for the setup | `/usr/share/tapectl/hosts/home2.toml` on the host; `contrib/hosts/home2.toml` in the repository |
| What each 1.x run did on home2 | `docs/runs/` |

## Hazards to keep in mind

- **Device numbers move across reboots.** The real drive is
  `/dev/tape/by-id/scsi-HUJ808A5L4-nst`, and the mhvtl drives are `scsi-XYZZY_A*`. Every
  harness refuses to default to a device, `tapectl rehearse` takes none without `--device`,
  and the setup's step 4 finds the drive by its serial and never offers an mhvtl one.
- **The drive belongs to home2.** Lending it to the development VM means attaching
  `contrib/hosts/home2-lto6-hostdev.xml` there. The two hosts share no tape lock, so detach it
  again before any production contact.
- **The rehearsal and the writes run on the production host.** Run them only while no
  production tapectl process runs, and keep the rehearsal on EW7VWMVKF6. `tapectl rehearse`
  stops the drive-poll timer for its length and refuses a cartridge the production archive
  has used; nothing else keeps a production command off the drive while it runs: the rehearsal's
  tape lock (`/run/tapectl/tape.lock`) is taken by the rehearsal only, and the program's drive
  lock lives in each archive's state folder, the rehearsal's throwaway homes having their own.
  Check `tapectl-op drive status` (it names a holder's pid) before a write, and stop the
  drive-poll timer, which opens the sg node daily, for the write's length. The audit and
  backup timers never open the drive.
- **A sealed tape is erased in the drive with `tapectl cartridge erase`,** never with a
  degausser, and a Layout 2 tape is erased with its typed label like any other.
- **MAM's "remaining capacity" is not host-writable space.** The drive stops host writes at
  its early-warning point with about 107 GB still "remaining". tapectl plans against the
  generation table times the fill ceiling (`fill_ceiling`, 97% by default), and past it to the
  early warning on a drive that declares `post_warning_bytes`.
- **A bursty host feed costs tape** (1.48 native bytes per data byte measured); a steady one
  does not. Keep the host quiet (`tapectl host check`).
- **The write's confirm is quick by default.** The two writes above are given
  `--full-confirm`, whose read-back of every file is the tape's first full verify.
