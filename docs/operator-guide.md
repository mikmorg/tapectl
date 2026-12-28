# tapectl Operator Guide

This is the manual for running an installed tapectl: registering what you want
archived, writing it to tape, keeping enough copies in enough places, checking
that they are still readable, and getting data back. It is organised by task,
and each section shows the command and, where it helps you recognise success,
the output a real session printed.

**Where else to look.** Installing tapectl on a machine is
[install.md](install.md) — this guide assumes an install already exists. The
vocabulary (unit, snapshot, stage set, volume, cartridge, copy, escrow
recipient, …) is explained in [concepts.md](concepts.md); every
`config.toml` key is in [configuration.md](configuration.md); keys, the escrow
secret, the Heir Kit and recovery are gathered in
[keys-and-recovery.md](keys-and-recovery.md); error messages and what to do
about them are in [troubleshooting.md](troubleshooting.md). For a first guided
pass through the whole cycle, read [walkthrough.md](walkthrough.md). Every flag
of every command is in the [command reference](cli/README.md). The index of all
documentation is [docs/README.md](README.md).

> [!NOTE]
> Commands are written `tapectl …`. An install made from the package with
> `tapectl setup --system` runs tapectl as a dedicated service user, `tapectl`,
> so on such a machine type the same command as `tapectl-op …` (the installed
> wrapper) or `sudo -u tapectl -H tapectl …`. With one drive configured, tapectl
> finds it, so the examples leave `--device` out ([when it is
> needed](#configure)). Where a drive is named for `mt` or another tool, or in
> [Disaster Recovery](#disaster-recovery), the examples write it as
> `TAPE=/dev/tape/by-id/scsi-<SERIAL>-nst`; `ls -l /dev/tape/by-id/` shows
> yours. `/dev/nstN` numbers are not stable across reboots, so never use them
> in scripts.

## Contents

- [Initial Setup](#initial-setup)
  - [The service user](#the-service-user)
  - [Initialize tapectl](#initialize-tapectl)
  - [Configure](#configure)
  - [Working on a different archive](#working-on-a-different-archive)
- [Day-to-Day Operations](#day-to-day-operations)
  - [Status: where things stand](#status-where-things-stand)
  - [A typical write session](#a-typical-write-session)
  - [Watching a long operation: progress and the session log](#watching-a-long-operation-progress-and-the-session-log)
  - [Watching from another account](#watching-from-another-account)
  - [Register units](#register-units)
  - [Adding a collection](#adding-a-collection)
  - [Archive to tape](#archive-to-tape)
  - [A quiet host while the tape runs](#a-quiet-host-while-the-tape-runs)
  - [Check what's pending](#check-whats-pending)
  - [Restore](#restore)
  - [Search the catalog](#search-the-catalog)
- [Safety Operations](#safety-operations)
- [Policy and Compliance](#policy-and-compliance)
  - [Scripting against tapectl](#scripting-against-tapectl)
- [Warehouse Copies (Cold Cloud)](#warehouse-copies-cold-cloud)
- [Cadence](#cadence)
- [Compaction](#compaction)
- [Cartridge Tracking](#cartridge-tracking)
- [Key Management](#key-management)
- [Database Operations](#database-operations)
- [Disaster Recovery](#disaster-recovery)
- [Multi-Tenant Setup](#multi-tenant-setup)
- [Testing with a virtual tape library](#testing-with-a-virtual-tape-library)

## Initial Setup

> [!IMPORTANT]
> One drive on your own account: run `tapectl setup` from the
> [Quick start](quick-start.md). A host run by a service user, like home2:
> install the package and run `tapectl setup --system`. It does everything in
> this section interactively, in order, explains each step, detects what is
> already done, and rehearses on a test cartridge before your first real write.
> [install.md](install.md) is its runbook: what each step creates on the host,
> how to run it again, move to a new host and uninstall. The text below
> summarises what the result looks like, for reference.

### The service user

A production install runs tapectl as a dedicated nologin account, `tapectl`,
not as your login. The reason is what the tapectl home holds — the operator
private key, every tenant private key, the catalog: under its own account
those files share a folder with nothing else, closed to every other account,
and the systemd timers get the fixed `User=` they need. Tenants are key domains, not Unix accounts; one service
user reads every tenant's data and encrypts each to its own key.

The package creates the account (home `/var/lib/tapectl`, which is also the
state folder: the catalog and the keys) and installs the wrapper
`/usr/bin/tapectl-op`; the setup adds the account to the group that owns the
drive nodes and gives it the staging directory. The wrapper is
`sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml "$@"` —
except that a tape command
(`volume write`, `resume`, `verify`, `cartridge erase`, `collection run`, …)
runs at raised CPU and I/O priority, raised as root and then dropped to the
service user ([install.md §7](install.md#7-the-timers-and-the-operator-wrapper)).
The package also gives both `tapectl` and `tapectl-op` bash completion, so a
command typed through the wrapper completes as one typed as yourself.
A restore destination
must be writable by `tapectl`; restore itself needs no root (tar extracts as the
account that runs it), and restored files are owned by the service user.
A single-user machine needs no service user: `tapectl setup`, without
`--system`, keeps a run-as-yourself layout ([Quick start](quick-start.md)).

The service user needs **read** on every tree it archives and **write** on
each unit's top directory (for the `.tapectl-unit.toml` dotfile). The setup
grants this, after one yes, for the collections you name then. For a tree you add later,
`tapectl-op collection add` checks it as the service user and, when it cannot
read or write what it must, prints the POSIX ACL lines (package `acl`) that
grant it and adds nothing, since it cannot grant them itself
([Adding a collection](#adding-a-collection)). For a single unit, the same
lines by hand:

```bash
sudo setfacl -R -m u:tapectl:rX /data/alice/photos      # read the whole tree
sudo setfacl -R -d -m u:tapectl:rX /data/alice/photos   # files created later inherit it
sudo setfacl -m u:tapectl:rwX /data/alice/photos        # write the dotfile at the top
sudo setfacl -m u:tapectl:x /data /data/alice           # traverse each ancestor
```

### Initialize tapectl

`tapectl setup --system` runs this for you at its step 5, as the service user;
by hand it is:

```bash
tapectl init --operator mike
```

`--operator` names the **operator tenant**, a label in the catalog, not a Unix
account. It defaults to your login name, except under a system account — the
`tapectl` service user, or root — where `init` refuses without it rather than
name the operator after the account. `init` creates
that tenant with a primary and a backup key, so do not `tenant add` it
afterwards — that fails because the name is taken. It also creates the
database, the config file, the `keys/` directory, and the permanent **escrow
recipient**, whose secret it prints exactly once. The secret line below is a
placeholder; your terminal shows the whole secret there:

```text
================================================================================
  ESCROW IDENTITY GENERATED -- THIS SECRET IS SHOWN EXACTLY ONCE, RIGHT NOW
================================================================================
  ...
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

tapectl initialized at ~/.tapectl
  operator: mike
  database: ~/.tapectl/tapectl.db
  config:   ~/.tapectl/config.toml
  escrow:   age1pq1tr9fyrxtcst048g5zkhe<the rest of the key>
            FINGERPRINT <64 hexadecimal digits>
            (the SECRET was printed above — transcribe it now onto paper and check it with `age-keygen -y | sha256sum`; ADR-0005)
  tar:      tar (GNU tar) 1.35 (found at /usr/bin/tar)

next steps:
  a tenant, whose data is archived    tapectl tenant add <TENANT>
  the tape drive                      tapectl drive add --name <NAME> --device-tape /dev/tape/by-id/<DRIVE>-nst
  what to archive, a folder of units  tapectl collection add <NAME> <ROOT> --tenant <TENANT>
  or one folder as a unit             tapectl unit init <PATH> --tenant <TENANT>
  where copies are kept               tapectl location add <PLACE>
  a copy, once units are staged       tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <PLACE>
`tapectl status` shows where things stand and the next command at every step.
```

The next steps are this guide's next sections, in about that order.

> [!WARNING]
> The escrow secret is stored nowhere on disk. Copy it onto paper before you
> do anything else, and keep that paper in two independent places. Why, and
> what it unlocks, is in [keys-and-recovery.md](keys-and-recovery.md).

Every key `init` and `tenant add` mint is post-quantum (age's `mlkem768x25519`,
ADR-0012 item 336): the secret is `AGE-SECRET-KEY-PQ-1…`, 77 characters, and the
public key `age1pq1…`, 1,959 characters, which nobody types. Reading such a key
takes age 1.3 or later.

On a **reinstall**, do not let `init` mint a new escrow identity: adopt the
original with `tapectl init --escrow-public-key escrow.pub`, where `escrow.pub` is
derived from the secret on the paper (`age-keygen -y escrow.key > escrow.pub`; see
[Disaster Recovery](#disaster-recovery)). A home of 2.0 or 2.1, whose keys are
X25519, is not reinstalled into 2.2.0: 2.2.0 reads it and writes nothing from it,
and the way forward is a fresh start ([release notes](releases/2.2.0.md)).

### Configure

The config file is `config.toml` in the home (`~/.tapectl/config.toml`), or
`/etc/tapectl/config.toml` on a host with a service user; `config check` and
`status` name the one in use. Register the drive with `drive add` rather than by
editing the file — the setup's step 4 does this. `drive add` reads the
drive's generation from its model, so it needs only the device:

```bash
tapectl drive add --name lto6 --device-tape /dev/tape/by-id/scsi-<SERIAL>-nst
```

```text
generation LTO-6, read from the drive attached at /dev/tape/by-id/scsi-<SERIAL>-nst (model HP Ultrium 6-SCSI)
drive "lto6" added to ~/.tapectl/config.toml (LTO-6, tape=/dev/tape/by-id/scsi-<SERIAL>-nst, sg=/dev/sgN (derived from device_tape))
verify it with: tapectl config check
```

A model tapectl does not know, or a drive that is not attached yet, is refused
naming `--generation LTO-N`, which then declares it; a `--generation` the
attached drive's model contradicts is refused naming both.

The drive's SCSI generic node (the cartridge chip, the health pages and Logical
Block Protection go through it) is derived from the tape node at every use, so it
is not given; `--device-sg /dev/sgN` overrides the derivation.

A drive declares only **what generation it is** (ADR-0010). It does not
declare a media type or a capacity: the generation of each cartridge is
detected from the medium at `volume init`, and that tape's capacity follows
from it. `capacity_override` exists for virtual drives and test harnesses
only. There is no `drive edit`; to change a drive, edit its
`[[backends.lto]]` table by hand or with `tapectl config set
'backends.lto[NAME].<key>' <value>`, then run `tapectl config check`.
`tapectl config get KEY` prints one key's value in force and where it comes
from (the file, a default, or derived); with one drive configured a bare key
names its key:

```text
$ tapectl config get post_warning_bytes
backends.lto[lto6].post_warning_bytes is not set  # default
$ tapectl config get defaults.min_copies
defaults.min_copies = 2  # set in ~/.tapectl/config.toml
```

A minimal hand-written config looks like this (every key, its default and what
it does are in [configuration.md](configuration.md)):

```toml
[tar]
binary = "/usr/local/bin/tar"   # GNU tar 1.35 or later with ACL support; default "tar" on PATH

[[backends.lto]]
name = "lto-primary"
device_tape = "/dev/tape/by-id/scsi-XXXXXXXX-nst"   # by-id: /dev/nstN moves across reboots
# device_sg = "/dev/sg1"    # optional: derived from device_tape when absent (#431)
generation = "LTO-6"        # what the DRIVE is, not what you feed it
# capacity_override = "2400M"   # virtual drives and test harnesses only
# fill_ceiling = 0.97           # measured values come from scripts/lto-profile.sh (docs/lto-profiling.md)
# post_warning_bytes = "99008M" # measured room past early warning; caps slice_size

[staging]
directory = "/mnt/staging"  # Peak need: one unit's encrypted slices (no plaintext is written here)

[defaults]
slice_size = "1G"
global_excludes = ["*.nfo", "*.tmp"]   # what you choose to leave out; init writes []
min_copies = 2              # copies every unit needs (an archive set may ask for more)
min_locations = 2           # distinct locations those copies must be in

[discovery]
watch_roots = ["/media/tv", "/media/movies"]
```

Unknown keys are errors, everywhere. That includes keys an older version wrote,
such as the 1.x `[defaults]` `min_copies_for_tape_only` and
`min_locations_for_tape_only` (now `min_copies` and `min_locations`, with the
same meaning and values). Since 2.0 such a key is refused as an unknown key, like
a typo (ADR-0012 item 258(d)); rename or delete the line.

Validate with:

```bash
tapectl config check
```

```text
config: valid
home: ~/.tapectl (this account's ~/.tapectl)
tar: tar (GNU tar) 1.35 at '/usr/bin/tar' (meets the writer's floor, GNU tar 1.35 with ACL support)
staging: '/srv/staging' exists and is writable
host check (defaults, no [host_check] table): units none; processes cargo, rustc, docker, Runner.Worker; max load 1.00/CPU; min available 2048 MiB; max memory pressure 10.00%; max I/O pressure 10.00% — `tapectl host check` runs it
note: no drive is configured, so every write refuses: add it with `tapectl drive add --name lto6 --device-tape /dev/tape/by-id/<drive>-nst`
defaults: verify_interval_days = 365 (`audit` warns when a unit has gone longer without a passing full `volume verify`; an archive set that names its own interval overrides this for its units)
```

The second line names the home and the rule that chose it. A `note:` line is
not an error (the exit is still 0): it names something that will matter later,
such as a missing drive, a drive with no `post_warning_bytes` (a write then
plans to the fill ceiling; [LTO profiling](lto-profiling.md) measures it), or a
collection that cannot run yet.

**When `--device` is needed.** With exactly one `[[backends.lto]]` configured,
every tapectl command that touches a tape finds the drive without `--device`,
so the examples in this guide, and in the other pages, leave it out. Pass it,
as the by-id path, when:

- **more than one drive is configured.** Every command that touches a tape
  then refuses without it (`multiple LTO drives configured (name = path, …);
  pass --device to select one: it takes the drive's tape device path, not its
  name`).
- **a read has no backend configured.** `volume identify`, `volume verify`,
  `restore`, `catalog rebuild` and `volume read-slices` take any path you give
  them with no `[[backends.lto]]` at all, so a rebuilt machine holding only keys
  can read its tapes before `drive add`. That is the heir and disaster-recovery
  path ([Disaster Recovery](#disaster-recovery) here, runbooks B to F in
  [keys-and-recovery.md](keys-and-recovery.md#recovery-runbooks), and §8 of
  [install.md](install.md)), and those pages name the drive every time. A write never runs without a backend.
- **you run something other than tapectl.** `mt`, `dd`, `fuser` and the
  `sg_*` tools always need their device, and so do the scripts in `scripts/` and
  the test harnesses (`lifecycle-suite.sh --device`),
  which take their own flag.

### Working on a different archive

Everything lives under `~/.tapectl` by default. To operate on a different one
— a copy on an external disk, a restored catalog, a scratch archive for a
drill — pass `--home` (or export `TAPECTL_HOME`):

```bash
tapectl --home /mnt/usb/archive report copies
TAPECTL_HOME=/mnt/usb/archive tapectl audit
```

`tapectl status` and `tapectl config check` print the home in use on a `home:`
line, with the rule that chose it (`named by --home`, `named by TAPECTL_HOME`,
`this account's ~/.tapectl`, the home pointer `/etc/tapectl/home`, …), so a
command about to work on the wrong archive shows it.

`--config` points at a config *file*. On its own it **also** relocates the
whole home to that file's parent directory — database, keys, catalogs, stage
reports — which is surprising, and it warns when you do it. It still works,
because scripts and test harnesses have long relied on it for isolation, and
silently repointing them at the real archive would be worse than the
surprise. Use `--home` to choose the archive and `--config` only to name a
file inside it.

## Day-to-Day Operations

### Status: where things stand

`tapectl status` is the home screen. Run it first, and whenever you are not
sure what comes next:

```text
$ tapectl status
home: ~/.tapectl (named by --home)
session logs: ~/.tapectl/logs
running: nothing
recent:
  2026-11-22 01:45 UTC  volume write L8-0001  — ok
      ...
units: 4 active
  State          Units
  pending        0
  staged         4, awaiting a write
  under-copied   4, below their copy floor
volumes due a verify: none
next:
  tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <LOCATION>
```

From the top:

- **The home**, and why it is the one: `named by --home`, `named by
  TAPECTL_HOME`, `named by the home pointer /etc/tapectl/home`, `this account's
  ~/.tapectl`, or the default. Every command works on the home this line
  names; `config check` names it the same way.
- **What is running and how the last sessions ended**, from the session logs:
  the live session's phase, progress, rate and ETA, and each recent session's
  outcome and phase timings (`--last N` shows more;
  [Watching a long operation](#watching-a-long-operation-progress-and-the-session-log)).
- **The units by state**, from the catalog: **pending** (never archived, or
  dirty: changed since its last version), **staged** (a version waiting in
  staging for a copy it is still owed), and **under-copied** (below its copy
  floor).
- **The volumes due a verify**: a volume with no full readback, or past the
  `verify_interval_days` of a unit on it, each with why.
- **The next commands**, at most three, in this order: an interrupted write to
  resume (`volume resume LABEL`); pending units (`collection run` for a
  collection's, `snapshot create` otherwise); staged or under-copied units (the
  one copy loop, `volume write <NEW-LABEL> --init --full-confirm --move-to
  <location>`); a volume to verify. With nothing due it says `next: nothing to
  write or verify`, and points at `tapectl audit`, which judges places, keys,
  drills and tapes.

`--json` gives the same as one document, with the next commands under `next`.
`status` exits 0 when it read the catalog, 2 when it could not (not
initialized or damaged) and 75 when the catalog was busy (run it again), each
failure said on stderr after the home and the sessions.
An account in the home's `[ops] group` reads the session logs but not the
catalog: it is shown the home and the sessions, and told `the overview needs
the service user: tapectl-op status`
([Watching from another account](#watching-from-another-account)).

### A typical write session

Tape is write-once in tapectl: each `volume write` fills one freshly
initialised cartridge in a single session and seals it, and nothing is ever
appended to a sealed tape. So work comes in batches: snapshot and stage what
changed, then write the batch to as many cartridges as your policy wants
copies (two, by default). Every copy is the same one command,
`volume write LABEL --init --full-confirm --move-to PLACE`. This is the whole
sequence, copy-pasteable. The output shown is from the
[walkthrough](walkthrough.md)'s session: four small units and a policy of two
copies, on a virtual LTO-8 drive whose `capacity_override` makes the `medium:`
line read 2.0 GB (a real LTO-8 cartridge reads `12.00 TB`, and the line names no
override).

```bash
# 0. Where things stand, is the host quiet, and what changed?
tapectl status
tapectl host check
tapectl report dirty

# 1. Snapshot (fast metadata walk) and stage (tar + encrypt) the units
tapectl snapshot create family/letters photos/2019-italy photos/2020-garden work/invoices-2024
tapectl stage create family/letters photos/2019-italy photos/2020-garden work/invoices-2024

# 2. What will go on tape, and how many cartridges? Two copies never share one, so
#    count those of one copy, times the copies (volume plan's own figure does not)
tapectl volume plan --copies 1

# 3. First copy: load a blank cartridge. One command initialises it, writes the
#    volume, reads every file back, and moves it to the shelf once it is confirmed
tapectl volume write L8-0001 --init --full-confirm --move-to home-rack

# 4. Second copy: swap in another blank cartridge. This write brings every unit
#    to its copy floor, so each unit's staged slices are released after it
tapectl volume write L8-0002 --init --full-confirm --move-to offsite

# 5. Check, refresh the Heir Kit, back up the catalog
tapectl audit
tapectl report copies
tapectl key escrow-kit ~/heir-kit
tapectl db backup /mnt/backup   # a dated file in it; a timer install: sudo systemctl start tapectl-backup.service
```

What success looks like at each step:

```text
$ tapectl snapshot create family/letters photos/2019-italy photos/2020-garden work/invoices-2024
snapshot created: family/letters v1 (2 files, 235 B)
snapshot created: photos/2019-italy v1 (4 files, 1.1 MiB)
snapshot created: photos/2020-garden v1 (3 files, 586.2 KiB)
snapshot created: work/invoices-2024 v1 (2 files, 222 B)

$ tapectl stage create family/letters photos/2019-italy photos/2020-garden work/invoices-2024
...
staged: family/letters (1 slice, 10.0 KiB stream, 10.7 KiB encrypted)
staged: photos/2019-italy (1 slice, 1.1 MiB stream, 1.1 MiB encrypted)
staged: photos/2020-garden (1 slice, 600.0 KiB stream, 600.8 KiB encrypted)
staged: work/invoices-2024 (1 slice, 10.0 KiB stream, 10.7 KiB encrypted)

$ tapectl volume plan            # with both copies: its "estimated tapes" divides their bytes together, so here it is 2 cartridges, not 1
volume write plan (2 copies: the copy floor of photos/2019-italy, the largest among the staged units; --copies plans another number):
  photos/2019-italy v1: 1 slice, 1.1 MiB
  photos/2020-garden v1: 1 slice, 600.8 KiB
  family/letters v1: 1 slice, 10.7 KiB
  work/invoices-2024 v1: 1 slice, 10.7 KiB

total: 4 slices, 1.7 MiB x 2 = 3.4 MiB
estimated tapes: 1 (at the 97% fill ceiling)
plan order: one write of everything staged plans these, in this order (an estimate: each unit's slices block-padded, the volume's own files not counted; every unit continues on the next cartridge where the drive's early warning ends the tape, ADR-0012 items 288 and 289):
  family/letters v1: queued, slice 1, under the fill ceiling
  photos/2019-italy v1: queued, slice 1, under the fill ceiling
  photos/2020-garden v1: queued, slice 1, under the fill ceiling
  work/invoices-2024 v1: queued, slice 1, under the fill ceiling
cross-volume index: about 2.5 KiB per tape, 5.0 KiB on it with the envelope backups (an estimate: all of the above on one tape, as the catalog stands now)

$ tapectl volume write L8-0001 --init --full-confirm --move-to home-rack
L8-0001: blank proven by this catalog's verified erase on 2026-11-22 01:45:44 UTC (cartridge E01001L8_1775794348, short erase, nothing written to it since) -- no --force needed
volume "L8-0001" bound to cartridge L8-0001
  its barcode is now L8-0001, the volume's label (it wore its chip serial E01001L8_1775794348 as a placeholder)
volume "L8-0001" initialized (id=1); writing it now. If the write does not complete the volume stays initialized, and what to run next is said when it stops.
medium: LTO-8, 2.0 GB (the cartridge chip's medium density code 0x5e; capacity from the drive's capacity_override)
about to write to volume "L8-0001":
  family/letters v1: 1 slices, 10.7 KiB
  photos/2019-italy v1: 1 slices, 1.1 MiB
  photos/2020-garden v1: 1 slices, 600.8 KiB
  work/invoices-2024 v1: 1 slices, 10.7 KiB

total: 4 slices, 1.7 MiB
volume "L8-0001" write completed
sealed and confirmed: 4 units, 4 slices, 1.7 MiB; full readback passed
staging kept for 4 units still short of their policy; the next copy reuses their staged slices:
  unit family/letters has 1 copy, needs 2
  unit work/invoices-2024 has 1 copy, needs 2
  unit photos/2020-garden has 1 copy, needs 2
  unit photos/2019-italy has 1 copy, needs 2
volume "L8-0001" moved to "home-rack"
  cartridge "L8-0001" moved with it
next: tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>
```

`--init` is `volume init`: it reads the cartridge's chip, registers a cartridge
it has never seen by its serial, and gives it the volume's label as its barcode
(ADR-0012 item 219), so the sticker you write says `L8-0001` too. The write ends
with a confirm: it reads the front index and the seal marker back and checks
them against what it wrote, and a passing confirm seals the volume (ADR-0012,
2026-10-06). `--full-confirm` makes that confirm the volume's first full
readback: every file hashed against the front index, the one check that spans
host, cable, drive and medium, done while the staged slices are still on disk
to write a bad copy again from. It costs about as long as the write (~2.3 h on
a full LTO-6). Without it the confirm reads none of the data back, and until a
full readback passes `audit` names the volume (`no_full_verify`) and each unit
on it (`verify_age`, `last: never`), `report verify-status` and `status` list
the volume, and `volume verify LABEL` is the readback.

The copy then releases staging unit by unit (ADR-0012 item 217): each unit
the copy brings to its copy floor (the larger of its `min_copies` and the sum
of its `copies_at` targets, times the tape-only multiplier for a tape-only
unit) gives up its staged slices, and a unit still short keeps them, named
with how far short it is, whatever the units written beside it still owe.
Here the first copy kept all four. `--move-to` moves the sealed volume and its
cartridge, and the last line is the next command. `audit` after the first copy
reports every unit one copy short, which is the reminder to write the second:

```text
$ tapectl audit
VIOLATIONS (4):
  [copy_count] family/letters: has 1 copy, needs 2
  [copy_count] photos/2019-italy: has 1 copy, needs 2
  [copy_count] photos/2020-garden: has 1 copy, needs 2
  [copy_count] work/invoices-2024: has 1 copy, needs 2
WARNINGS (2):
  [escrow_kit_missing] archive: 1 sealed volume exists but no heir kit has ever been generated — nothing off-site can decrypt it
  [drill_age] archive: no heir drill is recorded: nothing shows that RESTORE.sh restores a tape with the stock tools alone
audit: 4 violations, 2 warnings (exit 2)
for the fixes: tapectl audit --action-plan
```

The second copy is the same command with the next label and the other place,
`tapectl volume write L8-0002 --init --full-confirm --move-to offsite`. This page's run had one
cartridge, so the second copy's output, and the `audit`, `report copies` and `status` that follow
it, are described and not shown: the write ends with `staging released:` and names how many stage
sets and bytes it freed, `audit` exits 1 on warnings alone (the missing heir kit and the heir
drill nobody has recorded), and `report copies` reads `2 copies, 2 locations` for every unit. With
one copy it reads:

```text
$ tapectl report copies
  family/letters: 1 copy, 1 location [tapes holding any version: L8-0001]
  photos/2019-italy: 1 copy, 1 location [tapes holding any version: L8-0001]
  photos/2020-garden: 1 copy, 1 location [tapes holding any version: L8-0001]
  work/invoices-2024: 1 copy, 1 location [tapes holding any version: L8-0001]

$ tapectl key escrow-kit ~/heir-kit
heir kit written to ~/heir-kit
  COVER.txt        the printable cover sheet (print this)
  escrow-kit.html  same content with a QR, for a browser's print dialog
  catalog.db.age   encrypted catalog, 776.5 KiB, covering 1 sealed volume
  RESTORE.sh       this build's restore script, as file 2 of every tape it writes, 306.8 KiB, sha256 57a841d94044bbd183ef923536bc46127d71d60b08add58706c7f48b0cf14824 (named on the sheet)
  tapectl-2.4.0    the program that made this kit, <its size>, sha256 <its sha256> (named on the sheet)
  age              age v1.3.2, static, for the heir, 6.7 MiB, sha256 eb7dd1b518f0a307c99cd97782623c5321da049154b04acd2d98d21aa7bc9b2c (named on the sheet)
  age-keygen       age-keygen v1.3.2, static, 3.9 MiB, sha256 0a0009db842259d6717f7eeb30acb6b90d2a2eb924c6acd0a0db0ca1f1537899 (named on the sheet)
  age-LICENSE      age's licence (BSD 3-Clause), which goes with every copy
note: this tapectl is not static; the sheet names the release's static build, https://github.com/mikmorg/tapectl/releases/download/v2.4.0/tapectl-2.4.0-x86_64-linux-musl. To put it in the kit, download it, check it against that release's SHA256SUMS, and run this again with --static-binary FILE

still to do, and only you can do it:
  1. print COVER.txt (or the HTML page)
  2. copy the escrow SECRET (AGE-SECRET-KEY-PQ-1..., shown once by `tapectl init`)
     by hand into the box marked WRITE IT HERE -- the kit prints only the
     public half, and without the secret the sheet opens nothing
  3. seal it in a tamper-evident envelope
  4. store copies in at least TWO independent failure domains

$ tapectl db backup /mnt/backup
database backed up to /mnt/backup/tapectl-20261122T014613Z.db (776.0 KiB); private keys not included — pass --include-keys to copy them
```

(The remaining warnings are `escrow_kit_missing`, which step 5's
`key escrow-kit` clears, and `drill_age`, which stays until a drill is recorded
([Annually](#annually--the-heir-path-restore-drill)). Take the catalog backup last, once the session is
over; [Database Operations](#database-operations) says why a mid-session one
is not enough.) No `stage clean` was needed: the second copy released every
unit's staging itself. `--keep-staging` on a write holds everything, and
`--keep-staging-for-locations` holds each unit until every one of its
`copies_at` targets is met too ([Copies by location](#copies-by-location));
`stage clean` releases what they held later, judging each unit by its copy
floor.

The long form is still there: `volume init LABEL`, then `volume write LABEL`,
then `volume move LABEL --to PLACE`, with `--full-confirm` on the write or a
`volume verify LABEL` after it. `tapectl volume verify` with no label verifies
whichever volume is loaded.

If you archive whole folders of similar things — one unit per subfolder of a
media root — a [collection](#adding-a-collection) does steps 1–3 for you:
`collection run --label L8-0003 --init --full-confirm --move-to home-rack`
snapshots and stages its pending units one batch at a time and writes the
batch as one copy, in the same one command; each further copy is the
`volume write … --init --full-confirm --move-to` it names last.
A single directory takes the same steps by hand: `unit init`, `snapshot
create`, `stage create`, then `volume write`.

`status` names whichever of these is due: with pending units in a collection it
names `collection run`, with staged or under-copied units the one copy loop.

### Staging a source that is in use

Staging reads each unit's files once, while tar archives them, and refuses the
whole stage if any file changes during that read: after tar exits, each file's
device, inode, size, mtime and ctime must be what they were before it ran, whatever
tar said, so a file caught mid-change is never archived half-changed. A failed stage starts over (#409): there is no resuming
it. A unit can be up to one cartridge's budget (#395), so one stage can take many hours, and
one file touched by anything in those hours costs the whole stage.

For a source nothing writes to (a finished photo year, a scanned archive) this
never happens. For a living one, take one of two precautions before `stage
create` or `collection run`:

- **Stage from a read-only snapshot of the filesystem.** Take the snapshot (LVM:
  `lvcreate --snapshot --name src-snap --size 20G vg/src` and mount it read-only;
  btrfs: `btrfs subvolume snapshot -r /srv/src /srv/.snap-src`; ZFS:
  `zfs snapshot pool/src@stage`, readable at `/pool/src/.zfs/snapshot/stage`).
  tapectl stages from each unit's registered path, so show it the snapshot AT
  that path in a private mount namespace, as root, while everything else keeps
  writing the live directory:

  ```bash
  sudo unshare --mount sh -c 'mount --bind -o ro /srv/.snap-src /srv/src &&
      sudo -u tapectl -H tapectl stage create <unit>'
  ```

  Then remove the snapshot. For `collection run`, the snapshot hook below does
  all of this for you. `stage create` on its own has no hook and keeps this recipe.
- **Or hold the source still** for the stage's duration: stop sync clients,
  downloads and anything that autosaves into it, and do not edit it.

`collection run` stages units in name order (several at once with `[staging]
jobs`), so the stage report's start and end lines say which folders are being
read at any moment.

#### A snapshot hook for `collection run`

Since 1.2.0 a `[[collections]]` table can name two commands of yours. `collection run`
runs `snapshot_command` once, before it snapshots or stages any unit. The command takes
a read-only snapshot of the collection's root and prints its path. The run then reads
each unit's folder inside that snapshot. When staging is over, it runs
`release_command` to drop the snapshot.

```toml
[[collections]]
name = "media"
root = "/srv/media"
tenant = "family"
snapshot_command = "/usr/local/bin/tapectl-snap-take"
release_command = "/usr/local/bin/tapectl-snap-drop"
```

The two commands are yours. tapectl runs each under `sh -c`, as the user tapectl runs
as, with its standard input closed. Both get these environment variables:

| Variable | Value |
|---|---|
| `TAPECTL_COLLECTION` | The collection's name. |
| `TAPECTL_COLLECTION_ROOT` | Its root, as a canonical path. |
| `TAPECTL_SNAPSHOT_PATH` | The snapshot's path. `release_command` only. |

`snapshot_command` must print exactly one non-empty line on **stdout**: the absolute
path of a read-only snapshot that mirrors the root's layout, so that `<root>/Alien.1979`
is `<that path>/Alien.1979`. Everything else the command says goes to stderr, which
tapectl shows. Many snapshot tools print to stdout (`btrfs subvolume snapshot` does),
so redirect them with `>&2`. The snapshot must not be inside the root. tapectl reads it
as the user it runs as, as it reads the live root.

Anything else refuses the run **before any unit is read**, and the refusal names the
command and what it said on stderr: a non-zero exit, no line or several, a relative
path, a path that cannot be read or is not a directory, a path inside the live root, or
a unit whose folder is not in the snapshot (see
[the refusals](troubleshooting.md#collection-run-snapshot-hook-refusals-120)).

What changes during the run, and what does not:

- The walk, the content match, the source check, the tar run and the checks
  before and after it all read the unit's folder in the snapshot. A file touched in the
  living source after the snapshot was taken is not the stage's business.
- Every path tapectl **records** stays the real one: `units.current_path`,
  `snapshots.source_path`, the file lists, and the directory in the stage set's `tar_command`,
  which the operator envelope's `catalog.db` carries to tape. The tar create report keeps the command exactly as
  tar ran it, so it shows the snapshot's path.
- `release_command` needs `snapshot_command`; the key alone is refused. It runs when the
  run's staging is over, whether the staging worked or not, and **before any tape is
  touched**, so the snapshot is held for the staging and not for the hours of writing
  after it. It does not run when `snapshot_command` itself failed, because nothing was
  taken. A failure of `release_command` is a warning on stderr (`snapshot_release_warning`
  in `--json`) naming the snapshot, and the run goes on: remove the snapshot by hand.
- `collection run --json` gains `snapshot_path` and `snapshot_release_warning`.
  `collection run --dry-run` shows `snapshot_command` (and `--json` both commands) and
  runs neither. `collection plan`, `status` and `sync` never run either, and neither does
  `config check`, which only checks that the keys are well formed.
- A first Ctrl-C, SIGTERM or SIGHUP stops the staging at its next safe point, and
  `release_command` still runs. A second signal, which stops tapectl at once, or a
  SIGKILL means `release_command` never runs. The snapshot stays until you remove it.

If a script mounts or snapshots, it needs root, and the tapectl user is not root. Give it
a sudoers entry for exactly the commands it runs. For btrfs, with `/srv/media` a
subvolume:

```bash
#!/bin/sh
# /usr/local/bin/tapectl-snap-take
set -eu
sudo /usr/bin/btrfs subvolume snapshot -r /srv/media /srv/.snap-tapectl-media >&2
echo /srv/.snap-tapectl-media
```

```bash
#!/bin/sh
# /usr/local/bin/tapectl-snap-drop
set -eu
sudo /usr/bin/btrfs subvolume delete /srv/.snap-tapectl-media >&2
```

```text
# /etc/sudoers.d/tapectl-snapshot (edit it with visudo)
tapectl ALL=(root) NOPASSWD: /usr/bin/btrfs subvolume snapshot -r /srv/media /srv/.snap-tapectl-media, /usr/bin/btrfs subvolume delete /srv/.snap-tapectl-media
```

For LVM, make the snapshot, mount it read-only, and print the directory that mirrors
the root. If `/srv/media` is the mount point of the origin volume `vg/media`:

```bash
#!/bin/sh
# /usr/local/bin/tapectl-snap-take (create /mnt/tapectl-media once)
set -eu
sudo /usr/sbin/lvcreate --snapshot --name tapectl-media --size 20G vg/media >&2
sudo /usr/bin/mount -o ro /dev/vg/tapectl-media /mnt/tapectl-media >&2
echo /mnt/tapectl-media
```

The release script unmounts it and runs `lvremove -f vg/tapectl-media`, each through
`sudo`, with sudoers entries as above. An XFS snapshot also needs `-o ro,nouuid`,
because XFS refuses to mount a second filesystem that has the origin's UUID. Size the
snapshot for the changes the living source takes while the staging runs: a classic LVM
snapshot that fills up is invalidated.

Two things to get right:

- **The printed path must mirror the root, not the filesystem.** If the root is a
  subdirectory of the snapshotted filesystem (the root is `/srv/media/movies` and the
  filesystem is mounted at `/srv/media`), print the matching subdirectory inside the
  snapshot (`/mnt/tapectl-media/movies`).
- **ZFS: the `.zfs/snapshot` directory is inside the root and is refused.** With
  `pool/media` mounted at `/srv/media`, its snapshot is readable at
  `/srv/media/.zfs/snapshot/<name>`, and that path is under the live root. Clone the
  snapshot (`zfs clone -o readonly=on -o mountpoint=/mnt/tapectl-media
  pool/media@<name> pool/tapectl-media`) or bind-mount it read-only somewhere else, and
  print that path. The release destroys the clone and then the snapshot.

### Watching a long operation: progress and the session log

`stage create`, `volume write`, `volume resume`, `volume verify`,
`volume read-slices`, the compaction reads and writes, `restore`
and `collection run` each run as named **phases**, and show
where they are on stderr while they run:

- **On a terminal**, one status line is redrawn in place: the phase, bytes
  done and total, rate, ETA, the unit or file being worked on, and any wait in
  progress (a rewind, an `sg_logs` run, a busy catalog). A phase that took two
  seconds or more leaves a `done:` line behind.
- **When stderr is not a terminal** (a pipe, a log file, cron, systemd), the
  redraw becomes one plain `progress:` line every 30 seconds, plus a `done:`
  line for each phase that long. `TAPECTL_PROGRESS_INTERVAL=<seconds>` changes
  the interval.
- **`--quiet` (`-q`)** prints no progress at all. Nothing is ever printed on
  stdout, so `--json` output is exactly what it was.

The phases of a write are `contact-open` (the MAM read, the drive's identity,
the counters at the contact's open), `build`, `prewrite-check` (the full read
of every staged slice under `--prewrite-hash`, a size check otherwise),
`positioning` (opening the drive, the File 0 check, the rewind), `plan`,
`write`, `seal`, `confirm` (by default the front index and the seal marker
read back, a minute or two; under `--full-confirm` the readback of the whole
tape: one rewind, then every file in a single forward pass ending on the seal
marker) and `health-sweep`; a resume has `drive-open`, `revalidate`, `identify` (the File 0
and seal checks) and `positioning` in place of the build and pre-write steps,
and the log names each file as it is written. Every read of a tape in a command named
above (`volume verify`, `volume read-slices`, `volume compact-read`,
`restore`) has a `drive-open` phase, the drive's load and rewind; so does `volume identify`'s read inside `volume write --loaded` or `volume resume
--loaded`. `stage create` has `check` (the source against
the snapshot, by metadata), `archive` (tar, the stream's checks and hashing, slicing, compression and encryption
in one pass), `recheck` (every file unchanged since) and `finalize`.

Every such command also writes a **session log**, whether or not anything
was shown: `<home>/logs/<UTC start>-<command>-<label>-<pid>.log` (mode 0600,
in the same 0700 directory as the catalog — or 0640 in a group-readable
`logs/` with an [`[ops] group`](#watching-from-another-account)). Each line starts with a UTC
timestamp. It records each phase's start and end with its duration, bytes and
rate; a progress line every interval; every tapectl log event at INFO and
above (DEBUG under `--verbose`), whatever `[logging] level` lets through to
stderr; and any wait that lasted five seconds or more — when it passed five
seconds and when it ended — naming what was waited on:

```text
2026-09-30T14:02:11.402Z phase start: confirm (1.20 TiB)
2026-09-30T14:02:16.911Z wait start: tape rewind (5.0 s so far)
2026-09-30T14:03:41.118Z wait end: tape rewind after 1m 29s
2026-09-30T14:04:11.402Z progress: confirm 12.3 GiB of 1.20 TiB (1.0%), 145.2 MiB/s, ETA 2h 23m, elapsed 2m 00s — file 5 of 43
```

A phase that counts bytes and moves none for a minute, with no named wait in
progress, logs a `stall:` line, so a gap nothing thought to name still shows
up.

A write logs one line per file, with where its time went:

```text
2026-10-06T03:12:40.118Z wrote file 7 (data_slice): 9.77 GiB in 1m 05s; tape waited 0.3 s for data, queue full 58.1 s
```

`tape waited` is time the tape writer spent with nothing to write — the host
was behind the drive. `queue full` is time the staged-file reader spent with
all 256 MiB of buffers in use, waiting on whatever is downstream of it: the
hash or the drive. Read them together:

- `tape waited` near zero: the drive set the pace — the write streamed. Most
  of the file's time then shows as `queue full`.
- `tape waited` high and `queue full` high: the hash set the pace (the
  reader is ahead of it, the drive behind it) — the CPU is the limit.
- `tape waited` high and `queue full` near zero: reading the staged file set
  the pace — the staging disk is the limit.

For a closer look than one line per file, set `TAPECTL_PIPELINE_TRACE=1` for
the command. The write then also writes `<session>.pipeline.tsv` beside its
session log: one tab-separated row every 250 ms, under a header naming each
column. A row holds the bytes written, the queue split into read-but-unhashed
and hashed-but-unwritten, the drive's time per block, the waits on either side
of the queue, and each pipeline thread's CPU time, run delay and CPU. It also
holds the host's CPU shares and run delay, the staging disks' busy share and
latency, the load average and the process's swap. The column list and what
each means is `tapectl::pipeline_trace::COLUMNS` (and
`docs/research/2026-10-20-write-shaping.md` §9). Watching changes nothing the
write does; it is off unless asked for, and a trace that cannot start says so
once in the session log and the write goes on. Until the write session names
each staged file to it, the trace's `file` column numbers the files (`#1`,
`#2`, ...) and its disk columns are empty.

The durations are kept in the catalog too. `volume info` ends with the phase
timings of the last session recorded against the volume (write, resume,
verify, read or restore):

```text
Phase timings (volume write, session 20260930T120001Z-volume-write-L6-0001-4242):
    2026-09-30 12:00:01  contact-open       2.4 s
    2026-09-30 12:00:04  build              1.2 s
    2026-09-30 12:00:05  prewrite-check      18 ms
    2026-09-30 12:00:05  positioning       1m 32s
    2026-09-30 12:01:37  plan               40 ms
    2026-09-30 12:01:37  write             2h 26m    1.20 TiB  143.8 MiB/s
    ...
```

and each stage report (`<home>/stage-reports/`) ends with a `Phase timings:`
section for the stage it describes. `volume info --json` does not carry them;
they are in the `phase_timings` table for scripts.

Each session log now ends with how the command ended — `session result: ok`,
or `session result: failed — <the error>` — just before its `session end` line
(a `volume verify` that exits 2 or 3 logs `session exit with code N` instead).

**tapectl never prunes session logs or stage reports** (ADR-0012, 2026-10-07):
they are evidence — what each long command did and when, and the hash of every
slice as it was staged — so how long to keep them is your call. They grow
slowly. A session log starts at about 1.5 KB (a small `stage create` writes
1.6 KB) and adds about 20 KB per hour the command runs (one `progress:` line
every 30 seconds), plus about 130 bytes per file a write puts on tape and
about 100 bytes per slice a stage produces. A stage report is about 600 bytes
plus about 200 bytes per slice. At the default 1 GiB slice, a full LTO-6's
worth of data (about 2,300 slices) comes to roughly 0.3 MB of stage logs and
0.5 MB of stage reports, about 0.5 MB for each copy's write log, and under
0.1 MB for each full verify: about 2 MB for two copies, and around 100 MB a
year at a cartridge a week. Pruning `logs/` loses nothing the catalog needs,
but `tapectl status --last N` reads only the logs that are there; the phase
timings are kept in the catalog regardless.

### Watching from another account

`tapectl status` says what is running and how the last sessions ended from
the session logs, which an operator account can read without sudo once it is
in the home's `[ops] group` (below). The rest of the overview, the units and
volumes, comes from the catalog, which only the service user opens; from your
own account `status` shows the home and the sessions and says
`the overview needs the service user: tapectl-op status`.

```bash
tapectl status                       # what is running, and the last 5
tapectl status --last 20 --json
tapectl-op status                    # the whole overview, as the service user
```

The archive comes from the system config `/etc/tapectl/config.toml` when the
account has no `~/.tapectl` of its own (on a host that a release before 2.6.0
installed, from the pointer `/etc/tapectl/home`), and `--home` or
`TAPECTL_HOME` override it
([Configuration](configuration.md#which-archive-a-command-works-on)). Root
never reads either: on a host that has one, a command run as root is refused
unless `--home` or `TAPECTL_HOME` names the home, since it would otherwise open `/root/.tapectl`, an archive
nobody chose; run it as `tapectl-op <command>`. (`host check`, `--version`,
`--help` and `completions` run as root regardless.)

<!-- 2.6.0-check: this transcript is a 2.5.0 host's, found through the home pointer; take it again on a host with a system config (the `home:` line's words, and the logs under [paths] logs) -->

```text
home: /srv/archive_meta/tapectl/home (named by the home pointer /etc/tapectl/home)
session logs: /srv/archive_meta/tapectl/home/logs
running: volume write L6-0002 (pid 81234), started 2026-10-06 03:12 UTC
  phase:    write
  progress: write 512.0 GiB of 1.20 TiB (41.7%), 145.2 MiB/s, ETA 1h 21m, elapsed 1h 00m — file 19 of 43 (at 2026-10-06 04:12 UTC)
  last log line at 2026-10-06 04:12 UTC
  log:      /srv/archive_meta/tapectl/home/logs/20261006T031240Z-volume-write-L6-0002-81234.log
recent:
  2026-10-05 19:02 UTC  stage create keepsake/1998-wedding  — ok
      check            2.1 s
      archive         41m 3s   88.2 GiB  36.6 MiB/s
      ...
the overview needs the service user: tapectl-op status
```

A running session's progress line is at most one interval (30 s) old, whatever
its display. A session whose log has no end line and whose process is gone is
shown as ended with no end line — killed, crashed or power lost — and the phase
it stopped in; the next tapectl command recovers what it was doing. Another
account may not see the writer in `/proc` at all (`/proc` mounted with
`hidepid`, or the service in its own PID namespace), which looks the same as a
process that is gone: while such a session's log is still being written (its
last line under two minutes old) it is listed as running, marked "process not
visible from this account", and only a log quiet for longer reads as ended.

The logs belong to the user tapectl runs as. To let your own account (or an
agent helping you) run `status` without sudo, name a group in the home's
config.toml:

```toml
[ops]
group = "tapectl-ops"
```

Both the service user and your account must be members (`sudo usermod -aG
tapectl-ops tapectl`, and the same for yourself; it takes effect at the next
login). From then on every command run as the service user keeps the home
at 0710 and `logs/` at 2750 owned by the group, and writes each log 0640 — the
group can read the logs and open nothing else: every other entry of the home
(the catalog, the keys, config.toml, …) is closed to it on every command.
Until the service user is a member, the home and `logs/` stay 0700 rather
than open to whatever group they already have. `config check` (as the service user) says whether
the group, the memberships and the modes are as they should be;
[configuration.md](configuration.md#ops) has the details. On a host set up
with `tapectl setup --system` all of it is done: the package makes the group
`tapectl-ops`, step 1 adds your login to it, and step 3 writes `[ops] group`.
There the logs are in their own folder, `/var/log/tapectl`, and the state
folder stays 0700.

### Register units

A **unit** is one directory tracked as a whole. Its name is derived from its
path, with a leading `/media/` or `/mnt/` dropped (`/media/tv/breaking-bad/s01`
becomes `tv/breaking-bad/s01`); `--name` overrides it.

```bash
# Single directory
tapectl unit init /media/tv/breaking-bad/s01 --tenant family --tag tv

# Every immediate subdirectory its own unit (s01, s02, …), later ones too
tapectl collection add breaking-bad /media/tv/breaking-bad --tenant family
tapectl collection sync

# Re-register units whose .tapectl-unit.toml dotfiles already exist under watch_roots
tapectl unit discover
```

A collection names its units after itself (`breaking-bad/s01`);
[Adding a collection](#adding-a-collection) has the rest.

`unit init` writes a `.tapectl-unit.toml` dotfile into the directory, which is
why the service user needs write on each unit's top directory. `unit discover`
does not invent new units; it finds directories that already carry a dotfile,
registering any the catalog does not know and updating the path of any that
moved (for example after the catalog was lost, or on a new host).

`unit discover` exits 1 when a folder was refused or failed, so a script sees it
(2.5.0). A watch root it skips (not a directory, as when its disk is
unmounted) is named but does not change the exit status. Each is named in the
output; the rest are registered either way.

**Taking a unit back out.** A unit that never reached a tape, registered by
mistake or its folder deleted since, leaves the catalog with:

```bash
tapectl unit remove tv/breaking-bad/s01
```

It drops the unit, its snapshots and its staged slices, says so, and asks first
(`--dry-run` only says; without a terminal it needs `--yes`). It refuses a unit any
write put on a tape, whatever became of the tape since: the catalog is the record of
what that tape holds. It can only answer for the tapes it knows, so on a catalog put back
from a backup or a Heir Kit, `catalog rebuild --from-volume` of each tape written since
comes first. It also refuses while a staged slice of the unit is not where the
catalog has it, naming the file: mount the staging disk, or, if the slices are gone for
good, `tapectl stage clean --unit <unit> --version <n> --force` first. A write that was
given up or never begun, with none of the unit's slices on tape, is refused too, and the
refusal names the commands that end it (`volume abort`, `snapshot delete`, then `unit
remove` again). It never touches the unit's folder or the `.tapectl-unit.toml` in
it, so a folder that is still there under a collection's root is registered again by the
next `collection sync`. Outside one, remove the dotfile first: `unit init` refuses a
folder that has one (under a watch root, `unit discover` reads it instead).

**Leaving files out.** Exclude patterns come from `[defaults] global_excludes`
in config.toml (`init` writes an empty list: nothing is left out by default, ADR-0012 item 252)
plus the `[excludes] patterns` list in a unit's dotfile. Matching ignores case.
A plain pattern such as `*.iso` matches a file's name, anywhere in the unit. A
pattern ending in `/`, such as `.cache/` or `node_modules/`, drops everything
inside every directory of that name, at any depth below the unit, from the
snapshot and from the archive, so none of it reaches tape (the directory
itself is kept, empty). What a pattern left out is never silent: `snapshot create` and
`stage create` name what each pattern left out (`left_out` in their `--json`), and
`collection status` counts it for each unit. A collection's own `exclude` list, which decides which
folders become units, ignores case too: a plain pattern there matches a
candidate folder's name, and a `name/` pattern skips every candidate below a
folder of that name. Every key is in [configuration.md](configuration.md).

### Adding a collection

A **collection** is a folder whose subfolders are each a unit: a folder per
film, per trip, per year. Name it once, and every folder under it is a unit,
now and as folders are added. The collection's name begins each unit's name
(`movies/Alien.1979`), and every unit belongs to the collection's tenant.

```bash
tapectl collection add movies /media/movies --tenant family
```

```text
added collection "movies" (root /media/movies, tenant family, a unit per folder 1 level below the root) to ~/.tapectl/config.toml
its sync, as `tapectl collection sync` would run it now:
collection "movies" (dry run): would create 2; 0 refused · 0 moved, 0 reactivated, 0 missing · 2 pending (2 never archived)
```

`collection add` writes the collection's `[[collections]]` table into
`config.toml`, keeping its comments, and shows what a sync would do; it
registers nothing yet. Its flags are the table's keys: `--unit-depth 2` makes
the grandchildren the units (`ROOT/show/season`), `--exclude PATTERN` leaves a
folder or file out (repeat it), `--archive-set` gives every unit that set's
policy, and `--no-dotfiles` is for a source tapectl must not write (each unit is
then known by its path, so a renamed folder reads as a new unit). ROOT must be
an absolute path that exists, inside no other collection's root and holding
none, and the tenant and archive set must exist.

Before it writes anything, `collection add` checks, as the user it runs as (the
service user, under `tapectl-op`), that it can read the whole tree and write a
`.tapectl-unit.toml` into each unit folder. When it cannot, it adds nothing and
prints the lines that grant it, to run as root:

```text
error: user tapectl cannot read everything and write each unit folder's .tapectl-unit.toml under /media/movies, and tapectl cannot grant that itself. Grant it as root, in this order (POSIX ACL entries: no owner or group is changed, and a mode only in its group bits, which then show the entries' mask; an entry of someone else that a mode held back takes effect again):
  sudo find /media/movies -mindepth 1 -maxdepth 1 -exec setfacl -R -P -m u:tapectl:rX {} +
  sudo setfacl -R -d -m u:tapectl:rX /media/movies
  sudo find /media/movies -mindepth 1 -maxdepth 1 -type d -exec setfacl -m u:tapectl:rwX {} +
  sudo setfacl -m u:tapectl:rX /media/movies
then run `tapectl collection add` again. For a source tapectl must not write, add it with --no-dotfiles instead: each unit is then known by its path. What failed:
  cannot read /media/movies/Alien.1979
  cannot write /media/movies/Heat.1995
```

Then register the units, and see where the collection stands:

```bash
tapectl collection sync
tapectl collection status
```

```text
collection "movies": 2 created; 0 refused · 0 moved, 0 reactivated, 0 missing · 2 pending (2 never archived)
collection "movies": 2 pending (2 never archived) · 2 under-copied
```

`collection sync` registers each new unit folder, follows a moved or renamed
one by its dotfile's uuid, and marks a vanished one `missing`, never deleting
or retiring it; run it whenever folders are added (or let a timer run it).
`collection status` counts each collection's units by what they need:
**pending** (never archived, or dirty: changed since their last version), then
**staged** (a version waiting in staging for a copy it is still owed), then
under-copied and missing. Both sweep every collection, and one bad collection
never stops the others: each exits 0 clean, 1 on warnings (a folder refused, an
entry outside every unit, a unit marked missing), 2 on errors (a root that does
not exist or is not absolute, an unknown tenant or archive set, permission
denied, a dotfile that could not be written), the worst seen.

A collection archives only its units: the real folders at exactly
`unit_depth` below its root, and everything inside them. Anything else under
the root down to that depth is in no unit and never reaches a tape: a loose
file beside the unit folders (or, with `unit_depth` 2 or more, beside their
parent folders), a symlink there, and a symlink to a folder standing where a
unit folder would be (`collection sync` does not follow it). `collection sync`
and `collection status` name each one and exit 1, so a clean run means the
whole root is in units:

```text
collection "movies": 2 pending (2 never archived) · 2 under-copied
  OUTSIDE ANY UNIT (not archived): 2 entries under the root belong to no unit
    Brazil.1985 (symlinked directory)
    README.txt (file)
    move each into a unit folder, or exclude it: tapectl config add 'collections[movies].exclude' PATTERN
```

Move such a file into a unit folder, replace the symlink with the folder
itself, or list the name in the collection's `exclude` to say you meant to
leave it out.

**Writing a collection.** `collection plan` shows how the pending units pack
into tapes, one batch per tape, in name order; it needs no drive, only a
generation (`--generation`, or the configured drive's). `collection run` then
stages one batch and writes it as one copy, in the one command a copy is:

```bash
tapectl collection plan
tapectl collection run movies --label L6-0003 --init --full-confirm --move-to home-rack
```

The collection's name may be left out when only one is configured. A run takes
exactly one `--label`: tapectl drives no changer, so each further copy is a
cartridge swap and the `volume write <NEW-LABEL> --init --full-confirm --move-to
<location>` the run names on its last line. `--init` initialises the blank
cartridge in the drive first, and the batch is packed against the capacity
that init records; `--move-to` moves the sealed tape, and a location that does
not exist is refused before anything is staged.

A run releases staging as each copy confirms, unit by unit, as `volume write`
does (ADR-0012 item 217): each unit the copy brings to its copy floor gives up
its staged slices, and a unit still short keeps them for the next copy. A copy
written without `--full-confirm` ends with the quick confirm (the front index
and the seal marker, not the data), so on that path no full readback of the
data precedes the release, and a copy a later `volume verify` finds bad is
rewritten from another copy (`volume read-slices`), not from staging. When the
data matters, have every copy read back in full before its release: pass
`--full-confirm` to the run and to each `volume write` after it. Each full
readback takes about as long as its write (~2.3 h on a full LTO-6).
(`--full-confirm-first`, which read back the same one copy, is removed in
2.5.0, ADR-0012 item 365: it is now an unknown argument.)

**Taking a collection out.** `collection remove movies` takes its table out of
`config.toml`. Its units stay registered and untouched, with their versions,
copies and staged sets: no sync walks the root after that, so none of them is
marked missing for it. `tapectl config add collections` is refused, naming
`collection add`, which makes the checks above; edit a collection's other keys
with `tapectl config set 'collections[movies].<key>' <value>`.

### Archive to tape

`tapectl init` creates the permanent escrow recipient (ADR-0005) for you and
prints its secret once — **transcribe that secret onto paper then, and store
it in two independent places** (it is stored nowhere on disk). The Heir Kit
you generate later prints only the *public* half; its cover sheet has a box
marked "WRITE IT HERE" for this secret, and without the secret the kit opens
nothing. The escrow recipient must exist **before the first `stage create`**,
because slices are encrypted at stage time and an escrow registered afterwards
cannot open them; `stage create` and `volume write` both refuse without one. If
you initialized with `--no-escrow` (to adopt an existing identity), register
it now with `tapectl key generate --escrow` or
`tapectl key import --escrow escrow.pub` (a post-quantum public key, `age1pq1…`, or
a file holding one) before staging.

```bash
# Step 1: Snapshot (fast directory walk)
tapectl snapshot create tv/breaking-bad/s01

# Step 2: Stage (tar stream, cut + encrypt — needs staging disk space)
tapectl stage create tv/breaking-bad/s01

# Step 3: Write a copy to tape (a blank or erased cartridge): initialise it,
#         write it, read every file back, and record where it goes
tapectl volume write L6-0001 --init --full-confirm --move-to home-rack

# Step 4: The next copy, on the next blank cartridge
tapectl volume write L6-0002 --init --full-confirm --move-to offsite
```

**Staging space.** `stage create` writes only a unit's encrypted slices to
staging, never the plaintext stream: GNU tar writes its stream to standard output
from tapectl's exact file list, and tapectl reads it as it passes, checks it, cuts it
at member starts, compresses each slice if the unit asks and encrypts it in memory.
At its peak staging holds the unit's slices, about the unit's stream size. The source
is read once, by tar: each file's sha256 is taken from the stream as it passes, with no
second read and no hashing threads.

**Every slice is read back before it is kept.** As a slice's ciphertext goes to staging,
the same bytes are decrypted in memory, decompressed if the unit is compressed, and
compared with what was encrypted. A slice that does not come back as it went in is
removed and the stage fails, naming the slice: run it again, and if it fails again write
no tapes from that machine or that build until the cause is known. There is nothing to
turn on, and no plaintext touches the disk. Each secret key file in the home's `keys/`
that belongs to the unit's tenant or to the operator is also proved to open every slice.
`stage info` says the outcome:

```
  Reread:    every slice decrypted and checked; opened with 4 of its 5 keys; not proved: op-escrow (the escrow key: its secret is on paper)
```

The escrow key is never proved here, because its secret is on paper: only a use of the
paper key proves it, such as the drill or a `catalog rebuild` with it. A host that keeps no
file of some other key stages all the same, with a NOTE naming the key. A file that is
there and is a different key refuses the stage before anything is read: put the key's own
file back, or, when no copy of it is left, `tapectl key rotate --tenant <tenant>`. A
staging made before 2.5.0, or rebuilt from a tape that does not say, reads `not recorded`.

**The writer's tar.** `stage create` refuses to run with a tar below GNU tar 1.35 built
with ACL support, and says what it found and what the floor is (`config check` says the
same beforehand); see [install.md](install.md#the-writers-tar) for building one. It
also refuses a stream that carries a user or group name where a number belongs, or that
lost a file's ACL, naming the path and the rule. A socket is left out of every unit and
reported at `snapshot create`, because tar writes none.

**Several units at once.** `stage create` takes several unit names, and
`--jobs N` (or `[staging] jobs` in `config.toml`) stages N of them at a time,
the largest first:

```bash
tapectl stage create family/letters family/photos family/video --jobs 2
```

Each unit prints a line as it starts and ends, and the `staged:` lines follow;
while several run there is no live progress line. With more than one at a time,
each unit also gets a session log of its own beside the command's
(`<UTC>-stage-create-<unit>-<pid>.log`, a `/` in the name written as `-`), holding that unit's phases, waits and
progress lines and how it ended, so no two units interleave in one file; the
command's log records each unit's start and end and names its log, and
`tapectl status` lists each unit as its own session.
Every name is checked before anything is staged. If one unit fails, no further
unit is started; the ones already running finish and stay staged, and the error
names what was staged, what failed and what was not started. `collection run
--jobs N` stages the same way. A unit is never
staged twice at once: a second `stage create` of a unit that is being staged
right now is refused.

Before reading anything, it compares the free space with the unit's size (plus
tar's headers). If free space is below that, the unit may or may not fit
(compression and hard-linked files make it smaller), so it
asks. The question is an ADR-0008 Tier-2 one: a terminal gets
`stage unit "…" — proceed? [y/N]`, `--yes` proceeds (the figures are still
printed), and a run with no terminal and no `--yes` refuses. That includes
`collection run` and anything you script. If a stage that
went ahead does run out of room, it stops and the partial slices are removed.

Each stage set also leaves a short stage report (unit, tenant, snapshot, and
every slice's size and hash) in `<home>/stage-reports/`. A home initialised
before 2026-09-29 kept these in `receipts/`; the first command run on it moves
the directory. Nothing prunes them; see
[how fast they and the session logs grow](#watching-a-long-operation-progress-and-the-session-log).

**`volume write` writes everything still staged, not just what you staged in
this sitting** — and it says so before it touches the drive:

```text
about to write to volume "L6-0001":
  tv/breaking-bad/s01 v1: 3 slices, 42.0 MiB
  photos/2019 v2: 1 slices, 8.0 MiB

total: 4 slices, 50.0 MiB
```

That is by design, not a bug: staging happens once and a stage set stays
`staged` until the write that brings its unit to its copy floor (or
`stage clean`) releases it, which is what lets you write the
same data to a second and third cartridge without re-archiving it (ADR-0006).
The consequence is that a stage set left over from last week rides along on
today's tape. **Read the list.** This is write-once media — a tape that
received four units when you meant one cannot be un-written, and under ADR-0003
it cannot even be overwritten without a real erase.

The announcement is display only. It does not prompt, and there is no flag to
select a subset: if the list is not what you want, stop and read
`stage list --owing`. Everything on it still owes a copy, since a write
releases each unit it brings to its copy floor; `stage clean --unit <UNIT>
--force` drops a unit's staged data you do not mean to write, and then start
again. It says so first when that data may be the only copy: no tape in service
holds the version, and its folder is gone or no longer matches. (`stage create`
makes the slices again only from a folder that does.) (`volume write` may
still ask one question — the quiet-host check below — which `--yes` answers.)

**Integrity while writing.** Every staged slice is hashed as it streams to the
drive, and a slice whose bytes no longer match what `stage create` recorded
stops the write before anything is sealed — the tape is left unsealed and
nothing counts as a copy. The check finishes before the slice's last block
reaches the drive, so a slice that fails it never gets its last block or its
end-of-file mark written. Reading the staged file, hashing it and writing the
tape run side by side on separate threads, with up to 256 MiB queued between
them, so the drive is not left waiting on the disk or the hash. Before the tape moves, `volume write` checks only that
each staged slice exists at its recorded size. `--prewrite-hash` adds a full
hash of every staged slice from disk first, so a rotted slice is refused before
any tape I/O, at the cost of one extra full read of the batch (hours for a
full LTO-6). It is off by default (ADR-0012, 2026-09-30) because the streaming
hash already keeps a bad slice off a sealed tape; `volume resume`
and `collection run` take the same flag.

**The fill ceiling.** A write fills at most 97% of the cartridge's capacity by
default (`fill_ceiling` in the drive's `[[backends.lto]]` block; ADR-0012,
2026-10-06). A real end of tape is a clean abort that costs the whole session,
and usable capacity is not fixed: a worn cartridge loses some to the drive's
rewrites, an uneven feed loses more. A write plans up to the ceiling and stops
there: what does not fit stays staged for the next cartridge, and nothing is
refused for it (ADR-0012 item 289; on a drive that declares
`post_warning_bytes`, up to the warning instead). Only a layout whose fixed files
or owed run do not fit is refused before the tape moves, with the overage named
([Over-full plan](troubleshooting.md#over-full-plan-the-pre-flight-capacity-gate)). `--fill-ceiling 0.99` (or
`99%`) raises the ceiling for one write; `volume plan`, `collection plan` and `collection run` take the
same flag. Each completed write records how much of the capacity it used, as a
`write_capacity_used` event (`tapectl report events`): the data and the native
tape the drive used (page 0x0c), each as a share of the capacity. Those figures
are what the default is to be tuned from.

**Cartridge wear.** Before it writes, `volume write` reads the cartridge's wear
figures: the chip's own lifetime record (loads, initialisations,
lifetime MiB written and read, manufacture date, the last drives that loaded it)
and the drive's lifetime counters for this cartridge from the newest page 0x17
reading tapectl journalled (write and read retries, unrecovered errors,
beginning-of-medium passes). It prints them on stderr only when the hardware
raised something (the warnings below); otherwise they are one line in the
session log, and on stderr under `-v`. `tapectl cartridge info <barcode>` shows
the same block. There is no health score: until production data sets thresholds
(ADR-0012, 2026-10-06 item 11) these are figures to read, and the only
`WARNING: worn cartridge?` lines are things the hardware itself raised — TapeAlert
flags on the chip, a medium TapeAlert from the drive (every flag `report
cartridge-health` counts against the cartridge: `Media`, `Media life`, `Nearing
media life`, `Not data grade`, the mechanical cartridge failures, the tape
directory and system area failures, …) raised by any reading since the
cartridge's last passed full readback (not only the newest reading: whether page
0x2E clears on read is unsettled, so a later clean reading proves nothing; #467),
or an unrecovered error on page 0x17. The medium-flag line ends "…(page 0x2E),
last at <when> — and no full readback has passed since".
A warning never stops the write. If you see one, write that batch to another
cartridge and retire this one. A line saying `no reading recorded` means tapectl
has no figure, not that the figure is good.

`tapectl report cartridge-health` ranks every registered cartridge, worst
first, and says why: `ATTENTION` names each reason (a medium TapeAlert raised on
one of its contacts, an uncorrected error counted during one, a volume
quarantined on medium evidence, a rising read-error rate); `NO_EVIDENCE` is a
cartridge with no health reading and no verify that read it back — never
examined, not healthy; `CLEAN` is examined with nothing adverse. A drive or
cleaning TapeAlert raised while a cartridge was loaded is noted against it but
is the drive's, and so is a read-error rise between verifies in two different
drives. A quarantine from a write-session finding is noted, not counted, and so
is a volume whose last verify failed without proving the medium bad (the
drive could not read it — a verify that did prove it quarantined the volume). A
verify still running, or aborted, is not counted at all. The report ends with
what resolves to no registered cartridge — readings, medium TapeAlerts and
rising read-error trends from a contact that identified none, such as a tape
written before 2026-09-13 — by volume and contact, or `unattributed: none`; under
`--json` the cartridges are under `cartridges` and that block under
`unattributed`. `cartridge info` shows the last bind and the last contact of
any kind, and when each volume it carried was mounted and unmounted.

**The confirm after sealing.** By default the write reads back the front index
and the seal marker and checks the seal's binding and the index against what
it wrote; a passing confirm seals the volume (ADR-0012, 2026-10-06). The data
is not read back, so the volume has no full readback until `volume verify`
runs one — see [Monthly — verify a rotating slice of the library](#monthly--verify-a-rotating-slice-of-the-library): `audit`
names every such volume (`no_full_verify`) and `report verify-status` lists
it. `--full-confirm` makes the write read every file back and hash it, which
costs about as long as the write itself (~2.3 h on a full LTO-6); the same six
commands take it, and every copy written as `volume write LABEL --init
--full-confirm --move-to PLACE` has it. A full readback that is interrupted (Ctrl-C, a dropped ssh
session, a reboot) keeps what it has read back clean: `tapectl volume resume
<label>` continues it from there rather than from the first file (the resume
keeps the `--full-confirm` the write asked for, and says so) — unless what it kept is older than the volume's `verify_interval_days`,
in which case it reads everything again (see
[the verify section](#monthly--verify-a-rotating-slice-of-the-library)).

**Logical Block Protection** (1.7.2; ADR-0012 items 161-166). tapectl arms the drive's
Logical Block Protection for each open of the drive it makes, and clears it before it lets the
drive go. Every block it writes carries a CRC that the drive checks before it writes the block;
on reads the drive sends its own CRC with each block, and tapectl checks it. This closes the hop
the default quick confirm leaves open: damage between tapectl and the drive while the tape is
written. It does not read the cartridge back, so `no_full_verify`, `--full-confirm` and
`volume verify` are unchanged. A read whose CRC does not match is a read error, inconclusive
(exit 3), never a quarantine. Nothing on the tape changes: a tape written with LBP reads like any
other, RESTORE.sh included.

`volume info` says what ran on its "Write check" line:
- "Logical Block Protection on every block (the drive checked tapectl's CRC)";
- "none (Logical Block Protection did not run: …); as strong as a write by tapectl 1.7.1";
- "Logical Block Protection on part of the write (…)", when one run of a resumed write had it
  and another did not, as when 1.7.2 resumes a write that an older tapectl began;
- "not recorded (…)" for a volume written before 1.7.2 or rebuilt from tape, which does not say;
- "none yet (no write recorded)" for a volume nothing has been written to.

`--json` gives `write_lbp` (`on`, `off`, `mixed` or null) and `write_lbp_note`.
`report verify-status` ends each row with the same fact ("write check: LBP", "no LBP (…)", "LBP
on part (…)" or "not recorded"), the reason in the brackets as `volume info` gives it, and every
element of its `--json` carries the same two keys.

*When the drive cannot take it.* Some setups cannot arm it: a drive without LBP, an sg node the
service user cannot open for writing, no `sg_modes` or `sg_wr_mode` (sg3-utils), or an HBA that
cannot carry a 524,292-byte block. tapectl then prints one warning per drive per command,
"warning: Logical Block Protection is not available on <device>: <why>", and writes without
it, as strong as a write by 1.7.1 (item 165). A read that cannot arm it says so in the session
log only. No config key turns LBP off. The service user needs read-write on the drive's sg
node, the one the kernel binds to the tape node; on home2 the tape group has it.

*When the drive refuses a block.* With LBP armed, a write error is how the drive refuses a
block whose CRC did not match what arrived: the block changed between tapectl and the drive (in
memory, the HBA, the cable or the drive's buffer). st cannot tell that from any other write
error, so every one is treated as a refusal (item 174). tapectl reads where the drive stopped,
goes back to the start of the file that holds the first block the drive did not take, and writes
on from there, once, from staging, with fresh hashes and CRCs. The session log and a
`write_lbp_retry` event record it. A second refusal in the same run stops the write and leaves
the volume interrupted (exit 4). Check the host-to-drive path first (the HBA, the SAS cable and
its connectors, the drive), then run `tapectl volume resume <label>`. The kernel log names a
refusal "logical block guard check failed".

*After a crash.* A tapectl killed with SIGKILL, a second Ctrl-C or a host power loss can leave
the page armed. Until it is cleared, other programs' reads of the drive (RESTORE.sh, `dd`) fail
with I/O errors; they never return wrong data. The next tapectl command that opens the drive
clears it and says so in a note. Switching the drive off and on clears it too.
`tapectl drive status` shows the page
([What is in the drive right now](#what-is-in-the-drive-right-now)).

Each write already releases, unit by unit, the staging of every unit it brought
to its copy floor ([A typical write session](#a-typical-write-session)).
`stage clean` makes the same judgment on demand: it releases every written unit
that has met its copy floor (the larger of its `min_copies` and the sum of its
`copies_at` targets) and **retains** the ones that have not, naming them
(ADR-0012). So a unit still
short of its second copy keeps its staged bytes — the release cannot quietly
discard the cheap route to a copy your own policy requires — while everything
already safely on tape is freed. `--unit` (and `--version`) narrow what is
considered. `--force` releases the retained ones too, and is wider than the
gate it overrides: it also drops staged data for sets never written to any
tape. Before it deletes slices that may be the only copy of their data (no tape
in service holds the version, and it may not be stageable again) it warns, `THE
STAGED FILES MAY BE THE ONLY COPY of <unit> v<n>`, with the reason, and asks; `--yes`
answers, and without either it deletes nothing. A bare `stage clean` names each set it kept, why, and the write that
releases it, and says the same beside any `--force` it prints. Without `--unit`, `--force` keeps a set an interrupted write session
still needs (`volume resume` continues from it) and one a span in progress
continues from, and names each with the scoped command that releases it
(`tapectl stage clean --unit <UNIT> --version <N> --force`).

A unit already at its copy floor whose set is held only by writes that
ended for good (an `aborted` write on a cartridge that hit the end of its
medium, a `failed` one) is released by the write's own release, so later
writes do not write it again. A sealed tape whose aborted session `volume
resume` can still re-confirm after a full verify keeps that set until then.

It also clears what a killed run left behind (#465, #474): the partial slices
of a set that never finished staging, `<home>/tmp` entries whose newest
file is a day old, and `clone-*` and `compact-*` directories under staging that no
staged set references and that have been quiet for an hour. They are counted as
"leftovers of killed runs removed" (`--json`: `home_leftovers_reclaimed`).
The ciphertext slices (`.tar.age`) of a set already released, which a crash
between the release and its file removals left behind and no catalog row
names, are removed too, and counted with the files removed.

### A quiet host while the tape runs

An LTO-6 drive streams at up to 160 MB/s and *stops and restarts* whenever the
host feeds it slower than about 54 MB/s. Every restart costs tape as well as
time: on a real HP LTO-6 a bursty feed used 1.48 bytes of tape per byte of
data, a steady one 1.00
([measurement](runs/2026-09-23-lto6-capacity-measurement.md)). `volume write`
and `volume verify` each move every byte of the tape through this machine, for
as long as the data takes — hours for a full cartridge.

So, before a write or a verify, make the host quiet:

- Pause anything that competes for CPU, memory or the staging disk: CI runners
  and their systemd timers, container builds, other backups, test suites.
- Do not start heavy disk I/O on the filesystem that holds staging.
- Nothing else touches the drive. Every tapectl command that contacts the
  drive holds its drive lock (`<home>/locks/drive-<node>.lock`) from its
  contact until it exits, so the [daily drive poll](#the-daily-drive-poll)
  skips rather than read the drive under it. The lock does not stop a second
  tapectl command: the kernel's `st` driver refuses a second open on its own
  ("Device or resource busy"), and a command that finds the lock held waits a
  minute and then proceeds without it. The repository's test harnesses, and
  through them `tapectl rehearse`, also take
  `/run/tapectl/tape.lock` and refuse a second user, but a command you type by
  hand does not check that one. On an installed host `/run/tapectl` is the
  service user's own directory (mode 0700), made at every boot by the
  package's `/usr/lib/tmpfiles.d/tapectl.conf`.
- Memory matters too: a process killed for memory pressure mid-write costs the
  cartridge its session (a clean abort to an unsealed tape, but the time is
  gone). Keep a few GB free. tapectl itself holds up to 256 MiB of tape blocks
  in flight while it writes or reads a tape, whatever the size of the data.

The rule is checked, not only stated (ADR-0012). `tapectl host check` reports
the load average, available memory, memory and I/O pressure
(`/proc/pressure/*`, `full avg60`), and any contender process or systemd unit,
each against its limit; it exits 0 when the host is quiet and 1 when anything
tripped, and runs on a machine not yet `init`ed:

```text
$ tapectl host check
load average       2.17 over 16 CPUs = 0.14/CPU             max 1.00/CPU
available memory   6911 MiB                                 min 2048 MiB
memory pressure    0.07% full avg60                         max 10.00%
I/O pressure       4.69% full avg60                         max 10.00%
processes          cargo, rustc, docker, Runner.Worker      contender_processes
units              (none listed)                            contender_units
host check: quiet — nothing listed above is running or over its limit
```

`volume write` runs the same check after its own fact checks and before it
touches the drive (so do `collection run`,
which writes through it, and `volume resume`): when anything trips it prints each
finding — what, what was measured, the limit — and asks. `--yes` answers the
question (the findings are still printed); a session with no terminal and no
`--yes` declines, as every ADR-0008 Tier-2 question does, rather than hang. It
never refuses on its own account: a busy host is a warning you may accept, not
a fact that stops the write.

The limits live in `[host_check]` in config.toml (`init` writes the table
commented out, every key at its default):

| key | default | trips when |
|---|---|---|
| `contender_units` | `[]` | a listed systemd unit is active (a timer is active while armed) |
| `contender_processes` | `["cargo", "rustc", "docker", "Runner.Worker"]` | a process of that exact name (`/proc/<pid>/comm`) runs |
| `max_load_per_cpu` | `1.0` | 1-minute load / CPU count exceeds it |
| `min_available_mb` | `2048` | `MemAvailable` is below it (0 = off) |
| `max_memory_pressure_pct` | `10.0` | memory `full avg60` exceeds it |
| `max_io_pressure_pct` | `10.0` | I/O `full avg60` exceeds it |

The default processes are builds and CI jobs by the name they run under while
working — not the daemons that idle beside them (`dockerd`, `buildkitd`, the
Actions runner's `Runner.Listener`), which would trip every check on a normal
host. Unit names are host-specific, so none are listed by default. If this
host runs timers that should not fire during a write, list them so
`volume write` checks them too:

```toml
[host_check]
contender_units = ["nightly-ci.timer", "photo-sync.timer"]
```

and pause them for the write with `sudo systemctl stop <unit>…` (`start` them
again afterwards). `tapectl host check --systemd-unit <unit>` checks a unit once
without editing the config.

The tape commands also run at a higher priority than the work they compete with
(#432): to `nice -10` and best-effort I/O level 0. The wrapper `tapectl-op`
raises a tape command as root and then drops to the service user;
`tapectl-drive-poll.service` runs at the same priority. Neither replaces the quiet, and each
reaches less than its name suggests:
- **nice** ranks the tape command only among processes in its own cgroup. The
  kernel shares a CPU between cgroups by group weight, so a guest's vCPUs or a
  container in another cgroup are not outranked.
- **The I/O level** takes effect only on a disk whose I/O scheduler acts on
  priorities (`cat /sys/block/<dev>/queue/scheduler`). bfq does;
  mq-deadline does not before Linux 5.14.

On home2 as configured (measured 2026-10-20, #488), neither reaches what
competes with a write: `vm-desk1`'s vCPU threads run in libvirtd's cgroup, and
the staging disks use mq-deadline on a 4.19 kernel. The lever that does work
there is CPU affinity (pinning), a host decision that no part of tapectl
applies. To see what a
running write got, find its process (`pgrep -x tapectl`) and read
`ps -o pid,ni -p <pid>` and `ionice -p <pid>`.

The write itself needs no supervision once it is streaming; the drive's
counters afterwards say whether the feed held: `tapectl volume info <label>`
shows each write's feed ratio (native tape bytes per data byte sent, judged
against 1.05), and `tapectl report health` lists every recorded write, those
above the threshold first. On an HP drive each line also gives the drive's own wear
count, `repositions per 100 MB` (its log page 0x34: "tape direction changes per
100 MB written. The higher the figure the more wear occurs"), and `tapectl report
events` shows it on the `write_feed_ratio` line. A write recorded before the figure
was kept still has the page's raw bytes in the catalog, so it is decoded for those too. The
drive reads it after the whole command, the confirm's rewinds included; it is
not yet known whether it averages since the cartridge was loaded or over the
last stretch written (`docs/research/2026-10-20-write-shaping.md` §6), and it
reads 0 below one direction change per 100 MB. Beside it, when it is known, each
line gives `page 0x02 corrections`: how many times the drive's write error
correction ran across this write (page 0x02's "Total times correction algorithm
processed"), and per GiB written.

**A ratio above 1.05 means what the drive's pages say** (ADR-0012 item 170), and
the warning `volume write` prints names it:
- **Repositions above 0:** the drive stopped and backed up behind an irregular
  feed. That is the host: make it quiet (above) before the next write.
- **No repositions, and a correction jump** (more than 100 corrections per GiB
  written): the drive corrected heavily while the feed was steady. The host is
  not the cause; the drive or the cartridge is. Run a cleaning cartridge
  ([Cleaning the drive](#cleaning-the-drive); `tapectl drive cleaned` records it),
  and check the medium if it happens again after the cleaning. In the drive
  phase the clean writes counted 1 to 7 corrections per GiB and the three that
  used extra tape 1,036 to 7,675, with 0 repositions in every run.
- **Neither:** the warning gives the ratio and names no cause.

In every case the volume is complete and correct; the excess costs capacity, and
the next tape will hold less than planned if it continues. The corrections across
a write are its reading less the drive's previous tapectl contact's, when that
contact was in the same load (`volume write --init` follows its own `volume
init`): the drive keeps counting until the tape is unloaded. On an HP drive, a
write that is the first contact of its load counts from zero, the page having
been cleared at the last unload. Otherwise they are not known (another vendor's
first contact of a load, or a previous contact that recorded no cartridge or took
no reading, such as a drive poll of an empty drive), and no correction cause is
named.

### Check what's pending

```bash
tapectl status
tapectl stage list
tapectl stage list --owing
tapectl volume plan
```

`status` is the place to start: it counts the units by what they need and
names the next command ([Status: where things stand](#status-where-things-stand)).
A unit is **pending** when it has archival work to do: never archived, or dirty
(changed since its last version); `snapshot create` and `stage create`, or a
`collection run`, take it from there. From 1.9.1 `snapshot create --all-pending`
snapshots every pending unit in one run, in name order, then prints a total
(`total: 2 pending units (1 never archived, 1 dirty)`); with nothing pending it
says so and exits 0. It is the same scan `status` and `report dirty` count by, and
it cannot be given with unit names. A version is **staged** when its stage set
waits in staging for a copy it is still owed; the next `volume write` writes it.
A staged unit is not pending: its snapshot exists, so what is left is a write.

`stage list` is every stage set held in staging, so everything the next
`volume write` would carry, with the copies its version has of its unit's copy
floor (`--all` adds the released and failed ones). `stage list --owing` is
narrower: only the stage sets whose version still owes a copy. On the
walkthrough's session, before the first copy:

```text
$ tapectl stage list --owing
Stage Set   Unit                 Version   Status   Slices   Size        Copies   Staged
1           family/letters       v1        staged   1        10.7 KiB    0 of 2   2026-11-22 01:45 UTC
2           photos/2019-italy    v1        staged   1        1.1 MiB     0 of 2   2026-11-22 01:45 UTC
3           photos/2020-garden   v1        staged   1        600.8 KiB   0 of 2   2026-11-22 01:45 UTC
4           work/invoices-2024   v1        staged   1        10.7 KiB    0 of 2   2026-11-22 01:45 UTC
```

A stage set that already has all its copies but is still held (a write passed
`--keep-staging`, say) is only counted on a last line, `N more stage sets have
every copy their own version needs and are only held in staging`, and
`stage clean` decides which can be released; with nothing owed the table is
`no stage set owes a copy`.

`volume plan` plans as many copies as the largest copy floor among the staged
units, and says so in its heading; `--copies N` plans another number. It needs
no drive: it estimates against the configured drive's generation, and
`--generation LTO-5` counts cartridges of another generation that drive can
write.

`--policy-aware` puts first the units a write would help: those `audit` finds
with too few copies, or with no copy at a required location. Each one is named
with what it is short of. `volume plan --policy-aware` only orders the list,
because `volume write` writes every staged set either way. `collection plan
--policy-aware` changes the batches: those units are packed into the first
batches, each group in name order. Batch numbers follow that order, so give
`collection run` the same flag to run the batch you reviewed:

```bash
tapectl volume plan --policy-aware
tapectl collection plan --policy-aware
tapectl collection run movies --batch 0 --label L8-0003 --init --full-confirm --move-to home-rack --policy-aware
```

### Restore

`restore unit` and `restore file` take the unit (and the file's path within
it) as their first words, the volume to read `--from`, and the destination
`--to`. `--unit` and `--file` still name them, the spelling the tape's own
guide uses.

```bash
# Full unit
tapectl restore unit family/letters --from L8-0002 --to /tmp/restore/unit

# Single file (path within the unit)
tapectl restore file family/letters 1998-letter-to-mum.txt --from L8-0002 --to /tmp/restore

# Dry run
tapectl restore unit family/letters --from L8-0002 --to /tmp/restore/unit --dry-run

# Into a directory that already holds an older copy, replacing what collides
tapectl restore unit family/letters --from L8-0002 --to /srv/restore/letters \
  --overwrite

# Every unit on a volume, in one pass over the tape, each into /srv/restore/<unit>
tapectl restore volume L8-0002 --to /srv/restore

# Only some of them, still in one pass
tapectl restore volume L8-0002 --to /srv/restore --unit family/letters --unit mike/notes
```

```text
$ tapectl restore unit family/letters --from L8-0001 --to /tmp/restore/unit --dry-run
would restore "family/letters" v1 from L8-0001 (1 slice) to /tmp/restore/unit

$ tapectl restore unit family/letters --from L8-0001 --to /tmp/restore/unit
restored "family/letters" v1 from L8-0001 (1 slice) to /tmp/restore/unit
owners are restored by number, as the stream has them; the host that wrote them called them:
  user 1000 = alice
  group 1000 = alice

$ diff -r /media/family/letters /tmp/restore/unit && echo identical
identical
```

The `owners are restored by number` lines are the unit's id map, printed after the
restore (the names are the ones the writing host gave the ids, from its `/etc/passwd`
and `/etc/group` only, or an `nscd` where one runs, and empty otherwise; shown here as
`alice`).
When not running as root (which includes the service user) the files come back owned
by the restoring user rather than their archived owners. `--version N` restores an older snapshot; by default the newest version
of the unit on that volume is used. `catalog locate` (below) tells you which
volumes to restore `--from`.

`restore volume <label> --to DIR` restores several units from one volume in
one forward pass over the tape: the drive is opened and rewound once, and the
units are read in the order they lie on the tape, however they were named.
Each unit goes into its own directory, `DIR/<unit name>`, which must be empty
or new. Without `--unit` it restores every unit with written slices on that
volume; `--unit NAME`, repeated, names the set. Each unit's newest version on
the volume is restored, as `restore unit` does by default; for an older
version, use `restore unit --version`. Restoring a whole volume this way costs
one pass instead of a rewind and locate per unit, which is what makes it the
disaster-recovery path ([keys-and-recovery](keys-and-recovery.md#c-the-catalog-is-gone-and-you-hold-the-operator-or-escrow-key)).
One unit's failure does not stop the others: the report lists every unit in
tape order with how it ended, and the command fails when any unit did
(`--fail-fast` stops at the first failure instead). Under a unit that failed,
the report prints the command that restores that unit alone,
`tapectl restore volume <label> --unit <name> --to DIR --overwrite`; running the
whole set again with `--overwrite` would read and extract every unit again. A
destination that fills is not damage: tar's own words for a full disk end that
unit INCOMPLETE naming the full destination, no other copy's cartridge is asked
for, the set stops there (the units after it are `not attempted`), and the
unit's error prints the command that continues with it and the units after it.
"stop" at a cartridge prompt, or Ctrl-C, ends the set at that unit too: the
drive was released for the prompt, so the units after it are `not attempted`
(the restore was stopped at unit "<name>") and have no `restores` row. A
signal before the first unit is begun stops the set before any unit: each is
`not attempted` (the restore was stopped before any unit was begun).
`--dry-run` lists the set without opening the drive.

**When a slice or a file comes back damaged.** Copies are written from one
staging, so a slice damaged on one cartridge is read from another that holds it:
tapectl asks for that cartridge by label and chip serial, resumes the slice
where the first stopped, and keeps the second in the drive while it serves. With
no terminal it refuses by name instead and lists the holders. tapectl reads
around a bad 64 KiB age chunk and leaves out only the members that touch it (in a
compressed slice nothing after the bad chunk decodes, so the members from the chunk to
the slice's end are left out). A slice that no copy can give is left out the same
way: **nothing is ever filled in with zeros**, the members in it are listed as
damaged, and the rest is restored. Next, the damaged files are restored from another
copy of the same version that came from a different staging (a different stage set),
reading only the slices that hold them through that copy's file table, and each is
checked against the sha256 recorded for it. A file no copy can give is named in
`.tapectl-damaged-files.txt` in the restored directory, and the restore exits
non-zero. Use `tapectl drive eject` at the prompt. Another version is never a
source. `--json` carries `substitutions` and the damaged list. Every restored
file is hashed on disk against the unit's file table after `tar` ends
(`--no-file-check` skips that); that check, never `tar`'s exit status, decides what
was restored. Without it nothing says what `tar` made, so under `--no-file-check` a
`tar` that ends with a status other than 0 makes the restore INCOMPLETE, as in
RESTORE.sh (a run tapectl itself closed at a damaged slice does not count: its lost
member stays in the lost list, and the restore stays INCOMPLETE when no copy can fill it). RESTORE.sh, on the heir path, has the same one repair: its
`--paths-from LIST` takes the list a restore left and restores those paths from
another tape of the same unit and version. After a run with `--no-file-check` it names no
repair at first: it says to run the restore again without that flag and with
`--overwrite`, which checks every file and then names the repair of what is still
missing. It cannot read around a damaged chunk,
because it runs the `age` program, so a slice with one is left out whole.

**A unit across cartridges.** A restore may start on any tape that holds part of a
unit: it takes the files that tape holds whole, and asks for the others in slice
order, by label, sticker and chip serial. The answer "skip" (I do not have it), or
nobody at the terminal, restores what this tape holds and lists the rest with the
tapes that hold it. A later run into the same `--to` from another tape adds that
tape's files and leaves alone those that already pass.

**Owners.** `restore` prints the unit's id map (every user and group id the stream
carries, with the name the writing host's `/etc/passwd` or `/etc/group`, or an `nscd`
where one runs, gave it, or none) and `--json` carries it. Files
come back by number; no owner is changed by name, and as a non-root user `tar`
makes the files yours.

Before it opens the drive, a restore checks everything it can without the
tape, and refuses with nothing read
([troubleshooting](troubleshooting.md#restoring)):

- **Space.** A restore writes no slice to disk: each slice is decrypted
  (and decompressed) in memory off the tape and its members are fed to `tar`,
  so `--to` needs about the unit's size free (its "bytes of stream", compressed or
  not) and the drive keeps reading while `tar` extracts. Only the repair of a
  damaged file from another copy extracts first, into a hidden directory inside
  `--to` (on its own filesystem, so the repaired file keeps its owner, times and
  attributes), never in the system temp directory. `restore volume` checks the set as a whole: every restored unit.
  `restore file` needs the slices it reads plus the one file. Pick a `--to` with
  room: `/tmp`, used in these small examples, is often RAM or the root filesystem.
  `--no-space-check` skips the check, for a compressed or thin-provisioned
  filesystem that holds more than it reports free.
- **The destination.** `restore unit` wants an empty or new `--to`
  (`restore volume`, an empty or new `DIR/<unit name>` for each unit), and
  `restore file` refuses when a file of the same name is already there.
  `--overwrite` restores anyway and replaces what collides: each file is made anew
  under its name, so another name of the old one (a hard link, as `cp -al` makes)
  keeps the old bytes. Folders without owner write are opened for it.
- **A key that is not in the home.** `--key FILE` (repeatable) on `restore unit`,
  `restore file`, `restore volume` and `catalog rebuild` adds an age identity file to
  the keys tried, for that command only (ADR-0012 item 107). It is never copied into
  the home, registered as a key, or logged. An heir holding only the escrow secret
  runs `catalog rebuild --from-volume --key escrow.key`, then `restore unit --unit U
  --key escrow.key --to DIR`, and gets chunk salvage and file fill, which `RESTORE.sh`
  cannot do. A file that is not an identity is refused by name before the drive is
  opened.
- **The file.** `restore file --file` must be a path the catalog recorded for
  that version, relative to the unit's root, typed as the name's own bytes.
  `catalog list` and `catalog search` show a name escaped (a backslash as `\\`,
  a tab `\t`, a newline `\n`, a byte that is not UTF-8 `\xHH`); type the bytes
  that form stands for, for example `$'caf\xe9.txt'` in bash, not the form. A
  directory is refused: restore the unit. Only the slices that hold that one file are read off
  the tape, using the unit's file table.
- **A restore that fails partway** — a slice that fails its checksum, a read
  error — has already let `tar` extract what came before it into `--to`. The
  error says so: empty `--to` (or restore again with `--overwrite`) before you
  trust it.
- **A leftover scratch directory.** A repair that was killed, or lost power,
  leaves its scratch directory behind, and it may hold decrypted data. The next
  restore refuses and names it; remove it by hand.

### Search the catalog

```bash
tapectl catalog search "episode01"
tapectl catalog search "episode01" --all-versions
tapectl catalog list family/letters
tapectl catalog locate family/letters
tapectl catalog stats
```

`catalog search` looks in each unit's newest version, the one `catalog list`
lists, and prints its hits in unit and path order; `--all-versions` lists a
file once for every version that holds it. `catalog stats` adds up each
version's own totals: `Files` counts the non-directory entries and `Total` the
bytes of regular files, over every version that still has a file list (a
purged version has none). Releases up to 1.1.0 counted directories as files
and a symlink's target length as bytes, so a figure noted then can read higher.

For each version the catalog records every entry's path, kind (directory,
regular file, symlink or special file), size, modified time, sha256 once
staged, and a symlink's target; each path is stored once per unit, however
many versions hold it. Permissions, owners, ACLs, extended attributes and device
numbers are not in the catalog: the tar stream on tape is their record, and
`tar -tv` on a restored unit's stream lists them. A restore (tapectl's or
RESTORE.sh's) gives back of the extended attributes only those named `user.*`,
as GNU tar does without `--xattrs-include`: `security.*` (file capabilities,
SELinux labels) and `trusted.*` are on the tape and are not set, even as root,
and nothing says so (review 15 B10-6). The unit's file table, which
the catalog keeps and every tenant envelope on tape carries, adds each member's
slice and offsets and its sha256, and records a hard link as a link member
naming the path archived first. A path whose name is not UTF-8 is shown escaped
(`\xHH` for each such byte).

`catalog locate` is the one to know: every copy of a unit, where it is, and
whether it can be relied on.

```text
$ tapectl catalog locate family/letters
Volume    Status   Condition   Location    Snapshot   Slices   Holds   Written                Serviceable   Warehouse   Escrow   Verified
L8-0001   sealed   ok          home-rack   1          1        whole   2026-11-22 01:45 UTC   yes           -           yes      0d ago

note: "Verified" is this catalog's last-known record of each copy's most recent PASSED full readback (a full `volume verify`, or a write's full confirm; a quick one reads none of the copy's bytes and does not count) — not a check of the tape performed just now. "never" means no passed full readback is on record, not that the copy is bad; an aged value does not mean the tape has since failed. Re-run `tapectl volume verify <label>` to refresh it.
```

## Safety Operations

### Locations and Movement

```bash
tapectl location add home-rack --description "Home server rack"
tapectl location add parents-house --description "Offsite backup"
tapectl volume move L6-0001 --to parents-house
```

A location is either a `shelf` (the default: somewhere a cartridge sits) or a
`warehouse` (cold cloud storage — see below). Moving a volume moves its
cartridge with it, and `cartridge move` does the same from the other end.

### Copy Management

```bash
# Check copy counts, and what is short
tapectl report copies
tapectl audit
```

The normal way to make another copy is to write the still-staged data to
another cartridge, with the one command a copy is,
`volume write <NEW-LABEL> --init --full-confirm --move-to <location>`, as in
[A typical write session](#a-typical-write-session). A unit keeps its staged
slices until a write brings it to its copy floor, so between copies they are
still there.

Each further copy goes on a different cartridge, because a cartridge holds one
volume at a time. What stops a second copy landing on copy 1's cartridge is
`volume init`, not the write. The init's File 0 check refuses a tape that
carries a sealed volume, with or without `--force` (ADR-0003). Reusing that
cartridge means saying copy 1 is gone first: `volume retire`, then `cartridge
erase` ([Erasing a cartridge](#erasing-a-cartridge)), which erases the tape in
the drive, reads it back and records it. If the tape was erased some other way
and its chip serial identifies the cartridge, `volume init` finds it blank and
goes ahead. It records the displacement, marks
copy 1's volume `erased`, and warns naming every unit left without a copy
(ADR-0010, ADR-0012). By then copy 1 is already gone.

Before the tape moves, the write checks each version against the copies it
already has (ADR-0012, 2026-10-07). If a copy is already at the destination
volume's location, the write goes ahead with a warning naming that copy.
Copies kept in one place are lost together, and `audit` still reports any
required location with no copy. The write also refuses a destination that
shares its cartridge with a live copy, but only an inconsistent catalog can
reach that: tapectl never records two live volumes on one cartridge.
`collection run` makes the same check before it stages anything, for the
staged sets that will ride along, and `--dry-run` prints the warning.

Once a unit's staging has been
released, copy from an existing tape instead: read its encrypted slices back
into staging, then write them to a new cartridge with the full self-describing
layout.

```bash
# Read slices from tape into staging (source cartridge loaded)
tapectl volume read-slices tv/breaking-bad/s01 --from L6-0001
# Swap in a blank cartridge, then initialise it, write it and read it back
tapectl volume write L6-0002 --init --full-confirm --move-to offsite
```

`--version N` reads one version; without it, every version of the unit on the
tape except those marked reclaimable or purged. The staging directory is checked
for room first, and a read that does not finish removes what it wrote (#474).

### Copies by location

From 1.7.1 a unit can say how many copies it wants at each location, not only
how many in all ([ADR-0012](adr/0012-copies-are-identical-content-cartridges-are-known-by-serial.md)
items 148-160). These are its **copy targets**, the `copies_at` map. A copy *at*
a location is an eligible tape whose recorded location is that one (set by
`volume move` or `--move-to`), or a recorded warehouse deposit there. Like every
count, it is judged per Version: a unit is as covered at a place as its
least-covered current Version, and a spanning Version as its least-covered slice.

**Setting targets.** Register the locations first. A target that names a location
`location add` has not made leaves every unit that takes it unresolvable, and
`config check` cannot see that, because the names are checked against the catalog
when a unit's policy is resolved.

```bash
tapectl location add home-rack --description "Home server rack"
tapectl location add offsite --description "Fire safe at a relative's house"
```

Then set the map at whichever layer fits:
- **one unit**, in its dotfile, a `[policy.copies_at]` table with one
  `location = count` line each:
  ```toml
  [policy.copies_at]
  home-rack = 1
  offsite = 2
  ```
- **an archive set**, `tapectl archive-set edit critical-media --copies-at
  home-rack=1 --copies-at offsite=2` (or `copies_at` in its `[[archive_sets]]`
  table, then `archive-set sync`). Its `required_locations` already counts as one
  copy at each name, and `--copies-at` counts are laid over those names;
- **every unit**, `copies_at = { home-rack = 1, offsite = 1 }` in config.toml's
  `[defaults]`.

The most specific layer that sets the map wins whole: a dotfile that names only
`offsite` drops the `home-rack` its archive set named. The unit's **copy floor**
becomes the larger of `min_copies` and the map's sum, so the dotfile above
(`home-rack = 1`, `offsite = 2`) asks for 3 copies in all at the default
`min_copies` of 2. For a tape-only unit the floor and each target are multiplied
by `[compaction] tape_only_safety_multiplier`, as before: at 2x that unit needs 6
copies, 2 at `home-rack` and 4 at `offsite`. Every key is in
[configuration.md](configuration.md#defaults).

A unit's source can go (tape-only, or a disk that is not mounted), and its
dotfile with it. So tapectl keeps the dotfile's own map in the catalog each time
`snapshot create`, `stage create` or `collection sync`'s adoption of the dotfile
runs with the dotfile present, and uses that copy while the dotfile is absent.
`location rename` rewrites a renamed location in the catalog's maps and in every
dotfile it can reach; change config.toml's `copies_at` by hand.

**What each unit still needs.** `report needs` gives every unit with a target or
short of its copy floor: its copies against the floor, and at each location its
target, its copies there and how far short. `--all` lists every unit, `--json`
gives the same facts.

```text
$ tapectl report needs
needs per location (4 units):
  family/letters (active): 1 of 2 copies, 1 short
    home-rack: target 1, 1 copy
    offsite: target 1, 0 copies, 1 short
  photos/2019-italy (active): 1 of 2 copies, 1 short
    home-rack: target 1, 1 copy
    offsite: target 1, 0 copies, 1 short
  photos/2020-garden (active): 1 of 2 copies, 1 short
    home-rack: target 1, 1 copy
    offsite: target 1, 0 copies, 1 short
  work/invoices-2024 (active): 1 of 2 copies, 1 short
    home-rack: target 1, 1 copy
    offsite: target 1, 0 copies, 1 short
```

With `--location`, it shows one place and each unit's need there, in two groups
(item 158). Group 1 is a unit whose target there is unmet. Group 2 is a unit short
of its copy floor that has no target there and no copy there yet; a unit holding
all its copies at one place is never in group 2 for that place.

```text
$ tapectl report needs --location offsite
needs at offsite (4 units):
  family/letters (active): target 1, 0 copies here, 1 short; 1 of 2 copies, 1 short — group 1: its target here is unmet
  photos/2019-italy (active): target 1, 0 copies here, 1 short; 1 of 2 copies, 1 short — group 1: its target here is unmet
  photos/2020-garden (active): target 1, 0 copies here, 1 short; 1 of 2 copies, 1 short — group 1: its target here is unmet
  work/invoices-2024 (active): target 1, 0 copies here, 1 short; 1 of 2 copies, 1 short — group 1: its target here is unmet
```

`audit`'s `location_presence` reports a location short of its target
([Audit](#audit)), and `volume plan --policy-aware` and `collection plan
--policy-aware` count such a unit as one that needs a copy.

**Writing a tape for a location.** Staging and writing stay two commands, and the
first one never moves a tape:

```bash
# 1. The cartridge that will go to offsite: initialise it (it stays initialised
#    and empty until step 3)
tapectl volume init L6-0007
# 2. Work out what offsite needs, pack it into L6-0007's room, and stage it
tapectl stage for-location offsite --volume L6-0007 --dry-run
tapectl stage for-location offsite --volume L6-0007
# 3. Write only what offsite needs; once sealed and confirmed, the tape is
#    recorded at offsite
tapectl volume write L6-0007 --for-location offsite
```

`stage for-location` judges each unit's need at the location by the two groups
above, from the version a write would put on tape: a new or changed unit's next
version holds no copy anywhere yet, so it is in group 1 or 2 whatever its older
version holds. It then packs the units into the volume's own room, its capacity at
the drive's fill ceiling less the end-of-tape reserve (and on to its plan bound
when the drive declares `post_warning_bytes`):
- what is already staged for the location goes first, and is never staged again
  (when it does not all fit, nothing more is planned, and a warning names it);
- then the owed runs (a span in progress that continues there), then every other
  unit in the one queue, group 1 before group 2 (no unit has a class of its own: every
  unit may continue on the next cartridge, ADR-0012 items 288 and 289). Within group 1 the
  largest shortfall at the location comes first (0 copies there before 1 short),
  the fewest copies in all breaking ties; within group 2, the fewest copies in
  all; then the name (item 152);
- next-fit: the first unit that does not fit closes the tape, and the rest are
  named as waiting for the next tape for that location. On a drive that declares
  `post_warning_bytes` the unit that carries the plan past the cartridge's capacity
  is the last the tape takes, and the drive's early warning ends the tape inside it;
  the rest of it is written first on the next cartridge.

`--dry-run` prints the plan and stages nothing: a heading with the unit count, the bytes and the volume's room under its fill ceiling, then one line per unit with its group, its copies and what is to be done. (Its output is not quoted here: it needs a volume that `volume init` left `initialized`, and the virtual library this page was run on had one cartridge, already sealed.)

Without it, the command snapshots and stages new and changed units as
`collection run` does, and stages an unchanged unit's version from its source. A
unit whose source is gone (tape-only) is read back from a tape that holds it: the
command prints the `volume read-slices --from <LABEL>` lines, grouped by tape in
the order to run them, and you run them with each tape loaded in turn before the
write. A unit whose source is not there is named and skipped. A span in progress
whose next slices continue a range already on a tape (they start after slice 1)
goes only onto a tape for the location of that range (item 159); for any other
location it is named as waiting. A warehouse location is refused: a copy there is
a recorded deposit of a sealed tape, so the refusal names `volume deposit add` and
the tapes that would meet its targets.

`volume write --for-location` writes only the staged sets that still need the
location (and a span that continues there), names the others, which stay staged,
and refuses before the drive is touched when nothing staged needs it. Once the
tape is sealed and confirmed it is moved to the location, as `--move-to` does; a
different `--move-to` is refused. Plain `volume write`, and `collection run`, take
every staged set and know nothing of where the tape goes.

Staging is released unit by unit at each unit's copy floor, as after any write
(items 154, 217): the default judges the floor, not the targets. If a
target is still unmet at that point because the copies landed elsewhere, the next
tape for that location stages the unit again, from its source or by
`read-slices`. When staging has room, `--keep-staging-for-locations` holds each
unit's staging until every one of its `copies_at` targets is met, and the output
names the locations still short:

```bash
tapectl volume write L6-0008 --for-location home-rack --keep-staging-for-locations
```

### Mark Tape-Only

When local disk copies are no longer needed, and every line of
[Before a unit is tape-only](before-tape-only.md) is ticked:

```bash
# Check the local files still match what was staged
tapectl unit check-integrity tv/breaking-bad/s01

# Then mark it tape-only (checks its copies and locations against its policy)
tapectl unit mark-tape-only tv/breaking-bad/s01
```

`check-integrity` compares the files against the checksums of one version,
the newest one that has been staged, and names it. A file whose content or size
differs is `CHANGED` when its modified time moved since the snapshot (an edit,
which the next `snapshot create` archives). When it did not, a content
difference is `BITROT` and a size difference `SIZE_MISMATCH` (from 1.9.1; 1.9.0
called every size difference `SIZE_MISMATCH`). It exits 0 when every file matches or only changed, and 1 when a
file is `BITROT`, `MISSING` or a `SIZE_MISMATCH`, which is when the disk copy
can no longer be trusted. A file you changed or deleted since an
older version is not reported. A version you have snapshotted but not yet
staged has no checksums, so the check uses the version before it and says so.

```text
$ tapectl unit check-integrity work/invoices-2024
integrity check for "work/invoices-2024" against v1's checksums:
  OK:            0
  CHANGED:       1
    2024-001.txt — CHANGED
1 file changed since the snapshot (v1): `tapectl snapshot create work/invoices-2024` archives it
$ echo $?
0
```

The same file with its old modified time put back is `BITROT`, and the exit is 1:

```text
$ tapectl unit check-integrity work/invoices-2024
integrity check for "work/invoices-2024" against v1's checksums:
  OK:            0
  BITROT:        1
    2024-001.txt — BITROT
```

`mark-tape-only` checks the unit against the floors it will be held to once it
is tape-only. They come from its own resolved policy (dotfile > archive set >
`[defaults]`): its copy floor, the larger of `min_copies` (2 by default) and
the sum of its `copies_at` targets; copies in `[defaults] min_locations`
distinct locations (2 by default); and its target at every location of its
`copies_at` map, by name (an archive set's `required_locations` counts as one
copy at each; see [Copies by location](#copies-by-location)). A tape-only
unit's copy floors, the copy floor and each location's target, are multiplied
by `[compaction] tape_only_safety_multiplier` (2 by default; ADR-0012,
2026-10-12). The number of distinct locations is not. So at the defaults it
needs 4 copies in 2 locations, and 2 copies at each named location. It also checks that nothing changed on
disk since its last snapshot, and that its newest version is on tape (a newest
version staged and not yet written, for one, is on no tape even when an older
version meets the floor). While a `db import` is not settled it asks as well when a
copy of the unit is on a volume that import brought back into service, or when which
volumes came back is not known: such a tape may not hold what the catalog says, and
the question says whether some copies rest on one or all of them. A unit that meets
all of it is marked with no question asked.

A shortfall is a risk you may knowingly accept (ADR-0008 Tier 2), so it is
asked about rather than refused: a terminal shows each shortfall and asks
`mark unit "…" tape-only — proceed? [y/N]`, `--force` or the global `--yes`
confirms in advance, and a session with no terminal and neither flag refuses,
naming each one. No command marks a unit active again: `snapshot create` and `stage
create` still take it by name, but `audit` and `report dirty` no longer say when its
folder changes:

```text
$ tapectl unit mark-tape-only family/letters < /dev/null
error: mark unit "family/letters" tape-only refused: non-interactive session with no confirmation given — refusing rather than assuming consent (re-run with --yes to proceed)
insufficient copies: 1 < 4 required by unit "family/letters"'s policy (tape-only 2x)
insufficient locations: 1 < 2 required ([defaults] location floor)
coverage for unit "family/letters" rests on L8-0001, last verified 0 days ago
no command marks "family/letters" active again, and `audit` no longer says when its folder changes
(`--force` or `--yes` confirms this in advance)
```

Three things no flag passes (ADR-0008 Tier 3): a unit that no tape holds, a unit
whose every copy is on volumes that a `db import` not yet settled brought back
([Database Operations](#database-operations)), and a unit whose
policy cannot be resolved, such as one with a malformed dotfile. The gate will
not guess at a policy. "No tape holds it" means no copy of any of its
versions still in service on a volume that is not retired, erased or
quarantined: a unit never archived, one snapshotted or staged but never written,
one whose every copy is on such a volume, and one whose only copies are of
versions given up (`reclaimable` or `purged`), which no floor counts.
`--force` and `--yes` do not pass it, and neither does a
snapshot: the refusal names the write to make first, and once one tape holds the
unit, a shortfall below the floor is a question again.

```text
$ tapectl unit mark-tape-only family/recipes --yes
error: unit "family/recipes" has no copy on any tape: v1 is staged and not yet written. Marking it tape-only would greenlight deleting the only copy of its data, and this cannot be overridden (ADR-0008 Tier 3): not by --force, not by --yes. Write it to tape first: `tapectl volume write <LABEL>`, which writes the staged version.
```

### Retire a Volume

```bash
# Shows impact analysis: which units lose copies
tapectl volume retire L6-0001
```

See [Before moving a tape](#before-moving-a-tape) for what the impact analysis
shows.

### A tape failed or is lost

A tape that failed (`volume verify` or a write's confirm quarantined it, exit 2
or 6) no longer counts as a copy. A tape that is lost or destroyed (the box
burned, the courier lost it) still does until you say so. Either way the copy it
held is rebuilt on a new cartridge from what survives: the units' sources, or
another tape of the same units. Here the failed or lost tape is `L6-0003`, its
place `offsite`, and the new cartridge `L6-0009`.

1. **A lost tape only: say the copy is gone.** `volume retire` shows which units
   lose a copy and asks; it refuses outright if `L6-0003` holds the last copy of
   any version (then that data is gone with the tape, and nothing here brings it
   back). A quarantined tape skips this step until step 5: it is no longer a copy,
   and what still reads off it may be needed.
   ```bash
   tapectl volume retire L6-0003
   ```
2. **See what is short.** `audit` names every unit below its copy floor or its
   place's target, and the commands that fix it:
   ```bash
   tapectl audit --action-plan
   ```
3. **Stage the copy for the place the old tape was.** Initialise the new
   cartridge, then let `stage for-location` work out what that place needs and
   stage it: a unit whose source is on disk is staged from it (a version its
   folder no longer holds is read back from a surviving tape), and a tape-only
   unit (`unit mark-tape-only`) is read back from a surviving tape. An active or
   missing unit whose folder is gone is not read back: the plan skips it as one
   that cannot be staged, and names it. For what is read back it prints the
   `volume read-slices <UNIT> --from <LABEL>` lines, grouped by tape: load each
   tape it names (never the failed one) and run them before the write.
   ```bash
   tapectl volume init L6-0009
   tapectl stage for-location offsite --volume L6-0009 --dry-run
   tapectl stage for-location offsite --volume L6-0009
   ```
4. **Write it.** `--for-location` writes only what that place still needs, and
   records the tape there once it is sealed and confirmed:
   ```bash
   tapectl volume write L6-0009 --for-location offsite --full-confirm
   ```
5. **Retire the old tape and its cartridge.** A failed tape's volume is retired
   now, once the new copy is confirmed (a lost one was in step 1). Then the
   cartridge, so nothing writes to it again; it asks every time:
   ```bash
   tapectl volume retire L6-0003
   tapectl cartridge retire L6-0003 --reason "failed verify 2026-12-21"
   ```
   For a lost cartridge, give the reason that says so (`--reason "lost in
   transit"`). A failed cartridge goes to the bin, or is kept for the forensics
   of [Troubleshooting](troubleshooting.md).

Then `tapectl audit` again: it should be clean of the units the old tape held.
[Copies by location](#copies-by-location) says how `stage for-location` chooses
and packs the units, and why it stages from the source rather than from a tape.

## Policy and Compliance

### Archive Sets

An archive set is a named policy (minimum copies, required locations, verify
interval, …) that units can be assigned to (`unit init --archive-set`). Policy
resolves in three layers: the unit's dotfile, then its archive set, then
`[defaults]` in config.toml. Not every key exists in every layer. A dotfile's
`[policy]` table takes only `checksum_mode`, `compression`, `slice_size`,
`warehouse_copies` and `copies_at`. `required_locations` exists
only on an archive set; from 1.7.1 every layer can name places, with a count each,
through `copies_at` ([Copies by location](#copies-by-location)). `verify_interval_days` exists on an archive set and in
`[defaults]`, where it is 365 days when the file does not say, so every unit has one.

```bash
# Create a policy template
tapectl archive-set create critical-media \
  --min-copies 3 \
  --required-locations "home-rack,parents-house" \
  --verify-interval-days 180

# Apply the [[archive_sets]] tables in config.toml
tapectl archive-set sync
```

`--required-locations` takes the names of registered locations (see
[Locations and Movement](#locations-and-movement)), and they are checked by
name everywhere: `audit`, `unit mark-tape-only` and `snapshot mark-reclaimable`
all want a copy *at each named place*, not merely copies in that many places.
From 1.7.1 `required_locations` is shorthand for a copy target of one at each
name, and the names count towards the copy floor: a set whose
`required_locations` name more places than its `min_copies` needs one copy per
name. `--copies-at NAME=N` (repeatable) sets counts other than one.
A name that is not registered is refused, dry run or not:

```text
$ tapectl archive-set create critical-media --min-copies 3 --required-locations "offsite,parents-house" --verify-interval-days 180
error: --required-locations names "parents-house", which is not a registered location (registered locations: offsite). Register a location first with `tapectl location add <name>`, or fix the spelling.
```

`archive-set sync` writes only the keys each `[[archive_sets]]` table in
config.toml names. For those keys config.toml wins, so an `archive-set edit`
of one is undone by the next sync; change the file instead. A key the table
leaves out keeps whatever `create` or `edit` set. A table whose
`required_locations` names an unregistered location stops the sync before any
set is written.

```text
$ tapectl archive-set sync
sync: 1 created, 0 updated, 1 unchanged from config.toml
```

### Audit

```bash
# Check compliance
tapectl audit

# Show remediation commands
tapectl audit --action-plan

# JSON for scripting
tapectl audit --json
```

Exit codes: 0 = clean, 1 = warnings, 2 = violations, and 2 means nothing
else: an audit that stops on an error exits 70 (75 when the catalog was busy).
The audit is advisory: it changes the exit code and nothing else, and never
blocks a command.
Without `--action-plan` it ends by pointing at it (`for the fixes: tapectl
audit --action-plan`). `--action-plan` adds one ACTION PLAN block after the
findings: one line per fix, each naming the units (or `archive`) it is for, so a
fix several units share is written once:

```text
$ tapectl audit --action-plan
VIOLATIONS (4):
  [copy_count] family/letters: has 1 copy, needs 2
  [copy_count] photos/2019-italy: has 1 copy, needs 2
  [copy_count] photos/2020-garden: has 1 copy, needs 2
  [copy_count] work/invoices-2024: has 1 copy, needs 2
WARNINGS (2):
  [escrow_kit_missing] archive: 1 sealed volume exists but no heir kit has ever been generated — nothing off-site can decrypt it
  [drill_age] archive: no heir drill is recorded: nothing shows that RESTORE.sh restores a tape with the stock tools alone
ACTION PLAN (3 fixes):
  fix: tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location> — for 4 units: family/letters, photos/2019-italy, photos/2020-garden, work/invoices-2024
  fix: tapectl key escrow-kit <DIR> — for archive
  fix: run RESTORE.sh from a sealed tape as an heir would (docs/handoff.md), then tapectl drill record LABEL — for archive
audit: 4 violations, 2 warnings (exit 2)
```

A unit with no copy yet whose version is staged gets the one copy loop,
`tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>`;
a never-archived unit gets its `snapshot create` and `stage create` before it;
a unit whose staging is gone gets the `volume read-slices` that brings it back.
A unit with nothing staged that lies under a configured collection gets that
collection's run instead, the command `status` gives for it, on one line for
every such unit of the collection (2.5.0):
`tapectl collection run <name> --label <NEW-LABEL> --init --full-confirm --move-to <LOCATION>`.

One missing copy is one fix (2.5.0), but for a tape-only unit's `location_count`,
which keeps its own (a copy another fix sends to a place that holds none counts for it
too: write that one first, and audit again). Where a unit is short both by count
(`copy_count`) and at a named place (`location_presence`), both findings carry
the same fix, the one that says where the copy goes, and every further copy
owed is named once after it: `(then the same again, one new copy each, for:
<places>)`, and `for <n> more copies, kept wherever you choose` for what the
copy floor asks beyond the named places. After a fix that stages (a snapshot and stage,
a re-stage, a collection's run) the note is instead that each further copy is a
`volume write` of the same staged data.

`location_presence` compares a unit's copy targets (its resolved `copies_at`
map, an archive set's `required_locations` counted as one copy at each name),
by name, with where its copies actually are: a missing place reads
`no copy at required location offsite (policy requires home-rack, offsite; copies are in 1 location)`,
and its fix ends in `--move-to offsite`. A target
above one names its count: `has 1 copy at required location offsite, needs 2
(policy requires 1 at home-rack, 2 at offsite)`. A `required_locations` name that
is not a registered location counts as missing; a `copies_at` name that is not one
makes the unit's policy unresolvable. A tape-only unit needs
`[compaction] tape_only_safety_multiplier` copies at each named place
(ADR-0012, 2026-10-07): at the default 2x, one copy at `offsite` reads
`has 1 copy at required location offsite, needs 2 (tape-only 2x) (policy requires offsite)`.
Its `copy_count` is multiplied the same way (ADR-0012, 2026-10-12): a
tape-only unit with `min_copies = 2` and two copies reads
`has 2 copies, needs 4 (tape-only 2x)`. `copy_count` judges the copy floor,
the larger of `min_copies` and the `copies_at` sum, so a unit whose targets
add up to more than its `min_copies` needs that many copies in all.
`location_count` is the places half: a tape-only unit whose current Version sits in
fewer places than `[defaults] min_locations` (2 by default, never multiplied) reads
`has copies in 1 location, needs 2 ([defaults] min_locations)`.
`snapshot mark-reclaimable` asks the same of the version that supersedes.

Two warnings name content no tape holds yet. `dirty` also fires for a unit
whose newest version was never staged (`stage create` failed or never ran,
so the source matches the snapshot but nothing holds it) while an older
version is on tape; the fix is `tapectl stage create UNIT` and the copy
loop. And it fires for one whose newest version is staged and not yet written,
from `stage create` until the write: what is staged is not a copy. The fix is
that write. `status` counts a never-staged one as pending (`unstaged`), and so does
`unit mark-tape-only`, which lists it among the facts it asks about.
`collection_unsynced` names the folders under a `[[collections]]` root that
are not units, so a new folder cannot sit unnoticed between runs of
`collection sync`: one warning per collection (exit 1), the fix
`tapectl collection sync` (it syncs every collection), and `status` shows
the count as `not units`.

### Reports

```bash
tapectl status
tapectl report copies --unit family/letters
tapectl report needs --location offsite
tapectl report needs --all
tapectl report capacity --per-volume
tapectl report compaction-candidates
tapectl report events --days 30
tapectl report failed-stages
```

`status` is the overview: the home, the sessions, the units by state, the
volumes due a verify and the next commands
([Status: where things stand](#status-where-things-stand)); `report summary`
became it in 1.9.0, and `stage list` holds what its `Staging` line counted.

Which units are short of copies is `audit`'s to say, with the fix for each;
`status` counts them. `report needs` says how short, and at which place, and
`report copies` which tapes hold a unit. `unit list --status tape_only` lists
the units whose tapes are all there is.

A unit may be held across cartridges, as
ranges (runs of its slices, one per tape): every unit continues on the next cartridge at
the drive's early warning, with nothing to set (ADR-0012 items 288 and 289). A range is not a copy on its own.
`report copies` lists a tape that holds a range of a unit's current version
among its tapes, and names it on a `ranges:` line under the unit, with the
slices it holds.

`report failed-stages` lists every `stage create` that ended without staging
its unit, and the time each cost. A failed stage restarts its unit from the
beginning ([why](troubleshooting.md#why-a-failed-stage-starts-over); ADR-0012
item 91), so this is the record to judge that cost by. It reads only what
the catalog already keeps: when the attempt started, and the last moment it
recorded (its phases, tar's report, its source check).

The shape of the report (the `<...>` are placeholders; no failed stage was recorded in the run this page was made from):

```text
$ tapectl report failed-stages
failed stages (2):
  <unit> v<n> (stage set <id>): started <time>, failed <time>: <h> hours lost
  <unit> v<n> (stage set <id>): started <time>, no end recorded (the process stopped before it could record one): hours lost unknown
total: <h> hours lost, not counting 1 stage with no end recorded
```

An attempt that stopped before it recorded anything (a crash, a power loss)
has no end, and is left out of the total. With none recorded it prints
`no failed stages recorded`. `--json` gives `failed_stages` (each with
`unit`, `version`, `stage_set_id`, `started`, `failed` and `hours_lost`),
`count`, `total_hours_lost` and `without_recorded_end`.

`report needs` (1.7.1) gives each unit's copy targets, copies and shortfall per
location; it is described under [Copies by location](#copies-by-location).

The full list of reports is in the [command reference](cli/report.md).

### Scripting against tapectl

The global `--json` flag makes a command print machine-readable output on
stdout; log lines always go to stderr. Only the commands in the rows above
"every other command" put a finding in their exit status (the whole list, by
code, is in the [command reference](cli/README.md#exit-codes)):

| command | 0 | 1 | 2 | 3 |
|---|---|---|---|---|
| `audit` | clean | warnings only | violations, and only violations: an error exits 70 | — |
| `volume verify` | every checked file matched | — | the medium is proven bad: the volume is quarantined and no longer counts as a copy | inconclusive: a drive or transport failure, or any error, including a command line that does not parse |
| `db fsck` | clean | findings that are not corruption (rows whose parent is missing, a search index that does not match, contradictions in the records), repaired or not | the integrity check failed, or an error | — |
| `unit check-integrity` | every file matches, or only changed since the snapshot (`CHANGED`) | a file is `BITROT`, `MISSING` or a `SIZE_MISMATCH` | an error | — |
| `collection sync`, `status`, `plan`, `run` | clean, every unit ran | warnings: a unit or folder refused (its dotfile, an invalid name), something under the root that belongs to no unit, a unit marked missing; the rest ran | errors: a root that is not absolute or does not exist, an unknown tenant or archive set, permission denied, a dotfile that could not be written (`run`: the write family's codes, below). Every collection is still swept, and the exit is the worst seen | — |
| `host check` | quiet | something tripped | an error | — |
| the write family: `volume write`, `volume resume`, `collection run` | sealed and confirmed | (`collection run` only) sealed, and a unit was refused | an error with the medium untouched: nothing was written | the confirm was inconclusive; more codes below |
| `config check` | the config loads | — | it does not, or an error | — |
| `restore raw-volume` | every named file dumped and checked, from a whole tape | a damaged tape, every named file dumped and checked (`damage` under `--json`) | a file failed its checksum or did not read, or an error | — |
| `drive poll` | recorded, the drive reported nothing | recorded, and the drive raised a TapeAlert or reported an unrecovered error (named) | no reading, or a reading the catalog could not record, or an error | — |
| `drive cleaned` | recorded | recorded, and the cleaning cartridge is at or past its rated life (replace it) | not recorded: the drive gave no serial, or the cartridge named is not registered; or an error | — |
| `cartridge erase` | erased and verified, nothing to erase, or `--dry-run` | — | refused, the tape untouched, or an error | erased, the read-back reached no verdict; also 4 (the erase failed part-way) and 6 (the read-back contradicts the erase), nothing recorded for any of the three: run it again on 3 or 4 |
| `unit discover` | every folder registered, or already the unit at its path | a folder was refused or failed; the rest were registered | an error | — |
| `catalog rebuild` | rebuilt | rebuilt, and a unit's name or owner on the tape disagrees with the catalog's, which is left as it is (`units_disagreeing` under `--json`) | an error | — |
| `status` | shown | — | the catalog could not be read (not initialized, or damaged); 75, not 2, when it was only busy | — |
| every other command | it ran, whatever it found | — | an error, including a usage error | — |

From 2.5.0, within 2.x: an exit code keeps its meaning and none is reused; the table
here is the whole list. Under `--json` a key keeps its name and type, keys are only
added, and a document that is a list stays a list. A code or key that must change
moves the minor version and is named in that release's notes. Not stable: the words of
messages, the strings in `status`'s `next` and `audit`'s `action` (they are commands
for a person), and table layouts. `tapectl --version` says which release a script is
talking to.

Any command that opens the catalog exits 75 when another tapectl process held
it too long: nothing changed, run it again (`volume verify` exits 3 there).

The write family goes past 3 (ADR-0012, 2026-10-07; the full table is in
[Troubleshooting](troubleshooting.md#the-write-family-0-2-3-4-5-6-or-75)):

| exit | the tape and the session | next |
|---|---|---|
| 0 | sealed and confirmed (a step after it that failed is a `warning:` line) | nothing, or the command the warning names |
| 2 | untouched: refused before anything was written, or a usage error | fix the error, run it again |
| 3 | sealed; the confirm reached no verdict | `volume resume <label>` |
| 4 | interrupted part-way (a signal, a drive or disk error) | `volume resume <label>` |
| 5 | aborted: cannot resume. The medium's end, or a staged slice that changed | a slice that changed: once it is right, `volume write <label>` again. The medium's end: that cartridge cannot take this write (written again it meets the same end), so `volume write <NEW-LABEL> --init` on another cartridge |
| 6 | the medium proven bad, quarantined | another cartridge |
| 75 | the catalog was busy, nothing written | run it again |

`collection run` exits with the worst outcome among its copies, in the order
6, 5, 4, 3, 2, 0. A wrapper that retries can therefore act on the code alone:
resume on 3 or 4, page someone on 6. On 5 it cannot act on the code
alone: the message says which cause, and an end of the medium wants another
cartridge, never the same label again. Older builds exited 2
for all of these ([Troubleshooting](troubleshooting.md#the-write-family-0-2-3-4-5-6-or-75)).

Exit 0 says the tape is sealed and confirmed, not that it took everything
staged: a tape that reached the drive's early warning seals short, and the
units it could not finish continue on the next cartridge. Under `--json` the
document says which, in the same keys from `volume write`, `volume resume`
and each tape of `collection run`: `ending` (`"full"` or `"short"`),
`ended_after` (the last tape file of a short one, else null), `range_units`
(the units this tape holds a run of slices of, with the slices),
`deferred_units` (staged units it took nothing of: they wait for the next
tape) and `keep_together` (the tapes that make one whole copy between them).
`volume write` and `volume resume` also give `summary` (what the volume
holds) and `next_command` (the next copy's command, or null).

Every other command reports what it finds in its output only, and exits 0
whatever that is: `report needs` exits 0 with units short of a copy (`audit` is the
command whose exit code judges). `unit check-integrity`'s counts are in its `--json`
too: `bitrot`, `changed`, `missing` and `size_mismatch` (all 0 when every file
matches), and a detail per file that does not. A file changed since the snapshot is
`CHANGED` when its modified time moved, compared to the nanosecond for a snapshot taken
by 2.5.0 or later; an older snapshot recorded whole seconds, so an edit within the
second of it reads `BITROT`:

```text
$ tapectl --json unit check-integrity work/invoices-2024; echo "exit=$?"
{
  "bitrot": 1,
  "changed": 0,
  "details": [
    {
      "path": "2024-001.txt",
      "status": "BITROT"
    }
  ],
  "missing": 0,
  "newer_version_without_checksums": null,
  "newer_version_without_files": null,
  "ok": 0,
  "size_mismatch": 0,
  "unit": "work/invoices-2024",
  "version": 1
}
exit=1
```

A detail carries `"mtime_recorded": false` when the version recorded no
modified time, so a changed file could not be told from rot and is counted as
`BITROT`.

Under `--json` an error is JSON too: one document on stdout,
`{"error": "…", "exit_code": N}`, with the code the command exits anyway, and
the usual `error:` line still on stderr. A refusal that carries a report (a
retirement's impact, a consent refused) is that report's document with `error`
and `exit_code` beside its keys. A usage error clap finds is the same document.
A spelling 1.x had and 2.0.0 does not is a usage error of the same shape:

```text
$ tapectl --json report pending
{
  "error": "unrecognized subcommand 'pending'\n\nUsage: tapectl report [OPTIONS] <COMMAND>\n\nFor more information, try '--help'.",
  "exit_code": 2
}
```

`--help` exits 0 everywhere. Older builds exited 2 from `volume verify` for a
bad medium and for every error alike. A script that retried a verify on 2 must
now retry on 3, and replace the cartridge on 2.

With no terminal on stdin, a command that would ask for confirmation (an
ADR-0008 Tier-2 question, such as `unit mark-tape-only` below policy, or
`stage create` when the staging directory may be too small) refuses and
exits 2 rather than assume consent. Pass the global `--yes`, or the command's
`--force` where it has one, to confirm in advance.

These `--json` fields changed incompatibly from older builds:

| command | before | now |
|---|---|---|
| `report summary` (1.9.0) | the summary's keys | the command is `status`, a different document: `home`, `home_source`, `home_pointer`, `logs_dir`, `sessions`, `units` (counts by state), `due_verify`, `interrupted`, `next` |
| `report pending` (1.9.0) | a row per stage set that owes a copy | the command is `stage list --owing`; every `stage list` row carries `copies`, `copy_floor` and `owing` |
| `stage clean`, `report needs` (1.9.0) | the copy floor as `min_copies` (`retained[]`), `floor` and `floor_short` | `copy_floor` (and `copy_floor_short`), the copy floor's one name |
| `unit list`, `unit init`, `unit info` (1.9.0) | `tenant_id`, `archive_set_id` | `tenant`, `archive_set`: names; ids a later command takes (a stage set's, a contact's, an event's) stay |
| `key list` (1.9.0) | one tenant's keys | every tenant's without `--tenant`, each row with `tenant` |
| `snapshot create`, `stage create` (1.9.0) | a bare object for one unit | an array of one object per unit, however many were named |
| `report reclaimable` (1.9.0, was `report supersedable`) | the count as `supersedable` | `reclaimable` |
| `report dirty` (1.9.0) | a never-archived unit's state `new` | `never_archived` |
| the listings and reports (1.9.0) | times as the catalog stores them (`2026-11-04 10:30:00`) | RFC 3339 with `Z` (`2026-11-04T10:30:00Z`); the stored values are unchanged |
| every command (1.9.0) | an error on stderr only | the JSON document above on stdout, and the `error:` line on stderr |
| `report summary` | `staged_pending` | removed; `stage_sets_held` (every stage set in staging) and `stage_sets_owing_a_copy` (those whose version is still short of copies) replace it |
| `report summary` | `tenants` counted the operator | `tenants` excludes the operator |
| `report pending` | a row per staged stage set | a row only per stage set that still owes a copy, with new `copies` and `min_copies` (`null` when the unit's policy cannot be resolved) |
| `report compaction-candidates` | `total_bytes` | `data_bytes`: live plus reclaimable archive data, without the fixed per-volume metadata; `utilization` is `live_bytes / data_bytes`, and `flagged` also needs `reclaimable_bytes > 0` |
| `key list` | the escrow row's `key_type` was `"primary"` | `"escrow"` (`is_escrow` is unchanged) |
| `config show` | `defaults.min_copies_for_tape_only`, `defaults.min_locations_for_tape_only` | `defaults.min_copies`, `defaults.min_locations`; it mirrors config.toml, and a fresh one no longer has empty `collections` and `archive_sets` |

Additions a parser can ignore: `db backup` gains `keys_dir` (`null` when no
keys were copied), `size_bytes` (the copy it wrote) and `keys_bytes` (the key
files it copied, 0 when none), `db stats` gains `journal_growth` (see
[The journals are never pruned](#the-journals-are-never-pruned)),
`archive-set sync` gains `unchanged`, `archive-set info`
gains `warehouse_copies`, `preserve_xattrs`, `preserve_acls`
and `dirty_on_metadata_change`, `key import --reactivate` prints
`alias`, `fingerprint` and `reactivated`, and `unit check-integrity` gains
`version` (the version it compared against) and
`newer_version_without_checksums` (`null` unless a newer version is not yet
staged).
`report verify-status` gains `started` beside `completed`, and its text line
prints both, each named. `volume info`'s `first_write` is when the volume's
first write began (it was the time that write finished, the same as
`last_write`), for volumes written before this change too.
`collection sync` and `collection status` gain `outside`: each entry under the
root that belongs to no unit, as `path` and `kind`.

## Warehouse Copies (Cold Cloud)

A **warehouse** is a location kind (ADR-0006) that holds cold cloud storage —
S3 Glacier / Deep Archive and equivalents — rather than physical cartridges.
It sits alongside your shelves in the same location list, and a copy recorded
there counts toward `min_copies` and toward distinct-location counts exactly
like a tape does.

**tapectl does not upload anything.** The scope was settled deliberately: you
move the bytes yourself with the documented external procedure (`rclone` or
`aws-cli` against the sealed volume), and then you *record* that copy in the
catalog so every derivation — `audit`, `status`, `report copies`,
the retire and mark-tape-only gates — can reason about it. There is no
upload command, no polling, and no credentials anywhere in the config.

### Creating a warehouse location

The endpoint or prefix goes in the description. There is no separate URI
field, on purpose.

```bash
tapectl location add glacier --kind warehouse \
  --description "s3://my-archive-bucket/tapectl"

tapectl location list
tapectl location info glacier
```

### The deposit procedure

tapectl does not run any of step 2 for you — it produces the bytes and records
the result.

> [!NOTE]
> The `rclone` and `aws` lines were **not** run when this was written — they
> are transcribed from vendor documentation and are the part of this procedure
> to re-check against your own installed version before you rely on it. Do a
> dry run against a scratch bucket before your first real deposit; `rclone copy
> --dry-run` will tell you if a flag has moved. The way back (the last part of
> this section) is the Layout 3 heir path of `docs/design/volume-format-v3.md`
> §7.2 applied to the dumped files. Its manual steps and its write-back to a
> blank cartridge were rehearsed on mhvtl on 2026-11-20
> (`docs/runs/2026-11-20-warehouse-write-back.md`); rehearse it yourself, on a
> small volume, before you rely on a deposit.

**1. Dump the sealed volume to a directory.** `restore raw-volume` reads a
tape using only what is on the tape itself and verifies every file against the
front index as it goes. The catalog need not know the tape; the command only
needs an initialized home, any one:

```bash
tapectl restore raw-volume --to /staging/MHVTLR3 \
  --from MHVTLR3
```

`--from` is a wrong-tape guard against the tape's own reported label, not a
catalog lookup. Expect output like `dumped 25 files … verified: 23
mismatched: 0 unverifiable: 2`. **`mismatched` must be 0.** The two
unverifiable files are always the front index and the seal marker — neither
can carry its own hash — so `2` is the correct number, not a warning. A file
that does not read is listed and the dump goes on to the next; the command then
fails, naming the `--positions` command that tries the files not dumped again. A
destination that will not take the bytes (a full or failing `--to`) is no fault
of the tape's: it stops the dump, and the files before it that read stay
dumped. A `DAMAGED` line (`damage` under `--json`) says what a damaged tape did
not give and what the dump read instead; the command then exits 1, not 0, though
every file it names was dumped and checked.

Files land named `{position:04}_{type}.bin`, e.g.:

```text
0000_id_thunk.bin           0006_operator_envelope.bin
0001_system_guide.bin       0007_operator_envelope_backup.bin
0002_restore_sh.bin         0008_tenant_envelope_backup.bin
0003_front_index.bin        0009_tenant_envelope_backup.bin
0004_tenant_envelope.bin    0010_data_slice.bin  …  0023_data_slice.bin
0005_tenant_envelope.bin    0024_seal_marker.bin
```

**2. Upload, splitting hot from cold.** ADR-0006's zone split is the whole
point: metadata at instant-access, slices at deep-archive. Everything that is
*not* a `data_slice` is metadata and must stay instantly readable — an
operator who cold-stores the front index cannot even enumerate what they
deposited without paying for a restore request first, which defeats the split.

```bash
# Metadata zone -> instant access. Small: a few hundred KB in total.
rclone copy /staging/MHVTLR3 s3:my-archive-bucket/MHVTLR3/ \
  --exclude '*_data_slice.bin' --s3-storage-class STANDARD

# Slices -> deep archive. This is the volume's bulk.
rclone copy /staging/MHVTLR3 s3:my-archive-bucket/MHVTLR3/ \
  --include '*_data_slice.bin' --s3-storage-class DEEP_ARCHIVE
```

The `aws-cli` equivalent is `aws s3 cp --storage-class …` over the same two
file sets. Either way, **verify before you record**: `rclone check
/staging/MHVTLR3 s3:my-archive-bucket/MHVTLR3/ --checksum` compares hashes
rather than sizes. Record the deposit only after that passes.

**3. Record it**, per the next section.

### Recording a deposit

Copy the sealed volume's bytes out first, by your own procedure, then:

```bash
tapectl volume deposit add L6-0003 --to glacier \
  --receipt <provider-object-version-id> \
  --storage-class DEEP_ARCHIVE \
  --notes "rclone copy, 2026-01-02"

tapectl volume deposit list
tapectl volume deposit list --volume L6-0003
```

`deposit add` checks the request, not the copy. It refuses a location that is
not a warehouse, and a volume that is not an eligible copy: one that is not
`sealed` (unsealed bytes are not final, so there is nothing durable to have
deposited), or one that is `sealed` but that a failed verify quarantined (its
`observed_condition` is not `ok`). No flag passes the quarantine refusal,
because it is a fact the catalog recorded, not a risk to accept. A volume holds
one deposit per warehouse: to record a new receipt, `deposit remove` the old
one first. There is deliberately **no checksum field** — tapectl did not perform the copy, so a checksum you typed
in would be a claim about a claim. What gets recorded is what is actually
attestable: which volume, which warehouse, when, and the provider's receipt.

### When a deposit is gone

Nothing tells tapectl that a cloud object was deleted — a lapsed bill or a
provider lifecycle rule removes it silently, and the row would keep counting
as a copy at the two gates that decide whether local data may be deleted. So
when you find a deposit is gone, un-record it:

```bash
tapectl volume deposit remove L6-0003 --from glacier
```

It errors rather than shrugging if no such deposit was recorded, so a typo in
the label cannot look like a successful correction.

### Getting the bytes back

Assume the tapes are gone and this warehouse copy is all that is left. That is
the only scenario this path exists for, so it is written for someone who has
tapectl's key files and nothing else — an heir, or you after a fire.

**1. Issue a restore request and wait.** Deep-archive objects cannot be read
until the provider stages them, and that wait is measured in **hours**, not
minutes — standard retrieval from Deep Archive is on the order of 12 hours,
bulk up to 48. Nothing you can do shortens it, and the metadata zone is at
instant access precisely so you can read the front index and decide *which*
slices to pay to thaw before you start that clock.

```bash
# Metadata is already instant — fetch it first and read it.
rclone copy s3:my-archive-bucket/MHVTLR3/ /recover/MHVTLR3/ \
  --exclude '*_data_slice.bin'

# Then thaw the slices and wait.
aws s3api restore-object --bucket my-archive-bucket \
  --key MHVTLR3/0010_data_slice.bin \
  --restore-request Days=7,GlacierJobParameters={Tier=Standard}
# ... repeat per slice, then poll:
aws s3api head-object --bucket my-archive-bucket \
  --key MHVTLR3/0010_data_slice.bin --query Restore
```

Once `Restore` reports `ongoing-request="false"`, download normally.

**2. Read the front index.** It is plain text, but it is dumped as a **full
tape block**, so it has a large tail of NUL padding — strip it before reading:

```bash
tr -d '\0' < /recover/MHVTLR3/0003_front_index.bin | less
```

Each line gives a file's position, type and `size_bytes`, and for every file but
the front index and the seal marker its `sha256_encrypted`
(`volume-format-v3.md` §4). Content files (envelopes, slices) are dumped at
their exact length (`size_bytes`) and need no stripping. Only the front index
and the seal marker carry padding, because they are the two files that cannot
carry their own hash. Check each file you fetched against its
`sha256_encrypted` (`sha256sum`) before you trust it; a deposit that does not
match was damaged in the cloud or in transit.

**3. Open an envelope by trial decryption.** Try each key you hold against
each `tenant_envelope`; the one that works is yours. A tenant key opens only
that tenant's envelopes, and the operator key opens every one. An envelope is
an age-encrypted tar (§1, §7.2 step 4):

```bash
mkdir -p /recover/env
age -d -i ~/.tapectl/keys/YOURKEY.age.key \
  < /recover/MHVTLR3/0004_tenant_envelope.bin | tar -x -C /recover/env
```

"No identity matched" means the key is not a recipient of that envelope; try
the next one. Any other failure after a key matched means the envelope is
damaged, so use the `tenant_envelope_backup` file the front index lists with
the same `sha256_encrypted`. You get `MANIFEST.toml`, `RECOVERY.md`, `index/`
and, for a tenant, `tables/`: for each unit's staging, its **file table**
(`tables/<uuid8>_v<version>_s<stage_set_id>.tsv`: every member of the unit
with its slice, its offsets in the stream and its sha256) and its id map
(§1.6, §1.9).

**4. Map slices using MANIFEST.toml — not the filename order.** Each unit's
`[[units]]` block lists every slice of the staging as `[[units.slices]]`, with
`number` (the slice's place in the unit's tar stream) and, only for a slice
this tape holds, `tape_position` (which dumped file holds it). **These are not
the same, and slices do not start at position 0** — on a real volume they
start after the envelopes. A unit may continue on another cartridge; a slice
with no `tape_position` is on another deposit (§1, §5.3):

```toml
[[units.slices]]
number = 1
tape_position = 10
size_bytes = 268435456
encrypted_bytes = 268436120
sha256_plain = "0c507128…"
sha256_encrypted = "9ad1e0b3…"
```

A slice is the unit's tar stream cut at a member's start, optionally
compressed alone (the unit's block says `compression = "gzip"`, `"xz"` or
`"zstd"` when it is), then age-encrypted alone (§3.4). Undo it in the reverse
order for each slice, and check the two hashes. Plain slice, no `compression`:

```bash
mkdir -p /recover/stream
sha256sum /recover/MHVTLR3/0010_data_slice.bin        # = sha256_encrypted
age -d -i ~/.tapectl/keys/YOURKEY.age.key \
  < /recover/MHVTLR3/0010_data_slice.bin > /recover/stream/slice.0001
sha256sum /recover/stream/slice.0001                  # = sha256_plain
```

For a compressed unit, put the matching `gzip -dc`, `xz -dc` or `zstd -dc` between
`age` and the file; `sha256_plain` is of the result, so a decompressor that
exits 0 after writing wrong bytes (BusyBox's `unxz` does) is caught by it.

**5. Extract.** The slices of one unit, joined in `number` order, are the
unit's tar stream (§3.3). Give them to one `tar` run into an empty directory;
tar needs no list and no key:

```bash
mkdir -p /destination
cat /recover/stream/slice.0001 /recover/stream/slice.0002 \
  | tar -x -f - -C /destination --numeric-owner --preserve-permissions \
        --xattrs --acls --delay-directory-restore
```

`--delay-directory-restore` sets each folder's mode and time as tar ends: the stream is
in byte order, so a file such as `z.txt` stands between the folder `z` and what is in it,
and without the flag `z` loses its time, or, recorded read-only, refuses its files to a
user who is not root. With another tar, or an old GNU tar, leave out the flags it refuses.

**6. Check what you got.** tar's exit status is not the verdict (a BusyBox tar
exits 0 with files missing). The proof is each regular file's sha256 against
the file table's `sha256` column (§1.6, §7); a file that fails, or is missing,
is damaged, and a slice that failed in step 4 is the reason, named by the
table's `slice` column. A slice you could not fetch or that fails its hash is
left out, never replaced by zeros, and the members in it are the ones lost
(§7.1); restore those paths from a tape or another deposit that holds them.

**The shorter way, if you have a drive.** `RESTORE.sh` does all of steps 3 to 6
(trial decryption, the slice hash checks, one tar run, the per-file check), but
it reads a tape in a drive, not a directory, and tapectl has no command that
restores from a directory of dumped files. A deposit is the tape's files
byte for byte, so it can be written back to a blank cartridge (fixed 512 KiB
blocks, `volume-format-v3.md` §8), with `TAPE` the drive's by-id path as at the top of
this guide: `mt -f "$TAPE" setblk 524288`, `mt -f "$TAPE" rewind`, then for each file in position order, `dd
if=NNNN_type.bin of="$TAPE" bs=512k conv=sync` (closing the non-rewinding
device after each `dd` writes its filemark; the front index and the seal
marker are already full blocks, and `conv=sync` pads the others with zeros as
the writer did). Then, with `export TAPE_DEVICE="$TAPE"` (RESTORE.sh reads
`/dev/nst0` without it), `RESTORE.sh --verify` reads every file against the
front index with no key, and `RESTORE.sh --restore --key KEY --to DIR --all`
is the heir's restore (§7.4): one unit lands in `DIR` itself, several each in
`DIR/NAME`. This write-back was rehearsed on mhvtl on 2026-11-20 with GNU tar
1.35 and age 1.1.1, on a tape written before 2.2.0 (a 2.2.0 tape needs age 1.3 or later); take the manual path above if you cannot rehearse it.

### Asking for warehouse copies by policy

`warehouse_copies` resolves through the usual three layers — unit dotfile
`[policy]` > archive set > `[defaults]` in `config.toml` — and defaults to 0,
so an all-tape fleet never sees a warehouse finding.

```bash
tapectl archive-set create irreplaceable --min-copies 2 --warehouse-copies 1
tapectl archive-set edit irreplaceable --warehouse-copies 2
```

`tapectl audit` then reports a `warehouse_copies` VIOLATION for any unit with
fewer recorded deposits than its policy asks for, with the `volume deposit
add` command as its action. Like every other audit finding it is advisory: it
changes the exit code and nothing else.

### The honest caveats

Read these before you treat a warehouse copy as equivalent to a tape.

**It is never re-verified.** Tape evidence comes from physically loading the
cartridge and running `volume verify`, and it refreshes every time you do.
Warehouse evidence is the deposit receipt plus the provider's attestation, and
it ages without refresh — re-verification would mean paying to retrieve the
whole volume, which realistically never happens. tapectl says so out loud
wherever coverage is consumed:

```text
coverage for unit "photos" rests on a warehouse deposit of L6-0003 at glacier
(2026-01-02) — never re-verified, and warehouse copies do not refresh
```

`report copies` likewise prints how many of a unit's copies are deposits
rather than folding them into one number.

**It dies weeks after payment stops.** ADR-0006 states it plainly: a warehouse
copy dies weeks after payment stops; tapes are the durable line. A card
expiring, an account lapsing, or a billing dispute silently deletes every copy
you have there, on a timescale of weeks. A cartridge in a drawer does not care
whether you paid anyone this month. Treat warehouse copies as the extra leg
the irreplaceable core earns — never as the primary line, and never as a
reason to retire a tape.

**You cannot read it today.** A tape is slow; a deep-archive object is
*unavailable* until you ask for it and wait hours (12 for standard retrieval,
up to 48 for bulk). If someone needs a file back this afternoon, a warehouse
copy cannot give it to them and a cartridge can. Budget the wait into any
recovery plan that starts from the warehouse, and thaw only the slices the
manifest says you need — see "Getting the bytes back" above.

> [!NOTE]
> **The Heir Kit carries these caveats.** The two above — the billing
> fragility and the retrieval wait — are exactly what an heir needs, because
> they will meet this copy with no context at all. The printed cover sheet
> says both, in plain language, and only when the catalog actually records a
> deposit (a tape-only archive gets no cloud paragraph). See
> [The Heir Kit](#the-heir-kit) below.

**A deposit stops counting when its source volume does.** Deposits are gated
on the source volume still being an eligible copy — `sealed`, and not
quarantined by a failed verify (its `status` and its `observed_condition` are
separate fields) — so quarantining or retiring the cartridge also removes its
deposit from every count, even though the cloud object itself is unaffected.
That is the conservative reading, chosen so a deposit can never be the thing
that keeps a unit looking covered after its tape went bad.

## Cadence

Everything below is a **manual rhythm you run**. tapectl schedules nothing and
has no daemon or listener, and that is permanent: every cost of a server exists
to serve multi-machine access this system does not have. The read-only
advisory half *can* be put on a systemd timer — see
[Scheduling the advisory half](#scheduling-the-advisory-half) below — but that
is a wrapper around the same manual commands, not a daemon. `volume write`
stays manual forever, because it needs a human and a physically-present
cartridge.

The two operations that need no tape in the drive are the ones worth doing
often, because they cost nothing but attention:

```bash
tapectl audit               # 0 = clean, 1 = warnings, 2 = violations
tapectl report verify-status
```

### Weekly — cheap, no tape

Run `tapectl audit`. It runs every compliance check, including copy count,
location presence, and **verification age**. The verification-age check
covers every unit that has a copy. Since 1.2.0 each unit has an interval: its
archive set's `verify_interval_days`, else `[defaults] verify_interval_days`,
which is 365 days when the file does not say (`tapectl config check` prints the
value in force). A dotfile `[policy]` key makes the unit's policy unresolvable,
so it cannot set one. `audit` produces your "what is overdue" list, and you do
not track it yourself. `tapectl report verify-status` is the same list by
recency (see [Monthly](#monthly--verify-a-rotating-slice-of-the-library)).
To change the interval for a group of units, set it on the archive set they
belong to (`tapectl archive-set edit <name> --verify-interval-days 180`). A unit
joins an archive set when it is registered (`unit init --archive-set <name>`).
To change it for every unit, `tapectl config set defaults.verify_interval_days
180`. There is no way to switch the check off; a very large number is the
nearest thing. Per ADR-0004 the check is advisory: it warns, it never blocks,
and a stale volume still counts as a copy.

**A copy written without `--full-confirm` warns at once.** A write's quick
confirm reads back the front index and the seal marker, not the data, so it is
no full readback. A unit written that way has a copy and no full readback, so
`audit` warns `verify_age` with `(last: never)` the moment the write ends, and
`no_full_verify` for the volume. Both clear when a full `tapectl volume verify`
passes. That is expected, not a fault: a quick-confirmed tape has not yet
proved its data reads. A copy made by the one copy loop, `volume write LABEL
--init --full-confirm --move-to PLACE`, is read back in full as it is written,
and warns of neither.

`tapectl report dirty` and `tapectl stage list --owing` are the companion glance —
what has drifted since its last snapshot, and which stage sets still owe a
copy.

### Scheduling the advisory half

The weekly glance is the one part of the cadence a machine can do for you,
because it is read-only and needs no tape in the drive. A host installed from
the package already has it: the package carries three timers — a weekly audit,
a daily catalog backup and a [daily drive poll](#the-daily-drive-poll) — plus
the `tapectl-op` wrapper, bash completion for both `tapectl` and `tapectl-op`
(`tapectl-op` completes as `tapectl` does), and the man pages (`man tapectl`,
`man tapectl-volume-write`, …; `tapectl-op` has none of its own).
`tapectl setup --system` enables the timers at its step 10, and an upgrade of
the package brings all of them up to date.

The units are the package's: never edit them. The backup folder, the keep count
and the tape commands' priority are values of `/etc/default/tapectl`, changed
by running the setup again with the flag (`tapectl setup --system --backup-dir
DIR`, `--backup-keep N`). Put a setting of your own (a healthcheck URL, another
time) in a drop-in, which neither an upgrade nor the setup touches;
[install.md §7](install.md#7-the-timers-and-the-operator-wrapper) has the
schedules, the drop-ins and the backup retention. A single-user home gets its
own two timers from `tapectl setup` ([Quick start](quick-start.md)). To check
them:

```bash
systemctl list-timers --all 'tapectl-*'
sudo systemctl start tapectl-audit.service   # run once now to check it works
journalctl -u tapectl-audit.service -n 50
```

The audit wrapper runs `tapectl audit` followed by `tapectl report
verify-status`, and its exit status is `audit`'s:

| exit | meaning | unit result |
|---|---|---|
| 0 | clean | success |
| 1 | warnings only | **success** (`SuccessExitStatus=1`) |
| 2 | violations | failure |
| 70 | no verdict: the audit stopped on an error (its message is in the journal) | failure |
| 75 | catalog busy: no verdict this run | neither (no `/fail` ping) |
| anything else | no verdict: the audit did not complete (a crash, say) | failure |

Warnings are not a failure on purpose. `audit` warns for ordinary drift — an
overdue verification (see [Weekly](#weekly--cheap-no-tape); a unit just written with a
quick confirm shows one until its first full readback), a source changed since its last snapshot, a Heir Kit
older than the newest tape — and ADR-0004 is explicit that the audit advises
and never blocks. A timer that alerts on exit 1 would turn the advisory audit
into a blocking one by the back door. A unit short of its copies or of a
required location is a violation, not a warning, so it exits 2 and the timer
unit fails: that is the finding you want to hear about.

`report verify-status` always exits 0; it runs for the journal record, not as a
check. The verification-age *check*, with a real exit code, is `audit`'s, and
it covers every unit that has a copy (365 days unless the archive set or `[defaults]`
says otherwise). The verify-status listing in the journal is the record of what was
read, and when.

Set `TAPECTL_HEALTHCHECK_URL` in a drop-in for the service (`sudo systemctl edit
tapectl-audit.service`, never the installed unit, which a reinstall replaces:
[Install §7](install.md#7-the-timers-and-the-operator-wrapper)) to ping a healthchecks.io-style
endpoint (`/start` before, bare URL on 0 or 1, `/fail` on 2 and on any code
but 75, no second ping on 75, catalog busy). It is off unless set, and a missing `curl` or a failed
ping never changes the run's own result.

That check is green on warnings, so an overdue verify can stand for years and reach nobody.
`TAPECTL_WARNINGS_HEALTHCHECK_URL`, in the same drop-in, is a second check for them: `/fail`
on 1 and on 2, the bare URL on 0, and nothing when there was no verdict. It stays red until
the audit is clean. The unit's own result does not change.

### What a reporting tool reads

tapectl builds in no notification: no address, no mail, no `OnFailure=` (ADR-0012
item 250). A failed scheduled job reaches nobody until a tool written on top
tells someone. That tool needs four facts, each from the command line alone,
in JSON and by exit code. Every `--json` command prints one document on
stdout, and an error is one JSON document with the command's exit code.

| fact | command | what to read | exit code |
|---|---|---|---|
| the audit's verdict | `tapectl --json audit` | `exit_code`, `violations`, `warnings`, and each of `findings` (`check`, `unit`, `message`) | 0 clean, 1 warnings only, 2 violations, 70 no verdict, 75 catalog busy |
| the newest catalog backup's age and check | `tapectl --json status` | `last_backup`: `at` (UTC), `path`, `check` (`ok` or `failed`) and `age_days`, or `null` when `db backup` never ran here. Every real `db backup` records it, after running SQLite's integrity check on the copy | 0 |
| a backup made elsewhere (the fallback) | the newest `tapectl-<UTC stamp>.db` file, and `tapectl --json db import FILE --dry-run` | the stamp in the name (`YYYYmmddTHHMMSSZ`) is its age; the dry run exits 0 when the file passes (an SQLite database, passes its integrity check, a tapectl catalog of a schema this tapectl opens), non-zero when not, and changes nothing | 0 or non-zero |
| the drive's last health reading | `tapectl --json report health` | `readings[0]` (newest first: `at`, `operation`, `tape_alerts`, `corrected`, `uncorrected`, `drive_serial`, `cartridge_barcode`) and `tape_alerts_raised` | always 0 |
| what is pending | `tapectl --json status` | `units.pending`, and the lists `units.never_archived`, `dirty`, `unstaged`, `not_scanned`, the count `units.unsynced_folders`, `units.under_copied`, `due_verify`, `interrupted` and `next` (the commands to run) | 0 |

Things to know when writing the tool:

- `drive poll` writes the health reading the scheduled drive poll takes; `report
  health` only reads the catalog and never opens the drive, so a tool may run it
  at any time. `drive status` touches the drive and is not for a tool to poll.
  The reading's age is its `at`; a drive poll that stops running shows as an old
  `at`, not as an error.
- `db backup` exits 2 when its copy fails the integrity check: the file is
  kept, the failure is named on stderr, and `last_backup.check` says `failed`.
  A `last_backup` that is old, `failed` or `null` is the finding; the wrapper's
  own success only says the copy was made.
- Exit 75 means the catalog was busy: no answer this time, not a finding.
  Ask again; a tool that sees it on several runs in a row has its own news.
- A pending unit is advice, not a failure: `status` exits 0 whatever is
  pending, as `audit` exits 1 for a warning. Judge by the lists, and keep
  to ADR-0004: the audit advises and never blocks.
- Keys may be added to these documents; none is renamed or removed.

Two things the timers do **not** change:

- **They never write.** No tape command is scheduled, ever. The audit and
  backup services set `PrivateDevices=true`, so they cannot reach any device
  at all; the drive poll's service may open the SCSI generic node
  (`/dev/sg*`) and nothing else, so it cannot reach `/dev/nst*` even by
  mistake.
- **They are safe to fire during other work.** Opening the database runs
  the startup sweep, which marks a crashed write session `interrupted` and a
  crashed verification `aborted`. It tells a crashed session from a live
  one by the volume's lock (`locks/volume-<id>.lock`, held by `volume init`,
  `write`, `resume` through confirm, and `verify`; the kernel releases it
  when the process dies), so a timer that fires during a `volume write`
  leaves the live session alone. The sweep reads first and writes only
  when it has something to recover, so the audit and the backup read the
  catalog even while another command holds its write lock. If that lock is
  held longer than a command will wait, the command exits **75** ("catalog
  busy", [Exit codes](troubleshooting.md#exit-codes)). The wrappers report
  that as "busy, not run" and do not ping `/fail`.

The same lock guards the destructive commands. `volume abort`, `volume
resume` and `stage clean` (with or without `--force`) refuse a volume or
stage set whose session is live, and `--force` does not override that: the
running command is a fact, not a risk judgement.

#### What is in the drive right now

`tapectl drive status` shows what is in the drive right now (issue #428):

```bash
tapectl drive status            # the only configured drive
tapectl drive status --json
```

It reads the st driver's status (`MTIOCGET`) through a non-blocking open, then the
drive's identity and, with a ready cartridge, the cartridge chip, then the catalog's
cartridge and volumes for that chip serial. It never moves the tape, takes no lock and
writes nothing: no contact, no journal. A drive held by a tapectl command, or open in
another process, is reported with the holder's pid and command and is sent no SCSI
command, so it is safe to run during a write. It exits 0 whenever the probe ran (an
empty drive is an answer) and 2 when the tape node cannot be read or no drive is
configured; `--json` still prints the report.

It also reads the drive's Logical Block Protection page, one MODE SENSE through the sg node the
kernel binds to the tape node, and only when the tape node has just answered. The normal answer
is `LBP page:  not armed (/dev/sgN)`. A page a crashed tapectl left armed is reported as such:
readers that are not LBP-aware (RESTORE.sh, `dd`) get I/O errors until the next tapectl command
that opens a tape in the drive clears it, or a power cycle does; `drive status` and `drive eject`
do not clear it. When the page cannot be read, `drive status` says nothing about LBP. A tapectl
command that takes the drive between the node's answer and the page's read arms the page for
itself, so when the drive lock is held after the read the page is not reported and a note says
why. `--json` gives `drive.lbp_page`: `{"node", "armed"}`, or null.

#### Ejecting the cartridge

`tapectl drive eject` unloads the cartridge and tells the catalog it left (issue #429):

```bash
tapectl drive eject                # the only configured drive
tapectl drive eject --dry-run      # check and say what it would eject; send nothing
```

It reads the cartridge chip's serial, rewinds and unloads (what `mt offline` sends), and
records one `drive eject` contact naming the cartridge and the drive, and one `ejected`
event on the cartridge (on the drive if the chip is not registered). It changes nothing
else: the cartridge's volumes stay bound to it, because an eject is not a displacement
(ADR-0012, 2026-10-15 item 61), and its place stays what `cartridge move` last said. The
output names the volume on the cartridge and where it belongs:

```text
$ tapectl drive eject
ejected cartridge L8-0002 (chip E01011L8_1775794348; volume L8-0002) from /dev/tape/by-id/scsi-<SERIAL>-nst
  L8-0002 belongs at offsite: take it there. Its volumes stay bound to the cartridge; if it is going elsewhere: tapectl cartridge move L8-0002 --to <location>
  recorded as contact 9 (tapectl cartridge info)
```

The last line numbers the contact it recorded, which `cartridge info` lists.

A cartridge with no recorded place says so instead, with the `cartridge move`
that records one. It refuses while any tapectl command holds
the drive or a volume (a write, a verify, a restore, a poll): exit 75, naming the holder's
pid and command, nothing sent to the drive. Once it has the drive it holds the drive lock
until it exits. An empty drive is not an error (exit 0, nothing recorded); a cartridge in a
drive that is not ready is refused (exit 2). It needs a configured backend; without one
`mt -f <device> offline` still works and the catalog is not told.

#### Profiling a drive

To measure a new drive model, firmware or cartridge generation and get its `[[backends.lto]]`
block, use `scripts/lto-profile.sh` on a test cartridge (it erases it); see
[Profiling an LTO drive](lto-profiling.md). Stop `tapectl-drive-poll.timer` first; the script
refuses while it is active.

#### Cleaning the drive

tapectl drives no changer, so cleaning is you inserting the cleaning cartridge when the
drive asks (`drive status` shows it; `drive poll` and `audit` print the cleaning TapeAlert
as "clean the drive"), or when a write's feed-ratio warning says the drive corrected
heavily while the feed was steady ([A quiet host while the tape
runs](#a-quiet-host-while-the-tape-runs); ADR-0012 item 170). `tapectl drive cleaned` writes
down that it happened (ADR-0012, 2026-10-15 item 60):

```bash
tapectl drive cleaning-cartridge add CLNU01   # once per cleaning cartridge; rated for 50 uses (--rated-uses N)
tapectl drive cleaned --cartridge CLNU01      # after each cleaning
tapectl drive cleaned                         # the cartridge in the drive, if its chip names a registered one
```

Each cleaning is one `cleaned` event on the drive, naming the cartridge. It answers the
TapeAlerts 20 (cleaning required) and 21 (cleaning requested) that drive raised at or before
it, so `audit` stops warning of them. It does not answer 22 (expired cleaning media) or 23
(invalid cleaning tape), raised when a cleaning did not happen, nor a drive-failure flag:
those stay until the volumes' passed full verifies answer them. Each cleaning
cartridge's uses and each drive's last cleaning are counted from those events, and
`tapectl report health` shows them once a cleaning cartridge is registered or a cleaning
recorded. A cartridge within 5 uses of its rating is flagged NEAR ITS RATED LIFE; at or past
it, SPENT, and `drive cleaned` exits 1: a spent cartridge does not clean, so replace it. The
drive says so too: TapeAlert 22 reads "replace the cleaning cartridge".

#### The daily drive poll

Between a write and the next verify a drive can go months unwatched, and the
audit cannot look: it reads no device. `tapectl drive poll` is the one
scheduled command that touches the drive (ADR-0012, 2026-10-07 item 29), and
it only *reads*:

```bash
tapectl drive poll                                     # the only configured drive
tapectl drive poll --device /dev/tape/by-id/scsi-HUJ808A5L4-nst   # several drives: name the one to poll
```

It sends three kinds of command to the backend's `device_sg`, and nothing
else: LOG SENSE (every log page the drive lists, each read once), READ
ATTRIBUTE (the cartridge chip, which answers only when a cartridge is loaded)
and INQUIRY. It **never** opens the tape node, moves the tape, loads, ejects
or rewinds a cartridge, or writes to a medium — and tapectl drives no changer,
so a scheduled load is not something it could do. Everything it reads is
recorded verbatim as a contact of its own (`cartridge_contacts.operation =
'drive poll'`): each log page in the log-page journal, the chip read in the
MAM journal, and one reading in `report health`. With no cartridge loaded, or
one the catalog does not know, the reading is the drive's alone; with a known
cartridge loaded the contact names that cartridge, and `audit` follows it to
the volume on it.

The TapeAlert page (0x2E) may clear as it is read, so the poll runs only when
no tapectl command has the drive: it takes the drive lock without waiting, and
when a command holds it, it reads nothing and exits 75. A poll can therefore
never take the alerts a write's or a verify's own reading is owed, within one
tapectl home: the lock is `<home>/locks/drive-<node>.lock`, so a command run
against another home (a throwaway rehearsal home, `--home` elsewhere) holds a
different lock, and the poll does not see it. Stop the poll's timer for such
runs (`sudo systemctl stop tapectl-drive-poll.timer`, and `start` it after).
`tapectl rehearse` does this itself (ADR-0012 item 190). Nor does it
read a page the catalog cannot record: it takes the catalog's write lock and
records its contact before the first page, and reads nothing when it cannot (75
for a catalog another command is writing, 2 for one that refuses writes); a
page it read but could not record is named, printed in full, and exits 2.
**Reading
page 0x2E by hand (`sg_logs --page=0x2e`) can clear it the same way** —
debugging with `sg_logs` can erase the evidence you are looking for; run
`tapectl drive poll` instead, which keeps it.

A command's own reading is not silent either. Every command that reaches the
drive reads its health pages once as it ends; when that reading holds a raised
TapeAlert or an uncorrected error, the command says so in one line on stderr
(and in its session log), whatever `--quiet` is:

```text
warning: the drive's health pages, read as this volume write ended, show TapeAlert raised: 30 Hardware A; 2 uncorrected errors on log pages 0x02/0x03. This command's result does not count them; `tapectl report health` shows the reading and what each flag asks of you.
```

The command's exit code and `--json` output are what they would have been
without it: the line is the only notice at the time, and `report health` and
`audit` have the rest.

| exit | meaning | unit result |
|---|---|---|
| 0 | recorded; the drive reported nothing | success |
| 1 | recorded; the drive raised a TapeAlert or reported an unrecovered error (named) | **failure** |
| 2 | no reading: the sg node could not be read, no drive is configured, or the catalog refuses writes — or a reading the catalog could not record (named; the output is its only copy) | failure |
| 75 | a tapectl command holds the drive, or another is writing the catalog; nothing was read | neither (`SuccessExitStatus=75`, no ping) |

Unlike the audit's warnings, a raised TapeAlert *is* a failure here: it is a
hardware fact, not a policy finding, and this is the check that exists to go
red. Ping it through its own healthchecks.io-style check, separate from the
audit's: set `TAPECTL_DRIVE_HEALTHCHECK_URL` in a drop-in for
`tapectl-drive-poll.service` (`sudo systemctl edit tapectl-drive-poll.service`;
[Install §7](install.md#7-the-timers-and-the-operator-wrapper))
(`/start` before, bare URL on 0, `/fail` on 1, 2 and anything else but 75; the
poll's output is the ping's body, so the check's log names the flags; a cleaning
flag (TapeAlert 20-23) is printed as the action it asks for, and is still exit 1). The
audit sees the same alerts from the catalog: `tape_alert` warns (exit 1) for
each live volume whose cartridge raised one not before the volume's last
passed full verify started, and names the flags; the remedy is `tapectl volume verify
<label>`, which either passes (the warning goes) or quarantines the volume
(and the copy checks take over). A cleaning or drive flag is about the drive,
not the volume: it is one warning about the drive (`drive:<serial>`), whose
remedy is what the flag asks (clean the drive; replace the cleaning cartridge;
stop writing on a failing drive). Recording the cleaning with `tapectl drive
cleaned` clears the flags 20 and 21 that drive raised up to then (ADR-0012
items 349 and 350); 22 and 23 (the cleaning cartridge's, raised when a cleaning
did not happen) and a drive flag stay until the volumes' passed full verifies
answer them.

The timer runs daily at 06:30 (30 minutes' jitter, `Persistent=true`): a poll
costs seconds and no tape motion, and a drive idle for months is the one whose
first sign of trouble should not wait a week. The service runs as the service
user with `DevicePolicy=closed` and `DeviceAllow=char-sg rw` — every
`/dev/sg*`, whatever its number after a reboot, and no `/dev/nst*` — and it
needs that user in the group that owns the sg node (usually `tape`;
the setup's step 4 adds it). The audit's service keeps
`PrivateDevices=true`.

### Monthly — verify a rotating slice of the library

Do **not** try to verify every volume every month. The rotation exists to bound
drive and tape wear, which is the same reason snapraid scrubs ~8% of an array
per pass rather than all of it. tapectl has no percentage selector and computes
no rotation for you — this is a human procedure driven by one report:

```bash
tapectl report verify-status                     # verification recency, oldest first
tapectl volume verify L6-0003                     # --full is the default
```

The report lists every verification session, not one line per volume.
`never verified` lines come first, then sessions oldest first, so a volume
verified twice appears twice. A full readback is dated by when it *started*:
one that continued an interrupted readback started, as far as its oldest file
is concerned, when that file was read, and its `started` time says so. `audit`'s
`verify_age`, `volume list`'s VERIFIED column and the evidence lines the
destructive commands print date it the same way (ADR-0012, 2026-10-07). Judge
each volume by its newest line:

```text
$ tapectl report verify-status
  L8-0001: full passed, started 2026-11-22 01:45 UTC, completed 2026-11-22 01:45 UTC (15/15/0 tape files checked/passed/failed); write check: no LBP (…)
  L8-0001: full passed, started 2026-11-22 01:46 UTC, completed 2026-11-22 01:46 UTC (15/15/0 tape files checked/passed/failed); write check: no LBP (…)
  L8-0001: full passed, started 2026-11-22 01:48 UTC, completed 2026-11-22 01:48 UTC (15/15/0 tape files checked/passed/failed); write check: no LBP (…)
```

(The first is the write's own full confirm, and each later line a `volume verify`. On a drive that took Logical
Block Protection each line ends `write check: LBP`.) `volume verify` says when
the volume was last read back in full, and by what, then reads it anyway; it
never asks:

```text
$ tapectl volume verify L8-0001
volume "L8-0001": last full read 2026-11-22 01:46 UTC (by volume verify); reading it in full again now
verify L8-0001 (full tier): 15 checked, 15 passed, 0 failed
```

`status` lists the volumes due a verify, each with why: no full readback, or
past the `verify_interval_days` of a unit on it.

**First, any volume written without a full readback.** A write's confirm reads
back only the front index and the seal marker unless you passed
`--full-confirm`, so such a volume has had none of its data read back. Its units
show `verify_age` with `(last: never)` in `audit` until it has one (a warning,
and expected). The one copy loop (`volume write LABEL --init --full-confirm
--move-to PLACE`) never leaves one: its readback runs while the staged slices
can still rewrite a bad copy cheaply, since the write releases a unit's staging
only after it. A volume written quickly gets a full `volume verify` soon after
the write; pass `--keep-staging` to that write if the verify should run while
the slices are still on disk. `collection run` releases each unit's staging right
after its confirm, so give it `--full-confirm` when the data matters (see
[Adding a collection](#adding-a-collection)). `report
verify-status` ends with the volumes still owed one:

```text
  sealed with no full readback recorded — run `tapectl volume verify <label>`:
    L8-0002
```

and `audit` warns about each (`no_full_verify`), and about each unit on it
(`verify_age`), until a full verify passes. A
`--quick` verify does not clear it. Until then the volume does count as a copy
— the quick confirm proved it is sealed and navigable — but `volume resume`
will not adopt an aborted session on it without a full verify on record.

Then the rotation: pick the N volumes whose newest pass is oldest, such that
**every volume gets one full pass within your verification interval**. If you hold 24 volumes on a
12-month interval, that is roughly 2 per month. The interval `audit` checks is
`verify_interval_days`: an archive set's (`tapectl archive-set edit <name>
--verify-interval-days N`), else `[defaults] verify_interval_days` (`tapectl
config set defaults.verify_interval_days 180`, #453), which is 365 days when the
file does not say (1.2.0). So `audit` always checks it, and `tapectl config check`
prints the value in force.

`audit` judges each volume on its own as well: `volume_verify_age` warns when a
volume's newest full readback is older than the shortest interval of the units
on it, and names the volume, its cartridge and its location (#454), so a fresh
home copy no longer hides an offsite copy nobody has read. Once a year, swap the
home and offsite copies and verify the one that came home, so no tape goes
unread for more than a year plus the interval.

Two tiers, and the distinction matters:

| Tier | Cost | What it proves |
|---|---|---|
| `volume verify --full` (default) | Reads and hashes every content file | Media still returns the exact bytes the front index recorded |
| `volume verify --quick` | Seal binding + front index self-consistency only | Tape is still *navigable* — nothing about content integrity |

`--quick` is a triage tool for a tape you are about to move or a suspicion you
want to rule out fast. It is not a substitute for a full pass, and a `--quick`
run should not reset your sense of when that volume was really verified.

The exit status says which of three things happened, so a script needs no
`--json` to tell them apart:

| exit | meaning | what to do |
|---|---|---|
| 0 | every checked file matched | nothing |
| 2 | the verify **proved the medium bad**: the volume is quarantined and no longer counts as a copy | write its content to another cartridge: [A tape failed or is lost](#a-tape-failed-or-is-lost) |
| 3 | **inconclusive**: a drive or transport failure, or an error before any verdict (no cartridge loaded, the wrong tape, an unknown label, a File 0 saying this tapectl cannot read the tape, a mistyped command line); the volume is untouched | check the drive, then verify again |

An empty drive is refused at once with `no cartridge loaded in <device>`, by
`volume verify` and by every other command that reads or writes a tape.

A full verify that stops part-way (Ctrl-C, a dropped ssh session, a reboot)
is recorded `aborted` with every file it had read back clean. Run the same
`volume verify` again and it continues: it reads File 0, File 3 and the seal
marker as always, skips the files already read back clean, and reads the
rest. It continues only the volume's latest readback (a write's interrupted
`--full-confirm` included), only while the front index on the tape is the
one those files were checked against, and only while the oldest of those reads
is within the volume's `verify_interval_days` (the shortest among the units on it:
an archive set's, else `[defaults]`'s, 365 days when absent; no limit only on a volume
no unit was written to); otherwise it reads
everything. A verify that continues is recorded as started when its oldest
carried read was made, not when you re-ran it — `report verify-status` and
`volume info` show that time (ADR-0012, 2026-10-07).

`volume verify` opens the drive read-only, so leave a sealed cartridge's
write-protect tab set: it verifies without sliding the tab. So does a
`volume resume` that only re-confirms a recorded seal.

#### Reading the corrected-error trend

A verify that passes can still be a warning. The drive corrects read errors
as it goes, and a cartridge whose surface is wearing makes it correct more of
them each year, long before a sha256 fails. So every completed full `volume verify`
records the read errors its drive corrected during that verify (log page 0x03:
corrected with and without delay, rereads, uncorrected), each per GiB the
verify read back, as a `verify_read_errors` event naming its verification
session. There is no separate scrub command (ADR-0012, 2026-10-06): your
rotating verifies are the scrub.

`tapectl report health` shows the figures per cartridge, oldest verify first:

```text
$ tapectl report health
Corrected read errors per GiB, by cartridge, verify over verify:
  L8-0001: - corrected/GiB over 1 verify (uncorrected 0)
Write feed ratio (native tape bytes per data byte sent), those above the threshold first:
     L8-0001: 52.9819 (above 1.05, not judged: warning suppressed (capacity_override) — a drive that declares its own capacity reports a figure unrelated to the write), 2026-11-22 01:45 UTC
  L8-0001 verify: 2026-11-22 01:46 UTC — uncorrected=0 corrected_total=0 corrected_no_delay=0 ecc_invocations=0 alerts=0 drive=XYZZY_A2 cartridge=L8-0001
  L8-0001 restore: 2026-11-22 01:46 UTC — uncorrected=0 corrected_total=0 corrected_no_delay=0 ecc_invocations=0 alerts=0 drive=XYZZY_A2 cartridge=L8-0001
  L8-0001 restore: 2026-11-22 01:45 UTC — uncorrected=0 corrected_total=0 corrected_no_delay=0 ecc_invocations=0 alerts=0 drive=XYZZY_A2 cartridge=L8-0001
  L8-0001 write: 2026-11-22 01:45 UTC — uncorrected=0 corrected_total=0 corrected_no_delay=0 ecc_invocations=0 alerts=0 drive=XYZZY_A2 cartridge=L8-0001
  L8-0001 init: 2026-11-22 01:45 UTC — uncorrected=0 corrected_total=0 corrected_no_delay=0 ecc_invocations=0 alerts=0 drive=XYZZY_A2 cartridge=L8-0001
  (no volume) erase: 2026-11-22 01:45 UTC — uncorrected=0 corrected_total=0 corrected_no_delay=0 ecc_invocations=0 alerts=0 drive=XYZZY_A2 cartridge=L8-0001
  (no volume) erase: 2026-11-22 01:45 UTC — uncorrected=0 corrected_total=0 corrected_no_delay=0 ecc_invocations=0 alerts=0 drive=XYZZY_A2 cartridge=-
```

A cartridge is flagged when its newest verify corrected more than
`read_error_rise_factor` times as many errors per GiB as the verify before it
**and** more than 1 corrected error per GiB, and `tapectl audit` warns on it
(`read_error_trend`). The factor lives in `config.toml` and is
**provisional**: 2.0 is a starting point, not a measured threshold, to be set
once home2's verifies show what a healthy cartridge looks like. The floor of 1
per GiB is fixed (ADR-0012, 2026-10-07): from a verify that corrected nothing,
any later figure is a rise past every factor, so without it a cartridge's first
corrected error would be an alarm. A cartridge going from 0 to 0.5 per GiB is
not flagged; one going from 0 to 2 per GiB is. A verify is compared only with
the last one read in the same drive (a drive's heads move the rate as much as
the cartridge does), passing over any verify in another drive between them.
When no earlier verify was read in the newest one's drive, a rise from the
verify before it, in another drive, is not judged as the cartridge's: the
warning names both drives and asks for a verify again in the first, instead of
a copy to a fresh cartridge, and `report cartridge-health` shows it as a note,
not a reason for ATTENTION.

```toml
[health]
read_error_rise_factor = 2.0
```

`report health --json` carries the same figures: an object whose
`read_error_trends` holds one entry per cartridge (its verifies, oldest first,
in `points`, and `rising` set — with the line above as its `message` — when it
is flagged, or `across_drives` set, naming `first_drive` and `second_drive`,
for a rise across two drives), beside the `read_error_rise_factor` and
`read_error_rise_floor_per_gib` it was judged against and the health readings
under `readings`. (Before the trends joined it, the document
was the readings array alone.)

How to read it:

- Only full verifies are recorded. `volume verify --quick` reads File 0, the
  front index and the seal — a few MB — and a rate over that is a sample of
  nothing, so a quick verify (before moving a tape, say) adds no point and
  cannot make a healthy cartridge look as if it is rising.
- A rate of `-` is a verify whose page 0x03 counted no read (mhvtl always
  does this), or a full verify that continued an interrupted one and so read
  only part of the tape in this contact. It is skipped, never read as zero.
- The drive counts page 0x03 from the load and clears it when the tape is
  unloaded (HP's manual). The verify's figure is its reading less the reading
  of tapectl's previous contact on the same drive in the same load (same
  cartridge, same chip load count), or the whole reading when the verify is
  the first contact of its load on an HP drive. Either way the figure is that
  verify's readback alone, whatever read the tape earlier in the load.
- With no such reading to subtract (another vendor's drive at the first contact
  of a load, a contact that named no cartridge, an earlier contact in the load
  that took no reading), the whole reading is weighed instead. On the HP drive
  page 0x03 counts data sets, not bytes, about 2.47 MB each on LTO-6, and the
  reading is used when the data sets it counted come to no more than twice
  what the verify read. Past that, or on another drive or generation, where
  there is no honest data-set size, the rate is shown with a `?` and never
  compared: the page may have counted reads this verify did not make.
- A rate shown as `old` was recorded before 1.7.1, divided by that data-set
  count as if it were bytes (#495). It stays as it was recorded and is never
  compared. The next two full verifies start the cartridge's trend again.
- One verify's rate means little; the same cartridge's rates over time are the
  signal. A climb that shows on one drive and not on another is the drive, not
  the tape: compare across drives before you act (`report health` lists each
  reading's drive).
- Rising, with the data still verifying: copy its units to a fresh cartridge
  while it still reads (`volume read-slices <UNIT> --from <LABEL>`, then
  `volume write` to the new one), then retire it. Once the cartridge is
  `retired_permanent` or `pending_erase` (or, for a trend shown as
  `volume:<label>`, the volume is retired or erased) it drops out of the trend
  and the warning clears: it will not be verified again, so its last two
  points would otherwise warn forever.

### Annually — the heir-path restore drill

The drill that matters is not "can tapectl restore this" — it is **can someone
who is not you, without this database and without this binary, get the data
back**. Run it from real media once a year.

The drill, on a machine that has no tapectl and no catalog, with the Heir Kit's
envelope as the heir would open it:

1. Put the kit's `age` first on PATH, as its cover sheet says, and keep the line
   `age --version` prints for the record: RESTORE.sh refuses an age older than 1.3
   on a tape 2.2.0 or later wrote, by name.
2. Type the escrow secret from the sheet into `escrow.key` and check it against the
   sheet's FINGERPRINT (the cover sheet's HOW TO CHECK THE PAIR).
3. Load a sealed tape, set `TAPE` to its drive by id, and pull `RESTORE.sh` off the
   plaintext front of the tape with `mt` and `dd`
   ([Disaster Recovery](#if-you-hold-a-tenant-key-restore-directly-no-catalog-needed),
   steps 1 and 2).
4. Run each of its modes, with only the tools the tape's own guide lists (`mt`, `dd`,
   `age`, `tar`, `sha256sum`, `head` and `tail`, and `gzip`, `xz` or `zstd` for a unit
   stored compressed) and the shell tools any Linux system has:
   ```bash
   export TAPE_DEVICE="$TAPE"
   ./RESTORE.sh --info
   ./RESTORE.sh --verify
   ./RESTORE.sh --find-envelope --key escrow.key
   ./RESTORE.sh --list --key escrow.key --unit UNIT
   ./RESTORE.sh --restore --all --key escrow.key --to /scratch/drill
   ```
   The last restores every unit of the tape into an empty scratch destination; compare
   a few of its files with the originals, then remove it, and `shred -u escrow.key`.
5. If anything fails, read the output before the next step writes the same cartridge.

`docs/handoff.md` and
[`docs/lto6-validation-checklist.md`](lto6-validation-checklist.md) hold the same
drill as it was run on the production host and on the first real drive; this list is
the one to follow.

Nothing automated performs a drill; schedule it yourself, on real hardware. Then
record it, so the clock is kept:

```bash
tapectl drill record L8-0001 --note "RESTORE.sh with the stock tools, whole unit"
```

The record names the volume and the sha256 of the `RESTORE.sh` it carries. `audit`
warns (`drill_age`, never a violation) when a sealed volume exists and no drill is
recorded, or when the newest is older than `[defaults] drill_interval_days` (365
when unset).

While you are there, confirm your off-tape recovery inputs are current:

```bash
tapectl db backup /path/to/backup   # a dated file there; add --include-keys only if
                                         # the destination is treated as secret
tapectl key list --tenant <name>              # find the aliases, then
tapectl key export <alias>                    # public half, for the record
```

### The Heir Kit

`key escrow-kit` generates the kit (ADR-0005 / ADR-0009). What it is for, and
how an heir uses it, is in [keys-and-recovery.md](keys-and-recovery.md); this
is the operator's routine.

```bash
tapectl key escrow-kit ~/heir-kit
```

It writes eight files (five with `--without-age`), and one more with
`--static-binary` (below):

| file | what to do with it |
|---|---|
| `COVER.txt` | **Print this.** The plain-text cover sheet. It carries the escrow *identity* (the public half, `age1pq1…`, 1,959 characters printed whole, 60 to a line, which nobody is asked to type) with its FINGERPRINT (the sha256 `sha256sum escrow.pub` prints), and a boxed hand-fill area for the escrow *secret* (`AGE-SECRET-KEY-PQ-1…`, 77 characters), which `init` printed once and nothing on the machine holds. The printed key decrypts nothing by itself; the sheet says so. It is the artifact with the decades-scale claim — readable with `cat` when no browser exists. |
| `escrow-kit.html` | Same content with the identity as a QR (byte mode, version 37, printed 110 mm wide), captioned as the identity. Open it and use the browser's print dialog. Self-contained: it renders with no network. |
| `catalog.db.age` | The whole catalog, encrypted to the escrow recipient. Put it on the media that travels with the paper. |
| `RESTORE.sh` | From 2.1.0: the heir's restore script, the same bytes this tapectl writes as File 2 of every tape (mode 0755). The cover sheet names it with its size and sha256. It reads every Layout 3 tape written by this release or an earlier one, so when a tape's own RESTORE.sh does not read that tape, the heir runs the kit's in its place. Put it on the same media as `catalog.db.age`. |
| `tapectl-<version>` | A copy of the tapectl binary that ran the command (mode 0755), from 1.5.0. The cover sheet names it with its size and sha256 and says it is for Linux on one machine type; File 1 on every tape sends an heir there first. Put it on the same media as `catalog.db.age`. Run the installed production binary to make the kit, since the copy is whatever binary ran; after an upgrade, a regeneration removes the older `tapectl-<oldversion>` and says so. |
| `age`, `age-keygen`, `age-LICENSE` | From 2.2.0: the pinned static age v1.3.2 and its licence. Every tape 2.2.0 writes is sealed to post-quantum keys, which only age 1.3 or later reads; Ubuntu 26.04's and Debian 13's age (1.2.1) cannot. The kit copies the pair from `--age-dir DIR` (the unpacked release tarball's `age` directory) or as `command -v` finds them on the PATH tapectl runs with, and only when each one's sha256 is the pinned one: any other build is refused before anything is written. The cover sheet names each with its size and sha256. `--without-age` leaves them out (the sheet then names the release tarball by URL and sha256) and removes an earlier kit's three age files from the folder. Put them on the same media. |
| `tapectl-<version>-x86_64-linux-musl` | From 1.9.1, only with `--static-binary FILE`: the release's static build of the same version, which runs on any Linux on x86_64 machines (the copy above runs only where its C library does). The release builds up to 2.2.0 die on a CPU without AVX, at the first command that opens a catalog (ADR-0012 item 339). The kit refuses a file that is not a static x86_64 program, whose `--version` is not the running tapectl's, or that does not open a catalog on this machine (it runs `--home <a new temporary folder> init --operator probe --no-escrow` with it). A later regeneration without `--static-binary` keeps the one already in the folder when it passes the same check, and removes it, saying why, when it does not. The cover sheet names it first, with its size and sha256. Put it on the same media. |

**The static binary (1.9.1).** Every release from 1.9.1 carries a static build,
`tapectl-<version>-x86_64-linux-musl`, and a `SHA256SUMS` file. When the running
tapectl is not static and no `--static-binary` is given, the cover sheet names
that asset's URL and says to check it against the release's `SHA256SUMS` (the
kit states a sha256 only for a file it holds), and the command prints one line
saying how to put it in the kit. When the running tapectl is itself static, its
copy is the static binary and there is no extra file.

```bash
tapectl key escrow-kit ~/heir-kit --static-binary ~/Downloads/tapectl-X.Y.Z-x86_64-linux-musl
```

**The command stops at the files. The rest is yours, and the kit is worth
nothing until you do it:**

1. print `COVER.txt` (and/or the HTML page);
2. **copy the escrow secret by hand into the box marked "WRITE IT HERE"** —
   the kit prints only the public half; without the secret it opens nothing.
   Write in CAPITALS (age rejects a lowercased secret), then check the pair
   as the sheet's HOW TO CHECK THE PAIR describes, in a folder of your own,
   never on the kit's medium, with the kit's folder first on PATH: put the
   secret alone on one line of `escrow.key`, then
   `age-keygen -y escrow.key > escrow.pub` and `sha256sum escrow.pub` must print
   the sheet's FINGERPRINT; delete both files after;
3. seal into a **tamper-evident envelope**;
4. store copies in **at least two independent failure domains** — not two
   shelves in one building;
5. paper in a UL-350 safe; Class-125 if stored together with tape.

**Re-run it after every write session.** The escrow secret opens every tape
ever written, old and new, because the escrow recipient is on all of them.
What goes stale is `catalog.db.age`: it lists only the volumes that existed
when the kit was made, so an heir holding an old kit can decrypt a newer tape
but finds nothing in the catalog about what it holds or where it is kept.
They can still rebuild the catalog from that tape
(`catalog rebuild --from-volume`); a fresh kit spares them that. You are not
expected to remember: `audit` warns (`escrow_kit_stale`, or
`escrow_kit_missing` if you have sealed tapes and no kit at all) whenever
volumes were sealed after the last generation. It is advisory and never
blocks — exit 1, never 2.

The bundle deliberately contains the **whole** `tapectl.db`, not the filtered
subset that rides on tape: without `locations` and `cartridges` an heir would
learn what the archive holds but not which cartridge to fetch or where it is.
It is safe to escrow because the database stores no private keys — only public
halves and fingerprints; every secret is a file under `keys/`.

### Before moving a tape

`volume move` records a location change; it does not inspect the cartridge.
Check coverage **before** the tape leaves, not after:

```bash
tapectl report copies --unit <name>    # does anything depend on this tape alone?
tapectl report verify-status --volume <label>
tapectl volume move <label> --to <location>
tapectl cartridge info <barcode>       # physical cartridge, tracked separately
tapectl report cartridge-health        # is this cartridge fit to be the copy that leaves?
```

`--to` must be a **shelf** location. A warehouse destination is refused:
a volume's location records where to go to *fetch* the cartridge, and the
answer can never be an S3 bucket. To record that a copy of a volume's bytes
was uploaded to cold storage, use `volume deposit add` instead — a deposit is a
separate fact, because a cartridge has one location while a volume can carry
several deposits and a deposit never moves.

`volume retire` shows an impact analysis of which units lose copies, and — for
every affected unit that still retains coverage after the retirement — which
volume that remaining coverage rests on and how old its last passing
verification is (ADR-0004 Tier 1). This appears in the plain-text impact
analysis, in `--json` (an `evidence` array plus an `evidence_summary` string
per affected unit), and again in the Tier-2 consent prompt when some *other*
unit in the same retirement is genuinely at risk. It is advisory and never
blocks — a stale or missing verification never stops the retirement, it just
tells you what you're trusting. `report verify-status` before the fact remains
the right way to check coverage across the fleet, not just at the one volume
you're about to retire.

A version the retirement would leave below its policy is named in the prompt,
and, since 2.5.0, in `--dry-run` too, whose `--json` says whether the real run
would ask (`would_ask`); `cartridge retire --dry-run` does the same. A
retirement the absolute floor refuses (it takes a live version to zero copies)
is refused by its `--dry-run` too, with the same text, `--json` and exit 2, so
`would_ask` is true only when the real run would ask. `cartridge mark-erased` of a cartridge that is not `pending_erase` names those
versions in its prompt and its dry run, and its `--dry-run` refuses what the
floor refuses in the same way. A retirement's `--json` names the
cartridge it freed for erasing as `cartridge_freed` (null when none).

A `volume retire` can be taken back while the cartridge is not yet erased:

```bash
tapectl volume unretire L6-0001 --dry-run   # what would go back
tapectl volume unretire L6-0001
```

The volume returns to the status it had before the retirement, and a cartridge
the retirement moved to `pending_erase` returns to `in_use`, each with an audit
row. It is refused, with nothing changed, for a volume whose cartridge was
erased or marked erased, for one retired another way (`cartridge retire`, whose
way back is `cartridge unretire`; `volume compact-finish`),
for one on a `retired_permanent` cartridge, and while a session holds the volume.
A volume retired both ways, `cartridge retire` and then `volume retire`, takes both
ways back: `cartridge unretire`, which leaves the volume retired, and then
`volume unretire`.

## Compaction

When tapes become underutilized (snapshots superseded and marked reclaimable),
copy their still-live slices to a new cartridge and retire the old one. The
destination must be a volume already initialised with `volume init`. Step 2 is
an ordinary `volume write`. It writes everything staged to the destination: the
slices `compact-read` staged, and any other unit staged and not yet written.
Once it has sealed the destination it releases the staging of each unit whose
copies are then enough, as after any write; step 3 does not need it.

```bash
# Check candidates
tapectl report compaction-candidates

# Mark old snapshots as reclaimable (checks the version that supersedes each)
tapectl snapshot mark-reclaimable tv/breaking-bad/s01 --version 1

# The three steps, on one drive
tapectl volume compact-read L6-0001                           # source loaded
# (unload it, load a blank cartridge)
tapectl volume init L6-0010
tapectl volume write L6-0010 --full-confirm
tapectl volume compact-finish L6-0001                         # retires the source
```

A volume is a candidate when its live data falls below
`[compaction] utilization_threshold` (50% by default) of the archive data on
it: live data plus the data of reclaimable and purged snapshots, with the
fixed per-volume metadata left out. A volume with nothing reclaimable is never
a candidate however little it holds, so a freshly written tape never is. The
report prints a line for every sealed volume holding data (a quarantined one
is left out), marks a
candidate `*** CANDIDATE ***`, and ends with `no compaction candidates` when
none qualifies:

```text
$ tapectl report compaction-candidates
  L8-0001: live data is 100% of the archive data on this volume (1.7 MiB live, 0 B in reclaimable/purged snapshots)
no compaction candidates (threshold: live data below 50% of the archive data on a volume)
```

`snapshot mark-reclaimable` releases an older version once a newer current
version supersedes it, and first checks that the superseding version is
covered on its own: `min_copies` copies, and a copy at each of its
`required_locations` by name (for a tape-only unit, every copy floor multiplied
by `[compaction] tape_only_safety_multiplier`, as everywhere a tape-only unit is
judged: the copies, and the copies at each named location — two at `offsite` at
2x; never the number of places, ADR-0012 2026-10-12). A shortfall goes through the same
Tier-2 consent as `mark-tape-only`: a terminal asks, `--force` or `--yes`
confirms in advance, and a session with no terminal and neither flag refuses,
naming it (for example
`superseding v2 has no copy at required location offsite (policy requires home-rack, offsite)`).
While a `db import` is not settled, it asks too when every copy of the superseding version is on
a volume the import brought back into service, or when which volumes came back is not known:
those tapes may be gone. `report reclaimable` lists such a version as blocked, with the tapes to
read.

`--force` accepts a shortfall; it does not skip the check. When a superseding
version exists, the unit's policy is resolved before any coverage is checked,
even under `--force`. A policy that cannot be resolved, such as a dotfile with an invalid
`[policy]` value or a unit whose archive set the catalog no longer has, is an
error rather than a shortfall. Fix what it names, then run the command again.

A version that no current version supersedes is different. Marking it would
release the unit's only current version, which is not a shortfall to accept at
a prompt, so neither a terminal's `y` nor `--yes` passes it; only an explicit
`--force` does:

```text
$ tapectl snapshot mark-reclaimable family/letters --version 1
error: no superseding current snapshot exists for v1 — marking it reclaimable would release "family/letters"'s only current version. That is not a shortfall a prompt or --yes can accept; only an explicit --force overrides it.
```

The steps are separate commands, so they run at a terminal or from a script
alike: between the first two the source comes out of the drive and the
destination goes in. Stopping after step 1 loses nothing: the source's live
slices stay staged until a write puts them on a tape. If the destination ended
early, step 3 refuses and changes nothing: run step 1 again, then `volume write`
onto another cartridge.

Step 3 retires the source without asking in an ordinary compaction, because
the destination now carries every live slice the source did. It asks only
when retiring the source would leave some unit below its policy; `--force` or
`--yes` answers that question in advance, and declining leaves the destination
sealed, the source in service and nothing to redo: run `compact-finish` again
when you accept it. It refuses outright, and no flag passes it, when a live
slice on the source has no copy on any other volume, or when the source holds
the last eligible copy of a live version.

### Compacting in place

The three steps need a second cartridge. When every live version on the volume
has another copy that counts, the space can be reclaimed by hand on the
cartridge the volume is already on, with one drive and one tape:

```bash
tapectl volume compact-read L6-0001                  # L6-0001 loaded; it stays loaded to the end
tapectl volume retire L6-0001
tapectl cartridge erase --confirm-label L6-0001
tapectl volume write L6-0011 --init --full-confirm   # a new label, on the same cartridge
```

There is no `compact-finish`: `volume retire` gave the source up. If a version
on the volume has no other copy that counts, `volume retire` refuses, and
nothing passes that (`cannot retire volume "L6-0001": …`, naming the version).
Compact onto another cartridge instead, or make the other copy first.

**What is at stake.** From the erase until the new volume has been read back,
each version that was on the tape has one copy fewer than before, never none:
the other copy is on another cartridge, and its slices are on the staging disk
as well. The other copy is the one that counts, so where it has not been read
for long, `volume verify` it first; `volume retire` prints when it last was.

`volume write` takes everything that is staged, so stage nothing else you do
not want on this tape. Do not run `stage clean` between the read and the write:
it releases the slices of a version whose other copies are enough.

Each step is a command of its own, and stopping after any of them loses
nothing:

- **After `volume compact-read`** (or if it stopped): the source is untouched
  and in service. Run it again, or carry on with either way of compacting.
- **`volume retire` asks** when a version is left below its policy, which is
  usual here (`unit "live" v1 would be left with 1 copy, below its policy of
  2`). Answer it, or give `--yes`; without a terminal and without `--yes` it
  refuses and changes nothing. It then says `Cartridge … is now
  pending_erase`.
- **After `volume retire`, before the erase**: `tapectl volume unretire
  L6-0001` puts the volume back in service, or go on with `cartridge erase`.
- **`cartridge erase` stopped, or did not record what it did**: run it again.
  It ends with `short erase done; read back: File 0 EMPTY`, the cartridge
  `available` and the volume `marked erased`.
- **After the erase**: run `tapectl volume write L6-0011 --init
  --full-confirm`. If the cartridge turns out to be unfit, load another blank
  one and give that same command.
- **The write stopped**: it is an ordinary write, and its exit status says what
  is next ([Troubleshooting](troubleshooting.md#the-write-family-0-2-3-4-5-6-or-75)).
  When it stopped after the volume was initialised and before anything was
  written, leave out `--init`. A tape that ended early holds the first part; the
  rest stays staged for a `volume write` onto another cartridge, unless the other
  copies already meet the policy, when it is released.
- **The staged slices were lost after the erase**: the other copy has them.
  `tapectl volume read-slices UNIT --from LABEL` stages them again, or leave it
  and write the version's next copy as you would any other.

The write ends with `sealed and confirmed: …; full readback passed`, and
releases the staging of each unit whose copies are then enough.

## Cartridge Tracking

**A cartridge is known by the serial its chip reports. A barcode is a sticker**
(ADR-0012). The serial is burned into the cartridge's memory chip at the
factory, tapectl reads it through the drive, and it never changes. The barcode
is whatever label you choose to put on the shell, and you can change it any time
without changing which cartridge it is.

That ordering is what makes the rest simple: **do not register a cartridge
before writing to it.** `volume init` reads the chip and registers the cartridge
itself.

### The sequence, end to end

Load a new tape and write a copy to it. You register nothing first:

```bash
tapectl volume write L8-0001 --init --full-confirm --move-to home-rack
```

The init half reads the chip, finds no cartridge registered under that serial,
and registers one by it. A cartridge new to the catalog takes the volume's label
as its **barcode** (ADR-0012 item 219), so the sticker and the tape say the same
thing:

```text
cartridge L8-0001 auto-registered from MAM (chip serial E01010L8_1775794348; barcode L8-0001, the volume's label)
volume "L8-0001" initialized (id=1); writing it now. If the write does not complete the volume stays initialized, and what to run next is said when it stops.
medium: LTO-8, 2.0 GB (the cartridge chip's medium density code 0x5e; capacity from the drive's capacity_override)
```

(A virtual drive with a `capacity_override`; on a real LTO-8 cartridge the
`medium:` line reads `LTO-8, 12.00 TB (the cartridge chip's medium density code 0x5e)`.)

Write `L8-0001` on the sticker. One cartridge row, with that barcode on it and
the chip serial underneath as its identity. Every command that takes a
cartridge takes either. If the sticker should say something else, name it at
that first init, `volume init L8-0001 --barcode CART-07` (or `volume write
… --init --barcode CART-07`). The cartridge keeps its barcode when a later
volume goes on it after an erase, and `cartridge relabel L8-0001 CART-07`
changes it any time afterwards; relabelling changes the label, not the
cartridge, and the volume stays bound throughout. A cartridge an older tapectl
registered under its chip serial as a placeholder barcode takes the label at
its next init.

> [!WARNING]
> **Do not `cartridge register --barcode <sticker>` first and then write.**
> `volume init` matches on the chip serial, finds no row carrying it, and
> registers a *second* cartridge. You end up with this:
>
> ```text
> Barcode   Serial       Generation   Status      Location   Loads     Volume
> L6-0009   HA1B2C3D4E   LTO-8        in_use                 3         L6-0009
> CART-07   (none)       LTO-8        available              unknown
> ```
>
> Two rows for one physical tape — and the sticker you registered is on the one
> the catalog is *not* using. The Serial column tells them apart: the row `volume
> init` made carries the chip's serial, and yours carries none. Let `volume init` register it, with `--barcode`
> for a sticker of your own.

### When the drive reads no serial

Some drives — and some virtual libraries — report no medium serial at all. Then
tapectl cannot tell which cartridge is loaded, and it will not guess:

```bash
tapectl volume init L6-0002
# refused: this drive reports no medium serial, so tapectl cannot tell which
# physical cartridge is loaded. Name it: ... --cartridge <barcode>
```

Register the cartridge yourself and name it. On this path the barcode you give
**is** the recorded identity, and the tape records that fact — File 0 carries
`cartridge_identity_source = "operator"` rather than `"mam"`, so anyone reading
the tape later (you, or an heir with no catalog) can tell a chip-verified serial
from a label somebody typed:

```bash
tapectl cartridge register --barcode L6-0002 --generation LTO-6
tapectl volume init L6-0002 --cartridge L6-0002
```

One safeguard on this path: if the barcode you name is still carrying a live
volume, tapectl refuses rather than displacing it. With no serial it cannot tell
whether that cartridge was erased or whether you have loaded a different tape
wearing its sticker, so decide which it is. If you loaded the wrong tape, load
the cartridge you meant and run `volume init` again naming its barcode (or
without `--cartridge` when the drive reads a medium serial), and leave the named
cartridge alone. If it really is that cartridge and you are reusing it, say the
bytes are gone first — `volume retire <volume>` or `cartridge mark-erased
<barcode>` — and run it again. Both refuse while that volume holds the last copy
of any unit (Tier 3: no `--force`, and `--yes` does not reach it), so make that
copy on another cartridge first; the refusal prints the steps (#468). There is no
`--force` for the init itself: this is something tapectl cannot know, not a risk
for you to accept.

### Erasing a cartridge

`cartridge erase` overwrites the tape in the drive, carefully (ADR-0012,
2026-10-12). It is the way to reuse a cartridge whose volume is given up, or a
tape some other catalog wrote, and the way to wipe one before it leaves your
hands. In order, it:

1. **identifies the tape, read-only**, and prints what it is, once, before
   anything can refuse: the chip serial;
   File 0's label, uuid, layout version, the tapectl that wrote it and when;
   the seal and its front-index totals. A tape tapectl did not write is
   reported as such. A blank tape is reported blank, and the command stops
   there, with nothing to erase, once the catalog has been checked by the chip
   serial (#536): a live volume the catalog still counts on that cartridge is
   refused, naming the `cartridge mark-erased` (or `volume retire`) that records
   it; a given-up volume there is erased again and recorded, so that `volume
   init` has a real erase to rely on.
2. **checks the catalog**, by File 0's uuid and by the chip serial (and, when
   File 0 is damaged, by the label its seal names). A volume
   the catalog still holds is refused, naming `volume retire`: retiring is the
   only way to give a volume up, and the retire is where its last-copy floor
   is enforced. For a volume the catalog has given up, it lists each version
   on the tape that no other copy counts for now (a copy quarantined, retired
   or erased since the retirement no longer counts; a version released with
   `snapshot mark-reclaimable` is not listed), or says in one line that every
   version in service has another copy. For a tapectl tape whose volume the catalog
   does not hold, it says so, and names `tapectl catalog rebuild --from-volume`:
   after a `db import` of an older backup, that is this catalog's own newest
   tape. A tape whose File 0 gives no uuid and whose chip serial no cartridge
   carries is refused, untouched, while a cartridge the catalog knows by
   barcode alone (no serial recorded or claimed) holds a volume it has not
   given up: the tape may be that cartridge. The refusal names each such
   cartridge and `tapectl cartridge edit <barcode> --serial <chip>` to record
   which it is (2.5.0). The blank-tape check of step 1 finds a cartridge by an
   operator's claimed serial too. `--dry-run` stops here and prints the label
   to confirm with.
3. **asks for the volume's label** to be typed: the one File 0 names, or, when
   File 0 is damaged, the one its seal names (for a tape tapectl did not write,
   its chip serial). The question names whose volume
   the tape holds: this catalog's own given-up volume (with its status),
   one the catalog does not hold, or none. Unattended, `--confirm-label`
   gives it and must match. `--yes` never does. If the chip serial could not
   be read (the MAM read on the drive's `device_sg` failed), it refuses here
   instead: nothing else proves afterwards which cartridge was erased.
4. **erases**, once the chip, read again with the drive held open, still
   reports the same serial (a cartridge swapped while you were asked is
   refused, untouched): by default a filemark at the start of the tape, in seconds;
   File 0 then reads EMPTY and nothing past it can be read. `--long` erases
   the whole medium, which takes hours on LTO.
5. **reads it back**: File 0 must be EMPTY (or blank, after `--long`) and the
   chip serial unchanged. Anything else is an error, and nothing is recorded.
6. **records it**: an event, the drive contact, and the cartridge. A cartridge
   the catalog did not know is registered by its chip serial as `available`; a
   known one has its retired volumes marked `erased` and becomes `available`,
   as `cartridge mark-erased` would do. A `retired_permanent` cartridge stays
   retired.

```bash
tapectl cartridge erase --dry-run                  # what is on it, and its label
tapectl cartridge erase                            # type the label when asked
tapectl cartridge erase --confirm-label L6-0001    # unattended
tapectl cartridge erase --long                     # the whole medium, hours
```

After either erase `volume init` needs no `--force`. After the default short erase
it reads File 0 as EMPTY and takes this catalog's record of the verified erase, with
nothing written to the cartridge since, as the proof (ADR-0012 item 57; it prints
`blank proven by this catalog's verified erase on <date>`). After `--long` the tape is
blank. A by-hand `mt weof 1` records nothing and still needs `--force`
([troubleshooting](troubleshooting.md#file-0-identifies-a-different-volume-or-is-empty)). The exit
codes are in [troubleshooting](troubleshooting.md#cartridge-erase-0-2-3-4-6-or-75).
Never degauss or bulk-erase an LTO cartridge: that destroys its factory servo
tracks.

### Everything else

```bash
tapectl cartridge list                      # barcode, generation, status, location, volume
tapectl location add offsite-vault -d "the bank's safe deposit box"   # a place must exist before anything moves there
tapectl cartridge list --location offsite-vault
tapectl cartridge info L6-0001
tapectl cartridge edit L6-0001 --generation LTO-5  # the registration was wrong about the medium
tapectl cartridge edit L6-0001 --capacity 2500G    # the registration was wrong about its capacity
tapectl cartridge move L6-0001 --to offsite-vault   # the cartridge and every volume on it
tapectl cartridge retire L6-0001            # worn out or too many errors: never write it again
tapectl cartridge unretire L6-0001          # you were wrong about the medium; undo the retire
tapectl cartridge erase                     # erase, verify and record (above)
tapectl cartridge mark-erased L6-0001       # after erasing it some other way (mt erase; never a degausser)
tapectl cartridge relabel L6-0001 L6-0001-B  # the sticker changed; identity did not (later commands use the new barcode)
```

```text
$ tapectl cartridge list
Barcode   Serial                Generation   Status   Location    Loads   Volume
L8-0001   E01001L8_1775794348   LTO-8        in_use   home-rack   1313    L8-0001
```

The Serial column is the cartridge's identity, the serial its chip reported
(ADR-0012). A serial you typed with `cartridge register --serial` that no
drive has confirmed yet reads `<serial> (claimed)`, and a row with neither
reads `(none)`. `--json` gives both as `serial_number` and `operator_serial`,
as `cartridge info --json` does.

**`unretire` and `mark-erased` are different statements, and the difference
matters.** `cartridge retire` is a claim about the *medium*: this plastic is
worn out, never write it again. If that claim was wrong, `cartridge unretire`
withdraws it and puts the cartridge and its volumes back the way they were,
reading their prior statuses out of the audit trail. It is a Tier-1 correction
(ADR-0008): no prompt, no `--force`, because correcting a claim destroys
nothing.

`cartridge mark-erased` says something else entirely — *the bytes are gone* —
and marks every volume on the cartridge `erased` to match. Using it to undo a
mistaken retire would cost you the catalog's record that those tapes held data,
which is why the refusal you get when you try to write a retired cartridge
names `unretire`.

Reach for `mark-erased` when you have actually erased the tape. Reach for
`unretire` when you simply changed your mind.

**`cartridge edit --generation` is the third correction in that family**, and
the same logic places it: it is a claim about *what medium this is*. If a
cartridge was registered as LTO-6 when the plastic is LTO-5, a real
`volume init` reads the density code, disagrees with the row, and refuses; the
refusal names this repair. It is Tier 1 for the same reason as `unretire`:
correcting a fact destroys nothing, so there is no prompt and no `--force`, and
it works on every status including `retired_permanent`.

It edits the cartridge row and nothing else. A volume already written to that
cartridge keeps the capacity it was planned against — ADR-0010 decides capacity
once, at `volume init`, and stores it on the volume. If the corrected generation
now disagrees with a volume still mounted on the cartridge, the command says so
and changes nothing about that volume; the warning is there so you know the
tape was planned against a figure you have just called wrong.

Capacity follows the correction **only when you never chose it yourself**. If
the stored figure is exactly the old generation's table value, it was a default
and gets re-defaulted to the new generation's; if it differs — you passed
`--capacity`, or a virtual drive's `capacity_override` was baked in — it is left
alone. Either way the command tells you which happened and why, so you never
have to infer it.

`cartridge edit --capacity <SIZE>` corrects the recorded nominal capacity by
itself (2.5.0): a Tier-1 row-only correction with its audit row, never a
volume's capacity, and not given with `--generation`. `cartridge register`
echoes the capacity it parsed, in bytes, given or defaulted
(`2.5 TB (2500000000000 bytes), the LTO-6 default`), so a typo shows at once.

If the catalog was rebuilt since the retirement, the events rows that recorded
the prior statuses may be gone. `unretire` then restores the cartridge to
`available`, leaves the volumes exactly as they are, and tells you which ones it
could not restore — an honest partial restore rather than a guess.

**A cartridge's place is a location, never a status** (ADR-0011). "Offsite" is
a location you named with `location add`, and `cartridge move` puts the
cartridge and all its volumes there in one step, so the shelf and the catalog
cannot drift apart. `volume move` does the same from the other end.

**Mixing LTO generations.** An LTO-6 drive writes LTO-5 and LTO-6 media, so one
drive can hold both. Declare the drive once as `generation = "LTO-6"`; tapectl
reads each cartridge's own generation from the medium at `volume init` and
plans that tape against that generation's capacity — 1.5 TB for LTO-5, 2.5 TB
for LTO-6 (decimal terabytes, as printed on the cartridge). `volume init` says what it took the
cartridge for on its last line, for example `medium: LTO-5, 1.50 TB (the cartridge chip's
medium density code 0x58)`; the same line follows `volume write --init`, on stderr. `volume
list` shows the GENERATION and CAPACITY of every volume. There is nothing to
change between tapes and nothing to remember. If you load media the drive
cannot write, `volume init` refuses before touching the tape, and no `--force`
overrides it.

`drive add` fills `generation` in from the drive's own INQUIRY product
identification — never from whatever cartridge happens to be loaded, which is a
fact about that tape and not about the drive. If it is ever wrong (you moved
the config to a different drive, or declared it by hand), the refusal above
names the `[[backends.lto]]` block to fix, and the command that corrects it:
`tapectl config set 'backends.lto[NAME].generation' LTO-N`, then `tapectl config check`.

## Key Management

Each tenant has its own age keys (a primary and a backup, created with the
tenant); the operator's keys and the escrow recipient are recipients of every
tape as well. Private keys are files under `~/.tapectl/keys/`; the database
holds only public halves and fingerprints. The full story — rotation, what
each key opens, backing keys up, the escrow secret — is in
[keys-and-recovery.md](keys-and-recovery.md).

```bash
tapectl key list --tenant mike
tapectl key generate --tenant mike --alias 2026-primary
tapectl key rotate --tenant mike
tapectl key export mike-primary > mike-primary.age.pub
```

```text
$ tapectl key list --tenant family
Alias            Type      Active   Escrow   Fingerprint                   Created
family-backup    backup    yes               age1pq1prjqqf4e9vf38vd07...   2026-12-08 08:48 UTC
family-primary   primary   yes               age1pq1h7cr6es33gptyuknq...   2026-12-08 08:48 UTC
```

The operator's own list (`key list --tenant mike`) also shows the escrow
recipient, as type `escrow`, flagged `ESCROW (ADR-0005)`. Without `--tenant`,
`key list` lists every tenant's keys, with a Tenant column first.

Old keys are never deleted — only deactivated. Restore tries every key file of
the unit's tenant, deactivated ones included, and the operator's; which files
are a tenant's comes from the catalog's key rows. A key file with no row goes
to every tenant whose name, followed by `-`, begins the file name. A catalog
built by `catalog rebuild` alone has no key rows, so there this applies to
every file: until `key import` registers the key again,
`family-old-laptop.age.key` is tried for both `family` and `family-old`.

`key rotate` refuses until an escrow recipient is registered, and never
touches the escrow key itself. To
make a deactivated key a recipient of new writes again, import its public key
file with `--reactivate`; it keeps the alias it was registered under:

```bash
tapectl key import --tenant family --reactivate ~/.tapectl/keys/family-primary.age.pub
```

## Database Operations

```bash
tapectl db backup /backup
tapectl db fsck
tapectl db stats
tapectl db export > tapectl-catalog.json   # every table, as JSON
tapectl db settle-import   # after a db import, once you have looked at what came back
```

```text
$ tapectl db backup /backup
database backed up to /backup/tapectl-20261122T014613Z.db (776.0 KiB); private keys not included — pass --include-keys to copy them
```

`db backup PATH` takes a directory or a file. A directory gets a dated file,
`tapectl-YYYYmmddTHHMMSSZ.db` in UTC, the name the backup timer gives its own,
so a new backup never meets an old one. A file name is used as given, and a
file that already exists is refused, never overwritten:

```text
$ tapectl db backup /backup/tapectl.db
error: db backup refuses: /backup/tapectl.db exists: name another file (a backup never overwrites one), or a directory, where it gets a dated name
```

Either way the directory must already exist: `db backup` creates none.
`--include-keys` also copies the private key directory beside the file, named
for it with the extension replaced by `.keys`
(`tapectl-20261105T022943Z.keys/` beside the dated file); treat that
directory as secret wherever it ends up. (Before 1.9.0 the file was named by
`--to`; that spelling is refused, naming `db backup PATH`.)

A host set up with `tapectl setup --system` already backs the catalog up
daily, to the backup folder you named there, which belongs on a second disk
([install.md §7](install.md#7-the-timers-and-the-operator-wrapper)). Run the
backup service by hand at the end of every write session too
(`sudo systemctl start tapectl-backup.service`). A backup taken mid-session,
after `volume init` and before `volume write`, restores that volume as
`initialized`, and rebuilding the catalog from the sealed tape attaches its
units to the row but does not seal it, so nothing on it counts as a copy until
a full `volume verify` and then `volume resume` adopt it (#360; see
[keys-and-recovery.md](keys-and-recovery.md), runbook D).

`db fsck` deletes nothing and changes nothing. It reports:

- what SQLite's own integrity check finds (exit 2);
- each row whose parent row is missing (exit 1);
- a file search index that does not hold the catalog's paths (exit 1): `catalog
  search` would miss files, and nothing else reads it;
- contradictions in the catalog's own records that no command writes (exit 1): a
  negative size or position, a copy on a volume or cartridge that is not of it,
  a stored spelling no command knows, a volume or cartridge recorded in a
  warehouse, and the like. Each line names the rows, at most ten for one rule.
  No repair touches them, since which of the two records is right only you can
  say: a `db backup` from before it, or `catalog rebuild` from the tapes, is the
  way on.

`db fsck --repair` makes the search index again from the catalog's paths, which
loses nothing and asks nothing. The rows whose parent is missing it can only
delete, with what hangs from them, so it names each first (its volume and its
unit where they are known, and what is lost with it) and asks; `--yes` answers
for a script, and without it and without a terminal it refuses. `--dry-run
--repair` shows the same list and stops. What is deleted goes in one
transaction, and is logged; if anything is still dangling at the end, or the
catalog changed while you read the list, nothing is deleted. Rows a sealed tape
holds come back with `tapectl catalog rebuild --from-volume`, and the command
names the volumes.

`db import` checks what it brings in before it replaces anything (#530): the source must
pass SQLite's integrity check, be a catalog of tapectl's, and be no newer than this
binary. It runs even when the live catalog is missing or will not open, and it keeps the
catalog it replaces, byte for byte with its journals, as `tapectl-replaced-<UTC>.db` beside
the new one. What `db fsck` would find in the backup is shown before it asks, and each key
whose file under `keys/` is missing or is another key is named when it is done; neither
refuses it. It refuses, changing nothing, while a tapectl command is running against the
catalog: it takes the locks every session holds (the staging admission lock, every drive's
lock, every volume's and every stage set's) and keeps them until the new catalog is in
place, so a write cannot go on recording into the catalog it replaces. Its closing lines name
`catalog rebuild --from-volume`, for each tape written after the backup was made, and each
volume the import brought back into service.

An older backup forgets what happened after it was taken. A volume retired, erased or
quarantined since then reads `sealed` and `ok` again and counts as a live copy. From 2.5.0
the imported catalog says so until you settle it: `audit` warns (`catalog_imported`),
`status` has a line, and no command gives up a volume whose version's only other copies are
on volumes that came back (ADR-0008 Tier 3, no `--force`): read those tapes, or give them up
first. `unit mark-tape-only` refuses in the same way a unit whose every copy is on them. The catalog it replaces can say that only of volumes it has a record of. A home made
anew has none of the backup's, and a catalog older than the backup lacks the later ones: the
import names such volumes as ones it cannot judge, before it asks and after, and until it is
settled a command that gives a copy up says so before it asks. When you have looked at each, `tapectl db settle-import` records that; it asks, and
reads no tape. A unit snapshotted and written to tape since then is
behind its own tape: a `snapshot create` made before that tape is rebuilt reuses a version
number the tape already holds for other content. So rebuild from every tape written since
the backup, and give up again every volume given up since (`volume retire`, a full `volume
verify` for a quarantined one), **before** any `snapshot create`, `stage create`,
`collection run`, `unit remove`, `volume retire` or `cartridge erase`
([keys-and-recovery.md](keys-and-recovery.md#d-restore-the-catalog-from-a-db-backup-copy),
runbook D, has the steps).

Run `db fsck` on what it brought in before you use it. `db fsck --repair` refuses a database that fails the integrity
check (item 249): that one is replaced from a backup with `db import`, never repaired in
place.

### The journals are never pruned

The catalog keeps every reading it takes of a tape, a drive and a write:
`health_logs`, `verification_sessions` and `verification_results`, `events`,
`cartridge_contacts`, `mam_journal`, `log_page_journal`, `st_stats_journal`,
`mtget_journal`, `phase_timings`, `restores` and `tar_create_reports` only grow. Nothing removes their rows by age or size, and nothing
that does is to be added (ADR-0012, 2026-10-07, item 28). They are evidence: a
journal with rows missing looks complete and is not, and the earliest reading of
a cartridge is the only baseline its later readings have. The session logs and
stage reports under the home are kept the same way.

Two commands do delete journal rows, and only rows the catalog can no longer
refer to. `snapshot delete`, which deletes only a snapshot never written to tape
(with `--force` once it is staged, and never while a write session holds its staged
slices, live, interrupted or able to be re-confirmed, #540, or a `stage create` of it is running), takes that snapshot's own
`verification_results` rows with the slices they point at. `db fsck --repair`
deletes any row, in any table, whose foreign-key parent is gone, once you have
seen the list and agreed.

The cost is small. The largest journal is `verification_results`, one row of
about 250 bytes per slice per full verify: a full LTO-6 at the default 1 GiB
slice is about 2,300 slices, so one full verify of it adds about 0.6 MB, and a
hundred cartridges verified four times a year add about 230 MB a year. A
contact's health and chip readings are a few kilobytes. SQLite handles a
catalog of some gigabytes without trouble; what grows with it is the time
`db backup` takes, because it copies the whole file. `db backup` prints the
size of the copy it wrote (`size_bytes` in `--json`), so a backup log shows the
catalog growing.

`db stats` shows what each table weighs, largest first, then how fast each
journal grew over the trailing 90 days, so the growth can be seen rather than
guessed. On a fresh home every table is a page or two of empty structure, and
the only journal rows are the few events `init` wrote (three here, from
`init --no-escrow`):

```text
$ tapectl db stats
database: 520.0 KiB, 49 tables, 130 pages
table sizes (measured by SQLite's dbstat: the pages each table and its indexes occupy):
  units                           0 rows     24.0 KiB
  cartridges                      0 rows     20.0 KiB
  events                          3 rows     20.0 KiB
  ...
journal growth, trailing 90 days (rows exact; bytes derived: the bytes in use on each table's and its indexes' pages, shared among its rows by stored length):
  events                          3 rows        484 B  ~  172.5 KiB/year
  cartridge_contacts              0 rows          0 B  ~        0 B/year
  ...
note: the journals go back only 1.0 days (counted as at least one), so each /year figure is that span's pace scaled to a year
```

The table sizes are measured when tapectl's SQLite has the `dbstat` table,
which the build tapectl ships with does. Otherwise the line says `ESTIMATED`
and the sizes are the stored values' lengths alone, without page or index
overhead, so they read low. `--json` carries the same list as `table_sizes`,
with `size_method` saying which (`dbstat` or `estimate`).

The growth lines list every journal, fastest first. The row count is exact:
the rows whose date (`logged_at`, `captured_at`, `verified_at` and so on, one
column per journal) falls in the last 90 days. No SQLite figure sizes a row, so
the bytes are derived: the bytes in use on the table's and its indexes' pages
(page size less free space, so a near-empty table's empty pages are not charged
to its few rows), shared among its rows by their stored length; without
`dbstat` they are the rows' stored lengths alone, and the line says
`ESTIMATED`. The `/year` figure is that pace over 365 days. A catalog younger
than 90 days is paced over its own age, from its oldest journal row and never
under a day, and the `note:` line says so; a few days' pace scaled to a year is
a rough figure, steadier as the catalog ages. A `verification_sessions` row for
a readback continued from an interrupted one is dated from its oldest
checkpoint, so it can fall before the window although it was written today.
`--json` carries it as `journal_growth`: `size_method`, `trailing_days` (90),
`window_days` (the days actually covered) and `journals`, each with `name`,
`date_column`, `rows_in_window`, `bytes_in_window` and `bytes_per_year`.

## Disaster Recovery

Every tape is self-describing, so the database being gone costs you convenience,
not data. There are two ways back, and which one you take depends on what you
hold — not on how bad the loss is. The procedure, in full, is
[Keys and recovery](keys-and-recovery.md#recovery-runbooks): runbook B for a
tenant key and a tape, runbook C when the catalog is gone and you hold the
operator or escrow key, runbook D for a `db backup` copy. Where this section and
those runbooks differ, the runbooks hold. This section is their short form, and
[install.md §8](install.md#8-getting-the-catalog-back) is the same for a host run
by a service user.

What a power cut costs at each point of a write, why a write host wants a UPS
and a catalog backup after every write session, and what the on-tape hashes
do and do not prove (they detect damage, not a deliberate rewrite: the seal is
not a signature) are in
[design/threat-model.md](design/threat-model.md).

> [!IMPORTANT]
> Every device below is written `$TAPE`. Find the drive by serial with
> `ls -l /dev/tape/by-id/` and set `TAPE=/dev/tape/by-id/scsi-<SERIAL>-nst`
> first — `/dev/nstN` numbering is not stable across reboots on a host with
> more than one SCSI device, and a wrong device reads a different tape.

### If you hold a tenant key: restore directly, no catalog needed

This is the heir path. It needs `mt`, `dd`, `age`, `tar`, `sha256sum`, `head` and
`tail` — the list the tape's own guide gives, plus `gzip`, `xz` or `zstd` for a unit
stored compressed — and the ordinary shell tools any Linux system already has (`bash`,
`awk`, `sed`, `tr`, `cut`, `grep`, `wc`, `mktemp`), which RESTORE.sh uses without
checking for them. Notably, it does not need `tapectl`, and its `tar` need not be the
writer's GNU tar 1.35. RESTORE.sh checks, when a mode starts and before it reads the
tape, only the tools that mode runs: `--info` and `--verify` need `mt`, `dd`,
`sha256sum` and `head`; `--find-envelope`, `--list`, `--where`, `--find` and a
whole-unit `--restore` add `age` and `tar`; `--restore --path` and `--paths-from`
add `tail`, and so does a whole-unit restore that continues an earlier run (checked
when it continues). A tape 2.2.0 wrote needs `age` 1.3 or later (its keys are
post-quantum): RESTORE.sh asks `age --version` before it decrypts anything and
refuses an older age by name, with its version and path. The Heir Kit carries age
1.3.2; the 1.2.1 that Ubuntu 26.04 and Debian 13 install is too old.

1. Read the ID thunk (tape file 0), which says what the tape is and how to
   read the rest. With tapectl installed, `tapectl volume identify --device "$TAPE"`
   prints it; without:
   ```bash
   mt -f "$TAPE" setblk 524288 && mt -f "$TAPE" rewind
   dd if="$TAPE" bs=512k | tr -d '\0' | less
   ```
2. Extract RESTORE.sh from the tape (file position 2):
   ```bash
   mt -f "$TAPE" setblk 524288
   mt -f "$TAPE" rewind && mt -f "$TAPE" fsf 2
   dd if="$TAPE" bs=512k | tr -d '\0' > RESTORE.sh
   chmod +x RESTORE.sh
   ```
3. Use RESTORE.sh for guided recovery. It reads the drive named by
   `TAPE_DEVICE` (and falls back to `/dev/nst0` without it), so always set it:
   ```bash
   export TAPE_DEVICE="$TAPE"
   ./RESTORE.sh --info                                          # tape layout and seal verdict
   ./RESTORE.sh --verify                                        # keyless integrity check
   ./RESTORE.sh --find-envelope --key your.age.key              # find your data
   ./RESTORE.sh --restore --unit UNIT --key your.age.key --to /dest
   ```

   A restore reads one slice at a time, decrypts it (and decompresses it, for a
   compressed unit) into a work directory inside `--to` and feeds its members to
   `tar`, so `/dest` needs about the unit's size free plus about twice the largest
   slice, and must be empty or new for a fresh run. To finish a restore that stopped
   part way, run the command its last lines printed (where it was stopped and printed
   none, the same command with `--overwrite`). A restore of several units into a
   directory that already holds some of them can be refused before anything is touched:
   it then says of each unit whether it is whole, and prints the command for the rest;
   that check hashes the files that are there, so it can take as long as reading them
   ([troubleshooting](troubleshooting.md#restoresh--is-not-empty-and-holds-no-damaged-file-list--holds-units-of-this-restore-in-a-directory-that-is-not-empty--the-damaged-file-list-in-it-is-not-this-units-and-versions)).
   `--work DIR` puts the work directory on another disk. `--all` restores every
   unit; `--list` shows a unit's files from its file table and `--path` restores one,
   reading only the slices that hold it. The script checks space before it reads any
   slice. A slice that is missing or fails a check is left out, never zero filled:
   its files go on `.tapectl-damaged-files.txt`, the run ends `RESTORE INCOMPLETE`, and
   it prints the command that restores them (`--paths-from` that list, `--to` the
   directory it lies in) on another tape of the same unit and version. When no envelope
   on the tape reads, the way by hand is in the tape's recovery guide (File 1), at the
   end of its section "If All Else Fails".
   A unit that continues on another cartridge asks for the next one at a prompt.

   A restore with no `--unit` or `--all` restores a unit only when the envelopes
   your key opened list exactly one. With several it restores nothing and stops
   with `FATAL: multiple units found; specify one with --unit NAME, or --all. Units:`
   and the list (exit 1): run it again with `--unit`, or with `--all`. An operator or
   escrow key opens every tenant's envelope, so `--list`, then `--all` into a
   new directory, is how you take all of it.

   **Bring every key you hold, not just the current one.** `--key` may be
   repeated, and each key is tried on its own for the envelope and for every
   slice. A tape's envelope is sealed with the key that was active when the
   volume was *written*, while its slices were sealed when the data was
   *staged* — so a `key rotate` between those two moments leaves no single key
   that opens both, and the fix is to pass both.

### If you hold the operator or escrow key: rebuild the catalog

There are two sources — the heir kit's catalog bundle, and the tapes themselves
— and the procedure uses both, **in this order**. The order is not a preference:
`db import` replaces the *entire* live database, so importing the bundle after
rebuilding tapes would silently discard everything you just rebuilt.

Run these six steps in sequence on the rebuilt machine. (On a fresh
production host, `tapectl setup --system --escrow-public-key escrow.pub
--through host-values` does step 1 for you and stops before it would make
tenants and locations: [install.md §8b](install.md#8b-from-the-heir-kit).)

**1. Register the original escrow identity.** Make the key file first: the
escrow *secret* (`AGE-SECRET-KEY-PQ-1…`, 77 characters, CAPITALS) typed alone on
one line of `escrow.key`, from the hand-filled box on the kit's cover sheet
(the kit prints only the public half). Derive its public key with an `age-keygen`
of 1.3 or later (the kit carries one) and check it against the sheet:

```bash
age-keygen -y escrow.key > escrow.pub
sha256sum escrow.pub          # the 64 digits must be the sheet's FINGERPRINT
tapectl init --operator mike --escrow-public-key escrow.pub   # the ORIGINAL identity
```

A miscopied character is refused by `age-keygen`, as `invalid checksum`, or as `invalid
character data part` for a B, I, O or 1, which the key's alphabet lacks; digits
that are not the FINGERPRINT mean the secret of another archive. 2.2.0 adopts only
a post-quantum escrow: the X25519 escrow of a kit made before 2.2.0 is refused by
name.

`--operator` is required when you run this as the `tapectl` service user or as
root; the recorded session below gives the same name the original home used.

```text
$ tapectl --home ~/.tapectl-rebuilt init --operator alice --escrow-public-key escrow.pub
tapectl initialized at ~/.tapectl-rebuilt
  operator: alice
  database: ~/.tapectl-rebuilt/tapectl.db
  config:   ~/.tapectl-rebuilt/config.toml
  escrow:   adopted age1pq1yf26mekjentrvjdw7fgs<the rest of the key> (imported — its secret lives on the heir kit, not here)
  tar:      tar (GNU tar) 1.35 (found at /usr/bin/tar)

next steps:
  a tenant, whose data is archived    tapectl tenant add <TENANT>
  the tape drive                      tapectl drive add --name <NAME> --device-tape /dev/tape/by-id/<DRIVE>-nst
  what to archive, a folder of units  tapectl collection add <NAME> <ROOT> --tenant <TENANT>
  or one folder as a unit             tapectl unit init <PATH> --tenant <TENANT>
  where copies are kept               tapectl location add <PLACE>
  a copy, once units are staged       tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <PLACE>
`tapectl status` shows where things stand and the next command at every step.
```

Every escrow check compares against the escrow recipient this catalog has
*registered*. A plain `init` registers a brand-new one, and every tape was
encrypted to the old one. So until the original is registered, every stage set
is an escrow gap: `catalog locate` shows `NO` in its Escrow column, `audit`'s
`escrow_coverage` check reports each one as
`encrypted without the current escrow recipient — the current escrow key cannot recover it`,
`volume write` refuses to re-copy, and nothing can be attested. `audit` also
explains the cause once (`escrow_identity_mismatch`, naming the key). The
equivalent two-step form still works, if you prefer it:

```bash
tapectl init --operator mike --no-escrow      # do NOT let init mint a new escrow identity
tapectl key import --escrow escrow.pub        # the ORIGINAL escrow public key, derived as above
```

**If you already ran a plain `init`:** there is only ever one escrow identity
(ADR-0005) and no command replaces it — neither `key import --escrow` nor
`init --escrow-public-key` will adopt one while a (wrong) one is already
registered. The new home holds nothing yet, so remove it and start again. Do
this *before* restoring or rebuilding anything into it.

**2. Put the private keys back.** The database holds public keys and
fingerprints only; every private half is a file under `~/.tapectl/keys/`
(ADR-0009 — which is what makes the bundle safe to carry). `db import` restores
rows, not secrets, so copy the key files from your copy of the old home into
`~/.tapectl/keys/` now, or pass them explicitly with `--key` at each step
below. Skipping this leaves a catalog that describes data you cannot decrypt
with the tenants' own keys (the escrow secret still opens every tape).

**3. Import the heir kit's database.** `key escrow-kit` bundled the **whole**
`tapectl.db` at generation time (ADR-0009) — every row, every escrow receipt —
as `catalog.db.age`, encrypted to the escrow key. Decrypt it, then import:

```bash
age -d -i escrow.key -o catalog.db catalog.db.age
tapectl db import catalog.db
tapectl db fsck
```

`escrow.key` is the file made in step 1, checked against the sheet's
FINGERPRINT. The same file is the `--key` for `catalog rebuild` and for
`RESTORE.sh`. `age` must be 1.3 or later (the kit's): an older one refuses the
file as `unknown identity type`.

`db import` asks for confirmation first, because it **overwrites the entire
live database** with the file you name. That is what you want here and exactly
why this step precedes the rebuild. It prints `database imported from
catalog.db`.

**4. Rebuild every tape sealed since the kit was made, before anything else.**
Those are the tapes the imported catalog does not list. Until each is rebuilt,
and each volume you retired, erased or quarantined since the kit was made has
been given up again (`tapectl volume retire <label>`; a full `tapectl volume
verify <label>` for one that had been quarantined), run no `snapshot create`,
`stage create`, `collection run`, `unit remove`, `volume retire` or `cartridge erase`. The
kit's catalog counts a tape given up since as a live copy again, so a retire
of another tape of the same units can pass its copy floor wrongly; and a
snapshot made before a newer tape is rebuilt can take a version number that
tape already holds for other content
([keys-and-recovery.md](keys-and-recovery.md#d-restore-the-catalog-from-a-db-backup-copy),
runbook D). `tapectl volume list` shows every volume
the kit's catalog knows, so each cartridge on your shelf whose label is
missing from it needs a rebuild. `audit` cannot find them for you: the
imported catalog has never heard of those tapes. If you are unsure about a
tape, rebuild it anyway: a tape the catalog already knows adds nothing (what a
rebuild does to rows it finds is below the example).

```bash
tapectl catalog rebuild --from-volume \
    --device "$TAPE" \
    --key escrow.key \
    --label L8-0002            # optional wrong-tape guard
```

`--key` takes the escrow secret file from step 3, or an operator key file
from the old home's `keys/` directory. Operator key files are named after
the operator tenant, for example `~/.tapectl/keys/mike-primary.age.key`.
Rebuilding one tape into an empty catalog with the escrow key printed:

```text
rebuilt from volume "L8-0002" (uuid 9c3e2533-2b67-4d1d-ae22-def47129577b), 3 envelopes opened
  on tape: written 2026-11-05 03:42:18 UTC, sealed 2026-11-05 03:42:19 UTC, chip load count at write 1
  inserted: 2 tenants, 4 units, 4 snapshots, 4 stage sets,
            4 slices, 4 writes, 4 positions, 11 file rows, 1 volume
  cartridge "L8-0002" registered from this tape's own identity and bound
  file tables: 4 stage sets got theirs (and the id map) back from the operator envelope, so a copy written from them carries them again
  cross-volume index: this tape names 1 other volume this catalog has no row for. Nothing was added from it (a tape's claim about another tape needs that tape); load each and run `tapectl catalog rebuild --from-volume --key <key>`:
    L8-0001  (uuid 45ae9801-8301-457d-847c-0b70c09177e7; cartridge serial E01010L8_1775794348; LTO-8; sealed 2026-11-05T03:42:07Z)
      family: family/letters v1
      family: photos/2019-italy v1
      family: photos/2020-garden v1
      work: work/invoices-2024 v1
  the slice hashes recorded are the tape's own claim; run `tapectl volume verify L8-0002` to check them
  escrow receipts: 4 stage sets carried theirs on the tape
```

The cross-volume index on the tape names the other tapes this one knew of when it
was written, with what each holds; a tape sealed after it is not on that list, so
the shelf stays the list. A cartridge registered by a rebuild takes the tape's
volume label as its barcode (here L8-0002), as `volume init` gives a new
cartridge one, and its chip serial stays its identity. A cartridge row the
catalog already has keeps its barcode. When another cartridge already wears the
label, the new one keeps its chip serial as a placeholder barcode and the
rebuild prints a `note:` saying so; `tapectl cartridge relabel <chip serial>
<barcode>` gives it its sticker's text, as it changes any sticker.

Run it once per cartridge, in any order. Running it twice, or over a catalog
that is damaged rather than absent, is safe, because of what it does to rows
it finds:

- **It inserts what is missing.** A second run over the same cartridge inserts
  nothing; when it changes nothing at all, it prints
  `no changes — the catalog already knew this volume`.
- **It fills only what was empty.** Run with the registered escrow key, it
  records an escrow receipt on a rebuilt stage set that has none, once it has
  proved it (*Attest*, below). A cartridge row with no chip serial gets the one
  this drive read (`medium serial learned onto cartridge "…"`).
- **It reports a volume row it disagrees with, and leaves it alone.** If the
  catalog already has this volume as something other than `sealed`, or with
  an `observed_condition` other than `ok` (a quarantine a failed verify left),
  the report prints a `warning:` naming it. The tape's units are attached to
  that row, and its status and condition stay as they were.
- **It does not record a version whose content is not the catalog's.** A
  unit's version is a number, and two catalogs can give the same number to
  different content (a home started afresh beside older tapes is the usual
  way). When the catalog already holds the unit's version of that number and
  the tape's list of it differs (a path the catalog's version lacks, or
  another kind, size, link target or sha256; a file count or total size both
  state; an mtime alone is never evidence, and the unit's own dotfile is not
  compared), nothing of that version is recorded from the tape: no stage set,
  no write, no file row. It counts as no copy, the rest of the tape is rebuilt,
  and the run exits 1. A version that cannot be told (a file with no sha256 on
  one side whose mtime also moved, or a side with no file list) is handled the
  same way and judged again at every later rebuild of that tape. Each is
  printed as `conflict:` (`--json` `version_conflicts`) with what differed
  and where the catalog's version is, and marked on the volume: `audit`
  names it (`version_conflict`) on every run, and `volume retire`, `cartridge
  retire`, `cartridge mark-erased` and `volume compact-finish` warn and ask before that volume is given up, since no other
  copy of that content is known. `status` and `report copies` do not show it.
  The tape rebuilt first owns the number. To read the other tape, see
  [troubleshooting](troubleshooting.md#catalog-rebuild-conflict-a-version-on-this-tape-is-not-the-catalogs).
- **It displaces the old volume on a reused cartridge.** When the chip serial
  proves this tape is a cartridge the catalog binds to a *different* volume,
  that volume's bytes are gone from the medium. The rebuild marks it `erased`,
  as `volume init` would, and prints each unit that loses a copy, flagging
  one left with `ZERO copies`. A barcode alone never displaces a live volume
  (see the cartridge identity paragraph below).

**How to tell it worked.** A row reconstructed from tape rather than recorded
at staging is marked `stage_sets.origin = 'rebuilt'` (the default is
`'staged'`) — the receipt was demonstrated, not recorded at staging. What that
means for escrow coverage, and the two ways to resolve it, is the
*Escrow coverage on rebuilt rows* note below.

What comes back, and from where:

| | source |
|---|---|
| volume identity, media, capacity | the ID thunk (tape file 0) |
| units, snapshots, slice map, plaintext hashes | each envelope's `MANIFEST.toml` |
| tenant ownership, escrow receipts, the per-file index | the operator envelope's `catalog.db` (tapes written after 2026-09-11); older tapes give ownership from the tenant envelopes and no receipt. Tapes written by 1.1.0 and later also record each file's kind and a symlink's target; on an older tape every non-directory comes back as a regular file |
| when each version was taken, what its snapshot left out, when and by which tapectl it was staged | the same `catalog.db`, on tapes written by 2.5.0 and later, for a version staged by a catalog that recorded it. Any other comes back "not recorded": `snapshot list` and `report age` say so with the day of the rebuild beside it, and give null under `--json`. A later tape of the same staging that does say fills it in; nothing the catalog already has is changed |
| which cartridge this is, and the volume bound to it | File 0's `[media]` table — the chip serial when `cartridge_identity_source = "mam"`, the barcode you typed when `"operator"` |

**Cartridge identity comes back too, but only as far as the tape can prove it.**
A rebuild registers the cartridge and records the mount, so `cartridge list`,
`cartridge move` and `cartridge retire` work on a recovered tape instead of
reporting "not found". What it will *not* do is guess: a File 0 that names a
barcode rather than a chip serial proves only that somebody typed that label,
so a rebuild refuses to displace a live volume on that evidence — retire the
volume, or `cartridge mark-erased` it, and run the rebuild again. A tape older
than this field (its File 0 has no `[media]` table) binds nothing and says so
in the report, and **re-running the rebuild will never change that**, on any
drive, however well it reads the medium serial: the rebuild trusts only what
File 0 records, and a sealed tape can never gain that table (ADR-0003). Record
the cartridge by hand instead — `cartridge register`, then `volume move` to
place the volume — or accept the volume as unbound and expect `audit`'s
location check to keep saying so.

**Escrow coverage on rebuilt rows.** A tape written after 2026-09-11 carries
each stage set's recipient list, so its rebuilt rows are covered like any
other. An older tape does not, and those rows show **`?`** in
`catalog locate` — *unknown*, not covered: `audit` warns, and `volume write`
still needs `--allow-missing-escrow` to re-copy them. Two ways to resolve it:

- **Attest.** Run the rebuild again with the escrow key itself:
  `catalog rebuild --from-volume --device "$TAPE" --key <escrow secret key>`.
  If that key is the one this catalog has registered, the command decrypts one
  slice *header* per stage set — a few hundred bytes, not the slice — and
  records the coverage it just proved. Rows it cannot open stay `?`.
- **Re-stage** the unit to a new tape, which records a fresh receipt.

Rebuilt units come back as `active`, so `audit` sees them. Expect it to start
reporting the truth immediately — a single cartridge is one copy, and if your
policy asks for two, that is a violation it should be telling you about:

```bash
tapectl audit                       # exit 2 on a one-copy rebuild is correct
tapectl volume verify VOL0001 --device "$TAPE" --full
```

Two things the rebuild deliberately does not do:

- **It does not verify the tape.** The hashes it records are the tape's own
  claim about itself. `volume verify` turns that into a checked claim.
- **It refuses a tenant key**, because a tenant key cannot open the operator
  envelope. That is not a restriction on the tenant: they do not need a catalog
  at all, and the refusal points them at RESTORE.sh above.

A tape written before the on-tape catalog existed carries no `catalog.db`. The
restore path still comes back whole; what you lose is `catalog list`/`catalog
search` and each snapshot's original source path, and the command says so when
it happens.

**5. Rotate before staging anything new.** Any tenant, the operator included,
with an active key whose `.age.key` is not in `keys/` must be rotated
(`tapectl key rotate --tenant <name>`) — and nothing warns you: `stage create`
would encrypt new data to keys whose private halves are gone. If you skipped
step 3 (no kit), rotate the operator even though its key files came back: `init`
gave it fresh rows, and step 2 put different private files under those names.
Rebuilt tenants have no key rows until you rotate or `key import` them. The full
check is [Keys and recovery](keys-and-recovery.md), runbook C, step 9.

**6. Destroy the typed secret,** and the catalog step 3 decrypted, once the
rebuilds are done:

```bash
shred -u escrow.key catalog.db
```

The escrow secret must not stay on a machine, and `catalog.db` is the whole
catalog in the clear. Keep `escrow.pub`, the public half. Runbook C, step 10.

## Multi-Tenant Setup

A tenant is a key domain: each has its own keys, and data staged for one
tenant is readable only with that tenant's keys (or the operator's and escrow
keys). The operator tenant already exists — `init` created it — so add only
the others:

```bash
tapectl tenant add alice --description "Alice's media"
tapectl tenant add bob --description "Bob's documents"

# Each tenant gets independent encryption keys
# Tenant A cannot see Tenant B's data on shared tapes
# Operator can always decrypt everything

# Move every unit of one tenant to another
tapectl tenant reassign alice --to bob
```

```text
$ tapectl tenant list
Name     Status   Operator   Created                Description
alice    active   yes        2026-11-22 01:45 UTC   System operator
family   active              2026-11-22 01:45 UTC   family photos and letters
work     active              2026-11-22 01:45 UTC   business records
```

Units of different tenants share tapes. Each tenant's envelope and slices on
the tape are encrypted to that tenant's keys (plus the operator and escrow
recipients), so nothing about one tenant's content is readable with another
tenant's key.

## Testing with a virtual tape library

[mhvtl](https://github.com/markh794/mhvtl) emulates a tape library and drives
in the kernel, which lets you rehearse every tapectl command — including
`volume write` and a full restore — without real hardware or real cartridges.
The project's own end-to-end tests use it. This section is about running it;
none of it is needed for production.

**Install.** mhvtl is not packaged by most distributions; build it from source:

```bash
sudo apt install lsscsi mt-st sg3-utils mtx
git clone https://github.com/markh794/mhvtl.git && cd mhvtl
make && sudo make install          # userspace daemons + systemd units
```

Register the kernel module with DKMS, or every kernel update silently removes
it (the module is gone, no `/dev/nst*` appears, and gated tests skip quietly):
copy `kernel/` and `include/` to `/usr/src/mhvtl-<ver>/` with a `dkms.conf`,
then `dkms add`, `dkms build` and `dkms install -m mhvtl -v <ver>`.

**After any kernel update**, confirm with `dkms status`. If the virtual drives
are missing, check `lsmod | grep mhvtl`, then `systemctl start mhvtl.target`.
SCSI enumeration can shuffle across module reloads — find the changer with
`lsscsi -g` (look for `mediumx`) rather than assuming a `/dev/sgN`, and load a
cartridge the drive can write (an L6 tape for a TD6 drive:
`mtx -f <changer-sg> load <slot> <dte>`). The repository's
`scripts/mhvtl-device.sh --tape <by-id path> --ensure-media` does that
discovery and loading for you.

**Registering a virtual drive.** Use its by-id path like a real one, and give it
a `capacity_override` so tapectl plans against the small virtual tape rather
than the generation's real capacity:

```bash
tapectl drive add --name lto8 --device-tape /dev/tape/by-id/scsi-XYZZY_A1-nst \
    --generation LTO-8 --capacity-override 2G
```

```text
drive "lto8" added to ~/.tapectl/config.toml (LTO-8, tape=/dev/tape/by-id/scsi-XYZZY_A1-nst, sg=/dev/sg5 (derived from device_tape))
verify it with: tapectl config check
```

The `sg` node is the one the kernel bound to that drive (`lsscsi -g` shows the
pair), so its number is whatever this host's enumeration gave it.

**Keep the virtual tapes off a small root partition.** mhvtl stores tape
images under `/opt/mhvtl` by default, and each grows to the library's
configured `CAPACITY`; a handful of full tapes can fill `/` and break the
machine. To move them to a larger filesystem (here `/data/mhvtl`):

```text
/data/mhvtl                         # actual tape images
/opt/mhvtl -> /data/mhvtl           # symlink (see "why a symlink" below)
/etc/mhvtl/mhvtl.conf               # MHVTL_HOME_PATH=/data/mhvtl
/etc/mhvtl/device.conf              # ' Home directory: /data/mhvtl' (in EVERY library stanza)
```

**Why a symlink is required, not just config.** `MHVTL_HOME_PATH` is a
**compile-time `#define`** in the mhvtl userspace binaries, not a runtime
setting — `strings /usr/bin/vtltape` contains the fully-formed message
`Unable to change directory to /opt/mhvtl`, and `vtltape` accepts no `-H`
override (unlike `mktape`). Each `vtltape` daemon `chdir()`s to that baked-in
path at startup and **exits 255 if it does not exist**, no matter what the
config files say. `vtllibrary` is unaffected (it does not chdir), so the
symptom is: libraries start, every tape daemon fails, no `/dev/nst*` appears.
Editing both config files is still necessary — that is what actually relocates
the media — but the symlink is what lets the daemons start.

**Verifying the relocation really took effect** (a clean `systemctl start` is
not sufficient evidence — the symlink means either path resolves):

```bash
# Load a tape, then confirm the daemon's open files are under the new path:
for p in $(pgrep -f 'vtltape -F'); do sudo ls -l /proc/$p/fd; done | grep mhvtl
# Expect: /data/mhvtl/<PCL>/data.0 — never /opt/mhvtl/...
```

**Reinstall/upgrade risk:** `make install` or a package upgrade may rewrite
`/etc/mhvtl/*.conf` back to `/opt/mhvtl` and could replace the symlink with a
real directory. After any mhvtl reinstall, re-check all three items above —
otherwise tapes silently start filling `/` again with no error until the disk
is full.

Note: loading a tape rewrites its `mam` and `mhvtl_data` files (mount counter,
last-mount timestamp) while `data.0`/`indx.0`/`meta.0` stay byte-identical —
expected, not corruption, when comparing tape trees before and after a mount.

> [!NOTE]
> **For the maintainers' machines.** The answers files of the development VM's
> mhvtl rehearsal and of the production host are in
> [`contrib/hosts/`](../contrib/hosts/) (`vm-desk1-mhvtl.toml`, `home2.toml`),
> and the package carries both as examples. Running the
> gated test suites against mhvtl is described in the repository's
> `CLAUDE.md` ("Testing").
