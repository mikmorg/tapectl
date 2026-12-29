# Installing tapectl — the runbook

> [!NOTE]
> **Who reads what.** There are two ways to run tapectl.
>
> - **A single-user home.** One tape drive on your own Linux account: read the
>   [Quick start](quick-start.md) and run `tapectl setup` (ADR-0012 item 227).
>   Everything lives in one folder, `~/.tapectl`, and nothing runs as root.
> - **A host with a service user.** A `tapectl` account owns the catalog and the
>   keys, operators work through `tapectl-op`, and three timers run the audit, the
>   daily backup and the drive poll. This page is that install: the package, then
>   `tapectl setup --system`. It is home2's path, and that of hosts like it.

Written for a **reinstall from a bare machine** (ADR-0012, 2026-09-24 amendment,
item 6: "installation is a formal, repeatable procedure, so a reinstall is
easy"). It says how to get the package, what installing it does, what each step
of the guided setup asks and leaves, every path made on the host and how to
remove it (§6), how to get the catalog back, how to move to another host, how to
upgrade (§10), and how to take it all off again.

From 2.6.0 the package and `tapectl setup --system` are the one entry point. They
replace the shell installer of earlier releases, its host profiles and its prep
scripts. A host that the old script installed is moved by hand, once (§10, "A
host the old script installed").

It does not repeat the operator's manual: `docs/operator-guide.md` is what to
do *with* an installed tapectl, and [Keys and recovery](keys-and-recovery.md) is
the authority on catalog and data recovery (the operator guide's "Disaster
Recovery" section is its short form) — this document points at them rather than
restating them. `CONTEXT.md` is the vocabulary.

Two placeholders below are yours to fill in: `<X.Y.Z>`, a version, and
`<SERIAL>`, your drive's serial. `/path/to/myhost.toml` is your answers file
(§4); a host without one leaves `--answers` out.

Every `tapectl …` line in a shell block below is checked against the binary by
`scripts/check-docs.py`: its subcommands and long flags must exist. Every path
below is the default. A host names its own state, logs, staging and backup
folders at step 3 of the setup, on the command line or in its answers file (§4).
`tapectl-op config check` reports the folders in use, and `/etc/default/tapectl`
names the backup folder.

---

## 1. What you need

| you need | why | how it is checked |
|---|---|---|
| a Debian or Ubuntu host on x86_64, with systemd, and an account with `sudo` | the package is a `.deb` for `amd64`; the setup runs as you and borrows root for one command at a time | `tapectl setup --system` refuses to run as root |
| the tape drive attached, visible under `/dev/tape/by-id/` | step 4 finds it **by serial**; `/dev/nstN` numbers move across reboots on any host with more than one SCSI device (`docs/lto6-drive-passthrough.md`) | `ls -l /dev/tape/by-id/` |
| GNU `tar` 1.35 or later **built with ACL support** | the writer's floor. Debian 13 and Ubuntu 24.04 and later ship one; an older host builds it (§5) | step 2 reads the version and proves a real ACL through it |
| **paper and a pen** | step 5 prints the escrow *secret* exactly once and stores it nowhere (ADR-0005) | the step waits until you type `written`; under `--yes` it does not wait |
| on a **reinstall**: the original Heir Kit's cover sheet, with the secret | so the archive adopts the original escrow public key (`escrow.pub`, derived from the secret with `age-keygen -y`) instead of minting a new one — no command replaces a registered escrow identity. Only a post-quantum escrow, from a kit of 2.2.0 or later, is adopted | step 5 takes it from `--escrow-public-key` or the answers file |
| a second disk for catalog backups | the ruling says "a timer-driven `db backup` to a second disk" (ADR-0012, item 5) | step 3 refuses a backup folder inside the state folder, and warns and asks once about one on the state folder's filesystem |
| a test cartridge you are willing to erase | a build is rehearsed on this host before it writes a production tape (ADR-0012, 2026-09-23) | step 12 reads the loaded cartridge's chip, asks you to type its serial, and refuses a cartridge the archive has used |
| free space for staging | a unit's encrypted slices stay there until its tapes are written. The most a tape can need is a whole tape (2.5 TB for a full LTO-6) | step 3 asks for the folder |
| `tmux` or `screen` | the rehearsal runs for minutes and a write for hours or days; a dropped SSH session stops both | nothing checks it |

---

## 2. Getting the package

Each release has six files on its
[release page](https://github.com/mikmorg/tapectl/releases/latest). There is no
apt repository.

| File | What it is |
|---|---|
| `tapectl_<X.Y.Z>_amd64.deb` | the package, for Debian and Ubuntu |
| `tapectl-<X.Y.Z>-x86_64-linux.tar.gz` | the same files, with an `install.sh` and an `uninstall.sh`, for a host without dpkg |
| `tapectl-<X.Y.Z>-x86_64-linux-musl` | the program alone: what a single-user home installs ([Quick start](quick-start.md)), and what the Heir Kit names |
| `tapectl_<X.Y.Z>_amd64.deb.sha256` | the sha256 of the package |
| `tapectl-<X.Y.Z>-x86_64-linux.tar.gz.sha256` | the sha256 of the tarball |
| `SHA256SUMS` | the sha256 of the program alone: one line, as on every release before, because the Heir Kit's paper says `sha256sum -c SHA256SUMS` |

The program in all three is the same static build. It needs no library, compiler
or git checkout on the host.

Download the package and its `.sha256` into one folder:

```bash
V=2.6.0
U=https://github.com/mikmorg/tapectl/releases/download/v$V
curl -fLO "$U/tapectl_${V}_amd64.deb"
curl -fLO "$U/tapectl_${V}_amd64.deb.sha256"
```

Check the package against it:

```bash
sha256sum -c "tapectl_${V}_amd64.deb.sha256"
```

It must say `tapectl_2.6.0_amd64.deb: OK`. That line is the only check a download
has; do not install a file it does not name as `OK`.

Install it. `apt` also installs what the package depends on: `tar`, `mt-st`,
`sg3-utils`, `acl`, `attr`, `gzip`, `xz-utils`, `zstd`, `lsscsi`, `sudo` (or
`sudo-rs`), `systemd`, `util-linux` and `passwd`. It recommends `mtx` and `python3`, which the
rehearsal needs.

```bash
sudo apt install ./tapectl_2.6.0_amd64.deb
```

**A host without dpkg** takes the tarball. Check it against its own `.sha256`,
unpack it, and run its `install.sh` as root. The tarball unpacks to one folder,
`tapectl-<X.Y.Z>-x86_64-linux/`, with `install.sh` and `uninstall.sh` at its
top. `install.sh` does what the package's own scripts do, and it installs none
of the tools above: install those with your distribution's own package manager
first. Keep the unpacked folder: its `uninstall.sh` is how the install is taken
off again (§11). The two forms do not mix: on a host installed from one, the
other refuses and says how to take the first off.

```bash
curl -fLO "$U/tapectl-${V}-x86_64-linux.tar.gz"
curl -fLO "$U/tapectl-${V}-x86_64-linux.tar.gz.sha256"
sha256sum -c "tapectl-${V}-x86_64-linux.tar.gz.sha256"
tar -xzf "tapectl-${V}-x86_64-linux.tar.gz"
cd "tapectl-${V}-x86_64-linux"
sudo ./install.sh
```

### What installing does, and does not do

The package's scripts never ask a question, never touch a tape, and never delete
a key, a catalog or a backup. Installing:

- puts the program, the wrapper `tapectl-op`, the three timers with their
  services, the man pages, the bash completion and the docs in place (§6 lists
  each path);
- makes the group `tapectl-ops`, and the service user `tapectl` with its own
  group: a system account with no login shell, whose home is `/var/lib/tapectl`.
  An account that already exists is left as it is, its home too;
- adds `tapectl` to the group `tape`, when the host has that group;
- makes the folders `/etc/tapectl`, `/var/lib/tapectl`, `/var/log/tapectl` and
  `/var/cache/tapectl`, and leaves one that is already there as it is;
- makes `/run/tapectl` now, and at every boot, and removes a `tape.lock` in it that a script of
  an older install left as another account, when nothing holds it;
- reloads systemd, and prints one line: `next: tapectl setup --system`. A host
  with an answers file adds `--answers FILE` to it.

It does **not**:

- make an archive. There is no `config.toml`, no catalog and no key until the
  setup has run;
- enable or start a timer. The setup enables them at step 10, once the archive
  exists;
- install a sudoers line, or raise any limit. Whether operators may run tapectl
  as the service user without a password is a question the setup asks you
  (step 1, §7);
- open the tape drive;
- carry a `tar` (§5).

**It refuses to install beside a script-made install.** When
`/usr/local/bin/tapectl`, `/usr/local/bin/tapectl-op`, `/usr/local/lib/tapectl/`,
a `/etc/systemd/system/tapectl-*.service` or `.timer`, or
`/etc/tmpfiles.d/tapectl.conf` is on the host, the old files would be used in
place of the package's. So the install stops, changes nothing, lists what it
found and names §10, "A host the old script installed". What else an older
install left, the setup's step 1 names and puts right (§3).

---

## 3. `tapectl setup --system`

Run it as an operator who has `sudo`, never as root, inside tmux:

```bash
tmux new -s tapectl
tapectl setup --system
```

It asks one question at a time, in thirteen steps, and each step says what it is
about to do, then what it did. A host that always gives the same answers keeps
them in an answers file (§4):

```bash
tapectl setup --system --answers /path/to/myhost.toml
```

**Who does what.** The setup is your process. It never opens the catalog, the
keys or `config.toml` itself.

- For a host action it borrows root: `sudo COMMAND`. The root lines of a step
  are printed whole, and it asks before it runs them. A thing it would remove
  or correct is asked about by itself.
- For an archive action it borrows the service user:
  `sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml COMMAND`.
  Most are the public commands (`init`, `config set`, `location add`,
  `tenant add`, `collection add`, `collection sync`, `key escrow-kit`,
  `config check`, `db fsck`). A few are parts of the setup itself, run as
  `tapectl setup-service`: they look at the archive, write `[paths]` and record
  the drive. You never type that one.

Some questions about the host need root to answer, such as what a sudoers file
says. So sudo may ask for your password before the first question, and in a dry
run too.

So no file in the state folder is ever root's, and "can the service user reach
this folder" is asked as the service user.

**Running it again.** A step already done is skipped with a line that says so. A
run that stopped is finished by running the setup again. A run on a finished
host changes nothing and says so. There is no file of remembered answers: a step
reads what the earlier steps left in `config.toml`, the catalog and
`/etc/default/tapectl`.

**Flags you will want.**

- `--dry-run` changes nothing and prints what each step would do, its root lines
  included.
- `--yes` takes the default of every question and runs sudo as `sudo -n`, so it
  never waits at a password prompt: run `sudo -v` first. A question that has no
  safe default is refused, naming its flag. The ones a first unattended install
  must answer are the sudo question (`--operator-sudo` or `--no-operator-sudo`)
  and the escrow (`--mint-escrow` or `--escrow-public-key`).
- Every question has a flag; `tapectl setup --help` lists them, and each step
  below names its own.

```bash
tapectl setup --system --dry-run --answers /path/to/myhost.toml
```

Three things only the command line may give, never an answers file (ADR-0012
items 188 and 320):

- **`--mint-escrow`**: consent to mint a new escrow identity. A minted identity
  can never be replaced (ADR-0005), so under `--yes` step 5 mints one only with
  this flag, and refuses before anything is made without it or
  `--escrow-public-key`. On a reinstall adopt the original instead.
- **`--no-escrow`**: an archive made with no escrow identity yet, for the one case
  of §8c: you hold the operator key and not the escrow public key. Nothing is
  staged or written until a key is registered (`key import --escrow`, or
  `key generate --escrow`).
- **`--rehearse-serial SERIAL`**: the medium serial of the test cartridge that
  step 12 erases. Without it the step asks you to type the serial.

**Stopping after a step.** `--through STEP` runs the steps up to and including
the one named, then stops and says what is next. The names, in order: `host`,
`tools`, `places`, `drive`, `keys`, `host-values`, `locations`, `tenants`,
`kit`, `timers`, `check`, `rehearsal`, `next`. It is how a host being recovered
stops before locations and tenants are made, so that `db import` or
`catalog rebuild` brings them back (§8b).

**Values are checked before the first step makes anything.** These values go
into systemd units, `/etc/default/tapectl` and sudo command lines, so a folder
you name:

- is an absolute path, with no `.` or `..` in it;
- holds no whitespace, control character, quote or `%`;
- holds no `|`, `&` or backslash, and nothing else a shell reads (`$`, `;`, `*`,
  a backtick, a bracket).

A backup folder inside the state folder is refused: a backup in the folder that
holds the original is not a backup. `--tape-nice` is an integer from -20 to 19,
and `--tape-nice ""` turns the raise off. `--tape-ionice` takes `-c 1` or `-c 2`
with a level `-n 0` to `-n 7`, or `-c 3` alone, written `-c2 -n0` or `-c 2 -n 0`.
`--backup-keep` is 1 or more. A key that starts `AGE-SECRET-KEY-` is refused
wherever it is given, and is not shown. Each refusal names the value and the
reason.

**The log** is `/var/log/tapectl/setup.log`, the service user's, wherever the
session logs go. Each run's first line names its arguments, the answers file and
the build. It holds what the setup printed and ran, and never the escrow secret.
Until step 1 is done the service user cannot be reached, and the setup says so.

### The thirteen steps

Each step: what it does, what it asks, what it leaves, and when it counts as
done already.

**Step 1, the host.** Checks that the package's user, two groups, folders and
units are there, and names what is missing. It never makes an account; that is
the package's work. It adds your login to `tapectl-ops`. That counts from your
next login; this run goes on without it. Then it asks whether operators may run
tapectl as the service user without a password ("Let them?"). Enter is no. On yes it installs
`/etc/sudoers.d/tapectl-ops` (§7).

It also names what an older install left behind, and asks about each by itself:

- an `/etc/tapectl` that is root's: it is given to the service user, after a yes.
  When it already holds a `config.toml` that is not the service user's, the step
  stops and prints the `chown` and `chmod` lines for you to run;
- the pointer `/etc/tapectl/home`, which 2.6.0 does not need: it is removed after
  a yes when the folder it names holds no archive. When that folder **does** hold
  one, the step stops: that host is moved first (§10, "A host the old script
  installed"). When the folder is **not there**, or the pointer cannot be read as
  the path of a folder, the step says so, and Enter and `--yes` leave the pointer:
  the folder's filesystem may only be unmounted. Mount it and run again. When you
  know that the old home is gone, type `y`, or remove the pointer later with
  `sudo rm /etc/tapectl/home`;
- an older sudoers rule, `/etc/sudoers.d/tapectl-operator`: removed after a yes.
  Under `--yes` it is removed only when it says nothing but the rule the old
  script wrote.

- Flags: `--operator-login NAME` (default: the account running the setup),
  `--operator-sudo` or `--no-operator-sudo`. Under `--yes` the sudo question has
  no default: one of the two is needed the first time.
- Done when: all are present, the login is a member, nothing of an older
  install is left, and the sudo question is answered (`/etc/default/tapectl`
  records it: `TAPECTL_OPERATOR_SUDO=yes` or `no`).

**Step 2, tools.** Checks the `tar` against the writer's floor and proves a real
ACL through it (§5); checks that `age` and `age-keygen` in `/usr/lib/tapectl` are
the pinned build; and checks that the service user finds the programs tapectl
runs: `mt`, the `sg_` programs, `setfacl` and `getfacl`, `setfattr` and
`getfattr`, `lsscsi`, `gzip`, `xz` and `zstd`. One that is missing stops the step
with the `apt-get install` line that brings it. `mtx` and `python3` are only
named: the rehearsal alone needs them.

- Flags: `--tar PATH`, for a tar that is not the first on `PATH`.
- Done when: all of it is there. It is looked at on every run.

**Step 3, places.** Asks for the state, logs, staging and backup folders, each one
that no flag, answers file or config names yet. For each one:

- a folder whose **parent** is missing is refused: the parent may be a
  filesystem that is not mounted, and making the whole path would put the
  archive on the filesystem below. An answers file may name the filesystems
  that must be mounted (`requires-mount`, §4). Below one of those that is
  mounted, the missing folders on the way are made too, root's, 0755;
- a missing last component is made, the service user's, mode 0700 (the logs
  folder 2750, with the group `tapectl-ops`);
- a folder that exists with another owner or mode is refused, with the `chown`
  and `chmod` lines that would correct it. It is never changed for you;
- a folder this host already uses that is gone is refused, and never made again
  empty;
- a folder above it that the service user cannot enter gets a traverse-only ACL
  (`u:tapectl:x`), and above the logs one for the operators too
  (`g:tapectl-ops:x`), after one yes.

The staging folder it offers is `<state>/staging`. It says how much room that
folder needs: as much as the largest unit you archive, a whole tape's at most.

The backup folder belongs on a second disk. One **inside** the state folder is
refused. One on the state folder's **filesystem or disk** is warned about and
asked once, "Keep the copies there all the same?". Enter is yes, and so is
`--yes`: a host with one disk has no other place, and its copies are then lost
with the catalog. The default, `/var/backups/tapectl`, is such a folder on most
hosts with one disk.

It writes `[paths]`, `[staging] directory` and `[ops] group` into
`/etc/tapectl/config.toml`, the drop-in `10-paths.conf` for each of the three
services, and `/etc/default/tapectl` (§7). It never moves an archive: a state
folder other than the one the config names is refused.

- Flags: `--state DIR` (default `/var/lib/tapectl`), `--logs DIR` (default
  `/var/log/tapectl`), `--staging DIR` (default `<state>/staging`),
  `--backup-dir DIR` (default `/var/backups/tapectl`).
- Done when: `config.toml` names them and they pass the same checks.

**Step 4, the drive.** Finds the drive under `/dev/tape/by-id/` (a virtual mhvtl
drive is left out of the default), adds the service user to the group that owns
the drive's nodes, proves that the service user may open them, and registers the
drive, its generation read from its model. The tape is never
opened. With `--post-warning-bytes` it records the drive's measured room past
its early warning, a size such as `99008M`
([Profiling an LTO drive](lto-profiling.md)), and never replaces a value the
drive already has. A host with no drive attached goes on without one, and the
step is owed.

- Flags: `--device PATH` (needed under `--yes` when several drives are
  attached), `--generation GEN`, `--post-warning-bytes SIZE`.
- Done when: `config.toml` has a drive and the service user may open its nodes.

**Step 5, keys.** Runs `init` as the service user: the operator tenant and its
keys, and the escrow identity. The escrow is adopted from
`--escrow-public-key`, or minted: the step asks, and Enter means no. With
`--no-escrow` the archive has none (§8c).

The question is "Paper ready? Mint a new escrow identity now (its secret is shown
once)". A no is followed by "Adopt the public key of an escrow identity you
already hold?". A no to both stops the step, with nothing made.

A minted secret goes to your terminal alone, once. Then the step asks "Is the
escrow secret on paper, and the paper read back against the screen?" and waits
until you type the word `written`. Copy the secret onto paper, check the copy
against the screen, and only then type it.

Before the secret is printed the step leaves a mark, `<state>/escrow-not-confirmed`,
and removes it when you have typed the word. A run that ended in between is asked
again by the next `tapectl setup --system`, and `tapectl-op status` says so until
then. After five answers that are not the word the step stops. **If the secret was
never written down**, no command shows it again, and the archive has to be made
afresh: the step prints the one command that moves the catalog, the keys and the
mark into a folder `set-aside-<time>` inside the state folder. It deletes
nothing. Run it, then run the setup again. An adopted key shows no secret and
leaves no mark.

Under `--yes` nobody is there to type the word, so the step behaves this way:

- with `--escrow-public-key` it adopts the key;
- with `--mint-escrow` it mints, prints the secret once with a line that says to
  copy it onto paper now, and goes on: it leaves no mark and does not wait;
- with neither, on an archive that has no escrow key, the setup refuses before
  its first step. `--no-escrow` is an answer too (§8c), and is needed on every
  `--yes` run until a key is registered;
- when an earlier run left the mark, it refuses: run the setup without `--yes`
  and answer the question.

`--mint-escrow`, `--escrow-public-key` and `--no-escrow` contradict each other:
two of them together are refused. So is an escrow key other than the one the
archive already has.

- Flags: `--operator NAME` (default: the login; the step asks),
  `--escrow-public-key KEY_OR_FILE`, `--mint-escrow`, `--no-escrow`,
  `--adopt-keys-from DIR` (a folder of `<name>.key` files the operator and the
  tenants adopt instead of minting:
  [Keys and recovery, runbook F](keys-and-recovery.md#f-keeping-existing-keys-on-a-fresh-home)).
- Done when: an operator tenant exists, the escrow question is settled (a key,
  or `--no-escrow`), and there is no mark.

Never run this step under `script` or `tee`, which would write the secret into a
file. With you there to answer, the step refuses to mint while its error output
goes to a file or a pipe. Check the paper in a second tmux window with the command
the screen prints (`/usr/lib/tapectl/age-keygen -y | sha256sum`; the package's
programs are not on `PATH`). When the paper is checked, clear the terminal's scrollback
(`tmux clear-history`).

**Step 6, host values.** Writes the values that belong to this host:
`[staging] jobs`, `[defaults] verify_interval_days`,
`[host_check] contender_processes`, `[tar] binary`, the priority the tape
commands run at, and how many daily catalog copies are kept. The scheduled
jobs' ping URLs are not among them: they stay your own drop-ins (§7).

- Flags: `--staging-jobs N`, `--verify-interval-days N`, `--contender-process
  NAME` (repeat it; the list replaces the built-in one, `cargo rustc docker
  Runner.Worker`, so repeat those when adding one), `--tar PATH`, `--tape-nice N`
  (default `-10`), `--tape-ionice ARGS` (default `-c2 -n0`), `--backup-keep N`
  (default 14).
- Done when: they are set as asked.

**Step 7, locations.** Asks for the two places cartridges are kept, unless a flag
or the answers file names them, and adds them. The defaults are `home` and
`offsite`. When this run added them and `config.toml` names no
`[defaults] copies_at`, it writes one copy at each of the first two, so `audit`
holds every unit to both places.

- Flags: `--location NAME`, twice; in an answers file, `[[location]]` tables.
- Done when: two locations exist.

**Step 8, tenants and collections.** Adds each tenant, with new keys or with the
ones in `--adopt-keys-from` (every key file is checked before the first tenant
is added). Then, for each collection:

1. it prints, whole, the read grants the service user needs on the source tree
   (`setfacl`: access and default entries on the tree, write on each unit folder
   for the unit's dotfile, traverse on each folder above), and applies them
   after one yes. No file changes its owner, and no account loses or gains a
   right but the service user. `ls -l` shows a `+` on such a file, and an ACL's
   mask where the group's rights were. A file made in the tree later takes its
   group's and others' access from its folder, and no longer from its maker's
   umask (that is what a default entry does). Where a grant would turn on another
   account's entry that a mask holds back now, the step says so and asks again:
   Enter is no, and `--yes` refuses;
2. it runs `collection add`;
3. it shows a dry run of `collection sync`, and runs the sync after one yes. The
   sync puts a `.tapectl-unit.toml` in each unit folder.

A collection that already exists is not added again, but its grants are proven
again: the service user probes the collection's root, and when the probe fails
the step offers the grants once more. That is what a moved or rebuilt host
needs, since ACLs do not travel with a copied tree.

A fresh install configures **no** collection unless a flag or the answers file
names one (ADR-0012 item 204). `tapectl-op collection add NAME ROOT --tenant
TENANT` adds one at any time.

- Flags: `--tenant NAME`, `--collection-root DIR`, `--collection NAME`,
  `--adopt-keys-from DIR`; in an answers file, `[[tenant]]` and `[[collection]]`
  tables. A flag's collection and the file's are not joined: the flag wins.
- Done when: each one named exists and the service user can read its root.

**Step 9, the Heir Kit.** Runs `key escrow-kit` as the service user, into
`/var/cache/tapectl/heir-kit`, and asks whether members of `tapectl-ops` may read
the files, to print and copy them. The kit carries the running program, which is
static, and the package's `age` and `age-keygen`. An archive with no escrow key
has no kit yet. The step then prints what to print and seal
([Keys and recovery, "The Heir Kit"](keys-and-recovery.md#the-heir-kit)).

- Flags: `--kit-out DIR`.
- Done when: a kit of this version exists.

**Step 10, timers.** Enables and starts the three timers, and says what each
does and when (§7).

- Flags: `--no-timers`.
- Done when: they are enabled. A timer you turned off by hand, beside one that is
  on, is left off and named.

**Step 11, check.** Runs `config check` and `db fsck`, and then `status` as
yourself, a member of `tapectl-ops`. It runs on every run.

**Step 12, the rehearsal.** Asks "Is a test cartridge loaded, and may it be erased
now?" and on yes runs `tapectl rehearse` (below). Enter is no. Under `--yes` it
runs only with `--rehearse-serial`. Skipped, it stays owed, and
`tapectl-op status` says so.

- Flags: `--rehearse-serial SERIAL`, on the command line only;
  `--rehearse-work DIR`, the folder for the rehearsal's throwaway homes, which
  the setup records in `/etc/default/tapectl` (`TAPECTL_REHEARSE_WORK`) so that
  a bare `tapectl rehearse` uses it too.
- Done when: this build has a green rehearsal on this host.

**Step 13, next.** Prints the commands for this host's first tape, and the
reminder to copy the private keys off this machine (§12). It runs on every run.

Nothing is written to a tape before step 12, and step 12 erases only the
cartridge whose serial you typed.

A minimal first install on a host with nothing on it, unattended but for the
paper, is:

```bash
sudo -v
tapectl setup --system --yes --mint-escrow --no-operator-sudo
```

It prints the escrow secret once and does not wait: copy it before anything
else.

### The rehearsal: `tapectl rehearse`

A build is rehearsed on a test cartridge, on this host, before it writes a
production tape. A different build is a different artifact, so the rehearsal is
owed again after every upgrade (ADR-0012, 2026-09-23 item 7 and 2026-09-30
item 3).

Load the test cartridge, and run it as an operator, as you ran the setup:

```bash
tapectl rehearse --device /dev/tape/by-id/scsi-<SERIAL>-nst
```

It is not run through `tapectl-op`. It asks the service user and root for what
they have to do. What it does, in order:

1. It checks, as the service user, that everything the suite needs is there: the
   suite, the pinned `age`, the tar that `config.toml` names, the work folder,
   and programs such as `mtx` and `python3`, which the package only recommends.
   What is missing is named with its package, and nothing is erased.
2. When `tapectl-drive-poll.timer` is running it shows the two root lines that
   stop it and start it again, and asks "Go on?". The timer is started again on
   every way out, passed or not. If that fails, it prints the line for you to
   run.
3. It reads the loaded cartridge's chip and prints its serial. Then it says
   `EVERYTHING ON THIS CARTRIDGE WILL BE ERASED` and asks you to type the serial.
   A serial that is not the chip's is refused. Under `--yes` the serial comes from
   `--serial` on the command line.
4. The second half runs as the service user. It is the program itself, so the
   operators' sudo rule of §7 covers it. It reads the chip once more, and refuses
   a cartridge the archive has ever used: one with a row in the catalog, or one a
   write has touched. It refuses when it cannot read the catalog.
5. It runs the lifecycle suite's `first-year` scenario
   ([lifecycle-suite.md](lifecycle-suite.md)) with this program, the tar that
   `config.toml` names and the package's `age`, in throwaway homes, about three
   minutes on an LTO-6. They go
   under `--work DIR`, else under the folder `/etc/default/tapectl` names
   (`TAPECTL_REHEARSE_WORK`, from the setup's `--rehearse-work`), else under
   `/var/cache/tapectl/rehearsal`. A green run removes them. A run that is not
   green keeps them and prints where.
6. A green run is recorded in `<state>/rehearsals/`, under the first 16 hex
   digits of the program's sha256: the time, the serial, the version and this
   host's name. The record lives with the archive, not in one operator's
   account. A record that names another host does not count: an archive moved
   to a new machine owes its rehearsal there.

The last line of a green run is `tapectl rehearse: green. This build is recorded
as rehearsed on this host:` and the record's path. A run that is not green says
`tapectl rehearse: not green (exit N); no record was written`. It exits 0 when
green, 1 when a check of the suite failed, and 2 when it could not run. When older
rehearsals left folders behind, it lists them and removes them only when you type
`remove`.

Until this build has that record, `tapectl-op status` says
`rehearsal: this build has not passed one on this host: tapectl rehearse --device
DEVICE`.

The suite is the package's, in `/usr/lib/tapectl/rehearsal`. `--suite DIR` names
one that lies elsewhere, such as an unpacked tarball; without a suite `rehearse`
says where it comes from.

The test cartridge is one this archive has never used. Never `cartridge erase`,
`volume init` or `cartridge register` it through the production catalog: once a
row or a write records it, no rehearsal takes it again, and no command removes a
cartridge's row. A drive poll that only saw it does no harm. Take it out of the
drive when the rehearsal is done: `tapectl-op drive eject`.

### The first tape is not the setup's

The first production tape is written as every later one is: by `collection run`
or `volume write`, through `tapectl-op`. Step 13 prints the commands for your
host. In order:

1. Unload the test cartridge and load a production one.
2. See how the units pack into tapes:

   ```bash
   tapectl-op collection plan
   ```

3. Write copy 1, inside tmux. `--init` labels the cartridge, `--full-confirm`
   reads the whole tape back, and `--move-to` records the shelf:

   ```bash
   tapectl-op collection run photos --label L6-0001 --init --full-confirm --move-to home
   ```

   The write checks that the host is quiet, as every write does
   (`tapectl-op host check`), and asks before it goes on when it is not. If the
   write stops, what comes next depends on where it stopped
   (`tapectl-op volume info <label>` says):

   - **initialised, nothing written**: run the write again;
   - **an interrupted write** (a Ctrl-C, a dropped session, a crash):
     `tapectl-op volume resume <label>` on the same cartridge. It keeps what the
     write asked for, its full readback and its shelf (ADR-0012 item 215);
   - **a session planned that never reached the tape**:
     `tapectl-op volume abort <label>`, then re-run this step with the same label.
     The new write replaces the aborted session (issue #401) and asks before it
     overwrites the cartridge;
   - **a sealed or foreign tape in the drive**: `volume init` refuses it and
     names it. A tape of another catalog, or of an older layout, is erased by
     hand with `tapectl-op cartridge erase`, which asks for the label the tape
     carries. A sealed volume of **this** catalog is never erased: eject it and
     load a blank cartridge.
4. Refresh the Heir Kit, so its catalog lists the new tape, and print the new
   `COVER.txt` (§7, "After a session").

Until a build has a green rehearsal on this host, `tapectl-op status` says so.
`audit` does not: its exit status is what the scheduled job reports. Nothing
refuses the write: the rehearsal is yours to do first.

### Setting up over an archive that already exists

This is the reinstall case: the machine was rebuilt, or the state folder was put
back from a copy (§9), and you run the setup again.

**Step 5 finds `<state>/tapectl.db` and does not run `init`.** An initialised
archive is known by that file.

**A `config.toml` this version cannot load is never replaced.** The setup stops
and names the key. `tapectl-op config check` names every problem at once; fix
the key by hand (delete it, or rename it as the message says), and run the setup
again.

**A state folder with keys and no catalog is a lost catalog, not a new
archive.** `init` and the setup refuse it. Put the newest backup back (§8a), or
follow [runbook C](keys-and-recovery.md#c-the-catalog-is-gone-and-you-hold-the-operator-or-escrow-key).

**A rebuilt host with no catalog at all adopts the original escrow identity.**
Derive the public key from the secret on the paper,
`age-keygen -y escrow.key > escrow.pub` (age 1.3 or later; the package's is
`/usr/lib/tapectl/age-keygen`), check that `sha256sum escrow.pub` prints the
cover sheet's FINGERPRINT, and give the file to step 5:

```bash
tapectl setup --system --escrow-public-key /path/to/escrow.pub
```

You must be able to read that file; the setup reads it as you and hands the key
on. A kit made before 2.2.0 holds
an X25519 escrow, which is refused by name. Never pass `--mint-escrow` on a
reinstall: there is exactly one escrow identity per catalog and **no command
replaces it** (ADR-0005). If a new one was minted by mistake on the rebuilt
machine, move the new state folder's contents aside and start again, before
importing or rebuilding anything into it (the catalog `tapectl.db*` and `keys/`,
into a folder beside them). `docs/operator-guide.md`, "Disaster
Recovery", step 1, has the full reasoning.

**Step 4** finds the drive entry and leaves it. If the config's `device_tape` is
not the drive this host has, change it:
`tapectl-op config set 'backends.lto[NAME].device_tape' <dev>` (there is no
`drive edit`). `device_sg` is derived from `device_tape` whenever the config has
no `device_sg` line (issue #431), so a renumbering never matters.

**Step 8** finds a collection that `config.toml` already has and does not add
it again. It proves the collection's grants again, and offers them when the
service user cannot read the root.

**Step 12** must be earned again on a new host: a rehearsal is proof about one
build on one host, and a record that names another host does not count.

---

## 4. The answers file

`tapectl setup --system --answers FILE` reads a TOML file that answers the
questions a host always answers the same way.

- **Every key is a setup flag's long name, spelled as the flag is**: `--state`
  is `state`, `--backup-dir` is `backup-dir`. A key the setup does not know is
  refused by name, so a typo is not silently ignored.
- **A switch is true or false**: `operator-sudo = false`, `no-timers = true`.
- **A flag that may be given twice is a list under the flag's own name**:
  `contender-process = ["cargo", "rustc"]`.
- **A value is written as its flag takes it.**
- **A flag on the command line wins** over the file. The file wins over what the
  host has now, and that over the defaults. Under `--yes` a file does not
  silently replace a value the host already has: the setup stops and asks for the
  flag.
- **It must be readable by the account that runs the setup.** `/etc/tapectl` is
  open to members of `tapectl-ops` alone, so a file there cannot be read on the
  first run, before your next login.
- **It cannot carry consent.** `mint-escrow`, `no-escrow` and `rehearse-serial`
  in a file are refused by name.
- **It never holds a secret.** A file with an age secret key in it is refused,
  and the key is not shown.
- **`requires-mount`** is the one key with no flag: a list of the filesystems this
  host's folders are on. Step 3 stops when one is not mounted.
- **Locations, tenants and collections are tables**: `[[location]]` with `name`
  and `description`; `[[tenant]]` with `name` and `description`;
  `[[collection]]` with `name`, `root`, `tenant` and `unit-depth`.
- **The escrow public key is given as a path**, so the key itself stays out of a
  file you may keep in git (ADR-0012 item 50). A key written there itself is
  refused.
- **A file that names no collection configures none.**

A whole example:

```toml
# This host's answers for `tapectl setup --system`.

operator = "alice"                  # the operator tenant's name
operator-login = "alice"            # the login added to tapectl-ops
operator-sudo = true                # operators run tapectl as the service user without a password

# Step 3: the places. Absolute paths. Each of these filesystems must be mounted.
requires-mount = ["/srv/archive", "/srv/scratch", "/srv/backup"]
state = "/srv/archive/tapectl"
logs = "/srv/archive/tapectl-logs"
staging = "/srv/scratch/tapectl/staging"
backup-dir = "/srv/backup/tapectl"  # another disk than the state folder's
rehearse-work = "/srv/scratch/tapectl/rehearsal"   # the rehearsal's throwaway homes

# Step 4: the drive, by serial.
device = "/dev/tape/by-id/scsi-<SERIAL>-nst"
post-warning-bytes = "99008M"       # as scripts/lto-profile.sh measured it

# Step 5: on a reinstall, the escrow public key to adopt. Leave it out on a
# first install, and pass --mint-escrow on the command line.
escrow-public-key = "/home/alice/escrow.pub"

# Step 6: this host's values.
tar = "/usr/local/bin/tar"
staging-jobs = 2
verify-interval-days = 365
contender-process = ["cargo", "rustc", "docker", "Runner.Worker", "java"]
tape-nice = -10
tape-ionice = "-c2 -n0"
backup-keep = 14                    # daily catalog copies kept

# Step 7: the places cartridges are kept. Tape 1 goes to the first.
[[location]]
name = "home-rack"
description = "the shelf beside the drive"

[[location]]
name = "offsite"
description = "copy 2, away from this host"

# Step 8: tenants, and the collections to register.
[[tenant]]
name = "family"
description = "family photos and letters"

[[collection]]
name = "photos"
root = "/media/family/photos"
tenant = "family"
unit-depth = 1
```

`post-warning-bytes` is a size, written as text or as a plain number of bytes.
`tape-nice` is a number, or `""` to turn the raise off.

**The host remembers its answers file** (ADR-0012 item 187). The first run with
`--answers` records the file's path, made absolute, in `/etc/default/tapectl`
(`TAPECTL_SETUP_ANSWERS=`). From then on a `tapectl setup --system` without
`--answers` is refused and names the file: pass it again, or pass `--answers
none` to run without it. A run given another file says which file the host was
set up with, and records the new one. The reason is #502: a second run with
other answers once moved the backups onto the catalog's own disk. So keep the
file where it will stay.

```bash
tapectl setup --system --answers none
```

The package carries two examples in `/usr/share/tapectl/hosts/`
(`contrib/hosts/` in the repository): `home2.toml`, the production host, and
`vm-desk1-mhvtl.toml`, a rehearsal against a virtual tape library.

---

## 5. The two tools old distributions lack

### The writer's tar

tapectl 2.0 writes a unit as a tar stream made by GNU tar on the host, and checks the
stream as it passes. It refuses to stage with a `tar` below **GNU tar 1.35 built with
ACL support**: below 1.35 `--numeric-owner` does not reach an ACL entry, so a name would
be written into the stream, and a 1.35 built without ACL support writes no ACL at all
(#563, ADR-0012 items 270, 274). Debian 13 and Ubuntu 24.04 and later ship such a tar.
`tapectl config check`, `init`, `setup` and `stage create` probe the tar they would run
and say whether it meets the floor. The heir's `RESTORE.sh` does not need it: any tar
reads a tape.

The package carries no tar and does not depend on a version of one: the version
is not the proof. Step 2 of the setup makes two proofs, the version, and a real
ACL written through the tar and read back, since a tar built without ACL support
prints the same version.

An older host (Debian 10 to 12, Ubuntu 20.04 and 22.04) builds the release from
upstream into `/usr/local`, which leaves the system's tar alone, then names it
with `--tar /usr/local/bin/tar` (the setup writes it into `[tar] binary`). Where
step 2's proofs fail, it names the script that does the build. Run it as
yourself, not as root:

```bash
less /usr/share/tapectl/build-gnu-tar.sh     # read it first: it says what it will do
sudo apt-get install build-essential libacl1-dev libattr1-dev xz-utils acl curl ca-certificates
bash /usr/share/tapectl/build-gnu-tar.sh
```

It installs no package: when one is missing it stops and prints the line above. It
fetches the source pinned by sha256, builds it under `~/.cache/tapectl` and proves
the new tar there. Then it asks "Install it into /usr/local (sudo make …)?", runs
sudo itself for that one step after your yes (`--yes` answers it), and proves
`/usr/local/bin/tar` once more. The system's tar is untouched. A
`/usr/local/bin/tar` that already passes is left as it is. By hand, as proven on Debian 10
(`docs/research/2026-11-17-t02-gnu-tar-built-on-debian-10.md`), the same build
is:

```bash
sudo apt install build-essential libacl1-dev libattr1-dev xz-utils acl
curl -fsSLO https://ftp.gnu.org/gnu/tar/tar-1.35.tar.xz
echo "4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16  tar-1.35.tar.xz" | sha256sum -c -
tar -xf tar-1.35.tar.xz && cd tar-1.35
./configure --prefix=/usr/local --with-posix-acls --with-xattrs --with-selinux=no
make -j"$(nproc)" && sudo make install
/usr/local/bin/tar --version        # tar (GNU tar) 1.35
```

The two `--with-` switches are tar's defaults, so they do not make a missing `libacl1-dev`
fail `configure` (tar 1.35's `configure.ac` sets `with_posix_acls=no` when `sys/acl.h` or an
`acl_*` function is missing, switch or not): it builds a tar with no ACL support. Check
`ldd /usr/local/bin/tar | grep libacl`. The version number alone is not the
proof; the proof is that ACL entries are written by number. On a file with
`setfacl -m u:1:r,g:2:r f`, `/usr/local/bin/tar --format=pax --numeric-owner --xattrs --acls
--xattrs-exclude='system.posix_acl_*' -cf t.tar f` stores `user:1:r--` and `group:2:r--` and
no name.

### `age`

The `age` command-line tool is not used by tapectl itself, which encrypts with
the `age` library. It is needed by the on-tape `RESTORE.sh`, and so by the
rehearsal, by the Heir Kit, and to check an escrow paper (`age-keygen -y`).
Every key tapectl makes is post-quantum, which only age 1.3 or later reads; the
1.2.1 that Debian 13 and Ubuntu 26.04 ship cannot.

So the package carries upstream's static `age` and `age-keygen` v1.3.2, with
their licence, in `/usr/lib/tapectl/`. They are checked against the pin the
program holds when the package is built. The Heir Kit and the rehearsal use
those two files, and nothing is downloaded on the host. They are not on `PATH`.
To check a paper against its fingerprint, run the package's by its path:

```bash
/usr/lib/tapectl/age-keygen -y | sha256sum
```

Type the secret from the paper without the spaces, press Enter, then Ctrl-D. It
must print the FINGERPRINT.

---

## 6. What is on the host, and how to remove each

Everything the package and the setup make, who owns it, and what removes it.
`apt remove tapectl` stops and disables the three timers and takes the package's
files; it is refused while one of the three jobs is running. It does not look for
a write you started yourself: end that first. `apt purge tapectl`
also takes what the setup generated. What holds your archive is never removed by
either: those rows say "by hand", and §11 has the lines.

| Path | Holds | Owner, mode | Made by | Removed by |
|---|---|---|---|---|
| `/usr/bin/tapectl` | the static program | root 0755 | package | `apt remove` |
| `/usr/bin/tapectl-op` | the operator's wrapper (§7) | root 0755 | package | `apt remove` |
| `/usr/lib/tapectl/` | the three scheduled wrappers, the rehearsal suite (`rehearsal/`), the pinned `age` and `age-keygen` with their licence; on a tarball host also `VERSION` and `INSTALLED-FILES`, the record its `uninstall.sh` reads | root | package | `apt remove` |
| `/usr/lib/systemd/system/tapectl-audit.{service,timer}`, `tapectl-backup.{service,timer}`, `tapectl-drive-poll.{service,timer}` | the three scheduled jobs (§7) | root 0644 | package | `apt remove` |
| `/usr/lib/tmpfiles.d/tapectl.conf` | the rule that makes `/run/tapectl` at every boot | root 0644 | package | `apt remove` |
| `/usr/share/man/man1/`, `/usr/share/bash-completion/completions/`, `/usr/share/doc/tapectl/` | the man pages, completion for `tapectl` and `tapectl-op`, these docs (a minimal Ubuntu leaves the man pages and the docs out) | root | package | `apt remove` |
| `/usr/share/tapectl/` | the release notes (`releases/`), `build-gnu-tar.sh`, the example answers files (`hosts/`) | root | package | `apt remove` |
| the user and group `tapectl`, the group `tapectl-ops` | the service user (no login shell, home `/var/lib/tapectl`; one that was there keeps its own) and the operators' group | — | package | by hand: `userdel`, `groupdel` |
| `/run/tapectl/` | the tape lock every tape script takes | tapectl 0700 | package | `apt purge` |
| `/var/cache/tapectl/` | the Heir Kit's files (`heir-kit/`), the rehearsal's throwaway homes (`rehearsal/`) | tapectl:tapectl-ops 2750 | package | `apt purge` |
| `/etc/tapectl/` | `config.toml` | tapectl:tapectl-ops 2750; the file 0640 | package makes the folder, the setup the file | by hand |
| `/etc/tapectl/upgrade-pending` | the old version, the new and the time, while an upgrade is not finished (§10) | root 0644 | package, at an upgrade | the setup, when the finish is done |
| `/etc/tapectl/allow-downgrade`, `allow-unread-session` | root's word for one install that is refused otherwise (§10) | root | you | the package, at that install |
| `/var/lib/tapectl/` | the state folder, and the service user's home: the catalog, **every private key**, stage reports, locks, the work folder | tapectl 0700 | package | by hand |
| `/var/log/tapectl/` | the session logs, `setup.log` | tapectl:tapectl-ops 2750, each log 0640 | package | by hand |
| `/etc/sudoers.d/tapectl-ops` | the operators' right to run tapectl as the service user (§7) | root 0440 | setup step 1, when you say yes | `apt purge` |
| `/etc/default/tapectl` | host values the units, the wrapper and `rehearse` read (§7) | root 0644 | setup | `apt purge` |
| `/etc/systemd/system/tapectl-<name>.service.d/10-paths.conf` | this host's folders, for each of the three services | root 0644 | setup step 3 | `apt purge` |
| your own drop-ins beside them (a ping URL, another timer time) | your settings (§7) | root | you | by hand |
| `/var/backups/tapectl/`, or the folder you named | the daily catalog copies | tapectl 0700 | setup step 3 | by hand |
| the staging folder | encrypted slices | tapectl 0700 | setup step 3, where you said | by hand |
| a rehearsal folder you named (`--rehearse-work`) | the throwaway homes of a run that was not green | tapectl 0700 | setup step 6 | by hand |
| a kit folder you named (`--kit-out`) | the Heir Kit's files | tapectl 0700, and `tapectl-ops` reads it through an ACL | setup step 9 | by hand |
| a state or logs folder you named elsewhere | as `/var/lib/tapectl` and `/var/log/tapectl` | as above | setup step 3 (its last component; below a `requires-mount` filesystem also the folders on the way, root 0755) | by hand |
| a traverse-only ACL (`u:tapectl:x`) on folders above those | the service user's way in | — | setup step 3, after one yes | by hand: `setfacl -n -x u:tapectl DIR` |
| a traverse-only ACL (`g:tapectl-ops:x`) on folders above the logs | the operators' way to the logs | — | setup step 3, in the same yes | by hand: `setfacl -n -x g:tapectl-ops DIR` |
| your login and `tapectl` in `tapectl-ops`; `tapectl` in the drive nodes' group (`tape`) | group membership | — | setup steps 1, 3 and 4; the package adds `tape` | by hand: `gpasswd -d` |
| ACL grants on each collection's source tree, and a `.tapectl-unit.toml` in each unit folder | the service user's read access; each unit's identity | files keep their owner | setup step 8, after one yes | by hand (§11) |

`/etc/tapectl` belongs to the service user because `config set`, `drive add` and
`collection add` write `config.toml` as that user. A member of `tapectl-ops`
reads `/etc/tapectl/config.toml` and `/var/log/tapectl`, and nothing in the
state folder. In `setfacl -n -x`, the `-n` leaves the entry's mask as it is:
without it `setfacl` works out a new mask, which could widen what another
account's entry gives.

Nothing here is in `/usr/local`, and nothing sensitive is in `/var/cache`: the
work folder, which holds plaintext file names for the length of a write, stays
in the state folder. (A `/usr/local/bin/tar` is one you built, §5.)

### The archive's own folders

```
/etc/tapectl/
└── config.toml          [paths], [tar], [[backends.lto]], [staging], [defaults], [ops], [[collections]]

/var/lib/tapectl/        the state folder: [paths] state
├── tapectl.db           the catalog (SQLite, WAL mode: tapectl.db-wal / -shm appear while open)
├── keys/                every PRIVATE key: <tenant>-<alias>.age.key, and the .age.pub beside it
├── stage-reports/       stage reports: one text file per stage set (slice sizes and hashes)
├── tmp/                 0700: a write's catalog.db, removed once used (never under staging)
├── locks/               stage-<id>.lock: one lockfile per stage set, held while its stage create runs (`stage clean` reclaims them)
├── rehearsals/          one record per build that has rehearsed green on this host
├── escrow-not-confirmed only while no one has said that a minted secret is on paper (§3, step 5)
├── upgrade-<version>    what the finish of that upgrade did (§10)
├── set-aside-<time>/    only if you moved an archive aside (§3, step 5)
└── tapectl.db.before-schema-<n>   only after an upgrade changed the catalog's schema (§10)

/var/log/tapectl/        the session logs: [paths] logs; and setup.log, always here
```

The state folder is 0700, always. `tapectl.db`, each private key (`.age.key`)
and each stage report are 0600 as well.

Outside those: the **staging folder** (`[staging] directory` in `config.toml`;
ephemeral encrypted slices, re-creatable by `stage create`), the **Heir Kit**
under `/var/cache/tapectl/heir-kit`, and the **backups** (§7).

The database holds public keys and fingerprints only; every secret is a file
under `keys/` (ADR-0009). That is what makes `tapectl.db` safe to copy to a
backup disk and safe to escrow — and it is why a database backup alone does
not bring the keys back (§8).

A single-user home keeps all of it in one folder, as before:
[Configuration, "Where the configuration lives"](configuration.md#where-the-configuration-lives)
has both layouts and how the program finds its archive.

---

## 7. The timers and the operator wrapper

### Who may do what

Three accounts, and no more:

- **root** installs the package and runs the single lines the setup shows you.
  tapectl is never run as root against an archive, and on a host with a system
  config it refuses to be (ADR-0012 items 62 and 213).
- **the service user `tapectl`** owns the catalog, the keys and the logs. It has
  no login shell.
- **operators** are the members of the group `tapectl-ops`. A member reads
  `/etc/tapectl/config.toml` and the session logs, so a plain `tapectl status`
  shows them what is running and how the last sessions ended. Everything else
  goes through the wrapper.

### The wrapper

`/usr/bin/tapectl-op` runs tapectl as the service user, on this host's archive:

```sh
sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml "$@"
```

`tapectl-op audit`, `tapectl-op status`, and so on. It names the config file, so
it never depends on which archive the account would otherwise find. Only when you
name an archive yourself, with `--home` or `--config`, does it leave its own
`--config` out. It drops a `TAPECTL_HOME` of yours.

A **tape command** is the exception: `volume write`, `resume`, `verify`,
`read-slices`, `compact-read`, `init` and
`identify`; `restore unit`, `file`, `volume` and `raw-volume`; `cartridge erase`;
`collection run`; `catalog rebuild`; and `drive poll` and
`eject` (ADR-0012 items 58 and 196). They move or read the tape. The drive wants
an even feed, and a busy host starves it (a write once used 1.505 bytes of tape
per byte of data, #426). A process cannot raise its own priority, so the wrapper raises
it as root and then drops to the service user:

```sh
sudo nice -n -10 ionice -c2 -n0 runuser -u tapectl -- env -u TAPECTL_HOME /usr/bin/tapectl --config /etc/tapectl/config.toml "$@"
```

`-10` and `-c2 -n0` are the defaults. The wrapper carries no values of its own:
it reads `TAPECTL_TAPE_NICE` and `TAPECTL_TAPE_IONICE` from
`/etc/default/tapectl`, which the setup writes at step 6, each time it runs a
tape command. A value it cannot use reaches no command line: the command runs at
normal priority, no password is asked, and one line on stderr says what is wrong
with the file. An empty `TAPECTL_TAPE_NICE` means "never raise". The wrapper finds the command from the first two words that
are not options (`--home X` and `--config X` skip their value), so
`tapectl-op volume info write` — a volume *labelled* `write` — stays at normal
priority, as does everything that is not in the list above. `runuser` gives
tapectl the same user, groups and `HOME` that `sudo -u -H` does, so the command
finds the same archive and the same drive.

`tapectl-drive-poll.service` runs at the same default priority, which systemd
gives it as root before it drops to the service user. systemd takes no priority
from an `EnvironmentFile`, so a host's own values reach that unit through its
generated `10-paths.conf`, which the setup writes together with
`/etc/default/tapectl`. The audit and backup units run at normal priority.

### The sudo question

The wrapper needs two rights, and they are different.

**To run tapectl as the service user.** Step 1 of the setup asks whether
operators may do that without a password. On yes it installs
`/etc/sudoers.d/tapectl-ops`, checked by `visudo -cf`, mode 0440:

```
%tapectl-ops ALL=(tapectl) NOPASSWD: /usr/bin/tapectl
```

It gives the group one program, as one user. That is all of the archive: a member
can run any tapectl command as the service user without a password, a restore, a
key export and an erase included. In effect it is any program as that user, since tapectl
starts the tar its config names and a member can change that. It gives nothing as root. Its reason: the verify that follows
a days-long write must not wait at a password prompt nobody is there to answer.
The package itself installs no sudoers line; on no, every `tapectl-op` command
asks for your password as your host's sudo rules have it.

**To raise a tape command's priority.** That needs **root's** sudo, which the
file above does not give. So `tapectl-op` raises when `sudo -n` allows it, asks
for your password when there is a terminal to ask on, and otherwise runs the
command at normal priority and says so on stderr: `tapectl-op: this tape command
runs at NORMAL priority: raising it (sudo nice ionice runuser) did not work here
without a password`. A hand-typed
`tapectl-op volume verify` therefore prompts for your password if your sudo
ticket is not fresh; run `sudo -v` first when you want it unattended. The
priority helps the drive's feed and is never a reason to fail a write.

### The three scheduled jobs

The package installs them; step 10 of the setup enables the timers. Only the
timers are ever enabled, never a service.

| unit | schedule | runs | exit status |
|---|---|---|---|
| `tapectl-audit.timer` → `tapectl-audit.service` | **weekly**, Monday 09:00, `Persistent=true`, up to 30 min random delay | `tapectl-scheduled-audit.sh`: `tapectl audit`, then `tapectl report verify-status` | 0 clean, 1 warnings (**success** — ADR-0004, advisory), 2 violations (failure), 70 the audit's own error and any other code but 75 no verdict (failure) |
| `tapectl-backup.timer` → `tapectl-backup.service` | **daily**, 03:00, `Persistent=true`, up to 15 min random delay | `tapectl-scheduled-backup.sh`: `tapectl db backup <dir>/tapectl-<UTC stamp>.db`, SQLite-header check on the copy, `tapectl db fsck` on the live catalog, prune to the newest **14** | nonzero if the copy is not a database or fsck found problems |
| `tapectl-drive-poll.timer` → `tapectl-drive-poll.service` | **daily**, 06:30, `Persistent=true`, up to 30 min random delay | `tapectl-scheduled-drive-poll.sh`: `tapectl drive poll` — the drive's log pages and, when a cartridge is loaded, its chip, through `/dev/sg*` only ([operator guide](operator-guide.md#the-daily-drive-poll)) | 0 nothing reported, 1 a raised TapeAlert or an unrecovered error (failure), 75 a tapectl command holds the drive or is writing the catalog (success, nothing read, no ping), any other code no reading, or a reading the catalog could not record (failure) |

The three wrappers are in `/usr/lib/tapectl/`. The audit and backup services run
as the service user with `PrivateDevices=true` (no device node at all), the
drive poll's with `DevicePolicy=closed` and `DeviceAllow=char-sg rw` (every
`/dev/sg*`, whatever its number after a reboot, and no `/dev/nst*`, ever); all
three with `ProtectSystem=strict` and `NoNewPrivileges=true`. The state folder
must be writable even for a read: the database is in WAL mode. The poll needs
the service user in the group that owns the sg node — step 4 (§3) already put it
there.

**The units are the package's, and are never edited.** An upgrade replaces them.
What belongs to this host reaches them in three ways:

- **`/etc/default/tapectl`**, root's, 0644, written by the setup and read by the
  units and by `tapectl-op`:

  ```
  TAPECTL_BACKUP_DIR=/var/backups/tapectl
  TAPECTL_BACKUP_KEEP=14
  TAPECTL_TAPE_NICE=-10
  TAPECTL_TAPE_IONICE=-c2 -n0
  TAPECTL_OPERATOR_SUDO=yes
  TAPECTL_REHEARSE_WORK=/var/cache/tapectl/rehearsal
  TAPECTL_SETUP_ANSWERS=/home/alice/myhost.toml
  ```

  This file is the one place for these values. A drop-in cannot change one:
  systemd lets an `EnvironmentFile=` win over a drop-in's `Environment=` for
  the same name. Change a value by running the setup again with the flag that
  sets it (with your `--answers`; `--backup-dir`, `--backup-keep`, `--tape-nice`, `--tape-ionice`,
  `--operator-sudo` or `--no-operator-sudo`, `--rehearse-work`, `--answers`),
  not by editing the file: the setup writes it again, and names each value it
  would change before it writes (#502).
- **`10-paths.conf`**, one generated drop-in per service in
  `/etc/systemd/system/tapectl-<name>.service.d/`. It holds `ReadWritePaths=`
  and `RequiresMountsFor=` for this host's state, logs, staging and backup
  folders, and in the drive poll's the tape priority. `RequiresMountsFor=` keeps a timer from running against a volume that
  is not mounted. The setup writes these too; do not edit them.
- **your own drop-ins**, below, which neither the package nor the setup touches.

While an upgrade is not finished the three services do not run at all (§10).

**Your own settings go in a drop-in** (ADR-0012 item 191). The healthcheck URLs
(`TAPECTL_HEALTHCHECK_URL` for the audit and the backup,
`TAPECTL_WARNINGS_HEALTHCHECK_URL` for the audit's warnings,
`TAPECTL_DRIVE_HEALTHCHECK_URL` for the drive poll) and
`TAPECTL_BACKUP_INCLUDE_KEYS=1` are settings of yours. Put each in a drop-in for
its service:

```bash
sudo systemctl edit tapectl-backup.service
```

```ini
[Service]
Environment=TAPECTL_HEALTHCHECK_URL=https://hc-ping.com/YOUR-UUID
```

`systemctl edit` writes `/etc/systemd/system/tapectl-backup.service.d/override.conf`
and reloads systemd, and the service's next run uses it. An upgrade, a second
run of the setup and `apt purge` all leave your drop-ins alone.

**The pings.** A scheduled job that fails tells nobody unless its ping is set:
the units carry one, off by default (ADR-0012 item 250). Make four checks at a
healthchecks.io-style service: one for the daily backup, two for the weekly
audit (whether it ran and found no violation, and whether it is clean of
warnings too) and one for the daily drive poll, each with that period and a day
of grace, and give each check an alert that reaches you. Then give each job its
URL in a drop-in of its own:

```bash
command -v curl                        # without it a unit pings nothing, and does not say so
ping_dropin() {
  sudo install -d "/etc/systemd/system/tapectl-$1.service.d"
  printf '[Service]\nEnvironment=%s=%s\n' "$2" "$3" \
    | sudo tee "/etc/systemd/system/tapectl-$1.service.d/$2.conf" >/dev/null
}
ping_dropin backup     TAPECTL_HEALTHCHECK_URL          https://hc-ping.com/BACKUP-UUID
ping_dropin audit      TAPECTL_HEALTHCHECK_URL          https://hc-ping.com/AUDIT-UUID
ping_dropin audit      TAPECTL_WARNINGS_HEALTHCHECK_URL https://hc-ping.com/WARNINGS-UUID
ping_dropin drive-poll TAPECTL_DRIVE_HEALTHCHECK_URL    https://hc-ping.com/DRIVE-UUID
sudo systemctl daemon-reload
```

The drive poll's check is its own, a second check beside the audit's, so a
raised TapeAlert can go red by itself. **A warning is not a failure:** an audit
that only warns (a verify overdue, a stale Heir Kit) pings its first check as
success, and turns the second red until it is clean. The URLs are kept out of an
answers file that is in git. Check that each fired once, with no cartridge you
mean to rehearse on in the drive:

```bash
for u in backup audit drive-poll; do sudo systemctl start "tapectl-$u.service"; done
systemctl list-timers 'tapectl-*'      # three timers, each with a NEXT
```

Each check's page must now show a start and an end. A check that shows only a
start is a job that found the catalog or the drive busy; start it again.

**The backup folder.** Default `/var/backups/tapectl`; the newest 14 copies are
kept. Both are values of `/etc/default/tapectl`: change the folder with
`tapectl setup --system --backup-dir DIR` and the count with `--backup-keep N`
(add your `--answers FILE`, §4).
Private keys are **not** included (issue #40 — a key copy makes the
destination a key-escrow point; `TAPECTL_BACKUP_INCLUDE_KEYS=1` in a drop-in for
`tapectl-backup.service` turns it on for a destination you keep as secret as the
state folder). It belongs on a **second disk** (ADR-0012, item 5): step 3
refuses a folder inside the state folder, and warns and asks once about one on
the state folder's filesystem or disk. The backup job never
makes the folder: one that is missing is most often a disk that is not mounted,
and the job fails and says so.

**The setup never moves the backups by itself** (#502). When a run would change
the backup folder a host already uses, it names both folders first. After a
change, the copies in the old folder stay there, and nothing deletes the oldest
of them any more.

**After a session.** A timer cannot know when a write session ended, and the
ruling asks for a backup "after every session". Start the backup, then write the
Heir Kit again, so that its catalog lists the new tape:

```bash
sudo systemctl start tapectl-backup.service && journalctl -u tapectl-backup.service -n 30
tapectl-op key escrow-kit /var/cache/tapectl/heir-kit --age-dir /usr/lib/tapectl
sudo cp -r /var/cache/tapectl/heir-kit /media/usb/      # the medium that goes in the envelope
sudo cat /var/cache/tapectl/heir-kit/COVER.txt          # the sheet to print
```

`--age-dir` is where the package's `age` is; it is not on `PATH`, and without it
the command refuses rather than make a kit with no `age`. The command closes the
folder to all but the service user each time, so the copy is made with `sudo`. To
let members of `tapectl-ops` read it as step 9 does:

```bash
sudo runuser -u tapectl -- setfacl -R -m g:tapectl-ops:rX /var/cache/tapectl/heir-kit
```

`tapectl-op audit` names a kit that is older than the last sealed tape
(`escrow_kit_stale`).

**During a write session.** A backup may land in the middle of an overnight
`volume write`. Opening the database runs the startup sweep, which leaves
a live session alone: it tells a crashed session from a running one by the
volume's lock, which the kernel releases when a process dies. The backup
itself is a single-step online copy that never blocks the writer. If another
command holds the catalog's write lock longer than the backup will wait,
`tapectl` exits 75 ("catalog busy") and the wrapper logs "catalog busy, no
backup this run" instead of a failure. To move the time, use a drop-in for the
timer, as for the services above: `sudo systemctl edit tapectl-backup.timer`,
then under `[Timer]` an empty `OnCalendar=` line (it clears the unit's own) and
your `OnCalendar=` after it, then `sudo systemctl restart tapectl-backup.timer`.

**Bash completion and the man pages** (ADR-0012 item 211) come with the package,
for `tapectl` and for `tapectl-op`, whose words are tapectl's. A new login shell
completes both commands; `man tapectl-volume-write` reads one page.

Checking: `systemctl list-timers --all 'tapectl-*'`,
`systemctl status tapectl-backup.service`, `journalctl -u tapectl-audit.service -n 50`,
`sudo ls -l /var/backups/tapectl` (the folder is the service user's, 0700, so
a plain `ls` as you is refused).

---

## 8. Getting the catalog back

Three sources, from cheapest to last resort. Which one you take depends on
what you hold, not on how bad the loss is. [Keys and recovery](keys-and-recovery.md#recovery-runbooks)
(runbook C, the catalog gone, and runbook D, a `db backup` copy) is the
procedure; where they differ, the runbooks hold. This is the short form for a
host run by a service user, with the ordering trap spelled out.

**Rule for all three: the archive first, then the keys, then the rows.** `db
import` replaces the *entire* live database, so anything you rebuilt or
registered before importing is gone afterwards.

On a host with a service user the three parts live in two places: the catalog
and `keys/` in the state folder (`/var/lib/tapectl`), and `config.toml` in
`/etc/tapectl`.

### 8a. From a `db backup` copy (the daily timer, §7)

The state folder still exists and holds the keys; only the catalog is damaged or
lost.

```bash
sudo ls -l /var/backups/tapectl/                                # newest tapectl-<stamp>.db (the folder is 0700, the service user's)
tapectl-op db import /var/backups/tapectl/tapectl-20260924T030000Z.db
tapectl-op db fsck                                              # every import is followed by this
tapectl-op audit                                                # what the restored catalog says is overdue
```

`db import` is an ADR-0008 Tier-2 gate: it states that it overwrites the live
database and asks; `-y` answers for a scripted run; `--dry-run` previews. It
runs whatever state the live catalog is in (missing, empty, not a database,
failing its integrity check), so nothing is moved aside first. It checks the
backup before it replaces anything and refuses, by name, one that fails SQLite's
integrity check, one that is not a catalog of tapectl's, and one of a newer schema
than this tapectl's (an older one is migrated by the next command). The catalog
it replaces is kept beside it as `tapectl-replaced-<UTC stamp>.db`, and the
output names it; remove it once the imported catalog has proved itself. The
backup is copied as it is, with no foreign key checked — hence the `fsck`. If
`fsck` reports the integrity check failing, `db fsck --repair` refuses and
deletes nothing: import an older backup instead. A
copy made with `TAPECTL_BACKUP_INCLUDE_KEYS=1` has a `tapectl-<stamp>.keys/`
folder beside it; copy its files into `/var/lib/tapectl/keys/` (owner `tapectl`,
mode 0600) if the state folder's own `keys/` is what was lost.

**An older backup forgets what happened after it.** A volume retired, erased or
quarantined since the backup counts as a live copy again: the import lists those
it can see before it asks, and `audit` names them until `db settle-import`. And a tape written since is unknown to the catalog, so a snapshot made
before that tape is rebuilt can take a version number the tape already holds for
other content. Before any `snapshot create`, `stage create`, `collection run`,
`unit remove`, `volume retire` or `cartridge erase` (hold any scheduled `collection run`
until it is done): rebuild from every tape written
or changed since the backup (`catalog rebuild --from-volume`), and give up
again every volume given up since (`volume retire <label>`; a full `volume
verify <label>` for one that had been quarantined). The steps, and how the
kept `tapectl-replaced-<UTC stamp>.db` lists those volumes, are in
[Keys and recovery, runbook D](keys-and-recovery.md#d-restore-the-catalog-from-a-db-backup-copy).

### 8b. From the Heir Kit

The host is gone. You hold the printed cover sheet (escrow public key, the
hand-written secret) and the kit's `catalog.db.age`. In this order:

1. Make an archive that carries the **original** escrow identity. Install the
   package (§2), put `config.toml` back as `/etc/tapectl/config.toml` if a copy
   survived (§9, step 2: change its folders to this host's), and run the setup with the public key derived from the
   hand-written secret (`age-keygen -y escrow.key > escrow.pub`; its `sha256sum`
   is the sheet's FINGERPRINT):

   ```bash
   tapectl setup --system --escrow-public-key /path/to/escrow.pub --through host-values
   ```

   `--through host-values` stops the setup after step 6 and says what is next.
   Steps 7 and 8 would add locations and tenants, and mint tenant keys, in a
   catalog that the import of step 3 replaces. The setup is finished by running
   it again without `--through`, which step 5 below does.
2. Put the private keys back into `/var/lib/tapectl/keys/` (owner `tapectl`,
   mode 0600) from a copy of the state folder (§9). The
   kit does **not** contain them: the database stores public halves only. If
   no copy exists, the escrow secret still opens every tape (it is a recipient
   of every slice), so the data is recoverable — through `RESTORE.sh --key`
   or `catalog rebuild --key <escrow secret file>` and then `restore unit --key <escrow secret
   file>` — but the tenants' own key
   files are not, and new tapes for those tenants will be encrypted to keys
   you generate afresh.
3. Decrypt and import the bundle, then fsck. Run this in the folder that holds
   the kit's `catalog.db.age`. The service user cannot read your home, and
   `db import` reports a file it cannot reach as `import source not found`,
   so the decrypted copy goes to it through its own folder:
   ```bash
   /usr/lib/tapectl/age -d -i escrow.key -o catalog.db catalog.db.age      # escrow.key: the secret, alone on one line
   sudo install -o tapectl -g tapectl -m 0600 catalog.db /var/lib/tapectl/catalog-import.db
   tapectl-op db import /var/lib/tapectl/catalog-import.db
   tapectl-op db fsck
   sudo rm /var/lib/tapectl/catalog-import.db
   shred -u catalog.db                                          # the whole catalog, in the clear
   ```
   The import names the kit's volumes as ones it cannot judge: the catalog step 1
   made has no record of them, so whether one was retired, erased or quarantined
   since the kit was made only your own record says. Each counts as a copy. After
   step 4, give up again what is gone (`tapectl-op volume retire <label>`), then say
   that you have looked: `tapectl-op db settle-import`. `audit`
   warns until then.
4. Rebuild the tapes sealed after the kit was made. The imported catalog has
   no row for them, so neither `volume list` nor `audit` can name them; the
   shelf is the list. The simplest route is `catalog rebuild --from-volume
   --device <by-id> --key <operator or escrow secret key> [--label <L>]` on
   **every** cartridge you hold, once each, any order: it inserts what is
   missing, and changes a row it finds only to bind the cartridge (recording a
   chip serial the row lacked), to mark a volume displaced by a re-initialised
   cartridge `erased`, or, with the escrow key, to attest escrow coverage —
   printing a line for each ([Keys and recovery](keys-and-recovery.md), runbook C,
   step 7). Running it on a cartridge the catalog already has is safe. The narrower route: `volume list` shows every
   volume the kit's catalog knew (the cover sheet's "Sealed cartridges known
   at generation time" counts the sealed ones), `volume identify --device
   <by-id>` prints the label of the cartridge that is loaded, and only the
   cartridges missing from the list need the rebuild.
5. Finish the install: run `tapectl setup --system` again, with the host's
   answers file if it has one. It finds the locations, tenants and collections
   of the imported catalog and `config.toml`, writes a new Heir Kit (step 9),
   enables the timers and offers the rehearsal. Until the kit is regenerated,
   what `audit` says about the kit on this catalog (`escrow_kit_stale`,
   `escrow_kit_missing`) is not a list of tapes to rebuild: the kit's catalog
   was copied before the kit recorded its own generation, so the imported
   catalog measures against the kit *before* this one (or, for a first kit,
   against none), and its stale count can include tapes it already lists.
6. Destroy the typed secret: `shred -u escrow.key`. The escrow secret must not
   stay on a machine; keep `escrow.pub`, its public half (runbook C, step 10).

### 8c. From the tapes alone

No state folder, no kit, but a key that opens the operator envelope — the
operator's or the escrow secret — and the cartridges. The rebuild does not
recover the escrow *identity* from the tape; it compares what it finds against
the one the catalog has registered, so register it first:

- you hold the escrow **secret**: its public half is
  `age-keygen -y escrow.key > escrow.pub` (age 1.3 or later);
  give it to the setup with `--escrow-public-key`, as in 8b, step 1;
- you hold only the operator key and do not know the escrow public key: the
  archive is made without an escrow identity, `tapectl setup --system
  --no-escrow --through host-values` (the flag is taken on the command line
  only), and `tapectl-op key import --escrow escrow.pub` adopts it the day you
  find it (it refuses only while one is already registered; so does a later run of
  the setup with `--escrow-public-key`). Until then nothing is staged or written,
  and escrow
  coverage cannot be confirmed for anything, and `audit` does **not** say so:
  with no escrow identity registered it skips its escrow checks, so a clean
  `audit` says nothing about escrow, and `catalog locate` shows `-` in its Escrow
  column ([Keys and recovery](keys-and-recovery.md), runbook C, step 3).

Either way stop the setup after step 6 (`--through host-values`), as in 8b:
the rebuild brings the tenants and locations back.

Then `catalog rebuild --from-volume --device <by-id> --key <key>` per
cartridge, and `tapectl setup --system` once more to finish the install. A tenant with only their tenant key needs no catalog at all:
`tapectl volume identify --device <by-id>` and the tape's own `RESTORE.sh`
(operator guide, "If you hold a tenant key").

When the rebuilds are done, `shred -u escrow.key` if you typed the escrow secret
into one: it must not stay on a machine.

---

## 9. Moving to a new host

What travels is the **state folder** (the catalog and the keys) and
**`config.toml`**. What does not travel is everything that is a fact about the
old host.

**Copy** — with no tapectl running (WAL sidecars; stop the timers and check that
no `volume write` is in flight), preserving ownership:

```bash
# old host
sudo systemctl stop tapectl-audit.timer tapectl-backup.timer tapectl-drive-poll.timer
sudo tar -C /var/lib -cpf /media/usb/tapectl-state.tar --exclude='tapectl/staging/*' tapectl
sudo cp -p /etc/tapectl/config.toml /media/usb/config.toml
# the Heir Kit's media and the paper stay yours either way
```

A host that names its own state folder (`[paths] state`) gives `tar` that
folder's parent and name in place of `/var/lib` and `tapectl`. The `--exclude`
leaves out the contents of a staging folder inside the state folder: after a
write it holds that tape's encrypted slices, up to a full tape's worth. A
staging folder elsewhere is not in the tarball at all.

Treat that tarball as the keys themselves: it is every private key in the
archive. Wipe the medium when the move is done.

**Do not copy**: the staging folder (ephemeral; re-stage), the logs,
`/etc/default/tapectl` and the drop-ins (the setup writes them for the new
host), the ACLs (per filesystem), the group memberships, and `device_sg`
(derived; nothing to copy).

**On the new host:**

1. Install the package (§2). It makes the service user (its uid may differ;
   ownership is fixed in the next step) and the empty folders.
2. Put the state folder and the config in place, before the setup runs:
   ```bash
   sudo tar -C /var/lib -xpf /media/usb/tapectl-state.tar      # over the empty folder the package made
   sudo chown -R tapectl:tapectl /var/lib/tapectl
   sudo chmod 0700 /var/lib/tapectl
   sudo install -o tapectl -g tapectl-ops -m 0640 /media/usb/config.toml /etc/tapectl/config.toml
   ```
   `config.toml` still names the old host's places. If the new host's state,
   logs or staging folders are elsewhere, change `[paths]` and
   `[staging] directory` in the file now, by hand, to where you put them. Make a
   logs or staging folder that is named there and is not on this host:
   the setup does not make a folder again that the host already names.
   ```bash
   sudo install -d -m 0700 -o tapectl -g tapectl /srv/scratch/tapectl/staging
   ```
3. Run `tapectl setup --system`, with this host's answers file if it has one.
   Step 1 adds you to the group and asks the sudo
   question; step 3 checks the folders and writes the drop-ins and
   `/etc/default/tapectl`, with `--backup-dir` on the new host's second disk;
   step 4 adds the service user to the drive's group; step 5 finds the archive
   initialised; step 8 proves each collection's grants again and offers them
   where the service user cannot read the root (ACLs do not travel with a copied
   tree); step 9 writes a kit; step 10 enables the timers; step 12 offers the
   rehearsal.
4. Check it, and rehearse on this host:
   ```bash
   tapectl-op config check
   tapectl-op db fsck
   tapectl-op audit
   tapectl rehearse --device /dev/tape/by-id/scsi-<SERIAL>-nst
   ```
   A rehearsal record that came inside the state folder names the old host, so
   it does not count here. This host's drive and tools have proved nothing yet.

The escrow identity travels inside `tapectl.db` and needs nothing from you;
the escrow *secret* is on paper only and is not in the tarball.

---

## 10. Upgrading in place

An upgrade keeps the state folder, the keys, the catalog, `config.toml` and the
tapes. The package is replaced, and you finish the upgrade with `tapectl setup
--system`. Three parts share the work (ADR-0012 item 192, as 2.6.0 recasts it):

- **the package refuses** an upgrade that is not safe to begin;
- **the program copies its catalog** before it changes the catalog's schema;
- **the setup finishes**: the checks, the rehearsal, the Heir Kit, the timers.

`<old>` and `<new>` below are the two versions, such as `2.6.0` and `2.6.1`.

**Before you start.**

- **Work inside tmux.** The rehearsal runs for minutes, and a dropped session
  stops the finish there. Running the setup again goes on from where it stopped.
- **Have a test cartridge at hand** for the rehearsal: one this catalog has never
  seen, which it erases (§3, "The rehearsal").
- **Have the Heir Kit's media at hand** for the new kit.
- **Read the notes** of the new release, and keep the old release's `.deb`: it
  is the way back.
- **Finish every write first**, with the old program: `tapectl-op volume resume
  <label>`, or `tapectl-op volume abort <label>`. `tapectl-op status` names an
  interrupted one.
- You can skip releases from 2.6.0 on: a release contains the ones before it,
  and the finish shows the "Upgrading" notes of every release after yours.

**1. Download and check the new package** (§2).

**2. Install it:**

```bash
sudo apt install ./tapectl_<new>_amd64.deb
```

Before anything is replaced, while the old program is still installed, the
package checks the host. It refuses, with a message that says why and what to
type, and leaves the host as it was (the timers running again):

- **a downgrade**: `<new>` is older than what is installed. The way back below
  is the one exception, and it is asked for by name;
- **a tapectl job running**: a tapectl process of the service user, or one of
  the three services active. Wait for it, and install again;
- **an interrupted write session.** It asks the old program, as the service
  user. Finish the session first: nothing gets past this one;
- **the catalog busy.** Another command is writing it. Install again when it is
  done;
- **the old program cannot say** whether a session is open, a damaged catalog
  most often. Better no upgrade than one over an open session. When you know that
  none is open, root's word lets this one install go on:

  ```bash
  sudo touch /etc/tapectl/allow-unread-session
  ```

  The install takes the word back.

A host whose setup never made its archive has no session to finish, and is
upgraded without the word.

When all pass, it stops the three timers, leaves the file
`/etc/tapectl/upgrade-pending` (the old version, the new, the time), and
installs. While that file is there no scheduled job runs, so none of them is the
first to open the catalog with the new program. It asks no question, makes no
backup and touches no tape. It names each of its unit files that somebody
changed by hand, since those changes are gone. It ends with
`upgrade not finished: run tapectl setup --system`. Installing the version that is
already there again leaves no mark and asks nothing of you.

**3. Finish it:**

```bash
tapectl setup --system --answers /path/to/myhost.toml
```

On a host installed without an answers file, leave `--answers` out. On a host
with `upgrade-pending` the setup does these nine parts instead of its thirteen
steps, each skipped when an earlier run already did it. A part that fails stops
the run, and the next run goes on there. An escrow secret that is not confirmed
on paper is asked about before the first part.

| Part | What it does |
|---|---|
| 1 | Shows the "Upgrading" section of every release after `<old>` up to `<new>`, from `/usr/share/tapectl/releases/`: what only that release asks (a config key, a tool), done by you. It asks whether that is done; Enter goes on |
| 2 | The first open, on purpose: `config check`, then `db fsck`. The schema must be this release's, and the copy from before the schema change is named. A config key this version refuses stops the run here, with the notes named: fix the key and run the setup again |
| 3 | Writes the drop-ins and `/etc/default/tapectl` again for this host's values. A value it would change is named first (#502) |
| 4 | Look: `status`, `audit`, `report failed-stages` |
| 5 | Offers the rehearsal on a test cartridge (§3, "The rehearsal"). A rehearsal that is not green stops the finish. One you decline does not: the finish says at its end that this build has no green rehearsal on this host, and `tapectl-op status` goes on saying so |
| 6 | The Heir Kit again, with this version's program |
| 7 | A catalog backup made by the new program, into the backup folder. The part says whether a copy was really written. The copy from before a schema change goes there too, as `tapectl-pre-<new>.db`, which the daily job never removes |
| 8 | Prints the way back for this host |
| 9 | Removes `upgrade-pending` and starts the timers |

The record of what each part did is `<state>/upgrade-<new>`. Until the finish is
done, `tapectl-op status` says that the upgrade from `<old>` to `<new>` is not
finished, that no scheduled job runs until it is, and names the command. The run
ends after part 9. Run the setup once more, when you like, to have its thirteen
steps checked.

After part 6, print the new `COVER.txt`, put the new `catalog.db.age`,
`RESTORE.sh`, `tapectl-<new>` (and the kit's `age`, `age-keygen` and
`age-LICENSE`) on the media in each envelope
([Keys and recovery, "The Heir Kit"](keys-and-recovery.md#the-heir-kit)), and
destroy the sheets they replace: an older kit's tapectl may refuse the tapes the
new one writes.

**The copy before a schema change.** When a release changes the catalog's
schema, the new program's first open of the catalog first writes a whole copy
beside it, `tapectl.db.before-schema-<n>` (`<n>` is the schema version the
catalog had), and says so on stderr and in the session log. It is the same copy
`db backup` makes. If the copy cannot be written, the command stops before it
changes anything. One that is there already and less than an hour old is kept,
and its age is said; an older or damaged one is taken again. So an upgrade by
package, by tarball or by hand has the same way back. Each release's notes say
whether it changes the schema.

**There is no downgrade past a schema change, except by that copy.** An older
program refuses a catalog that is ahead of its own.

**Rolling back.** The way back is the previous release's package, from its
release page. It brings the old units and the old wrapper back with the old
program, so no scheduled job is left calling a spelling the old program does not
have. Part 8 prints these lines with your host's paths. Get the old package and its
`.sha256` from its release page first:

```bash
sha256sum -c tapectl_<old>_amd64.deb.sha256
sudo touch /etc/tapectl/allow-downgrade
sudo apt install ./tapectl_<old>_amd64.deb
tapectl-op db import /var/lib/tapectl/tapectl.db.before-schema-<n>   # only if <new> changed the schema
tapectl-op db fsck
tapectl setup --system --answers /path/to/myhost.toml
```

`allow-downgrade` is the word that lets the package go back one time. It counts
only when root made it, and the install removes it. When `apt` itself refuses to
go back a version, give it `--allow-downgrades`. On a tarball host the third line
is `sudo ./tapectl-<old>-x86_64-linux/install.sh`. Import the copy only if the schema changed: whatever the
catalog recorded after that copy is lost, and the old program may refuse a tape
the new one wrote in between. If a tape was written, or a volume retired, erased
or quarantined, in between, §8a's "An older backup forgets" applies before
anything else is run. The setup at the end finishes the install of `<old>` as it
finishes an upgrade, and starts the timers. 2.6.0 is the first package, so there
is no older one to go back to from it.

**A tarball host** upgrades the same way: unpack the new tarball and run its
`install.sh`, which makes the checks above, then finish with the setup.

**A single-user home** is not upgraded this way: it has no package. Its route is
[Quick start, "Upgrading"](quick-start.md#upgrading).

### A host the old script installed

2.6.0 does not take over a host that the shell installer of 2.5.0 or earlier
set up. The package refuses to install beside that installer's files and names
this section. Which of the two ways below applies depends on the version that is
installed.

**From 2.2.0 to 2.5.0: move the host by hand, once.** The archive, its keys and
its tapes are kept. Read all of it before you type the first line. The lines
assume the old script's own places: the program in `/usr/local/bin`, the archive
in `/var/lib/tapectl/.tapectl`. For a host with other places, change `OLD` and
the backup folder in them.

1. End every write, and back up the catalog, with the installed program:

   ```bash
   tapectl-op status                              # names an interrupted write: resume or abort it first
   tapectl-op db backup /var/backups/tapectl      # the folder the daily backup uses on this host
   ```

2. Write down your own unit settings. The old uninstall removes the units' drop-ins
   with them, a ping URL among them:

   ```bash
   systemctl cat tapectl-audit.service tapectl-backup.service tapectl-drive-poll.service
   ```

3. Stop the timers, and check that nothing of tapectl is running. The last line
   must print nothing:

   ```bash
   sudo systemctl disable --now tapectl-audit.timer tapectl-backup.timer tapectl-drive-poll.timer
   pgrep -a -u tapectl
   ```

4. Remove the old units, wrappers and programs, with their man pages and
   completion. The first five are what the package refuses to install beside. The
   others would be found before the package's:

   ```bash
   sudo rm -f /usr/local/bin/tapectl /usr/local/bin/tapectl-op
   sudo rm -rf /usr/local/lib/tapectl
   sudo rm -rf /etc/systemd/system/tapectl-audit.* /etc/systemd/system/tapectl-backup.* /etc/systemd/system/tapectl-drive-poll.*
   sudo rm -f /etc/tmpfiles.d/tapectl.conf
   sudo rm -f /usr/local/share/man/man1/tapectl.1 /usr/local/share/man/man1/tapectl-*.1
   sudo rm -f /usr/local/share/bash-completion/completions/tapectl /usr/local/share/bash-completion/completions/tapectl-op
   sudo systemctl daemon-reload
   hash -r
   ```

   The archive, the backups, the account and the groups stay. So do the old
   sudoers rule `/etc/sudoers.d/tapectl-operator`, which step 1 of the setup
   offers to remove, and an `age` in `/usr/local/bin`, which is yours to keep.

   The programs the old script replaced stay too, each as
   `/usr/local/bin/tapectl-<version>`; the package installs beside them. List them
   with `ls /usr/local/bin/tapectl-*`, and remove by its full name each one you no
   longer want. Keep `tapectl-1.9.2` for as long as a Layout 2 tape of yours is
   unread: no 2.x release reads one.
5. Install the package (§2).
6. Give `/etc/tapectl` to the service user, and move `config.toml` there with a
   `[paths]` table that names the old home as the state folder and
   `/var/log/tapectl` as the logs folder. Then remove the old home pointer: the
   setup refuses to touch a pointer that names an archive, so this one is yours
   to remove:

   ```bash
   OLD=/var/lib/tapectl/.tapectl
   sudo chown tapectl:tapectl-ops /etc/tapectl
   sudo chmod 2750 /etc/tapectl
   sudo install -o tapectl -g tapectl-ops -m 0640 "$OLD/config.toml" /etc/tapectl/config.toml
   printf '\n[paths]\nstate = "%s"\nlogs = "/var/log/tapectl"\n' "$OLD" | sudo tee -a /etc/tapectl/config.toml >/dev/null
   sudo rm "$OLD/config.toml" /etc/tapectl/home
   ```

7. Close the old home. The old script left it open to `tapectl-ops`, for the
   logs; the state folder is the service user's alone now:

   ```bash
   sudo chown tapectl:tapectl "$OLD"
   sudo chmod 0700 "$OLD"
   tapectl-op config check
   tapectl-op db fsck
   ```

   `config check` begins with `home:` and the old home's path, and says that
   `/etc/tapectl/config.toml` places it. The old home is the service user's own
   `~/.tapectl`. The program refuses an account that has both a `~/.tapectl` of its
   own and the system config, but not when the two are one folder, as here. The
   session logs written from now on go to `/var/log/tapectl`; the old ones stay in
   `$OLD/logs`.
8. Run the setup, first as a dry run. Give it the backup folder the old install
   used, so the copies there go on being pruned:

   ```bash
   tapectl setup --system --backup-dir /var/backups/tapectl --dry-run
   tapectl setup --system --backup-dir /var/backups/tapectl
   ```

   It finds the archive, its drive, its locations, tenants and collections done,
   and writes the drop-ins and `/etc/default/tapectl`. A folder whose owner or mode
   is not what the package gives is named with the lines that correct it: type
   them, and run the setup again. Put your ping drop-ins back (§7), and rehearse:
   this is a new build. The Heir Kit is written again with this version's program.
9. Check it (§12). Delete the old checkout when you no longer want its history.

There is no way back in place from this move. What there is, is the backup of
step 1, the untouched keys in the old home, and the old release's program, which
opens the catalog: 2.6.0 changes no schema.

**From 1.x, 2.0 or 2.1: a fresh start.** There is no upgrade from a release
before 2.0.0 (ADR-0012 item 258(c)): 2.0.0 reads and writes Layout 3 and one
baseline schema only. And there is none from 2.0 or 2.1 (item 337): their homes
hold X25519 tenant, operator and escrow keys, every release from 2.2.0 writes
only to post-quantum keys, and no command replaces an escrow identity. A Layout 2
tape is read with tapectl 1.9.2 or with its own `RESTORE.sh`; every later tape
is still read by this release and by its own `RESTORE.sh`. In this order
(ADR-0012 items 244, 245, 269, 337):

1. Do steps 3 and 4 above, and remove the old pointer:
   `sudo rm -f /etc/tapectl/home`. The setup refuses while it names a folder with
   an archive in it.
2. Build the host's tar if its own is below the floor (§5).
3. Move the old home, the old backups and the old staging aside, to names the
   setup will not use: a 1.x catalog
   is refused, a 2.0 or 2.1 one is read but never written from. Keep tapectl
   1.9.2 for as long as a Layout 2 tape of yours is unread.
4. Every key is new, the escrow included (item 336 retires the old escrow paper;
   keep it with the old tapes, which it still opens). Delete the units'
   `.tapectl-unit.toml` dotfiles, so that `collection sync` mints new unit
   identities.
5. Install the package and run the setup, at a terminal, with paper ready for the
   new secret:

   ```bash
   tapectl setup --system --mint-escrow
   ```

   A cartridge of an older layout in the drive is refused by `volume init` when
   you write the first tape. `tapectl-op cartridge erase` erases it: type its
   label. Nothing of it is read.

`docs/handoff.md` is this path on home2.

`scripts/upgrade-mhvtl.sh`, the harness that proves an upgrade on a virtual tape
library, installs one package and upgrades it to the next. 2.6.0 has no
predecessor it upgrades from, as 2.0.0 and 2.2.0 had none, so the harness runs
from release to release again from 2.6.1.

---

## 11. Uninstall

Two layers. The package takes off what the package and the setup put on; the
rest holds your archive and is deliberate, by hand, in this order.

```bash
# 1. the package: stops and disables the three timers, removes the program, the
#    wrapper, the units, the scheduled wrappers, the man pages and the completion.
#    Refused while one of the three jobs is running.
sudo apt remove tapectl

# 2. what the setup generated: /etc/default/tapectl, the 10-paths.conf drop-ins,
#    /etc/sudoers.d/tapectl-ops, /var/cache/tapectl (the Heir Kit's files on disk
#    and the rehearsal's homes) and /run/tapectl. It prints the lines below.
sudo apt purge tapectl
```

On a tarball host the unpacked tarball's `sudo ./uninstall.sh` does the first, and
`sudo ./uninstall.sh --purge` both.

A write or a restore you started yourself is not looked for: end it first.

`apt purge` **leaves** `/etc/tapectl`, `/var/lib/tapectl`, `/var/log/tapectl`,
the backups, the staging folder, the user and the groups. The state folder holds
the only private keys.

```bash
# 3. your own drop-ins (a ping URL, a timer time)
sudo rm -rf /etc/systemd/system/tapectl-*.service.d /etc/systemd/system/tapectl-*.timer.d
sudo systemctl daemon-reload

# 4. the ACL grants on every unit tree (per tree; -b strips ALL ACLs from the
#    tree — use -x u:tapectl to remove only tapectl's entries). Do this before
#    step 8: once the user is gone the entry shows as a bare uid and u:tapectl
#    no longer names it.
sudo setfacl -R -n -x u:tapectl /data/alice/photos
sudo setfacl -R -n -d -x u:tapectl /data/alice/photos
#    folders above got a traverse-only entry, and so did each folder above a
#    state, logs, staging or backup folder the service user could not enter, and
#    above the logs one for the operators. -n leaves the masks as they are:
sudo setfacl -n -x u:tapectl /data/alice /data
sudo setfacl -n -x g:tapectl-ops /srv/archive       # the folders above the logs, where step 3 set it
#    the unit dotfiles, if the trees are leaving tapectl for good:
sudo find /data -name .tapectl-unit.toml -delete

# 5. the staging folder (encrypted slices only; nothing here is the sole copy
#    of anything). [staging] directory names it
sudo sed -n '/^\[staging\]/,/^\[/s/^directory *= *//p' /etc/tapectl/config.toml
sudo rm -rf /srv/scratch/tapectl/staging   # the folder printed above

# 6. the logs
sudo rm -rf /var/log/tapectl

# 7. the backups — ONLY once you hold a Heir Kit or another catalog copy you trust
sudo rm -rf /var/backups/tapectl

# 8. the config, then the state folder — it holds every private key; the Heir
#    Kit and the paper are what remain of the archive's identity after this —
#    then the service user and the groups
sudo rm -rf /etc/tapectl
sudo rm -rf /var/lib/tapectl
sudo userdel tapectl          # out of tape and tapectl-ops with it
sudo groupdel tapectl-ops

# optional, and left alone by everything above: a tar you built
# (/usr/local/bin/tar), the packages apt installed with tapectl
```

A host that names its own state or logs folder removes those in place of
`/var/lib/tapectl` and `/var/log/tapectl`, and still removes those two: the
package made them, and `setup.log` is in the second. The PRINTED, sealed Heir Kit is the
artifact; the files under `/var/cache/tapectl/heir-kit` were its source.

Tapes are not affected by any of this. A sealed volume is self-describing: with
`mt`, `dd`, `age` (1.3 or later for a tape 2.2.0 wrote), `tar`, a few more coreutils (File 1 lists them; `gzip`, `xz` or `zstd` for a unit stored compressed) and a key,
`RESTORE.sh` off the tape restores it on a machine that has never seen tapectl (operator guide, "Disaster Recovery").

---

## 12. After an install — the five-minute check

```bash
tapectl --version                                   # note it; a rehearsal is per build
tapectl-op config check                             # config loads; the layout and its folders; the two device nodes name one drive
tapectl-op db fsck
tapectl-op audit                                    # 0 clean, 1 warnings, 2 violations — all fine on day one
tapectl-op status                                   # what is owed: a rehearsal, an escrow secret not confirmed, an upgrade not finished
tapectl status                                      # as a member of tapectl-ops, without sudo: the sessions
systemctl list-timers --all 'tapectl-*'             # the three timers, next elapse shown
sudo systemctl start tapectl-drive-poll.service && journalctl -u tapectl-drive-poll.service -n 20
sudo systemctl start tapectl-backup.service && sudo ls -l /var/backups/tapectl
```

Then one copy that neither the daily backup nor the Heir Kit makes: the private
keys, off this machine, with the config beside them. Write it to a medium that you
keep as safe as the escrow paper, and again
after each `key rotate` or `tenant add`
([What your backups contain](keys-and-recovery.md#what-your-backups-contain)). The
medium is ext4 or xfs, so that it keeps owners and modes, and is mounted by root,
here at `/media/usb`. The service user needs a folder of its own on it:

```bash
sudo install -d -m 0700 -o tapectl -g tapectl /media/usb/tapectl
tapectl-op db backup /media/usb/tapectl/tapectl.db --include-keys
sudo cp /etc/tapectl/config.toml /media/usb/tapectl/
```

An existing backup file is never overwritten: the next time, give it another name.
