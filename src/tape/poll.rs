//! `tapectl drive poll` — the drive's health read on a schedule (ADR-0012,
//! 2026-10-07 item 29; issue #309).
//!
//! Between a write and the next verify a drive can go months unobserved:
//! the audit timer is device-blind by design (`PrivateDevices=true`), and
//! the only `health_logs` writers were commands an operator runs at the
//! drive. The poll is the other half — a read-only command its own timer
//! runs daily — and it does exactly what a contact's post-command health
//! reading does, with no tape command around it:
//!
//! 1. one MAM read through the sg node (`READ ATTRIBUTE`, no motion) — it
//!    answers only when a cartridge is loaded, and a failed read is itself
//!    journalled;
//! 2. a contact of its own (`cartridge_contacts.operation = 'drive poll'`),
//!    naming the cartridge when the chip's serial is a registered one and
//!    otherwise none — a DRIVE-ONLY reading, with the reason recorded;
//! 3. one log-page sweep (page 0x00, then every page it lists, each once),
//!    every page journalled verbatim against the contact
//!    (`log_page_journal`), then one `health_logs` row of kind `poll` with
//!    `volume_id` NULL — the poll never reads the tape, so it cannot vouch
//!    for which volume is on it; the cartridge on its contact is the
//!    attribution, and `audit` (`tape_alert`) follows it to the live
//!    volume the catalog has on that cartridge.
//!
//! **What it never does:** open the tape node, move the tape, load or eject
//! a cartridge, or write anything to a medium. Everything it sends goes to
//! the backend's `device_sg` (LOG SENSE, READ ATTRIBUTE, INQUIRY); the
//! drive's identity and the st statistics come from sysfs.
//!
//! **Read-to-clear.** Page 0x2E may clear as it is read, so a page the poll
//! reads must reach the catalog, and a poll that cannot record what it
//! reads must not read it:
//!
//! - **Before the sweep**, the poll proves the catalog writable (it takes
//!   the write lock once, then opens its contact). A busy catalog is
//!   [`TapectlError::CatalogBusy`] — exit 75, "the next poll reads it" — and
//!   any other refusal (read-only, wrong owner, a full disk), or a contact
//!   that could not be recorded, is an error (exit 2, `/fail`); either way
//!   NO page is read.
//! - **After the sweep**, every journal row and the reading's `health_logs`
//!   row is written under the busy policy (`db::busy::retry`), and anything
//!   that still could not be written is named in
//!   [`PollReport::unrecorded`]: the CLI prints what was read — the alerts
//!   included, the only copy left — and exits 2 naming it, never 0 and
//!   never 75 (the wrapper sends `/fail`).
//!
//! The journal rows are written before anything here looks at what they
//! say, and the poll runs only under the drive lock
//! (`staging::lock::try_hold_drive`, taken by the CLI before the catalog is
//! even opened), which every tape command holds from its contact to its
//! exit, so a poll never takes the alerts a command's own sweep is owed.

use std::cell::RefCell;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::config::{Config, LtoBackendConfig};
use crate::db::busy::{self, BusyPolicy};
use crate::error::{Result, TapectlError};
use crate::tape::alert_flags;
use crate::tape::contact::{ContactSite, Medium, Operation, OUTCOME_FAILED, OUTCOME_OK};
use crate::tape::contact_runner::{Ending, Inert};
use crate::tape::drive_identity::DriveIdentity;
use crate::tape::log_pages::LogSource;
use crate::tape::mam::{self, MamRead};
use crate::tape::mam_journal::Hook;

/// Where the poll's hardware answers come from. `Probe::default()` — the
/// production value — asks the drive; a test supplies each answer.
#[derive(Default)]
pub struct Probe<'a> {
    pub log_source: Option<&'a RefCell<dyn LogSource + 'a>>,
    pub identity: Option<DriveIdentity>,
    pub mam: Option<MamRead>,
    pub sysfs_root: Option<&'a Path>,
    /// How long the post-sweep writes wait out a busy catalog. `None`, the
    /// production value, is [`BusyPolicy::DEFAULT`].
    pub busy: Option<BusyPolicy>,
    /// The drive's TEST UNIT READY answer, asked only when the MAM read
    /// failed. `None`, the production value, runs TEST UNIT READY through `sg_raw` on the sg node ([`tur_argv`]).
    pub turs: Option<TestUnitReady>,
}

/// What `sg_raw` sending TEST UNIT READY (no data, no tape motion) said: its
/// exit status (sg3_utils(8): 2 is a check condition) and its words (the
/// decoded sense, which `sg_raw` prints on stderr).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestUnitReady {
    pub status: Option<i32>,
    pub text: String,
}

impl TestUnitReady {
    /// Ask the drive on its sg node.
    pub fn ask(sg_device: &str) -> TestUnitReady {
        let argv = tur_argv(sg_device);
        let out = crate::progress::waited(
            || format!("{} on {sg_device}", argv[0]),
            || {
                std::process::Command::new(&argv[0])
                    .args(&argv[1..])
                    .stdin(std::process::Stdio::null())
                    .output()
            },
        );
        match out {
            Ok(o) => TestUnitReady {
                status: o.status.code(),
                text: format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
            },
            Err(e) => TestUnitReady {
                status: None,
                text: format!("{} spawn failed: {e}", argv[0]),
            },
        }
    }

    /// A check condition (exit 2) whose sense key is "Not Ready" and whose
    /// additional sense is "Medium not present" (ASC 0x3A): all three, the
    /// words `sg_raw` printed on an empty mhvtl drive. Anything less is not
    /// the drive saying it is empty.
    fn says_no_medium(&self) -> bool {
        let text = self.text.to_ascii_lowercase();
        self.status == Some(2) && text.contains("not ready") && text.contains("medium not present")
    }
}

/// The one command poll sends beside the MAM read: TEST UNIT READY (CDB
/// 00h, six zero bytes, no data in or out) through `sg_raw`, which moves no
/// tape and reads no log. Pinned by `tests/sg_boundary.rs`; never any other
/// CDB (ADR-0012 item 353, Q62).
pub fn tur_argv(sg_device: &str) -> Vec<String> {
    let mut argv = vec!["sg_raw".to_string(), sg_device.to_string()];
    argv.extend(std::iter::repeat_n("00".to_string(), 6));
    argv
}

/// Why a poll has no chip serial, read from the MAM read it already made on
/// the sg node: the drive's own sense answer, never the chip's silence alone
/// (Q56, ADR-0012 item 352). `Default` is the empty drive, the old reading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NoSerial {
    /// The drive said "medium not present" (NOT READY, ASC 0x3A).
    #[default]
    NoMedium,
    /// The read succeeded, so a cartridge is there, but it gave no serial.
    Unidentified,
    /// The read failed for another reason: the poll cannot tell whether a
    /// cartridge is loaded.
    CannotTell,
}

impl NoSerial {
    /// Judge a serial-less MAM read. A failed read is judged by the drive's
    /// TEST UNIT READY answer, not by `sg_read_attr`'s prose (which prints
    /// only a sense category); no answer means it cannot be told.
    pub fn of(read: &MamRead, turs: Option<&TestUnitReady>) -> NoSerial {
        match (read.capture.error.as_deref(), turs) {
            (None, _) => NoSerial::Unidentified,
            (Some(_), Some(t)) if t.says_no_medium() => NoSerial::NoMedium,
            (Some(_), _) => NoSerial::CannotTell,
        }
    }
}

/// What one poll recorded, and what the drive reported.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct PollReport {
    pub backend: String,
    pub device_sg: String,
    /// The `cartridge_contacts` row, `None` only when its INSERT failed.
    pub contact_id: Option<i64>,
    /// The drive's serial, when it gave one.
    pub drive_serial: Option<String>,
    /// The chip's serial, when a cartridge answered the MAM read.
    pub medium_serial: Option<String>,
    /// What the missing chip serial means, when `medium_serial` is `None`
    /// (Q56, ADR-0012 item 352). Not in the JSON document:
    /// `medium_serial: null` keeps its shape.
    #[serde(skip)]
    pub no_serial: NoSerial,
    /// The registered cartridge that serial names (its barcode).
    pub cartridge: Option<String>,
    /// The live volumes the catalog has on that cartridge — the catalog's
    /// record, not something this poll read from the tape.
    pub volumes: Vec<String>,
    /// Log pages read and journalled successfully, and attempted and failed.
    pub pages_read: usize,
    pub pages_failed: usize,
    /// The TapeAlert flags raised on page 0x2E, by name. Empty for a 0x2E
    /// that raised nothing, and for one that was not read
    /// (`tape_alerts` then says which).
    pub raised_alerts: Vec<String>,
    /// `health_logs.tape_alerts` for this reading: `None` when no 0x2E
    /// decode contributed.
    pub tape_alerts: Option<i64>,
    /// "Total uncorrected errors" on pages 0x02 + 0x03 — the drive's own
    /// count of unrecovered errors. `None` when either page was not read.
    pub uncorrected: Option<i64>,
    /// What this poll read but could not write to the catalog (a log page's
    /// journal row, the reading's `health_logs` row), one line each, with
    /// the catalog's error. Not empty: the reading is lost but for this
    /// report, and the poll fails (`cli::drive::exit_code`).
    pub unrecorded: Vec<String>,
}

impl PollReport {
    /// Whether the drive reported a problem: a raised TapeAlert flag, or an
    /// unrecovered error. Either is a `/fail` for the poll's wrapper.
    pub fn drive_reported_problem(&self) -> bool {
        self.tape_alerts.unwrap_or(0) > 0
            || !self.raised_alerts.is_empty()
            || self.uncorrected.unwrap_or(0) > 0
    }

    /// The reasons, one line each, for [`PollReport::drive_reported_problem`].
    ///
    /// A raised CLEANING flag (TapeAlert 20-23) reads as the action it asks
    /// for — one line each, `<n> <name> => clean the drive: …`, the words
    /// from [`alert_flags::cleaning_action`] (issue #430) — and every other
    /// flag keeps its one `TapeAlert raised: <n> <name>, …` line. Which
    /// flags are problems is not touched: a cleaning flag is still one, and
    /// still the poll's exit 1.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut named: Vec<&str> = Vec::new();
        let mut cleaning: Vec<String> = Vec::new();
        for entry in &self.raised_alerts {
            match cleaning_action_of(entry) {
                Some(action) => cleaning.push(format!("TapeAlert raised: {entry} => {action}")),
                None => named.push(entry),
            }
        }
        if !named.is_empty() {
            out.push(format!("TapeAlert raised: {}", named.join(", ")));
        }
        out.append(&mut cleaning);
        if self.raised_alerts.is_empty() {
            if let Some(n @ 1..) = self.tape_alerts {
                out.push(format!("{n} TapeAlert flag(s) raised"));
            }
        }
        if let Some(n @ 1..) = self.uncorrected {
            // Pages 0x02/0x03 count the tape loaded, and an empty drive keeps
            // the last tape's counts until the next load (same_load.rs; T4).
            out.push(if self.medium_serial.is_some() {
                format!(
                    "the drive reports {n} unrecovered (uncorrected) error(s) on log pages \
                     0x02/0x03"
                )
            } else if self.no_serial == NoSerial::Unidentified {
                format!(
                    "log pages 0x02/0x03 count {n} unrecovered (uncorrected) error(s); a \
                     cartridge is loaded but could not be identified (its chip gave no \
                     serial), so the count may be its own"
                )
            } else if self.no_serial == NoSerial::CannotTell {
                format!(
                    "log pages 0x02/0x03 count {n} unrecovered (uncorrected) error(s); the \
                     chip read failed, so it could not be told whether a cartridge is \
                     loaded, and the count may be a cartridge's own"
                )
            } else {
                format!(
                    "log pages 0x02/0x03 count {n} unrecovered (uncorrected) error(s), but no \
                     cartridge answered the chip read: an empty drive keeps the last cartridge \
                     loaded's counts until the next load, so they are that cartridge's, not a \
                     fault of the drive"
                )
            });
        }
        out
    }
}

/// What a raised-alert entry, `<number> <name>` as [`raised_tape_alerts`]
/// writes it, asks of the operator when it is a cleaning flag. `None` for
/// every other flag, and for an entry that does not start with a flag number.
fn cleaning_action_of(entry: &str) -> Option<&'static str> {
    let (number, _) = entry.split_once(' ')?;
    alert_flags::cleaning_action(number.parse().ok()?)
}

/// The TapeAlert flags a 0x2E capture raised, `<number> <name>`, in page
/// order — through `report health`'s and `audit`'s one flag reader
/// ([`crate::tape::alert_sightings::journal_flags`], issue #303), so the poll, the
/// report and the audit can never name a flag differently. The number is the
/// parameter CODE from the page's bytes, not the ordinal of the decode's
/// line: a drive that lists fewer than all 64 parameters would otherwise
/// have its flag mis-numbered, and [`cleaning_action_of`] words the wrong
/// action. Without whole bytes the decode's line order is all there is.
fn raised_tape_alerts(raw: Option<&[u8]>, decoded: Option<&str>) -> Vec<String> {
    crate::tape::alert_sightings::journal_flags(raw, decoded)
        .0
        .into_iter()
        .map(|(n, name)| format!("{n} {name}"))
        .collect()
}

/// Poll the drive `backend` names: one MAM read, one contact, one log-page
/// sweep, every row written before anything is judged.
///
/// Fails, reading no page, when the catalog cannot record the poll: busy
/// ([`TapectlError::CatalogBusy`]) or refusing writes (any other error).
/// Past that point it returns a report: a failed page read is a journal row
/// that says so, a sweep that read nothing is [`PollReport::pages_read`]
/// `== 0`, and a row that could not be written is in
/// [`PollReport::unrecorded`] — the caller judges all three.
///
/// The caller must already hold the drive lock (`staging::lock::
/// try_hold_drive`).
pub fn poll(
    conn: &Connection,
    config: &Config,
    backend: &LtoBackendConfig,
    probe: Probe<'_>,
) -> Result<PollReport> {
    let policy = probe.busy.unwrap_or(BusyPolicy::DEFAULT);
    // Writable, before anything is read: one take of the write lock (the
    // connection's own busy_timeout is the wait), rolled back at once. The
    // contact's INSERT below is the proof; this is what tells "busy" (75,
    // the next poll reads it) from "refused" (2), because the contact guard
    // swallows its own INSERT error by design.
    match busy::immediate_tx(conn) {
        Ok(tx) => drop(tx),
        Err(e) if busy::is_busy_error(&e) => {
            return Err(TapectlError::CatalogBusy(format!(
                "drive poll: another tapectl command is writing the catalog ({e}); nothing \
                 was read from {} — the next poll will read it",
                backend.device_sg
            )))
        }
        Err(e) => {
            return Err(TapectlError::Other(format!(
                "drive poll: the catalog refuses writes ({e}), so nothing read from {} \
                 could be recorded; nothing was read",
                backend.device_sg
            )))
        }
    }

    let mut mam_read = probe
        .mam
        .unwrap_or_else(|| mam::read_mam(&backend.device_sg));
    mam_read.capture.device_tape = Some(backend.device_tape.clone());
    // Only a failed read needs the drive's own word on why.
    let turs = if mam_read.capture.error.is_some() {
        Some(
            probe
                .turs
                .unwrap_or_else(|| TestUnitReady::ask(&backend.device_sg)),
        )
    } else {
        None
    };

    let mut site = ContactSite::new(
        config,
        Operation::DrivePoll,
        &backend.device_tape,
        Medium::Observed {
            backend,
            mam: &mam_read.info,
        },
    );
    if let Some(identity) = probe.identity.as_ref() {
        site = site.with_drive_identity(identity);
    }
    if let Some(root) = probe.sysfs_root {
        site = site.with_sysfs_root(root);
    }
    let open = site.open_contact(conn, None);
    // The sweep: the ONE log-page reader. An injected source stands in for
    // the drive entirely, INQUIRY included.
    let swept = open.end_with_the_sweep_as_work(
        conn,
        &site,
        backend,
        policy,
        probe.log_source,
        |guard| guard.journal_mam(Operation::DrivePoll, Hook::DrivePoll, &mam_read.capture),
        |strict, conn| {
            // Judged only now, from what was journalled above.
            let sweep = strict.sweep;
            let pages_read = sweep.captures.iter().filter(|c| c.ok()).count();
            let pages_failed = sweep.captures.len() - pages_read;
            let counters = sweep.health(None).map(|(c, _)| c).unwrap_or_default();
            let raised_alerts = sweep
                .page(0x2e)
                .map(|c| raised_tape_alerts(c.raw.as_deref(), c.decoded.as_deref()))
                .unwrap_or_default();

            let medium_serial = mam_read.info.serial.clone();
            // "Empty drive" is the drive's own no-medium answer, read from
            // the MAM read's sense (no tape-node open), never the chip's
            // silence alone (Q56).
            let no_serial = NoSerial::of(&mam_read, turs.as_ref());
            let (cartridge, volumes) = match medium_serial.as_deref() {
                Some(serial) => cartridge_and_volumes(conn, serial),
                None => (None, Vec::new()),
            };

            let report = PollReport {
                backend: backend.name.clone(),
                device_sg: backend.device_sg.clone(),
                contact_id: Some(strict.contact_id),
                drive_serial: strict.drive_serial,
                medium_serial,
                no_serial,
                cartridge,
                volumes,
                pages_read,
                pages_failed,
                raised_alerts,
                tape_alerts: counters.tape_alerts,
                uncorrected: counters.total_uncorrected,
                unrecorded: strict.unrecorded,
            };
            let detail = format!(
                "{pages_read} page(s) read, {pages_failed} failed{}{}",
                match report.problems() {
                    p if p.is_empty() => String::new(),
                    p => format!("; {}", p.join("; ")),
                },
                match report.unrecorded.len() {
                    0 => String::new(),
                    n => format!("; {n} row(s) not recorded"),
                }
            );
            let outcome = if pages_read == 0 || !report.unrecorded.is_empty() {
                OUTCOME_FAILED
            } else {
                OUTCOME_OK
            };
            (
                Ending {
                    outcome,
                    detail: Some(detail),
                },
                report,
            )
        },
    );
    swept.map_err(|Inert| {
        // The INSERT failed although the write lock was taken above (the
        // catalog is read-only to this user, or filled in between): a page
        // read now would have no contact to land on, and 0x2E may not
        // survive its read.
        TapectlError::Other(format!(
            "drive poll: its contact could not be recorded in the catalog (the warning above \
             says why), so nothing was read from {}",
            backend.device_sg
        ))
    })
}

/// The registered cartridge `serial` names (its barcode), and the live
/// volumes the catalog has bound to it.
fn cartridge_and_volumes(conn: &Connection, serial: &str) -> (Option<String>, Vec<String>) {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, barcode FROM cartridges WHERE serial_number = ?1",
            params![serial],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()
        .flatten();
    let Some((cartridge_id, barcode)) = found else {
        return (None, Vec::new());
    };
    let sql = format!(
        "SELECT v.label FROM cartridge_volumes cv JOIN volumes v ON v.id = cv.volume_id
          WHERE cv.cartridge_id = ?1 AND {}
          ORDER BY v.label",
        crate::policy::coverage::in_service_or_provisioned("v")
    );
    let volumes = conn
        .prepare(&sql)
        .and_then(|mut stmt| {
            stmt.query_map(params![cartridge_id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();
    (Some(barcode), volumes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::log_pages::tests::FixtureSource;
    use std::os::unix::process::ExitStatusExt;

    fn backend() -> LtoBackendConfig {
        LtoBackendConfig {
            name: "lto0".to_string(),
            device_tape: "/nonexistent/poll-test/nst0".to_string(),
            device_sg: "/nonexistent/poll-test/sg0".to_string(),
            generation: "LTO-6".to_string(),
            capacity_override: None,
            fill_ceiling: 0.95,
            enospc_buffer: "1GiB".to_string(),
            post_warning_bytes: None,
        }
    }

    fn config() -> Config {
        let mut c = Config::default();
        c.backends.lto.push(backend());
        c
    }

    fn drive() -> DriveIdentity {
        DriveIdentity {
            vendor: Some("HP".into()),
            model: Some("Ultrium 6-SCSI".into()),
            firmware_rev: Some("35GD".into()),
            serial: Some("HUJ808A5L4".into()),
        }
    }

    /// A MAM read as `sg_read_attr` would answer it: `Some(stdout)` for a
    /// loaded cartridge, `None` for an empty drive (exit 2, the real two-line "Device not ready" stderr).
    fn mam(stdout: Option<&str>) -> MamRead {
        let out = match stdout {
            Some(s) => std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: s.as_bytes().to_vec(),
                stderr: Vec::new(),
            },
            None => std::process::Output {
                status: std::process::ExitStatus::from_raw(2 << 8),
                stdout: Vec::new(),
                stderr: b"Read attribute command: Device not ready\nsg_read_attr failed: Device not ready\n".to_vec(),
            },
        };
        mam::capture_from_output(
            "/nonexistent/poll-test/sg0",
            "2026-10-07 09:00:00".into(),
            None,
            Ok(out),
        )
    }

    /// What `sg_raw` really printed for TEST UNIT READY on an empty mhvtl
    /// drive (exit status 2).
    fn turs_empty() -> TestUnitReady {
        TestUnitReady {
            status: Some(2),
            text: "SCSI Status: Check Condition\n\nSense Information:\nFixed format, current;  \
                   Sense key: Not Ready\n Additional sense: Medium not present\n"
                .into(),
        }
    }

    /// What the drive answers TEST UNIT READY beside `read`: the real
    /// empty-drive answer for the empty-drive fixture, ready otherwise.
    fn turs_for(read: &MamRead) -> TestUnitReady {
        if read
            .capture
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Device not ready"))
        {
            turs_empty()
        } else {
            TestUnitReady {
                status: Some(0),
                text: String::new(),
            }
        }
    }

    /// A MAM read the drive failed with `stderr` (exit 2).
    fn mam_failing(stderr: &str) -> MamRead {
        mam::capture_from_output(
            "/nonexistent/poll-test/sg0",
            "2026-10-07 09:00:00".into(),
            None,
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(2 << 8),
                stdout: Vec::new(),
                stderr: stderr.as_bytes().to_vec(),
            }),
        )
    }

    /// The mhvtl fixture's offline decode of `page`.
    fn fixture_decode(page: u8) -> String {
        crate::tape::log_pages::tests::fixture_pages()
            .into_iter()
            .find(|(p, _, _)| *p == page)
            .unwrap()
            .2
            .to_string()
    }

    /// The mhvtl fixture's page 0x2E bytes with the flags `codes` raised:
    /// 64 parameters of five bytes (code, control, length, value) after the
    /// four-byte header, the flag in the value byte's bit 0.
    fn fixture_bytes_0x2e_raising(codes: &[u16]) -> Vec<u8> {
        let mut bytes = crate::tape::log_pages::tests::fixture_pages()
            .into_iter()
            .find(|(p, _, _)| *p == 0x2e)
            .unwrap()
            .1
            .to_vec();
        for code in codes {
            let value_at = 4 + (*code as usize - 1) * 5 + 4;
            assert_eq!(
                u16::from_be_bytes([bytes[value_at - 4], bytes[value_at - 3]]),
                *code,
                "positive control: the fixture lists parameter {code} in order"
            );
            bytes[value_at] = 1;
        }
        bytes
    }

    fn run(conn: &Connection, source: FixtureSource, mam_read: MamRead) -> PollReport {
        let cell = RefCell::new(source);
        let turs = turs_for(&mam_read);
        poll(
            conn,
            &config(),
            &backend(),
            Probe {
                log_source: Some(&cell),
                identity: Some(drive()),
                mam: Some(mam_read),
                sysfs_root: Some(Path::new("/nonexistent/poll-test/sys")),
                busy: None,
                turs: Some(turs),
            },
        )
        .expect("a writable catalog records the poll")
    }

    /// The empty drive (the acceptance's tapeless case): a contact with no
    /// cartridge and the reason why, the MAM failure journalled, every page
    /// journalled, and one `poll` reading with no volume — recorded, and
    /// clean.
    #[test]
    fn an_empty_drive_records_a_drive_only_reading() {
        let conn = crate::db::open_memory().unwrap();
        let report = run(&conn, FixtureSource::default(), mam(None));
        let cid = report.contact_id.expect("a contact was opened");

        type Row = (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            String,
            Option<String>,
            Option<String>,
        );
        let (cartridge, volume, drive, op, reason, outcome): Row = conn
            .query_row(
                "SELECT cartridge_id, volume_id, drive_id, operation, identity_reason, outcome
                   FROM cartridge_contacts WHERE id = ?1",
                [cid],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(op, "drive poll");
        assert_eq!((cartridge, volume), (None, None), "a drive-only contact");
        assert_eq!(
            reason.as_deref(),
            Some(crate::tape::contact::REASON_NO_MEDIUM_SERIAL)
        );
        assert!(drive.is_some(), "the drive is named");
        assert_eq!(outcome.as_deref(), Some(OUTCOME_OK));

        let (ok, hook, trigger): (i64, String, String) = conn
            .query_row(
                "SELECT ok, hook, trigger FROM mam_journal WHERE contact_id = ?1",
                [cid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (ok, hook.as_str(), trigger.as_str()),
            (0, "drive_poll", "drive poll"),
            "the failed MAM read is itself a journal row"
        );

        crate::tape::log_pages::tests::assert_one_reading_of_kind(
            &conn,
            cid,
            "drive poll",
            "poll",
            None,
            crate::tape::log_pages::tests::LISTED.len(),
        );
        assert_eq!(
            report.pages_read,
            crate::tape::log_pages::tests::LISTED.len()
        );
        assert_eq!(report.tape_alerts, Some(0));
        assert!(
            !report.drive_reported_problem(),
            "positive control: a clean reading is not a problem: {report:?}"
        );
    }

    /// Issue #650 D5 (ADR-0012 item 345): every contact takes its
    /// "contact-open" and "health-sweep" phases, a poll's too, whose sweep
    /// is its work. It took neither.
    #[test]
    fn a_poll_takes_its_open_and_sweep_phases() {
        let conn = crate::db::open_memory().unwrap();
        let (report, started) =
            crate::progress::phases_started_in(|| run(&conn, FixtureSource::default(), mam(None)));
        assert!(report.contact_id.is_some(), "positive control: a contact");
        let n = |p: &str| started.iter().filter(|s| *s == p).count();
        assert_eq!(
            (n("contact-open"), n("health-sweep")),
            (1, 1),
            "drive poll: {started:?}"
        );
    }

    /// The positive control: a known cartridge loaded — the contact names
    /// it, and the report names the live volume the catalog has on it.
    #[test]
    fn a_loaded_known_cartridge_is_attributed() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, serial_number, nominal_capacity)
             VALUES ('CART01L6', 'LTO-6', 'EW7VWMVKF6', 2500000000000)",
            [],
        )
        .unwrap();
        let cart = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES ('L6-0001', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        let vol = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
            params![cart, vol],
        )
        .unwrap();

        let report = run(
            &conn,
            FixtureSource::default(),
            mam(Some(mam::tests_support::LTO6_SAMPLE)),
        );
        let (cartridge, reason): (Option<i64>, Option<String>) = conn
            .query_row(
                "SELECT cartridge_id, identity_reason FROM cartridge_contacts WHERE id = ?1",
                [report.contact_id.unwrap()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((cartridge, reason), (Some(cart), None));
        assert_eq!(report.cartridge.as_deref(), Some("CART01L6"));
        assert_eq!(report.volumes, vec!["L6-0001".to_string()]);
        let health_volume: Option<i64> = conn
            .query_row("SELECT volume_id FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            health_volume, None,
            "the poll read no File 0, so the reading names the cartridge's contact, not a volume"
        );
    }

    /// The negative control, by name: a raised flag on 0x2E is a problem,
    /// and so is an unrecovered error — and the page's bytes are in the
    /// journal before the report says so.
    #[test]
    fn a_raised_tape_alert_or_an_unrecovered_error_is_a_problem() {
        let conn = crate::db::open_memory().unwrap();
        let mut src = FixtureSource::default();
        let p2e = fixture_decode(0x2e)
            .replace("  Media: 0", "  Media: 1")
            .replace("  Cleaning required: 0", "  Cleaning required: 1");
        src.text.insert(0x2e, p2e);
        src.bytes.insert(0x2e, fixture_bytes_0x2e_raising(&[4, 20]));
        let report = run(&conn, src, mam(None));
        assert_eq!(
            report.raised_alerts,
            vec!["4 Media", "20 Cleaning required"],
            "named by SSC-3 flag number and name"
        );
        assert_eq!(report.tape_alerts, Some(2));
        assert!(report.drive_reported_problem());
        assert_eq!(
            report.problems(),
            vec![
                "TapeAlert raised: 4 Media".to_string(),
                format!(
                    "TapeAlert raised: 20 Cleaning required => {}",
                    CLEAN_THE_DRIVE
                ),
            ],
            "the medium flag keeps its line; the cleaning flag reads as its action"
        );
        let journalled: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM log_page_journal
                  WHERE page_code = 46 AND ok = 1 AND raw IS NOT NULL AND contact_id = ?1",
                [report.contact_id.unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(journalled, 1, "the 0x2E read is persisted");

        let conn = crate::db::open_memory().unwrap();
        let mut src = FixtureSource::default();
        let p03 = fixture_decode(0x03).replace(
            "Total uncorrected errors = 0",
            "Total uncorrected errors = 4",
        );
        assert!(
            p03.contains("Total uncorrected errors = 4"),
            "fixture edit took"
        );
        src.text.insert(0x03, p03);
        let report = run(&conn, src, mam(None));
        assert_eq!(report.uncorrected, Some(4));
        assert!(report.raised_alerts.is_empty());
        assert!(report.drive_reported_problem());
        assert_eq!(report.problems().len(), 1, "{:?}", report.problems());
    }

    /// T4 (review round 1, ADR-0012 item 347 Q14): pages 0x02/0x03 count
    /// errors on the tape loaded, and an empty drive still holds the last
    /// tape's counts (same_load.rs, HP's own statement). So the unrecovered
    /// error of an empty-drive poll is named as the last cartridge's, not
    /// the drive's; it is still a problem (item 29's /fail). Positive
    /// control: with a cartridge loaded, the line is as before.
    #[test]
    fn t4_an_empty_drive_names_the_unrecovered_count_as_the_last_cartridges() {
        let empty = PollReport {
            uncorrected: Some(1),
            ..PollReport::default()
        };
        assert!(empty.drive_reported_problem(), "still a /fail (item 29)");
        let lines = empty.problems();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("no cartridge answered the chip read")
                && lines[0].contains("the last cartridge loaded")
                && !lines[0].starts_with("the drive reports"),
            "{lines:?}"
        );

        let loaded = PollReport {
            uncorrected: Some(1),
            medium_serial: Some("EW7VWMVKF6".into()),
            ..PollReport::default()
        };
        assert_eq!(
            loaded.problems(),
            vec![
                "the drive reports 1 unrecovered (uncorrected) error(s) on log pages 0x02/0x03"
                    .to_string()
            ]
        );
    }

    /// Q56 (review round 2 T2, ADR-0012 item 352): "empty drive" is the
    /// drive's own no-medium answer. A loaded cartridge whose chip did not
    /// read, or read with no serial, is a cartridge that could not be
    /// identified, whose counts may be its own. Positive control: the
    /// drive's no-medium answer keeps the empty-drive wording.
    #[test]
    fn q56_a_loaded_cartridge_with_no_chip_serial_is_not_an_empty_drive() {
        let counts = |read: MamRead| {
            let conn = crate::db::open_memory().unwrap();
            let mut r = run(&conn, FixtureSource::default(), read);
            r.uncorrected = Some(2);
            r
        };
        // A read that failed some other way: it cannot be told.
        let failed = counts(mam_failing("Read attribute failed: Illegal request"));
        assert_eq!(failed.no_serial, NoSerial::CannotTell);
        let line = failed.problems().join("|");
        assert!(
            line.contains("could not be told whether a cartridge is loaded")
                && !line.contains("empty drive"),
            "{line}"
        );
        // The chip read, with no serial (the mhvtl-shaped sample): a cartridge.
        let no_serial = counts(mam(Some(
            crate::tape::mam::tests_support::MHVTL_SHAPED_SAMPLE,
        )));
        assert_eq!(no_serial.no_serial, NoSerial::Unidentified);
        let line = no_serial.problems().join("|");
        assert!(
            line.contains("loaded but could not be identified") && !line.contains("empty drive"),
            "{line}"
        );
        // Positive control: the drive's own no-medium sense.
        let empty = counts(mam(None));
        assert_eq!(empty.no_serial, NoSerial::NoMedium);
        assert!(empty.problems().join("|").contains("an empty drive keeps"));
        // T1: sg_read_attr's own wording decides nothing. The invented
        // "medium not present" on ITS stderr, with a drive whose TEST UNIT
        // READY says it is ready, cannot be told; the real sg_raw wording
        // beside a bare category on sg_read_attr is the empty drive.
        let invented = mam_failing("Read attribute failed: Not ready, medium not present");
        assert_eq!(
            NoSerial::of(
                &invented,
                Some(&TestUnitReady {
                    status: Some(0),
                    text: String::new()
                })
            ),
            NoSerial::CannotTell
        );
        assert_eq!(NoSerial::of(&invented, None), NoSerial::CannotTell);
        let bare = mam_failing("sg_read_attr failed: Device not ready");
        assert_eq!(NoSerial::of(&bare, Some(&turs_empty())), NoSerial::NoMedium);
        // Not ready for another reason, or a ready drive that printed the
        // words: neither is "Medium not present" with a check condition.
        let becoming = TestUnitReady {
            status: Some(2),
            text: "Sense key: Not Ready\n Additional sense: Logical unit is in process of becoming ready".into(),
        };
        assert_eq!(NoSerial::of(&bare, Some(&becoming)), NoSerial::CannotTell);
        let no_key = TestUnitReady {
            status: Some(2),
            text: "Additional sense: Medium not present".into(),
        };
        assert_eq!(NoSerial::of(&bare, Some(&no_key)), NoSerial::CannotTell);
        let not_a_check = TestUnitReady {
            status: Some(0),
            ..turs_empty()
        };
        assert_eq!(
            NoSerial::of(&bare, Some(&not_a_check)),
            NoSerial::CannotTell
        );
        let unit_attention = TestUnitReady {
            status: Some(6),
            text: "Unit attention".into(),
        };
        assert_eq!(
            NoSerial::of(&bare, Some(&unit_attention)),
            NoSerial::CannotTell
        );
        // A serial needs no judgement at all.
        let loaded = counts(mam(Some(crate::tape::mam::tests_support::LTO6_SAMPLE)));
        assert!(loaded.medium_serial.is_some());
    }

    /// Issue #467: a flag's number is its parameter CODE from the page's
    /// bytes (as `audit` and `report health` read it), not the ordinal of
    /// its line in the decode. A drive that lists only some of the 64
    /// parameters would otherwise have "Cleaning required" (code 20) called
    /// flag 2, and `cleaning_action_of` would word nothing for it.
    #[test]
    fn a_short_parameter_list_does_not_misnumber_the_flag() {
        let conn = crate::db::open_memory().unwrap();
        let mut src = FixtureSource::default();
        // Two parameters only: code 1 (clear) and code 20 (raised).
        src.bytes.insert(
            0x2e,
            vec![
                0x2e, 0x00, 0x00, 0x0a, // header: 10 bytes of parameters
                0x00, 0x01, 0xc0, 0x01, 0x00, // parameter 0x0001, not raised
                0x00, 0x14, 0xc0, 0x01, 0x01, // parameter 0x0014, raised
            ],
        );
        src.text.insert(
            0x2e,
            "Tape alert page  [0x2e]\n  Read warning: 0\n  Cleaning required: 1\n".into(),
        );
        let report = run(&conn, src, mam(None));
        assert_eq!(
            report.raised_alerts,
            vec!["20 Cleaning required"],
            "numbered by the bytes' parameter code, not by line position (2)"
        );
        assert_eq!(
            report.problems(),
            vec![format!(
                "TapeAlert raised: 20 Cleaning required => {CLEAN_THE_DRIVE}"
            )],
            "and so the cleaning action is worded"
        );
    }

    /// `alert_flags`' action for a cleaning flag, verbatim — the words this
    /// test module expects a poll to print, written once.
    const CLEAN_THE_DRIVE: &str = "clean the drive: nothing is wrong with the data";

    /// Issue #430: a raised cleaning flag reads as the action it asks for,
    /// is still a problem, and is still exit 1 — the display moved, the
    /// verdict did not.
    #[test]
    fn a_cleaning_flag_reads_as_an_action_and_is_still_exit_1() {
        let conn = crate::db::open_memory().unwrap();
        let mut src = FixtureSource::default();
        src.text.insert(
            0x2e,
            fixture_decode(0x2e).replace("  Cleaning required: 0", "  Cleaning required: 1"),
        );
        src.bytes.insert(0x2e, fixture_bytes_0x2e_raising(&[20]));
        let report = run(&conn, src, mam(None));
        assert_eq!(
            crate::cli::drive::exit_code(&report).unwrap(),
            crate::cli::drive::EXIT_DRIVE_REPORTED_PROBLEM,
            "a cleaning flag is a problem for the wrapper: exit 1, as before"
        );
        assert_eq!(report.raised_alerts, vec!["20 Cleaning required"]);
        assert!(report.drive_reported_problem());
        assert_eq!(
            report.problems(),
            vec![format!(
                "TapeAlert raised: 20 Cleaning required => {CLEAN_THE_DRIVE}"
            )],
            "the flag, then what to do about it; no bare 'TapeAlert raised: 20 …' line"
        );
        // Positive control for the "reads as an action" claim: the words are
        // alert_flags' own, not this module's.
        assert_eq!(
            alert_flags::cleaning_action(20),
            Some(CLEAN_THE_DRIVE),
            "the expected text is alert_flags' cleaning verdict"
        );
    }

    /// All four cleaning flags (20-23) are actions; a medium flag beside
    /// them keeps the one line it always had, ahead of them.
    #[test]
    fn every_cleaning_flag_is_an_action_and_others_keep_their_line() {
        let report = PollReport {
            raised_alerts: vec![
                "4 Media".into(),
                "20 Cleaning required".into(),
                "21 Cleaning requested".into(),
                "22 Expired cleaning media".into(),
                "23 Invalid cleaning tape".into(),
                "36 Drive temperature".into(),
            ],
            tape_alerts: Some(6),
            ..PollReport::default()
        };
        let mut want = vec!["TapeAlert raised: 4 Media, 36 Drive temperature".to_string()];
        want.extend(
            [
                "20 Cleaning required",
                "21 Cleaning requested",
                "22 Expired cleaning media",
                "23 Invalid cleaning tape",
            ]
            .map(|f| {
                // 20/21 ask for a cleaning; 22/23 name the cleaning cartridge.
                let n: u16 = f.split(' ').next().unwrap().parse().unwrap();
                let action = alert_flags::cleaning_action(n).unwrap();
                assert_eq!(action == CLEAN_THE_DRIVE, n <= 21, "{f}: {action}");
                format!("TapeAlert raised: {f} => {action}")
            }),
        );
        assert_eq!(report.problems(), want);
    }

    /// A flag that is not a cleaning flag reads exactly as before #430, with
    /// no action attached: the medium flag by name and number, the drive
    /// flag, a flag count with no names, and an entry with no number.
    #[test]
    fn a_non_cleaning_flag_reads_as_it_always_did() {
        let one = |alerts: &[&str], count: Option<i64>| PollReport {
            raised_alerts: alerts.iter().map(|a| a.to_string()).collect(),
            tape_alerts: count,
            ..PollReport::default()
        };
        assert_eq!(
            one(&["4 Media"], Some(1)).problems(),
            vec!["TapeAlert raised: 4 Media".to_string()]
        );
        assert_eq!(
            one(&["36 Drive temperature", "5 Read failure"], Some(2)).problems(),
            vec!["TapeAlert raised: 36 Drive temperature, 5 Read failure".to_string()]
        );
        assert_eq!(
            one(&[], Some(3)).problems(),
            vec!["3 TapeAlert flag(s) raised".to_string()],
            "a count with no named flag is still only a count"
        );
        assert_eq!(
            one(&["Cleaning required"], Some(1)).problems(),
            vec!["TapeAlert raised: Cleaning required".to_string()],
            "an entry that carries no flag number is not classified by its name"
        );
        assert!(one(&[], Some(0)).problems().is_empty(), "clean is clean");
    }

    /// A poll's exit code as the CLI computes it, and the source it read
    /// through — so a test can ask which pages the "drive" was asked for.
    fn run_keeping(
        conn: &Connection,
        source: FixtureSource,
    ) -> (crate::error::Result<i32>, FixtureSource) {
        let cell = RefCell::new(source);
        let code = poll(
            conn,
            &config(),
            &backend(),
            Probe {
                log_source: Some(&cell),
                identity: Some(drive()),
                mam: Some(mam(None)),
                sysfs_root: Some(Path::new("/nonexistent/poll-test/sys")),
                busy: None,
                turs: Some(turs_empty()),
            },
        )
        .and_then(|report| crate::cli::drive::exit_code(&report));
        (code, cell.into_inner())
    }

    /// A catalog the poll cannot write to (read-only, wrong owner, a full
    /// disk): nothing could record what it reads, and page 0x2E may clear
    /// on read — so it reads NO page, and does not exit 0.
    #[test]
    fn an_unwritable_catalog_reads_no_page() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch("PRAGMA query_only = 1").unwrap();
        let (code, source) = run_keeping(&conn, FixtureSource::default());
        assert!(
            source.reads.is_empty(),
            "no page may be read that cannot be journalled: {:?}",
            source.reads
        );
        let err = code.expect_err("an unrecorded poll is never a success");
        assert!(
            !crate::db::busy::is_busy_error(&err),
            "a read-only catalog is not 'busy, retry later': {err}"
        );
    }

    /// A catalog another writer holds: the poll reads nothing and says
    /// "busy" — the 75 `main` gives a busy catalog, which the wrapper
    /// treats as "the next poll will read it".
    #[test]
    fn a_busy_catalog_reads_no_page_and_says_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tapectl.db");
        let conn = crate::db::open(&path).unwrap();
        let holder = crate::db::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let (code, source) = run_keeping(&conn, FixtureSource::default());
        holder.execute_batch("ROLLBACK").unwrap();
        assert!(source.reads.is_empty(), "{:?}", source.reads);
        let err = code.expect_err("a busy catalog is never a success");
        assert!(
            crate::db::busy::is_busy_error(&err),
            "busy, so `main` exits 75: {err}"
        );
    }

    /// The contact opened, but page 0x2E's journal row was refused: the
    /// page was read (and may be cleared), so the poll must fail naming it
    /// — never a quiet 0, and never "busy" (the wrapper does not ping on
    /// 75, and this reading is lost).
    #[test]
    fn a_page_read_but_not_journalled_fails_naming_it() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER refuse_0x2e BEFORE INSERT ON main.log_page_journal
               WHEN NEW.page_code = 46
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
        let (code, source) = run_keeping(&conn, FixtureSource::default());
        assert_eq!(
            source.reads.get(&0x2e),
            Some(&1),
            "positive control: the hazard happened, 0x2E was read"
        );
        let err = code.expect_err("a lost 0x2E is never a success");
        assert!(!crate::db::busy::is_busy_error(&err), "{err}");
        assert!(err.to_string().contains("0x2e"), "names the page: {err}");
    }

    /// Likewise the reading's `health_logs` row — what `audit` and `report
    /// health` read: refused, the poll fails saying so.
    #[test]
    fn a_reading_whose_health_row_is_refused_fails() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER refuse_health BEFORE INSERT ON main.health_logs
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
        let (code, _) = run_keeping(&conn, FixtureSource::default());
        let err = code.expect_err("an unrecorded reading is never a success");
        assert!(!crate::db::busy::is_busy_error(&err), "{err}");
        assert!(err.to_string().contains("health"), "{err}");
    }

    /// A sweep that read nothing (the sg node unreadable) is still a
    /// recorded contact — closed `failed` — with every failed read
    /// journalled, and no reading.
    #[test]
    fn a_sweep_that_reads_nothing_is_recorded_as_failed() {
        let conn = crate::db::open_memory().unwrap();
        let mut src = FixtureSource::default();
        for p in crate::tape::log_pages::tests::LISTED {
            src.fail.insert(p);
        }
        src.fail.insert(0x00);
        let report = run(&conn, src, mam(None));
        assert_eq!(report.pages_read, 0);
        assert!(report.pages_failed > 0);
        let outcome: String = conn
            .query_row(
                "SELECT outcome FROM cartridge_contacts WHERE id = ?1",
                [report.contact_id.unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outcome, OUTCOME_FAILED);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "no page, no reading");
    }
}
