# A copy is identical content; a cartridge is known by the serial its chip reports; the retire family's floor is absolute

The media-generation redesign (ADR-0010, ADR-0011) was followed on 2026-09-13 by an
adversarial review — 59 confirmed findings, `docs/audits/2026-09-13-post-redesign-review.md` —
and on 2026-09-14 by a grilling that put every open question to the CTO. Every ruling was
ratified before any production write, with the standing instruction to make
non-backward-compatible changes freely: nothing has been written to a production tape yet, so
this is the last moment a definition can change without a migration of trust. This ADR records
the rulings that are hard to reverse or would surprise a reader of the code. Where the review
found ADR-0010's or ADR-0011's own text wrong, the correction is made *in that ADR*, dated, so
a reader of either never has to know this one exists to learn its text was wrong.

**A copy is identical content, and a unit is as covered as its least-covered live version.**
`policy::coverage::copy_count_expr` counted distinct eligible volumes holding *any* current
snapshot of a unit, so v1 on one tape and v2 on another read as two copies, and at the shipped
`min_copies = 2` `unit mark-tape-only` would green-light deleting the only copy of v2 (#153).
The ruling: *if any data has changed — added or removed — it is a different thing and not a
copy; a copy is identical content.* A unit's copy count is therefore the **minimum over its
current snapshots** of that snapshot's own count, and every derivation (`audit`, the reports,
`mark-tape-only`, the retire family) reads that number. Reclaimable snapshots have been
released by the operator and are not in the minimum. That derivation is only correct if a
snapshot version *is* a content identity, and today it is not: `snapshot create` mints
`MAX(version) + 1` unconditionally, so re-snapshotting an unchanged directory produces a second
version holding identical bytes, which a per-version minimum would count separately — an
under-count, the safe direction, but still wrong. So the same ruling requires that **a version
is minted only when content changed**: `snapshot create` on a unit whose walk matches its latest
current snapshot — by the unit's own `checksum_mode`, the predicate that already decides
*Dirty* — reports the existing version and creates nothing. Two versions of a unit never hold
identical content, and a version number names content.

*Correction 2026-09-17 (issue #206): that last sentence claims more than the rule beside it
delivers, and the gap is now pinned by a test rather than left as an assumption.* The rule is
scoped to **the latest current snapshot**, and the code implements exactly that. It therefore
does not prevent a new version matching an OLDER, superseded one: revert a unit's bytes to a
previous version's and `snapshot create` mints a fresh version holding byte-identical content,
because the only row it compares against is the latest — which differs.
`staging::tests::reverting_to_a_superseded_versions_content_mints_an_identical_sibling`
demonstrates it. So "a version number names content" is true of the live sequence and not of
the full history.

The consequence is bounded and in the safe direction, which is why this is a correction to the
text rather than an emergency: `copy_count_expr`'s minimum is over **current** snapshots, so the
dead sibling is not credited and the fresh version reports the copies it actually has — zero.
The operator is told to write bytes that already sit on a cartridge under a superseded version,
which wastes a cartridge rather than losing data, and every deletion gate stays conservative
because a shortfall blocks. Whether the rule should widen to compare against every live version
— making the original sentence true — is a **decision the CTO has not been asked**, and is
parked on #206 rather than settled here.

**The retire family has an absolute floor, and the code had the tiers inverted.** ADR-0008
puts degraded-but-nonzero coverage in Tier 2 (evidence shown, prompt, `--force`/`--yes`
passes) and zero coverage in Tier 3 (refused, no flag). `volume retire`, `cartridge retire`
and `volume compact-finish` shipped the other way round: they prompted only at zero and let
`--force` through. The ruling restores ADR-0008 as written. Tier 3 fires when the thing being
retired is currently an *eligible* copy — sealed, unquarantined, unretired — of a current
snapshot and is the **last** one; it is defined by what the act removes, so retiring a
quarantined or unsealed volume, which counts as nothing, removes nothing and is not Tier 3.
Under the copy ruling "last one" is per version: a unit with v1 elsewhere and v2 only here has
zero remaining for v2, and that is exactly the case the floor exists for. The escapes are
commands, not flags: make another copy first (`volume read-slices` then `volume write` to
another cartridge, or re-stage from a source that still exists), or release the version with
`snapshot mark-reclaimable`, whose own preconditions apply and whose `--force` is the operator
saying in so many words that the version is given up. The hard case — a tape with read errors
holding the only copy — resolves through `volume verify`: a failed verify quarantines the
volume, it stops counting, and retiring it is then Tier 2 at most. Refusing to retire an
*unverified* sole copy is the point: the catalog saying "one copy, unverified" is true, and
"no copy" for data nobody has tried to read is not.

**A cartridge is known by the serial its chip reports; a barcode is a label.** The CTO's
requirement: a tape must be writable before it has a sticker, and a sticker must be
addable later; identity comes from the medium, with the barcode a fallback only where no
serial can be read. So `cartridges.serial_number` is the identity — written once, from MAM,
and never changed — and `barcode` is a mutable label that `cartridge relabel` changes.
Auto-registration sets the barcode *to* the serial as a placeholder. The tape records its own
identity at init: File 0's `[media]` table keeps `cartridge_serial` and gains
`cartridge_identity_source`, `"mam"` or `"operator"`. When no serial is readable at init the
operator **must** name the cartridge (`--cartridge <barcode>`) and the recorded identity is
that barcode with source `operator`; the former outcome — a volume written unbound with a
warning — no longer exists, because a volume that no cartridge claims is a copy the catalog
cannot place. Corroboration at every later contact follows from that: when the medium and
the bound row both have a serial they must agree, and a different serial is a different
cartridge, refused; a bound row that has no serial yet learns it at that contact, once
(`NULL` → value, never value → value) — unless another row already holds that serial, in
which case the loaded tape *is* that other cartridge and the write is refused; when the
medium reports no serial, `--cartridge` must name the bound row. A File 0 whose identity
source is `operator` is corroborated through the catalog binding, not by comparing its
recorded barcode to the row's — the row may since have been relabelled — and a
`catalog rebuild` from such a tape, with no catalog to consult, registers the cartridge under
that barcode and learns the serial if the drive reads one.

That closes the hole the review found in ADR-0010 (#155). "Binding records a displacement,
it never gates one" rests on two facts: File 0 has already decided consent, *and* the serial
proves the blank tape in the drive is the same cartridge whose volume is being displaced. With
no serial the second fact is missing — a blank tape plus `--cartridge B`, where B is bound to a
live volume, is either B erased or a different tape wearing B's sticker, and tapectl cannot
tell which. That case is refused: `volume retire` (or `cartridge mark-erased`) first, the
operator saying the bytes are gone. With a serial match the displacement is recorded exactly
as ADR-0010 says. Binding is also *ordered* after the tape-contact check, so a refused
`volume write` displaces nothing (#154), and a binding is permanent once its mount is closed.

**Amendment, 2026-09-16 — a typed serial and a chip-read serial are different
facts and live in different columns (#197); and "is this volume a write target"
stops being answered by a status (#199).** Two rulings from the same session,
both prompted by defects found while implementing the above.

*The serial.* `cartridge register --serial` lets an operator type a medium
serial by hand, for pre-registering a cartridge that has not been loaded yet. It
landed in `cartridges.serial_number` — the same column a real MAM read writes —
so the schema could not distinguish an operator's *assertion about* a chip from
what the chip *said*, and no code could either. A typo was then permanent: a MAM
read will not overwrite a recorded serial (write-once, above), `--cartridge` on
the real medium is refused as a different cartridge, and no command edits the
field. Every escape produced a duplicate row or a refusal.

Two shapes were put to the CTO — a `serial_source` provenance flag on the one
column, or a correction command — and both were declined in favour of a third:
**store them in different fields.** `serial_number` remains the identity and is
written *only* from a MAM read, which makes "never overwrite a chip-read serial"
structurally true rather than a rule code must remember; the operator's claim
lives in a new `operator_serial` and is the only one any operator command may
write. The naming follows File 0's existing `cartridge_identity_source` values,
`"mam"` and `"operator"`.

This dissolves the question that was actually asked, which is why it is the
better answer: there is no promote-or-refuse decision when a MAM read arrives,
because the two values never occupy the same slot — the read always writes its
own column and overwrites nothing. What follows is mechanical, not a further
trade-off: `lookup_cartridge` matches `serial_number` first, and falls back to
`operator_serial` only while `serial_number` is NULL, which is what makes
pre-registration work at all; a MAM read that confirms an assertion fills
`serial_number` and the assertion stands as the record of what was claimed; a
MAM read that *contradicts* a named row is refused naming both values — "this
row asserts X, the loaded medium reports Y" — and points at the correction,
exactly the shape `resolve_media` uses for a contradicted generation. Once
`serial_number` is set, `operator_serial` is never consulted again: the chip has
spoken. `cartridge info` shows both, labelled.

*The write target.* `policy::coverage::is_write_target` was `status ==
"initialized"`, and `catalog rebuild --from-volume` landing on a pre-existing
`initialized` row leaves the status alone (deliberately — overwriting an
operator's `quarantined` would destroy a fact a failed verify established). So a
rebuild could attach a whole tape's contents to a row that the catalog still
called a write target. Bytes were never at risk: the tape carries a seal marker,
`check_fresh_write_contact` refuses, and ADR-0003 means `--force` cannot
override it.

*Correction 2026-09-18 (issue #242): the parenthetical above is superseded by
this ADR's own later amendment, "the status column is the operator's; a
medium's condition is its own fact". A failed verify no longer establishes its
fact in `status` — `quarantined` ceased to be a legal `status` value at
migration 017 and lives in `volumes.observed_condition` — so there is no
operator `quarantined` for a rebuild to overwrite. The reasoning that follows
is unaffected: the gap this ruling closed was that a status alone could call a
row a write target while it already held a tape's contents, and the fix
(`has_completed_write`) is unchanged. `is_write_target` now takes the
condition as a second argument for a related but distinct reason, given in
that amendment.* What was lost is the *ordering* #161 exists to guarantee — the
refusal arrived from the tape side after `find_staged_data`, the
`mam_capacity_bytes` UPDATE and `TapeStore::open` had already run.

The ruling is **not** to have rebuild write a better status. It is to stop using
a status as the proxy: `is_write_target` additionally refuses a volume that
already has write or slice rows attached, because the question being asked is
"does this volume hold bytes we know about?" and status only approximates it.
The rejected alternative — rebuild marking such a row `sealed` — is narrower but
can mark a *blank, freshly initialised* tape sealed when two cartridges share a
label, and ADR-0003 then makes it unwritable without a real erase; a guard that
is right in the common case and destroys something in the uncommon one is the
trade this queue exists to refuse. The cost of the chosen option is that the
resume path must keep working, so the attached-rows test must distinguish the
resumable states (`planned`/`in_progress`/`interrupted`) from `completed` — a
coding risk, which tests pin and review catches, rather than an operator-facing
one.

**Cartridge capacities are decimal; data sizes are binary; the two are named apart.** The
generation table holds the marketed decimal figures (LTO-6 2.5 TB = 2 500 000 000 000), and a
`--capacity 2.5T` on `cartridge register`/`import` or a drive's `capacity_override` must mean
what the box says — parsing it as binary over-states the tape by up to 10 % (audit finding). Slice
sizes, thresholds and the ENOSPC buffer stay binary, as dar and the block layer count. One
parser cannot serve both, so there are two, and each flag's help says which it is.

**Unknown config keys are errors everywhere; closed-set values are validated at load.** A
misspelled key was a hard exit in `[[backends.lto]]` (ADR-0010), an advisory in `[defaults]`
and silent everywhere else, and `compression = "banana"` surfaced as a raw dar failure at
stage time. One rule: `deny_unknown_fields` on every section, and every closed set
(generation, compression, checksum mode, statuses on `--status` filters) rejected by name at
the boundary. Lenient warnings were considered and rejected — a key that silently reads as its
default is the failure that never gets noticed.

**`volume calibrate` is not built; capacity is settled by rehearsal.** The design's worked
example (§2.8, §5, #145) measured a per-drive overhead constant. The capacity model now has
the generation table, the cartridge row, MAM (informational, ADR-0010) and the ENOSPC buffer
under a conservative `usable_capacity_factor`, so a measured constant buys accuracy, not
safety. What *is* uncertain is MAM's maximum-capacity attribute: the real HP LTO-6 reports
`2499053`, which is either MiB or MB — a 10 % question — and the code assumes MiB. The ruling:
write an expendable cartridge to end-of-tape in the pre-production rehearsal on the real
drive, record where ENOSPC fell, and settle the unit from that measurement. A command that
computes it would answer a question the rehearsal answers for free.

**Rulings recorded as consequences** — mechanical follow-throughs, not trade-offs, listed so
nobody re-opens them:

- `volume write` and `resume` refuse a volume whose status is not one they can write; a
  sealed, retired or erased volume is not a write target.
- `catalog rebuild --from-volume` binds the cartridge it observed (from File 0's identity)
  and asserts `sealed` only after reading the seal marker; otherwise the row is
  present-but-unverified and ineligible (#158). Tape is authoritative (ADR-0001); a rebuild
  that asserts more than it read is a claim with no evidence.
- The flag is `--generation` on every command; `--media` and `--media-type` are gone, with
  no aliases, because CONTEXT.md names the concept *Generation* and a flag spelled otherwise
  teaches the wrong word.
- Move events carry location *names* on both sides, never an id on one and a name on the other.
- `logging.level` and `logging.format` are wired; `labels.format`, `packing.strategy`,
  `packing.fill_threshold` and `defaults.hash` are deleted rather than left inert.
- `cartridge edit --generation` corrects a wrong generation (Tier 1: it is a fact
  correction, and the wrong-medium check at the next init still applies).
- `collection run` budgets each batch against the destination volume's `capacity_bytes`,
  never the drive's generation — ADR-0010's rule, applied to the one caller that skipped it.
- `cartridge unretire` (Tier 1) reverses `cartridge retire` and restores the volumes' prior
  statuses; `cartridge mark-erased` remains the statement that the bytes are gone. ADR-0011's
  "mark-erased is the only way back" is corrected there.
- `import` requires `--generation`; the `LTO-6` default that wrote unvalidated rows is gone.
- Not built before first production use, and deliberately: `config set/add/remove` (#143)
  and `--policy-aware` packing (#144).

Considered and rejected: **counting copies per unit with a uniqueness rule on `current`**
(demote the previous version at seal — simpler, but it makes archiving v2 silently release
v1's coverage, which CONTEXT.md's *Current* entry exists to forbid); **a content fingerprint
column instead of the minting rule** (pools identical-content versions correctly, but leaves
`snapshot create` producing versions that mean nothing, and the fingerprint is a second
definition of "unchanged" next to *Dirty*); **a mutable serial with an audit trail** (lets a
mis-read chip be corrected, but an identity that can be edited is a label, and the tape's own
record would then disagree with the row forever); **`--force` passing the retire floor with a
scarier prompt** (ADR-0008 already ruled that a flag cannot resolve an incoherence); and **one
size parser with a unit flag** (would make `2.5T` mean two things depending on a switch the
operator has to remember).

---

**Amendment, 2026-09-17 — a failed verify quarantines only when it proves the MEDIUM is
bad (issue #234).** The Tier-3 paragraph above says "a failed verify quarantines the
volume", and §"the write target" below it relies on the same claim ("overwriting an
operator's `quarantined` would destroy a fact a failed verify established"). **No verify
path ever wrote that status.** Every production writer of `quarantined` was on the
write/resume confirm path (`volume::session`), reached through `log_quarantine`;
`volume_verify` recorded a `verification_sessions` row and left `volumes.status`
untouched. So the escape hatch this ADR names from an absolute refusal did not exist: an
operator with a tape they had *proved* unreadable, holding the only copy, met the Tier-3
refusal — which names no flag, by construction — and had no command that changed
anything.

The blanket wording was also too strong, and that is the substance of this amendment
rather than a wording fix. A verify can fail for reasons that say nothing about the
medium: a dirty drive, a wrong block size, a transient SCSI error, a tape not loaded.
`layout-session.md` states the hazard in terms — quarantining a good tape is "silent
corruption, not a loud failure" — and because `quarantined` is precisely what makes a
volume stop counting as a copy, a false quarantine silently takes real coverage to zero.
A bad drive could condemn a library one cartridge at a time.

**Ruled:** a failed verify quarantines **only** on a failure that proves the medium is
bad — **a checksum mismatch: bytes that came back and hashed wrong.** Drive and
transport errors are reported and do **not** quarantine; they leave the volume exactly as
it was, because "we could not read it today" is not "the bytes are gone".

*Correction 2026-09-17, same day, during implementation (issue #239).* This sentence
originally read "a checksum mismatch, **or an unreadable block at a position the layout
says carries data**" — which contradicts the sentence immediately after it, because an
unreadable block at a data position is precisely how a drive or transport error
manifests. The two clauses gave opposite answers for the same event, and the worker
implementing the rule found the contradiction rather than silently picking a side.

The resolution keeps the sentence that expresses the DECISION's purpose. `chain_walk`
produces the same `ContentHashMismatch` from three different situations: a genuine hash
disagreement, a raw `Err` from the read, and a short read. Only the first is evidence
about the medium. The other two are now `ContentUnreadable`, which does not quarantine —
matching the reasoning already written on the `FrontIndexUnreadable` arm, which rules on
the identical event at a different tape position: neither a read error nor a short read
distinguishes a bad tape from a dirty drive, a wrong block size, or a transient SCSI
error. The distinction must be visible in what `volume verify` prints and in its
`--json`, so an operator can tell "this tape is bad" from "this drive could not read
it".

This requires classifying verify failures, which `VerifyReport` does not currently
support; that classification is the work, not the status write. Considered and rejected:
**an explicit `volume quarantine` command** (smaller and it cannot misfire, but it makes
the operator assert a fact the tool just measured, and leaves the catalog unable to
record "the operator tried to read this and it failed" — the very fact §"the write
target" says must not be overwritten); and **correcting this ADR to name a different
resolution** (there is none — `read-slices` needs a readable tape, and
`snapshot mark-reclaimable --force` gives up the *version*, a different act with
different consequences).

**Amendment, 2026-09-17 — `collection run` takes ONE destination label (issue #229).**
§11 of `v2-open-questions.md` describes batch execution as "session on cartridge A →
seal + confirm → session on cartridge B → seal + confirm → release staging. Stage once,
write N times." It settles the shape and is silent on how cartridge B reaches the drive.
`execute_batch` looped `volume_write` over every `--label` against a single `device`,
with no prompt, eject, pause or changer call anywhere in the tree — so copy 2 always met
the wrong-tape refusal with copy 1's cartridge still loaded, and the documented primary
route to `min_copies = 2` could never complete. It had never run: the lifecycle suite
passes exactly one `--label`.

**Ruled:** `collection run` accepts one destination label and **refuses more than one**,
naming the per-copy `tapectl volume write <label>` invocations to run between cartridge
swaps.

*Correction, same day, before implementation.* This paragraph originally justified the
ruling by asserting that "staging survives the first copy — `staging clean`'s non-force
guard retains a set while any `writes` row is non-`completed`". **That is false**, and the
worker sent to implement the ruling stopped and refused to write a recipe resting on it,
which is the correct outcome. The guard is real, but `execute_batch` calls
`clean_staging(force = false)` **unconditionally** immediately after the copy loop, and
after a single copy each stage set has exactly one `writes` row, `completed` — so the
guard passes *vacuously*, staging is released, and a later
`tapectl volume write <label2>` finds nothing: `find_staged_data` selects only
`status = 'staged'`. A green regression test,
`default_guard_cleans_when_the_only_planned_copy_completed`, pins exactly that.

The multi-label loop only ever *appeared* safe because copy 2 failed at the wrong-tape
refusal and returned before `clean_staging` was reached.

So the ruling stands and gains a second half, which is a **pre-existing defect the ruling
merely exposes**: releasing staging after one copy is already wrong today whenever a unit
resolves `min_copies > 1`, on the single-label path that works. `execute_batch` must
release staging only when the copies actually written satisfy each unit's resolved
`min_copies`, and otherwise retain it and say what remains. Consulting policy from the
collection layer is established, not new: `collection/status.rs` already compares
`policy::coverage::copy_count_expr` against `resolved.min_copies`.

§11's stage-once/write-N-times is preserved by that retention, not by the guard.

The reasoning is that tapectl drives no changer. `CONTEXT.md` says the changer is "an
autoloader **or a human hand** otherwise", and a human hand needs a point at which to
act. Refusing is honest about that; it also keeps every write path scriptable and
non-interactive. Considered and rejected: **pausing between copies** for an operator to
swap cartridges — closest to §11's literal wording, but a blocking prompt inside a
multi-hour batch is a new failure mode of its own, and it would make `collection run`
the only write path that cannot be scripted.

`destination_budget`'s minimum-across-destinations rule is unaffected either way and
stays: the batch must fit the smallest planned destination.

---

## Amendment, 2026-09-17 — the status column is the operator's; a medium's condition is its own fact

**Raised by:** issue #242, flagged twice (by #234's worker and again by #239's) and left
undecided by both, correctly, because it is a policy question rather than an
implementation detail.

**The behaviour.** `volume_verify`'s quarantine `UPDATE` is unconditional on the
volume's current status, matching the three existing writers in `src/volume/session.rs`
(`:744`, `:760`, `:1050`). Verifying a `retired` volume therefore overwrites the
operator's deliberate terminal status with `quarantined`.

Verifying a retired tape is a **reasonable thing to do** — before physically disposing
of a cartridge, before trusting a warehouse deposit recorded against it, or simply to
learn whether a condemned tape is still readable. Doing so today silently rewrites *why*
the volume is out of service: from "the operator retired this" to "a verify found the
medium bad". Those are different facts with different remedies. And under ADR-0011 a
`retired` volume is unfit to write but **not unreadable**, so the catalog losing that
distinction is exactly the conflation ADR-0011 was written to prevent.

**Ruled: `volumes.status` is operator-owned, and what a verify observes about the medium
moves to a column of its own.** The two facts stop competing for one slot instead of
being ordered against each other.

This is deliberately *not* the narrower fix that was recommended (verify declines to
overwrite a terminal status, recording the evidence only in the `events` row and the
`verification_sessions` row). That fix keeps both facts but leaves them asymmetric: the
medium's condition is recoverable only by reading the audit trail, so every surface that
wants to ask "is this tape known bad?" must either re-derive it from events or go
without. The same question is already asked in several places, and a fact that several
callers need is a column, not an inference.

It is the same shape as this ADR's 2026-09-16 ruling on #197, and worth naming as a
recurring pattern: when a question presents as *"which of these two values wins this
field"*, check first whether they can simply **stop sharing the field**. Two values that
never occupy one slot need no precedence rule, and the fork dissolves rather than being
decided.

### What follows from it, and what must not be got wrong

1. **`policy::coverage` owns the consequence.** `eligible` is `status = 'sealed'` today,
   and quarantine removes a copy *by moving the status out of `sealed`*. Once the
   condition is a separate column that mechanism is gone, so `eligible` must consult
   both — a sealed volume whose medium is known bad is **not** a copy. This is the
   load-bearing change: miss it and every quarantine silently stops reducing the copy
   count, which is the coverage-misstatement class #153 was. `coverage.rs` is the
   declared sole owner of every `volumes.status` predicate (#96); the condition
   predicate belongs there too, beside the others, and is never inlined.
2. **`is_write_target` likewise** (#199's ruling): `retired`/`erased` stay status facts,
   a bad medium becomes a condition fact, and both must still refuse a write.
3. **The three `session.rs` writers move with the fourth.** They quarantine on the same
   evidence and are unconditional for the same reason; leaving them writing `status`
   while verify writes the new column would reintroduce the divergence this fixes. One
   writer, one meaning — the rule that produced `render_displacement` (#235).
4. **`quarantined` as a `status` value is retired, not repurposed.** Existing rows
   carrying it must migrate to the new column with their status restored to what it was
   before quarantine where the `events` row records it, and to `sealed` where it does
   not — a quarantine only ever fired on a volume that was otherwise in service.
5. **Only a medium-proving failure sets the condition** — unchanged from this ADR's
   2026-09-17 ruling on #234 (`MismatchKind::proves_medium_bad`). Drive and transport
   errors still set nothing.

**Severity is unchanged by this ruling: low.** No data is at risk today and every fact is
already recorded somewhere. The cost of the larger fix is a migration, a predicate
change and a display change across every volume-listing surface; it is taken because the
model is right, not because the symptom is urgent.

---

## Amendment, 2026-09-17 — `staging clean` refuses to release a stage set below its policy

**Raised by:** issue #244, found while writing #226's `collection-second-copy` scenario.

#238 established that `clean_staging`'s non-force guard passes **vacuously** after a
single copy: it requires a `writes` row to exist and none to be non-`completed`, but a
row is created per volume only when that copy is attempted, so one completed copy
satisfies it. #238 fixed the one caller it named, `collection::batch::execute_batch`,
which now gates release on `under_copied_units`. **The CLI caller was not touched**, and
`src/cli/staging.rs` passes `*force` straight through with no policy lookup at all.

The defect is *more* reachable after #238, not less, because #238's fix prints the
recipe an operator is meant to follow — "swap in the next cartridge and run
`tapectl volume write <label>`" — and #229's refusal names the same one. That defines a
window in which staged bytes are deliberately being kept alive, and `tapectl staging
clean` is routine housekeeping run without ceremony. Inside that window it destroys
exactly the material the printed recipe depends on. Recovery is a full re-stage from
source, and impossible for a `mark-tape-only` unit whose source is gone.

**Ruled: `staging clean` names the under-copied units and refuses, unless `--force`.**

`--force` already exists on this command and is already documented as the override for a
stage set stuck behind a copy that will never complete — which is precisely this
situation when the operator means it. No new flag, no new vocabulary.

The alternative considered was warn-and-proceed, consistent with ADR-0004's advisory
posture. Rejected here because ADR-0004 governs *policy compliance* reporting, not the
deletion of the only cheap route to a copy the operator's own policy requires: a warning
printed after the unlink is not advice, it is a receipt.

Two constraints on the implementation:

- The count routes through `policy::coverage::copy_count_expr` against
  `policy::resolve(...).min_copies` — the same derivation `execute_batch` uses, never a
  second one (#96).
- `clean_staging` itself stays policy-free and its existing test
  (`default_guard_cleans_when_the_only_planned_copy_completed`) stays correct: it
  describes that function in isolation, and the gate belongs in the callers, which is
  what #238 already concluded. Pushing the check down would make `execute_batch`'s gate
  redundant and put policy inside a function deliberately without it.

---

## Amendment, 2026-09-18 — a readback that did not succeed is not a verdict about the medium

**Raised by:** issues #260, #267 and #268, found by the second pre-production adversarial
review (`docs/audits/2026-09-18-preproduction-review-2.md`) and its write-path impact
triage. Three rulings from one question, taken together because each is unsafe without
the others.

**The behaviour.** This ADR's 2026-09-17 amendment (point 5) says only a medium-proving
failure sets the condition, and drive and transport errors set nothing. That was applied
to `volume verify` and not to `SealedPending::confirm`, which is `let passed =
evidence.mismatches.is_empty()` — it never consults `MismatchKind::proves_medium_bad`.
Because `Tier::default()` is `Tier::Integrity`, confirm reads back the **whole cartridge**:
on a 2.5 TB LTO-6 that is an hours-long window in which one transient SCSI error condemns
a tape that is physically fine.

Two consequences make it worse than a misclassification. Confirm's failure arm marks its
`writes` rows `aborted`, and `retire_impacts` only considers `completed` rows — so a
confirm-failed volume yields **no impacts at all** and `volume retire` proceeds with no
ADR-0008 Tier-3 refusal, leaving the zero-coverage floor blind to exactly the tape it
exists to protect. And `scripts/first-run.sh`'s ADR-0003 branch then walks the operator
through retiring the volume and bulk-erasing the cartridge.

### Ruled: confirm gains a third outcome, `Inconclusive`

`ConfirmOutcome` has exactly two variants, which is *why* the code had to choose between
two wrong answers. Neither was acceptable: sealing on an unproven readback makes the
catalog assert a copy it did not verify, which is the claim ADR-0001 forbids; quarantining
on a transport error condemns a sound cartridge.

So the fork is dissolved rather than decided, the same move as #197's two columns and
#242's two fields. An `Inconclusive` confirm:

- does **not** seal — the readback did not succeed, so the durability claim is unproven;
- does **not** write `observed_condition` — nothing was learned about the medium;
- leaves the session **resumable and re-confirmable**, because confirm is idempotent and
  the tape is physically unchanged by a failed read.

`proves_medium_bad` decides which arm: true ⇒ `Quarantined`, false ⇒ `Inconclusive`,
no mismatches ⇒ `Sealed`. That makes the four quarantine writers genuinely identical in
meaning, which is what point 3 of the 2026-09-17 amendment asked for and did not get.

`docs/design/layout-session.md`'s confirm section is normative for the state machine and
moves with this.

### Ruled: a passing full verify clears the condition

Nothing in the tree ever set `observed_condition` back to `'ok'` — twelve write sites, all
writing `'quarantined'` — and `catalog rebuild` only records the mismatch. Every
quarantine was therefore permanent regardless of cause, which is what made a false one
expensive enough to argue about.

A `volume verify --full` that completes with **zero** mismatches sets the condition back
to `'ok'` and records the transition in `events`. The reasoning is definitional: the
column holds what tapectl *observed* about the medium, so a later and better observation
is precisely the thing entitled to update it. No new command and no new consent surface —
the operator instinct this serves (clean the drive, verify again) is one the tool should
simply reward.

This is deliberately **not** an operator override. A `clear-condition` command was
considered and rejected for now: the condition is evidence, and the way to replace
evidence is to gather better evidence. If a tape genuinely cannot be re-verified — drive
gone, cartridge offsite — the remedy is the existing one, copy the data elsewhere and
retire the volume.

*Partial verifies do not clear it.* Only a full readback can license the claim that the
medium is sound, so a tier below `Integrity` leaves the condition exactly as it found it.

### Correction to this ADR's own point 4 (2026-09-17 amendment), issue #256

Point 4 says an existing `quarantined` row migrates with its status restored from the
`events` row, "and to `sealed` where it does not — a quarantine only ever fired on a
volume that was otherwise in service."

**That premise is false for three of the four writers.** The `session.rs` writers fire
mid-write, on a volume that never reached `seal`; there is no sealed state to restore to.
Migration 017 therefore restores `'initialized'` in the no-events case and argues it in
its header. **The code is right and this ADR was wrong**; the text is corrected here
rather than the migration being changed to match it.

The verify-path half of point 4 stands unaltered: where an `events` row records the prior
status, that value is restored — constrained to the statuses the post-017 CHECK still
admits, because the trail was written under the old rules and can legally contain
`'quarantined'` itself.

---

## Amendment, 2026-09-21 — two corrections from implementing the two amendments above

**Raised by:** issues #262 and #260/#267, both found by implementing this ADR's own
2026-09-17 and 2026-09-18 amendments and discovering each ruling's mechanism did not
survive contact with the code.

### `staging clean` retains per unit; it does not refuse per command (#262)

The 2026-09-17 amendment ruled, verbatim: *"`staging clean` names the under-copied units
and refuses, unless `--force`."* **That sentence is corrected here: the command names the
under-copied units, RETAINS their staged data, releases everything else, and succeeds.**

The ruling's purpose is untouched and is in fact better served — the at-risk unit's bytes
are still kept, which is the whole of #244. What changes is the blast radius, and the
blast radius was a defect the ruling did not foresee:

- The refusal was whole-command, so one unit stuck below `min_copies` — a lost second
  cartridge, a failed drive — blocked the release of **every fully covered unit**
  indefinitely. Staging fills, and `stage create` starts failing on ENOSPC. The archive
  stops making progress because one unit is stuck.
- `--force`, the only documented escape, is **strictly less safe than the gate it
  bypasses**. Its candidate set is `status IN ('staged','failed')` with no `writes`-row
  condition at all, against the non-force branch's requirement of a completed write — so
  it also discards staged ciphertext for sets never written to **any** tape. The
  operator's only way past a gate protecting one unit was an act endangering all of them.
  That extra reach looks like an accident rather than a decision, and is worth revisiting
  on its own.
- The repo's own harness is primary-source evidence: `scripts/lifecycle-suite.sh` carries
  two `staging clean --force` call sites whose comments exist solely to explain why the
  bare command now refuses.

The two implementation constraints of the original ruling are unchanged and still bind:
the count routes through `policy::coverage::copy_count_expr` against
`policy::resolve(...).min_copies`, never a second derivation (#96); and `clean_staging`
stays policy-free, with the decision in the callers. `CleanScope` (#248) is a
**selection** parameter and does not breach that line.

**A related contradiction, fixed with it:** `clean_staging`'s doc says `'failed'` stage
sets are swept unconditionally because they carry no copy requirement — and its SQL did
not. A `'failed'` set was collateral to a refusal it could never be the cause of. The
scope now applies to the `'staged'` branch only; `'failed'` sweeps regardless, including
under an empty unit slice.

### `volume resume` re-confirms a tape that is already sealed (#260, #267)

The 2026-09-18 amendment ruled that `confirm` gains an `Inconclusive` outcome which
leaves the session "resumable and re-confirmable". **The mechanism is ruled here, because
the obvious one does not work.**

`InterruptedSession::rehydrate` selects only `writes.status = 'interrupted'`, so that is
the only state `volume resume` can reach. But `confirm` runs *after* `seal`, so the tape
is physically sealed at that moment: a resume re-enters `check_tape_contact`, meets
`AlreadySealed`, and quarantines — reproducing the exact false quarantine the
`Inconclusive` ruling exists to prevent, one command later.

**Ruled: `resume` re-confirms.** When `check_tape_contact` returns `AlreadySealed` **and**
the File 0 identity matches **and** the recorded seal position agrees with the session's
own layout, the tape is exactly where this session left it. Resume then skips the write
phase and re-enters `confirm`, which is already idempotent. No migration, no new
`writes.status` value, no new command — and `volume resume` comes to mean what its name
says for every interruption rather than only mid-write ones.

**The cost is named rather than discovered later.** This makes `session.rs`'s
`AlreadySealed` arm conditional, and that arm is the ADR-0003 guard whose failure mode is
rewriting a sealed cartridge. This project has got that exact path wrong once: the v2
regear shipped a resume that would have rewritten a sealed tape, it passed
fmt/clippy/test, and it was caught only by reading a flagged residual. So the three
conditions above are conjunctive and none may be inferred: identity from File 0, seal
position from the session's own layout, and the tape's own seal pointer — never the
caller's guess, which is why #208 hoisted that probe in the first place. Anything short
of all three keeps today's behaviour.

The alternatives considered and rejected: a new `writes.status = 'unconfirmed'` with a
migration and a dedicated command (safest for the ADR-0003 arm, but adds a schema value
and a command on the eve of first production use); and making `volume verify --full` the
promotion path (attractive now that verify already clears the condition, but it gives a
command operators run casually the power to mutate `volumes.status`).

### The seal is RECORDED, not inferred — correcting the amendment above (2026-09-21, #277)

The amendment immediately above ruled that `resume` re-confirms an already-sealed tape,
on three conjunctive conditions, and explicitly **rejected** "a new `writes.status`
value with a migration" as adding schema on the eve of first production use.

**That rejection was wrong, and the third pre-production review found why.** The ruling's
outcome was right; its mechanism has a hole that its own cost paragraph did not
anticipate.

**The hole.** All three conditions route through `seal_marker_parses_at`, which returns
`false` when the read **errors**, not only when the position holds no marker. That
conflation is deliberate and is correct for a fresh write — a blank tape's positions do
not read, and that must mean "not sealed". On resume it is fatal, because the one
`MismatchKind` that produces `Inconclusive` in the first place is `SealUnreadable`. So
the seal file this session wrote is exactly the file the resume cannot read: no
`AlreadySealed`, identity matches, `ContactOutcome::Matches`, the empty arm, and
execution falls through to `reposition_for_resume` and `seal()` — **a write to a
physically sealed cartridge, with ADR-0003 bypassed and `resume_reconfirm_eligible` never
consulted, since it is called only inside the `AlreadySealed` arm.** If the seal was
unreadable because of a real flaw, the overwrite can fail partway and convert a
drive-side read failure into medium-side destruction: the inversion of this ADR's own
premise that a readback which did not succeed is not a verdict about the medium.

*Fact correction, 2026-10-15 (#460).* The conflation is correct only where the tape is
positively blank at that position. A failed read now counts as an absent seal only on that
evidence: the tape is blank at BOT, or the medium's own END OF DATA is at or before the
position (`Store::eod_at_or_before`). Any other failure is `ContactOutcome::SealUnreadable`,
which a fresh write refuses with no flag to override it, and which a resume treats by the
recorded seal below: re-confirm if `sealed_at` is set, otherwise refuse and write nothing.

**Why no cleverer probe fixes it.** Two states are indistinguishable to the tape *and*,
today, to the catalog:

- (a) execute finished, `seal()` never ran (interrupted between the two) — resume **must** seal;
- (b) execute finished, `seal()` ran, confirm was `Inconclusive` — resume must **never** seal.

Both leave `writes.status = 'interrupted'`, `volumes.status = 'initialized'`, every
`write_positions` row `'written'`, and a seal position that does not read. Any rule
derived from the tape alone must get one of the two wrong.

**Ruled: record the seal.** At the moment `seal()` returns `Ok`, the fact that this
session sealed becomes durable state (migration **018**), and `resume` reads it instead
of inferring it:

- recorded-sealed → re-enter `confirm`; **never** `reposition_for_resume`, never `seal()`
- not recorded-sealed → the seal is still owed; resume seals as it does today

The three conjunctive conditions above remain as **defence in depth** for the case where
the tape *can* be read — they are not replaced, and none may be dropped. What changes is
that an unreadable seal no longer silently means "unsealed".

**This is the #242 pattern for the third time** (after #197 and #242 itself): when the
question is "how do we infer X", check first whether X can simply be recorded. A fact
several callers need is a column, not an inference. The rejected alternative was costed
as "a schema value on the eve of first production use"; the actual cost of not having it
is a rewritten sealed cartridge, which is the outcome ADR-0003 exists to forbid.

**A second caller is already waiting for it.** Issue #276 — `retire_impacts` filters
`writes.status = 'completed'`, so a confirm-failed volume yields no impacts and the
Tier-3 zero-copy floor never fires, letting `volume retire` and `cartridge mark-erased`
destroy the only copy of a sealed, restorable tape — is the same blind spot about the
same state. It is to be fixed against this recorded fact, not against a second inference.

*Fact correction, 2026-09-22 (#289).* The sentence above is right about the outcome and
wrong about the mechanism for one of the two commands it names. `volume retire` was
blinded by the `writes.status = 'completed'` filter, and widening it (#276) restored its
floor. `cartridge mark-erased` was not blinded by that filter or any other: it never
called `retire_impacts` or `refuse_last_eligible_copy` at all, so it was blind to every
state equally and no change to the filter could have reached it. It was a fourth command
with the inverted shape ADR-0012 named three of, and #147's sweep did not visit it. The
floor now runs there too, unconditionally and before the Tier-2 consent — a structural
no-op on the ordinary retire → bulk-erase → mark-erased lifecycle, because `volume
retire` has already moved the volume to `retired` by then and `holds_sealed_bytes`
excludes it. The ruling is unchanged; only the account of how the door was open.

**Constraint on the implementation.** The new state must not make a sealed-but-unconfirmed
volume look like a completed one to anything that counts copies: `policy::coverage`
remains the sole owner of that question (#96), and a volume whose confirm has not passed
is not yet a copy. The change is about what `resume` and the retire family may *do*, not
about what counts as coverage.

## Amendment, 2026-09-22 — an unparseable unit dotfile refuses that unit, not the collection

`#263` added `#[serde(deny_unknown_fields)]` to the `.tapectl-unit.toml` types and turned a
previously infallible per-unit read into a fallible one on a whole-collection path
(`collection plan|status|sync|run` → `collection::fingerprint` → `staging::exclude`, with
`?` all the way up). Its stated intent — "stops the write" — did not distinguish
**per-unit** from **per-collection**, and the implementation silently chose per-collection:
one typo in one unit's dotfile anywhere under a collection root archives **zero** of N
units where N-1 were archivable before.

**Ruled: per-unit, and the command exits non-zero.** The offending unit is named, with its
file path, and is REFUSED — never archived. Every other unit proceeds. The command's exit
status is non-zero.

This is the same reasoning as the 2026-09-21 `staging clean` ruling (#262), applied to the
same shape: a fault attributable to one unit must not hold every healthy unit hostage, and
the archive must keep making progress. A parse failure in unit A is evidence about unit A's
file and about nothing else — unlike a capacity or policy fact, it does not generalise.

Two constraints make the narrower blast radius safe rather than merely smaller, and both
bind:

- **The offending unit is refused, not best-efforted.** A dotfile that will not parse may
  carry an `[excludes]` section that cannot be honoured, and archiving that unit while
  silently ignoring its exclusion list would put excluded data on a tape permanently. The
  skip is a refusal of that unit, never an archive-with-defaults.
- **The exit status is non-zero.** `collection run` is the unattended path. An exit-0
  "success" that quietly omits one unit forever is the failure mode this ruling would
  otherwise create — worse than the whole-collection refusal it replaces, because nobody
  is watching. The non-zero exit is what makes per-unit safe for a cron.

Separately, and needing no ruling: **every dotfile parse error names the file path.**
`unit::dotfile`'s `toml::from_str(...).map_err(|e| TapectlError::Other(e.to_string()))`
drops it, and no layer above adds it, so the same typo is reported three different ways —
`report dirty` names the unit, `policy::resolve` names unit and path, and `collection plan`
names neither. Attach the path at the read site.

## Amendment, 2026-09-22 — the three no-flag refusals of this diff, tiered (#286)

The third pre-production review's completeness critic noted that this diff added three
refusals no flag can override, and that none had been checked against ADR-0008. Audited;
the result is that **no code change was needed**, and the reasoning is recorded here so the
question is not re-opened at 2am by someone hitting one of them.

**ADR-0008 is about DESTRUCTIVE consent, and none of these three destroys anything.** Its
opening sentence enumerates the operations it governs — `volume retire`, `unit
mark-tape-only`, `compact-finish`, `db import`, `cartridge mark-erased`, `snapshot delete`
— all of which give something up. These three are *precondition failures*: they stop an
operation before it starts, and nothing is lost when they fire. So the tier ladder does not
strictly apply to them.

What does apply is ADR-0008's own test for where the ladder tops out:

> *"The distinction Tier 2/Tier 3 draws is between risk and incoherence. `--force` should
> mean 'I accept a degraded but non-zero safety margin.' ... The escape hatch for Tier 3 is
> not a flag but a single command, which resolves the incoherence instead of waiving it."*

By that test all three are incoherences with a resolving action, not waivable risks:

1. **`resolve_lto_backend`'s ambiguity gate (#272).** Two drives are configured and the
   operator has not said which to write to. There is no safety margin to accept here —
   there is no fact the operator could assert that makes "either drive" coherent. The
   escape is an argument that supplies the missing fact, and the message already names it:
   *"multiple LTO backends configured (...); pass `--device` to select one"*. The
   collision branch likewise names `tapectl config check`. **Correct as it stands.**

2. **`Config::load_tolerating_backend_ambiguity` (#261) is not a refusal at all**, and the
   review's premise is wrong on this one. It is a lenient *loader* — it TOLERATES a
   collision that `Config::load` refuses, precisely so read paths (`volume identify`,
   `verify`, `restore`, `catalog rebuild`) keep working during disaster recovery. It
   widens what is accepted rather than narrowing it. Nothing to tier. The refusal that
   sits downstream of it is item 1, which is tiered above.

3. **Dotfile strictness (#263).** A `.tapectl-unit.toml` that does not parse cannot yield
   the exclusion list that decides what reaches the tape. Archiving the unit anyway would
   not be a thinner safety margin — it is writing data to write-once media under
   exclusions nobody can read, which is the same shape as marking a Never Archived unit
   tape-only. The escape is fixing the file, which resolves the incoherence. Issue #285
   made the error name the file path and the offending key, which is what makes that
   escape actionable. **Correct as it stands.**

**On "a Tier 3 message must say why no flag exists":** applied where the absence is
surprising, not everywhere. It earns its place in the retire family, where an operator
reasonably expects `--force` to work and ADR-0008 deliberately withholds it. It would be
noise on a TOML parse error, where naming the file and the bad key already tells the reader
exactly what to do and no one expects a flag to parse a broken file for them.

## Amendment, 2026-09-23 — `volume resume` adopts an aborted session whose seal is recorded and whose medium a clean verify has since cleared (#280)

*Ruled by the CTO on 2026-09-22 (Option 2 of the three in #280); recorded here before
implementation, as #280's acceptance requires.*

**The state.** `SealedPending::confirm`'s **Quarantined** arm leaves a volume with its seal
marker physically on the tape (`volumes.sealed_at` set, migration 018),
`observed_condition = 'quarantined'`, `volumes.status = 'initialized'` and every `writes`
row `'aborted'`. The 2026-09-18 amendment's "a passing full verify clears the condition"
then applies. After a clean full verify the bytes are provably good on sealed media, but
**no command could make the volume count as a copy**: `rehydrate` selects only
`interrupted` rows, so `volume resume` could not reach it, and nothing else writes
`status = 'sealed'`. The `Inconclusive` arm never had this problem, because it leaves its
rows `interrupted` and the 2026-09-21 amendment's re-confirm handles it.

**Ruled: `volume resume` adopts such a session and re-confirms it**, on all of the
following, conjunctively:

1. the seal is **recorded**: `volumes.sealed_at` is set (the 2026-09-21 amendment: the
   seal is recorded, not inferred);
2. the medium has been **cleared by evidence**: `observed_condition = 'ok'`, **and** a
   passing full verify of this volume is recorded **after** the session was aborted. The
   condition alone is not enough, because `volume abort` also leaves `aborted` rows, and
   an operator's deliberate abort is not undone by a condition that was never
   quarantined. The evidence must be a recorded row, not an inference from the current
   state;
3. the existing defence in depth still holds where the tape can be read: the File 0
   identity matches and the seal position agrees with the session's own layout.

When all three hold, resume skips the write phase entirely, **never** calls
`reposition_for_resume` or `seal()`, and re-enters `confirm`, the same path the
2026-09-21 amendment gives a recorded-sealed `interrupted` session. Only a passing
`confirm` writes `status = 'sealed'`. **That invariant is what this option was chosen to
protect:** a medium observation (the verify) never moves an operator column. It only
removes the obstacle to the one command that may.

If any condition fails, resume refuses, naming the first unmet condition and, where one
exists, the command that resolves it (for example, `volume verify <label>`, which is full
by default).

**Rejected.** Option 1, where a clean verify advances `status` itself: it lets a medium
observation move an operator column, the separation the 2026-09-17 amendment drew.
Option 3, accepting that the volume never counts: it leaves the catalog permanently
disagreeing with a tape somebody has successfully read back in full.

**The cost, accepted explicitly.** `aborted` stops meaning "never resumable" and comes to
mean "not resumable until the seal is recorded and a later clean full verify has cleared
the medium". Every operator-facing sentence that says otherwise must change **in the same
commit**, or two texts will contradict each other (#292 was filed for exactly that
shape). In particular this covers `volume abort`'s consent block and the clean-clear
message #280's first half landed (`c525498`), which deliberately named no remedy for this
state. It now names `volume resume`, with a test pairing that presence against the
resume actually succeeding.

**Constraint, unchanged from the 2026-09-21 amendment:** until `confirm` passes, the
volume is not a copy. `policy::coverage` remains the sole owner of that answer (#96).

## Amendment, 2026-09-23 (evening) — the pre-production rulings after the real-drive rehearsal

*Ruled by the CTO on 2026-09-23 in a grilling session ("ratify all"), after the queue
emptied, the fourth adversarial review landed, and the real-drive rehearsal passed
(`docs/runs/2026-09-23-real-drive-rehearsal.md`). Facts each ruling rests on are in that
record and in `docs/runs/2026-09-23-lto6-capacity-measurement.md`.*

1. **#323 is closed, no code change.** tapectl's own write uses native capacity 1:1 at a
   steady feed; the 1.48 ratio came from a bursty pipe. A post-write ratio *warning*,
   computed from what tapectl already journals, is a low follow-up (#338), not a gate.
2. **Write throughput (#326) does not gate the first production write.** The first
   production tape is the throughput baseline; its phase times are recorded.
3. **Principle: nothing on the tape thread that can stall the drive.** The tape thread only
   takes a ready block from a queue and writes it. `v2-open-questions.md` §2.4's premise
   ("hash is free once streaming lands") is false on this hardware, but its *guarantee* (an
   inline check that aborts before the filemark, unsealed) stays: the check moves to the
   thread that fills the queue. L2 is never dropped. Order of work: reader thread + bounded
   ring first; then parallelise the pre-write L1 re-hash; the `sha2` `asm` feature is a
   secondary +33% (123 → 163 MB/s measured). home2 is a Xeon L5640 (Westmere) with no
   SHA-NI, so there is no hardware SHA path to unlock.
4. **The end-of-tape fill is run once, by `dd`, unattended**, to record where physical EOT
   falls against MAM's native figure and the 2.5 TB planning figure. tapectl's own EOT
   abort path stays proven on mhvtl only: this host cannot stage 2.5 TB, and the pre-flight
   gate never plans past 92% of the planning figure, so the path is by design unreachable.
5. **TapeAlert read-to-clear stays unanswered** and is not provoked. The first non-zero
   0x2E ever journalled is surfaced by `report health` and asserted by the gate (#340), so
   production answers the question from the journal.
6. **Hardware coverage needing more than one cartridge** (`compaction`,
   `cartridge-displacement`, `collection-second-copy`, `retire-and-reuse`'s own refusal
   checks) is accepted on mhvtl for the go/no-go. A second expendable cartridge is a
   follow-up, not a gate.
7. **Production runs on this VM with the drive passed through**, not on home2; the
   handoff is corrected. **One release-build rehearsal** (`first-year` on the real drive
   with the release binary) precedes the first write, because a different binary is a
   different artifact. That build was explicitly authorized in the same ruling.

## Amendment, 2026-09-24 — what is done before the first production write

*Ruled by the CTO on 2026-09-24 ("ratify all", with Q6 extended). The production write itself
stays on hold until the CTO calls it.*

1. **Build identity.** `tapectl --version`, every journal row's `tapectl_version` and the
   rehearsal marker name the commit the binary was built from (`git describe --dirty` plus
   the build date, embedded at build time). On-tape bytes do not change for this: if File 0
   has no writer-version field today, none is added by this ruling.
2. **Forensics items that capture otherwise-lost data land before production:** #301 (the
   kernel's per-device tape counters at each contact) and #306 (`restore` records what it
   did and keeps dar's report). #300 is closed as satisfied by #320 and #339. The rest of
   the epic (#299–#311) is post-production, triaged in the order the coordinator proposed.
3. **#326 is profiled on the first production write**, not synthetically before it.
4. **Staging storage:** the first production cycle is small enough for today's `/scratch`;
   a dedicated staging disk (2.5–3 TB) comes before any tape the CTO would not want split
   across cartridges.
5. **Catalog backups:** a timer-driven `db backup` to a second disk after every session,
   and the heir-kit refresh after each session as the offsite copy. Rebuild-from-tape is the
   last resort.
6. **Installation is a formal, repeatable procedure**, so a reinstall is easy: one entry
   point (`scripts/first-run.sh`, resumable and idempotent), an install runbook
   (`docs/install.md`) that lists exactly what it creates and how to remove it, and the
   systemd units (audit timer, catalog-backup timer) and the operator wrapper installed by
   that procedure, not by hand.
7. **The quiet-host rule is checked, not only stated:** step 13 and `volume write`'s
   pre-flight warn when known contenders are active or the host is loaded or short of
   memory, and ask for confirmation; never a refusal.
8. **A second expendable cartridge** for the multi-cartridge scenarios is after the first
   write, not a gate.
9. **#341 is ruled option 2** (see ADR-0005's amendment of the same date).
10. **`docs/handoff.md` and `docs/lto6-validation-checklist.md` are rewritten** to the
    current state; dated run records stay as they are.


## Amendment, 2026-09-28 — production runs on home2, not on the VM

*Ruled by the CTO on 2026-09-28, answering the readiness review of that day. It replaces
item 7 of the 2026-09-23 (evening) amendment ("production runs on this VM with the drive
passed through"). The host facts it rests on were surveyed read-only that day and are
recorded in `contrib/hosts/home2.profile` and `contrib/hosts/home2-prep.sh`.*

1. **The production host is home2**, the Dom-0 (Debian 10, kernel 4.19), not `vm-desk1`.
   The drive belongs to one host: its SCSI hostdev is **detached from `vm-desk1`**, because
   the two hosts share no tape lock and a drive visible to both is a drive two writers can
   open. `vm-desk1` keeps mhvtl; a real-drive session there means re-attaching the hostdev
   (`contrib/hosts/home2-lto6-hostdev.xml`) and detaching it before the next production
   contact.
2. **The 2026-09-13 home on home2 is deleted, not adopted.** It was initialised before
   ADR-0010 and minted an escrow identity no tape carries (its catalog records no volume).
   The escrow identity of production is minted by the fresh `init`, at the Heir Kit ceremony.
3. **Placement on home2:** the tapectl home on `/srv/archive_meta` (the service user's home
   moves there; `/var` is 95% full); staging on `/srv/acache/tapectl-staging` (acache goes back
   to root:root); the catalog backup on `/srv/local_backup/tapectl`, a different array from
   the home and LUKS-encrypted like it — the backup is the catalog only, never keys.
4. **dar 2.7.21 is built into `/usr/local`** with libdar linked statically, and named in
   `[dar] binary`. Buster's 2.6.2 meets the floor but was never under the current suite.
5. **Tenants are rings of trust held as keys:** the operator `mikmorg`, then `parents`, then
   `family`. A unit belongs to one tenant; "the parents can read family data" is the family
   key in the parents' hands, never one unit encrypted to two tenants.
6. **The first production tape is all of `/srv/keepsake/original-data` (~1.3 TB)**, as the
   collection `keepsake` owned by `family`, one unit per folder. This overrides item 4 of the
   2026-09-24 amendment ("the first production cycle is small"): the staging disk is there
   (~2.3 TB free). Expected at the measured #326 rates: ~20 h staging, ~40 h write + confirm,
   a verify of similar length, then the write again for copy 2.
7. **No contender units on home2:** nothing there touches acache or the drive. The load and
   memory checks stay; memory and I/O pressure cannot be measured on 4.19 (no PSI), and
   `host check` now says so in its verdict.
8. **Cartridges carry no barcode stickers yet.** Each is known by its chip serial, which
   `volume init` records as its placeholder barcode (as ruled on 2026-09-14);
   `cartridge relabel` applies the sticker later.

## Amendment, 2026-09-29 — the documentation pass's findings, ruled before the first production write

*Ruled by the CTO on 2026-09-28/29, on the issues the documentation pass filed (#345–#362).
The work is on the `preprod` integration and lands on master together, before home2
writes L6-0001.*

1. **#349 — RESTORE.sh demands `tar`.** It runs `tar xf -` on an envelope but did not
   check for it up front. The prerequisite loop gains `tar`, File 1's tool list names it,
   and `tests/on_tape_golden.rs` is re-pinned a second time under this ruling — the test
   proves only that one line moved. The same reasoning as the first re-pin applies: before
   the first production tape is the cheapest moment the change will ever have.
2. **#356 — `volume verify` exit codes.** 0 = passed; 2 = verify failed and proved the
   MEDIUM bad (the volume is quarantined); 3 = inconclusive (drive or transport; the volume
   is untouched). An empty drive is inconclusive (3). Scripts no longer need `--json` to
   tell the two failures apart.
3. **#346 — archive sets: config wins, omitted keys untouched.** `archive-set sync` writes
   only the keys each `[[archive_sets]]` table names; values set by `archive-set edit` for
   keys the TOML omits are left alone. Every accepted key is persisted and settable.
4. **#348 — the copy requirement is `[defaults] min_copies`.** `min_copies_for_tape_only` /
   `min_locations_for_tape_only` are renamed `min_copies` / `min_locations` with the same
   meaning; the old names are refused with a message naming the new ones (reversing issue
   #129's refusal of `defaults.min_copies`, whose objection was that it was dead, not its
   name). `first-run.sh` offers the rename in place at step 0. `unit mark-tape-only` and
   `snapshot mark-reclaimable` gate on the unit's resolved policy and named locations,
   through the Tier-2 consent gate (`--yes` or `--force` confirm in advance) — except that a
   version no current version supersedes stays `--force`-only: releasing a unit's only
   current version is not a shortfall a prompt may accept.
5. **#362, #361 — schema and vocabulary cleaned now, not after.** States nothing sets leave
   the CHECK constraints (migration 026); a hand-edited row carrying one fails the migration
   loudly rather than being remapped; `volumes.status` has no default. **Receipt** keeps one
   meaning — the recipient list (`stage_sets.key_fingerprints`); the per-stage-set text files
   become *stage reports* in `stage-reports/` (an existing `receipts/` is moved once), and
   `volume info` says *Writes*.
6. **Pending: #360.** Whether `catalog rebuild` (or a repair) may move an `initialized` row
   to `sealed` from a proven seal marker when no `writes` row exists. The 2026-09-16
   correction above rejects it, and the seal marker cannot prove confirm passed; it stays a
   CTO question. Until then the operator guide says to back up the catalog at the end of
   every write session.

## Amendment, 2026-09-29 (later) — #360 ruled: `volume resume` adopts a volume the catalog lost mid-write

*Ruled by the CTO on 2026-09-29, answering item 6 of the amendment above. To be built
after the first production write; nothing on tape changes, so it can land at any time
without affecting tapes already written.*

**The state.** A catalog restored from a backup taken after `volume init` but before
`volume write` began holds the volume as `initialized` with no `writes` rows, while the
tape itself was sealed and confirmed. `catalog rebuild --from-volume` attaches its units
but — per the 2026-09-16 correction — does not change its status, and `volume resume` has
no session to adopt. The data is restorable from tape; the catalog cannot count it.

**Ruled: `volume resume` adopts such a volume**, following the #280 ruling's shape (a
medium observation clears the way; only a passing confirm writes `sealed`), on all of the
following, conjunctively:

1. **the same volume, actually written:** the tape's File 0 uuid equals the catalog row's
   uuid, and a valid seal marker binds its front index. A blank, freshly initialised tape
   has no seal marker, so the 2026-09-16 objection (a label collision sealing a blank tape)
   cannot arise;
2. **every byte read back good:** a passing full `volume verify` of this volume is recorded
   after the rebuild — a recorded row, not an inference;
3. **it holds what this catalog staged:** every ciphertext hash in the tape's front index
   equals the hash the catalog recorded when it staged those slices (`stage_slices`, which
   the pre-write backup carries). This is the confirm, against the catalog's own plan —
   not the tape vouching for itself, which is why the seal marker alone was never enough.

When all three hold, resume writes the missing session facts and `status = 'sealed'`; if
any fails it refuses, naming the first unmet condition and the command that resolves it.
**`catalog rebuild` still never changes a status it finds** — the 2026-09-16 ruling stands.
Until this is built, the documented remedy stands: back up the catalog at the end of every
write session, and a volume already stuck is written again to another cartridge or erased
and reused.

## Amendment, 2026-09-30 — the structural review: what changes before the first tape, and what does not

*Ruled by the CTO on 2026-09-30. The first production collection was still staging on
home2; nothing had been written to tape. A five-lens structural review (schema, on-tape
format, data lifecycle, concurrency, keys and identity), measured read-only against the
production catalog and adversarially verified, found nothing in the schema or the format
that must change before the first tape. Its code and catalog findings are issues
#373–#385, to be built after the first write. The rulings:*

1. **RESTORE.sh is fixed before the first production tape, on one re-pin.** `--restore`
   decrypted a whole unit into `${TMPDIR:-/tmp}` before dar ran, with no space check. On a
   machine whose /tmp is RAM (Debian 13 and Fedora by default) an heir could restore almost
   none of the first tape's bytes, and running out of space ended the script with no message
   (dd's stderr went to /dev/null under `set -e`) or was reported as a wrong key (the loop
   that tries each key read age's write failure as a key failure). `--verify` copied each
   tape file into /tmp twice and reported a good 10 GiB slice as unreadable. One batch,
   pinned once (`tests/on_tape_golden.rs`):
   - slices are decrypted into a scratch directory inside `--to`, or on another disk with
     `--scratch DIR`; /tmp holds only the small text zones and one envelope;
   - a space check runs after the version is picked and before the first slice is read,
     asking for the unit twice over plus one slice when scratch and `--to` share a disk;
     `--no-space-check` skips it for filesystems that hold more than df reports, and a df
     that cannot answer warns and carries on;
   - an out-of-space failure while reading or decrypting a slice is named as one, never as
     a tape fault or a key rotation;
   - `--verify` hashes each tape file as it streams off the tape;
   - a File 0 stating a layout_version other than 2 is refused, with the commands that read
     that tape's own RESTORE.sh; a missing layout_version warns and reads on as v2 (a damaged
     thunk must never become a hard stop);
   - `tar` joins the two Requirements lines (#363's on-tape item).
   The system guide (File 1) and the Heir Kit cover state the space requirement too. Staged
   slices are unaffected: every changed byte is generated at `volume write`.
2. **The first production binary is `1.0.0`.** `tapectl_version` on every tape read
   `0.1.0` for every commit before it, so no tape could say which writer made it. The value
   changes; the field does not (the 2026-09-24 ruling against adding a writer-commit field
   stands). **The rule from here (ruled 2026-09-30):** the minor version moves whenever
   generated on-tape bytes change, and the patch version for any other build installed on a
   production host, so a tape names both its format generation and its writer. The version
   string itself, and the catalog schema level stamped into the on-tape `catalog.db`, do not
   count as on-tape changes (ruled 2026-09-30); only format or content changes do. Each release
   installed on a production host is tagged `vX.Y.Z` on the commit it is built from, so
   `tapectl --version` names the tag.
3. **A binary change on the production host is a new artifact** (the 2026-09-24 ruling): the
   step-12 rehearsal runs again on the rebuilt binary before the first write. The binary is
   installed only between sessions, never while a stage, write or confirm runs: a binary that
   brings a migration runs it on first open, underneath whatever session is live (#376).
4. **No unit is split by hand.** The operator does not re-cut units to make re-archiving
   cheaper. If a large unit ever changes enough that full re-archiving costs too much, the
   answer is underneath the unit: #12's pre-agreed differential-only shape (the reference is
   the full's isolated dar catalogue, which every tape's envelope already carries and
   `catalogs/` keeps on disk; `snapshot_type` and `base_snapshot_id` remain in reserve), with
   its Copy-as-chain ADR first. Nothing triggers it for the first collection, whose data is
   frozen, and nothing on the first tape blocks it: its full archives become the bases.
5. **Probable duplicates inside one unit are accepted** (about 99 GiB by a size-and-name
   estimate, some 4% of an LTO-6 per copy): the collection fits one cartridge either way, and
   deduplicating would have meant aborting a running stage and hard-linking family data.
6. **No personal recipients on the first collection.** The model stays the 2026-09-28
   ruling's: the family tenant's key files are handed to the people who hold them. Copying
   them off the host is an operational step after the write.

Until the fixes in #376 and #377 land, one operational rule holds: one tapectl writer at a
time, and no `volume abort`, `volume resume`, `staging clean --force` or `db import` while a
write or its confirm runs. Until #378 lands, no `unit tag`, `unit rename` or hand edit of an
archived unit's `.tapectl-unit.toml`: the dotfile is counted as content, so any of them
re-archives the whole unit.

## Amendment, 2026-09-30 (later) — the pre-write full hash is off by default

*Ruled by the CTO on 2026-09-30.*

Tri-layer L1 (`v2-open-questions.md` §2.4) full-hashed every staged slice from disk in the
write session's `validate`, before the tape moved. It is now **off by default**, restored per
command by `--prewrite-hash` (`volume write`, `volume resume`, `volume compact-write`,
`volume compact`, `collection run`, `quick-archive`). By default `validate` checks only that
each staged slice exists at its recorded encrypted size. Frozen generated zones are still
size- and hash-checked, so resume's "frozen zones re-hash byte-identical" rule is unchanged.

Why: L2, execute's inline re-hash of the very bytes streamed to the drive, already guarantees
that no rotted slice is ever sealed (clean abort, tape left unsealed, no copy counted), and L3,
confirm's readback, is unchanged. L1 only moves the detection before the tape starts, and at
production size it costs hours per copy: 1.2 TiB at ~136 MB/s single-core on the production
host. The price of the default is a cartridge pass wasted on the rare slice that rotted in
staging; the remedy is to re-stage that unit and write the cartridge again. No on-tape byte
changes; this is a patch release (1.0.3).

## Amendment, 2026-10-06 — rulings after the first production tape's timeline audit

*Ruled by the CTO on 2026-10-05 and 2026-10-06.* The reasoning and measurements are in
`docs/research/2026-10-06-plaintext-free-staging.md`; the issues carry the details.

1. **Confirm is navigable by default** (#387). After #387 is built, `volume write` confirms with
   the quick tier; `--full-confirm` opts in to the full readback.
2. **RESTORE.sh moves forward-only** (#396), with #405 and #412, as a 1.1.0 on-tape change. The
   CTO reviews the golden re-pin.
3. **The dar catalogues already in the envelopes become heir-usable in 1.1.0** (#418): RESTORE.sh
   reads them, and each tenant envelope gets a backup copy if cheap. Envelope catalogues stay
   uncompressed. A cross-volume index and a new `catalog.db` shape wait for 1.2.0.
4. **Staging writes no plaintext to the staging device** (#370). dar writes its archive to
   standard output; tapectl cuts it into dar slices identical in structure to dar's own and
   encrypts each in memory. dar's retry-on-change is off, so a file changing during staging
   refuses the stage (this amends #367's per-slice pipelining). It ships in 1.1.0 if ready
   before the next tape run, else 1.2.0; only the recorded `dar_command` changes on tape. The
   proof has three layers: by construction, an ungated write audit, and a gated raw-image scan
   with a planted canary as its positive control. The temporary `catalog_snapshot.db` moves off
   staging and `read-slices` directories are named by unit uuid.
5. **Sources are read once** (#364, reversing #354). Each file is hashed as dar reads it, tied to
   dar's read by a stat check before, after, and once more after dar finishes.
6. **The tapectl home device stays encrypted** (it holds file names). On the production host,
   swap is off or encrypted and the service does not dump core.
7. **Per-file data** (#380 option A, #381): paths are stored once per unit with search over
   distinct paths; per-version rows are narrow with the sha256 as 32 raw bytes. dar's catalogue is
   the authority for permissions, owners, xattrs, special files and hard links. The on-tape
   `catalog.db` follows in 1.2.0. `<home>/catalogs` is kept for the life of each version, and
   there is one isolated catalogue per stage set (#419).
8. **Encryption is X25519-only, with a single X25519 escrow identity** (#385), accepted
   explicitly: the media are in the operator's physical custody, the data is personal, and the
   threat model is loss and inheritance, not a state adversary. Revisit if age adds a
   post-quantum recipient type and it reaches a stable release, or if a cartridge's custody ever
   leaves the operator's control.

### Later on 2026-10-06 — the volume-spanning and resilience handoff

*Ruled by the CTO on 2026-10-06*, after a grilling of an external "volume-set spanning,
telemetry and cold-storage resilience" handoff.

9. **A late end of tape: a fill ceiling now, a short seal later** (#391, #420). Mid-write
   handover to a second cartridge (a unit spanning two tapes because the drive ran out) is
   rejected: it has every cost of a short seal plus partial units across cartridges. For the next
   tape runs the planner keeps a fill ceiling and warns on worn cartridges (#391). Later, after
   home2's writes show how much capacity they really use and the drive's behaviour past early
   warning is measured, a **short seal** (#420): the front index declares the tape may end early,
   the seal records where it did, every whole unit counts, and the one cut unit is written whole
   to the next cartridge. Units are never split by the drive.
10. **Slice size defaults to 1 GiB** (`slice_size = "1G"`, was 10G since 2026-07-22): small
    enough to finish inside the post-warning zone under #420, and the most a single-file restore
    or a damage event costs. Existing stage sets keep their size; it is per stage set.
11. **Cartridge telemetry:** keep the chip's lifetime attributes (#299) and show them, with the
    drive's rewrite counters, as a worn-cartridge warning in `volume write`'s pre-flight and
    `cartridge info` (#391). No health-score formula until home2 data sets its thresholds.
12. **No `scrub` command:** `volume verify` records the growth of corrected read errors and
    `audit` flags a cartridge whose rate climbs (#421).
13. **No parity slices** (PAR2/Reed-Solomon) for now: copies on separate cartridges and
    locations are the defence, and LTO's own ECC covers scattered errors. If ever built, parity
    is computed over the encrypted slices so repair needs no key. Revisit if a verify finds an
    unreadable region on a tape whose other copies are also degraded, or if a unit is ever kept
    in a single copy.
14. **No plaintext catalogue on tape:** the encrypted per-tenant dar catalogues already in the
    envelopes are the catalogue copy (#418). **No explicit SCSI cache flush:** the seal's
    synchronous filemark already flushes the drive's buffer before the catalog records the seal;
    the power baseline is documented under #394.
15. **Forward compatibility is built into 1.1.0** (#384). File 0 and the seal carry a
    `requires = [...]` list of features a reader must understand; every reader checks
    `layout_version`, the magic and `requires`, and refuses a tape needing a feature it does not
    know ("this tape needs tapectl ≥ X") rather than misreading it. A reader ignores any key it
    does not know unless `requires` names it, so fields can be added freely. Readers find the
    seal by spacing to end of data and stepping back, File 0's pointer being a hint. #420 later
    adds `requires = ["short-seal"]` and an `ended_after` field; 1.1.0 readers will refuse such
    a tape cleanly, not read it. An heir is covered regardless: each tape carries the RESTORE.sh
    of the tapectl that wrote it.
16. **The fill ceiling defaults to 97%** of the cartridge's capacity (#391), overridable per write
    with `--fill-ceiling`, to be tuned from home2's recorded capacity use.
17. **A unit larger than one cartridge is refused** (#395) with a clear message naming the limit
    for the cartridge generation, at `stage create` and `collection plan`. Planned spanning (the
    planner splits a unit's slices across a named set of cartridges) is designed once any unit
    passes about half a cartridge; #15's mechanism lets it arrive without breaking older readers.

### Later on 2026-10-06 — the 1.1.0 re-pin and the restore rulings

*Ruled by the CTO on 2026-10-06.*

18. **The 1.1.0 RESTORE.sh re-pin is approved** (#396, #405, #412, #418 item 1, #384): forward-only
    navigation; an empty `--to` unless `--overwrite`; dar's skip line fatal; the trailing-only
    padding strip; streaming into dar with `-N` and the envelope's catalogue (`-A`), falling back
    to slices on disk where dar is older than 2.7.21 and no matching catalogue exists (dar 2.7.13
    loses a file's tail streaming without one); `--all`, repeated `--unit`, `--list`, `--path`;
    `--find-envelope` listing every envelope; damage told apart from a wrong key; the `requires`
    and magic checks with the seal found at end of data.
19. **Several units restore to `--to/UNIT`**, in RESTORE.sh and in tapectl alike.
20. **RESTORE.sh's "this tape needs a newer version" text is fixed** ("tapectl 1.1.0") and moves
    by hand only when a new required feature arrives, so patch releases leave RESTORE.sh's bytes
    alone.
21. **gpg is detected and named, not required**: dar 2.7.x aborts under `-Q` without `gpg` on
    PATH and has no option to skip it; RESTORE.sh checks before reading the tape and names the
    package, and the heir documents list it.
22. **The backup copy of each tenant envelope waits for 1.2.0**: it shifts every position after
    the envelopes, through the build, the readers and the write session.
23. **`tapectl restore volume <label> --to DIR [--unit …]`** restores several units from one
    volume in one forward pass (#398), each to `DIR/<unit>`. **`--spool`** forces the
    decrypt-to-disk path on `restore unit`/`restore volume`. **The plaintext sha256 is no longer
    re-checked after decryption** in tapectl's restore: the ciphertext hash plus age's per-chunk
    authentication cover the same bytes.
24. **`writes.write_verified` means "this write was fully read back"** (#392). It is set when a
    confirm of the Integrity tier (every slice's hash checked) completes, and for every completed
    write on a volume when a full `volume verify` passes. A quick confirm, the default after #387,
    leaves it unset.

## Amendment, 2026-10-07 — rulings on the 2026-10-06 batches' questions

*Ruled by the CTO on 2026-10-07* (all recommendations ratified). The batches that raised them
landed on master in de732a7 and 21f93a3; the questions are in their issues.

1. **A continued full readback is dated from its oldest checkpoint** (#410). A full confirm or
   verify that continues an interrupted one records, as its `started_at`, the oldest
   `checked_at` among the files it skipped, so freshness never overstates what was read when. A
   continuation whose oldest checkpoint is older than the volume's resolved
   `verify_interval_days` is refused as a continuation and reads everything again.
2. **`collection run` releases staging after quick confirms**, so on that path no full readback
   precedes the release. Accepted (item 1 of 2026-10-06); the operator guide says so and
   recommends `--full-confirm` on one copy when the data matters.
3. **The 97% fill ceiling replaces the 92% factor** (#391), loosening the gate by 5 points, as
   intended: the 2026-09-24 fill (2.5020 TB on a fresh LTO-6) supports it.
4. **home2 deletes `usable_capacity_factor`** from its config.toml when it installs 1.1.0, and
   takes the 97% default.
5. **Per-verify read-error figures are an events row** (`verify_read_errors`), not columns on
   `verification_sessions`: ADR-0013 §3, a derived figure is not stored beside its facts.
6. **The read-error rate assumes page 0x03 clears at load** (one HP LTO-6 capture). Accepted;
   checked on home2's first two full verifies, and revisited if a drive keeps the counters.
7. **A read-error trend has an absolute floor**: a cartridge is flagged as rising only when its
   newest rate is also above 1 corrected error per GiB, so a first non-zero reading after zero
   is not an alarm.
8. **The oversized-unit refusal checks source size** (#395), before compression. It errs toward
   refusing, and is accepted.
9. **Migration 030 writes NULL for an mtime no i64 nanosecond count holds** (before 1677-09-21
   or after 2262-04-11), with a warning naming the row ids, instead of refusing the migration:
   NULL is what the walk and the rebuild record for the same file, and a refusal blocked every
   command on the host. Malformed text is still refused.
10. **#413's performance test stays on the shared insert path**; a full `rebuild_from_store`
    scenario over a 184k-file MemStore is added beside it, with one ceiling on the whole run.
11. **#409 stays open as "not until spanning"**: under `dar -c -` (item 4 of 2026-10-06) a failed
    stage starts over. tapectl does not forge dar's internal names, and does not keep slices
    after a failed catalogue re-isolation.
12. **`[staging] hash_threads` defaults to 1** until home2's measurements at 1/2/4/8 are in.
13. **Session logs and stage reports are never pruned by tapectl**: they are evidence. The
    operator guide states how fast they grow.
14. **Stage keeps its own tree walk** even when snapshot and stage run in one process: the
    stage-time new-file check (design §2.13) is not skipped.
15. **Named required locations take the tape-only multiplier too** (`snapshot
    mark-reclaimable`), as the distinct-location count does.
16. **Volume status `full` is dropped** by the next migration: nothing writes it.
17. **The threat model is `docs/design/threat-model.md`** (#394), cited from here: it decides
    nothing new and restates the rules ADR-0012 and the code already hold — the adversary is
    loss, decay and inheritance, not a party with custody of a cartridge; the device boundaries;
    power loss; and how the format grows (item 15 of 2026-10-06). Where it and the code disagree,
    the code is the bug.
18. **home2.profile sets `OPS_GROUP=tapectl-ops`** (#393).
19. **`audit` exits 70 (sysexits' `EX_SOFTWARE`) when it errors**, so 2 only ever means
    violations, as #356 did for `volume verify` (#408).
20. **The write family shares one exit table** (#408): `volume write`, `volume resume`,
    `collection run`, `quick-archive` and the `volume compact*` writes exit
    0 sealed and confirmed · 2 an error with the medium untouched (refused before the tape moved,
    or a usage error) · 3 confirm inconclusive (as `volume verify`) · 4 interrupted, resumable
    with `volume resume` · 5 aborted, the session cannot resume · 6 the medium proven bad and
    quarantined · 75 the catalog busy. `collection run` reports the worst outcome among its
    copies.
21. **`report health --json` is an object** `{readings, read_error_trends,
    read_error_rise_factor}`, no longer a bare array. Accepted; nothing in the repo read it.
22. **The 2026-10-06 batches ship in 1.1.0**, still untagged.
23. **Resume continues from min(catalog cursor, files on the medium)** (#403), recorded in
    `layout-session.md`.
24. **The unit's own `.tapectl-unit.toml` is not content** (#378, option A). The unit-root file is
    left out of every change comparison on both sides (the fingerprint walk, the recorded stamps,
    staging's size, sha256 and NEW checks, `unit check-integrity`), and is still recorded and
    still archived. `unit tag`, `unit rename`, a `[policy]` edit, or a changed `compression` or
    `slice_size` mints no Version; a setting takes effect at the next real content change. The
    catalog is the authority for a unit's name, tags and policy; the copy on tape is a record of
    them as of the last archive, kept for self-registering restores (design v4 §2.2), whose key
    is the uuid. `collection sync` and `unit discover` refuse, per unit, two directories carrying
    one uuid in a walk, and a known uuid found in a new directory while its recorded one still
    exists (a copy, not a move). It lands before #383 makes `tenant reassign` rewrite the file.
25. **A serial bound to a live sealed volume is not refused when the tape proves blank** (#400).
    The displacement rule (ADR-0010/0012: erase, then `volume init`, no `--force`) stands; what
    #400 does refuse is a File 0 read error with no blank evidence.
26. **`--policy-aware` and copy distinctness are built** (#144). `--policy-aware` (collection
    plan/run, volume plan) orders the selection so units whose audit findings a write would
    resolve (too few copies, too few locations) go first. Copy distinctness is checked at plan
    time: two copies of one batch on volumes of the same cartridge is refused (that is one copy,
    not two); copies that share a location are named in a warning, because location policy stays
    advisory (ADR-0004) and `audit` still reports it. `docs/design-errata.md`'s "Recast" and
    "Deferred" entries for §2.17 are closed by this.
27. **`config set`, `config add` and `config remove` are built** (#143). They edit config.toml in
    place, keeping its comments and layout, refuse an unknown key by name as every reader does,
    validate the result as `config check` would before writing it, and replace the file
    atomically. A refused edit leaves the file untouched.
28. **The append-only journals are never pruned** (#310): `health_logs`, `verification_results`,
    `events` and the forensic journals keep every row, as logs and stage reports do (item 13).
    `db stats` reports the size of each table, so growth can be seen.
29. **Drive health is read on a schedule** (#309), by its own read-only command and timer, not
    by the audit: the audit unit keeps `PrivateDevices=true` and never reaches a device. A new
    `tapectl drive poll` reads the drive's health pages (and the chip, when a cartridge is
    loaded) through the SCSI generic node only — never a tape node, never a tape motion — and
    journals what it reads verbatim, as a contact of its own, landing as a drive-only reading
    when no known cartridge is loaded. It takes the drive lock without waiting and exits 75,
    reading nothing, when a tapectl command holds the drive. Its `contrib/systemd` service
    allows `/dev/sg*` and nothing else and runs daily; its wrapper pings the health check as the
    audit's does, and a raised TapeAlert or a drive-reported unrecovered error is a `/fail`. A
    read-to-clear page (0x2E) read by a poll is not lost: the journal holds it.
30. **Freshness of a full readback is judged by its start** (item 1's reason carried through):
    `audit`'s `verify_age`, the ADR-0004 Tier-1 evidence (`policy::evidence`), `report
    verify-status` and `volume list` read a full readback's `started_at`, which a continued
    readback dates from its oldest checkpoint, so no display or verdict overstates what was read
    when.
31. **`collection run --full-confirm-first`** reads back the first copy of a run in full and
    confirms the others quickly, the one-copy readback item 2 recommends; `--full-confirm` still
    reads every copy.
32. **The write family's exit table, as built (#408), is ratified**: a signal before the tape
    moves exits 2 (nothing was written); `collection run` keeps exit 1 for a unit refused for its
    dotfile (#285); a busy catalog after a session has begun exits by the table (4, or 3 during
    the confirm), 75 only when nothing was written; `audit`'s usage errors exit 70.
33. **A failure after a copy is sealed and confirmed does not exit 2**: the copy stands, so the
    command exits 0 with a warning naming the step that did not finish (`volume compact`'s
    retirement of the source, releasing staging, recording what followed) and the command that
    finishes it on its own.
34. **Named required locations take the tape-only multiplier everywhere** (item 15 made
    consistent): `audit`, `unit mark-tape-only`, `snapshot mark-reclaimable` and `report
    supersedable` share one predicate in `policy::coverage`.
35. **The never-written cartridge columns are dropped** (`total_bytes_written`,
    `total_bytes_read`, `error_history`), by the next migration, as 026 and 032 did for dead
    states. The age gate of item 1 counts every write on the volume, aborted ones included, when
    it resolves `verify_interval_days`: it errs strict, and is accepted.

Also ruled: the chip's and the drive's wear figures stay in the journal (ADR-0013) and are not
copied into columns on `cartridges` (#299). And **a migration file is named for its position**
in `db::migrations()` — a test refuses one that is not — so two batches that each take "the next
number" are caught before either lands.

## Amendment, 2026-10-12: home2 starts fresh on 1.1.0

Ruled by the CTO, 2026-10-12, after the 1.1.0 integration landed (master 47909ef):

36. **Production on home2 starts over on 1.1.0** with a new catalog, created by
    `scripts/first-run.sh` from step 1, after 1.1.0 is frozen, proven on the real drive with the
    test cartridge, and tagged `v1.1.0`. Nothing is upgraded from 1.0.0, so migrations 027–035
    first run on an empty catalog there.
37. **L6-0001 is erased and reused** as a fresh cartridge. It was the only tape copy of
    `keepsake` (written by 1.0.0, sealed 2026-10-01). The originals stay on disk, so until the
    fresh archive seals and verifies two copies, `keepsake` has no copy on tape. That window is
    accepted.
38. **The 1.0.0 tapectl home (`/srv/archive_meta/tapectl`) and its staging are deleted**, not
    archived. Anything to be kept from it, the key material item 39 keeps above all, is copied
    out first.
39. **The escrow identity is kept**: the fresh `init` adopts the original escrow public key
    (`init --escrow-public-key`, the DR recipe of #139), so the Heir Kit's handwritten secret
    stays valid. The tenants' existing keys are kept as well; how they enter the new catalog is
    settled before step 1 runs (see the follow-up below).
40. **The on-tape authorization of 2026-10-07 ends when v1.1.0 is installed**, as ruled then.

Follow-up, ruled the same day:

41. **The fresh start mints new tenant keys**, the operator's included; only the escrow identity
    (item 39) carries over. Item 39's "the tenants' existing keys are kept" is withdrawn.
42. **An adopt path is built anyway**, for a rebuilt machine whose key holders already hold
    their secrets: an existing age keypair can be registered for a tenant (and for the operator
    at `init`) instead of a minted one, with a documented copy-out from an old home and a
    `first-run.sh` profile setting that uses it. `key import` stays public-keys-only.
43. **The tape-only multiplier applies to every copy and place-count floor** (#423 part 2,
    item 34 extended): `audit`'s copy count and `unit mark-tape-only`'s copy and location floors
    take it, as `snapshot mark-reclaimable` already does, through one rule in `policy::coverage`.
    A unit is not marked tape-only, freeing its source, with fewer copies than tape-only
    policy demands, without consent (item 47).
46. **The multiplier raises copy floors, not the distinct-location count** (ratified
    2026-10-12, #423 part 2): a tape-only unit needs `min_copies` x the multiplier copies, and
    `required_locations` names take it per name (item 34), but `min_locations` distinct places
    stays as set. At the defaults that is 4 copies in 2 places, not 4 in 4. This changes
    `snapshot mark-reclaimable`, which multiplied the distinct-location count until now.
47. **A tape-only shortfall stays a consent gate** (ADR-0008 Tier 2, as `unit mark-tape-only`
    already was): the shortfall is listed, a terminal asks, and `--yes`/`--force` proceed. It is
    not made absolute (Tier 3); item 43's "cannot" reads "not without consent".
44. **A backup copy of each tenant envelope goes on tape in 1.1.0** (#418 item 2, brought forward
    from 1.2.0, item 22): the fresh start means every production tape carries it from the first,
    with no mixed fleet. The operator envelope already has two copies. The catalog.db shape change
    and the cross-volume index stay in 1.2.0. The golden re-pin this needs falls inside the
    2026-10-07 on-tape authorization and is recorded with its commit.
45. **#416's hash-pass and staging-read counts are test-only counters**: counted in the budget
    tests and never recorded in the catalog, so no migration.
48. **The on-tape `catalog.db` takes its third generation in 1.1.0** (#418 R3, brought forward
    from 1.2.0; docs/research/2026-10-06-plaintext-free-staging.md §6.4 and §7): the operator
    envelope's catalog follows the main catalog's narrow `paths`/`file_versions` shape
    (migration 030) and records each file's kind and link target (#381's on-tape half), so a
    catalog rebuilt from tape keeps them. Rebuild still reads generations 1 and 2 by shape. The
    cross-volume per-tenant index (R4), #420 and #388 stay after the first production write.
49. **The 1.0.0 catalog backups in `/srv/local_backup/tapectl` are deleted** with the old home
    (item 38): once L6-0001 is erased they describe nothing that exists.
50. **The escrow public key stays out of git**: `home2.profile` reads it from a local file outside
    the repository (`~/.config/tapectl/home2.local.profile`) or the `--escrow-public-key` flag, so
    the tagged tree and the binary's version stay clean.
51. **`tapectl cartridge erase` overwrites a tape with careful verification** (built in 1.1.0):
    it identifies the medium read-only (chip serial; File 0's label, uuid, layout version and
    dates; seal; front-index totals; or "not written by tapectl"), cross-checks the catalog by
    uuid and serial and refuses a volume the catalog counts as a live copy (`volume retire` stays
    the only way to give one up), asks for the label just read from the tape to be typed
    (unattended: `--confirm-label` must match it; `--yes` alone never suffices), erases, then
    re-reads to prove File 0 blank and the chip serial unchanged, and records the event, a
    contact, and the cartridge (registered by serial, or its retired volume marked erased).
    `first-run.sh` step 13 offers it when `volume init` refuses a sealed tape.
52. **Its default erase is short**; `--long` erases the whole medium, for a cartridge that leaves
    the operator's hands.

## Amendment, 2026-10-13: from the home2 measurements

Ruled by the CTO, 2026-10-13, on the measurements in `docs/runs/2026-10-12-1.1.0-real-drive-proof.md`:

53. **home2 stages two units at once** (`[staging] jobs = 2`, #368: 13 m 08 s at 1 job, 8 m 02 s
    at 2, 7 m 29 s at 4 on seven keepsake units). `hash_threads` stays 1 (#366: no gain at 2, 4
    or 8; the bound is the source's second read, #364). The code default stays 1;
    `first-run.sh` writes the profile's `STAGING_JOBS`.
54. **#426 is investigated before `v1.1.0` is tagged**: a 1.1.0 write used 1.505 bytes of native
    tape per data byte. If the cause is in 1.1.0's write pipeline, the fix ships in 1.1.0.
55. **home2's host check names `java`** (the minecraft server) beside the built-in contenders:
    #426 traced a write's 1.505 native bytes per data byte to host contention (quiet reruns
    measured 1.0000). The profile's `CONTENDER_PROCESSES`, written by `first-run.sh` step 7.
56. **`v1.1.0` is tagged** on master after the real-drive proof (2026-10-13).


## Amendment, 2026-10-15: the 1.1.1 batch

Ruled by the CTO, 2026-10-15, while planning 1.1.1 (a patch: no generated on-tape byte changes):

57. **A blank cartridge needs no `--force` at `volume init` when its blankness is proven** (#434):
    either the chip's lifetime totals read zero MiB written (a never-written cartridge, which has
    no EOD and so cannot be read blank), or this catalog's own `cartridge erase` verified it blank
    and no write contact followed. This narrows ADR-0003's fail-closed File 0 check by evidence;
    every unproven tape still refuses as before.
58. **Tape commands run at raised priority by raising it as root and then dropping to the service
    user** (#432): `tapectl-op` runs `sudo nice -n -10 ionice -c2 -n0 runuser -u <svc> -- tapectl …`
    using the operator's existing sudo; the systemd units set `Nice=` and `IOSchedulingClass=`
    themselves. No limits.d grant and no new sudoers line.
59. **`volume write --init --full-confirm --move-to <location>` makes a further copy in one
    command** (#438). It reuses write's recorded full readback (`--full-confirm`) and write's exit
    table; there is no `--full-verify` on `volume write`.
60. **A cleaning cartridge is its own table** (#430): migration 036 adds `cleaning_cartridges`
    (serial, registered, rated uses); each cleaning is an event and the use count is derived from
    events. `cartridges` is not rebuilt.

Decided by the coordinator from existing rulings, recorded so they are not re-opened:

61. **`drive eject` never sets `cartridge_volumes.unmounted_at`** (#429): migration 020 reserves
    that column for displacement, and coverage reads `unmounted_at IS NULL` as "bound". An eject
    records a contact and an event only.
62. **The ops-group home pointer (`/etc/tapectl/home`) is ignored when the effective uid is 0**
    (#437), so root never acts on the service home and leaves root-owned files in it.
63. **`volume write` and `volume resume` release staging by `collection run`'s rule** (#440): after
    a write returns sealed and confirmed (quick or full), every unit with a completed write on the
    volume is judged by `staging::release::release_if_covered` (the unit's least-covered live
    version against its copy floor, tape-only multiplier included), all or nothing; otherwise
    staging is kept and each short unit is named. `--keep-staging` opts out (first-run step 13
    passes it and runs `staging clean` after its full verify). A failed release is a warning
    (item 33). `staging clean` is unchanged.
64. **`drive eject` and `drive cleaned`'s edges** (#429, #430, decided by the coordinator): an
    empty drive ejects nothing and exits 0 with no record; a cartridge in a drive that is not
    ready is refused (exit 2); a tape node held by a tapectl command or open in another process
    is refused with exit 75 and nothing sent; a failed unload leaves a `failed` contact and no
    event. A cleaning is one `cleaned` event on the drive (`field = 'cleaning_cartridge'`), no
    contact; `drive cleaned` exits 1 when the cleaning cartridge is at or past its rated uses.
    TapeAlert 22 and 23 name the cleaning cartridge, not the drive, as what to replace.

## Amendment, 2026-10-15 (later): the design review's decision list

Ruled by the CTO, 2026-10-15, on `docs/audits/2026-10-15-design-review.md` §4; its §9 is the
plan. Nothing below is built yet.

65. **The 1.1.0 and 1.1.1 diff gets an adversarial code review** (`cf4a371..v1.1.1`, #452)
    before #420 is built: a read-only multi-agent review on the CTO's word, with dimensions drawn
    from the recent misses, run after the `v1.1.1` tag and before the 1.1.2 queue is worked, so
    its findings join that queue.
66. **`verify_interval_days` gains a `[defaults]` level** (#453): 365 on home2 now, through the
    profile and `first-run.sh` step 7, and a code default of 365 in 1.2.0. An archive set's value
    still wins over it, and the key is still not a dotfile key.
67. **`audit` judges verify age per volume as well as per unit** (#454): a `volume_verify_age`
    warning names each volume, with its cartridge and location, whose newest passing full
    readback (dated by its start, item 30 of 2026-10-07) is older than the shortest interval among
    the units on it. The per-unit `verify_age` stays. The operator's remedy for an offsite copy is
    the yearly swap of the home and offsite copies, written in the guide.
68. **Staging a living source** (#455): the operator guide says to stage from a read-only
    snapshot or to hold the source still for the stage's duration, and says what one changed file
    costs; 1.2.0 adds a per-collection snapshot hook so `collection run` reads a snapshot while
    recording the unit's real path. #409 stays "not until spanning" (item 11 of 2026-10-07).
69. **The selector as built is next-fit in name order** (#456): it closes a batch at the first
    unit that does not fit, which `v2-open-questions.md` §7 and the docstring call first-fit. The
    behaviour stands (the alphabetical tape spine); the two texts are corrected with the next
    `src/` change. The §7 premise (2–15 GB units against 2.2 TB bins) is re-examined when any
    registered unit exceeds a tenth of its cartridge generation's capacity; `collection plan`
    shows the largest unit's share so the trigger is visible.
70. **The heir path's only test with real tools is the mhvtl gate** (#457): the ungated suite
    fakes `age`, `mt` and `dd`. This is stated where releases are made, and each run record names
    the age CLI version the gate ran with.

Not adopted on 2026-10-15: the review's items 2 (a `key escrow-verify` that proves the paper
secret), 5 (a drive-generation migration trigger and a `volume copy`), 7 (a compromised-host
paragraph in the threat model) and 8 (an off-host copy of the catalog backup). The review record
keeps them as considered.

## Amendment, 2026-10-16: the 1.2.0 re-pin

Ruled by the CTO, 2026-10-16 ("Approve re-pin"), answering #449's acceptance criterion:

71. **The next re-pin is approved, and it carries exactly these changes to generated on-tape
    text** (#449 and its comments, #448's File 1 half):
    - RESTORE.sh, a lone-unit restore (no `--unit`, no `--all`) says before `RESTORE COMPLETE`
      how many other envelopes this key opened and how many units they list, and names `--all`;
    - RESTORE.sh checks for the tools each mode runs, not every tool in every mode;
    - RESTORE.sh's DAMAGED message says "a key matched" only when one did;
    - RESTORE.sh's work directory is described as it is (the decrypted envelopes, in
      `${TMPDIR:-/tmp}`), and its space check accounts for that;
    - RESTORE.sh exports `LC_ALL=C`, so its greps of dar's output hold in any locale;
    - RECOVERY.md names a unit's dar catalogue only when the envelope holds it;
    - File 1 gives the escrow-key restore with `--list` then `--all`, the drive generations that
      read this tape's generation and the SAS/HBA interface, one unit's disk space, and the tool
      list the script's own checks use.
72. **This authorization is bounded.** It covers the golden re-pin those changes need
    (`tests/on_tape_golden.rs`), recorded in its own commit with the byte changes summarized, and
    it ends when v1.2.0 is installed: from then on a failing golden is a CTO decision again, as
    after item 40.
73. **Two things do not move with it:** RESTORE.sh's "this tape needs tapectl ≥" text stays
    "tapectl 1.1.0" (item 20 of 2026-10-06: it moves only when a new required feature arrives),
    and `requires` stays empty, so a 1.1.x RESTORE.sh reads a 1.2.0 tape and a 1.2.0 one reads a
    1.1.x tape.
74. **The release is 1.2.0** (the version rule of 2026-09-30: generated on-tape bytes change).
    Items 66 (a code default of 365 days) and 68 (the per-collection snapshot hook) were ruled
    "in 1.2.0" before this re-pin was; whether they ride this release is put to the CTO before
    the version bump. #418 R4 and #420 are not ruled for 1.2.0 and stay out.

Ruled the same day, answering item 74's question:

75. **Both ride 1.2.0**: item 66's code default (`[defaults] verify_interval_days` is 365 when
    unset) and item 68's per-collection snapshot hook. The hook is `collection run`'s: a
    `[[collections]]` command run once before the batch is snapshotted and staged, printing the
    path of a read-only snapshot of the collection's root, which the run's snapshot and stage
    read in place of the root while every recorded path stays the unit's real one; a matching
    release command after, whatever the outcome. A failing hook refuses the run before any unit
    is read. `stage create` on its own is unchanged, and `config check` runs neither command.

## Amendment, 2026-10-16 (evening): spanning and the cross-volume index, Round 1

*Ruled by the CTO on 2026-10-16*, answering Round 1 of the design draft
`docs/research/2026-10-16-spanning-and-cross-volume-index.md` (#409, #418 R4). The CTO had asked
the same day for spanning to be designed now and for R4 to be designed and built for 1.3.0.

76. **A Copy of a divided version is counted by its least-covered piece.** Once a version can be
    divided across cartridges, it is as covered as its least-covered piece, each piece's copies
    counted over eligible volumes as today, and pieces from different copies combine. With one
    piece this is exactly today's count. "A unit is as covered as its least-covered live version"
    becomes, one level down, "a version is as covered as its least-covered piece". This is the
    set-aware Copy #12 asked to land as its own ruling. It is built with spanning, not before:
    until then a divided version is refused, so today's count stays right.
77. **Spanning is designed now and built later.** 1.3.0 ships R4 alone. Spanning is built when a
    registered unit passes about half a cartridge (item 17 of 2026-10-06), as its own minor
    release, fencing only the tapes that carry a piece of a divided version with a `requires`
    feature. Nothing in 1.3.0 may foreclose it: R4's unit map carries the piece columns from its
    first release. What a divided unit is divided into (Round 1 question 1) is still open: the
    CTO asked to discuss it before ruling.
78. **R4 is a tenant index plus an operator unit map.** Each tenant envelope lists that tenant's
    units on all volumes as the catalog knows them at the write; the operator envelope adds a
    small map of which volumes hold which version and piece, for every tenant, with no per-file
    rows of other writes. Both are tab-separated text, readable with awk and grep by RESTORE.sh
    and an heir. They need no `requires` entry: older readers ignore new envelope members.
    `catalog rebuild` reads the map as a to-do list of tapes the catalog lacks and never imports
    it (ADR-0001: a claim about a tape needs contact with that tape). The correction behind it:
    each tape's `catalog.db` holds only its own write's stage sets, so before R4 no tape indexes
    another; only the Heir Kit does.

Ruled the same evening, Round 2 (R4 and #477):

79. **R4's tenant index lists units and every path.** Each tenant envelope carries
    `index/units.tsv` (each version and piece of that tenant's units, with the volumes holding
    it) and `index/paths.tsv` (each path of those versions, with its unit, version and piece), so
    an heir holding one tenant key finds which tape holds a file from the newest tape alone. The
    operator envelope carries `index/units.tsv` across all tenants (item 78), without paths.
80. **The index lists every current version with a live copy**: each current version with at
    least one completed write on a sealed, unretired volume, plus the versions this write itself
    carries. A quarantined holder is listed and marked as such, since a quarantined medium may
    still read. Reclaimable and purged versions are not listed.
81. **All eleven of #477's File 1 findings ride the 1.3.0 re-pin** with R4's own changes to
    RESTORE.sh, RECOVERY.md and File 1; File 1 is then read again by a fresh reader with no
    design docs, and the verdict is recorded on #477. The 1.3.0 re-pin is approved for exactly
    these (items 78-81), bounded as item 72 was: it ends when v1.3.0 is installed. `requires`
    stays empty (R4 adds envelope members, which older readers ignore), so RESTORE.sh's "this
    tape needs tapectl" text stays "tapectl 1.1.0" (item 20 of 2026-10-06).

Ruled the same night, after discussion (Round 1 question 1 and its consequences):

82. **A unit may span tapes by its slices, if it allows it.** Spanning is shape A of the draft:
    one dar archive whose slices run across more than one tape. It is allowed only for a unit that
    opts in, through a policy key resolved like the others (dotfile, then archive set, then
    `[defaults]`), off by default. A unit larger than one cartridge is still refused (item 17 of
    2026-10-06) unless it allows spanning, and the refusal names the key. The files-divided shape
    (parts) was considered and not chosen.
83. **Whole units are packed first, spannable units last.** A volume is filled with units that may
    not span, with priority, up to the configured fill ceiling (`[[backends.lto]] fill_ceiling`,
    `--fill-ceiling`); spannable units go after them, so that whatever ends the tape cuts a unit
    that allows it.
84. **A spannable unit is cut by the drive's early warning, not by the plan.** It keeps writing
    past the fill ceiling until the drive reports early warning; the slice being streamed then is
    allowed to finish, and the short seal (#420) is written after it. Its remaining slices
    continue on the next cartridge. This amends item 9 for spannable units only: their split
    follows the drive. Every other unit keeps item 9 (never split; a whole unit cut by an early
    end of tape is written whole on the next cartridge). Spanning therefore depends on #420's
    short seal and the real-drive measurement past early warning; it is built on them, never
    before. Item 10's 1 GiB slices are what finish inside that zone.
85. **A spannable unit is staged whole** before its first tape is written. Its slices are released
    as each range meets its copy floor (item 76, per piece). A spannable unit larger than the
    staging area is refused by name until staging grows.
86. **One copy's span stays on one LTO generation**: the planner refuses to continue a span onto a
    cartridge of another generation, so one drive reads every tape of it.
87. **Vocabulary** (CONTEXT.md): Stage set, Slice and Spanning are defined; "partition" (LTO
    cartridges have partitions), "member" (envelopes are tar archives with members), "chunk"
    (age's 64 KiB chunks) and "volume set" (tapectl has stage sets and archive sets) are kept away
    from spanning. "Part" was proposed for the shape not chosen and is not adopted. A piece in
    item 76 is, under spanning, the range of a version's slices on one volume.
88. **RESTORE.sh restores a spanning unit either way, and the reliable way must exist.** The
    baseline reads each tape's slices of the unit into scratch space, then runs dar once over all
    of them: the most reliable, needing scratch for the whole unit. Where the space is not there,
    the heir may choose one dar run fed slice by slice, pausing at each tape's end for the next
    cartridge, which is accepted only when its front index lists the next slice's ciphertext hash
    (a keyless check). Each tape alone still restores every whole unit on it and names the
    spanning units that continue elsewhere; R4's index says where.
89. **tapectl's own restore prompts for each cartridge** a spanning version needs, by label and
    chip serial, in order (tapectl drives no changer). `restore unit` refuses up front, by name,
    a version it cannot complete from the live volumes; `restore volume` restores the whole units
    on one tape and names the spanning units it could not finish.
90. **Spanning is built right after #420's short seal**, whatever the unit sizes, for the tape
    fill opt-in spanning gives. This replaces item 77's trigger (a unit past half a cartridge);
    the rest of item 77 stands (1.3.0 ships R4 alone; spanning is its own minor release, and only
    tapes carrying a range of a spanning version are fenced by `requires`).
91. **#409 closes as an accepted cost, to be revisited with data.** A failed stage restarts its
    unit, spannable units included: one dar archive per version cannot resume (item 11 of
    2026-10-07), and the only resumable shape, a version divided into separately archived parts,
    was not chosen (item 82). The cost is bounded by the staging area (item 85); the shipped
    mitigations stay (every slice synced, in-flight space accounting, the refusal of a source
    changed during the read, item 75's snapshot hook). Spanning's build includes a report of
    failed stages and the hours each lost, derived from the facts the catalog already keeps. Once
    spanning has run, that data is reviewed with the CTO, who names the threshold at which the
    parts question reopens; none is set before the data exists.

Ruled 2026-10-17, refining spanning:

92. **No unit is larger than one tape, spanning or not.** Item 82's exception (a unit larger
    than one cartridge admitted if it allows spanning) is withdrawn: item 17 of 2026-10-06 refuses
    every unit larger than one cartridge, and spanning exists only to fill tapes, never to admit a
    unit that could not fit on one.
93. **Consecutive copies at one location make a whole tape.** When copies of a spanning version
    are written one after another onto one location's cartridges, the tape after copy k's cut
    begins with copy k+1's head, slices 1 to K (cut at the same slice as copy k, a planned point
    rather than early warning), followed by copy k's tail, slices K+1 to N. That tape holds the
    version whole and in slice order, and restores it alone in one forward pass; item 92 makes
    sure it fits. Copy k+1's tail begins the next tape the same way, and the last copy's tail
    simply begins its tape. Every slice is then on as many distinct volumes as there are copies
    (item 76): with two copies, the middle tape is one whole copy and the tapes either side of it
    together are the other, so losing any one tape leaves a restorable copy. This amends items 83
    and 84 for those tapes only: copy k+1's head is placed first and ends at K. Copies bound for
    different locations never share a cartridge, so this applies within one location.
94. **A spannable unit larger than one tape is admitted after all, starting early** (amends item
    92, ruled the same day). A unit that allows spanning and is larger than one tape may span. It
    does not wait behind whole units: it starts as early on its first tape as it needs to touch
    the fewest tapes (with early warning at about 2.5 TB on LTO-6, a 3.5 TB unit touches two
    tapes instead of three), and the whole units it displaces fill in after its tail on its last
    tape, so tape fill is unchanged. It is still refused if larger than the staging area (item
    85), which on home2 today is below one LTO-6 budget, so nothing changes there until staging
    grows. Item 93's whole-tape copy cannot exist for such a unit; its copies still combine slice
    by slice (item 76). A unit that does not allow spanning is still refused above one tape.
95. **A spannable unit that fits on one tape keeps item 83's place**: whole units fill to the
    ceiling, it goes last and spans, so the tape fills to early warning. The early start of item
    94 is only for a unit larger than one tape.

Ruled 2026-10-17, measuring drives instead of assuming them:

96. **A profiling toolkit is built, as scripts.** One generation-agnostic script under `scripts/`,
    absorbing `scripts/lto6-measure.sh` and the past-warning fill (#420), run on a named test
    cartridge under the same serial-checked consent, writes a report and emits a
    `[[backends.lto]]` block that `config check` accepts, each derived value naming the run it
    came from. This amends the 2026-09-14 ruling "`volume calibrate` is not built; capacity is
    settled by rehearsal": its reasoning, that a measured constant buys accuracy and not safety,
    held while every write stopped at the fill ceiling, but spanning cuts at the drive's early
    warning and #420's short seal needs measured room past it, so measured figures now buy tape.
    It stays a script, not a tapectl command, so a measurement change needs no release.
97. **A profile is keyed by the drive and the generation**: the drive's vendor, product and
    firmware (`sg_inq`) and the medium's generation. The media maker (MAM; only Fujifilm and Sony
    make LTO tape, whatever the label) is recorded in every run but is not a key, so the data can
    show later whether it matters. The emitted block sets drive-level keys only (`fill_ceiling`
    now; the post-warning room and the LBP method as #420 and #388 are built): capacity stays a
    property of the cartridge (ADR-0010), and vendor facts such as MAM's capacity unit go into
    `src/media.rs` by code review, with the run report as evidence.
98. **Wear is recorded now and fitted with data.** The default fill ceiling stays conservative
    (97%; a fresh cartridge delivered 100.08% of its nominal capacity before early warning on
    2026-09-23). Every profiling run, and once spanning is built every tape that ends in a span
    (cut at its real early warning), records the real end-of-tape point beside the cartridge's
    MAM wear (loads, lifetime writes, the per-use error history) and the drive's rewrite counters.
    When the data supports it, a fitted per-cartridge wear allowance is put to the CTO; until then
    item 11 of 2026-10-06 stands (a worn-cartridge warning, no formula).
99. **With no spannable unit queued, whole units are planned past the fill ceiling and count.**
    The units staged when a write session starts are listed in the front index beyond the fill
    ceiling (the tape "may end early", #420), and the session writes until the drive's early
    warning. Every whole unit finished before the cut counts as a copy (item 9); the one the cut
    interrupts counts as nothing on that tape and is written whole on the next. The front index
    overstates by at most that one unit, and the short seal says where the tape really ended.
    Units staged after the session began are not written onto it; they wait for the next tape.
    Considered and not chosen: writing whole units past the ceiling without listing them, never
    counted, known only to the catalog.
100. **The room from early warning to the hard end is measured, and it caps the slice size.** The
     #420 fill (`scripts/lto6-fill.sh`) walks past its seal to the hard end by default
     (`--no-hard-end` skips it) and records that room beside the drive's own figure (page 0x0c,
     "minimum native capacity from EW to EOP": 99,008 MB on the HP LTO-6, 2026-09-23). The
     profiling toolkit (item 96) records it per drive as a drive-level key. A slice plus the seal
     must fit in half the smallest such room among the configured drives (a 2x margin for wear
     and variance), the lower of the measured and the drive-reported figure being used; `config
     check` and `stage create` refuse a larger `slice_size`. The default stays 1 GiB (item 10 of
     2026-10-06: also the most one damaged slice or a single-file restore costs) unless the room
     is smaller. If st refuses every write after the warning, the walk cannot run; that is itself
     #420's finding, and the drive-reported figure is the only one.
101. **Copies protect slice by slice, and a bad chunk costs only itself** (both in 1.3.0). Each
     slice is already its own age file under a fresh key; what failed was coarser. (a) A slice
     that fails its ciphertext hash on one tape is read from another copy holding the same slice
     (matched by its `sha256_encrypted`, which is equal across copies because they are written
     from one staging): `tapectl restore` asks for that cartridge by label and serial, and
     RESTORE.sh accepts slices from a second tape or a directory. A unit whose copies are damaged
     in different slices then still restores whole. (b) tapectl's own restore skips an age chunk
     that fails authentication, leaving a hole instead of stopping, so a 64 KiB defect costs 64
     KiB and the files in it rather than the rest of its slice; no unauthenticated byte is ever
     written, and dar's per-file checks name the damaged files. RESTORE.sh, which runs the `age`
     program, cannot do (b). Item 81's 1.3.0 re-pin widens to carry RESTORE.sh's half of (a),
     still ending when v1.3.0 is installed. Item 13 (no parity) stands: copies remain the defence,
     now at a finer grain.
102. **A damaged or missing file is filled from another copy of the same version** (1.3.0, with
     item 101). Two copies of one version may come from different stagings (written at different
     times to different places), so their slices differ while their files do not: staging
     records every file's sha256 for the version and refuses a re-stage whose hashes disagree.
     After a restore from one copy, the files that came back damaged or missing are restored from
     another copy of the same unit and version, whatever staging it came from, reading only the
     slices that hold them through that copy's dar catalogue, repeated across copies until the
     unit is whole or none is left. tapectl checks each filled file against the version's
     recorded sha256; RESTORE.sh writes the list of files it could not restore into `--to`, and a
     second run against another tape restores only those paths, overwriting only them, matched
     by unit and version and confirmed by dar's own per-file checks. Other versions are not used
     as sources, even where a file is unchanged. Item 81's 1.3.0 re-pin covers RESTORE.sh's half.
103. **The heir checks every restored file against its recorded sha256** (1.3.0, same re-pin).
     dar's per-file check is a short checksum, not a hash: two equal byte flips can cancel, and a
     test restored a damaged file with no error. tapectl's own restore checks the sha256 staging
     recorded for every file (item 102); RESTORE.sh had no such record. Each tenant's
     `index/paths.tsv` (item 79) gains a `sha256` column (the file's recorded content hash, empty
     where none was recorded), and after every RESTORE.sh restore and fill each restored regular
     file is checked with `sha256sum` against it; a mismatch goes on the damaged-file list, so
     `--fill-from` can repair it from another copy. `--no-file-check` skips the check. The column
     needs no `requires` entry (a reader ignores a column it does not know).
104. **The 1.3.0 re-pin was widened for the fresh reads of File 1** (CTO, 2026-10-19). File 1 was
     read three times by a fresh reader with no design docs (#477): each read's findings inside
     #477's topics were fixed in 1.3.0, and after the third ("mostly"; two SERIOUS findings, both
     about enumerating a whole box) the CTO ruled "fix the two, then tag". RESTORE.sh gained
     `--where --all` (every unit the index names, no cap) and File 1 a done rule that counts every
     tape opened with the key, every listed unit restored at its newest version, and names a tape no
     key opens as not done. The RESTORE.sh pin moved five times in 1.3.0, each in its own commit
     (`6c7bb948…` to `95862b49…`); MANIFEST.toml's did not. Item 81's bound stands: the
     authorization ends when v1.3.0 is installed. The third read's remaining minor findings are
     #481, for the next re-pin.

Ruled 2026-10-19, after v1.3.0 was tagged:

105. **A 1.4.0 re-pin now, for #481.** The third fresh read's remaining minor File 1 findings ship
     in 1.4.0 rather than waiting for the short seal or spanning: File 1's text only (RESTORE.sh's
     bytes do not move unless a finding cannot be met otherwise, and then the CTO is asked), then
     another fresh read with its verdict recorded on #481. File 1 names the public repository,
     https://github.com/mikmorg/tapectl, beside the release File 0 names, as one place to find
     tapectl (a URL may rot over decades). home2 installs 1.4.0 instead of 1.3.0; the on-tape
     authorizations of 1.2.0, 1.3.0 and 1.4.0 (items 72, 81, 104, 105) all end when the release
     home2 installs is installed. 1.4.0 also carries #479 (the profiling toolkit and item 100's
     post-warning key), which changes nothing on tape.
106. **A tape may be rewritten in place, even when it holds the only copy** (CTO, 2026-10-19). A
     `volume rewrite SOURCE` command reads the source's live slices into staging, retires the source,
     erases its cartridge, initialises a new volume on the same cartridge and writes the staged
     slices to it, so the space reclaimable and purged versions held is freed without a second
     cartridge. When every live slice on the source has a copy on another volume, it runs under the
     usual consent (ADR-0008 Tier 2 when the retirement leaves a version below its policy). When some
     live slice has no copy anywhere else, the retire family's absolute zero floor (2026-09-14) is
     amended for this one command only: it proceeds after every staged slice has been re-read from
     the staging disk and matched against its recorded ciphertext hash, and only on an explicit typed
     consent that names the risk (from the erase until the new volume seals and passes a full
     readback, the staging disk holds the only copy of those units) — the source's label typed at a
     terminal, or a flag that names the label for an unattended run; `--yes` and `--force` do not pass
     it. The write's confirm is the full readback, and the staged slices are released only after it
     passes; until then no release path may free them, and a failure after the erase leaves them
     staged with the command that resumes the write named. Every other retire path keeps the absolute
     floor. A candidate planner suggests which compaction candidates to merge onto one destination.
107. **tapectl's restore takes `--key FILE`** (CTO, 2026-10-19, 1.4.0). `restore unit`, `restore
     file`, `restore volume` and `catalog rebuild` accept `--key FILE` (repeatable): an identity used
     for decryption in that command only, never copied into the home, never registered as the
     operator's or the escrow's identity (ADR-0005 stands: no command replaces a registered escrow
     identity). An heir holding only the escrow key runs `init` with the escrow PUBLIC key as today,
     `catalog rebuild --from-volume --key escrow.key`, then `restore unit --key escrow.key`, and so
     gets tapectl's chunk-level salvage and file fill, which RESTORE.sh cannot do. File 1's "tapectl
     itself" section says so. File 1 may also link age's release page (github.com/FiloSottile/age)
     for the `age` tool, which Debian 10 does not package.
108. **The fifth fresh read of File 1 is the last before v1.4.0** (CTO, 2026-10-19). Read as an heir
     holding only the escrow key, the 1.4.0 guide drew "mostly", one SERIOUS finding and eleven
     minor ones. The serious one: with the operator envelope and its backup unreadable, `--all`
     restores one tenant's units and every check in "Did the restore get everything?" still passes;
     the checklist gains a fourth item comparing the destination with `--find-envelope`. The
     minors that were wrong or confusing are fixed with it (File 1 text only; RESTORE.sh's bytes
     do not move). The rest are #485, for the next re-pin. 1.4.0 is tagged without a sixth read:
     every fresh read finds new edges, so a read that finds no serious gap left unfixed is the
     stopping rule.

Ruled 2026-10-19, after v1.4.0 was tagged:

109. **1.5.0, a re-pin for #485** (CTO, 2026-10-19). The fifth fresh read's remaining findings ship
     now, as 1.5.0, instead of waiting for the short seal. File 1 and RECOVERY.md text only:
     RESTORE.sh's bytes do not move, so the one finding that would have moved them (a `dar_command`
     column in `--find-envelope`'s table, for an escrow-only heir judging a unit's disk room) is met
     in File 1 by a shorter manual route instead. #485's item 5 (tapectl reachable only from its
     repository) is met outside the tape: the Heir Kit carries a copy of the tapectl binary that
     generated it. Each finding is fixed, or ruled out with its reason on #485; then one fresh read,
     under item 108's stopping rule. home2 installs 1.5.0 instead of 1.4.0, and the on-tape
     authorizations of 1.2.0 through 1.5.0 (items 72, 81, 104, 105 and this one) all end when it
     is installed.

Ruled 2026-10-20, after the #420 profile on home2 (`docs/runs/2026-10-20-lto6-profile-and-lbp.md`):

110. **#420 is built now, and its own acceptance run proves the readback past the early warning**
     (CTO, 2026-10-20). The profile measured what the short seal needs:
     - st refuses one write in two after the warning, instantly, and a writer that retries each
       refusal wrote a 1 GiB slice and the seal;
     - the drive guarantees 99,008 MB past the warning;
     - 110 GB were written there before the walk's cap.
     Nothing written past the warning was read back, because READ POSITION does not answer through
     st on home2. Rather than a second profile run first, #487 gives the fill writer a readback
     that spaces by filemarks (proven on mhvtl). #420 is then built. Its real-drive acceptance run
     fills a test cartridge to the warning and must read the post-warning slice and the seal back
     before #420 ships. A failed readback there stops #420; it does not re-scope it.

Ruled 2026-10-20, on #420's build plan (the forks the plan found that items 76-100 did not answer):

111. **Every 1.6.0 tape fences out older readers.** File 0 of every tape written by 1.6.0 or later
     carries `requires = ["short-seal"]`, whether it sealed full or short. The envelopes' MANIFEST.toml
     carries the declaration too, so its golden pin moves with RESTORE.sh's. A 1.5.0 reader refuses
     every 1.6.0 tape by name, never half-reading one. The short seal itself carries
     `requires = ["short-seal"]` and `ended_after = K`, as `volume-format-v2.md` §1.2 reserved. The
     front index and RECOVERY.md say the tape may end early and that the seal says where. Considered
     and not chosen: fencing only a short seal, so 1.5.0 would still read a full 1.6.0 tape. A
     consequence: the Heir Kit's copy of tapectl must be 1.6.0 or later once a 1.6.0 tape exists,
     so the kit is regenerated when 1.6.0 is installed.
112. **A cut unit's rows become `cut`.** Migration 038 adds the write status `cut` and
     `volumes.ended_after`. A `cut` row is never a copy. Its slices that reached the tape stay
     recorded (spanning, #478, uses them). It does not block releasing staging once the unit's
     version is written whole elsewhere. Units planned after the cut also become `cut`. Considered
     and not chosen: deleting the rows and logging an event.
113. **A plan reaches past the fill ceiling to 100% of nominal capacity, and only with
     `post_warning_bytes`.** This resolves item 99's two sentences ("the units staged when a session
     starts" and "overstates by at most that one unit") for a staging area holding more than one tape.
     Whole units are added past the ceiling while the plan's end stays at or below the cartridge's
     nominal capacity, and only when the drive declares `post_warning_bytes`. Without it, plans stop
     at the ceiling as today, but an unexpected early warning still seals short.
114. **A write that saw the early warning always reads back what it wrote past it.** At most
     one slice and the seal, whether the tape then sealed short or (the warning landing in the last
     slice) full. This happens under every confirm tier, so a block st refused but the drive kept
     is caught on every such tape, not only in item 110's acceptance run. (Coordinator's call
     within item 110, not a CTO fork; `volume-format-v2.md` §4.3 W9.)
115. **The acceptance run fills with a synthetic stage set.** home2's staging area is smaller than
     one cartridge. In a throwaway home, a test fixture adds one stage set whose slice rows all
     point to one real 1 GiB ciphertext file, placed between real units. The write reaches the
     early warning, the cut is real, and so are the restore, rebuild and rewrite-on-the-next-tape
     of the real units around it. Considered and not chosen: 2.6 TB of real staged data.

Ruled 2026-10-20 (later), on the coordinator's round of open questions:

116. **1.6.0's golden re-pin is authorized for the moves items 111-115 name, and nothing else.**
     These are File 0's `requires = ["short-seal"]` line, MANIFEST.toml's `may_end_early = true`,
     and RESTORE.sh's reading of the short seal (`volume-format-v2.md` §4.2: the seal read after
     File 3, the file map trimmed to `ended_after`, cut units refused or marked by name,
     `KNOWN_FEATURES` and the "needs tapectl 1.6.0" text). The coordinator re-pins without a
     further review. Any pinned byte that moves for another reason goes to the CTO first. The
     authorization ends when v1.6.0 is installed on home2.
117. **The 1.6.0 acceptance run is authorized** (items 110 and 115) on test cartridge EW7VWMVKF6
     in a throwaway home, once the whole chain is green on the 1.6.0 candidate. The coordinator
     tells the operator when it is ready, and the operator loads the cartridge and starts it.
     #488's drive phase (about 2 hours, research build for measuring only) is approved for the same
     day in a separate load. It leaves out the loads that need the host owner, the java service
     (L3) and CPU pinning (R11).
118. **home2 installs 1.6.0 with `post_warning_bytes = "99008M"`** in its `[[backends.lto]]` block
     (the profile's `--emit` figure), after the acceptance run passes, so item 113's planning past
     the fill ceiling is live in production.
119. **Logical Block Protection (#388) is built after #420 and #478.** Its open questions
     (`docs/research/2026-10-16-logical-block-protection.md` §9) are put to the CTO then.
120. **LTO-5 will be written from home2's LTO-6 drive.** #482's real-drive evidence (a real LTO-5
     cartridge through init, write, verify, restore and RESTORE.sh) is deferred until the CTO
     asks for it.

Ruled 2026-10-21, on #478's design questions, round 1 (the draft is on #478; built after #420
lands, as 1.7.0):

121. **A range has its own write status, `range`.** A *range* is the run of one stage set's slices
     on one volume (item 87's "piece"). A write of a spannable set that the early warning ended
     inside it gets a `range` row (migration 039 rebuilds `writes` as 038 did). 1.6.0's `cut` keeps
     item 112's meaning: never a copy, never holding staging. Whether a set may span is frozen into
     the write when it is planned, because the dotfile is read at use. `range` joins
     `write_reaches_tape` in the same change, so retire, rewrite and `holders_of` see it, and every
     site reading `status = 'completed'` is sorted by what it means. The range is the row's
     `written` positions, with `pending` past the cut. Considered and not chosen: reading `cut` per
     slice for a spannable set, and recording a range as `completed`.
122. **The catalog records no copy or span identity** (item 93). The planner works from per-slice
     shortfalls. On each tape it lays out a spanning set's owed slices first (the lowest owed slice
     first, as one unbroken run in slice order), then whole units, then spannable units last. With
     a copy target of 2 this yields item 93's layout. A volume holds at most one unbroken range of
     a stage set. Considered and not chosen: a `spans` table.
123. **A span tape plans the rest of its spannable set past item 113's bound**, and the early
     warning ends the range. This applies only on a drive that declares `post_warning_bytes`.
     Without the key, a spannable unit past the fill ceiling is refused and the refusal names the
     key. Whole units planned after a span's tail keep item 113's bound. Considered and not chosen:
     keeping item 113's bound (a fresh cartridge would then end the range at a planned cut,
     against item 84), and a second bound of nominal plus `post_warning_bytes`.
124. **Every tape whose plan holds a slice of a spannable set states `requires` with
     `"spanning"`.** The spelling `requires = ["short-seal", "spanning"]`, with the space, is
     normative: without it RESTORE.sh reads the line as the single feature `short-sealspanning`.
     There is no new front-index type. Considered and not chosen: fencing every 1.7.0 tape
     (against items 77 and 90), and fencing only continuation tapes (tapectl checks File 0 at
     contact, so that fence comes too late).
125. **A range's MANIFEST.toml block lists every slice of the set**, each with its hashes, and gives
     `tape_position` only to the slices this tape plans. The block states `may_span = true`. From
     any tape of a span, a reader can accept any other tape of it by hash (item 88), and a rebuild
     records every slice. Whole-unit blocks stay byte-identical, and a second pinned case covers a
     range block. Considered and not chosen: listing only this tape's slices, and a separate
     envelope member.
126. **Nothing new is readable without a key.** The seal, its grammar, its pin and File 3 stay as
     1.6.0 left them. With a key, the range is the MANIFEST's positions trimmed by `ended_after`:
     tape 1's envelope says the rest is on a later tape, and a later tape's `units.tsv` carries
     `first_slice`/`last_slice`. A tape never names another tape written after it (ADR-0001).
127. **Item 76 in SQL: per stage set, the least-covered slice.** A slice's copies are the distinct
     eligible volumes holding a written position of it in a `completed` or `range` row. A version's
     copies are the sum over its stage sets of each set's least-covered slice, and slices of two
     stage sets never combine (item 102). Locations use the same minimum, and a deposit of a range
     volume counts for that range. With whole writes only, this is exactly the 1.6.0 count. It
     changes `copy_count_expr`, `location_count_expr` and `eligible_writes`, and the
     catalog_budget pins move on purpose. Audit's verify age is the oldest of each range's newest
     readback. The retire floor (`versions_at_stake`) sees only `current` versions, so this does
     not protect a version still being spanned; item 128 rules that. Item 138 corrects "exactly the
     1.6.0 count".

Ruled 2026-10-21, on #478's design questions, round 2:

128. **A spanning version becomes `current` once every slice is on a sealed volume, and the retire
     floor protects it before then.** `versions_at_stake` widens: a version with a `range` row on
     an eligible volume is at stake when that volume is the only holder of any of its slices
     (`sole_slices`, widened to match). Audit names a span still in progress and the slices it is
     missing. Considered and not chosen: promoting at the first range's seal (the unit would read
     0 copies for the whole span), and promoting as here but releasing nothing until the set is
     complete (staging would hold the unit for the whole span).
129. **Staging is released slice by slice**, recorded as `stage_slices.released_at` (migration
     039). The #402 checks accept a missing slice file only when that mark is set, and the release
     gate's refusal names the slices still short of copies (a new `ReleaseBlocker` variant). This
     is safe only with item 128: without it, at a copy target of 1, slices 1..K are released after
     tape 1, the version is not yet current, retiring tape 1 meets no floor, and 1..K are gone
     everywhere. Considered and not chosen: releasing the whole set once its least-covered slice
     meets the floor (against item 85).
130. **`catalog rebuild --from-volume` of one tape of a span records what that tape shows.** All N
     slice rows come from the MANIFEST (item 125), with positions only for this tape's slices, and
     the row is `range` when the block says `may_span`. The version reads 0 copies until its other
     tapes are rebuilt. The to-do list names the missing slices, and their tape when a newer
     index says which. Adoption (#360) accepts a range row. Considered and not chosen: rebuilding
     only the whole units, and refusing unless every tape of the span is given (ADR-0001: a
     rebuild records what the tape proves).
131. **tapectl's restore crosses cartridges by streaming.** It chooses the fewest cartridges in
     slice order, a live whole copy first, asks for each by label, sticker and serial (the
     existing `supply` machinery and `holders_of`), and streams across the swaps. `--from` must
     name a cartridge holding slice 1. A version with any slice on no live volume is refused before
     the first cartridge is asked for. `--spool` copies to scratch space first instead.
132. **RESTORE.sh's default reads each tape's range into `--scratch` as ciphertext**, checking every
     slice against that tape's front index, and accepts the next cartridge only when its front
     index lists the next slice and its seal covers that position (§4.2 R5). It then decrypts into
     one dar run, so only ciphertext sits at rest. `--stream-tapes` instead feeds one dar run
     through pipes across the swaps. Whether dar waits on a pipe across a cartridge change is
     unverified, and the mhvtl leg settles it. Considered and not chosen: decrypted dar slices in
     scratch, and choosing the stream automatically when scratch is short (against item 88's
     "heir's choice").
133. **`volume rewrite` refuses a volume holding a range in 1.7.0**, naming the range. Carrying a
     range forward is its own design and nothing needs it yet.
134. **Item 93's "one location" is met after the plan, not in it.** The planner works from per-slice
     shortfalls without knowing the destination. The write tells the operator which tapes make up
     each whole copy ("keep these together"), and audit's per-slice location count checks it.
     Considered and not chosen: the destination as a plan input.

Ruled 2026-10-21, on #478's design questions, round 3 (the design is complete; the build waits for
#420 to land):

135. **1.7.0's golden re-pin is authorized for the moves items 121-134 name, and nothing else.**
     These are:
     - RESTORE.sh: `spanning` in `KNOWN_FEATURES`, its handling of a range, both cross-tape modes
       (item 132), one NOT ON TAPE line for a planned range past the end, and the "needs tapectl
       1.7.0" text;
     - a new pinned MANIFEST.toml case for a range block (item 125);
     - File 0's and the seal's `requires`, set per tape (item 124);
     - File 1's glossary and a section on a unit across tapes;
     - RECOVERY.md's range section.
     The short-seal pin, File 3, the seal grammar and whole-unit MANIFEST blocks do not move. The
     coordinator re-pins without a further review. Any pinned byte that moves for another reason
     goes to the CTO first. One fresh read of File 1 for a two-tape span comes before the tag,
     under item 108's stopping rule. The Heir Kit is regenerated when 1.7.0 is installed. The
     authorization ends when v1.7.0 is installed on home2.
136. **The mhvtl proof is one gate leg**, judged by test name, with the early-warning test hook on
     tape 1's write. It proves:
     1. two copies across three virtual cartridges laid out as item 93 describes (rows `range`,
        `completed`, `range`; 2 copies);
     2. RESTORE.sh's default mode from tapes 1 and 3, and from tape 2 alone;
     3. `--stream-tapes` across an `mtx` swap with a long wait at the swap (item 132's open fact);
     4. `tapectl restore unit`;
     5. the retire floors;
     6. item 128's protection at a copy target of 1;
     7. a rebuild of tape 3 alone;
     8. a span over three tapes (item 94).
     Considered and not chosen: folding the checks into `short-seal-acceptance.sh --mhvtl`.
137. **The real-drive proof uses the one test cartridge, EW7VWMVKF6, as two volumes in turn.** Tape 1
     is filler up to the fill ceiling, then about 100 GB of a real spannable unit cut by the real
     early warning. It proves:
     - the `range` row;
     - the readback past the warning;
     - RESTORE.sh's default mode spooling tape 1's range into scratch;
     - a rebuild of tape 1.
     Then the cartridge is erased, the continuation is written as tape 2, and the restore finishes
     from scratch plus tape 2. `--stream-tapes` is proven on mhvtl only (item 136), because it
     needs both tapes at once. Considered and not chosen: a second test cartridge. Item 139 amends tape 2.

Ruled 2026-10-21, on the forks #478's build plan found (scratchpad `p478/plan.md`, drafted against
`c9c5877`):

138. **Item 127's sum credits each tape, deposit and place to one stage set only.** It credits the
     lowest-numbered stage set of the version that the tape, deposit or place holds. Item 127 said
     its sum is exactly the 1.6.0 count when every write is whole. Without this rule it is not, in
     three cases:
     - two stagings of one version on one tape count that tape twice (`compact-read` can make
       this);
     - two stagings at one place count that place twice, so a `required_locations` policy that is
       not met would read as met;
     - a stage set with no slice rows reads 0 where 1.6.0 counts its write. Such a set counts its
       whole writes.
     With this rule the count equals 1.6.0's for whole writes and item 127's for one stage set.
     Where it is wrong, it under-counts, and only when two stagings of one version share a tape.
     Considered and not chosen: the plain sum, and the fewest tapes or places whose loss leaves no
     staging whole (exact, but hard to keep correct and fast in SQL).
139. **Item 137's tape 2 is a whole copy, not a continuation.** On one cartridge the continuation
     cannot be made in one catalog:
     - re-initialising the cartridge as tape 2 marks tape 1 `erased` (binding records the
       displacement), so slices 1..K hold no copy and tape 2 is planned from slice 1;
     - retiring tape 1 first meets item 128's floor;
     - at a copy target of 1, slices 1..K were released after tape 1.
     So tape 1 is written with `--keep-staging`, and tape 2 is a whole copy. RESTORE.sh still
     finishes from tape 1's spool plus tape 2, accepting tape 2 because its front index lists
     slice K+1. Everything only real hardware shows is still proven there. tapectl's continuation
     row (a range K+1..N) is proven on mhvtl only (item 136, proof 1). Considered and not chosen: a
     second test cartridge.
140. **RESTORE.sh prints one NOT ON TAPE line for the planned files past the end of every short
     tape**, span or not. This is one code path. The expected text moves with it in the gate's
     `heir_short_*` checks, `short-seal-acceptance.sh`, File 1's examples and
     `volume-format-v2.md` §4.2. It is within item 135's authorization.
141. **File 1's catalog query for the heir includes range rows**, with their slice runs, so an heir
     querying the envelope's `catalog.db` finds a spanning unit on its tapes. It is within item
     135's authorization. (Correction of fact, 2026-10-22: the query File 1 gives the heir reads
     the Heir Kit's catalogue, `catalog.db.age`, whose `writes` table holds the range rows. The
     operator envelope's `catalog.db` has no `writes` table, `volume-format-v2.md` §1.4. The
     ruling stands for the catalogue the query reads.)
142. **`volume rewrite` never writes a range.** A spannable unit a rewrite carries is planned and
     recorded as whole, and is cut if the early warning comes, as in 1.6.0. This follows 1.6.0's
     rule that a rewrite never plans past the fill ceiling, because it may hold a unit's only copy.
143. **Item 102's fill of a damaged file takes only a whole copy as its source in 1.7.0.** A range
     is never a fill source, and the refusal says why. Item 93's layout usually gives a spanning
     version a whole copy.

Ruled 2026-10-23, on a fork #478's build found (task H2, `catalog rebuild` of a range tape):

144. **`catalog rebuild` promotes a spanning version it finds `staged`.** When a rebuild records a
     tape that completes a spanning version, it moves that version's snapshot from `staged` to
     `current` by item 128's rule. That rule requires every slice of the stage set to have a
     `written` position in a `completed` or `range` row on a volume the catalog records as
     `sealed`. This is a narrow exception to the 2026-09-29 ruling that a rebuild "never changes a
     status it finds":
     - it applies to snapshots only, and only upward;
     - a rebuild still never changes a volume's status, so its own tape counts only when the
       rebuild itself records that volume `sealed`;
     - the promotion is logged as confirm's is.
     Without it, a span rebuilt tape by tape into an empty catalog stays `staged` for good, reading
     0 copies, unless the tape that completes it happens to be rebuilt first. Nothing else would
     promote it, because no later write touches the version. Considered and not chosen: keeping
     the letter of the 2026-09-29 ruling and promoting by a separate command.

Ruled 2026-10-24, on what 1.7.0's landing found (GitHub's runner moved to Ubuntu 26, with dar 2.8.3 and
a `sha256sum` that shell-quotes file names):

145. **RESTORE.sh's damage handling is fixed in 1.7.0, before the tag, and its golden pin moves a
     fifth time for it.** This is outside item 135's list. Two defects date from 1.3.0 (#480):
     - **R1.** The per-file check parsed `sha256sum -c`'s report. A `sha256sum` that quotes names
       containing a space, a colon or a TAB left those damaged files off
       `.tapectl-damaged-files.txt`, and a `--fill-from` then reported FILL COMPLETE while they
       were still wrong. The fix hashes each file on its own and reads back only the hash, never
       a name.
     - **R2.** A folder whose own entry lay in the lost slice went into the list, and the fill
       refused its own list. With an index, the folder is now replaced by the entries the index
       records under it. Without one, the fill restores what is missing in the folder and
       overwrites nothing.

     The fill also reads the slices of every folder above a listed path. dar restores nothing
     inside a folder whose own entry it was not given, which RESTORE.sh's fill had missed since
     1.3.0; tapectl's own fill already did this.

     The cost is one hash process per restored file: a 100,000-file unit's check takes minutes,
     against the hours its tapes take to read. Considered and not chosen: tagging 1.7.0 as it
     stood and fixing in 1.7.1, which would leave the defect in every Heir Kit regenerated at the
     1.7.0 install.
146. **1.7.0 follows 1.6.0's order: the real-drive proof, then the tag, then the install.**
     1. The operator runs `scripts/span-acceptance.sh` (item 137, as item 139 amends it) on home2's
        drive and test cartridge EW7VWMVKF6, with a scratch build of the landed commit. That build
        is a static musl debug build that the coordinator copies to home2 with its sha256, never
        into `PATH` or a production home.
     2. Only after it passes is `v1.7.0` tagged.
     3. Then handoff (h) installs 1.7.0, with spanning off until `allow_spanning` is set.
147. **Item 94's start follows item 94's own layout, in a 1.7.x patch** (#492). A spannable set
     larger than one tape starts right after the owed runs. The whole units it displaces are
     written after its tail on its last tape, keeping item 113's bound (item 123). 1.7.0's planner
     starts such a set as late as it can while touching the fewest tapes, which leaves no slack
     if the early warning comes before nominal. This changes planning only, never a byte on
     tape, and home2 cannot reach it until staging is larger than one tape.

Ruled 2026-10-24, the CTO's per-location copy targets and auto-stage for a location, round 1
(built after 1.7.0's tag, as 1.7.x; no on-tape byte changes):

148. **Per-location copy targets are set in the unit's dotfile and frozen into the catalog.** Each
     time a unit's policy is resolved with its dotfile present, the resolved targets are written
     to the catalog, so a unit whose source is gone (tape-only, exactly where location policy
     matters) keeps its last targets instead of silently deferring. Archive sets and `[defaults]`
     take the same key. This amends the rule that a dotfile never sets a count of copies.
149. **The targets are a map beside today's keys.** For example `copies_at = { home = 1, offsite =
     1 }`. `min_copies` stays as the total floor (the floor is the larger of it and the map's
     sum), `required_locations` is shorthand for one copy at each name, and `min_locations` is
     unchanged. A unit with no map behaves exactly as before. For a tape-only unit the multiplier
     raises each per-location target, as item 46 already raises a named location's count.
150. **A copy "at X"** is an eligible tape whose recorded location is X, or a warehouse deposit at X.
     Each version counts at its least-covered slice and a unit at its least-covered current
     version, as every other count does (items 127, 138). A tape written for X counts at X once it
     is moved there, so the auto-stage flow always writes with `--move-to X`.
151. **`tapectl stage for-location X --volume LABEL [--dry-run]`** works out each unit's need at X,
     bin-packs those units into that volume's capacity (the fill ceiling, spannable units last,
     items 83 and 95) and stages them. **`volume write LABEL --for-location X`** writes only staged
     sets that still have need at X, and moves the tape to X. Plain `volume write` is unchanged.
     Staging and writing stay separate. This amends item 134: the destination is a plan input for
     this flow.
152. **Priority when the need at X exceeds one tape:**
     - the largest shortfall at X first (0 copies there before 1 short), with the fewest copies in
       all breaking ties;
     - within each group, next-fit in name order (item 69's tape order);
     - spannable units last.
153. **Auto-stage takes new and changed units too.** It snapshots and stages them as `collection run`
     does, since a new version has 0 copies everywhere. A tape-only unit, whose source is gone, is
     staged by `volume read-slices --from` a holder.
154. **Staging is released on the copy floor by default**, as now. A later location's copy is staged
     again, from the source or by read-slices. A run may pass `--keep-staging-for-locations` to hold
     staging until every per-location target is met, when staging has room.

Ruled 2026-10-24, per-location copy targets, round 2 (the design is complete; #493):

155. **The dotfile spells it `[policy.copies_at]`, one `location = count` line each** (TOML's
     inline form `copies_at = { home = 1 }` is the same table). A name with no registered location
     makes the unit's policy unresolvable, refused by name, as an archive set's names are.
     `location rename` rewrites the frozen catalog targets and every present dotfile, as it
     already rewrites archive sets.
156. **The most specific layer that sets `copies_at` wins entirely**: dotfile, then archive set,
     then `[defaults]`, as every other key overlays. An archive set's `required_locations` counts as
     `{name = 1}` at that set's layer.
157. **A target may name a warehouse, counted by its deposits.** `stage for-location` refuses a
     warehouse, naming `volume deposit add` and the tapes that would meet the target.
158. **Need at X has two groups.** First, the units whose target at X is unmet, by how far short
     (item 152). Then the units short of their total copy floor that have no target at X and no copy
     at X yet. A unit holding all its copies at X is never picked for X.
159. **A span in progress continues only on a tape bound for the location of its earlier ranges**
     (items 122, 134), its owed run first. Auto-stage for another location leaves it waiting.
160. **The reports and audit:**
     - `report needs [--location X] [--json]` gives each unit's target, copies and shortfall per
       location;
     - audit's `location_presence` check extends to the map;
     - `volume plan --policy-aware` counts a per-location shortfall as a need.

Ruled 2026-10-25, Logical Block Protection (#388; the research note
`docs/research/2026-10-16-logical-block-protection.md` §9, put after #420 and #478 by item 119):

161. **LBP is an extra write-time check; the quick confirm stays the default** (§7.4 option b). It
     closes the hop the quick-confirm ruling (2026-10-06 item 1) gave up: damage between tapectl
     and the medium during the write. It does not prove the cartridge reads cold, so
     `no_full_verify` still names the volume until its first full readback. The write records the
     LBP check as its own evidence class (ADR-0001: recorded strength matches what ran), and
     `--full-confirm` still adds the readback.
162. **Reed-Solomon (method 01h) only, with LBP_W and LBP_R**, on tapectl's own writes, confirms,
     verifies and restores. LTO-5 and later accept it; the HP LTO-6 refuses CRC32C (measured
     2026-10-20, §8.2). CRC32C waits for a drive that needs it.
163. **tapectl sets the drive's Control Data Protection page itself** (§3.4 shape B). The SG
     boundary (`threat-model.md` §2) widens by exactly one MODE SELECT of that page (0Ah/F0h) and
     the MODE SENSE that checks it, and `tests/sg_boundary.rs` pins both.
164. **tapectl clears the page; RESTORE.sh does not change.** tapectl arms it for its own session
     only, clears it on every exit, and clears one a crash left armed at its next touch of the
     drive. A crash followed by an heir on the same drive before tapectl runs again ends in a
     refusal (EIO, measured), never wrong data, and a power cycle clears the page. No re-pin, and
     sg3-utils stays off the heir path.
     *Fact correction, 2026-10-26 (the coordinator, from #388's test work):* "measured" overstates
     it. What was measured on the HP was a read with the page off and st set to 524,292 bytes; the
     case this item rules on, the page left armed and RESTORE.sh reading 524,288-byte blocks, was
     not. On mhvtl that read hangs at BOT for over a minute (and answers EIO past it), so the
     rehearsal does not try it. Step 5 of `scripts/lbp-acceptance.sh` on home2 measures it on the
     real drive, every heir read there under a time limit, and a hang is a FAIL. The ruling
     stands; its premise is confirmed or corrected by that step.
165. **A drive without LBP, or a page that will not take: warn once and write without it**,
     recorded as such; that write is as strong as today's. No new audit finding: `no_full_verify`
     stays the one, and `volume info` and `report verify-status` say whether LBP ran.
166. **An LBP refusal aborts the session to an unsealed tape**, the clean abort a real end of tape
     gives: nothing counts, the refusal is named, and the operator writes again. No flushing
     filemark per slice: the seal's synchronous filemark makes any refusal surface before the tape
     is sealed. No slice is retried.

Ruled 2026-10-25, write shaping after the drive phase (#488; `docs/research/2026-10-20-write-shaping.md`
§12 decisions 5-8, and `docs/runs/2026-10-22-488-drive-phase.md`):

167. **No write shaping.** No fixed pace, adaptive pace or pause and refill is built: the one paced
     run was worse (1.0154 against 1.0021, at 134.5 MB/s against 158.9), and no load reproduced a
     feed problem. The knobs stay behind the `research` cargo feature, which no production build
     has.
168. **No `[write_shaping]` config keys.**
169. **`QUEUE_BYTES` stays 256 MiB per file, not locked in memory.** The 1.6.0 acceptance averaged
     160 MB/s over 2.28 TiB with ring and that queue; a larger queue's share was never measured.
170. **The feed-ratio warning follows the evidence.** It names the host only when the drive
     reports repositions (page 0x34). With 0 repositions and a jump in page 0x02's corrections it
     says the drive corrected heavily while the feed was steady, and suggests a cleaning
     cartridge, then the medium if it recurs. With neither it states the ratio without a cause.
171. **R0 extends to page 0x02:** the operator decodes #426's write's correction counters from a
     copy of a production `db backup`, where its health rows hold the page.
     *Fact correction, 2026-10-25 (the coordinator):* #426's write was never in the production
     catalog. It ran in the 1.1.0 proof's measurement home on home2
     (`~/.cache/tapectl/measure/homes/`, made by `measure.sh`), which no longer exists; only its
     `results/` text files remain, and they hold no page 0x02. So this decode cannot run. Item
     172's rule (a write over 1.05 with a correction jump gets a cleaning first) carries the
     question to the next such write.
172. **No more drive time for #488 now.** Every production write records repositions, page 0x02
     and the feed ratio. A write over 1.05 with repositions reopens shaping with real data; one
     with a correction jump gets a cleaning first. #488 closes once item 170 is built.
173. **No CPU reservation on home2 for tape commands** (decision 8). R11 never ran and every write
     since 1.1.0 streamed on a quiet host; the quiet-host rule stays the lever.

Ruled 2026-10-25 (later), Logical Block Protection's two forks from its build plan (#388):

174. **A write error with LBP armed is retried once, in place** (amends item 166). LBP refusals are
     data damaged before the drive, which refuses the block before writing it, so there is no bad
     tape area to skip, and Layout v2's front index fixes every file's position, so a skip or an
     extra filemark is never made. On a write `EIO` while LBP is armed (st cannot tell a refusal
     from another error), tapectl reads the drive's position, finds the file holding the first
     block the drive did not accept, returns to that file's planned start
     (`Store::reposition_for_resume`) and writes on from there, from staging, with fresh hashes and
     CRCs. Every re-sent block is checked by the drive again, so a retry cannot land bad data. A
     second failure in the session leaves it `interrupted`, as a failed write is today (#408), for
     `volume resume` once the operator has checked the host-to-drive path; the message says so.
     *Applied reading, ratified 2026-10-26:* the one retry is per run of a session: a session
     that a second failure left `interrupted` gets its own one retry when `volume resume` continues
     it.
175. **If the HP drive returns no valid CRC for blocks written without LBP**, LBP_R is armed only for
     the confirm of a session that wrote with LBP, never for `volume verify` or a restore. The
     build carries the switch; the probe on EW7VWMVKF6 decides it.

Ruled 2026-10-26, after the 1.7.0 real-drive proof's step 5 (#497). Steps 1a to 4b passed on the HP
drive. In step 5 the held RESTORE.sh restored `spn-span` across SPN-0001 and SPN-0002, 9843 files
and 135,001,825,291 bytes, identical to the source by a manifest taken afterwards. dar exited 0, and
RESTORE.sh then said `FATAL: dar extraction failed (exit 0)` and exited 1. The cause: given the
isolated catalogue (`-A`, on every tape since v1.1.0), `dar --sequential-read` stops before the
archive's own trailing catalogue and exits 0, and `stream_unit` takes a dar gone while a slice is
still being fed for a failure once that unread tail is larger than the pipe buffer (measured: about
1 MB left unread of a 10,000-file unit's last slice).

176. **The fix ships in 1.7.0, before its tag.** RESTORE.sh's `stream_unit`, and tapectl's own
     streamed restore if it shares the defect, read every slice to its end after dar has closed
     its pipe: age still authenticates every chunk, the sha256 is still of the whole ciphertext,
     and the tape head ends where the next read expects it. dar's own exit status decides the
     result: 0 goes on to `dar_result` and the per-file check, anything else stays a failure. The
     golden RESTORE.sh pin moves once for it, in its own commit; nothing else on tape changes,
     `requires` stays as 1.7.0 has it. 1.7.1 and 1.7.2 rebase onto it.
177. **The real-drive proof runs again in full** (amends item 146's commit, not its order):
     `scripts/span-acceptance.sh` on home2 with a debug build of the fixed commit, and only on a
     PASS is `v1.7.0` tagged, on that commit. Handoff (h) follows as before. The steps that passed
     on 2026-10-26 are not carried over: the cartridge was re-initialised by step 4a, and step 5
     needs a tape 1 whose RESTORE.sh has the fix.
178. **The tapes already written are not rewritten.** L6-0001 and L6-0002 (`keepsake`) keep the
     RESTORE.sh with #497. The Heir Kit and `docs/troubleshooting.md` say now that a restore
     ending in `FATAL: dar extraction failed (exit 0)` after dar's summary names 0 failed files is
     #497 and not damage, and give the way to a checked restore (`--slices-from`, which reads the
     slices to disk first, or tapectl's `restore unit --spool`). The kit is regenerated with the
     fixed tapectl when it is installed (its fourth file).
     *Fact correction, 2026-10-26 (the coordinator):* `--slices-from` is not on keepsake's tapes.
     It came with 1.3.0 (#480), and L6-0001 and L6-0002 carry 1.1.0's RESTORE.sh, which has no
     option that reads a unit's slices to disk first while dar 2.7.9 or later is present. On those
     tapes the checked way is tapectl: `restore unit --spool` in the operator's home, or for an heir
     a new home's `init`, `catalog rebuild --from-volume --key` and `restore volume --key` (a
     restore after a rebuild has no isolated catalogue and spools). 1.1.0's script still restores
     such a unit whole: it prints dar's summary (0 failed) before the FATAL, and age authenticated
     every byte dar read. Under `--all` it stops at that unit, so the heir restores the rest one
     `--unit` at a time. The cover sheet and `docs/troubleshooting.md` say so, and offer
     `--slices-from` only where `./RESTORE.sh --help` lists it. The ruling stands. Whether the
     corrected premise changes the CTO's choice not to rewrite is put back to the CTO.

Ruled 2026-10-27, after the 1.7.0 re-run passed (`docs/runs/2026-10-26-1.7.0-span-acceptance.md`)
and on the coordinator's account of three questions: item 178's corrected premise, #498 (dar takes
a slice's one-byte trailer for data when one of its reads through a named pipe ends on the slice's
last byte, in every dar from 2.7.7 to 2.8.6, always reported as `Bad CRC`, exit 5), and the damage
#497's fix now finds in bytes dar never reads.

179. **`keepsake`'s tapes are not production backups yet** (answers item 178's question).
     L6-0001 and L6-0002 stay as they are and are not rewritten for #497 or #498. Keeping what they
     hold is not a constraint on later work: they are rewritten when a validation step needs it,
     and only then. Any use of home2's drive still waits on the CTO's go-ahead.
180. **tapectl's own restore stops feeding dar through one named pipe per slice** (#498), in a
     1.7.x patch; no byte on tape changes. The preferred way is one stream on dar's standard input:
     the slices joined back into the `dar -c -` stream tapectl cut them from, which dar reads
     without the per-slice reader that leaks the trailer (measured immune on dar 2.7.13 and 2.7.21,
     with and without `-A`). It is proven on tapectl's own slice format before it is built on; only
     if that fails, each slice is handed to dar as a regular file just before dar opens it (dar's
     `-E`, measured immune too), one slice on disk at a time. Item 176's rule is kept: every slice
     is read to its end, authenticated and hashed, and dar's exit status decides.
181. **RESTORE.sh gets the same change in 1.8.0**, under one golden RESTORE.sh re-pin, authorized
     now and covering this item and item 182 only. The minor moves because the on-tape script
     changes; `requires`, MANIFEST.toml, File 0, the front index, the seal and the envelopes do not.
     Tapes written before 1.8.0 keep the script they carry. The kit's tapectl and
     `docs/troubleshooting.md` remain the way on them.
182. **Damage only in what dar never needed stops no restore that checks out** (RESTORE.sh, in item
     181's re-pin). When dar has exited 0 and the only damage is in bytes read after it ended (a
     chunk that fails authentication, or the slice's sha256 that then cannot match), RESTORE.sh
     names the slice and the tape, runs the per-file check, and reports the unit restored if every
     file matches the index, telling the heir to replace the tape. If any file fails, it fails as
     today. This is what tapectl's restore already does (the slice is recorded unproven and its
     files are checked one by one).

Not ruled: reporting #498 to dar's maintainer. It is outward-facing; the CTO asked for it to be kept as
an issue on this project for now (#499), to consider making it an upstream report.

Ruled 2026-10-27 (later), on the coordinator's proposal after 1.7.1's tag:

183. **home2 goes from 1.5.0 straight to 1.8.0; no 1.7.x is installed there.** 1.7.0 and 1.7.1
     keep their tags. 1.7.2 is never tagged on its own: its notes stay as the record, and 1.8.0's
     say they include it. #388's real-drive acceptance (`scripts/lbp-acceptance.sh`) runs on a
     static debug build of the 1.8.0 candidate, once 1.8.0's chain is green: `--r1-only` first,
     which sets item 175's switch (a rebuild if it says the fallback policy), then the full run,
     whose heir step also proves 1.8.0's RESTORE.sh (item 181) on the real drive. `OLD_BIN` is the
     1.7.0 acceptance build while home2 runs 1.5.0. Only on a PASS is `v1.8.0` tagged, on the commit
     the build came from. Before the install, the coordinator tries migrations 038 onward on a copy
     of home2's catalog with the candidate, with no drive touched. Handoff (h) then installs
     `v1.8.0` by its steps.

Ruled 2026-10-27 (night), on the coordinator's report of a serious fault in item 181's first build:
on Ubuntu 26.04 LTS, whose default coreutils are uutils 0.10.0, `tail -c 1` reading a named pipe
never returns when the pipe carries under 64 KiB, and 1.8.0's RESTORE.sh took a unit's last slice
apart with it, so a streamed restore whose last slice is that small hung. It was found by master's
CI after item 181's re-pin (`201a060c`) had landed there; no real tape carries that script, and
nothing is tagged.

184. **Item 181's re-pin may move again for fixes to items 181 and 182** found before `v1.8.0` is
     tagged ("Go ahead with any repin fixes"). Each move is its own commit, names the fix, and
     comes after the chain has proven it, now including RESTORE.sh's tests under Ubuntu 26.04's
     uutils coreutils. The authorization ends when `v1.8.0` is tagged; `requires`, MANIFEST.toml,
     File 0, the front index, the seals and the envelopes still do not move.

Ruled 2026-10-28, after the 1.8.0 candidate's real-drive LBP acceptance on home2 failed step 3
(`docs/runs/2026-10-28-1.8.0-lbp-acceptance.md`). The HP drive refused the hooked block, as item
174 expects, but tapectl could not find out where the drive stood, so the session was left
`interrupted` and was not retried. st's `MTIOCPOS` sends READ POSITION's vendor-specific form
(service action 01h) unless st's `scsi2logical` option is set, and setting it needs CAP_SYS_ADMIN.
The HP refuses that form at every position (`Illegal Request / Invalid field in cdb`, kernel log),
which is why READ POSITION never answered through st on 2026-10-20 either. Through the sg node,
the short form (00h) and the long form (06h) answer at exactly the positions the plan predicts.
The drive reported the refusal deferred: st's counts show it accepted the bad block and four more
with GOOD and refused the next WRITE. On the medium, the file held every block before the bad one
and none after it.

185. **Item 174 reads the drive's position with READ POSITION's short form on the sg node.** It
     uses `sg_raw`, the one raw command tapectl sends:
     `sg_raw -b -r 20 -t 300 <sg> 34 00 00 00 00 00 00 00 00 00`. The node is the armed page's
     own, opened read-write; `-R` is never used, and neither is any other CDB. The command asks
     and moves nothing, as INQUIRY, LOG SENSE and READ ATTRIBUTE do.
     `docs/design/threat-model.md` §2 lists it, and `tests/sg_boundary.rs` pins its argv. When
     the two location fields differ, the smaller is taken. st's `MTIOCPOS` is not asked while the
     page is armed. Item 174's text holds; only the route to the position changes. No byte on
     tape changes and no pin moves.
186. **A session that saw an LBP refusal confirms in full before its tape counts** (amends item
     174). This covers a run in which the drive refused a write with LBP armed, whether the run
     was retried and sealed or left `interrupted`. That run's confirm is the full one (every file
     read back against the front index), and so is the confirm of every `volume resume` of that
     session, whatever `--full-confirm` says. The drive reports a refusal late (about five blocks
     on the HP), so a file before the one being written can be incomplete, and when the drive's
     position cannot be read nothing marks that file. The full readback proves the tape before it
     counts as a copy. Its cost, one full readback, is paid only when a refusal happened.
     Both items are in 1.8.0, before its tag; item 183's order holds: a new candidate, then the
     acceptance in full.

Ruled 2026-10-30, on the coordinator's review of the install and upgrade process as home2 used it
(handoff (c), (f) and (h)) and of the front-door documents (#505, #506, #507). On 2026-10-20 handoff
(f) ran `first-run.sh` without `--profile`: its step 9 wrote the Heir Kit to the script's default
directory, and its step 14 moved the daily catalog backup onto the catalog's own disk for ten days
(#502). Nothing recorded which profile the host was installed with, so the cause was read from the
commands' outputs.

187. **A host remembers the profile it was installed with.** A `first-run.sh` run with `--profile`
     records the profile's absolute path in the operator's state directory, beside `first-run.log`.
     A run without `--profile` on a host that has one recorded refuses and names it; `--profile
     none` runs without it, and says so. Every run's first log line records its arguments, the
     profile and the commit.
188. **`first-run.sh --auto` never mints an escrow identity unless told to.** On a fresh home, step 7
     under `--auto` with no `ESCROW_PUBLIC_KEY` refuses unless `--mint-escrow` is passed. The flag is
     consent, so it is read from the command line only, never from a profile (as `--erase-label`,
     #469). An interactive run keeps its question. No command replaces an escrow identity
     (ADR-0005), so a minted one cannot be taken back.
189. **`--auto` never accepts a step that drops configuration.** Regenerating a `config.toml` that
     cannot be loaded drops its `[[backends.lto]]` and `[[collections]]` tables, so under `--auto`
     it refuses; an interactive run keeps the question.
190. **Step 12's rehearsal stops the drive-poll timer and starts it again.** A poll during the
     rehearsal would record the test cartridge in the production catalog (the rehearsal's home is
     a throwaway one, so the production drive lock does not see it). The step refuses while a poll
     runs, stops an active `tapectl-drive-poll.timer`, and starts it again when the step ends,
     failed or not.
191. **Settings in an installed unit live in a drop-in** (`systemctl edit <unit>`), which a
     reinstall leaves alone. `install-systemd.sh` names any `Environment=` line of an installed
     unit that its render would drop, and `docs/install.md` says to use drop-ins.
192. **The repo owns the in-place upgrade: `first-run.sh --upgrade`** (#505), built from handoff
     (h)'s run. It runs the preflight, a catalog backup with the old binary, keeps the old binary,
     then build and install, the migrations, step 14, the step-12 rehearsal and the kit, and it
     offers to tidy what earlier runs left behind. Each release's notes keep only its own steps. It
     exists before the next build is installed on home2. Until then, `docs/install.md`, "Upgrading
     in place", is the procedure.

Ruled 2026-10-31: home2 starts over before its first 1.8.0 copies. On 2026-10-30 the CTO decided
to "reset the DB from scratch, remove the dotfiles, and init new keys", and to run it themselves.
L6-0001 and L6-0002 were never counted as production backups (item 179), and the catalog, the
keys and the units they describe go with them. The procedure is handoff (i).

193. **A second fresh start, on the installed 1.8.0.** A new catalog, a new operator key and new
     tenant keys. The keepsake `.tapectl-unit.toml` dotfiles are deleted first, so `collection
     sync` registers every unit with a new identity instead of adopting the old one (unlike
     handoff (c), where it adopted them). Nothing is built: `first-run.sh` runs from step 5 on
     the `v1.8.0` checkout with the binary installed on 2026-10-29, so item 192 need not come
     first, and that binary's step-12 rehearsal (GREEN 53/53, 2026-10-29) stands. The copies
     reuse L6-0001 and then L6-0002, each erased just before it is written, so the old L6-0002
     is still a copy on tape until the new L6-0001 is written and read back in full: `keepsake`
     is never without a copy on tape, and no new cartridge is needed. The old home and the
     old catalog backups are moved aside, not deleted (unlike items 38 and 49), until the new
     L6-0002 has been read back in full.
194. **The escrow identity may be kept or replaced.** The CTO, 2026-10-31: "We can keep the
     same escrow, but don't need to." Handoff (i) keeps it: step 7 adopts the public key from
     the local profile, the handwritten secret in the sealed kits stays valid, and the old
     tapes stay readable with it until they are erased. Minting a new one is handoff (i)
     step 3's alternative. Its cost is a new handwritten secret in two failure domains, and the
     old paper must be kept until the old L6-0002 is erased.

Ruled 2026-11-01: 1.8.1 is cut, and home2 installs it before the fresh start. The CTO was asked
whether home2 takes 1.8.1 after handoff (i) or before it, and chose before; (i) had not begun
(home2's checkout `v1.8.0`, its home still the one from 1.1.0's fresh start).

195. **The fresh start runs on 1.8.1, installed by `first-run.sh --upgrade` (amends item 193).**
     Handoff (i)'s first step is now `--upgrade --to 11` on the current home: the old catalog is
     backed up with 1.8.0, 1.8.0 is kept as `tapectl-1.8.0`, the release build of `v1.8.1` is
     installed, step 14 runs, the rehearsal on the test cartridge makes 1.8.1's marker (1.8.0's no
     longer counts), and the kit is regenerated. It stops before upgrade step 12: the tidy would
     offer the old backups that (i) moves aside rather than deletes, and step 13's rollback names
     the old catalog, which the fresh start retires. The rest of (i) runs on the `v1.8.1` checkout
     as written. Item 193's "nothing is built" no longer holds, and the rest of item 193 does.
     home2's first `--upgrade` is therefore made on a catalog the fresh start retires, so a
     failure in it costs nothing that matters.
196. **`tapectl-op` raises four more commands to tape priority (extends item 58):** `volume
     init`, `volume identify`, `catalog rebuild` and `drive eject`. Each moves or reads the tape,
     and each ran at normal priority. Ships in 1.8.1.

#499 (reporting #498 to dar upstream) stays parked (the CTO, 2026-11-01).

Ruled 2026-11-03: home2's tapectl home leaves its hidden directory. After (i) step 0, reading
(i) step 2, the CTO said: "I don't like that we have everything in a hidden folder here
/srv/archive_meta/tapectl/.tapectl". They were asked whether to move it before (i) step 5, which
makes the new home (a scripts change, proven by the chain first), or to keep it through (i), and
chose to move it now, to `/srv/archive_meta/tapectl/home`.

197. **An installed tapectl home may live outside the service user's `~/.tapectl`; home2's is
     `/srv/archive_meta/tapectl/home`, from (i)'s fresh start (amends item 195's "as written").**
     The binary already allowed it (`--home`, `TAPECTL_HOME`, the pointer `/etc/tapectl/home`), and
     `install-systemd.sh --tapectl-home` already rendered the units for it; `first-run.sh` did not,
     and took any home other than `~/.tapectl` for a throwaway one (`--home`: no timers). Its
     profile variable `TAPECTL_HOME_DIR` (flag `--tapectl-home`) names the installed home: every
     command gets it as `--home`, step 5 creates it, step 14 installs with `--tapectl-home`, and
     the pointer names it. A `--home` still wins over it, as a throwaway. `tapectl-op` installed
     so runs tapectl under `env TAPECTL_HOME=...`, so it never depends on the pointer, which
     tapectl ranks below an existing `~/.tapectl`; for the same reason both scripts refuse a
     `~/.tapectl` beside the home, and handoff (i) step 2's move of the old one is required, not
     tidiness. No binary changes and nothing on tape names the home: home2 keeps 1.8.1, and (i)
     runs `first-run.sh` from step 5 on from the master commit that carries this, not `v1.8.1`.

Ruled 2026-11-03 and 2026-11-04, in a grilling of the decisions handoff (i) steps 1 to 6 had
accrued (`docs/runs/2026-11-02-1.8.1-handoff-i.md`), which became a review of the CLI. Three
agents reviewed the commands the docs and run records use most, against the debug build of
1.8.1 at d1299da8, the last on mhvtl (`docs/audits/2026-11-04-cli-review.md`). The CTO ratified
each recommendation; an item names the option where there was a choice. Settled without a
question: the escrow identity is kept (item 194 holds), and hold-builds and a broker notice go
up before each copy.

198. **Staging stays on home2's unencrypted RAID0.** home-infra's `acache-rebuild` (commit
     d97c305) rebuilt `/srv/acache` on 2026-10-31 as an unencrypted md RAID0 of 5.5 TB, and
     `home2.profile`'s comment still described the old LUKS array. Staging holds no plaintext:
     slices are encrypted in memory (#370) and the catalog snapshot is built in the home
     (2026-10-06 item 4), so the disk's own encryption added nothing tapectl relies on. The
     profile's comment is corrected.
199. **tapectl diagnoses a staging directory the service user cannot reach; the host's script
     grants the access** (option (b)). The rebuild recreated `/srv/acache` root:root 0710 without
     `home2-prep.sh` part 4's `u:tapectl:x`, so (i) step 5 died at `first-run.sh`'s staging check,
     which blamed the staging directory itself. The check now names the parent the service user
     cannot traverse, prints the `setfacl` remedy, offers no `chown`, and tests existence as the
     service user (#511's third defect). home-infra's `acache-rebuild` gains one line after its
     `chmod 710`, `setfacl -m u:tapectl:x`; the coordinator makes that edit on home2 and shows the
     CTO the diff before committing it.
200. **`POST_WARNING_BYTES` is a host profile variable.** `first-run.sh` sets the drive's
     `post_warning_bytes` from it after init; `home2.profile` sets 99008M and names its source,
     `scripts/lto-profile.sh` on the HP LTO-6 (2026-10-20). A run without it says once what is
     lost (planning past the fill ceiling, item 113; the slice cap, item 100) and points to
     `docs/lto-profiling.md`.
201. **The version rule, amended (amends 2026-09-30 item 2).** The minor version moves when
     generated on-tape bytes change, or when a command or flag spelling is removed (item 203);
     the patch for any other build installed on a production host. A change to scripts alone is
     no release: nothing installed changes, and the run record names the commit the scripts ran
     from. The CLI release below is therefore 1.9.0.
202. **The broker notice before each copy asks for home2 quiet too,** from `volume init` to the
     end of the full readback, not only for vm-desk1's builds to hold. The CTO gives the start
     time about 15 minutes ahead.
203. **A renamed command or flag loses its old spelling at once** (option (c)). The old spelling
     is refused by name: the error gives the new spelling and the release that renamed it, and
     exits 2, as a stale config key is refused by name. The exceptions are the three commands
     every tape's File 1 prints, which work for good: `tapectl init --operator …
     --escrow-public-key …`, `tapectl catalog rebuild --from-volume --device … --key …` and
     `tapectl restore unit --unit … --device … --to … --key …`. The Heir Kit's cover sheet names
     commands too; the kit carries its own tapectl, so its sheet and its binary agree, and a kit
     is regenerated after a rename touches one of them.
204. **`keepsake` leaves `home2.profile`; copies 1 and 2 are unchanged.** The CTO's ruling ("take
     out the keepsake collection command and add instructions on how to add new collections")
     takes the line out of the profile, so a fresh install configures no collection;
     `first-run.sh` keeps `COLLECTIONS` for other profiles. The new home's `config.toml` keeps the
     keepsake table (i) step 11 wrote, with its grants. `keepsake` is registered by `collection
     sync` before copy 1, so both copies write it as (i) planned. The instructions are item 206.
205. **Copy 1 waits for 1.9.0, which carries everything below** (option (c); amends the order
     of items 195 and 197). Handoff (i) pauses after step 6. 1.9.0 is built, proven by the whole
     chain, tagged, and installed on home2 by `first-run.sh --upgrade` with its rehearsal before
     copy 1, so the fresh start's tapes and the operator's habits begin on the reviewed CLI. The
     scripts batch that was to follow (i) ships inside it, proven by the same chain: #511's three
     defects with item 199's diagnosis, item 200, item 198's comment, item 204. Nothing is at
     risk meanwhile, since `keepsake` is on the old L6-0001 and L6-0002 and on disk; the accepted
     cost is that those tapes carry 1.1.0's RESTORE.sh until they are rewritten.
206. **`collection add` and `collection remove`.** `config add collections` accepted a missing or
     relative root, an unknown tenant and an overlapping root, and nothing pointed to it. `tapectl
     collection add NAME ROOT --tenant T [--unit-depth N] [--exclude G]… [--archive-set S]
     [--no-dotfiles]` refuses each of those, checks that the service user can read the tree and
     write each unit folder, prints the exact `setfacl` lines when it cannot (it runs as the
     service user and cannot grant them), then shows the sync dry run. `collection remove NAME`
     takes a collection out of the config and leaves its units. `config add collections` is
     refused by name and points to it. The operator guide's "Adding a collection" is written
     once, around the command.
207. **"Pending" means what the glossary says,** a unit Never Archived or Dirty. `collection
     status` prints both forms and the staged units (`3 pending (2 never archived, 1 dirty) · 3
     staged, awaiting a write · 3 under-copied`), and `collection plan` lists the staged units
     with the command that writes them. `stage list`, `staging status` and `report pending`, three
     views of the same stage sets, become `stage list` with a copies column and `--owing`. The
     JSON `pending` key takes the glossary's meaning, beside new `never_archived` and `staged`
     keys, and "new" becomes "never archived". The glossary gains **Staged**.
208. **The words follow the glossary.** The CLI says "drive" where it said backend (the glossary's
     Store avoids "backend"); the config key `[[backends.lto]]` keeps its name (option (a)), since
     renaming it would add a config migration to the upgrade copy 1 waits on. Every `<BARCODE>`
     argument becomes `<CARTRIDGE>`, a barcode or the chip serial. `unit check-integrity` reports
     a hash mismatch as CHANGED when the file's mtime moved since the snapshot and BITROT only
     when it did not, provided the snapshot still records mtime (the build checks). Operator text
     says File 0; "ID thunk" stays in the format documents. Text that contradicts the glossary is
     fixed: "emergency/heir path", "end of tape" (early warning, or the hard end), `cartridge
     list`'s "Type" (Generation), "partial tape" (unsealed), and the JSON `min_copies` keys that
     carry the copy floor (`copy_floor`). The glossary gains the CLI's nouns.
209. **The renames** (item 203 applies to each). `backend add` → `drive add`, and the `backend`
     group goes. `staging clean` → `stage clean`; `staging status` and `report pending` → `stage
     list`; the `staging` group goes. `unit status NAME` → `unit info NAME`, `--dirty` with it.
     `catalog ls` → `catalog list`. `report supersedable` → `report reclaimable`. The top-level
     `export` → `unit export` and `import` → `volume import`. `volume compact-write --destination`
     → `--to`. `host check --unit` → `--systemd-unit`. `--dry-run` gains `-n`. Not renamed: `config
     check` and `host check` (no merged `doctor`: host check runs before there is a config), the
     `volume compact*` family and `quick-archive`. A rename in a tape command's group also lands in
     `tapectl-op`'s list of tape commands and in `check-tapectl-op.sh`.
210. **The unit is an argument** (option (a)). `restore unit`, `restore file`, `unit export` and
     `volume read-slices` take the unit as a positional. The restore family keeps `--unit` beside
     it, since File 1 prints `restore unit --unit` and an heir will type it on `restore file` too;
     the other two take the positional only. `collection run [NAME]` defaults to the only
     collection, takes one `--label`, and gains `--init` and `--move-to`. `snapshot create` takes
     several units, and `--all-dirty`. `db backup [PATH]` and `key escrow-kit [DIR]` take
     positionals; a directory gets a dated file name, and an existing backup is never overwritten
     silently. `catalog rebuild --from-volume` shows as required. `key list` without `--tenant`
     lists every tenant.
211. **Help.** The global options sit under their own heading after the command's own. `-h` gives
     one line per command and flag, `--help` the full text, and help wraps to the terminal. Help
     names no code paths. The most-used commands get an EXAMPLES section. The top-level help is
     grouped by job in workflow order: Set up, Sources, Stage and write, Check, Restore, Drive and
     cartridges, Catalog and maintenance. `--verbose` says it is debug tracing. Shell completions
     and man pages are installed, for `tapectl-op` too.
212. **Output, JSON and exit codes.** Tables are aligned columns without boxes, in one header
     case, fitted to the terminal. Times have one format, labelled UTC in tables and RFC 3339 with
     `Z` in JSON. Sizes are human-readable everywhere under the decimal/binary rule (2026-09-14);
     size input also accepts KiB to TiB, while a bare or SI suffix keeps its meaning in each field
     (home2's `99008M` is unchanged). Plurals are real. Colour marks verdict words only, only on a
     terminal, and never under `NO_COLOR` (option (b)). Under `--json`, errors are JSON on stdout
     (`{"error": …, "exit_code": N}`), names replace database ids, each command has one shape, and
     all of it is pretty-printed. One exit-code table is in the CLI reference, and each command's
     `--help` states its own codes. An unknown `--unit` or `--tenant` is an error everywhere;
     `collection sync` and `status` exit 1 for warnings and 2 for errors.
213. **`status` is the home screen, and the home is always named** (option (a)). `tapectl status`
     prints the home and why it was chosen, what is running, units by state (pending, staged,
     under-copied), tapes due for a verify and the next commands. `report summary` is refused by
     name and points to it; `status --json` keeps its keys and adds. The "not initialized" error
     names the path and the rule that chose it, and offers `init` only for a new archive. Run as
     root with `/etc/tapectl/home` present, tapectl refuses and names `tapectl-op` instead of
     opening `/root/.tapectl`. `--home`'s help gives the whole search order, `config check` starts
     with the home, and `init` ends with the next steps.
214. **Config keys can be found, and planning needs no drive.** `config get KEY` gives the
     effective value and where it came from. A bare key resolves against the schema
     (`post_warning_bytes` → `backends.lto[lto6].post_warning_bytes`), and with one drive
     `backends.lto.KEY` works. Key typos get a did-you-mean, types are named plainly, and errors
     drop the excerpt of the file. `config check` reports, at exit 0, a missing drive, an unset
     `post_warning_bytes` with its cost and `scripts/lto-profile.sh`, and a collection whose root
     or tenant does not exist. `volume plan` and `collection plan` estimate from `--generation` or
     the configured drive's generation and never open the device; `volume init` still decides
     capacity (ADR-0010). An error for a missing drive names the real config path and `drive
     add`, and `init`'s config template carries a commented `post_warning_bytes`.
215. **`volume resume` keeps what the interrupted write asked for** (option (a)). The write
     session records `--full-confirm` and `--move-to`, and a resume honours them and says so. On
     mhvtl, a plain resume after a Ctrl-C past the seal ran only a quick confirm and never moved
     the tape, and said nothing of either.
216. **What a copy says at its end, and when the cartridge was not swapped.** A write's summary
     says the volume is sealed and confirmed, with its units, slices and bytes and whether the full
     readback passed, then the real next command: `--init`, and the location policy is still short
     of. The LBP, chip-wear and feed-ratio blocks follow the summary, or move behind `-v` unless a
     threshold trips; `collection run` ends the same way. With this catalog's sealed volume still
     loaded, `volume init` and `write --init` name it as this catalog's live copy and say to eject
     it and load a blank; the erase routes are offered only when the catalog does not hold the
     volume or holds it retired, and the `mt` recipe moves to the troubleshooting guide. `volume
     not found` suggests the nearest label, ignoring case. `collection run` on a label not yet
     initialised says so. The erase prompt names whose volume it is, and the erase prints its
     facts before its refusal, and once. The phrases scripts route on stay word for word: `write
     completed`, `already carries a SEALED volume`, `volume not found`.
217. **Staging is released unit by unit once each unit's copies are met** (option (b); amends the
     all-or-nothing release of #440). After each write, every unit whose copy floor and copy
     targets are met is released, as `staging clean` already does per unit, and the short units
     stay staged. On mhvtl the all-or-nothing rule wrote two covered units a third time. Twin
     copies stay twins: when copies 1 and 2 carry the same units, every unit is short until
     copy 2.
218. **One copy loop: `volume write … --full-confirm`** (option (a)). Its readback is the tape's
     first full verify and is recorded as one; `volume verify --full` is for the periodic re-reads
     `verify_interval_days` asks for, and `verify` says when the last full read was. `first-run.sh`
     step 13 writes with `--full-confirm` and drops its separate verify, and the documented loops
     follow. The second read cost 3 to 4 hours on a full LTO-6 and read the same bytes with the
     same code minutes later.
219. **A cartridge's first barcode is its first volume's label, and a drive's generation is read
     from the drive.** `volume init` and `write --init` take `--barcode`; a cartridge with none, or
     with its chip serial as a placeholder, takes the volume's label, the operator's practice
     (L6-0001 on the sticker and on the tape), so handoff (i)'s `cartridge relabel` goes. The chip
     serial stays the identity. `drive eject` names the volume and where it belongs. `drive add`
     reads the generation from an attached drive and needs `--generation` only when the drive is
     not attached.
220. **The defects the reviews found are fixed in 1.9.0.**
     - A failed dotfile write leaves a half-registered unit: `collection sync` and `unit init`
       insert the row, then write the dotfile, with no transaction, and every later sync calls the
       folder "nested". The fix is one transaction, a repair for rows already stuck, and an error
       that names the missing `setfacl`.
     - `audit --action-plan` gives a staged unit a fix that fails at its second command, and
       reports each never-written unit twice.
     - `collection sync --dry-run` predicts a different result than the real run (names are
       checked only on the real run).
     - `unit check-integrity` exits 0 on damaged or missing files; it exits 1, and the lifecycle
       suite follows.
     - `completions zsh | head` panics with exit 101.
     - `report copies --unit nope` prints nothing and exits 0.
     - One collection with a missing root fails `collection status` for every collection, and one
       with a misspelled tenant shows as clean.
     - `volume identify` ignores `--json`; the collection commands print two JSON shapes.
     - `report fire-risk` says it checks locations and checks copies only.
     - After an interrupted copy two hints disagree, and `volume info` shows `Status: initialized`
       beside a `Sealed:` time.
     - Raw tracing lines reach the operator, among them an heir's "matched no configured
       [[backends.lto]] entry", twice, on a path with no config by design.
     - `restore unit --dry-run` without `--from` refuses, though the real run finds the tape.
     - `volume plan` plans one copy under a two-copy policy.
     - The ssh warning prints before a mistyped label fails.
     - `volume move` to the tape's current place prints "moved".
221. **1.9.0 moves no byte on tape, and dated records keep their words.** No renamed command
     appears in on-tape text, and on-tape text keeps its words where the CLI's change ("ID thunk"
     in RESTORE.sh's comments, for one), so every golden pin holds; aligning them would be a
     re-pin the CTO opens. `docs/runs`, `docs/audits` and the ADRs keep old spellings as history,
     and item 203's refusals send a reader to the new ones. The glossary's new entries (Fill
     ceiling; Catalog, Tenant, Unit, Snapshot, Staged, Cartridge, Volume, File 0, Drive and
     Location; Barcode's first label) are in `CONTEXT.md`.

*Clarification of item 217, as built (the coordinator, 2026-11-04; told to the CTO, not
overruled).* "Every unit whose copy floor and copy targets are met" reads with item 154: by
default a unit's staging is released once its **copy floor** is met (`ResolvedPolicy::copy_floor_base`),
and every `copies_at` target is required as well only under `--keep-staging-for-locations`
(`staging::release::Hold::EveryLocation`). The twin-copies sentence holds either way: with copies
1 and 2 carrying the same units, every unit is below a floor of two until copy 2.

## Amendment, 2026-11-09: after 1.9.0, the open questions

Ruled 2026-11-09, in a grilling of the questions the CLI review and 1.9.0's build left open
(asked one at a time; the CTO took each recommendation unless an item says otherwise). 1.9.0 had
shipped (`v1.9.0` on `4421e212`), so a change to its behaviour is a 1.9.1.

222. **The coordinator makes item 199's `acache-rebuild` edit** (option (a)): one line on home2
     over ssh, committed in home-infra, nothing else in that repo touched.
223. **CHANGED exits 0** (option (a), as 1.9.0 shipped): `unit check-integrity` reports an edit
     with the note "unit is dirty: snapshot it"; BITROT, MISSING and SIZE_MISMATCH exit 1. No timer
     runs the command; it answers the operator who asks.
224. **The mtime decides a size change too, in 1.9.1** (option (a)). A file whose size changed and
     whose mtime moved since the snapshot is CHANGED (exit 0); one whose size changed at the
     recorded mtime stays SIZE_MISMATCH (exit 1). Under 1.9.0 every size change exits 1, so most
     real edits "fail".
225. **`snapshot create --all-pending`, in 1.9.1** (amends the CLI review's `--all-dirty`). Pending
     is never archived or dirty, per the glossary; a dirty-only flag would leave new folders
     unsnapshotted. The CTO chose 1.9.1 over the recommended 1.10.0.
226. **`catalog rebuild` gives a cartridge its File 0 label as its barcode, in 1.9.1** (extends
     item 219 to rebuilds). 1.9.0 registers the chip serial as the barcode, and the docs' `cartridge
     relabel` step goes. The chip serial stays the identity. The CTO chose 1.9.1 over the
     recommended 1.10.0.
227. **Friends set up with `tapectl setup`, plus a Quick start page** (option (d)). The wizard is in
     the binary: it asks where the home and staging go, detects the drive and reads its
     generation, mints the escrow key with a printed warning, and makes two locations and a first
     collection. Whatever needs root it prints as one copy-paste block. The Quick start page is the
     wizard's transcript and that block.
228. **`first-run.sh` stays home2's path** (option (a)): the service-user layout, `--upgrade` and
     the copy steps, with its harnesses. The docs send everyone else to `tapectl setup`.
229. **A friend's default layout is their own account** (option (a)): a home in `~/.tapectl` or a
     folder they choose, their account in the `tape` group, backup and audit as user timers. No
     service user, ACLs, `tapectl-op` or `/etc/tapectl/home` pointer; a service user stays an
     option.
230. **Each release carries a static binary built by CI from its tag** (option (b)), with
     `cargo install --locked --git …` documented as the fallback. This is the CTO's standing
     permission for one release build per tag, by CI; every other build stays debug or check.
231. **The rehearsal and the drive profile are optional for a friend** (option (a)), offered only
     with a spare cartridge. Without them the first copy's full readback is the proof, and planning
     stays at the fill ceiling.
232. **The friends' setup ships in 1.9.1** (amends the recommended 1.10.0). A new command is
     patch-level under item 201, so 1.9.1 carries items 224-227, 229-231 and 234.
233. **home2 does not wait for 1.9.1.** Nothing in 1.9.1 changes how a copy is written; home2
     upgrades to 1.9.0 and writes copies 1 and 2 by handoff (i), then takes 1.9.1 by `--upgrade`.
234. **The Heir Kit names the release's static binary, in 1.9.1** (#486; lifts the deferral of
     2026-10-20). When the running tapectl is not static, `key escrow-kit` names the release's
     static binary and its sha256 on the cover sheet, and copies it in when it is at hand.

## Amendment, 2026-11-13: the defect review's first rulings

Ruled 2026-11-13, on `docs/audits/2026-11-12-design-and-defect-review.md` (master `4299cfde`),
whose decisions D8 to D13 continue the intent review's D1 to D7. The CTO's words, whole:
"Ratify D8,9. Consider existing tapes and catalog as just tests, disposable. File gh issues for
all findings and prep to address them all prior to starting prod runs." The four items below
record those three sentences and nothing more; what they leave open is listed after them.

235. **D8 is ratified** (the dar catalogue's slice numbers, H1 of the review; #518). As the
     review put it: (a) the Heir Kit's sheet and the troubleshooting guide say that on tapes
     written by 1.1.0 to 1.9.2 `--restore --path` and `--fill-from` are not to be used, that
     `-T slice` from the envelope's catalogue is not to be trusted, and that the way to one
     file or to a damaged file is the whole unit from the other copy (#519; no byte on tape);
     (b) the readers, the test fixtures and the gate are fixed on master, and the generator's
     fix waits for a re-pin; (c) L6-0001 and L6-0002 are not written again for it. Parts (b)'s
     "waits for a re-pin" and (c) were written for tapes that counted as the archive; item 237
     was ruled in the same message, and this item does not reconcile the two.
236. **D9 is ratified.** No further copy is staged until B2 of the review (#528: a re-staged
     copy lists the unit dotfile with the first staging's sha256, so the heir's file check
     calls the unit damaged) is fixed or ruled out for that copy.
237. **The existing tapes and catalog are tests, disposable.** L6-0001, L6-0002 and home2's
     catalog are test articles, not the archive, and production runs have not started. This is
     a status. It erases, deletes and changes nothing on home2: what becomes of the two
     cartridges and the catalog, and when, is the CTO's to say, and until production copies
     exist and have read back, the two cartridges hold the only copy of `keepsake` on tape.
     Records that call them production (items 36 to 49, 193 to 195, the handoffs, the run
     records, the two reviews of 2026-11-12) say what was so when they were written and are
     not edited.
238. **Every finding of the review is filed, and all of them are addressed before production
     runs start.** The queue is the GitHub label `review-2026-11-12` (36 issues, #518 to #553;
     the epic and its waves are #554), on the precedent of `review-2026-09-13`: production
     runs do not start while the label holds an open issue the CTO has not marked `deferred`.

Not ruled by that message, and put to the CTO in #554:

- **No on-tape authorization is open.** The last one (items 181 and 184) ended when `v1.8.0`
  was installed. An issue labelled `on-tape` (#518, #520 to #523, #525, #526, #528, #547)
  changes generated on-tape bytes and is not built until an item here authorizes it and says
  where it ends. The golden pins are not moved by an agent.
- **D10 to D13.** D10's patch is overtaken by item 238 (one release carries the queue; by the
  version rule it is 1.10.0, since on-tape bytes change). D11's checks are the operator's.
  D12 is #550 and D13 is #551; neither is ruled.
- **What a production run is**: a new catalog, keys and units or the ones home2 has, and
  whether the escrow identity is kept.
- **The fix shape for #518**, the notification channel (#535), the default exclusions (#542),
  two places for active units (#550), and which features production uses at its start (#551).

## Amendment, 2026-11-14: the data zone before production

Ruled 2026-11-13 and 2026-11-14, on the questions of #554 and the measurements of #555. The
CTO's words, whole. On 2026-11-13, to question 3 (whether the format window reopens): "I want
to do any format change now, before we start using this in production. Consider best design,
not held to current schema/layout; cut out slices re q2? Careful about EOT logic and
spanning". On 2026-11-14, to questions 11 and 12 as #555 put them: "Ratify q11,12.. re-ask
questions with updated context".

239. **Format changes are made now, before production.** The design is not held to the
     current schema or layout. This overtakes the intent review's D3 ("the bytes on tape stand
     still"), which protected tapes that item 237 has since made test articles.
240. **Tape-file slices stay, and their rules stay as ruled** (question 11). A slice is one
     age-encrypted tape file with its position, size and ciphertext sha256 in the front index.
     The writer at the early warning (W1 to W9 of `volume-format-v2.md` §4.3), the full and
     the short seal (§4.1, §4.2), a range and spanning (§4.4), `volume resume`, the retry
     after a Logical Block Protection refusal (item 174), confirm and verify per file, and a
     slice replaced from another copy by its sha256 are all defined on it and do not change.
241. **A slice's payload is a plain cut of a tar stream** (question 12). dar's slice framing
     goes, and dar leaves the data zone: staging no longer re-creates dar's slice header and
     trailer, and no reader strips them. This answers the intent review's D5(b) ("dar or
     tar") and overtakes question 2 of #554 (#518's fix shape): the dar catalogue whose slice
     layout was wrong is not part of the new data zone. What was measured, and what was not,
     is in #555. Two limits are part of the ruling's record: a lost slice costs the files in
     it only when a reader zero-fills it to its exact size, and a hard-linked name depends on
     the slices of the name archived first.

Not ruled by these three items, and asked in #554:

- **They are not the on-tape authorization and not a go.** No pin moves and nothing is built
  on them alone.
- Who writes the stream (GNU tar on the host, or tapectl itself), the tar format (pax), the
  explicit file list, sparse files and hard links.
- Whether the index records each file's slices, and what the envelope carries in place of the
  dar catalogues.
- The layout version, whether the new tapectl reads today's tapes, and the release's number
  (the queue's "1.10.0" was named before this ruling).
- Whether spanning is carried to the new payload in this release or parked behind its
  `requires` entry. Item 240 keeps its rules either way.

## Amendment, 2026-11-14 (later): the first round's answers

Ruled 2026-11-14, on the questions of #554 as re-asked that day. The CTO's words, whole: "Note I
do not wish to retain reverse compatibility with current version, simplify. Ratify q1 q4; q5
they can be rewritten whenever. Q6) why park spanning? I want this support day 1. Q7 needs
explaining. Ratify q8. Q9 gate on total completion of all features and fixes. Ratify q10.
Rebuild questions for me with this updated perspective"

242. **No reverse compatibility with the current version; simplify.** This settles question 14:
     the new tapectl reads and writes the new layout only, and a Layout 2 tape is read with
     tapectl 1.9.2 or with its own RESTORE.sh. What else the coordinator reads from the
     sentence (one baseline schema, no upgrade from 1.x, the renamed-spellings table, the
     release's number) is a reading, put back to the CTO in #554, and not a ruling. "Simplify"
     stands beside items 246 and 248, so it removes compatibility, not features.
243. **The on-tape authorization** (question 1, ratified). Generated on-tape bytes may change
     for the new layout: the data zone of item 241, RESTORE.sh, File 1, RECOVERY.md, the
     envelopes' contents and the index, in the issues labelled `on-tape` and in #555. It ends
     when the release that carries them is installed on the production host. Each golden pin
     moves in a commit of its own. It authorizes the change and is not a go: no build has been
     asked for.
244. **A production run is a fresh start** (question 4, ratified): a new catalog, new operator
     and tenant keys, new unit identities (the dotfiles deleted first, as in item 193), and the
     escrow identity kept if the paper passes its `age-keygen -y` check (items 39 and 194).
245. **The two cartridges can be rewritten whenever** (question 5, in the CTO's words). Nothing
     is owed to L6-0001 and L6-0002 before they are written again, and item 237's remark that
     they hold the only copy on tape keeps no window open for them. The rest of question 5's
     recommendation (a drill on them first, two other cartridges for production) was not
     ratified.
246. **Spanning is supported from the first day** (question 6: "why park spanning? I want this
     support day 1"). It is carried to the tar payload and proven in the release that precedes
     production. It is not parked behind its `requires` entry. Item 240 keeps its rules.
247. **Three behaviours** (question 8, ratified): `audit` warns of a folder under a collection
     root that is not a unit (#534); a unit whose newest snapshot was never staged is pending
     (#529); the yearly heir drill gets a recorded event and a clock in `audit` (#548).
248. **Production is gated on total completion of all features and fixes** (question 9, in the
     CTO's words). Whether the queue's three proofs (#548 the drill, #549 a read in a second
     drive, #551 the reads of unread code) are part of that is asked back in #554.
249. **Four confirmations** (question 10, ratified): `catalog rebuild` refuses a unit whose name
     matches a catalog unit under another uuid (#527); `db fsck --repair` refuses on a failed
     integrity check (#530); `snapshot create --all-pending` exits non-zero when it skipped a
     unit (#539); the hint after a stopped write names the whole copy command, as item 218
     asks (#544).

Not ruled: question 7 (asked again in plain words), questions 15 to 19, and the questions these
answers open (20 on), all in #554. No go has been given.

## Amendment, 2026-11-14 (evening): the second round's answers

Ruled 2026-11-14, on the questions of #554 as rebuilt after items 242 to 249 (7a, 7b, 15 to
25). The CTO's words, whole: "Q7a) don't build this in, just make cli sufficient for reporting
tools on top later, separately. Do not gate on a second LTO drive. Ratify all recommendations".
Each item below is the question and the recommendation as #554 showed them.

250. **No notification is built in** (question 7a, in the CTO's words). tapectl gains no ping
     address, mail or `OnFailure=` of its own; its command line is made sufficient for
     reporting tools written on top, later and separately (#535). The optional ping the
     scheduled wrappers already carry is left as it is. By this ruling a failed scheduled job
     reaches nobody until such a tool exists.
251. **A second LTO drive does not gate production** (the CTO's words). #549 is `deferred`.
252. **A new install leaves no file out by default** (question 7b). `init` writes an empty
     exclusion list, and every snapshot reports what a pattern left out (#542).
253. **GNU tar on the host writes the stream** (question 15): pax format with xattrs and ACLs,
     from the exact file list tapectl gives it. tapectl reads the stream as it passes: it
     checks the members against the snapshot, takes each file's sha256 from the bytes that go
     to tape, and notes where each member starts. GNU tar replaces dar as the host's
     dependency. `preserve_fsa` goes, since tar keeps no `chattr` flags. Ratified with three
     things not yet measured (#555): GNU tar 1.30, bsdtar as a reader, and real scale. They
     are measured before any code is written on this item, and a failure reopens it.
254. **A file table for each staging a tape holds, in place of the dar catalogue** (question
     16). Each tenant envelope carries, for every unit copy on the tape: each path, its size,
     the sha256 of the bytes on this tape, and where it starts (slice and offset). A listing, a
     one-path restore and the per-file check read it. `index/paths.tsv` stays the listing by
     version across tapes. This settles #528: the check is against what this tape holds, the
     unit dotfile included.
255. **The heir has one repair** (question 17). A bad slice is zero-filled and the restore goes
     on; the damaged files are listed; the repair is to restore those paths from another copy.
     RESTORE.sh loses slice replacement in mid-run (`--slices-from`, `--swap-tapes`), its
     salvage mode and `--fill-from`. One prompt stays, for a unit that continues on the next
     cartridge. tapectl's own restore keeps slice replacement by sha256.
256. **Hard links are kept as links** (question 18). The file table marks a link and names its
     target, so a reader fetches the target's slices. The limit of item 241 stands: a second
     name depends on the slices of the name archived first.
257. **Two places for the units are held by `audit`**, through `[defaults] copies_at` (question
     19, #550).
258. **What "no reverse compatibility, simplify" removes** (question 20, all six readings of
     item 242 confirmed): (a) the layout is Layout Version 3, the short seal is part of it, a
     plain tape's `requires` is empty and `spanning` is its one entry; (b) one baseline schema
     replaces the 41 migrations, and a 1.x catalog is refused by name; (c) there is no upgrade
     from 1.x: the upgrade tool stays and starts from this release; (d) the refusals that name
     old spellings and old config keys, the three generations of the on-tape `catalog.db` and
     the old-script fixtures go; (e) the release is 2.0.0; (f) #518 is closed as a Layout 2
     defect when Layout 2 is no longer written, its criteria carried by #555.
259. **#519 is closed unbuilt** (question 21). This reverses item 235(a): the note was for
     holders of tapes written by 1.1.0 to 1.9.2, the two here can be rewritten whenever (item
     245), and no compatibility is kept (item 242).
260. **A range is a source for the files whose slices it holds** (question 22). This amends
     item 143, which made a range never a fill source.
261. **Three behaviours adjusted while building are ratified as built** (question 23, #545): a
     whole unit that a queued spannable unit pushes past the fill ceiling waits for the next
     tape and is not refused (1.7.0's fork X12); an owed run is tied to a location only when it
     starts after slice 1 (item 159 as built); an archive set's `required_locations` count
     toward its copy floor (items 149 and 156 read together).
262. **The drill and the reads gate production** (question 24): the restore drill at real scale
     (#548) and the adversarial reads of code not yet read (#551) are part of item 248's
     completion. The read in a second drive is not (item 251).
263. **The first production run is the acceptance** (question 25). Both cartridges are written
     at real scale by the release candidate, the drill runs on them, and they count as
     production when it passes.

**What these supersede, named, because item 240 said §4.4 does not change.** The writer's half
stands as item 240 has it: W1 to W9, the full and the short seal, a range's records on tape, the
plan order, copies counted per slice, and the acceptance of a cartridge by a slice's sha256
under its seal (R5, R8, R9 of `volume-format-v2.md` §4.4). The reader's half in RESTORE.sh
changes: item 101(a)'s second tape or directory as a slice source in the script (tapectl's
stays, with 101(b)); item 102's mechanism (a fill through the copy's dar catalogue becomes a
restore of the listed paths through its file table; the damaged-file list of item 103 stays);
item 143 (amended by 260); and, with dar gone under item 241, the rulings that are about dar's
stream alone (items 176 to 184 and the dar half of 132). Item 235(a) is reversed by 259.

**Readings, not rulings, said so that they can be corrected:**

- *The order of item 263.* The work is complete and proven on a candidate commit; that build is
  installed on the production host by the fresh start of item 244 and writes both cartridges;
  the drill runs; if it passes, that commit is tagged `v2.0.0`, the cartridges count as
  production, and item 243's authorization ends there. If it fails, the cartridges are test
  articles again, the defect is fixed under the same authorization, and the run is repeated.
- *Spanning in the heir's script.* A restore of a unit across cartridges streams, with the one
  prompt of item 255. Item 132's default (each tape's range kept in scratch as ciphertext) and
  item 88's choice between that and the stream are not carried. A whole-unit restore still
  starts on a tape that holds slice 1, as §4.4 has it; item 260 concerns the repair by path.
- *What "sufficient" means in item 250*: a tool can learn from the command line alone, in JSON
  and by exit code, the audit's verdict, the age and check of the newest catalog backup, the
  drive's last health reading, and what is pending. The list is the coordinator's.
- *Not objected to, and taken as settled until the CTO says otherwise* (they were listed as
  defaults in #554 and are not part of the message above): pax; the file list sorted bytewise;
  access and change times not stored; `slice_size` a multiple of 512; every reader zero-fills
  a lost slice to its exact size; a restore judged by the per-file sha256 check, never by
  tar's exit status; sparse files stored as their bytes; the new RESTORE.sh one file, living
  in the source tree as a file from the start and linted in CI (#553).

Not ruled: no go has been given, and nothing is built. Outside this queue and still open: the
intent review's D6 (a warehouse deposit) and D7 (the intent statement and the errata), #444 and
#482. #499 (reporting dar's FIFO defect upstream) is moot for tapectl once dar is gone.

## Amendment, 2026-11-16: after the research before the build

Ruled 2026-11-16, on questions 26 to 33 of #554, which the research note
(`docs/research/2026-11-16-layout-3-before-the-build.md`, §9) put with a recommendation each.
The CTO's words, whole: "Ratify all. We should also store a user, group id mapping in our
catalog". Items 264 to 271 are the questions and the recommendations as #554 showed them. Item
272 is the second sentence.

264. **Readers feed tar whole members, by byte range from the file table** (question 26, #556).
     The ranges are joined at member boundaries. No reader zero-fills a lost slice, and none
     uses `--ignore-zeros`. This withdraws the default recorded on 2026-11-14 ("every reader
     zero-fills a lost slice to its exact size") and amends the wording of two items. Item
     241's first limit now reads: a lost slice costs the files that have bytes in it, and a
     reader leaves those members out. Item 255's first sentence now reads: the members a bad
     slice touches are left out and the restore goes on. The rest of item 255 stands (the
     damaged files are listed, the repair is to restore those paths from another copy, and
     there is one prompt).
265. **The file table is kept in the catalog database** (question 27, #557), so that `db
     backup`, the Heir Kit's catalogue and every tape's operator `catalog.db` carry it beside
     the tenant envelope's copy. It outlives the release of its slices. A write refuses, by
     name, a unit whose table it cannot supply. This completes item 254, which gave the table
     no home between tapes.
266. **A restore may start on any tape of a span** (question 28, #558). It takes the files that
     tape holds whole. At the prompt for the next cartridge the heir may answer that they do
     not have it, and the restore goes on and lists the rest. This changes
     `volume-format-v2.md` §4.4's "where a restore starts" for Layout 3.
267. **The heir's script restores across cartridges as a stream** (question 29, #558), with the
     one prompt of item 255. Item 132's default (each tape's range kept in scratch) and item
     88's choice between that and the stream are withdrawn. The reading of 2026-11-14 said the
     same and could not withdraw a ruled default. This item does.
268. **The acceptance run's order** (question 30, #559). `v2.0.0` is tagged when the build is
     complete and proven on test cartridges. That release is installed by the fresh start of
     item 244, CI builds its static binary, and the Heir Kit carries it. It writes both
     cartridges and the drill runs. Until a drill passes, the run is not production for items
     238, 248 and 262. If it passes, the cartridges are production and the on-tape
     authorization ends there. If it fails, they are test articles: the fix is a new release
     and never a re-pushed tag (#546), the minor moves if on-tape bytes move, and the run is
     repeated by another fresh start, which mints new keys and discards the first kit. Tagging
     publishes a release binary, so a failed drill leaves a published 2.0.0 that never held
     production. This replaces the reading of 2026-11-14 under item 263. It also restates the
     end of item 243: the authorization ends when a drill passes, and no longer at the
     install.
269. **A Layout 2 cartridge in the drive** (question 31, #560). tapectl 2.0.0 knows a tapectl
     volume of another layout when it meets one. It reads its label, never writes over it
     without `cartridge erase` and the typed label, and reads nothing else from it. That is
     consent and not compatibility: item 242 stands.
270. **Numeric owners, and no sockets** (question 32, #561). The writer passes
     `--numeric-owner`, so only numeric ids are stored and the stream does not depend on the
     host's passwd. The snapshot leaves sockets out of every unit and says so, since tar skips
     them at exit 0.
271. **The heir's work directory is inside the destination by default** (question 33, #561),
     and `TMPDIR` no longer decides it. This amends items 71 to 75 for Layout 3.
272. **A user and group id mapping is stored in the catalog** (the CTO's words, #564). It
     stands beside item 270: the stream holds the ids and the catalog holds their names. For
     owner names it reverses a position recorded twice. Migration 027 dropped the `username`
     and `groupname` columns of `manifest_entries`, which were NULL on every production row.
     `volume-format-v2.md` §1.4 keeps owners out of the on-tape `catalog.db`. Both rested on
     dar's catalogue keeping them, and dar is gone (item 241). What the sentence leaves open is
     asked below.

**Measured the same day, and it bears on item 270** (#563 holds the method and the tables). On
GNU tar 1.30, which is the production host's, `--numeric-owner` empties the names in a
member's header and does not reach its ACL. The text record still names every user and group
that the host's passwd knows (`user:daemon:r--`). GNU tar 1.35 writes those entries by number
(`user:1:r--`). The raw record of the same ACL holds numbers on both. An archive written by
1.30 was read back by GNU tar 1.35 with `--acls`. On a host where the name is unknown, the file
is restored with no ACL after a warning. Where the name belongs to another id, the entry is
restored to that other id with no warning. Both exit 0. Every file of the production host's
collection carries a named entry: the read grant that tapectl's own access check asks for. So
item 270's "only numeric ids are stored" holds for a member's owner and group, and on that tar
it does not hold for the entries of an ACL. A finding does not amend a ruling. It is question
34.

**Readings, not rulings, said so that they can be corrected:**

- *"Ratify all" is not the go.* It answers the eight questions. Nothing is built on it.
- *Item 272 is part of 2.0.0.* It is a feature, so item 248 gates production on it, and the one
  baseline schema of item 258(b) holds it from the start.

Not ruled, and asked in #554:

- Question 34 (#563): how Layout 3 stores an ACL, given the measurement above.
- Questions 35 to 37 (#564): where the id map is carried beyond the catalog database, what it
  holds, and whether a restore shows it or acts on it.
- The go. No build has been asked for, and nothing is built.

## Amendment, 2026-11-16 (later): the standard is not lowered to the production host's tools

Ruled 2026-11-16, in answer to questions 34 to 37 as #554 put them after items 264 to 272. The
CTO's words, whole: "Do not lower standards to home2 current toolchain".

273. **The standard is not lowered to home2's current toolchain** (the CTO's words). Where the
     design needs something that the production host's tools do not do, the host is brought up
     to the design. This settles the part of question 34 (#563) that rested on GNU tar 1.30. Of
     that issue's options, keeping the text record with the names that 1.30 writes is out. So
     is the reason given for the raw record, that it holds numbers on every tar version. Item
     270 stands as it reads: only numeric ids are stored.

**Measured and read for it** (#563 holds the method). Each line says which.

- GNU tar 1.34 (Debian 12's, linked with libacl) writes names in an ACL's text record with
  `--numeric-owner`, as 1.30 does. MEASURED. GNU tar 1.35 (Ubuntu 24.04's) writes numbers.
  MEASURED.
- Upstream 1.35's source (`tar-1.35.tar.xz`, sha256 `4d62ff37…3edc16`) is the first that
  consults the option for an ACL. READ. The source of 1.31 to 1.33 has the code of 1.30 and
  1.34. READ, from a third-party mirror only.
- The same 1.35 source keeps the names, after one warning, when tar is built without libacl.
  READ. So a version number is not the proof.
- An archive that holds the text record alone, by number, is restored by GNU tar 1.35 with the
  ordinary `--acls`, access and default entries both. MEASURED. GNU tar 1.30, bsdtar and
  busybox as its readers are not measured: Phase 0's bsdtar pass was on streams that held both
  records.
- Debian 13 and Ubuntu 24.04 and 26.04 ship 1.35. Debian 11 and 12 and Ubuntu 22.04 ship 1.34.
  Ubuntu 20.04 and the production host's Debian 10 ship 1.30. Looked up in the two
  distributions' archive indexes on 2026-11-16; no other distribution was checked.

**Readings, not rulings, said so that they can be corrected:**

- *It concerns the host that writes.* The heir's readers stay as wide as they were: the heir's
  script and File 1 are still held to old and small tools.
- *It reaches beyond tar.* A later place where the design would bend to a tool version on the
  production host is decided the same way. In the design of 2.0.0, GNU tar 1.30 as the writer
  is the only such place found. Phase 0's pass of 1.30 as a writer is no longer what the
  writer is held to. The fixed `exthdr.name` option, which only tar below 1.33 needs, is kept:
  it costs nothing and states the format. The measurement listed earlier today, of 1.30
  writing the raw record alone, is moot.
- *The rule for the format document, in place of a choice of record.* No user or group name is
  in the stream. An ACL is stored once, in the record that a reader's ordinary flags restore,
  and the measurement of the readers picks it. The proof is tapectl's own check of the stream
  as it passes: a staging whose stream holds a name is refused, by name. The tar version is
  the early refusal.

Not ruled, and asked in #554:

- Question 34, rebuilt (#563): whether the writer's floor, GNU tar 1.35 with ACL support,
  binds every host that writes; and how the production host gets a tar that meets it.
- Questions 35 to 37 (#564), as they were.
- The go. No build has been asked for, and nothing is built.

## Amendment, 2026-11-16 (evening): questions 34 to 37 are ruled, and the build is planned in stages

Ruled 2026-11-16, in answer to questions 34a, 34b and 35 to 37 as #554 put them after item 273.
The CTO's words, whole: "Ratify all, write up all plans in detail for worker LLM to implement in
stages".

274. **The writer's floor binds every host that writes** (question 34a, #563). The floor is GNU
     tar 1.35 built with ACL support. tapectl 2.0.0 refuses to stage with a GNU tar below it,
     and names the floor. The version is the early refusal. The proof, on any version, is
     tapectl's own check of the stream as it passes, and it goes both ways: a staging whose
     stream holds a user or group name is refused, and so is one whose stream has lost the ACL
     of a file that has one on disk. A host on Debian 11 or 12 or Ubuntu 22.04 needs a newer
     tar before it writes. One standard holds for the operator's host and for a friend's.
275. **The production host gets its tar built from the upstream release** (question 34b, #563).
     GNU tar 1.35 or later is built into `/usr/local` with ACL support, and the system's tar
     is left as it is, the way `home2-prep.sh` built dar 2.7.21. This does not ask for an
     upgrade of that host's operating system. The build has not been tried on Debian 10: it is
     a measurement owed before the host's step (#554, Phase 0).
276. **Each tenant envelope carries the id map too** (question 35, #564; item 272). The catalog
     database holds it, and `db backup`, the Heir Kit's catalogue and every tape's operator
     `catalog.db` carry what the database holds. Each tenant envelope carries it as text beside
     the file table, for each staging that envelope holds, and it names only that tenant's own
     ids. It is in no plaintext file of the tape.
277. **What the map holds** (question 36, #564). For each staging: every user id and group id
     that its stream carries, as a member's owner or group and in an ACL entry, with the name
     the host gave that id when the stream was written, or no name when the host knew none. It
     is per staging, because an id can be renamed or given to another account between
     stagings.
278. **A restore shows the map and never acts on it** (question 37, #564). tapectl's restore
     and the heir's script print it for the unit restored. A restore is by number. No remap by
     name is built.
279. **The build is planned in stages for worker agents** (the CTO's words: "write up all plans
     in detail for worker LLM to implement in stages"). The plan is
     `docs/design/v3-implementation-plan.md`. Each task in it names its owner (a worker, the
     coordinator, the operator, or the CTO's go-ahead), the texts it is read with, the files
     it may change, and what proves it done.

**A correction to the amendment before this one.** That amendment says GNU tar 1.35 built
without ACL support "keeps the names, after one warning". Read again in the same source
(`src/xattrs.c`, `acls_get_text`), that is wrong. Such a build warns once that
`--numeric-owner` is ignored for ACLs, makes no text, and the member carries no ACL record at
all. Item 273's reading stands with one more half: tapectl's check of the stream refuses a
name in it, and refuses a file's ACL missing from it. Item 274 states both.

**Readings, not rulings, said so that they can be corrected:**

- *This is not the go either.* It asks for the plans. Nothing is built on it: no change under
  `src/`, no pin, and no Layout 3 format document, which is Stage 1 of the plan.
- *The three readings recorded with item 273 stand as readings.* They were put to the CTO on
  2026-11-16 with the five questions and were not corrected.
- *A tar that is not GNU tar is refused as one below the floor is.* Item 253 names GNU tar as
  the writer; item 274's words speak only of a GNU tar's version.
- *Where the early refusal is said.* Wherever tapectl or its scripts check a host's tools:
  `config check`, `setup`, `first-run.sh` and `stage create`, as #563 lists them.
- *What the format document decides is shown first.* The choices no item makes at the level of
  bytes, schema or command line (the file table's and the id map's text, the MANIFEST and
  File 0 fields, the magic, the baseline schema, the modes of the heir's script) are listed in
  the plan as proposals. Each is the CTO's to see before anything is built on it.

Not ruled:

- The go. No build has been asked for, and nothing is built.

## Amendment, 2026-11-16 (night): compression is carried, and the design is not sized to one corpus

Ruled 2026-11-16, in answer to the plan's D15, which asked what becomes of the `compression`
setting under the tar payload and recommended removing it. The CTO's words, whole: "We need to
ensure proper compression is made available optionally for select archives. My example data
(keepsakes) are not the only content in perpetuity".

280. **Compression is made available, optionally, for select archives** (the CTO's words). The
     `compression` setting is carried to Layout 3, and an archive is compressed only when it
     is chosen for it. The recommendation to remove the setting is withdrawn.
281. **The design is not sized to the present corpus** (the CTO's words: "My example data
     (keepsakes) are not the only content in perpetuity"). `keepsake` is an example of what
     tapectl holds. What it will hold in later years is not known, and a recommendation does
     not rest on what the present collection happens to contain.

**What the ruled items leave for the shape.** This is not a new ruling. It is what items 240,
241, 253 and 264 allow, written out so that it can be corrected.

- *Each slice is compressed by itself, after the cut and before it is encrypted.* tar has no
  compression of a member (item 253 has GNU tar write the stream). Compressing the whole
  stream would make every byte after a lost slice unreadable, against item 241's limit as
  item 264 reads it: a lost slice costs the files that have bytes in it. So each slice must
  decompress alone.
- *The file table and `slice_size` stay in bytes of the stream before compression.* A reader
  decrypts a slice, decompresses it, and then cuts its ranges (item 264). A slice's stated
  size and plaintext hash are of the cut. Its size on tape and its ciphertext hash are of the
  tape file, as now.
- *Every check of the stream is made before compression*: the member check, each file's
  sha256, the names and the ACLs (items 253, 270, 274).
- *A slice on tape can be larger than its cut*, when its bytes do not shrink. Item 240 keeps
  every rule that is defined on a slice's size (the early warning, `post_warning_bytes`), so
  the format states the worst case for each algorithm.
- *The read around a bad chunk is coarser inside a compressed slice.* What follows the bad
  chunk in that slice cannot be decompressed, so the members with bytes from the bad chunk
  to the slice's end are left out, where an uncompressed slice loses only the members that
  touch the chunk.
- *The heir needs the decompressor* for a unit that states compression. File 1 and the script
  name it before the tape is read.
- *A compressed slice's size on tape follows its content.* Without compression every full
  slice of a unit has one size. The front index states each tape file's size in plaintext,
  as it always has: sizes and ciphertext hashes are the plaintext facts the format permits.
  So a reader with no key can see how well each slice of a compressed unit shrank. No rule
  is broken, and it is something a tape did not show before. An archive for which that
  matters is not chosen for compression.

**Measured for it** (#565 holds the method and the tables; this host's tools only: zstd 1.5.5,
xz 5.4.5, gzip 1.12, bzip2 1.0.8, lzop 1.04, BusyBox 1.36.1; a 25 MB stream cut in 4 MiB
slices). Each line is MEASURED unless it says otherwise.

- With each of the five, a slice compressed alone decompresses to the cut; one file is
  restored from only the slices its range touches; and a member that lies across two slices
  is restored from those two.
- BusyBox reads xz, gzip, bzip2 and lzop. It has no zstd applet in this build.
- A slice cut short makes every one of them exit non-zero after writing a correct prefix.
  REASONED, not measured: that is what a decompressor is given when `age` stops at a chunk
  that fails its check. Real `age` was not in the pipeline.
- A flipped byte in the compressed data: zstd, xz, gzip and bzip2 exit non-zero after
  writing wrong bytes; lzop exits non-zero after a correct prefix; BusyBox `unxz` writes the
  wrong bytes and exits 0. So a decompressor's exit status is not the verdict, as tar's is
  not: the per-file sha256 check is.
- The ratios measured say nothing: the text was random words. On it bzip2 was the smallest
  and the fastest, which shows only that this data cannot rank the algorithms.
- Four mebibytes that do not shrink grow by 106 bytes under zstd, 272 under xz, 658 under
  gzip, 234 under lzop, and 19,298 (0.46%) under bzip2.
- GNU tar takes `--directory` in order: given after `--files-from`, the list is read against
  the wrong directory and tar exits 2. The writer's command line puts it first or runs tar
  in the unit's root.

Not measured: older decompressors (Debian 10's zstd 1.3.8 and xz 5.2.4), a frame made by a
library and read by the tools, real `age` in the pipeline, and data that is not synthetic.

**Readings, not rulings, said so that they can be corrected:**

- *This is not the go.* Nothing is built on it.
- *"Select archives"* is read as the three layers that set `compression` today: `[defaults]`,
  an archive set, and a unit's dotfile, the most specific winning. No new way to choose is
  added, and the default stays `none`.
- *The reach of item 281.* It is about more than compression. Where a recommendation of the
  coordinator's rested on what `keepsake` holds, it is looked at again. Two were found: the
  removal of compression (withdrawn by item 280), and the shape of the real-scale measurement,
  which took the collection's largest unit and so had no leg of millions of small members
  (the plan's T0.3 gains one). The intent review of 2026-11-12 measured the design against
  the 1.2 TiB that existed; item 281 is the CTO's word on that measure.

Not ruled, and asked in #554:

- Question 38: which algorithms Layout 3 carries. dar offered seven. Each one carried is a
  decompressor an heir may have to find.
- Question 39: who compresses, tapectl itself or a tool on the host. The first adds
  dependencies to the build, and they have not been tried in the static build. The second
  is a second writer's tool, under items 273 and 274.
- Question 40: whether an archive may set a level.
- The go. No build has been asked for, and nothing is built.

## Amendment, 2026-11-17: slices stay and end at a member's start, compression's shape, and every unit continues at the early warning

Ruled 2026-11-17. On 2026-11-16 the CTO put three things to the design as it stood, and the
coordinator answered each with a measurement and a recommendation (#566, #565, #567). The
CTO's words, whole:

- "Reconsider the utility vs cost of our "slices"; should we drop this and find a different
  way of spanning?"
- "I'm skeptical that b is better than a, re q41"
- "I'm ok changing the EOT/spanning logic for optimal overall design"

On 2026-11-17, to the questions then standing with a recommendation (43, 42, 44a, 44b, 41,
38, 39 and 40): "Ratify all recommendations."

282. **Slices stay** (question 42). A unit's stream is stored in pieces, each an age file
     and a tape file, made once at staging and the same on every copy. The reason does not
     depend on how a tape ends: a unit's ciphertext is made once at staging, and the stock
     `age` an heir holds begins only at a header, so a tape of a span ends on a staged age
     file or ends where no reader can begin.
283. **A slice ends at a member's start** (question 43). A slice holds whole members of the
     tar stream, as many as fit in `slice_size`. A member larger than `slice_size` has a run
     of slices to itself, `slice_size` each, the last what remains. The slices joined are
     the stream, as before. This amends item 241's "plain cut" and nothing else of items
     240 and 241. Accepted with it:
     - **A slice's size on tape follows the files in it.** A file larger than `slice_size`
       shows its size as the length of its run. A smaller file shows its size when it is
       alone in its slice. Otherwise a slice shows the total of a group of files. The front
       index states each tape file's size in plaintext, as it always has; this is a finer
       signal than the one accepted on 2026-07-22 (`volume-format-v2.md` §2), which was at
       the grain of a unit.
     - **More slices**: at worst three for each `slice_size` of stream (a small file, then
       a file just over a slice). Each short slice costs a tape block and a filemark.
     - Item 241's other limit stands: a hard-linked name depends on the slice of the name
       archived first.
     Item 264's two prohibitions stand: no reader zero-fills a lost slice, and none uses
     `--ignore-zeros`. Its "whole members by byte range from the file table" stands for
     tapectl's own reader, and is no longer what takes a reader past a lost slice: a lost
     slice is left out, and what remains is whole members.
284. **Each slice is compressed alone, after the cut and before it is encrypted** (question
     41, shape A). It follows from item 283: shape B's frame was a piece of the stream that
     begins at a member's start, and the slice is now that piece. The deduction the
     amendment of 2026-11-16 (night) wrote ("each slice must decompress alone") stands as
     written, and the correction #565 and the state documents called owed to this amendment
     is not owed. Accepted with it, as that amendment already said: tapectl's read around a
     bad chunk (item 101(b)) is coarser inside a compressed slice, where nothing after the
     chunk can be decompressed, and replacement of the slice from another copy (item
     101(a)) is the repair; and a compressed slice's size on tape follows how well it
     packed.
285. **Layout 3 carries gzip, xz and zstd** (question 38), chosen on what each algorithm
     carried costs whatever the data: a decompressor an heir may have to find, a gate leg,
     readers to measure, a library in the build. The plan's T0.5 measures every candidate
     on real data, and its table confirms this item or reopens it.
286. **tapectl itself compresses** (question 39), with a library for each algorithm carried
     built into the binary. If a library cannot be built into the static binary (the
     plan's T0.6), the fallback is the host's tool, run once for each slice.
287. **An archive may set a level** (question 40): an optional `compression_level` beside
     `compression`, in the same three layers, with a stated default for each algorithm.
288. **Every unit continues on the next cartridge at the early warning** (question 44a). A
     tape is written in the queue's order. At the early warning the slice in flight
     finishes and the seal says where the tape ended: W1 to W9 of `volume-format-v2.md`
     §4.3, unchanged. The slices not written stay staged and are written first on the next
     cartridge. This holds for every unit: none is `cut` and written again whole, and none
     opts in. It reverses item 9 of 2026-10-06 ("Units are never split by the drive") and
     the opt-in of item 82. Item 9's reason was what a partial unit costs a reader; under
     item 283 a partial unit on a tape is whole files.
289. **The queue is filled to the warning** (question 44b). The next unit is started even
     when it does not fit, and the plan lists it past the cartridge's nominal capacity:
     item 123's bound, made the bound for every unit, on a drive that declares
     `post_warning_bytes`. Without that key the plan stops at the fill ceiling and the rest
     continues. Accepted with it: one unit lies across the end of every full tape, so one
     tape no longer holds only whole units; that unit's copy rests on two cartridges where
     it rested on one; and its version is not current, and its tail stays staged, until
     the next cartridge is written (items 128, 129).

**What these supersede, named.**

- Item 9 of 2026-10-06: "Mid-write handover to a second cartridge ... is rejected" and
  "Units are never split by the drive". With it go the `cut` unit of items 99 and 112
  ("the one the cut interrupts counts as nothing on that tape and is written whole on the
  next") and §4.2's account of it. W4's cases in §4.3 stand as they read.
- Item 240's "do not change", for two of the texts it lists: §4.2 (the `cut` unit) and the
  writer's half of §4.4 (the opt-in and the order by class). Every rule item 240 lists is
  still defined on a slice.
- Item 82's opt-in: the policy key and its three layers, item 121's freezing of whether a
  set may span, and `may_span` in item 125's block.
- The plan's order by class: items 83 and 95, and the second half of item 122's rule
  ("then whole units, then spannable units last"). Item 122's first rule stands: owed
  slices first, the lowest first, as one unbroken run in slice order.
- Items 94 and 147: the early start of a unit larger than a tape, and the whole units
  displaced after its tail. Such a unit is started where the queue has it and continues.
- Item 113's bound at nominal capacity, and item 123's refusal of a spannable unit on a
  drive without `post_warning_bytes`. Item 289 has the one bound and what happens without
  the key.
- Item 124 and the last clause of item 258(a): there is no longer a kind of tape that
  holds a spannable set. What `requires` states on a Layout 3 tape is a proposal of the
  plan's (D1).
- Item 133: `volume rewrite` and compaction refused a volume holding a range, and most
  full tapes will now hold one. Item 133 called carrying a range forward "its own design".
  That design is owed (the plan's D21) and is not made by this amendment.
- Item 241's "plain cut", and in the amendment of 2026-11-16 (night) the sentence that a
  reader "decrypts a slice, decompresses it, and then cuts its ranges": a member's offsets
  in the file table are still of the stream, and `slice_size` is now the most a slice's
  cut holds.

**What stands**, said because the changes sit beside it.

- W1 to W9 and the readback past the warning (items 110, 114); the seal and its
  `ended_after`; Logical Block Protection and the retry after a refusal (items 161 to 166,
  174, 175, 185, 186).
- Item 240, but for the clause named above: every rule it lists is defined on a slice. A
  slice's record on tape and a range's block listing every slice of its staging (items
  121, 125), less `may_span`.
- A restore of a unit held across cartridges: items 131 and 267 (one stream across the
  swap, with the one prompt), item 266 (a start on any tape, and "I do not have it" as an
  answer) and item 260. What item 283 changes is what a tape read alone gives: every
  whole file on it, where before it was the files that happened to lie inside its slices.
  Only a file larger than a slice that lies across the cartridge boundary needs both
  tapes. The stream stays the way to read a unit whole, because a unit read in more than
  one tar run can lose folder mtimes, and a hard-linked name read before its first name
  is not restored as a link (both measured, below).
- Copies counted for each slice (items 76, 127, 138); a version current once every slice
  is on a sealed volume (items 128, 144); staging released slice by slice (item 129); a
  rebuild recording what a tape shows (item 130), which now knows a range by the positions
  the block gives.
- A unit staged whole (item 85), and one generation for one copy's span (item 86).
- Item 93 and items 134 and 139 with it. #567 wrote of item 93 "kept or dropped in the
  plan". A plan cannot drop a ruled item, and nothing ruled here touches it: its layout is
  what item 122's first rule yields.
- The stream, the file table, the one repair and hard links (items 253 to 256); the
  table kept in the catalog (item 265); compression carried, and nothing argued from the
  present corpus (items 280, 281).

**Measured and reasoned.** #566, #565 and #567 hold the methods, the scripts and the
tables. This host's tools only (age 1.1.1, GNU tar 1.35, BusyBox 1.36.1, zstd 1.5.5, xz
5.4.5, gzip 1.12), megabytes, made trees.

- *Item 282, MEASURED.* One age stream for a unit, cut where a warning would fall: the
  second tape gives the stock `age` nothing, with or without the header copied onto it,
  and one flipped bit costs everything after it in that copy (119 of 401 files whole,
  where slices gave 353).
- *Item 283, MEASURED.* A 2,428-file unit made with the writer's command line as the
  plan's D2 proposes it, read with no file table, the reader told only which slices are
  one long member's run. With each slice in its own tar run a plain cut fails every run
  (GNU tar 2,396 files whole, BusyBox tar 168); a cut at member starts fails none (2,428
  with both; the hard link, the xattrs and the ACLs kept by GNU tar). With the fullest
  slice lost and the rest in one tar run, the plain cut gives exit 2 and 136 files lost
  with GNU tar, exit 1 and 1,611 lost with BusyBox tar; the cut at member starts gives
  exit 0 and exactly the slice's 134 files lost with both. In separate runs GNU tar kept
  folder mtimes on 3 of 7 and a shuffled order lost the hard link, so the reader of
  record is one tar run over the good slices in order.
- *Item 283, NOT MEASURED:* bsdtar and GNU tar 1.30 on a slice with no end-of-archive
  blocks; gigabytes; the slice count and the size signal on real trees. The plan's T0.7
  measures the first before the format document is written, and a failure there reopens
  item 283, as item 253 was ratified with measurements owed.
- *Item 284, MEASURED.* A slice compressed alone decodes, through `age` and the stock
  decompressor, to exactly its cut (zstd, xz, gzip; two trees). Under shape B a slice
  alone gave nothing, and after a lost slice the decompressor stopped at the gap. No rule
  of item 240 depends on slices of equal size: the write path computes nothing as a count
  times `slice_size` (grep at `ba7a1408`).
- *Items 285 to 287:* not measured beyond #565's first check on made data. T0.5 and T0.6
  are the measurements.
- *Items 288 and 289, REASONED* from this record's text. Nothing in them is measured. The
  real-drive acceptances of 1.6.0, 1.7.0 and 1.8.0 prove W1 to W9, the seal and a range,
  which stand; they do not prove the new plan, which the plan's T5.1 and T6.6 must.

**Readings, not rulings, said so that they can be corrected:**

- *This is not the go.* Nothing is built on it.
- *What "all recommendations" covers.* The questions that stood with a recommendation
  beside them: 43, 42, 44a, 44b, 41, 38, 39 and 40. It is not read as covering the
  eighteen choices D1 to D18, which were named as open and never shown to the CTO as a
  list; nor the real-scale run on the production host (the plan's T0.3), for which no
  recommendation had been made.
- *The detail under items 283, 288 and 289 is not ruled.* The plan restates it as
  proposals: D1, D3, D4, D6, D9, D10, D11 and D15 are rewritten, and four are new (the
  selector's rule, the one plan bound, a range in rewrite and compaction, and how a tape
  marks a long member's run).
- *Item 285's values.* `compression` takes `none`, `gzip`, `xz` or `zstd`, and the default
  stays `none` (item 280's reading).
- *Item 286's fallback.* It adds a tool to the writer's floor (items 273, 274). If T0.6
  fails, that is reported to the CTO before anything is built on the fallback.
- *Stage 2 of the plan is not touched.* Its fifteen fixes were checked against items 288
  and 289, by their issues' titles and the plan's entries, and by the body of #544, whose
  remedy texts are where a `cut` unit's wording could have been. None is a fix to code
  those items remove.

Not ruled:

- D1 to D22 of the plan, as a list for the CTO to see.
- The real-scale run on the production host (T0.3), or its move to Stage 6.
- The go. No build has been asked for, and nothing is built.

## Amendment, 2026-11-17 (later): the format's choices are ratified, the scale run is ruled, and the coordinator's role is handed on

Ruled 2026-11-17. The coordinator had shown the CTO the twenty-two choices the Layout 3
format document must make (D1 to D22 of `docs/design/v3-implementation-plan.md`), one line
each, with a recommendation for the real-scale measurement, and had asked the go as a
separate question, saying that a "ratify all" would be read as the first two only. The
CTO's words, whole: "Ratify all & handoff for opus to take over; make sure complex
decisions have been thoroughly determined".

290. **The format's choices D1 to D22 are ratified as proposed.** Each is stated here in
     short, so that this record holds them and not only a plan that can be edited. The
     full text that was ratified is the plan's at commit `39cbc3d0`.
     - **D1, the layout's identity.** `layout_version = 3`. The magic is
       `tapectl-volume-v3` in File 0, and the front index's and the seal marker's magics
       move with it. `requires` is empty on every Layout 3 tape: the short seal and a unit
       that continues on another cartridge are part of the layout. The key stays, for a
       later feature.
     - **D2, the stream.** One pax stream for each staging, written by GNU tar with a
       command line the format document fixes flag by flag: `--create --file=-
       --format=pax --numeric-owner --xattrs --acls` (with the flags that store an ACL
       once, in the record the plan's T0.1 picks), `--no-recursion --null
       --verbatim-files-from --files-from=<list>`, `--pax-option=exthdr.name=%d/PaxHeaders/%f`
       with access and change times not stored, no `--sparse`, no compression. The list is
       tapectl's: NUL-separated, every name prefixed `./`, sorted bytewise, folders as
       their own entries, the unit's dotfile included. tar runs in the unit's root with
       `LC_ALL=C` and without `TAR_OPTIONS` or `POSIXLY_CORRECT`.
     - **D3, the cut.** The cutter works at member starts, given each member's start and
       whole length before its bytes. A member that fits in what is left of the slice
       goes into it. One that does not fit, and is no larger than `slice_size`, ends the
       slice before it. One larger than `slice_size` ends the slice before it and is cut
       at every `slice_size` bytes, its last piece ending where it ends (its *run*); the
       member after it begins a new slice. The stream's tail is placed as a member is.
       `slice_size` is the most a slice's cut holds and is a multiple of 512.
       `size_bytes` and `sha256_plain` are of the cut before compression;
       `encrypted_bytes` and `sha256_encrypted` are of the tape file. The format states
       each algorithm's worst growth, and the early warning's rules are held to
       `slice_size` plus it.
     - **D4, the file table's text.** `tables/<staging>.tsv` in the tenant's envelope:
       the header lines `#tapectl-file-table 1` and `#stream_bytes <n>`, then one
       tab-separated row for each member in stream order: kind (`f`, `d`, `l`, `h`, `p`,
       `c`, `b`), the slice in which the member begins, its start and end in the stream,
       the file's size, its sha256 (`-` where there is none; the target's for a hard
       link), its path, and for a hard link its target. Paths are escaped by the index's
       one rule.
     - **D5, the id map's text.** `tables/<staging>.ids.tsv`: rows `u <id> <name>` and
       `g <id> <name>`, sorted by kind and number, the name empty where the host knew
       none.
     - **D6, the MANIFEST's block.** dar's fields go. New: `payload = "tar"`,
       `stream_bytes`, the table's and the map's names, the writer's `tar --version` line,
       and `compression` for a compressed staging only. Kept: the unit, version and
       tenant facts and the slice list (each slice's size and plaintext hash of the cut,
       its size on tape, its ciphertext sha256, its tape position). `may_span` goes.
     - **D7, the on-tape `catalog.db`.** One generation, carrying each staging's file
       table and id map as the catalog holds them.
     - **D8, the index.** `index/units.tsv` and `index/paths.tsv` stay, and `paths.tsv`
       states no sha256 for the unit dotfile.
     - **D9, the baseline schema.** One file, `001_baseline.sql`; a 2.x catalog is known
       by SQLite's `application_id`, and a database with tables and without it is a 1.x
       catalog, refused by name. New tables `stage_files` and `stage_ids`, which outlive
       the release of a staging's slices. The baseline is edited in place until `v2.0.0`
       is tagged. `compression_level` joins `compression`; `allow_spanning`,
       `writes.may_span` and the status `cut` leave with the code that reads them.
     - **D10, the heir's script.** One file in the tree, the same bytes on every tape,
       with the modes `--info`, `--verify`, `--find-envelope`, `--list`, `--restore`
       (`--all`, `--unit`, `--version`, `--path`, `--paths-from`), `--where`, `--find`,
       and `--work`, `--no-space-check`, `--overwrite`, `--no-file-check`. Its reader:
       each slice is checked against the front index, decrypted into the work directory
       and, where compressed, decompressed and checked against its `size_bytes`, before
       tar sees it; the good slices go in order to one tar run; a bad slice is left out
       and its members listed; a long member's run is fed piece by piece, and a failed
       piece ends that run and removes the member's partial file. One decrypted slice at
       a time rests in the work directory. One prompt, for the next cartridge of a unit
       that continues, where "I do not have it" is an answer. Gone: `--slices-from`,
       `--swap-tapes`, `--stream-tapes`, `--fill-from`, the salvage mode.
     - **D11, the command line and the config.** `[dar]` becomes `[tar]` with one key,
       `binary`. `preserve_fsa` and `[staging] hash_threads` go; `preserve_xattrs` and
       `preserve_acls` come to mean what they say. `compression` takes `none`, `gzip`,
       `xz` or `zstd`, and `compression_level` joins it. `allow_spanning` goes. The
       restores lose `--spool`. The names that say dar become `tar_version`,
       `tar_command`, `stream_bytes`, `tar_create_reports` and `tar_*`.
     - **D12, the stream's checks.** For each member as it passes: it is the next entry
       of the list by path, kind and size; its user and group name fields are empty and
       it has no `uname` or `gname` record; every qualifier in an ACL record is a number;
       a listed file that had an ACL on disk carries the kept ACL record. After tar
       exits: status 0, every entry seen, and each file's device, inode, size, mtime and
       ctime what they were before.
     - **D13, names for the id map.** The C library's lookup by id; what the static
       binary can resolve is measured with that binary and written into File 1 and the
       guide.
     - **D14, exclusions.** tapectl's matcher is the only one; tar is given the exact
       list; a snapshot records and reports what each pattern left out; `init` writes an
       empty list.
     - **D15, compression's detail.** One complete frame of the algorithm for each
       slice, as its own tool writes and reads it (a gzip member, an xz stream, a zstd
       frame), with nothing of tapectl's around it. The level is a whole number in the
       algorithm's own range; unset, it is the algorithm's default (gzip 6, xz 6, zstd 3);
       one outside the range is refused. The format states each algorithm's worst growth.
       Staging decodes every slice it has packed and compares it with the cut before the
       bytes go on.
     - **D16, tapectl's check after a restore.** Every member's hash is checked as tar is
       fed, and every restored file is hashed on disk after tar ends, unless
       `--no-file-check`.
     - **D17, a range and `restore volume`.** `restore volume` and `restore unit` take
       what a tape holds whole when the other cartridges are not offered, and list the
       rest; with them offered they go on across them.
     - **D18, the drill's record.** `drill record LABEL` writes one event; `audit` warns
       when none is recorded or the newest is older than `[defaults]
       drill_interval_days`, 365 when absent.
     - **D19, the batch.** `collection run` takes units in the collection's order and
       skips none. Units are added while the plan's end is at or below the cartridge's
       nominal capacity; the unit that carries the plan past it is the batch's last and
       is planned whole. A batch is still bounded by the staging area.
     - **D20, the one plan bound.** On a drive that declares `post_warning_bytes` a plan
       lists slices to the end of the unit that passes nominal capacity, and the early
       warning ends the tape. Without the key the plan stops at the last slice under the
       fill ceiling, the tape is sealed in full there, and the rest continues. An early
       warning before the plan's end seals short in both cases.
     - **D21, a range in rewrite and compaction.** Both carry a volume's live slices as
       they are, by ciphertext, in slice order; the new volume's block lists every slice
       of the staging and gives positions to the ones it holds; whether a slice is live
       is its version's state; `volume rewrite`'s consent names every version of which
       the volume is the only holder of some slice.
     - **D22, a long member's run.** In the MANIFEST's slice list a slice that continues
       a member states `continues = true`. No plaintext file says which slices are a
       run.
291. **The real-scale measurement is taken in two places** (the plan's T0.3). The leg
     over a made tree of two million small files is run before the code, on the
     development host, with no production data. The leg over the collection's largest
     real unit is not run before the code: its proof is taken from the real-drive
     acceptance (the plan's T6.6). This amends item 253's "before any code" for that leg
     only, and a content mismatch or a tool's failure in either place still reopens item
     253.

**Readings, not rulings, said so that they can be corrected:**

- *This is not the go.* The coordinator had written, in the message this answers, that a
  "ratify all" would be read as the two questions above and that the go needs the word.
  The CTO's answer does not say it. Nothing is built.
- *The made tree may be run before the go.* The recommendation item 291 ratifies said
  to run that leg "now", and it builds nothing. The coordinator's question about the go
  had listed it among what the go would start; the ratified words are the ones that
  hold. Every other measurement, and every task, still waits for the go.
- *"Handoff for opus to take over"* is read as: the coordinator's role passes to another
  session, which starts from the records and not from this session's memory. Its entry is
  `docs/coordinator-handoff.md`. The roles of the plan (worker, coordinator, operator,
  CTO) do not change.
- *"Make sure complex decisions have been thoroughly determined"* is read as an
  instruction to the coordinator, not as a ruling on any one point: what Stage 1 or a
  task would have had to settle by judgment is settled now and written into the plan,
  so that what follows is execution. Three kinds were found and done:
  - every measurement task has its decision rule fixed before it runs (T0.2, T0.3, T0.5
    and T0.6 had none, and T0.7's last step had none);
  - every place the plan left to "Stage 1 decides" is decided there (the format
    document's outline, section by section; the baseline's new tables; the fields of each
    algorithm's frame and its range of levels; the flags of tapectl's own reader; what a
    rebuild reads; the staging-space estimate; how the seal's rules read without the
    `short-seal` entry);
  - the two designs item 288 left owed are worked out against the code: the plan order
    once every unit continues (T5.1), and a range carried through `volume rewrite` and
    compaction (T5.3, which item 133 had called "its own design"). Neither needs a new
    column or status. Four of their points are the ones most likely to be overruled, and
    are said to the CTO as such: a staging of which a tape took no slice leaves no write
    row; the hold of a rewrite is tested for each slice; on a drive without
    `post_warning_bytes` the plan cuts a staging at the fill ceiling, which no code does
    today; and `collection run` stages in rounds, so that a batch of units that pack is
    still filled to the warning (item 289).
- *These are determinations, not rulings.* Each is marked "determined" in the plan. A
  coordinator may correct one that the code shows wrong, in the plan and in its report.
  One whose correction would change bytes on tape, the schema or a command's spelling
  goes to the CTO first.
- *D21's reach.* Item 290 ratifies D21 as it was shown, in four clauses. What T5.3 adds
  under it is determination.

Not ruled:

- The go. No build has been asked for, and nothing is built.

## Amendment, 2026-11-17 (evening): the go

Given 2026-11-17. The coordinator had asked for the go as a question of its own: "say the
word and Opus starts the first three fixes on `master`, with the measurements one at a
time beside them." The CTO's word, whole: "Go".

292. **The go for the tapectl 2.0.0 build is given.** The build proceeds through
     `docs/design/v3-implementation-plan.md` stage by stage, each stage starting when its
     own "Starts when" line is true. What the plan reserves for the CTO stays the CTO's:
     a measurement that fails its decision rule, a question a task stops on, each
     real-drive run of T6.6, the tag, and a serious finding of a read (the plan's
     Appendix B).

**Readings, not rulings, said so that they can be corrected:**

- *The scope.* "Go" is read as the go for the whole plan, not for its first wave alone:
  the question named the first wave as what the go starts, and the plan's gates, not a
  fresh word from the CTO, decide each later stage. Each item Appendix B reserves still
  comes back.
- *The on-tape authorization* (item 243) is unchanged by this: it covers the Layout 3
  bytes and ends when the drill passes on the production run (item 268).
- *The production host* is not touched by the go. Its steps are the operator's (T0.4,
  T4.14's host step, T6.6, Stage 7), each on the CTO's go-ahead.

## Amendment, 2026-11-17 (night): item 283 stands after T0.7

Ruled 2026-11-17. T0.7 (`docs/research/2026-11-17-t07-readers-on-member-start-slices.md`,
#567) did not meet the decision rule the plan had fixed for it: every reader (GNU tar 1.30,
1.34, 1.35, bsdtar 3.6.2, BusyBox 1.36.1) exited non-zero on one case, the last slice read
alone, because that slice held a hard link whose first name was in an earlier slice; the
slice's other files came out whole, and with the hard link removed every reader passed every
case. The coordinator asked whether item 283 stands, with "Stands" recommended. The CTO
chose "Stands".

293. **Item 283 stands.** T0.7's rule is read as not covering a hard-linked name whose first
     name lies in another slice: that is the limit items 241 and 283 already record ("a
     hard-linked name depends on the slice of the name archived first"). A reader that reads
     a slice alone lists such a name for the repair (items 255, 256), and the readers' verdict
     stays the per-file sha256 check. Recorded with it, from T0.7's step (e): the heir's
     script takes one member out of its slice by its offsets, and a name given to tar keeps
     the stream's leading `./`.

## Amendment, 2026-11-17 (night, later): the format document's open points

Ruled 2026-11-17. Writing Stage 1's format document (`docs/design/volume-format-v3.md`), the
coordinator found six points that items 239 to 293 and D1 to D22 do not decide, and put them
to the CTO in four questions, each with a recommendation. The CTO chose each recommendation.

294. **The format document's open points are settled:**
     - **A staging's texts are named by its stage set:** `tables/<uuid8>_v<version>_s<stage_set_id>.tsv`
       and `tables/<uuid8>_v<version>_s<stage_set_id>.ids.tsv`, so two stagings of one version
       on one tape never collide, and no plan is refused for it.
     - **The id map's text begins with the header line `#tapectl-id-map 1`**, as the file
       table's begins with its own.
     - **The MANIFEST's block names its files and the writer's tar explicitly:**
       `file_table = "..."`, `id_map = "..."` and `tar_version = "..."`. New keys follow the
       existing ones in D6's order. `continues = true` is the last key of a slice's table and is
       present only when true.
     - **The on-tape `catalog.db` carries exactly the tables `catalog rebuild` reads, plus
       `stage_files` and `stage_ids`**, and nothing else. The format document's Appendix A lists
       them by name.
     - **No magic key is added to File 3 or the seal.** D1's "the front index's and the seal
       marker's magics move with it" is read as: what moves in those two files is
       `layout_version = 3`. File 0's magic is `tapectl-volume-v3`.

295. **Two points of the baseline schema** (asked the same night, from Stage 1's schema
     listing; the CTO chose each recommendation):
     - `writes.eot_recovery` and `writes.sacrificed_slice_id` **are dropped** from the
       baseline. They belonged to Layout 2's end-of-tape salvage, which was rejected
       outright, and carry no meaning (item 242: simplify).
     - **The on-tape `stage_sets` and `stage_slices` carry the columns the catalog gains**
       (`compression`, `compression_level`, `tar_version`, `continues`), so that a rebuild
       reads every fact of a staging from the on-tape `catalog.db` alone. The MANIFEST
       still states `compression`, `tar_version` and `continues`, for the heir.

296. **With `preserve_acls` off, no ACL is stored** (asked the same night, from the format
     document's §3.1; the CTO chose the recommendation). The writer passes
     `--xattrs-exclude='system.posix_acl_*'` whenever it passes `--xattrs`, whatever
     `preserve_acls` says, so an ACL is stored only as the text record that `--acls` writes,
     and only when `preserve_acls` is on (items 273, 274; T0.1).

## Amendment, 2026-11-19: a name that is not UTF-8 (#569)

Ruled 2026-11-19. In the 2.0.0 build (T4.2, 2026-11-18) the coordinator found that a file whose
name is not valid UTF-8 cannot be archived: the snapshot records each path through a lossy
conversion, the catalog's paths are text, tar cannot find the lossy name, and the staging is
refused by name. Nothing was lost silently, but such a unit could not be archived at all, and
names of that kind are ordinary on old media (item 281: what tapectl holds later is not known).
The coordinator recommended fixing it in 2.0.0, while the schema is still a fresh baseline and
before a production tape exists. The CTO: "Address 569 as you recommend".

297. **A file whose name is not UTF-8 is archived and restored by its bytes in 2.0.0.** A name
     is a sequence of bytes, and tapectl carries it so, from the snapshot's walk to tar's file
     list, the stream reader's check, every text on the tape, the catalog, a restore and the
     heir's per-file check.

**Determinations, not rulings, said so that they can be corrected** (the coordinator's, for the
task that builds it, T4.17):

- *One escape.* §1.5's escaping, "the one rule for the whole format", gains a fifth case:
  each byte that is not part of a valid UTF-8 sequence is written `\xHH`, two lowercase hex
  digits. Backslash is already written `\\`, so `\x` in escaped text means only this, the
  escape stays reversible, and every text on the tape stays UTF-8. A name that is UTF-8 is
  written exactly as before.
- *The catalog keeps the escaped form.* `paths.path` (and every other column that holds a
  path inside a unit) holds a path as §1.5 writes it, which is the file table's and the
  index's form, so a rebuild copies texts verbatim and nothing converts between the tape and
  the catalog. No column is added. The baseline has no upgrade from 1.x (item 258), so no
  catalog in the field holds the old form.
- *tar is given the bytes.* Measured on 2026-11-19 with GNU tar 1.35 under `LC_ALL=C`
  (`--format=posix`, `--null -T`): the pax `path` record carries the name's raw bytes, with no
  `hdrcharset` record, and extraction gives back the same bytes. The writer's file list is
  written from the unescaped bytes, and the stream reader compares bytes.
- *Commands show the escaped form and take bytes.* Output, `--json` included, shows a path as
  the file table writes it; a path given on the command line is taken as bytes and escaped
  for the lookup, so the operator types the name as the shell has it.
- *The heir's script* unescapes only where it names a file on disk (the per-file check).
  `--path` and `--paths-from` take a path as `--list` and the damaged-file list write it.
- *Scope.* Names inside a unit and a symbolic link's target. A unit's own root, a unit's,
  tenant's or location's name, and any other configuration text stay UTF-8; a root path that
  is not UTF-8 is refused by name at `unit init`.

## Amendment, 2026-11-20: the restore's memory (#571)

Ruled 2026-11-20. T5.10 measured tapectl's own restore (`tests/restore_memory.rs`, layout-3
53ff6cff): it holds one whole slice's plaintext at a time, so its peak follows `slice_size`,
not the largest file. That is about 1× the slice when the slice is not compressed. For a zstd
staging of data that does not compress it is 2× to 3×, because the frame and the decoded cut
are alive together and a `Vec` doubles its capacity; by allocated capacity the worst case is
4×. The heir's RESTORE.sh streams through the stock tools and is unaffected. The coordinator
asked question 45: accept the bound and warn (A, recommended), or bound the restore below
`slice_size` by holding one member at a time (B). The ask said "ratify" would be read to cover
A as written and nothing else. The CTO: "Ratify".

298. **The restore keeps one whole slice in memory, and warns before that bites.**
     - *Exact allocation.* The restore gives each buffer the size it needs, sized from the
       catalog: the decrypted frame from the slice's encrypted size, and the decoded cut from
       its `size_bytes`. No buffer grows by doubling. The frame is freed before tar is fed.
       The peak is about 1× the slice uncompressed, and for a compressed slice the frame plus
       the cut, about 2× at worst (on data that does not compress, the frame is a little
       larger than the cut).
     - *Two warnings.* `config check` warns, and so does the restore, when that figure is
       more than the host's available memory (`MemAvailable`).
     - *The docs row* for `slice_size` (`docs/configuration.md`) states the figure and the
       warnings.
     - *No format change.* The whole slice in memory is what reading around a bad age chunk
       and taking a chunk from another copy rest on.

**Determinations, not rulings, said so that they can be corrected** (the coordinator's, for the
task that builds it, T5.11):

- *The restore's figure comes from what it reads*: the largest `size_bytes` among the slices
  it is about to read, doubled when their staging is compressed. It is not taken from the
  configuration's `slice_size`, which a rebuilt catalog on another host does not share.
- *`config check`'s figure* is the largest effective `slice_size` among the defaults and the
  archive sets, doubled where that level sets a compression.
- *A warning is advisory*: it changes no exit code and refuses nothing, and follows the
  existing warning text and `--json` shapes.
- *A size that cannot be allocated* (a corrupt catalog record) makes the slice bad, by name,
  and never aborts the process.
- *T5.6's `volumes.restore_sh_sha256`* (the sha256 of the RESTORE.sh a volume carries, copied
  by `drill record`) was put to the CTO beside question 45 as a determination they may
  overrule, and was not overruled. It stays a determination, not a ruling.

## Amendment, 2026-11-20 (evening): two questions from the T6.1 reads

Ruled 2026-11-20. Stage 6's adversarial reads (#551; the issues under `review-2026-11-20`)
found two points no item decides, and the coordinator put them to the CTO as questions 46
and 47, each with a recommendation and the reading "ratify" would get. The CTO chose each
recommendation.

299. **Two hard-linked names of one symbolic link are archived** (question 46, #581). Each name
     gets its own `l` row in the file table, with its link target's text, as any symbolic link
     does. The stream keeps the member GNU tar writes for the second name (a hard-link member
     naming the first), and the stream's check accepts that member when the first name is a
     listed symbolic link of the same inode. No schema change. A slice read alone that holds
     the second name and not the first cannot make that name: item 293's limit, and the name
     is listed for the repair. Tested 2026-11-20 with GNU tar 1.35: the whole stream restores
     both names, linked; the second name's member alone fails on that name only.

300. **Item 86 binds a carried run in both directions** (question 47, #590). A run written to
     a cartridge must be of the generation of every range of the same version it adjoins: the
     range that ends just before it and the range that begins just after it. A compaction or
     rewrite that would leave one version's slices on two generations is refused, naming the
     volumes that hold the adjoining ranges and their generation; moving a spanning version
     to a new generation means carrying all its tapes into the same destination.

**A determination, not a ruling, said so that it can be corrected** (the coordinator's, from
#572): D17 (item 290) and item 266 replace item 131's "a version with any slice on no live
volume is refused before the first cartridge is asked for". A restore from a tape that holds
a range takes the files that tape holds whole and lists the rest, also when the rest is on no
live volume, naming where the catalog last saw it.

**A reading of item 299, recorded at its build (#581):** "with its link target's text, as any
symbolic link does" means an ordinary `l` row. volume-format-v3.md §1.6 keeps no target in an
`l` row ("a symbolic link's target is in the stream, not in the table"), and the format
document outranks this record, so each name's row is written exactly as any symbolic link's
is, and the target travels in the stream.

## Amendment, 2026-11-20 (night): two more questions from the T6.1 reads

Ruled 2026-11-20. The fixes of the T6.1 findings raised two points no item decides, and the
coordinator put them to the CTO as questions 48 and 49, each with a recommendation and the
reading "ratify" would get (yes to both, as recommended, and nothing else). The CTO ratified
both.

301. **A flagged heir restore whose tar failed is incomplete** (question 48, #596 heir2-C1).
     Under RESTORE.sh's `--no-file-check` (D16), a run whose tar exited with a status other
     than 0 ends "RESTORE INCOMPLETE" with a non-zero exit, as an unflagged run would: the flag
     skips the checksum check, not tar's own report of failure. It holds for a fresh run, a
     `--path` run and a repair, and stands beside the strict reading of the flag (no path
     leaves the damaged-file list under it). A flagged whole restore whose tar exited 0 still
     ends complete, exit 0.
302. **A rebuild may promote a row it recorded from an unreadable seal** (question 49, #582).
     A `catalog rebuild` that reads a tape's seal cleanly may make the tape `sealed`, with its
     writes and positions as a sealed tape's, only where the rows were written by a rebuild
     that could not read that seal (its `seal_unreadable` event) and nothing has changed them
     since. It records an event when it does. It never changes a row an operator or a write
     produced: the rule "`catalog rebuild` never changes a status it finds" (#158, #360)
     stands for every other row. This narrows #277's principle to its purpose: an unreadable
     seal never means "unsealed", and a seal read later finishes the record the rebuild began.

## Amendment, 2026-11-21: three questions from the T6.1 fixes

Ruled 2026-11-21. The fixes of the T6.1 findings left three points no item decides, and the
coordinator put them to the CTO as questions 50 to 52, each with a recommendation and the
reading "ratify" would get (yes to all three, as recommended, and nothing else). The CTO
ratified all three.

303. **A restore into an empty destination gives the unit's root its recorded metadata**
     (question 50, #594 C-1). Without `--overwrite`, GNU tar 1.35's `--keep-old-files` finds
     the destination directory already there (tapectl made it, or found it empty) and skips the
     `./` member's mode, owner, times, extended attributes and ACL, with exit 0 and no message
     (measured). volume-format-v3.md §7.1's flags stand. After tar exits 0, tapectl applies the
     `./` member's recorded metadata to the destination root when the destination was empty at
     the preflight (tapectl made it, or it was empty), and never to the root of a destination
     that was not empty. RESTORE.sh, which runs tar with the same flags, does the same.
304. **The repair stages on the destination's filesystem** (question 51, #594 4-6). The
     repair builds what it installs in a scratch directory on the destination's own
     filesystem (a hidden directory under the destination root), so that installing it is a
     rename and keeps owner, times, extended attributes and ACL. `--scratch` on another
     filesystem is used only for the restore's own range work. No copy across filesystems
     installs a repaired file.
305. **A rewrite or compaction keeps the source's order for every set it carries** (question
     52, #598 8-3). volume-format-v3.md §5.4's "stagings keep the source's order" governs
     every carried set, owed or queued: a source holding A's tail, C whole and B's head is
     laid A, C, B. Only the sets the write adds (`--with-staged`) follow the carried ones, owed
     first (item 289's order). Owed-first exists so owed slices land before the warning; a
     rewrite's rehearsal already proves every carried slice fits.

**Determinations, not rulings, said so that they can be corrected** (the coordinator's, from
the same fixes):
- #594 C-2: an unattended restore refuses by name a slice that another identical copy holds
  (#480's pinned behaviour) and names `--from`; it does not leave it out. Item 266's "goes on
  and lists the rest" is the attended answer, at the prompt.
- #594 C-3: item 298's memory warning covers every slice the restore reads, the repair's reads
  of other stagings included ("warns from what it reads").
- #598 8-A1: `stage for-location`'s planner applies item 159's location rule, not item 300's
  generation rule; a set planned for a destination of the wrong generation is refused at the
  write, by name (`continuation_generation_refusal`).

## Amendment, 2026-11-21 (later): the unit's root is archived

Ruled 2026-11-21. Building item 303 found that it had no subject: staging never archived the
unit's root (the walk skipped it), so no stream held a `./` member and the root's own metadata
was not on tape. Question 50 had been put on a finder's reading of the restore alone; the
coordinator did not check it against the writer. Put again as question 53, with two options
(archive the root, recommended; or amend item 303 to say the root's metadata is not kept);
the CTO chose to archive it.

306. **The unit's root is a member** (question 53, #594 C-1; amends the writer's list of
     §3.1 and gives item 303 its subject). The list given to tar begins with the unit's root,
     before the sorted entries, so the stream's first member is the root folder with its own
     mode, owner, times, extended attributes and ACL (a default ACL included), and the file
     table's first row is the root's, written `.` (§1.6's rule for the root "when it is a
     member"). It is checked as every member is (§3.2) and sits in slice 1. Item 303 then
     applies as ruled: tapectl gives an empty destination the root's recorded metadata after
     tar exits 0, and never touches the root of a destination that was not empty; RESTORE.sh's
     tar already applies it to an empty `--to` (measured with GNU tar 1.35, 2026-11-21). This
     is an on-tape change under item 243.

## Amendment, 2026-11-22: RESTORE.sh's pin moves for a check uutils broke

Ruled 2026-11-22 (question 54). T6.4's recorded tape, run in the `tapectl-u26` container,
showed that under `LC_ALL=C` uutils' `sha256sum -c` shell-quotes a name with a space, a
shell character or a non-ASCII byte, where GNU's prints it bare; RESTORE.sh's file check
matched names from that output, so on Ubuntu 26.04 every such file read DAMAGED and the
restore ended RESTORE INCOMPLETE with the files correct. The CTO ratified the re-pin.

307. **RESTORE.sh's sha256 pin moves** from `96d4a663…04df4` to `1aa02316…5288e`, under
     item 243's on-tape authorization, for this fix alone (#552 T6.4-1): the file check pairs
     `sha256sum -c --strict`'s lines with its rows by position and reads no name back; a row
     not positively passed is hashed alone. Nothing else in the script changes. The recorded
     tape of T6.4 is recorded after it.

## Amendment, 2026-11-24: RESTORE.sh's pin moves to hash each slice as it streams

Ruled 2026-11-24. T6.6's span run on home2's real drive (Run 4) restored a 505 GB unit with
RESTORE.sh at about 24 MB/s. Measured on that host per 1 GiB slice, all in sequence: the tape
read about 7 s, then `sha256sum` reading the copy back about 8 s, `age -d` about 10 s,
`sha256sum` reading the plain cut back about 9 s, and tar about 2 s. Two of the five passes
only re-read what had just been written. The CTO said "fix it now" and chose to carry the fix
in 2.0.0 (the tag moves to the commit that holds it, after the chain and a timed real-drive
restore).

308. **RESTORE.sh's sha256 pin moves** from `1aa02316…5288e` to `6e151249…2b0f7f`, under item
     243's on-tape authorization, for this change alone: a slice's encrypted bytes are hashed
     as they stream off the tape into the work directory (`head -c | tee | sha256sum`), and its
     plain cut as `age` (and the decompressor) writes it (`| tee | sha256sum`), instead of by
     reading each copy back. Every verdict, its order and its words are kept: the front
     index's hash is judged before any decrypt, the decoded length and the manifest's hash
     before tar is fed, and the final per-file check is unchanged. Two checks are added
     because a stream's hash can pass while its copy is short (GNU `tee` keeps writing to its
     standard output after its file fails): the encrypted copy's byte count, whose shortfall
     ends the run as the work directory's fault; the plain cut's was already checked.
     Nothing else in the script changes, and no other pinned text moves.
     Two readings the coordinator made, for the CTO to overrule: `tee` is used unchecked, as
     `cat` and `wc` are (it comes with `head` and `sha256sum`; checking it would move File 1's
     tool list too); and the plain cut's hash now covers the bytes as they streamed, not as
     tar reads them back from the work directory, which the final per-file check covers
     (`--no-file-check` gives that up, as it gives up the rest). Reading the next slice while
     the current one decrypts is left for later: it meets the rules that no tape device is held
     open at a prompt and that the work directory holds one slice's plain cut.

## Amendment, 2026-11-24 (later): RESTORE.sh reads the next slice while one decrypts

Ruled 2026-11-24. Item 308's change was timed on home2's real drive over 747 files
(31,241,841,452 bytes, a named-path restore from Run 4's cartridge): 1,398 s before it,
1,109 s after it, the same bytes restored by both. The drive still stopped at every slice
while the slice decrypted, so the CTO chose to carry reading the next slice ahead in 2.0.0
too.

309. **RESTORE.sh's sha256 pin moves again**, from `6e151249…2b0f7f` (item 308) to
     `0c6c721d…df72c42`, under item 243's on-tape authorization, for this change alone. Once
     slice k's encrypted copy has passed its length and the front index's hash, the slice to
     be fed next is read off the tape into the work directory by a job of the script's own
     while k decrypts. This holds only for the next slice of a whole unit, or the next slice a
     named path or continued member needs. That slice must be on the cartridge in the drive,
     not already found bad, and its file must be the one the manifest and the front index
     agree on. Only one slice is read ahead, never after quit is answered, and only when the
     work directory has room at that moment, by `df`, for k's plain cut, the next encrypted
     copy and a block. The read is judged when the slice is asked for, by the same checks and
     words as a read made then. Every other slice asked for, the end of each feed, every
     prompt and every way out first wait for the job or stop it (in a process group of its
     own) and remove its copy. So item 267 and the rule that no tape device is open at a
     prompt hold as before. The space check still asks for one slice twice, as RECOVERY.md
     says: without the room, the script reads one slice at a time, prints nothing, and gives
     no verdict. No other pinned text moves. Item 308's last sentence, which left this for
     later, is superseded.
     Two readings the coordinator made, for the CTO to overrule: the space check stays at
     twice and the read ahead is skipped when the room is short, rather than RECOVERY.md's
     text moving to three times (a second on-tape text for a speed gain); and the job runs
     in its own process group (`set -m`), so a KILL sent to the script's group alone does
     not reach a read already under way. Such a read ends when its slice has been read.

## Amendment, 2026-11-24 (night): the issue review before the tag

Ruled 2026-11-24. The CTO asked for the open issues to be reviewed and worked before the tag
("40 gh issues? Review & work"). Two read-only reviews checked each open issue against master
and closed those it met. An adversarial read of the code no read had covered (#551, item 262)
found the defects of #606. These items record what the CTO ruled, and the on-tape texts that
move with it.

310. **`unit mark-tape-only` refuses a unit that no tape holds, and no flag defeats it**
     (#606 C-1). ADR-0008's Tier 3 refuses to mark a **Never Archived** unit tape-only:
     "Marking a unit tape-only when it is on no tape is ... a contradiction in terms, and it
     greenlights deleting the only copy of data that exists nowhere else." As built, Tier 3 held
     only for a unit with no snapshot, and its escape hatch, `snapshot create`, lifted the
     refusal without making a copy. Now Tier 3 holds whenever no version of the unit has a copy
     on a tape that counts: not erased, retired or quarantined, as `policy::coverage` counts it.
     `--force` and `--yes` do not defeat it, and the refusal names the write to make first,
     ending in `volume write`. Tier 2 keeps everything else:
     - fewer copies than the floor while at least one version is on tape;
     - a dirty unit;
     - a newest version that is created, staged or released but on no tape (#529; #606 R-1).

     This amends ADR-0008's "the escape hatch for Tier 3 is ... `snapshot create`". The escape
     hatch is now a tape write. ADR-0008's reason for Tier 3 is unchanged; what changes is what
     "on no tape" means: no snapshot before, no tape copy now.

311. **File 1's pins move** (`FILE_1_LTO8` `a896debc…` → `2fe5299b…`, `FILE_1_LTO6`
     `621df543…` → `b3d57cef…`), under item 243's on-tape authorization, for these changes alone.
     The CTO chose to make them before the tag.
     - **For a holder of only a tenant key** (#605, from #523's fresh read). Every pointer to
       "tapectl itself" names the operator or escrow key. A paragraph says how
       `--find-envelope` tells a tenant's key from the operator's or escrow's. `--all` restores
       the tenant's own units. A tape that holds none of a tenant's units opens nothing, which is
       normal, and how such a box is finished is said. The Heir Kit's catalogue check is the
       escrow key's alone.
     - **What the id map names** (#564, D13). The map always holds the numbers; the released
       static program reads names from `/etc/passwd` and `/etc/group` only, or from an `nscd`
       where one runs. The local files were measured on 2026-11-24. The directory-service half
       follows from the C library and is not measured.

     No other pinned text moves. The recorded tape keeps the File 1 it was written with.
     Coordinator's reading, for the CTO to overrule: #556's sentence on why not `tar -i` is moot
     under item 283 (no hole is ever given to tar), so File 1 carries none.

312. **RESTORE.sh's pin moves** from `0c6c721d…df72c42` (item 309) through `1e755be2…621704` to
     `ddce81da…2ea826`, under item 243's on-tape authorization, for these changes alone:
     - **The read ahead's way out waits for no zombie.** It waits until no tool of the read is
       running, read from `/proc`; where nothing reaps orphans, as under docker's PID 1, a dead
       tool stays a zombie. Before, the way out waited 60 s on zombies (u26; `tests/heir_orphans.rs`).
     - **Text compared as text.** `--where 7` no longer names a unit `007`. Every awk
       comparison of a name, path or label forces a string compare (#525).
     - **A long list ends no run.** A list of hard-linked names past twenty is cut inside awk.
       Before, a `| head` under `pipefail` ended the run silently with exit 141 (#525).
     - **`--find` decodes `\xHH`,** so a name that is not UTF-8 is found by its printed form
       (#606 R-3).
     - **`--list` masks control bytes,** as the index programs do, and `--path` takes the
       masked form back (#606 R-4).
     - **The unit root keeps its mtime without TMPDIR.** Item 303's keeping of the root's
       mtime across the work directory's removal made its reference file in TMPDIR, so an
       unwritable TMPDIR lost the mtime and a writable one was written to (#561, item 271;
       found by the new gate leg `heir_restore_tmpdir_root_mtime`).
     - **A table path that could leave `--to` is refused** (#606 C-2): a leading `/`, a `..`
       component, a `/` from `\x2f`, or an escape the writer never makes. The unit is refused
       by name before any `rm`, `mkdir` or `ln`. Only a crafted tenant envelope could hold such
       a row; tapectl's own readers refuse the same four (item 310's companion fix).

     Every verdict, its order and its words are kept, as are item 267 and the rule that no tape
     device is open at a prompt.

## Amendment, 2026-11-26: the review's decisions before the tag

The review of 2026-11-26 (`docs/audits/2026-11-26-pragmatic-design-and-defect-review.md`) ended
in nine decisions for the CTO, RD-1 to RD-9. The CTO ruled each on 2026-11-26, by choosing among
stated options. Each item below gives the option chosen in the CTO's words.

313. **RESTORE.sh's pin moves once more before the tag** (RD-1: "Fix all before tag"), under
     item 243's on-tape authorization, for the findings of #611 and for nothing else:
     - the high: an unreadable File 0 is no longer a hard stop (DI-1);
     - the mediums: DI-3, DI-4, D-1 and S-1;
     - the lows: DI-9, S-5, D-3, D-4, D-5, D-6 and D-7.

     Three readings the fixes rest on, the coordinator's, for the CTO to overrule:
     - **DI-4 amends `volume-format-v3.md` §7.2, steps 3 and 4.** Where the tape's two ends
       disagree, an envelope is no longer called damaged on File 3's word alone: one that
       matches the seal's own copy of the map is given to `age`, which authenticates it. A
       number read from a plain-text file is held to plain digits before it is used.
       **The third form of DI-4 is dropped, by the CTO on 2026-11-27 ("Drop it.").** Letting
       the manifest decide where a slice's line of File 3 differs would make two sentences of
       File 1 false in that case, and File 1's pins do not move. Such a slice is left out and
       its files are listed, as before.
     - **DI-9 keeps the refusal.** A File 0 whose `magic` or `requires` names something this
       script does not know is still refused (§1.2 rule 1; the 2026-10-06 item 15). What
       changes is its words: they say what the seal marker states, where it differs, and they
       no longer send the heir to the script already in hand. DI-1 keeps the fence too: with
       File 0 unreadable, the seal's `requires` decides (§1.2 rule 2).
     - **D-1 is fixed in the script only.** tapectl's own check accepts a NUL in a path too,
       but hands the name whole to the system, which refuses it. Its refusal by name is 2.0.1's
       (item 314).
     - **DI-1 reaches further than `bootstrap`.** With an unreadable File 0 no longer a stop,
       what File 0 used to give must come from elsewhere, so the same fix covers: the seal
       marker's `layout_version` deciding when File 0 states none (§1.2 rule 2); the plan's
       file count taken from the front index, so a short seal is not called complete; a
       cartridge at the prompt judged by its front index and seal when its File 0 does not
       read, and never taken for the one already in the drive because both File 0s fail; and
       `--verify` on an unsealed tape going on past an unreadable File 0.

     With them, by the CTO's choice ("Include it"), the final per-file check is split across
     the machine's cores (C-4). The pin moves in a commit of its own, and the hash it moves to
     is added to this item when it is known.

     **The hash it moved to:** `60218f017920846641cab60119628e0d341427ce76f49c362e4bafae828b4552`
     (4,597 lines), in six commits that each change that one constant (`e3d94879`,
     `d901aed2`, `a93f85f1`, `4d5ec342`, `fe7924e8`, `56230241`): the fixes, a follow-up to
     D-4, and four rounds of fixes that followed independent reads.

     **What the independent reads added.** The go asks for an independent read of the fix's
     own diff. Each round of fixes got one, by an agent that had not written the lines it
     read. The first five each found something in the lines read, and those were fixed in a
     later pin move or recorded on #611; the outcome of the sixth, which read the last
     round's lines alone, is in the run record of the landing. Further readings of the coordinator's, for the CTO to
     overrule:
     - **Three defects older than the fixes are fixed with them.** The second read found
       them beside the lines it read. They are not on #611's first list. "Fix all before
       tag" is read to cover them: a tape's script cannot be patched once written.
       - A file-table row with an empty field among its first seven is refused, and its
         eighth field, when not empty, is held to the path rule whatever the row's kind.
         Before, the script's two readers split such a row differently, and a crafted
         envelope could have a file outside `--to` removed. `volume-format-v3.md` §1.6 now
         states that a writer writes no such row.
       - The final per-file check ends the run, naming the work directory, when the number
         of files it passed and listed as failing is not the number the table gives.
         Before, an awk that reports no write error (BusyBox) could lose rows of the
         check's lists in a full work directory, and a damaged file was then reported whole.
       - The cleanup ignores a second INT, HUP or TERM. Before, a second Ctrl-C left the
         work directory, with the decrypted envelopes, in `--to`, which File 1 says does
         not happen. The price: the cleanup's own waits end only by themselves or by KILL.
         The fourth read rated that price a medium fault and found no state in which a
         wait does not end. **Ruled:** told of it, the CTO kept the cleanup as it is
         (2026-11-27, "Flow with both recommendations").
     - **The final per-file check reads no list that it did not make in the same call.** The
       fourth read found that a unit could be judged by the lists the unit before it left in
       the work directory, where the open of its own failed (a work directory that stops
       taking writes during a run): with as many rows in the two units, a damaged file was
       reported whole. The candidate before this item had the narrow form of it (the output
       of `sha256sum` alone); the count's fix above had widened it to the lists of rows.
       **Ruled:** told of it, the CTO chose one more round of fix and read before the landing
       (the same answer). The check now removes every list of its own first, ends the run
       when one cannot be removed or made, and ends it where an awk ends on a list with a
       status from 1 to 128. A status above 128 is left to the signal's trap and to the
       counts of the next reading.
     - **A list cut inside its last row reaches no verdict, and three more lists are each
       unit's own.** The fifth read found, in the lines of the round before it, that an awk
       can end with a status above 128 where no signal was sent to the run (a file-size
       limit, 153; mawk's abort on a failed write, 134), and that such an awk was left to the
       count. A list cut inside its last row loses one newline and no row, so it passed the
       count: a damaged file was reported whole, or under a name that is not its own. The
       candidate before this item ended those runs under gawk and mawk, and had the fault
       already under BusyBox awk, which ends 0. The same read found the fault of the reading
       above, older than this item, in three lists outside the check: the paths in the
       slices left out, the numbers of those slices, and the paths a continued unit's
       damaged-file list names. Where the open of one failed, a sound unit was given the
       damaged paths of the unit before it, or a unit's own list lost paths.
       **Ruled** (2026-11-28, "Go with the recommendation"): one more round and one more
       read before the landing. The lines of the check's two lists are counted against the
       table's rows before any file is hashed, and again after the rows the fast pass did
       not pass are added. Each of the three lists is removed before it is written, and a
       failed open of one, or a tool that ends non-zero while it writes one, ends the run.
       BusyBox awk ends 0 after a failed write: the list of the paths in the slices left
       out is then this unit's own, and short. That is older than this item and stays, by
       the rule below. The smaller findings of that read stay recorded and unfixed. No
       count sees a row altered inside its line with no newline lost.
       **Ruled with it, a stopping rule:** a fault older than this item that needs the work
       directory to fail during a run is recorded for 2.0.1 and starts no further round
       before the tag. One is known under that rule and is not fixed: the lists through
       which a continued unit's damaged-file list is merged are of the same kind, and a
       failed open there can put the paths of the unit before on a unit's damaged-file
       list. It is recorded on #611 with the other lines of that shape.
     - **One fixture of the write path's tests is changed on this branch**, which item 314's
       letter does not name. `budget()`, in the tests of `src/volume/write.rs`, set a fill
       ceiling by a division, and the budget made from it came to the figure asked or to one
       byte under it, by the size of the volume's own files. File 2 is 50 blocks of 4 KiB
       where it was 49, and a test that holds the budget to the figure then failed in most
       runs. The fixture now sets the ceiling that gives the figure itself. No line of
       tapectl outside its tests changes.
     - **The split check deals its rows by size**, each to the piece that has the fewest
       bytes so far. As first written it cut the list into runs of equal row count; the
       file table is in path order, so one piece got nearly all the bytes of a tree whose
       large files are neighbours. Measured on the build host (16 cores, where the
       processor is the limit): 8 GiB with four 1 GiB files first, 63 s in one piece, 57 s in eight
       runs, 10 s in eight pieces by size. A destination limited by one disk is not
       measured, nor is home2; a one-against-many timing on home2 is owed before the tag.
       **Measured on home2 on 2026-11-29** (`docs/runs/2026-11-29-split-check-home2.md`): on
       103 GB of 22,004 files on a RAID 0 of three spinning disks, one piece took 798 s
       (129 MB/s) and eight took 390 s (264 MB/s), each with the right verdict. There the
       disks, not the processor, are the limit.
     - **The piece count comes from the machine alone** (`nproc`, else `getconf`, at most
       eight). The variable the first form read in its place is removed, by item 318: File
       2 gains no new input.
     - **File 0 and the front index are read no further than 16 MiB.** A File 0 longer
       than that is a damaged File 0, warned about and passed over (§1.2 rule 2), and never
       a hard stop. A longer front index is not consistent.
     - **A seal marker that keeps its parse rules and states another layout is refused
       whatever File 0 states** (§1.2 rule 1). The refusal before the seal is validated
       stays, for a damaged seal that states another layout where File 0 states none, or
       names an unknown feature.
     - **With File 0 giving no label, `--info` prints the front index's, else the seal's,
       and says which.** That label identifies no cartridge: the prompt's rule is unchanged.

     Left as found, by the same readings, each recorded on #611: wordings, branches no test
     can fail, and a fault of bash 5.2 itself (a signal that lands inside a command
     substitution can end the run with status 2; the cleanup still runs whole).

     **The go** ("Build, prove, land"): the coordinator builds the branch and proves it, lands
     it on `master`, runs the whole chain on the new commit and writes its record. The proof is
     a failing test first for each fix, the u26 container as uid 1000, the gate's heir legs, a
     pull request's CI and an independent read of the fix's own diff. The tag stays Stage 7's
     first step, the CTO's and the operator's.

314. **The branch of item 313 holds RESTORE.sh, its tests and its pin, and nothing else of
     tapectl** ("All in 2.0.1"). Every change this amendment makes to tapectl itself is built
     in 2.0.1:
     - the seven mediums of the review (RD-2: A-1, A-2 with LC-1, A-3, S-2, DI-2, DI-5, DI-8).
       The coordinator had recommended three of them before the tag; the CTO chose all in 2.0.1;
     - items 315, 316 and 320, and the second half of item 317.

315. **Item 310's count leaves out released versions** (RD-3: "Yes, in 2.0.1"). This amends item
     310: Tier 3 holds whenever no version *that is still in service* has a copy on a tape that
     counts. A copy of a `reclaimable` or `purged` version is not a copy for this refusal, as it
     is not for any other floor.

316. **The erase says what it would cost, and a retirement can be taken back** (RD-4; all three
     chosen). These amend the 2026-10-12 item 51 and item 216:
     - `cartridge erase` of a given-up volume shows, before the typed label, each version on
       the tape that has no other copy now;
     - where the catalog does not hold a sealed tape's volume, the text says so in those words
       and names `catalog rebuild --from-volume`, as does `db import`'s closing line;
     - a new command returns a `volume retire`d volume to service while its cartridge is not
       yet erased.

317. **The heir's script is made repairable** (RD-5: "Test now, kit in 2.0.1").
     - Now, first on the branch of item 313: a test that the tree's RESTORE.sh restores the
       recorded tape, whose own script is an older one. From then on every RESTORE.sh must read
       every older Layout 3 tape, which is what File 1 already tells the heir.
     - In 2.0.1: the Heir Kit carries the current RESTORE.sh beside tapectl. This amends
       ADR-0009's list of the kit's contents.

318. **A rule on what may enter File 2** (RD-6: "Rule now, keep read-ahead"). From the commit
     item 313's pin moves to:
     - RESTORE.sh gains no new mode;
     - a new capability for the heir goes into File 1's text, the envelope, or the kit's tapectl.

     The read-ahead of item 309 stays.

     Coordinator's reading, for the CTO to overrule: "no new mode" covers a new option too; a
     fix may add lines; and a fix that adds a mechanism (a background job, a new external
     tool) is asked of the CTO as its own item, as item 313's split check was.

319. **A feature freeze from the tag** (RD-7: "Freeze at the tag"). After `v2.0.0`, no new
     capability is built without a ruling that names the unit, the collection or the decision
     that needs it. Three kinds of work stay open: defects, security, and the heir's path.
     Work that makes an existing capability faster (#601) is not a new capability. The order
     after the tag: 2.0.1 (item 314), then the destructive commands moved into one library
     module with one shape (the review's R3), then gathering records on ADR-0014's pattern
     (R4).

320. **`tapectl setup --yes` mints no escrow identity without being told to** (RD-9: "Require a
     flag"). This amends item 188: unattended, `setup` refuses to mint the permanent escrow
     identity unless a flag asks for it, as `first-run.sh --auto` does without `--mint-escrow`.
     In 2.0.1.

321. **Item 289 stands for 2.0.0** (RD-8: "Keep for 2.0.0"). The queue is filled to the early
     warning, and a unit lies across the end of a full tape. The review named what that asks
     of the heir; nothing changes.

## Amendment, 2026-11-30: the tag

After the coordinator reported that only the CTO's two steps were left (the restart of
`tapectl-drive-poll.timer` on home2, and the tag `v2.0.0`), the CTO wrote: "Do those two things
for me".

322. **`v2.0.0` is tagged** (Stage 7 step 1, item 268's order), on `master` `07b0b240`, an
     annotated tag pushed once (#546). The whole chain ran on `2cfe266b` (item 313's landing),
     and the commits after it to the tag change documentation only. CI's Release workflow built
     the static binary from the tag (run 46435366805): `tapectl-2.0.0-x86_64-linux-musl`, sha256
     `a1eeddd915aa950208e5b736f3c2c4bd9415d87a3e97e78a53b92fab12ef5975`, which reports
     `tapectl 2.0.0 (v2.0.0, 2026-11-30)`. The feature freeze of item 319 holds from here.

     Coordinator's reading, for the CTO to overrule: the words covered the tag, made by the
     coordinator on the commit whose release notes (the GitHub release's text) carry the
     Testing section. The timer is a system unit on home2, and starting it asks for a password
     the coordinator does not have there, so the CTO started it (active from 2026-11-30
     13:49Z).

## Amendment, 2026-11-30 (later): 2.0.1 starts

After the tag, the CTO wrote: "Continue with next work".

323. **2.0.1 is built** (#613), the first work after the tag by item 319's order. The
     coordinator's reading of the scope, for the CTO to overrule:
     - **What it holds:** item 314's seven mediums (A-1, A-2 with LC-1, A-3, S-2, DI-2, DI-5,
       DI-8), items 315, 316 and 320, item 317's second half, and the proof items of #613
       (P-1, D-1's Rust side, P-9). The review's lows (§5 and §7) are triaged when it starts,
       each verified in the code; S-6 among them: the dependency audit becomes blocking, with
       RUSTSEC-2026-0620 ignored for its stated reason (curve25519-dalek 4.1.3 compiles its
       AVX-512 backend only under `cfg(nightly)`, and tapectl builds on stable) until `age`
       moves to curve25519-dalek 5.
     - **DI-2, DI-5 and DI-8 need no new ruling.** `volume-format-v3.md` settles them: a
       damaged File 0 is warned about, not refused, and the seal's own `layout_version` and
       `requires` decide (§1.2 rule 2); verify hashes File 3 against the seal before it parses
       it, and a mismatch is a quarantine (§6 steps 2 and 3).
     - **A-2 with LC-1 is fixed in place.** The floor is read again inside the transaction
       that commits the change. Moving the destructive commands into one module is R3, after
       2.0.1 (item 319).
     - **It changes no byte on tape, so RESTORE.sh is not in it.** The fixes left for it
       (heir2-C2's wait for a loading cartridge; `merge_damaged_list` and the other faults
       #611 left as found) change File 2, so by item 201 they are a minor release, not a patch.
       They are asked of the CTO.
     - **How it lands:** on an integration branch, `r201`, cut from `master` after the tag,
       by PR after the whole chain, `scripts/upgrade-mhvtl.sh` from `v2.0.0` included (#604).
       The version moves to 2.0.1 last.

## Amendment, 2026-11-30 (later still): RESTORE.sh before the production run

The coordinator asked when the RESTORE.sh fixes still owed should be built: heir2-C2's wait for
a cartridge that is still loading (`docs/runs/2026-11-29-heir2-c2-load.md`), and the older
faults #611 left as found. A change to RESTORE.sh changes File 2, so by item 201 it is a minor
release. The options were a 2.1.0 after 2.0.1 with the operator going ahead on `v2.0.0`
(recommended), holding the operator, or leaving them as recorded. The CTO chose "Hold the
operator": build 2.1.0 with the fixes first, so the production cartridges carry the fixed
script; the fresh start and the drill wait until it is tagged.

324. **The production run waits for 2.1.0, which carries RESTORE.sh's fixes.** This amends
     item 323 and the order of Stage 7: `v2.0.0` stays tagged and released, and the fresh
     start, the cartridges and the drill (Stage 7 steps 2 to 4, #548) are done with 2.1.0.
     Item 243's on-tape authorization is still open (it ends when the drill passes, item 268),
     so File 2's pin moves under it, each move in a commit of its own. The coordinator's
     reading, for the CTO to overrule:
     - **One release, 2.1.0.** Item 323's 2.0.1 work and the RESTORE.sh fixes are built on the
       one branch (`r201`) and released together as 2.1.0. A 2.0.1 that no production host
       installs would be no release under item 201's rule, and the operator installs one
       build.
     - **The RESTORE.sh fixes:** the wait for a loading cartridge (a `setblk` that answers "No
       medium found" is retried, bounded, after a `rewind`, at the start of a run and at the
       prompt), and the older faults #611 lists under "Older faults that need the work
       directory to fail during a run" (`merge_damaged_list`'s three lists; `continue_unit`'s
       `failed.paths` under `--no-file-check`; `read_repair_list`'s `want.paths`; the appends
       inside `feed_from` and `feed_members`; an awk that ends 0 after a failed write). The
       wordings and the other lows #611 lists stay recorded and unfixed, as item 313's rulings
       left them. Item 318 holds: no new mode, no new mechanism.
     - **The proof** is item 313's: a failing test per fix, the u26 container as uid 1000, an
       independent read of each round of the script's diff, the whole chain, PR CI.

## Amendment, 2026-12-01: 2.1.0's second RESTORE.sh round, a new command's name, and readings

An independent read of the first round of item 324's RESTORE.sh fixes (`1e33267c..43b5f90a`)
found nothing Medium or worse in the changed lines, three lows in them, and one older Medium:
under BusyBox awk a refused write of `list.kept` in `merge_damaged_list` ends 0, so a `--path`
restore removes the destination's damaged-file list while a listed file is still missing and
says RESTORE COMPLETE. Three lines have the same shape (`other.rows` and `passes.paths` in
`continue_unit`, `wanted.rows` in `resolve_paths`). The options were one more round for the
whole class (recommended), one for that line only, the lows only, or landing as it was. The
CTO chose "One round, whole class". Item 316's new command needed a name; the CTO chose
`volume unretire`.

325. **RESTORE.sh gets one more round in 2.1.0, for the whole class.** This amends item 324.
     - **What it holds:** the guard on the second pass of the count of the paths left out
       (L1), the comment above `members_in_slices` made true (L3), and a lost write that an
       awk ending 0 hides, closed by a line count against a figure that is known (the same
       selection run again through a pipe), at `list.kept` (M1) and, wherever a figure is
       known, at `other.rows`, `passes.paths` and `wanted.rows`. Where no figure is known,
       nothing is added (item 318: no new mechanism).
     - **Not in it:** an empty drive's three `mt` calls where it made one (L2), recorded.
     - File 2's pin moves once more, last, in a commit of its own, under item 243's
       authorization.
     - **The proof** is item 324's, the independent read covering the new lines only. After
       it the stopping rule of item 313 holds again: an older fault that needs the work
       directory to fail during a run is recorded for a later release and starts no round.

326. **The command that returns a retired volume to service is `volume unretire`** (item
     316's third bullet). It is the inverse of `volume retire`, refused once the volume's
     cartridge is erased or marked erased, and it takes the retire family's lock.

     The coordinator's readings in building 2.1.0, for the CTO to overrule:
     - **`volume verify` records only against a tape the contact identified** (DI-5 with
       issue #164). A session row, and so a failed verification or a quarantine, is made
       only when File 0 parsed and its uuid matched the catalog's volume, the drive's chip
       serial matched the bound cartridge's, or the seal read and its `volume` names the
       label typed. Where the catalog's row has no uuid, a File 0 that parsed and names the
       label typed counts too, a label alone, the strength of the seal's. Otherwise the
       verify ends in an error that records nothing, exit 3. On `v2.0.0` a tape whose File 0
       gave a read error already recorded a failed session against the volume typed; DI-2's
       fix would have turned that into a quarantine of it. Both are closed.
     - **A File 3 that does not read is a failed verification, not a quarantine.** §6 step 2
       quarantines when File 3 and the seal disagree; an unreadable file proves no medium bad.
     - **`cartridge erase` of a tape whose File 0 is damaged refuses a volume the catalog
       still holds, found by the label its seal names,** as the intact path refuses it by
       uuid. A given-up volume found only by that label is noted and not recorded as erased.
     - **A floor read again at the commit (A-2 with LC-1)** that no longer holds refuses the
       change and changes nothing; for `volume rewrite`, the new copy stays written and the
       source is neither retired nor erased.
     - **`db import` takes and holds the locks a session holds** (the staging admission lock,
       every drive lock, every volume and stage-set lock the catalog names) across the
       replace, and refuses while any is held. No other command gains a lock.

## Amendment, 2026-12-01 (later): RESTORE.sh's last 2.1.0 round, and readings

An independent read of item 325's round (`43b5f90a..5f757cd7`) found nothing Medium or worse
in its lines. It did find three lows, and an older Medium of the same class: lists written by
an awk ending 0 after a lost write that the round had not reached, and the read-back of a
held list's count unguarded. The options were a last round that sweeps the whole class
(recommended), one round for the named lines only, the lows only, or landing as it was. The
CTO chose "Last round, swept".

327. **RESTORE.sh's last 2.1.0 round sweeps the whole class.** This amends item 325.
     - **The class:** every work-directory list written by a tool that can end 0 after a
       lost write (BusyBox awk and, measured in this round, BusyBox grep), that a later step
       reads to decide what is fed, checked, kept on the damaged-file list, or said.
     - **What it holds:** every such list whose figure is known is held to a count by item
       325's `write_held`, and the read-back of each count ends the run when it fails.
       Fourteen lists were held, among them the front index's and the seal's maps, the units
       of the envelopes, the holders, the slices on a cartridge, and the lists of a
       continuation and of a damaged-file list. The index modes' outputs (`--where`,
       `--find`), which only say where things are and have no figure, are recorded. So are
       `tr` and `sed` whose status is ignored (front_index.stripped, index.toml, seal.toml)
       and the probe's `vars`.
     - File 2's pin moved last, in a commit of its own (`e39b03ec…`, 208,483 bytes, still
       51 blocks of 4 KiB), under item 243's authorization.
     - **Its read** (`5f757cd7..15a862ea`) found one Medium in the lines: the new
       `|| return` in `units_rows` was caught by no test. Its remedy is a test alone, with no
       change to the script. Three lows are recorded:
       - the read-back of the named paths' counts sees only its last list;
       - a lost map inside the cartridge probe refuses the cartridge with a NOTE and asks
         again;
       - BusyBox sed, tee and sha256sum also end 0 after a lost write. No list escapes the
         sweep through them.

       Older faults that need the work directory to fail are recorded: `stream.sha` under
       BusyBox sha256sum, the raw appends of `outdrive.slices` and `outstart.slices`, and the
       `slices.want` loop. Sound runs are unchanged: 78 of 78 whole restores, 90 of 90 runs
       of the other modes, and 76 signal runs.
     - **The stopping rule of item 313 is now absolute for 2.1.0.** An older fault that
       needs the work directory to fail during a run is recorded for a later release, and
       starts no round.

     The coordinator's further readings in building 2.1.0, for the CTO to overrule:
     - **`volume unretire`** (item 326):
       - It returns only a volume `volume retire` retired: action `retired`, no details. A
         volume given up by `cartridge retire`, `volume rewrite` or compaction's finish, or
         with no recorded retirement (a rebuilt catalog), is refused by name.
       - The volume's status goes back to the one its retirement recorded, and a cartridge
         the retirement freed goes back to `in_use`, in one transaction with an audit row for
         each.
       - It is refused for a cartridge that is `available` (it was erased) or
         `retired_permanent`, and when an erase was recorded after the retirement. An erase
         the catalog never recorded leaves the volume returnable.
     - **`cartridge erase`'s cost** (item 316's first bullet) lists each version on the tape
       that has no other copy that counts now, by item 315's meaning: a copy of a
       `reclaimable` or `purged` version does not count. A given-up volume found only by its
       seal's label gets no cost lines.
     - **`tenant delete`** (LC-3, item 323) refuses while the tenant has any unit `audit`
       judges: active, tape-only or missing. A missing unit may still have copies its keys
       open. The way out is `tenant reassign`.
     - **`key import`** of a tenant's key (S-4) parses it with the parser the encrypt path
       uses, and refuses by name what it cannot use.
     - **A seal whose file list states a negative or overflowing value is no valid seal**
       (DI-11), as a seal that breaks §5's other rules already is. A write's contact check
       treats it as absent, as it treats those.
     - **`catalog rebuild` finds the seal by File 3's plan when File 0's pointer differs**
       (DI-7), in both directions: a lowered pointer no longer records a sealed tape
       unsealed, and a raised one no longer records a full tape short.
     - **`db import` (A-3) still leaves these open**, recorded and not closed by a new
       mechanism:
       - a process that opened the catalog before the import;
       - `stage create`'s admission, which waits rather than refuses;
       - a contact that goes ahead without the drive lock after 60 s;
       - writers that take no lock (`snapshot create`, `unit init`, `collection sync`);
       - a drive whose lockfile does not exist yet;
       - a dry run, which takes no lock.

       A `drive poll` holding a drive lock for seconds can refuse an import, and running it
       again works.

## Amendment, 2026-12-01 (last): `v2.1.0` is tagged

After the coordinator reported 2.1.0 ready, with the merge and the tag left as the CTO's, the
CTO wrote: "Merge and tag".

328. **`v2.1.0` is tagged** on `master` `6f0a9851`, an annotated tag pushed once. PR #615
     (`r201`) landed on `master` by fast-forward, as #607 did for 2.0.0. The whole chain ran on
     `1fb5ee89`, the version bump (`docs/runs/2026-12-01-2.1.0-chain-1fb5ee89.md`; the gate
     GREEN 85/85 on its second run), and the commits after it to the tag change documentation
     only. CI on `master` at the tag passed (run 46762240088), and CI's Release workflow built
     the static binary from the tag (run 46762255840): `tapectl-2.1.0-x86_64-linux-musl`,
     sha256 `cc61ca10b84e57be02712db461f14f073411c9e0dfe230efc0b4b20099d2d537`, static-pie,
     which reports `tapectl 2.1.0 (v2.1.0, 2026-12-01)`. Item 324's hold ends: the production
     run (Stage 7 steps 2 to 4, `docs/handoff.md`) is done with `v2.1.0`. Item 243's on-tape
     authorization stays open until the drill passes (item 268).

## Amendment, 2026-12-02: the work after 2.1.0

With `v2.1.0` tagged and the production run the operator's, the CTO started the coordinator's
queue again (`/autopilot`, no further words). Item 319 orders the work after the tag: 2.0.1
(delivered in 2.1.0, #613 closed), then R3, then R4.

329. **R3 starts, with two proof items beside it.** The coordinator's reading, for the CTO to
     overrule:
     - **R3** (the review's §8): the retire family, `unit mark-tape-only`, `snapshot delete`
       and `db import` move into one library module with one shape (read the facts, decide
       the tier, apply in one transaction whose change restates the facts it relied on). It
       is built on an integration branch, `r3`, cut from `master` at `v2.1.0`, so `master`
       stays the base a fix found by the drill (#548) is built on. Its merge is the CTO's,
       as #615's was.
     - **R3 changes behaviour in no commit that moves code.** Each command's refusals, tier,
       prompt facts, audit rows and `--json` are pinned by test on `master` before it moves.
       Where the new shape would refuse a case the command allows today, or change an
       operator's text, an exit code, a `--json` key or a spelling, that change is a commit
       of its own and is asked of the CTO before it lands. No byte on tape moves.
     - **The moves are serial**, one command family at a time: every command R3 names is in
       `src/cli/operations.rs`, so no two workers can hold them at once.
     - **#604** (`scripts/upgrade-mhvtl.sh`'s legs for #543: the rollback across a wrapper
       change, and criteria 1, 2 and 4 as behaviour) is owed since 2.0.1's chain and is
       built first, on `master`, as `scripts/` work proven by the whole chain. `v2.0.0` and
       `v2.1.0` differ in no wrapper's spelling, so the rollback leg makes the change in its
       candidate clone.
     - **#616** (the review's proof lows P-2 to P-8, which 2.1.0 did not triage) rides
       beside R3 where its files are disjoint from the move in progress.
     - **R4**, the gathering records, comes after R3, as item 319 orders.
     - **vm-desk1's heavy work waits on the broker** while the operator's home2 run is live.

## Amendment, 2026-12-03: #604's last criterion, and R3's reading

The coordinator asked three things (AskUserQuestion). The CTO chose each as listed.

330. **#543 3b is recorded uncovered** ("Record uncovered"). A rollback that puts the previous
     release's wrappers back cannot be shown under the upgrade harness's throwaway `--home`,
     where step 14 only plans, and `v2.1.0`'s installer has no seam to install wrappers
     anywhere but `/usr/local`. Step 13's printed instruction (run the old checkout's step 14)
     stays held by text pins. #604 closes when its phases A (criteria 1 and 2) and S
     (criterion 4) are green and landed.
     - **Item 329's reading of R3 stands** ("Stands"): an integration branch `r3` cut at
       `v2.1.0`, serial moves, each command's behaviour pinned before it moves, a behaviour
       change asked of the CTO in a commit of its own, the merge the CTO's.
     - **The real drive on vm-desk1.** Since the 2026-12-02 reboot (Ubuntu 26.04, kernel 7.0)
       the HP LTO-6 (`scsi-HUJ808A5L4`) is attached to vm-desk1 as `/dev/nst0`. The CTO said
       it is not in use and #604's chain may run on the mhvtl drives ("Not in use: go
       ahead"). Nothing of the coordinator's opens it.

## Amendment, 2026-12-03 (later): R3's two changes of behaviour

The coordinator's survey for R3 (#618) found two races of A-2's class outside what item 323
closed, each reasoned and not reproduced. The CTO chose as recommended.

331. **R3 carries two changes of behaviour, each in a commit of its own on `r3`.**
     - **`unit mark-tape-only` reads its Tier 3 again at the commit** ("Read Tier 3 again"):
       inside an IMMEDIATE transaction, the fact that a copy of a version in service exists is
       read again, and the command refuses with the retire family's wording (item 323), exit 2,
       if it no longer holds. Its Tier-2 facts stay read once, as item 323 left the retire
       family's.
     - **Every R3 write restates the status it read** ("Restate every write"): the retires,
       the unretires, `cartridge mark-erased` and `record_cartridge_erased`, compaction's
       finish, `mark-tape-only`, `snapshot mark-reclaimable` and `snapshot purge` write
       `… WHERE id = ? AND status = <the status read>`, and refuse when no row changed: the row
       changed since the question was answered, nothing was changed, exit 2.
     - The coordinator's reading, for the CTO to overrule: `cartridge erase`'s record step,
       which follows a physical erase that cannot be undone, restates too, and a mismatch
       there is a warning that the catalog was not updated (as a failed record is today),
       never a reversal of the erase.
     - **Corrections to item 329's reading (facts):** not every R3 command is in
       `src/cli/operations.rs` (compaction's finish is in `src/volume/write.rs`, the rewrite's
       retirement in `src/volume/rewrite.rs`, the erase's record step in `src/volume/erase.rs`),
       and `volume::*` calls up into `cli::operations` for the shared helpers; moving those
       helpers down is R3's first step.

## Amendment, 2026-12-04: Ubuntu 26.04's sg_logs, and p604 lands on a red gate

The first chain on vm-desk1 since its Ubuntu 26.04 upgrade
(`docs/runs/2026-12-04-p604-chain-c4ac68b9.md`) found the gate red on six health legs. The
cause is sg3-utils 1.48's `sg_logs --raw`, which no longer writes the page the drive returned
(#619). The CTO chose as recommended.

332. **Log pages are read with `sg_raw`, and p604 lands on this run.**
     - **The read** ("Read with sg_raw"): each page is one `sg_raw` LOG SENSE, the CDB
       `sg_logs` itself sends (`4d 00 <0x40|page> 00 00 00 00 ff fc 00`). That returns the
       drive's bytes under sg3-utils 1.46 and 1.48 alike. `sg_logs` keeps the offline decode
       (`--in=FILE`), which 1.48 still does whole. The argv each journal row keeps changes
       with it.
     - **Independent of the tool:** a response whose own page code is not the page asked for
       is not a reading. It is kept as raw bytes with an error, like a truncated page.
     - It cannot be proven on home2's HP from vm-desk1; the next real-drive contact proves it.
     - **It amends item 185**, which called READ POSITION "the one raw command tapectl sends":
       `sg_raw` now sends two CDBs, READ POSITION and LOG SENSE (4Dh, never LOG SELECT, 4Ch).
       `docs/design/threat-model.md` §2 lists both, and `tests/sg_boundary.rs` pins both argvs.
     - **p604 lands** ("Land now"): its own legs are all green and it touches nothing on the
       log-page path. The six red legs are recorded as #619's. #619 comes ahead of R3 (#618),
       because the gate stays red on vm-desk1 for every landing until it is fixed.

## Amendment, 2026-12-04 (later): everything before home2, in 2.1.1

The CTO detached the real drive from vm-desk1 for home2 and asked that the work be finished
before home2 runs. Asked what goes into the release home2 will run, the CTO chose every item
offered.

333. **2.1.1 carries the whole queue, and home2's run waits for it.**
     - **In 2.1.1:** #619 (log pages read with `sg_raw`, item 332); R3 (#618) with item 331's
       two changes of behaviour; #616 (the review's proof lows P-2 to P-8, triaged, each fix
       built); R5 (the candidate frozen before its chain, one run record for the tagged
       commit) and R6 (one source-scan test for `volumes.status` predicates outside
       `policy/coverage.rs`); #603 (the tape lock out of `/tmp`); R4 (the gathering records);
       and #601 (staging slices in parallel).
     - **#601 lifts item 319's feature freeze for that one item.** The coordinator's reading,
       for the CTO to overrule: parallel staging writes byte for byte what serial staging
       writes (the same cut, the same slices, the same file table and id map), proven by
       test; a change to any generated byte is a CTO question first, and would move the
       version to 2.2.0 by item 201.
     - **The order** (coordinator's): #619 lands first; R3 runs serially on `r3` as items
       329 and 331 rule; #603, #601 and R4 run beside it where their files are disjoint;
       R6 follows R3 (its sites are R3's files); #616 is triaged first and its fixes are
       placed by file. One whole chain on the frozen candidate (R5), then the tag, then home2.
     - The heir path, the drill (#548) and the CTO's merge of `r3` are unchanged.

## Amendment, 2026-12-04 (evening): four questions the 2.1.1 work raised

R6 (the coverage scan), the #601 measurement and ADR-0019's gathering each raised a question.
The CTO chose as recommended on three of them and against the recommendation on the fourth (#601's
second step).

334. **The kit keeps its quarantined tapes, `cartridge retire` always asks, and #601's second
     step is in 2.1.1.**
     - **The Heir Kit lists a quarantined sealed volume** ("Keep listing it"). Its sheet's
       count, its media generations and "WHERE THE TAPES ARE" keep a sealed volume whatever its
       observed condition. The heir has no catalog, and a quarantined tape may still read in
       part (item 80). `policy::coverage::kit_sealed_volume` holds this, and
       `the_escrow_kit_counts_a_quarantined_sealed_volume` pins it. `audit`'s kit check counts
       copies with `eligible`; the two answer different questions and stay different.
     - **`cartridge retire` asks for consent every time** ("Code: always ask"). This amends
       ADR-0011's sentence "When nothing loses coverage there is nothing to consent to and it
       asks for nothing": the command is Tier 2 whether or not a unit loses coverage. Nothing
       in the code changes.
     - **#601's second step is built in 2.1.1** ("In 2.1.1"). Staging measured 47 to 55 MiB/s
       on master and 104 to 106 MiB/s with #601's pipeline (`perf_large_single_file`, 2 GiB,
       release, vm-desk1, the same CPU class as home2). The reading thread still hashes every
       member; that hash moves to a thread of its own, aiming at the tape's 153 MiB/s. The
       byte rule of item 333 holds for it, and the checks, their texts and their order do not
       change.
     - **Landing** ("Let me fast-forward"): the coordinator fast-forwards `master` to a branch
       once its pull request's CI is green, as before; the CTO adds the permission for it.
     - **Corrections to readings (facts, from ADR-0019's gathering):**
       - `db import` is not in `src/destructive/`, though item 329 named it among R3's moves.
         It replaces the catalog file with SQLite's backup and a rename, with no rows and no
         transaction, so the plan → apply shape does not fit it (#618).
       - Item 326's reading of `volume rewrite` said that when the floor refuses at the commit,
         "the new copy stays written". In the code, that re-read comes before the erase and
         before any new copy is written. The refusal puts staging back and abandons the
         rewrite, so no new copy exists (`src/volume/rewrite.rs`).
       - ADR-0011 gives the edge `pending_erase` → `in_use` to `volume init` alone.
         `volume unretire` writes it too (item 327's reading), and this amends ADR-0011's
         lifecycle to say so.
       - The last-copy floor's refusal told the operator that an unreadable block quarantines.
         The 2026-09-17 correction (#239) says it does not, and the text is corrected on `r3`.

335. **2.1.1's statement cost is fixed in it, 2.1.1 is merged, and #627 waits.** (2026-12-07.)
     - **Stage create's catalog statements are fixed in 2.1.1** ("Fix it in 2.1.1"). The
       chain's perf leg on the first candidate, `4ecf2275` (#616 P-7), found that stage
       create made two statements per file. That was 200,145 at 100,101 files, against
       `perf_a_100k_file_unit_scales_linearly`'s N+50. Finalize recorded each file's sha256
       baseline with one UPDATE per hashed member, beside the file table's own insert per
       member. This has been so since 2026-11-18, so `v2.0.0` and `v2.1.0` carry it.
       - **The fix** (`c32ac908`) is one set-based UPDATE from the file table, in the same
         transaction, after the table is written.
       - **What it keeps:**
         - a baseline already recorded is never overwritten;
         - a path the stream holds twice takes its first hashed row;
         - its plan is pinned to index searches, with and without `ANALYZE`.
       - **The proof of equivalence** (`48a4f181`) is a test committed first, against the
         old loop. Every `file_versions.sha256` after a real staging comes out the same.
       - **The pin did not move.** 2.1.1 makes 100,144 statements at 100,101 files.
     - **The same leg's other failure was the test's own arithmetic.** It counted tar's disk
       reads twice: `/proc/self/io` already includes reaped children. `d1937ed2` corrects it,
       a test change only.
     - **2.1.1 is merged** ("Merge"). The whole chain is GREEN on `24270c99`
       (`docs/runs/2026-12-07-2.1.1-chain-24270c99.md`). PR #628 carries it, with
       documentation after it, and its CI passed. The coordinator fast-forwarded `master` to
       `e0a55bc0` (item 334's landing). This is the CTO's merge of R3 that item 333 asked
       for.
     - **Before the tag, the records are brought to 2.1.1.** The CTO accepted ("Yes") the
       coordinator's list: this item, `docs/coordinator-handoff.md`'s "Where things stand",
       and `docs/handoff.md` (already brought to 2.1.1 on `rel211`). The tag stays the
       CTO's call (`docs/handoff.md` step 1).
     - **#627 is not in 2.1.1.** With bash 5.3, a signal that lands between RESTORE.sh's
       cartridge prompt and its `read` is taken only at the next input. It hung 13 of 3,000
       runs of a minimal script. A fix changes RESTORE.sh's bytes: by item 201 that is a
       minor version and a pin move, both the CTO's. It stays open, low.
     - **serde_json is bumped into 2.1.1, and the chain runs again** ("Bump, re-run chain").
       After the merge, master's CI failed its blocking dependency audit: RUSTSEC-2026-0649
       and RUSTSEC-2026-0650 were published on 2026-12-06. `076f3549` moves serde_json from
       1.0.149 to 1.0.157 (`Cargo.lock` only). The whole chain on it is GREEN
       (`docs/runs/2026-12-07-2.1.1-chain-076f3549.md`), and that is the commit 2.1.1's notes
       name. Item 336 then ruled that 2.1.1 is tagged and never installed.

336. **Everything tapectl writes is post-quantum, in 2.2.0.** (2026-12-07.) The CTO: "I am
     now requiring post-quantum end to end. Resolve this." The CTO then ruled the four
     questions that followed ("2.2.0, Layout 3 + fence", "Land and tag, never install",
     "Kit carries static age", "Yes, ride along"). This item **replaces 2026-10-06 item 8**
     ("Encryption is X25519-only"). That item named its own trigger: age adding a
     post-quantum recipient type in a stable release. Go age 1.3.0 did, and the Rust `age`
     crate 0.13.0 (2026-12-01) ships the same type as `age::pq`.
     - **The recipient** is age's `mlkem768x25519`. It is the C2SP age spec's hybrid
       recipient: HPKE with the MLKEM768-X25519 KEM (X-Wing) wraps the file key, and
       Go age ≥ 1.3 reads it. Every slice, tenant envelope, operator envelope and the
       kit's `catalog.db.age` is encrypted to such recipients only. The payload stays age's
       ChaCha20-Poly1305 STREAM, and the scrypt path is already post-quantum.
       - **Every key is post-quantum:** tenant, operator and escrow. age refuses to mix
         post-quantum and X25519 recipients in one file, so tapectl refuses an X25519
         recipient for any write, by name.
     - **Reading X25519 stays, for one reason:** `tests/fixtures/recorded-2.0.0` must keep
       reading (the never-re-record rule). No production tape exists in X25519 (items 235
       to 238). L6-0001, L6-0002 and home2's catalog are test articles.
     - **The escrow is minted again, as post-quantum.** This amends ADR-0005, which says
       the escrow is never replaced. ADR-0005's own remedy, "swap in a fresh escrow
       recipient", applies, and it orphans nothing, because no production tape was
       written to the X25519 escrow. home2's X25519 escrow paper (item 39, kept by
       `contrib/hosts/home2.profile`) is retired. The operator writes a new paper at the
       fresh start and seals it in two failure domains.
     - **2.2.0, Layout 3, fenced.** A post-quantum tape lists an entry in File 0's
       `requires`, so 2.0 and 2.1 tapectl and their RESTORE.sh refuse it by name instead
       of reporting a wrong key. Layout 3 kept that key for exactly this (`volume-format-v3.md`
       §1.2). By item 201 this is a minor version.
       - **The pins this authorizes:** File 1 (both drive generations), RECOVERY.md where
         it names keys, and RESTORE.sh's sha256. Each moves in a commit of its own.
     - **The heir's age.** Stock Ubuntu 26.04 and Debian trixie ship age 1.2.1, which cannot
       read the post-quantum stanza. Item 273 applies: the design is not lowered to an
       old tool.
       - The Heir Kit carries pinned upstream static `age` and `age-keygen` (≥ 1.3), with
         their sha256 in the kit.
       - RESTORE.sh checks `age --version` and names an age too old to read the tape.
       - File 1 drops its promise that any age from 1.0.0-rc.1 opens the files, and says
         where to get ≥ 1.3.
     - **#627 rides along.** Its fix is in 2.2.0, with its failing test first, inside
       RESTORE.sh's pin move.
     - **2.1.1** finishes its serde_json chain, lands, and is tagged as a tested release
       that no host installs, like `v2.0.0`. home2's first install is 2.2.0.
     - **The crates and the proof.**
       - `age` moves from 0.11 to 0.13. Its post-quantum KEM comes through `hpke` 0.15
         (`XWingRejectNonContrib`), `x-wing` and `ml-kem`. None of these has had an
         independent audit. The hybrid keeps X25519's classical strength as its floor,
         provided the combiner is right.
       - **Proof of the combiner:** C2SP's CCTV `hybrid_*` vectors run through tapectl's
         own decrypt path, and the real Go age ≥ 1.3 decrypts tapectl's slices and
         envelopes in the gate and in the Ubuntu 26.04 container.
       - **A new recorded tape,** written by 2.2.0 beside `recorded-2.0.0`, holds the
         post-quantum format for every later build.

337. **2.2.0 starts afresh; it does not carry a 2.x home forward.** (2026-12-07.) A 2.0 or 2.1
     home holds X25519 tenant, operator and escrow keys. `key rotate` replaces a tenant's,
     but no command replaces the escrow (ADR-0005, #139), and age refuses to mix
     post-quantum and X25519 recipients in one file. So such a home cannot write under
     item 336 unless an escrow replacement is built. The CTO ruled "Fresh start only":
     - 2.2.0 opens an X25519 home and reads it, and refuses every write by name, pointing
       at the fresh start. `first-run.sh --upgrade` from a 2.0 or 2.1 home refuses the
       same way, before it changes anything.
     - No migration command is built: no production 2.x home exists. home2's first install
       is 2.2.0, a fresh start with a post-quantum escrow (item 336).
     - `scripts/upgrade-mhvtl.sh` is not part of 2.2.0's chain, as for 2.0.0 (item 244). It
       returns from 2.2.1, upgrading from `v2.2.0`.

338. **2.2.0's chain is green, the fence's pins were inside item 336, and 2.2.0 is merged and
     tagged.** (2026-12-08.)
     - **The chain.** It ran whole on `be6ebfd4`, and every leg but one passed
       (`docs/runs/2026-12-08-2.2.0-chain-be6ebfd4.md`). The red leg was fr414's rehearsal,
       a fault in `scripts/first-run.sh`.
       - **The fault.** Step 12 put the floor tar's directory first on PATH. With
         `/usr/bin/tar` that brought Ubuntu's age 1.2.1 ahead of the 1.3.2 step 2 checked,
         and the tape's own RESTORE.sh refused it by name.
       - **The fix,** `5f34d10e`, runs the rehearsal's `tar`, `age` and `age-keygen` through
         links to the ones checked.
       - **What ran again on it:** every test binary that runs or reads `first-run.sh`, and
         fr414 (35 of 35).
     - **Item 336's real-age proofs hold.**
       - **In the Ubuntu 26.04 container,** `recorded_tape_2_2_0` ran with the pinned age
         v1.3.2 and `TAPECTL_REQUIRE_HEIR_TOOLS=1`. The real `age -d` opened the recorded
         2.2.0 tape's envelopes and a slice.
       - **In the gate** (85 of 85), the heir legs ran the real age v1.3.2.
     - **The fence's pins were inside item 336** (the CTO: "Authorized, tag"). Item 336
       listed File 1, RECOVERY.md and RESTORE.sh's sha256. The fence it ruled, `requires` in
       File 0, also moved these, each in a commit of its own:
       - `FILE_0`;
       - `SEAL_MARKER_FULL` and `SEAL_MARKER_SHORT`;
       - `span_proofs.rs`'s `CAP94`, by 16,384 bytes, because RECOVERY.md grew.
     - **The coordinator's step-level rulings inside item 336 stand**, as built. The CTO
       changed none of them:
       - **A file is sealed to at most 41 recipients.** Its age header is bounded at 64 KiB
         (`MAX_AGE_HEADER_BYTES`), what `catalog rebuild` reads to attest a slice. A write
         over that is refused before anything is read, naming `key rotate`.
       - **The Heir Kit carries only the pinned age v1.3.2,** by sha256. `setup` and
         `first-run.sh` step 2 accept any 1.3 or later, so a different 1.3.x stops at the
         kit, with the remedy named (`--age-dir`, `--without-age`).
       - **`setup`'s age check is a line in its root block, not a stop,** as for its other
         tools.
       - **The kit's cover sheet prints the secret and the public key at 64 characters a
         line.**
     - **Each key is named once** in every recipient list (`distinct_recipients`). An
       operator-owned unit, `setup`'s default, had listed the operator's keys twice.
     - **2.2.0 is merged and tagged.** PR #630 carries it. Once its CI passes, the
       coordinator fast-forwards `master` and tags `v2.2.0` on that commit. home2's first
       install is 2.2.0, a fresh start (`docs/handoff.md`), then the drill (#548).

## Amendment, 2026-12-08: the review of 2.2.0

After the whole-project review of 2.2.0 (`docs/audits/2026-12-08-whole-project-review-2.2.0.md`,
#631), the CTO answered its decisions RV-1 to RV-6: "2.3.0 first", "Amend, refuse" and
"Ratify as recommended".

339. **2.3.0 comes before home2's fresh start, and carries the review's fixes.** (2026-12-08.)
     - **RV-2: one more round of the heir's script and texts, as 2.3.0.** It carries:
       - HEIR-1: a key file age cannot read is a fault in that file, not envelope damage;
       - HEIR-3: a full destination is named as one;
       - HEIR-4: "unknown identity type" means an age older than 1.3 *or* a key not typed
         as the paper shows it;
       - HEIR-5, HEIR-8, PROOF-2 and PROOF-3.

       They move the RESTORE.sh, File 1 and RECOVERY.md pins. Each fix has its failing test
       first, and each pin moves in a commit of its own, under item 268's authorization, which
       is open until the drill passes. The recorded tapes are not re-recorded: the new script
       reads both (item 317). The on-tape bytes change, so this is a minor version (item 201).
       home2's fresh start (`docs/handoff.md`) waits for 2.3.0's tag.
     - **RV-3: amends item 327's reading.** A tapectl erase can begin and not be recorded: it
       stops part-way, its check is inconclusive, its record fails, or the process dies. Its
       contact journal still holds it (a `cartridge_contacts` row, operation `cartridge erase`,
       on that cartridge, opened after the retirement). `volume unretire` and `cartridge
       unretire` refuse such a volume until an `erased` event answers that contact. The
       refusal names `cartridge erase` to finish, or `volume verify` to prove the tape whole.
       Item 327's reading still holds for an erase tapectl never ran. `cartridge unretire`
       takes each mounted volume's session lock, as retire and mark-erased do, and `cartridge
       erase` re-reads `is_given_up` after taking its locks (DELTA-2).
     - **RV-1: the release asset.**
       - The release workflow builds the C at a baseline x86-64 target.
       - It proves the asset by opening a catalog on a CPU without AVX.
       - `key escrow-kit --static-binary` checks a candidate the same way, not by
         `--version` alone.
       - Until an asset is shown to run on home2, the handoff does not add `--static-binary`
         to home2's kit, and `keys-and-recovery.md` does not promise "any Linux on x86_64".

       The older tags' assets stay as they are. 2.3.0's notes say that none of them runs
       without AVX.
     - **RV-4:** CI's heir job fetches the pinned age and runs `heir_restore`,
       `heir_restore_s6` and `recorded_tape_2_2_0` whole under `TAPECTL_REQUIRE_HEIR_TOOLS=1`.
     - **RV-5:** the review's low-risk simplifications S1 to S4, S5a and S6, and the help's
       global options printed once. S6's `.ok()` → `?` is a behaviour change, in a commit of its
       own. S5b, S7 and S8 wait for R8. The `research` feature, `pipeline_trace.rs`, the
       overlapping reports and the command surface wait for after the drill.
     - **RV-6:** the review's other (b) findings go into 2.3.0 as ordinary fixes: HEIR-2's kit
       sheet and mode check, the UX lows, PQ-3, SIMPLIFY-1, PROOF-4 to PROOF-12 and ADR-0019's
       lock sentence. The (c) lows stay in the record.

## Amendment, 2026-12-09: 2.3.0's chain, the merge and the tag

340. **2.3.0's chain is green, and 2.3.0 is merged and tagged under item 339.** (2026-12-09.)
     - **The chain.** It ran whole on `02474db5`, every leg green
       (`docs/runs/2026-12-09-2.3.0-chain-02474db5.md`). That includes the Ubuntu 26.04
       container as uid 1000 with the real age v1.3.2 for the heir suites, the gate's 85 legs,
       and the upgrade from `v2.2.0`. One gate leg waited out its lock behind another
       project's job and was run again, judged by name.
     - **After the chain, two changes, each proven where it runs.**
       - `d29e10e5`: `setup`'s old-age text named the secret key's prefix, which its tests
         forbid. CI's main job, which has no age, found it. Proven with only age 1.2.1 on
         PATH: red, then green.
       - `d87b9e1e`: PROOF-10, which item 339's RV-6 put into 2.3.0 and no worker carried.
         `check-docs.py` reads flags from the help's option lines only. Its self-test is red
         on the old parser and green on the new; the docs show 0 findings.
     - **The pins** that moved are the ones item 339 names: `FILE_1_LTO8`, `FILE_1_LTO6`,
       `RECOVERY_TENANT`, `RECOVERY_OPERATOR` and `RESTORE_SH_SHA256` (twice), each in a
       commit of its own. `CAP94` did not move. File 0, the seal, MANIFEST, the front index and
       the tables are byte-identical to 2.2.0's.
     - **The merge and the tag** are item 339's ("2.3.0 first", ratified with the whole chain,
       the pull request, the merge and the tag). `r230` lands on `master` (PR #632) and is
       tagged `v2.3.0`. The release workflow proves the static asset on a CPU without AVX
       before it attaches it.
     - **home2's fresh start** is the operator's, with `v2.3.0` (`docs/handoff.md`). The static
       build goes into home2's kit only once it has opened a catalog on home2.

## Amendment, 2026-12-09 (night): the review of 2.3.0

The whole-project review of 2.3.0 (`docs/audits/2026-12-09-whole-project-review-2.3.0.md`,
#633) asked RX-1 to RX-7. The CTO answered each as recommended.

341. **2.4.0 comes before home2's fresh start, and carries the review's fixes.** (2026-12-09.)
     - **RX-1: one more release before home2, as 2.4.0.** It carries every finding of the
       review's §3: OPS-1 (step 13 routes `volume init`'s other-layout refusal to `cartridge
       erase`, as the handoff says), HEIR-9, HEIR-10, HEIR-11, PROOF-A, KIT-1 to KIT-3, OPS-2,
       RV3-1, KEY-1, SETUP-1, OPS-3, RAW-1 and PROOF-B. The on-tape bytes change, so it is a minor
       version (item 201). home2's fresh start (`docs/handoff.md`) waits for 2.4.0's tag, and
       takes 2.4.0.
     - **RX-2: File 1's key sentence is corrected** to name both of age's messages for a
       miscopied key ("invalid character data part" and "invalid checksum"). `FILE_1_LTO8` and
       `FILE_1_LTO6` move, each in a commit of its own, under item 268's authorization.
     - **RX-3: RESTORE.sh names a full destination when the work directory is on it (HEIR-9)
       and judges a FAT-like destination and the links it cannot hold (HEIR-10).**
       `RESTORE_SH_SHA256` moves in a commit of its own; each fix has its failing test first,
       one of them on a real small filesystem, and is proven in the `tapectl-u26` container as
       uid 1000 and in CI. The recorded tapes are not re-recorded.
     - **RX-5: amends item 339's RV-3.** `cartridge erase` writes nothing unless its contact
       row and its recheck journal row were recorded, so the guard RV-3 built rests on rows
       that exist. The guard also finds an erase of a cartridge whose row had no serial when
       the erase began (RV3-1).
     - **RX-4:** item 258(d) stands for now: `catalog rebuild --from-volume` keeps refusing a
       File 0 that does not read. Reopened after the drill if the operator envelope's
       `catalog.db` carries what a lenient rebuild needs.
     - **RX-6:** the `encrypt` setting and `report`'s unused `Summary` are decided after the
       drill.
     - **RX-7:** the simplifications I-1 to I-3 (dead catalog structs and functions, one shared
       test helper for the CLI suites, closing SIMPLIFY-3) go into 2.4.0; I-4 and I-5 after the
       drill.

## Amendment, 2026-12-10: 2.4.0's chain, the merge and the tag

342. **2.4.0's chain is green apart from one perf leg, which the host failed and a re-run
     passed. 2.4.0 is merged and tagged under item 341.** (2026-12-10.)
     - **The chain.** It ran whole on `17906890` (`docs/runs/2026-12-10-2.4.0-chain-17906890.md`).
       Every leg is green: the full test (5,299 passed), the Ubuntu 26.04 container as uid 1000
       with the real age v1.3.2, the gate's 85 legs with no re-run, and the upgrade from
       `v2.3.0`. The one exception is `perf_a_100k_file_unit_scales_linearly`, whose
       100,000-file `stage_create` stalled on the host's disk: 45.6 s, against 13.2 s for 2.3.0.
       Run alone twice on the same build it passed, in 10.9 s and 10.7 s. No 2.4.0 change is on
       that path, and no test was changed.
     - **RX-3's proof.** `tests/heir_small_fs.rs` is the test on a real small filesystem. It
       ran on an 8 MiB tmpfs in the u26 container as uid 1000, and on this host's GNU
       coreutils. Its first run on the host found three more places where a full disk read as
       damage: before tar, the envelope unpack, and the slice decrypt. The fix,
       `full_at_exit` plus checks of the status files, moved `RESTORE_SH_SHA256` a second
       time, in a commit of its own. That is within RX-3's authorization.
     - **After the chain, one change.** CI's blocking `cargo audit` (item 323) failed on a new
       advisory, RUSTSEC-2026-0662, in `p521` 0.14.0, which comes in through `hpke` under age
       0.13. P-521 is not used: tapectl's keys are `mlkem768x25519`, and P-521 is never used to
       sign. `Cargo.lock` moves `p521` to 0.14.1, and nothing else. After the change these
       pass: the golden pins, both recorded tapes (with the real age), tenant isolation, and
       the lib's crypto tests. Every leg's result stands for it.
     - **The pins** that moved are the ones item 341 names: `FILE_1_LTO8`, `FILE_1_LTO6` and
       `RESTORE_SH_SHA256` (twice), each in a commit of its own. RECOVERY.md, File 0, the seal,
       MANIFEST, the front index and the tables are byte-identical to 2.3.0's.
     - **Not changed: File 1's "run it as `./tapectl-X.Y.Z`".** HEIR-11 was the cover sheet
       sending the heir outside the kit while still saying `./`. File 1 has the heir copy the
       program to a Linux disk and `chmod +x` it first, so `./` is right there and no pin moves.
     - **The merge and the tag** are item 341's (RX-1, "2.4.0 first"). `r240` lands on
       `master` by pull request and is tagged `v2.4.0`. That pull request carries PR #634's
       commits, the review and item 341, so #634 closes unmerged.
     - **home2's fresh start** is the operator's, with `v2.4.0` (`docs/handoff.md`).

## Amendment, 2026-12-10 (night): the deepening program before home2

The CTO asked for an architecture review of the code that changed most since 2026-11-17 (the
write path and the restore and heir path). It found eight candidates. The CTO took all of
them and answered each question as recommended; (5) was recorded instead of built once #636's
cause was known.

343. **Six deepenings and #636's fix land before home2's fresh start, as 2.4.1. None
     changes behaviour, and RESTORE.sh is not touched.** (2026-12-10.)
     - **home2 holds.** Its fresh start waits for the CTO's word, after this program.
     - **The rule: no change in behaviour.** No on-tape byte changes. Every message stays
       word for word. No budget pin moves. The existing tests stay green; a test is replaced only where the new module makes what it
       checked structurally true, and each replaced test is named in its commit. A real defect
       found on the way is stopped and brought to the CTO, never fixed inside a refactor.
     - **The candidates, in order of work.**
       - Wave 1, in parallel:
         - **(3) Named fault adapters in the heir harness** (`tests/common/heir/`). Every fake
           tool that matches RESTORE.sh's internals (its `$WORK` names, its awk programs,
           `write_held`'s shape) moves into a named adapter; a plain stand-in for a tool stays
           where it is. Each adapter has a positive control that it fired, and is shown once
           to fail against a script whose guard is broken. The test count does not drop.
         - **(2) One tape map:** one Rust module over `Store` reads File 0, the front index
           and the seal, and returns one judged map with its damage notes, for `raw`,
           `rebuild`, `erase`, `binding` and `loaded`. §1.2's rule 6 is spelled once. Each
           command keeps its own words. RESTORE.sh keeps its own reader.
         - **(1) The owed run in `policy::coverage`:** coverage owns the owed run of a
           spanning stage set and the predicate "a range row on a sealed volume", held by a
           source scan like `coverage_owns_volume_status`. The planner, `--for-location`, audit
           and the compaction refusal ask it; each still chooses its own sets.
       - Wave 2: **(7) A contact runner** owns the contact slot, the lazy open at the MAM
         read, the one post-command sweep and the health record (ADR-0013), for every contact,
         read side included. The health code moves out of `volume/write.rs` to sit beside
         `tape/contact.rs`. A source scan that the runner makes structurally true becomes a
         test of the runner; one that pins a fact across modules stays.
       - Wave 3: **(4) One request per command:** write, init and resume each take one request
         value sharing a flags value, through one entry point with the drive or `MemStore`
         as its two adapters (ADR-0006). The test-only routes into the write go. init's two
         barcode parameters become one typed field. ADR-0002's typestate is untouched.
       - Wave 4: **(6) The post-seal follow-through in the library:** one module beside
         `staging::release` carries out a `PostSeal` (the move, then the release) and returns
         what it did; the CLI only prints. `write.rs` still never releases staging.
     - **#636 is a flaw in the test, not in RESTORE.sh.** The signal tests sent their signal
       after a fake slow read that only slept; a test thread late past the sleep signalled a
       run that had already ended, inside `cleanup` (which ignores the signals by design,
       item 313) or after it, so the run ended 0 with `RESTORE COMPLETE` and every file
       whole. Reproduced deterministically; fixed in (3) by a slow read held until the test
       releases it after the signal, for every signal test with that window.
     - **Recorded, not built**, as refactors of RESTORE.sh with no defect asking for them;
       each would move `RESTORE_SH_SHA256` and change only tapes written afterwards:
       - **(5) One module for RESTORE.sh's background jobs and its way out** (the six trap
         states, the read-ahead's `AHEAD_PID` borrowed by the split check). It was ruled in
         beside #636's fix while that fix looked like a pin move; once #636 proved to be the
         test's, the CTO recorded it instead (2026-12-10).
       - **(8) RESTORE.sh's work-directory lists in one module.** It reopens the class items
         313 and 325 closed.
     - **No pin moves.** With no on-tape change and no spelling removed, the release is a
       patch, 2.4.1 (item 201).
     - **Proof.** Each candidate lands by its own pull request, from its own worktree, with
       the ungated suite and the budget suites green and master's CI checked after it. The
       whole chain (gate, u26, perf, upgrade) runs once on the combined commit before the tag.
     - **The records.** CLAUDE.md's architecture list and CONTEXT.md name each new owner (the
       owed run, the tape map, the contact runner) as it lands.

## Amendment, 2026-12-11: what wave 1 found

Item 343's rule keeps every refactor free of behaviour changes, so each disagreement a
worker found was preserved and brought to the CTO. The CTO answered each as recommended.

344. **The disagreements wave 1 found are fixed before home2's fresh start, each by its own
     pull request with a failing test first, in 2.4.1.** (2026-12-11.)
     - **#640:** `--for-location` plans a set carried by a compaction or a rewrite as the
       write does (`coverage::owed_run_carried`), not as Queued.
     - **#641:** the compaction refusal `refuse_runs_that_do_not_join` counts the slices the
       write would plan, by the same coverage function, as its doc already says.
     - **#644:** `volume raw` judges the seal as rebuild and erase do: both planned positions
       (DI-7), rule 6's acceptance and the label check. The front-index parser refuses a
       second `seal_marker` entry (`volume-format-v3.md`: "one `seal_marker` entry, last");
       verify's contact asks rule 6. After wave 4, `session.rs`, `write.rs` and `adopt_lost`
       read through the tape map with no behaviour change, so rule 6 is spelled once.
     - **#638** (a staging test whose 3 s hold ran out under CI's load) is fixed in the test,
       like #636: the hold ends on the condition the test asserts, not on a clock.
     - These are behaviour fixes outside item 343's rule, which still binds the refactors
       themselves. None changes the on-tape bytes a write generates, so the release stays the
       patch 2.4.1 (item 201).

## Amendment, 2026-12-11 (night): what the plans for waves 2 to 4 found

The plans for item 343's remaining waves (`/scratch/tapectl-d343/plans/`, three designs and a
judge each, then a cross-check) raised one scope question and found further disagreements.
Each was preserved by the refactors and brought to the CTO. The CTO answered all of them, and
D1 to D9 were ruled more widely than recommended.

345. **The mover moves down with the post-seal follow-through; P4, P5 and D1 to D9 are fixed
     before home2's fresh start.** (2026-12-11.)
     - **Candidate 6 takes a second library module.** The cartridge and volume mover
       (`cli::location::move_volume` and the functions beside it, ADR-0011) moves down
       unchanged into `crate::location`, re-exported from `cli::location`, so the post-seal
       follow-through never calls up into the CLI. This amends item 343's "one module beside
       `staging::release`".
     - **#649: P4 and P5.** The write path's contact check refuses a File 0 that requires a
       feature this tapectl does not know, by §1.2 rule 1, as every reader does (P4). A seal
       this tapectl must not interpret gets one handling wherever it sits: the resume refuses
       and names the seal's requirement (P5).
     - **#650: D1 to D9, the contact bookkeeping.** After candidate 7, one pull request fixes
       them in the runner:
       - D1: every contact closes, then sweeps, so its counters measure the command.
       - D2: compaction and rewrite take their own phase label.
       - D3: phases are drained when no volume resolves.
       - D4: the volume is named both on the contact and on its reading.
       - D5: every contact records its open and sweep phases.
       - D6: the no-backend note is made consistent with item 220.
       - D7: verify's sweep trigger comes from its site.
       - D8: a failed restore never closes its contact ok.
       - D9: poll's inert contact stays the one documented exception.
     - **P4's reach (CTO, 2026-12-12).** Rule 1 refuses only when the write would continue
       this tape, that is, when File 0's identity matches. With an identity mismatch,
       `--force` still overwrites: an overwrite interprets nothing on the tape, and `--force`
       is the operator's consent. Erase is unchanged.
     - Like item 344's fixes, each has its failing test first, and none changes the on-tape
       bytes a write generates: the release stays 2.4.1.

## Amendment, 2026-12-13: what remains before the tag, and the review loop

With item 343's six deepenings merged, a grilling of the CTO settled what remains before 2.4.1
is tagged and what has to happen before home2's fresh start. It ran in three rounds, and the
CTO answered every question as recommended.

346. **#636 blocks the release, `volume resume` asks the quiet-host question, and review
     rounds continue until one comes back clean. One release chain runs at the end.**
     (2026-12-13.)
     - **#636 came back**, on master's CI after candidate 4 merged (run 49032476057: a SIGINT
       during the read of tape file 18, and the run ended 0 with `RESTORE COMPLETE`). The
       held slow read item 343 added did not close it, so item 343's diagnosis does not cover
       every case. The release waits for the root cause, whatever it turns out to be:
       - If the cause is in the test, it is fixed there with no ruling, and the release stays
         2.4.1.
       - If the cause is in RESTORE.sh, the evidence comes to the CTO before any change to
         RESTORE.sh or any pin move. Such a fix changes generated on-tape bytes, so the
         release would become 2.5.0 (item 201).
     - **2.4.1's scope.** It covers the map remainder (`session.rs`, `write.rs` and
       `adopt_lost` read through the tape map, item 344), #654, the resume pre-flight below,
       and whatever the review rounds produce. #646 waits until after home2.
     - **D1's order stands.** The runner closes every contact and then sweeps (item 345).
     - **The init residual is accepted for 2.4.1.** `volume_init_in_contact` keeps its
       test-only route into init. It is removed after home2, by giving `WriteDrive` a MAM
       seam (#662). No defect on #662 blocks home2.
     - **`volume resume` asks the quiet-host pre-flight** that `volume write` asks (the
       2026-09-24 amendment, item 7), with its own `--yes`, test-first and in this release.
       A resume streams to tape the same way a write does.
     - **The review loop.** The CTO keeps iterating on simplification and review until the
       findings are minimal.
       - The loop runs before the tag. A tag between rounds would be installed nowhere,
         because home2 does not move until the loop has finished.
       - Each round is two passes over the whole crate: an architecture pass and a defect
         review. Each finding is checked by an agent trying to refute it. The CTO gives
         standing consent for a workflow of at most ten agents per round, run under the
         broker's rules.
       - The coordinator lands two kinds of change by pull request on its own: refactors that
         change no behaviour (item 343's rule) and defect fixes written test-first. These
         come to the CTO first: any change in behaviour, a command or flag spelling, on-tape
         bytes or a byte pin, a budget pin, or anything an ADR has already ruled.
       - The loop stops after one clean round, which means no verified defect and no
         deepening worth building. Nits are filed and do not block. The CTO confirms that
         round's tally.
     - **One release chain, at the end.** The chain (gate, u26, perf in a reserved window,
       and the upgrade from v2.4.0) and the run record follow the last round. The tag is
       2.4.1, or 2.5.0 if on-tape bytes changed, and it is asked of the CTO first.
     - **home2.** The tag does not lift home2's hold. The CTO lifts it separately, after
       reading the run record.

## Amendment, 2026-12-13 (later): what review round 1 found

The first round of item 346's review loop (`docs/audits/2026-12-13-review-round-1.md`) had five
finders, each with a verifier. It confirmed 57 findings and found 4 plausible. The CTO answered
every question it raised as recommended (Q14 to Q29).

347. **Review round 1's findings are fixed before the tag, in 2.4.1.** (2026-12-13.)
     - **What the coordinator fixes on its own (Q14).** A defect fix the coordinator lands
       without asking (item 346) is code that disagrees with:
       - an existing ruling;
       - its own documentation or help text;
       - what it plainly intends, such as a printed command that does not parse or an error
         that is lost.
       A change to what is intended comes to the CTO. Each fix has its failing test first and
       its own pull request.
     - **W1: `--allow-missing-escrow` works from end to end (Q15).** One waiver serves both the
       pre-flight and the check at contact. The session's write intent records it, so
       `volume resume` honours it, and `volume rewrite` passes it through. A general rule
       follows from this: **`volume rewrite` never erases until the write it will run has
       passed every check that write runs.**
     - **R1: item 301 covers tapectl too (Q16).** Under `--no-file-check`, a tar that exits
       non-zero makes `restore unit` and `restore file` INCOMPLETE, as it does in RESTORE.sh.
       The flag's help changes to match.
     - **T1: the worn-cartridge warning reads TapeAlert flags by code (Q17),** through
       `alert_flags::class_of`. The list of four names goes.
     - **W3: a hash mismatch names its slice (Q18).** The abort names the unit, the version, the
       slice and the staged path, and gives the remedy. The mismatched slice is recorded, so the
       next write refuses it by name before the tape moves.
     - **W4: `collection run` takes one snapshot per run (Q19),** held across its rounds and
       released after the last.
     - **R2 and R8: `restore raw-volume` reports damage and goes on (Q20).** `--json` carries the
       `damage` list, and damage ends with exit 1. An unreadable file is recorded and the dump
       goes on to the next file. The run then exits non-zero and names the `--positions` form
       for whatever was not dumped.
     - **R3: the tape map checks the front index for §2.5 consistency (Q21).** An inconsistent
       File 3 is a typed result. `raw-volume` falls back to the seal's copy, as RESTORE.sh
       does, and rebuild refuses or falls back by name.
     - **R6: the repair tries every holder of a copy (Q22),** in order, before it gives that
       copy up.
     - **T5 and T6: health judges the drive apart from the cartridge (Q23).** A cleaning or
       drive-class TapeAlert flag becomes one finding about the drive, with its class's
       verdict as the action. The read-error trend compares only points taken on the same
       drive. Where the drives differ, the message names both and suggests verifying again on
       the first.
     - **W7: `volume rewrite --resume` asks the quiet-host question (Q24)** before
       `finish_from` and honours `--yes`. This joins item 346's change for `volume resume`.
     - **W8: `collection run` releases staging through `post_seal` (Q25),** judging every unit
       the tape took, as `volume write` does.
     - **U9 and U10: two defaults follow their siblings (Q26).** `collection plan --copies`
       defaults to the largest copy floor among the collection's units and says so in its
       output. `tapectl setup` installs a daily catalog backup.
     - **A12 and A13 (Q27).** The three catalog columns that nothing writes are recorded only,
       to be dropped with the next real schema change: dropping them changes the envelope's
       `catalog.db` bytes. Every test hook read from the environment goes through one helper,
       which announces a hook that is set on stderr and in the session log. The migration hook
       stays a debug build's only.
     - **R7 is recorded, not built (Q28).** RESTORE.sh takes a short seal without the warning
       that spec rule 6 promises. The fix moves the RESTORE.sh pin, so it is built only if #636
       moves that pin anyway, with the CTO's word on the evidence (item 346).
     - **A5 and A6: the two large files are split now (Q29), after the map remainder.**
       `volume/write.rs`'s verify, identify, read-slices, compaction, quarantine and catalog
       figures move out into modules of their own. `cli/operations.rs` moves out noun by noun.
       The code moves unchanged, one pull request at a time.
     - None of these changes the on-tape bytes a write generates, so the release stays 2.4.1
       (item 201) unless #636 says otherwise.

## Amendment, 2026-12-13 (evening): #636's root cause, a SIGINT that bash drops

The investigation item 346 required found #636's cause. Bash 5.3 can drop a trapped SIGINT that
lands while it reaps a command substitution's child, and RESTORE.sh runs such substitutions
between slices. This was reproduced in plain bash 5.3.9 with no tapectl code: SIGINT was lost in
16 of 150 runs when sent to the pid, and in 9 of 100 when sent to the process group as a
terminal's Ctrl-C is. SIGTERM was lost in 0 of 100. The trap stays armed, so a second SIGINT ends
the run, and no partial file is ever left (§7.4 holds). The evidence is on #636. The CTO answered
both questions as recommended (Q30, Q31).

348. **RESTORE.sh is not changed for a SIGINT that bash drops. The tests resend it, and the docs
     say so.** (2026-12-13.)
     - **No RESTORE.sh change (Q30).** The pin does not move, and the release stays 2.4.1. A
       change could only narrow the window (`read` builtins in place of some `$(cat ..)`),
       never close it.
     - **The tests resend.** The heir tests that send SIGINT do it through
       `Running::send`. When the run has not ended 5 s after a SIGINT, `send` says so on stderr
       and sends the signal once more. Every other assertion stands: exit 130, no work
       directory and no partial file. A second Ctrl-C sent on purpose (the cleanup test) keeps
       its own sends.
     - **The docs that are not on tape** say that under bash 5.3 a Ctrl-C may need pressing
       twice (`docs/troubleshooting.md`). RECOVERY.md and RESTORE.sh, being on tape, are
       unchanged.
     - **Upstream (Q31).** The coordinator drafts a report for bug-bash: a 6-line reproducer and
       the reading of jobs.c and subst.c. The CTO decides whether to send it.
     - **Still open on #636:** a single hang on 2026-12-11 in
       `a_signal_at_the_prompt_or_mid_slice` at the cartridge prompt, where only builtins run.
       This mechanism cannot explain it.
     - **Item 343's diagnosis** ("a flaw in the test, not RESTORE.sh") holds for the failure
       before 34030e67 only.

## Amendment, 2026-12-14: what the item 347 work left to rule

The workers who built item 347 stopped at twelve choices that rulings did not settle. The CTO
answered all of them as recommended (Q32 to Q43).

349. **Item 347's open choices.** (2026-12-14.)
     - **raw-volume's exit status (Q32).** `restore raw-volume` exits 1 when the tape is
       damaged but every file asked for was dumped and checked. It exits 2 when a file asked for
       did not read or failed its checksum. An unreadable File 0 or File 3 among the files
       asked for therefore exits 2, where it exited 0 before. A stop mid-dump carries the
       DAMAGED lines and a bare `--positions` hint.
     - **R3 (Q33, Q39).** The tape map judges File 3 by the full `validate_consistency`,
       size and hash included, as verify's chain walk does. That is stricter than RESTORE.sh's
       structural check. `catalog rebuild` refuses an inconsistent File 3 by name (item 341).
       `cartridge erase`'s path for a damaged File 0 still finds the seal from an inconsistent
       File 3's `seal_marker` entry, because rule 6's acceptance of the seal is the evidence.
     - **The rewrite's quiet-host action text (Q34)** is `volume rewrite --resume "<NEW>"`.
     - **W1's limit (Q35).** The rehearsal before a rewrite's erase runs every check that needs
       no drive. The checks that need the loaded cartridge still run after the erase: medium
       loaded, generation, the chip serial, the fresh-write File 0 read, `bind_late`, and
       init's blank proof. Before the erase, the rewrite checks the chip and that the cartridge
       is the same one. After it, the erase reads back to EMPTY. A refusal in the rehearsal
       says the cartridge was not erased, and `rewrite --resume` rehearses before it asks the
       quiet-host question.
     - **T5's clearing (Q36).** A `drive cleaned` event for that drive, at or after the sighting,
       answers its cleaning-class flags. Drive-failure flags keep the verify rule.
     - **T4 (Q37).** The empty-drive poll line does not name the previous cartridge.
     - **A rotted slice on the resume route (Q38).**
       - `volume resume` checks the marks before contact, scoped to its session's sets.
       - On that route, the remedy names `read-slices --from <sealed copy>`, or `volume abort`
         and then a fresh write. Staging again cannot match the front index already on tape.
       - `stage list` shows a marked slice (#402's intent).
       - The re-send mismatch under Logical Block Protection names its slice and marks it.
     - **A busy catalog (Q40).** `status` exits 75 on a busy catalog, as the exit table says:
       a busy catalog means "try again", not one of item 212's errors.
     - **The backup timer (Q41).** Running `tapectl setup` again replaces a weekly backup
       timer with the daily one.
     - **JSON shape changes (Q42).** `collection plan --json` gives `copies: null` when the
       plan stopped on problems and no `--copies` was given. `collection run --json` may name,
       in `released_units` and `under_copied`, units outside the batch that the tape carried.
       Both go in the 2.4.1 release notes.
     - **A10's wording (Q43).** The refusal "not a tapectl ID thunk" stays, as the glossary and
       docs/troubleshooting.md word it.

## Amendment, 2026-12-15: what the item 349 work left to rule

The workers who built item 349 stopped at three choices, and the map work and #636 left two more.
The CTO answered all five as recommended (Q44 to Q48).

350. **Item 349's open choices.** (2026-12-15.)
     - **`volume resume` follows a slice `read-slices` restored (Q44; amends Q38's remedy).**
       `read-slices --from <sealed copy>` restores the same ciphertext to a path of its own,
       which only the catalog records. When a slice's catalog staging path differs from the
       path the interrupted session froze, the resume sends it from the catalog's path. The
       session's recorded hash still guards it, through the size check and the L2 hash, and no
       tape byte changes. On the resume route, the remedy for a marked slice is therefore
       `read-slices --from <sealed copy>` and then `volume resume`. `volume abort` and a fresh
       write remain the remedy where no sealed copy exists. `stage list`'s remedy for a set in
       an open session agrees with the resume refusal.
     - **A cleaning answers flags 20 and 21 only (Q45; narrows Q36).** A recorded `drive
       cleaned` answers "cleaning required" (20) and "cleaning requested" (21). Flags 22
       (expired cleaning media) and 23 (invalid cleaning tape) are raised when a cleaning did
       not happen, so a recorded cleaning does not answer them: they keep the verify rule that
       drive-class flags keep.
     - **Setup replaces only the timer it wrote (Q46; settles Q41's scope).** A re-run of
       `setup` replaces the weekly backup timer only when the installed file is byte for byte
       the one versions 1.9.1 to 2.4.0 wrote. A timer edited by hand stays, reported as
       already done.
     - **The bash report goes upstream (Q47; settles Q31).** The CTO sends the coordinator's
       draft to bug-bash from their own account. The coordinator does not send it.
     - **Verify reads File 0 once (Q48).** On a damaged File 3, verify keeps the facts of its
       first File 0 read for the seal's plan and does not read File 0 again. The pin
       `a_verify_of_a_damaged_file3_reads_file0_again_then_the_seal_is_pinned` loses one rewind
       and one File 0 read, in a commit of its own that gives this item as the reason. It is
       built in review round 2.

## Amendment, 2026-12-15 (later): what wave 1's review left to rule

Two more questions came out of review round 1's simplification wave. The CTO answered both as
recommended (Q49, Q50).

351. **The drive-open phase, and RECOVERY.md's word for a Range.** (2026-12-15.)
     - **Every read path times its drive open (Q49).** Before this item, three of the ten read
       paths recorded opening the drive as a `drive-open` phase: verify, verify-loaded and
       restore's `DeviceBay::load`. Seven did not: identify, read-slices, compact-read, compact,
       raw-volume, rewrite's read and catalog rebuild. Now all ten time it. `ReadCheck::open`
       always times the open, and `DriveOpen::{Timed, Untimed}` is deleted. The change is
       built after A5 (item 347): A5 moved verify, and verify is one of the paths this changes.
       The phase lands where the command's other phases do: in the session log of a command
       that keeps one, and in `phase_timings` where its contact records phases. `volume
       identify` and `catalog rebuild` run alone keep no session, so there the phase is not
       recorded (`cli::progress_session_name`). No tape motion, budget pin or command
       spelling changes.
     - **RECOVERY.md keeps "one unbroken run of its slices" for now (Q50).** The operator texts
       call a Range "an unbroken stretch" since item 350, so that it is not confused with a
       Run (CONTEXT.md). RECOVERY.md is generated on-tape text, and `tests/on_tape_golden.rs`
       pins it. Rewording it now would change the bytes written to tape, which under item 201
       makes the release 2.5.0, and would need a CTO-ruled re-pin. So 2.4.1 leaves it as it is.
       The next on-tape format change rewords it, in that change's own pin commit.

## Amendment, 2026-12-15 (night): what review round 2 found

Review round 2 (master d464c6df) confirmed 32 findings. It was not clean, so the loop goes on
(item 346). The coordinator builds the findings that are Q14's (code that disagrees with a ruling,
its own docs or help, or its obvious intent) and the pure refactors. It put the ten below to the
CTO because each changes behaviour. The CTO answered all ten as recommended (Q51 to Q60).

352. **Review round 2's behaviour changes.** (2026-12-15.)
     - **Rot found mid-write pauses the session when a sealed copy exists (Q51; extends item 350
       Q44).** A staged slice whose L2 hash does not match on its first send ends the session
       *interrupted*, not *aborted*, when a sealed copy holds that slice. Its position stays
       pending, the slice stays marked, and the remedy is `read-slices --from <sealed copy>`
       then `volume resume`. Where no sealed copy holds it, the abort stands, as §2.4 has it.
       The time at which rot is found no longer decides whether the tape's progress is lost.
     - **Resume judges only the slices it still sends (Q52; narrows item 349 Q38's check).** A
       marked slice the session already wrote is not a reason to refuse `volume resume`, because
       its L2 hash was checked when it was written. The refusal is for marked slices from the
       resume point on, and its text no longer says the resume would send a written slice again.
     - **A half-finished rewrite exits 4 (Q53).** Once `volume rewrite` has retired its source,
       every refusal before the erase on `--resume`, including the wrong cartridge and a declined
       quiet-host question, exits 4 (interrupted: `--resume` finishes it), as the rehearsal's
       refusal already does.
     - **`restore raw-volume` finds the seal through File 3, and names an early end (Q54).** When
       File 0 gives no usable pointer to the seal marker and File 3 parses but is inconsistent,
       raw-volume plans the seal from File 3's `seal_marker` entry, as erase does (item 349 Q33),
       holds it to rule 6 and the label as now, and says so in a damage line. A dump by the seal's
       own copy of a short seal says the tape ended early (`ended_after`, the ending lines).
     - **A tar run tapectl cut does not fail a `--no-file-check` restore (Q55; read with item
       301).** Under `--no-file-check`, a run tapectl closed itself at a damaged slice does not
       count as tar failing: its lost member is in the restore's lost list, which the repair fills
       and checks. Any other non-zero tar exit still ends the restore INCOMPLETE, as item 301 and
       item 347 Q16 rule.
     - **`drive poll` says "empty drive" only when the drive says so (Q56; read with item 349
       Q37).** The empty-drive wording needs the drive's no-medium answer. A loaded cartridge whose
       chip did not read, or read with no serial, is named as a cartridge that could not be
       identified, whose counts may be its own.
     - **The no-matching-key refusal names the key files it could not read (Q57).**
     - **`unit export` names slices by number and refuses a gap (Q58).** Each exported slice file
       takes its slice number in the stage set's base name, whatever the staging file is called
       (a `read-slices` restore names it by id). An export refuses, in text and `--json`, when any
       slice of the chosen set is not in staging, and names the missing numbers.
     - **`quick-archive` follows its seal as the write family does (Q59; extends item 343's
       post-seal caller list).** It goes through `post_seal`: the staging release and the
       next-copy line, in text and in its `--json` document.
     - **A dotfile whose replace succeeded is saved (Q60).** When a unit's dotfile has been
       renamed into place and only the directory's fsync fails, tapectl warns that the change may
       not survive a crash, and the save, registration or rename stands.

## Amendment, 2026-12-16: what review round 3 left to rule

Review round 3 (master eb8b3e9b) confirmed 14 findings; it was not clean. The coordinator built
the ones that are Q14's. It put the two below to the CTO. The CTO answered "Ratify all"
(Q61, Q62, both as recommended).

353. **Review round 3's behaviour changes.** (2026-12-16.)
     - **File 0's `[layout]` pointers and the seal's `file_count` are never narrowed (Q61).**
       A value that does not fit the 32-bit field (as `i32`) is refused as a parse error that
       names the field, not wrapped (`4294967299` no longer reads as 3). It matches file entries,
       which already refuse (DI-11), and RESTORE.sh, which never wrapped. No byte tapectl writes
       changes.
     - **TEST UNIT READY joins the `sg_raw` commands (Q62; extends items 185 and 332, amends
       item 349 Q37 and item 352 Q56).** `drive poll` says "empty drive" only on the drive's own
       answer to TEST UNIT READY, `sg_raw <sg> 00 00 00 00 00 00`, exit 2 with sense key Not
       Ready and "Medium not present" (mhvtl, 2026-12-16; `sg_turs` is not used: sg3-utils 3.56's
       `sg_turs` fails here with "bad pass-through setup", and `sg_read_attr` says only "Device
       not ready"). It is sent only after the cartridge-chip read failed, moves nothing and
       transfers no data. Any other answer, or none, is "could not tell". `threat-model.md` §2 and
       `tests/sg_boundary.rs` pin the argv; no other CDB or flag on `sg_raw` is allowed.

## Amendment, 2026-12-16 (later): what review round 4 left to rule

Review round 4 (master b6ed8438) confirmed 14 findings; it was not clean. The coordinator built the
three that change no behaviour (#700). It put the four below to the CTO, who answered "Ratify all"
(Q63 to Q66, all as recommended).

354. **Review round 4's behaviour changes.** (2026-12-16.)
     - **A resume past a recorded early warning announces only what it sends (Q63; extends item
       353's neighbours, item 352 Q52).** `volume resume` prints "tape file N is sent from ..."
       only for slices it will send, the ones the warning path streams, not for slices after the
       warning that it seals without.
     - **`unit discover` refuses what `unit init` refuses (Q64; item 297).** A folder whose name is
       not valid UTF-8 is refused by name, not registered under a lossy path. The path it compares
       and stores is resolved, so a symlinked watch root no longer shows a registered unit as
       "updated" on every run.
     - **`tenant add` is atomic (Q65).** The tenant row and its key files are made together: a
       failure leaves no tenant row and no stray key file, as `tenant add --adopt` already does.
     - **`quick-archive` refuses a closed volume before it stages (Q66).** A `--volume` label that
       is sealed, retired or quarantined is refused at step 0, with `collection plan`'s guard
       (#224) shared by both, not after the unit, snapshot and stage set exist.

## Amendment, 2026-12-16 (later still): what review round 5 left to rule

Review round 5 (master 008c0cbf) confirmed findings from four finders and refuted none; it was not
clean (one medium, the rest low or nit). The coordinator put six questions to the CTO, who answered
"Ratify all recommendations" (Q67 to Q72, all as recommended).

355. **Review round 5's behaviour changes.** (2026-12-16.)
     - **A deleted tenant is not a target (Q67).** `tenant reassign --to`, `unit init --tenant` and
       `key generate`, `import` and `rotate --tenant` use one active-tenant lookup and refuse a
       deleted tenant by name. A second `tenant delete` of the same tenant, and `tenant reassign A
       --to A`, are refused with a clear message and log no event.
     - **`tenant delete` refuses the operator tenant (Q68).**
     - **`key` commands refuse bad input before they write (Q69).** `--key-type` accepts only
       `primary` or `backup`; `--alias` is validated like any path segment (no `/`, no `..`); the
       catalog row is inserted before the key file is written, so a refusal leaves no orphan file.
     - **`cartridge` commands share `register`'s guards (Q70).** `cartridge edit --serial` refuses
       a serial that is another cartridge's chip-confirmed serial, through one check shared with
       `register`; `edit --generation G --serial S` asks the serial's consent before it commits the
       generation; an empty barcode or serial is refused by `register`, `relabel` and `edit`.
     - **`snapshot diff` refuses a purged version, and `--json` carries what the text shows
       (Q71).** The facts missing from `unit init-bulk`'s and `snapshot diff`'s `--json` (and
       `unit discover`'s, where the same gap holds) are added as new keys only. `snapshot create
       --all-pending`'s array is left as it is.
     - **Q72: the write-path and smaller fixes.** `quick-archive` step 0 also runs the pre-contact
       refusal `volume write` and `collection plan` run (extends item 354 Q66). `volume rewrite
       --with-staged`'s refusal text loses its stray runs of spaces, and its fit check counts only
       slices still in staging (padded to the block size, as `already_staged_on_tape_bytes` does).
       A lookup in src/cli that turns a busy catalog into "not found" exits 75 instead, as the
       catalog's contract says. `tenant info` shows a fingerprint as `key list` does (24 characters
       and an ellipsis, with no unguarded slice). Left filed, not built: the `sha_hex` helper's
       twenty copies, the copied pre-contact sequence, `lbp::clear_leftover`'s missing read-back,
       the cleaning-cartridge small-life wording, and a length cap on RESTORE.sh `load_members`
       (it moves the RESTORE.sh pin).

356. **Review round 6's behaviour changes.** (2026-12-17; the CTO ratified every recommendation, Q73-Q78.)
     - **A deleted tenant is not a target at the five remaining places (Q73).** `collection add`,
       the setup wizard's tenant check, `Collection` validation in collection/mod.rs, collection
       sync's `plan_adoption` and `unit discover` refuse a deleted tenant as item 355 Q67 does the
       others, and `collection sync` shows it as an Error like an unknown tenant (it was a Warning).
       Reads (`unit info`, `tenant info`, `key list`) stay lenient.
     - **`unit discover` validates like `unit init` (Q74).** A dotfile's `name` goes through
       `validate_unit_name` and `check_nesting`; a folder that fails is refused and the others
       carry on. The row, its event and its tags are written in one transaction.
     - **`snapshot diff` compares hashes only when both sides have one (Q75).** Otherwise it
       compares size and mtime_ns. Its lists, and the `--json` `files` arrays, are sorted by path.
     - **The remaining busy-catalog lookups exit 75 (Q76).** The thirteen `map_err(|_| ... not
       found)` lookups outside src/cli (destructive/*, volume/write.rs, volume/rewrite.rs,
       staging/mod.rs) use `cli::not_found_or_db_error`'s rule.
     - **Smaller refusals and help (Q77).** `catalog list --version <purged>` refuses by name;
       `key import` removes its catalog row when the `.pub` write fails; the help of `tenant
       delete` and `tenant reassign` states item 355's refusals (docs/cli and man regenerated).
     - **RESTORE.sh's front-index reader drops its `total_files` clause (Q78).** File 3 is no
       longer held to File 0's count, as no Rust reader holds it and the format's principle is that
       a damaged File 0 never becomes a hard stop (volume-format-v3.md section 1.2). This moves the RESTORE.sh pin in tests/on_tape_golden.rs, in a commit of
       its own, proved in the `tapectl-u26` container and the gate.
     - **Built without a ruling (item 14's class):** `tenant add` and `key generate` create key
       files with `create_new` and clean up only the files this call wrote; the dead
       `collection::precheck::refusal` goes; stale comments are fixed. Left filed, not built: the
       first-path event in `unit_path_history`, `copy_database_in_one_step`'s unbounded Busy retry,
       the xorshift fixture's ten copies, `copies_in_all` for the nine `copy_count_expr` spellings,
       the hand-spawned test binaries, `latest_for_stage_set`.

357. **Review round 7's behaviour changes.** (2026-12-17; the CTO ratified every recommendation, Q79-Q84.)
     - **A refused `snapshot_command` tells the truth (Q79).** When the command exits 0 but prints
       an unusable path, the refusal says a snapshot may exist and must be released by hand. It
       does not run `release_command` (for a path inside the live root the printed path is the
       live data). Item 75's refusal itself is unchanged.
     - **`stage for-location` is a session (Q80).** It gets a session log and progress, shows in
       `status`, and carries the ssh warning, as every long command does (items 220, 347); the
       `--quiet` help list names it, docs/cli and man are regenerated, and the U12 test covers it.
     - **`unit tag` is one transaction (Q81).** It writes one `log_field_change` event per applied
       change, and its dry-run lists changes sorted. An empty tag and a tag containing a comma are
       refused (a new refusal).
     - **Four small CLI fixes (Q82).** `config set|add|remove --json` prints through `print_json`
       as item 212 says; `cartridge list --location` and `volume deposit list --volume` refuse an
       unknown name instead of printing "none found" with exit 0; `location add` and `location
       rename` refuse a name containing `,` or `=`; `location rename` prints a fixed one-line
       reminder that `[defaults] copies_at` names locations (item 155; the config is not touched).
     - **`db fsck --repair` counts its cascades (Q83).** The event also reports rows removed or
       changed by cascade deletes (a `total_changes()` delta).
     - **RESTORE.sh keeps its size and hash rules out of the front-index reader (Q84).** The Rust
       reader's size and hash presence rules are not added to the script (it would move the pin and
       need another u26 proof): a damaged File 3 no longer matches the seal's `front_index` hash, so
       the heir falls back to the seal's copy. The overclaiming parity comments in tape_map.rs
       are corrected instead.
     - **Built without a ruling (item 14's class):** `release_if_covered` and `save_secret_key` are
       test-only; `save_adopted_keypair` syncs its directory entry; `copy_floor` saturates; the
       `writes` holds-slices status pair has one owner, `policy::coverage::holds_slices`, held by
       a source scan (one named exemption: RECOVERY.md's query text, pinned byte for byte); stale
       docs fixed. Left filed, not built: the intent of `freeable_bytes_expr` and
       `in_service_copy_of_version_excluding` reading only `completed` writes (a range-held set
       reads 0 freeable bytes), `cartridge_and_volumes`'s DB-error-as-unregistered message, the
       raw dump's file name from an unauthenticated type label, the `catalog_snapshot` shim,
       queries.rs's repeated row mappers, `move_together`'s pre-transaction reads, `cartridge
       move`'s bare "not found".

358. **Review round 8's behaviour changes.** (2026-12-17; the CTO ruled that questions of this kind, high
     confidence and low downside, proceed on the recommendation without a confirmation, Q85-Q92.)
     - **The cartridge prompt re-asks (Q85).** In a restore, an unrecognised answer at the "load
       cartridge" prompt asks again and no longer abandons the restore (`parse_answer`); RESTORE.sh
       is unchanged.
     - **Errors after an erase carry the resume note (Q86).** In `volume rewrite`'s `finish_from`
       (after the erase, the init and the verified write) and in `finish_confirm`'s inconclusive
       arm, a catalog error goes through the same wrapper as its neighbours, so the operator is
       told the cartridge is already erased and how to `--resume`.
     - **`first_failure` says what happened (Q87).** A signal between units, or every staging
       thread failing to start, is reported as that and as `Interrupted`, not as "an earlier unit
       failed".
     - **An unreadable subtree is "unreadable" (Q88).** The collection fingerprint walk reports a
       walk or metadata error as unreadable, as `walk_directory` does, and no longer as removed
       files.
     - **An unreadable unit directory is an error (Q89).** `policy::resolve`, `freeze_copies_at`
       and the shadowing scans use `try_exists()`; EACCES, EIO or ESTALE is refused with the
       error and never read as "no dotfile" (the rule of item 105).
     - **Three texts (Q90).** A filtered `cartridge list` that matches nothing says none matched;
       the `cartridge retire` help loses its changelog paragraph; the `report` family's exit-status
       help names 75 (docs/cli and man regenerated).
     - **`location` lookups exit 75 on a busy catalog (Q91).** The known-locations lookup in
       src/location.rs follows item 356 Q76 and no longer reads a busy catalog as "no locations
       defined yet".
     - **Not built (Q92):** the double `path_change` event of `collection sync` and `unit
       discover`. Filed with: the escrow kit's stale COVER.txt and escrow-kit.html after a failed
       run, the advisory `config check` scans turning a catalog error into "no findings", and the
       two PATH-search loops.
     - **Built without a ruling (item 14's class):** `cartridge list --location` trims its name as
       its check does; one `known_locations_hint` replaces five copies; `config check` knows
       `compression_level` and `drill_interval_days`; `policy::coverage::status_holds_slices` is
       the Rust-side owner of the holds-slices pair, held by a second scan; the ELF program table is
       bounded before it is allocated; `save_adopted_keypair` removes only what it wrote;
       `recover_orphaned_sessions` counts changed rows only.

359. **Review round 9's behaviour changes.** (2026-12-18; the CTO ratified Q93-Q97, and ruled earlier
     that low-downside questions with a clear recommendation proceed without a confirmation.)
     - **Restore never deletes what it did not write (Q93).** An interrupted `--path` or repair
       run scrubs only the rows it was asked for (`INFLIGHT_TABLE=wanted.rows`), and a whole-unit
       `--overwrite` run scrubs only what it wrote. (RESTORE.sh; the pin moves in its own commit.)
     - **No false COMPLETE (Q94).** A second run keeps an unmade device or FIFO (p, c, b) on the
       damaged list, and `--all` with the escrow or operator key reports a tenant whose envelope
       pair is unreadable, as item 108 already requires.
     - **`--path` refuses to overwrite a hard link's first name without `--overwrite` (Q95).** A new
       refusal.
     - **Three RESTORE.sh nits ride along (Q96):** the "and N more" count, the not-read count's
       label, and the checked `tail` on a continuation.
     - **The next release is 2.5.0, not 2.4.1 (Q97).** Item 201: generated on-tape bytes changed
       with item 357's RESTORE.sh text (Q78) and change again here.
     - **Built without a ruling (item 14's class):** the second LBP refusal in `seal_with_retry`
       carries item 174's text; `volume abort` stops saying a `retired` volume cannot be written
       again; printed commands quote a location name with spaces; a multi-line value or a comment
       after a table header no longer garbles an unknown config key; a failed LBP arm senses the
       page before saying it is cleared; `first-run.sh --upgrade` step 6 fails when step 14
       installed nothing; an unreadable folder is "unreadable", and a catalog error is the catalog's
       error (exit 75), in `audit` and `stage for-location`.

360. **Review rounds 10 and 11's behaviour changes.** (2026-12-19; the CTO's standing rule for
     low-downside questions, and Q98-Q104, ruled "proceed with your recommendations" after the
     recommendation on Q101 was changed to no.)
     - **Built without a ruling (item 14's class):** a failed page restore whose sense also fails
       is never called "cleared" (item 359's rule, finished); the two printed commands that still
       showed a location name unquoted (`volume move ... --to`, `volume deposit add ... --to`) quote
       it; `collection sync` reads an unreachable unit directory with `try_exists` and refuses it
       (the rule of item 105), and its dry run walks the folders it would create so it agrees with
       the real run (item 220); the escrow-identity audit finding names no single key when several
       are unrecognised and points to the cover sheet's fingerprint; `lifecycle-suite.sh`'s
       `restore raw-volume` checks read the exit status; `scripts/upgrade-mhvtl.sh` is executable
       again; the operator docs name 2.5.0 and match the binary's messages.
     - **`install-systemd.sh` refuses a `'` in `--tapectl-home` (Q98).** Such a path rendered a
       `tapectl-op` that was a shell syntax error, and the install still said it succeeded.
     - **`volume abort --json` says `writable: false` (Q99)** for an unsealed volume that cannot be
       written again (retired, quarantined, erased), and not otherwise.
     - **`drive status` lists volume sessions on other drives under their own heading (Q100),**
       not under this drive's "free" line.
     - **RESTORE.sh (Q102, Q103; one re-pin).** `--path` no longer feeds tar a hard link's first
       name that is already present and passed its hash check (unless `--overwrite`): a later slice
       failing its hash deleted the good copy (reproduced). The lost-unit message is also given when
       `--unit` or `--path` names a unit whose tenant envelopes did not open, and when only one tenant
       exists; the "restore them from another copy" verdict names `--unit NAME --to DIR/NAME`; the
       dead `GAVE_UP` branch and its `absent.paths` terms are removed. A tape carries the script it
       was written with: tapes written before 2.5.0 keep the old one.
     - **`collection add --exclude` skips an unreadable folder above `unit_depth` (Q104),** only when
       the exclusion matches a directory pattern, as sync's walk does.
     - **Not built (Q101):** RESTORE.sh does not pass `--keep-old-files`. It would change what a
       continue or repair run may replace, and the data-loss case it was meant for is fixed by Q102.
     - **Erratum to item 303:** its last sentence ("RESTORE.sh, which runs tar with the same flags,
       does the same") does not hold. RESTORE.sh passes neither `--keep-old-files` nor `--overwrite`
       (GNU tar's default replaces an existing file); it guards with its own refusals (a non-empty
       destination, item 359's hard-link refusal). It can therefore apply the `./` member's metadata
       in a non-empty `--overwrite` destination, which tapectl's reader never does. Filed.
     - **Erratum to item 359:** the `volume abort` bullet read backwards. Before the fix, the text
       for an unsealed volume that is retired, quarantined or erased promised that `volume write`
       would write it again; after it, the text says what the status allows (a retired volume can be
       unretired, a quarantined one is replaced by `volume init`, an erased one is final).
     - **Filed, not built:** `drive cartridge_facts`/`standing` swallow catalog errors (U8); the
       early-warning event's `bytes_at` counts files re-sent after an LBP retry twice (C3); the repair
       path (`--paths-from`) still replaces a differing unnamed first name; the scrub is
       slice-granular; the operator guide's size figure for RESTORE.sh is stale; the unquoted
       location in `location.rs` and `setup.rs`; `docs/troubleshooting.md` shows the single-candidate
       wording of the escrow-identity finding only.

361. **Review round 12.** (2026-12-19; the CTO accepted Q105-Q107 as having no downside beyond
     the stated minor costs; Q108 is held for an explicit answer.)
     - **Built without a ruling (docs, merged #731):** `concepts.md` no longer says an old
       `min_copies_for_tape_only` key's error names the new keys (item 258(d): it is an unknown key);
       `keys-and-recovery.md` quotes RESTORE.sh's real `missing required tool(s): ...` text, its real
       list of modes that need `tail`, and drops a non-root `note:` line nothing prints; the 1.x
       `NOTE: only '<unit>' was restored` entry is replaced by the real `multiple units found` FATAL and
       a new entry for the lost-unit WARNING, FATAL and INCOMPLETE texts.
     - **Q105: `install-systemd.sh` refuses `'`, `"` and `%` in `--home`, `--tapectl-home` and
       `--backup-dir`, and `%` in the binary path.** Q98 covered only the `tapectl-op` wrapper; the same
       paths go into systemd `Environment=` and `ReadWritePaths=` lines, where an unbalanced quote or a
       bad specifier drops the line with a warning, a balanced pair is silently stripped and `%h`
       silently expands, so the 03:00 backup lost its directory while the install reported success
       (verified with `systemd-analyze verify`, systemd 259.9).
     - **Q106: `config check --json` gains `unreadable_dotfiles`,** an array of what the human report
       prints for unreadable `.tapectl-unit.toml` files, named in `docs/configuration.md`.
     - **Q107: RESTORE.sh puts a named unit in `--to` itself only when at most one `--unit` was named**
       (Q103 chose by the survivors: `--unit A --unit B` with B lost wrote A into `--to`, not `DIR/A`,
       against the usage text, and the printed remedy then put B inside A's files; continuing such a run
       was refused with the same command again). The lost-unit remedy's wording is given per mode:
       continuing one unit, `--path` and `--list` with several units do not get "restore each from another
       copy" where it misleads. One re-pin, one u26 proof; tapes already written keep the old script.
     - **Held, Q108:** whether `--all` with one surviving unit also goes to `DIR/NAME` (it has the same
       orphaning hazard; its present shape is pinned by `tests/heir_restore.rs`, not by a ruling).
     - **Filed, not built:** `--paths-from` repair does not skip a passing hard-link first name;
       `choose_repair_unit` still says "not in the envelope(s) your key opened" for a lost unit; the
       NAME_REFUSED and AWK_REFUSED verdicts still say `--to DIR`; the NOTE "hard link(s) ... first name
       ... checked too" is untrue for a skipped first name; Q100 leaves volume holders in place for a held
       or unknown lock; the Q102 test is a third-link check, not end-to-end (no fixture).
     - **2.5.0 tag checklist:** Cargo.toml to 2.5.0 and `docs/releases/2.5.0.md`, naming the RESTORE.sh
       text changes, `volume abort --json`'s `writable`, the `drive status` heading, the collection
       add/sync fixes and the installer refusals (`first-run.sh --upgrade` refuses a tag without notes).

362. **Q105-Q107 built (merged #733, #734).** (2026-12-19)
     - **Q105:** `install-systemd.sh` refuses `'`, `"` and `%` in `--home`, `--tapectl-home` and
       `--backup-dir`, and `%` in the binary path, naming the path and the character before anything is
       rendered. A dry run or `--render-dir` refuses too. An existing install whose path holds one of
       them is refused on its next re-run.
     - **Q106:** `config check --json` carries `unreadable_dotfiles`, an array of
       `{unit, dotfile_path, reason}` objects (`[]` when none), named in `docs/configuration.md`.
     - **Q107:** RESTORE.sh puts each unit in `DIR/UNIT` whenever more than one `--unit` was named, a
       lost one included; the lost-unit remedy is worded by the mode it stops (a whole-unit run that goes
       on keeps "from another copy into a new or empty directory: --unit NAME --to DIR/NAME"; a
       continuation, `--path` and `--list` say to run the same command on another copy). Pin moved
       e7f2b6a3 to 964b1aea (242,388 bytes), in its own commit. `--all` is unchanged.
     - **Held, Q108:** `--all` with one surviving unit still lands in `--to` itself.
     - **Filed, not built:** `--unit A --unit A` counts as two named units (`UNITS` is not deduplicated at
       parse), so it goes to `DIR/A`; plain `--list` with some units lost lists the survivors and says
       nothing about the lost ones; the Q106 test checks the JSON helper, not the printed
       `config check --json` end to end.

363. **Review rounds 13 and 14; Q108-Q113.** (2026-12-19; the CTO asked whether any recommendation
     had a real downside, was told only Q110's size and Q108's one extra flag on a damaged copy, and
     ratified all recommendations.)
     - **Built without a ruling:** round 13's docs (CLAUDE.md's `operations.rs` line, the installer's path
       refusals in install.md and troubleshooting, the Layout N heading, RESTORE.sh's disk-full and
       continue text, two per-unit refusals, audit's `policy_unresolvable` rows; #736); one systemd
       reason for Q105's refusals with the test asserting on the reason (A3); `policy_unresolvable` says
       every per-unit check was skipped (A4); `config get` quotes `copies_at` keys that need it (A5); a
       `volume rewrite` refused after its read restores `released_at` with `staging_path`, so a partly
       released spanning set is no longer demoted to `cleaned` with an owed slice orphaned (W1); a
       relative `--backup-dir` is refused (F1); step 14's printed command under `--profile none` matches
       `upgrade_child` (F3).
     - **Q108:** RESTORE.sh counts distinct unit names, chosen and lost, for both the destination rule
       (more than one: each to `DIR/NAME`, `--all` with one survivor included) and the no-flag "multiple
       units found" refusal, so a damaged copy behaves as a good one. A tenant key that sees one unit
       still restores into `--to`. Supersedes item 362's "`--all` is unchanged".
     - **Q109:** one shared `scripts/lib/install-values.sh`, sourced by `first-run.sh` and
       `install-systemd.sh`, holds every path and value refusal (with F2's full `TAPE_IONICE` rule and
       F1); `first-run.sh` runs it right after the home is computed, before any side effect, so
       `--upgrade` and `--from` re-entry are covered.
     - **Q110:** one RESTORE.sh continue-command builder (shell-quoted, carrying `--version` and the
       other flags given) serves the full-destination verdict (R1: the last unit gets `--to DIR/NAME`),
       the quit verdict (R2: names the units not begun), the three disk-full FATALs (Q1) and the rerun
       refusal (names chosen units never begun); a continuation's lost-unit wording allows the directory
       where the earlier run stopped (R3); a later full disk no longer hides an earlier unit's tape damage
       (Q2); printed commands are quoted, never `?`-substituted or cut (Q4). One re-pin.
     - **Q111:** File 1 no longer tells the heir to finish a stopped `--all` with `--overwrite` (Q3); its
       pin moves in a commit of its own.
     - **Q112:** `first-run.sh` step 5 refuses when the service account's home is missing, and makes the
       tapectl home only when its parent exists (item 199's rule), so an unmounted disk never gets a
       second home on `/`.
     - **Q113:** tapectl's own restore names a full destination: tar's "No space left" stops the copy
       search, the verdict says the disk is full, and `restore volume` stops there with the per-unit
       command to continue (C1, C2).
     - **Filed, not built:** the #502 refusal still suggests a `--backup-dir` Q105 refuses, reachable only
       by an install broken before Q105 (A2); `restore volume --fail-fast` opens the drive when a planning
       refusal already settles the run (C3); one invalid catalog unit name refuses the whole set with no
       `--unit` (C4).

364. **Review round 15: the fixes that needed no ruling (merged #742, #743, #744, #745).** (2026-12-21;
     the CTO's standing rule of 2026-12-17: a small, high-confidence, low-downside fix is built and
     recorded, then reported. Round 15's 27 questions, its section 3, wait on the CTO.)
     - **Built without a ruling, wave 1:** #742 (tape, restore, verify: a pending verification is
       never recorded, a retired volume is refused before the drive, volume and location not found
       before the drive, `coverage::status_is_erased`, `Evidence.files_passed` counted in tape files with
       no JSON key, the `restore file` edges, the sweep pairing check, a second pax `x` header
       refused); #743 (catalog, collections, units, staging: the scoped `stage clean --unit U --version V
       --force`, `VolumeSealUnreadable`, one unresolvable dotfile no longer stops `collection status`,
       `--limit` reports what it cut, the newest purged version refused by `catalog list`, `verify_age`
       over eligible holders only, `discover` reactivates); #744 (setup, the installer scripts, the Heir
       Kit and the docs drift).
     - **Built without a ruling, wave 2 (#745):** a hung-up terminal no longer panics a run and io
       errors name their path (#29); one JSON emitter, times in RFC 3339 with every key unchanged, exit
       rows 130 and 101 (#52); a catalog from a newer tapectl refused by name at open, the baseline
       schema's sha256 pinned (#43); `config check` names dead excludes, inherited algorithm and level,
       archive-set drift, and runs the slice cap over the catalog's archive-set rows (#42's build parts,
       #25); stage create judges a change by mtime as `unit check-integrity` does, tar runs as the probe
       resolved it, an LBP refusal counts only for its session (#48); the man pages held exactly by
       `tests/man_fresh.rs` in place of CI's man-drift job, CI runs `check-docs.py`, dialoguer,
       bytesize and indicatif removed (#55); wording (#51); wave 1's residuals.
     - **One exit code moved, within the entry:** a catalog archive-set row over the slice cap now makes
       `config check` exit 2, as the same breach in `config.toml` already did (it exited 0). #42 named
       running the cap over the rows; the CTO may still make it a note.
     - **Installer:** `first-run.sh` step 2 checks `setfattr` and `getfattr` and installs `attr` (the
       tests need them); `home2-prep.sh` installs `attr` and `python3`. Proven by `bash -n` and the
       source-text tests only, never on a host.
     - **Round 14's residuals accepted as filed:** r22-s's install values do not check `UNIT_BDIR`,
       accept a relative `--tapectl`, word an `ionice` refusal as "sudo refused", and do not guard
       `/etc/tapectl/home`; r22-c's per-unit continue command is text only and carries no `--device` or
       `--key`; r22-r's RESTORE.sh leaves a unit stopped by a FATAL looking finished to a rerun, does not
       carry `TAPE_DEVICE` into the printed command, and has no test of R2's ordering.
     - **Harness:** the full-suite script no longer takes the build lock per test binary; the one-heavy-
       job rule keeps one full run box-wide.
     - **Not built:** #42's level reset when the algorithm changes (it amends item 287; asked);
       the 2M-file perf measurement; the parts of each entry REPORT.md section 3 asks about.
     - **Filed, not built:** `scheduled_backup` can fail with ETXTBSY under load (a test flake, seen
       once in wave 2's run); `docs/design/v3-implementation-plan.md` still names
       `tests/man_matches_help.rs` in a finished stage's fence, left as history.

365. **Review round 15's questions, Q1-Q27 and Q-364.** (2026-12-21; the CTO ratified every
     recommendation of REPORT.md section 3 as written, and item 364's Q-364.) Where a recommendation
     says no, not now, after the tag or after the drill, that is the ruling: nothing is built for it now.
     - **Q1 (B2-1):** the default release frees a covered unit pinned only by aborted or failed rows that
       nothing can re-confirm; a re-confirmable sealed abort keeps its pin.
     - **Q2 (G1-1, G1-2):** erase refuses when File 0 gave no uuid and a serial-less cartridge row holds
       a live volume, naming `cartridge edit --serial`.
     - **Q3 (X2-2):** `stage clean` reclaims `.tar.age` files under released prefixes that no row names;
       clone directories keep their age rule.
     - **Q4 (G2-1, G2-2, B4b-5, G2-3):** adoption's condition 3 requires a finished staging; a no-op
       rebuild logs its own event; the event is written in the first transaction. A rebuilt volume with
       no rows gets a runbook note to verify it in full before its staging is released, not a gate.
     - **Q5 (B7-1, B7-2, B7-3, UX3-5):** audit gains four findings: newest version released unwritten,
       newest full verify failed, source vanished, and setup's two places written to `copies_at`. Audit's
       exit codes change on archives clean today; B7-2's `catalog_budget` move is a commit of its own.
     - **Q6 (B7-3):** a missing unit is not held to the tape-only floors now; it is reported first.
     - **Q7 (X4-3):** the dirty scan and `snapshot create` both compare against the newest live version.
     - **Q8 (G3-1, G3-3):** a chip serial is learned only after File 0 matches the label and uuid, and
       after a write's refusals; the parsed capacity bytes are always echoed; `cartridge edit
       --capacity` is added as a row-only edit (a new flag in 2.5.0).
     - **Q9 (B5a-1, G3-2):** one `check_write_medium()` serves write and resume, with a chip re-read
       after the open when the tape reads blank.
     - **Q10 (B4a-1):** a `restore volume` set ends on "stop" or a signal through an exit path, not a
       panic, before the tag.
     - **Q11 and Q27's File 1 line (B4a-2, B10-1, UX4-3, UX4-4, UX4-5, B10-3, B10-5, UX4-1, UX4-7,
       UX4-10, B10-2, B10-4, B10-6, X1-3):** built as one pin move of RESTORE.sh, File 0 and File 1, in
       a commit of its own. `--xattrs`: (a), say only `user.*` is restored. Which script to run: (a), say
       each script reads every older Layout 3 tape (ADR-0017 stands). Q27's File 1 disclosure line rides
       this move, so File 1's pin moves once.
     - **Q12 (SC2-1):** rebuilt tapes that disagree on a unit's owner or name are reported (a JSON key
       and text) and the rebuild exits 1, with no edit; the operator settles it.
     - **Q13 (UX2-1, B8-3):** `unit init-bulk` and `unit discover` exit 1 when a folder was refused or
       errored; `collection plan` and `collection run` refuse an oversize unit with exit 1, not 2.
     - **Q14 (B9-1):** `db backup DIR --keep N` is added and setup renders `--keep 14`; a setup re-run
       replaces the old unit's exact bytes.
     - **Q15 (UX1-4):** no `truncated` key; `catalog search --json` stays a bare array.
     - **Q16 (B2-2, UX1-8):** unscoped `stage clean --force` keeps interrupted-session and owed-span sets
       unless `--unit` names them.
     - **Q17 (SC3-1, PR1-5):** `config get` reading archive sets from the catalog and `warehouse_copies`
       in the table come after the tag; `required_locations` is not folded into `copies_at`.
     - **Q18 (SC3-4):** a layer that sets compression without a level resets the level to that
       algorithm's default. Amends item 287.
     - **Q19 (B6-2):** folder paths enter the content-match stamps; adding or removing a folder makes a
       new version.
     - **Q20 (B6-3, B8-2):** `key rotate` and `tenant reassign` list the affected staged sets in JSON;
       the write does not refuse.
     - **Q21 (G1-3, G1-4):** `mark-erased`'s consent shows below-policy facts; `would_ask` and
       `cartridge_freed` JSON keys are added in 2.5.0.
     - **Q22 (G5-4):** Enter at "mint a new escrow identity" means no, after a paper-ready question.
     - **Q23 (UX1-1, UX1-2, UX1-5, PR1-12, UX1-6, UX2-4):** `--full-confirm-first` is removed; raw-volume
       gains a `--label` alias; the `--device` refusal lists name = path without accepting names yet;
       quick-archive is removed (c); the JSON renames wait for a batched 2.x minor. "Refused by name"
       for the removed flag is read under item 258(d): a removed spelling is an ordinary clap error.
     - **Q24 (PR1-1), Q25 (PR1-2):** `volume rewrite`'s removal and LBP's freeze and removal come after
       the drill.
     - **Q26 (PR1-7, PR1-8):** the two journals stay; the cartridge-health verdicts merge after the drill.
     - **Q27 (X1-3):** recipient-stanza counts join v3 §2's accepted disclosures, in the docs now.
     - **Q-364:** `config check` keeps exit 2 for a catalog archive-set row over the slice cap.

366. **Item 365 built (merged #748, #750, #751, #752; design text #749).** (2026-12-21)
     - **Pins moved, each in its own commit:** RESTORE.sh 2b637e9a (254,682 bytes) to 25076859
       (265,093 bytes), File 0 6bae1e1a to bbe51077, File 1 (LTO-8) 2b2cb814 to aaedf028 and (LTO-6)
       2240ff2e to 50994ba3, in 3614d5d8 (Q11, Q27); the `catalog_budget` audit pin from 16 + 8·LARGE
       to 17 + 8·LARGE statements, in b808acac (Q5's B7-2). The recorded tapes are unchanged and pass.
       Proven in u26 as uid 1000 with the pinned age 1.3.2 and in each PR's CI; the mhvtl gate's heir
       legs are still owed before the release.
     - **Interface added:** `db backup DIR --keep N`; `cartridge edit --capacity SIZE`;
       `restore raw-volume --label` (alias of `--from`); JSON keys `units_disagreeing` (`catalog
       rebuild`), `affected_staged_sets` (`key rotate`, `tenant reassign`), `would_ask` (the retire
       family's and `mark-erased`'s dry runs), `cartridge_freed` (`volume retire`); audit checks
       `released_unwritten`, `source_missing`, `last_verify_failed`; the event
       `catalog_rebuild_unchanged`; the MAM journal hook `write_blank_recheck` (ADR-0013's journal).
       Removed: `collection run --full-confirm-first`, an ordinary clap error.
     - **Amended:** a bound cartridge row learns its chip serial only once the contact proves it
       (File 0's label and uuid match) or at a write's seal (Q8; it was learned at any contact).
       Item 287's level inheritance, by Q18.
     - **Read this way when built:** Q22 asks one question after a printed paper note ("Paper ready?
       Mint a new escrow identity now ... [y/N]"), not two; Q2 builds the refusal only, recording
       nothing against the serial-less row; Q13's `unit discover` keeps exit 0 for a skipped watch root
       (the ruling names folders); Q1 applies to the post-write release, not a bare `stage clean`;
       Q5's checks are audit's only (`status` and `report dirty` unchanged); UX3-5 writes `copies_at`
       only when setup's step 5 adds the places.
     - **The delta review of waves 1 and 2** (six finders, each finding verified adversarially): 22
       findings built without a ruling (#748's w1-tape-1, #751), one filed: `first-run.sh`'s kit check
       counts a folder holding only `COVER.txt` as an earlier kit, where its tidy wants more.
     - **Filed, not built:** RESTORE.sh's `unseal` needs `find`, without which a sealed folder is not
       opened; `Opened` under `--overwrite` also reseals folders already in the destination (end mode
       unchanged); `db backup --keep` names what it pruned in text only; StageSetLacksEscrow's remedy
       prints `--version <snapshot version>`, not the number; one lib test
       (`an_inconclusive_confirm_after_an_lbp_refusal_names_the_file_it_may_have_torn`) failed once
       in three runs; `scheduled_backup`'s ETXTBSY under load.
     - **Waiting on the CTO:** quick-archive's removal (Q23 (c), recorded in item 365, asked again
       because it is used in the lifecycle suite and six operator docs).

367. **Review round 15's delta fixes; Q-PIN2 and Q-QA.** (2026-12-21; the CTO said yes to both.)
     - **Q-PIN2:** RESTORE.sh's pin moves a second time for the fixes the review of item 365's build
       found (#755, its own commit 6a0ec3b8): 25076859 (265,093 bytes) to a67110ca (273,801 bytes).
       File 0, File 1 and the recorded tapes do not move. Proven in u26 as uid 1000 with the pinned age
       and in the PR's CI.
     - **Q-PIN3:** RESTORE.sh's pin moves a third time and File 1's (LTO-8 and LTO-6) once, in one
       commit, for the fixes the review of #754/#755 found (the decompressor verdict of a stopped run,
       a re-run into a read-only root, `bash` in the sudo hints, File 1's GNU tar summary saying
       `user.*` only). Further RESTORE.sh findings before 2.5.0 go into one final move.
     - **Q-QA:** quick-archive is removed (item 365's Q23 (c) stands); the mhvtl gate's erase leg writes
       its volume with the ordinary commands instead.
     - **Built without a ruling (#754, #755, #756):** the review of item 365's build (six finders,
       verified adversarially; 28 findings, 27 standing) was fixed except quick-archive and one refuted
       finding. Exit codes moved to match rulings: a `catalog rebuild` disagreement alone exits 1 (Q12
       as ruled); the retire family's dry run refuses at the Tier-3 floor as its real run does (0 to 2
       there); `config check` again exits 2 for a row over the slice cap under a table within it (Q-364).
     - **Filed, not built:** a second restore into a `--to` whose unit root is recorded read-only cannot
       make its work directory; the tape-group hint's `sudo env ... $0` lacks `bash` when the script was
       started as `bash RESTORE.sh`; a live run on another host sharing `--to` is judged dead by its
       pid; a stopped run's finished units keep the single damage wording; File 1's GNU tar summary does
       not yet say only `user.*` attributes come back (for the next ruled File 1 move).
368. **Review round 15's last heir batch; Q-PIN4.** (2026-12-22; the CTO ratified Q-PIN4.)
     - **Q-PIN4:** yes. The final move item 367's Q-PIN3 promised, carried by #759 with
       Q-PIN3's own: RESTORE.sh, File 1 (LTO-8 and LTO-6) and, new here, RECOVERY.md (tenant and
       operator). File 0 and the recorded tapes do not move. Final pins: RESTORE.sh eabe1268…
       (294,718 B); File 1 LTO-8 334600bb… (115,756 B), LTO-6 96dab070… (115,757 B); RECOVERY.md
       tenant b3f4da92… (26,167 B), operator 0a42bab6… (16,715 B). Proven at c6902ee9, merged 9eb8e8a1: CI; the full suite (5,887 passed; 5 tests with a stand-in
       `rm` failed only under an `rm` wrapper of that shell and pass in CI and u26); u26 as uid 1000; on
       mhvtl the gate 85 of 85 (run-20261222-130158), first-run re-entry, the upgrade from v2.4.0 and
       the lifecycle suite, all GREEN.
     - **quick-archive is gone (#758, 67d43d10),** and `cartridge mark-erased --dry-run` refuses at the
       Tier-3 floor as its real run does (exit 0 to 2 there). The gate's two retire dry-run readers,
       and later `span-acceptance.sh`'s, take that refusal.
     - **An older defect, found by the re-review and reproduced: tar is given
       `--delay-directory-restore`.** The stream is in byte order, so a sibling can stand between a
       folder and its contents (`z`, `z.txt`, `z/h`). GNU tar set `z`'s recorded mode and time at
       `z.txt`: an ordinary user could then not make `z/h` in a `z` recorded without owner write, from
       a sound tape, and any such folder lost its recorded time without a word. The flag is now in
       tapectl's own restore, in RESTORE.sh (where the tar takes it) and in the by-hand commands of
       File 1 and RECOVERY.md. The stream itself is right and does not change, so tapes already
       written restore whole with a reader that gives the flag.
     - **RESTORE.sh, from three review passes:** a `--to` the user cannot write is refused before the
       tape is read, unless it is the root of a unit an earlier run left (which is opened, and given
       its mode back); a mode tar has set is not laid over by the one from before the run, and an
       interrupted run puts the old one back; a unit named under another (`tv/s01` under `tv`)
       restores when the upper root is read-only; a stopped run names every unit whose tar failed;
       every printed command starts `bash SCRIPT`, is quoted whole and carries a non-default
       `TAPE_DEVICE`; an early exit prints nothing of the cleanup's.
     - **File 1 and the closing line say what each tar restores,** GNU tar with and without the newer
       flags, bsdtar and BusyBox tar each on its own, as measured as root and as an ordinary user
       (`volume-format-v3.md` §7.3): bsdtar does not keep the time of a folder that already exists;
       BusyBox tar as root leaves a symbolic link root's. File 1's one-file commands now pass
       `--xattrs --acls`: without them a file lost its ACL silently and its group bits came back as the
       ACL's mask, which can be wider.
     - **A killed tar never ends in success.** tar sets a folder's mode, owner and time only as it ends,
       and writes a link with an absolute or `..` target as an empty file until then; killed before, it
       left folders at 0700 and empty files, and success was reported over them. In RESTORE.sh those
       folders, links and special files go on the damaged-file list, a link counts only as a link, and
       the next run of the same command gives them to tar again; INT, HUP and TERM no longer reach tar.
       In tapectl's own restore the folders are lost paths and the restore is INCOMPLETE, by the exit
       code and JSON shape that verdict already had (it said success, in the first run too).
     - **RESTORE.sh opens a read-only `--to` its user owns** when the run writes straight into it
       (`--path`, `--paths-from`, one unit with `--overwrite`), so the commands it prints run there; the
       mode is given back.
     - **Filed, not built:** `tv` restored after `tv/s01` in an earlier run is refused as not empty
       (`--overwrite` or another folder gets past it); making `tv/s01` moves `tv`'s root time;
       `restore unit --overwrite` as an ordinary user may be refused where a file is missing from a
       read-only folder (from reading only); item 367's live run on another host sharing `--to`; a
       SIGKILL or power loss in a continuing RESTORE.sh run can leave an already whole read-only folder
       open to its owner, and a `.tapectl-damaged-files.txt.new`; the second name of a link can keep
       another version's target after `--overwrite` when the first name's slice is bad (the file table
       does not name the first); a special file counts as there when anything stands at its path; a file
       tar was inside when killed is called damaged though the next run restores it, and so is a listed
       path under `--no-file-check` again; the script of an older tape, going on from this one's list,
       judges a folder or link by its being there; tapectl's own root step only warns when its tar is
       killed, and its "Run again without --no-file-check" does not name `--overwrite`.
369. **Review round 16; Q-PIN5, Q-IMP, Q-CON.** (2026-12-22; the CTO ratified all three.)
     - **The round:** eight finders over the whole code, each finding then put to a verifier told to
       refute it. About 50 defects, none refuted, none called a release blocker. Not a clean round, so
       another follows the fixes.
     - **Q-PIN5:** yes. RESTORE.sh and File 1 (LTO-8, LTO-6) move once more, beyond item 368's "final
       move", for the three false COMPLETEs, the smaller RESTORE.sh findings and File 1's four wrong
       statements. File 0, RECOVERY.md and the recorded tapes do not move. Made in one
       commit, 7024a17f, after item 370's additions: RESTORE.sh sha256 `57a841d9`, File 1 `3e10a038`
       (LTO-8) and `a9173d0e` (LTO-6).
     - **Q-IMP:** yes. (a) `db import` lists, before it replaces a catalog it can open, every volume the
       import would return to service. (b) `catalog rebuild` compares a tape's file list with the
       catalog's for the same version; where they differ the tape is no copy of that version, the
       conflict is named, exit 1. The rebuild compares the two versions' counts
       and the tape's file list with the catalog's rows, both ways: kind, size, link target, sha256 (the
       unit's own dotfile by kind alone). SAME is recorded as before. DIFFER, and UNKNOWN (a hash that is
       missing with a moved time, or a list that one side lacks), get no stage set, no write and no file
       row, so such a tape is never counted as a copy; the rest of it rebuilds. Each leaves a mark on the
       volume, which `audit` names until the volume is given up or a later rebuild finds the version the
       same. `volume retire`, `volume compact-finish`, `cartridge retire` and `cartridge mark-erased` state
       an open mark as a Tier 2 fact; `cartridge erase` erases only what is given up already.
     - **Q-CON:** yes to five. `volume rewrite --resume` that wrote nothing is not `completed` in JSON;
       `volume resume --json` and `collection run --json` carry a short seal's ending keys; a file whose
       mtime moved after the snapshot is DIRTY on a version's first stage too (exit 0 to 2);
       `snapshot mark-reclaimable` refuses a purged version (0 to 2); a restore that ends whole applies
       the root's recorded metadata though a tar run ended non-zero (a broader reading of item 303).
     - **Built without a ruling (told to the CTO):** `cartridge erase` frees a
       serial-less row whose volume is given up; `collection run` stopped after its batch was staged names
       the write; the setup and status commands carry `--home` when it was given; exit 0 to 2 for a barcode
       that is another row's chip serial and for a bad label in `volume import`; `collection sync`
       refuses a nested unit (a warning, exit 1) and names the `unit_depth` that ends it; `stage create`'s cleanup removes only what its run made;
       two items of item 368's filed list, carried by the pin move.
     - **Filed, not built:** WP-4, a seal block with no filemark (a crash between the two) blocks
       `volume resume` (from reading); WP-13, one unit's stage failure ends `collection run`, as
       documented; ARCH-1 to ARCH-8, after the release; WP-14's third
       bullet; a scoped `stage clean --force`; `cartridge unretire`'s next step.
     - **Filed:** `collection status` counts Never Archived units as under-copied and `status` does not: two definitions, each tested; one of them changes a JSON value (#762).
     - **Proof:** with item 371's, at 925a9fff.
370. **The comprehensive review of 2026-12-22; the stop rule; what goes in before 2.5.0.** (2026-12-23; the
     CTO's words: "Ratify Q 1, 2, 3, 4. Q5 I think we should just go for that before the version cut, q6
     ignore this threat as temporary".)
     - **The review:** seven lenses (design, schema, UX, crypto bugs, I/O bugs, gaps, pragmatic use) and two
       verifiers; 30 claims tested, 24 confirmed, 6 partly true, none refuted
       (`docs/audits/2026-12-22-comprehensive-review.md`). Its verdict: the archive is sound (format,
       pipeline, crypto, catalog durability); the way to production is not.
     - **Q1, the stop rule (amends item 346):** the fixes in progress are finished, then ONE bounded review
       pass. Only three classes of finding block the release: (1) a false COMPLETE, or a copy counted that
       is not there; (2) a state with no way out; (3) a sound tape refused. After the pin move of item 369,
       RESTORE.sh and File 1 change only for a sound tape restored wrong, or for what the drill finds.
     - **Q2:** two File 1 corrections ride item 369's pin move, text only: "When no envelope reads" gives
       the last resort (the front index, a key, `age`, `tar`), held by `tests/file1_as_written.rs` on the
       recorded 2.2.0 tape and run with the real age in CI's heir job; and the sentence "same uuid and
       version = same content" is corrected. A slice of a unit continued from another tape carries no uuid,
       so File 1 tells such slices by position, not by uuid.
     - **Q3, into 2.5.0 with no new flag, JSON key or exit code:** one "no drive answers" message (U1); one
       fix per missing copy in `audit --action-plan` (U3); tar's own error line in the refusal (IO-4);
       `stage create`'s quadratic last step (IO-2); a line when a command's health sweep found a drive
       alert (IO-1); `first-run.sh` step 13 never defaults to a sealed label (FR-1) and step 7 waits for
       the word `written` (FR-2), asked again on a re-run that was stopped at the question; `--locked` in
       the build line; the pings and the drill's pass criteria in `docs/handoff.md`; a home with keys and no
       catalog is told `db import` first (P-3).
     - **Q4, the drill:** a second person restores from the paper alone; one tape is read in a second drive
       (#549); `docs/before-tape-only.md` is ticked before any unit becomes tape-only. Until then the
       originals stay on disk. The page asks four copies at the default 2x multiplier.
     - **Q5, against the recommendation:** the deeper changes are built BEFORE 2.5.0 is cut, not after the
       drill. Ruled piece by piece the same day ("are there any downsides ... if not, accept them. if so, ask
       them and explain"; then "accept q1,5,8" and, on the last, "agree, remove it now"):
       migration 002, additive only, with mtimes to the nanosecond and `db backup` exit 0 when only its event
       fails; the import mark with `db settle-import`, an audit check and a `status` line, AND the last-copy
       floor refuses (in `coverage::versions_at_stake`, with no `--force`) when the only other copies are on returned, unsettled volumes; the rebuild-conflict mark
       moves into the same table; `db fsck` judges the catalog's own invariants (exit 1) and `--repair` asks;
       `audit` checks each key file (a wrong key a violation, a missing one a warning, no off switch: every
       private key stays on the host); the extra facts on tape with ONE `MANIFEST.toml` pin; every slice
       decrypted once at staging (`pass_budget` stage pin 3 to 4; asked again if staging slows by more than a
       tenth); the dump reader waits for 2.5.1; the first cut of the command surface and the layered help
       (amends 209, 211, 339 RV-5); exit codes and JSON keys stable within 2.x; `volume rewrite` removed
       before the tag (amends 365 Q24), the by-hand way on the same cartridge proven on mhvtl first.
     - **RESTORE.sh, before the pin:** three changed refusals accepted (a restore of several checks every
       folder and names the short ones before it writes; a folder with only the unit's own file of the list's
       name is not an earlier run; under `--no-file-check` a listed path the table lacks is INCOMPLETE). Two
       hints completed first: `--version` in the words after a repair stopped at its end, and those words at
       two more refusals (review point R1, no longer filed).
     - **RESTORE.sh, a read that fails is never the end of a list** (class 1; the CTO's "Yes" of 2026-12-24
       to the pin of this script, the new stops included). The Ubuntu 26.04 leg was red where this host's
       `rm` wrapper had hidden it: what was left on a damaged-file list was counted by a read whose failure
       was 0. A sweep that fails one tool or one read at a time then found ten more, most of them older
       than this item: bash's `read` ends a loop on a read error as at end of file (the unit loop, the row
       loops, `--verify`: PASSED on a tape with two bad slices), `own_list` took a list it could not read
       for another restore's, and a slice `tail` or `cat` could not read back was a file tar never got.
       Each ended in COMPLETE, PASSED or "whole" over missing files, or left a damaged file off its list;
       each now ends the run (`rows_read`, `own_list`'s status 2, `only_unread`, which knows a stopped
       reader by SIGPIPE or by the words "Broken pipe" of GNU, uutils and BusyBox). Nothing changes on a run
       where every read succeeds: 27 kinds of restore gave the same output and tree before and after.
       By reading only: the clean-up of a stopped run (`scrub_inflight`).
     - **`tapectl unit remove`** (new): a unit no tape holds, Tier 2, never a file of the source.
     - **`init` and `setup`** refuse a home with key files and no catalog.
     - **Q6:** the development machine's access to home2 is temporary; the threat model does not change.
     - **The three rules left out of `db fsck`:** a sticker that is another cartridge's chip serial, a sealed
       volume with no seal date, and a volume and its cartridge in two places. Ordinary commands make all
       three, so each would have failed a sound catalog, and the daily backup with it.
     - **`key_files`, narrower than designed:** a missing private half is named only where the catalog
       recorded that this home wrote it (from 2.5.0); a key rotated out that no tape in service is sealed to
       is not named, since rotating is the way out of a lost file. The escrow key is left out.
     - **`volume rewrite` removed:** its two tables go in migration 002, an unfinished one leaving an event;
       the JSON key `held_by_pending_rewrite` goes with it. On the same cartridge the way is by hand, and is
       a scenario of the lifecycle suite (`in-place-compaction`).
     - **On tape, "not recorded" is never guessed:** a tape states a version's day, what it left out and the
       tapectl that staged it only where the writer's catalog recorded them. A version snapshotted before
       2.5.0 and staged anew by it states the tapectl alone. `staged_at` and `tar_command` go to the on-tape
       `catalog.db` only beside a `tapectl_version`, because rebuilds up to 2.4.0 invented `staged_at`.
     - **Every slice decrypted at staging (Q10):** in memory, from the same blocks that go to the slice's
       file, on one thread for the stage; a slice that does not come back as its cut is removed and the stage
       fails. `decrypt_proof` names the keys whose files opened every slice; the escrow key's never can, its
       secret being on paper. A key file that is another key refuses the stage before the source is read, the
       operator's for every tenant. `pass_budget`'s stage pin moved 3 to 4 in that commit. **Cost, release
       build, 4 GiB in 4,003 files, eight pairs run in turn, a settled disk:** 5.1% more time on the mean,
       7.6% on the median, single pairs from 4% less to 16% more; under the tenth at which the CTO was to be
       asked. A first five pairs, one of them spoilt by a cold start, agree (6% over the other four).
     - **The one bounded review (Q1), at 7482f74b:** three reviewers (the catalog and copies; staging, tape and
       restore; the operator's way through), the three classes only. Five findings, each run or read back in
       the code, all built with a failing test; no further round.
       (a) `db import` over a catalog that never held the backup's volumes (runbook C: `init`, then the
       import) was recorded as compared, "none came back": a tape erased since counted again and, at a floor
       of one, the last real copy could be given up unasked. A volume the replaced catalog has no row for now
       makes the import "not compared in full", and names it.
       (b) `key rotate` and `tenant reassign` advised `stage clean --force` for a set whose source was gone.
       They advise it only where the version can be staged again.
       (c) `snapshot mark-reclaimable` and `report reclaimable` trusted a superseding version whose copies all
       came back with an unsettled import. It is a blocker, so the command asks.
       (d) `catalog rebuild` refused a whole sound tape that holds two stagings of one version, which
       compacting two copies onto one tape makes (since 1.1.0). A block is matched by its ciphertext first,
       and by the volume only when the set is no other block's of that tape. tapectl's restore picks the
       staging the tape holds whole.
       (e) A rebuild after `snapshot purge` called the sound tape a conflict and advised retiring it. A purged
       version is judged by its figures and stays purged.
     - **Filed from it:** RESTORE.sh takes the later of two stagings of one version, so where a tape holds the
       earlier whole and the later as a range it asks for other tapes (never a mix, never COMPLETE over a
       gap); `stage clean`'s line that names `--force` does not say the slices may be the only copy; after a
       settled import `audit` may name the good tape as a compaction candidate; a purged version whose size
       alone differs is not marked.
     - **Built under the three-class rule after the last reviews:** an empty version staged twice is the
       same on its second tape (it read `unknown` for ever); a path only the catalog's version lists is a
       difference; a refused and a merged mark say how they end; `volume compact-finish --json` carries
       `version_conflicts`.
     - **Taken out again:** `status` and `audit` no longer name a folder inside a `tape_only` unit (they
       named it beside `collection sync`, which refuses it). New content under a tape-only unit's folder
       is archived by `snapshot create` and `stage create` on that unit, and nothing names it. Filed.
     - **Filed, not built (the script is frozen):** RESTORE.sh R2 (a refusal where every unit is whole has no closing sentence), R3 (the
       folder check runs under `--no-file-check`), R4 (`kill -9` during the check leaves a read-only
       folder writable), R5 (File 1 does not say tar may be silent after a gap), N1-N7 of
       the last review; and from the sweep, one folder's permissions, never a file's bytes: a `tar --version`
       that fails leaves tar without its permission options (the run says it does not know this tar), a
       `chmod` that fails as the run ends leaves a read-only folder writable; a `tar.room` that cannot be
       removed makes the run wait up to ten minutes and end INCOMPLETE. From the review itself: C-2, C-4, C-6, IO-5, P-10, U2, G5, DA-7.
       From the catalog work: slices left on disk by a stop between `unit remove`'s commit and its delete;
       a stray file in `keys/` sets off the `init` refusal; the lost-catalog message for an X25519 escrow or
       `--no-escrow`; after a compaction whose destination sealed short, "still staged" may be said of slices
       the release took; `stage clean` and the automatic release count returned volumes as copies;
       `--repair --dry-run --json` puts the rows on stderr only; `stage create --json` and `collection status
       --json` give `[]` for a left-out list that is not recorded.
     - **Proof:** with item 371's, at 925a9fff. The final RESTORE.sh (`57a841d9`) in the Ubuntu 26.04 container
       as uid 1000, with the real age: 457 passed, 0 failed (2026-12-24, at 161318e4).
371. **The comprehensive review of 2026-12-25; the owner's ten answers.** (2026-12-25; the owner's words:
     "Ratify both", then "Ratify all except defer second drive indefinitely,", then "Q9 yes".)
     - **The review:** seven lenses and two verifiers over 1dd8a505; 32 points tested, 29 confirmed, 3 partly
       true, none refuted (`docs/audits/2026-12-25-comprehensive-review.md`). Four were of item 370's
       blocking classes.
     - **The four, built with a failing test each:** `restore --overwrite` wrote through a file's other names
       (below); `db import` brought back, unsaid, a warehouse deposit removed since the backup, and a tape's
       older place; `unit remove`'s and `audit`'s words led to deleting staged slices that were the only
       copy. One judgement now says "may be the only copy" (`src/policy/only_copy.rs`), and every command
       that deletes such slices or names the deletion says it, the write first.
     - **Built without a ruling (told to the owner):** `first-run.sh` never walks past an unconfirmed escrow
       secret; a secret key given where a key file belongs is refused and never repeated, in an old log's
       line too; a symbolic link that leads elsewhere is DIRTY (exit 0 to 2); `snapshot delete` refuses while
       a stage of that version runs (0 to 2); an answer typed after a Ctrl-C is not consent; an import's way
       on begins with the rebuilds; `unit remove` no longer reads the file records once per path;
       `mark-tape-only` says that no command undoes it; the drill's text in two parts.
     - **The morning's two:** `catalog locate`'s budget is pinned at no full scan; `unit mark-tape-only`
       refuses, with no `--force`, where every copy came back with an unsettled import.
     - **Q1, `--overwrite` replaces and never writes into a file** (volume-format-v3 7.1, `restore unit` and
       `restore volume`). tar gets neither its `--overwrite` nor `--keep-old-files`. An ordinary user
       can now replace a read-only file and restore into a folder without owner write. No tape byte moves.
     - **Q2:** the candidate writes and restores one small tape on home2's real drive before the tag (home2's
       hold is lifted for that alone), and part 1 of the drill passes on copy 1 before L6-0002 is erased
       (amends item 268's order).
     - **Q3, against the recommendation:** no second drive is bought; #549 is put off without a date.
       **Q9:** the line of `docs/before-tape-only.md` that asks for one stays, so no unit becomes tape-only
       and the originals stay on disk until a tape has been read in a second drive. The drill runs with the
       one drive there is.
     - **Q4:** no review round and no feature until the drill's result; the automatic suites go on.
     - **Q5:** a third recorded tape, `recorded-2.5.0`, before the tag: two tapes with one unit across them,
       and a file a pattern left out. `scripts/record-recorded-tape.sh` makes both.
     - **Q6:** `TAPECTL_WARNINGS_HEALTHCHECK_URL`, a second check of the weekly audit, red on warnings and on
       violations until the audit is clean. A warning is still no failure, and the run's result is as it was.
     - **Q7:** `stage clean --force` and `snapshot delete --force` ask where they delete what may be the only
       copy; `--yes` answers; with neither they delete nothing (0 to 2).
     - **Q8, for 2.5.1:** `unit mark-active`; `setup` waits for the escrow secret; a plan after a lost tape;
       reading the envelopes back; `location rename`; a test of the static program; the dump reader; the
       rest of the review's list.
     - **Proof:** at 925a9fff (2026-12-26). GitHub's CI green, the heir suites with the real age. The full suite
       on the development machine at 881e0b1a, whose program is the same: 6,084 passed; 5 tests with a
       stand-in `rm` failed only under that shell's `rm` wrapper, and pass in CI. On mhvtl: the gate 85
       of 85 (run-20261225-235707), first-run re-entry 35 checks, the upgrade from v2.4.0 30, the
       lifecycle suite 453 passed, 17 skipped, 0 failed, all GREEN. In the Ubuntu 26.04 container as uid
       1000, with the real age: 468 passed, 0 failed (heir_restore 291, heir_restore_s6 123,
       file1_as_written 20, heir_orphans 4, the recorded tapes 8, 12 and 10). The recorded pair was
       written at 881e0b1a. Each new test was seen to fail on the code before its fix. **Q2's
       real-drive test:** at 03d453cf, 2026-12-26, a static release build on home2's drive: 53 of 53
       (`docs/runs/2026-12-26-2.5.0-real-drive.md`).

372. **2.6.0 before the drill: a package, a guided setup in the program, standard places.** (2026-12-27; the
     owner's words: "i want you to go ahead with 2.6.0 NOW, before we go through our drill any further.
     ratify all recommendations. build a comprehensive plan/instructions for implementation & complete any
     research/design ahead of implementation", then "ultracode as needed, make all improvmeents, changes;
     hold on integration testing (stick with unit tests) to try to get as much change done asap and then
     test comprehensively after".)
     - **The order.** home2's fresh start on 2.5.0 stopped on 2026-12-27 with the program installed and
       the service user made, before `init`: no home, no escrow identity, nothing permanent. It goes on
       with 2.6.0. Item 371 Q4 ("no feature until the drill's result") and item 319's freeze are lifted
       for this scope alone; the drill itself is as ruled.
     - **Ratified:** standard Linux places, each changeable in config, keys no longer beside logs; a
       `.deb` and a tarball on each GitHub release, no apt repository; on home2's shared disks one folder
       per project per disk; while building, unit tests only, and the whole proof after
       (`docs/design/v2.6-install-plan.md` section 11).
     - **The plan** is `docs/design/v2.6-install-plan.md`; its inventories are
       `docs/research/2026-12-27-install/`. `scripts/first-run.sh`, `install-systemd.sh`,
       `contrib/hosts/home2-prep.sh` and the shell profiles are retired. This amends item 6 of
       2026-09-24 (the one entry point is now the package and `tapectl setup --system`), items 192 and
       228 (the upgrade and home2's path leave the script), and item 227 for the system mode (its root
       lines are run through sudo after a yes; the user mode prints them as before). Items 58, 62 and
       213 stand: no sudoers line or limits.d grant for priority, and tapectl is never run as root
       against an archive.
     - **Nothing that reaches a tape changes:** no pin, no recorded tape, not `RESTORE.sh`, not File 1.
       A single-folder home (`--home`, `TAPECTL_HOME`, `init`) works as in 2.5.0, because tapes already
       written and the Heir Kit's paper say so.
     - **The number.** Item 201 would make this 2.5.1 (no on-tape byte, no removed command, item 232). The
       owner named it 2.6.0. Item 201 is amended: the minor also moves when the way a host is installed,
       or where its files live, changes.
     - **Proposed by the coordinator under these rulings, built as written, the owner's to overrule
       before the release** (the plan's section 12): the `[paths]` table and the system config's rung;
       `setup --system` and its flags, the answers file, the hidden `setup-service`; `tapectl rehearse`
       and its record in the state folder; the new `status` lines; the operators' sudo rule as a setup
       question, narrowed to the one program; no in-place move of a host the script installed, and so no
       upgrade leg in 2.6.0's chain (as item 337 for 2.2.0); the package carrying upstream's age 1.3.2
       and no tar; the upgrade's safeguards in three places (the package's scripts only refuse, the
       program copies its catalog before it changes the schema, `setup --system` finishes), the way
       back being the previous release's package. Not built: a root helper for priority, a static
       tar in the package, an apt repository.
     - **Ruled when it was built and tested** (2026-12-29; "ratify all"): (Q1) the candidate is tried on
       home2 before the tag, and the trial is the first half of home2's real fresh start: the package from
       an unpublished release-type build, the setup, the escrow paper, the rehearsal on the test cartridge
       EW7VWMVKF6. The released package is installed after the tag and the Heir Kit made again before
       L6-0001 is written. (Q2) The choices above and in the plan's sections 12, 15 and 16 stand. (Q3) The
       branch is pushed and merged once its checks pass; the tag is asked for by itself.
