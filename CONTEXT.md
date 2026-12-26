# tapectl

Multi-tenant archival storage management: one operator's data classes, archived
to LTO tape and exportable encrypted directories, restorable for decades by an
heir holding only a key envelope.

## Language

### Truth & reconciliation

**Catalog**:
tapectl's own record of everything it manages: units and their versions, stage
sets, volumes, cartridges, locations, tenants and every event. It is what a
backup of tapectl copies, and what a rebuild reconstructs from tape when it is
lost. The tape is the truth about what a tape holds; the catalog is the truth
about everything else.
_Avoid_: database (the storage it happens to use), file table (one staging's
listing of its members), index (the cross-volume index each tape carries)

**Claim**:
A catalog row asserting something about a tape's contents (e.g., "slice 7 of
stage_set S lives at position 12 on L6-0001"). Claims are not truth; they are
beliefs awaiting corroboration.
_Avoid_: record (ambiguous), fact

**Evidence**:
Recorded proof that a claim was checked against the medium it describes. For a
tape that is a verification session: a write's confirm readback records one, and
so does every later `volume verify`. For a warehouse copy it is the provider's
deposit receipt (see **Warehouse**). Evidence has an age; claims with stale
evidence are weaker.
_Avoid_: verification (use for the act, not the artifact)

**Derivation**:
A cross-volume fact computed over claims — copy counts, fire-risk, retirement
impact. Never stored as truth; only as reliable as the weakest evidence among
its inputs.
_Avoid_: aggregate, statistic

**Assertion**:
An operator-supplied physical-world fact no medium can attest to: cartridge
location, cartridge↔volume binding. Recorded in the catalog, checked on
contact.

**Contact**:
Any moment a tape is physically in a drive and read or written. The only
moment the tape is authoritative, and therefore the reconciliation event:
every contact corroborates or contradicts outstanding claims and assertions.
tapectl runs every contact through one module, the contact runner
(`tape::contact_runner`, ADR-0012 item 343). It opens the contact's row at the
first read of the cartridge's MAM, closes it when the command ends, then
sweeps the drive's health once (close, then sweep: ADR-0012 item 345), and
records the reading and the phase timings. Each command supplies
only what it does while the tape is in the drive.

**Divergence**:
A contradiction between a tape's self-description and the catalog's claims or
assertions, detected at contact.

**Quarantine**:
The volume state entered on divergence: no operation may rely on the volume's
claims until an operator reconciles them at contact.

**Mark**:
Something the catalog holds open until it is answered (`pending_marks`): a
version a rebuild could not take as the catalog's, an import, a volume an
import brought back into service. Each is said on every `audit` until it is
**settled**: by the rebuild that finds the version the same, or, for an
import, by the operator's word (`db settle-import`).
_Avoid_: pending mark in prose beside [[pending]] (a unit with work
outstanding); resolved, acknowledged (settle is the word)

**In doubt**:
Of a volume: it counts as a copy only because a `db import` that is not
settled put back a catalog older than the one that gave it up, so its tape may
not hold what the catalog says. It counts everywhere as before; the last-copy
floor alone does not rest on it, and marking a unit tape-only asks about it.

**Dirty**:
A unit whose source directory no longer matches the snapshot describing it:
the claim is stale and the disk has moved on. Divergence's sibling at the
other boundary, and deliberately not the same word — the disk is
authoritative always, not only at contact, so the response is a fresh
snapshot rather than quarantine. A dirty unit is routine, not an incident.
It is why marking a unit tape-only asks first: the tape no longer holds what
the disk now says. That is an ADR-0008 Tier-2 fact, not a refusal: a prompt
on a terminal, a refusal only when nobody can answer one, and `--yes` or
`--force` confirms in advance.
_Avoid_: divergence (reserved for tape↔catalog at contact), stale,
out-of-date

### Writing

**Layout**:
The complete enumeration of every file a volume will hold — File 0 and the front
index through the data slices and seal marker, with positions, sizes, and
checksums. A value, constructed and validated before the first byte is written;
all on-tape metadata is generated from it.
_Avoid_: plan (collides with `volume plan` capacity preview), file list

**Write Session**:
One execution of a Layout onto a cartridge at contact, tracked by a cursor.
Interruption is a Layout transition, not an accident. The drive's Early warning
ends a session with a Short seal (1.6.0); the hard end inside a slice is still a
clean abort to an unsealed tape. A session ends with the tape truthfully
describing itself, or with the catalog knowing exactly why not.
_Avoid_: write (the verb), job

**Sealed**:
The volume state after a session's confirm readback passes: the tape begins with
a front index describing everything after it and ends with a seal marker
asserting that every file before it is present, and it will never be written
again. A tape that ended early with a Short seal is sealed too. Only sealed
volumes contribute claims to derivations. Sealed volumes are immutable; there is
no append.
_Avoid_: closed, finalized

**Unsealed**:
A volume mid-session or after interruption: slices may be on tape but the
trailing metadata is absent or unconfirmed. Not self-describing, not a copy;
resumable while the same session's Layout remains valid.
_Avoid_: open, partial

**Early warning**:
The drive's signal, near the physical end of a cartridge, that the medium is
almost full. The st driver reports it by refusing a `write(2)` with ENOSPC; past
it, st refuses about one write in two at once and accepts the next, so a writer
that retries can still finish a slice and a seal. The room past it is the
drive's guaranteed figure or a measured one, the drive's `post_warning_bytes`
(99,008 MB on the HP LTO-6). It is not the end of the tape: the **hard end** is
where st refuses every write (more than 16 refusals of one block in a row), and
a session that meets it inside a slice aborts.
_Avoid_: EOT and end of tape (they do not say which of the two is meant), EOM,
full

**Fill ceiling**:
The fraction of a cartridge's capacity a write may plan to fill, 97% by default.
On a drive that declares its room past the Early warning (`post_warning_bytes`) a
write plans beyond it, to the end of the unit that passes the cartridge's
nominal capacity, and the Early warning ends the tape; without that key the plan
stops at the ceiling, inside a unit if that is where it falls, and the rest
continues on the next cartridge (ADR-0012 item 289).
_Avoid_: usable capacity, `usable_capacity_factor` (its name before #391)

**Short seal**:
A seal marker written early (1.6.0): at the Early warning, the slice in flight
at position K is finished and the seal goes at K+1 instead of the planned
position, stating `ended_after = K`. The tape is Sealed: every unit whose
slices all lie at or before K is a Copy, and every planned position after K is
not on the tape. The front index still lists the whole plan, and the short seal
still binds it by hash. A seal at the planned position is a **full seal**. Every
Layout 3 tape may end early; that is part of the layout, not a feature it
requires. A stage set the tape holds some slices of is a Range there; one it
holds none of is not on it, and its slices go to the next cartridge.
_Avoid_: partial seal, truncated tape, salvage (the rejected v4 design
overwrote or sacrificed slices; a short seal does neither), cut unit (Layout 2's
name for a unit a short seal did not hold whole, written again whole; in Layout 3
no unit is cut, ADR-0012 item 288)

**Copy**:
A claim to the same bytes on another medium: one snapshot Version of a unit,
identical in content, on a sealed, unquarantined, unretired volume — the unit
of coverage in derivations. A newer Version is not a copy of an older one,
however little changed, so a unit is as covered as its least-covered current
Version. Seal status decides eligibility; evidence age qualifies presentation
(warnings at destructive moments) but never eligibility.
_Avoid_: backup, replica, "a copy of the unit" (coverage is per Version)

**Copy target**:
How many Copies a unit wants at one named location (1.7.1, ADR-0012 items
148-160): its `copies_at` map, set in the dotfile's `[policy.copies_at]`, on an
archive set (whose `required_locations` counts as one at each name) or in
`[defaults]`, the most specific layer winning whole. A Copy is *at* a location
when its tape is shelved there or a warehouse deposit of it is there. The map's
sum can raise the **copy floor**, the total a unit needs: the larger of
`min_copies` and that sum, multiplied for a tape-only unit, as each target is.
_Avoid_: required copies (that is the floor), quota, placement (the planner's
word for where a unit sits on one tape)

**Version**:
A snapshot's ordinal within its unit, minted only when the unit's content
differs from its latest current snapshot. Two Versions of a unit therefore
never hold identical content: a version number names content, not a moment.
_Avoid_: revision, generation (reserved for LTO media)

**Stage set**:
One staging of one Version: a single tar Stream of the unit's files, cut into
Slices (each compressed alone when the staging says so) and age-encrypted,
recorded with each slice's size and hash, its File table and its Id map. It is
staged once and written unchanged to every volume that carries a copy, which is
why copies are identical content.
_Avoid_: archive set (a policy grouping), backup set

**Staged**:
A Version whose Stage set waits in staging for a Copy it is still owed. It is
not Pending: its snapshot exists, so the work left is a write, not a walk. It
stays staged until it has every Copy it is owed, and only then is its staging
let go, unit by unit, whatever the other units written beside it still owe.
_Avoid_: pending (the unit-level parent of Never Archived and Dirty), queued,
unwritten (a staged version may already have some of its copies)

**Slice**:
A piece of a stage set's Stream that holds whole Members, as many as fit in
`slice_size` (1 GiB by default), compressed alone when its staging says so,
age-encrypted and written as one tape file (ADR-0012 items 282-284). A member
larger than `slice_size` has a Run of slices to itself. A slice that holds only
whole members is an archive any tar reads alone; a run is read only with all its
slices joined.
_Avoid_: chunk (age encrypts in 64 KiB chunks), block (the tape's 512 KiB unit),
part, plain cut (Layout 2's slice: bytes of the stream wherever members fell)

**Run**:
The consecutive slices of one Member larger than `slice_size`: each holds
`slice_size` bytes of it and the last what remains, and the member after it
begins a new slice. Every slice of a run but the first states `continues = true`.
_Avoid_: range (a stage set's slices on one volume), span

**Stream**:
The one pax archive GNU tar writes for a staging, from tapectl's exact file
list (ADR-0012 item 253). tapectl reads it as it passes, checks every member,
hashes every file, and cuts it into Slices. The slices joined are the stream.
_Avoid_: archive (ambiguous with an archive set), tarball

**Member**:
One member of a Stream: its extension headers, its header and its padded data,
for a file, folder, link, FIFO or device node. A socket is never a member.
_Avoid_: file (a member may be a folder or a link), entry (the Layout's word for
a tape file)

**File table**:
One staging's listing of its Members, in stream order: each one's kind, the slice
it begins in, where it starts and ends in the stream, its size, its sha256 and its
path (ADR-0012 items 254, 265). It is kept in the catalog, outlives its slices,
and rides every tape that holds a slice of the staging. A listing, a one-path
restore and the per-file check read it.
_Avoid_: catalogue (Layout 2's dar listing, gone), manifest (the envelope's list
of units and slices), index (the cross-volume listing by version)

**Id map**:
For one staging, every user and group id its Stream carries, with the name the
host gave it when the stream was written (ADR-0012 items 272, 276-278). A restore
shows it and never acts on it.
_Avoid_: ownership (which tenant owns a unit), owner list, passwd

**Writer's floor**:
The oldest tar tapectl stages with: GNU tar 1.35 built with ACL support (ADR-0012
item 274). The version is the early refusal; tapectl's own check of the stream
is the proof. It binds every host that writes, never the heir's readers.
_Avoid_: minimum tar (say which side: the writer's)

**Spanning**:
A Version whose slices run across more than one volume. In Layout 3 any unit
may span and none opts in (ADR-0012 items 288, 289): the drive's early warning
ends the tape, the slice in flight finishing first, and the remaining slices are
written first on the next cartridge of the same generation. A spanning version
is as covered as its least-covered slice (item 127).
_Avoid_: partition (LTO cartridges have partitions), volume set (tapectl has
stage sets and archive sets), split (a unit is never split by hand), allow
spanning (Layout 2's opt-in, gone)

**Range**:
The unbroken stretch of one stage set's slices on one volume (1.7.0, ADR-0012 items
121-127). A Spanning version is held as ranges on several volumes, each tape
holding at most one unbroken range of a stage set, in slice order. Its
`writes` row is `range`: it counts towards a Copy slice by slice, and the
version is as covered as its least-covered slice.
_Avoid_: run (a Run is one member's slices), piece, part, fragment, chunk (an age chunk is 64 KiB
of ciphertext)

**Owed run**:
(The ruled name, item 343, though it is a stretch of a stage set's slices, not a Run.)
The slices of a spanning stage set that a tape still owes: from its lowest
slice short of the copy floor to its highest, inclusive, once the set has a
Range on a sealed volume (a slice between them that is not owed is written
too, since a tape holds one unbroken range). A set with no such Range is owed
whole. `policy::coverage` alone decides it (ADR-0012 item 343), for the write,
`--for-location`, audit and the compaction refusal.
_Avoid_: owed slices (the run includes slices between that are not owed),
the gap

**Current**:
A snapshot that has been sealed onto a volume and still counts. **More than one
snapshot of a unit may be current at once** — archiving a new version does not
demote the old one, and there is no automatic supersession. Age alone decides
nothing, and that cuts both ways: an older current snapshot is **still live**,
because compaction carries its slices forward until an operator has explicitly
made it **Reclaimable**, which is the sole demotion. So every current snapshot
counts as live, not just the newest, and a derivation that reports otherwise
would promise reclaimable space that compaction will not actually reclaim.
The cost is that superseded versions accumulate silently until someone marks
them — an operator-action gap, not an arithmetic one.
_Avoid_: superseded (not a snapshot status: nothing ever wrote it and migration
026 removed it from the schema, so there is no supersession stage to name),
latest (says nothing about whether it is sealed),
stale (an old current snapshot is not stale — it is coverage nobody has released)

### Restoring

**Heir Path**:
The restore route that must work with only what is on the tape plus a key
envelope — no database, no tapectl, no operator. What rides it: ID thunk,
system guide, RESTORE.sh, front index, seal marker, tenant/operator envelopes
and their RECOVERY.md. Operator conveniences (tapectl restore, catalog queries)
are not on it.
_Avoid_: emergency restore (ambiguous — also describes operator disaster
recovery with tooling), raw recovery

### Custody

**Escrow Recipient**:
The one identity that participates in every write and is never rotated.
Its secret half lives on paper in physical custody, not on the machine;
its presence is a precondition for key rotation. The stable line every
future decrypt can fall back to.
_Avoid_: backup key (collides with the operator's rotating backup alias),
master key (implies it derives others; it doesn't)

**Receipt**:
The recipient list a stage set was encrypted to, recorded at staging
(`stage_sets.key_fingerprints`) and, for volumes written after 2026-09-11,
carried on the tape inside the operator envelope's `catalog.db`. It is a
claim tapectl wrote down about its own encryption, and the only evidence
escrow coverage has short of an Attestation. Escrow coverage reads three
ways from it: **covered** (the current Escrow Recipient is on the list),
**gap** (it is not, or the list is corrupt), **unknown** (a row rebuilt from
a tape that carried no receipt — not covered, every gate still refuses, but
the remedy is attestation, not re-staging).
_Avoid_: fingerprint list (the column name, not the concept), key list
**Receipt** has this one meaning (ADR-0012, 2026-09-29 amendment). Two things
that used to share the word were renamed: the per-stage-set text file `stage
create` writes is a **Stage report** (below), and the per-write rows `volume
info` lists are **Writes**. A warehouse provider's **deposit receipt** (`volume
deposit add --receipt`) is a different thing and keeps its name: it is the
provider's word about a deposit, not tapectl's about its own encryption. Write
it in full, never as a bare Receipt.

**Stage report**:
The human-readable file `stage create` leaves in `<home>/stage-reports/`, one per
stage set: unit, tenant, snapshot, and each slice's size and hash. A record for the
operator, not evidence about encryption — the recipient list is the Receipt. Homes
initialised before 2026-09-29 had these in `receipts/`; the directory is moved once,
on first use.
_Avoid_: receipt, staging receipt

**Attestation**:
Escrow coverage proved rather than recorded: the Escrow Recipient's own key
decrypts one slice header, so the slice is demonstrably readable by it.
Only `catalog rebuild --key <escrow>` performs it, and only when the
supplied key is the Escrow Recipient this catalog has registered — which is
why a rebuilt machine must adopt the original identity before anything
else. Stronger than a Receipt, and the only way an old tape's rebuilt rows
leave **unknown**.
_Avoid_: verification (that is the keyless integrity chain), proof of
coverage (fine in prose, but the word the code uses is attest)

**Heir Kit**:
The physical artifact set that survives the machine: the printed Escrow
Recipient identity, cover instructions, and a catalog snapshot encrypted
to the Escrow Recipient — held in tamper-evident envelopes in at least
two independent failure domains, refreshed after each production write
session.
_Avoid_: escrow package, key envelope (one component, not the kit)

### Sourcing

**Tenant**:
Whom a unit's data belongs to. Each tenant has its own keys, and its units are
encrypted so that only those keys, and the Escrow Recipient, can read them;
nothing about a tenant's content is readable on tape without one. The operator
is a tenant too.
_Avoid_: user (the account a command runs as), account, customer

**Unit**:
A directory archived as one whole, belonging to one tenant: it is snapshotted,
staged and written as one thing, and never split by hand. It knows itself by an
identity kept in a small file inside the directory, so it survives being moved
or renamed; a unit whose directory may not be written to is known by its path
instead.
_Avoid_: folder (the unit is the directory under tapectl's care, not any
directory), dataset, item

**Snapshot**:
The record of what a unit holds at one moment, every path with its size and
type, taken by walking the unit's directory. One is made only when the content
changed since the last, so every snapshot is a Version.
_Avoid_: backup, scan

**Collection**:
A configured source root whose child directories at a fixed depth each become
one unit, bound to a single tenant and one policy. It is a factory and batch
driver over units, never a storage concept: syncing a collection registers
what is new and marks what has vanished, planning one fills tape-sized batches
in name order. Units stay first-class underneath — a collection creates and
tracks them, it does not replace them.
_Avoid_: library (collides with the **Tape Library** below — this project runs
mhvtl, whose config literally declares `Library: 10`), folder set, watch root

**Tape Library**:
The changer that holds cartridges and loads them into drives — virtual under
mhvtl, an autoloader or a human hand otherwise. Always written in full; a bare
"library" is ambiguous in this codebase and should not be used for either
sense.
_Avoid_: library (unqualified), robot, jukebox

**Pending**:
A unit with archival work outstanding, in either of its two forms — **Never
Archived** or [[dirty]]. The unit of selection for batching: planning fills a
batch from pending units, so any count naming only one form understates the
work actually queued.
_Avoid_: pending as a synonym for never-archived alone (it is the parent of
both forms, never one of them), queued, backlog

**Never Archived**:
The form of Pending with no snapshot at all: nothing about this unit has ever
been recorded, so no tape holds it and no claim exists to be stale. Marking
such a unit tape-only is incoherent — there is no copy to fall back on — and so
is marking any unit that no tape holds, one snapshotted or staged but never
written included (ADR-0008 Tier 3; ADR-0012 item 310, the CTO's ruling of
2026-11-24).
_Avoid_: new (collides with a newly *discovered* unit, which may have been
archived already under a previous path and is resolved by dotfile uuid)

### Storage

**Generation**:
Which LTO the *medium* is — LTO-5, LTO-6, LTO-7 Type M — read from the
cartridge's density code, never declared by the drive. It fixes the tape's
capacity and decides whether the loaded drive may write it at all: a drive
declares the one generation it *is*, and the compatibility tables say what
that lets it write and read (ADR-0010). A cartridge's generation is a physical
fact; a volume's `media_type` is the generation recorded when it was
initialised.
_Avoid_: media type as the name of the *concept* (it is the column that stores
it), format (means the on-tape Layout Version), density (the code generation is
read from, not the thing itself), drive generation as a synonym — the whole
point is that the two differ

**Cartridge Identity**:
The name a cartridge is known by for life: the serial its memory chip reports,
read at first contact and never changed; only where no chip can be read, the
Barcode the operator registered it under at first write. The tape records at
init which of the two it carries.
_Avoid_: barcode (a label, below), id, sticker

**Barcode**:
The human-readable label on a cartridge — a sticker, applied or replaced at
the operator's convenience and never an identity. A cartridge with no Barcode
yet takes the label of the first volume written on it, the operator's own
practice of naming the sticker after the tape, unless another is given; until
then it wears its chip serial as a placeholder.
_Avoid_: serial, identifier, cartridge name

**Cartridge**:
The physical tape, known for life by its Cartridge Identity. It carries at most
one live volume at a time; erased, it can carry another, so one cartridge may
hold a series of volumes over its life.
_Avoid_: tape (fine in prose, but not as the name of the tracked thing), volume
(the content, not the medium), media

**Volume**:
What one write session put on a cartridge, named by its label (such as
`L6-0001`): from File 0 through the seal, self-describing, and immutable once
sealed. A volume is content; the cartridge is the medium it sits on.
_Avoid_: tape (ambiguous between the two), archive, cartridge

**File 0**:
The first file on every volume: its label, its identity, the tapectl that wrote
it and where the cartridge's identity came from. tapectl reads it before it
trusts anything else on a tape, and every consent to overwrite one rests on it.
_Avoid_: ID thunk outside the format documents (the same file, by its format
name), header, label (the volume's name, which File 0 carries)

**Tape map**:
What a reader learns of a volume from the tape alone, before any slice: File 0,
the front index (File 3) and the seal, judged by `volume-format-v3.md` §1.2
(rule 6 finds and accepts the seal at its planned position). tapectl reads it
in one module, `volume::tape_map` (ADR-0012 item 343); the heir's RESTORE.sh
keeps its own reader.
_Avoid_: layout (the plan a write session works from), table of contents

**Drive**:
A tape drive tapectl reads and writes through. A drive declares the one
generation it is; what it may write or read follows from that and the
cartridge's own Generation.
_Avoid_: backend (implementation jargon, as for **Store**), device (the
operating system's node for a drive, not the drive)

**Location**:
A named place where Copies are kept: a shelf, an offsite box, a warehouse. A
Copy is at a location when its tape is shelved there or a deposit of it is
there, and Copy targets are counted per location.
_Avoid_: site, place (in prose only), vault

**Store**:
A first-class implementation of the storage interface, selected by a
location's configuration: it executes a Layout at contact and confirms
it. Tape, warehouse, and export stores are peers; sealed volumes are the
interchange unit for all of them.
_Avoid_: backend (implementation jargon), medium (the physical substance,
not the implementation)

**Warehouse**:
A location whose custody is a provider reached through an API rather
than a shelf: contact is the API, confirm is the deposit receipt, and
retrieval-contact begins with a restore-request and a wait — the
load-the-cartridge analog. Warehouse evidence is a deposit receipt plus
provider attestation; it ages without refresh.
_Avoid_: cloud (names the vendor sphere, not the custody relationship),
bucket (one provider's term for the container, not the location concept)
