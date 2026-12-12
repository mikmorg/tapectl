//! The post-command health sweep every contact takes (ADR-0013's
//! 2026-09-23 amendment): one log-page sweep, its journal rows, the
//! `health_logs` row and the drive attached to the contact. Moved here
//! verbatim from `volume/write.rs` (ADR-0012 item 343, candidate 7), to sit
//! beside the contact it reads for.

use rusqlite::Connection;
use tracing::warn;

use crate::config::Config;
use crate::tape::contact::{self, ContactSite, Operation};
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
/// that had been forcing `volume resume` to call itself `write`, and the
/// resume call site now passes [`health::Reading::Resume`]; `volume init`
/// passes [`health::Reading::Init`] (issue #339).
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
/// `probe` is the test seam (issue #320): [`HealthProbe::default`] — every
/// production caller — asks the drive.
///
/// `session_id` names the `verification_sessions` row a reading belongs to
/// (`volume verify`'s, issue #295), `None` everywhere else. The return says
/// whether a backend claimed the device ([`Swept::Taken`]) or the note above
/// was all there was ([`Swept::Unattributed`]): the contact runner's
/// after-sweep steps are told which (ADR-0012 item 343).
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_health_best_effort(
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
            Swept::Unattributed
        }
    }
}

/// What a contact's one sweep did, for the steps that follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Swept {
    /// A configured backend claimed the device and the sweep was taken
    /// (whatever it read: a failed page is still a sweep).
    Taken,
    /// No backend claimed the device: nothing was read and nothing
    /// recorded, and [`note_unattributed`] has already said so.
    Unattributed,
}

/// Say that a contact's drive matched no configured `[[backends.lto]]`
/// entry (ADR-0012 item 220): a warning only where a write needs the
/// drive's config — a write, resume, init, erase or eject — and a debug
/// line on the read and heir paths (`restore`, `catalog rebuild`, `volume
/// read-slices`, `volume verify`), which run with no config by design (the
/// DR machine with keys and no `drive add`, ADR-0005). An heir saw it twice,
/// as a raw tracing line, on a restore that needed nothing from it.
pub(crate) fn note_unattributed(reading: health::Reading, unattributed: &str) {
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
/// two seams a read path's [`ContactSite`] carries
/// ([`ContactSite::with_log_source`], [`ContactSite::with_drive_identity`]).
///
/// Two lifetimes, not one (issue #339): `volume init`'s slot OWNS its
/// injected identity, so the identity borrow is a local one, while the log
/// source is borrowed for the whole contact. One shared lifetime would
/// force the local to outlive the contact, which it cannot.
#[derive(Clone, Copy, Default)]
pub(crate) struct HealthProbe<'l, 'i> {
    pub log_source: Option<&'l std::cell::RefCell<dyn log_pages::LogSource + 'l>>,
    pub identity: Option<&'i drive_identity::DriveIdentity>,
}

/// The post-command health reading of a READ-path contact (issue #320,
/// ADR-0013's 2026-09-23 amendment): one log-page sweep, its journal rows
/// and one `health_logs` row of kind [`health::Reading::Restore`], all
/// naming `contact_id`, the drive attached to it by id.
///
/// Called by each read-path store seam exactly once, AFTER its guard has
/// closed the contact — post-command and attached by contact id, as
/// `volume verify` does — and on EVERY outcome: a restore that failed on a
/// read error is precisely the contact whose read-error counters (page
/// 0x03) this suite most needs. Because the seam that OPENS the contact is
/// the one place this is called, a contact gets one sweep by construction:
/// `restore file` reaches the drive through `restore unit`'s seam and so
/// shares its one contact and its one sweep.
///
/// Through [`collect_health_best_effort`] and so [`health_backend`] — the
/// same resolution `volume write`/`volume resume` use (#313's canonicalising
/// match), which is what puts #313 under tape coverage on the read path.
/// Lenient and best-effort throughout: nothing here can fail the command.
///
/// `trigger` is the site's own operation, never a constant: `compact_read`
/// serves both `volume compact-read` and `volume compact`.
pub(crate) fn health_after_read_contact(
    conn: &Connection,
    site: &ContactSite<'_>,
    volume_id: Option<i64>,
    contact_id: Option<i64>,
) {
    collect_health_best_effort(
        conn,
        site.config(),
        site.device(),
        volume_id,
        contact_id,
        None,
        health::Reading::Restore,
        site.operation(),
        HealthProbe {
            log_source: site.injected_log_source(),
            identity: site.injected_drive_identity(),
        },
    );
}

/// The configured backend a health collection on `device` reads through,
/// or — when none claims it — the warning that says so.
///
/// `Err` is not a failure of the command: a contact happened and the
/// catalog cannot attribute it to a drive (issue #313). It is returned
/// rather than logged here so the "looked and matched nothing" case is
/// assertable by value, distinct from "never looked" — the shape issues
/// #282/#284/#285/#293 were all bitten by.
pub(crate) fn health_backend<'a>(
    config: &'a Config,
    device: &str,
) -> std::result::Result<&'a crate::config::LtoBackendConfig, String> {
    let backend = config
        .backends
        .lto
        .iter()
        // The ONE resolver (`config::device_matches`, canonicalizing), the
        // same one `resolve_device` and `ContactGuard::open` use — issue
        // #187 was two lookups of one backend disagreeing on a spelling.
        .find(|b| crate::config::device_matches(&b.device_tape, device))
        .ok_or_else(|| {
            format!(
                "device {device} matched no configured [[backends.lto]] entry; drive health \
                 (sg_logs) was not collected and this contact is not attributed to a drive"
            )
        })?;
    // Issue #431: this lookup reaches the backend without `resolve_device`'s
    // sg check, and an undeclared, underivable `device_sg` is empty — never
    // sweep log pages through it.
    if backend.device_sg.is_empty() {
        return Err(format!(
            "{} Drive health (sg_logs) was not collected and this contact is not attributed \
             to a drive.",
            crate::tape::drive_identity::unresolved_sg_problem(backend)
        ));
    }
    Ok(backend)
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
pub(crate) fn collect_and_record_health(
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
}

/// Where a health reading was taken — the facts about the CALLER a sweep's
/// rows and its `health_logs` row are attributed with.
pub(crate) struct HealthSite<'a> {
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
pub(crate) fn record_sweep_and_health(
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
pub(crate) fn record_health_and_drive(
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
