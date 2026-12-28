# Quick start: one drive, your own Linux box

For someone with **one LTO tape drive** on a Linux machine who wants their folders on
tape, encrypted, in two copies, in two places. tapectl runs as your own account: no
service user, and nothing runs as root except the few lines `tapectl setup` prints
for you at the end.

tapectl 2.0 starts from nothing: it writes tapes of Layout Version 3 and opens no
catalog or tape of tapectl 1.x (a 1.x catalog is refused by name, and a 1.x tape is read
with tapectl 1.9.2 or the `RESTORE.sh` on the tape itself). Run `tapectl setup` on a
machine, or a home, that has never had one.

A host run by a dedicated service user (the layout home2 uses) is installed from the
release's package and set up with `tapectl setup --system` instead: see
[Installing tapectl](install.md).

## 1. Install

Each release carries a static build for Linux on x86_64,
`tapectl-<X.Y.Z>-x86_64-linux-musl`, beside a `SHA256SUMS` file, on the
[releases page](https://github.com/mikmorg/tapectl/releases/latest). It needs no
library from your machine. Download both into one directory, check it, and put it
on your `PATH` as `tapectl` (here `~/.local/bin`):

```bash
sha256sum -c SHA256SUMS
install -m 0755 tapectl-*-x86_64-linux-musl ~/.local/bin/tapectl
```

`sha256sum` should say `OK` for the one file. Then `tapectl --version` names the release.

Not on x86_64, or no release binary? Build it (Rust from <https://rustup.rs>):

```bash
cargo install --locked --git https://github.com/mikmorg/tapectl
```

tapectl also needs GNU tar 1.35 or later built with ACL support (the writer's floor),
`sg3-utils` and, for reading a tape back without tapectl, `age` and `mt-st`. Debian 13 and
Ubuntu 24.04 and later ship a tar at the floor; Debian 12 and Ubuntu 22.04 ship GNU tar
1.34, which is below it, so read the next part before step 2. `tapectl setup` checks the
tar first and, if it is below the floor, stops before it makes a home, a key or a file.
It checks `sg3-utils`, `age` and `mt-st` later and prints the install line for what is
missing.

`age` must be 1.3 or later: every key tapectl 2.2.0 makes is post-quantum, and an older
age cannot read one. Setup checks the version and names an older age, and the `age`
package of Debian 13 and Ubuntu 26.04 is 1.2.1, too old. Take age v1.3.2 from its
release (<https://github.com/FiloSottile/age/releases>; a static `age` and `age-keygen`
that need no installation) and put them first on PATH, in `/usr/local/bin` say; the Heir
Kit in step 3 copies that build and no other.

### Get a tar that meets the floor

On Debian 12 or Ubuntu 22.04 (or any host whose `tar --version` says 1.34 or older), build
GNU tar 1.35 from the upstream release into `/usr/local`, which leaves the system's tar
alone. The build needs the ACL headers: without `libacl1-dev` a plain `./configure` quietly
builds a tar with no ACL support, and so does one with the `--with-` switches below (they are
tar's defaults: a missing header only turns the support off, `configure` still succeeds). The
`ldd` line after the install is the check.

```bash
sudo apt install build-essential libacl1-dev libattr1-dev xz-utils acl curl
curl -fsSLO https://ftp.gnu.org/gnu/tar/tar-1.35.tar.xz
echo "4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16  tar-1.35.tar.xz" | sha256sum -c -
tar -xf tar-1.35.tar.xz && cd tar-1.35
./configure --prefix=/usr/local --with-posix-acls --with-xattrs --with-selinux=no
make -j"$(nproc)" && sudo make install
/usr/local/bin/tar --version
ldd /usr/local/bin/tar | grep libacl
```

The `--version` line should say `tar (GNU tar) 1.35`, and the `ldd` line should print a
`libacl` line; if it prints nothing the tar has no ACL support, so install `libacl1-dev` and
build again. Run `tapectl setup` from a shell where
`/usr/local/bin` comes before `/usr/bin` in `PATH` (it does on a stock Debian or Ubuntu;
`echo "$PATH"` shows it), or point tapectl at the new tar once it has a home:

```bash
tapectl config set tar.binary /usr/local/bin/tar
```

The proof is tapectl's own: `tapectl setup` goes past its first check, and step 8's
`tapectl config check` prints `tar: ... (meets the writer's floor ...)`. The longer recipe,
with how to check by hand that an ACL is written by number, is in
[install.md](install.md#the-writers-tar).

## 2. Run `tapectl setup`

```bash
tapectl setup
```

It asks one question at a time; Enter takes the answer in brackets. Each step says
what it is about to do, then what it did. In order: where the catalog lives
(`~/.tapectl`); a staging directory, on a big disk that is not the one your data is
on; the drive, found under `/dev/tape/by-id/` (only its identity is read; the tape is
never opened); your keys and the **escrow identity**, whose secret is shown once for
you to copy onto paper, and setup waits there until you type the word `written`; two
places to keep cartridges;
your first collection, a folder whose subfolders become the units; a daily
catalog-backup timer and a weekly audit timer; a check of the config.

A run of setup on a machine where mhvtl's virtual library stands in for a real drive,
trimmed (`~` is the account's home; `…` marks lines cut; the answers typed are shown
after each question, and Enter alone took the default):

```text
tapectl setup: each step says what it is about to do, then what it did.
Enter takes the answer in [brackets]. Ctrl-C between steps is safe: run setup again to finish.

1. Home: where the catalog, config and keys live
  the home will be ~/.tapectl (~/.tapectl, the default: nothing named another home)
  (to put it elsewhere, stop here and run `tapectl --home DIR setup`)
  Make the home there? [Y/n]:
  made ~/.tapectl: config.toml, the catalog tapectl.db, keys/

2. Staging: where archives wait between staging and the tape
  staged slices are the encrypted archives waiting for the tape; give them a big disk that is not the one your data is on
  Staging directory [~/.tapectl/staging]: /srv/staging
  /srv/staging does not exist. Create it? [Y/n]:
  made /srv/staging
  /srv/staging is writable, 50.4 GiB free
set staging.directory = "/srv/staging" (was "~/.tapectl/staging") in ~/.tapectl/config.toml

3. Drive: the tape drive tapectl writes with
  found 4 drives:
    1) /dev/tape/by-id/scsi-XYZZY_A1-nst → /dev/nst0: IBM ULT3580-TD8, LTO-8
    2) /dev/tape/by-id/scsi-XYZZY_A2-nst → /dev/nst1: IBM ULT3580-TD8, LTO-8
    3) /dev/tape/by-id/scsi-XYZZY_A3-nst → /dev/nst2: IBM ULT3580-TD6, LTO-6
    4) /dev/tape/by-id/scsi-XYZZY_A4-nst → /dev/nst3: IBM ULT3580-TD6, LTO-6
  Which drive (its number or its path): 1
  generation LTO-8, read from the drive attached at /dev/tape/by-id/scsi-XYZZY_A1-nst (model IBM ULT3580-TD8)
  adding drive "lto8" (LTO-8) at /dev/tape/by-id/scsi-XYZZY_A1-nst
drive "lto8" added to ~/.tapectl/config.toml (LTO-8, tape=/dev/tape/by-id/scsi-XYZZY_A1-nst, sg=/dev/sg2 (derived from device_tape))
verify it with: tapectl config check

4. Keys: the operator's keys and the escrow identity
  The operator's name [alice]:
  made the operator "alice", with a primary and a backup key pair in ~/.tapectl/keys
  the escrow identity is the one key that reads every tape if everything else is lost. Minting one shows its secret once, to copy onto paper by hand: have paper and a pen ready before you say yes. Or adopt the public key of one you already hold
  Paper ready? Mint a new escrow identity now (its secret is shown once) [y/N]: y

================================================================================
  ESCROW IDENTITY GENERATED -- THIS SECRET IS SHOWN EXACTLY ONCE, RIGHT NOW
================================================================================

  tapectl does NOT store this secret anywhere: not in the database, not in
  a config file, not in any file on this machine. Close this terminal without
  transcribing it and it is gone forever -- the escrow recipient becomes
  useless for every future encryption it was meant to protect.

  Per ADR-0005: copy the secret below onto paper NOW. Store that paper in at
  least two independent physical locations. Verify the transcription
  character-by-character before doing anything else.

  SECRET -- transcribe it, one character a cell, as the Heir Kit's box has it:

    AGE-SECRET-KEY-PQ-1 X X X X X X X X X X X X X X X X X X X X
                        X X X X X X X X X X X X X X X X X X X X
                        X X X X X X X X X X X X X X X X X X

  FINGERPRINT of its public key (the Heir Kit prints the same):

    <64 hexadecimal digits>

  Check the paper copy without putting it in a file: run (age 1.3 or later)

    age-keygen -y | sha256sum

  type the secret from the paper, without the spaces, press Enter, then
  Ctrl-D. It must print this FINGERPRINT.

================================================================================

  escrow:   age1pq1r6mm0yx9…
            FINGERPRINT <64 hexadecimal digits>
            (the SECRET was printed above, once: copy it onto paper now, check it with `age-keygen -y | sha256sum`, typing the secret without the spaces, then Enter and Ctrl-D, and keep it in two places; ADR-0005)
  Is the escrow secret on paper, and the paper read back against the screen? (type: written): written
  Now clear the secret from this terminal and its scrollback (in tmux: tmux clear-history).

5. Locations: the places cartridges are kept
  two places, so one copy survives what happens to the other (a fire, a flood, a burglary)
  The first place [home]:
  The second place, away from the first [offsite]:
location "home" added (id=1, kind=shelf)
location "offsite" added (id=2, kind=shelf)
set defaults.copies_at.home = 1 (was unset) in ~/.tapectl/config.toml
set defaults.copies_at.offsite = 1 (was unset) in ~/.tapectl/config.toml
  set [defaults] copies_at = { home = 1, offsite = 1 }: audit now names a unit with no copy at either place

6. First collection: a folder whose subfolders are the units
  a collection is a folder whose subfolders are the units, one folder, one unit: /media/photos with 2019-italy/ and 2020-garden/ in it makes two units
  The collection's folder, e.g. /media/photos: /media/photos
  The collection's name [photos]:
  The tenant its units belong to [alice]:
added collection "photos" (root /media/photos, tenant alice, a unit per folder 1 level below the root) to ~/.tapectl/config.toml
its sync, as `tapectl collection sync` would run it now:
collection "photos" (dry run): would create 2; 0 refused · 0 moved, 0 reactivated, 0 missing · 2 pending (2 never archived)
  Register these units now? [Y/n]:
collection "photos": 2 created; 0 refused · 0 moved, 0 reactivated, 0 missing · 2 pending (2 never archived)

7. Backups and audit: user timers
  a daily copy of the catalog to another disk, and a weekly `tapectl audit`, as systemd user timers that run as alice
  Directory for the catalog backups, best on another disk [~/tapectl-backups]: /mnt/usb/tapectl-backups
  …
  wrote ~/.config/systemd/user/tapectl-backup.service
  wrote ~/.config/systemd/user/tapectl-backup.timer
  wrote ~/.config/systemd/user/tapectl-audit.service
  wrote ~/.config/systemd/user/tapectl-audit.timer
  turn them on (setup writes the files only):
    systemctl --user daemon-reload && systemctl --user enable --now tapectl-backup.timer tapectl-audit.timer

8. Check: `tapectl config check`
config: valid
home: ~/.tapectl (~/.tapectl, the default: nothing named another home)
layout: one folder (mode 0700)
tar: tar (GNU tar) 1.35 at '/usr/bin/tar' (meets the writer's floor, GNU tar 1.35 with ACL support)
staging: '/srv/staging' exists and is writable
…
  config check: ok

9. What needs root
  setup never runs sudo; copy these and run them yourself:

    sudo loginctl enable-linger alice

  loginctl: so the timers run while you are logged out

10. Next: the first two copies
  see how the units pack into tapes:
    tapectl collection plan
  copy 1: load a blank cartridge, then
    tapectl collection run photos --label L8-0001 --init --full-confirm --move-to home
  copy 2: load the next blank cartridge, then
    tapectl volume write L8-0002 --init --full-confirm --move-to offsite
  where things stand, and the next command, at any time:
    tapectl status
  …
```

Every question has a flag (`tapectl setup --help` lists them). `--yes` takes every
default and refuses only a question that has none, naming its flag; `--dry-run` says
what each step would do and changes nothing. The escrow identity is permanent, so
`--yes` never mints one unasked: pass `--mint-escrow` to mint it, or
`--escrow-public-key` to adopt the public key of one you already hold, a post-quantum
`age1pq1…` key or a `.pub` file holding one (without either, setup refuses at step 4
and mints nothing; an X25519 key, `age1…` without `pq1`, is refused by name):

```bash
tapectl setup --yes --staging /srv/staging --collection-root /media/photos --mint-escrow
```

Setup is safe to run again. A step already done is skipped, so a run you stopped is
finished by the next one, and a run on a finished home changes nothing and says so. If
step 7's timers were written and never turned on, it says that too, with the command.

A home put elsewhere with `tapectl --home DIR setup` is not the one a bare `tapectl`
finds, so every later command needs it named too. Setup prints step 10's commands with
`--home DIR` then, and `tapectl --home DIR status` prints its `next:` commands the same
way. To leave the flag off, `export TAPECTL_HOME=DIR` in your shell's profile. (The
timers setup installs name the home themselves.)

## 3. The escrow secret

The escrow secret is the one key that reads every tape if this machine, its catalog
and your own keys are all lost. Setup mints it as `tapectl init` does, post-quantum
like every key tapectl 2.2.0 makes (`AGE-SECRET-KEY-PQ-1…`, 77 characters): it prints the
secret **once**, in the box above (on the terminal's error stream, under `--yes --mint-escrow`
too), and stores it nowhere, not in the catalog and not in any file. Copy it onto
paper before you go on, check the copy character by character, and keep the paper in
two places, as [Keys and recovery](keys-and-recovery.md#the-escrow-recipient) says.
Do not run setup under `script` or `tee`, which would write the secret into a file,
and clear a `tmux` or `screen` scrollback once the paper is checked
([the escrow recipient](keys-and-recovery.md#the-escrow-recipient) says how).

**Setup waits for the paper (2.6.0).** After the box it asks "Is the escrow secret on
paper, and the paper read back against the screen?" and goes no further until you type
the word `written`: copy the secret, check the copy, and only then type it. It mints no
secret while its error output goes to a file or a pipe. Under `--yes` nobody is asked and
nothing waits, so copy the secret at once. Before it
shows the secret, setup leaves a mark in the home, `escrow-not-confirmed`, and removes
it when you have typed the word. If the run ended in between (a closed terminal, a
Ctrl-C), the next `tapectl setup` asks again before it does anything else, and
`tapectl status` says `escrow: no one has said that its secret is on paper: tapectl setup
asks`.

**If the secret was never written down**, nothing can show it again. No tape has been
written yet, so start over. Answer the question with anything else: after five tries setup
stops and prints one command that moves the catalog, the keys and the mark into a folder
`set-aside-<time>` inside the home. It deletes nothing. Run it, then delete the
`.tapectl-unit.toml` file that setup's sync wrote in each unit folder of your collection,
if it got that far
(each names the old home's tenant, and `collection sync` refuses a unit whose file names
a tenant the new home does not have), and run `tapectl setup` again. On a home whose secret
you already confirmed, move `tapectl.db*` and `keys/` aside the same way.

Then write the Heir Kit, the papers that let someone else find and read your tapes,
and keep it with the secret. It carries age v1.3.2, which the tapes need: the kit
copies it from your PATH and refuses any other build, so have that release's `age`
and `age-keygen` first on PATH, or pass `--age-dir DIR` (or `--without-age`):

```bash
tapectl key escrow-kit ~/heir-kit
```

Neither the kit nor the daily backup timer holds your own private keys. Copy them
off this machine once now, and again after each `key rotate` or `tenant add`, to a
medium you keep as safe as the escrow paper:

```bash
tapectl db backup /media/usb/tapectl.db --include-keys
```

Without that copy, losing this machine leaves only the escrow secret, and every
tenant's key must be rotated.
[Keys and recovery](keys-and-recovery.md#the-escrow-recipient) explains every key
and what losing each one costs.

## 4. The root block

Setup never runs `sudo`. It prints only the lines that apply to your machine. The
account above was already in the drive's group and had every tool, so it got one
line; a fresh machine gets up to four:

```text
    sudo usermod -aG tape alice
    sudo apt install sg3-utils mt-st
    curl -fsSLO https://github.com/FiloSottile/age/releases/download/v1.3.2/age-v1.3.2-linux-amd64.tar.gz && echo 'cbe24006683f8eb669266162894b9a522a1af52f2665fbc63a4bb032ed26ac10  age-v1.3.2-linux-amd64.tar.gz' | sha256sum -c - && tar -xzf age-v1.3.2-linux-amd64.tar.gz && sudo install -m 0755 age/age age/age-keygen /usr/local/bin/
    sudo loginctl enable-linger alice
```

`usermod` puts your account in the drive's group (log out and back in after it);
`apt install` names the Debian/Ubuntu packages of the missing tools (another distro
has its own names); the age line appears when `age` or `age-keygen` is missing or older
than 1.3: it fetches the release `key escrow-kit` carries, age v1.3.2, checks the
tarball's sha256 and installs both programs into `/usr/local/bin` (the distribution's
`age` package, 1.2.1 on Debian 13 and Ubuntu 26.04, is too old for 2.2.0's keys);
`enable-linger` keeps the timers running while you are logged out. Run them, then turn the timers on with the `systemctl --user` line from step 7.

## 5. The first two copies

Load a blank cartridge and write copy 1. `--init` labels the cartridge, the
collection's units are staged and written, `--full-confirm` reads the whole tape back,
and `--move-to` records the shelf:

```bash
tapectl collection plan
tapectl collection run photos --label L8-0001 --init --full-confirm --move-to home
```

Then load the next blank cartridge and write copy 2 from the same staged slices, for
the other place:

```bash
tapectl volume write L8-0002 --init --full-confirm --move-to offsite
```

Put the stickers `L8-0001` and `L8-0002` on the cartridges, and take the second one
to its place. `tapectl status` shows where things stand and the next command at any
time.

If the collection does not fit one cartridge, a unit continues on the next one when the
tape nears its end, so copy 2 also carries what copy 1 could not hold, and each place is
short a cartridge until the next write. `tapectl status` names every cartridge still owed.

The labels follow the drive's generation (`L6-…` on LTO-6). The last lines of setup
give them for your drive.

**Optional, with a spare cartridge: a rehearsal.** `tapectl rehearse` runs the first
year of an archive (writes, restores, a catalog rebuild) on a test cartridge, with the
exact build you installed, in throwaway homes that never touch your catalog. It erases
that cartridge: it asks you to type the medium serial, checks it against the cartridge's
chip, and refuses a cartridge this archive has used.

The suite it runs is not in the bare program. It is in the release's tarball: download
it with its `.sha256`, check it, unpack it anywhere, and name the suite's folder in it
with `--suite`. The tarball carries the `age` it needs beside the suite. It also needs
`mtx`, `python3`, `lsscsi` and `sg3-utils`, and says so when one is missing. Load a
cartridge you can spare, one you have never written with this home, and run:

```bash
sha256sum -c tapectl-<X.Y.Z>-x86_64-linux.tar.gz.sha256
tar -xzf tapectl-<X.Y.Z>-x86_64-linux.tar.gz
tapectl rehearse --device /dev/tape/by-id/<drive>-nst \
    --suite "$PWD/tapectl-<X.Y.Z>-x86_64-linux/root/usr/lib/tapectl/rehearsal"
```

The throwaway homes are made in `~/.cache/tapectl/rehearsal`, or under `--work DIR`, and
removed after a green run. A green run is recorded in the home, for that build. In a
single-user home the rehearsal is yours to do or not: `tapectl status` does not ask for it.
A host with a service user rehearses every build before it writes a production tape
([Installing tapectl](install.md)).

**Optional, with a spare cartridge: the drive's profile.** `scripts/lto-profile.sh` in the tapectl
repository measures your drive and gives its profile. It erases that cartridge and
takes about 4.5 hours on LTO-6. Without it, each copy's full readback
(`--full-confirm`) is the proof that the tape is good, and planning stays at the fill
ceiling. See [LTO profiling](lto-profiling.md).

## Upgrading

What setup installed is one binary, `~/.local/bin/tapectl`, and two user timers that
run it by that path. An upgrade replaces the binary in place, so the timers run the
new one; the home, the keys, the catalog and the tapes stay. (A host with a service
user is upgraded by its package instead:
[Installing tapectl, "Upgrading in place"](install.md#10-upgrading-in-place).) The new
binary moves the catalog forward at its first open, and an older binary then refuses
the catalog, so the backup comes first and is made by the old binary.

1. **Read the notes** of every release after yours, up to the new one
   (`docs/releases/<version>.md`, or the release page): the "Upgrading" part of each
   says what only that release asks, a config key or a tool. There is no upgrade from
   2.0 or 2.1 to 2.2.0 or later; their notes say what to do instead.
2. **Finish or abort any interrupted write session,** with the old binary. A write
   that a crash or a Ctrl-C stopped is owed a `volume resume`, and no process shows
   it; `status` names it. The new binary would migrate a catalog that holds the open
   session, and another build would finish the tape:
   ```bash
   tapectl status
   tapectl volume resume <LABEL>    # or end it: tapectl volume abort <LABEL>
   ```
3. **Stop the timers and back up the catalog, with the old binary,** into the backup
   directory setup's step 7 named, and keep the old binary beside the new one:
   ```bash
   systemctl --user stop tapectl-backup.timer tapectl-audit.timer
   tapectl db backup ~/tapectl-backups
   cp -p ~/.local/bin/tapectl ~/.local/bin/tapectl-old
   ```
   `db backup` names the file it wrote (`tapectl-<UTC stamp>.db`); note it for the
   way back.
4. **Replace the binary in place,** checked as in step 1 of the install:
   ```bash
   sha256sum -c SHA256SUMS
   install -m 0755 tapectl-*-x86_64-linux-musl ~/.local/bin/tapectl
   ```
5. **Check it, then start the timers again.** `config check` is the new binary's first
   open of the catalog, where it applies its migrations. From 2.6.0 a binary that changes
   the catalog's schema first writes its own copy beside the catalog,
   `tapectl.db.before-schema-<n>`, and says so; if it cannot write the copy, it stops
   before it changes anything. The backup of step 3 is still the one to rely on: it is on
   another disk:
   ```bash
   tapectl --version
   tapectl config check
   tapectl db fsck
   systemctl --user start tapectl-backup.timer tapectl-audit.timer
   ```
6. **Regenerate the Heir Kit,** so the kit carries the new tapectl, then print the new
   `COVER.txt` and put the new files in each envelope in place of the old (an older
   kit's tapectl may refuse the tapes the new one writes):
   ```bash
   tapectl key escrow-kit ~/heir-kit
   ```

**The way back,** before anything new is written: with the timers stopped, import the
backup of step 3 while the NEW binary is still installed (its `db import` takes the
catalog in any state; the old binary would refuse the migrated one), then put the old
binary back and check the catalog with it:

```bash
systemctl --user stop tapectl-backup.timer tapectl-audit.timer
tapectl db import ~/tapectl-backups/tapectl-20261221T090000Z.db
cp -p ~/.local/bin/tapectl-old ~/.local/bin/tapectl
tapectl db fsck
systemctl --user start tapectl-backup.timer tapectl-audit.timer
```

Whatever the catalog recorded after the backup is lost, and the old binary may refuse a
tape the new one wrote. That loss cuts both ways: a volume retired, erased or quarantined
after the backup counts as a live copy again, and a tape written after it is unknown, so a
new snapshot can take a version number that tape already holds. If anything was written or
given up in between, put it back first
([Keys and recovery, runbook D](keys-and-recovery.md#d-restore-the-catalog-from-a-db-backup-copy)). [Installing tapectl, "Upgrading in place"](install.md#10-upgrading-in-place)
says the same for a host run by a service user.

## Where next

- [The walkthrough](walkthrough.md): the whole life of an archive, step by step,
  with each command's output: audits, restores, a Heir Kit, a disaster rehearsal.
- [The operator guide](operator-guide.md): day-to-day work.
- [Keys and recovery](keys-and-recovery.md): the keys, the Heir Kit, and every
  recovery runbook.
- [Troubleshooting](troubleshooting.md).
