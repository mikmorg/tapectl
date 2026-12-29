# Threat model, device boundaries, power, and how the format grows

Issue #394, from the external architecture review of 2026-10-04. The design
choices that review raised are sound, but several were written down nowhere.
This document states them. It decides nothing new: every rule here is either
code that already exists (cited) or a CTO ruling already recorded in ADR-0012
(cited by amendment and item). If a statement here and the code disagree, the
code is the bug report and this document the claim to test it against.
ADR-0012 cites this document (amendment 2026-10-07, item 17).

The normative byte format is `volume-format-v2.md`; the session state machine
is `layout-session.md`. This document sits beside them and refers to both.

## 1. Who the adversary is, and is not

tapectl protects an individual's personal archive against **loss, decay and
inheritance**: a disk dies, a cartridge rots, a house burns, the operator dies
and an heir has to read the tapes. It is not built against a state adversary
or against someone who holds a cartridge and wants to rewrite it undetectably.
ADR-0012 (amendment 2026-10-06, item 8) accepted this explicitly when it kept
encryption X25519-only: "the media are in the operator's physical custody,
the data is personal, and the threat model is loss and inheritance". The same
item named when to revisit it: if a cartridge's custody ever leaves the
operator's control.

**From 2.2.0 every key is post-quantum** (item 336, 2026-12-07, superseding item
8's X25519-only): each file's key is wrapped for age's `mlkem768x25519`
recipients, the hybrid of ML-KEM-768 and X25519 (age ≥ 1.3, the age crate
0.13). The reason is the archive's lifetime, not a new adversary: a tape is
meant to be read for decades, and a ciphertext recorded today can be kept until
a quantum computer can break X25519 ("harvest now, decrypt later"). The hybrid
keeps X25519's classical strength as its floor, so it is no weaker than item 8's
choice if ML-KEM falls. The implementation (the age crate's `pq` module and its
dependencies) has had no independent audit; item 336 records that and its
proofs (the C2SP CCTV vectors through tapectl's own decrypt paths, and the real
Go age ≥ 1.3 decrypting tapectl's files). From 2.5.0 every staged slice is also
decrypted before it is kept, and its header opened with each secret key file on
the host; the escrow key's part of the header is proved only by the paper key
(the drill, or a `catalog rebuild` with it). Tapes 2.0 and 2.1 wrote stay X25519,
and 2.2.0 still reads them; a 2.x home is not carried forward (item 337).

| Party | Has | tapectl's stance |
|---|---|---|
| The operator | the catalog, every key, the cartridges | trusted |
| An heir | a cartridge, the Heir Kit (escrow secret, catalog copy) | trusted; must be able to restore with `mt`, `dd`, `age`, `dar`, `tar` (and the coreutils File 1 lists) and no tapectl |
| A tenant | their own key files | trusted for their own data only; tenant isolation (below) |
| Someone who finds or steals a cartridge | the tape, nothing else | must learn nothing about content |
| Someone who can rewrite a cartridge and put it back | the tape, write access to it | **out of scope** for authenticity; see §1.2 |

### 1.1 Confidentiality: what a tape shows without a key

Settled by the isolation invariant (`volume-format-v2.md` §2): no plaintext file
on a tape reveals file names, tenant or unit names, plaintext-content hashes or
key fingerprints. The plaintext zones (File 0's ID thunk, File 1's guide,
File 2's RESTORE.sh, File 3's front index, the seal marker) carry the label,
the layout, per-file on-tape sizes and per-file **ciphertext** hashes, and
nothing a tenant can be identified by. What they do give away is counted, not
named: how many tenants share the tape (one `tenant_envelope` per tenant, and
one `tenant_envelope_backup` copying it), how
many slices, and how big each file is. The review's claim that tenant names
appear in plaintext is false: a `tenant_envelope` entry in the front index is
labelled only by its kind, and a tenant is found by age trial-decryption, not
by a name (`keys-and-recovery.md`, "Who can open what on a tape").
Which test proves what (corrected 2026-10-15): `tests/mhvtl_e2e.rs`
(`mhvtl_no_plaintext_tenant_metadata`) and the mhvtl gate's leak-scan leg scan
a real volume's raw bytes for tenant names, unit names, file names and
plaintext hashes, with a planted name as the positive control;
`tests/tenant_isolation.rs` pins the key boundary (a tenant key cannot open
another tenant's ciphertext) without any tape; `scripts/plaintext-scan.sh`
scans the staging device's image, not a tape, for plaintext that staging
must never write. No ungated test scans tape bytes, and no scan looks for key
fingerprints or `age1…` strings, though the invariant names them
(`volume-format-v2.md` §2); the 2026-10-15 review filed that gap.

### 1.2 Integrity is not authenticity

Two different properties, and tapectl gives the first, not the second.

**Integrity: damage is detected.** The front index's `sha256_encrypted` per
file and the seal marker's `front_index_sha256` form a keyless chain
(`volume-format-v2.md` §4): anyone with `dd` and `sha256sum` can prove every
byte of a tape is what was written. Confirm, `volume verify` and RESTORE.sh's
`--verify` walk exactly that chain. Bit rot, a truncated write, a misread
block, a tape whose end was lost: all of them break the chain, and the chain
says where.

**The chain is unkeyed, so it does not detect a deliberate rewrite.** Every
hash on the tape is a plain SHA-256 of bytes on the same tape. Someone who can
write the cartridge can replace a file and rewrite the front index and the
seal marker with matching hashes, and the chain will verify. The seal marker
is a structural assertion ("every file before me is present; this volume is
sealed"), not a signature. Nothing on a tape is signed.

What does detect tampering with **content** is age's authenticated
encryption: each slice and envelope is ChaCha20-Poly1305 in 64 KiB chunks
under a header MAC, so a modified ciphertext fails to decrypt. That protects
against changing bytes, not against substitution: age authenticates the
payload to the holder of the file key, not the sender, so anyone who knows a
recipient's **public** key can encrypt a different archive to it and put that
on the tape. The only anchors outside the tape are the catalog (each staged
slice's ciphertext hash, as staged) and its copies: `db backup` and the Heir
Kit's encrypted `catalog.db.age`. The operator envelope's catalog snapshot on
every tape is itself on the tape, so it is only as good as the tape.

Which checks use which anchor:

- **Confirm**, at the end of a write, compares what it reads back against the
  session's own Layout — the catalog's record of what it just wrote.
- **`volume verify`** rebuilds the map from the tape's own File 3 and walks
  the on-tape chain (`write::volume_verify`), so it proves the tape is
  internally consistent and undamaged; it does not compare against the
  catalog's hashes, and a consistent rewrite passes it.
- **RESTORE.sh `--verify`** walks the same on-tape chain, with no catalog.

A check of a tape's front index against the catalog's recorded hashes would
detect a rewrite of any tape this catalog wrote; no command does that today.
Under this threat model it is not needed, and it is noted here so the gap is
a known one.

What an altered plaintext zone can do, and cannot:

- **Can** misdirect: a rewritten front index can point a reader at the wrong
  file, hide a file, or claim a size that cuts a slice short. The effect is a
  failed or refused restore, never a silent mix-up of tenants' data: the
  tenant envelope a key opens names that tenant's own slices, and decryption
  authenticates each one.
- **Can** replace RESTORE.sh, the one piece of code on the tape an heir is
  told to run. Under this threat model that is accepted: whoever can rewrite
  the tape can also destroy it. An heir who doubts a tape can read RESTORE.sh
  before running it (it is plain text), or use the RESTORE.sh of another
  cartridge of the same version.
- **Cannot** reveal content, or make a key open another tenant's data.
- **Cannot** make tapectl write over a sealed volume: ADR-0003's refusals come
  from the catalog's recorded seal (`volumes.sealed_at`), not only from what
  the tape says (`volume_write`'s fact checks).

If custody ever widens beyond the operator (a warehouse copy that could be
swapped, a courier), the remedy is a signature over the seal marker with a
key that never goes on tape; that is a format change (a `requires` feature,
§4) and a CTO decision, not something to add quietly.

## 2. The st / SG boundary

tapectl talks to a drive through two kernel interfaces, and keeps them apart
on purpose.

**The st driver (`/dev/nstN`, `src/tape/ioctl.rs`) does all data I/O and every
movement of the medium.** Reads and writes in fixed 512 KiB blocks, filemarks,
rewinds, spaces and the unload (`drive eject`, 1.1.1: `MTOFFL`, issued in one
place and pinned by a test) are all `MTIOCTOP` ioctls and `read`/`write` on
the st node, so the st driver's own position accounting (file and block
number) is always the result of tapectl's own commands. `TapeDevice::open` and
`open_read` set the block size (`MTSETBLK`) on every open that moves data, so
a block size left behind by another program never applies; the opens that
move none (the non-blocking status read behind `drive status`, the unload,
the density probe) leave it alone. The one other kernel-facing mechanism is
the seccomp filter installed in the `dar -c` child (#441), which neutralises
dar's `fadvise` and touches no device.

**SCSI generic (`/dev/sgN`) is used to ask the drive and the cartridge
questions**, through three sg3-utils tools, **and to set one mode page**, through
two more (1.7.2, #388; ADR-0012 item 163), **and to ask the drive's position and
its log pages**, through two pinned raw commands (1.8.0, ADR-0012 item 185; #619,
item 332), and no others:

| Tool | SCSI command | Used for |
|---|---|---|
| `sg_inq` | INQUIRY (standard, and the unit-serial VPD page 0x80) | the drive's identity (`tape::drive_identity`), and the identity header of a health record (`tape::log_pages::inquiry_header`) |
| `sg_logs` | none: `--in=FILE --raw --pdt=1`, the offline decode of a page already read, with no device (since #619; it read the pages before) | decoding the health and error-counter pages (`tape::log_pages`, `tape::health`) |
| `sg_read_attr` | READ ATTRIBUTE | the cartridge's MAM: medium serial, density, load count (`tape::mam`) |
| `sg_modes` | MODE SENSE of the Control Data Protection page (0Ah/F0h), current values | reading the Logical Block Protection page (`tape::lbp`) |
| `sg_wr_mode` | MODE SENSE, then MODE SELECT, of page 0Ah/F0h only, no block descriptor, PS clear, never `--save` | arming and clearing Logical Block Protection (`tape::lbp`) |
| `sg_raw` | READ POSITION (34h), short form (service action 00h): `sg_raw -b -r 20 -t 300 <sg> 34 00 00 00 00 00 00 00 00 00`; and TEST UNIT READY (00h), six zero bytes, `sg_raw <sg> 00 00 00 00 00 00`, only after the cartridge-chip read failed (item 353 Q62); and LOG SENSE (4Dh) of one page, cumulative values: `sg_raw -b -r 65532 -t 60 <sg> 4d 00 <40h\|page> 00 00 00 00 ff fc 00` (item 332), never LOG SELECT (4Ch), which would clear counters. Never `-R` and never another CDB | where the drive stands after it refused a block with LBP armed (item 174's retry; `tape::lbp::read_position_argv`), on the armed page's own sg node; the drive's health and error-counter pages, read once per contact (`tape::log_pages::SgLogs::read_argv`; sg3-utils 1.48's `sg_logs --raw` no longer writes the page the drive returned, #619) |

None of them moves the medium, so the st driver's position cannot drift
underneath them. The three asking tools and READ POSITION change no state at all; `sg_wr_mode`
changes exactly one thing, the Control Data Protection page, and never saves
it, so a power cycle always clears it. tapectl never sends a WRITE ATTRIBUTE,
a MODE SELECT of any page but 0Ah/F0h, a LOAD/UNLOAD, a LOG SELECT, or any raw
CDB over SG but that READ POSITION, TEST UNIT READY and LOG SENSE, and never runs `mt` itself (the operator's tool;
the lifecycle suite and the acceptance scripts use it, and so does `tapectl rehearse`, which
starts that suite; see below).

READ POSITION is sent raw because st cannot ask it on the production drive.
st's `MTIOCPOS` sends the vendor-specific form (service action 01h) unless
st's `scsi2logical` option is set, which needs CAP_SYS_ADMIN, and home2's HP
LTO-6 refuses that form at every position (`Invalid field in cdb`, kernel log,
2026-10-28). No sg3-utils tool of its own sends READ POSITION. The node must
be opened read-write, because the sg layer refuses the command on a read-only
open. While the page is armed, `TapeDevice::logical_position` asks this command
and never `MTIOCPOS`. `tests/sg_boundary.rs` pins
both sets — the `sg_*` tools the source names and every program the binary
starts (dar, `bash -n` over RESTORE.sh, `systemctl`, and the six above, and
`sh -c` over the operator's own `snapshot_command` / `release_command` of a
`[[collections]]` table (ADR-0012 2026-10-16 item 75): the operator's command
line, run as the user tapectl runs as, given the collection's name and root and
the snapshot's path and no device; `<FILE> --version` over the static
tapectl handed to `key escrow-kit --static-binary`, ADR-0012 item 234; and, from the
2.0.0 build, GNU tar, the Layout 3 writer (`src/tar/mod.rs`): the archive of a unit's
listed files written to a pipe, `--version`, and the floor probe's one-file archive in a
scratch directory, with standard input null and no device; and `tar --version` and
`age --version` over `drill record` (#548, D18), whose first lines the drill's row keeps,
with standard input null and no device; and, from 2.2.0, `age --version` and
`age-keygen --version` over `setup`'s tool check, found on PATH, with standard input null
and no device, ADR-0012 item 336; and, from 2.6.0, the programs of the guided setup and of
the rehearsal, below) — and the exact LOG SENSE argument list, the
`sg_logs` decode's, the two page argument lists and the READ POSITION argument list: a new
SG tool, a new program, a LOG SELECT, a saving or other-page flag on the page tools, or any
other CDB or flag on `sg_raw` fails it.

**What the guided setup starts (2.6.0; ADR-0012 item 372).** `tapectl setup --system` is run
by an operator who has sudo, and refuses root. `src/setup/system/host.rs` is its one way to
the machine; `tests/sg_boundary.rs` pins that one spawn, and a test in `host.rs` that no
other file of the setup starts a program. Every argument is passed as it is, never through a
shell. Three kinds of line go through it:

- **As root, `sudo <program> …`.** To change something: `install`, `mkdir`, `chown`, `chmod`,
  `rm`, `usermod`, `setfacl`, `visudo`, `runuser` (to the service user) and `systemctl`. The lines are shown whole and asked
  about first. To look, and only that: `cat`, `stat`, `ls`, `getfacl`, and `find` without any
  action that deletes, runs or writes.
- **As the service user, `sudo -u tapectl … tapectl …`:** everything that opens the catalog,
  the keys or the config, so none of it runs as root. A command that prints a secret is given
  the terminal itself, and the setup's record of the run does not hold it.
- **As the operator:** `findmnt`, `id`, `systemctl is-active` and the like, which change
  nothing.

None of them moves the medium or speaks SCSI.

**What the rehearsal starts.** `tapectl rehearse` (`src/rehearse.rs`) starts `sg_read_attr`,
to read the cartridge's serial from its chip, and `bash` on the lifecycle suite, which
**erases** the one cartridge whose serial was typed. The suite moves the tape through `mt`,
`dd` and the tapectl it is handed, while the process that started it holds the drive's lock.
It is given an empty environment but for named variables, throwaway homes, and nothing that
could name the archive. On a host with a service user it runs as that user, and the drive
poll's timer is stopped and started again by `systemctl` through sudo.

**What the operators' sudo rule allows.** Step 1 of the setup asks, and after a yes writes one line,
`%tapectl-ops ALL=(tapectl) NOPASSWD: /usr/bin/tapectl`. It gives a member of that group
**everything tapectl can do as the service user, with no password**: read every unit's file
names, export the private keys, restore any tenant's data, erase a cartridge. The rule names one program, but that program starts the tar
its config names, and a member can name any file there (`config set tar.binary FILE`), so a
member can in effect run any program as the service user. It gives nothing as root. So membership of `tapectl-ops` is
trust in the whole archive: tenant isolation is a property of the tapes, not of this host.
Without the group the same commands need the person's own sudo and its password. `setup
--system` itself needs that full sudo; the rule is not enough for it.

**The page's life (item 164).** `TapeDevice::open`/`open_read` arm the page
right after st's exclusive open succeeds — so another process can never be
doing data I/O on the drive while it is armed — through the sg node the kernel
binds to the st node just opened (sysfs), never one named in config: a MODE
SELECT on the wrong node would arm another drive. The device's `Drop` clears
it before the st descriptor closes: first a synchronous filemark when the last
st operation was a block write, which also flushes the drive's buffer under
the page that wrote it, then the page put back as found, read back to check.
An open that finds the page already armed (a crashed or killed tapectl, a
hand-run `sg_wr_mode`) names it and clears it. A second signal, a SIGKILL or a
crash leaves it armed until the next tapectl tape command or a power cycle;
in between, another program's read of the drive (RESTORE.sh, `dd`) fails with
EIO, never wrong data. A drive or host that cannot take the page is written
without it, once warned and recorded (item 165).

**What LBP covers, and what it does not.** On a write, from tapectl's device
buffer (the CRC is computed on the tape-writer thread, over the block as
`write(2)` sends it) to the drive, which refuses a block whose CRC does not
match before writing it (item 174 retries once, in place). The refusal is
reported late, a few blocks after the bad one, so a session that saw one
confirms in full before its tape counts (item 186). On a read with
LBP_R, from the drive back to tapectl. Not covered: the one in-process copy
from the write pipeline's hashed buffer into the device buffer (the readback
covers it); an all-zero block with an all-zero CRC, which is valid under the
code's seed 0 and linearity, so a fault that zeroes a whole buffer passes it
(the sha256 checks catch it); and the cartridge reading back cold, which only
a full readback proves (`no_full_verify` stays, item 161).

**Filemarks.** Every file of a volume ends with an *immediate* filemark
(`MTWEOFI`: queued, returns at once), so the drive keeps streaming between
files. The seal marker, the last file, ends with a *synchronous* filemark
(`MTWEOF`, WRITE FILEMARKS with IMMED=0), which does not return until the
drive has written everything in its buffer, the seal marker included, to the
medium (`store.rs`'s `execute(…, sync)`: `sync` is true for the seal marker
only — `session::ReadyToSeal::seal` is its one caller with `true`, pinned by
`session.rs`'s test `only_the_seal_marker_is_written_with_a_synchronous_filemark`
over the MemStore's `syncs` record). The catalog records the seal
(`volumes.sealed_at`, `write.rs`) only after that call returns.

## 3. Power: the baseline

ADR-0012 (amendment 2026-10-06, item 14): **no explicit SCSI SYNCHRONIZE
CACHE**. The seal is written with a synchronous filemark (`MTWEOF`), which
flushes the drive's buffer to the medium before the catalog records the seal;
a separate flush command would add nothing.

What each failure costs:

| When the power goes | On the tape | In the catalog | Recovery |
|---|---|---|---|
| During staging | nothing | a stage set not finished | re-run `stage create`; the startup sweep marks the set failed, and `staging clean` reclaims its slices, the catalogue directory of a set never staged, and `<home>/tmp` entries whose newest file is a day old (#465) |
| During the write, before the seal | an unsealed tape: the files written so far, no seal marker | the session `in_progress`, swept to `interrupted` on the next open | `volume resume` continues from the frozen staging files after checking File 0's identity and that no seal marker is present (`layout-session.md`, Resume) |
| After the seal, before or during confirm | a sealed tape | `sealed_at` recorded, the session `interrupted` (in the instant between the filemark returning and that record, not yet recorded) | `volume resume` re-confirms it; the seal is never written twice (ADR-0012, 2026-09-21). With the record missing, resume finds this session's own seal on the tape (label, uuid and position all matching) and re-confirms the same way |
| After the seal, with the catalog lost (restored from a backup older than the write) | a sealed tape | no record of the write | `catalog rebuild --from-volume`, a full `volume verify`, then `volume resume` adopts the volume as sealed when the tape's slices are the ones the restored catalog staged (#360, ADR-0012 2026-09-29 later). A backup older than the staging cannot vouch for the slices; back up the catalog at the end of every write session |

The baseline for a write host is therefore **a UPS** that carries the host
and the drive long enough for a clean shutdown (systemd's SIGTERM now stops a
long run at its next safe point, issue #404), **the catalog on a disk that
survives** (the home device encrypted, ADR-0012 2026-10-06 item 6), and **a
catalog backup after every write session** (`systemctl start
tapectl-backup.service`, `docs/install.md` §7). A power cut is never a reason
to re-initialise a cartridge: resume first.

## 4. How the format grows

Normative in `volume-format-v2.md` §1.2 (ADR-0012, amendment 2026-10-06,
item 15; issue #384). In short: File 0 and the seal marker carry
`layout_version`, a `magic` and, from 1.1.0, a `requires = [...]` list of
features a reader must understand. Every reader (tapectl's and RESTORE.sh)
checks all three and **refuses a tape that needs a feature it does not
know**, naming it, rather than misreading it; a key it does not know is
ignored unless `requires` names it; a key's meaning never changes. RESTORE.sh
finds the seal by spacing to end of data and stepping back, File 0's pointer
being a cross-check; tapectl's own chain walk takes the seal's position from
the catalog's Layout, authoritative for a tape this catalog wrote
(`volume-format-v2.md` §1.2, rule 6). A change that no `requires` can fence
bumps `layout_version` and `magic`. An heir is covered regardless: every tape
carries the RESTORE.sh of the tapectl that wrote it.

## 5. One cartridge, one recovery unit

Each write session writes one cartridge, and each cartridge is complete in
itself: its own guide, RESTORE.sh, front index, envelopes, slices and seal. No
tape needs another to be read, and losing one costs exactly its own copies.

`collection plan` refuses a unit larger than the per-tape budget
(`collection::selector::OversizedUnit`). The same refusal at `stage create`
is built (#395, ADR-0012 2026-10-06 item 17): `staging::check_unit_fits_one_tape`
compares the snapshot's source size, before compression, with the largest
configured drive's budget (capacity x fill ceiling, less the reserve) and
refuses before the stage set is created and before dar runs. With no drive
configured nothing is refused there, and `volume write`'s pre-flight capacity
gate is the backstop, before any byte reaches the tape. Planned spanning — the planner splitting a unit's slices across
a named set of cartridges — is designed once any unit passes about half a
cartridge, and §4's mechanism lets it arrive without breaking older readers.
A drive running out mid-unit is not a split: mid-write handover was rejected
(item 9), and a later short seal (#420) writes the cut unit whole to the next
cartridge.

**Units are never split by hand**, and datasets are never "partitioned before
ingestion": manual splitting was ruled out (ADR-0012, amendment 2026-09-30).
If a large unit's re-archiving ever costs too much, the answer is #12's
differential-only shape, underneath the unit.
