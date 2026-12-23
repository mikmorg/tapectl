//! The post-command health sweep every contact takes (ADR-0013's
//! 2026-09-23 amendment): one log-page sweep, its journal rows, the
//! `health_logs` row and the drive attached to the contact. Moved here
//! verbatim from `volume/write.rs` (ADR-0012 item 343, candidate 7), to sit
//! beside the contact it reads for.

use rusqlite::Connection;
use tracing::warn;

use crate::config::{Config, LtoBackendConfig};
use crate::db::busy::{self, BusyPolicy};
use crate::tape::contact::{self, Operation};
use crate::tape::drive_identity;
use crate::tape::health;
use crate::tape::log_pages;

/// The tracing target these events carried in `volume/write.rs`, kept so a
/// log filter or a reader of the log finds them where it always did: the
/// move is not a change in what the log says (ADR-0012 item 343).
const LOG_TARGET: &str = "tapectl::volume::write";

/// Best-effort sg_logs health collection. Never lets a collection failure
/// shadow the session's real outcome (matching v1: always attempted, its own
/// errors only logged).
///
/// `operation` is the caller's own word for what it was doing, threaded
/// through rather than hardcoded because several different commands land
/// here. Issue #295 threaded it; migration 021 (issue #296) dropped the CHECK
/// that had been forcing `volume resume` to call itself `write`. No call
/// site passes it any more: the contact runner passes the site's or the
/// slot's [`Operation::reading`] (contact.rs), which is
/// [`health::Reading::Resume`] for `volume resume` and
/// [`health::Reading::Init`] for `volume init` (issue #339; ADR-0012 item 343).
///
/// `trigger` is the COMMAND, verbatim — the `cartridge_contacts.operation`
/// vocabulary — which every `log_page_journal` row records (issue #298). A
/// different list from `operation`'s reading kind; neither stands in for the
/// other.
///
/// `contact_id` is the contact the caller's guard opened (issue #296): the
/// reading names it, and the drive this collection identifies is attached to
/// it — see [`record_health_and_drive`].
///
/// LENIENT by construction, which is what lets the read paths share it
/// (issue #320): a device no configured backend claims — the DR machine
/// with keys and no `drive add` — gets a warning and nothing else. No
/// sweep, no row, and never an error, so a restore cannot fail on its
/// health reading.
///
/// `probe` is the test seam (issue #320): the contact runner builds it
/// from the site's or the slot's injected log source and identity, and
/// with neither (every production contact) it asks the drive.
///
/// `session_id` names the `verification_sessions` row a reading belongs to
/// (`volume verify`'s, issue #295), `None` everywhere else. The return says
/// whether a backend claimed the device ([`Swept::Taken`]) or the note above
/// was all there was ([`Swept::Unattributed`]): the contact runner's
/// after-sweep steps are told which (ADR-0012 item 343).
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_health_best_effort(
    conn: &Connection,
    config: &Config,
    device: &str,
    volume_id: Option<i64>,
    contact_id: Option<i64>,
    session_id: Option<i64>,
    operation: health::Reading,
    trigger: Operation,
    probe: HealthProbe<'_, '_>,
) -> Swept {
    match health_backend(config, device) {
        Ok(bk) => {
            collect_and_record_health(
                conn, bk, volume_id, contact_id, session_id, operation, trigger, probe,
            );
            Swept::Taken
        }
        Err(unattributed) => {
            note_unattributed(operation, &unattributed);
            // Review 15 delta w1-tape-2: a backend that claims the device
            // but fails #329's pairing check is configured, not missing.
            if configured_backend(config, device).is_some() {
                Swept::Unpaired(unattributed)
            } else {
                Swept::Unattributed
            }
        }
    }
}

/// What a contact's one sweep did, for the steps that follow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Swept {
    /// A configured backend claimed the device and the sweep was taken
    /// (whatever it read: a failed page is still a sweep).
    Taken,
    /// No backend claimed the device: nothing was read and nothing
    /// recorded, and [`note_unattributed`] has already said so.
    Unattributed,
    /// A configured backend claimed the device but its `device_sg` failed
    /// #329's pairing check (undeclared and underivable, or proven another
    /// drive's), so nothing was read and nothing recorded: why, as
    /// [`note_unattributed`] said it (review 15 delta w1-tape-2).
    Unpaired(String),
}

/// Say that a contact's drive matched no configured `[[backends.lto]]`
/// entry (ADR-0012 item 220): a warning only where a write needs the
/// drive's config — a write, resume, init, erase or eject — and a debug
/// line on the read and heir paths (`restore`, `catalog rebuild`, `volume
/// read-slices`, `volume verify`), which run with no config by design (the
/// DR machine with keys and no `drive add`, ADR-0005). An heir saw it twice,
/// as a raw tracing line, on a restore that needed nothing from it.
///
/// **Why `volume verify` alone also says it on its report** (issue #650 D6,
/// ADR-0012 item 345). Item 220 ruled out the raw tracing line on the read
/// paths, not the fact: its own fix kept verify's `note:` (and
/// `drive_health_note` in `--json`, issue #187) and made only the line
/// debug. The note follows what a read path's report holds of its sweep.
/// A full verify records its evidence from the sweep, namely the read-error
/// rates `read_errors::record_for_verify` takes from page 0x03 against its
/// verification session (issue #421). With no backend that record is
/// missing, and the report says so. Restore, raw-volume, read-slices,
/// compact-read, identify and catalog rebuild keep nothing from their sweep
/// in what they report. Their sweep is the contact's bookkeeping, and a
/// missing one changes nothing they say, so they keep the debug line and no
/// note. The note is set in one place, verify's `after_sweep`, from
/// [`Swept::Unattributed`], and says the fact once.
pub(super) fn note_unattributed(reading: health::Reading, unattributed: &str) {
    if unattributed_is_debug(reading) {
        tracing::debug!(target: LOG_TARGET, "{unattributed}");
    } else {
        warn!(target: LOG_TARGET, "{unattributed}");
    }
}

/// Whether a contact of this reading kind runs with no drive config by
/// design: the read and heir paths ([`note_unattributed`]).
pub(super) fn unattributed_is_debug(reading: health::Reading) -> bool {
    matches!(reading, health::Reading::Restore | health::Reading::Verify)
}

/// Where a health collection's hardware answers come from. The default —
/// every production path — is the drive itself: `sg_logs` and one INQUIRY on
/// the backend's sg node, and the drive's identity from sysfs / VPD 0x80.
/// A test substitutes a fixture log source and a fixed identity, the same
/// two seams a read path's [`ContactSite`](contact::ContactSite) carries
/// ([`with_log_source`](contact::ContactSite::with_log_source),
/// [`with_drive_identity`](contact::ContactSite::with_drive_identity)).
///
/// Two lifetimes, not one (issue #339): `volume init`'s slot OWNS its
/// injected identity, so the identity borrow is a local one, while the log
/// source is borrowed for the whole contact. One shared lifetime would
/// force the local to outlive the contact, which it cannot.
#[derive(Clone, Copy, Default)]
pub(super) struct HealthProbe<'l, 'i> {
    pub log_source: Option<&'l std::cell::RefCell<dyn log_pages::LogSource + 'l>>,
    pub identity: Option<&'i drive_identity::DriveIdentity>,
}

/// The configured backend a health collection on `device` reads through,
/// or — when none claims it — the warning that says so.
///
/// `Err` is not a failure of the command: a contact happened and the
/// catalog cannot attribute it to a drive (issue #313). It is returned
/// rather than logged here so the "looked and matched nothing" case is
/// assertable by value, distinct from "never looked" — the shape issues
/// #282/#284/#285/#293 were all bitten by.
pub(super) fn health_backend<'a>(
    config: &'a Config,
    device: &str,
) -> std::result::Result<&'a crate::config::LtoBackendConfig, String> {
    health_backend_under(
        config,
        device,
        std::path::Path::new(crate::tape::drive_identity::SCSI_TAPE_SYSFS_ROOT),
    )
}

/// [`health_backend`] under an injectable sysfs `root`, for #329's pairing
/// check (review 15 #48, B5a-2).
pub(super) fn health_backend_under<'a>(
    config: &'a Config,
    device: &str,
    sysfs_root: &std::path::Path,
) -> std::result::Result<&'a crate::config::LtoBackendConfig, String> {
    let backend = configured_backend(config, device).ok_or_else(|| {
        format!(
            "device {device} matched no configured [[backends.lto]] entry; drive health \
             (sg_logs) was not collected and this contact is not attributed to a drive"
        )
    })?;
    // Issue #431 and review 15 #48 (B5a-2): this lookup reaches the backend
    // without `resolve_device`, so it asks #329's pairing check itself: an
    // undeclared, underivable (empty) `device_sg`, or one PROVEN to be
    // another drive, is never swept, as `resolve_device` promises ("this
    // read records no cartridge chip, log pages or drive").
    if let Some(problem) =
        crate::tape::drive_identity::sg_pairing_problem_under(sysfs_root, backend)
    {
        return Err(format!(
            "{problem} Drive health (sg_logs) was not collected and this contact is not \
             attributed to a drive."
        ));
    }
    Ok(backend)
}

/// The configured backend whose `device_tape` is `device`, before any
/// pairing check: the ONE resolver (`config::device_matches`,
/// canonicalizing), the same one `resolve_device` and `ContactGuard::open`
/// use — issue #187 was two lookups of one backend disagreeing on a
/// spelling.
fn configured_backend<'a>(config: &'a Config, device: &str) -> Option<&'a LtoBackendConfig> {
    config
        .backends
        .lto
        .iter()
        .find(|b| crate::config::device_matches(&b.device_tape, device))
}

/// The hardware half of a health reading: ONE log-page sweep
/// ([`log_pages::sweep`] — page 0x00, then every page it lists), one
/// standard INQUIRY for the `raw_log` identity header, and the drive's
/// identity from the backend the caller ALREADY resolved (no second lookup
/// to disagree with the first, #187); then [`record_sweep_and_health`] does
/// every database write.
///
/// Each log page is read at most once here (ADR-0013's read-to-clear
/// hazard, issue #298): the sweep is the ONLY log-page reader, the counters
/// are parsed from its offline decode, and the identity comes from sysfs /
/// VPD 0x80 and an INQUIRY — never from a second `sg_logs` run.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_and_record_health(
    conn: &Connection,
    bk: &crate::config::LtoBackendConfig,
    volume_id: Option<i64>,
    contact_id: Option<i64>,
    session_id: Option<i64>,
    reading: health::Reading,
    trigger: Operation,
    probe: HealthProbe<'_, '_>,
) {
    // An injected source stands in for the drive entirely: no `sg_logs`,
    // and no INQUIRY either (the header is an addition to the record, never
    // a precondition for it).
    let (sweep, header) = match probe.log_source {
        Some(source) => (log_pages::sweep(&mut *source.borrow_mut()), None),
        None => (
            log_pages::sweep(&mut log_pages::SgLogs::new(&bk.device_sg)),
            log_pages::inquiry_header(&bk.device_sg),
        ),
    };
    let identity = match probe.identity {
        Some(identity) => identity.clone(),
        None => drive_identity::read_identity(bk),
    };
    record_sweep_and_health(
        conn,
        HealthSite {
            volume_id,
            contact_id,
            session_id,
            reading,
            trigger,
            device_tape: &bk.device_tape,
        },
        &sweep,
        header.as_deref(),
        identity,
    );
    if let Some(line) = found_line(&sweep, trigger) {
        crate::progress::say(&line);
    }
}

/// The one line a command's own sweep says when it read a raised TapeAlert
/// flag or an uncorrected error (review 17 IO-1); `None` when it read
/// neither, and then the sweep says nothing, as before.
///
/// Until this the sweep journalled what it read and the command told the
/// operator nothing: a write on a drive that had just raised "Hardware A"
/// ended as a clean write. On a drive that clears page 0x2E when it is read
/// the next `drive poll` saw nothing either, so the journal row was the
/// only trace. The rows, the exit code and every `--json` document are as
/// they were; this is a line on stderr and in the session log
/// ([`crate::progress::say`], which `--quiet` does not silence: it silences
/// progress, never a warning).
///
/// Said here, at the one place a contact's sweep is taken, so no command
/// says it for itself. `drive poll` is not a caller: its sweep is
/// [`strict_sweep`], and its report names the same facts on its own lines.
///
/// The flags are named as the poll, the report and the audit name them
/// ([`crate::tape::alert_sightings::journal_flags`]), and the count is the
/// one the `health_logs` row holds. Pages 0x02/0x03 count the tape loaded,
/// so a second command on the same load says the same count again.
fn found_line(sweep: &log_pages::Sweep, trigger: Operation) -> Option<String> {
    let flags: Vec<String> = sweep
        .page(0x2e)
        .map(|c| {
            crate::tape::alert_sightings::journal_flags(c.raw.as_deref(), c.decoded.as_deref()).0
        })
        .unwrap_or_default()
        .into_iter()
        .map(|(n, name)| format!("{n} {name}"))
        .collect();
    let uncorrected = sweep
        .health(None)
        .and_then(|(counters, _)| counters.total_uncorrected)
        .unwrap_or(0);
    let mut found = Vec::new();
    if !flags.is_empty() {
        found.push(format!("TapeAlert raised: {}", flags.join(", ")));
    }
    if uncorrected > 0 {
        found.push(format!(
            "{} on log pages 0x02/0x03",
            crate::render::plural(uncorrected, "uncorrected error", "uncorrected errors")
        ));
    }
    if found.is_empty() {
        return None;
    }
    Some(format!(
        "warning: the drive's health pages, read as this {} ended, show {}. This command's \
         result does not count them; `tapectl report health` shows the reading and what \
         each flag asks of you.",
        trigger.as_str(),
        found.join("; ")
    ))
}

/// Where a health reading was taken — the facts about the CALLER a sweep's
/// rows and its `health_logs` row are attributed with.
pub(super) struct HealthSite<'a> {
    pub volume_id: Option<i64>,
    pub contact_id: Option<i64>,
    pub session_id: Option<i64>,
    pub reading: health::Reading,
    pub trigger: Operation,
    pub device_tape: &'a str,
}

/// Every database write one health collection makes, with no hardware in
/// it (issue #298): journal EVERY page the sweep read, verbatim, against the
/// contact (`log_page_journal`); then the `health_logs` row and the drive via
/// [`record_health_and_drive`], from the sweep's decoded health pages and the
/// INQUIRY identity header. Returns the `drives.id` attached, if any.
///
/// When the sweep read no health page there is no reading to record — the
/// journal rows are still written, and the drive still attaches.
pub(super) fn record_sweep_and_health(
    conn: &Connection,
    site: HealthSite<'_>,
    sweep: &log_pages::Sweep,
    header: Option<&str>,
    identity: drive_identity::DriveIdentity,
) -> Option<i64> {
    log_pages::record_sweep(
        conn,
        site.contact_id,
        site.trigger.as_str(),
        Some(site.device_tape),
        sweep,
    );
    let collected = sweep.health(header);
    record_health_and_drive(
        conn,
        site.volume_id,
        site.contact_id,
        site.session_id,
        site.reading,
        collected.as_ref().map(|(c, raw)| (c, raw.as_str())),
        identity,
        site.device_tape,
    )
}

/// The `health_logs` and drive writes of a health reading, with no hardware
/// in it — split from [`collect_and_record_health`] so the attribution issue
/// #296 exists for is testable by value; [`record_sweep_and_health`] is its
/// production caller.
///
/// 1. The `health_logs` row, naming its contact (ADR-0013 §2) and, on the
///    verify path, its `verification_sessions` row (§3). Skipped only when
///    the sweep read no health page: there is no reading to record.
/// 2. The drive (ADR-0013 §1, issue #295) — AFTER the health row,
///    deliberately: identity capture is an addition to the record, never a
///    precondition for it. The identity header at the top of `raw_log` (an
///    INQUIRY rendered as sg_logs printed it, issue #298) fills any field
///    sysfs did not yield. A drive with no serial records NO row — unknown
///    by absence, never a guess.
/// 3. The contact's `drive_id`, by id rather than through a guard, because
///    on the verify path the guard has already closed
///    ([`contact::record_drive_for`]). Attempted on the sg_logs-failed path
///    too: a drive whose counters could not be read is still the drive that
///    was contacted. Since issue #314 the contact already names its drive
///    from the moment it opened; this second attachment writes the same id
///    (same serial, same `drives` row) and never writes NULL, so a reading
///    that could not identify the drive leaves the open's attribution.
///
/// Returns the `drives.id` attached, if any. Best-effort throughout: every
/// failure is a warning, never an error.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_health_and_drive(
    conn: &Connection,
    volume_id: Option<i64>,
    contact_id: Option<i64>,
    session_id: Option<i64>,
    reading: health::Reading,
    collected: Option<(&health::HealthCounters, &str)>,
    mut identity: drive_identity::DriveIdentity,
    device_for_log: &str,
) -> Option<i64> {
    if let Some((counters, raw)) = collected {
        if let Err(e) = health::record(
            conn, volume_id, contact_id, session_id, reading, counters, raw,
        ) {
            warn!(target: LOG_TARGET, err = %e, "health_logs insert failed");
        }
        identity.backfill_from_sg_logs_header(raw);
    }
    match drive_identity::upsert(conn, &identity) {
        Ok(Some(drive_id)) => {
            if let Some(cid) = contact_id {
                contact::record_drive_for(conn, cid, drive_id);
            }
            Some(drive_id)
        }
        Ok(None) => {
            warn!(
                target: LOG_TARGET,
                device = %device_for_log,
                "drive identity unavailable (no serial) at health collection; no drive attached by this reading"
            );
            None
        }
        Err(e) => {
            warn!(target: LOG_TARGET, err = %e, "drives upsert failed");
            None
        }
    }
}

/// What `drive poll`'s sweep — the sweep that is its work, not a step after
/// it — read, and what of it could not be recorded.
pub(crate) struct StrictSweep {
    /// The contact the sweep was journalled against.
    pub(crate) contact_id: i64,
    pub(crate) sweep: log_pages::Sweep,
    /// The serial of the drive that answered, when it gave one.
    pub(crate) drive_serial: Option<String>,
    /// One line per row that could not be written ([`record_strict`]).
    pub(crate) unrecorded: Vec<String>,
}

/// `drive poll`'s sweep: the ONE log-page reader. An injected source stands
/// in for the drive entirely, INQUIRY included; an injected identity stands
/// in for the drive's. Then [`record_strict`] under `policy`.
#[allow(clippy::too_many_arguments)]
pub(super) fn strict_sweep<'l>(
    conn: &Connection,
    policy: BusyPolicy,
    contact_id: i64,
    trigger: Operation,
    backend: &LtoBackendConfig,
    log_source: Option<&'l std::cell::RefCell<dyn log_pages::LogSource + 'l>>,
    identity: Option<drive_identity::DriveIdentity>,
) -> StrictSweep {
    let (sweep, header) = match log_source {
        Some(source) => (log_pages::sweep(&mut *source.borrow_mut()), None),
        None => (
            log_pages::sweep(&mut log_pages::SgLogs::new(&backend.device_sg)),
            log_pages::inquiry_header(&backend.device_sg),
        ),
    };
    let identity = match identity {
        Some(identity) => identity,
        None => drive_identity::read_identity(backend),
    };
    let drive_serial = identity.serial.clone();
    let unrecorded = record_strict(
        conn,
        policy,
        contact_id,
        trigger,
        trigger.reading(),
        backend,
        &sweep,
        header.as_deref(),
        identity,
    );
    StrictSweep {
        contact_id,
        sweep,
        drive_serial,
        unrecorded,
    }
}

/// Write the sweep to the catalog: every page's journal row, then the
/// reading's `health_logs` row (kind `poll`, no volume), then the drive.
/// Moved from `tape/poll.rs`'s `record` (ADR-0012 item 343); `trigger` and
/// `reading` are the poll site's operation and its reading, which are
/// `drive poll` and `poll`.
///
/// The rows [`record_sweep_and_health`] (in this module) writes for a
/// command's reading, but each journal and health INSERT waits out a busy catalog
/// (`policy`), and a failure is RETURNED, one line each, not only warned: a
/// command's sweep is bookkeeping beside its real work, and the poll's
/// sweep is all of its work.
#[allow(clippy::too_many_arguments)]
fn record_strict(
    conn: &Connection,
    policy: BusyPolicy,
    contact_id: i64,
    trigger: Operation,
    reading: health::Reading,
    backend: &LtoBackendConfig,
    sweep: &log_pages::Sweep,
    header: Option<&str>,
    mut identity: drive_identity::DriveIdentity,
) -> Vec<String> {
    let mut unrecorded = Vec::new();
    let trigger = trigger.as_str();
    for capture in &sweep.captures {
        let row = log_pages::JournalRow::from_capture(
            Some(contact_id),
            trigger,
            Some(&backend.device_tape),
            capture,
        );
        if let Err(e) = busy::retry(policy, "a drive poll's log page", || {
            Ok(log_pages::insert(conn, &row)?)
        }) {
            unrecorded.push(format!(
                "page 0x{:02x}'s journal row ({e})",
                capture.page_code
            ));
        }
    }
    let collected = sweep.health(header);
    if let Some((counters, raw)) = &collected {
        // The policy is the poll's own (injectable), applied once: not
        // `health::record`, whose default budget would nest inside it.
        if let Err(e) = health::record_with_policy(
            policy,
            conn,
            None,
            Some(contact_id),
            None,
            reading,
            counters,
            raw,
        ) {
            unrecorded.push(format!("the reading's health_logs row ({e})"));
        }
        identity.backfill_from_sg_logs_header(raw);
    }
    // The drive, best-effort as every reading's is: which drive answered is
    // an addition to the record, and the contact already names it.
    record_health_and_drive(
        conn,
        None,
        Some(contact_id),
        None,
        reading,
        None,
        identity,
        &backend.device_tape,
    );
    unrecorded
}
