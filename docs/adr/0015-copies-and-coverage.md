# Copies and coverage: what counts as a copy, the floors it is held to, and what the audit says

Status: Accepted, 2026-12-04. A gathering of ruled items; it decides nothing new.

What a copy is, how copies are counted, the floors they are held to, where they sit, whether
the escrow key reaches them, and what `audit` says about them were ruled across ADR-0004,
ADR-0006, ADR-0011 and some forty amendments of ADR-0012, each amending the ones before. This
record gathers them into one current decision, so that a reader does not have to read
ADR-0012 in order. ADR-0012 is not edited, and where this record and an item differ, the item
wins. Items numbered below 36 are cited with the date of the amendment that numbers them
(ADR-0012 restarts its numbering in each amendment until 2026-10-12); the amendments with no
numbers are cited by date and issue.

## Context

ADR-0004 ruled in July 2026 that seal status alone decides whether a volume is a copy, and that
the age of the evidence is shown and never gates. The 2026-09-13 review then found the count
wrong in kind: it counted volumes holding any version of a unit, so v1 on one tape and v2 on
another read as two copies (#153, ADR-0012 body). Quarantine, spanning, per-location targets
and the tape-only multiplier each changed the count again (#242, #478, #493, #423). The code
that holds the count is `src/policy/coverage.rs`, `src/policy/escrow.rs` and
`src/policy/evidence.rs`.

## Decision

**A copy is identical content** (ADR-0012 body, 2026-09-14, #153). If any data was added or
removed it is a different thing and not a copy. A unit is as covered as its least-covered
current version; a released (`reclaimable`) version is not in that minimum
(`src/policy/coverage.rs:924`). So that a version names content, `snapshot create` mints a
version only when the walk differs from the unit's latest current snapshot by its
`checksum_mode` (ADR-0012 body). That rule compares against the latest current snapshot only:
reverting to an older version's bytes mints a new, identical version, which counts its own
copies, zero at first (correction of 2026-09-17, #206;
`src/staging/mod.rs:5704`). Whether to compare against every live version was parked on #206
and never put to the CTO; no later item rules it.

**A volume counts when it is sealed and its medium is not known bad** (ADR-0004; 2026-09-17
amendment, #242). `volumes.status` is the operator's fact (`initialized`, `active`, `sealed`,
`retired`, `erased`) and `volumes.observed_condition` is what tapectl observed of the medium
(`ok`, `quarantined`) (`src/db/migrations/001_baseline.sql:378-400`). A copy is
`status = 'sealed' AND observed_condition = 'ok'` (`src/policy/coverage.rs:54`, `:84`).
Only a readback that proves the medium bad, bytes that came back and hashed wrong, sets the
condition; a drive or transport error sets nothing (2026-09-17 amendment, #234, #239). A
confirm that did not succeed is `Inconclusive`: it does not seal and does not touch the
condition (2026-09-18 amendment, #260). A passing full `volume verify` sets the condition back
to `ok`; a partial verify does not (2026-09-18 amendment). Two volumes on one cartridge are one
copy: a plan that puts two copies of one batch on the same cartridge is refused (item 26 of
2026-10-07, #144; `src/policy/coverage.rs:2221`). A warehouse deposit of an eligible volume is
a copy too, and its weaker evidence is shown, never subtracted (ADR-0006;
`src/policy/coverage.rs:880-923`).

**A version is counted slice by slice** (items 76, 127, 138). A slice's copies are the distinct
eligible volumes holding it in a `completed` write, or written in a `range` write. A version's
copies are, for each of its stage sets, the copies of that set's least-covered slice, summed
over its stage sets; slices of two stage sets never combine (items 102, 127). Each tape,
deposit and place is credited to the lowest-numbered stage set of the version it holds, so two
stagings of one version on one tape count that tape once (item 138;
`src/policy/coverage.rs:584-600`). With whole writes only this is the plain count of eligible
volumes (item 138). A version becomes `current` once every slice is on a sealed volume (item
128).

**The copy floor is the larger of `min_copies` and the sum of `copies_at`, times the tape-only
multiplier** (item 4 of 2026-09-29; items 15 and 34 of 2026-10-07; items 43, 46, 149, 156,
261). `min_copies` is the total floor, read from `[defaults]` or an archive set (item 4 of
2026-09-29, #348); a dotfile cannot set it (`src/unit/dotfile.rs:113-146`). `copies_at` is a
map of per-location targets, set in the dotfile as `[policy.copies_at]`, in an archive set or
in `[defaults]`; the most specific layer that sets it wins whole, and an archive set's
`required_locations` counts as one copy at each name, toward the floor (items 149, 155, 156,
261). The targets a dotfile resolves to are frozen into the catalog, so a unit whose source is
gone keeps them (item 148). For a `tape_only` unit, every copy floor and every per-location
target is multiplied by `[compaction] tape_only_safety_multiplier`; the count of distinct
places is not (items 43, 46; `src/policy/coverage.rs:1201`, `:1216`). Every caller computes a
floor as `copy_floor(config, resolved.copy_floor_base(), status)`
(`src/policy/coverage.rs:1216`; `src/policy/mod.rs:93`). The code defaults are `min_copies =
2`, `min_locations = 2` and a multiplier of 2, so a tape-only unit needs 4 copies in 2 places
(item 46; `src/config.rs:1038-1043`, `:1193-1195`).

**Places are locations, and a cartridge's place is its volumes' place** (ADR-0011). A copy
"at X" is an eligible tape whose recorded location is X, or a deposit at X, counted at the
least-covered slice and the least-covered current version, as every other count is (item 150).
A tape written for X counts at X once it is moved there (item 150). Each place counts once per
slice, never once per tape (`src/policy/coverage.rs:970`). `[defaults] min_locations` is a
count of distinct places that only a `tape_only` unit is held to; it was named
`min_locations_for_tape_only` until #348 and kept its meaning (item 4 of 2026-09-29; item 46;
`src/policy/coverage.rs:1258`). A target may name a warehouse, met by deposits
(item 157). `stage for-location` and `volume write --for-location` work out and write the need
at one place (items 151, 152, 158), and `report needs` shows it (item 160).

**Freshness is shown, never gated** (ADR-0004). A copy's evidence is the start of its newest
full readback; a continued readback is dated from its oldest checkpoint, and a continuation
older than the interval reads everything again (items 1 and 30 of 2026-10-07).
`verify_interval_days` is set in an archive set or `[defaults]`, never in a dotfile, and is
365 when unset (items 66, 75; `src/config.rs:1010`). A destructive command shows the age of the
coverage it relies on (ADR-0004; `src/policy/evidence.rs:1-3`). `writes.write_verified` means
the write was fully read back; a quick confirm leaves it unset (item 24 of 2026-10-06).

**Escrow coverage asks whether the current escrow key opens the bytes** (ADR-0005; #137). It
reads each stage set's recorded recipient list, the Receipt, and has three answers: covered,
gap (the escrow key is not on the list, or the list is missing or unreadable on a row staged
here), and unknown (a row rebuilt from a tape that carried no list), which every gate treats as
a gap (`src/policy/escrow.rs:94-127`). It looks at volumes that hold bytes, `active` or
`sealed` and not quarantined, not only sealed ones (`src/policy/escrow.rs:47-60`;
`src/policy/coverage.rs:113`). One query serves `audit`, `report copies`, `catalog locate` and
the write's pre-flight (`src/policy/escrow.rs:228`). The Heir Kit, its staleness and
attestation are ADR-0017's.

**Where the rule lives** (2026-09-17 amendment, point 1, #96). `policy::coverage` is the sole
owner of every `volumes.status` and `observed_condition` predicate, and the copy and place
counts are one expression each, never inlined (`src/policy/coverage.rs:84`, `:924`, `:970`).
`policy::escrow` owns the escrow verdict and the query behind it (`src/policy/escrow.rs:1-10`).

**The audit is advisory** (ADR-0004; item 19 of 2026-10-07). It exits 0 when clean, 1 with
warnings, 2 with violations, and 70 when it errors, so 2 is only ever a verdict
(`src/cli/audit.rs:19-25`; `src/main.rs:674`). Too few copies (`copy_count`), a per-location
target unmet (`location_presence`) and too few places for a tape-only unit (`location_count`)
are violations (`src/cli/audit.rs:950`, `:1047`, `:1107`). An overdue readback per unit
(`verify_age`) and per volume (`volume_verify_age`, item 67), a sealed volume never read back
in full (`no_full_verify`) and an escrow gap are warnings (`src/cli/audit.rs:1159`, `:1307`,
`:2175-2230`). `[defaults] copies_at` is how the operator asks the audit to hold two places
(item 257).

**Staging is released on the copy floor, unit by unit** (items 63, 154, 217; 2026-09-21
amendment, #262). After a sealed and confirmed write, each unit whose least-covered current
version meets its copy floor is released; a short unit stays staged and is named.
`--keep-staging-for-locations` also waits for every `copies_at` target, and `--keep-staging`
releases nothing (item 217's clarification; `src/staging/release.rs:111-124`, `:180`).
`stage clean` keeps the staged data of an under-copied unit and releases the rest (2026-09-21
amendment, #262). A spanning set is released slice by slice (item 129).

**The retire floor reads these counts and is gathered elsewhere.** What may give up a copy
(ADR-0008's tiers, the retire family, `unit mark-tape-only`, items 310, 315, 316, 326, 331)
is the retire family's record, written after R3 (item 319).

## Consequences

- One count answers every surface: `audit`, the reports, `stage list --owing`, the release of
  staging and the retire family all read `copy_count_expr` and `copy_floor`.
- A copy of an older version never covers a newer one, so archiving a changed unit shows zero
  copies of the new version until it is written.
- A quarantined tape stops counting at once; a false quarantine is undone only by a passing
  full verify (2026-09-18 amendment).
- Copies that share a place are named in a warning at plan time and never refused there
  (item 26 of 2026-10-07); `audit` reports a place short as a violation, which is advisory like
  every verdict of the audit (ADR-0004).

## Items gathered

ADR-0004; ADR-0006 as it bears on deposits; ADR-0011 as it bears on places. ADR-0012: the body
(2026-09-14), the amendments of 2026-09-17 (#234, #242, #244), 2026-09-18 and 2026-09-21
(#262); item 4 of 2026-09-29; item 24 of 2026-10-06; items 1, 15, 19, 26, 30 and 34 of
2026-10-07; items 43, 46, 63, 66, 67, 75, 76, 102, 127, 128, 129, 138, 148 to 152, 154 to 158,
160, 217, 257 and 261. Superseded within ADR-0012 and read only through later items: the
whole-command refusal of `staging clean` (by the 2026-09-21 amendment), the all-or-nothing
release of item 63 (by item 217), and item 93's whole-tape copy layout (by items 288 and 289).

## Where the code and the rulings differ (for the coordinator)

- The 2026-09-17 amendment (point 1, #96) makes `policy::coverage` the sole owner of every
  `volumes.status` predicate. A search of `src/` for `v.status`, `volumes.status` and a bare
  `status` against `volumes`, outside test modules, found these nine sites that test it
  directly (the review's R6 counted eight; the two counts are not reconciled here):
  `src/for_location.rs:608`, `:650`, `:723`; `src/volume/adopt_lost.rs:126`;
  `src/cli/audit.rs:2724`; `src/crypto/escrow_kit.rs:410`, `:744`, `:785`; and
  `src/volume/write.rs:2135`. The three in `escrow_kit.rs` read `status = 'sealed'` without
  `observed_condition`, so a quarantined sealed volume is in the kit's count of sealed volumes,
  its generations and its places. The review's R6, in 2.1.1 by item 333, is the test that
  would hold the rule.

Superseded texts: none; ADR-0012 items 4 of 2026-09-29, 24 of 2026-10-06, 1, 15, 19, 26, 30
and 34 of 2026-10-07, and 43, 46, 63, 66, 67, 75, 76, 102, 127, 128, 129, 138, 148 to 152, 154
to 158, 160, 217, 257 and 261 remain the authority.
