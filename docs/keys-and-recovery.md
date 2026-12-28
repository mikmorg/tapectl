# Keys and recovery

This page covers the keys tapectl makes, who can open what on a tape, the Heir Kit,
and how to get data back when something is lost: a key file, the catalog, the
whole machine, or the person who ran it. Read it once before your first production
write, while nothing is lost yet. Most of what it asks of you has to be done
ahead of time: writing down the escrow secret, making the kit, keeping a
key-bearing copy of the home off the machine.

> [!NOTE]
> Commands are written `tapectl …`. On a host installed from the package and set up
> with `tapectl setup --system` ([Install](install.md)), tapectl runs as the `tapectl`
> service user, so the same command there is `tapectl-op …`. Paths below written
> `<home>` mean the folder that holds the catalog and the keys: `~/.tapectl` for a
> personal install, and on a host with a service user the state folder,
> `/var/lib/tapectl` unless the host names another. On such a host `config.toml` is not
> in that folder but at `/etc/tapectl/config.toml`:
> [Where each part lives, and goes back](#where-each-part-lives-and-goes-back) has
> both layouts.

**Contents**

- [The keys at a glance](#the-keys-at-a-glance)
- [Tenant keys](#tenant-keys)
- [The escrow recipient](#the-escrow-recipient)
- [Who can open what on a tape](#who-can-open-what-on-a-tape)
- [What your backups contain](#what-your-backups-contain)
- [Rings of trust: giving someone access](#rings-of-trust-giving-someone-access)
- [What each loss costs](#what-each-loss-costs)
- [The Heir Kit](#the-heir-kit)
- [Recovery runbooks](#recovery-runbooks)
- [For the heir: no tapectl, no catalog](#for-the-heir-no-tapectl-no-catalog)
- [Related pages](#related-pages)

---

## The keys at a glance

All encryption is [age](https://age-encryption.org), with several recipients per
file. Any single recipient's private key decrypts the file on its own. From 2.2.0
every key tapectl mints, adopts or writes to is post-quantum: age's
`mlkem768x25519` recipient, ML-KEM-768 and X25519 together (ADR-0012 item 336). A
secret is `AGE-SECRET-KEY-PQ-1…` (77 characters) and a public key `age1pq1…` (1,959
characters, never typed by hand). Reading one takes age 1.3 or later; the age 1.2.1
that Ubuntu 26.04 and Debian 13 install refuses such a key file as `unknown identity
type`. tapectl refuses an X25519 key (`AGE-SECRET-KEY-1…`, `age1…` without `pq1`)
wherever one is offered for a write, by name, and points at `age-keygen -pq`. It
still reads the X25519 tapes 2.0 and 2.1 wrote, with `--key` or a key in `keys/`.

A home made by 2.0 or 2.1 holds X25519 keys. 2.2.0 reads such a home but writes
nothing from it: 2.2.0 is a fresh start, with new keys and a new escrow paper
([release notes](releases/2.2.0.md), item 337).

| Key | How many | Where the private half lives | Rotated? |
|---|---|---|---|
| Tenant key pair `<tenant>-primary` / `<tenant>-backup` | two per tenant, both active (one, `<tenant>-primary`, for a tenant that [adopted](#f-keeping-existing-keys-on-a-fresh-home) an existing key) | `<home>/keys/<tenant>-primary.age.key`, `-backup.age.key` (mode 0600) | yes, `key rotate` |
| Operator key pair `<operator>-primary` / `-backup` | two, for the operator tenant `init` creates (one with `init --operator-key`) | `<home>/keys/<operator>-*.age.key` | yes, `key rotate` |
| Escrow recipient `<operator>-escrow` | exactly one for the life of the archive | **nowhere on any machine.** It is on paper, in the Heir Kit | **never** |

The database (`tapectl.db`) holds public keys and fingerprints only. Every private
half is a file under `<home>/keys/`. This is why the catalog is safe to back up and
to escrow, and it is also why a catalog backup on its own brings no keys back.

---

## Tenant keys

A **tenant** is the unit of ownership and of encryption. Every unit belongs to
exactly one tenant. `tenant add` creates two independent key pairs for it:

```text
$ tapectl tenant add family -d "family photos and letters"
tenant "family" created (id=2) with primary and backup keys
```

```text
$ tapectl key list --tenant family
Alias            Type      Active   Escrow   Fingerprint                   Created
family-backup    backup    yes               age1pq1prjqqf4e9vf38vd07...   2026-12-08 08:48 UTC
family-primary   primary   yes               age1pq1h7cr6es33gptyuknq...   2026-12-08 08:48 UTC
```

The names *primary* and *backup* are labels, not a hierarchy. Both pairs are
active, both are recipients of everything the tenant owns, and either one decrypts
it alone. The second pair exists so that losing one file costs nothing.
`init` does the same for the operator tenant, so the operator also has
`<operator>-primary` and `<operator>-backup`.

**Adopting instead of minting.** On a rebuilt machine whose key holders already
hold their secrets, a tenant can keep its existing key:
`tenant add <name> --adopt-key <file>` (and `init --operator-key <file>` for the
operator) registers an existing age identity file as `<name>-primary` and mints
nothing. [Runbook F](#f-keeping-existing-keys-on-a-fresh-home) is the whole
procedure, including the copy-out from the old home.

On disk, the private half of the alias shown in `key list` is
`<home>/keys/<alias>.age.key`, and the public half is `<alias>.age.pub`:

```text
keys/
├── family-backup.age.key    0600   private — this is the key
├── family-backup.age.pub           public
├── family-primary.age.key   0600
├── family-primary.age.pub
├── mike-backup.age.key      0600   the operator's pair
├── mike-primary.age.key     0600
├── mike-escrow.age.pub             escrow: public half ONLY
└── …
```

**Exporting.** [`key export`](cli/key.md#tapectl-key-export) prints the **public**
half only, as one `age1pq1…` line (1,959 characters). Nothing in tapectl prints or
exports a private key.

```bash
tapectl key export family-primary > family-primary.age.pub
```

**More keys.** [`key generate`](cli/key.md#tapectl-key-generate) adds another pair
to a tenant. [`key import`](cli/key.md#tapectl-key-import) adds someone else's
public key as a recipient (see [Rings of trust](#rings-of-trust-giving-someone-access)).
Every *active* key of the tenant is a recipient of what is staged or written from
then on.

**At most 41 recipients per file** (2.2.0, item 336). Each post-quantum recipient
adds about 1.5 KiB to a file's age header, and tapectl holds the header to 64 KiB,
what `catalog rebuild` reads off a slice to attest it. A slice and a tenant envelope
are sealed to the tenant's active keys, the operator's active keys and the escrow,
so with the operator's usual two keys a tenant may have up to 38 active keys. Past
that, `stage create`, `volume write` and `volume resume` refuse before they read a
source or touch the drive, naming `tapectl key list` and `tapectl key rotate --tenant
NAME`, which leaves the tenant a new primary and backup in place of every active key.

**Rotation.** [`key rotate`](cli/key.md#tapectl-key-rotate) deactivates every
active key of a tenant and mints a new pair:

```text
$ tapectl key rotate --tenant family
rotated keys for "family": 2 deactivated, 2 new keys generated
```

The new pair is named `<tenant>-rotated-primary-<N>` / `<tenant>-rotated-backup-<N>`.

A rotation does not re-encrypt what is already staged. A staged set still holding
slices to write keeps the recipients it was staged for, so a later `volume write`
puts it on tape encrypted to the keys just retired. `key rotate` names each such
set (and `--json` lists them as `affected_staged_sets`, each with its `unit`,
`version` and `stage_set_id`); it does not refuse. A `stage create` still running
is named too, as one being staged now: it finishes with the keys it began with, and
says so when it ends, on the terminal and in its stage report. If the rotation was
because a key leaked, re-stage each one that can be, before it is written:

```bash
tapectl stage clean --unit photos --version 3 --force
tapectl stage create photos --version 3
```

It names those two commands only for a version that can be staged again: the unit
is active, its folder is there and its files have the sizes and times the snapshot
recorded (from 2.5.0). For any other its slices may be the only copy, and it says so,
with why. Do not clean that one: write it to tape as it is. The old keys, whose files
stay in `keys/`, still open it.

`tenant reassign` names the same way the staged sets none of the new tenant's
keys opens, with the same JSON key.

The old key files are **not deleted**. Old tapes stay encrypted to the old keys,
and tapectl's own `restore` trial-decrypts with every `.age.key` file in `keys/`
that belongs to the tenant or to the operator, active or deactivated. So after a
rotation, a tenant needs *all* their key files, old and new, to read everything.

Which files are a tenant's is decided by the catalog, not by the file name alone.
Tenant names may contain `-`, so `family-old-primary.age.key` could be tenant
`family`'s key `old-primary` or tenant `family-old`'s key `primary`. A key file
belongs to the tenant whose key row has its alias (the file name without
`.age.key`), so `restore` for `family` does not load `family-old`'s keys. A file
with no key row at all (the case after a [catalog rebuilt from tapes
alone](#c-the-catalog-is-gone-and-you-hold-the-operator-or-escrow-key)) goes by
its `<tenant>-` prefix instead, and is tried for every tenant whose name prefixes
it. A wrong guess costs one failed trial decryption. A withheld key would cost the
data.

Rotation never touches the escrow recipient. It **refuses** when no escrow recipient
is registered:

```text
error: key rotate refuses: no escrow recipient is registered (ADR-0005) — run `tapectl key generate --escrow` (or `key import --escrow`) before rotating any keys
```

> [!NOTE]
> A tape's tenant envelope is sealed when the volume is *written*, and its data
> slices are sealed when the unit is *staged*. If a rotation falls between the two,
> no single key generation opens both. tapectl handles that on its own. By hand,
> pass every key you hold to `RESTORE.sh` (`--key` can be repeated).

---

## The escrow recipient

The **escrow recipient** is one age identity for the whole archive
([ADR-0005](adr/0005-permanent-escrow-recipient.md)). It is a recipient of every
data slice and every envelope tapectl writes, and it is never rotated or replaced.
If every machine and every key file is lost, the escrow secret on paper still
opens every tape.

`init` mints it and prints the secret **once**:

```text
$ tapectl init --operator alice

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
```

> [!WARNING]
> **The escrow secret (`AGE-SECRET-KEY-PQ-1…`, 77 characters) is shown on that screen
> and nowhere else, ever.** tapectl keeps only the public half. Copy it onto paper
> in CAPITALS before you do anything else, then check the copy (the Heir Kit's
> cover sheet has the box and the check). Anyone holding the secret and a
> cartridge can read everything on it, every tenant included. Keep it out of
> password managers, cloud notes and photos. It belongs in a sealed envelope, in
> two places, and nowhere else.

> [!WARNING]
> **The screen is not the only place the secret can stay.** Do not run `init` or
> `tapectl setup` (with or without `--system`) under `script`, `tee` or
> anything else that records the terminal: the secret would be written into that
> file. A terminal multiplexer keeps it in its scrollback: after copying it, clear
> that (`tmux clear-history`, or close the window in `screen`), and close any
> terminal tab or window whose history keeps it.

The public half is kept as `<home>/keys/<operator>-escrow.age.pub` and in the
catalog. `key list --tenant mike` (the operator) lists it as `mike-escrow`, with
Type `escrow` and `ESCROW (ADR-0005)` in the Escrow column.

Rules that follow from "one identity, forever":

- **No command replaces a registered escrow identity.** Both `key generate --escrow`
  and `key import --escrow` refuse while one exists.
- **A rebuilt machine adopts the original.** `init --escrow-public-key escrow.pub`
  registers an existing public key instead of minting a new one; `escrow.pub` is
  derived from the secret on the paper (`age-keygen -y escrow.key > escrow.pub`), and
  its `sha256sum` is the cover sheet's FINGERPRINT. This is the first step of disaster
  recovery ([runbook C](#c-the-catalog-is-gone-and-you-hold-the-operator-or-escrow-key)).
  A plain `init` on a rebuilt machine creates a *different* escrow identity that
  none of your tapes know. Only a post-quantum escrow is adopted: the X25519 escrow of
  a kit made before 2.2.0 is refused by name, and the 2.2.0 fresh start mints a new
  one (item 336 retires the old paper).
- **Staging refuses without one.** `init --no-escrow` exists only for adopting an
  escrow identity afterwards with `key import --escrow`. Until one is registered,
  `stage create` and `key rotate` refuse.
- **If the secret leaks**, the escrow line is compromised for good, for every tape
  already written. ADR-0005 treats swapping in a fresh escrow identity as a
  deliberate, documented act that orphans older tapes from the new line. tapectl
  has no command for it.

---

## Who can open what on a tape

A sealed tape has plaintext navigation at the front, encrypted envelopes, the
encrypted data, and a plaintext seal marker at the end
([volume-format-v3.md §1](design/volume-format-v3.md)). The recipients of each
file:

| Tape file | Encrypted to | Contains |
|---|---|---|
| File 0 ID thunk, File 1 guide, File 2 `RESTORE.sh`, File 3 front index, last-file seal marker | nobody (plaintext) | label, layout, sizes and ciphertext hashes. No names, no content |
| Tenant envelope, one per tenant on the tape | that tenant's active keys **+** operator's active keys **+** escrow (keys active when the volume was written) | `MANIFEST.toml` (units, slice positions, plain and encrypted hashes; from 2.5.0, when each version was taken and what it left out), `RECOVERY.md`, each unit's file table (every file's path, slice and sha256) and id map, and the index of the archive |
| Operator envelope and its backup | operator's active keys **+** escrow | the same for *every* tenant on the tape, plus `PLAN.toml` and `catalog.db` (ownership and escrow receipts, used by `catalog rebuild`) |
| Tenant envelope backup, one per tenant envelope (tapes from 1.1.0) | as the tenant envelope | the same bytes as the tenant envelope it copies; `RESTORE.sh` and `catalog rebuild` read it only when that envelope is damaged or will not read; a tenant envelope unreadable in both copies does not stop a rebuild when the operator envelope's catalog.db names each unit's owner |
| Data slice | owning tenant's active keys **+** operator's active keys **+** escrow (keys active when the unit was staged) | one slice: whole members of a unit's tar stream, compressed first if the unit is |

So:

- a **tenant key** opens that tenant's envelope and slices, and nothing belonging
  to another tenant;
- an **operator key** opens every envelope and every slice, and is the key
  `catalog rebuild` needs;
- the **escrow secret** opens everything the operator key opens, on every tape
  ever written;
- anyone who can load the cartridge can read File 1's section *"What the
  unencrypted parts of this tape reveal"*: the label, the date, how many tenants
  share the tape, and the size and hash of every file. No file names, no unit or
  tenant names, no content.

---

## What your backups contain

| Copy | Catalog | Private keys | `config.toml` |
|---|---|---|---|
| `tapectl db backup X.db` (or a directory, `tapectl db backup DIR`) | yes | **no** | no |
| `tapectl db backup X.db --include-keys` | yes | yes, as a directory `X.keys/` beside it | no |
| The daily backup timer (`tapectl-backup.timer`, see [install.md §7](install.md#7-the-timers-and-the-operator-wrapper)) | yes | no, unless you set `TAPECTL_BACKUP_INCLUDE_KEYS=1` in a drop-in for its service (`sudo systemctl edit tapectl-backup.service`) | no |
| The Heir Kit's `catalog.db.age` | yes, encrypted to escrow | **no** | no |
| A tarball of the whole home ([install.md §9](install.md#9-moving-to-a-new-host)) | yes | yes | yes in a single-folder home; on a host with a service user `config.toml` is in `/etc/tapectl` and is copied beside the tarball |
| `tapectl.db.before-schema-<n>`, beside the catalog ([below](#the-copy-before-a-schema-change)) | yes, as it was before an upgrade changed its schema | no | no |

```text
$ tapectl db backup /tmp/tour/backup
database backed up to /tmp/tour/backup/tapectl-20261122T015152Z.db (520.0 KiB); private keys not included — pass --include-keys to copy them
$ tapectl db backup /tmp/tour/backup/tapectl.db --include-keys
database backed up to /tmp/tour/backup/tapectl.db (520.0 KiB); private keys copied to /tmp/tour/backup/tapectl.keys/ (891 B) — treat that directory as secret
```

Given a directory, `db backup` writes a dated file in it,
`tapectl-YYYYmmddTHHMMSSZ.db`, the name the daily backup timer uses, so the same
command run after every write session keeps every backup. `--keep N` then keeps
only the newest N dated copies in that directory: the copy just written counts
first, each older one beyond N is removed with its `.keys` directory and named
in the text output (`--json` does not list them),
other files are never touched, and nothing is removed when the new copy fails its
integrity check. A copy that cannot be removed is said after the backup's own
report, and the command exits 2: the new backup stands. `--keep` needs a directory. The timer `tapectl setup` writes runs
`db backup DIR --keep 14` (2.5.0; a setup run again replaces the unit an earlier
setup wrote without it, and leaves one you edited):

```text
$ tapectl db backup /tmp/tour/backup --keep 2
database backed up to /tmp/tour/backup/tapectl-20261122T020000Z.db (520.0 KiB); private keys not included — pass --include-keys to copy them
--keep 2: removed 1 older backup (tapectl-20261121T020000Z.db)
```

Given a file name, it writes that file. Either way it never overwrites: a file that is already there is
refused, and nothing is written (1.9.0):

```text
error: db backup refuses: /tmp/tour/backup/tapectl.db exists: name another file (a backup never overwrites one), or a directory, where it gets a dated name
```

With `--include-keys` the key directory is named after the backup file with its
extension replaced by `.keys`: `db backup /media/usb/tapectl.db --include-keys`
also writes `/media/usb/tapectl.keys/`. It holds every file of `keys/`, active and deactivated
keys alike. The directory is created mode 0700 and the private key files keep
mode 0600. The command also logs a warning naming that directory.

`db backup` copies `tapectl.db` and, with `--include-keys`, `keys/`. Nothing else
in the home is copied: not `config.toml`,
not the stage reports in `stage-reports/`. Only a tarball of the home carries
those, and on a host with a service user `config.toml` is not in the home at all:
copy `/etc/tapectl/config.toml` beside the backup.

`db backup` never creates directories, so a mistyped or unmounted path cannot
quietly put a backup, and its keys, on the local disk. It refuses, and writes
nothing, when:

- the destination directory does not exist
  (`db backup refuses: the destination directory /media/usb does not exist — create it, or mount the medium it lives on, and run again (db backup does not create directories)`);
- the backup file already exists (above);
- with `--include-keys`, the backup file's name ends in `.keys`, which is where the
  key directory would go.

`--dry-run` checks the same things and names the key directory it would write.

**Somewhere off this machine there must be a copy that includes the keys.** Either
`db backup --include-keys` or a tarball of the home, on media you treat as being as
secret as the escrow paper. Otherwise the escrow secret is the only way back:
it still opens every tape, through RESTORE.sh or tapectl's own `restore --key`,
but the operator's and every tenant's own key files are gone, and every tenant's
key must be rotated (see the loss table below). Make that copy now, and again
after each `key rotate` or `tenant add`:

```bash
tapectl db backup /media/usb/tapectl.db --include-keys
```

On a host with a service user the copy is written as that user, so it needs a folder of
its own on the medium ([install.md §12](install.md#12-after-an-install--the-five-minute-check)
has the lines).

The daily backup timer does not make it: it leaves the keys out.

### Where each part lives, and goes back

A host that is put back needs three things: the catalog, `keys/` and `config.toml`.
Where each lives, and so where each goes back, depends on the layout
([Configuration](configuration.md#where-the-configuration-lives) has the rule: a
`config.toml` with a `[paths]` table says where the rest is, and one without it has
everything beside it).

| Part | A single-folder home | A host with a service user (`tapectl setup --system`) |
|---|---|---|
| the catalog, `tapectl.db` | `~/.tapectl/tapectl.db` | `/var/lib/tapectl/tapectl.db`: the state folder, `[paths] state` |
| the private keys, `keys/` | `~/.tapectl/keys/` | `/var/lib/tapectl/keys/`, in the state folder with the catalog |
| `config.toml` | `~/.tapectl/config.toml` | `/etc/tapectl/config.toml` |
| owner and mode | yours; the home 0700, the catalog and each `.age.key` 0600 | the state folder and all in it `tapectl`'s, 0700 and 0600; `config.toml` owned by `tapectl`, group `tapectl-ops`, mode 0640 |
| the way back for the catalog | `tapectl db import FILE` | `tapectl-op db import FILE`, with the file where the service user can read it |

- **The catalog and the keys always go back together, into the same folder.**
  `db import` puts the catalog into the state folder and requires that folder to be
  there. On a host whose `[paths] state` is on its own filesystem, mount it first:
  tapectl never creates a state folder, and says "is its filesystem mounted?" when
  it is missing.
- **`config.toml` goes back first.** It says where the state folder is, and it holds
  the drive, the collections and the policy. On a host with a service user check its
  `[paths]` table once it is back: it must name the folder you put the catalog and
  the keys in.
- **`db backup --include-keys` is the same in both layouts**: the catalog, and
  `keys/` beside it. `config.toml` is never part of it.
- **The session logs are not needed** to put a host back. They are in `<home>/logs`
  in a single-folder home and in `/var/log/tapectl` (`[paths] logs`) on a host with a
  service user.

### The copy before a schema change

From 2.6.0 the program keeps its own way back from an upgrade. When a new release
changes the catalog's schema, its first open of the catalog first writes a whole copy
beside it, `<home>/tapectl.db.before-schema-<n>`, where `<n>` is the schema version
the catalog had. It is the same copy `db backup` makes, and the program says on
stderr and in the session log that it made it (`the catalog's schema goes from 2 to 3: it
was copied first, to … (checked)`). If the copy cannot be written, the
command stops before it changes anything. A copy of that name that is less than an
hour old is kept, and its age is said; an older or damaged one is taken again.

It is the way back from that upgrade, and only that: it is on the catalog's own
disk, so it is no backup against losing the disk, and it holds no key. To go back,
install the older release again and import the copy with it
([install.md §10](install.md#10-upgrading-in-place), "Rolling back", has the lines
for a host with a service user; [Quick start](quick-start.md#upgrading) for a
single-user home):

```bash
tapectl db import ~/.tapectl/tapectl.db.before-schema-<n>
tapectl db fsck
```

Whatever the catalog recorded after the copy is lost with the import, as with any
older backup ([runbook D](#d-restore-the-catalog-from-a-db-backup-copy)). Remove the
copy once the new release has proved itself. Each release's notes say whether it
changes the schema.

---

## Rings of trust: giving someone access

A unit belongs to exactly one tenant. The tenant boundary is the only access
boundary on tape. There are no per-unit or per-person grants inside a tenant.
Three rings, from the inside out:

1. **The operator** holds the operator keys and every tenant's keys on the host,
   and can read everything.
2. **A tenant key-holder** can read that tenant's data and nothing else.
3. **The escrow custodian** (an envelope in a safe) can read everything, but
   only by opening the envelope.

To move data between tenants, [`tenant reassign`](cli/tenant.md#tapectl-tenant-reassign)
changes ownership in the catalog and rewrites each moved unit's
`.tapectl-unit.toml` to name the new tenant (the dotfile is not content, so
this does not create a new version). Tapes already written stay encrypted to the
old tenant's keys. Only data staged after the reassignment is encrypted to the
new tenant. The operator and escrow keys still open everything. `tenant reassign`
(and its `--dry-run`) says how many written copies the new tenant's keys cannot
open, and `audit` names each one under the `tenancy` check.

### Handing a tenant its own keys

Giving someone read access to a tenant's data means giving them that tenant's
private keys. tapectl has **no command that exports a private key**, so you copy
the files by hand, as a user who can read the home:

```bash
# 1. which aliases exist: all of them, active or not (older tapes need the old ones)
tapectl key list --tenant family

# 2. copy each alias's .age.key file to the removable medium, mode 0600
#    (a host with a service user shown, with the default state folder; for a
#    personal install the keys are in ~/.tapectl/keys)
mkdir -p /media/usb/family-keys
sudo install -m 0600 -o "$USER" \
    /var/lib/tapectl/keys/family-primary.age.key \
    /var/lib/tapectl/keys/family-backup.age.key \
    /media/usb/family-keys/
```

- Copy by exact alias, as `key list` names them, not with a `family-*` glob,
  which would also pick up the keys of a tenant named `family-old`. tapectl's own
  `restore` goes by alias the same way (see [Tenant keys](#tenant-keys)).
- An alias created by `key import` has only a `.age.pub` in `keys/`. Its private
  half belongs to the person you imported it from.
- A FAT or exFAT stick ignores the 0600 mode. Anyone who finds that stick can
  read the tenant's data from any tape they can get at.
- Also give them the labels of the volumes holding their data
  (`tapectl catalog locate <unit>`). With no catalog, they otherwise have to try
  every tape.

**What they can do with only those files and a tape** (no tapectl, no catalog;
[runbook B](#b-a-tenant-holding-only-their-key-files-and-a-tape)):

- `RESTORE.sh --info` and `--verify` need no key: tape layout, seal verdict, and a
  keyless integrity check of every file.
- `RESTORE.sh --find-envelope --key …` opens their tenant envelope and shows which
  units and versions the tape holds for them.
- `RESTORE.sh --restore --key … --unit … --to …` restores a unit.
- They **cannot** open another tenant's envelope or slices, or the operator
  envelope, so they cannot use `catalog rebuild`. They do not need it.

### Adding a person's own key instead

If the other person makes their own post-quantum key pair (`age-keygen -pq -o
me.key`, age 1.3 or later, and they send you only the public half, `age-keygen -y
me.key > me.pub`), you can add it as an extra recipient. No private key changes
hands. (`key import` refuses an X25519 key, which `age-keygen` without `-pq` makes,
by name.)

```bash
tapectl key import --tenant family --alias sister sister.age.pub
```

```text
key "family-sister" imported
```

Two honest limits:

- It covers **only what is staged and written after the import.** Tapes that
  already exist are not re-encrypted. To cover old data, re-stage it onto new tapes.
- **`key rotate` deactivates it** along with the tenant's own keys ("3 deactivated").
  A plain `key import` of the same public key is then refused, and the refusal
  says how to bring it back:

  ```text
  $ tapectl key rotate --tenant family
  rotated keys for "family": 3 deactivated, 2 new keys generated
  $ tapectl key import --tenant family --alias sister sister.age.pub
  error: key import refuses: this public key is already in the catalog as "family-sister" (tenant "family", deactivated — `key rotate` deactivates the keys it replaces). To make it a recipient of new writes again, re-run with --reactivate.
  ```

  `--reactivate` makes it a recipient of new writes again, under the alias it was
  registered with (`--alias` can be left out):

  ```bash
  tapectl key import --tenant family --reactivate sister.age.pub
  ```

  ```text
  key "family-sister" reactivated: a recipient of new writes for tenant "family" again
  ```

  Reactivate only a key you still trust. If the rotation was because that key
  leaked, have the person make a new pair and import that instead.

`key import` also refuses, by name, a public key that is already active for this
tenant ("nothing to import"), one registered to another tenant (a key belongs to
one tenant), and the escrow identity, which is a recipient of every write already
and is never a tenant key.

---

## What each loss costs

"Lost" means gone. If a key was **stolen** rather than lost, the thief can read
every tape encrypted to it for as long as those tapes exist. Rotating stops
*future* exposure, but only re-staging onto new tapes and destroying the old ones
removes the past.

| What is lost | What still works | What to do |
|---|---|---|
| **One tenant key file** (say `family-primary.age.key`) | Everything. The other pair, the operator keys and the escrow secret are all recipients of the same files | `tapectl key rotate --tenant family` so new data does not depend on a pair with a missing half. Keep the surviving old file: older tapes still need it |
| **All of one tenant's key files** | tapectl's `restore` still reads that tenant's data using the operator keys; `RESTORE.sh` works with the operator key or escrow secret | `key rotate --tenant family`, then give the tenant their new files. They can no longer read old tapes independently; only the operator or escrow can |
| **The whole home** (catalog, keys, config), escrow paper intact | Every tape is still readable with the escrow secret, through `RESTORE.sh --key`, or through `restore raw-volume` + `age` + `tar` once a new home carries the original escrow identity (runbook C, step 3). The catalog comes back from the kit's `catalog.db.age` and `catalog rebuild` | [Runbook C](#c-the-catalog-is-gone-and-you-hold-the-operator-or-escrow-key). tapectl's own `restore unit\|file\|volume` reads the old tapes when given the escrow secret with `--key escrow.key` (1.4.0): the file is used for that one command and never copied into `keys/`, where the escrow secret must never be put. `RESTORE.sh --key` needs no tapectl at all. Rotate every tenant and the operator before staging anything new |
| **The escrow paper** (every copy), home intact | Everything, today: the operator and tenant keys open every tape | Make sure a key-bearing copy of the home exists off the machine, because it is now your only way back. The secret cannot be re-printed (it was never stored), and no command registers a replacement identity. Every future tape still carries the old escrow recipient, which nobody can use |
| **The home and the escrow paper** | Only what survives elsewhere: a `db backup --include-keys` copy or a home tarball restores everything; a tenant holding their own key files can still restore their own data with `RESTORE.sh` | Without any of those, the data on tape cannot be decrypted by anyone. This is the loss the Heir Kit's two failure domains exist to prevent |

---

## The Heir Kit

The Heir Kit ([ADR-0009](adr/0009-heir-kit-contents-and-staleness.md)) is what
survives the machine: a printed cover sheet naming the escrow identity, with a box
where you copy the secret by hand, plus the whole catalog encrypted to the escrow
recipient, and (from 1.5.0) a copy of the tapectl program that made the kit, so an
heir's tool does not depend on the repository surviving.

From 1.4.0 File 1 on every tape says how to open the catalog ("The Heir Kit's catalogue"):
`age -d -i escrow.key -o catalog.db catalog.db.age`, then `sqlite3`. Only the escrow secret
opens it, and it is as of the day the kit was made. From 1.5.0 its "tapectl itself" section
sends the heir to the kit's copy of tapectl first.

```text
$ tapectl key escrow-kit ~/heir-kit
heir kit written to ~/heir-kit
  COVER.txt        the printable cover sheet (print this)
  escrow-kit.html  same content with a QR, for a browser's print dialog
  catalog.db.age   encrypted catalog, 776.5 KiB, covering 1 sealed volume
  RESTORE.sh       this build's restore script, as file 2 of every tape it writes, 306.8 KiB, sha256 57a841d94044… (named on the sheet)
  tapectl-<version>  the program that made this kit (named for the version that ran), <its size>, sha256 <its sha256> (named on the sheet)
  age              age v1.3.2, static, for the heir, 6.7 MiB, sha256 eb7dd1b518f0a307c99cd97782623c5321da049154b04acd2d98d21aa7bc9b2c (named on the sheet)
  age-keygen       age-keygen v1.3.2, static, 3.9 MiB, sha256 0a0009db842259d6717f7eeb30acb6b90d2a2eb924c6acd0a0db0ca1f1537899 (named on the sheet)
  age-LICENSE      age's licence (BSD 3-Clause), which goes with every copy
note: this tapectl is not static; the sheet names the release's static build, https://github.com/mikmorg/tapectl/releases/download/v2.2.0/tapectl-2.2.0-x86_64-linux-musl. To put it in the kit, download it, check it against that release's SHA256SUMS, and run this again with --static-binary FILE

still to do, and only you can do it:
  1. print COVER.txt (or the HTML page)
  2. copy the escrow SECRET (AGE-SECRET-KEY-PQ-1..., shown once by `tapectl init`)
     by hand into the box marked WRITE IT HERE -- the kit prints only the
     public half, and without the secret the sheet opens nothing
  3. seal it in a tamper-evident envelope
  4. store copies in at least TWO independent failure domains
```

The directory is the command's one argument (`--out DIR` was 1.8's spelling). It is created if absent, mode 0700. On a host with a service user the command is `tapectl-op key escrow-kit /var/cache/tapectl/heir-kit --age-dir /usr/lib/tapectl` ([install.md §7](install.md#7-the-timers-and-the-operator-wrapper), "After a session"). Running the command again into the
same directory is the routine refresh: it writes the kit's files over the old ones.

| File | What it is |
|---|---|
| `COVER.txt` | The cover sheet in plain text. It is the part meant to last decades: readable with `cat` long after browsers change. It prints the escrow **identity** whole (the public `age1pq1…`, 1,959 characters, 60 to a line, which decrypts nothing) with its FINGERPRINT, the sha256 that `sha256sum escrow.pub` prints, and a boxed area headed `THE ESCROW SECRET -- WRITE IT HERE`. Its example commands say `/dev/nst0`, and the sheet says that is only an example: `ls -l /dev/tape/by-id/` lists the drives on the machine at hand |
| `escrow-kit.html` | The same words, with the identity also as a QR code (byte mode, version 37, printed 110 mm wide: it holds the key's exact lowercase text). Self-contained; print it from any browser |
| `catalog.db.age` | The **whole** `tapectl.db`, encrypted to the escrow recipient: units, versions, which volume is on which cartridge, and which location it is in. It holds no private keys |
| `RESTORE.sh` | From 2.1.0: the heir's restore script, the same bytes this tapectl writes as File 2 of every tape (mode 0755). The sheet prints its size and sha256 (check it with `sha256sum`). It reads every Layout 3 tape written by this release or an earlier one, so when a tape's own RESTORE.sh does not read that tape, run the kit's in its place, with the same options |
| `tapectl-<version>` | A copy of the tapectl program that made the kit (mode 0755), for Linux on the machine type the cover sheet names. The sheet prints its size and sha256 (check it with `sha256sum`). It is the heir's tool for reading around a damaged slice (`restore unit --key escrow.key`), so that does not depend on the repository surviving. A kit made before 1.5.0 has none. The kit copies whichever binary runs `key escrow-kit`, so run the installed production build. Regenerating a kit after an upgrade removes the older `tapectl-<oldversion>` and says so; it removes only the names a kit writes (`tapectl-X.Y.Z`, `tapectl-X.Y.Z-x86_64-linux-musl`), never the program running nor a `--static-binary`, and names any other file it finds (an own `tapectl-notes` stays). Run on its own folder, the kit's `tapectl-<version>` is used where it lies, not copied onto itself |
| `age`, `age-keygen`, `age-LICENSE` | From 2.2.0: the pinned static age v1.3.2 (linux-amd64) and its licence (BSD 3-Clause). The tapes are sealed to post-quantum keys, which only age 1.3 or later reads, and the age many distributions install (1.2.1 on Ubuntu 26.04 and Debian 13) cannot. The sheet prints each program's size and sha256. The kit takes them from `--age-dir DIR` (the unpacked age release's `age` directory; on a host installed from the package, `/usr/lib/tapectl`, which `tapectl-op` does not have on PATH) or as `command -v` finds them on PATH, and refuses, before it writes anything, any build whose sha256 is not the pinned one. `--without-age` makes the kit without them: the sheet then says it holds no age and names the release tarball by URL and sha256, and an earlier kit's three age files in the folder are removed |
| `tapectl-<version>-x86_64-linux-musl` | From 1.9.1, only with `--static-binary FILE`: the release's static build of the same version (mode 0755). It needs no library from the machine, so it runs on any Linux on x86_64 machines whose CPU has AVX, where the copy above runs only where its C library does. The release builds up to 2.2.0 die on a CPU without AVX, at the first command that opens a catalog (ADR-0012 item 339): prove one with `--home "$(mktemp -d)" init --operator probe --no-escrow` on the machine at hand before you rely on it. The kit refuses a file that is not a static x86_64 program, whose `--version` is not the running tapectl's, or that does not open a catalog on this machine. A later regeneration without `--static-binary` (the routine one) keeps the one already in the folder when it passes the same check, and removes it, saying why, when it does not. The sheet names it first, with its size and sha256 |

**The static binary (1.9.1).** Each release from 1.9.1 carries a static build of
tapectl, `tapectl-<version>-x86_64-linux-musl`, beside a `SHA256SUMS` file. When the
tapectl making the kit is not static and no `--static-binary` is given, the cover
sheet names that asset's URL
(`https://github.com/mikmorg/tapectl/releases/download/v<version>/tapectl-<version>-x86_64-linux-musl`)
and says to check it against that release's `SHA256SUMS`; the kit states a sha256
only for a file it holds. The command then prints one line saying how to put it in
the kit:

```bash
tapectl key escrow-kit ~/heir-kit --static-binary ~/Downloads/tapectl-X.Y.Z-x86_64-linux-musl
```

When the tapectl making the kit is itself static, the sheet says so: its copy is the
static binary, and there is no second program file.

The command stops at the files. The rest of the ceremony is yours:

1. **Print** `COVER.txt` (or the HTML page).
2. **Hand-copy the secret** from your original transcription into the box, in
   CAPITALS, one character per cell. It is 77 characters and begins
   `AGE-SECRET-KEY-PQ-1` (printed in the box; 58 cells remain). After that prefix the
   letters B, I, O and the digit 1 never occur.
3. **Check the pair**, in a folder of your own on the machine's disk, never on the
   kit's medium, with an `age-keygen` of 1.3 or later (the kit's, its folder first on
   PATH, as the sheet's HOW TO CHECK THE PAIR says). Type the secret alone on one line
   of a file and derive its public key; `sha256sum` of that must print the sheet's
   FINGERPRINT. A miscopied character is refused (age 1.3.2) with `invalid character
   data part` when it is a B, I or O (what an 8, 1 or 0 is miscopied as, and never part
   of a secret), and with `invalid checksum` otherwise. Then delete the files:
   ```bash
   age-keygen -y escrow.key > escrow.pub
   sha256sum escrow.pub          # the 64 digits must be the sheet's FINGERPRINT
   shred -u escrow.key
   ```
4. **Seal** the sheet, with `catalog.db.age`, `RESTORE.sh`, `tapectl-<version>`, `age`,
   `age-keygen` and `age-LICENSE` on a USB stick or disc, in a tamper-evident envelope.
5. **Store two copies in independent failure domains**, not two shelves in one
   building. Paper belongs in a UL-350 rated safe, or Class-125 if it shares the
   safe with tape.

**Refresh after every write session.** The secret and the identity never go
stale: the escrow identity is a recipient of every tape, old and new, so the
secret in an old kit opens tapes written after it too. What goes stale is
`catalog.db.age`, which lists only the volumes that existed when the kit was
made. The heir can still recover a later tape with the secret, through
`catalog rebuild --from-volume` or `RESTORE.sh`, but only if they know to look for
it. The cover sheet's CUSTODY section says so:

```text
  * REFRESH after each writing session, and when a tape moves
    to another place. The secret opens EVERY tape ever written
    -- it is a recipient of all of them, old and new. What goes
    stale is catalog.db.age in this envelope, and the places
    listed above: they show only the volumes and places that
    existed when this kit was made (see GENERATED). For a tape
    written later, rebuild the catalog from that tape (tapectl
    catalog rebuild --from-volume) or generate a fresh kit.
    Running `tapectl audit` warns when this kit has fallen
    behind.
```

`key escrow-kit` records when it ran, and `audit` warns (exit 1, never blocking)
while no kit exists:

```text
  [escrow_kit_missing] archive: 1 sealed volume exists but no heir kit has ever been generated — nothing off-site can decrypt it
```

Once a kit exists and volumes have been sealed after it, the warning is
`escrow_kit_stale`: "*N* volumes were sealed after the last heir kit
(*time*, in UTC): the kit's escrow secret still opens them (it is a recipient of every
tape), but the kit's encrypted catalog (catalog.db.age) does not list them —
regenerate the kit, or rebuild the catalog from those tapes with `tapectl catalog
rebuild --from-volume`". Both suggest `tapectl key escrow-kit <dir>`. The same
warning fires when a `volume move` or `cartridge move` happened after the kit: the
cover sheet's list of places and the locations in `catalog.db.age` are then out of
date, so reprint COVER.txt and correct its "Tapes are at" box (#448).

A refresh changes `catalog.db.age` **and the cover sheet that describes it**. The
sheet prints the catalog's size in bytes (under WHAT ELSE IS IN THIS ENVELOPE)
and how many sealed cartridges it knew (under GENERATED), so an old sheet beside
a new catalog states the wrong size and count, and a wrong size can look like
tampering. The identity and the secret do not change. For each envelope:

1. Put the new `catalog.db.age` in (and the new `RESTORE.sh` and `tapectl-<version>`, if
   tapectl was upgraded since the last kit), with the newly printed `COVER.txt` in front.
2. Either copy the secret into the new sheet's box, check the pair again, and
   shred the old sheet; or keep the old hand-filled sheet behind the new one for
   its secret, with its byte count and cartridge count struck out. The new sheet
   says that when its box is empty, the secret is on another piece of paper in
   the same envelope.
3. Re-seal it.

---

## Recovery runbooks

Runbook A is the ordinary case: the catalog is intact and one drive is configured,
so tapectl finds the drive and `--device` is left out
([when it is needed](operator-guide.md#configure)). Runbooks B to F start from a
machine that may have no config and no backend, where a read needs the drive
named, so every `--device` there is written as `"$TAPE"`. Find the drive by serial and set it
first. `/dev/nstN` numbers change between reboots on a host with more than one
drive, and a wrong number reads a different tape.

```bash
ls -l /dev/tape/by-id/                   # the *-nst entry is the no-rewind device
TAPE=/dev/tape/by-id/scsi-<SERIAL>-nst
```

Which runbook to use depends on what you hold, not on how bad the loss is:

```mermaid
flowchart TD
    A{Is the catalog on this machine intact?} -->|yes| RA[A: restore normally]
    A -->|no| B{Is there a db backup copy?}
    B -->|yes| RD[D: import the backup]
    B -->|no| C{Which key do you hold?}
    C -->|operator key or escrow secret| RC[C: rebuild the catalog]
    C -->|only a tenant key| RB[B: RESTORE.sh from the tape]
    RD -->|tapes written after the backup| RC
```

Starting a **fresh** catalog on a rebuilt machine, but keeping the keys people
already hold, is [runbook F](#f-keeping-existing-keys-on-a-fresh-home).

### A. Restore a unit or a file normally

The catalog knows which volume holds what. Find a copy, then restore from it:

```bash
tapectl catalog locate family/letters
tapectl restore unit family/letters --from L8-0002 --to /tmp/restore/unit --dry-run
tapectl restore unit family/letters --from L8-0002 --to /tmp/restore/unit
tapectl restore file family/letters 1998-letter-to-mum.txt --from L8-0002 --to /tmp/restore
```

```text
would restore "family/letters" v1 from L8-0002 (1 slice) to /tmp/restore/unit
restored "family/letters" v1 from L8-0002 (1 slice) to /tmp/restore/unit
restored "1998-letter-to-mum.txt" from "family/letters" on L8-0002 to /tmp/restore
```

To bring back several units from one volume, `restore volume` reads the tape
once, front to back, and puts each unit in its own directory under `--to`
(`/tmp/restore/family/letters` here). Without `--unit` it restores every unit
on the volume:

```bash
tapectl restore volume L8-0002 --to /tmp/restore --unit family/letters --unit family/photos
```

`--version N` picks an older version. The default is the newest one on that
volume (`restore volume` always restores the newest). The unit can also be given as
`--unit family/letters`, and the file as `--file PATH`, the spelling File 1 on every
tape prints. Restoring as a non-root user makes the restored files yours, not
the owners the archive recorded; tapectl prints no line about it. tapectl tries every key file in
`keys/` that belongs to the unit's tenant or to the operator, deactivated ones
included (see [Tenant keys](#tenant-keys) for how a file's owner is decided), so
a rotation in between needs nothing from you. Full reference:
[restore](cli/restore.md).

### B. A tenant holding only their key files and a tape

This is the Heir Path. It needs `mt` (package `mt-st`), `dd`, `head`, `tail`, `tar`,
`sha256sum`, `age`, `bash` and coreutils, and `gzip`, `xz` or `zstd` only for a unit that
was stored compressed (its `MANIFEST.toml` and `--list` name the algorithm). Any tar reads
a tape: GNU tar 1.35's floor binds the host that *writes*, not the heir. It does not need
tapectl. RESTORE.sh checks, when a mode starts and before it reads the tape, only the
tools that mode runs, and stops with `FATAL: missing required tool(s): mt (package mt-st), tail`,
which names every tool it did not find: `--info` and
`--verify` need only `mt`, `dd`, `sha256sum` and `head`; `--find-envelope`, `--list`,
`--where`, `--find` and a whole-unit `--restore` add `age` and `tar`; `--restore --path`,
`--paths-from` and a whole-unit `--restore` that continues an earlier run (checked when it
continues) add `tail`.

**`age` must be 1.3 or later** for a tape 2.2.0 wrote: its files are sealed to
post-quantum keys. On such a tape (File 0 says `requires = ["mlkem768x25519"]`),
every mode that runs `age` asks `age --version` before it reads an envelope or a
slice, and refuses an older one by name, with its version and path (`FATAL: this
tape's files are sealed to post-quantum keys …`). A version it cannot read is a
warning, and the run goes on. The Heir Kit carries age 1.3.2: put the kit's folder
first on PATH. The age 1.2.1 that Ubuntu 26.04 and Debian 13 install is too old; it
refuses a post-quantum key file as `unknown identity type`. A tape of 2.0 or 2.1
(`requires = []`) is read by any age, as before.

A restore reads one slice at a time, checks it against the front index and the manifest,
decrypts it (and decompresses it, for a compressed unit) into a work directory and gives it
to `tar`. A slice that is not on this tape or fails a check is left out, and **nothing is
ever filled in with zeros**: its files are listed in `.tapectl-damaged-files.txt` in the
restored directory, the rest is restored, and the run ends `RESTORE INCOMPLETE`. The one
repair is `--restore --paths-from THAT_LIST --to THE_SAME_DIR` against another tape that
holds the same unit and version, which restores only the listed paths; the run prints that
command (after a run with `--no-file-check` it first says to run the restore again without
that flag and with `--overwrite`). Only the same unit
and version is a copy: another version is never used. Every restored file is checked against
the sha256 recorded for it (`--no-file-check` skips that); that check, never `tar`'s exit
status, decides what was restored. A unit that continues on another cartridge asks for the
next one at a prompt (see step 5). When no envelope reads, in any copy you have, the
slices may still be whole and your key still opens them: the way by hand is "When no
envelope reads" in the tape's recovery guide (File 1), at the end of its section "If All
Else Fails".

1. **Read the tape's identity** (File 0) to confirm you have the right cartridge:
   ```bash
   mt -f "$TAPE" setblk 524288
   mt -f "$TAPE" rewind
   dd if="$TAPE" bs=512k | tr -d '\0' | less
   ```
   With tapectl installed, `tapectl volume identify --device "$TAPE"` prints the
   same text, but only once tapectl has a home. Until then every command except
   `init` stops with an error that names the home it looked at and why that one:
   ```text
   error: tapectl is not initialized at /home/heir/.tapectl: there is no catalog /home/heir/.tapectl/tapectl.db there. The home was chosen because nothing named a home (no --home, TAPECTL_HOME or --config, no ~/.tapectl and no home pointer), so it is ~/.tapectl. To start a new archive there: `tapectl setup` (one drive on your own account, step by step), or `tapectl init` (the catalog and keys alone), which mints a NEW escrow identity with a new secret shown once, that no tape knows. To read tapes of an existing archive, give the home that archive's escrow public key (it is on the Heir Kit's sheet): `tapectl init --operator NAME --escrow-public-key KEY`.
   ```
   Do not answer that with a plain `init`, which mints a new escrow identity that
   none of the tapes know. With the escrow secret in `escrow.key`, derive the
   public key (`age-keygen -y escrow.key > escrow.pub`, age 1.3 or later; its
   `sha256sum` is the cover sheet's FINGERPRINT), and
   `tapectl init --operator <name> --escrow-public-key escrow.pub` adopts the
   original identity ([runbook C](#c-the-catalog-is-gone-and-you-hold-the-operator-or-escrow-key),
   step 3). Without it, `tapectl init --operator <name> --no-escrow` makes a
   home with none, and `tapectl key import --escrow escrow.pub` adopts the
   original once you have it. A second `init` on that home is refused
   (`error: tapectl is already initialized at …`).

   File 0 then tells you how to read the recovery guide (File 1) with a
   `dd … | tr -d '\0' > GUIDE.md` line. Its commands say `/dev/nst0`, and File 0
   says that is an example: use your `"$TAPE"`.

   > [!IMPORTANT]
   > On tapes written before the 2026-09-28 fix, File 0 prints that guide-reading
   > line with `tr -d '\\0'`, two backslashes. Typed that way, it deletes every
   > backslash and every digit `0` from the output (`2026` comes out as `226`) and
   > leaves the padding in. Type `tr -d '\0'`, with one backslash, as every command
   > on this page does. Tapes written since print it correctly.

2. **Get `RESTORE.sh` off the tape** (File 2):
   ```bash
   mt -f "$TAPE" rewind
   mt -f "$TAPE" fsf 2
   dd if="$TAPE" bs=512k | tr -d '\0' > RESTORE.sh
   chmod +x RESTORE.sh
   export TAPE_DEVICE="$TAPE"        # otherwise RESTORE.sh uses its built-in default, /dev/nst0
   ```
   File 1 (`mt fsf 1` instead of `fsf 2`) is the full recovery guide, including
   the by-hand procedure if the script is unusable.

3. **Look before decrypting.** Neither command needs a key:
   ```bash
   ./RESTORE.sh --info       # layout table and seal verdict: SEALED / UNSEALED / DAMAGED (ends disagree)
   ./RESTORE.sh --verify     # hashes every file against the front index; nonzero exit on any FAIL
   ```

4. **Find your envelope** and see which units and versions are yours. Pass every
   key file you hold. `--key` can be repeated, and each key is tried on its own:
   ```bash
   ./RESTORE.sh --find-envelope --key family-primary.age.key --key family-backup.age.key
   ```

5. **Restore**:
   ```bash
   ./RESTORE.sh --restore --key family-primary.age.key --key family-backup.age.key \
       --unit family/letters --to ~/restored
   ```
   Without `--version N` the newest version on the tape is restored. Without
   `--unit` or `--all` the script restores the unit only if the envelopes your key
   opened list exactly one (a unit they list whose file table did not open on this copy
   counts). An escrow or operator key opens every tenant's envelope,
   so look first (`--list`) before you assume the tape held one unit. With several, it
   lists them and stops with `FATAL: multiple units found; specify one with --unit NAME,
   or --all. Units:` (exit 1). Run it again with `--unit`, or with `--all`.
   Each slice is checked against the front index's hash before it is decrypted.

   **Disk space.** `--to` needs the sum of the sizes of the units restored (`--find-envelope`
   and `--list` print each unit's "bytes of stream", which is what the restored files take,
   compressed or not), and the work directory needs about twice the largest slice of the
   unit. The work directory is made INSIDE `--to` (`.tapectl-work.` and some letters; one
   left by a run that was killed outright is removed by the next restore there or with
   that `--work DIR`, with a NOTE; one with no `.pid` it can read is left, with a WARNING
   giving the `rm -rf` for it), or under `$TMPDIR` for the modes that only read; `--work DIR` puts it on another disk. It
   holds the decrypted envelopes too, the unit's file table among them: a unit of millions
   of files has a table of hundreds of MiB. The script measures this before it reads any
   slice and stops with `FATAL: … <dir> has N bytes free and this needs about M. Nothing has
   been read from a slice yet.` if it will not fit (`--no-space-check` skips the check). Do not restore into `/tmp`, which is RAM on many systems.

   **`--to` must be empty or new, for a fresh run.** The script refuses a directory with
   anything in it, except one that holds the damaged-file list an earlier run of the same
   unit and version left. To finish a restore of one unit that stopped part way (a full
   destination, for one), free the space and run the same command again, without
   `--overwrite` (and without `--no-file-check`): it continues from that list, checks every
   file of the unit, on the list or not, and restores each that is missing or differs. If
   the run left no list (a full destination under `--no-file-check`, a Ctrl-C), the script
   says so, and `--overwrite` restores the unit again over what is there.

   With several units in one run, `--overwrite` would restore the finished ones again too,
   so follow the command the script prints: the unit it stopped in and the units after it,
   quoted for the shell, with `--overwrite` only where that unit left no list. A restore of
   several units into a directory that already holds one of them without such a list is
   refused before anything is touched, when an earlier run left a list anywhere in it: the
   script hashes the files that are there (under `--no-file-check` too, and it can take as
   long as reading them), says which units are whole, and prints the commands for those that
   are not. When all are whole, it prints no command: nothing is left to restore. With no
   list anywhere under `--to` the refusal comes at once and checks nothing.

   **Several units, or one file.** `--all` restores every unit of the envelope, and
   `--unit` may repeat; each goes to `--to/UNIT`, in one pass along the tape. `--list --key
   … --unit UNIT` prints a unit's files from the file table in the envelope without
   reading any slice, and `--restore … --unit UNIT --path some/file` restores just that
   file, reading only the slices that hold it. `--path` is written as `--list` prints it,
   escaped: a backslash in a name is typed `\\`, a tab `\t`, a newline `\n`, and a byte that
   is not UTF-8 `\xHH`.

   **A unit across cartridges.** When the next slice is not on the cartridge in the drive,
   RESTORE.sh tells you to eject it, names the cartridge that holds the slice and waits.
   Load it and press ENTER; type `done` and ENTER if you do not have it (the restore goes
   on with what it has and lists the rest with the tapes that hold it), or `quit` to stop.
   For a unit over three or more tapes the prompt can name the very tape you started on, or
   none: load the next tape of the set then, in the order they were written, since any that
   holds the slice is taken. If you do not know which that is, stop and ask the newest tape
   you have: `./RESTORE.sh --where UNIT --key family-primary.age.key` lists what each tape holds.
   A restore may start on any tape of a span and takes the files that tape holds whole; a
   later run into the same `--to`, from another tape of the same unit, adds that tape's
   files and leaves alone those that already pass.

   **Who owns the files.** Files come back by number, as the stream recorded them; as a
   non-root user `tar` makes them yours. The id map in the envelope (`tables/*.ids.tsv`)
   says which name the writing host gave each id; a restore shows it and never acts on it.

   **How old is it, and is it the whole folder?** The envelope's `MANIFEST.toml` says, on a
   tape written by 2.5.0 or later. RESTORE.sh does not print it: open the envelope by hand, as
   File 1 on the tape shows, into a folder `env`. In the unit's block, `snapshot_taken_at` is when the
   version was taken (UTC), `staged_by_tapectl` the tapectl that made its slices, and
   `left_out_files` and `left_out_bytes` what the snapshot did not archive, with one
   `[[units.left_out]]` table for each exclusion pattern. `left_out_files = 0` means that nothing
   was left out. **A line that is not there means the tape does not say**, never that nothing was
   left out: an older tape has none of them, and a version that was snapshotted before 2.5.0 has no
   day and no left-out lines on any tape.

   **Do two tapes hold the same version?** Two copies of one staging have the same
   `sha256_encrypted` lines in that block. Two stagings do not, even of the same files. To
   compare what is in them, open both envelopes and run this on each unit's file table
   (`tables/`, the file named by `file_table`):

   ```bash
   grep -v '^#' env/tables/NAME.tsv | cut -f1,5,6,7,8 | LC_ALL=C sort | sha256sum
   ```

   It takes each entry's kind, size, sha256, path and link target, and leaves out where the
   entry lies on the tape. The same sum is the same content, on a tape of any age.

The same steps work with the operator key or the escrow secret, which open every
tenant's envelope. `--unit` then picks the right one, or `--list` first and
`--restore … --all` takes every unit.

### C. The catalog is gone, and you hold the operator or escrow key

The home is lost or unusable, with no `db backup` copy (if you have one, use
[runbook D](#d-restore-the-catalog-from-a-db-backup-copy)). This rebuilds the
catalog from the Heir Kit and the tapes. [install.md §8](install.md#8-getting-the-catalog-back)
is the same procedure for a host with a service user, where `tapectl setup --system`
makes the home in step 3 below.

**The order matters: home, then keys, then rows.** `db import` replaces the
*whole* live database, so anything rebuilt before it is lost.

1. **Install tapectl** ([install.md](install.md)). If you hold a Heir Kit made by
   1.5.0 or later, its `tapectl-<version>` file is the first place to look: copy the
   kit's folder to the machine's disk as the cover sheet says (say to `~/kit`), check
   the file's sha256 against the sheet and run it by its path,
   `"$KIT/tapectl-<version>"` with `KIT="$HOME/kit"`, wherever a command here says
   `tapectl`; build from source only if it will not run.

2. **Make the key file.** For the escrow secret, type it from the cover sheet
   alone on one line of `escrow.key`, then derive its public key and check it
   (`age-keygen` 1.3 or later, such as the kit's):
   ```bash
   age-keygen -y escrow.key > escrow.pub
   sha256sum escrow.pub          # the 64 digits must be the sheet's FINGERPRINT
   ```
   For the operator key, use the operator's `.age.key` file from wherever it
   survived.

3. **Create the home with the ORIGINAL escrow identity.** Never run a plain
   `init` here. It would mint a new identity that none of your tapes know, and
   no command can undo that (you would have to delete the new home and start
   again). If the home is there and only its catalog is gone, first move its
   `keys/` out and keep it (`catalog rebuild --key` takes the operator's file
   from there): `init` and `setup` refuse a home that holds key files and no
   catalog, whoever they belong to.
   ```bash
   tapectl init --operator alice --escrow-public-key escrow.pub
   ```
   From the recorded session, which rebuilt into a separate `--home ~/.tapectl-rebuilt`
   (on a real rebuild, use your normal home):
   ```text
   tapectl initialized at ~/.tapectl-rebuilt
     operator: alice
     database: ~/.tapectl-rebuilt/tapectl.db
     config:   ~/.tapectl-rebuilt/config.toml
     escrow:   adopted age1pq1yf26mekjentrvjdw7fgs…(the whole key) (imported — its secret lives on the heir kit, not here)
     tar:      tar (GNU tar) 1.35 (found at /usr/bin/tar)

   next steps:
     a tenant, whose data is archived    tapectl tenant add <TENANT>
     …
   ```
   The `next steps:` block that follows is the list for a new archive; on a
   rebuild, the steps below take its place.

   2.2.0 adopts only a post-quantum escrow. A Heir Kit made before 2.2.0 holds
   an X25519 one, which `init` refuses by name; the tapes of that archive are
   read with that kit's own tapectl and RESTORE.sh, or each tape's own
   RESTORE.sh.

   **`config.toml` comes back before this step**, if a copy survived (a home
   tarball, or the host's own backup of it): put it in the new home first
   (make the home directory, mode 0700, and copy the file in as
   `<home>/config.toml`). On a host with a service user it goes back as
   `/etc/tapectl/config.toml` instead (owner `tapectl`, group `tapectl-ops`, mode
   0640), its `[paths]` table says where the home is, and `tapectl setup --system
   --escrow-public-key escrow.pub --through host-values` runs this `init` for you,
   as the service user, at its step 5, and stops before it would make locations
   and tenants that the import brings back
   ([install.md §8b](install.md#8b-from-the-heir-kit)).
   `init` keeps a `config.toml` it finds, never writing the defaults over it,
   and says so on its `config:` line (`kept: the file that was there, not
   replaced`), so its drives, collections, archive sets and defaults are back
   and step 4 is already done. A file that does not load is refused by name
   before anything is made: fix it, or move it aside for a default one. With
   no copy, `init` writes the defaults and step 4 registers the drive.
   `init --operator-key` is not for this runbook when step 6 imports the kit's
   catalog: the import replaces every tenant and key row, so the surviving key
   files go back in step 5 instead. Adopting is for a fresh catalog
   ([runbook F](#f-keeping-existing-keys-on-a-fresh-home)).

   If you hold only the operator key and cannot find the escrow public key, run
   `tapectl init --operator mike --no-escrow` now and
   `tapectl key import --escrow escrow.pub` once you find it (on a host with a
   service user: `tapectl setup --system --no-escrow --through host-values`, then
   `tapectl-op key import --escrow escrow.pub`). Until then escrow
   coverage cannot be confirmed, and `audit` does **not** say so: with no
   identity to compare against, it skips its escrow checks, so a clean `audit`
   tells you nothing about escrow. `catalog locate` shows `-` in its Escrow
   column for every copy, and both `stage create` and `key rotate` (step 9)
   refuse. Their error offers `key generate --escrow` alongside
   `key import --escrow`. Here, only `key import --escrow` with the original
   key is right, because `key generate --escrow` mints a new identity that none
   of your tapes know, the same trap as a plain `init`.

4. **Register the drive** (optional for reading, since every command below takes
   `--device`, but needed before writing again):
   ```bash
   # --device-sg is the drive's SCSI generic node (lsscsi -g); --generation is the DRIVE's
   tapectl drive add --name lto6 --device-tape "$TAPE" --device-sg /dev/sg3 --generation LTO-6
   ```

5. **Put private keys back, if any survived.** If a `db backup --include-keys`
   copy (the `.keys/` directory beside the backup file) or a home tarball
   survived, copy its `*.age.key` files (mode 0600) and the `*.age.pub` files
   beside them into `<home>/keys/`. The kit does not contain them.

6. **Import the kit's catalog, if you have the kit.** This gives back locations,
   cartridges, history and policy, which the tapes alone do not carry:
   ```bash
   age -d -i escrow.key -o catalog.db catalog.db.age
   tapectl db import catalog.db
   tapectl db fsck
   ```
   `db import` asks before it overwrites the live database. `-y` answers for you.
   It checks the file first and keeps the catalog it replaces (here, the one
   step 3 made) beside it as `tapectl-replaced-<UTC stamp>.db`; runbook D says
   what it refuses.

   Step 3's catalog holds no record of the kit's volumes, so it cannot say which
   of them were retired, erased or quarantined since the kit was made: the import
   says so, with the first labels and how many more, before it asks and after it
   is done (from 2.5.0). Every one of them counts as a copy (`tapectl volume list`
   shows them all). Your own record of what left the shelf is what knows;
   say each again with `tapectl volume retire <label>`, once step 7 is done. Until
   you settle the import (step 8) `audit` warns, and a command that gives a copy
   up, or marks a unit tape-only, says so and asks.

   The kit's catalog is as old as the kit. Until step 7 is done for every tape
   written since, and every volume retired, erased or quarantined since has
   been given up again, run no `snapshot create`, `stage create`, `collection
   run`, `unit remove`, `volume retire` or `cartridge erase`: a tape given up since the kit
   counts as a live copy again, a new snapshot can take a version number a
   newer tape already holds, and a unit on such a tape alone looks like one no
   tape holds
   ([runbook D](#d-restore-the-catalog-from-a-db-backup-copy), "An older backup
   forgets").

7. **Rebuild from each tape.** Without the kit, that means every tape. With the
   kit imported, it means every tape sealed after the kit was made, and neither
   `volume list` nor `audit` can name those, because the kit's catalog has no
   row for them. The shelf is the list. `tapectl volume list` shows every volume
   the kit knew (the cover sheet's "Sealed cartridges known at generation time"
   counts the sealed ones), and `tapectl volume identify --device "$TAPE"` prints
   the label of the loaded cartridge. A cartridge whose label is missing from the
   list, or listed but not `sealed`, needs the rebuild (for one listed as
   `initialized`, see runbook D's last bullet). When in doubt, rebuild every
   cartridge: rebuilding a tape the catalog already has is safe. One cartridge
   at a time, in any order, with one exception: a unit's name and owner are
   the first tape's, so a later tape written before or after a `unit rename` or
   `tenant reassign` that disagrees is reported (`disagrees:`, `--json`
   `units_disagreeing`) and the rebuild exits 1, the catalog left as it is
   (done, with warnings: under `--json` it prints its report, with no `error`
   key, as every exit-1 command does; a refused unit's exit 2 is the error
   document).
   A version the catalog already holds under that number with other content
   is not recorded from the later tape either (`conflict:`, `--json`
   `version_conflicts`, exit 1): the tape rebuilt first owns the number, and
   [troubleshooting](troubleshooting.md#catalog-rebuild-conflict-a-version-on-this-tape-is-not-the-catalogs)
   says how to read the other.
   Settle each by hand, by the newer tape. `--label` is a wrong-tape guard:
   ```bash
   tapectl catalog rebuild --from-volume --key escrow.key --device "$TAPE" --label L8-0002
   ```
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
   The cross-volume index names the other tapes this one knew of when it was
   written (here L8-0001, sealed before it), with what each holds; a tape sealed
   later is not on it, so the shelf stays the list.
   Running it twice is safe: the second run finds its own rows, adds nothing, and
   says `no changes — the catalog already knew this volume`.
   A tape with no valid seal marker (an interrupted or aborted write) is recorded as
   an unsealed volume, not a sealed one: it counts as no copy, and the output says so
   ([troubleshooting](troubleshooting.md#catalog-rebuild-no-valid-seal-marker)).
   It mostly inserts what is missing, but it does change rows it finds in three
   cases, and prints a line for each:

   - **It binds the cartridge**, and records the chip serial on a cartridge row
     that lacked one (`medium serial learned onto cartridge "…"`).
   - **It marks a displaced volume `erased`.** If the catalog has a different
     volume open on the same cartridge (the kit knew it under an older label, and
     the cartridge was re-initialised since), that volume's bytes are gone, and
     the rebuild records it as `volume init` would have. The warning names every
     unit on it and how many copies each has left, flagging
     `*** unit "…" now has ZERO copies ***`. When no chip serial proves which
     cartridge this is, and the other volume is still live, the rebuild refuses
     instead and says how to settle it.
   - **With the escrow key, it attests** escrow coverage the catalog lists as
     unknown (see "Escrow coverage" below).

   A tenant key is refused: it cannot open the operator envelope.

8. **Verify each tape and audit**:
   ```bash
   tapectl volume verify L8-0002 --device "$TAPE"
   tapectl audit
   ```
   `volume verify` exits 0 when every file on the tape matched its recorded hash.
   It exits 2 when it proved the medium bad: the volume is quarantined and no
   longer counts as a copy, so its content has to go to another cartridge. It
   exits 3 when it could not decide (no cartridge loaded, the wrong tape, a drive
   or read error): the volume is left as it was, so check the drive and verify
   again.

   After an import (step 6), when every tape written since is rebuilt and every
   volume that is gone is given up again, say that you have looked; `audit` warns
   until you do (`catalog_imported`):
   ```bash
   tapectl db settle-import
   ```

   `audit` reports what is actually true. One rebuilt cartridge is one copy, and
   if your policy asks for two, `audit` exiting 2 is the correct answer.

   **To bring the data itself back,** restore each tape in one pass. This
   reads the tape once, front to back, and restores every unit on it into its
   own directory, `/srv/restore/<unit name>`, rather than rewinding and
   locating once per unit:
   ```bash
   tapectl restore volume L8-0002 --to /srv/restore --device "$TAPE" --dry-run
   tapectl restore volume L8-0002 --to /srv/restore --device "$TAPE"
   ```
   `catalog rebuild` puts each stage set's file table and id map back in the catalog
   from the operator envelope's `catalog.db`, so the restore reads only the slices it
   needs, one at a time, and feeds `tar` whole members. A set whose table the tape
   did not carry is named, and a write of it is refused until it is staged again.
   One unit's failure does not stop the rest; the report names it, and the command
   exits non-zero.
   A unit is its uuid. If the catalog already has a unit of the same name under another
   uuid (one renamed away and a new unit given its old name, or a catalog and a tape of
   different generations), the rebuild refuses that unit of the tape by name: nothing of it
   is recorded and it counts as no copy (#527, item 249). The rest of the tape is rebuilt,
   the report lists it under "refused" with both uuids, and the run exits 2. To record it,
   rename the catalog's unit (`tapectl unit rename <name> <new name>`) and run the same
   `catalog rebuild` again. tapectl's restore reads the private keys
   in `<home>/keys/` (step 5) and any `--key FILE` you give it (1.4.0). With
   only the escrow secret, add it to the restore: `tapectl restore volume
   L8-0002 --to /srv/restore --device "$TAPE" --key escrow.key`. The file is used
   for that command and is never copied into the home or registered. Without
   tapectl, use `RESTORE.sh --key`
   ([runbook B](#b-a-tenant-holding-only-their-key-files-and-a-tape)).

   One exception, after step 6: what `audit` says about the Heir Kit
   (`escrow_kit_missing`, `escrow_kit_stale`) is measured against the kit
   *before* the one you imported. A kit's catalog is copied just before the kit
   records that it was made, so after importing a first kit `audit` reports
   that no kit was ever generated, and a later kit's stale count can include
   tapes it already lists. Make a fresh kit once the rebuild is done
   ([The Heir Kit](#the-heir-kit)); that clears it.

9. **Rotate what needs it, before staging anything new.** Everything staged is
   encrypted to the active keys of its tenant and of the operator, plus the
   escrow recipient. A tenant, the operator included, needs a rotation when one
   of its active keys has no private half anyone holds. `tapectl audit` compares
   each key's row with its file in `<home>/keys/` (from 2.5.0) and names what does
   not agree, as `key_files`:
   ```bash
   tapectl audit
   ```
   A file that is another key than the row's is a violation, and a private half
   this home wrote and no longer has is a warning. It cannot name a missing file
   for a key registered before 2.5.0: the catalog did not record then whether the
   private half was here. `stage create` refuses while a file of the unit's tenant or
   of the operator is another key; with one missing it stages, sealed to that key all
   the same, and a NOTE names it.

   **If step 5 put key files back** and the catalog has keys from before 2.5.0,
   compare each tenant's rows with its files yourself as well, the operator
   included, both ways. Match by exact alias, as in [Tenant keys](#tenant-keys):
   ```bash
   tapectl key list --tenant family
   ls <home>/keys/
   ```

   - **A row with Active `yes` and no `<alias>.age.key` in `<home>/keys/`: that
     tenant needs a rotation.** This is the usual case when the key files came
     from a `db backup --include-keys` copy older than the kit, with a
     `key rotate` in between. The kit's catalog lists the rotated pair as
     active, and the backup never had their private files. Two rows are fine
     without one: the escrow row (its secret lives on the Heir Kit, never in
     `keys/`), and a key you added with `key import`, whose private half
     belongs to the person you imported it from
     ([Adding a person's own key instead](#adding-a-persons-own-key-instead)).
     The rotation deactivates that key as well, so bring it back afterwards
     with `key import --reactivate`.
   - **A `.age.pub` file the list lacks: register it before rotating that
     tenant.** `key rotate` names its new pair `<tenant>-rotated-primary-<N>`,
     where N starts at the count of keys the catalog lists for that tenant and
     skips any number a file in `<home>/keys/` or a catalog alias already uses,
     so such a file never stops a rotation; registering it puts the old
     machine's key back in the catalog's list.
     The alias is the file name without the `<tenant>-` prefix and `.age.pub`:
     ```bash
     tapectl key import --tenant mike --alias rotated-primary-3 <home>/keys/mike-rotated-primary-3.age.pub
     tapectl key import --tenant mike --alias rotated-backup-3 --key-type backup <home>/keys/mike-rotated-backup-3.age.pub
     ```
     An imported key is active until the rotation deactivates it.

   Then rotate each tenant the first check named:
   ```bash
   tapectl key rotate --tenant family
   ```

   **If no private keys came back**, rotate every tenant *and* the operator.
   Otherwise new data is encrypted to keys whose private halves are gone (the
   escrow recipient would be the only way in):
   ```bash
   tapectl key rotate --tenant mike
   tapectl key rotate --tenant family
   ```
   Old tapes are then readable only with the escrow secret: tapectl's
   `restore unit`, `restore file` and `restore volume` take it with
   `--key escrow.key` (step 8), and so does RESTORE.sh
   ([runbook B](#b-a-tenant-holding-only-their-key-files-and-a-tape)).

   **If you skipped step 6** (no kit), rotate the operator even when its key
   files came back. `init` in step 3 gave the operator a new key pair with
   catalog rows, and step 5 copied the old files over those names, so the rows
   now name public keys whose private halves are gone: `audit` reports each as a
   violation (`key_files`). `restore` still reads old tapes with the old files, so
   keep them, but new data would be encrypted to the lost keys. The rotation is what
   answers `audit`: no tape is sealed to that pair, so it asks for it no longer.
   If the old machine ever rotated the operator, register its rotated files
   first, as above:
   ```bash
   tapectl key rotate --tenant mike
   ```

10. **Destroy the typed secret**, and the decrypted catalog of step 6 if it is
    still there:
    ```bash
    shred -u escrow.key
    shred -u catalog.db
    ```
    The escrow secret must not stay on a machine, and `catalog.db` is the whole
    catalog in the clear. Keep `escrow.pub`: it is the public half.

What a catalog rebuilt from tapes alone (step 7 without step 6) **does not have**:

- **Key rows.** Rebuilt tenants have no keys, so nothing can be staged for them
  until you rotate (step 9) or register a surviving key again. `restore` still
  finds key files you put back in step 5: with no row to go by, it tries each
  file for every tenant whose name prefixes it (see [Tenant keys](#tenant-keys)).
  To make ownership exact again, register **every** key of the tenant that has a
  file in `<home>/keys/`, the rotated ones included, from its `.age.pub`
  (`age-keygen -y` on the `.age.key` prints it if the `.age.pub` did not
  survive):
  ```bash
  tapectl key import --tenant family --alias primary <home>/keys/family-primary.age.pub
  tapectl key import --tenant family --alias backup --key-type backup <home>/keys/family-backup.age.pub
  tapectl key import --tenant family --alias rotated-primary-2 <home>/keys/family-rotated-primary-2.age.pub
  tapectl key import --tenant family --alias rotated-backup-2 --key-type backup <home>/keys/family-rotated-backup-2.age.pub
  ```
  Every imported key is active, including ones the old catalog had
  deactivated, so all of them become recipients of everything staged from then
  on. If any should not be (a key rotated out because it leaked, or a
  person's key you no longer want), run `key rotate --tenant family` once they
  are all registered. This is for tenant keys only: the operator's aliases
  already belong to the new pair `init` made, so rotate the operator instead
  (step 9).
- **Source paths and tags.** `unit list` shows them empty. The tape never recorded
  where the data came from on disk.
- **Locations.** Add them with `location add` and place each volume with
  `volume move`.
- **Escrow coverage on tapes that predate the on-tape receipt.** A tape carries
  each stage set's recipient list (as with "escrow receipts: 4 stage sets
  carried theirs" above), so any production tape comes back covered. A tape
  written before receipts existed comes back **unknown**, shown as `?` in
  `catalog locate`. `audit` warns and `volume write` refuses to re-copy it. The
  fix is **attestation**: run the rebuild again with `--key escrow.key`. If that
  is the escrow identity this catalog registered, tapectl decrypts one slice
  header per stage set and records the coverage it proved. A rebuild done with
  the escrow key attests in the same pass, and one done with the operator key
  does not.
- **Proof of integrity.** The hashes recorded are the tape's own claim.
  `volume verify` checks them.

### D. Restore the catalog from a `db backup` copy

The home and its `keys/` survive, but the database is damaged or lost (a command
then says the home's `catalog is missing` and names this way back). Its
`config.toml` is still there, and `db import` leaves it alone. Use the
newest copy (on a host with a service user, the daily timer writes them to
`/var/backups/tapectl/`, or to the folder `TAPECTL_BACKUP_DIR` names in
`/etc/default/tapectl`). `db import` puts the catalog back where it was, in the
home beside `keys/`; after an upgrade that changed the schema, the copy to go back
to is the program's own ([The copy before a schema change](#the-copy-before-a-schema-change)):

```bash
tapectl db import /var/backups/tapectl/tapectl-20260924T030000Z.db
tapectl db fsck
tapectl audit
```

- `db import` runs whatever state the live catalog is in: missing, empty, not a
  database, or failing its integrity check. Nothing needs moving aside first.
  It checks the backup before it replaces anything, and refuses one that fails
  SQLite's integrity check, one that is not a catalog of tapectl's, and one of a
  newer schema version than this tapectl's (import that one with the tapectl
  that wrote it; an older one is migrated by the next command). The catalog it
  replaces is kept beside it as `tapectl-replaced-<UTC stamp>.db`, and the
  output names it; delete it once the imported catalog has proved itself.
  It asks before it replaces anything. `-y` answers for you.
- `db import` refuses while any tapectl command is running against the
  catalog (a write, a verify, a stage, anything in contact with a drive),
  naming the lock it found held and the process holding it, and changes
  nothing: run it again once that command has finished.
- `db import` copies the backup as it is, faults included: it shows what `db fsck`
  would find in it before it asks, and names it again once it is done. It also
  names each key whose file is not in `keys/`, or is another key there (from 2.5.0):
  put the files back as the next bullet says. If `db fsck` reports that the integrity check fails,
  `db fsck --repair` refuses and deletes nothing: import an older backup
  instead.
- If `keys/` was lost too, copy the files from the backup's key directory
  (`tapectl-20260924T030000Z.keys/` beside the file above, present only if keys
  were included) into `<home>/keys/`, keeping the private key files at mode 0600.
  The backup carries the key rows, so `restore` knows whose each file is.
- **An older backup forgets what happened after it, in both directions. Put that
  back before anything else: before any `snapshot create`, `stage create`,
  `collection run`, `unit remove`, `volume retire`, `cartridge retire`, `cartridge erase` or
  `cartridge mark-erased`.** From 2.5.0 the import lists what it brings back (item 2),
  before it asks and after it is done, and the catalog it puts in place says that it was
  imported until you settle it (item 3). What it cannot list is item 1, since no catalog here
  knows a tape written since, and any volume of the backup that the catalog it replaces has no
  record of (a home made anew, or a backup newer than the catalog): it names those apart, as
  volumes it cannot judge.
  1. *Tapes written since the backup are missing from it.* Rebuild each one
     (next bullet). Until that is done the catalog is also behind on version
     numbers: a unit snapshotted and written to tape after the backup has, on
     that tape, a version the imported catalog has never heard of. A `snapshot
     create` of that unit made before the tape is rebuilt gives whatever the
     source holds now the same number, and the later rebuild then counts the
     tape as a copy of a version whose content it does not hold. Rebuilt first,
     the tape's version is known and the next snapshot gets the next number.
     And `unit remove`, which refuses a unit the catalog has a tape of, takes
     one whose only tapes the backup does not know: `audit` can name it for a
     unit whose folder is gone. The rebuild of such a tape puts the unit back,
     without its tags and archive set, which no tape holds.
  2. *What you gave up since the backup is back.* A volume retired, erased or
     quarantined after the backup was taken reads `sealed` and `ok` again and
     counts as a live copy: `report copies` and `audit` count it, and a `volume
     retire` of another tape of the same units passes its copy floor on a copy
     that is gone. Restate each: `tapectl volume retire <label>` for a volume
     retired since, and a full `tapectl volume verify <label>` for a volume
     quarantined since, which quarantines it again if the medium is bad. A
     version given up since (`snapshot mark-reclaimable`) is in service again
     too, and `volume retire` refuses a volume that holds its last copy: mark
     it reclaimable again (`tapectl snapshot mark-reclaimable <unit> --version
     <N>`) before you retire the volumes that held it.
     After the retire, run `tapectl cartridge mark-erased <barcode>` only for
     a cartridge that was erased **and not written again since**:
     `mark-erased` records as erased whatever volume the catalog has on that
     cartridge, so on a cartridge that carries a newer tape it would declare
     that tape gone. Such a cartridge needs neither command for its old
     volume: the rebuild of the newer tape (item 1) finds the old volume on
     the same cartridge and records it as erased, and says so (`cartridge
     <barcode> previously held volume "<label>"; it is now marked erased`).
     The catalog the import replaced is kept as `tapectl-replaced-<UTC
     stamp>.db`; when it still opens, it lists them (`sqlite3
     tapectl-replaced-<UTC stamp>.db "SELECT label, status, observed_condition
     FROM volumes"`). When it does not, go by your own records of what left the
     shelf.
     *A warehouse deposit you removed since is back too*, and counts as a copy and a
     place. The import names each one the catalog it replaced did not have (one whose
     warehouse was only renamed is not named): if the bytes are gone, say so again with
     `tapectl volume deposit remove <label> --from <place>`. *A volume you moved since* is at
     its older place again; the import names both places: `tapectl volume move <label> --to
     <place>`. With no catalog to compare with it can name neither: check `tapectl volume
     deposit list` and `tapectl location info <place>` against the shelf.
  3. *Say that you have looked.* Until you do, `audit` warns on every run
     (`catalog_imported`) with the volumes that came back by name, `status` has a line,
     and `volume retire`, `volume compact-finish`, `cartridge retire` and `cartridge
     mark-erased` refuse to give up a copy when every other copy of a version is on such
     a volume: its tape may be gone, and the one you are giving up the last real copy.
     Where the catalog that was replaced could not judge every volume, had not a deposit the
     backup has, or there was none, they say that before they ask instead.
     When each is rebuilt, read or given up again:

     ```bash
     tapectl db settle-import
     ```

     It lists what it settles and asks. It reads no tape; it is your word. From then on
     those volumes are like any other. Importing again settles nothing.

  The daily backup makes that window hours. The Heir Kit's catalog (runbook C,
  step 6) is as old as the last `key escrow-kit`, so both lists can be long.
- **A backup is only as new as the last copy taken.** For each volume sealed
  after the backup was taken, run `catalog rebuild --from-volume` as in runbook C,
  step 7. A tape whose version of a unit is other content than the version of
  that number the backup holds (a snapshot taken again after the import, then
  an older tape rebuilt) is not recorded under it: the rebuild prints
  `conflict:`, exits 1 and marks the volume
  ([troubleshooting](troubleshooting.md#catalog-rebuild-conflict-a-version-on-this-tape-is-not-the-catalogs)). When the backup still holds that write's staging (the version reads
  `staged` and `stage list` shows its set), run a full `tapectl volume verify
  <label>` on the rebuilt volume before `stage clean` or the next write's
  release frees that staging: the rebuild records the volume as sealed from its
  seal alone, and a quarantine the lost catalog had recorded (a failed full
  confirm or verify in the hours before the loss) is not on the tape. If the backup was taken while a volume was still `initialized` (after
  `volume init`, before `volume write`), the rebuild attaches the tape's units to
  that row but leaves its status alone and says so: until sealed, nothing on it
  counts as a copy. `volume resume` seals it, after a full verify (ADR-0012,
  2026-09-29 later; #360):

  ```bash
  tapectl catalog rebuild --from-volume --key operator.key --device "$TAPE" --label L6-0007
  tapectl volume verify L6-0007 --device "$TAPE"   # full by default; after the rebuild
  tapectl volume resume L6-0007 --device "$TAPE"
  ```

  Resume adopts the volume only when File 0's uuid is this volume's, a seal
  marker binds the front index, a passing full verify is recorded after the
  rebuild (a re-run of the rebuild that recorded nothing is logged as
  `catalog_rebuild_unchanged` and does not void that verify), and every slice hash in the front index is the one this catalog
  recorded when it staged that slice. Otherwise it names the first condition
  that failed. A slice the backup never staged (the backup predates `stage
  create`), or one of a staging the backup caught unfinished, can never satisfy
  the last condition, so a backup at the end of every
  write session is still the better habit
  (`sudo systemctl start tapectl-backup.service` on a timer install).

### E. Moving to a new host

Nothing is lost. The home (catalog and keys) moves as one tarball, with
`config.toml`: inside the tarball for a single-folder home, copied beside it from
`/etc/tapectl` on a host with a service user
([Where each part lives, and goes back](#where-each-part-lives-and-goes-back)). The
escrow identity moves inside the catalog. Follow
[install.md §9](install.md#9-moving-to-a-new-host), and treat the tarball as
every private key in the archive.

### F. Keeping existing keys on a fresh home

A rebuilt machine starts a **fresh** catalog (`init`, then `tenant add`), but
the people who hold a tenant's key, or the operator's, already have it and
should not need a new one. Each tenant, and the operator at `init`, can
**adopt** its existing age key pair instead of minting one (ADR-0012,
2026-10-12, item 42). From 2.2.0 only a post-quantum key (`AGE-SECRET-KEY-PQ-1…`)
is adopted: the X25519 keys of a home made by 2.0 or 2.1 are refused by name, so
the 2.2.0 fresh start mints new keys for every tenant (item 337). This is not for a catalog that comes back from a backup
or the kit: those carry their own tenant and key rows, and the key files just
go back into `keys/` (runbooks C and D).

> [!WARNING]
> **Copy the keys out before you delete the old home.** A private key exists
> only as a file in `<home>/keys/` (and in key-bearing backups). The catalog
> holds public halves only, and no tapectl command exports a private key.
> Deleting the old home first destroys every key no one copied, and a tenant
> whose key is gone gets a new one: their old copies of it no longer open
> anything written from then on.

1. **Copy the secrets out of the old home**, one file per tenant, named
   `<tenant>.key`. Take the key the holder keeps using, normally
   `<tenant>-primary.age.key`. Which aliases a tenant has is
   `tapectl key list --tenant <tenant>` on the old home. Copy by exact alias,
   not with a `family-*` glob, which would also pick up a tenant named
   `family-old`. The operator's file is named after the operator. On a
   host with a service user the old home is the service user's and mode 0700, so
   copy with `sudo`, into a directory the service user owns:

   ```bash
   OLD=/var/lib/tapectl                       # the old home: the state folder (before 2.6.0, /var/lib/tapectl/.tapectl)
   sudo install -d -m 0700 -o tapectl /srv/adopt-keys
   sudo install -m 0600 -o tapectl "$OLD/keys/mike-primary.age.key"   /srv/adopt-keys/mike.key
   sudo install -m 0600 -o tapectl "$OLD/keys/family-primary.age.key" /srv/adopt-keys/family.key
   sudo install -m 0600 -o tapectl "$OLD/keys/work-primary.age.key"   /srv/adopt-keys/work.key
   ```

   The directory must be readable by the user tapectl runs as (`tapectl`
   here), and so must each of its parents be traversable. Keep the rest of the
   old `keys/` (backup and rotated keys) with your key-bearing backup: older
   tapes may need them.

2. **Check each file.** `age-keygen -y` (age 1.3 or later) prints the public key
   of an identity file; it must be the one the old home registered (`tapectl key list` there,
   or the `.age.pub` beside each `.age.key`):

   ```bash
   sudo age-keygen -y /srv/adopt-keys/family.key
   sudo cat "$OLD/keys/family-primary.age.pub"
   ```

3. **Adopt.** `init` adopts the operator's key, and `tenant add` each tenant's.
   `--dry-run` first shows the public key each will register and creates
   nothing:

   ```bash
   tapectl --dry-run init --operator mike --operator-key /srv/adopt-keys/mike.key --escrow-public-key escrow.pub
   tapectl init --operator mike --operator-key /srv/adopt-keys/mike.key --escrow-public-key escrow.pub
   tapectl --dry-run tenant add family -d "family photos and letters" --adopt-key /srv/adopt-keys/family.key
   tapectl tenant add family -d "family photos and letters" --adopt-key /srv/adopt-keys/family.key
   ```

   ```text
   tenant "family" created (id=2) with the adopted key "family-primary" (age1pq1mxfrlkn8jaack6y7ugcs…(the whole key)); no key was minted
   ```

   With `tapectl setup --system`, pass `--adopt-keys-from /srv/adopt-keys` (or set
   `adopt-keys-from` in the answers file): step 5 adopts `<operator>.key`, and
   step 8 adopts `<tenant>.key` for each tenant it adds. Every tenant's key file is
   checked before the first tenant is added, so a missing file or a typo stops the
   step before it creates anything and never quietly becomes a new key.

   The operator's file is looked for under the operator's name, which is your login
   unless `--operator` gives another. A file that is not there is refused by name:
   `there is no /srv/adopt-keys/mike.key to adopt as the operator's key, so nothing
   was made`, and `--adopt-keys-from: there is no /srv/adopt-keys/work.key for the
   tenant work, so no tenant was added`.

4. **What you get.** The file is stored byte for byte as
   `<home>/keys/<tenant>-primary.age.key`, mode 0600, with its public half
   beside it, and registered as the tenant's one key, `<tenant>-primary`.
   Nothing is minted, so the tenant has no `-backup` pair. To have the usual
   two, add one:

   ```bash
   tapectl key generate --tenant family --alias backup --key-type backup
   ```

   Adoption refuses, and creates nothing, when the file is not exactly one
   native age post-quantum identity (an X25519 identity, by name; a public key, a
   plugin identity, a passphrase-protected file, two keys in one file), when its public key is
   already registered (to any tenant, active or deactivated), and when it is
   the escrow identity's secret: that secret lives on paper, never on a
   machine (ADR-0005). `key import` still takes public keys only.

5. **Remove the copies** once a key-bearing backup of the new home exists
   (`tapectl db backup /media/usb/tapectl.db --include-keys`, see
   [What your backups contain](#what-your-backups-contain)):

   ```bash
   sudo rm -r /srv/adopt-keys
   ```

---

## For the heir: no tapectl, no catalog

Someone who inherits the cartridges and a sealed envelope, and has never heard of
tapectl, needs to know this:

- **Do not erase, degauss or reformat the cartridges.** Left alone, they stay
  readable for decades.
- **You need an LTO drive that can read that generation.** The label on the
  cartridge and File 0 (`Media: LTO-6`, for example) name the generation. An
  LTO-6 cartridge reads only in an LTO-6 or LTO-7 drive; an LTO-8 drive reads
  only LTO-7, LTO-7 Type M and LTO-8. The cover sheet prints the drives for the
  generations on the tapes it knew (#448). The drive connects by SAS (some models
  Fibre Channel), so the reading computer needs a matching host adapter (HBA);
  there is no USB or SATA tape drive. A data-recovery firm can read a cartridge
  if you cannot find a drive; it needs no key to copy the tape, but whoever hands it
  the escrow or operator key lets it read everything on every tape, so give a firm the
  raw tape files and decrypt them yourself, or one tenant's key only.
- **Find the drive's device name.** The cover sheet and every tape print their
  commands with `/dev/nst0`, and say that is only an example.
  `ls -l /dev/tape/by-id/` lists the tape drives. Use the entry ending in `-nst`
  wherever those commands say `/dev/nst0` (non-rewinding; a rewinding entry restarts
  at File 0 after every command). RESTORE.sh takes the device as an environment
  prefix: `TAPE_DEVICE=/dev/nst1 ./RESTORE.sh --info`. A wrong device reads a
  different tape, or fails. RESTORE.sh refuses a rewinding device (`/dev/stN`, or a
  link to one) by name before it reads anything, and names the `-nst` one to use. A
  `Permission denied` on the device is this user's access, not the drive: add the
  user to the device's group (usually `tape`, `sudo usermod -aG tape $USER`, then log
  in again), or run it under sudo with `sudo env PATH="$PATH" TAPE_DEVICE=/dev/nst0
  bash RESTORE.sh …`: sudo replaces `PATH` with the system's, which drops a newer `age`
  put first on it (the Heir Kit's).
- **Every read fails with an I/O error?** If tapectl crashed or was killed on that machine just
  before, it can leave the drive's Logical Block Protection check on (1.7.2 and later): switch
  the drive off and on, then try again. Nothing on the tape is harmed, and no read returns wrong
  data.
- **Other tapes:** a tape written by 1.3.0 or later carries an index of the other
  tapes. `./RESTORE.sh --where UNIT --key YOUR_KEY.age.key` lists every version of a
  unit and the tapes holding it; `--where --all` lists every unit the index names, no
  limit, with the tapes that hold each; `--find TEXT` finds a path. The newest tape's index
  is the most complete.
- **Tools:** `mt` (package `mt-st`), `dd`, `head`, `tail`, `tar`,
  `sha256sum`, `age` and `age-keygen` 1.3 or later
  ([age-encryption.org](https://age-encryption.org); a 2.2.0 tape's files are
  sealed to post-quantum keys, which no older age reads, and RESTORE.sh refuses an
  older age by name. The kit carries age 1.3.2 beside its RESTORE.sh), `gzip`, `xz` or `zstd` only for a unit stored compressed,
  and `bash`. Any Linux machine has them or can
  install them; RESTORE.sh checks, before it reads the tape,
  the tools the mode you ran needs.
- **The key is the secret handwritten on the cover sheet** (`AGE-SECRET-KEY-PQ-1…`,
  77 characters). The printed `age1pq1…` value and its FINGERPRINT are only a
  check. Type the secret on one line of a file `escrow.key`, then
  `age-keygen -y escrow.key > escrow.pub` and `sha256sum escrow.pub`: the digits
  must be the sheet's FINGERPRINT. `unknown identity type` means an age older than
  1.3, or a key line not typed as the paper shows it (in capitals, starting
  `AGE-SECRET-KEY-PQ-1`): check `age --version`, then the line.
- **Every tape explains itself.** File 0 says what the tape is. **File 1 is a
  complete recovery guide**, written so that a person or an AI assistant can
  follow it, including a by-hand procedure if the script is damaged. File 2 is
  `RESTORE.sh`. Start with [runbook B](#b-a-tenant-holding-only-their-key-files-and-a-tape),
  using the escrow key file as the `--key`.
- **`catalog.db.age` in the envelope** says which cartridge holds what and where
  it is stored. `age -d -i escrow.key -o catalog.db catalog.db.age` decrypts it
  to an SQLite file. It makes the search easier, and you can recover data
  without it.
- **With tapectl installed**, first give it a home: it refuses every other command
  until one exists (`error: tapectl is not initialized at <home>: …`, naming the
  home and naming both a plain `tapectl init`, which mints a new escrow identity,
  and the recovery form `tapectl init --operator NAME --escrow-public-key KEY`).
  Do **not** run a plain `init`, which makes a new escrow identity that none of
  the tapes know. Give it the identity derived from the secret:
  `tapectl init --operator <name> --escrow-public-key escrow.pub`
  ([runbook C](#c-the-catalog-is-gone-and-you-hold-the-operator-or-escrow-key),
  step 3). Then `tapectl volume identify --device <drive>` prints a tape's File 0,
  and `tapectl restore raw-volume --device <drive> --to ./out` dumps every file
  off a tape the catalog has never seen — a terabyte on a full cartridge; add
  `--only restore_sh` to fetch only RESTORE.sh, or `--positions`/`--only` to
  name the files wanted. The rest of runbook C rebuilds a working catalog.

---

## Related pages

- [README](../README.md) and the [documentation index](README.md)
- [Concepts](concepts.md): tenants, units, versions, copies, the escrow recipient
- [Operator guide](operator-guide.md): day-to-day work, cadence, the annual heir drill
- [Install](install.md): the package and `tapectl setup --system`, the service user, the backup timer, §8 getting the catalog back, §9 moving hosts, §10 upgrading and the way back
- [Walkthrough](walkthrough.md) · [Configuration](configuration.md) · [Troubleshooting](troubleshooting.md)
- Command reference: [key](cli/key.md), [restore](cli/restore.md),
  [catalog rebuild](cli/catalog.md#tapectl-catalog-rebuild), [db](cli/db.md),
  [init](cli/init.md)
- Decisions: [ADR-0005 the permanent escrow recipient](adr/0005-permanent-escrow-recipient.md),
  [ADR-0009 the Heir Kit](adr/0009-heir-kit-contents-and-staleness.md),
  [the on-tape format](design/volume-format-v3.md)
