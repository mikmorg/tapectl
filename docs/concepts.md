# How tapectl thinks

This page is the mental model to have before you run anything. It explains the
nouns tapectl uses (tenant, unit, snapshot, stage set, volume, cartridge,
location, copy, and the rest), why each one exists, and how they fit together.
It also lists the states you will see in `list` and `info` output and says what
is written on a tape. It is not a tutorial: for a first run end to end, see
[the walkthrough](walkthrough.md). For every flag, see
[the command reference](cli/README.md).

> [!NOTE]
> Commands on this page are written `tapectl …`. If you installed the package and ran
> `tapectl setup --system`, tapectl runs as a service user, so the same command is
> `tapectl-op …` (or `sudo -u tapectl -H tapectl …`).

The examples are real output from a session on a virtual tape library (paths shortened to
`~/.tapectl`, `/media` and `/tmp/restore`; the library's one cartridge held one volume,
`L8-0001`, so what a second copy prints is described where it matters, not shown). It used
the operator `alice`, two tenants (`family` and `work`), units under `/media`, and
the locations `home-rack` and `offsite`.

## Contents

1. [The big picture](#the-big-picture)
2. [The three-phase pipeline](#the-three-phase-pipeline)
3. [Who owns what: tenants, units, tags, collections](#who-owns-what-tenants-units-tags-collections)
4. [Versions of content: snapshots, stage sets, slices, receipts](#versions-of-content-snapshots-stage-sets-slices-receipts)
5. [Where it lives: volumes, cartridges, locations](#where-it-lives-volumes-cartridges-locations)
6. [How safe is it: copies and coverage](#how-safe-is-it-copies-and-coverage)
7. [Policy: archive sets and audit](#policy-archive-sets-and-audit)
8. [The states you see in listings](#the-states-you-see-in-listings)
9. [What is on a tape](#what-is-on-a-tape)
10. [Keys, briefly](#keys-briefly)
11. [Glossary](#glossary)

## The big picture

tapectl keeps a SQLite **catalog** (`~/.tapectl/tapectl.db`) that records what
you archived, where every copy is, and how sure it is of each claim. Your data
moves from a directory on disk, through staging, to one or more sealed tapes
(the [pipeline](#the-three-phase-pipeline) below).

Three ideas run through the whole design:

- **Tape is write-once, and a tape describes itself.** tapectl plans a whole tape
  before it writes a byte. A finished (**sealed**) tape is never written again,
  and it carries everything needed to restore it without tapectl or the catalog.
- **The catalog holds claims; the tape is the evidence.** A catalog row saying
  "slice 7 is on L8-0001" is a belief until a tape is loaded and checked. That is
  why listings show when each volume was last verified.
- **Coverage is counted, not assumed.** A unit is safe when enough identical
  copies of its content sit on sealed tapes in enough places. `audit` does the
  counting.

## The three-phase pipeline

Archiving always goes through three commands, and each one can run at a
different time:

```mermaid
flowchart LR
    D[("Source directory")] -->|"1 · snapshot create<br/>walk + file list"| S["Snapshot<br/>(catalog rows only)"]
    S -->|"2 · stage create<br/>tar + cut + encrypt + sha256"| SS["Stage set<br/>slices in the staging directory"]
    SS -->|"3 · volume write<br/>plan, write, seal, confirm"| V["Sealed volume"]
    SS -->|"volume write again<br/>(another tape)"| V2["Second sealed volume"]
    V2 -.->|"each unit at its copy floor"| X["staging space released"]
```

| Phase | Command | What it does | Touches tape? |
|---|---|---|---|
| 1 | [`snapshot create`](cli/snapshot.md#tapectl-snapshot-create) | Walks the unit's directory and records every file's path, size, and mtime in the catalog. Fast, metadata only. | No |
| 2 | [`stage create`](cli/stage.md#tapectl-stage-create) | Checks the source still matches the snapshot, runs GNU tar over the exact file list, checks the stream as it passes, cuts it into slices at member boundaries, compresses each slice if the unit asks, encrypts each with age, and records checksums. | No |
| 3 | [`volume write`](cli/volume.md#tapectl-volume-write) | Builds the complete layout of the tape, checks it fits, writes it, writes the seal marker, then reads the front index and seal marker back to confirm it (every file with `--full-confirm`; otherwise a later `volume verify` does that). | Yes |

From the session (the other three units were snapshotted and staged the same
way before the write, which is the one command that makes a copy):

```text
$ tapectl snapshot create family/letters
snapshot created: family/letters v1 (2 files, 235 B)

$ tapectl stage create family/letters
staged: family/letters (1 slice, 10.0 KiB stream, 10.7 KiB encrypted)

$ tapectl volume write L8-0001 --init --full-confirm --move-to home-rack
...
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

### Why staging exists

tapectl could stream a directory straight to tape. It deliberately does not,
because tape punishes surprises.

- **Plan first, then write.** A tape is written from beginning to end and is
  never appended to. Before the first byte goes out, tapectl needs to know every
  file that will be on the tape, its exact size, and its checksum. Only then can
  it write the plaintext front index (the map of the tape) at the front. Staged,
  encrypted slices are what make those numbers known in advance.
- **The pre-flight capacity gate.** Because every size is known, `volume write`
  adds up the whole layout and refuses before touching the tape if it will not
  fit, or plans it past the fill ceiling to the drive's early warning (next bullet). If the
  write reaches the early warning, it finishes the slice in flight and seals the
  tape short, and the slices it did not write stay staged for the next cartridge. If
  the drive hits the physical end of tape anyway, the write aborts cleanly and leaves
  an unsealed tape. It never salvages a partial tape.
  [`volume plan`](cli/volume.md#tapectl-volume-plan) shows you the same arithmetic. Its
  `estimated tapes` is all the copies' bytes over one tape; two copies never share a
  cartridge, so the two copies below take two:

  ```text
  $ tapectl volume plan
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
  ```

- **A unit may continue on the next cartridge.** The plan fills a tape from the queue
  in order, and it may end inside a unit: when the drive reports its early warning the
  write finishes the slice in flight and seals the tape **short**, and the seal says
  where the tape ended. The slices of that unit not written stay staged and are the
  first thing written on the next cartridge. This holds for every unit, with no
  opt-in (ADR-0012 items 288 and 289). The run of a unit's slices that one tape holds
  is a **range**; the unit's version is not current, and its staged tail is not
  released, until the next cartridge is written. A restore of the unit reads across
  both cartridges, and a restore from one cartridge alone gives the files that tape
  holds whole and lists the rest.

- **Stage once, write many.** A stage set stays on disk after it is written, so
  the same encrypted slices can go to a second and a third tape. The second copy
  is bit-for-bit the same ciphertext as the first. `volume write` picks up
  everything currently staged, so after the first tape is written, the next
  `volume write` to another tape writes the same stage sets again.
  The `Copies` column of [`stage list`](cli/stage.md#tapectl-stage-list) shows how
  many copies each stage set's version has of how many it needs, and
  `stage list --owing` lists only the ones still owed one. A unit whose version
  waits there for a copy it is still owed is **staged**.

- **Release unit by unit.** A write releases the staging of each unit that copy
  brought to its copy floor (the larger of its `min_copies` and the sum of its
  `copies_at` targets); a unit still short keeps its slices for the next copy,
  whatever the units written beside it still owe. With
  `--keep-staging-for-locations` a unit keeps them until every `copies_at`
  target is met too, and `--keep-staging` keeps everything. A unit that spans
  cartridges is released slice by slice.
  [`stage clean`](cli/stage.md#tapectl-stage-clean) makes the same judgment on
  demand, and sweeps stage sets whose staging failed. It does not touch stage
  sets whose units are still short of copies unless you pass `--force`.

## Who owns what: tenants, units, tags, collections

### Tenant

A **tenant** is a key domain: a set of encryption keys, and the data encrypted to
them. It is not a Unix account and has nothing to do with file ownership. Use
one tenant for each "class of data whose keys you might hand to different
people": for example, family photos that your heirs should be able to open
and business records that your accountant should be able to open. A tenant's
key cannot decrypt another tenant's data. That is enforced by the encryption
itself, not by the catalog.

[`tenant add`](cli/tenant.md#tapectl-tenant-add) creates a tenant with a
primary and a backup key:

```text
$ tapectl tenant add family -d "family photos and letters"
tenant "family" created (id=2) with primary and backup keys
```

**The operator tenant.** [`init`](cli/init.md) creates a special tenant named
after you (`--operator alice`). The operator's keys can decrypt everything on
every tape, alongside each tenant's own keys and the permanent escrow recipient
(see [Keys, briefly](#keys-briefly)). You do not archive units into the operator
tenant; it exists so that you, the person running the system, can always read
and rebuild what you wrote.

```text
$ tapectl tenant list
Name     Status   Operator   Created                Description
alice    active   yes        2026-11-22 01:45 UTC   System operator
family   active              2026-11-22 01:45 UTC   family photos and letters
work     active              2026-11-22 01:45 UTC   business records
```

### Unit

A **unit** is a directory archived as one entity. It is the thing you snapshot,
stage, restore, and count copies of. Every unit belongs to exactly one tenant.
A unit cannot sit inside another unit: `unit init` and `snapshot create` both
refuse nested units.

[`unit init`](cli/unit.md#tapectl-unit-init) registers one directory. For a folder
whose every subfolder is to be a unit, make it a [collection](#collection) instead:
`collection sync` registers what is there now and what is added later.

```text
$ tapectl unit init /media/family/letters --tenant family --tag letters
unit "family/letters" initialized (id=1)
```

**How names are made.** Unless you pass `--name`, the unit's name is its
absolute path with the leading `/` removed. A leading `media` or `mnt`
component is also dropped:

| Directory | Unit name |
|---|---|
| `/media/family/letters` | `family/letters` |
| `/mnt/archive/photos` | `archive/photos` |
| `/home/user/data` | `home/user/data` |

**The dotfile.** `unit init` writes `.tapectl-unit.toml` into the directory. Its
`uuid` is the unit's permanent identity. If you move or rename the directory,
[`unit discover`](cli/unit.md#tapectl-unit-discover) (which scans the
`[discovery] watch_roots` you configure) or `collection sync` finds the dotfile
at its new path and reconnects it to the same unit, so the unit's
history carries over. The dotfile can also hold per-unit policy overrides (see
[Policy](#policy-archive-sets-and-audit)). It is archived with the rest of the
unit (`catalog list family/letters` lists `.tapectl-unit.toml` next to
`1998-letter-to-mum.txt`), so a restored unit can register itself again. It is
not counted as content, though: `unit tag`, `unit rename` and an edit to its
`[policy]` rewrite it without making the unit dirty, and a policy change takes
effect at the unit's next real content change. Because the uuid is the
identity, `unit discover` and `collection sync` refuse a directory whose
dotfile carries the same uuid as another directory they find, or as a unit
whose recorded directory still exists. That is a copy (a restored unit, say),
not a move. Remove the copy, or move it outside the watched roots.

A unit's status is `active` (the normal state), `tape_only` (you have declared
that its disk copy may be deleted, see [tape-only units](#tape-only-units)), or
`missing` (`collection sync` found that its directory is gone).

### Tags

**Tags** are free-form labels on a unit (`--tag` on `unit init`, or
[`unit tag`](cli/unit.md#tapectl-unit-tag) later). They are for your own
organizing and filtering (`unit list --tag photos`). They do not affect policy
or what gets written. `unit tag` also copies the unit's tags into its
`.tapectl-unit.toml`, but that file is not counted as content: tagging (or
renaming) an archived unit does not make it dirty and creates no new version.
The catalog holds a unit's current name, tags and policy; the dotfile on tape
records them as they were when the unit was last archived.

### Collection

A **collection** is a source root whose child folders, at a
fixed depth, each become one unit. Use it for "a folder per film" or
"a folder per year" shapes, where calling `unit init` by hand would be tedious.
A collection is a factory and a batch driver over ordinary units. It is not a
place where data is stored.
[`collection add`](cli/collection.md#tapectl-collection-add) names one, and
writes its `[[collections]]` table into `config.toml`:

```bash
tapectl collection add films /media/films --tenant family --archive-set bulk-media
```

`--unit-depth 2` makes the grandchildren the units (a show/season layout), and
`--archive-set` gives every unit it registers that set's policy.
[`collection remove`](cli/collection.md#tapectl-collection-remove) takes the
table out again; the units stay registered, with their versions and copies.

A collection's units are named `<collection name>/<relative path>`, for example
`films/alien-1979`. They are not named with the path rule above.
[`collection sync`](cli/collection.md#tapectl-collection-sync) registers new
folders, reconnects moved or renamed ones by their dotfile uuid, and marks
vanished ones `missing`. It never deletes anything. On a scratch
home, after renaming the folder `alien-1979` to `alien`:

```text
$ tapectl collection sync
collection "films": 0 created; 0 refused · 1 moved, 0 reactivated, 0 missing · 2 pending (2 never archived)
```

The unit kept its name, `films/alien-1979`, and its history. `collection plan`
and `collection run` then batch the pending units onto tapes, filling each
batch in alphabetical order. See [configuration](configuration.md) for every
collection key. A collection of a living source can also name a snapshot hook
(`snapshot_command`, `release_command`, since 1.2.0): `collection run` then reads a
read-only snapshot of the root, and every path the catalog and the tape record is still
the unit's real one (the [operator guide](operator-guide.md#a-snapshot-hook-for-collection-run)).

## Versions of content: snapshots, stage sets, slices, receipts

### Snapshot and Version

A **snapshot** records what a unit's directory contained at a moment: every
file's path, size, and mtime (and sha256, depending on the unit's checksum
mode). Each snapshot has a **version** number within its unit: v1, v2, and so on.

A version names content, not a moment. A new version is minted only when the
content differs from the unit's latest snapshot. Running `snapshot create` on
an unchanged directory creates nothing:

```text
$ tapectl snapshot create films/heat-1995
snapshot created: films/heat-1995 v1 (3 files, 392 B)
$ tapectl snapshot create films/heat-1995
unit "films/heat-1995" is unchanged since v1; no snapshot created
```

So two versions of a unit never hold identical content, and "v2" always means
"something changed". The latest snapshot here is the newest live one: a version
released (`reclaimable`) or purged is never compared, so an unchanged directory
matches the newest version still kept, and releasing or purging a version above
it changes nothing. Content here means each file's path, size and modification
time, and each folder's path: adding or removing a folder, even an empty one,
makes a new version.

Two related words appear in reports:

- **Dirty**: the unit's directory no longer matches its latest snapshot. This is
  routine. The fix is a new snapshot, not an investigation.
- **Pending**: a unit with archival work to do. It is either never archived (no
  snapshot at all) or dirty. `status` and `collection status` count both forms:
  `pending        4 (4 never archived, 0 dirty)`.
- **Staged**: a version whose stage set waits in staging for a copy it is still
  owed. It is not pending: its snapshot exists, so the work left is a write, not a
  walk. It stays staged until it has every copy it is owed (see
  [Why staging exists](#why-staging-exists)).

A snapshot that has been sealed onto a tape is **current**. More than one
version of a unit can be current at once. Archiving v2 does not demote v1, and
v1 keeps counting (and being carried forward by compaction) until you
explicitly mark it reclaimable with
[`snapshot mark-reclaimable`](cli/snapshot.md#tapectl-snapshot-mark-reclaimable).

That release is gated on the version that replaces it. A newer current version
must exist, and it must meet the unit's copy requirement and hold a copy at
every location the unit's policy names (see
[Requirements](#requirements-and-seeing-them)). If it falls short, the command
lists the shortfall and asks on a terminal; `--force` or the global `--yes`
confirms in advance, and a run with no terminal and neither flag refuses.
A version with no newer current version above it is a different case. That
includes the unit's newest current version, even while an older version is
also current. Neither a prompt nor `--yes` accepts it; only an explicit
`--force` releases it.

### Stage set and slices

A **stage set** is one snapshot turned into encrypted, checksummed files in the
staging directory. `stage create` runs GNU tar on the host over tapectl's exact file
list, which writes one pax stream, and tapectl reads that stream as it passes: it
checks every member against the list, records each file's sha256, and cuts the stream
into **slices** of at most `slice_size` (default `1G`). A slice always begins at a
member's start, so it holds whole files; a file larger than `slice_size` gets a run
of slices to itself, and the slices joined in order are the stream, byte for byte. Each
slice is compressed on its own when the unit's `compression` asks for it (off by
default; `gzip`, `xz` or `zstd`), then encrypted with age, as it is cut, to the unit's
tenant, the operator, and the escrow recipient, so only ciphertext is ever written to
the staging directory. A slice is the unit of tape I/O: one slice becomes one file on
tape. A slice's size on tape follows the files in it, and that size is visible without
a key (see "What is plaintext").

tapectl refuses to stage with a tar below the **writer's floor**, GNU tar 1.35 built with
ACL support, and refuses a stream that carries a name where a number belongs or has
lost a file's ACL (`config check` prints which tar it would use). The unit's file
table, one row for each member with its slice, offsets and sha256, is kept in the catalog
and travels in each tenant's envelope, with an **id map**: every user and group id the
stream carries, with the name the writing host gave it. The map always holds the numbers.
The released binary is static and has no NSS modules: it reads names from `/etc/passwd`
and `/etc/group` only (and from an `nscd`, where one runs), so a name that only a
directory service (LDAP, sssd) or systemd's dynamic users would give is recorded empty
unless an `nscd` answers for it. (#564: the local files were measured with that binary on
2026-11-24; the rest follows from its C library.) A restore shows the map and never acts
on it: files come back by number.

For each slice, tapectl records the sha256 of the plain cut and of the encrypted
file. The encrypted hash is later printed in plaintext on the tape (it reveals nothing
about the content), so the tape's integrity can be checked with no key at all.

### Receipt

A **receipt** is the list of recipients a stage set was encrypted to. It is
recorded at staging and carried on the tape
inside the operator envelope. It is how tapectl knows the escrow recipient can
decrypt a copy. `audit` reports escrow coverage as covered, a gap, or unknown,
and `catalog locate` shows it in its Escrow column. A catalog rebuilt from tape
recovers the receipts the tape carried
(`escrow receipts: 4 stage sets carried theirs on the tape`).

Two nearby things are not receipts:

| You see | What it is |
|---|---|
| **Stage reports** in `~/.tapectl/stage-reports/` | A text file per stage set, headed `tapectl stage report`: the unit, tenant, snapshot, and each slice's plaintext and encrypted size and sha256. It is for your records and is private to the machine (mode 0600). |
| **Writes** in `volume info` | One line per stage set written to that volume, with its outcome and time (see [Write sessions](#write-sessions)). |

`volume deposit add --receipt` is unrelated: it records the warehouse provider's
own receipt or object-version identifier for a deposit.

A home created before 2026-09-29 kept its stage reports in `receipts/`. The
first tapectl command run on that home moves the directory to `stage-reports/`.
If both directories already exist, both are kept and new reports go to
`stage-reports/`.

## Where it lives: volumes, cartridges, locations

### Volume and cartridge

A **cartridge** is the physical object: the plastic shell with tape in it. A
**volume** is the logical tape image tapectl writes onto a cartridge, with a
label you choose (`L8-0001`). They are tracked separately because a cartridge
outlives its volumes. You can retire a volume, erase the cartridge in the
drive, and initialize a new volume on the same cartridge. Never degauss
(bulk-erase) an LTO cartridge: that destroys the servo tracks written on it at
the factory, and no drive can use it again.

- **A cartridge is known by its chip serial.** Every LTO cartridge has a memory
  chip (MAM) that reports a serial number. That serial is the cartridge's
  identity for life. The **barcode** is the sticker. When `volume init` (or
  `volume write --init`) meets a cartridge it has never seen, it registers the
  cartridge by its serial and gives it its first barcode: the volume's label, so
  the sticker and the tape say the same thing:

  ```text
  $ tapectl volume write L8-0001 --init --full-confirm --move-to home-rack
  cartridge L8-0001 auto-registered from MAM (chip serial E01010L8_1775794348; barcode L8-0001, the volume's label)
  volume "L8-0001" initialized (id=1); writing it now. If the write does not complete the volume stays initialized, and what to run next is said when it stops.
  medium: LTO-8, 2.0 GB (the cartridge chip's medium density code 0x5e; capacity from the drive's capacity_override)
  ...
  ```

  (The session's virtual drive set a `capacity_override`, a key for virtual
  drives only. A real LTO-8 cartridge reads `12.00 TB` there, its generation's
  capacity.)

  `--barcode` names a different sticker at that first init. The cartridge keeps
  its barcode when a later volume goes on it (after an erase), and
  [`cartridge relabel`](cli/cartridge.md#tapectl-cartridge-relabel) changes a
  sticker afterwards. A cartridge registered by an older tapectl that still wears
  its chip serial as a placeholder barcode takes the label at its next init.
  `catalog rebuild` gives a cartridge it registers the tape's volume label the
  same way, from 1.9.1.
  Every command that takes a cartridge takes its barcode or its chip serial.
  Only when no chip serial can be read does the cartridge you name
  (`volume init --cartridge`) become the identity.

- **Generation is a property of the cartridge, not the drive.** An LTO-6 drive
  can write LTO-6 and LTO-5 media, so the drive's configured generation says
  nothing about the tape in it. `volume init` detects the medium's generation
  from the cartridge itself, refuses if the drive cannot write that medium
  (`--force` never overrides this), and fixes the volume's capacity from it.
  Init prints the result on its last line (the `medium:` line above: the
  generation, the capacity, and whether the chip's density code, the drive's
  density register or a declaration decided it), and `volume list` shows the
  GENERATION and CAPACITY of every volume afterwards.
  Capacity is decided once, at init, and stored on the volume. Cartridge
  capacities are decimal (as printed on the box); data sizes are binary
  (KiB, MiB).

- **Sealed volumes are immutable.** A volume becomes **sealed** when its write
  session finishes and the readback confirm passes. It is then never written
  again: there is no append. A later `volume write` to a sealed label is refused,
  and no flag overrides that. The cost is that a half-full tape stays half-full.
  Batch your writes, and [compact](operator-guide.md#compaction) later to consolidate underused
  tapes. The rule's benefit is that every claim about a sealed tape is a claim
  about an object that can no longer change, which is the simplest thing to hand
  to an heir. See [ADR-0003](adr/0003-sealed-volumes-immutable-no-append.md).

- **Interrupted is not sealed.** A write that stops partway leaves the volume
  **unsealed**: it is not a copy and not self-describing. What comes next
  depends on how it stopped:
  - **Stopped from outside or by an error** (a crash, a power loss, Ctrl-C, a
    drive error, a staged file that cannot be read): the session is
    `interrupted`. [`volume resume`](cli/volume.md#tapectl-volume-resume)
    continues it on the same cartridge, and
    [`volume abort`](cli/volume.md#tapectl-volume-abort) abandons it.
  - **Failed** (the real end of tape, or a staged slice that no longer matches
    its checksum): the session aborts itself. A session aborted before its seal
    is never resumed. The volume stays `initialized`, and `volume write` starts
    a new session on it from the beginning of the tape; after an abort at the
    end of the medium that meets the same end, so the units go on another
    cartridge instead.

### Location

A **location** is where a cartridge physically is: a **shelf** (a rack at home,
a fire safe at a relative's house) or a **warehouse** (cold cloud storage that
receives recorded deposits of sealed volumes rather than cartridges).

```text
$ tapectl location add offsite -d "a fire-safe box at a relative's house"
location "offsite" added (id=1, kind=shelf)
```

A cartridge's place is a location, never a status. A new volume starts where
its cartridge is: at the cartridge's location if it has one (a reused tape, or
a spare you placed with `cartridge move`), and `(not placed)` otherwise. When
you carry a tape somewhere, record it with
[`volume move`](cli/volume.md#tapectl-volume-move) or
[`cartridge move`](cli/cartridge.md#tapectl-cartridge-move). Both do the same
thing from different ends: they move the cartridge and every volume on it
together, in one transaction, so the shelf and the catalog cannot disagree.

```text
$ tapectl volume move L8-0001 --to offsite
volume "L8-0001" moved to "offsite"
  cartridge "L8-0001" moved with it
```

Locations are something only you know. Nothing on the tape records where the
tape is kept, which is why a lost catalog loses locations but not data (see
[what "self-describing" promises](#what-self-describing-does-and-does-not-promise)).

## How safe is it: copies and coverage

### What counts as a copy

A **copy** is one version of a unit, with identical content, on a volume that is
sealed, not quarantined, and not retired. Three consequences follow:

- **Coverage is per version.** v2 on tape is not a copy of v1, however little
  changed. A unit is only as covered as its **least-covered live version**,
  where live means current (not yet marked reclaimable). If v1 is on three tapes
  and v2 on one, the unit has one copy.
- **Only sealed volumes count.** An unsealed tape from an interrupted or
  failed write counts for nothing.
- **Copies are distinct volumes.** Writing the same stage set to two volumes
  gives two copies. The number of locations is the number of distinct places
  those volumes are kept (a recorded warehouse deposit also counts as a copy and
  as a location).

How recently a copy was verified never changes whether it counts. It is shown
next to the copy (the Verified column) and at every destructive prompt, so you
can judge it yourself.

### Requirements, and seeing them

A unit's **minimum copies** comes from its policy (default 2, see
[Policy](#policy-archive-sets-and-audit)). Its archive set can also name
**required locations**. Those are checked by name: every current version needs a
copy at each named location, and copies spread over other places do not stand
in for a missing one. After the first tape in the session, `audit` reported
every unit one copy short:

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

With one copy `report copies` says so (this run had one cartridge, so what a second copy prints is described, not shown: `2 copies, 2 locations` for each unit, with both labels in the brackets):

```text
$ tapectl report copies
  family/letters: 1 copy, 1 location [tapes holding any version: L8-0001]
  photos/2019-italy: 1 copy, 1 location [tapes holding any version: L8-0001]
  photos/2020-garden: 1 copy, 1 location [tapes holding any version: L8-0001]
  work/invoices-2024: 1 copy, 1 location [tapes holding any version: L8-0001]
```

[`catalog locate`](cli/catalog.md#tapectl-catalog-locate) shows each copy of a
unit with its volume, location, escrow coverage, and last verification.
The `MIN COPIES` column in `volume list` looks from the tape's side. It shows
the copy count of the least-covered unit on that tape, counted as of now, and
that count includes this tape while it is still a copy. It is not what losing
the tape would leave: a
`MIN COPIES` of 1 can mean this tape holds a unit's only copy.

### Tape-only units

Marking a unit **tape-only**
([`unit mark-tape-only`](cli/unit.md#tapectl-unit-mark-tape-only)) is how you
say "the tapes are now the only copy, and I may delete the disk copy". Because
that is irreversible in practice, the command is gated:

- A unit that **no tape holds** is refused outright, and no flag overrides
  this: not `--force`, not `--yes` (ADR-0008 Tier 3). That is a unit never
  archived, one snapshotted or staged but never written, one whose every copy
  is on a volume that is retired, erased or quarantined, and one whose only
  copies are of versions given up (`reclaimable` or `purged`). The check reads
  the catalog, so it holds whether or not the unit's directory is still at its
  recorded path. The refusal names the write to make first.
- A unit whose policy cannot be resolved (for example, a malformed dotfile) is
  refused. The gate does not guess at a policy.
- Otherwise the command checks the unit against four facts: its copies against
  its resolved `min_copies`, its number of locations against the
  `[defaults] min_locations` floor (default 2), a copy at each of its named
  required locations, and whether it is **dirty**. These are the floors of a
  tape-only unit, so the copy floors, `min_copies` and the copies at each named
  location, are multiplied by `[compaction] tape_only_safety_multiplier`
  (below). The number of locations is not. A unit that meets all four
  is marked at once. Any shortfall is listed, and on a terminal the command
  asks before marking. `--force` or the global `--yes` confirms in advance; a
  run with no terminal and neither flag refuses, naming each shortfall.

Tape-only units stay in every audit check except `dirty`, since their disk copy
may be gone. A tape-only unit is held to a stricter bar everywhere it is judged
(ADR-0012, 2026-10-07 and 2026-10-12): every copy floor is multiplied by
`[compaction] tape_only_safety_multiplier` (default 2). That is the copy
requirement and the copies each named required location must hold. The number
of distinct locations a unit must span is never multiplied. At 2x and the
defaults, a tape-only unit needs 4 copies in 2 locations, not 4 in 4;
`required_locations = ["offsite"]` asks for two copies at `offsite`.

One rule applies it, so the commands cannot disagree: `audit`'s `copy_count`
and `location_presence`, `unit mark-tape-only` (the unit is about to be
tape-only), `snapshot mark-reclaimable` and `report reclaimable` (for the newer
version), the retire family's below-policy question, the staging a write or `stage clean`
keeps, and `stage list --owing`. A message whose floor the multiplier raised
says so: `has 2 copies, needs 4 (tape-only 2x)`. A unit that is not tape-only is
never multiplied. A shortfall stays a question to confirm, not an absolute
refusal (ADR-0008 Tier 2).

## Policy: archive sets and audit

### Archive sets and resolution order

An **archive set** is a named policy: minimum copies, required locations,
encryption, compression, checksum mode, slice size, verify interval, warehouse
copies, and which file attributes to keep (extended attributes, and with them
the ACLs Linux stores as extended attributes; filesystem flags). Define archive
sets in `config.toml` and load them with
[`archive-set sync`](cli/archive-set.md#tapectl-archive-set-sync), or create
them with [`archive-set create`](cli/archive-set.md#tapectl-archive-set-create).
`sync` writes only the keys each table names, so a value you set with
`archive-set edit` for a key the table leaves out survives the next sync.
Warehouse copies relies on that: an `[[archive_sets]]` table cannot name it
(`warehouse_copies` there is an unknown key, and the config does not load), so
set it with `--warehouse-copies` on `archive-set create` or `archive-set edit`.
A unit joins one with `unit init --archive-set`, or through its collection's
`archive_set`.

```toml
[[archive_sets]]
name = "irreplaceable"
min_copies = 3
required_locations = ["home-rack", "offsite", "bank-box"]
```

Each name in `required_locations` must be a location you have already
registered with [`location add`](cli/location.md#tapectl-location-add). Here
that means registering `bank-box` first: `archive-set sync`, `create` and
`edit` refuse a name that is not a registered location.

The `encrypt` key exists but is never honoured: every slice is encrypted to its
tenant, the operator and the escrow recipient, and `stage create` warns when a
policy says `encrypt = false`.

A policy value resolves through up to three layers, and the first layer that
sets it wins. One exception: a layer that sets `compression` without
`compression_level` also resets the level to that algorithm's default (ADR-0012
item 365, Q18):

```mermaid
flowchart LR
    A["1 · unit dotfile<br/>[policy] in .tapectl-unit.toml"] -->|not set| B["2 · archive set<br/>the unit's archive set"]
    B -->|not set| C["3 · defaults<br/>[defaults] in config.toml"]
```

Not every key exists at every layer. A dotfile's `[policy]` can set only six:
`checksum_mode`, `compression`, `compression_level`, `slice_size`,
`warehouse_copies` and `copies_at`. The copy requirement is the archive set's
`min_copies`, or else `[defaults] min_copies` (default 2). A unit's own copy
targets per location can be set in its dotfile's `[policy.copies_at]`, which
replaces the archive set's map whole, its `required_locations` included
([configuration](configuration.md)).
`[defaults] min_locations` (default 2) is a floor on the number of distinct
locations of a tape-only unit. It has no per-set layer. `unit mark-tape-only` reads
it, and afterwards `audit` (`location_count`), `snapshot mark-reclaimable` and
`report reclaimable` hold the unit to it. A
misspelled key at any layer is an error, not a silent fallback to the next
layer. See [configuration](configuration.md) for every key.

> [!NOTE]
> Configs written before 2026-09-29 spell these two keys
> `min_copies_for_tape_only` and `min_locations_for_tape_only`. A config that
> still uses either old name does not load: since 2.0 the old name is refused as
> an unknown key, like a typo (ADR-0012 item 258(d)), and no message says it was
> renamed. `config check` says `[defaults].min_copies_for_tape_only is not a
> recognised setting`. Rename the lines to `min_copies` and `min_locations`
> (the values carry over unchanged), or delete them.

### Audit is advisory

[`audit`](cli/audit.md) checks every unit against its resolved policy (copy
count, each named required location, verification age, escrow coverage, and
more) and reports **violations** and **warnings**. It never blocks anything and
never changes anything. Its exit code tells a script how bad things are:

| Exit | Meaning |
|---|---|
| 0 | Clean |
| 1 | Warnings only |
| 2 | At least one violation |

`audit --action-plan` adds an ACTION PLAN after the findings: one line per fix,
each naming the units it is for, so a fix that several units share is written
once. The audit after the first tape, with its plan:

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

Once a second copy is written and moved offsite, the violations go and `audit` exits 1 on the
warnings alone (the missing heir kit, and the heir drill nobody has recorded). This run had one
cartridge, so that audit is described, not shown.

The commands that do give things up enforce the same coverage facts
themselves, in tiers. Staleness is shown but never gates. A shortfall is
listed as facts and asked about on a terminal. The global `--yes` (or the
command's own `--force`, where it has one) confirms in advance, and a run with
no terminal and neither flag refuses.

The commands that take a copy out of service (`volume retire`,
`volume compact-finish`, `cartridge retire` and `cartridge mark-erased`) also
have a floor. Removing the last eligible copy of a live version is refused
outright, and no flag reaches it. `unit mark-tape-only` and
`snapshot mark-reclaimable` remove no copy, so their hard stops are different.
`unit mark-tape-only` refuses a unit that no tape holds, whatever the flags,
and one whose every copy is on tapes that a `db import` not yet settled brought
back; once one other tape holds it, a shortfall below the floor is a question that consent
answers. `snapshot mark-reclaimable` releases a version even when the newer
version that replaces it has no eligible copy, and a version with no newer
current version needs an explicit `--force`. See
[Tape-only units](#tape-only-units),
[Snapshot and Version](#snapshot-and-version) and
[ADR-0008](adr/0008-destructive-consent-tiers.md).

## The states you see in listings

The state names below are exactly the values the catalog stores and the
listings print (and the values each `list --status` filter accepts).

### Volume status

```mermaid
stateDiagram-v2
    [*] --> initialized : volume init
    [*] --> sealed : catalog rebuild from the tape
    initialized --> sealed : volume write (confirm readback passes)
    initialized --> initialized : write interrupted, then volume resume or volume abort
    initialized --> retired : volume retire, compact-finish, cartridge retire
    sealed --> retired : volume retire, compact-finish, cartridge retire
    retired --> initialized : volume unretire or cartridge unretire (back to the prior status)
    retired --> sealed : volume unretire or cartridge unretire (back to the prior status)
    initialized --> erased : cartridge mark-erased, or the cartridge is re-initialized
    sealed --> erased : cartridge mark-erased, or the cartridge is re-initialized
    retired --> erased : cartridge mark-erased, or the cartridge is re-initialized
```

The retire and erase commands do not look at a volume's status.
`cartridge retire` retires every volume on the cartridge, and
`cartridge mark-erased`, or binding the cartridge to a new volume, erases every
volume on it. So an `active` volume (below) leaves the same ways a
`sealed` one does. `cartridge unretire` restores only the volumes that were
retired with the cartridge, each to the status it had before.
`volume unretire` takes back a `volume retire` while the cartridge is not yet
erased: the volume returns to the status it had, and a cartridge the retirement
moved to `pending_erase` returns to `in_use`. It refuses a volume retired any other
way, and one whose cartridge was erased or marked erased.

| Status | Meaning |
|---|---|
| `initialized` | `volume init` wrote the ID file. This is the only status `volume write` or `volume resume` accepts. An interrupted write leaves the volume here; the session's own progress is tracked separately. |
| `sealed` | Written, sealed, confirmed. Immutable. The only status that counts as a copy. |
| `retired` | You took it out of service (`volume retire` shows the impact first; `compact-finish` and `cartridge retire` also retire volumes). Not a copy. `volume retire` accepts a volume in any status, and `volume unretire` takes it back until the cartridge is erased. |
| `erased` | Its cartridge was erased (`cartridge mark-erased`) or re-initialized with a new volume. The bytes are gone. |
| `active` | Set only by [`volume import`](cli/volume.md#tapectl-volume-import), for a volume written outside this catalog. |

When you retire the last live volume on a cartridge, the cartridge moves to
`pending_erase` (see below).

### Volume condition

**Condition** is a separate column (`CONDITION` in `volume list`) recording
whether tapectl has seen a reason to distrust the medium. It is independent of
status, so a quarantined volume keeps its status.

```mermaid
stateDiagram-v2
    [*] --> ok
    ok --> quarantined : divergence found at contact
    quarantined --> ok : a clean volume verify --full
```

A volume is **quarantined** when a tape contradicts what the catalog says about
it: the ID file names a different volume, the front index and seal marker
disagree, or a readback or `volume verify` finds a hash mismatch. A quarantined
volume is not a copy and not a write target. A full verify that reads every file
back cleanly returns it to `ok`. A read that fails without proving anything
about the medium (a drive or transport error, an empty drive) leaves the
condition alone. `volume verify` tells the two apart in its exit status: 2 when
it proved the medium bad, 3 when it was inconclusive.

### Cartridge status

```mermaid
stateDiagram-v2
    [*] --> available : cartridge register
    [*] --> in_use : auto-registered by volume init or catalog rebuild
    available --> in_use : a volume is bound to it (volume init, catalog rebuild)
    in_use --> pending_erase : its last live volume is retired
    pending_erase --> available : cartridge mark-erased (after an erase in the drive)
    in_use --> available : cartridge mark-erased, with consent
    pending_erase --> in_use : volume init reuses it
    available --> retired_permanent : cartridge retire
    in_use --> retired_permanent : cartridge retire
    pending_erase --> retired_permanent : cartridge retire
    retired_permanent --> available : cartridge unretire (back to the prior status)
    retired_permanent --> in_use : cartridge unretire (back to the prior status)
    retired_permanent --> pending_erase : cartridge unretire (back to the prior status)
```

| Status | Meaning |
|---|---|
| `available` | Registered and holding no live volume, ready for `volume init`. |
| `in_use` | Holds at least one volume. |
| `pending_erase` | Its volumes have all been retired. It is waiting for you to erase it in the drive (`mt erase`, or a filemark at the start with `mt weof 1`; never a degausser) and run `cartridge mark-erased`. |
| `retired_permanent` | You declared the medium unfit (`cartridge retire`, from any status). It is never written again. `cartridge mark-erased` refuses it. Only `cartridge unretire` brings it back, restoring the prior status when the catalog's event history still has it. |

`cartridge mark-erased` on a cartridge that is not `pending_erase` needs
consent, and it is refused if one of its volumes holds the last copy of a live
version. There is no `offsite` status: where a cartridge is kept is its
[location](#location).

### Snapshot status

```mermaid
stateDiagram-v2
    [*] --> created : snapshot create (content changed)
    [*] --> current : catalog rebuild from the tape
    created --> staged : stage create
    staged --> current : a volume holding it is sealed
    current --> reclaimable : snapshot mark-reclaimable
    created --> reclaimable : snapshot mark-reclaimable
    staged --> reclaimable : snapshot mark-reclaimable
    reclaimable --> purged : snapshot purge
    created --> [*] : snapshot delete
    staged --> [*] : snapshot delete (needs --force while its slices are staged; refused while a write session holds them)
```

| Status | Meaning |
|---|---|
| `created` | File list recorded, nothing staged yet. |
| `staged` | A stage set exists for it. |
| `current` | On at least one sealed volume. Counts as live coverage. Several versions of one unit can be current. |
| `reclaimable` | You released it. Compaction may drop its slices, and it no longer counts toward coverage. |
| `purged` | Released, and the version's file list deleted from the catalog. The row remains as a record, and so do its stagings' file tables, which the tape needs (ADR-0012 item 265), and the unit's paths. |

A newer version never demotes an older one on its own: `reclaimable` is the only
way out of `current`, and only you set it.
[`snapshot mark-reclaimable`](cli/snapshot.md#tapectl-snapshot-mark-reclaimable)
also takes a version that never reached a tape (`created` or `staged`), under
the same gate as a current one (see [Snapshot and Version](#snapshot-and-version)).
It refuses a version that is already `reclaimable`, and a `purged` one: a
purged version stays purged, since its file list is gone and nothing is left
to release (2.5.0; before, the status went back to `reclaimable` and the
version then listed as empty).

[`snapshot delete`](cli/snapshot.md#tapectl-snapshot-delete) removes a snapshot
that has no completed write to any volume, and refuses one that has. It goes by
writes, not status, so a version you released before it ever reached a tape
can be deleted too. While the
snapshot's stage set is still `staged` (its slices are in the staging
directory), the delete also needs `--force`, and it removes those slice files
too.

### Stage set status

```mermaid
stateDiagram-v2
    [*] --> staging : stage create starts
    [*] --> cleaned : catalog rebuild from the tape
    staging --> staged : tar, encryption and checksums complete
    staging --> failed : stage create stopped partway
    staged --> cleaned : a write brings its unit to its copy floor, or stage clean
    failed --> cleaned : stage clean
    cleaned --> staged : volume read-slices or compact-read brings the slices back
```

| Status | Meaning |
|---|---|
| `staging` | `stage create` is running. |
| `staged` | Slices are on disk and eligible for the next `volume write`. It stays `staged` after being written while its unit is still short of its copy floor, so the next copy reuses it; the write that brings the unit to its floor releases it. |
| `failed` | `stage create` stopped partway: it crashed, or refused after it had begun (for example, the source changed since the snapshot, or the staging directory proved too small once the unit had been read). The next tapectl command that opens the catalog marks it `failed`; `stage clean` removes the leftovers. |
| `cleaned` | Slice files deleted from staging. The record and its checksums remain. A stage set rebuilt from tape by `catalog rebuild` also starts here. |

### Write sessions

Behind each `volume write` is one row per stage set in the session (a
**write**), with its own status: `planned` → `in_progress` → `completed`, or
`interrupted` (resumable with `volume resume`) or `aborted` (by `volume abort`,
or by the session itself when a write fails or its readback finds a mismatch).
`volume info` lists a volume's writes under `Writes:`:

```text
$ tapectl volume info L8-0001
...
Writes:
    work/invoices-2024 v1: completed (2026-11-22 01:45 UTC)
    photos/2020-garden v1: completed (2026-11-22 01:45 UTC)
    photos/2019-italy v1: completed (2026-11-22 01:45 UTC)
    family/letters v1: completed (2026-11-22 01:45 UTC)
```

## What is on a tape

A sealed tape is one partition of numbered tape files, in a fixed order, written
in 512 KiB blocks. The session's `L8-0001` had 15 files: two tenants' envelopes,
the operator's, a backup of each, and four slices.

| File | Zone | On tape | What it holds |
|---|---|---|---|
| 0 | ID thunk | plaintext | Label, uuid, format version, where the front index and seal marker are, and a `[media]` block describing the cartridge. What `volume identify` prints. |
| 1 | System guide | plaintext | The heir's manual: how to recover with `mt`, `dd`, `age`, `tar`, `sha256sum` and a few more coreutils it lists. |
| 2 | `RESTORE.sh` | plaintext | A standalone recovery script that reads the front index and restores with the same standard tools. |
| 3 | Front index | plaintext | The map: for every file, its position, type, byte size, and sha256 of its on-tape bytes. No names. |
| 4 … | Tenant envelopes | encrypted to tenant + operator + escrow | One per tenant on the tape: `MANIFEST.toml` (each unit's name, uuid and version, the tar version and command, and each slice's position, sizes and plain and encrypted sha256), `RECOVERY.md`, each unit's file table (where the archived file names are) and id map, and the index of the archive. |
| next 2 | Operator envelope + backup | encrypted to operator + escrow | One `MANIFEST.toml` covering every tenant's units, `RECOVERY.md`, the write plan (`PLAN.toml`), and a `catalog.db` covering this write, file tables and id maps included (used by `catalog rebuild`). The backup is a second copy. |
| next, one per tenant | Tenant envelope backups | as the tenant envelope | A second copy of each tenant envelope, the same bytes, in the same order (since 1.1.0). Read only when the first copy is damaged or will not read. |
| … M−1 | Data slices | encrypted to tenant + operator + escrow | The archived data itself, one slice per file (whole members of a unit's tar stream, compressed if the unit is), each unit's slices together. |
| M | Seal marker | plaintext | "Everything before me is here": file count, seal time, the front index's hash, and a full copy of the front index. |

The envelopes come before the slices on purpose. If a tape is damaged at the end
or cut short, only trailing slices are lost. Everything needed to find and
decrypt what did land survives.

[`volume identify`](cli/volume.md#tapectl-volume-identify) prints File 0; for
`L8-0001` its `[layout]` table read `front_index = 3`, `seal_marker = 14`,
`total_files = 15`.

### What is plaintext

Nothing in plaintext on a tape reveals file names, tenant or unit names,
plaintext content hashes, or key fingerprints. The plaintext files hold only
structure: positions, file types, on-tape sizes, and hashes of ciphertext.
Anyone holding the tape can compute those anyway. All content metadata lives
inside the encrypted envelopes.

One thing is disclosed by design. Sizes are visible, and a slice holds whole files,
so a slice's size on tape follows the files in it: a file alone in its slice, or in a
run of its own, shows its size. With one unit per slice the size of each slice
approximates the size of that unit's content.

### The integrity chain

Checking a tape needs no key. The seal marker holds the hash of the front index,
and the front index holds the hash of every other file:

```text
seal marker ──front_index_sha256──► front index (File 3)
front index ──sha256 of each file──► every other file (0, 1, 2, envelopes, slices)
```

[`volume verify`](cli/volume.md#tapectl-volume-verify) walks this chain. An heir
can do the same with `dd` and `sha256sum` decades from now. A tape without a
seal marker is visibly unsealed.

### What "self-describing" does and does not promise

A sealed volume promises two things and withholds a third:

1. **Data.** Every unit on it can be restored by its tenant, with that tenant's
   key and standard tools (`mt`, `dd`, `age`, `tar`, `sha256sum` and the few more coreutils File 1 lists), with no
   tapectl and no database. This is the heir path.
2. **Catalog.** With the operator or escrow key,
   [`catalog rebuild --from-volume`](cli/catalog.md#tapectl-catalog-rebuild)
   reconstructs what the catalog knew about that write at staging time: volume
   identity, units, snapshots, the slice map and plaintext hashes, tenant
   ownership, and each stage set's recipient list (on tapes written since
   2026-09-11). A unit's name and owner are those of the first tape rebuilt
   that holds it; a later tape that gives another (one written before or after
   a `unit rename` or `tenant reassign`) is reported, never applied.
3. **Never on the tape:** where the cartridge is kept, whether and when it was
   verified, what policy applies to a unit, warehouse deposits, and anything
   else the catalog learned because you did something after the write. Those
   survive a lost database only through [`db backup`](cli/db.md#tapectl-db-backup)
   and the heir kit.

That is why, in the session, `unit list` on a catalog rebuilt from `L8-0001`
showed all four units and their tenants but empty Path and Tags columns.

The full byte format is in
[docs/design/volume-format-v3.md](design/volume-format-v3.md).

## Keys, briefly

Every slice is encrypted with [age](https://age-encryption.org) to several
recipients at once: its tenant's keys, the operator's keys, and the **escrow
recipient**. From 2.2.0 every one of them is post-quantum: age's `mlkem768x25519`,
ML-KEM-768 and X25519 together (ADR-0012 item 336), so reading a tape takes age 1.3
or later, and a file has at most 41 recipients (each adds about 1.5 KiB to its age
header, which tapectl holds to 64 KiB). The escrow recipient is one permanent
identity created by `init` and never rotated. Its secret is printed exactly once, for you to copy onto
paper, and is never stored on the machine. Anyone holding any one of those keys
can decrypt that slice, and nobody else can. The **heir kit**
([`key escrow-kit`](cli/key.md#tapectl-key-escrow-kit)) is the printed cover
sheet plus an encrypted catalog snapshot that, together with the escrow secret,
lets someone recover everything without this machine. Keys, rotation, the heir
kit, and disaster recovery are covered in
[keys and recovery](keys-and-recovery.md).

> [!IMPORTANT]
> The escrow secret is shown once, at `init`. If it is not written down, no
> future tape can fall back on it.

## Glossary

| Term | One line | Section |
|---|---|---|
| Archive set | A named policy (copies, locations, encryption, …) that units can join. | [Policy](#archive-sets-and-resolution-order) |
| Audit | An advisory check of every unit against its policy; exit 0/1/2. | [Audit](#audit-is-advisory) |
| Barcode | The sticker on a cartridge, first its first volume's label; relabelable, not its identity. | [Volume and cartridge](#volume-and-cartridge) |
| Cartridge | The physical tape, known for life by its chip serial. | [Volume and cartridge](#volume-and-cartridge) |
| Catalog | The SQLite database of claims about what is where. | [The big picture](#the-big-picture) |
| Collection | A source root, named by `collection add`, whose child folders each become a unit. | [Collection](#collection) |
| Condition | `ok` or `quarantined`: whether tapectl distrusts a volume's medium. | [Volume condition](#volume-condition) |
| Copy | One version, identical content, on a sealed, unquarantined, unretired volume. | [Copies](#what-counts-as-a-copy) |
| Current | A snapshot sealed onto tape that still counts; several can be current. | [Snapshot and Version](#snapshot-and-version) |
| Dirty | The directory no longer matches its latest snapshot. | [Snapshot and Version](#snapshot-and-version) |
| Escrow recipient | The permanent key in every encryption; its secret is on paper only. | [Keys](#keys-briefly) |
| Front index | File 3 on a tape: the plaintext map of every file. | [What is on a tape](#what-is-on-a-tape) |
| Generation | Which LTO the medium is; detected from the cartridge at `volume init`. | [Volume and cartridge](#volume-and-cartridge) |
| Heir kit | Printed escrow cover sheet plus encrypted catalog, kept off-site. | [Keys](#keys-briefly) |
| Location | Where a cartridge is: a shelf or a warehouse. | [Location](#location) |
| Operator tenant | The tenant `init` creates for you; can decrypt everything. | [Tenant](#tenant) |
| Pending | A unit with work to do: never archived, or dirty. | [Snapshot and Version](#snapshot-and-version) |
| Quarantine | A volume whose tape contradicted the catalog; not a copy until it verifies clean. | [Volume condition](#volume-condition) |
| Receipt | The recipient list a stage set was encrypted to. | [Receipt](#receipt) |
| Reclaimable | A version you released; it stops counting and compaction may drop it. | [Snapshot status](#snapshot-status) |
| Seal marker | The last file on a tape, asserting everything before it is present. | [What is on a tape](#what-is-on-a-tape) |
| Sealed | A volume whose write confirmed; immutable, never appended. | [Volume and cartridge](#volume-and-cartridge) |
| Slice | One encrypted piece of a unit's tar stream, holding whole files; one file on tape. | [Stage set and slices](#stage-set-and-slices) |
| Snapshot | A recorded file list of a unit at one version. | [Snapshot and Version](#snapshot-and-version) |
| Stage report | The text file per stage set in `stage-reports/`: slice sizes and hashes. Not a receipt. | [Receipt](#receipt) |
| Stage set | A snapshot turned into encrypted slices on disk, ready to write. | [Stage set and slices](#stage-set-and-slices) |
| Staged | A version waiting in staging for a copy it is still owed; not pending. | [Snapshot and Version](#snapshot-and-version) |
| Tag | A free-form label on a unit, for filtering. | [Tags](#tags) |
| Tape-only | A unit whose disk copy you may delete; gated on its resolved policy. | [Tape-only units](#tape-only-units) |
| Tenant | A key domain; one tenant's keys cannot read another's data. | [Tenant](#tenant) |
| Unit | A directory archived as one entity, identified by its dotfile uuid. | [Unit](#unit) |
| Unsealed | A volume whose write was interrupted; not a copy. | [Volume and cartridge](#volume-and-cartridge) |
| Version | A snapshot's number within its unit, minted only when content changed. | [Snapshot and Version](#snapshot-and-version) |
| Volume | The logical tape image written onto a cartridge, with your label. | [Volume and cartridge](#volume-and-cartridge) |
| Write | One stage set's row in a write session; `volume info` lists them under `Writes:`. | [Write sessions](#write-sessions) |

## Related pages

- [README](../README.md) and the [documentation index](README.md)
- [Install](install.md) and the [walkthrough](walkthrough.md)
- [Operator guide](operator-guide.md) for day-to-day procedures
- [Configuration](configuration.md) for every config key
- [Keys and recovery](keys-and-recovery.md)
- [Troubleshooting](troubleshooting.md)
- [Command reference](cli/README.md)
