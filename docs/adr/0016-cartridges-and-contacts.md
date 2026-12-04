# Cartridges and contacts: identity by chip serial, binding, generation, capacity, and the record of every contact

Status: Accepted, 2026-12-04. A gathering of ruled items; it decides nothing new.

How a cartridge is known, how it is bound to the volume written on it, what its generation and
capacity are and when they are decided, what statuses it passes through, and what tapectl
records each time a drive touches it were ruled in ADR-0010, ADR-0011, ADR-0013 and the
amendments of ADR-0012, each amending the ones before. This record gathers them into one
current decision, so that a reader does not have to read them in order. ADR-0012 is not
edited, and where this record and an item differ, the item wins. Items numbered below 36 are
cited with the date of the amendment that numbers them; the unnumbered amendments are cited by
date and issue.

## Context

Until 2026-09-13 a drive's config block carried the medium's type and capacity, and no
production path knew which cartridge it was writing (ADR-0010, #141). ADR-0010 moved the
generation to the cartridge and made `volume init` bind it; ADR-0011 turned the cartridge
lifecycle into running code; the 2026-09-13 review and the grilling of 2026-09-14 fixed what a
cartridge's identity is (ADR-0012 body); ADR-0013 ruled the forensic record on 2026-09-22.
Layout 3 kept all of it and moved every table into one baseline schema (item 258(b);
`src/db/migrations/001_baseline.sql:352-460`, `:615-790`).

## Decision

**A cartridge is known by the serial its chip reports; a barcode is a label** (ADR-0012 body,
2026-09-14). `cartridges.serial_number` is the identity, written once from a MAM read and never
changed. A serial an operator types (`cartridge register --serial`) lives in
`operator_serial`, a column of its own (2026-09-16 amendment, #197). The lookup matches
`serial_number` first, then a `--cartridge` the operator names, then `operator_serial`, and
only while `serial_number` is unset; once the chip has spoken, `operator_serial` is not
consulted (2026-09-16 amendment; `src/volume/binding.rs:217-260`). A chip serial that
contradicts a named row is refused, naming both values (2026-09-16 amendment). Every
`<CARTRIDGE>` argument takes a barcode or the chip serial (item 208). A cartridge's first
barcode is its first volume's label, at `volume init` and `write --init` and at `catalog
rebuild` alike; `--barcode` names another (items 219, 226). `cartridge relabel` changes it
(ADR-0012 body). File 0 records `cartridge_serial` and `cartridge_identity_source`, `mam` or
`operator`; with no readable serial at init the operator must name the cartridge (ADR-0012
body).

**A cartridge holds volumes; `volume init` binds it** (ADR-0010; ADR-0012 body). The binding
is a `cartridge_volumes` row (`src/db/migrations/001_baseline.sql:414-423`). Binding comes
after the tape-contact check, so a refused write binds and displaces nothing (#154), and
`volume write` re-reads the serial and refuses a cartridge that is not the one init bound
(ADR-0010). When init meets a cartridge still bound to a live volume, and the chip serial
proves it is the same cartridge, the old mount is closed, the old volume becomes `erased`, an
event says why, and a warning names every unit that lost its last copy; nothing is refused
(ADR-0010; `src/volume/binding.rs:1534`). With no readable serial that case is refused, and the
way past is `volume retire` or `cartridge mark-erased` first (ADR-0012 body, #155). A serial
bound to a live sealed volume is not refused when the tape proves blank, and a File 0 read
error with no blank evidence is (item 25 of 2026-10-07, #400). A blank cartridge needs no
`--force` at init when its blankness is proven: the chip reads zero MiB ever written, or this
catalog's `cartridge erase` proved it blank and no write contact followed (item 57;
`src/volume/binding.rs:720`). `drive eject` never closes a mount: `unmounted_at` is for
displacement alone (item 61; `src/cli/drive.rs:1692`). Two copies on volumes of one cartridge
are one copy (item 26 of 2026-10-07).

**Generation is a property of the cartridge** (ADR-0010). A drive declares the generation it
writes natively; the medium's generation is detected at `volume init` from MAM's medium density
code, then MAM's format density code, then the `st` density register, and only when none
answers from `--generation`, a serial-matched row, or the drive's own generation, in that order
(ADR-0010; `src/tape/media_detect.rs:5-13`, `:489-520`). A `--generation` that contradicts a
detected code is an error (`src/tape/media_detect.rs:496-507`). A drive that cannot write the
detected generation is refused at every write contact, and one that cannot read it at every
read contact, before the store opens; `--force` does not pass it (ADR-0010, 2026-09-16
amendment, #166; `src/tape/media_detect.rs:641`, `:654`). The flag is `--generation`
everywhere (ADR-0012 body). `cartridge edit --generation` corrects a wrong generation, Tier 1
(ADR-0012 body). LTO-5 written from home2's LTO-6 drive was ruled possible, and its real-drive
evidence is deferred until the CTO asks (item 120).

**Capacity is decided once, at `volume init`** (ADR-0010). It is the drive's
`capacity_override` (for a drive that lies, as mhvtl does), else the bound cartridge row's
`nominal_capacity`, else the generation table; it is stored in `volumes.capacity_bytes`, and
no later gate reads config for it (ADR-0010; `src/media.rs:300-317`). MAM's reported capacity
is informational (ADR-0010). Cartridge capacities are decimal, as marketed; data sizes are
binary (ADR-0012 body; item 212). `volume plan` and `collection plan` estimate from
`--generation` or the drive's generation and never open the device; init still decides
(item 214). A drive profile sets drive-level keys only (`fill_ceiling`,
`post_warning_bytes`), and capacity stays the cartridge's (item 97). The fill ceiling defaults
to 97% of the volume's capacity (item 16 of 2026-10-06; item 3 of 2026-10-07;
`src/config.rs:502`).

**A cartridge's status is its fitness; its place is a location** (ADR-0011). The statuses are
`available`, `in_use`, `pending_erase` and `retired_permanent`
(`src/db/migrations/001_baseline.sql:360-362`). `volume init` takes a cartridge to `in_use`;
retiring the last live volume on it, or compaction's finish, takes it to `pending_erase`;
`cartridge mark-erased` returns it to `available` and marks its volumes `erased`; `cartridge
retire` takes it to `retired_permanent` and retires its volumes in the same transaction, and
`cartridge unretire` reverses that (ADR-0011; ADR-0012 body; `src/cli/operations.rs:2069-2129`,
`:2580`, `:2615-2647`). A retired cartridge is never bound by `volume init` (ADR-0011;
`src/volume/binding.rs:952`). `offsite` is not a status: `cartridge move` and `volume move` set
the cartridge's location and its volumes' together, and a bound volume takes its cartridge's
location (ADR-0011). The floors these commands meet, and `volume unretire`, are the retire
family's (items 310, 316, 326, 331), gathered after R3 (item 319).

**`cartridge erase` overwrites with careful verification** (items 51, 52, 316). It identifies
the medium read-only, cross-checks the catalog by uuid and serial, refuses a volume the catalog
has not given up, asks for the label just read from the tape to be typed (`--confirm-label`
unattended; `--yes` never suffices), erases (short by default, `--long` for a cartridge that
leaves the operator's hands), reads back to prove File 0 blank and the serial unchanged, and
records it (items 51, 52; `src/volume/erase.rs:1-60`). Before the typed label it names each
version on the tape that has no other copy now, and says so when the catalog does not hold a
sealed tape's volume (item 316). With File 0 damaged, the label is the one the seal names
(item 326's readings; `src/volume/erase.rs:30-33`). A Layout 2 tape is known by its File 0
label and never written over without `cartridge erase` and the typed label (item 269). A
cleaning cartridge is its own table, its uses counted from events (item 60).

**A contact is the spine of the record** (ADR-0013). Every reading belongs to a contact: one
drive, one cartridge (unset before it is identified), what it was for, when it opened and
closed, and how it ended (ADR-0013 §2; `src/db/migrations/001_baseline.sql:628-655`). A
`drives` table names each drive, and every record takes a key to it (ADR-0013 §1). A
`health_logs` row is a child of its contact, and its volume may be unset for a drive-only
reading (ADR-0013 §3). Each journal row points at its contact and records the build that wrote
it (ADR-0013 §5, §7). The operation vocabulary is free text, pinned by a test (ADR-0013 §4).

**Everything the hardware says is journalled verbatim, once per contact** (ADR-0013). Each log
page is read at most once per contact, its raw bytes are journalled, and every consumer reads
the journal, so a page that clears when read is never lost (ADR-0013, "Two hazards"). Every
contact takes one post-command sweep, `volume init` and `drive eject` included (ADR-0013
amendments of 2026-09-23 and 2026-10-15; the reading kinds are pinned at
`src/tape/health.rs:1310`). A figure read from MAM is stored as the raw integer
with its unit (ADR-0013). Each page is one `sg_raw` LOG SENSE, and a response for another page
is not a reading (item 332, amending item 185; `src/tape/log_pages.rs:93`). Journals, logs and
stage reports are never pruned (items 13 and 28 of 2026-10-07). The chip's and the drive's wear
figures stay in the journal and are not copied into `cartridges` (item 35 of 2026-10-07).

**Drive health is read on a schedule, and wear is warned of, not scored** (item 29 of
2026-10-07; item 11 of 2026-10-06). `drive poll` reads the health pages, and the chip when a
cartridge is loaded, through the SCSI generic node only, never moving tape; it takes the drive
lock without waiting and exits 75 when a command holds the drive (`src/cli/drive.rs:115-117`);
a daily timer runs it with access to `/dev/sg*` alone (item 29 of 2026-10-07;
`contrib/systemd/tapectl-drive-poll.service:51`, `tapectl-drive-poll.timer`). `volume write`'s
pre-flight and `cartridge info` warn of a worn cartridge, with no health-score formula (item 11
of 2026-10-06; `src/volume/write.rs:1595`; `src/cli/cartridge.rs:788`). There is no `scrub`:
`volume verify` records corrected read errors as a `verify_read_errors` event, and `audit`
flags a cartridge whose rate climbs above an absolute floor of 1 corrected error per GiB
(item 12 of 2026-10-06; items 5 and 7 of 2026-10-07; `src/tape/read_errors.rs:108`). The rate
assumes page 0x03 clears at load, and every reading checks it (item 6 of 2026-10-07; ADR-0013
amendment of 2026-10-15).

## Consequences

- A tape is writable before it has a sticker, and its identity survives a relabel.
- A cartridge carried to a drive that cannot read or write its generation is refused before the
  drive moves.
- `cartridge info` and `cartridge journal` answer "is it the drive or the tape?" from rows
  that name both.
- A command killed before it finishes takes no sweep; that gap is known and not repaired by
  guessing (ADR-0013, amendment of 2026-09-23).

## Open, by the items

- A fitted per-cartridge wear allowance is put to the CTO when the data supports it; until then
  the fill ceiling stays at 97% and wear is a warning (item 98).
- LTO-5 written from the LTO-6 drive has no real-drive evidence yet (item 120).

## Items gathered

ADR-0010, ADR-0011, ADR-0013 with its amendments. ADR-0012: the body (2026-09-14) and its
amendment of 2026-09-16 (#197); items 11 and 12 of 2026-10-06; items 3, 5, 6, 7, 13, 25, 26,
28, 29 and 35 of 2026-10-07; items 51, 52, 57, 60, 61, 97, 98, 120, 185, 208, 212, 214,
219, 226, 258(b), 269, 316 and 332, with item 326's readings on the erase. Superseded within
ADR-0012 and read only through later items: the original unbound write with a warning (ADR-0010,
by the body), ADR-0011's "mark-erased is the only way back" (by the body), the placeholder
barcode equal to the serial (by items 219 and 226), and item 185's single raw command (by
item 332). ADR-0013 §6's migration numbers are history: the tables are in the one baseline
(item 258(b)).

## Where the code and the rulings differ (for the coordinator)

None found. The rules above that cite a line of code were checked at that line; the rules
that cite only a ruling were not each checked against the code.

Superseded texts: none; ADR-0012 items 11 and 12 of 2026-10-06, 3, 5 to 7, 13, 25, 26, 28, 29
and 35 of 2026-10-07, and 51, 52, 57, 60, 61, 97, 98, 120, 185, 208, 212, 214, 219, 226,
258, 269, 316, 326 and 332 remain the authority.
