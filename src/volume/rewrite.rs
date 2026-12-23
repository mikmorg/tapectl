//! `tapectl volume rewrite` — compact a tape in place, on the same cartridge,
//! even when it holds the only copy (issue #483; ADR-0012 2026-10-19 item
//! 106).
//!
//! Compaction used to need a second cartridge: `compact-read` stages a
//! volume's live slices, `volume write` writes them to an initialised
//! destination, `compact-finish` retires the source — and refuses outright
//! when a live slice has no copy on another volume. `volume rewrite SOURCE
//! --label NEW` reclaims the space on the cartridge it is on instead:
//!
//! 1. **Preflight, from the catalog alone** ([`preflight`]): the source is
//!    sealed and counts as a copy, NEW is a free label, the cartridge carries
//!    no other live volume, the drive can write the cartridge's generation,
//!    staging has room for the live slices, and the live slices fit one
//!    tape. The consent the run will need is decided here too, so a run that
//!    can never be consented to (no terminal, no flag) refuses before the
//!    hours-long read, not after it.
//! 2. **Read** the live slices into staging (`compact-read`'s own function)
//!    and **record the hold** ([`pending_rewrites`](crate::volume::rewrite)):
//!    from here nothing releases those staged slices.
//! 3. **Re-read every staged slice from the staging disk** and match its
//!    ciphertext hash. A mismatch refuses, with the source still intact.
//! 4. **Consent.** Every live slice has a copy on another eligible volume:
//!    the usual ADR-0008 Tier-2 gate for a version left below policy (a
//!    terminal asks; `--yes` confirms in advance; no terminal and no `--yes`
//!    refuses). Some live slice has no copy anywhere else: the retire
//!    family's absolute zero floor is amended HERE and for this one command —
//!    the source's label typed at a terminal, or `--only-copy-on-staging
//!    LABEL` for an unattended run ([`crate::cli::consent::confirm_only_copy`],
//!    which `--yes` and `--force` cannot reach: it has no argument for them).
//! 5. **Retire the source, erase its cartridge** (`cartridge erase`'s own
//!    path, with its proofs and refusals), **`volume init NEW`** on the same
//!    cartridge, **write** the staged slices with the FULL confirm, and only
//!    then **release** staging. The window from the erase until NEW has
//!    passed that readback is named in the events and the session log.
//!
//! Every other retire path keeps the absolute floor: `volume retire`,
//! `volume compact-finish`, `cartridge retire` and `cartridge mark-erased`
//! are unchanged and have tests that say so.
//!
//! # The hold
//!
//! A failure after the erase leaves the staged slices staged, possibly as the
//! only copy of a unit. Migration 037's `pending_rewrites` records the
//! rewrite and the stage sets it staged; [`holds`] is the one query every
//! release path asks (`staging::clean::clean_staging`, which `stage
//! clean`, `release_if_covered`, `volume write`/`volume resume` and
//! `collection run` all end in). A set is held while its rewrite is open
//! AND a slice of it still staged (one the rewrite staged) has no eligible
//! volume holding it in a fully read back write
//! ([`coverage::staged_slices_fully_read_back`]; each slice, not the whole
//! stage set, `volume-format-v3.md` §5.4) — a fact, so the hold lifts by the
//! passing readback whichever command ran it, and a crash can leave it
//! neither stuck on nor lifted early. `volume rewrite --resume NEW` finishes
//! the rewrite from wherever the catalog says it stopped.
//!
//! # A tape that ended early (#420)
//!
//! A rewrite never plans past the fill ceiling, though a write may when the
//! drive declares `post_warning_bytes` (ADR-0012 item 113): the rewrite may
//! hold a unit's only copy. Its plan stops at the last slice that fits the
//! ceiling, and an unexpected early warning can still seal the destination
//! short. What the tape took is a `completed` write or a `range` (ADR-0012
//! item 288); what it did not take stays staged and held, slice by slice:
//! the rewrite stays open, and the stop names the ordinary `volume write`
//! (with a full readback, the fact that lifts the hold) that writes the rest
//! onto another cartridge; `--resume` then closes it (layout-session.md
//! "Later contacts"). A SOURCE that sealed short is rewritten from the
//! slices it holds: a set it holds a range of carries that range's slices,
//! and a set it never took has no row (its slices stay staged until their
//! version is whole elsewhere, and `--with-staged` carries them).
//!
//! # The seam
//!
//! The four steps that touch the drive are [`RewriteSteps`], as
//! `volume write --init`'s are `WriteSteps`: [`DriveRewriteSteps`] is the
//! drive, and a test's stand-in lets every ordering and every failure after
//! the erase be driven with no tape.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use tracing::{info, warn};

use crate::config::Config;
use crate::db::events;
use crate::error::{Result, TapectlError};
use crate::policy::coverage;
use crate::progress;
use crate::volume::binding;
use crate::volume::erase::EraseReport;
use crate::volume::recovery::{self, CompactReadReport, StagedSlice};
use crate::volume::write::{self, Initialized};

// ── The record ──────────────────────────────────────────────────────────────

/// How far a rewrite got — `pending_rewrites.state` (migration 037).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    /// The slices are staged and nothing destructive has happened.
    Staged,
    /// The source is retired.
    Retired,
    /// The source's cartridge is erased: the window is open.
    Erased,
    /// The destination volume exists.
    Initialized,
    /// The destination is sealed and fully read back; only the release is
    /// left.
    Written,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Staged => "staged",
            State::Retired => "retired",
            State::Erased => "erased",
            State::Initialized => "initialized",
            State::Written => "written",
        }
    }

    fn parse(s: &str) -> Result<State> {
        Ok(match s {
            "staged" => State::Staged,
            "retired" => State::Retired,
            "erased" => State::Erased,
            "initialized" => State::Initialized,
            "written" => State::Written,
            other => {
                return Err(TapectlError::Other(format!(
                    "pending_rewrites holds a state \"{other}\" this build does not know"
                )))
            }
        })
    }
}

/// How the retirement was consented to — `pending_rewrites.consent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    /// Every live slice had a copy on another eligible volume: the usual
    /// ADR-0008 Tier-2 gate (or none, when no version fell below policy).
    CopiesElsewhere,
    /// Some live slice had no copy elsewhere; the source's label was typed.
    TypedLabel,
    /// The same, by `--only-copy-on-staging`.
    TypedFlag,
}

impl Consent {
    pub fn as_str(self) -> &'static str {
        match self {
            Consent::CopiesElsewhere => "copies_elsewhere",
            Consent::TypedLabel => "typed_label",
            Consent::TypedFlag => "typed_flag",
        }
    }

    fn parse(s: &str) -> Result<Consent> {
        Ok(match s {
            "copies_elsewhere" => Consent::CopiesElsewhere,
            "typed_label" => Consent::TypedLabel,
            "typed_flag" => Consent::TypedFlag,
            other => {
                return Err(TapectlError::Other(format!(
                    "pending_rewrites holds a consent \"{other}\" this build does not know"
                )))
            }
        })
    }
}

/// A pending rewrite as a release path sees it: why a stage set is not being
/// released, and what finishes the rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub rewrite_id: i64,
    /// The volume being rewritten.
    pub source: String,
    /// The label of the volume that is to carry the slices.
    pub destination: String,
    pub state: State,
}

impl Hold {
    /// The command that finishes the rewrite.
    pub fn resume_command(&self) -> String {
        format!("tapectl volume rewrite --resume {}", self.destination)
    }

    /// One line, for `stage clean` and the release after a write.
    pub fn describe(&self, stage_set_id: i64) -> String {
        format!(
            "stage set {stage_set_id} kept: it is held by the rewrite of volume \"{}\" (at \
             \"{}\", {}), which may leave this staged copy the only one until \"{}\" has \
             passed a full readback; `--force` does not apply. Finish the rewrite with `{}`",
            self.source,
            self.destination,
            self.state.as_str(),
            self.destination,
            self.resume_command()
        )
    }
}

/// Every stage set a pending rewrite holds right now, by stage set id.
///
/// A set is held while its rewrite is open (`finished_at IS NULL`), has got
/// as far as retiring the source (`state` past `staged`: until then the
/// source is intact and the staged slices are a second copy, so a rewrite a
/// hard kill left at `staged` never blocks a release) AND no eligible volume
/// holds every slice of it that is still staged in a write that was fully
/// read back ([`coverage::staged_slices_fully_read_back`]: each slice the
/// rewrite staged is tested, not the whole stage set; `volume-format-v3.md`
/// §5.4, #579). One query, however many candidates the caller has.
pub fn holds(conn: &Connection) -> Result<HashMap<i64, Hold>> {
    let sql = format!(
        "SELECT prs.stage_set_id, r.id, sv.label, r.destination_label, r.state
         FROM pending_rewrite_sets prs
         JOIN pending_rewrites r ON r.id = prs.rewrite_id
         JOIN volumes sv ON sv.id = r.source_volume_id
         WHERE r.finished_at IS NULL AND r.state <> 'staged' AND NOT {}",
        coverage::staged_slices_fully_read_back("prs.stage_set_id")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out = HashMap::new();
    for (stage_set_id, rewrite_id, source, destination, state) in rows {
        out.insert(
            stage_set_id,
            Hold {
                rewrite_id,
                source,
                destination,
                state: State::parse(&state)?,
            },
        );
    }
    Ok(out)
}

/// The hold on one stage set, if any.
#[cfg(test)]
pub fn hold_on(conn: &Connection, stage_set_id: i64) -> Result<Option<Hold>> {
    Ok(holds(conn)?.remove(&stage_set_id))
}

/// An open rewrite, as the continuation needs it.
#[derive(Debug, Clone)]
struct Pending {
    id: i64,
    source_id: i64,
    source: String,
    destination: String,
    cartridge_serial: Option<String>,
    consent: Consent,
    with_staged: bool,
    state: State,
    stage_set_ids: Vec<i64>,
}

fn load_open(
    conn: &Connection,
    where_sql: &str,
    key: rusqlite::types::Value,
) -> Result<Option<Pending>> {
    let row = conn
        .query_row(
            &format!(
                "SELECT r.id, r.source_volume_id, sv.label, r.destination_label,
                        r.cartridge_serial, r.consent, r.state, r.with_staged
                 FROM pending_rewrites r JOIN volumes sv ON sv.id = r.source_volume_id
                 WHERE r.finished_at IS NULL AND {where_sql}"
            ),
            params![key],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, bool>(7)?,
                ))
            },
        )
        .optional()?;
    let Some((id, source_id, source, destination, cartridge_serial, consent, state, with_staged)) =
        row
    else {
        return Ok(None);
    };
    let stage_set_ids = conn
        .prepare(
            "SELECT stage_set_id FROM pending_rewrite_sets WHERE rewrite_id = ?1
             ORDER BY stage_set_id",
        )?
        .query_map(params![id], |r| r.get::<_, i64>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(Some(Pending {
        id,
        source_id,
        source,
        destination,
        cartridge_serial,
        consent: Consent::parse(&consent)?,
        with_staged,
        state: State::parse(&state)?,
        stage_set_ids,
    }))
}

fn open_for_destination(conn: &Connection, label: &str) -> Result<Option<Pending>> {
    load_open(conn, "r.destination_label = ?1", label.to_string().into())
}

fn open_for_source(conn: &Connection, source_id: i64) -> Result<Option<Pending>> {
    load_open(conn, "r.source_volume_id = ?1", source_id.into())
}

fn insert_pending(
    conn: &Connection,
    source_id: i64,
    destination: &str,
    cartridge_serial: Option<&str>,
    consent: Consent,
    with_staged: bool,
    stage_set_ids: &[i64],
) -> Result<i64> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO pending_rewrites
            (source_volume_id, destination_label, cartridge_serial, consent, with_staged)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            source_id,
            destination,
            cartridge_serial,
            consent.as_str(),
            with_staged
        ],
    )?;
    let id = tx.last_insert_rowid();
    for ss in stage_set_ids {
        tx.execute(
            "INSERT INTO pending_rewrite_sets (rewrite_id, stage_set_id) VALUES (?1, ?2)",
            params![id, ss],
        )?;
    }
    tx.commit()?;
    Ok(id)
}

fn set_state(conn: &Connection, id: i64, state: State) -> Result<()> {
    conn.execute(
        "UPDATE pending_rewrites SET state = ?2 WHERE id = ?1",
        params![id, state.as_str()],
    )?;
    Ok(())
}

fn close(conn: &Connection, id: i64, outcome: &str) -> Result<()> {
    conn.execute(
        "UPDATE pending_rewrites SET finished_at = datetime('now'), outcome = ?2 WHERE id = ?1",
        params![id, outcome],
    )?;
    Ok(())
}

// ── Records: events, the session log ────────────────────────────────────────

/// One step of the rewrite, recorded in the audit trail (`events`, on the
/// source volume) and in the session log, in the same words. `step` is the
/// event's action.
fn record_step(
    conn: &Connection,
    source_id: i64,
    source: &str,
    step: &str,
    details: serde_json::Value,
) -> Result<()> {
    let text = details.to_string();
    events::log_event(
        conn,
        "volume",
        source_id,
        Some(source),
        step,
        None,
        None,
        None,
        Some(&text),
        None,
    )?;
    progress::log(&format!("volume rewrite {source}: {step} {text}"));
    info!(volume = source, step, details = %text, "volume rewrite");
    Ok(())
}

/// The window, named: the sentence the consent shows, the events carry and
/// the session log opens it with.
pub fn window_sentence(staging_path: &Path, destination: &str) -> String {
    format!(
        "from the erase until \"{destination}\" seals and passes a full readback, the staging \
         disk at {} holds the only copy of these",
        staging_path.display()
    )
}

// ── Preflight ───────────────────────────────────────────────────────────────

/// What the user asked of one `volume rewrite`.
#[derive(Debug, Clone)]
pub struct RewriteOptions<'a> {
    pub source: &'a str,
    pub destination: &'a str,
    pub device: &'a str,
    /// `--only-copy-on-staging LABEL`: the typed consent, for an unattended
    /// run.
    pub only_copy_on_staging: Option<&'a str>,
    /// The Tier-2 waiver: the global `--yes` or `--force`. It never reaches
    /// the typed consent.
    pub assume_yes: bool,
    /// `--with-staged`: write whatever else is staged beside the rewrite's
    /// slices. Off, the new volume carries the rewrite's slices and nothing
    /// else.
    pub with_staged: bool,
    /// `--keep-staging`: release nothing after the full readback.
    pub keep_staging: bool,
}

/// What a rewrite needs the catalog to say before anything is read.
#[derive(Debug)]
pub(crate) struct Plan {
    pub source_id: i64,
    pub cartridge_barcode: String,
    pub cartridge_serial: Option<String>,
    pub slices: Vec<recovery::RecoverySlice>,
    pub live_bytes: i64,
    /// Bytes of reclaimable/purged versions on the source: what the rewrite
    /// frees on the cartridge.
    pub reclaimable_bytes: i64,
    /// The generation `volume init` will record for the cartridge (the
    /// source's), and the capacity it will decide: the source's, or less if
    /// the drive's override or the cartridge row now says less.
    pub media_type: String,
    pub planned_capacity: i64,
    /// The cartridge's manufacturer, for the new volume's File 0.
    pub manufacturer: String,
    /// Live slices with no copy on another eligible volume.
    pub sole: Vec<coverage::SoleSlice>,
    /// `(unit, version)` whose retirement would take the last eligible copy
    /// of a live version though every slice has a copy elsewhere (a copy the
    /// catalog does not count). Together with [`Self::sole`] these are what
    /// the typed consent names.
    pub last_copy_versions: Vec<(String, i64)>,
    /// The Tier-2 facts (empty: nothing falls below policy).
    pub tier2_facts: Vec<String>,
    /// The source's open marks (r33), in `tier2_facts` and in the typed
    /// consent's facts: content the rewrite does not carry.
    pub unattached: Vec<String>,
    pub compact_dir: PathBuf,
    /// For a version of which the source holds only part (a range): which of
    /// its slices the source alone holds, and which volumes hold the rest.
    /// Keyed by `(unit, version)`; the consent says it (T5.3).
    pub partly_held: std::collections::BTreeMap<(String, i64), String>,
    /// `--keep-staging`, for the `--resume` the consent names.
    pub keep_staging: bool,
}

impl Plan {
    /// The typed consent is needed: some live data has no copy elsewhere.
    pub fn needs_typed_consent(&self) -> bool {
        !self.sole.is_empty() || !self.last_copy_versions.is_empty()
    }

    /// `(unit, version, slices, bytes)` for every version the typed consent
    /// names, ascending by unit then version.
    pub fn sole_versions(&self) -> Vec<(String, i64, usize, i64)> {
        let mut map: std::collections::BTreeMap<(String, i64), (usize, i64)> = Default::default();
        for s in &self.sole {
            let e = map.entry((s.unit_name.clone(), s.version)).or_default();
            e.0 += 1;
            e.1 += s.encrypted_bytes;
        }
        for (unit, version) in &self.last_copy_versions {
            map.entry((unit.clone(), *version)).or_default();
        }
        map.into_iter()
            .map(|((u, v), (n, b))| (u, v, n, b))
            .collect()
    }

    /// The consent facts the typed gate shows: the units and versions, the
    /// staging path and the window.
    pub fn typed_facts(&self, source: &str, destination: &str) -> Vec<String> {
        use crate::util::format_bytes_binary as fmt;
        let mut facts = vec![format!(
            "volume \"{source}\" holds the ONLY copy of these units; rewriting it in place \
             erases that copy before its replacement exists:"
        )];
        for (unit, version, slices, bytes) in self.sole_versions() {
            let part = self
                .partly_held
                .get(&(unit.clone(), version))
                .map(|p| format!(" ({p})"))
                .unwrap_or_default();
            facts.push(if slices > 0 {
                format!(
                    "  unit \"{unit}\" v{version}: {slices} slice(s), {} with no copy on any \
                     other volume{part}",
                    fmt(bytes)
                )
            } else {
                format!(
                    "  unit \"{unit}\" v{version}: the last copy the catalog counts for this \
                     version"
                )
            });
        }
        facts.push(format!(
            "Every slice is read from \"{source}\" into staging at {} and then read back from \
             that disk and matched against its recorded hash before anything is destroyed.",
            self.compact_dir.display()
        ));
        facts.push(format!(
            "THE WINDOW: {}. If the rewrite stops in that window the slices stay staged and \
             nothing will release them; `{}` finishes it.",
            window_sentence(&self.compact_dir, destination),
            resume_command(destination, self.keep_staging)
        ));
        facts.extend(self.unattached.iter().cloned());
        facts
    }
}

/// The catalog-only checks of a rewrite, before the drive is touched. Every
/// refusal here leaves the tape, staging and the catalog unchanged.
pub(crate) fn preflight(
    conn: &Connection,
    config: &Config,
    opts: &RewriteOptions<'_>,
) -> Result<Plan> {
    let plan = plan(conn, config, opts)?;
    // A run that can never be consented to refuses now, before the read.
    check_consent_obtainable(&plan, opts)?;
    Ok(plan)
}

/// The drive `device` names, refused if it cannot write the source's
/// generation `media_type` (ADR-0010; no flag reaches it), and the capacity
/// the new volume is planned against. That capacity is the one `volume init`
/// will decide for this cartridge (ADR-0010 decision 3: the drive's
/// override, else the cartridge row, else the generation table). The same
/// cartridge and the same config decide what the source's init decided; if
/// either has since said less, the lesser figure is the one the new volume
/// gets, and the one planned against. Asked by [`plan`] and by a
/// `--resume`'s rehearsal ([`rehearse_at_resume`]), which may run on another
/// drive.
fn destination_medium<'c>(
    config: &'c Config,
    device: &str,
    media_type: Option<&str>,
    cartridge_nominal: i64,
    capacity: i64,
) -> Result<(&'c crate::config::LtoBackendConfig, i64)> {
    let backend = crate::config::resolve_lto_backend(config, Some(device))?;
    let generation = media_type.and_then(crate::media::Generation::parse);
    if let Some(generation) = generation {
        crate::tape::media_detect::check_drive_can_write(backend, generation)?;
    }
    let planned_capacity = match generation {
        Some(generation) => {
            let override_bytes = match &backend.capacity_override {
                Some(v) => Some(crate::media::parse_capacity_to_bytes(v)? as u64),
                None => None,
            };
            let decided = crate::media::resolve_capacity(
                override_bytes,
                (cartridge_nominal > 0).then_some(cartridge_nominal as u64),
                generation,
            )
            .0 as i64;
            decided.min(capacity)
        }
        None => capacity,
    };
    Ok((backend, planned_capacity))
}

/// [`preflight`] without the consent check: what the catalog says about this
/// rewrite, for `--dry-run` to show and for [`preflight`] to refuse on.
pub(crate) fn plan(conn: &Connection, config: &Config, opts: &RewriteOptions<'_>) -> Result<Plan> {
    let source = opts.source;
    let destination = opts.destination;

    let (source_id, status, condition, media_type, capacity): (
        i64,
        String,
        String,
        Option<String>,
        i64,
    ) = conn
        .query_row(
            "SELECT id, status, observed_condition, media_type, capacity_bytes
             FROM volumes WHERE label = ?1",
            params![source],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::VolumeNotFound(source.to_string())
            })
        })?;

    if destination.trim().is_empty() {
        return Err(TapectlError::Other(
            "volume rewrite needs --label NEW: the label of the volume that will carry the \
             slices on the same cartridge"
                .into(),
        ));
    }
    if destination == source {
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: --label \"{destination}\" is the volume being rewritten. \
             The source keeps its row (retired, then erased), so the new volume needs a label \
             of its own. Nothing was changed."
        )));
    }
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM volumes WHERE label = ?1)",
        params![destination],
        |r| r.get(0),
    )?;
    if exists {
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: a volume labelled \"{destination}\" already exists. \
             `--label` names the NEW volume `volume init` will create on the cartridge. If a \
             rewrite onto it stopped part-way, `{}` finishes it. Nothing was changed.",
            resume_command(destination, opts.keep_staging)
        )));
    }

    // Sealed and unquarantined: `policy::coverage`'s own predicate for "this
    // volume's tape is a copy right now", never a status list of this file's.
    if !coverage::counts_as_copy(conn, source)? {
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: volume \"{source}\" is {status}{}, not a sealed volume \
             whose tape is trusted to read. Only a sealed, unquarantined volume is read back \
             into staging and rewritten; a retired or erased one has nothing to rewrite, and \
             a quarantined one should be read from another copy (`tapectl volume read-slices`). \
             Nothing was changed.",
            if condition == "ok" {
                String::new()
            } else {
                format!(" (condition {condition})")
            }
        )));
    }

    // An earlier rewrite of this volume that stopped before it retired
    // anything holds nothing but its staging: it is replaced. One that got
    // further is resumed, never restarted.
    if let Some(open) = open_for_source(conn, source_id)? {
        if open.state != State::Staged {
            return Err(TapectlError::Other(format!(
                "volume rewrite refused: a rewrite of \"{source}\" onto \"{}\" is already \
                 under way ({}). Finish it with `{}`. Nothing was changed.",
                open.destination,
                open.state.as_str(),
                resume_command(&open.destination, opts.keep_staging)
            )));
        }
    }
    if let Some(open) = open_for_destination(conn, destination)? {
        if open.source_id != source_id {
            return Err(TapectlError::Other(format!(
                "volume rewrite refused: the label \"{destination}\" is already the \
                 destination of an unfinished rewrite of \"{}\". Nothing was changed.",
                open.source
            )));
        }
    }

    // The cartridge: the source's open mount, and nothing else live on it.
    // (cartridge id, barcode, chip serial, nominal capacity, manufacturer)
    type Mount = (i64, String, Option<String>, i64, Option<String>);
    let mount: Option<Mount> = conn
        .query_row(
            "SELECT c.id, c.barcode, c.serial_number, c.nominal_capacity, c.manufacturer
             FROM cartridge_volumes cv
             JOIN cartridges c ON c.id = cv.cartridge_id
             WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
            params![source_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((cartridge_id, cartridge_barcode, cartridge_serial, cartridge_nominal, manufacturer)) =
        mount
    else {
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: the catalog does not record which cartridge volume \
             \"{source}\" is on, and a rewrite reuses that cartridge (the erase is checked \
             against its chip serial). `tapectl volume identify` with the tape loaded shows \
             what it carries. Nothing was changed."
        )));
    };
    // Review 15 #30 (B3-1): the init after the erase refuses a
    // `retired_permanent` cartridge (ADR-0011), so the rewrite refuses it
    // first, before it retires or erases anything.
    if let Some(row) = binding::select_cartridge(conn, "barcode", &cartridge_barcode)? {
        binding::refuse_retired(&row).map_err(|e| {
            TapectlError::Other(format!("volume rewrite refused: {e} Nothing was changed."))
        })?;
    }
    let others: Vec<String> = conn
        .prepare(&format!(
            "SELECT v.label FROM cartridge_volumes cv JOIN volumes v ON v.id = cv.volume_id
             WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL AND cv.volume_id <> ?2
               AND {} ORDER BY v.label",
            coverage::in_service_or_provisioned("v")
        ))?
        .query_map(params![cartridge_id, source_id], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !others.is_empty() {
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: cartridge {cartridge_barcode} also carries {}, which the \
             catalog still holds as live; erasing the cartridge would erase it too. Retire it \
             first if that is what you mean, or compact it by `volume compact-read` and `volume \
             write` onto another cartridge. Nothing was changed.",
            others
                .iter()
                .map(|l| format!("volume \"{l}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    // The drive can write this cartridge's generation, and the capacity the
    // new volume is planned against; then what is live fits one tape.
    let (backend, planned_capacity) = destination_medium(
        config,
        opts.device,
        media_type.as_deref(),
        cartridge_nominal,
        capacity,
    )?;

    let slices = recovery::live_recovery_slices(conn, source_id)?;
    if slices.is_empty() {
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: volume \"{source}\" has no live slices — everything on \
             it belongs to reclaimable or purged versions, so there is nothing to write back. \
             `tapectl volume retire {source}` and then `tapectl cartridge erase` frees the \
             cartridge. Nothing was changed."
        )));
    }
    let live_bytes: i64 = slices.iter().map(|s| s.encrypted_bytes).sum();
    // The FILL budget, never `plan_bound_bytes` (#420; ADR-0012 item 113's
    // reach past the ceiling, the coordinator's ruling): a rewrite may hold
    // a unit's only copy (item 106), and a unit planned past the ceiling is
    // one the drive's early warning may cut, which here would leave it with
    // none. So a rewrite plans to the fill ceiling even when the drive
    // declares `post_warning_bytes`, and its write builds with no plan bound.
    let budget_bytes = backend.fill_budget_bytes(planned_capacity.max(0) as u64);
    if live_bytes as u64 > budget_bytes {
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: the live data ({}) does not fit one tape at the {}% fill \
             ceiling (the cartridge's {} capacity gives {}). Nothing was changed.",
            crate::util::format_bytes_binary(live_bytes),
            (backend.fill_ceiling * 100.0).round() as i64,
            crate::util::format_bytes_decimal(planned_capacity),
            crate::util::format_bytes_binary(budget_bytes as i64),
        )));
    }

    // `--with-staged` carries whatever else is staged beside the live
    // slices; it must fit the same tape, or the write after the erase would
    // refuse for capacity.
    if opts.with_staged {
        let live_sets: Vec<i64> = slices.iter().map(|s| s.stage_set_id).collect();
        // Only what the write after the erase would carry: slices still in
        // staging, each padded to the block size (item 355 Q72, W2).
        let extra =
            crate::collection::plan::staged_on_tape_bytes_excluding(conn, &live_sets)? as i64;
        if (live_bytes + extra) as u64 > budget_bytes {
            return Err(TapectlError::Other(format!(
                "volume rewrite refused: --with-staged adds {} of other staged data to the {} \
                 of live data, which does not fit one tape at the {}% fill ceiling ({}). \
                 Nothing was changed.",
                crate::util::format_bytes_binary(extra),
                crate::util::format_bytes_binary(live_bytes),
                (backend.fill_ceiling * 100.0).round() as i64,
                crate::util::format_bytes_binary(budget_bytes as i64),
            )));
        }
    }

    // Staging has room for the live slices, before a block is read.
    let staging_dir = PathBuf::from(&config.staging.directory);
    let compact_dir = staging_dir.join(format!("compact-{source}"));
    recovery::check_recovery_read_space(
        &staging_dir,
        &compact_dir,
        &slices,
        &format!("the live slices of \"{source}\" for a rewrite"),
    )?;

    // What the volume holds of reclaimable and purged versions, slice by
    // slice: a `range` holds a run of its set, not all of it (item 122).
    let reclaimable_bytes: i64 = conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(sl.encrypted_bytes), 0)
         FROM writes w
         JOIN write_positions wp ON wp.write_id = w.id AND wp.status = 'written'
         JOIN stage_slices sl ON sl.id = wp.stage_slice_id
         JOIN stage_sets sts ON sts.id = w.stage_set_id
         JOIN snapshots s ON s.id = sts.snapshot_id
         WHERE w.volume_id = ?1 AND {holds_w}
           AND s.status IN ('reclaimable', 'purged')",
            holds_w = crate::policy::coverage::holds_slices("w")
        ),
        params![source_id],
        |r| r.get(0),
    )?;

    // The consent the run will need, decided now.
    let HeldOnlyBySource {
        sole,
        last_copy_versions,
        impacts,
    } = held_only_by_source(conn, source_id)?;
    let mut tier2_facts = Vec::new();
    if sole.is_empty() && last_copy_versions.is_empty() {
        tier2_facts = crate::destructive::below_policy_facts(conn, config, &impacts)?;
        if !tier2_facts.is_empty() {
            // ADR-0004 Tier 1: evidence age for the units that keep
            // coverage, shown where consent is asked and never gating.
            let now = chrono::Utc::now().naive_utc();
            for impact in &impacts {
                if impact.other_copies != 0 {
                    if let Some(line) =
                        crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now)
                    {
                        tier2_facts.push(line);
                    }
                }
            }
        }
    }

    // r33: what the source holds that the catalog attached to no row is read
    // by no row here, so it is not carried and goes with the source.
    let mut unattached = Vec::new();
    for c in crate::volume::rebuild::version_conflicts_pending(conn, Some(source_id))? {
        let lost = "; a rewrite reads the source by the catalog's rows, so this content is \
                    NOT carried to the new tape and is lost with the source";
        unattached.push(c.fact() + if c.verdict == "merged" { "" } else { lost });
    }
    tier2_facts.extend(unattached.iter().cloned());

    let partly_held = partly_held_versions(conn, source_id, source, &sole)?;

    Ok(Plan {
        source_id,
        cartridge_barcode,
        cartridge_serial,
        slices,
        live_bytes,
        reclaimable_bytes,
        media_type: media_type
            .clone()
            .unwrap_or_else(|| backend.generation.clone()),
        planned_capacity,
        manufacturer: manufacturer.unwrap_or_default(),
        sole,
        last_copy_versions,
        tier2_facts,
        unattached,
        compact_dir,
        partly_held,
        keep_staging: opts.keep_staging,
    })
}

/// What the source alone holds: its live slices with no copy on another
/// eligible volume ([`coverage::sole_slices`]), and the `(unit, version)`s
/// whose last counted copy it is though every slice has a copy elsewhere
/// (the retire floor's `at_stake` rows at zero). The consent is decided
/// from these before the read ([`Plan::sole`], [`Plan::last_copy_versions`]),
/// and the retirement reads them again in its own transaction (A-2, #613).
/// The impacts are returned for the Tier-2 facts.
fn held_only_by_source(conn: &Connection, source_id: i64) -> Result<HeldOnlyBySource> {
    let sole = coverage::sole_slices(conn, source_id)?;
    let impacts = crate::destructive::retire_impacts(conn, source_id)?;
    let mut last_copy_versions: Vec<(String, i64)> = Vec::new();
    for impact in &impacts {
        for v in &impact.at_stake {
            if v.copies_after == 0
                && !sole
                    .iter()
                    .any(|s| s.unit_name == impact.unit_name && s.version == v.version)
            {
                last_copy_versions.push((impact.unit_name.clone(), v.version));
            }
        }
    }
    Ok(HeldOnlyBySource {
        sole,
        last_copy_versions,
        impacts,
    })
}

/// [`held_only_by_source`]'s answer.
struct HeldOnlyBySource {
    sole: Vec<coverage::SoleSlice>,
    last_copy_versions: Vec<(String, i64)>,
    impacts: Vec<crate::destructive::RetireImpact>,
}

/// For each version the source holds only some slices of (a range), the
/// sentence the consent adds: which slices of how many the source alone holds
/// and which volumes hold the rest (T5.3; ADR-0012 items 106, 122, 288).
fn partly_held_versions(
    conn: &Connection,
    source_id: i64,
    source: &str,
    sole: &[coverage::SoleSlice],
) -> Result<std::collections::BTreeMap<(String, i64), String>> {
    let mut out = std::collections::BTreeMap::new();
    let sets: std::collections::BTreeSet<(i64, String, i64)> = sole
        .iter()
        .map(|s| (s.stage_set_id, s.unit_name.clone(), s.version))
        .collect();
    for (set, unit, version) in sets {
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM stage_slices WHERE stage_set_id = ?1",
            params![set],
            |r| r.get(0),
        )?;
        let mut held: Vec<i64> = Vec::new();
        for s in sole.iter().filter(|s| s.stage_set_id == set) {
            held.push(conn.query_row(
                "SELECT slice_number FROM stage_slices WHERE id = ?1",
                params![s.stage_slice_id],
                |r| r.get(0),
            )?);
        }
        held.sort_unstable();
        let on_source: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(DISTINCT wp.stage_slice_id) FROM write_positions wp
             JOIN writes w ON w.id = wp.write_id
             WHERE w.volume_id = ?1 AND w.stage_set_id = ?2 AND wp.status = 'written'
               AND {holds_w}",
                holds_w = crate::policy::coverage::holds_slices("w")
            ),
            params![source_id, set],
            |r| r.get(0),
        )?;
        if on_source >= total {
            continue;
        }
        // Only a volume that counts as a copy is named: a retired or
        // quarantined one holds nothing a reader may rely on.
        let others: Vec<String> = conn
            .prepare(&format!(
                "SELECT DISTINCT v.label FROM write_positions wp
                 JOIN writes w ON w.id = wp.write_id
                 JOIN volumes v ON v.id = w.volume_id
                 WHERE w.stage_set_id = ?1 AND w.volume_id <> ?2 AND wp.status = 'written'
                   AND {holds_w} AND {}
                 ORDER BY v.label",
                coverage::eligible("v"),
                holds_w = crate::policy::coverage::holds_slices("w")
            ))?
            .query_map(params![set, source_id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;
        let which = held
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        // Every slice the source holds, whoever else holds it too (#598 8-4):
        // the consent says which slices of the version leave with the source.
        let mut on_source_numbers: Vec<i64> = conn
            .prepare(&format!(
                "SELECT DISTINCT sl.slice_number FROM write_positions wp
                 JOIN writes w ON w.id = wp.write_id
                 JOIN stage_slices sl ON sl.id = wp.stage_slice_id
                 WHERE w.volume_id = ?1 AND w.stage_set_id = ?2 AND wp.status = 'written'
                   AND {holds_w}
                 ORDER BY sl.slice_number",
                holds_w = crate::policy::coverage::holds_slices("w")
            ))?
            .query_map(params![source_id, set], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        on_source_numbers.sort_unstable();
        let held_here = if on_source_numbers == held {
            format!("slice(s) {which} of {total}, which \"{source}\" holds of this version")
        } else {
            format!(
                "slice(s) {} of {total}, which \"{source}\" holds of this version, and slice(s) \
                 {which} are on no other volume",
                on_source_numbers
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        out.insert(
            (unit, version),
            format!(
                "{held_here}; the rest is on {}",
                if others.is_empty() {
                    "no other volume".to_string()
                } else {
                    others
                        .iter()
                        .map(|l| format!("\"{l}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ),
        );
    }
    Ok(out)
}

impl Plan {
    /// What `--dry-run` shows: the plan and the consent it would need.
    pub(crate) fn describe(&self, source: &str, destination: &str) -> Vec<String> {
        use crate::util::format_bytes_binary as fmt;
        let mut lines = vec![
            format!(
                "volume rewrite \"{source}\" -> \"{destination}\" on cartridge {}{}",
                self.cartridge_barcode,
                self.cartridge_serial
                    .as_deref()
                    .map(|s| format!(" (chip serial {s})"))
                    .unwrap_or_default()
            ),
            format!(
                "  live data: {} slice(s), {}, read into staging at {}",
                self.slices.len(),
                fmt(self.live_bytes),
                self.compact_dir.display()
            ),
            format!(
                "  freed on the cartridge: {} (reclaimable and purged versions)",
                fmt(self.reclaimable_bytes)
            ),
        ];
        if self.needs_typed_consent() {
            lines.push(
                "  consent: some live data has NO copy on any other volume — the source's \
                 label typed, or --only-copy-on-staging, would be required (--yes does not \
                 give it):"
                    .to_string(),
            );
            lines.extend(
                self.typed_facts(source, destination)
                    .into_iter()
                    .map(|l| format!("    {l}")),
            );
        } else if self.tier2_facts.is_empty() {
            lines.push(
                "  consent: none needed — every live slice has a copy on another volume and \
                 no version falls below its policy"
                    .to_string(),
            );
        } else {
            lines.push("  consent: the usual Tier-2 prompt (or --yes):".to_string());
            lines.extend(self.tier2_facts.iter().map(|f| format!("    {f}")));
        }
        lines
    }

    pub(crate) fn to_json(&self, source: &str, destination: &str) -> serde_json::Value {
        serde_json::json!({
            "dry_run": true,
            "source": source,
            "destination": destination,
            "cartridge": self.cartridge_barcode,
            "cartridge_serial": self.cartridge_serial,
            "live_slices": self.slices.len(),
            "live_bytes": self.live_bytes,
            "reclaimable_bytes": self.reclaimable_bytes,
            "staging": self.compact_dir.display().to_string(),
            "consent": if self.needs_typed_consent() {
                "typed_label"
            } else if self.tier2_facts.is_empty() {
                "none"
            } else {
                "tier2"
            },
            "only_copy": self.sole_versions().into_iter().map(|(unit, version, slices, bytes)| {
                serde_json::json!({"unit": unit, "version": version, "slices": slices, "bytes": bytes})
            }).collect::<Vec<_>>(),
            "tier2_facts": self.tier2_facts,
        })
    }
}

/// What the consent is for, in the words every prompt and refusal of this
/// command uses.
fn consent_action(source: &str, destination: &str) -> String {
    format!(
        "rewrite volume \"{source}\" in place onto \"{destination}\" (retire it, erase its \
         cartridge, write the staged slices to \"{destination}\")"
    )
}

/// The non-interactive half of the consent, asked before anything is read:
/// a `--only-copy-on-staging` that does not match, or no way to give the
/// typed consent at all, or a Tier-2 prompt with no terminal and no `--yes`.
/// The prompts themselves come after the staged slices are verified.
fn check_consent_obtainable(plan: &Plan, opts: &RewriteOptions<'_>) -> Result<()> {
    let tty = crate::cli::consent::stdin_is_terminal();
    let action = consent_action(opts.source, opts.destination);
    if plan.needs_typed_consent() {
        if let Some(word) = opts.only_copy_on_staging {
            if word != opts.source {
                // Same refusal, same words, as the gate itself.
                return crate::cli::consent::confirm_only_copy(
                    &action,
                    &[],
                    opts.source,
                    Some(word),
                );
            }
        } else if !tty {
            return crate::cli::consent::confirm_only_copy(
                &action,
                &plan.typed_facts(opts.source, opts.destination),
                opts.source,
                None,
            );
        }
    } else if !plan.tier2_facts.is_empty() && !opts.assume_yes && !tty {
        return crate::cli::consent::confirm(&action, &plan.tier2_facts, false);
    }
    Ok(())
}

// ── The seam ────────────────────────────────────────────────────────────────

/// The volume `volume init` is about to create on the erased cartridge, as
/// far as the catalog and the chip can say before it exists.
#[derive(Debug, Clone)]
pub struct ExpectedVolume {
    pub label: String,
    pub media_type: String,
    pub capacity_bytes: i64,
    pub cartridge_serial: String,
    pub manufacturer: String,
}

/// The steps of a rewrite that touch the drive.
pub trait RewriteSteps {
    /// The quiet-host question `volume write` asks (ADR-0012 2026-09-24 item
    /// 7), asked ONCE per invocation: by a rewrite before the read and long
    /// before the erase, by `--resume` before it finishes (W7, ADR-0012 item
    /// 347). The write after the erase must never be refused over it.
    fn host_preflight(&self, what: &str) -> Result<()>;
    /// What the write would refuse, rehearsed on the real thing: the new
    /// volume's Layout is built from the staged slices exactly as the write
    /// will build it (the envelopes with their catalogues, the cross-volume
    /// index, `catalog.db`, the backups, the seal) and run through the write's
    /// own pre-flight `validate` — a staged set not whole on disk, a tenant or
    /// the operator without a key, a missing escrow recipient, and CAPACITY:
    /// the on-tape total, margin included, against what the cartridge may
    /// take. For a write of only `only_stage_sets` (`None`: every staged
    /// set). Asked after the slices are staged and before anything is
    /// retired, because after the erase a refusal would leave the staged
    /// slices with nowhere to go. A refusal names the numbers.
    fn write_preflight(
        &self,
        expected: &ExpectedVolume,
        only_stage_sets: Option<&[i64]>,
    ) -> Result<Option<write::CapacityNumbers>>;
    /// `compact-read` the source's live slices into staging.
    fn read(&self, source: &str) -> Result<CompactReadReport>;
    /// `cartridge erase` (short) of the cartridge in the drive, confirmed
    /// with `confirm_label` — the source's label, which must be the label on
    /// the tape's File 0 — or, for a tape that reads blank or EMPTY (an
    /// earlier run's erase the catalog never recorded, issue #537), with
    /// `cartridge_serial`, the chip serial the rewrite recorded.
    fn erase(&self, confirm_label: &str, cartridge_serial: Option<&str>) -> Result<EraseReport>;
    /// `volume init LABEL` on the loaded cartridge.
    fn init(&self, label: &str) -> Result<Initialized>;
    /// `volume write LABEL` with the FULL confirm, writing only
    /// `only_stage_sets` when given.
    fn write(&self, label: &str, only_stage_sets: Option<&[i64]>) -> Result<()>;
    /// `volume resume LABEL` with the FULL confirm: continue a write that
    /// stopped after its plan.
    fn resume_write(&self, label: &str) -> Result<()>;
    /// The chip serial of the cartridge in the drive, if it can be read.
    fn chip_serial(&self) -> Option<String>;
    /// The one refusal every write path gives on an empty drive (issue
    /// #355, [`crate::tape::media_detect::ensure_medium_loaded`]): "no
    /// cartridge loaded in <device>", from a non-blocking probe. Asked
    /// before the quiet-host question and the chip read
    /// ([`Self::chip_serial`]), whose MAM read falls back on an empty drive
    /// to a blocking open that waits out the st driver's no-medium timeout
    /// (~2 minutes) and then blames sg permissions (review round 2 W1).
    fn ensure_medium_loaded(&self) -> Result<()> {
        crate::tape::media_detect::ensure_medium_loaded(self.device())
    }
    /// The drive the rewrite runs on (`--device`): a `--resume`'s rehearsal
    /// plans against its backend, as a fresh rewrite's plan does.
    fn device(&self) -> &str;
}

/// [`RewriteSteps`] on the real drive.
pub struct DriveRewriteSteps<'a> {
    pub conn: &'a Connection,
    pub paths: &'a crate::config::TapectlPaths,
    pub config: &'a Config,
    pub device: &'a str,
    pub allow_missing_escrow: bool,
    pub prewrite_hash: bool,
    /// The global `--yes`: it answers `volume write`'s quiet-host question
    /// and nothing else.
    pub assume_yes: bool,
    /// `--keep-staging`, for the write's own session: its intent records it,
    /// so a `volume resume` of an interrupted one keeps the staging too.
    pub keep_staging: bool,
}

/// The scope of the write inside a rewrite: its stage sets
/// ([`write::rewrite_write_scope`]), moved nowhere, with the rewrite's
/// `--keep-staging` (#662 item 9).
fn write_scope(only_stage_sets: Option<&[i64]>, keep_staging: bool) -> write::WriteScope {
    write::WriteScope {
        keep_staging,
        ..write::rewrite_write_scope(only_stage_sets).into()
    }
}

impl RewriteSteps for DriveRewriteSteps<'_> {
    fn host_preflight(&self, what: &str) -> Result<()> {
        progress::waited(
            || "the operator to answer the quiet-host check".to_string(),
            || crate::host_check::preflight(&self.config.host_check(), what, self.assume_yes),
        )
    }

    fn write_preflight(
        &self,
        expected: &ExpectedVolume,
        only_stage_sets: Option<&[i64]>,
    ) -> Result<Option<write::CapacityNumbers>> {
        write::rehearse_write_capacity(
            self.conn,
            self.paths,
            self.config,
            self.device,
            crate::cli::volume::DEFAULT_BLOCK_SIZE,
            &write::RehearsedVolume {
                label: &expected.label,
                media_type: &expected.media_type,
                capacity_bytes: expected.capacity_bytes,
                cartridge_serial: &expected.cartridge_serial,
                manufacturer: &expected.manufacturer,
            },
            only_stage_sets,
            self.allow_missing_escrow,
        )
        .map(Some)
    }

    fn read(&self, source: &str) -> Result<CompactReadReport> {
        use crate::tape::contact::Operation;
        use crate::tape::contact_runner::ReadCheck;
        // The same fact check every read path runs, before the store opens
        // (issue #166), and the contact `compact-read` makes — recorded as
        // this command's: `volume rewrite`.
        let check = ReadCheck::check(
            self.conn,
            self.config,
            Operation::VolumeRewrite,
            self.device,
        )?;
        let mut drive = check.open(crate::cli::volume::DEFAULT_BLOCK_SIZE)?;
        let (store, site) = drive.parts();
        recovery::compact_read(self.conn, self.config, source, store, site)
    }

    fn erase(&self, confirm_label: &str, cartridge_serial: Option<&str>) -> Result<EraseReport> {
        crate::volume::erase::cartridge_erase(
            self.conn,
            self.config,
            self.device,
            crate::volume::erase::EraseOptions {
                mode: crate::store::EraseMode::Short,
                confirm_label: Some(confirm_label),
                dry_run: false,
                block_size: crate::cli::volume::DEFAULT_BLOCK_SIZE,
                cartridge_serial,
            },
        )
    }

    fn init(&self, label: &str) -> Result<Initialized> {
        // No `--force`: the cartridge was just erased and read back EMPTY,
        // which is `volume init`'s own verified-erase blank proof.
        write::volume_init(
            self.conn,
            self.config,
            write::InitRequest::new(label),
            write::WriteDrive::device(self.device, crate::cli::volume::DEFAULT_BLOCK_SIZE),
        )
    }

    fn write(&self, label: &str, only_stage_sets: Option<&[i64]>) -> Result<()> {
        write::volume_write(
            self.conn,
            self.paths,
            self.config,
            write::WriteRequest::new(
                label,
                write::WriteFlags {
                    force: false,
                    allow_missing_escrow: self.allow_missing_escrow,
                    prewrite_hash: self.prewrite_hash,
                    full_confirm: true,
                    // The quiet-host question was asked once in this
                    // invocation (`host_preflight`), by `rewrite` before its
                    // read or by `resume` before `finish_from`; it is not
                    // asked again with the cartridge erased and the slices
                    // staged (W7, ADR-0012 item 347).
                    assume_yes: true,
                },
            )
            .scoped(write_scope(only_stage_sets, self.keep_staging)),
            write::WriteDrive::device(self.device, crate::cli::volume::DEFAULT_BLOCK_SIZE),
        )
    }

    fn resume_write(&self, label: &str) -> Result<()> {
        write::volume_resume(
            self.conn,
            self.paths,
            self.config,
            write::ResumeRequest {
                keep_staging: self.keep_staging,
                ..write::ResumeRequest::new(
                    label,
                    write::WriteFlags {
                        force: false,
                        // The waiver the write recorded applies whatever this
                        // says; one this invocation was given applies too (W1).
                        allow_missing_escrow: self.allow_missing_escrow,
                        prewrite_hash: self.prewrite_hash,
                        full_confirm: true,
                        // As in `write`: asked once in this invocation, not
                        // again.
                        assume_yes: true,
                    },
                )
            },
            write::WriteDrive::device(self.device, crate::cli::volume::DEFAULT_BLOCK_SIZE),
        )
        .map(|_| ())
    }

    fn chip_serial(&self) -> Option<String> {
        let backend = crate::config::resolve_lto_backend(self.config, Some(self.device)).ok()?;
        crate::tape::media_detect::detect(self.device, &backend.device_sg)
            .mam
            .serial
    }

    fn device(&self) -> &str {
        self.device
    }
}

// ── The staged slices, re-read from the disk ────────────────────────────────

/// Re-read every slice `read` staged from the staging disk and match its
/// ciphertext hash and size against what the catalog recorded for it
/// (`stage_slices.sha256_encrypted`, `encrypted_bytes`).
///
/// `compact-read` verified each slice as it streamed off the tape; this is
/// the second look, at the bytes that will be the only copy: what the disk
/// holds now, not what passed through memory. A mismatch refuses before
/// anything destructive, naming the unit, version, slice and path.
pub fn verify_staged(conn: &Connection, staged: &[StagedSlice]) -> Result<()> {
    use crate::pass_count::Sha256;
    use sha2::Digest;
    use std::io::Read;

    let phase = progress::phase(
        "rewrite-verify-staged",
        Some(
            staged
                .iter()
                .map(|s| std::fs::metadata(&s.path).map(|m| m.len()).unwrap_or(0))
                .sum(),
        ),
    );
    for slice in staged {
        // Between slices, as every long read is interruptible (issue #404):
        // nothing destructive has happened yet, and the caller puts staging
        // back on this error as on a mismatch.
        crate::signal::check(|| {
            "volume rewrite stopped while re-reading the staged slices; nothing destructive \
             was done and staging was put back as it was"
                .to_string()
        })?;
        let (expected, bytes, unit, version, number): (String, i64, String, i64, i64) = conn
            .query_row(
                "SELECT sl.sha256_encrypted, sl.encrypted_bytes, u.name, s.version, sl.slice_number
                 FROM stage_slices sl
                 JOIN stage_sets ss ON ss.id = sl.stage_set_id
                 JOIN snapshots s ON s.id = ss.snapshot_id
                 JOIN units u ON u.id = s.unit_id
                 WHERE sl.id = ?1",
                params![slice.slice_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
        phase.item(format!("{unit} v{version} slice {number}"));
        let mismatch = |what: String| {
            TapectlError::Other(format!(
                "volume rewrite refused: the staged copy of unit \"{unit}\" v{version} slice \
                 {number} ({}) is not what the catalog recorded — {what}. Nothing destructive \
                 was done: the source volume is untouched and its staging was put back as it \
                 was.",
                slice.path.display()
            ))
        };
        let mut file = std::fs::File::open(&slice.path)
            .map_err(|e| mismatch(format!("it cannot be opened: {e}")))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut total: i64 = 0;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| mismatch(format!("it cannot be read: {e}")))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            total += n as i64;
            progress::add_bytes(n as u64);
        }
        let actual = format!("{:x}", hasher.finalize());
        if total != bytes {
            return Err(mismatch(format!(
                "it holds {total} bytes, the catalog recorded {bytes}"
            )));
        }
        if actual != expected {
            return Err(mismatch(format!(
                "its sha256 is {actual}, the catalog recorded {expected}"
            )));
        }
    }
    phase.done();
    Ok(())
}

/// Put staging back as `volume rewrite` found it, for a rewrite that
/// refuses before it destroys anything: each slice file it read is removed,
/// each `staging_path` and `released_at` is restored to what it was (the
/// read's own undo, [`recovery::unstage`]), and each stage set it promoted
/// goes back to the status it had.
fn restore_staging(
    conn: &Connection,
    staged: &[StagedSlice],
    prior_status: &HashMap<i64, String>,
    compact_dir: &Path,
) {
    // The slices first: the statuses below judge the rows as restored.
    recovery::unstage(conn, staged);
    for (set, status) in prior_status {
        // Issue #537's concern: a set read as `staged` before this run may
        // have been staged only by an earlier run of this rewrite that was
        // killed after its read promoted it, into this same directory. Its
        // slices' prior path is then the file just removed, so it is not
        // staged: it is what it was before that run, released, its copy the
        // untouched source. (That run's read cleared their `released_at`,
        // so each is judged below, and its path is gone.) A set whose
        // slices not released are all still on disk keeps the status it
        // had, a spanning set partly released included (review 14 W1).
        let status = if status == "staged" && !every_slice_on_disk(conn, *set) {
            "cleaned"
        } else {
            status.as_str()
        };
        if let Err(e) = conn.execute(
            "UPDATE stage_sets SET status = ?2,
                 cleaned_at = CASE WHEN ?2 = 'cleaned' THEN COALESCE(cleaned_at, datetime('now'))
                                   ELSE cleaned_at END
             WHERE id = ?1 AND status = 'staged'",
            params![set, status],
        ) {
            warn!(stage_set_id = set, error = %e, "could not restore a stage set's status");
        }
    }
    let _ = std::fs::remove_dir(compact_dir);
}

/// Every slice of stage set `set` still meant to be staged (not released by
/// the per-slice release) has a staging path that names a file on disk. A
/// released slice is not missing: a spanning set the per-slice release left
/// `staged` has some (review 14 W1). A set with every slice released is
/// `cleaned` already, so it never reaches this as `staged`. A catalog that
/// cannot answer answers no.
fn every_slice_on_disk(conn: &Connection, set: i64) -> bool {
    let paths: rusqlite::Result<Vec<Option<String>>> = conn
        .prepare(
            "SELECT staging_path FROM stage_slices
             WHERE stage_set_id = ?1 AND released_at IS NULL",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![set], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        });
    match paths {
        Ok(paths) => paths
            .iter()
            .all(|p| p.as_deref().is_some_and(|p| Path::new(p).is_file())),
        Err(_) => false,
    }
}

// ── The command ─────────────────────────────────────────────────────────────

/// What a rewrite did, for the CLI to print.
#[derive(Debug)]
pub struct RewriteReport {
    pub source: String,
    pub destination: String,
    pub consent: Consent,
    pub slices: usize,
    pub bytes: i64,
    /// Bytes of reclaimable/purged versions the rewrite dropped from the
    /// cartridge (0 on a resume, which no longer knows).
    pub reclaimed_bytes: i64,
    pub resumed: bool,
    /// What happened to the staged slices after the full readback.
    pub release: Option<crate::staging::post_seal::StagingRelease>,
    /// Set when `--resume` found nothing left to write and closed the record
    /// instead: the staged slices were released because every one has a
    /// fully read back copy on another volume.
    pub closed_without_writing: Option<String>,
}

/// Keep `err`'s write-family classification (so its exit code stands) and
/// say what the rewrite left behind: the staged slices, held, and the command
/// that finishes it. An error that is not classified, once the tape has been
/// touched, is "interrupted, resumable" (exit 4), not "refused with the
/// medium untouched" (exit 2).
fn stopped(err: TapectlError, tape_touched: bool, note: &str) -> TapectlError {
    let with = |text: String| format!("{text}\n{note}");
    match err {
        TapectlError::WriteInterrupted(m) => TapectlError::WriteInterrupted(with(m)),
        TapectlError::WriteAborted(m) => TapectlError::WriteAborted(with(m)),
        TapectlError::WriteQuarantined(m) => TapectlError::WriteQuarantined(with(m)),
        TapectlError::ConfirmInconclusive(m) => TapectlError::ConfirmInconclusive(with(m)),
        other if tape_touched || other.erase_exit_code().is_some() => {
            TapectlError::WriteInterrupted(with(other.to_string()))
        }
        other => TapectlError::Other(with(other.to_string())),
    }
}

/// The `volume rewrite --resume` a run names, with the `--keep-staging` this
/// run was given (#662 item 9): the resume reads it from its own command
/// line alone, so one printed without it releases what the flag was to keep.
fn resume_command(destination: &str, keep_staging: bool) -> String {
    let keep = if keep_staging { " --keep-staging" } else { "" };
    format!("tapectl volume rewrite --resume {destination}{keep}")
}

fn resume_note(destination: &str, held: bool, keep_staging: bool) -> String {
    let command = resume_command(destination, keep_staging);
    if held {
        format!(
            "The rewrite is NOT finished: its staged slices are held (nothing releases them, \
             `--force` included) until \"{destination}\" has passed a full readback. Load the \
             cartridge and finish it with `{command}`."
        )
    } else {
        format!("Finish it with `{command}`.")
    }
}

/// `tapectl volume rewrite SOURCE --label NEW`.
pub fn rewrite(
    conn: &Connection,
    config: &Config,
    steps: &dyn RewriteSteps,
    opts: &RewriteOptions<'_>,
) -> Result<RewriteReport> {
    let plan = preflight(conn, config, opts)?;
    let source = opts.source;
    let destination = opts.destination;

    // An empty drive is refused here, by name (issue #355; review round 2
    // W1): after the catalog's refusals, before the quiet-host question and
    // the chip read, whose MAM read would otherwise wait out the st driver's
    // no-medium timeout and then blame sg permissions.
    steps.ensure_medium_loaded()?;

    // Everything the run can know before it reads or destroys anything is
    // asked now: the quiet-host question (so the write after the erase is
    // never refused over it) and the chip in the drive (`cartridge erase`
    // refuses without a serial, and the cartridge in the drive must be the
    // one the catalog has the source on).
    steps.host_preflight(&format!("volume rewrite \"{source}\""))?;
    let chip = require_chip(steps, &plan, source)?;

    // A stale record of an earlier rewrite of this volume that never got past
    // staging: nothing destructive happened, so it is simply replaced.
    if let Some(stale) = open_for_source(conn, plan.source_id)? {
        close(conn, stale.id, "abandoned")?;
        record_step(
            conn,
            plan.source_id,
            source,
            "rewrite_abandoned",
            serde_json::json!({"destination": stale.destination, "reason": "replaced by a new rewrite"}),
        )?;
    }

    // What staging looks like now, so a refusal before the erase can put it
    // back: every live set's status.
    let prior_status: HashMap<i64, String> = {
        let mut m = HashMap::new();
        for s in &plan.slices {
            let status: String = conn.query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![s.stage_set_id],
                |r| r.get(0),
            )?;
            m.insert(s.stage_set_id, status);
        }
        m
    };

    record_step(
        conn,
        plan.source_id,
        source,
        "rewrite_started",
        serde_json::json!({
            "destination": destination,
            "cartridge": plan.cartridge_barcode,
            "slices": plan.slices.len(),
            "live_bytes": plan.live_bytes,
            "reclaimable_bytes": plan.reclaimable_bytes,
            "staging": plan.compact_dir.display().to_string(),
            "only_copy": plan.needs_typed_consent(),
        }),
    )?;

    // 2. Read the live slices into staging.
    let phase = progress::phase("rewrite-read", Some(plan.live_bytes.max(0) as u64));
    let read = steps.read(source)?;
    phase.done();
    if read.staged_sets.is_empty()
        || read.slices_skipped > 0
        || read.staged.len() != plan.slices.len()
    {
        restore_staging(conn, &read.staged, &prior_status, &plan.compact_dir);
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: the read of \"{source}\" did not stage every live slice \
             ({} staged of {} live, {} skipped). Nothing destructive was done and staging was \
             put back as it was.",
            read.staged.len(),
            plan.slices.len(),
            read.slices_skipped
        )));
    }

    // The hold begins the moment the slices are staged, before anything is
    // checked: until the source is retired it is moot (the source is a fully
    // read back copy), and once it is retired it is the whole point.
    let consent_kind = if plan.needs_typed_consent() {
        if opts.only_copy_on_staging.is_some() {
            Consent::TypedFlag
        } else {
            Consent::TypedLabel
        }
    } else {
        Consent::CopiesElsewhere
    };
    let pending_id = insert_pending(
        conn,
        plan.source_id,
        destination,
        Some(chip.as_str()),
        consent_kind,
        opts.with_staged,
        &read.staged_sets,
    )?;

    // Anything that refuses from here to the retirement puts staging back and
    // closes the record: nothing destructive has happened.
    let abandon = |why: &str| {
        restore_staging(conn, &read.staged, &prior_status, &plan.compact_dir);
        let _ = close(conn, pending_id, "abandoned");
        let _ = record_step(
            conn,
            plan.source_id,
            source,
            "rewrite_abandoned",
            serde_json::json!({"destination": destination, "reason": why}),
        );
    };

    // 3. Re-read every staged slice from the disk.
    if let Err(e) = verify_staged(conn, &read.staged) {
        abandon("a staged slice did not match its recorded hash");
        return Err(e);
    }
    record_step(
        conn,
        plan.source_id,
        source,
        "rewrite_staged_verified",
        serde_json::json!({
            "slices": read.staged.len(),
            "bytes": read.bytes_read,
            "staging": plan.compact_dir.display().to_string(),
        }),
    )?;

    // The write that follows the erase must not be able to refuse for
    // anything the catalog and the staged files already show: whole on disk,
    // every key, the escrow recipient -- and CAPACITY. The new volume's real
    // Layout is built from the staged slices now (the envelopes, the
    // cross-volume index, catalog.db, the backups, block padding) and held to
    // the cartridge's budget, margin included; the write's own gate would
    // otherwise run only after the erase, with the staged slices the only
    // copy and nowhere to go.
    let scope: Option<&[i64]> = if opts.with_staged {
        None
    } else {
        Some(read.staged_sets.as_slice())
    };
    let expected = ExpectedVolume {
        label: destination.to_string(),
        media_type: plan.media_type.clone(),
        capacity_bytes: plan.planned_capacity,
        cartridge_serial: chip.clone(),
        manufacturer: plan.manufacturer.clone(),
    };
    let capacity = match steps.write_preflight(&expected, scope) {
        Ok(capacity) => capacity,
        Err(e) => {
            abandon("the write would be refused");
            return Err(TapectlError::Other(format!(
                "volume rewrite refused: {e}. Nothing destructive was done: the source is \
                 untouched and staging was put back as it was."
            )));
        }
    };
    if let Some(n) = capacity {
        record_step(
            conn,
            plan.source_id,
            source,
            "rewrite_capacity_checked",
            serde_json::json!({
                "destination": destination,
                "staged_bytes": n.staged,
                "generated_bytes": n.generated,
                "margin_bytes": n.margin,
                "reserve_bytes": n.reserve,
                "available_bytes": n.available,
            }),
        )?;
    }

    // 4. Consent.
    let action = consent_action(source, destination);
    let consented = if plan.needs_typed_consent() {
        crate::cli::consent::confirm_only_copy(
            &action,
            &plan.typed_facts(source, destination),
            source,
            opts.only_copy_on_staging,
        )
    } else if plan.tier2_facts.is_empty() {
        Ok(())
    } else {
        crate::cli::consent::confirm(&action, &plan.tier2_facts, opts.assume_yes)
    };
    if let Err(e) = consented {
        abandon("consent was not given");
        return Err(e);
    }
    record_step(
        conn,
        plan.source_id,
        source,
        "rewrite_consent",
        serde_json::json!({"consent": consent_kind.as_str(), "destination": destination}),
    )?;

    // 5. Retire the source. The volume's session lock is held for the
    // retirement alone: `cartridge erase` takes it again for the volume it
    // finds on the tape, and a lock is never taken twice.
    {
        let _lock = crate::staging::lock::acquire_volume_to_change(
            conn,
            plan.source_id,
            source,
            &format!("rewrite volume \"{source}\""),
        )
        .inspect_err(|_| abandon("the source volume has a live session"))?;
        let tx = crate::db::busy::immediate_tx(conn)?;
        // A-2 with LC-1 (#613; ADR-0012 item 323): the facts the consent names
        // were read before the hours-long read, and another command may have
        // given up a copy elsewhere since. What the source alone holds is read again
        // here, inside the transaction that retires it; a version it now
        // holds the only copy of, which the consent did not name, refuses:
        // the source is neither retired nor erased.
        let now = held_only_by_source(&tx, plan.source_id)?;
        let consented: std::collections::BTreeSet<(String, i64)> = plan
            .sole_versions()
            .into_iter()
            .map(|(unit, version, _, _)| (unit, version))
            .collect();
        let unnamed: std::collections::BTreeSet<(String, i64)> = now
            .sole
            .iter()
            .map(|s| (s.unit_name.clone(), s.version))
            .chain(now.last_copy_versions)
            .filter(|at| !consented.contains(at))
            .collect();
        if !unnamed.is_empty() {
            drop(tx);
            abandon("a copy elsewhere stopped counting after the consent");
            let named = unnamed
                .iter()
                .map(|(unit, version)| format!("unit \"{unit}\" v{version}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(TapectlError::Other(format!(
                "volume rewrite refused: the catalog changed since the question was answered. \
                 A copy that counted then no longer counts (another command retired, erased or \
                 quarantined it while the slices were read), and \"{source}\" now holds the \
                 only copy of {named}, which the consent did not name. Nothing destructive was \
                 done: the source is untouched and staging was put back as it was. Run \
                 `tapectl volume rewrite {source} --label {destination}` again to be asked \
                 about it."
            )));
        }
        // Still a copy, as the preflight found it: an update that matches
        // nothing means the volume changed while the slices were read.
        let changed = tx.execute(
            &format!(
                "UPDATE volumes SET status = 'retired' WHERE id = ?1 AND {}",
                coverage::eligible("volumes")
            ),
            params![plan.source_id],
        )?;
        if changed != 1 {
            drop(tx);
            abandon("the source volume changed state");
            return Err(TapectlError::Other(format!(
                "volume rewrite refused: volume \"{source}\" is no longer sealed. Nothing \
                 destructive was done."
            )));
        }
        events::log_event(
            &tx,
            "volume",
            plan.source_id,
            Some(source),
            "retired",
            Some("status"),
            Some("sealed"),
            Some("retired"),
            Some(
                &serde_json::json!({
                    "by": "volume rewrite",
                    "destination": destination,
                    "consent": consent_kind.as_str(),
                })
                .to_string(),
            ),
            None,
        )?;
        crate::destructive::free_cartridge_if_last_live(&tx, plan.source_id)?;
        tx.execute(
            "UPDATE pending_rewrites SET state = 'retired' WHERE id = ?1",
            params![pending_id],
        )?;
        tx.commit()?;
    }
    info!(volume = source, "volume rewrite: source retired");

    let pending = open_for_destination(conn, destination)?.ok_or_else(|| {
        TapectlError::Other("volume rewrite: its record vanished after it was written".into())
    })?;
    let mut report = RewriteReport {
        source: source.to_string(),
        destination: destination.to_string(),
        consent: consent_kind,
        slices: read.staged.len(),
        bytes: read.bytes_read,
        reclaimed_bytes: plan.reclaimable_bytes,
        resumed: false,
        release: None,
        closed_without_writing: None,
    };
    finish_from(conn, config, steps, pending, opts.keep_staging, &mut report)?;
    Ok(report)
}

/// `tapectl volume rewrite --resume NEW`: finish the rewrite whose
/// destination is `destination`, from wherever the catalog says it stopped.
pub fn resume(
    conn: &Connection,
    config: &Config,
    steps: &dyn RewriteSteps,
    destination: &str,
    keep_staging: bool,
) -> Result<RewriteReport> {
    let Some(pending) = open_for_destination(conn, destination)? else {
        let open: Vec<String> = conn
            .prepare(
                "SELECT destination_label FROM pending_rewrites WHERE finished_at IS NULL
                 ORDER BY destination_label",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        return Err(TapectlError::Other(format!(
            "volume rewrite --resume: no unfinished rewrite is waiting to write \"{destination}\" \
             ({}). A rewrite that finished needs nothing.",
            if open.is_empty() {
                "none is unfinished".to_string()
            } else {
                format!("unfinished: {}", open.join(", "))
            }
        )));
    };
    if pending.state == State::Staged {
        return Err(TapectlError::Other(format!(
            "volume rewrite --resume: the rewrite of \"{}\" stopped before it retired anything, \
             so nothing is lost and there is nothing to resume. Run `tapectl volume rewrite {} \
             --label {destination}` again; its unfinished record is replaced.",
            pending.source, pending.source
        )));
    }
    let mut report = RewriteReport {
        source: pending.source.clone(),
        destination: destination.to_string(),
        consent: pending.consent,
        slices: pending.stage_set_ids.len(),
        bytes: 0,
        reclaimed_bytes: 0,
        resumed: true,
        release: None,
        closed_without_writing: None,
    };
    record_step(
        conn,
        pending.source_id,
        &pending.source,
        "rewrite_resumed",
        serde_json::json!({"destination": destination, "state": pending.state.as_str()}),
    )?;

    // The hold may have lifted on another volume: a fully read back copy
    // exists elsewhere (the copies-elsewhere shape, `stage clean` then
    // legitimately released the slices; or the slices were written to another
    // cartridge by hand and verified). If the slices are gone there is
    // nothing to write: the record is closed, and the cartridge is free.
    let held = holds(conn)?;
    let any_held = pending.stage_set_ids.iter().any(|id| held.contains_key(id));
    // #420: a destination already sealed (short, its cut units since
    // written elsewhere) is finished by `finish_from`, which closes the
    // record as completed: the rewrite did write it.
    let dest_sealed = destination_facts(conn, destination, &pending.stage_set_ids)?
        .is_some_and(|d| d.status == "sealed");
    if !any_held && !dest_sealed {
        let mut still_staged = true;
        for ss in &pending.stage_set_ids {
            let status: String = conn.query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![ss],
                |r| r.get(0),
            )?;
            if status != "staged" {
                still_staged = false;
            }
        }
        if !still_staged {
            let elsewhere = fully_read_back_holders(conn, &pending.stage_set_ids)?;
            // Review 16 S2: past the init the cartridge carries the
            // destination volume, and `volume init` refuses a cartridge whose
            // volume the catalog still holds: the retire and the erase come
            // first, and are named.
            let on_cartridge =
                destination_facts(conn, destination, &pending.stage_set_ids)?.map(|d| d.status);
            close(conn, pending.id, "abandoned")?;
            let word = crate::unit::shell_word(destination);
            let reuse = match on_cartridge.as_deref() {
                Some("initialized") => format!(
                    "The cartridge of \"{}\" now carries volume \"{destination}\", which holds \
                     no copy that counts. To reuse the cartridge, give that volume up (`tapectl \
                     volume retire {word}`), erase the tape with it in the drive (`tapectl \
                     cartridge erase`); `tapectl volume init <LABEL>` and a normal write then \
                     take it",
                    pending.source
                ),
                Some("retired") => format!(
                    "The cartridge of \"{}\" carries the retired volume \"{destination}\". To \
                     reuse the cartridge, erase the tape with it in the drive (`tapectl \
                     cartridge erase`); `tapectl volume init <LABEL>` and a normal write then \
                     take it",
                    pending.source
                ),
                _ => format!(
                    "The cartridge of \"{}\" is retired{}; `tapectl volume init <LABEL>` and a \
                     normal write reuse it",
                    pending.source,
                    if pending.state >= State::Erased {
                        " and erased"
                    } else {
                        " (its tape is not yet erased: `tapectl cartridge erase`)"
                    },
                ),
            };
            let why = format!(
                "the staged slices of the rewrite of \"{}\" were released because every one has \
                 a fully read back copy on {}, so there is nothing to write to \"{destination}\" \
                 and the record is closed. {reuse}",
                pending.source,
                if elsewhere.is_empty() {
                    "another volume".to_string()
                } else {
                    format!("volume(s) {}", elsewhere.join(", "))
                },
            );
            record_step(
                conn,
                pending.source_id,
                &pending.source,
                "rewrite_abandoned",
                serde_json::json!({"destination": destination, "reason": why}),
            )?;
            report.closed_without_writing = Some(why);
            return Ok(report);
        }
    }
    // W1 (ADR-0012 item 347, Q15): an erase still to come is preceded by
    // the rehearsal of the write after it, from the catalog and the disk
    // alone; a refusal leaves the cartridge unerased and the record where it
    // stopped. Before the quiet-host question, as the write's own refusals
    // are: a resume refused for its own reason is not asked about the host.
    if erase_to_come(conn, &pending)? {
        if let Err(e) = rehearse_at_resume(conn, config, steps, &pending) {
            let _ = record_step(
                conn,
                pending.source_id,
                &pending.source,
                "rewrite_stopped",
                serde_json::json!({"destination": destination, "error": e.to_string()}),
            );
            return Err(stopped(
                TapectlError::Other(format!(
                    "volume rewrite --resume refused before the erase: {e}. The cartridge was \
                     not erased: \"{}\" stays retired and its tape is untouched.",
                    pending.source
                )),
                // As a stopped erase: the source is already retired, so
                // "refused, nothing changed" (exit 2) would be untrue; the
                // resume is the remedy (exit 4).
                true,
                &resume_note(destination, true, keep_staging),
            ));
        }
    }
    // An erase or an init still to come (no destination volume yet, which
    // an erase still to come implies: `erase_to_come`) reads the chip first
    // (`check_same_cartridge`): an empty drive is refused here, by name,
    // after the rehearsal and before the quiet-host question (issue #355;
    // review round 2 W1). Past the init no chip is read; the write or the
    // resumed write `finish_from` runs probes on its own.
    if destination_facts(conn, destination, &pending.stage_set_ids)?.is_none() {
        // ADR-0012 item 352 (Q53): exit 4 like every refusal before the erase.
        steps
            .ensure_medium_loaded()
            .map_err(|e| stopped(e, true, &resume_note(destination, true, keep_staging)))?;
    }
    // W7 (ADR-0012 item 347, Q24): the quiet-host question a fresh rewrite
    // asks before its read, asked here before the erase, the init or the
    // write `finish_from` may run, and answered by `--yes`. Once: the write
    // and the resumed write after it pass `--yes` on.
    // ADR-0012 item 352 (Q53): a decline is a refusal of a rewrite whose
    // source is retired, so exit 4 (the resume finishes it), as the
    // rehearsal's refusal is.
    steps
        .host_preflight(&format!("volume rewrite --resume \"{destination}\""))
        .map_err(|e| stopped(e, true, &resume_note(destination, true, keep_staging)))?;
    finish_from(conn, config, steps, pending, keep_staging, &mut report)?;
    Ok(report)
}

/// Labels of the eligible volumes carrying a fully read back copy of any of
/// `stage_sets`, for the sentence that says where the data went.
fn fully_read_back_holders(conn: &Connection, stage_sets: &[i64]) -> Result<Vec<String>> {
    let mut labels = std::collections::BTreeSet::new();
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT hv.label FROM writes hw JOIN volumes hv ON hv.id = hw.volume_id
         WHERE hw.stage_set_id = ?1 AND {holds_hw}
           AND hw.write_verified = 1 AND {}",
        coverage::eligible("hv"),
        holds_hw = crate::policy::coverage::holds_slices("hw")
    ))?;
    for ss in stage_sets {
        for label in stmt.query_map(params![ss], |r| r.get::<_, String>(0))? {
            labels.insert(label?);
        }
    }
    Ok(labels.into_iter().collect())
}

/// The destination volume's catalog facts, for the continuation.
#[derive(Debug)]
struct DestinationFacts {
    /// `volumes.id`.
    id: i64,
    status: String,
    /// The volume is quarantined (`coverage::quarantined`): a confirm or a
    /// verify proved its medium bad.
    quarantined: bool,
    /// `volumes.sealed_at` is set: a write session sealed this tape.
    seal_recorded: bool,
    /// Writes of the rewrite's sets in a state `volume resume` can continue.
    resumable_writes: i64,
    /// Every one of the rewrite's sets is done: every slice of it that is
    /// still staged is held in a write that was fully read back on an
    /// eligible volume, this one or another
    /// ([`coverage::staged_slices_fully_read_back`]).
    fully_read_back: bool,
    sealed_not_read_back: bool,
    mounted_cartridge: Option<i64>,
    /// #420, item 288: the rewrite's sets this sealed volume took in part (a
    /// `range`) or not at all (no row), and whose remaining slices no volume
    /// holds fully read back yet. They stay staged and held; an ordinary
    /// `volume write` writes them onto another cartridge.
    rest_pending: Vec<i64>,
    /// `volumes.ended_after`: where this volume's tape ended, if short.
    ended_after: Option<i64>,
}

fn destination_facts(
    conn: &Connection,
    label: &str,
    stage_sets: &[i64],
) -> Result<Option<DestinationFacts>> {
    let row: Option<(i64, String, Option<i64>, bool, bool)> = conn
        .query_row(
            &format!(
                "SELECT v.id, v.status, v.ended_after, v.sealed_at IS NOT NULL, {}
                   FROM volumes v WHERE v.label = ?1",
                coverage::quarantined("v")
            ),
            params![label],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((id, status, ended_after, seal_recorded, quarantined)) = row else {
        return Ok(None);
    };
    let resumable_writes: i64 = conn.query_row(
        "SELECT COUNT(*) FROM writes WHERE volume_id = ?1
           AND status IN ('planned', 'in_progress', 'interrupted')",
        params![id],
        |r| r.get(0),
    )?;
    let mut fully = !stage_sets.is_empty();
    let mut sealed_not_read_back = false;
    let mut rest_pending = Vec::new();
    for ss in stage_sets {
        let (completed, verified, range): (i64, i64, i64) = conn.query_row(
            "SELECT COALESCE(SUM(status = 'completed'), 0),
                    COALESCE(SUM(CASE WHEN status = 'completed' THEN write_verified END), 0),
                    COALESCE(SUM(status = 'range'), 0)
             FROM writes WHERE volume_id = ?1 AND stage_set_id = ?2",
            params![id, ss],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        // Whole on this volume and read back in full: done.
        if completed > 0 && verified > 0 {
            continue;
        }
        if completed > 0 {
            fully = false;
            sealed_not_read_back = true;
            continue;
        }
        if status != "sealed" {
            // Nothing of this set is on a destination not yet sealed: the
            // write is still to run.
            fully = false;
            continue;
        }
        // The sealed destination took part of the set (a `range`) or none of
        // it. Every slice the rewrite staged that is held by a fully read
        // back write, here or elsewhere, is done (the rest was written by
        // another cartridge's ordinary write); otherwise the staged slices
        // without such a holder are the one thing left to write (#579, §5.4:
        // the test is for each slice the rewrite staged, not for the whole
        // stage set).
        let _ = range;
        let elsewhere: bool = conn.query_row(
            &format!("SELECT {}", coverage::staged_slices_fully_read_back("?1")),
            params![ss],
            |r| r.get(0),
        )?;
        if !elsewhere {
            fully = false;
            rest_pending.push(*ss);
        }
    }
    let mounted_cartridge: Option<i64> = conn
        .query_row(
            "SELECT cartridge_id FROM cartridge_volumes
             WHERE volume_id = ?1 AND unmounted_at IS NULL",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(Some(DestinationFacts {
        id,
        status,
        quarantined,
        seal_recorded,
        resumable_writes,
        fully_read_back: fully,
        sealed_not_read_back,
        mounted_cartridge,
        rest_pending,
        ended_after,
    }))
}

/// Why `volume rewrite --resume` cannot go on at a destination that is
/// `initialized` with its seal recorded or its condition quarantined and no
/// session to resume (review 16 WP-3), and the way on: the held slices go
/// onto another cartridge by an ordinary write read back in full, as
/// [`short_at_the_destination`] names it, and `--resume` then closes the
/// record. When every staged slice already has such a copy, the write is
/// done and only the release is left; the release is `stage clean --unit U
/// --version N --force` for each set, since the destination's `aborted` rows
/// keep them from a bare `stage clean`. Where `volume resume` could still
/// re-confirm the destination's aborted session (its layout on disk, a clean
/// full verify recorded or still to run), that route comes first: it
/// finishes the rewrite on this cartridge. Exit 4, as every stop past the
/// retirement (item 358 Q86).
fn destination_cannot_be_written(
    conn: &Connection,
    destination: &str,
    dest: &DestinationFacts,
    stage_sets: &[i64],
    keep_staging: bool,
) -> Result<TapectlError> {
    let resume = resume_command(destination, keep_staging);
    let why = if dest.quarantined {
        "it is quarantined: its confirm or a verify found that the tape is not what was \
         written"
    } else {
        "its seal is recorded and its write session ended without a passing readback"
    };
    let mut copied = !stage_sets.is_empty();
    for ss in stage_sets {
        let elsewhere: bool = conn.query_row(
            &format!("SELECT {}", coverage::staged_slices_fully_read_back("?1")),
            params![ss],
            |r| r.get(0),
        )?;
        copied &= elsewhere;
    }
    // Review 16 M1: the destination's own rows for these sets are `aborted`,
    // which a bare `stage clean` reads as an unfinished write and keeps
    // without a word, so the release is named set by set with `--force`.
    // It is named only behind a copy read back in full on another volume:
    // until then the rewrite's hold keeps the slices, `--force` or not.
    let mut releases = Vec::new();
    for ss in stage_sets {
        let (unit, version): (String, i64) = conn.query_row(
            "SELECT u.name, s.version FROM stage_sets ss
               JOIN snapshots s ON s.id = ss.snapshot_id
               JOIN units u ON u.id = s.unit_id
              WHERE ss.id = ?1",
            params![ss],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        releases.push(format!(
            "`tapectl stage clean --unit {} --version {version} --force`",
            crate::unit::shell_word(&unit)
        ));
    }
    let releases = releases.join(", ");
    let named = format!(
        "by name (a bare `stage clean` keeps them, because \"{destination}\" still has an \
         unfinished write of them on record)"
    );
    // Review of r31-a, F2: what the releases also do. The session reclaim
    // behind `stage clean --force` is not scoped by `--unit`/`--version`.
    let reach = format!(
        "Before any release below, mind what its `--force` also does: it removes the kept \
         session of every volume still waiting to be re-confirmed, \"{destination}\" included, \
         and such a volume then counts as no copy for good. A bare `stage clean` names them: \
         first finish each other one (`volume verify`, then `volume resume`). It also releases \
         a set that is still below its copy floor, so write a copy that is still owed first."
    );
    let way_on = if copied {
        format!(
            "Every staged slice of the rewrite now has a copy read back in full on another \
             volume, so the hold is lifted and nothing is left to write. {reach} Release each \
             set's staging {named}: {releases}. `{resume}` then closes the rewrite's record."
        )
    } else {
        format!(
            "The rewrite's staged slices are on no volume read back in full, so they stay \
             held (`--force` does not release them). Write them onto another \
             cartridge with a full readback: load a blank one and run `tapectl volume write \
             <LABEL> --init --full-confirm` (it writes everything staged, these slices among \
             them). {reach} Run before that copy exists, the releases free no set and still \
             remove those sessions. Once that tape is sealed and read back in full, and not \
             before, release each set's staging {named}: {releases}. `{resume}` then closes \
             the rewrite's record."
        )
    };
    // Review 16 S1: a tape that sealed and whose session was then aborted
    // may be whole. `volume resume` re-confirms such a session against its
    // frozen layout once a clean full verify is recorded after the abort
    // (ADR-0012, 2026-09-23), and the volume then counts: the rewrite
    // finishes on this cartridge after all, with nothing written. Named only
    // where resume's own gates allow it and the layout is still on disk
    // (WP-8); the verify is named unless one already passed since the abort.
    let label = crate::unit::shell_word(destination);
    let finish_here = resume_command(&label, keep_staging);
    let reconfirm = if crate::volume::session::aborted_session_layout_on_disk(conn, dest.id)?
        && crate::volume::session::aborted_session_reconfirmable_after_verify(conn, dest.id)?
    {
        let verified = crate::volume::session::resume_would_reconfirm(conn, dest.id)?;
        let first = if verified {
            "A passing full verify is recorded since its session was aborted: with this \
             cartridge loaded, run"
                .to_string()
        } else {
            format!(
                "With this cartridge loaded, run `tapectl volume verify {label}` (full by \
                 default); if it reads every file back clean, run"
            )
        };
        Some(format!(
            "It can still finish on this cartridge, without writing: the tape is sealed, and \
             its aborted session can be re-confirmed. {first} `tapectl volume resume {label}`, \
             which re-confirms the session against the tape and records the volume as sealed; \
             `{finish_here}` then finishes the rewrite. Should the verify or the re-confirm \
             fail, the tape is no copy, and the other way is this."
        ))
    } else {
        None
    };
    let finish = match reconfirm {
        Some(route) => format!("The rewrite is NOT finished. {route}"),
        None => "The rewrite is NOT finished, and it cannot finish on this cartridge.".to_string(),
    };
    Ok(TapectlError::WriteInterrupted(format!(
        "volume \"{destination}\" cannot take the rewrite's staged slices: {why}, and a tape \
         whose seal is recorded is never written again (ADR-0003). {finish} {way_on}"
    )))
}

/// Why a rewrite whose destination took only part of its sets stays open
/// (#420, ADR-0012 items 288 and 289; layout-session.md "Later contacts": the
/// rewrite stays open, the remaining slices stay pinned in staging, and the
/// command names `volume write`). The destination's tape ended at the early
/// warning or at the fill ceiling the plan stops at: `unfinished` sets are on
/// it in part (a `range`) or not at all, their remaining staged slices are
/// the only copy and stay held, and an ordinary write onto another
/// cartridge, read back in full, is what lifts the hold.
fn short_at_the_destination(
    conn: &Connection,
    destination: &str,
    ended_after: Option<i64>,
    unfinished: &[i64],
    keep_staging: bool,
) -> Result<TapectlError> {
    let mut units = Vec::with_capacity(unfinished.len());
    for ss in unfinished {
        let unit: Option<String> = conn
            .query_row(
                "SELECT u.name || ' v' || s.version FROM stage_sets ss
                   JOIN snapshots s ON s.id = ss.snapshot_id
                   JOIN units u ON u.id = s.unit_id WHERE ss.id = ?1",
                params![ss],
                |r| r.get(0),
            )
            .optional()?;
        let name = unit.unwrap_or_else(|| format!("stage set {ss}"));
        // The staged slices of it with no fully read back holder: the ones
        // that keep the rewrite open (#579).
        let mut stmt = conn.prepare(&format!(
            "SELECT hs.slice_number FROM stage_slices hs
              WHERE hs.stage_set_id = ?1 AND hs.released_at IS NULL
                AND NOT {} ORDER BY hs.slice_number",
            coverage::slice_read_back_holder("hs")
        ))?;
        let numbers = stmt
            .query_map(params![ss], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let list = numbers
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        units.push(format!(
            "{name}: staged {} {list}",
            if numbers.len() == 1 {
                "slice"
            } else {
                "slices"
            }
        ));
    }
    Ok(TapectlError::WriteInterrupted(format!(
        "volume \"{destination}\" took only part of this rewrite: {}, and {} \
         {} still staged without a copy read back in full: {}. Those staged slices \
         are on no volume read back in full, so they stay held (nothing releases them, \
         `--force` included); a slice the rewrite did not stage never holds it open. \
         Write them onto another cartridge with a full readback: load one and run \
         `tapectl volume write <LABEL> --init --full-confirm` (it writes the staged \
         slices that still need a copy, these among them), then `{}` closes the rewrite{}.",
        ended_after.map_or_else(
            || "its plan ended before the end of the slices it was given".to_string(),
            |k| format!("its tape ended after file {k}"),
        ),
        crate::render::plural(units.len() as i64, "unit", "units"),
        if units.len() == 1 { "is" } else { "are" },
        units.join("; "),
        resume_command(destination, keep_staging),
        if keep_staging {
            " and keeps staging"
        } else {
            " and releases staging"
        },
    )))
}

/// Whether [`finish_from`] has the source's erase still to run: the source
/// is not erased, no destination volume exists, and the record has not
/// passed its erase.
fn erase_to_come(conn: &Connection, pending: &Pending) -> Result<bool> {
    let source_status: String = conn.query_row(
        "SELECT status FROM volumes WHERE id = ?1",
        params![pending.source_id],
        |r| r.get(0),
    )?;
    let dest = destination_facts(conn, &pending.destination, &pending.stage_set_ids)?;
    Ok(!(source_status == "erased" || dest.is_some() || pending.state >= State::Erased))
}

/// A `--resume` whose erase is still to come rehearses the write it will run
/// after it, as a fresh rewrite rehearses it before it retires anything (W1,
/// ADR-0012 item 347 Q15: `volume rewrite` never erases until the write it
/// will run has passed every check that write runs). This invocation may be
/// told other flags (`--allow-missing-escrow`), run on another drive, or
/// find staging changed since, so the first run's rehearsal does not stand
/// for it. The destination is the one the first run planned: the source's
/// generation, and the capacity [`destination_medium`] decides on the
/// cartridge the rewrite recorded.
fn rehearse_at_resume(
    conn: &Connection,
    config: &Config,
    steps: &dyn RewriteSteps,
    pending: &Pending,
) -> Result<()> {
    // Review 15 #30 (B3-1): a cartridge retired for good while the rewrite
    // was open (`cartridge retire`) is refused before the erase: the init
    // after it would refuse it (ADR-0011), and the erase would have
    // destroyed a readable tape for a rewrite that cannot finish.
    let cartridge = match &pending.cartridge_serial {
        Some(serial) => binding::select_cartridge(conn, "serial_number", serial)?,
        // No chip serial was recorded: the source's own mount names it.
        None => match conn
            .query_row(
                "SELECT c.barcode FROM cartridge_volumes cv
                 JOIN cartridges c ON c.id = cv.cartridge_id
                 WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
                params![pending.source_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            Some(barcode) => binding::select_cartridge(conn, "barcode", &barcode)?,
            None => None,
        },
    };
    if let Some(row) = cartridge {
        binding::refuse_retired(&row)?;
    }
    let (media_type, capacity): (Option<String>, i64) = conn.query_row(
        "SELECT media_type, capacity_bytes FROM volumes WHERE id = ?1",
        params![pending.source_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (cartridge_nominal, manufacturer): (i64, Option<String>) = match &pending.cartridge_serial {
        Some(serial) => conn
            .query_row(
                "SELECT nominal_capacity, manufacturer FROM cartridges WHERE serial_number = ?1",
                params![serial],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, None)),
        None => (0, None),
    };
    let (backend, planned_capacity) = destination_medium(
        config,
        steps.device(),
        media_type.as_deref(),
        cartridge_nominal,
        capacity,
    )?;
    let expected = ExpectedVolume {
        label: pending.destination.clone(),
        media_type: media_type.unwrap_or_else(|| backend.generation.clone()),
        capacity_bytes: planned_capacity,
        cartridge_serial: pending.cartridge_serial.clone().unwrap_or_default(),
        manufacturer: manufacturer.unwrap_or_default(),
    };
    let only = if pending.with_staged {
        None
    } else {
        Some(pending.stage_set_ids.as_slice())
    };
    steps.write_preflight(&expected, only).map(|_| ())
}

/// From the state the catalog is in to a finished rewrite: erase, init,
/// write with the full confirm, close the record, release staging. Used by a
/// fresh rewrite right after it retired the source and by `--resume` from
/// wherever it stopped; every step first asks the catalog whether it was
/// already done.
fn finish_from(
    conn: &Connection,
    config: &Config,
    steps: &dyn RewriteSteps,
    pending: Pending,
    keep_staging: bool,
    report: &mut RewriteReport,
) -> Result<()> {
    let source = pending.source.clone();
    let destination = pending.destination.clone();
    let note = resume_note(&destination, true, keep_staging);
    // Item 358 Q86: past the retirement every stop carries the resume note
    // and exits 4, a catalog error in the bookkeeping included.
    let stop = |e: TapectlError| stopped(e, true, &note);
    let scope: Vec<i64> = pending.stage_set_ids.clone();
    // The session log's view of the window: from here (the erase, or for a
    // resume the next step of it) to the passing full readback.
    let window_phase = progress::phase("rewrite-window", None);

    // ── erase ──
    let erase_done = !erase_to_come(conn, &pending)?;
    if !erase_done {
        // A resume may find another cartridge in the drive; the erase checks
        // the tape's File 0 label against the source's, and the chip is
        // checked here against the one the rewrite recorded.
        check_same_cartridge(steps, &pending, "erase").map_err(|e| stopped(e, true, &note))?;
        let window = window_sentence(
            Path::new(&config.staging.directory)
                .join(format!("compact-{source}"))
                .as_path(),
            &destination,
        );
        mark_window_open(conn, &pending, &window)?;
        let erased = steps.erase(&source, pending.cartridge_serial.as_deref());
        let erase_report = match erased {
            Ok(r) => r,
            // `true` whatever the erase said: the source is already retired
            // and its cartridge `pending_erase`, so "refused, nothing
            // changed" (exit 2) would be untrue; resume is the remedy.
            Err(e) => return Err(stopped(e, true, &note)),
        };
        window_phase.item("erased");
        for w in &erase_report.warnings {
            eprintln!("{w}");
        }
        // The erase stands; the catalog must say so, or `volume init` will
        // not take the cartridge.
        let now: String = conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![pending.source_id],
                |r| r.get(0),
            )
            .map_err(|e| stop(e.into()))?;
        if now != "erased" {
            return Err(stopped(
                TapectlError::Other(format!(
                    "the cartridge is erased but the catalog still holds volume \"{source}\" as \
                     {now}: {}",
                    erase_report.warnings.join(" ")
                )),
                true,
                &note,
            ));
        }
        set_state(conn, pending.id, State::Erased).map_err(stop)?;
        record_step(
            conn,
            pending.source_id,
            &source,
            "rewrite_erased",
            serde_json::json!({"destination": destination, "window": window}),
        )
        .map_err(stop)?;
    }

    // ── init ──
    let dest = destination_facts(conn, &destination, &scope).map_err(stop)?;
    let dest = match dest {
        Some(d) => d,
        None => {
            check_same_cartridge(steps, &pending, "init").map_err(|e| stopped(e, true, &note))?;
            let init = steps
                .init(&destination)
                .map_err(|e| stopped(e, true, &note))?;
            info!(volume = %destination, id = init.volume_id, "volume rewrite: destination initialised");
            set_state(conn, pending.id, State::Initialized).map_err(stop)?;
            record_step(
                conn,
                pending.source_id,
                &source,
                "rewrite_initialized",
                serde_json::json!({"destination": destination, "volume_id": init.volume_id}),
            )
            .map_err(stop)?;
            destination_facts(conn, &destination, &scope)
                .map_err(stop)?
                .ok_or_else(|| {
                    stopped(
                        TapectlError::Other(format!(
                            "volume \"{destination}\" vanished after its init"
                        )),
                        true,
                        &note,
                    )
                })?
        }
    };
    if let (Some(mounted), Some(serial)) =
        (dest.mounted_cartridge, pending.cartridge_serial.as_ref())
    {
        let serial_of_mount: Option<String> = conn
            .query_row(
                "SELECT serial_number FROM cartridges WHERE id = ?1",
                params![mounted],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| stop(e.into()))?
            .flatten();
        if serial_of_mount.as_deref().is_some_and(|s| s != serial) {
            warn!(
                destination = %destination,
                expected = %serial,
                "volume rewrite: the destination is on another cartridge than the source was"
            );
        }
    }

    // ── write, with the full confirm ──
    if !dest.fully_read_back {
        // #420, item 288: a destination that sealed short is written; what
        // its tape did not take is written elsewhere, by an ordinary
        // `volume write`.
        if !dest.rest_pending.is_empty() {
            return Err(short_at_the_destination(
                conn,
                &destination,
                dest.ended_after,
                &dest.rest_pending,
                keep_staging,
            )?);
        }
        if dest.sealed_not_read_back && dest.resumable_writes == 0 {
            return Err(stopped(
                TapectlError::Other(format!(
                    "volume \"{destination}\" is sealed but was not fully read back, and the \
                     hold lifts only on a passing full readback: `tapectl volume verify \
                     {destination} --full`"
                )),
                true,
                &note,
            ));
        }
        // Review 16 WP-3: a destination whose write sealed and whose confirm
        // then failed is `initialized` with its seal recorded, quarantined
        // or not, and no session to resume. `volume write` refuses it on
        // every run, so it is not called, and the refusal does not name
        // this command as what finishes the rewrite on this cartridge.
        if dest.resumable_writes == 0
            && dest.status == "initialized"
            && (dest.quarantined || dest.seal_recorded)
        {
            let e = destination_cannot_be_written(conn, &destination, &dest, &scope, keep_staging)?;
            let _ = record_step(
                conn,
                pending.source_id,
                &source,
                "rewrite_stopped",
                serde_json::json!({"destination": destination, "error": e.to_string()}),
            );
            return Err(e);
        }
        let writing = if dest.resumable_writes > 0 {
            steps.resume_write(&destination)
        } else if dest.status == "initialized" {
            let only = if pending.with_staged {
                None
            } else {
                Some(scope.as_slice())
            };
            steps.write(&destination, only)
        } else {
            Err(TapectlError::Other(format!(
                "volume \"{destination}\" is {}, not a volume the staged slices can be \
                 written to",
                dest.status
            )))
        };
        if let Err(e) = writing {
            let _ = record_step(
                conn,
                pending.source_id,
                &source,
                "rewrite_stopped",
                serde_json::json!({"destination": destination, "error": e.to_string()}),
            );
            return Err(stopped(e, true, &note));
        }
    }
    let after = destination_facts(conn, &destination, &scope).map_err(stop)?;
    if let Some(after) = after.as_ref().filter(|d| !d.rest_pending.is_empty()) {
        let _ = record_step(
            conn,
            pending.source_id,
            &source,
            "rewrite_short",
            serde_json::json!({
                "destination": destination,
                "ended_after": after.ended_after,
                "unfinished_stage_sets": after.rest_pending,
            }),
        );
        return Err(short_at_the_destination(
            conn,
            &destination,
            after.ended_after,
            &after.rest_pending,
            keep_staging,
        )?);
    }
    if !after.as_ref().is_some_and(|d| d.fully_read_back) {
        return Err(stopped(
            TapectlError::Other(format!(
                "the write to \"{destination}\" returned, but the catalog does not show every \
                 staged set fully read back on it"
            )),
            true,
            &note,
        ));
    }
    set_state(conn, pending.id, State::Written).map_err(stop)?;
    record_step(
        conn,
        pending.source_id,
        &source,
        "rewrite_written",
        serde_json::json!({"destination": destination}),
    )
    .map_err(stop)?;

    // ── close the window, then release ──
    window_phase.done();
    close(conn, pending.id, "completed").map_err(stop)?;
    record_step(
        conn,
        pending.source_id,
        &source,
        "rewrite_window_closed",
        serde_json::json!({
            "destination": destination,
            "note": "the new volume is sealed and fully read back; the staged slices are no longer the only copy",
        }),
    )
    .map_err(stop)?;
    report.release = Some(
        crate::staging::post_seal::follow(
            conn,
            config,
            &destination,
            crate::staging::post_seal::AfterSeal::keeping(keep_staging),
        )
        .release,
    );
    Ok(())
}

fn mark_window_open(conn: &Connection, pending: &Pending, window: &str) -> Result<()> {
    conn.execute(
        "UPDATE pending_rewrites SET window_opened_at = COALESCE(window_opened_at, datetime('now'))
         WHERE id = ?1",
        params![pending.id],
    )?;
    record_step(
        conn,
        pending.source_id,
        &pending.source,
        "rewrite_window_opened",
        serde_json::json!({"destination": pending.destination, "window": window}),
    )
}

/// The chip serial of the cartridge in the drive, required: `cartridge
/// erase` refuses without one, and it must be the cartridge the catalog has
/// the source on. Asked before anything is read.
fn require_chip(steps: &dyn RewriteSteps, plan: &Plan, source: &str) -> Result<String> {
    let Some(have) = steps.chip_serial() else {
        return Err(TapectlError::Other(format!(
            "volume rewrite refused: the chip serial of the cartridge in the drive could not \
             be read (the MAM read through device_sg failed: sg permissions, sg3-utils not \
             installed, or a device_sg that is not this drive's). `cartridge erase` refuses \
             without it, and nothing else proves after the erase that the cartridge erased \
             is \"{source}\"'s. `tapectl volume identify` shows what the chip reports. \
             Nothing was changed."
        )));
    };
    match plan.cartridge_serial.as_deref() {
        Some(want) if want != have => Err(TapectlError::Other(format!(
            "volume rewrite refused: the cartridge in the drive reports chip serial {have}, \
             but the catalog has volume \"{source}\" on cartridge {} (serial {want}). Load \
             that cartridge. Nothing was changed.",
            plan.cartridge_barcode
        ))),
        _ => Ok(have),
    }
}

/// The cartridge in the drive is the one the rewrite recorded — by its chip
/// serial. A recorded serial the chip cannot confirm refuses; so does a
/// different one.
fn check_same_cartridge(steps: &dyn RewriteSteps, pending: &Pending, next: &str) -> Result<()> {
    let Some(want) = pending.cartridge_serial.as_deref() else {
        return Ok(());
    };
    match steps.chip_serial() {
        Some(have) if have == want => Ok(()),
        Some(have) => Err(TapectlError::Other(format!(
            "volume rewrite: the cartridge in the drive reports chip serial {have}, but the \
             rewrite of \"{}\" is on the cartridge with serial {want}. Load that cartridge \
             before the {next}. Nothing was changed.",
            pending.source
        ))),
        None => Err(TapectlError::Other(format!(
            "volume rewrite: the chip serial of the cartridge in the drive could not be read, \
             so it cannot be shown to be the cartridge of the rewrite of \"{}\" (serial \
             {want}). Nothing was changed.",
            pending.source
        ))),
    }
}

#[cfg(test)]
mod tests {
    //! `volume rewrite` over the catalog and a scripted drive.
    //!
    //! The catalog is real (an in-memory database with the whole schema), and
    //! so are the functions the rewrite calls that need no tape: its
    //! preflight, `compact_read` (over an in-memory tape), the staged-slice
    //! check, the hold, the staging release. The four steps that touch the
    //! drive are [`Fake`], which leaves in the catalog what the real step
    //! leaves (the erase through `record_cartridge_erased`, the init and the
    //! write by the same rows) and can be told to fail at any of them. The
    //! real erase, init and write have their own suites, and the lifecycle
    //! suite's `rewrite-in-place` scenario runs the whole command on mhvtl.
    use super::*;
    use crate::store::{MemStore, Store};
    use crate::tape::contact::{ContactSite, Medium, Operation};
    use crate::volume::erase::{EraseOutcome, MediumKind, Recorded};
    use std::cell::{Cell, RefCell};
    use std::io::Cursor;

    const DEVICE: &str = "/nonexistent/tapectl-rewrite-nst";
    const SERIAL: &str = "CHIP-SERIAL-1";

    struct World {
        conn: Connection,
        _tmp: tempfile::TempDir,
        config: Config,
        tenant: i64,
    }

    fn world(min_copies: i32) -> World {
        let conn = crate::db::open_memory().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let mut config = Config::default();
        config.staging.directory = staging.to_string_lossy().into_owned();
        config.defaults.min_copies = min_copies;
        config.backends.lto.push(crate::config::LtoBackendConfig {
            name: "lto6".into(),
            device_tape: DEVICE.into(),
            device_sg: "/nonexistent/tapectl-rewrite-sg".into(),
            generation: "LTO-6".into(),
            capacity_override: None,
            fill_ceiling: 1.0,
            post_warning_bytes: None,
            enospc_buffer: "0".into(),
        });
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant = conn.last_insert_rowid();
        World {
            conn,
            _tmp: tmp,
            config,
            tenant,
        }
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(bytes))
    }

    /// One version of a unit: its snapshot, a `cleaned` stage set (staging
    /// released, as a written copy leaves it) and its slices.
    struct Version {
        snapshot_id: i64,
        stage_set_id: i64,
        slice_ids: Vec<i64>,
        data: Vec<Vec<u8>>,
    }

    fn add_version(
        w: &World,
        unit: &str,
        version: i64,
        snapshot_status: &str,
        data: &[Vec<u8>],
    ) -> Version {
        let c = &w.conn;
        let unit_id: i64 = match c
            .query_row("SELECT id FROM units WHERE name = ?1", params![unit], |r| {
                r.get(0)
            })
            .optional()
            .unwrap()
        {
            Some(id) => id,
            None => {
                c.execute(
                    "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                     VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
                    params![unit, w.tenant],
                )
                .unwrap();
                c.last_insert_rowid()
            }
        };
        c.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, ?2, ?3, '/tmp', 1, 10)",
            params![unit_id, version, snapshot_status],
        )
        .unwrap();
        let snapshot_id = c.last_insert_rowid();
        c.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, cleaned_at)
             VALUES (?1, 'cleaned', 524288, datetime('now'))",
            params![snapshot_id],
        )
        .unwrap();
        let stage_set_id = c.last_insert_rowid();
        let mut slice_ids = Vec::new();
        for (i, bytes) in data.iter().enumerate() {
            c.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                           encrypted_bytes, sha256_plain, sha256_encrypted)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?4)",
                params![stage_set_id, i as i64 + 1, bytes.len() as i64, sha(bytes)],
            )
            .unwrap();
            slice_ids.push(c.last_insert_rowid());
        }
        Version {
            snapshot_id,
            stage_set_id,
            slice_ids,
            data: data.to_vec(),
        }
    }

    fn add_volume(w: &World, label: &str, status: &str) -> i64 {
        w.conn
            .execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto6', 'LTO-6', 100000000, ?2)",
                params![label, status],
            )
            .unwrap();
        w.conn.last_insert_rowid()
    }

    /// A completed write of `v` on `volume_id`, its slices at `positions`.
    fn add_write(w: &World, volume_id: i64, v: &Version, positions: &[u32], verified: bool) {
        w.conn
            .execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, write_verified)
                 VALUES (?1, ?2, ?3, 'completed', ?4)",
                params![v.stage_set_id, v.snapshot_id, volume_id, verified],
            )
            .unwrap();
        let write_id = w.conn.last_insert_rowid();
        for ((slice_id, bytes), pos) in v.slice_ids.iter().zip(&v.data).zip(positions) {
            w.conn
                .execute(
                    "INSERT INTO write_positions (write_id, stage_slice_id, position, status,
                                                  sha256_on_volume)
                     VALUES (?1, ?2, ?3, 'written', ?4)",
                    params![write_id, slice_id, pos.to_string(), sha(bytes)],
                )
                .unwrap();
        }
    }

    /// Cartridge `barcode` (chip serial [`SERIAL`]) holding `volume_id`.
    fn add_cartridge(w: &World, barcode: &str, volume_id: i64) -> i64 {
        w.conn
            .execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status,
                                         serial_number)
                 VALUES (?1, 'LTO-6', 2500000000000, 'in_use', ?2)",
                params![barcode, SERIAL],
            )
            .unwrap();
        let cartridge_id = w.conn.last_insert_rowid();
        w.conn
            .execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![cartridge_id, volume_id],
            )
            .unwrap();
        cartridge_id
    }

    /// The standard rewrite: SRC (sealed, on cartridge CART-1) holds
    /// `keepsake` v1 and `docs` v1 (live), and `old` v1 (reclaimable).
    /// Positions: 4 keepsake/1, 5 keepsake/2, 6 docs/1, 7 old/1.
    struct Scene {
        w: World,
        src: i64,
        cart: i64,
        keepsake: Version,
        docs: Version,
        old: Version,
    }

    fn data(tag: &str, n: usize) -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| {
                format!("{tag} slice {i} ciphertext stand-in, repeated. ")
                    .repeat(20)
                    .into_bytes()
            })
            .collect()
    }

    fn scene(min_copies: i32) -> Scene {
        let w = world(min_copies);
        let keepsake = add_version(&w, "keepsake", 1, "current", &data("keepsake", 2));
        let docs = add_version(&w, "docs", 1, "current", &data("docs", 1));
        let old = add_version(&w, "old", 1, "reclaimable", &data("old", 1));
        let src = add_volume(&w, "SRC", "sealed");
        add_write(&w, src, &keepsake, &[4, 5], true);
        add_write(&w, src, &docs, &[6], true);
        add_write(&w, src, &old, &[7], true);
        let cart = add_cartridge(&w, "CART-1", src);
        Scene {
            w,
            src,
            cart,
            keepsake,
            docs,
            old,
        }
    }

    /// A second sealed, fully read back volume `OTHER` with a copy of `v`.
    fn copy_elsewhere(s: &Scene, v: &Version, positions: &[u32], verified: bool, label: &str) {
        let other = add_volume(&s.w, label, "sealed");
        add_write(&s.w, other, v, positions, verified);
    }

    /// What is on the source tape, by position.
    fn tape_files(s: &Scene) -> Vec<(u32, Vec<u8>)> {
        let mut files = Vec::new();
        for (v, positions) in [
            (&s.keepsake, vec![4u32, 5]),
            (&s.docs, vec![6]),
            (&s.old, vec![7]),
        ] {
            for (bytes, p) in v.data.iter().zip(positions) {
                files.push((p, bytes.clone()));
            }
        }
        files
    }

    /// Another command's change to the catalog, run on the rewrite's own
    /// connection at a step of the fake drive.
    type CatalogChange<'a> = Box<dyn FnOnce(&Connection) + 'a>;

    /// The scripted drive.
    struct Fake<'a> {
        w: &'a World,
        files: Vec<(u32, Vec<u8>)>,
        source_id: i64,
        cartridge_id: i64,
        log: RefCell<Vec<String>>,
        fail_erase: Cell<bool>,
        fail_init: Cell<bool>,
        fail_write: Cell<bool>,
        /// The fake write is a quick confirm: `write_verified = 0`.
        quick_write: Cell<bool>,
        /// #420: the fake write seals short, cutting every set from this
        /// index of those it writes on (`cut` rows, `ended_after` 41).
        cut_from: Cell<Option<usize>>,
        corrupt_a_staged_slice: Cell<bool>,
        serial: RefCell<Option<String>>,
        /// What the stage sets passed to the write were.
        written_scope: RefCell<Option<Vec<i64>>>,
        /// The catalog-only asks, in order (`host ...`, `write_preflight ...`).
        asked: RefCell<Vec<String>>,
        /// The quiet-host question is answered "no" (or declined with no
        /// terminal and no `--yes`).
        fail_host: Cell<bool>,
        fail_write_preflight: Cell<bool>,
        /// What the fake rehearsal reports on success.
        capacity: Cell<Option<write::CapacityNumbers>>,
        /// A capacity refusal the fake rehearsal reports (its real text).
        capacity_refusal: Cell<Option<write::CapacityNumbers>>,
        /// Another command's change to the catalog while the slices are read
        /// (A-2, #613): the hours-long read is when an operator retires a
        /// copy elsewhere in another terminal.
        during_read: RefCell<Option<CatalogChange<'a>>>,
        /// A catalog fault that strikes right after the erase returns (item
        /// 358 Q86): the window where the cartridge is erased and only the
        /// staged slices remain.
        after_erase: RefCell<Option<CatalogChange<'a>>>,
        /// A-1: the staged slices' paths, and what was synced when the erase ran.
        durable: RefCell<(Vec<PathBuf>, Vec<crate::staging::durability::Event>)>,
        /// The drive's no-medium probe answers "empty" (review round 2 W1).
        empty_drive: Cell<bool>,
    }

    impl<'a> Fake<'a> {
        fn new(s: &'a Scene) -> Fake<'a> {
            Fake {
                w: &s.w,
                files: tape_files(s),
                source_id: s.src,
                cartridge_id: s.cart,
                log: RefCell::new(Vec::new()),
                fail_erase: Cell::new(false),
                fail_init: Cell::new(false),
                fail_write: Cell::new(false),
                quick_write: Cell::new(false),
                cut_from: Cell::new(None),
                corrupt_a_staged_slice: Cell::new(false),
                serial: RefCell::new(Some(SERIAL.to_string())),
                written_scope: RefCell::new(None),
                asked: RefCell::new(Vec::new()),
                fail_host: Cell::new(false),
                fail_write_preflight: Cell::new(false),
                capacity: Cell::new(None),
                capacity_refusal: Cell::new(None),
                during_read: RefCell::new(None),
                after_erase: RefCell::new(None),
                durable: RefCell::default(),
                empty_drive: Cell::new(false),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
    }

    fn erase_report(serial: &str) -> EraseReport {
        EraseReport {
            device: DEVICE.into(),
            mode: "short",
            chip_serial: Some(serial.into()),
            medium: MediumKind::Tapectl,
            file0: None,
            sealed: None,
            detail: None,
            catalog_volumes: Vec::new(),
            catalog_cartridge: None,
            notes: Vec::new(),
            confirm_label: None,
            outcome: EraseOutcome::Erased,
            medium_after: Some(MediumKind::Empty),
            chip_serial_after: Some(serial.into()),
            recorded: Some(Recorded::default()),
            warnings: Vec::new(),
        }
    }

    impl RewriteSteps for Fake<'_> {
        fn device(&self) -> &str {
            DEVICE
        }

        fn host_preflight(&self, what: &str) -> Result<()> {
            self.asked.borrow_mut().push(format!("host {what}"));
            if self.fail_host.get() {
                return Err(TapectlError::Other(format!(
                    "{what} on a host that is not quiet refused"
                )));
            }
            Ok(())
        }

        fn write_preflight(
            &self,
            expected: &ExpectedVolume,
            only: Option<&[i64]>,
        ) -> Result<Option<write::CapacityNumbers>> {
            self.asked.borrow_mut().push(format!(
                "write_preflight {} {} {} {}",
                expected.label,
                if only.is_some() { "scoped" } else { "all" },
                expected.media_type,
                expected.capacity_bytes
            ));
            if self.fail_write_preflight.get() {
                return Err(TapectlError::Other(
                    "refusing to write: these staged sets are not whole on disk".into(),
                ));
            }
            if let Some(n) = self.capacity_refusal.get() {
                return Err(TapectlError::Other(n.refusal(
                    &expected.label,
                    expected.capacity_bytes,
                    1.0,
                )));
            }
            Ok(self.capacity.get())
        }

        fn read(&self, source: &str) -> Result<CompactReadReport> {
            self.log.borrow_mut().push("read".into());
            let last = self.files.iter().map(|(p, _)| *p).max().unwrap();
            let mut store = MemStore::new(4096);
            for p in 0..=last {
                let bytes = self
                    .files
                    .iter()
                    .find(|(q, _)| *q == p)
                    .map(|(_, b)| b.clone())
                    .unwrap_or_else(|| {
                        if p == 0 {
                            // File 0 states the format this tapectl reads and
                            // nothing about the volume (as write.rs's recovery
                            // read fixtures do): no identity to corroborate.
                            b"[volume]\nmagic = \"tapectl-volume-v3\"\nlayout_version = 3\nrequires = []\n"
                                .to_vec()
                        } else {
                            vec![0u8]
                        }
                    });
                store
                    .execute(&mut Cursor::new(bytes.clone()), bytes.len() as u64, false)
                    .unwrap();
            }
            let report = recovery::compact_read(
                &self.w.conn,
                &self.w.config,
                source,
                &mut store,
                ContactSite::new(
                    &self.w.config,
                    Operation::VolumeRewrite,
                    DEVICE,
                    Medium::NoBackend,
                ),
            )?;
            if let Some(change) = self.during_read.borrow_mut().take() {
                change(&self.w.conn);
            }
            (self.durable.borrow_mut().0).extend(report.staged.iter().map(|s| s.path.clone()));
            if self.corrupt_a_staged_slice.get() {
                let victim = &report.staged[0].path;
                let mut bytes = std::fs::read(victim).unwrap();
                bytes[0] ^= 0xff;
                std::fs::write(victim, bytes).unwrap();
            }
            Ok(report)
        }

        fn erase(
            &self,
            confirm_label: &str,
            _cartridge_serial: Option<&str>,
        ) -> Result<EraseReport> {
            self.log.borrow_mut().push(format!("erase {confirm_label}"));
            self.durable.borrow_mut().1 = crate::staging::durability::take();
            // The real erase refuses a volume the catalog has not given up.
            if !coverage::is_given_up(&self.w.conn, self.source_id)? {
                return Err(TapectlError::Other(
                    "cartridge erase refused: the catalog has not given the volume up".into(),
                ));
            }
            if self.fail_erase.get() {
                return Err(TapectlError::EraseIncomplete(
                    "the erase failed part-way".into(),
                ));
            }
            let tx = self.w.conn.unchecked_transaction().unwrap();
            let source_status: String = tx.query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![self.source_id],
                |r| r.get(0),
            )?;
            crate::destructive::record_cartridge_erased(
                &tx,
                crate::destructive::ErasedBy::TheErase,
                (self.cartridge_id, "CART-1", "pending_erase"),
                &[(self.source_id, source_status.as_str())],
                "available",
                None,
            )?;
            tx.commit().unwrap();
            if let Some(change) = self.after_erase.borrow_mut().take() {
                change(&self.w.conn);
            }
            Ok(erase_report(SERIAL))
        }

        fn init(&self, label: &str) -> Result<Initialized> {
            self.log.borrow_mut().push(format!("init {label}"));
            if self.fail_init.get() {
                return Err(TapectlError::Other("volume init refused".into()));
            }
            let id = add_volume(self.w, label, "initialized");
            self.w
                .conn
                .execute(
                    "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                    params![self.cartridge_id, id],
                )
                .unwrap();
            self.w
                .conn
                .execute(
                    "UPDATE cartridges SET status = 'in_use' WHERE id = ?1",
                    params![self.cartridge_id],
                )
                .unwrap();
            Ok(Initialized {
                volume_id: id,
                medium: crate::tape::media_detect::MediumDecision {
                    generation: crate::media::Generation::Lto6,
                    generation_source: crate::tape::media_detect::MediaSource::Declared,
                    density_code: None,
                    capacity_bytes: 100_000_000,
                    capacity_source: crate::media::CapacitySource::GenerationTable,
                },
            })
        }

        fn write(&self, label: &str, only: Option<&[i64]>) -> Result<()> {
            self.log.borrow_mut().push(format!("write {label}"));
            *self.written_scope.borrow_mut() = only.map(<[i64]>::to_vec);
            if self.fail_write.get() {
                return Err(TapectlError::WriteInterrupted(
                    "the write stopped (cartridge full)".into(),
                ));
            }
            let (vol_id, _): (i64, String) = self
                .w
                .conn
                .query_row(
                    "SELECT id, status FROM volumes WHERE label = ?1",
                    params![label],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let sets: Vec<i64> = match only {
                Some(o) => o.to_vec(),
                None => self
                    .w
                    .conn
                    .prepare("SELECT id FROM stage_sets WHERE status = 'staged'")
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<std::result::Result<_, _>>()
                    .unwrap(),
            };
            for (i, ss) in sets.into_iter().enumerate() {
                let snap: i64 = self
                    .w
                    .conn
                    .query_row(
                        "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
                        params![ss],
                        |r| r.get(0),
                    )
                    .unwrap();
                // A set the destination's tape ended before was planned and
                // not written: no row (ADR-0012 item 288).
                if self.cut_from.get().is_some_and(|from| i >= from) {
                    continue;
                }
                self.w
                    .conn
                    .execute(
                        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, write_verified)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            ss,
                            snap,
                            vol_id,
                            "completed",
                            !self.quick_write.get()
                        ],
                    )
                    .unwrap();
            }
            self.w
                .conn
                .execute(
                    "UPDATE volumes SET status = 'sealed', ended_after = ?2 WHERE id = ?1",
                    params![vol_id, self.cut_from.get().map(|_| 41)],
                )
                .unwrap();
            Ok(())
        }

        fn resume_write(&self, label: &str) -> Result<()> {
            self.log.borrow_mut().push(format!("resume_write {label}"));
            self.write(label, None)
        }

        fn chip_serial(&self) -> Option<String> {
            self.serial.borrow().clone()
        }

        /// The production refusal, with the probe's answer scripted.
        fn ensure_medium_loaded(&self) -> Result<()> {
            crate::tape::media_detect::ensure_medium_loaded_with(DEVICE, |_| self.empty_drive.get())
        }
    }

    fn opts<'a>(source: &'a str, destination: &'a str) -> RewriteOptions<'a> {
        RewriteOptions {
            source,
            destination,
            device: DEVICE,
            only_copy_on_staging: None,
            assume_yes: false,
            with_staged: false,
            keep_staging: false,
        }
    }

    fn scalar<T: rusqlite::types::FromSql>(c: &Connection, sql: &str) -> T {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn volume_status(c: &Connection, label: &str) -> String {
        c.query_row(
            "SELECT status FROM volumes WHERE label = ?1",
            params![label],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn set_status(c: &Connection, id: i64) -> String {
        c.query_row(
            "SELECT status FROM stage_sets WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn events_of(c: &Connection, action: &str) -> i64 {
        c.query_row(
            "SELECT COUNT(*) FROM events WHERE action = ?1",
            params![action],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn staged_files(config: &Config) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, out);
                    } else {
                        out.push(p);
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(Path::new(&config.staging.directory), &mut out);
        out.sort();
        out
    }

    // ── the hold ────────────────────────────────────────────────────────────

    /// Stage set `v` as a rewrite leaves it after the erase: `staged`, its
    /// slice files on the staging disk, the source volume erased and a
    /// pending rewrite onto `dest` naming it.
    fn held_after_erase(s: &Scene, v: &Version, dest: &str) -> Vec<PathBuf> {
        let dir = Path::new(&s.w.config.staging.directory).join("compact-SRC");
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for (slice_id, bytes) in v.slice_ids.iter().zip(&v.data) {
            let path = dir.join(format!("slice_{slice_id}.dat"));
            std::fs::write(&path, bytes).unwrap();
            s.w.conn
                .execute(
                    "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
                    params![path.to_string_lossy(), slice_id],
                )
                .unwrap();
            paths.push(path);
        }
        s.w.conn
            .execute(
                "UPDATE stage_sets SET status = 'staged' WHERE id = ?1",
                params![v.stage_set_id],
            )
            .unwrap();
        s.w.conn
            .execute(
                "UPDATE volumes SET status = 'erased' WHERE id = ?1",
                params![s.src],
            )
            .unwrap();
        let id = insert_pending(
            &s.w.conn,
            s.src,
            dest,
            Some(SERIAL),
            Consent::TypedFlag,
            false,
            &[v.stage_set_id],
        )
        .unwrap();
        set_state(&s.w.conn, id, State::Erased).unwrap();
        paths
    }

    #[test]
    fn a_set_is_held_while_its_rewrite_is_open_and_no_fully_read_back_copy_exists() {
        let s = scene(1);
        held_after_erase(&s, &s.keepsake, "NEW");
        let held = holds(&s.w.conn).unwrap();
        let hold = held.get(&s.keepsake.stage_set_id).expect("the set is held");
        assert_eq!(hold.source, "SRC");
        assert_eq!(hold.destination, "NEW");
        assert_eq!(hold.resume_command(), "tapectl volume rewrite --resume NEW");
        assert_eq!(held.len(), 1, "only the rewrite's own set: {held:?}");
        assert!(hold_on(&s.w.conn, s.docs.stage_set_id).unwrap().is_none());

        // NEW sealed after a QUICK confirm is a copy, but not a fully read
        // back one: the hold stays (item 106 releases after the full readback).
        let new = add_volume(&s.w, "NEW", "sealed");
        add_write(&s.w, new, &s.keepsake, &[4, 5], false);
        assert!(holds(&s.w.conn)
            .unwrap()
            .contains_key(&s.keepsake.stage_set_id));

        // A fully read back write on a volume that is not eligible (quarantined)
        // does not lift it either.
        s.w.conn
            .execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
                params![new],
            )
            .unwrap();
        s.w.conn
            .execute(
                "UPDATE writes SET write_verified = 1 WHERE volume_id = ?1",
                params![new],
            )
            .unwrap();
        assert!(holds(&s.w.conn)
            .unwrap()
            .contains_key(&s.keepsake.stage_set_id));

        // The full readback of an eligible volume lifts it, whichever command
        // ran the readback.
        s.w.conn
            .execute(
                "UPDATE volumes SET observed_condition = 'ok' WHERE id = ?1",
                params![new],
            )
            .unwrap();
        assert!(holds(&s.w.conn).unwrap().is_empty());
    }

    #[test]
    fn a_closed_rewrite_holds_nothing() {
        let s = scene(1);
        held_after_erase(&s, &s.keepsake, "NEW");
        assert_eq!(holds(&s.w.conn).unwrap().len(), 1);
        close(&s.w.conn, 1, "abandoned").unwrap();
        assert!(holds(&s.w.conn).unwrap().is_empty());
    }

    #[test]
    fn every_release_path_refuses_a_held_set_force_included() {
        use crate::staging::clean::{clean_staging, CleanScope};
        let s = scene(1);
        let files = held_after_erase(&s, &s.keepsake, "NEW");
        // A second staged set, written nowhere and not part of the rewrite:
        // the positive control that `--force` still releases what it may.
        let other = add_version(&s.w, "scratch", 1, "current", &data("scratch", 1));
        let other_path = Path::new(&s.w.config.staging.directory).join("scratch.age");
        std::fs::write(&other_path, &other.data[0]).unwrap();
        s.w.conn
            .execute(
                "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
                params![other_path.to_string_lossy(), other.slice_ids[0]],
            )
            .unwrap();
        s.w.conn
            .execute(
                "UPDATE stage_sets SET status = 'staged' WHERE id = ?1",
                params![other.stage_set_id],
            )
            .unwrap();
        let unit_id: i64 = scalar(&s.w.conn, "SELECT id FROM units WHERE name = 'keepsake'");

        // `stage clean --force` (Whole), and `--unit`/`--unit --version`.
        for (scope, label) in [
            (CleanScope::Units(&[unit_id]), "Units"),
            (
                CleanScope::UnitVersion {
                    unit_id,
                    version: 1,
                },
                "UnitVersion",
            ),
        ] {
            let report = clean_staging(&s.w.conn, &s.w.config, true, scope).unwrap();
            assert_eq!(report.sets_cleaned, 0, "{label}: nothing released");
            assert_eq!(report.held_by_pending_rewrite.len(), 1, "{label}");
            assert_eq!(report.held_by_pending_rewrite[0].0, s.keepsake.stage_set_id);
            assert!(files.iter().all(|f| f.exists()), "{label}: the slices stay");
            assert_eq!(set_status(&s.w.conn, s.keepsake.stage_set_id), "staged");
        }
        let report = clean_staging(&s.w.conn, &s.w.config, true, CleanScope::Whole).unwrap();
        assert_eq!(
            report.held_by_pending_rewrite.len(),
            1,
            "force does not reach the hold: {report:?}"
        );
        assert_eq!(
            report.sets_cleaned, 1,
            "the unheld set was released (positive control)"
        );
        assert!(!other_path.exists());
        assert!(files.iter().all(|f| f.exists()));
        // Without `--force`.
        let report = clean_staging(&s.w.conn, &s.w.config, false, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 0);
        assert!(files.iter().all(|f| f.exists()));
    }

    /// `release_if_covered` — the release `volume write`, `volume resume`
    /// and `collection run` share. Two shapes: the only copy is the staging
    /// disk (policy refuses it on its own), and a copy elsewhere satisfies
    /// `min_copies` while only a quick confirm stands behind it (policy
    /// passes; the hold refuses).
    #[test]
    fn release_if_covered_refuses_a_held_set() {
        use crate::staging::release::release_if_covered;
        let s = scene(1);
        let files = held_after_erase(&s, &s.keepsake, "NEW");
        let unit_id: i64 = scalar(&s.w.conn, "SELECT id FROM units WHERE name = 'keepsake'");

        // The only copy is the staging disk: zero copies against a floor of 1.
        let out = release_if_covered(&s.w.conn, &s.w.config, &[unit_id]).unwrap();
        assert!(out.cleaned.is_none(), "policy retains it");
        assert!(files.iter().all(|f| f.exists()));

        // A copy elsewhere, quick-confirmed: min_copies is met, the hold is not.
        copy_elsewhere(&s, &s.keepsake, &[1, 2], false, "OTHER");
        let out = release_if_covered(&s.w.conn, &s.w.config, &[unit_id]).unwrap();
        let cleaned = out.cleaned.expect("policy passed, so clean_staging ran");
        assert_eq!(
            cleaned.sets_cleaned, 0,
            "the hold refuses what policy allowed"
        );
        assert_eq!(cleaned.held_by_pending_rewrite.len(), 1);
        assert!(files.iter().all(|f| f.exists()));
        assert_eq!(set_status(&s.w.conn, s.keepsake.stage_set_id), "staged");

        // Once that copy has been fully read back, the hold is lifted and the
        // same call releases the set.
        s.w.conn
            .execute("UPDATE writes SET write_verified = 1", [])
            .unwrap();
        let out = release_if_covered(&s.w.conn, &s.w.config, &[unit_id]).unwrap();
        assert_eq!(out.cleaned.unwrap().sets_cleaned, 1);
        assert!(files.iter().all(|f| !f.exists()));
    }

    /// The advisor's trap, as a test: an ordinary two-cartridge compaction
    /// also leaves a staged set whose source is retired. With no rewrite
    /// record it is not held, and `--force` releases it as it always did.
    #[test]
    fn a_compaction_set_with_no_rewrite_record_is_not_held() {
        use crate::staging::clean::{clean_staging, CleanScope};
        let s = scene(1);
        let files = held_after_erase(&s, &s.keepsake, "NEW");
        s.w.conn
            .execute("DELETE FROM pending_rewrite_sets", [])
            .unwrap();
        s.w.conn
            .execute("DELETE FROM pending_rewrites", [])
            .unwrap();
        assert!(holds(&s.w.conn).unwrap().is_empty());
        let report = clean_staging(&s.w.conn, &s.w.config, true, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1);
        assert!(report.held_by_pending_rewrite.is_empty());
        assert!(files.iter().all(|f| !f.exists()));
    }

    #[test]
    fn snapshot_delete_still_refuses_a_held_sets_snapshot() {
        let s = scene(1);
        held_after_erase(&s, &s.keepsake, "NEW");
        let err = crate::cli::snapshot::snapshot_delete(&s.w.conn, "keepsake", 1, true, false)
            .expect_err("a snapshot with a completed write cannot be deleted");
        assert!(err.to_string().contains("completed write"), "{err}");
        assert_eq!(set_status(&s.w.conn, s.keepsake.stage_set_id), "staged");
    }

    // ── the staged slices, re-read from the disk ────────────────────────────

    #[test]
    fn verify_staged_names_a_slice_that_changed_on_the_disk() {
        let s = scene(1);
        let files = held_after_erase(&s, &s.keepsake, "NEW");
        let staged = |i: usize| StagedSlice {
            slice_id: s.keepsake.slice_ids[i],
            stage_set_id: s.keepsake.stage_set_id,
            path: files[i].clone(),
            prior: None,
            prior_released_at: None,
        };
        let both = [staged(0), staged(1)];
        verify_staged(&s.w.conn, &both).expect("positive control: untouched files verify");

        let mut bytes = std::fs::read(&files[1]).unwrap();
        bytes[3] ^= 0x01;
        std::fs::write(&files[1], &bytes).unwrap();
        let msg = verify_staged(&s.w.conn, &both).unwrap_err().to_string();
        assert!(msg.contains("keepsake") && msg.contains("slice 2"), "{msg}");
        assert!(msg.contains("sha256"), "{msg}");

        bytes.pop();
        std::fs::write(&files[1], &bytes).unwrap();
        let msg = verify_staged(&s.w.conn, &both).unwrap_err().to_string();
        assert!(
            msg.contains("bytes"),
            "a short file is named by its size: {msg}"
        );

        std::fs::remove_file(&files[0]).unwrap();
        let msg = verify_staged(&s.w.conn, &both).unwrap_err().to_string();
        assert!(msg.contains("cannot be opened"), "{msg}");
    }

    // ── the preflight ───────────────────────────────────────────────────────

    /// Every refusal here is before the drive is touched and leaves the
    /// catalog, the tape and staging as they were.
    #[test]
    fn preflight_refuses_what_the_catalog_already_knows_cannot_work() {
        let unchanged = |s: &Scene| {
            assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
            assert_eq!(
                scalar::<i64>(&s.w.conn, "SELECT COUNT(*) FROM pending_rewrites"),
                0
            );
            assert!(staged_files(&s.w.config).is_empty());
        };
        let refuse = |s: &Scene, source: &str, dest: &str| {
            let mut o = opts(source, dest);
            o.only_copy_on_staging = Some(source);
            let fake = Fake::new(s);
            let err = rewrite(&s.w.conn, &s.w.config, &fake, &o)
                .expect_err("must refuse")
                .to_string();
            assert!(
                fake.calls().is_empty(),
                "no drive step ran: {:?}",
                fake.calls()
            );
            err
        };

        let s = scene(1);
        assert!(refuse(&s, "SRC", "SRC").contains("is the volume being rewritten"));
        assert!(refuse(&s, "NOPE", "NEW").contains("NOPE"));
        add_volume(&s.w, "TAKEN", "initialized");
        assert!(refuse(&s, "SRC", "TAKEN").contains("already exists"));
        unchanged(&s);

        // Not sealed.
        s.w.conn
            .execute(
                "UPDATE volumes SET status = 'retired' WHERE label = 'SRC'",
                [],
            )
            .unwrap();
        assert!(refuse(&s, "SRC", "NEW").contains("not a sealed volume"));
        s.w.conn
            .execute(
                "UPDATE volumes SET status = 'sealed' WHERE label = 'SRC'",
                [],
            )
            .unwrap();
        // Quarantined.
        s.w.conn
            .execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = 'SRC'",
                [],
            )
            .unwrap();
        assert!(refuse(&s, "SRC", "NEW").contains("quarantined"));
        s.w.conn
            .execute(
                "UPDATE volumes SET observed_condition = 'ok' WHERE label = 'SRC'",
                [],
            )
            .unwrap();
        unchanged(&s);

        // Another live volume on the cartridge.
        let mate = add_volume(&s.w, "MATE", "sealed");
        s.w.conn
            .execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![s.cart, mate],
            )
            .unwrap();
        let msg = refuse(&s, "SRC", "NEW");
        assert!(
            msg.contains("also carries") && msg.contains("MATE"),
            "{msg}"
        );
        s.w.conn
            .execute(
                "UPDATE volumes SET status = 'erased' WHERE label = 'MATE'",
                [],
            )
            .unwrap();
        unchanged(&s);

        // No cartridge recorded.
        s.w.conn
            .execute(
                "DELETE FROM cartridge_volumes WHERE volume_id = ?1",
                params![s.src],
            )
            .unwrap();
        assert!(refuse(&s, "SRC", "NEW").contains("does not record which cartridge"));
        s.w.conn
            .execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
                params![s.cart, s.src],
            )
            .unwrap();

        // The drive cannot write this generation: an LTO-5 drive, LTO-6 media.
        let mut lto5 = scene(1);
        lto5.w.config.backends.lto[0].generation = "LTO-4".into();
        let msg = refuse(&lto5, "SRC", "NEW");
        assert!(msg.to_lowercase().contains("cannot write"), "{msg}");
        unchanged(&lto5);

        // The live data does not fit one tape at the fill ceiling.
        let mut tiny = scene(1);
        tiny.w.config.backends.lto[0].fill_ceiling = 0.00001;
        assert!(refuse(&tiny, "SRC", "NEW").contains("does not fit one tape"));
        // #420: and a drive that declares its room past the early warning
        // changes nothing. The live data fits 100% of the nominal capacity a
        // write may plan to with `post_warning_bytes` (ADR-0012 item 113),
        // but a rewrite may hold the only copy, and a cut there leaves none:
        // it plans to the fill ceiling.
        let mut bound = scene(1);
        bound.w.config.backends.lto[0].fill_ceiling = 0.00001;
        bound.w.config.backends.lto[0].post_warning_bytes = Some("99008M".into());
        let capacity = bound.w.config.backends.lto[0].fill_budget_bytes(2_500_000_000_000);
        assert!(
            bound.w.config.backends.lto[0]
                .plan_bound_bytes(2_500_000_000_000)
                .unwrap()
                .is_some_and(|b| b > capacity),
            "positive control: a write would plan past the fill budget here"
        );
        assert!(refuse(&bound, "SRC", "NEW").contains("does not fit one tape"));
        unchanged(&bound);

        // Nothing live: every version is reclaimable.
        let none = scene(1);
        none.w
            .conn
            .execute("UPDATE snapshots SET status = 'reclaimable'", [])
            .unwrap();
        assert!(refuse(&none, "SRC", "NEW").contains("no live slices"));
    }

    /// The sentence that says where a rewrite's data went names a volume
    /// holding it as a fully read back `range` too (T5.3).
    #[test]
    fn the_volumes_named_as_holding_the_data_include_a_fully_read_back_range() {
        let s = scene(1);
        let other = add_volume(&s.w, "OTHER", "sealed");
        add_write(&s.w, other, &s.keepsake, &[4, 5], true);
        s.w.conn
            .execute(
                "UPDATE writes SET status = 'range' WHERE volume_id = ?1",
                params![other],
            )
            .unwrap();
        // The source is retired, as it is when this sentence is said.
        s.w.conn
            .execute(
                "UPDATE volumes SET status = 'retired' WHERE label = 'SRC'",
                [],
            )
            .unwrap();
        assert_eq!(
            fully_read_back_holders(&s.w.conn, &[s.keepsake.stage_set_id]).unwrap(),
            ["OTHER"]
        );
    }

    /// T5.3 (ADR-0012 item 288 over item 133): a source volume that holds a
    /// range is planned, not refused. Its slices are the range's, the
    /// typed consent names the version and the slices the volume alone
    /// holds, and the bytes freed count the volume's own slices of a
    /// reclaimable range (the end-to-end carry is `range_carry_proofs`).
    #[test]
    fn a_source_holding_a_range_is_planned_with_its_slices_named_in_the_consent() {
        let s = scene(1);
        let span = add_version(&s.w, "span", 1, "staged", &data("span", 3));
        // The tape ended in it: slices 1-2 at files 8 and 9 are the range,
        // and slice 3, planned past the end, is pending (item 121).
        s.w.conn
            .execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'range')",
                params![span.stage_set_id, span.snapshot_id, s.src],
            )
            .unwrap();
        let write_id = s.w.conn.last_insert_rowid();
        for (i, (slice_id, bytes)) in span.slice_ids.iter().zip(&span.data).enumerate() {
            let written = i < 2;
            s.w.conn
                .execute(
                    "INSERT INTO write_positions (write_id, stage_slice_id, position, status,
                                                  sha256_on_volume)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        write_id,
                        slice_id,
                        (8 + i).to_string(),
                        if written { "written" } else { "pending" },
                        written.then(|| sha(bytes)),
                    ],
                )
                .unwrap();
        }

        let p = plan(&s.w.conn, &s.w.config, &opts("SRC", "NEW")).expect("a range plans");
        let carried: Vec<i64> = p.slices.iter().map(|x| x.slice_id).collect();
        assert!(
            span.slice_ids[..2].iter().all(|id| carried.contains(id)),
            "the range's two slices are live slices: {carried:?}"
        );
        assert!(
            !carried.contains(&span.slice_ids[2]),
            "the pending one is not"
        );
        assert!(p.needs_typed_consent());
        assert!(
            p.sole_versions()
                .iter()
                .any(|(u, v, n, _)| u == "span" && *v == 1 && *n == 2),
            "{:?}",
            p.sole_versions()
        );
        // The bytes a rewrite frees count a reclaimable range's own slices.
        s.w.conn
            .execute(
                "UPDATE snapshots SET status = 'reclaimable' WHERE id = ?1",
                params![span.snapshot_id],
            )
            .unwrap();
        let p = plan(&s.w.conn, &s.w.config, &opts("SRC", "NEW")).unwrap();
        let held: i64 = span.data[..2].iter().map(|d| d.len() as i64).sum();
        let old: i64 = s.old.data.iter().map(|d| d.len() as i64).sum();
        assert_eq!(p.reclaimable_bytes, old + held);
    }

    #[test]
    fn preflight_refuses_a_staging_disk_without_room_before_a_block_is_read() {
        let s = scene(1);
        let _free = crate::staging::FreeSpaceOverride::set(10);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let fake = Fake::new(&s);
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("staging directory") && msg.contains("free"),
            "{msg}"
        );
        assert!(fake.calls().is_empty());
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
    }

    #[test]
    fn an_unfinished_rewrite_of_the_volume_is_resumed_not_restarted() {
        let s = scene(1);
        held_after_erase(&s, &s.keepsake, "NEW");
        s.w.conn
            .execute(
                "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
                params![s.src],
            )
            .unwrap();
        s.w.conn
            .execute("UPDATE pending_rewrites SET state = 'retired'", [])
            .unwrap();
        let mut o = opts("SRC", "ANOTHER");
        o.only_copy_on_staging = Some("SRC");
        let fake = Fake::new(&s);
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("already under way") && msg.contains("--resume NEW"),
            "{msg}"
        );
        assert!(fake.calls().is_empty());
    }

    // ── the command: consent ────────────────────────────────────────────────

    /// Every live slice has a copy on another eligible volume, and with
    /// `min_copies` 2 the retirement leaves each version at one copy: the
    /// usual ADR-0008 Tier-2 gate. No terminal and no `--yes` refuses before
    /// anything is read; `--yes` confirms in advance.
    #[test]
    fn copies_elsewhere_below_policy_is_the_usual_tier_two_gate() {
        let s = scene(2);
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        copy_elsewhere(&s, &s.docs, &[3], true, "OTHER-B");

        // No terminal, no --yes: refuses, naming the version it would leave short.
        let fake = Fake::new(&s);
        let o = opts("SRC", "NEW");
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("refused: non-interactive session")
                && msg.contains("--yes")
                && msg.contains("below its policy of 2"),
            "{msg}"
        );
        assert!(
            fake.calls().is_empty(),
            "refused before the read: {:?}",
            fake.calls()
        );
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        assert_eq!(
            scalar::<i64>(&s.w.conn, "SELECT COUNT(*) FROM pending_rewrites"),
            0
        );

        // --yes (or --force, which the CLI folds into the same flag).
        let mut o = opts("SRC", "NEW");
        o.assume_yes = true;
        let report = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert_eq!(report.consent, Consent::CopiesElsewhere);
        assert_eq!(fake.calls(), ["read", "erase SRC", "init NEW", "write NEW"]);
        assert_eq!(volume_status(&s.w.conn, "SRC"), "erased");
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
        let (consent, outcome): (String, String) =
            s.w.conn
                .query_row("SELECT consent, outcome FROM pending_rewrites", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
        assert_eq!(
            (consent.as_str(), outcome.as_str()),
            ("copies_elsewhere", "completed")
        );
        // The new volume carries the live versions and not the reclaimable one.
        let scope = fake.written_scope.borrow().clone().unwrap();
        assert_eq!(
            scope,
            vec![s.keepsake.stage_set_id, s.docs.stage_set_id],
            "only the rewrite's own sets, never `old` (reclaimable)"
        );
        assert_eq!(report.reclaimed_bytes, s.old.data[0].len() as i64);
        // OTHER-x + NEW = 2 copies: policy met, so staging is released.
        assert!(
            staged_files(&s.w.config).is_empty(),
            "{:?}",
            staged_files(&s.w.config)
        );
        assert_eq!(set_status(&s.w.conn, s.keepsake.stage_set_id), "cleaned");
    }

    /// A-2 with LC-1 (#613; ADR-0012 item 323): the consent is planned
    /// before the hours-long read, and every live slice had a copy elsewhere
    /// then. During the read another terminal retires `docs`'s copy
    /// elsewhere, so the source becomes its last copy. The retirement reads
    /// the floor again in its own transaction and refuses: the source is
    /// neither retired nor erased, under a consent that named copies
    /// elsewhere.
    #[test]
    fn a_copy_elsewhere_retired_during_the_read_stops_the_retirement_and_the_erase() {
        let s = scene(1);
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        copy_elsewhere(&s, &s.docs, &[3], true, "OTHER-B");
        let fake = Fake::new(&s);
        *fake.during_read.borrow_mut() = Some(Box::new(|c: &Connection| {
            c.execute(
                "UPDATE volumes SET status = 'retired' WHERE label = 'OTHER-B'",
                [],
            )
            .unwrap();
        }));
        let mut o = opts("SRC", "NEW");
        o.assume_yes = true;
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .expect_err("the source is now docs's last copy, which the consent did not name")
            .to_string();
        assert!(
            msg.contains("since the question was answered")
                && msg.contains("unit \"docs\" v1")
                && msg.contains("Nothing destructive was done"),
            "{msg}"
        );
        assert_eq!(
            volume_status(&s.w.conn, "OTHER-B"),
            "retired",
            "the race ran"
        );
        assert_eq!(fake.calls(), ["read"], "no erase, no init, no write");
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        let cartridge: String =
            s.w.conn
                .query_row(
                    "SELECT status FROM cartridges WHERE id = ?1",
                    params![s.cart],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(cartridge, "in_use");
        let outcome: String = scalar(&s.w.conn, "SELECT outcome FROM pending_rewrites");
        assert_eq!(
            outcome, "abandoned",
            "the record is closed: nothing to resume"
        );
        assert_eq!(
            scalar::<i64>(
                &s.w.conn,
                "SELECT COUNT(*) FROM events WHERE entity_type = 'volume'
                  AND entity_label = 'SRC' AND action = 'retired'"
            ),
            0
        );
    }

    /// ADR-0012 item 331: the rewrite's retirement writes the source's
    /// status only over the status the preflight read (`sealed`, through
    /// `coverage::eligible`). During the read another command takes the
    /// source out of `sealed` (here back to `active`) without giving any
    /// copy up, so the floor read again passes: the restated write matches
    /// nothing and the rewrite refuses, exit 2, staging put back, the source
    /// neither retired nor erased.
    #[test]
    fn a_source_whose_status_changed_during_the_read_is_not_retired() {
        let s = scene(1);
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        copy_elsewhere(&s, &s.docs, &[3], true, "OTHER-B");
        let set_before = set_status(&s.w.conn, s.keepsake.stage_set_id);
        let fake = Fake::new(&s);
        *fake.during_read.borrow_mut() = Some(Box::new(|c: &Connection| {
            c.execute(
                "UPDATE volumes SET status = 'active' WHERE label = 'SRC'",
                [],
            )
            .unwrap();
        }));
        let mut o = opts("SRC", "NEW");
        o.assume_yes = true;
        let err = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .expect_err("the source is no longer sealed: the retirement matches nothing");
        let msg = err.to_string();
        assert!(
            msg.contains("volume \"SRC\" is no longer sealed")
                && msg.contains("Nothing destructive was done"),
            "{msg}"
        );
        assert_eq!(
            crate::error::ErrorContract::Ordinary.exit_code(&anyhow::Error::from(err)),
            2
        );
        assert_eq!(volume_status(&s.w.conn, "SRC"), "active", "the race ran");
        assert_eq!(fake.calls(), ["read"], "no erase, no init, no write");
        let cartridge: String =
            s.w.conn
                .query_row(
                    "SELECT status FROM cartridges WHERE id = ?1",
                    params![s.cart],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(cartridge, "in_use");
        let outcome: String = scalar(&s.w.conn, "SELECT outcome FROM pending_rewrites");
        assert_eq!(
            outcome, "abandoned",
            "the record is closed: nothing to resume"
        );
        assert_eq!(
            set_status(&s.w.conn, s.keepsake.stage_set_id),
            set_before,
            "staging is put back as it was"
        );
        assert_eq!(
            scalar::<i64>(
                &s.w.conn,
                "SELECT COUNT(*) FROM events WHERE entity_type = 'volume'
                  AND entity_label = 'SRC' AND action = 'retired'"
            ),
            0
        );
    }

    /// #420 (layout-session.md "Later contacts"): the destination's write
    /// sealed short. The rewrite stays open, the cut set stays held in
    /// staging, and the command names `volume write`; once the cut set has a
    /// fully read back copy elsewhere, `--resume` closes the rewrite as
    /// completed and releases staging.
    #[test]
    fn a_destination_that_seals_short_keeps_the_rewrite_open_with_the_unwritten_sets_held() {
        let s = scene(1);
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        // docs has a copy elsewhere, but not one read back in full: the
        // hold's fact is still to be made.
        copy_elsewhere(&s, &s.docs, &[3], false, "OTHER-B");
        let fake = Fake::new(&s);
        // keepsake whole on NEW, docs planned and not written (no row).
        fake.cut_from.set(Some(1));
        let err = rewrite(&s.w.conn, &s.w.config, &fake, &opts("SRC", "NEW")).unwrap_err();
        assert!(
            matches!(err, TapectlError::WriteInterrupted(_)),
            "not finished, resumable: {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("took only part of this rewrite"), "{msg}");
        assert!(msg.contains("after file 41"), "{msg}");
        assert!(msg.contains("docs v1"), "{msg}");
        assert!(
            msg.contains("tapectl volume write <LABEL> --init --full-confirm"),
            "{msg}"
        );
        assert!(msg.contains("tapectl volume rewrite --resume NEW"), "{msg}");
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
        let open: i64 = scalar(
            &s.w.conn,
            "SELECT COUNT(*) FROM pending_rewrites WHERE finished_at IS NULL",
        );
        assert_eq!(open, 1, "the rewrite stays open");
        let held = holds(&s.w.conn).unwrap();
        assert!(held.contains_key(&s.docs.stage_set_id), "{held:?}");
        assert!(!held.contains_key(&s.keepsake.stage_set_id), "{held:?}");
        // A resume before the cut set is written elsewhere names it again
        // and writes nothing.
        let calls = fake.calls().len();
        let again = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        assert!(again.contains("docs v1"), "{again}");
        assert_eq!(
            fake.calls().len(),
            calls,
            "no drive step: {:?}",
            fake.calls()
        );

        // `volume write` onto another cartridge, read back in full.
        copy_elsewhere(&s, &s.docs, &[3], true, "WHOLE-C");
        assert!(holds(&s.w.conn).unwrap().is_empty());
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert!(report.closed_without_writing.is_none(), "{report:?}");
        let outcome: String = scalar(&s.w.conn, "SELECT outcome FROM pending_rewrites");
        assert_eq!(outcome, "completed");
    }

    #[test]
    fn copies_elsewhere_and_within_policy_asks_nothing() {
        let s = scene(1);
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        copy_elsewhere(&s, &s.docs, &[3], true, "OTHER-B");
        let fake = Fake::new(&s);
        let report = rewrite(&s.w.conn, &s.w.config, &fake, &opts("SRC", "NEW")).unwrap();
        assert_eq!(report.consent, Consent::CopiesElsewhere);
        assert_eq!(fake.calls().len(), 4);
    }

    /// Some live slice has no copy anywhere else: the amended floor. Not
    /// `--yes`, not `--force` (the CLI folds both into `assume_yes`), not a
    /// wrong label; before anything is read.
    #[test]
    fn a_single_copy_is_refused_without_the_typed_label_whatever_yes_says() {
        let s = scene(1);
        let fake = Fake::new(&s);

        let mut o = opts("SRC", "NEW");
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("--only-copy-on-staging SRC"), "{msg}");
        assert!(
            msg.contains("unit \"keepsake\" v1") && msg.contains("unit \"docs\" v1"),
            "the units and versions at stake are named: {msg}"
        );
        assert!(msg.contains("THE WINDOW"), "{msg}");
        assert!(
            msg.contains("holds the only copy of these"),
            "the window sentence: {msg}"
        );
        assert!(
            msg.contains(&s.w.config.staging.directory),
            "the staging path is named: {msg}"
        );

        // --yes / --force (assume_yes) do not pass it.
        o.assume_yes = true;
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("--yes") && msg.contains("do not give it"),
            "--yes does not stand in for the typed label: {msg}"
        );

        // A wrong label, even with --yes.
        o.only_copy_on_staging = Some("SRC2");
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("\"SRC2\"")
                && msg.contains("\"SRC\"")
                && msg.contains("Nothing was changed"),
            "{msg}"
        );

        assert!(
            fake.calls().is_empty(),
            "no drive step ran: {:?}",
            fake.calls()
        );
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        assert_eq!(
            scalar::<i64>(&s.w.conn, "SELECT COUNT(*) FROM pending_rewrites"),
            0
        );
        assert!(staged_files(&s.w.config).is_empty());
        assert_eq!(
            scalar::<String>(&s.w.conn, "SELECT status FROM cartridges"),
            "in_use"
        );
    }

    #[test]
    fn a_single_copy_rewrite_runs_with_the_label_and_records_the_window() {
        let s = scene(1);
        let fake = Fake::new(&s);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let report = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();

        assert_eq!(report.consent, Consent::TypedFlag);
        assert_eq!(
            fake.calls(),
            ["read", "erase SRC", "init NEW", "write NEW"],
            "read, erase, init, write, in that order"
        );
        assert_eq!(volume_status(&s.w.conn, "SRC"), "erased");
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
        // The same cartridge: the one open mount is NEW's, on CART-1.
        let barcode: String =
            s.w.conn
                .query_row(
                    "SELECT c.barcode FROM cartridge_volumes cv
                 JOIN cartridges c ON c.id = cv.cartridge_id
                 JOIN volumes v ON v.id = cv.volume_id
                 WHERE v.label = 'NEW' AND cv.unmounted_at IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(barcode, "CART-1");
        // NEW is the only copy and it was fully read back: staging released.
        assert_eq!(set_status(&s.w.conn, s.keepsake.stage_set_id), "cleaned");
        assert!(staged_files(&s.w.config).is_empty());
        assert!(holds(&s.w.conn).unwrap().is_empty());

        // Every step is an event on the source volume, the window named in
        // both of its ends.
        for action in [
            "rewrite_started",
            "rewrite_staged_verified",
            "rewrite_consent",
            "retired",
            "rewrite_window_opened",
            "rewrite_erased",
            "rewrite_initialized",
            "rewrite_written",
            "rewrite_window_closed",
        ] {
            assert_eq!(events_of(&s.w.conn, action), 1, "event {action}");
        }
        let opened: String = scalar(
            &s.w.conn,
            "SELECT details FROM events WHERE action = 'rewrite_window_opened'",
        );
        assert!(
            opened.contains("holds the only copy of these") && opened.contains("\"NEW\""),
            "{opened}"
        );
        let consent: String = scalar(
            &s.w.conn,
            "SELECT details FROM events WHERE action = 'rewrite_consent'",
        );
        assert!(consent.contains("typed_flag"), "{consent}");
        let (state, window): (String, Option<String>) =
            s.w.conn
                .query_row(
                    "SELECT state, window_opened_at FROM pending_rewrites",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
        assert_eq!(state, "written");
        assert!(window.is_some(), "the window's opening is stamped");
    }

    // ── the command: a refusal before the erase ─────────────────────────────

    #[test]
    fn a_staged_slice_that_does_not_match_its_hash_refuses_before_the_erase() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.corrupt_a_staged_slice.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();

        assert!(msg.contains("not what the catalog recorded"), "{msg}");
        assert_eq!(fake.calls(), ["read"], "the erase never ran");
        // Nothing destructive: the source is sealed and its cartridge in use.
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        assert_eq!(
            scalar::<String>(&s.w.conn, "SELECT status FROM cartridges"),
            "in_use"
        );
        // Staging was put back: no file, the sets released as they were.
        assert!(
            staged_files(&s.w.config).is_empty(),
            "{:?}",
            staged_files(&s.w.config)
        );
        for v in [&s.keepsake, &s.docs] {
            assert_eq!(set_status(&s.w.conn, v.stage_set_id), "cleaned");
        }
        assert_eq!(
            scalar::<i64>(
                &s.w.conn,
                "SELECT COUNT(*) FROM stage_slices WHERE staging_path IS NOT NULL"
            ),
            0
        );
        // The hold was closed, not left behind.
        assert!(holds(&s.w.conn).unwrap().is_empty());
        let outcome: String = scalar(&s.w.conn, "SELECT outcome FROM pending_rewrites");
        assert_eq!(outcome, "abandoned");
        assert_eq!(events_of(&s.w.conn, "rewrite_abandoned"), 1);
        assert_eq!(events_of(&s.w.conn, "retired"), 0);
    }

    // ── the command: a failure after the erase ──────────────────────────────

    /// The failure that item 106 is about: the write fails after the
    /// cartridge was erased. The slices stay staged, held, with the command
    /// that resumes it named, and no release path will free them.
    #[test]
    fn a_write_that_fails_after_the_erase_leaves_the_slices_held_and_names_the_resume() {
        use crate::staging::clean::{clean_staging, CleanScope};
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_write.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let err = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();

        // The error is the write's own, classified (interrupted: exit 4),
        // and names what finishes it.
        let msg = err.to_string();
        assert!(matches!(err, TapectlError::WriteInterrupted(_)), "{msg}");
        assert!(
            msg.contains("tapectl volume rewrite --resume NEW")
                && msg.contains("held")
                && msg.contains("`--force` included"),
            "{msg}"
        );
        assert_eq!(
            crate::error::WriteOutcome::of(&anyhow::Error::from(err)),
            Some(crate::error::WriteOutcome::Interrupted)
        );

        // The destructive part happened; the data did not leave staging.
        assert_eq!(volume_status(&s.w.conn, "SRC"), "erased");
        assert_eq!(volume_status(&s.w.conn, "NEW"), "initialized");
        let files = staged_files(&s.w.config);
        assert_eq!(files.len(), 3, "keepsake x2 and docs x1: {files:?}");
        for v in [&s.keepsake, &s.docs] {
            assert_eq!(set_status(&s.w.conn, v.stage_set_id), "staged");
        }
        let state: String = scalar(&s.w.conn, "SELECT state FROM pending_rewrites");
        assert_eq!(state, "initialized");
        assert_eq!(holds(&s.w.conn).unwrap().len(), 2);
        assert_eq!(events_of(&s.w.conn, "rewrite_stopped"), 1);

        // Nothing releases them: not `stage clean` (force or not), not the
        // release after a write, not the unit-scoped forms.
        let force = clean_staging(&s.w.conn, &s.w.config, true, CleanScope::Whole).unwrap();
        assert_eq!(force.sets_cleaned, 0, "{force:?}");
        assert_eq!(force.held_by_pending_rewrite.len(), 2);
        let unit_ids: Vec<i64> =
            s.w.conn
                .prepare("SELECT id FROM units WHERE name IN ('keepsake', 'docs')")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap();
        let out =
            crate::staging::release::release_if_covered(&s.w.conn, &s.w.config, &unit_ids).unwrap();
        assert!(out.cleaned.is_none_or(|c| c.sets_cleaned == 0));
        assert_eq!(
            staged_files(&s.w.config).len(),
            3,
            "every slice is still on the disk"
        );

        // Resume completes it and clears the hold only after the full confirm.
        fake.fail_write.set(false);
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert!(report.resumed);
        assert_eq!(
            fake.calls(),
            ["read", "erase SRC", "init NEW", "write NEW", "write NEW"],
            "the resume wrote; it did not read, erase or init again"
        );
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
        assert!(holds(&s.w.conn).unwrap().is_empty());
        let outcome: String = scalar(&s.w.conn, "SELECT outcome FROM pending_rewrites");
        assert_eq!(outcome, "completed");
        assert!(
            staged_files(&s.w.config).is_empty(),
            "released after the readback"
        );
        assert_eq!(events_of(&s.w.conn, "rewrite_resumed"), 1);
        assert_eq!(events_of(&s.w.conn, "rewrite_window_closed"), 1);
    }

    #[test]
    fn a_quick_confirm_does_not_end_the_window() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.quick_write.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let err = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(err.contains("fully read back"), "{err}");
        assert_eq!(holds(&s.w.conn).unwrap().len(), 2, "still held");
        assert_eq!(staged_files(&s.w.config).len(), 3);
        assert_eq!(events_of(&s.w.conn, "rewrite_window_closed"), 0);

        // Resuming a sealed but not fully read back volume says what to run.
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("volume verify NEW --full"), "{err}");

        // The full readback, by whichever command (here: `volume verify
        // --full` marking the writes verified), lifts the hold; resume
        // finishes without writing again.
        s.w.conn
            .execute(
                "UPDATE writes SET write_verified = 1 WHERE status = 'completed'",
                [],
            )
            .unwrap();
        assert!(holds(&s.w.conn).unwrap().is_empty());
        let calls_before = fake.calls().len();
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert!(report.resumed);
        assert_eq!(fake.calls().len(), calls_before, "no drive step ran");
        assert!(staged_files(&s.w.config).is_empty());
    }

    #[test]
    fn a_failed_erase_and_a_failed_init_are_resumed_from_where_they_stopped() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_erase.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let err = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        // The erase may have touched the tape: interrupted, resumable.
        assert!(matches!(err, TapectlError::WriteInterrupted(_)), "{err}");
        assert!(err.to_string().contains("--resume NEW"));
        assert_eq!(volume_status(&s.w.conn, "SRC"), "retired");
        let state: String = scalar(&s.w.conn, "SELECT state FROM pending_rewrites");
        assert_eq!(state, "retired");
        assert_eq!(holds(&s.w.conn).unwrap().len(), 2);

        // A different cartridge in the drive is refused, with nothing run.
        *fake.serial.borrow_mut() = Some("SOME-OTHER-TAPE".into());
        fake.fail_erase.set(false);
        let before = fake.calls().len();
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("SOME-OTHER-TAPE") && err.contains(SERIAL),
            "both serials are named: {err}"
        );
        assert_eq!(fake.calls().len(), before);
        *fake.serial.borrow_mut() = None;
        assert!(resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string()
            .contains("could not be read"));

        // The init fails once; the erase is not repeated.
        *fake.serial.borrow_mut() = Some(SERIAL.into());
        fake.fail_init.set(true);
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert!(err.to_string().contains("--resume NEW"));
        assert_eq!(volume_status(&s.w.conn, "SRC"), "erased");
        let state: String = scalar(&s.w.conn, "SELECT state FROM pending_rewrites");
        assert_eq!(state, "erased");
        fake.fail_init.set(false);
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert!(report.resumed);
        let calls = fake.calls();
        assert_eq!(calls.iter().filter(|c| c.starts_with("erase")).count(), 2);
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
        assert!(holds(&s.w.conn).unwrap().is_empty());
    }

    /// Item 358 Q86 (review round 8 W3): a catalog error right after the
    /// erase carries the resume note and exits 4, as its neighbours do; the
    /// bare error told the operator to retry the refused source.
    #[test]
    fn a_catalog_error_after_the_erase_carries_the_resume_note() {
        let s = scene(1);
        let fake = Fake::new(&s);
        *fake.after_erase.borrow_mut() = Some(Box::new(|c: &Connection| {
            c.execute_batch(
                "CREATE TRIGGER q86 BEFORE UPDATE ON pending_rewrites \
                 BEGIN SELECT RAISE(ABORT, 'catalog fault q86'); END;",
            )
            .unwrap();
        }));
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let err = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        assert!(
            matches!(&err, TapectlError::WriteInterrupted(_)),
            "exit 4: {err}"
        );
        let text = err.to_string();
        assert!(text.contains("catalog fault q86"), "{text}");
        assert!(text.contains("--resume NEW"), "{text}");
        s.w.conn.execute_batch("DROP TRIGGER q86").unwrap();
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert!(report.resumed);
    }

    /// Review round 2 W1 (#355, `media_detect::ensure_medium_loaded`'s
    /// "every WRITE path ... before its own `detect`, and before ... the
    /// quiet-host question"): a rewrite on an empty drive is refused by
    /// name at once, after the catalog's refusals and before the host is
    /// asked about or the chip is read, whose MAM read would wait out the st
    /// driver's no-medium timeout and then blame sg permissions. Nothing is
    /// recorded.
    #[test]
    fn a_rewrite_on_an_empty_drive_is_refused_by_name_before_the_host_and_the_chip() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.empty_drive.set(true);
        // An empty drive has no chip to read: were it read, the refusal
        // would be the chip's.
        *fake.serial.borrow_mut() = None;
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let err = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        assert!(
            matches!(&err, TapectlError::NoCartridgeLoaded { device } if device == DEVICE),
            "{err}"
        );
        assert!(fake.asked.borrow().is_empty(), "{:?}", fake.asked.borrow());
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        assert_eq!(
            scalar::<i64>(&s.w.conn, "SELECT COUNT(*) FROM pending_rewrites"),
            0
        );
        // Exit code unchanged: an unclassified refusal, as the chip's was.
        assert_eq!(
            crate::error::WriteOutcome::of(&anyhow::Error::from(err)),
            None
        );

        // Positive control: the same rewrite with a cartridge loaded runs.
        fake.empty_drive.set(false);
        *fake.serial.borrow_mut() = Some(SERIAL.into());
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
    }

    /// Review round 2 W1: a `--resume` whose erase or init is still to come
    /// (each preceded by the chip read, `check_same_cartridge`) refuses an
    /// empty drive by name after its rehearsal and before the quiet-host
    /// question, with nothing run and the record where it stopped. A resume
    /// past its init asks no chip, so the probe is not asked there: what it
    /// runs next (`volume write`, `volume resume`) probes on its own.
    #[test]
    fn a_resumed_rewrite_refuses_an_empty_drive_before_its_erase_or_init() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_erase.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        fake.fail_erase.set(false);
        let state = || scalar::<String>(&s.w.conn, "SELECT state FROM pending_rewrites");
        assert_eq!(state(), "retired");

        // The erase is to come.
        fake.empty_drive.set(true);
        fake.asked.borrow_mut().clear();
        let before = fake.calls();
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert!(
            matches!(&err, TapectlError::WriteInterrupted(m) if m.contains(DEVICE)),
            "exit 4 (item 352 Q53): {err}"
        );
        assert_eq!(
            *fake.asked.borrow(),
            ["write_preflight NEW scoped LTO-6 100000000"],
            "the rehearsal, a fact check, first; the host is not asked"
        );
        assert_eq!(fake.calls(), before, "nothing touched the drive");
        assert_eq!(state(), "retired");
        assert_eq!(volume_status(&s.w.conn, "SRC"), "retired");

        // The init is to come.
        fake.empty_drive.set(false);
        fake.fail_init.set(true);
        resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        fake.fail_init.set(false);
        assert_eq!(state(), "erased");
        fake.empty_drive.set(true);
        fake.asked.borrow_mut().clear();
        let before = fake.calls();
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert!(
            matches!(err, TapectlError::WriteInterrupted(_)),
            "exit 4 (item 352 Q53): {err}"
        );
        assert!(fake.asked.borrow().is_empty(), "{:?}", fake.asked.borrow());
        assert_eq!(fake.calls(), before, "nothing touched the drive");
        assert_eq!(state(), "erased");

        // Past the init, the write's own probe is the one that answers; the
        // rewrite asks none (negative control: the fake's write does not
        // probe, so the resume runs).
        fake.empty_drive.set(false);
        fake.fail_write.set(true);
        resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        fake.fail_write.set(false);
        assert_eq!(state(), "initialized");
        fake.empty_drive.set(true);
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert!(report.resumed);
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
    }

    /// ADR-0012 item 352 (Q53): once the source is retired, a refusal before
    /// the erase on `--resume` (the wrong cartridge, an unreadable chip, a
    /// declined quiet-host question) exits 4 as the rehearsal's refusal
    /// does, and its "Nothing was changed" text keeps naming the resume.
    #[test]
    fn a_resumed_rewrite_refused_before_its_erase_exits_4() {
        let exit =
            |e: TapectlError| crate::error::ErrorContract::Write.exit_code(&anyhow::Error::from(e));
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_erase.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        fake.fail_erase.set(false);

        *fake.serial.borrow_mut() = Some("SOME-OTHER-TAPE".into());
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert!(err.to_string().contains("SOME-OTHER-TAPE"), "{err}");
        assert_eq!(exit(err), 4, "the wrong cartridge");

        *fake.serial.borrow_mut() = None;
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert!(err.to_string().contains("could not be read"), "{err}");
        assert_eq!(exit(err), 4, "an unreadable chip");

        *fake.serial.borrow_mut() = Some(SERIAL.into());
        fake.fail_host.set(true);
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert!(err.to_string().contains("not quiet"), "{err}");
        assert_eq!(exit(err), 4, "a declined quiet-host question");
        fake.fail_host.set(false);

        // Positive control: `require_chip`'s serial refusal of a fresh
        // rewrite (the source is not retired yet) stays exit 2.
        let s2 = scene(1);
        let fake2 = Fake::new(&s2);
        *fake2.serial.borrow_mut() = Some("SOMEONE-ELSES".into());
        let mut o2 = opts("SRC", "NEW");
        o2.only_copy_on_staging = Some("SRC");
        let err = rewrite(&s2.w.conn, &s2.w.config, &fake2, &o2).unwrap_err();
        assert_eq!(exit(err), 2, "nothing retired: refused, exit 2");
    }

    /// W7, ADR-0012 item 347 (Q24): `volume rewrite --resume` asks the
    /// quiet-host question before `finish_from`, as a fresh rewrite asks it
    /// before its read: a "no" leaves the cartridge unerased and the record
    /// where it stopped, and a "yes" is asked once, never again by the erase,
    /// the init or the write after it.
    #[test]
    fn a_resumed_rewrite_asks_the_quiet_host_question_once_before_it_finishes() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_erase.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        assert_eq!(
            scalar::<String>(&s.w.conn, "SELECT state FROM pending_rewrites"),
            "retired"
        );
        fake.fail_erase.set(false);
        fake.asked.borrow_mut().clear();

        fake.fail_host.set(true);
        let before = fake.calls();
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("volume rewrite --resume \"NEW\" on a host that is not quiet"),
            "{err}"
        );
        assert_eq!(fake.calls(), before, "nothing touched the drive");
        assert_eq!(
            scalar::<String>(&s.w.conn, "SELECT state FROM pending_rewrites"),
            "retired",
            "the record is where it stopped"
        );
        assert_eq!(volume_status(&s.w.conn, "SRC"), "retired");

        fake.fail_host.set(false);
        fake.asked.borrow_mut().clear();
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert!(report.resumed);
        assert_eq!(
            *fake.asked.borrow(),
            [
                // W1 (item 347, Q15): the write after the erase, rehearsed first.
                "write_preflight NEW scoped LTO-6 100000000",
                "host volume rewrite --resume \"NEW\""
            ],
            "the quiet-host question once, before the erase"
        );
        assert_eq!(
            &fake.calls()[before.len()..],
            ["erase SRC", "init NEW", "write NEW"]
        );
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
    }

    /// W1, ADR-0012 item 347 (Q15): a `--resume` whose erase is still to
    /// come rehearses the write after it, and a refusal there leaves the
    /// cartridge unerased, the source retired and the record where it
    /// stopped; nothing touches the drive and the host is not asked. A resume
    /// past its erase has nothing to rehearse for: its write runs.
    #[test]
    fn a_resumed_rewrite_refused_at_its_rehearsal_erases_nothing() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_erase.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        fake.fail_erase.set(false);
        fake.asked.borrow_mut().clear();

        fake.fail_write_preflight.set(true);
        let before = fake.calls();
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert!(
            matches!(err, TapectlError::WriteInterrupted(_)),
            "exit 4, as every stop once the source is retired: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.starts_with(
                "volume rewrite --resume refused before the erase: refusing to write: these \
                 staged sets are not whole on disk. The cartridge was not erased: \"SRC\" \
                 stays retired and its tape is untouched."
            ),
            "{msg}"
        );
        assert!(msg.contains("tapectl volume rewrite --resume NEW"), "{msg}");
        assert_eq!(fake.calls(), before, "nothing touched the drive");
        assert_eq!(
            *fake.asked.borrow(),
            ["write_preflight NEW scoped LTO-6 100000000"]
        );
        assert_eq!(
            scalar::<String>(&s.w.conn, "SELECT state FROM pending_rewrites"),
            "retired"
        );
        assert_eq!(volume_status(&s.w.conn, "SRC"), "retired");

        // Past the erase, nothing is rehearsed: the write runs (and here
        // stops, so the record waits at its init).
        fake.fail_write_preflight.set(false);
        fake.fail_write.set(true);
        resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert_eq!(volume_status(&s.w.conn, "SRC"), "erased");
        fake.fail_write.set(false);
        fake.fail_write_preflight.set(true);
        fake.asked.borrow_mut().clear();
        resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert_eq!(
            *fake.asked.borrow(),
            ["host volume rewrite --resume \"NEW\""]
        );
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
    }

    /// Review 15 #30 (B3-1): a cartridge made `retired_permanent` while the
    /// rewrite was open is refused at the resume's rehearsal, before the
    /// erase, naming `cartridge unretire`; the init after an erase would
    /// refuse it anyway. A fresh rewrite of a volume on such a cartridge is
    /// refused at its plan.
    #[test]
    fn a_rewrite_refuses_a_retired_permanent_cartridge_before_the_erase() {
        let s = scene(1);
        let fake = Fake::new(&s);
        let was: String = scalar(&s.w.conn, "SELECT status FROM cartridges");
        s.w.conn
            .execute("UPDATE cartridges SET status = 'retired_permanent'", [])
            .unwrap();
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let err = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("retired_permanent"), "{msg}");
        assert!(msg.contains("tapectl cartridge unretire"), "{msg}");
        assert!(fake.calls().is_empty(), "nothing touched the drive");
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        s.w.conn
            .execute("UPDATE cartridges SET status = ?1", [&was])
            .unwrap();

        // The resume: the first run stopped at its erase, then the operator
        // retired the cartridge for good.
        fake.fail_erase.set(true);
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        fake.fail_erase.set(false);
        fake.asked.borrow_mut().clear();
        s.w.conn
            .execute("UPDATE cartridges SET status = 'retired_permanent'", [])
            .unwrap();
        let before = fake.calls();
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        assert!(
            matches!(err, TapectlError::WriteInterrupted(_)),
            "exit 4: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.starts_with("volume rewrite --resume refused before the erase: cartridge"),
            "{msg}"
        );
        assert!(msg.contains("tapectl cartridge unretire"), "{msg}");
        assert!(msg.contains("The cartridge was not erased"), "{msg}");
        assert_eq!(fake.calls(), before, "nothing touched the drive");
        assert_eq!(volume_status(&s.w.conn, "SRC"), "retired");
    }

    /// W7, ADR-0012 item 347 (Q24): the question a rewrite or its `--resume`
    /// asked once is not asked again by the write or the resumed write it
    /// runs after the erase: both pass `--yes` on, so a session with no
    /// terminal does not decline halfway through the window, whatever
    /// `--yes` the operator gave.
    #[test]
    fn the_drive_steps_write_and_resume_do_not_ask_the_question_again() {
        const SRC: &str = include_str!("rewrite.rs");
        let prod = crate::source_walk::production_text(SRC);
        assert!(
            prod.len() < SRC.len(),
            "positive control: split found tests"
        );
        let impl_at = prod
            .find("impl RewriteSteps for DriveRewriteSteps<'_> {")
            .expect("the drive's steps");
        let steps = &prod[impl_at..];
        for f in [
            "    fn write(&self, label: &str, only_stage_sets: Option<&[i64]>) -> Result<()> {",
            "    fn resume_write(&self, label: &str) -> Result<()> {",
        ] {
            let start = steps.find(f).unwrap_or_else(|| panic!("no {f}"));
            let body = &steps[start..start + steps[start..].find("\n    }\n").unwrap()];
            assert_eq!(
                body.matches("assume_yes: true").count(),
                1,
                "{f}: passes --yes on: {body}"
            );
            assert!(!body.contains("assume_yes: false"), "{f}: {body}");
        }
    }

    /// W1, ADR-0012 item 347 (Q15): `--allow-missing-escrow` reaches every
    /// step of the drive's that validates a write, the rehearsal, the write
    /// and the resumed write alike: none of them hard-codes the waiver off.
    #[test]
    fn the_drive_steps_pass_allow_missing_escrow_to_every_write_they_run() {
        const SRC: &str = include_str!("rewrite.rs");
        let prod = crate::source_walk::production_text(SRC);
        assert!(
            prod.len() < SRC.len(),
            "positive control: split found tests"
        );
        let impl_at = prod
            .find("impl RewriteSteps for DriveRewriteSteps<'_> {")
            .expect("the drive's steps");
        let steps = &prod[impl_at..impl_at + prod[impl_at..].find("\n}\n").unwrap()];
        assert_eq!(
            steps.matches("self.allow_missing_escrow").count(),
            3,
            "the rehearsal, the write and the resumed write: {steps}"
        );
        assert!(!steps.contains("allow_missing_escrow: false"), "{steps}");
    }

    #[test]
    fn resume_has_nothing_to_do_without_a_pending_rewrite() {
        let s = scene(1);
        let fake = Fake::new(&s);
        let msg = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("no unfinished rewrite"), "{msg}");

        // A record that never got past staging has nothing destructive to resume.
        held_after_erase(&s, &s.keepsake, "NEW");
        s.w.conn
            .execute("UPDATE pending_rewrites SET state = 'staged'", [])
            .unwrap();
        let msg = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("nothing is lost"), "{msg}");
    }

    // ── what the new volume carries ─────────────────────────────────────────

    #[test]
    fn the_new_volume_carries_only_the_rewrites_slices_unless_with_staged() {
        let build = || {
            let s = scene(1);
            let extra = add_version(&s.w, "extra", 1, "current", &data("extra", 1));
            s.w.conn
                .execute(
                    "UPDATE stage_sets SET status = 'staged' WHERE id = ?1",
                    params![extra.stage_set_id],
                )
                .unwrap();
            (s, extra)
        };
        let (s, _extra) = build();
        let fake = Fake::new(&s);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        let scope = fake.written_scope.borrow().clone();
        assert_eq!(
            scope,
            Some(vec![s.keepsake.stage_set_id, s.docs.stage_set_id]),
            "an unrelated staged set is not written"
        );

        let (s, _extra) = build();
        let fake = Fake::new(&s);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        o.with_staged = true;
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert_eq!(
            *fake.written_scope.borrow(),
            None,
            "--with-staged: no scope"
        );
    }

    #[test]
    fn keep_staging_keeps_the_slices_after_the_full_readback() {
        let s = scene(1);
        let fake = Fake::new(&s);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        o.keep_staging = true;
        let report = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert!(matches!(
            report.release,
            Some(crate::staging::post_seal::StagingRelease::Kept)
        ));
        assert_eq!(staged_files(&s.w.config).len(), 3);
        // The window is closed all the same: the hold lifted by the readback.
        assert!(holds(&s.w.conn).unwrap().is_empty());
    }

    /// #662 item 9: a rewrite run with `--keep-staging` that stops prints a
    /// `--resume` that carries the flag, wherever it stopped, and that
    /// command, run as printed, keeps the staging. Without the flag it is the
    /// bare command, which releases it.
    #[test]
    fn a_rewrite_with_keep_staging_names_it_in_the_resume_it_prints() {
        use clap::Parser;
        /// The one `volume rewrite --resume` `msg` names: its destination
        /// and its `--keep-staging`, as clap reads them.
        fn printed(msg: &str) -> (String, bool) {
            let named: std::collections::BTreeSet<String> =
                crate::cli::remedy_commands::named_commands(msg, &[])
                    .into_iter()
                    .filter(|c| c.starts_with("tapectl volume rewrite --resume"))
                    .collect();
            assert_eq!(named.len(), 1, "{named:?}\nin: {msg}");
            let line = named.into_iter().next().unwrap();
            let cli = crate::cli::Cli::try_parse_from(line.split_whitespace()).unwrap();
            let crate::cli::Commands::Volume {
                command:
                    crate::cli::volume::VolumeCommands::Rewrite {
                        resume: Some(to),
                        keep_staging,
                        ..
                    },
            } = cli.command
            else {
                panic!("not a rewrite --resume: {line}");
            };
            (to, keep_staging)
        }
        for keep in [true, false] {
            let s = scene(1);
            let fake = Fake::new(&s);
            let mut o = opts("SRC", "NEW");
            o.only_copy_on_staging = Some("SRC");
            o.keep_staging = keep;
            // The consent's facts name it before anything is done.
            let facts = super::plan(&s.w.conn, &s.w.config, &o)
                .unwrap()
                .typed_facts("SRC", "NEW")
                .join("\n");
            assert_eq!(printed(&facts), ("NEW".to_string(), keep));

            fake.fail_erase.set(true);
            let at_erase = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
            fake.fail_erase.set(false);
            let (to, kept) = printed(&at_erase.to_string());
            assert_eq!((to.as_str(), kept), ("NEW", keep), "{at_erase}");

            fake.fail_write.set(true);
            let at_write = resume(&s.w.conn, &s.w.config, &fake, &to, kept).unwrap_err();
            fake.fail_write.set(false);
            let (to, kept) = printed(&at_write.to_string());
            assert_eq!((to.as_str(), kept), ("NEW", keep), "{at_write}");
            // NEW is in the catalog now: the same rewrite asked for again is
            // refused and names the way too.
            let again = rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
            assert_eq!(printed(&again.to_string()).1, keep, "{again}");

            resume(&s.w.conn, &s.w.config, &fake, &to, kept).unwrap();
            assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
            assert_eq!(
                staged_files(&s.w.config).len(),
                if keep { 3 } else { 0 },
                "keep {keep}: the printed command followed to its end"
            );
        }
        // A destination that cannot be written, and one that took a part.
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_write.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        o.keep_staging = true;
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        s.w.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now'), observed_condition =
                 'quarantined' WHERE label = 'NEW'",
                [],
            )
            .unwrap();
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", true).unwrap_err();
        assert!(printed(&err.to_string()).1, "{err}");
        for keep in [true, false] {
            let text = short_at_the_destination(
                &s.w.conn,
                "NEW",
                Some(4),
                &[s.keepsake.stage_set_id],
                keep,
            )
            .unwrap()
            .to_string();
            assert_eq!(printed(&text).1, keep, "{text}");
            assert_eq!(text.contains("releases staging"), !keep, "{text}");
        }
    }

    /// #662 item 9, the write inside: it records `--keep-staging` in its
    /// session's intent, so the `volume resume NEW` an interrupted write
    /// names keeps the staging too.
    #[test]
    fn the_write_inside_a_rewrite_records_keep_staging() {
        for keep in [true, false] {
            for only in [None, Some(&[7i64][..])] {
                let scope = write_scope(only, keep);
                assert_eq!(scope.keep_staging, keep);
                assert_eq!(scope.staged, write::rewrite_write_scope(only));
                assert!(!scope.keep_staging_for_locations);
                assert_eq!((scope.moved_to, scope.for_location), (None, None));
            }
        }
    }

    // ── every other retire path keeps the absolute floor ────────────────────

    /// The amendment is for `volume rewrite` alone. On the same single-copy
    /// volume, `volume retire`, `volume compact-finish`, `cartridge retire`
    /// and `cartridge mark-erased` refuse outright, `--yes` and `--force`
    /// both given, and change nothing.
    #[test]
    fn every_other_retire_path_still_refuses_a_single_copy_volume() {
        let s = scene(1);
        let c = &s.w.conn;
        let msg = crate::cli::volume::volume_retire(
            c,
            &s.w.config,
            "SRC",
            crate::cli::Globals {
                yes: true,
                ..crate::cli::Globals::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("LAST eligible copy"), "volume retire: {msg}");
        let msg = recovery::compact_finish(c, &s.w.config, "SRC", true)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("no copy on another volume"),
            "compact-finish: {msg}"
        );
        let msg = crate::cli::cartridge::cartridge_retire(
            c,
            &s.w.config,
            "CART-1",
            None,
            true,
            crate::cli::Globals {
                yes: true,
                ..crate::cli::Globals::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            msg.contains("LAST eligible copy"),
            "cartridge retire: {msg}"
        );
        let msg = crate::cli::cartridge::cartridge_mark_erased(
            c,
            &crate::config::Config::default(),
            "CART-1",
            true,
            crate::cli::Globals {
                yes: true,
                ..crate::cli::Globals::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            msg.contains("LAST eligible copy"),
            "cartridge mark-erased: {msg}"
        );

        assert_eq!(volume_status(c, "SRC"), "sealed");
        assert_eq!(
            scalar::<String>(c, "SELECT status FROM cartridges"),
            "in_use"
        );
        assert_eq!(scalar::<i64>(c, "SELECT COUNT(*) FROM pending_rewrites"), 0);
    }

    // ── everything knowable is asked before anything is destroyed ───────────

    #[test]
    fn the_host_and_the_write_are_asked_about_before_the_read_and_the_retire() {
        let s = scene(1);
        let fake = Fake::new(&s);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert_eq!(
            *fake.asked.borrow(),
            [
                "host volume rewrite \"SRC\"",
                "write_preflight NEW scoped LTO-6 100000000"
            ],
            "the quiet-host question once, and the write's catalog checks for the \
             rewrite's own sets"
        );

        let s = scene(1);
        let fake = Fake::new(&s);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        o.with_staged = true;
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert_eq!(
            fake.asked.borrow()[1],
            "write_preflight NEW all LTO-6 100000000"
        );
    }

    /// A write that would be refused for something the catalog and the staged
    /// files already show — a missing key, a staged set not whole, no escrow
    /// recipient — is found after the read and before the retire, with
    /// staging put back.
    #[test]
    fn a_write_that_would_be_refused_is_found_before_anything_is_destroyed() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_write_preflight.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("volume rewrite refused") && msg.contains("Nothing destructive"),
            "{msg}"
        );
        assert_eq!(fake.calls(), ["read"]);
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        assert!(staged_files(&s.w.config).is_empty());
        assert!(holds(&s.w.conn).unwrap().is_empty());
        assert_eq!(events_of(&s.w.conn, "retired"), 0);
    }

    #[test]
    fn the_cartridge_in_the_drive_must_be_readable_and_the_sources_before_the_read() {
        let s = scene(1);
        let fake = Fake::new(&s);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");

        *fake.serial.borrow_mut() = None;
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("chip serial") && msg.contains("could not be read"),
            "{msg}"
        );

        *fake.serial.borrow_mut() = Some("SOMEONE-ELSES".into());
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("SOMEONE-ELSES") && msg.contains(SERIAL) && msg.contains("CART-1"),
            "{msg}"
        );
        assert!(
            fake.calls().is_empty(),
            "no drive step ran: {:?}",
            fake.calls()
        );
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
    }

    #[test]
    fn the_with_staged_fit_check_counts_the_other_staged_data() {
        let s = scene(1);
        let extra = add_version(&s.w, "extra", 1, "current", &data("extra", 3));
        s.w.conn
            .execute(
                "UPDATE stage_sets SET status = 'staged' WHERE id = ?1",
                params![extra.stage_set_id],
            )
            .unwrap();
        // The slices are still in staging (a set whose slices were released
        // is not carried: item 355 Q72, finding W2).
        s.w.conn
            .execute(
                "UPDATE stage_slices SET staging_path = '/staging/extra' WHERE stage_set_id = ?1",
                params![extra.stage_set_id],
            )
            .unwrap();
        let bytes = |v: &Version| v.data.iter().map(Vec::len).sum::<usize>();
        let live = bytes(&s.keepsake) + bytes(&s.docs);
        let extra_bytes = bytes(&extra);
        // A tape that takes the live data and half of the extra data (the
        // volume's capacity is 100 MB in this catalog).
        let mut c = s.w.config.clone();
        c.backends.lto[0].fill_ceiling = (live + extra_bytes / 2) as f64 / 100_000_000.0;

        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        plan(&s.w.conn, &c, &o).expect("the live data alone fits");
        o.with_staged = true;
        let msg = plan(&s.w.conn, &c, &o).unwrap_err().to_string();
        assert!(
            msg.contains("--with-staged adds") && msg.contains("does not fit one tape"),
            "{msg}"
        );
    }

    /// Item 355 (Q72), finding W1: the refusal is one sentence, with no runs of
    /// spaces where a lost line continuation left the source's indentation.
    #[test]
    fn the_with_staged_refusal_has_no_runs_of_spaces() {
        let s = scene(1);
        let extra = add_version(&s.w, "extra", 1, "current", &data("extra", 3));
        s.w.conn
            .execute_batch(&format!(
                "UPDATE stage_sets SET status = 'staged' WHERE id = {0};
                 UPDATE stage_slices SET staging_path = '/staging/extra' WHERE stage_set_id = {0};",
                extra.stage_set_id
            ))
            .unwrap();
        let live: i64 = recovery::live_recovery_slices(&s.w.conn, s.src)
            .unwrap()
            .iter()
            .map(|x| x.encrypted_bytes)
            .sum();
        let mut c = s.w.config.clone();
        c.backends.lto[0].fill_ceiling = (live + 500) as f64 / 100_000_000.0;
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        o.with_staged = true;
        let msg = plan(&s.w.conn, &c, &o).unwrap_err().to_string();
        assert!(
            msg.contains("--with-staged adds"),
            "the refusal under test: {msg}"
        );
        assert!(!msg.contains("  "), "no run of spaces: {msg:?}");
        assert!(!msg.contains('\n'), "one line: {msg:?}");
    }

    /// Item 355 (Q72), finding W2: the fit check counts only the slices still
    /// in staging, each padded to the block size, as the write it rehearses
    /// carries them. A staged set released slice by slice, whose remaining
    /// slice fits, is not refused for the released slices' bytes; one whose
    /// remaining slice does not fit still is.
    #[test]
    fn the_with_staged_fit_check_counts_only_slices_still_in_staging() {
        let s = scene(1);
        let extra = add_version(&s.w, "extra", 1, "current", &data("extra", 3));
        let id = extra.stage_set_id;
        // Two slices released (no staging path, 30 MB each recorded), one left.
        s.w.conn
            .execute_batch(&format!(
                "UPDATE stage_sets SET status = 'staged' WHERE id = {id};
                 UPDATE stage_slices SET encrypted_bytes = 30000000 WHERE stage_set_id = {id} AND slice_number < 3;
                 UPDATE stage_slices SET staging_path = '/staging/extra' WHERE stage_set_id = {id} AND slice_number = 3;"
            ))
            .unwrap();
        let live: i64 = recovery::live_recovery_slices(&s.w.conn, s.src)
            .unwrap()
            .iter()
            .map(|x| x.encrypted_bytes)
            .sum();
        let block = 512 * 1024;
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        o.with_staged = true;

        // Room for the live data and one padded block, not for the released 60 MB.
        let mut c = s.w.config.clone();
        c.backends.lto[0].fill_ceiling = (live + block + 100_000) as f64 / 100_000_000.0;
        plan(&s.w.conn, &c, &o).expect("the released slices are not carried, so this fits");

        // One byte less than live + one padded block: the remaining slice is
        // padded, so it no longer fits.
        let mut c = s.w.config.clone();
        c.backends.lto[0].fill_ceiling = (live + block - 100_000) as f64 / 100_000_000.0;
        let msg = plan(&s.w.conn, &c, &o).unwrap_err().to_string();
        assert!(msg.contains("--with-staged adds"), "{msg}");
    }

    // ── what counts as a copy elsewhere ─────────────────────────────────────

    #[test]
    fn a_slice_has_a_copy_elsewhere_only_on_another_eligible_volume() {
        let s = scene(1);
        let sole = |s: &Scene| -> Vec<(String, i64)> {
            coverage::sole_slices(&s.w.conn, s.src)
                .unwrap()
                .into_iter()
                .map(|x| (x.unit_name, x.version))
                .collect()
        };
        // Nothing elsewhere: keepsake (2 slices) and docs (1); `old` is
        // reclaimable, so not live.
        assert_eq!(
            sole(&s),
            [
                ("docs".to_string(), 1),
                ("keepsake".to_string(), 1),
                ("keepsake".to_string(), 1)
            ]
        );
        let total: i64 = coverage::sole_slices(&s.w.conn, s.src)
            .unwrap()
            .iter()
            .map(|x| x.encrypted_bytes)
            .sum();
        assert_eq!(
            total as usize,
            s.keepsake.data.iter().map(Vec::len).sum::<usize>() + s.docs.data[0].len()
        );

        // A sealed, unquarantined volume with a copy: covered (quick-confirmed
        // is enough for a copy; the fully-read-back test is the hold's).
        copy_elsewhere(&s, &s.keepsake, &[1, 2], false, "OTHER");
        assert_eq!(sole(&s), [("docs".to_string(), 1)]);

        // Quarantined, retired, or never sealed: carries nothing that counts.
        for (sql, why) in [
            (
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = 'OTHER'",
                "quarantined",
            ),
            (
                "UPDATE volumes SET observed_condition = 'ok', status = 'retired' WHERE label = 'OTHER'",
                "retired",
            ),
            (
                "UPDATE volumes SET status = 'initialized' WHERE label = 'OTHER'",
                "unsealed",
            ),
        ] {
            s.w.conn.execute(sql, []).unwrap();
            assert_eq!(sole(&s).len(), 3, "a {why} copy is no copy");
        }
        s.w.conn
            .execute(
                "UPDATE volumes SET status = 'sealed' WHERE label = 'OTHER'",
                [],
            )
            .unwrap();
        assert_eq!(sole(&s).len(), 1, "positive control: sealed and ok again");
    }

    /// The consent facts the typed gate shows: every unit and version at
    /// stake, the staging path and the window sentence of item 106.
    #[test]
    fn the_typed_consent_names_the_units_the_staging_path_and_the_window() {
        let s = scene(1);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let plan = plan(&s.w.conn, &s.w.config, &o).unwrap();
        assert!(plan.needs_typed_consent());
        let facts = plan.typed_facts("SRC", "NEW").join("\n");
        assert!(
            facts.contains("volume \"SRC\" holds the ONLY copy of these units"),
            "{facts}"
        );
        assert!(facts.contains("unit \"docs\" v1: 1 slice(s)"), "{facts}");
        assert!(
            facts.contains("unit \"keepsake\" v1: 2 slice(s)"),
            "{facts}"
        );
        assert!(
            !facts.contains("\"old\""),
            "a reclaimable version is not at stake: {facts}"
        );
        let staging = s.w.config.staging.directory.clone();
        assert!(
            facts.contains(&format!(
                "from the erase until \"NEW\" seals and passes a full readback, the staging \
                 disk at {staging}/compact-SRC holds the only copy of these"
            )),
            "{facts}"
        );
        assert!(
            facts.contains("tapectl volume rewrite --resume NEW"),
            "{facts}"
        );

        // With a copy of every live version elsewhere, the typed consent is
        // not needed and the dry-run says so.
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        copy_elsewhere(&s, &s.docs, &[3], true, "OTHER-B");
        let plan = super::plan(&s.w.conn, &s.w.config, &o).unwrap();
        assert!(!plan.needs_typed_consent());
        let said = plan.describe("SRC", "NEW").join("\n");
        assert!(said.contains("consent: none needed"), "{said}");
        assert_eq!(plan.to_json("SRC", "NEW")["consent"], "none");

        // r33: a version a rebuild marked on the source is read by no row,
        // so the rewrite does not carry it. Tier 2, and the fact says so.
        crate::volume::rebuild::mark_for_test(&s.w.conn, "SRC", "differ");
        let plan = super::plan(&s.w.conn, &s.w.config, &o).unwrap();
        let json = plan.to_json("SRC", "NEW");
        assert_eq!(json["consent"], "tier2", "{json}");
        let fact = json["tier2_facts"][0].as_str().unwrap();
        assert!(
            fact.contains("volume \"SRC\" holds unit \"photos\" v3 with other content")
                && fact.contains("NOT carried to the new tape and is lost with the source"),
            "{fact}"
        );
        assert!(plan.describe("SRC", "NEW").join("\n").contains(fact));
        assert!(plan.typed_facts("SRC", "NEW").contains(&fact.to_string()));
    }

    /// A rewrite a hard kill left at `staged` (the source not yet retired)
    /// holds nothing: the source is an intact copy, the staged slices are a
    /// second one, and `stage clean` may release them.
    #[test]
    fn a_rewrite_left_at_staged_by_a_hard_kill_holds_nothing() {
        use crate::staging::clean::{clean_staging, CleanScope};
        let s = scene(1);
        let files = held_after_erase(&s, &s.keepsake, "NEW");
        s.w.conn
            .execute(
                "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
                params![s.src],
            )
            .unwrap();
        s.w.conn
            .execute("UPDATE pending_rewrites SET state = 'staged'", [])
            .unwrap();
        assert!(holds(&s.w.conn).unwrap().is_empty());
        let report = clean_staging(&s.w.conn, &s.w.config, true, CleanScope::Whole).unwrap();
        assert_eq!(report.sets_cleaned, 1);
        assert!(files.iter().all(|f| !f.exists()));
        // ... and the next `volume rewrite` of the volume replaces the stale record.
        let fake = Fake::new(&s);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert_eq!(
            scalar::<i64>(
                &s.w.conn,
                "SELECT COUNT(*) FROM pending_rewrites WHERE outcome = 'abandoned'"
            ),
            1
        );
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
    }

    /// Review 16 WP-3: the destination's write sealed and its confirm found a
    /// mismatch, so the volume is `initialized`, quarantined, its seal
    /// recorded and its rows aborted. `--resume` cannot write it again, and
    /// it does not try: no drive step runs, and the refusal does not name
    /// `--resume` as what finishes the rewrite on this cartridge. It names
    /// the write of the held slices onto another cartridge, after which
    /// `--resume` closes the record. The exit stays the interrupted one (4).
    #[test]
    fn resume_onto_a_quarantined_destination_names_the_write_to_another_cartridge() {
        for quarantined in [true, false] {
            let s = scene(1);
            let fake = Fake::new(&s);
            fake.fail_write.set(true);
            let mut o = opts("SRC", "NEW");
            o.only_copy_on_staging = Some("SRC");
            rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
            assert_eq!(volume_status(&s.w.conn, "NEW"), "initialized");
            // What `record_quarantine` leaves after a confirm mismatch; with
            // the quarantine cleared, the recorded seal alone.
            s.w.conn
                .execute(
                    "UPDATE volumes SET sealed_at = datetime('now'), observed_condition = ?1
                      WHERE label = 'NEW'",
                    params![if quarantined { "quarantined" } else { "ok" }],
                )
                .unwrap();
            let before = fake.calls().len();

            let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
            let msg = err.to_string();
            assert!(
                matches!(err, TapectlError::WriteInterrupted(_)),
                "quarantined={quarantined}: {msg}"
            );
            assert_eq!(
                fake.calls().len(),
                before,
                "quarantined={quarantined}: no drive step ran: {:?}",
                fake.calls()
            );
            assert!(
                !msg.to_lowercase().contains("finish it with"),
                "quarantined={quarantined}: it must not name itself as the finish: {msg}"
            );
            assert!(
                msg.contains(if quarantined {
                    "quarantined"
                } else {
                    "seal is recorded"
                }),
                "quarantined={quarantined}: {msg}"
            );
            assert!(msg.contains("held"), "the slices stay held: {msg}");
            crate::cli::remedy_commands::assert_names_parsing_commands(
                &msg,
                &[("<LABEL>", "L6-0009")],
                &["tapectl volume write L6-0009 --init --full-confirm"],
            );
            let write = msg.find("tapectl volume write").unwrap();
            let close = msg.find("tapectl volume rewrite --resume NEW").expect(&msg);
            assert!(
                write < close,
                "the write, then the resume that closes: {msg}"
            );
            for named in crate::cli::remedy_commands::named_commands(&msg, &[]) {
                crate::cli::remedy_commands::assert_parses(&named);
            }
            // Nothing changed: the slices are held and the record is open.
            assert_eq!(holds(&s.w.conn).unwrap().len(), 2);
            let state: String = scalar(&s.w.conn, "SELECT state FROM pending_rewrites");
            assert_eq!(state, "initialized");
        }
    }

    /// The confirm mismatch's catalog: the destination's rows for the
    /// rewrite's sets are `aborted`, its seal is recorded, and it is
    /// quarantined or not.
    fn destination_aborted_after_its_seal(s: &Scene, quarantined: bool) {
        let new: i64 = scalar(&s.w.conn, "SELECT id FROM volumes WHERE label = 'NEW'");
        for v in [&s.keepsake, &s.docs] {
            s.w.conn
                .execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status,
                                         write_verified)
                     VALUES (?1, ?2, ?3, 'aborted', 0)",
                    params![v.stage_set_id, v.snapshot_id, new],
                )
                .unwrap();
        }
        s.w.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now'), observed_condition = ?1
                  WHERE label = 'NEW'",
                params![if quarantined { "quarantined" } else { "ok" }],
            )
            .unwrap();
    }

    /// Review 16 M1: the way out of a destination that cannot be written is
    /// FOLLOWED, not read. The destination's rows are `aborted`, so the bare
    /// `stage clean` the text once named releases nothing and `--resume`
    /// says the same again; each `stage clean --unit U --version N --force`
    /// the text names now is run as printed, through the CLI's own parser
    /// and command, and the `--resume` after them closes the record.
    ///
    /// Run too early, before the copies elsewhere are read back, the same
    /// commands release no set (the hold is the rewrite's, and `--force`
    /// does not lift it), but they are not harmless: `--force` removes the
    /// kept session directory of every volume waiting to be re-confirmed,
    /// NEW's and another's here, and neither can be re-confirmed after that
    /// (review of r31-a, F2). The message says so before it is run, and what
    /// it names still ends at a closed record.
    #[test]
    fn the_way_out_of_an_unwritable_destination_runs_to_a_closed_record() {
        use crate::cli::remedy_commands::{assert_parses, named_commands, run_stage_command};
        let s = scene(1);
        let paths = crate::config::TapectlPaths::new(s.w._tmp.path().join("home"));
        let fake = Fake::new(&s);
        fake.fail_write.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        destination_aborted_after_its_seal(&s, true);
        // Another volume in the same state: sealed, its session aborted.
        s.w.conn
            .execute_batch(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status, sealed_at, uuid)
                 VALUES ('WAITS', 'lto', 'd', 'LTO-6', 2500000000000, 'initialized',
                         datetime('now', '-1 day'), 'uuid-waits');",
            )
            .unwrap();
        let id_of = |label: &str| -> i64 {
            s.w.conn
                .query_row("SELECT id FROM volumes WHERE label = ?1", [label], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        s.w.conn
            .execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'aborted')",
                params![
                    s.keepsake.stage_set_id,
                    s.keepsake.snapshot_id,
                    id_of("WAITS")
                ],
            )
            .unwrap();
        let sessions: Vec<std::path::PathBuf> = ["NEW", "WAITS"]
            .iter()
            .map(|label| {
                let dir = std::path::Path::new(&s.w.config.staging.directory)
                    .join("sessions")
                    .join(format!("{label}-uuid"));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(crate::volume::build::LAYOUT_SIDECAR), b"{}").unwrap();
                s.w.conn
                    .execute(
                        "UPDATE writes SET session_dir = ?1 WHERE volume_id = ?2",
                        params![dir.to_str().unwrap(), id_of(label)],
                    )
                    .unwrap();
                s.w.conn
                    .execute(
                        "INSERT INTO events (timestamp, entity_type, entity_id, entity_label,
                                             action)
                         VALUES (datetime('now', '-30 minutes'), 'volume', ?1, ?2,
                                 'write_aborted')",
                        params![id_of(label), label],
                    )
                    .unwrap();
                dir
            })
            .collect();
        let staged = |c: &Connection| -> i64 {
            scalar(
                c,
                "SELECT COUNT(*) FROM stage_sets ss
                   JOIN pending_rewrite_sets p ON p.stage_set_id = ss.id
                  WHERE ss.status = 'staged'",
            )
        };
        let releases = |msg: &str| -> Vec<String> {
            named_commands(msg, &[])
                .into_iter()
                .filter(|c| c.starts_with("tapectl stage clean"))
                .collect()
        };
        let expected = [
            "tapectl stage clean --unit keepsake --version 1 --force",
            "tapectl stage clean --unit docs --version 1 --force",
        ];

        // No copy elsewhere yet: the write onto another cartridge comes
        // first, and the release it names for afterwards does nothing now.
        let msg = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        assert_eq!(releases(&msg), expected, "{msg}");
        let write = msg.find("tapectl volume write <LABEL> --init --full-confirm");
        let release = msg.find("tapectl stage clean --unit");
        assert!(
            write.is_some() && write < release,
            "the write and its readback, then the release: {msg}"
        );
        assert!(msg.contains("and not before"), "{msg}");
        assert!(msg.contains("can still finish on this cartridge"), "{msg}");
        // Review 2 of r31-a: the caution stands before the commands it
        // cautions, for a reader who types as they read.
        let caution = msg.find("removes the kept session of every volume");
        assert!(caution.is_some() && caution < release, "{msg}");
        for says in [
            "removes the kept session of every volume still waiting to be re-confirmed, \"NEW\" \
             included",
            "below its copy floor",
            "free no set and still remove those sessions",
        ] {
            assert!(msg.contains(says), "{says:?} in: {msg}");
        }
        // The bare `stage clean` it sends the reader to keeps both sessions.
        run_stage_command("tapectl stage clean", &s.w.conn, &paths, &s.w.config).unwrap();
        assert!(sessions.iter().all(|d| d.is_dir()), "{sessions:?}");
        for command in releases(&msg) {
            run_stage_command(&command, &s.w.conn, &paths, &s.w.config).unwrap();
        }
        assert_eq!(staged(&s.w.conn), 2, "held: `--force` releases no set");
        assert_eq!(holds(&s.w.conn).unwrap().len(), 2);
        assert!(
            sessions.iter().all(|d| !d.exists()),
            "and it removed both kept sessions: {sessions:?}"
        );
        for label in ["NEW", "WAITS"] {
            assert!(
                !crate::volume::session::aborted_session_layout_on_disk(&s.w.conn, id_of(label))
                    .unwrap(),
                "{label} can no longer be re-confirmed"
            );
        }
        // What is lost is the shorter way, not the data: the write elsewhere
        // is still named, and is followed below.
        let msg = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("it cannot finish on this cartridge"), "{msg}");

        // The write onto another cartridge, read back in full.
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        copy_elsewhere(&s, &s.docs, &[3], true, "OTHER-B");
        let err = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, TapectlError::WriteInterrupted(_)), "{msg}");
        assert!(
            !msg.contains("which says what it keeps and why"),
            "a bare `stage clean` says nothing of these sets: {msg}"
        );
        assert_eq!(releases(&msg), expected, "{msg}");
        let caution = msg.find("removes the kept session of every volume");
        assert!(
            caution.is_some() && caution < msg.find("tapectl stage clean --unit"),
            "the caution, then the releases: {msg}"
        );
        for named in named_commands(&msg, &[]) {
            assert_parses(&named);
        }

        // The defect: the bare release, scoped or not, keeps both sets, and
        // `--resume` is where it was.
        run_stage_command("tapectl stage clean", &s.w.conn, &paths, &s.w.config).unwrap();
        run_stage_command(
            "tapectl stage clean --unit keepsake --unit docs",
            &s.w.conn,
            &paths,
            &s.w.config,
        )
        .unwrap();
        assert_eq!(staged(&s.w.conn), 2, "a bare `stage clean` keeps them");
        assert_eq!(
            resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
                .unwrap_err()
                .to_string(),
            msg
        );

        // What is printed, run as printed, ends where the text says.
        for command in releases(&msg) {
            run_stage_command(&command, &s.w.conn, &paths, &s.w.config).unwrap();
        }
        assert_eq!(staged(&s.w.conn), 0, "each named release released its set");
        assert!(staged_files(&s.w.config).is_empty());
        let close = named_commands(&msg, &[])
            .into_iter()
            .find(|c| c.starts_with("tapectl volume rewrite --resume"))
            .expect(&msg);
        assert_eq!(close, "tapectl volume rewrite --resume NEW");
        let before = fake.calls().len();
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert!(report.closed_without_writing.is_some(), "{report:?}");
        assert_eq!(fake.calls().len(), before, "no drive step ran");
        let outcome: String = scalar(&s.w.conn, "SELECT outcome FROM pending_rewrites");
        assert_eq!(outcome, "abandoned");
    }

    /// Review 16 S1: a destination whose session was aborted after its seal
    /// can still finish the rewrite when `volume resume` could re-confirm it.
    /// The refusal names that route in its order (the verify unless one has
    /// passed since the abort, `volume resume`, then `--resume`), and the
    /// last step is followed: with the catalog as a passing re-confirm
    /// leaves it, `--resume` closes the rewrite as written, no drive step
    /// run. With the frozen layout gone the route is not named.
    #[test]
    fn an_aborted_sealed_destination_names_the_reconfirm_route_and_resume_finishes_after_it() {
        use crate::cli::remedy_commands::{assert_parses, named_commands};
        for quarantined in [false, true] {
            let s = scene(1);
            let fake = Fake::new(&s);
            fake.fail_write.set(true);
            let mut o = opts("SRC", "NEW");
            o.only_copy_on_staging = Some("SRC");
            rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
            destination_aborted_after_its_seal(&s, quarantined);
            let c = &s.w.conn;
            let new: i64 = scalar(c, "SELECT id FROM volumes WHERE label = 'NEW'");
            let session = s.w._tmp.path().join("session-new");
            std::fs::create_dir_all(&session).unwrap();
            let layout = session.join(crate::volume::build::LAYOUT_SIDECAR);
            std::fs::write(&layout, b"{}").unwrap();
            c.execute(
                "UPDATE writes SET session_dir = ?1 WHERE volume_id = ?2",
                params![session.to_str().unwrap(), new],
            )
            .unwrap();
            c.execute(
                "INSERT INTO events (timestamp, entity_type, entity_id, entity_label, action)
                 VALUES (datetime('now', '-30 minutes'), 'volume', ?1, 'NEW', 'write_aborted')",
                params![new],
            )
            .unwrap();
            let route = |msg: &str| -> Vec<String> {
                named_commands(msg, &[])
                    .into_iter()
                    .filter(|c| {
                        c.starts_with("tapectl volume verify")
                            || c.starts_with("tapectl volume resume")
                            || c.starts_with("tapectl volume rewrite")
                    })
                    .collect()
            };

            // No verify since the abort: the verify, the resume, `--resume`.
            let err = resume(c, &s.w.config, &fake, "NEW", false).unwrap_err();
            let msg = err.to_string();
            assert!(matches!(err, TapectlError::WriteInterrupted(_)), "{msg}");
            assert!(
                !msg.contains("cannot finish on this cartridge"),
                "quarantined={quarantined}: {msg}"
            );
            assert_eq!(
                route(&msg)[..3],
                [
                    "tapectl volume verify NEW",
                    "tapectl volume resume NEW",
                    "tapectl volume rewrite --resume NEW"
                ],
                "quarantined={quarantined}: {msg}"
            );
            assert!(
                msg.contains("tapectl volume write <LABEL> --init --full-confirm"),
                "the other way stays named: {msg}"
            );
            for named in named_commands(&msg, &[]) {
                assert_parses(&named);
            }

            // The layout gone: no verify brings a re-confirm back (WP-8), so
            // the route is not named.
            std::fs::rename(&layout, session.join("moved-away")).unwrap();
            let gone = resume(c, &s.w.config, &fake, "NEW", false)
                .unwrap_err()
                .to_string();
            assert!(gone.contains("cannot finish on this cartridge"), "{gone}");
            assert!(!gone.contains("tapectl volume resume"), "{gone}");
            std::fs::rename(session.join("moved-away"), &layout).unwrap();

            // The verify passed (and cleared the condition): the resume is
            // next, with no verify before it.
            c.execute(
                "INSERT INTO verification_sessions
                     (volume_id, started_at, completed_at, verify_type, outcome)
                 VALUES (?1, datetime('now', '-10 minutes'), datetime('now', '-5 minutes'),
                         'full', 'passed')",
                params![new],
            )
            .unwrap();
            c.execute(
                "UPDATE volumes SET observed_condition = 'ok' WHERE id = ?1",
                params![new],
            )
            .unwrap();
            assert!(crate::volume::session::resume_would_reconfirm(c, new).unwrap());
            let msg = resume(c, &s.w.config, &fake, "NEW", false)
                .unwrap_err()
                .to_string();
            assert_eq!(
                route(&msg)[..2],
                [
                    "tapectl volume resume NEW",
                    "tapectl volume rewrite --resume NEW"
                ],
                "{msg}"
            );
            assert!(msg.contains("A passing full verify is recorded"), "{msg}");

            // What a passing re-confirm records (`volume resume`: the rows
            // `completed`, read back in full, the volume `sealed`); then the
            // last command of the route, run.
            c.execute(
                "UPDATE writes SET status = 'completed', write_verified = 1 WHERE volume_id = ?1",
                params![new],
            )
            .unwrap();
            c.execute(
                "UPDATE volumes SET status = 'sealed' WHERE id = ?1",
                params![new],
            )
            .unwrap();
            let before = fake.calls().len();
            let report = resume(c, &s.w.config, &fake, "NEW", false).unwrap();
            assert!(report.closed_without_writing.is_none(), "{report:?}");
            assert_eq!(fake.calls().len(), before, "nothing was written");
            let outcome: String = scalar(c, "SELECT outcome FROM pending_rewrites");
            assert_eq!(outcome, "completed");
            assert!(holds(c).unwrap().is_empty());
        }
    }

    /// Review 16 S2: a rewrite closed without writing after its init leaves
    /// the destination volume on the cartridge, and `volume init` refuses a
    /// cartridge whose volume the catalog still holds. The reason names the
    /// retire and the erase before the init, and the retire it names goes
    /// through, leaving the cartridge owed its erase.
    #[test]
    fn a_rewrite_closed_after_its_init_names_the_retire_and_the_erase_before_the_init() {
        use crate::cli::remedy_commands::{assert_parses, named_commands, run_stage_command};
        let s = scene(1);
        let paths = crate::config::TapectlPaths::new(s.w._tmp.path().join("home"));
        let fake = Fake::new(&s);
        fake.fail_write.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        destination_aborted_after_its_seal(&s, true);
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        copy_elsewhere(&s, &s.docs, &[3], true, "OTHER-B");
        let msg = resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string();
        for command in named_commands(&msg, &[])
            .iter()
            .filter(|c| c.starts_with("tapectl stage clean"))
        {
            run_stage_command(command, &s.w.conn, &paths, &s.w.config).unwrap();
        }
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        let said = report.closed_without_writing.expect("closed, not written");
        let at = |what: &str| said.find(what).unwrap_or_else(|| panic!("{what}: {said}"));
        let retire = at("`tapectl volume retire NEW`");
        let erase = at("`tapectl cartridge erase`");
        let init = at("`tapectl volume init <LABEL>`");
        assert!(retire < erase && erase < init, "in that order: {said}");
        assert!(!said.contains("a normal write reuse it"), "{said}");
        for named in named_commands(&said, &[]) {
            assert_parses(&named);
        }
        // The retire it names, in the state it is named in.
        crate::cli::volume::retire::volume_retire(
            &s.w.conn,
            &s.w.config,
            "NEW",
            crate::cli::Globals {
                yes: true,
                ..crate::cli::Globals::default()
            },
        )
        .expect("the retire the reason names goes through");
        assert_eq!(volume_status(&s.w.conn, "NEW"), "retired");
        let cartridge: String = scalar(
            &s.w.conn,
            "SELECT c.status FROM cartridges c
               JOIN cartridge_volumes cv ON cv.cartridge_id = c.id
               JOIN volumes v ON v.id = cv.volume_id
              WHERE v.label = 'NEW' AND cv.unmounted_at IS NULL",
        );
        assert_eq!(
            cartridge, "pending_erase",
            "owed its erase, as the reason says"
        );
    }

    /// The hold lifted elsewhere: `--resume` has nothing to write and says
    /// where the data is, rather than failing forever.
    #[test]
    fn resume_closes_a_rewrite_whose_slices_were_released_because_a_copy_exists_elsewhere() {
        use crate::staging::clean::{clean_staging, CleanScope};
        // Shape (a): a copies-elsewhere rewrite fails at the init; the other
        // copy is fully read back, so `stage clean` releases the slices.
        let s = scene(1);
        copy_elsewhere(&s, &s.keepsake, &[1, 2], true, "OTHER-A");
        copy_elsewhere(&s, &s.docs, &[3], true, "OTHER-B");
        let fake = Fake::new(&s);
        fake.fail_init.set(true);
        rewrite(&s.w.conn, &s.w.config, &fake, &opts("SRC", "NEW")).unwrap_err();
        assert!(
            holds(&s.w.conn).unwrap().is_empty(),
            "a fully read back copy exists: nothing is held"
        );
        let report = clean_staging(&s.w.conn, &s.w.config, false, CleanScope::Whole).unwrap();
        assert_eq!(
            report.sets_cleaned, 2,
            "released: they are not the only copy"
        );

        fake.fail_init.set(false);
        let before = fake.calls().len();
        let report = resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        let said = report.closed_without_writing.expect("closed, not written");
        assert!(
            said.contains("OTHER-A") && said.contains("OTHER-B") && said.contains("erased"),
            "{said}"
        );
        assert_eq!(fake.calls().len(), before, "no drive step ran");
        let outcome: String = scalar(&s.w.conn, "SELECT outcome FROM pending_rewrites");
        assert_eq!(outcome, "abandoned");
        assert_eq!(events_of(&s.w.conn, "rewrite_abandoned"), 1);
        // The record is closed: the label is free again for a later rewrite.
        assert!(resume(&s.w.conn, &s.w.config, &fake, "NEW", false)
            .unwrap_err()
            .to_string()
            .contains("no unfinished rewrite"));
    }

    /// `--with-staged` is the first run's decision and `--resume` keeps it.
    #[test]
    fn resume_writes_what_the_first_run_meant_with_staged_included() {
        let s = scene(1);
        let extra = add_version(&s.w, "extra", 1, "current", &data("extra", 1));
        s.w.conn
            .execute(
                "UPDATE stage_sets SET status = 'staged' WHERE id = ?1",
                params![extra.stage_set_id],
            )
            .unwrap();
        let fake = Fake::new(&s);
        fake.fail_write.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        o.with_staged = true;
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        assert_eq!(*fake.written_scope.borrow(), None);
        let with: bool = scalar(&s.w.conn, "SELECT with_staged FROM pending_rewrites");
        assert!(with);

        fake.fail_write.set(false);
        *fake.written_scope.borrow_mut() = Some(vec![]);
        resume(&s.w.conn, &s.w.config, &fake, "NEW", false).unwrap();
        assert_eq!(
            *fake.written_scope.borrow(),
            None,
            "the resume wrote every staged set, as the first run asked"
        );
    }

    /// `--dry-run` is the plan alone: the same catalog-only function the real
    /// run starts with, and not one row changes (no record, no event, no
    /// staging, no volume status).
    #[test]
    fn a_dry_run_plan_changes_nothing() {
        let s = scene(1);
        let snapshot = |c: &Connection| -> Vec<i64> {
            [
                "SELECT COUNT(*) FROM events",
                "SELECT COUNT(*) FROM pending_rewrites",
                "SELECT COUNT(*) FROM pending_rewrite_sets",
                "SELECT COUNT(*) FROM volumes",
                "SELECT COUNT(*) FROM cartridge_volumes",
                "SELECT COUNT(*) FROM stage_slices WHERE staging_path IS NOT NULL",
                "SELECT COUNT(*) FROM stage_sets WHERE status = 'staged'",
                "SELECT COUNT(*) FROM cartridge_contacts",
            ]
            .iter()
            .map(|q| scalar::<i64>(c, q))
            .collect()
        };
        let before = snapshot(&s.w.conn);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = None;
        let plan = plan(&s.w.conn, &s.w.config, &o).expect("a dry run is a plan, not a refusal");
        assert!(plan.needs_typed_consent());
        assert_eq!(snapshot(&s.w.conn), before);
        assert!(staged_files(&s.w.config).is_empty());
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
    }

    /// The capacity gate runs BEFORE the retire. A volume whose files (the
    /// envelopes, the index, catalog.db, their backups, padding) do not fit
    /// the cartridge beside the live slices is refused with the numbers, the
    /// source untouched, staging put back and the hold closed -- not found
    /// out by the write after the erase.
    #[test]
    fn a_capacity_refusal_names_the_numbers_and_changes_nothing() {
        let s = scene(1);
        let fake = Fake::new(&s);
        let numbers = write::CapacityNumbers {
            staged: 3_000_000,
            generated: 9_000_000,
            margin: 1_572_864,
            reserve: 52_428_800,
            available: 10_000_000,
        };
        fake.capacity_refusal.set(Some(numbers));
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let msg = rewrite(&s.w.conn, &s.w.config, &fake, &o)
            .unwrap_err()
            .to_string();

        assert!(msg.contains("volume rewrite refused"), "{msg}");
        assert!(msg.contains("would not fit its cartridge"), "{msg}");
        for figure in [
            "2.9 MiB", "8.6 MiB", "1.5 MiB", "50.0 MiB", "62.9 MiB", "9.5 MiB",
        ] {
            assert!(msg.contains(figure), "names {figure}: {msg}");
        }
        assert!(msg.contains("Nothing destructive was done"), "{msg}");
        // Nothing was retired, erased or initialised; staging is as found.
        assert_eq!(fake.calls(), ["read"]);
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        assert_eq!(
            scalar::<i64>(
                &s.w.conn,
                "SELECT COUNT(*) FROM volumes WHERE label = 'NEW'"
            ),
            0,
            "no volume was initialised"
        );
        assert!(staged_files(&s.w.config).is_empty());
        for v in [&s.keepsake, &s.docs] {
            assert_eq!(set_status(&s.w.conn, v.stage_set_id), "cleaned");
        }
        assert!(holds(&s.w.conn).unwrap().is_empty());
        let outcome: String = scalar(&s.w.conn, "SELECT outcome FROM pending_rewrites");
        assert_eq!(outcome, "abandoned");
        assert_eq!(events_of(&s.w.conn, "retired"), 0);
        assert_eq!(events_of(&s.w.conn, "rewrite_capacity_checked"), 0);
    }

    /// A passing rehearsal is recorded, with its figures, before the retire.
    #[test]
    fn a_passing_capacity_rehearsal_is_recorded_with_its_figures() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.capacity.set(Some(write::CapacityNumbers {
            staged: 1_000,
            generated: 2_000,
            margin: 300,
            reserve: 40,
            available: 99_999,
        }));
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        let d: String = scalar(
            &s.w.conn,
            "SELECT details FROM events WHERE action = 'rewrite_capacity_checked'",
        );
        assert!(
            d.contains("\"staged_bytes\":1000")
                && d.contains("\"generated_bytes\":2000")
                && d.contains("\"margin_bytes\":300")
                && d.contains("\"available_bytes\":99999"),
            "{d}"
        );
        // Recorded before the retire.
        let order: Vec<String> = s
            .w
            .conn
            .prepare(
                "SELECT action FROM events WHERE action IN ('rewrite_capacity_checked', 'retired')
                 ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(order, ["rewrite_capacity_checked", "retired"]);
    }

    /// The expected volume the rehearsal is told about is the source's
    /// generation and the capacity `volume init` will decide for the cartridge
    /// -- the lesser of the source's and what the drive's override or the
    /// cartridge row now says.
    #[test]
    fn the_rehearsal_is_told_the_capacity_init_will_decide() {
        let s = scene(1);
        // The cartridge row now says less than the source's init decided.
        s.w.conn
            .execute("UPDATE cartridges SET nominal_capacity = 50000000", [])
            .unwrap();
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let p = plan(&s.w.conn, &s.w.config, &o).unwrap();
        assert_eq!(p.media_type, "LTO-6");
        assert_eq!(p.planned_capacity, 50_000_000, "the lesser figure");
        let fake = Fake::new(&s);
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert_eq!(
            fake.asked.borrow()[1],
            "write_preflight NEW scoped LTO-6 50000000"
        );
    }

    // ── #537: an erase the catalog never recorded, then `--resume` ──

    /// The drive of [`Fake`], except the erase and the init, which are the
    /// REAL `cartridge erase` and the REAL `volume init` over one in-memory
    /// tape, the chip answering [`SERIAL`]. The first erase is what a killed
    /// process, or a record that failed, leaves: the tape erased (File 0
    /// EMPTY) and nothing recorded, the warning the real erase then prints.
    struct RealEraseAndInit<'a> {
        fake: Fake<'a>,
        tape: crate::tape::fake::FakeTape,
        erases: Cell<usize>,
    }

    const REAL_BS: usize = 4096;

    fn chip_reading() -> crate::tape::media_detect::Detected {
        crate::tape::media_detect::Detected {
            generation: Some(crate::media::Generation::Lto6),
            code: Some(0x5a),
            source: crate::tape::media_detect::DetectSource::MamMedium,
            mam: crate::tape::mam::MamInfo {
                serial: Some(SERIAL.into()),
                load_count: Some(3),
                manufacturer: Some("TESTCO".into()),
                ..crate::tape::mam::MamInfo::default()
            },
            capture: crate::tape::mam::MamCapture::default(),
        }
    }

    impl RewriteSteps for RealEraseAndInit<'_> {
        fn device(&self) -> &str {
            self.fake.device()
        }
        fn host_preflight(&self, what: &str) -> Result<()> {
            self.fake.host_preflight(what)
        }
        fn write_preflight(
            &self,
            expected: &ExpectedVolume,
            only: Option<&[i64]>,
        ) -> Result<Option<write::CapacityNumbers>> {
            self.fake.write_preflight(expected, only)
        }
        fn read(&self, source: &str) -> Result<CompactReadReport> {
            self.fake.read(source)
        }
        fn erase(
            &self,
            confirm_label: &str,
            cartridge_serial: Option<&str>,
        ) -> Result<EraseReport> {
            self.fake
                .log
                .borrow_mut()
                .push(format!("erase {confirm_label}"));
            self.erases.set(self.erases.get() + 1);
            if self.erases.get() == 1 {
                // Erased on the tape; the record never made.
                self.tape.state().files = vec![Vec::new()];
                let mut report = erase_report(SERIAL);
                report.recorded = None;
                report.warnings.push(
                    "warning: the tape is erased and verified, but recording it in the catalog \
                     did not finish"
                        .into(),
                );
                return Ok(report);
            }
            let _drive = crate::store::injected::InjectedDrive::install(&self.tape);
            let mut chip = chip_reading;
            let mut slot = crate::tape::contact::ContactSlot::empty();
            let r = crate::volume::erase::erase_with(
                &self.fake.w.conn,
                &self.fake.w.config,
                DEVICE,
                crate::volume::erase::EraseOptions {
                    mode: crate::store::EraseMode::Short,
                    confirm_label: Some(confirm_label),
                    cartridge_serial,
                    dry_run: false,
                    block_size: REAL_BS,
                },
                &mut slot,
                &mut chip,
            );
            slot.finish_result(r)
        }
        fn init(&self, label: &str) -> Result<Initialized> {
            self.fake.log.borrow_mut().push(format!("init {label}"));
            let _drive = crate::store::injected::InjectedDrive::install(&self.tape);
            let config = &self.fake.w.config;
            let backend = crate::config::resolve_lto_backend(config, Some(DEVICE))?;
            let drive_gen = backend.native_generation()?;
            let det = chip_reading();
            let mut slot = crate::tape::contact::ContactSlot::empty();
            let contact = slot.open(
                &self.fake.w.conn,
                config,
                Operation::VolumeInit,
                DEVICE,
                None,
                Medium::Observed {
                    backend,
                    mam: &det.mam,
                },
            );
            // No `--force`, as `DriveRewriteSteps::init`.
            let r = write::volume_init_in_contact(
                &self.fake.w.conn,
                label,
                DEVICE,
                REAL_BS,
                false,
                None,
                write::CartridgeNaming::default(),
                backend,
                drive_gen,
                &det,
                contact,
                write::ContactStore::Device,
            );
            slot.finish_result(r)
        }
        fn write(&self, label: &str, only: Option<&[i64]>) -> Result<()> {
            self.fake.write(label, only)
        }
        fn resume_write(&self, label: &str) -> Result<()> {
            self.fake.resume_write(label)
        }
        fn chip_serial(&self) -> Option<String> {
            self.fake.chip_serial()
        }
    }

    /// #537: the tape was erased and the catalog never recorded it (the
    /// process killed between the erase and its record, or the record
    /// failed). The rewrite stops naming `--resume`; the resume finds the
    /// tape EMPTY with the source still `retired`, and must not loop: the
    /// real erase runs again (the rewrite gives the chip serial it recorded,
    /// the word for a tape with no label), reads back and records, and the
    /// real init takes that record as its proof without `--force`, so the
    /// resume reaches the rewritten volume.
    #[test]
    fn a_resume_after_an_erase_the_catalog_never_recorded_records_it_and_finishes() {
        let s = scene(1);
        let steps = RealEraseAndInit {
            fake: Fake::new(&s),
            tape: crate::tape::fake::FakeTape::with_files(
                vec![b"SRC's File 0, then its slices".to_vec()],
                REAL_BS,
            ),
            erases: Cell::new(0),
        };
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        let err = rewrite(&s.w.conn, &s.w.config, &steps, &o).unwrap_err();
        assert!(err.to_string().contains("--resume NEW"), "{err}");
        assert_eq!(volume_status(&s.w.conn, "SRC"), "retired");

        let report = resume(&s.w.conn, &s.w.config, &steps, "NEW", false)
            .expect("the resume records the erase and finishes");
        assert!(report.resumed);
        assert_eq!(volume_status(&s.w.conn, "SRC"), "erased");
        assert_eq!(volume_status(&s.w.conn, "NEW"), "sealed");
        assert!(holds(&s.w.conn).unwrap().is_empty());
        let created: String = scalar(
            &s.w.conn,
            "SELECT details FROM events WHERE action = 'created' AND entity_label = 'NEW'",
        );
        assert!(
            created.contains("verified_erase"),
            "the init took the erase's record as its proof: {created}"
        );
    }

    /// #537's open question, traced: `cartridge mark-erased` accepts the
    /// source a rewrite has retired, still mounted on its `pending_erase`
    /// cartridge, unattended and without a flag (the floor sees no copy on a
    /// retired volume, and `pending_erase` asks no consent). It records no
    /// verified erase, so the rewrite's own init would then need `--force`:
    /// the way out a resume takes is the erase again, as above.
    #[test]
    fn mark_erased_accepts_a_retired_still_mounted_source() {
        let s = scene(1);
        let fake = Fake::new(&s);
        fake.fail_erase.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        assert_eq!(volume_status(&s.w.conn, "SRC"), "retired");
        assert_eq!(
            scalar::<String>(&s.w.conn, "SELECT status FROM cartridges"),
            "pending_erase"
        );
        assert_eq!(
            scalar::<i64>(
                &s.w.conn,
                "SELECT COUNT(*) FROM cartridge_volumes WHERE unmounted_at IS NULL"
            ),
            1
        );
        crate::cli::cartridge::cartridge_mark_erased(
            &s.w.conn,
            &crate::config::Config::default(),
            "CART-1",
            false,
            crate::cli::Globals::default(),
        )
        .expect("accepted");
        assert_eq!(volume_status(&s.w.conn, "SRC"), "erased");
    }

    /// #537's concern, settled: a rewrite killed after `compact-read`
    /// promoted the sets (the record left at `staged`), then a retry that is
    /// refused before the erase. The retry's "put staging back" must not
    /// leave a set `staged` with no slice files: that set was released
    /// before the killed run, its copy is the untouched source.
    #[test]
    fn a_refused_retry_after_a_killed_rewrite_leaves_no_set_staged_without_its_files() {
        let s = scene(1);
        let fake = Fake::new(&s);
        // The killed run: the read promoted the sets and the record exists.
        let read = fake.read("SRC").unwrap();
        insert_pending(
            &s.w.conn,
            s.src,
            "NEW",
            Some(SERIAL),
            Consent::TypedFlag,
            false,
            &read.staged_sets,
        )
        .unwrap();
        // The retry, refused after its read and before anything destructive.
        fake.fail_write_preflight.set(true);
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap_err();
        assert_eq!(volume_status(&s.w.conn, "SRC"), "sealed");
        let staged_without_files: Vec<(i64, Option<String>)> =
            s.w.conn
                .prepare(
                    "SELECT ss.id, sl.staging_path FROM stage_sets ss
                 JOIN stage_slices sl ON sl.stage_set_id = ss.id
                 WHERE ss.status = 'staged'",
                )
                .unwrap()
                .query_map([], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .into_iter()
                .filter(|(_, p)| p.as_ref().is_none_or(|p| !Path::new(p).exists()))
                .collect();
        assert!(
            staged_without_files.is_empty(),
            "sets left `staged` with no slice file: {staged_without_files:?}"
        );
        for v in [&s.keepsake, &s.docs] {
            assert_eq!(set_status(&s.w.conn, v.stage_set_id), "cleaned");
        }
    }

    /// A-1 (#613): every slice the read staged is synced, with its directory
    /// entry, before the erase takes the source's copy away. A power loss in
    /// writeback after the erase must not leave the only copy short.
    #[test]
    fn every_staged_slice_is_synced_before_the_erase() {
        let s = scene(1);
        let fake = Fake::new(&s);
        crate::staging::durability::take();
        let mut o = opts("SRC", "NEW");
        o.only_copy_on_staging = Some("SRC");
        rewrite(&s.w.conn, &s.w.config, &fake, &o).unwrap();
        assert_eq!(fake.calls(), ["read", "erase SRC", "init NEW", "write NEW"]);

        let (staged, at_erase) = fake.durable.take();
        assert_eq!(staged.len(), 3, "keepsake's two slices and docs' one");
        for path in &staged {
            assert!(
                at_erase.contains(&crate::staging::durability::Event::Synced(path.clone())),
                "{} was not synced before the erase; synced then: {at_erase:?}",
                path.display()
            );
        }
    }
}

/// ADR-0012 item 356 (Q76), finding U3: a busy catalog is not "volume not
/// found" at the rewrite's source lookup.
#[cfg(test)]
mod busy_lookup_tests {
    use super::*;

    #[test]
    fn a_busy_catalog_is_not_a_missing_source_volume() {
        let (_dir, _writer, conn) = crate::cli::busy_catalog::pair();
        let opts = RewriteOptions {
            source: "L6-0001",
            destination: "L6-0002",
            device: "/dev/null",
            only_copy_on_staging: None,
            assume_yes: false,
            with_staged: false,
            keep_staging: false,
        };
        let err = plan(&conn, &Config::default(), &opts).expect_err("an error");
        crate::cli::busy_catalog::assert_busy(&err);
    }
}
