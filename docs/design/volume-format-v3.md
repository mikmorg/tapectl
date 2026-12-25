# On-tape volume format — Layout Version 3 (normative)

This is the authoritative specification of the bytes tapectl 2.0.0 writes to a
sealed cartridge. It is governed by ADR-0007 and by ADR-0012 items 239 to 296, which
it writes out and which ADR-0014 gathers into one decision record; where this text and an
item disagree, the item wins and this text is corrected. It pairs with `docs/design/layout-session.md`, which owns the write
session's **state machine, transitions and operational sequence**; this file owns the
**static format, the isolation invariant, the integrity chain and the heir path**. A
fact that touches both is stated once, here or there, and referenced. CONTEXT.md's
vocabulary (Layout, Sealed, Heir Path, Escrow Recipient, Claim, Evidence, Slice,
Range, Stage set) is used without redefinition.

`layout_version = 3`. Layout 3 stands alone: tapectl 2.0.0 reads and writes Layout 3
only (ADR-0012 item 242). A tape of another layout is known by its File 0 label and
nothing else of it is read (§7.6). This document replaces
`docs/design/volume-format-v2.md` for Layout 3; that document describes the tapes
tapectl 1.x wrote and is history here.

Points that the ruled texts do not decide at the level of bytes are marked
**OPEN (Stage 1):** and listed in §10 (none remain). Nothing is built on an open point until the
CTO answers it. §10 lists those that remain.

---

## 1. Zone order (single partition, fixed 512 KiB blocks)

A sealed Layout 3 tape is a single partition of `M+1` tape files, each terminated by a
filemark, in this fixed order:

```
┌──── FRONT: plaintext navigation (all known pre-write, no key needed) ─────────┐
│ File 0  ID thunk        plaintext   identity: label, uuid, layout_version,    │
│                                     requires, total_files, and the positions  │
│                                     of the front index (File 3) and the seal  │
│                                     marker; a [media] block describing the    │
│                                     cartridge it was written on (ADR-0010).   │
│ File 1  System guide    plaintext   heir manual (mt/dd/age/tar/sha256sum).    │
│ File 2  RESTORE.sh      plaintext   heir tool, one file: its release's script,│
│                                     which reads every older Layout 3 tape.    │
│ File 3  FRONT INDEX     plaintext   for EVERY file 0..M: position, type,      │
│                                     size_bytes; and sha256_encrypted for      │
│                                     every file EXCEPT File 3 and the seal     │
│                                     marker. ZERO content metadata.            │
├──── MIDDLE: encrypted decryption metadata (all known pre-write) ──────────────┤
│ File 4  Tenant envelope enc(t+op+esc) ┐ MANIFEST.toml (unit blocks, slice    │
│  ...    Tenant envelope enc(t+op+esc) │ lists, positions), RECOVERY.md,       │
│ File j   Operator env    enc(op+esc)  │ index/; tenant only: tables/ (file    │
│ File j+1 Operator backup enc(op+esc)  │ table, id map); operator only:        │
│ File j+2 Tenant backup  enc(t+op+esc) │ PLAN.toml, catalog.db. Order §2.      │
│  ...    Tenant backup   enc(t+op+esc) ┘ Each backup is its primary's bytes.   │
├──── BULK: encrypted data (the mass of the tape) ──────────────────────────────┤
│ File k  Data slice      enc(t+op+esc) ┐ age(the slice: whole members of a     │
│  ...     Data slice     enc(t+op+esc) │ pax stream, §3; compressed alone      │
│ File M-1 Data slice     enc(t+op+esc) ┘ first when the staging says so).      │
├──── TAIL: the completeness assertion ─────────────────────────────────────────┤
│ File M   SEAL MARKER    plaintext   {layout_version, requires, file_count,    │
│                                     ended_after, sealed_at,                   │
│                                     front_index_sha256} + a full embedded     │
│                                     copy of the front index.                  │
└────────────────────────────────────────────────────────────────────────────────┘
    esc = the permanent Escrow Recipient (ADR-0005), in every encryption.
    op  = operator recipients.  t = the owning tenant's recipients.
```

**A tape may end early.** The positions above are the **plan**. When the drive reports
its early warning (CONTEXT.md "Early warning") in data slice K before the last one, the
writer finishes slice K and writes a **short seal** at K+1 instead of File M (§5.2).
Files K+2 to M are then not on the tape. File 0's `seal_marker` and `total_files`,
File 3, and every envelope still describe the plan; the seal says where the tape really
ended (`ended_after`). Every Layout 3 tape may end early; that is part of the layout and
needs no `requires` entry (§1.2).

**A unit may continue on another cartridge.** Every unit's stage set may have only a run
of its slices on a tape: a **range** (CONTEXT.md "Range"; ADR-0012 item 288). Its
`[[units]]` block in each envelope's `MANIFEST.toml` lists every slice of the staging
and gives a tape position only to the slices this tape plans, and the seal's
`ended_after` trims that run as it trims any plan (§5.3). One staging's slices on one
tape are contiguous and in slice order.

**Rationale for the order** (ADR-0007; `docs/research/2026-07-21-ontape-format-and-write-design.md`):

- **Front index (File 3)** puts the whole navigation map at BOP. An heir reads it with
  `mt rewind; mt fsf 3; dd`, with no spooling to end of data.
- **Envelopes before slices** means a truncated or tail-damaged tape loses only trailing
  *slices*; every envelope needed to navigate and decrypt what did land survives.
- **Every envelope has a backup copy** (§1.3), so one unreadable envelope never strands
  the slices it describes.
- **Seal marker last** is the only honest place for "complete": completeness can be
  asserted only after the last content file exists.

### 1.1 File 0 and its `[media]` table (normative)

File 0 is plaintext: a human-readable header that sends the reader to File 1 and names
File 3 as the map, then three TOML tables in this order:

```toml
[volume]
magic = "tapectl-volume-v3"
label = "{label}"
uuid = "{uuid}"
layout_version = 3
requires = ["mlkem768x25519"]
tapectl_version = "{tapectl_version}"
media_type = "{media_type}"
nominal_capacity_bytes = {nominal_capacity}
mam_capacity_bytes = {mam_capacity}
created_at = "{now}"

[layout]
front_index = 3
seal_marker = {seal_marker}
total_files = {total_files}

[media]
cartridge_manufacturer = "{mam_manufacturer}"
cartridge_serial = "{mam_serial}"
cartridge_identity_source = "{mam|operator}"
tape_length_meters = {mam_length}
load_count_at_write = {mam_loads}
```

- `magic` is `tapectl-volume-v3` (D1). A reader that knows only Layout 2 refuses the tape
  at its magic before it reads `[layout]`, so a Layout 3 File 0 carries nothing a Layout 2
  script could follow (#562).
- **Every string in File 0 is a TOML basic string**, escaped as TOML escapes (`\\`, `\"`,
  and control characters), `[media]`'s strings included (#547).
- `[media]` is the last table and **must stay last**: RESTORE.sh's `toml_val` reader is
  table-blind and first-match-wins, so only a trailing table can gain a key without
  risking a name that shadows one an earlier table owns.

| `[media]` key | Meaning |
|---|---|
| `cartridge_manufacturer` | MAM manufacturer string at write time, `""` if unknown |
| `cartridge_serial` | the cartridge's identity, as `cartridge_identity_source` says |
| `cartridge_identity_source` | how `cartridge_serial` was established: `"mam"` or `"operator"` |
| `tape_length_meters` | MAM length, `0` if unknown |
| `load_count_at_write` | MAM load count at write time, `0` if unknown |

**`cartridge_identity_source` (ADR-0010, ADR-0012).** `"mam"`: `cartridge_serial` is the
serial the cartridge's own chip reported when this volume was bound to it, verifiable
against the medium. `"operator"`: no serial was readable when the volume was bound, the
operator named the cartridge (`volume init --cartridge <barcode>`), and
`cartridge_serial` carries that barcode, verifiable only against the catalog. The value
records how the identity was established at the binding, not what a drive reports at a
later contact. Every Layout 3 File 0 states the key.

### 1.2 `requires`, and keys a reader does not know (normative)

File 0's `[volume]` and the seal marker's `[seal]` state, on the line after
`layout_version`:

```toml
requires = ["mlkem768x25519"]
```

`requires` lists the features a reader must understand to read this tape correctly. A tape
tapectl 2.0 or 2.1 wrote states it empty (D1; ADR-0012 items 258(a) and 288). The short
seal and a unit that continues on another cartridge are part of Layout 3, not features of
it.

**The one feature, from tapectl 2.2.0: `mlkem768x25519`** (ADR-0012 item 336). Every
age file on such a tape (each slice, each envelope and its backup) is encrypted to age's
post-quantum hybrid recipients (`mlkem768x25519`, the C2SP age spec's ML-KEM-768 + X25519
recipient), and only to them. An age older than 1.3, and tapectl 2.0 and 2.1 (age crate
0.11), cannot unwrap such a file key: without the fence they would report a wrong key, not
a reader too old. Every tape tapectl 2.2.0 or later writes states exactly
`requires = ["mlkem768x25519"]`, in File 0 and in the seal marker. The byte format is
otherwise Layout 3's, unchanged.

A reader's known features: tapectl 2.0 and 2.1, and the RESTORE.sh they wrote, know none
and so refuse a 2.2.0 tape by name (rule 1 below). tapectl 2.2.0 and the RESTORE.sh it
writes know `mlkem768x25519`, and read an empty list too (the tapes 2.0 and 2.1 wrote).
RESTORE.sh that knows the feature also checks that the `age` it runs is 1.3 or later
before it reads anything a post-quantum key protects, and names the age it found when not.

**The spelling of a non-empty list is normative**, for a later feature: each feature
double-quoted, two features separated by a comma and one space, no space after `[` or
before `]`. RESTORE.sh reads the list by deleting brackets, quotes and commas and
splitting what is left at spaces.

The rules every reader keeps (tapectl's `format::FormatClaims`, at each File 0 contact of
`restore`, `catalog rebuild`, `volume verify`, `volume read-slices`, compaction's read
and the adoption of a lost write, and in the chain walk on the seal;
RESTORE.sh's `check_magic` and `check_requires`):

1. **Refuse what you do not know, by name.** A tape whose File 0 or seal marker lists a
   feature the reader does not know, or states a `magic` other than `tapectl-volume-v3` or
   a `layout_version` other than 3, is refused before anything else of it is interpreted.
   The refusal names the feature, or the magic and layout it found, and the way to a
   reader that knows it: a newer tapectl, the tapectl that wrote it, or the RESTORE.sh at
   the tape's own File 2. A refusal is never a misread, and in the chain walk it is
   inconclusive, never evidence that the medium is bad. A tapectl volume of another
   layout is §7.6's.
2. **Absent `magic` or `layout_version`** (a damaged File 0) is warned about, not refused:
   the case an heir most needs RESTORE.sh for must never become a hard stop. The seal's
   own `layout_version` and `requires` then decide.
3. **Ignore keys you do not know, unless `requires` names them.** A later writer may add
   keys to any table; a reader that does not know one reads on. A writer that adds
   anything a Layout 3 reader would *misread*, not merely not know, lists a feature for it
   in `requires`. A change no `requires` can fence bumps `layout_version` and `magic`.
4. **A key's meaning never changes.** New meaning, new key.
5. **New keys in File 0 go in a trailing table** (§1.1), with one exception: `requires`
   sits in `[volume]`, because it must be read before anything else is trusted.
6. **The seal marker is the last file, found as such, and never by a block address.**
   The **planned position** is File 0's `[layout] seal_marker` (always `total_files - 1`),
   File 3's `seal_marker` entry, or, for tapectl, the catalog's Layout. A reader finds the
   seal:
   - **at the planned position**, when the tape holds a file there; or
   - **when the medium ends before it**, as the **last file before end of data**: file
     N-1, where N is the number of files the tape holds, counted by the filemarks spaced
     over from the beginning of the tape. A file with no filemark after it is no file: a
     seal counts only once its closing filemark is on the tape.

   Both routes space by filemarks, and they reach the same file. tapectl spaces to the
   planned position; when st reports END OF DATA first, it takes N from st's own file
   count (`MTIOCGET`'s `mt_fileno`) and reads file N-1. RESTORE.sh spaces to end of data
   and back over two filemarks (`mt eod`, `mt bsfm 2`; GNU mt spells end of data `eom`),
   and falls back to File 0's pointer only when mt cannot space to end of data. **No
   reader finds the seal, or any file, by READ POSITION or LOCATE**: READ POSITION never
   answered through st on the production host's HP LTO-6
   (`docs/runs/2026-10-20-lto6-profile-and-lbp.md`,
   `docs/runs/2026-10-28-1.8.0-lbp-acceptance.md`). The one READ POSITION tapectl sends,
   after a block the drive refused with Logical Block Protection armed (ADR-0012 items
   174 and 185), goes to the sg node in the short form; no reader uses it to find a file.

   Which seal a reader accepts:
   - **At the planned position:** a seal whose `file_count` is the planned count (full,
     §5).
   - **Before it:** a seal that keeps §5's parse rules and states `file_count = N` (short,
     §5). It is the normal short ending and draws no warning. Anything else is no seal:
     tapectl reads the tape as unsealed; RESTORE.sh uses the last file and warns that it
     disagrees with File 0.
   - **After it:** never accepted by tapectl. RESTORE.sh warns.

   A read at or before the planned position that fails without st reporting END OF DATA
   at or before it is **unreadable, not absent** (#460): tapectl never reads it as
   "unsealed", and a fresh write refuses the cartridge.

   tapectl's readers that know a volume's `ended_after` (`volumes.ended_after`,
   `layout-session.md`) read its seal at `ended_after + 1` directly, and check that the
   seal states the same `ended_after` (§6).

   **The write path's contact check keeps the same rule.** When the planned position is
   at or past end of data, the contact check reads the last file on the medium before it
   concludes there is no seal, and a seal marker there refuses the write as any seal does
   (ADR-0003).

Unknown front-index `type`s are not refused: a future file type arrives with a
`requires`, which is refused first.

### 1.3 Envelope backup copies (normative)

Every envelope on a Layout 3 tape is on it twice (ADR-0012 item 44).

- **What a backup is.** The primary's exact bytes, copied: the same ciphertext, so the
  same `size_bytes` and the same `sha256_encrypted` in the front index. It is not a
  second encryption (age is randomized per call, and a second ciphertext would be an
  unrelated file, not a copy that can be checked against the first).
- **Where it sits.** The middle zone holds, in order: the tenant envelopes (permuted,
  §2), the operator envelope, the operator envelope's backup, and then one
  `tenant_envelope_backup` per tenant **in the same order as the primaries**. Every
  primary comes before every backup, and each tenant's backup is separated from its
  primary by the operator pair. The first data slice follows the last tenant backup.
- **How it is indexed.** Its own front-index `type`, `tenant_envelope_backup` or
  `operator_envelope_backup`, labelled only by kind like every envelope (§2). A reader
  pairs a backup with its primary by the equal `sha256_encrypted`, never by position
  arithmetic.
- **How readers use it.** A reader opens the primary first, and turns to the backup only
  when the primary does not read, does not match the front index's hash, or is damaged
  under a key that matched it. A backup whose primary opened is skipped. Confirm and
  verify treat a backup like any other file (§6).

### 1.4 The operator envelope's `catalog.db` (normative)

The operator envelope and its backup carry, beside `MANIFEST.toml`, `RECOVERY.md`,
`PLAN.toml` and `index/`, a tar member `catalog.db` (#83): a standalone SQLite
database holding what the catalog knew, at staging time, about **this write's stagings
only**, every tenant's, so it is never in a tenant envelope. `catalog rebuild
--from-volume` reads it (`db::ontape_catalog`), and `RECOVERY.md` shows an operator with
only `sqlite3` how to query it. Tape positions are not in it: `MANIFEST.toml` has them.

**One generation** (D7; ADR-0012 item 258(d)). Its tables are Appendix A.4's, a subset of
the baseline's tables and columns, for the rows this write's stagings need: the tenants, units, snapshots
and versions, the stage sets with their slices and recorded recipient lists, the paths
and file versions, and, **for each staging the tape holds, its file table
(`stage_files`) and its id map (`stage_ids`) as the catalog database holds them**
(ADR-0012 items 265, 276; #557, #564). The operator envelope carries the file tables
and id maps only as these rows; it has no `tables/` member (§1.6). So a rebuild restores both, and a copy written
after a rebuild carries both. `catalog rebuild` takes the file table and the id map from
this file and from nowhere else (T4.9, determined).

**Its tables are exactly those `catalog rebuild` reads, plus `stage_files`, `stage_ids` and
`snapshot_left_out`, and nothing else** (ADR-0012 item 294): `tenants`, `units`, `snapshots`,
`stage_sets`, `stage_slices`, `paths`, `file_versions`, `stage_files`, `stage_ids`, and from
2.5.0 `snapshot_left_out`. Appendix A lists their columns.

**What 2.5.0 added, a tape states only when its writer's catalog recorded it**: when each
version was taken (`snapshots.taken_at`); every path its snapshot left out
(`snapshot_left_out`, whole when `snapshots.left_out_recorded` is 1); when, by which tapectl
and with which tar command its staging was made (`stage_sets.staged_at`, `tapectl_version`,
`tar_command`); and the keys proved to open every slice of it (`decrypt_proof`). NULL, or 0 for
`left_out_recorded`, is "not recorded", and never a fact. So a version snapshotted before 2.5.0,
or rebuilt from an older tape, is not dated and its list is not given, on this tape or any later
copy. A writer never fills one in with the day of the write or its own release. Two rules follow
for it: rows of `snapshot_left_out` are written only for a version whose list is recorded whole;
and `staged_at` and `tar_command` only beside a `tapectl_version`, because a rebuild before 2.5.0
put its own day in `staged_at`.

**A reader takes a column or a table this file gained after 2.0.0 as "not recorded" when the
file lacks it, and never refuses the file for it.** The tapes 2.0.0 to 2.4.0 wrote have none of
them, and are sound.

A reader refuses, naming the row, a value outside a column's allowed set; it does not
guess. (Text in `taken_at` or `staged_at` that is no `YYYY-MM-DD HH:MM:SS` is "not recorded",
as an unreadable date is anywhere on a tape: no reason to refuse it.)

### 1.5 The cross-volume index (normative)

Each envelope carries an **index of the archive as the catalog knew it when this tape's
Layout was built** (ADR-0012 items 78-80): which volumes hold which version of each
unit, and, for a tenant, every path.

| Envelope (and its byte-copied backup, §1.3) | Members |
|---|---|
| each tenant envelope | `index/units.tsv` (that tenant's units only) and `index/paths.tsv` |
| the operator envelope | `index/units.tsv` (every tenant's units, with a `tenant` column); no `paths.tsv` |

The members are the last in the envelope's tar. A tenant learns the labels of the tapes
holding its own units and nothing of another tenant's (§2); the operator and escrow keys
see the cross-tenant map.

**Encoding.** UTF-8 text. The first line is a header naming the columns; every further
line is one row; fields are separated by one TAB and rows end with one LF. Inside a
field, four characters are escaped: backslash as `\\`, TAB as `\t`, LF as `\n`, CR as
`\r`; and each byte that is not part of a valid UTF-8 sequence is written `\xHH`, two
lowercase hex digits (ADR-0012 item 297, #569: a file name is bytes, and a name that is not
UTF-8 is carried by its bytes). Nothing else is escaped, so a UTF-8 name is written as it
is, and every text stays UTF-8. The escape is reversible: `\x` follows only an escaped
byte, since a backslash is itself escaped. The catalog keeps a path in this form too. An
empty field means "not known". A reader finds columns by their
header name and ignores a column it does not know. Rows are sorted as given below, so
the bytes are deterministic for a given catalog. **Determined** (the coordinator, T4.17):
wherever the format says "bytewise", the bytes compared are a path's escaped text, the
order the catalog keeps; this differs from the order of the raw names only for a name
holding a backslash, TAB, LF, CR or a byte outside UTF-8. **This escaping is the one rule for the
whole format** (`volume::index::escape`): the file table, the id map and the
damaged-file list use it too.

**`index/units.tsv`**: one row per (version, holding volume). Sorted by `tenant`
(operator only), `unit`, `version`, then `volume`.

| Column | Meaning |
|---|---|
| `tenant` | the tenant's name (operator envelope only) |
| `unit` | the unit's name |
| `unit_uuid` | the unit's uuid |
| `version` | the version's ordinal (CONTEXT.md "Version") |
| `num_slices` | the number of slices of this version's stage set |
| `first_slice`, `last_slice` | the run of those slices this volume holds: `1` and `num_slices` for a whole version, or the first and last slice of a range, one unbroken run in slice order. On the `this-tape` row they are the run this tape's plan holds, which the seal's `ended_after` may end sooner |
| `version_bytes` | the stage set's ciphertext bytes, all slices |
| `volume` | the holding volume's label |
| `volume_uuid` | its uuid (File 0's `uuid`) |
| `cartridge_serial` | the chip serial of the cartridge it was written on; empty when none was read |
| `generation` | the medium's LTO generation (File 0's `media_type`) |
| `state` | `sealed`, `quarantined` (sealed, but a verify proved the medium bad; it may still partly read), or `this-tape` |
| `sealed_at` | when that volume sealed (RFC 3339, UTC); empty for `this-tape` |

A stage set with no slices recorded states `num_slices`, `first_slice`, `last_slice` and
`version_bytes` as empty fields. A version with two stage sets on one volume has one row,
the lower stage set's.

**Which versions and holders** (item 80): every current version with at least one
`completed` or `range` write on a sealed, unretired volume, plus every version this write
carries. Its holders are the sealed, unretired volumes holding a `completed` or `range`
write of it, quarantined ones included and marked, and this tape. A version becomes
current only once every slice of a stage set of it is on a sealed volume (item 128,
`layout-session.md`); until then it is listed only on a tape that carries it, with its
earlier holders and their runs. A holder of a range holds only its run, and no row is a
copy on its own (item 127). `units.tsv` names no stage set, so a reader never joins runs
by the index, and takes a slice from another tape only by its hash (§5.3 R8). Unsealed,
retired and erased volumes are not listed; reclaimable and purged versions are not listed.
Where a cartridge is kept is never on a tape (§2).

**`index/paths.tsv`** (tenant envelopes only, item 79): one row per path of each version
listed in that tenant's `units.tsv`. Sorted by `unit`, `version`, then `path` (bytewise).

| Column | Meaning |
|---|---|
| `unit` | the unit's name |
| `version` | the version's ordinal |
| `kind` | `d` directory, `f` regular file, `l` symlink, `s` special (FIFO, device) |
| `size_bytes` | lstat's size; 0 for a directory |
| `sha256` | the file's content hash as staging recorded it, 64 lowercase hex characters; empty for a directory, a symlink, a special file, where none was recorded, and **for the unit's own dotfile** (D8, #528) |
| `path` | relative to the unit's root, escaped as above |

**Staleness.** An index is as of its own tape's write: it never names a tape written
after it, and a holder it names may since have been retired or erased. The newest tape's
index is the most complete; RESTORE.sh and File 1 say so.

**Who reads it.** RESTORE.sh's `--where UNIT`, `--where --all` and `--find TEXT` (§7.4);
tapectl's `catalog rebuild --from-volume`, which reads the operator envelope's
`units.tsv` as a to-do list of tapes the catalog lacks and never creates a row from it
(item 78; ADR-0001). The per-file check after a restore reads this tape's file table
(§1.6), not `paths.tsv` (item 254, #528).

### 1.6 The file table and the id map (normative)

Each tenant envelope carries, **for each staging the tape's plan holds a slice of**, that
staging's whole file table and id map as text (ADR-0012 items 254, 265, 276; D4, D5).
Every tape whose plan holds a slice of a staging carries that staging's whole table,
whichever slices it holds (#562). The catalog database holds the same rows
(`stage_files`, `stage_ids`, Appendix A), and the operator envelope's `catalog.db`
carries them (§1.4).

**Names** (ADR-0012 item 294). `tables/<uuid8>_v<version>_s<stage_set_id>.tsv` (the file
table) and `tables/<uuid8>_v<version>_s<stage_set_id>.ids.tsv` (the id map): the unit's
uuid's first eight hex characters, `_v` and the version, `_s` and the stage set's id
(`tables/1a2b3c4d_v3_s42.tsv`). Two stagings of one version on one tape never collide, and
no plan is refused for it.

#### The file table

UTF-8 text, the index's escaping (§1.5). Two header lines, then one tab-separated row for
each member of the staging's tar stream, **in stream order**:

```
#tapectl-file-table 1
#stream_bytes <length of the stream in bytes>
<kind>	<slice>	<start>	<end>	<size>	<sha256>	<path>	[<link target>]
```

- `kind`: `f` regular file, `d` folder, `l` symbolic link, `h` hard link, `p` FIFO, `c`
  character device, `b` block device. A socket is never a member (item 270; §3.1).
- `slice`: the number of the slice in which the member begins (item 283). A member larger
  than `slice_size` also holds the slices after it that its length needs: its **run**
  (§3.3). A slice's own offset in the stream is the `start` of the first member that
  begins in it.
- `start`: the offset in the stream of the member's first extension header. `end`: the
  offset just past the member's last padded block. A row's `start` is the row before's
  `end`; the first is 0 (#562).
- `size`: the file's bytes; 0 for a kind with no data. **Determined** (T4.3): an `h` row
  states its target's size, as it states its target's sha256: both describe the file the
  restore makes at that path.
- `sha256`: of the file's bytes as they went to tape, 64 lowercase hex characters, for
  `f`; the target's, for `h`; `-` for the others.
- `path` (**determined**): written as the index's `paths.tsv` writes a path: relative to
  the unit's root, with no leading `./`, escaped by §1.5's rule. The unit's root itself,
  always a member and the table's first row (ADR-0012 item 306), is written `.`. A reader that names a member to tar prefixes `./`,
  as the stream has it (T0.7, item 293).
- `link target`: for `h` only, the path of the name archived first, escaped the same
  way. A symbolic link's target is in the stream, not in the table.

**Every row has eight fields** (**determined**, read from the template's bytes): the tab
before `link target` is always written, so a row that is not `h` ends in a tab and an empty
field. A writer writes, and a reader requires, eight fields. **None of the first seven is
ever empty** (**determined**, ADR-0012 item 313): a kind's letter, four numbers, a hash or
`-`, a path (the root is `.`). A reader may refuse a row that has an empty one, and one
whose `link target`, when present, breaks the rule for a path; RESTORE.sh refuses both.

**Rows in stream order; a folder is two ranges** (#562): a folder's own member comes
where the sorted list put it, and its contents follow later members; restoring a folder
whole takes its member and its contents' members. The stream's tail (tar's two zero
blocks and the record padding after them) is no row: it lies between the last row's
`end` and `stream_bytes`.

**What "this tape holds F" means** (#562): every slice from the one in which F begins
(`slice`) to the one in which it ends is on this tape at or before `ended_after`. The
table is part of what the seal withdraws: a row whose slices lie after `ended_after`
describes a member that is not on this tape (§5.1).

#### The id map

UTF-8 text, the index's escaping. The header line `#tapectl-id-map 1` (item 294), then rows
sorted by kind (`u` before `g`) and then by number:

```
#tapectl-id-map 1
u	<id>	<name>
g	<id>	<name>
```

It holds, for the staging, every user id and group id its stream carries, as a member's
owner or group and in an ACL entry, with the name the host gave that id when the stream
was written, or an empty name when the host knew none (ADR-0012 item 277). The names
come from the C library's lookup by id (D13), each distinct id looked up once. An id the
stream does not carry has no row. A tenant envelope's map names only that tenant's
stagings' ids. It is in no plaintext file of the tape (item 276). **A restore shows the
map and never acts on it**: a restore is by number, and no remap by name is built (item
278).

### 1.7 The damaged-file list (written by readers, not on the tape)

`.tapectl-damaged-files.txt` is written by RESTORE.sh in a
unit's restored directory (`--to` for one unit, `--to/UNIT` for several), for a restore
that left a member out or whose files failed their recorded sha256. Line 1:
`#tapectl-damaged-files`, TAB, `1` (the format), TAB, `unit=` and the unit name, TAB,
`uuid=` and the unit uuid, TAB, `version=` and the version. Every further line is one
path relative to the unit's root, escaped as §1.5 escapes. **It is the heir's one
repair** (ADR-0012 items 255, 264): given to `--paths-from` on another copy of the same
unit and version, it restores only those paths, overwriting only them, and the list is
rewritten with the paths still damaged, or, when none is left, removed. A list whose unit
or version the tape does not hold is refused. A range is a source for the files whose
slices it holds (item 260).

**A unit may hold a member of that name itself** (an archived directory that once was a
restore's). The reader tells the two apart by the unit's file table: a file there whose
sha256 is the table's is the unit's own, and is no list. A list the reader writes lies in
the member's place and names it too, and the member is given to `tar` last, by the run
that finishes the list; the list is then finished with, and the unit's own file stays.
The list of another unit or version is never added to: a restore into its directory is
refused, `--overwrite` replaces it with a warning, and a repair leaves it alone.

### 1.8 What every Layout 3 tape declares up front (normative)

Everything before the first data slice is written before the writer can know whether
the tape will end early, so every Layout 3 tape declares that it **may**, in every file
that describes the plan, and only the seal says whether it **did** (§5).

| File | Declaration | Where |
|---|---|---|
| File 3 | `may_end_early = true`, and a header paragraph | `[index]`, the line after `layout_version` (§4) |
| each envelope's `MANIFEST.toml` | `may_end_early = true` | `[manifest]`, the line after `created_at` (§1.9) |
| each envelope's `RECOVERY.md` | a section on reading the seal | text (§7.5) |
| File 1 | the same, for the heir | text (§7.5) |
| the seal | `ended_after` | `[seal]` (§5) |

(T4.6, determined: `may_end_early = true` stays in File 3's `[index]` and in every
`[manifest]`, on every Layout 3 tape.) **File 0 is the plan**: its `seal_marker` and
`total_files` are the planned seal position M and the planned count M+1 on every tape. On
a short tape they name a position past end of data; a reader treats them as the plan,
never as damage (§1.2 rule 6). `may_end_early` decides nothing: the seal's `ended_after`
does.

### 1.9 The envelope's `MANIFEST.toml` (normative)

```toml
[manifest]
volume = "{label}"
tenant = "{tenant}"
created_at = "{created_at}"
may_end_early = true

[[units]]
name = "{unit}"
uuid = "{unit_uuid}"
snapshot_version = {version}
stage_set_id = {stage_set_id}
payload = "tar"
stream_bytes = {stream_bytes}
file_table = "tables/{uuid8}_v{version}_s{stage_set_id}.tsv"
id_map = "tables/{uuid8}_v{version}_s{stage_set_id}.ids.tsv"
tar_version = "{the writer's tar --version first line}"
compression = "{gzip|xz|zstd}"      # only for a compressed staging
staged_by_tapectl = "{version}"     # each line from here to the slices: from 2.5.0,
snapshot_taken_at = "{RFC 3339, Z}" # and only when the writing catalog recorded it
left_out_files = {files}
left_out_bytes = {bytes}

[[units.left_out]]                   # one for each reason and pattern
reason = "{pattern|socket}"
pattern = "{the exclusion pattern}" # not for a socket
files = {files}
bytes = {bytes}

[[units.slices]]
number = 1
tape_position = {position}           # only for a slice this tape plans
size_bytes = {size_bytes}
encrypted_bytes = {encrypted_bytes}
sha256_plain = "{sha256_plain}"
sha256_encrypted = "{sha256_encrypted}"
continues = true                     # only for a slice that continues a member
```

The `#` notes above are for this document; they are not in the file.

- **The block of a staging** (D6). Kept: `name`, `uuid`, `snapshot_version`,
  `stage_set_id`, and the slice list. New, after them in D6's order (item 294):
  `payload = "tar"`; `stream_bytes`, the length of the staging's tar stream; `file_table`
  and `id_map`, the names of the staging's two texts in the envelope (§1.6); `tar_version`,
  the writer's `tar --version` first line, for a reader's diagnosis only; and
  `compression`, named only when the staging is compressed (§3.5).
- **What the writing catalog recorded of the version** (2.5.0), after those and in this order.
  Each is stated **only when the writing catalog recorded it**, on its own; a line that is
  absent says nothing. A tape tapectl 2.4.0 or earlier wrote states none, and neither does a
  staging rebuilt from one, on any later copy: such a block is byte for byte what 2.4.0 wrote.
  The first key is a fact of the staging and the others of the snapshot, so a version
  snapshotted before 2.5.0 and staged by 2.5.0 states the first alone.
  - `staged_by_tapectl`: the release of the tapectl that ran tar, cut, packed and encrypted
    these slices. File 0's `tapectl_version` is the tape writer's, which can be a later one.
  - `snapshot_taken_at`: when `snapshot create` took the version, by the clock of the host that
    took it, in the form of the seal's `sealed_at` (`2026-11-20T09:15:02Z`).
  - `left_out_files` and `left_out_bytes`: how many files, and bytes of content, the snapshot
    left out (§3.1). They are written together, and only when the whole list is recorded, so
    `left_out_files = 0` says that the unit is the whole folder. A folder left out counts the
    files under it; one that could not be read counts for nothing.
  - `[[units.left_out]]`: what makes up those two totals, one table for each pattern, in the
    patterns' bytewise order, then one for the sockets. `pattern` is the text of the exclusion
    as it was written. They name no path: the paths are in the operator's `catalog.db` (§1.4).
    They come before the unit's `[[units.slices]]`, and none of their keys is ever named as a
    unit's or a slice's key is, because the shipped guides read this file by its lines.
- **The slice list lists every slice of the staging**, 1 to N, in slice order, each with
  `size_bytes` (the plaintext length of the slice's cut, before compression, §3.4),
  `encrypted_bytes` (the tape file's length), `sha256_plain` (of the cut) and
  `sha256_encrypted` (of the tape file). So any tape that holds a slice of the staging
  gives every slice's ciphertext hash, and a reader can accept another tape by hash
  (§5.3 R8), and a rebuild records every slice.
- **`tape_position` is given only to the slices this tape's plan holds**, as each slice's
  second key. For every other slice the line is absent: never `0` and never empty. The
  slices given a position are one unbroken run in slice order, at consecutive tape
  positions.
- **`continues = true`** is the last key of a slice's table, present only when true (item
  294): it is stated on a slice that continues a member begun in the slice before it (D22): the second and later slices of a long member's run (§3.3). A slice
  without it begins at a member's start. No plaintext file says which slices are a run.
- **`file_table` and `id_map` appear only in a tenant envelope's block** (determined): the
  operator envelope has no `tables/` member, and its block omits both keys (§1.4, §1.6).
- `manifest.rs` is one type in both directions and reads on past a key it does not know,
  as §1.2 rule 3 says (#134); `RESTORE.sh` reads the keys it needs and ignores the rest.

---

## 2. Plaintext vs encrypted, and the isolation invariant

| Zone | On tape | Why |
|---|---|---|
| ID thunk, system guide, RESTORE.sh | plaintext | heir reads them with no key |
| **Front index (File 3)** | **plaintext** | navigation must work with no key; carries position, type, size and ciphertext hashes only |
| Tenant and operator envelopes, data slices | age-encrypted | *all* content metadata (file names, content sizes, `sha256_plain`, the file tables and id maps, the packing plan, the cross-volume index) lives here and nowhere else |
| **Seal marker (File M)** | **plaintext** | structural completeness assertion; its `front_index_sha256` is a hash of a plaintext file |

**Isolation invariant (normative).** No plaintext file on the tape may reveal file
names, tenant or unit names, plaintext-content hashes (`sha256_plain`), key
fingerprints, or a user or group id or name (invariant 3 of the plan). Permitted in
plaintext: per-file **on-tape byte sizes** and per-file **ciphertext hashes**
(`sha256_encrypted`): structural facts, not attributable to a named tenant (no plaintext
file carries a tenant identity; a `data_slice` or `tenant_envelope` entry is labelled
only by kind; a tenant envelope and its slices can be grouped by recipient count, never
named) and computable by anyone holding the tape. The plaintext hashes exist
**solely to verify tape integrity** (the keyless chain, §5, §6) and are never content
claims.

**Accepted disclosures** (operator ruling 2026-07-22; ADR-0012 items 283 and 284).
- An on-tape size approximates the content size it encloses. At the grain of a unit this
  was accepted on 2026-07-22 (quantized padding was considered and declined).
- **A slice's size on tape follows the files in it** (item 283). A file larger than
  `slice_size` shows its size as the length of its run. A smaller file shows its size
  when it is alone in its slice. Otherwise a slice shows the total of a group of files.
  This is finer than the per-unit signal and is accepted.
- **A compressed slice's size on tape follows how well it packed** (item 284), and is
  accepted.
- **How many keys each encrypted file is sealed to** (ADR-0012 item 365, Q27). Every age
  file's header carries one plaintext recipient stanza per recipient, so anyone holding the
  tape can count each envelope's and each slice's recipients. Files sealed to sets of
  different sizes can be told apart and grouped, so which slices go with which envelope is
  inferable; whose they are is not. Accepted.
- File 1's disclosure section states these inferences plainly.

**Envelope ordering.** Because the front index publishes a ciphertext hash per position,
envelope order must not become a side channel that re-attaches a hash to a tenant. The
write path orders the tenant envelopes by a **deterministic permutation seeded by
`volume_uuid`**: deterministic so Layout construction stays reproducible
(`layout-session.md`), seeded so the order is not the raw `tenant_id` sequence. The
tenant backups (§1.3) repeat the primaries' permuted order, and each carries its
primary's hash, so a backup is linkable to its primary and to nothing else. The
permutation hides only the `tenant_id` order; it does not stop grouping by recipient count
(above).

**The ciphertext-hash relaxation** (decision D4 of 2026-07-21) stands: a hash of age
ciphertext is a hash of pseudorandom AEAD output, reveals nothing about plaintext, is not
attributable to a tenant, and is recomputable by anyone with the tape. `sha256_plain` stays
encrypted-only.

**The invariant is machine-checked.** The plaintext leak scan (`tests/tenant_isolation.rs`,
`tests/format_v3.rs`, and the mhvtl gate's scan) writes a volume with sentinel tenant, unit
and file names, a user name, a group name and an id the test unit alone carries, and scans
every plaintext file (positions `{0, 1, 2, 3}` and the seal, at `ended_after + 1` on a
short tape) for all of them and for the expected `sha256_plain` values, asserting all are
absent. It permits `sha256_encrypted` and on-tape sizes. The needles are never weakened.

**Self-describing: what that promises (normative).** A sealed volume promises two things
and withholds a third:

1. **Data.** Every unit it holds is restorable by its tenant with that tenant's key and
   standard tools (`mt`, `dd`, `age` 1.3 or later for a tape that requires
   `mlkem768x25519` (§1.2), `tar`, `sha256sum` and a few coreutils, plus the
   compression tool a compressed staging names, §7) with no tapectl and no database
   (RESTORE.sh, File 2). "Every unit it holds" is every unit whose every slice is at or
   before the seal's `ended_after`. A tape that holds a range of a unit gives, read alone,
   every file whose slices it holds (item 266); the unit whole needs the tapes that hold
   its other slices.
2. **Catalog.** With the operator or escrow key, `catalog rebuild --from-volume`
   reconstructs everything the catalog knew about this write at staging time: volume
   identity, units, snapshots, the slice map and plaintext hashes, tenant ownership, each
   stage set's recorded recipient list, when each version was taken, what its snapshot left
   out and which tapectl staged it (tapes written by 2.5.0 or later, for a version that has
   them recorded), the per-file index, the file tables and the id
   maps (§1.4). A rebuild from one tape of a span records what that tape shows: every
   slice of the staging, and positions only for its own.
3. **Never on the tape:** where the cartridge is, whether it has been verified and when,
   what policy applies to a unit, warehouse deposits, the cleaning-cartridge registry,
   each write's feed ratio, and any fact the catalog knows only because the operator did
   something after the write. Those survive a lost database only through `db backup` and
   the Heir Kit (ADR-0009).

---

## 3. The data zone: the stream, its checks, the cut, a run, a slice on tape, compression

A unit's version is archived as **one pax stream per staging**, written by GNU tar on the
host from tapectl's exact file list (ADR-0012 item 253). tapectl reads the stream as it
passes, checks it, cuts it into **slices** that each hold whole members (item 283), and
age-encrypts each slice alone, after compressing it alone when the staging is compressed
(item 284). tar's stream is the only archive format in the data zone (item 241; §9).

### 3.1 The stream (D2)

**The writer.** GNU tar, at or above **the writer's floor: GNU tar 1.35 built with ACL
support** (item 274). tapectl refuses to stage with a GNU tar below the floor and names
it; the version is only the early refusal, and the proof, on any version, is tapectl's own
check of the stream (§3.2). The floor binds every host that writes (item 274); a host's
tar is built from the upstream release where its system's is older (item 275; the recipe
is `docs/research/2026-11-17-t02-gnu-tar-built-on-debian-10.md`). The heir's readers are
not held to the floor (§7.3).

**The command line**, fixed flag by flag:

```
tar --create --file=- --format=pax --numeric-owner \
    [--xattrs --xattrs-exclude='system.posix_acl_*'] [--acls] \
    --no-recursion --null --verbatim-files-from --files-from=<list> \
    --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime
```

The bracketed flags follow two switches, resolved like the other policy keys and both on
by default (D11): **`preserve_xattrs`** gives tar `--xattrs` with T0.1's
`--xattrs-exclude='system.posix_acl_*'`, and **`preserve_acls`** gives it `--acls`. The
exclude goes with `--xattrs` only (item 296's own words), because it turns `--xattrs` on:
measured with GNU tar 1.35 (T4.1, 2026-11-18), `--acls --xattrs-exclude=…` stores user
xattrs too, while `--acls` alone stores the text ACL record and no xattr record. *Corrected
2026-11-18: the bracket first put the exclude beside `--acls`.*

- `--format=pax`: the stream is POSIX pax (item 253).
- `--numeric-owner` (item 270): a member's owner and group are stored by number only; the
  header's user and group name fields are empty.
- `--xattrs --xattrs-exclude='system.posix_acl_*'` (with `preserve_xattrs`): extended
  attributes are stored, and the raw ACL attribute is not among them. A restore with GNU
  tar's `--xattrs` (tapectl's and RESTORE.sh's) gives back only `user.*`; `security.*` and
  `trusted.*` stay on the tape and are not set (ADR-0012 item 365, Q11 ruling (a)).
- `--acls` (with `preserve_acls`): an ACL is stored
  **once**, in the text record (`SCHILY.acl.access`,
  `SCHILY.acl.default`), with every qualifier a number (items 273, 274; measured by T0.1,
  `docs/research/2026-11-17-t01-readers-of-an-acl-stored-once.md`: GNU tar 1.30, 1.34,
  1.35 and bsdtar restore that record with their ordinary flags, and none restores the
  raw `system.posix_acl_*` record with them). The raw record is not stored.

`--xattrs-exclude='system.posix_acl_*'` is given whenever `--xattrs` is (ADR-0012 item
296): with `preserve_acls` off no ACL reaches the tape in any form, and an ACL is never
stored in the raw record no reader restores with its ordinary flags (T0.1).
- `--no-recursion --null --verbatim-files-from --files-from=<list>`: tar archives exactly
  the list, and a name that looks like an option is a member, never acted on (#562).
- `--pax-option=exthdr.name=%d/PaxHeaders/%f` is fixed, so the stream's extended-header
  names do not depend on tar's process id (#562). Access and change times are not stored.
- No `--sparse`: a sparse file is stored as its bytes. No compression by tar.

**The list** is tapectl's: the unit's root first (ADR-0012 item 306: the stream's first
member is the root folder, and the file table's first row is `.`), then the snapshot's own
entries, NUL-separated, every name prefixed `./`, sorted bytewise on each name's escaped
text (§1.5), folders listed as their own entries, the unit's dotfile included.

**The environment.** tar runs in the unit's root, with `LC_ALL=C`, and with `TAR_OPTIONS`
and `POSIXLY_CORRECT` removed from its environment. If `--directory` is used in place of
the working directory it comes **before** `--files-from`: tar takes it in order, and after
the list it reads the names against the wrong directory and exits 2 (measured).

**What the snapshot leaves out** (D14; items 252, 270). tapectl's matcher is the only one:
tar is given the exact list. A snapshot records and reports what each exclusion pattern
left out, and `init` writes an empty list. From 2.5.0 the tape says it too: the count and size
for each pattern in the unit's MANIFEST block (§1.9), every path in the operator's `catalog.db`
(§1.4). **Sockets are left out of every unit** and
reported with the reason "socket": tar skips a socket at exit 0, so a listed socket would
have no member. FIFOs and device nodes are kept.

**Hard links are kept as links** (item 256). The list holds every name; the stream holds
the first name with its data and each later name as a link member. A later name depends on
the slice of the name archived first (items 241, 293).

**No pin or fixture holds data-zone bytes across tar versions** (#562): the streams of two
tar versions differ in bytes. Pins cover the plaintext files and the envelopes' texts
(T6.3), never a slice.

### 3.2 The stream's checks (D12; invariants 5 and 7)

tapectl reads the stream as it passes and changes none of its bytes. **A member starts at
its first extension header**, and its size comes from the pax `size` record when there is
one (#562). For each member, as it passes:

- it is the next entry of the list, by path, kind and size (#562);
- its header's user and group name fields are empty, and it has no `uname` or `gname` pax
  record;
- every qualifier in its ACL record is a number;
- with `preserve_acls` on, a listed file that had an ACL on disk before tar ran (the
  `system.posix_acl_access` or `system.posix_acl_default` attribute was present) carries
  the text ACL record;
- its data is hashed (sha256) for a regular file, and every user and group id it carries,
  as owner, group or ACL qualifier, is collected for the id map.

The stream is refused, naming the path and the rule, on: a member that is not the next
entry of the list; a name in a header or a record; a non-numeric ACL qualifier; a lost
ACL (with `preserve_acls` on); a global extended header; a GNU long-name member; a header whose checksum is wrong; a
type the reader does not know; anything but zeros after the end-of-archive blocks; a stream
that ends inside a member; a listed entry never seen.

After tar exits: **status 0** (tar's exit 1 or 2 refuses the staging, #562); every listed
entry was seen; and each file's device, inode, size, mtime and ctime are what they were
before tar ran. A file changed under tar refuses the staging, whatever tar says
(invariant 7). **A stream hash that differs from the version's recorded sha256 refuses the
staging, for every path but the unit's dotfile** (#562).

No check asks for an extended attribute: with `preserve_xattrs` off the stream simply
carries none, and with it on tar's own `--xattrs` decides what it reads. The ACL checks
above apply only with `preserve_acls` on; with it off no ACL record is expected.

The checks precede compression: every check of the stream is made on the stream's own
bytes, and a member's offsets in the file table are of the stream (rule 11).

### 3.3 The cut, and a long member's run (D3; item 283)

The cutter is given each member's `start` and whole length (its extension headers, its
header and its padded data) before any of the member's bytes. It places members in stream
order:

- a member that fits in what is left of the slice goes into it;
- a member that does not fit, and is no larger than `slice_size`, ends the slice before it
  and begins the next;
- a member larger than `slice_size` ends the slice before it and is cut at every
  `slice_size` bytes, its last piece ending where the member ends. Those slices are its
  **run**, and the member after it begins a new slice;
- the stream's tail (tar's end-of-archive blocks and its padding) is placed as a member
  is.

**A slice begins at a member's start, or it continues exactly one member that is larger
than `slice_size`.** No slice begins anywhere else, and the slices joined in order are the
stream, byte for byte (rule 13). A member of exactly `slice_size` fits in an empty slice;
one block more is a run.

`slice_size` is the most a slice's cut holds. It is a multiple of 512 wherever it is set
(`[defaults]`, an archive set, a unit's dotfile; #562). A slice may be shorter than
`slice_size`; the number of slices is at most three for each `slice_size` of stream (a
small file, then a file just over a slice).

What a slice is, measured (T0.7, `docs/research/2026-11-17-t07-readers-on-member-start-slices.md`;
item 293): a slice that holds only whole members is read alone at exit 0 by GNU tar 1.30,
1.34 and 1.35, bsdtar 3.6.2 and BusyBox tar 1.36.1, except that a hard-linked name whose
first name lies in another slice is not made (its first name is not there). A long
member's run is read only with all its slices joined, the first of which states no
`continues`; joined, it is read the same way. A reader tells the first slice of a run by
the next slice's `continues = true`. The
good slices of a staging joined in order, with a bad one left out, are read in one tar run
at exit 0, losing exactly the bad slice's members.

### 3.4 A slice on tape

Each slice is, in order: the cut (§3.3); compressed alone, as one frame, when the staging
is compressed (§3.5); then age-encrypted alone, to the tenant's, the operator's and the
escrow recipients (§1). tapectl does all three in memory; the staging directory holds only
ciphertext (#370). One slice is one tape file.

| Field | Of what |
|---|---|
| `size_bytes`, `sha256_plain` | the cut, before compression |
| `encrypted_bytes`, `sha256_encrypted` | the tape file |
| `continues` | whether the slice continues a member begun in the slice before it (§1.9) |

The front index's `size_bytes` for a data slice is the tape file's (`encrypted_bytes`).

**The bound the early warning's rules are held to.** A compressed slice can be larger on
tape than its cut (§3.5). In W8's terms (§5.2): a slice on tape, which is at most
`slice_size` plus the staging's algorithm's worst growth plus age's overhead (its header,
at most 64 KiB, `MAX_AGE_HEADER_BYTES`, since a file is sealed to at most 41 post-quantum
recipients, ADR-0012 items 336 and 338, and 16 bytes per 64 KiB chunk), plus the
seal, must fit in half the smallest post-warning room among the configured drives. A slice whose on-tape size would pass that bound refuses the staging by
name; it is not stored uncompressed in place, because a staging has one algorithm.

**Staging's space estimate** (T4.5, determined). Before tar runs, the space a staging
needs is estimated as the files' bytes plus, for each entry, 2,560 bytes, plus twice the
length of its path in bytes rounded up to 512, plus 4,096 for an entry that has an ACL or
an extended attribute, plus 1,024 for each slice the estimate comes to (measured: about
1,951 bytes of stream for a small file). It never counts on compression to make room.
The space accounting while the stage runs still catches a stream that outgrows it.

### 3.5 Compression (D15; items 280, 284 to 287)

Compression is offered, optionally, for select archives (item 280): `compression` is set
in `[defaults]`, an archive set or a unit's dotfile, the most specific winning, and is
`none` when none is set. Its values are `none`, `gzip`, `xz` and `zstd` (item 285).
`compression_level` sits beside it in the same three layers (item 287).

- **Each slice is compressed alone, after the cut and before it is encrypted** (item 284).
  The stream is never compressed as one whole: a lost slice costs only the files in it.
- **tapectl itself compresses**, with a library for each algorithm built into the binary
  (item 286; T0.6 accepted `flate2`, `liblzma` and `zstd` in the static build,
  `docs/research/2026-11-17-t06-compression-libraries-in-the-static-build.md`).
- **The frame** (D15, determined): one complete stream of the algorithm for each slice, as
  the algorithm's own tool writes and reads it, so that `age -d`, then the tool, gives the
  cut. gzip: one member, with no file name and a zero time in its header. xz: one `.xz`
  stream with the CRC64 check. zstd: one frame with its content checksum on and the content
  size not stated, written as the cut comes (corrected 2026-11-18: stating the size would
  hold a whole slice in memory before it is packed). tapectl adds nothing around the frame. A slice is compressed on one thread.
- **The level** is a whole number in the algorithm's own range (gzip 1 to 9, xz 0 to 9,
  zstd 1 to 19). When it is not set the algorithm's own default applies (gzip 6, xz 6,
  zstd 3). A level outside the range is refused, naming the key. The level is recorded
  with the staging in the catalog; no reader needs it, and the MANIFEST does not state it.
- **The MANIFEST names the algorithm** (`compression`, §1.9) for a compressed staging only.
- **The worst growth.** Measured by T0.5 on bytes that do not shrink (random bytes and
  real images, 4 MiB and 1 GiB slices;
  `docs/research/2026-11-17-t05-decompressors-on-a-slice-compressed-alone.md`): gzip
  +0.0162%, xz +0.0065%, zstd +0.0026% of the slice, with a fixed part of a few dozen
  bytes. **Determined** (the coordinator's, from T0.5's measurement, with a margin): the
  format states the worst growth of each of gzip, xz and zstd as **0.1% of `slice_size`
  plus 64 KiB**.
- **The check at staging.** Staging reads every slice back, packed or not, before it is kept:
  the slice's ciphertext is decrypted in memory as it passes to its file, decoded when it is
  packed, and its length and sha256 compared with the cut's `size_bytes` and `sha256_plain`; a
  difference refuses the staging. (Before 2.5.0 only a packed slice was decoded, before its
  encryption.) The payload is opened with the file key the encryption drew, and the header must
  hold one stanza for each recipient and give that key to each secret key file of the host;
  `decrypt_proof` (A.4) names those. No secret of the escrow key is on a host, so that its
  stanza opens is proved only by a use of the paper key. Item 253's "each file's sha256 from
  the bytes that go to tape" holds through it.
- **A decompressor's exit status is never the verdict** (invariant 6): BusyBox `unxz`
  exits 0 after writing wrong bytes, and on a slice whose first age chunk is damaged it
  exits 0 on empty input (T0.5). A slice's decoded length against `size_bytes`, its
  `sha256_plain`, and then the per-file check, decide.
- **What an heir needs.** A unit that states `compression` needs that algorithm's tool:
  `gzip`, `xz` (Debian's `xz-utils`) or `zstd`. A stock Debian 10 install holds only gzip;
  xz and zstd are its packages (T0.5). BusyBox reads gzip and xz and has no zstd. An heir
  restoring an uncompressed unit is never asked for one.

---

## 4. The front index (File 3)

Plaintext TOML. File 3 is the **plan**: it is written before any slice, so it lists every
file the write meant to put on the tape, whether or not the tape ends early (§5).

**The `[index]` table**, on every Layout 3 tape:

```toml
[index]
volume = "{label}"
layout_version = 3
may_end_early = true
```

- `may_end_early = true` is the literal line, directly after `layout_version` (§1.8). It
  declares that the tape may end before the last file listed, and that the seal says
  where. It decides nothing for a reader: the seal's `ended_after` does (§5). File 3
  carries no `requires`.
- File 3's human-readable header has, after the paragraph that ends "see the system
  guide." and before the `MACHINE-READABLE DATA` rule, exactly:

  ```
  This tape may end early. The list below is the plan: every file the
  write meant to put on the tape. The seal marker, the LAST file on the
  tape, says where the tape really ended (its ended_after). A file listed
  after that position is not on this tape.
  ```

Then one `[[files]]` entry per planned tape file, in position order:

- `position`: tape file number (0..M). Present for **every** file: the heir can jump
  straight to any file, the seal marker included. On a short tape, positions after the
  seal's `ended_after` are planned files that are not on the tape, and the `seal_marker`
  entry at M is the planned seal (§5.1).
- `type`: `id_thunk`, `system_guide`, `restore_sh`, `front_index`, `tenant_envelope`,
  `operator_envelope`, `operator_envelope_backup`, `tenant_envelope_backup`, `data_slice`,
  `seal_marker`. **No** tenant or unit identity: a `data_slice`, a `tenant_envelope` and a
  `tenant_envelope_backup` entry are unlabelled beyond kind. A slice that continues a
  member is a `data_slice` like any other (§1.9).
- `size_bytes`: the true (pre-block-padding) byte length, so the heir can
  `head -c $size_bytes` to trim the 512 KiB block padding before decrypting. Present for
  every file **except File 3 itself and the seal marker**: File 3's length is
  self-referential, and listing the seal's size here while the seal's embedded copy lists
  File 3's would make each depend on the other's digit count. Both tail files are
  plaintext, filemark-delimited, and recovered by reading the whole tape file and
  stripping trailing zero padding.
- `sha256_encrypted`: hex sha256 of the file's **on-tape bytes** (ciphertext for encrypted
  zones; the plaintext bytes for Files 0, 1 and 2). Present for every file **except File 3
  itself and the seal marker**. For data slices this value is taken verbatim from
  `stage_slices.sha256_encrypted`, computed once at staging; it is not recomputed while
  building the index.

Because File 3 carries content hashes, every envelope and slice is fully materialized and
its `sha256_encrypted` known **before** File 3 is generated: envelopes are encrypted up
front, and slice ciphertext hashes exist from staging.

---

## 5. The seal marker and the integrity chain

Plaintext TOML, one tape file, written last: a `[seal]` table, then a **full embedded copy
of the front index** (`[[files]]` entries in File 3's grammar). Its **presence** is the
assertion "every file before me is present and this is a sealed volume"; its **absence**
means the tape is unsealed (interrupted or aborted: `layout-session.md`). The seal may
come early: a **short seal** at K+1, whose embedded copy stops at itself. Everything this
section says of the seal holds of a short one, over the files it covers.

**The two kinds.** Every seal states `ended_after`, the position of the last file before
it.

| | Position | `file_count` | `ended_after` | Embedded `[[files]]` entries |
|---|---|---|---|---|
| **full seal** | M (planned) | M+1 | M-1 | 0 to M |
| **short seal** | K+1, with K ≤ M-2 | K+2 | K | 0 to K, then its own entry at K+1 |

In the usual case K is the data slice in which the drive's early warning came (§5.2). A
resume after a crash can seal lower, when the medium lost files the catalog had recorded
written (`layout-session.md`, "The short ending").

**Grammar.** One `key = value` per line, in exactly this order, for both kinds:

```toml
[seal]
volume = "{label}"
layout_version = 3
requires = ["mlkem768x25519"]
file_count = {file_count}
ended_after = {ended_after}
sealed_at = "{sealed_at}"
front_index_sha256 = "{front_index_sha256}"
```

- `requires` repeats File 0's (§1.2): it is the fence when File 0 cannot be read.
- `front_index_sha256` is the hash of File 3's exact bytes (the byte contract below), on
  both kinds. File 3 is the plan and never changes: a short seal binds the same front index
  a full one would have.
- `sealed_at` is fixed-width (`YYYY-MM-DDTHH:MM:SSZ`, 20 bytes).

**No magic key in File 3 or the seal** (ADR-0012 item 294): what moves in those two files
is `layout_version = 3`. Only File 0 states `magic = "tapectl-volume-v3"`.

**The embedded copy.**
- **Full seal:** entries 0 to M. File 3's own entry carries its `size_bytes` and
  `sha256_encrypted`; the seal's own entry, last, carries `position` and `type` only.
- **Short seal:** entries 0 to K copied from File 3, with File 3's own entry filled in the
  same way, then the seal's own entry (`position = K+1`, `type = "seal_marker"`), with no
  `size_bytes` and no `sha256_encrypted`. Entries 0 to K equal File 3's in `position`,
  `type`, `size_bytes` and `sha256_encrypted`, except File 3's own entry, which the copy
  fills in. The entry at K+1 differs from File 3's, which plans a data slice there.

The copy mirrors LTFS's front-copy-plus-end-index redundancy without partitioning: front
damage, and the whole map is recovered from the tail; tail damage, and the tape reads as
unsealed (fail-safe) but stays navigable from the front. The copy is not itself
hash-protected; its per-file claims are validated by hashing the files they describe, and
it must pass the self-consistency rules below before it is trusted.

**The human-readable header** is the same on both kinds, so it does not change a seal's
length:

```
Volume: {label}
This file seals the tape: its presence means every file before it is
present. Its absence means the tape is unsealed (interrupted or aborted).
The tape may end before the last file the front index plans:
ended_after below is the last file before this one, and a file the
front index lists after it is not on this tape. It binds the front
index by the sha256 below. The [[files]] entries are a copy of the
front index (File 3) up to this file, usable if File 3 is damaged —
verify any entry by hashing the file it describes.
```

**Length.** The build step sizes the seal with a placeholder: the full seal, with
`ended_after = M-1` and a fixed-width `sealed_at`. A full seal is exactly the
placeholder's length. A short seal is never longer: its `file_count`, `ended_after` and own
`position` have no more digits, and it carries at least one data-slice entry fewer. The
writer checks that a short seal is no longer than the placeholder, never that it is equal.

**Parse rules** (T4.6, determined: #562's restatement without the `short-seal` entry):

- **S1.** `ended_after` is a non-negative integer and `ended_after + 2 == file_count`. The
  seal's own position is `file_count - 1`, which is `ended_after + 1`. This holds on both
  kinds: it validates a seal, it does not classify one.
- **S2.** Every seal carries `ended_after` and keeps S1.
- **S4.** The embedded copy has exactly `file_count` entries: positions 0 to
  `file_count - 1` in order, one `front_index` entry at 3, one `seal_marker` entry, last.
- **S5.** The embedded entry at position `ended_after` has `type = "data_slice"`. That
  holds on a full seal and on a short one (a writer never seals short before the first data
  slice, §5.2), and fails a seal that ends inside the metadata. Every Layout tapectl writes
  has at least one data slice.
- **S6.** A seal that breaks S1, S2, S4 or S5 is **unparseable**. By the fail-safe
  precedence that is the unsealed signal: such a seal never reads as sealed. A seal with
  no `ended_after` breaks S2.

(Layout 2's S3, a seal with no `ended_after` read as full, goes with compatibility, item
242; the numbering keeps S4 to S6 for the readers that cite them.)

**Classification.** A seal is **full** when its `file_count` equals the plan's count (File
0's `total_files`, File 3's entry count, or the Layout's), and **short** when it is less. A
`file_count` greater than the plan's means the tape's two ends disagree, as a
`front_index_sha256` mismatch does. A reader with neither File 0 nor File 3 cannot classify
the seal and need not: its embedded copy describes what is on the tape.

**No unit identity.** A seal carries positions, kinds, on-tape sizes and ciphertext hashes,
and `ended_after`. Nothing in it names a unit, a tenant or a file, or says which staging
the end of the tape divided; only an envelope the reader can open tells that (§2).

**The `front_index_sha256` byte contract (normative, cross-tool).** The hash is computed
over File 3's **exact generated bytes**: the unpadded TOML text as materialized at build
time, no added trailing newline, no block padding. A reader recovering File 3 from a padded
tape read obtains the same bytes by stripping trailing NUL padding (equivalently
`tr -d '\0'`, since the text contains no interior NULs); tapectl truncates to the Layout's
recorded File 3 size. Seal generation, `Store::confirm` and RESTORE.sh (`--info`,
`--verify`) all use this definition.

**The keyless chain.** The seal marker is the **unhashed root of trust**. From it,
integrity is verifiable with only `dd` and `sha256sum`:

```
seal marker  ──front_index_sha256──►  File 3 (front index)
File 3       ──sha256_encrypted[i]──►  every content file i  (0, 1, 2, envelopes, slices)
```

Hash File 3 and compare it with the seal's `front_index_sha256`; then hash every other
file at or before `ended_after` and compare it with File 3's `sha256_encrypted[i]`. This is
what confirm verifies (§6), and what an heir can re-run years later for bit rot.

### 5.1 What a short tape promises, and what readers do with it (normative)

**What it promises** (rewritten for item 288: no staging is `cut`).
- **It is sealed.** The short seal asserts that every file from 0 to `ended_after` is
  present, and binds File 3 as a full seal does. The keyless chain runs over those files.
- **A staging whose every slice is at or before `ended_after` is on it whole**: restorable
  by the heir path, and the catalog counts the tape as a copy of it
  (`writes.status = 'completed'`).
- **A staging with some slices at or before `ended_after` and some after it is a range on
  this tape** (§5.3): the run of its slices this tape holds. The slices after
  `ended_after` stay staged and are written first on the next cartridge (item 288).
- **A staging none of whose slices is at or before `ended_after`** is not on this tape:
  the plan listed it and the seal withdrew it. The catalog keeps no write row for it on
  this volume (T5.1, determined), and its slices are written on the next cartridge.
- **Every position after `ended_after` is not on this tape.** File 3's hashes for those
  positions describe files that are not on it; no reader compares them with anything.
- **Everything written before the slices is the plan.** File 0, File 3, every envelope's
  `MANIFEST.toml`, `RECOVERY.md`, `PLAN.toml`, `catalog.db`, the file tables and the
  `index/` members list positions after `ended_after`. The seal withdraws those claims. An
  `index/units.tsv` row whose `state` is `this-tape` names the run this tape's plan holds,
  which `ended_after` may end sooner. The indexes of later tapes name only `completed` and
  `range` writes as holders (§1.5).
- **Nothing follows the seal.** End of data comes directly after its closing filemark.

**What readers do** (tapectl and RESTORE.sh alike, on every Layout 3 tape):
- **R1. Learn `ended_after` before reading any data slice.** tapectl takes it from the
  catalog for a volume this catalog sealed (`volumes.ended_after`; NULL means a full seal,
  so the planned M-1), and otherwise reads the seal (§1.2 rule 6).
- **R2. Without a readable seal,** read on as for an unsealed tape (§7.2 step 3). END OF
  DATA met at a planned position is the end of the tape: that file and every later one are
  not on it.
- **R3. Never read a position after `ended_after` for data.** Report it as not on this
  tape.
- **R4. A staging this tape does not hold whole is read by what it holds.** A reader takes
  from this tape the files whose slices are all at or before `ended_after` (§1.6 "this tape
  holds F"), names the rest, and says where its other slices are when the index says
  (§1.5). It never reads a slice after `ended_after`.
- **R5. A second tape is read the same way.** A reader that takes slices or files from
  another tape (the heir's prompt for the next cartridge, the repair from another copy,
  tapectl's read of a slice from another copy) reads that tape's seal first and takes
  nothing from past its `ended_after`.

### 5.2 The writer at the early warning (normative)

Ruled 2026-10-20 (ADR-0012 items 84, 99-100, 110-114), from the st driver's measured
behaviour on the production host's HP LTO-6
(`docs/runs/2026-10-20-lto6-profile-and-lbp.md`), and carried to Layout 3 word for word
(items 240, 288). The session's states and records are in `layout-session.md` ("The short
ending"). In W1 to W9, "§5" means this document's §6, "§4.2" its §5.1, and "before 1.6.0"
the clean abort of ADR-0007.

- **W1. The early warning** is the first block write (`write(2)` of a tape block, as
  opposed to a filemark) that st refuses with ENOSPC (errno 28) in a session. From then on,
  st refuses about one block write in two, at once, without sending it to the drive. Measured
  runs were at most 3 refusals.
- **W2. Retry a refused block.** Write the same buffer again until st accepts it. More than 16
  refusals of one block in a row is the **hard end**: the session aborts (W6).
- **W3. Never retry a filemark.** st's alternation was measured on block writes only: after
  the warning, the immediate filemark, the seal block and the synchronous filemark were each
  accepted at once. A refused filemark is therefore taken as the drive's refusal. A retried
  filemark that had in fact been written would add an empty file and move every later
  position. A refused filemark aborts the session (W6).
- **W4. Finish the entry in flight.** The entry in whose blocks the first refusal came is
  written whole, closing filemark included. Call its position K. Then:
  - **K is a data slice before the last one** (K ≤ M-2): write no further data entry. Write the
    short seal at K+1, with `ended_after = K`.
  - **K is the last data slice** (K = M-1): write the full seal at M, as planned.
  - **K is before the first data slice** (Files 0 to 3, or an envelope): abort (W6). A tape
    that ends inside its metadata holds no unit.
  - **A warning first seen in the seal's own blocks** changes nothing: they are retried like a
    slice's (W2), and the seal stays the kind it was.
- **W5. Record the warning before the seal.** The catalog's `write_early_warning` event is
  committed before the seal's first block goes to the tape (`layout-session.md`).
- **W6. Abort** as before 1.6.0 on the hard end inside a slice or a seal, on a refused
  filemark, or on a warning before the first data slice: no seal, the tape unsealed, the rows
  `aborted`. This is ADR-0007's clean abort. The short seal replaces it only at the early
  warning.
- **W7. The seal is written as every seal is:** the data slice before it ends with its
  immediate filemark, then the seal's blocks, then one synchronous filemark, which flushes the
  drive's buffer before the catalog records the seal.
- **W8. The room past the warning is a slice plus the seal, with a margin.** A slice plus the
  seal must fit in half the smallest post-warning room among the configured drives (ADR-0012
  item 100). `config check` and `stage create` refuse a larger `slice_size`, which is what
  makes W4 safe.
- **W9. Read back what was written past the warning.** A session that saw the warning in a
  data slice (W4's first two cases) reads back the entry at `ended_after` and the seal, and
  hashes the entry against File 3, under every confirm tier (§5; ADR-0012 item 114). A block
  st refused but the drive kept would show there.

**What the plan lists, and the one bound** (items 288, 289; D19, D20). W1 to W9 above
are unchanged. What changes is the plan above them:
- **Every staging may continue on the next cartridge.** None opts in, and none is `cut`
  and written again whole (item 288). The slice in flight at the warning finishes (W4),
  the seal records where the tape ended, and the slices not written stay staged and are
  written first on the next cartridge.
- **On a drive that declares `post_warning_bytes`,** the plan lists slices in order to the
  end of the staging that passes the cartridge's nominal capacity, and the early warning
  ends the tape (item 289): the queue is filled to the warning, and one staging lies across
  the end of every full tape.
- **On a drive that does not,** the plan stops at the last slice that fits under the fill
  ceiling, inside a staging if that is where it falls; the tape is sealed in full there,
  and the slices after it continue on the next cartridge. No write is refused for the
  missing key.
- **An early warning before the plan's end seals short in both cases.** A slice the tape
  did not take has no written position: it is never a copy and is never counted.

The plan's order, the batch and the catalog's records are `layout-session.md`'s, in its
"Layout 3" section.

### 5.3 A range, and every unit continuing (normative)

**What a range is.** The run of one stage set's slices on one volume (CONTEXT.md "Range").
A volume holds **at most one unbroken range of a stage set**, in slice order and at
consecutive positions (item 122). Any staging may be held as ranges (item 288). The
drive's early warning ends a range as it ends any tape (§5.2).

**The writer's half** (items 122, 288, 289; T5.1, determined):
- On each tape the plan lays out first the **owed runs**: for each staging with a `range`
  row on a sealed volume and slices still owed (below its copy floor), its owed slices as
  one unbroken run in slice order, from the lowest owed slice to the highest. Several go
  in the order the write takes them. Then **the queue**, every other staging the write
  takes, in its order. There is no second class and nothing is deferred behind another
  staging.
- **One generation for one copy's span** (item 86): a run that does not start at slice 1 is
  planned only on a cartridge of the generation of the volume whose range ends just before
  it.
- With a copy target of 2 at one place this order gives item 93's layout: tape 1 ends in
  the staging's slices 1 to K; on tape 2 the owed run is the whole staging, so tape 2 holds
  it whole; tape 3 begins with the owed run K+1 to N.

**On tape, a range is known by positions.** Every block lists every slice of its staging
(§1.9) and gives `tape_position` only to the slices this tape's plan holds. There is no
key that marks a staging as one that may continue, and no `requires` entry (item 288, D1,
D6). With a key, a reader takes the
staging's slices that have a `tape_position` at or before the seal's `ended_after`. Then:
- **All N slices:** the tape holds the version **whole** and is a copy of it
  (`writes.status = 'completed'`).
- **Some, not all:** the tape holds a **range**, the run from the lowest of them to the
  highest (`writes.status = 'range'`).
- **None:** the staging is not on this tape (§5.1).

Confirm records this split (`layout-session.md`), and `catalog rebuild` and the adoption
of a lost write record the same split from the tape.

**Without a key, nothing new is readable** (item 126). A range's slices are `data_slice`
entries of File 3 like any other; the front index has no new type, and the seal is §5's.

**What a range promises.**
- Every slice of the range is on the tape, and the keyless chain covers it.
- A range is not a copy on its own. Copies are counted slice by slice, and a version is as
  covered as its least-covered slice (items 76, 127).
- **Read alone, a tape that holds a range gives every file whose slices it holds** (items
  266, 283; §1.6 "this tape holds F"). Only a file whose run lies across the cartridge
  boundary needs both tapes; a hard-linked name whose first name is on another tape is
  listed for the repair (item 293).
- A tape never names a tape written after it (ADR-0001, item 126). A later tape's
  `index/units.tsv` names the earlier holders, with their runs (§1.5).

**Reader rules for a range** (tapectl and RESTORE.sh alike, beside R1 to R5):
- **R6. A slice with no `tape_position` is on another tape.** It is never read from this
  tape and never reported as damage. A slice whose position is after `ended_after` is not
  on this tape either (R3).
- **R7. A unit whole is read across its tapes as one stream** (items 131, 267): slice 1
  first, in slice order, with the one prompt for the next cartridge (§7.4). **A restore may
  start on any tape** and takes the files that tape holds whole (item 266). At the prompt
  "I do not have it" is an answer: the restore goes on with what it has and lists the rest
  with the cartridges that hold it. A file whose run lies across the two cartridges is then
  removed again if tar had begun it, and is listed.
- **R8. Another tape is accepted for slice S by hash alone, without a key.** It supplies
  slice S only when its front index lists a `data_slice` whose `sha256_encrypted` equals
  slice S's in the manifest, at a position at or before that tape's own `ended_after`,
  read from its seal before any slice (R5). A tape with no readable seal, or whose seal
  does not cover that position, is not accepted. The reader then takes slices S+1, S+2 and
  on from that tape for as long as its front index lists each by the same rule. A tape's
  label, its index or another envelope's claims never stand in for the hash. A tape that
  holds the version whole supplies any slice of it.
- **R9. Every slice is checked against the front index of the tape it was read from**
  before it is used.

A unit read in more than one tar run (a tape at a time, into the same destination) can
lose folder modification times, and a hard-linked name read before its first name is not
made (T0.7). So one run across the swap is the way to read a unit whole; a later run on
another tape adds that tape's files and leaves alone the ones already restored and
checked, and the hard-linked names it could not make are restored by the repair (§1.7).

### 5.4 A range in compaction (normative; D21)

Item 133's refusal of a volume that holds a range is superseded (item 288): most full tapes
hold one. D21, as ratified (item 290): **a compaction carries a volume's live
slices as they are, by ciphertext, in slice order; the new volume's block for that staging
lists every slice of it and gives positions to the ones this volume holds, exactly as a
range written from staging does; whether a slice is live is its version's state.** (D21
ruled the same for `volume rewrite`, removed in 2.5.0 with its typed consent.)

What follows is the coordinator's determination under it (the plan's T5.3):
- **What is carried.** Every slice the source holds a `written` position of, in a
  `completed` or a `range` row, whose version is neither reclaimable nor purged. A source's
  `range` row is carried as the one run it is.
- **The destination's plan** is §5.3's. The slices are written as the run they were read
  as; the stagings keep the source's order. The plan is the same whether the source is
  still sealed (another cartridge) or retired and erased (its own).
- **Two sources that hold runs of one staging** go onto one destination only when their
  runs join into one unbroken run. Otherwise they are not paired, and a pairing asked for
  by hand is refused, naming the staging.
- **The destination's rows** come from confirm's split (§5.3): a carried range stays a
  range, and two runs that join into the whole staging become a whole copy.
- **An early warning on the destination** leaves a range there: the slices not taken stay
  staged, and the next ordinary `volume write` puts them on another cartridge.
- **`compact-finish` retires the source** only when every live slice the source holds,
  in either kind of row, is held by another eligible volume.

---

## 6. What confirm verifies (byte level)

The write session's **states and sequence** are `layout-session.md`'s; this section fixes
the *cryptographic content* of the confirm pass. Confirm is a **single forward pass from
BOP** (no seek-back: the index is at the front):

1. Read the seal marker (the last file, located by §1.2 rule 6: at `ended_after + 1` when
   the catalog records the volume short). Absent: not sealed, and confirm fails. It is
   parsed by §5's rules.
2. Hash File 3 and compare it with the seal's `front_index_sha256`. A mismatch means the
   tape's two ends disagree: quarantine.
3. Parse File 3 and diff its `{position, type, size_bytes}` entries against the Layout:
   the **navigable** tier. File 3 and the Layout are both the plan, so they are compared
   whole on a short tape too. The seal's `ended_after` must equal the catalog's (the
   session's ending for a write's confirm, `volumes.ended_after` for `volume verify`; NULL
   means the planned M-1). A disagreement is the mismatch kind `ended_after_disagrees`: it
   says nothing about the medium, so the confirm is **inconclusive**, never a quarantine.
4. For every file at or before `ended_after` except File 3 and the seal marker, read and
   hash it and compare it with File 3's `sha256_encrypted[i]`: the **integrity** tier.
   Positions after `ended_after` are not read.

**The readback past the early warning** (item 114). A write session that saw the early
warning in a data slice (W4) always reads back the entry at `ended_after` and the seal, and
hashes that entry against File 3, whatever the tier.

**Which tier runs depends on the caller** (item 1 of 2026-10-06):
- **A write's post-seal confirm is navigable by default** (steps 1 to 3, plus the readback
  past the early warning when there was one), and a passing one seals. `--full-confirm`
  opts in to the integrity tier. A session that saw a Logical Block Protection refusal
  confirms in full (item 186). `audit` (`no_full_verify`) and `report verify-status` name
  every sealed volume with no passed full readback recorded until `volume verify` runs one.
- **`volume verify` runs the integrity tier by default**; `--quick` opts down to the
  navigable tier and is recorded as such.

The `verification_sessions` row records **which tier** was achieved (ADR-0001: recorded
strength matches what ran): integrity is `full`, navigable is `quick`.

**Logical Block Protection is not part of this chain** (items 161-166, 174, 175, 185,
186). tapectl arms the drive's Control Data Protection page for its own open of the drive
and clears it on every exit; st carries each block with its 4-byte CRC, the drive checks it
before writing, and on a read the drive sends its own, which tapectl checks. The CRC is
never stored: the medium's blocks are the same with or without it. A block the drive
refuses is written again, once, from its file's planned start (item 174).

---

## 7. Readers

Every reader judges a restore by the **per-file sha256 check** against the file table,
never by tar's exit status or a decompressor's (invariant 6): BusyBox tar exits 0 with
files missing, and BusyBox `unxz` exits 0 after writing wrong bytes (both measured). **No
reader zero-fills a lost slice, and none passes `--ignore-zeros`** (item 264).

### 7.1 tapectl's own reader (D16, D17; items 101, 131, 264, 266, 278)

- **One reader.** A restore decrypts the slices it needs, in order (and decompresses each
  alone for a compressed staging, checking its decoded length against `size_bytes` and its
  bytes against `sha256_plain`), and writes to tar's standard input exactly the byte
  ranges of the members asked for, joined at member boundaries, then the end-of-archive
  blocks. A range lies inside one slice, or is a long member's run (§3.3). There is no
  spool mode and no scratch copy of a slice.
- **Every member is checked as it is fed**: its bytes are hashed against the file table's
  sha256; a member that fails is not fed and is listed as damaged. **After tar ends,
  every restored regular file is hashed on disk** against the table, unless
  `--no-file-check` (D16).
- **tar's command line** (T4.8, determined): `--extract --file=- --directory=<destination>
  --numeric-owner --preserve-permissions --xattrs --acls --delay-directory-restore`, and
  `--keep-old-files` unless the restore was given `--overwrite`; never `--ignore-zeros`, never
  `--absolute-names`, and never tar's own `--overwrite`, which writes into the old file and so
  changes every other name of it, outside the destination too (the owner's ruling of 2026-12-25,
  ADR-0012 item 370). GNU tar's default, RESTORE.sh's as well, removes the old name and makes the
  file. For a restore given `--overwrite` tapectl first opens the folders of the destination that
  a member goes into and that lack owner write; tar gives each its recorded mode as it ends, and
  one the unit does not name gets its own back; with `LC_ALL=C` and without `TAR_OPTIONS` or `POSIXLY_CORRECT`. What
  tar could not set it says, and tapectl repeats it. The reader's tar is not held to the
  writer's floor. `--delay-directory-restore` makes GNU tar set every folder's mode and
  time as it ends. The stream is in byte order, so a sibling can stand between a folder
  and its contents (`z`, `z.txt`, `z/h`); without the flag GNU tar sets `z` at `z.txt`,
  and `z/h` then moves its time, or, for an ordinary user and a `z` recorded without
  owner write, cannot be made.
- **The root's own metadata** (ADR-0012 items 303, 306): `--keep-old-files` leaves an
  existing destination's root as it is, so after tar exits 0 tapectl gives the destination
  root the root member's recorded mode, owner, times, extended attributes and ACL when the
  destination was empty at the preflight (tapectl made it, or found it empty), and never
  when it was not.
- **A bad slice** is replaced from another copy by its sha256 (item 101(a)): tapectl asks
  for the cartridge by label, sticker and chip serial. With no copy, the members in it are
  left out and listed, and the restore goes on (item 264). tapectl reads around a bad 64
  KiB age chunk (item 101(b)), leaving out only the members that touch it; in a compressed
  slice nothing after the bad chunk decodes, so the members from the chunk to the slice's
  end are left out (item 284).
- **The repair.** The damaged paths are restored from another copy of the same version
  through that copy's file table; a range is a source for the files whose slices it holds
  (item 260).
- **A unit across cartridges** is read as one stream across the swaps when the other
  cartridges are offered (item 131); `--from` names the first. A restore that starts on a
  tape holding only a range takes the files it holds whole and lists the rest (item 266,
  D17).
- **The id map** of each unit restored is printed, and is in `--json` (item 278). No owner
  is changed by name.

### 7.2 The heir path, end to end, with `mt`, `dd`, `age`, `tar` and `sha256sum`

No database, no tapectl, no operator. This is the normative Heir Path (CONTEXT.md);
RESTORE.sh and File 1 implement it literally. **The tape is read forward from one rewind**:
a read leaves the head at the start of the next file, so a reader spaces forward from
where it is and rewinds only for a file behind it. Besides those five tools the path uses
`head`, `tail`, `tar` (for the envelopes as well as the data), and the compression tool
(`gzip`, `xz` or `zstd`) of a compressed staging.

1. `mt -f /dev/nst0 setblk 524288 && mt -f /dev/nst0 rewind && dd if=/dev/nst0 bs=512k`:
   File 0, its identity, `requires` (§1.2), and "the map is File 3".
2. `mt -f /dev/nst0 fsf 2 && dd if=/dev/nst0 bs=512k`: the **front index**: every file's
   position, type, size and ciphertext hash.
3. *(Completeness, before any slice.)* Space to the last file (`mt eod`, `mt bsfm 2`, §1.2
   rule 6) and read the **seal marker**: its `ended_after` says where the tape ended, and
   its `front_index_sha256` must match File 3's hash. Absent or mismatched: the tape is
   unsealed or damaged; proceed knowing trailing slices may be missing. If File 3 is
   unreadable, the seal's embedded copy is the same map (validate its hashes against the
   files before trusting it). If File 3 reads and the two disagree, neither vouches for
   the other, and an envelope is not called damaged on File 3's word alone: step 4 says
   what decides (item 313).
4. For each envelope position: `dd` it out, check its hash against the front index, `age
   -d -i KEY`. Where the two ends disagree (step 3) and the seal's embedded copy is sound
   by itself, an envelope that matches that copy's hash is given to `age` too, and a backup
   is paired through either map: `age` authenticates what it decrypts, so a wrong line in
   a plain-text map can cost a try and never a wrong answer. The one that decrypts is
   yours: `MANIFEST.toml`, `RECOVERY.md`, `tables/` (each staging's file table and id map,
   §1.6) and `index/`. age's "no identity matched"
   means the key is not a recipient. A failure to read the key file itself (age names the
   file: an age older than 1.3 given a post-quantum key, or a key line not typed as written)
   is the key's or the age's fault, never the envelope's (ADR-0012 item 339). Any other failure
   after a key matched means the envelope is damaged, and its backup (§1.3, the `*_backup` entry with the same
   `sha256_encrypted`) is read instead.
5. For a unit, from its block in `MANIFEST.toml`: the slices with a `tape_position` at or
   before `ended_after` are on this tape (§5.3). For each such slice, in order: `dd bs=512k`
   it out; `head -c size_bytes` (the front index's) to trim padding; `sha256sum` against the
   front index's `sha256_encrypted`; `age -d -i KEY`; for a compressed staging, the
   algorithm's tool (`gzip -dc`, `xz -dc`, `zstd -dc`). The result is the slice's cut: its
   length is the manifest's `size_bytes`, and its sha256 the manifest's `sha256_plain`.
6. Give the good slices, in order, to **one** `tar -x` run into an empty directory (a
   slice that continues a member, `continues = true`, is joined to the slices before it
   before tar sees it). A slice that is not on this tape, or fails its hash, is left out,
   and its members are the damaged ones (the file table's `slice` column says which).
7. Check every restored regular file against the file table's sha256 (`sha256sum -c`),
   and write the paths that fail or are missing to the damaged-file list (§1.7).

**One file.** Find its row in the file table (`grep` or `awk` on the path). Read its slice
(or its run) as in step 5 into the work directory, cut the member out of it by its offsets
(`tail -c +$((start - slice_start + 1)) | head -c $((end - start))`, where `slice_start` is
the `start` of the first member of that slice, §1.6), each cut its own pipeline, and give
the member to `tar -x`. A hard link brings its target's member first (item 256). (T0.7 step
(e), item 293: by offsets, because BusyBox tar extracts a named folder with everything under
it.)

### 7.3 Which tars restore what (measured; #562)

| Reader | Content | Owner and group (numeric) | xattrs | ACLs (text record) | Folders' mtimes | Hard links |
|---|---|---|---|---|---|---|
| GNU tar 1.30, 1.34, 1.35 | yes | yes, as root | `user.*` only with `--xattrs` (item 365, Q11 (a)) | yes, access and default | yes, in one run | yes, when the first name is read first |
| bsdtar 3.6.2, 3.8.5, 3.8.11 (`-p`) | yes | yes, as root | yes; those other than `user.*` as root only | yes | yes, in one run, except a folder that already exists, so not the unit's top folder (3.8.5, 3.8.11) | the same |
| BusyBox tar 1.36.1, 1.37.0, 1.38.0 | yes | yes, as root, except a symbolic link's (1.37.0, 1.38.0) | no | no | no, once something is put in the folder | the same |

Sources: T0.1 and T0.7 (`docs/research/2026-11-17-t01-…`, `…-t07-…`). The heir's readers
stay wide (item 273's reading): GNU tar of any version, bsdtar and BusyBox tar, of which
only the files' content is relied on. Where a tar does not restore a file's ACL, the file's
group bits are the ACL's mask (the pax header's mode), which can be wider than the recorded
group entry. File 1 says which tar the heir has and what it does not restore, and
RESTORE.sh says which tar it found.

### 7.4 RESTORE.sh (D10)

One file in the tree, `src/volume/heir/RESTORE.sh`, put on tape byte for byte as File 2.
Each tape carries the script of the release that wrote it, and each script reads every
older Layout 3 tape (ADR-0012 item 365, Q11 ruling (a); ADR-0017): what differs between
tapes is read from File 0 and the MANIFEST when it runs. Its awk programs are in the same file. It exports `LC_ALL=C` and
clears a `TAR_OPTIONS` in the heir's environment.

| Mode | What it does |
|---|---|
| `--info` | what the tape is, with no key |
| `--verify` | reads and hashes every file of the tape at or before `ended_after` against the front index, with no key; one `NOT ON TAPE` line names the planned files after it |
| `--find-envelope --key K` | which envelope the key opens, and its units |
| `--list --key K [--unit U] [--version N]` | a unit's files, from the file table |
| `--restore --key K --to DIR` with `--all`, or `--unit U` (repeatable) and `--version N` | whole units |
| `--restore ... --unit U --path P` (repeatable), or `--paths-from FILE` | the named paths of one unit, by the file table; with the damaged-file list as FILE this is the one repair (item 255) |
| `--where UNIT`, `--where --all`, `--find TEXT` | the index modes (§1.5) |
| `--work DIR`, `--no-space-check`, `--overwrite`, `--no-file-check` | the work directory is made inside `--to` by default (item 271), and `--work` replaces `--scratch` |

- **The reader's primitive** (items 264, 283; D10). Each slice is checked against the
  front index, decrypted into the work directory and, where its staging is compressed,
  decompressed and checked against its `size_bytes`, all before tar sees it. The good
  slices go, in order, to **one** tar run. A bad slice is left out and its members are
  listed from the file table. A long member's run is fed piece by piece, each piece checked
  first: if a piece fails, that tar run is ended, the member's partial file is removed and
  the member is listed, and the next run starts at the slice after the run. One decrypted
  slice at a time rests in the work directory, and the space check counts it.
- **One prompt**, for the next cartridge of a unit that continues there, where "I do not
  have it" is an answer (items 255, 266, 267; §5.3 R7). It waits without a time limit and
  holds no device. A cartridge is taken only by R8. A blank, foreign or unreadable
  cartridge at the prompt is named and the prompt asks again (#521). Nothing is kept in the
  work directory between cartridges. The answers (a determination at T4.12, 2026-11-19):
  ENTER after loading the cartridge; `done` or the end of input for "I do not have it", after
  which that unit is not asked for again and what it lacks is listed with the cartridges an
  index names for it; `quit` to stop, keeping the files restored and checked. The prompt
  comes whenever a restore, a path restore or the repair needs a slice the cartridge in the
  drive does not hold.
- **A later run into the same destination** (a determination at T4.12). Where the unit's
  restored directory holds a damaged-file list (§1.7) of the same unit and version, a whole
  restore of that unit continues it: only the files this tape holds whole that do not pass
  their sha256 are fed, a file that passes is never rewritten, and the list is rewritten.
  Under `--no-file-check` nothing says which files pass, so every listed path is fed again,
  and a listed path the file table lacks stays on the list and leaves the run INCOMPLETE
  (with the check it leaves the list).
  A hard-linked name whose own member was not read is made from its first name when that is
  on disk, as tar makes it.
- **A destination that is not empty and holds no such list** is refused without
  `--overwrite`. A restore of several units is refused before any of them is touched. With
  no file of the list's name anywhere under `--to` it is refused at once. Otherwise each
  unit's directory that is not empty and holds no list of that unit and version is judged:
  its files are hashed against the file table (under `--no-file-check` too, so the refusal
  can take as long as reading them), and the refusal says of each whether it is whole, not
  whole, or holds another restore's list. It prints one command for the units that are not
  whole (with `--overwrite`) and one for the units left: those with a list, and those whose
  directory is missing or empty, which are not begun. When all are whole it prints none.
- **The way on from an INCOMPLETE run** is printed as a command, quoted for the shell: the
  repair (§1.7), one for each unit. After a run with `--no-file-check` it is the restore
  without that flag and with `--overwrite`, which checks every file and then names the
  repair.
- **The tool check** for each mode is drawn from one table, before the first tape read. The
  decompressor is checked for a unit that states compression, and only for such a unit.
- **After a restore** it prints the damaged-file list, the id map of each unit restored,
  and which tar it used and what that tar does not restore.
- A full or unwritable work directory is said to be that, never "a damaged envelope"
  (#520). Quitting at the prompt, Ctrl-C, a hangup or a kill leave no work directory and no
  partial file behind.

### 7.5 File 1 and RECOVERY.md

**File 1** (the system guide, plaintext) and each envelope's **RECOVERY.md** (encrypted)
carry no unit name, file name, id or key fingerprint in File 1 (invariant 3). Every
command either text gives is run as written by a test, or it is not in the text. They say:
- the manual path of §7.2 with `age`, `tar` and the file table, for whole units and for one
  file; that each data file is an archive of whole files, and which files are one long
  file's run (`continues`);
- how to read the seal's `ended_after` by hand, and that a file listed after it is not on
  this tape:

  ```bash
  mt -f /dev/nst0 setblk 524288
  mt -f /dev/nst0 eod          # GNU mt: eom
  mt -f /dev/nst0 bsfm 2
  dd if=/dev/nst0 bs=512k | tr -d '\0' | grep -E '^(file_count|ended_after) ='
  ```

- that a unit may continue on another cartridge, the prompt and "I do not have it", and
  what a tape read alone gives (§5.3);
- which tars restore what (§7.3), and what a restore on another host does with an owner or
  an ACL entry, and that the id map says who the ids were (item 278); and what names the
  static binary's C library lookup can resolve (the local files, a directory service),
  measured with that binary (D13) and written into File 1 and the guide;
- how to tell a compressed unit, which tool reads each algorithm and which package holds
  it, and the manual path for one;
- the last resort when no copy of any envelope reads and the key still opens the slices:
  the front index gives the data slices, a slice whose first member is the unit's root
  begins a unit, and one `tar` run restores its slices in order; nothing checks the files
  after it but each slice's own sha256;
- the one repair (§1.7); per-unit directories; the right route for each key holder; only
  messages `age` prints (#522, #523, #526).

A literal of tapectl's current version goes stale at the next release: the texts write
`tapectl-X.Y.Z` and "such as 2.0.0".

### 7.6 A tapectl volume of another layout (item 269; #560)

tapectl 2.0.0 knows a tapectl volume of another layout when it meets one: it reads the
label from File 0 and nothing else. Every command that meets one says: this is a tapectl
volume of Layout N, label L; read it with the tapectl that wrote it or with the RESTORE.sh
in its own File 2. `volume init` over it is refused; `cartridge erase` with the typed label
is the way, and it works on such a tape. No envelope, index or seal of another layout is
parsed. This is consent, not compatibility (item 242).

---

## 8. Block mode

Fixed-block mode, 512 KiB. Plan-first depends on deterministic block padding: the
Layout's `pad_to_blocks` and RESTORE.sh's trim-to-`size_bytes` contract both require a
fixed block size, and variable-block mode buys nothing when every size is planned. 512 KiB
is safe under both st's ~2 MB memory ceiling and the drive's 8 MB encrypted-block ceiling.

---

## 9. What Layout 3 removes

From Layout 2, by ADR-0012 items 241, 242, 258, 264, 267, 283 and 288, and D10:

- **dar** leaves the data zone and the host's dependencies (item 241): dar's slice framing
  (a re-created dar slice header and the one-byte `N`/`T` trailer on every slice), the
  `dar_version` and `dar_command` keys of a unit block, the isolated dar catalogue in each
  envelope (`catalogs/<uuid8>_v<version>.1.dar`) and the `catalogs/` member, the seccomp
  filter on `dar -c` (#441), and the per-slice FIFO and one-stream join into `dar -x -`
  (items 176 to 184).
- **The plain cut** of item 241: a slice is no longer `slice_size` bytes wherever members
  fall; it ends at a member's start (item 283).
- **`requires` entries**: `short-seal` and `spanning` are not features of Layout 3 (item
  258(a), item 288); a 2.0 or 2.1 tape's `requires` is empty, and a 2.2.0 tape's names
  `mlkem768x25519` alone (§1.2, item 336).
- **The `cut` unit** (items 9, 99, 112): no staging is cut and written again whole; a
  staging the early warning divides is a range (item 288).
- **The opt-in to spanning** (item 82): `allow_spanning`, `writes.may_span` and the block's
  `may_span = true` line; and with them a spannable set as a kind of staging and a "span
  tape" as a kind of tape (items 121, 124, 125).
- **Item 133's refusal** of a volume that holds a range in compaction (§5.4).
- **The three generations of the on-tape `catalog.db`** (item 258(d)): one generation
  (§1.4).
- **Layout 2's seal rule S3**, a seal with no `ended_after` read as full (§5).
- **The heir's** `--slices-from`, `--swap-tapes`, `--stream-tapes`, `--fill-from` and
  salvage mode, and item 132's default of each tape's range kept in scratch (items 255,
  267). `--scratch` becomes `--work` (item 271).
- **A zero-filled lost slice and `--ignore-zeros`** (item 264).
- **Compatibility**: a Layout 2 tape is read with tapectl 1.9.2 or its own RESTORE.sh
  (item 242); tapectl 2.0.0 reads only its label (§7.6).

---

## 10. Open points (Stage 1)

None. The point §3.1 raised (an ACL with `preserve_acls` off) was ruled by item 296.

The six points Stage 1 first found (the on-tape `catalog.db`'s tables; two stagings
of one version on one tape; the id map's header; the MANIFEST's new keys and their order; a
magic in File 3 and the seal) were ruled by ADR-0012 item 294 and are written into §1.4,
§1.6, §1.9 and §5. The two T1.5's listing found (two inert columns of `writes`; the new
columns of the on-tape `stage_sets` and `stage_slices`) were ruled by item 295 and are
written into Appendix A.2 and A.4.

---

## Appendix A. The baseline schema (T1.5)

The reviewed listing from which T3.1 writes `src/db/migrations/001_baseline.sql` (D9,
item 258(b)). It was taken from a catalog that tapectl 1.9.2 made with `init` (`PRAGMA
user_version` 41, all 41 migrations), read table by table with `pragma_table_info`, and
sorted into what is kept, what changes and what is new by the ruled texts (D9 and D11 as
ratified, item 290; items 287 and 288; the plan's determinations under D9).

- A 2.x catalog is known by SQLite's `application_id`, set by the baseline (1.9.2 sets
  none: it reads 0). A database that has tables and lacks it is a 1.x catalog and is
  refused by name. **Determined** (T3.1): the value is `0x54504354` ("TPCT", 1414546260,
  `db::APPLICATION_ID`); a database with another nonzero id is refused as not a catalog of
  tapectl's. The baseline's `user_version` is 1, and the on-tape `catalog.db` copies it, so
  that stamp reads 1 on a Layout 3 tape 2.0.0 to 2.4.0 wrote (it read 41 on the last Layout 2
  tapes) and 2 from 2.5.0 (A.5). Nothing reads the number: a reader probes the file's tables
  and columns.
- Until `v2.0.0` is tagged the baseline is edited in place; no migration 002 is written.
  After the tag it is frozen and changes are numbered migrations again.

**Counts.** 1.9.2's `sqlite_master` lists 43 tables: 38 of its own, and five for full-text
search (the virtual table `paths_fts` and the four shadow tables SQLite keeps for it). Of
the 43: **37 kept as they are** (32 of its own and the five full-text names), **6 kept with
changed columns** (one of them renamed), **none gone**; **4 new**. Columns: **6 go** (four
by D11 and item 288, two by item 295), **12 are renamed**, **3 are new** on existing
tables.

### A.1 Kept as they are (37)

`cartridge_contacts`, `cartridge_volumes`, `cartridges`, `cleaning_cartridges`, `drives`,
`encryption_keys`, `events`, `file_versions`, `health_logs`, `locations`,
`log_page_journal`, `mam_journal`, `meta`, `mtget_journal`, `paths`, `paths_fts` (and its
shadow tables `paths_fts_config`, `paths_fts_data`, `paths_fts_docsize`, `paths_fts_idx`), `pending_rewrite_sets`,
`pending_rewrites`, `phase_timings`, `readback_checkpoints`, `snapshots`,
`st_stats_journal`, `tags`, `tenants`, `unit_path_history`, `unit_tags`, `units`,
`verification_results`, `verification_sessions`, `volume_deposits`, `volume_movements`,
`volumes`, `write_positions`. Every column, index, trigger and CHECK of these is the 1.9.2
catalog's.

### A.2 Kept with changed columns (6)

| Table | Goes | Renamed | New |
|---|---|---|---|
| `archive_sets` | `preserve_fsa` (D11, item 253); `allow_spanning` (item 288; leaves with T5.1) | | `compression_level` (item 287) |
| `stage_sets` | `catalog_path` (D11) | `dar_version` → `tar_version`, `dar_command` → `tar_command`, `total_dar_size` → `stream_bytes` (D11) | `compression_level` (items 286, 287: the level is recorded with the staging) |
| `stage_slices` | | | `continues` (D22: 0 or 1) |
| `writes` | `may_span` (item 288; leaves with T5.1), and the status `cut` and the check that a `range` row has `may_span` set | | |
| `restores` | | `dar_argv`, `dar_exit_code`, `dar_stdout`, `dar_stderr`, `dar_version` → `tar_argv`, `tar_exit_code`, `tar_stdout`, `tar_stderr`, `tar_version` (D11) | |
| `dar_create_reports` → **`tar_create_reports`** (D11) | | `dar_command`, `dar_exit_code`, `dar_stderr`, `dar_version` → `tar_command`, `tar_exit_code`, `tar_stderr`, `tar_version` | |

The kept columns of these six tables are the 1.9.2 catalog's: `archive_sets`' `id`,
`name`, `description`, `min_copies`, `required_locations`, `encrypt`, `compression`,
`checksum_mode`, `slice_size`, `verify_interval_days`, `preserve_xattrs`, `preserve_acls`,
`dirty_on_metadata_change`, `created_at`, `updated_at`, `warehouse_copies`, `copies_at`;
`stage_sets`' `id`, `snapshot_id`, `status`, `slice_size`, `compression`, `encrypted`,
`key_fingerprints`, `num_slices`, `total_encrypted_size`, `source_validated_at`,
`staged_at`, `cleaned_at`, `created_at`, `notes`, `origin`; `stage_slices`' `id`,
`stage_set_id`, `slice_number`, `size_bytes`, `encrypted_bytes`, `sha256_plain`,
`sha256_encrypted`, `staging_path`, `released_at`; `writes`' `id`, `stage_set_id`,
`snapshot_id`, `volume_id`, `status`, `write_verified`, `started_at`, `completed_at`, `notes`, `created_at`,
`session_dir`; `restores`' `id`, `contact_id`, `volume_id`, `volume_label`, `unit_id`,
`unit_name`, `version`, `kind`, `file_path`, `destination`, `started_at`, `finished_at`,
`outcome`, `error`, `slices_read`, `bytes_restored`, `files_restored`, `tapectl_version`;
the report table's `id`, `captured_at`, `stage_set_id`, `unit_name`, `snapshot_version`,
`outcome`, `tapectl_version`.

`allow_spanning`, `writes.may_span` and the status `cut` are in the baseline T3.1 makes,
because the code still reads them then; T5.1 removes them with that code (D9).

`writes.eot_recovery` and `writes.sacrificed_slice_id` go (ADR-0012 item 295): they
belonged to Layout 2's end-of-tape salvage, which was rejected. T3.1 removes the model
fields and the one insert that still writes them.

### A.3 New (4)

- **`stage_files`**, the file table (D4, D9; item 265): `stage_set_id` (the staging,
  deleted with it), `seq` (the member's place in the stream, from 0), `kind`, `slice`,
  `path_id` (into `paths`; no path text is stored twice), `size`, `sha256` (32 raw bytes,
  NULL where the text has `-`), `start`, `end`, `link_path_id` (NULL but for kind `h`).
  Primary key `(stage_set_id, seq)`; an index on `(stage_set_id, path_id)`. It outlives the
  release of the staging's slices.
- **`stage_ids`**, the id map (D5, D9; items 272, 277): `stage_set_id`, `kind` (`u` or
  `g`), `id`, `name` (NULL where the host knew none). Primary key `(stage_set_id, kind,
  id)`. It outlives the release of the staging's slices.
- **`snapshot_left_out`** (D14, #542): `snapshot_id`, `seq`, `reason` (`pattern` or
  `socket`), `pattern` (NULL for a socket), `path` (text, escaped as the index is), `kind`
  (`file` or `folder`), `files` and `bytes` (what was under a folder; 1 and the file's
  size for a file). Primary key `(snapshot_id, seq)`.
- **`drills`** (D18, item 247): `id`, `recorded_at`, `volume_id`, `script_sha256`,
  `tar_version`, `age_version`, `note`.

### A.4 The on-tape `catalog.db` (§1.4; item 294)

Exactly the tables `catalog rebuild` reads (`db::ontape_catalog`, generation 3), plus
`stage_files`, `stage_ids` and `snapshot_left_out`, and nothing else. The columns and the table
marked 2.5.0 are absent from every tape written before it; a reader takes one the file lacks as
"not recorded" (§1.4):

| Table | Columns |
|---|---|
| `tenants` | `id`, `name` |
| `units` | `id`, `uuid`, `name`, `tenant_id`, `status` |
| `snapshots` | `id`, `unit_id`, `version`, `snapshot_type`, `source_path`, `total_size`, `file_count`; 2.5.0: `taken_at`, `left_out_recorded` (0 or 1) |
| `snapshot_left_out` (2.5.0) | as A.3, for the versions here whose `left_out_recorded` is 1 |
| `stage_sets` | `id`, `snapshot_id`, `slice_size`, `num_slices`, `stream_bytes` (1.x `total_dar_size`, renamed by D11), `total_encrypted_size`, `key_fingerprints`, `compression`, `compression_level`, `tar_version`; 2.5.0: `staged_at`, `tapectl_version`, `tar_command`, `decrypt_proof` (a JSON array of public keys) |
| `stage_slices` | `id`, `stage_set_id`, `slice_number`, `size_bytes`, `encrypted_bytes`, `sha256_plain`, `sha256_encrypted`, `continues` |
| `paths` | `id`, `unit_id`, `path` |
| `file_versions` | `snapshot_id`, `path_id`, `kind` (0 dir, 1 regular, 2 symlink, 3 special), `size_bytes`, `mtime_ns`, `sha256` (32 bytes or NULL), `link_target`; primary key `(snapshot_id, path_id)`, `WITHOUT ROWID` |
| `stage_files` | as A.3, for the stagings this tape holds a slice of |
| `stage_ids` | as A.3, for the same stagings |

`file_versions.mtime_ns` is Unix time in nanoseconds. From 2.5.0 its value has the
fraction the source's filesystem keeps; 2.4.0 and before wrote the same column in whole
seconds. A reader takes a whole-second value and one inside that second as the same time.

`paths` has no `UNIQUE(unit_id, path)` index, no full-text index and no triggers. Layout
2's generation-1 and generation-2 `files` table is not carried (item 258(d)).

The on-tape `stage_sets` and `stage_slices` carry the columns the main catalog gains
(`compression`, `compression_level`, `tar_version`, `continues`), so that a rebuild reads
every fact of a staging from this one file (ADR-0012 item 295). The MANIFEST still states
`compression`, `tar_version` and `continues` (§1.9), for the heir.

### A.5 Migration 002 (2.5.0)

The first numbered migration. A.1 to A.3 describe the baseline, which stays as it is; 002
(`src/db/migrations/002_marks_and_floors.sql`) then changes the main catalog so. It rebuilds no
table and changes no kept row. The on-tape `catalog.db` carries the `snapshots` and `stage_sets`
columns below from the same release (A.4).

| | |
|---|---|
| New table | `pending_marks`: what waits for the operator (an import not settled, the volumes it brought back, a version a rebuild could not take as the catalog's) |
| New columns | `encryption_keys.secret_on_host`; `snapshots.taken_at`, `snapshots.left_out_recorded`; `stage_sets.tapectl_version`, `stage_sets.decrypt_proof`. In a row from before, each reads "not recorded" (NULL, or 0 for `left_out_recorded`) |
| Held by the schema | one operator tenant; one escrow key; one open mount a cartridge; a volume label that is one name |
| Gone | `pending_rewrites`, `pending_rewrite_sets` (`volume rewrite` left in 2.5.0). An unfinished rewrite's row becomes an `events` row, `rewrite_left_unfinished` |

A catalog that already breaks one of the four rules is refused by name and left at schema 1.

## Appendix B. #562's rules, each with the section that carries it

| Rule (#562) | Section |
|---|---|
| The file list is NUL-separated, `--null --verbatim-files-from`, names prefixed `./` | §3.1 |
| `--pax-option=exthdr.name=%d/PaxHeaders/%f` is fixed | §3.1 |
| No pin and no fixture holds data-zone bytes made by one tar version against another's | §3.1 |
| An ACL is stored once | §3.1 (the text record, T0.1) |
| tar's exit 1 and exit 2 refuse the stage, and tapectl's own before-and-after check decides | §3.2 |
| A stream hash that differs from the version's recorded sha256 is refused, but for the unit dotfile | §3.2 |
| The seccomp filter of #441 goes | §9 |
| `slice_size` is a multiple of 512 | §3.3 |
| A row states where the member starts and ends; a member starts at its first extension header | §1.6, §3.2 |
| The size comes from the pax `size` record when there is one | §3.2 |
| The stream's members are the snapshot's list, in order, with those sizes | §3.2 |
| Rows are in stream order; a folder is two ranges | §1.6 |
| Every tape whose plan holds a slice of a staging carries that staging's whole table | §1.6 |
| The table is part of what the seal withdraws; "this tape holds F" | §1.6, §5.1 |
| A hard link's row, its check and its repair | §1.6, §3.1, §7.1, §7.2 |
| `index/paths.tsv` states no sha256 for the unit dotfile | §1.5 |
| Each range is its own pipeline | superseded by item 283 for whole slices (§7.4); kept for a member cut out by its offsets (§7.2 "One file") |
| A slice that fails ends that tar run; the next starts after it | amended by item 283: a bad slice of whole members is left out and the run goes on; only a bad piece of a long member's run ends the run (§7.4) |
| busybox tar restores no xattr, no ACL and no sub-second time; File 1 says which tars restore what | §7.3, §7.5 |
| Rule S2, rule 6 and `may_end_early` restated without the `short-seal` entry | §5 (S2), §1.2 rule 6, §1.8 |
| The magic and the layout version both move; a Layout 3 File 0 carries nothing a Layout 2 script could follow | §1.1, §1.2 |
| The upgrade tool's harness has no 2.x predecessor until a second 2.x release exists | not a format rule: the plan's T3.4 |
