//! The contact runner (ADR-0012 item 343, candidate 7): what every contact
//! between a drive and a cartridge does around its command's own work —
//! the open at the MAM read, the journal of that read, the one
//! post-command health sweep and its record, the phase timings.
//!
//! The health sweep itself is [`sweep`], moved here from `volume/write.rs`
//! to sit beside the contact it reads for ([`crate::tape::contact`]).

mod sweep;

pub(crate) use sweep::{
    collect_and_record_health, collect_health_best_effort, health_after_read_contact,
    health_backend, note_unattributed, record_health_and_drive, HealthProbe,
};

#[cfg(test)]
mod tests {
    use super::sweep::*;
    use crate::config::Config;
    use crate::tape::contact::{self, ContactSite, Medium, Operation};
    use crate::tape::drive_identity;
    use crate::tape::health;
    use crate::tape::mam::MamInfo;
    use rusqlite::{params, Connection};

    /// A device path for tests, as `volume::write`'s tests have it: NOT
    /// `/dev/null` and not `/dev/nstN` — no ungated test may open a device
    /// node, and nothing here opens it.
    const TEST_DEVICE: &str = "/nonexistent/tapectl-contact-test-nst";

    /// Copied from `volume::write`'s tests (ADR-0012 item 343): the site a
    /// `MemStore` test has, with no configured backend.
    fn site(operation: Operation) -> ContactSite<'static> {
        static CFG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
        ContactSite::new(
            CFG.get_or_init(Config::default),
            operation,
            TEST_DEVICE,
            Medium::NoBackend,
        )
    }

    /// Copied from `volume::write`'s tests (ADR-0012 item 343): a site
    /// whose drive DID report a medium serial.
    fn site_observed(operation: Operation, mam: &MamInfo) -> ContactSite<'_> {
        static CFG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
        static BK: std::sync::OnceLock<crate::config::LtoBackendConfig> =
            std::sync::OnceLock::new();
        ContactSite::new(
            CFG.get_or_init(Config::default),
            operation,
            TEST_DEVICE,
            Medium::Observed {
                backend: BK.get_or_init(|| crate::config::LtoBackendConfig {
                    name: "lto0".to_string(),
                    device_tape: TEST_DEVICE.to_string(),
                    device_sg: "/nonexistent/tapectl-contact-test-sg".to_string(),
                    generation: "LTO-6".to_string(),
                    capacity_override: None,
                    fill_ceiling: 0.95,
                    enospc_buffer: "1GiB".to_string(),
                    post_warning_bytes: None,
                }),
                mam,
            },
        )
    }

    /// Copied from `volume::write`'s tests (ADR-0012 item 343).
    fn identity_with_serial(serial: Option<&str>) -> drive_identity::DriveIdentity {
        drive_identity::DriveIdentity {
            serial: serial.map(str::to_string),
            vendor: Some("HP".to_string()),
            model: Some("Ultrium 6-SCSI".to_string()),
            firmware_rev: Some("35GD".to_string()),
        }
    }

    /// A contact on `conn` for the health-recorder tests below, plus a volume
    /// to hang the reading on.
    fn contact_and_volume(conn: &Connection, label: &str) -> (i64, i64) {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
            params![label],
        )
        .unwrap();
        let vid = conn.last_insert_rowid();
        let guard = site(Operation::VolumeWrite).open(conn, Some(vid));
        let cid = guard
            .id()
            .expect("positive control: the contact row exists");
        guard.finish(contact::OUTCOME_OK, None);
        (vid, cid)
    }

    fn drive_of_contact(conn: &Connection, contact_id: i64) -> Option<i64> {
        conn.query_row(
            "SELECT drive_id FROM cartridge_contacts WHERE id = ?1",
            params![contact_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// THE attribution issue #296 exists for, by value: a health reading
    /// names the contact it was taken in, and that contact names the drive
    /// the reading identified. Before this, `record_drive` had no production
    /// caller and `cartridge_contacts.drive_id` was NULL on every real row
    /// (20 of 20 in the pass-1 mhvtl gate).
    ///
    /// Two contacts and two drives, with the reading attributed to the
    /// SECOND of each — so "some contact got some drive" cannot pass for
    /// "this contact got this drive". `collect_health_best_effort` only
    /// WARNS on a failed insert, so the rows are asserted to EXIST, not
    /// inferred from the absence of an error.
    /// Issue #314: a contact now names its drive when it OPENS; the health
    /// path then attaches a drive again, by id. That second write must be
    /// harmless: the same serial upserts to the same `drives` row, so the
    /// contact's `drive_id` is unchanged and no second drive appears. And a
    /// health reading that could NOT identify the drive must not erase the
    /// attribution the open made — `record_health_and_drive` only ever
    /// writes an id, never NULL.
    #[test]
    fn the_health_paths_second_drive_attachment_agrees_with_the_one_at_open() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('HR-OPEN', 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
            [],
        )
        .unwrap();
        let vid = conn.last_insert_rowid();
        let mam = MamInfo::default();
        let at_open = identity_with_serial(Some("HUJ808A5L4"));
        let guard = site_observed(Operation::VolumeWrite, &mam)
            .with_drive_identity(&at_open)
            .open(&conn, Some(vid));
        let cid = guard.id().expect("a live contact");
        guard.finish(contact::OUTCOME_OK, None);
        let opened_with = drive_of_contact(&conn, cid).expect("attributed at open");

        let counters = health::HealthCounters::default();
        let again = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Some((&counters, "raw")),
            identity_with_serial(Some("HUJ808A5L4")),
            "/dev/nst-test",
        );
        assert_eq!(again, Some(opened_with), "same serial, same drives row");
        assert_eq!(drive_of_contact(&conn, cid), Some(opened_with));

        let unidentified = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Some((&counters, "raw")),
            identity_with_serial(None),
            "/dev/nst-test",
        );
        assert_eq!(unidentified, None);
        assert_eq!(
            drive_of_contact(&conn, cid),
            Some(opened_with),
            "a later reading that could not identify the drive leaves the open's attribution"
        );
        let drives: i64 = conn
            .query_row("SELECT COUNT(*) FROM drives", [], |r| r.get(0))
            .unwrap();
        assert_eq!(drives, 1);
    }

    #[test]
    fn a_health_reading_names_its_contact_and_the_contact_names_its_drive() {
        let conn = crate::db::open_memory().unwrap();
        let (_, other_cid) = contact_and_volume(&conn, "HR-OTHER");
        let other_drive =
            drive_identity::upsert(&conn, &identity_with_serial(Some("OTHER_SERIAL")))
                .unwrap()
                .unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HR-THIS");
        assert_ne!(cid, other_cid, "positive control: two distinct contacts");

        let counters = health::HealthCounters {
            total_uncorrected: Some(2),
            tape_alerts: Some(0),
            ..Default::default()
        };
        let drive_id = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Some((&counters, "=== page 0x02 ===\nraw")),
            identity_with_serial(Some("HUJ808A5L4")),
            "/dev/nst-test",
        )
        .expect("an identity with a serial must produce a drive");

        let expected_drive: i64 = conn
            .query_row(
                "SELECT id FROM drives WHERE serial = 'HUJ808A5L4'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(
            expected_drive, other_drive,
            "positive control: two distinct drives"
        );
        assert_eq!(drive_id, expected_drive);
        assert_eq!(
            drive_of_contact(&conn, cid),
            Some(expected_drive),
            "the contact must name the drive this reading identified"
        );
        assert_eq!(
            drive_of_contact(&conn, other_cid),
            None,
            "an unrelated contact must not be touched"
        );

        /// `(volume_id, contact_id, operation, total_uncorrected)`.
        type HealthRow = (Option<i64>, Option<i64>, String, Option<i64>);
        let rows: Vec<HealthRow> = conn
            .prepare("SELECT volume_id, contact_id, operation, total_uncorrected FROM health_logs")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![(Some(vid), Some(cid), "write".to_string(), Some(2))],
            "exactly one health row, naming THIS contact"
        );
    }

    /// `sg_logs` failed: there is no reading, so no health row — but the
    /// drive was still the one contacted, and its identity is read by a
    /// different route, so the contact still gets its drive.
    #[test]
    fn a_failed_collection_still_attaches_the_drive_to_the_contact() {
        let conn = crate::db::open_memory().unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HR-NOLOG");
        let drive_id = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Verify,
            None,
            identity_with_serial(Some("XYZZY_A1")),
            "/dev/nst-test",
        )
        .expect("the identity has a serial");
        assert_eq!(drive_of_contact(&conn, cid), Some(drive_id));
        let health_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            health_rows, 0,
            "no sg_logs output means no reading to record"
        );
    }

    /// A drive that publishes no serial gets no `drives` row (migration
    /// 019's rule) and the contact's `drive_id` stays NULL — unknown by
    /// absence, never guessed. The reading is still recorded and still
    /// names its contact: identity is an addition to the record, never a
    /// precondition for it.
    #[test]
    fn a_drive_with_no_serial_leaves_the_contact_without_a_drive() {
        let conn = crate::db::open_memory().unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HR-NOSERIAL");
        let drive = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Some((&health::HealthCounters::default(), "raw")),
            identity_with_serial(None),
            "/dev/nst-test",
        );
        assert_eq!(drive, None);
        assert_eq!(drive_of_contact(&conn, cid), None);
        let drives: i64 = conn
            .query_row("SELECT COUNT(*) FROM drives", [], |r| r.get(0))
            .unwrap();
        assert_eq!(drives, 0);
        let named: Option<i64> = conn
            .query_row("SELECT contact_id FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(named, Some(cid));
    }

    /// Issue #298, end to end with no hardware: the fixture drive's sweep
    /// through [`record_sweep_and_health`] — the production writer — leaves
    /// one `log_page_journal` row per page, ALL naming this contact and the
    /// command; ONE health row naming the contact, whose `raw_log` still
    /// carries the INQUIRY identity header; and the drive attached. Rows
    /// asserted to EXIST, by value — every write here only warns on failure.
    #[test]
    fn a_health_sweep_journals_every_page_against_its_contact() {
        use crate::tape::log_pages::{self, tests::FixtureSource, tests::LISTED};
        let conn = crate::db::open_memory().unwrap();
        let (_, other_cid) = contact_and_volume(&conn, "HS-OTHER");
        let (vid, cid) = contact_and_volume(&conn, "HS-THIS");
        assert_ne!(cid, other_cid, "positive control: two distinct contacts");
        let header = "    IBM       ULT3580-TD8       2160";

        let drive = record_sweep_and_health(
            &conn,
            HealthSite {
                volume_id: Some(vid),
                contact_id: Some(cid),
                session_id: None,
                reading: health::Reading::Write,
                trigger: Operation::VolumeWrite,
                device_tape: "/dev/nst-fixture",
            },
            &log_pages::sweep(&mut FixtureSource::default()),
            Some(header),
            identity_with_serial(Some("XYZZY_A1")),
        )
        .expect("the identity has a serial");

        let journal: Vec<(u8, Option<i64>, String, i64)> = conn
            .prepare("SELECT page_code, contact_id, trigger, ok FROM log_page_journal ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            journal,
            LISTED
                .iter()
                .map(|p| (*p, Some(cid), "volume write".to_string(), 1))
                .collect::<Vec<_>>(),
            "every listed page, once, against THIS contact, trigger = the command"
        );

        let (contact, operation, raw_log): (Option<i64>, String, String) = conn
            .query_row(
                "SELECT contact_id, operation, raw_log FROM health_logs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(contact, Some(cid));
        assert_eq!(operation, "write", "health_logs keeps the READING kind");
        assert!(raw_log.starts_with(&format!("{header}\n=== page 0x02 ===\n")));
        let id = drive_identity::parse_sg_logs_identity_header(&raw_log)
            .expect("the #295 header route still resolves from raw_log");
        assert_eq!(id.model.as_deref(), Some("ULT3580-TD8"));
        assert_eq!(drive_of_contact(&conn, cid), Some(drive));
        assert_eq!(drive_of_contact(&conn, other_cid), None);
    }

    /// A listed page that fails does not fail the reading: the journal has
    /// its `ok = 0` row, the health row is still written, the drive still
    /// attaches. Positive control: the same page from a working source is
    /// `ok = 1` in the first sweep.
    #[test]
    fn a_failed_listed_page_leaves_an_ok_zero_row_and_the_reading_stands() {
        use crate::tape::log_pages::{self, tests::FixtureSource};
        let conn = crate::db::open_memory().unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HS-FAIL");
        let site = |c| HealthSite {
            volume_id: Some(vid),
            contact_id: Some(c),
            session_id: None,
            reading: health::Reading::Verify,
            trigger: Operation::VolumeVerify,
            device_tape: "/dev/nst-fixture",
        };
        let (_, good_cid) = contact_and_volume(&conn, "HS-GOOD");
        record_sweep_and_health(
            &conn,
            site(good_cid),
            &log_pages::sweep(&mut FixtureSource::default()),
            None,
            identity_with_serial(Some("XYZZY_A1")),
        );
        let mut failing = FixtureSource::default();
        failing.fail.insert(0x17);
        let drive = record_sweep_and_health(
            &conn,
            site(cid),
            &log_pages::sweep(&mut failing),
            None,
            identity_with_serial(Some("XYZZY_A1")),
        );
        let ok_of = |c: i64| -> i64 {
            conn.query_row(
                "SELECT ok FROM log_page_journal WHERE contact_id = ?1 AND page_code = 23",
                params![c],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(ok_of(good_cid), 1, "positive control");
        assert_eq!(ok_of(cid), 0);
        let health_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM health_logs WHERE contact_id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(health_rows, 1, "the reading stands");
        assert_eq!(drive_of_contact(&conn, cid), drive);
        assert!(drive.is_some());
    }

    /// A config with ONE backend whose `device_tape` is `tape` — a real
    /// file, so `config::device_matches` has something to canonicalize.
    fn health_backend_config(tape: &std::path::Path) -> Config {
        let mut config = Config::default();
        config.backends.lto.push(crate::config::LtoBackendConfig {
            name: "by-id-drive".to_string(),
            device_tape: tape.display().to_string(),
            device_sg: "/nonexistent/tapectl-health-backend-sg".to_string(),
            generation: "LTO-6".to_string(),
            capacity_override: None,
            fill_ceiling: 0.95,
            enospc_buffer: "1GiB".to_string(),
            post_warning_bytes: None,
        });
        config
    }

    /// ADR-0012 item 220: a drive that matched no configured
    /// `[[backends.lto]]` entry is a warning only where a write needs the
    /// drive's config, and a debug line on the read and heir paths, which
    /// run without one by design. Spelled out kind by kind, and pinned on
    /// the two sites that report it, so neither goes back to `warn!` alone.
    #[test]
    fn an_unattributed_drive_warns_only_where_a_write_needs_its_config() {
        use crate::tape::health::Reading;
        for (reading, debug) in [
            (Reading::Write, false),
            (Reading::Resume, false),
            (Reading::Init, false),
            (Reading::Erase, false),
            (Reading::Eject, false),
            (Reading::Restore, true),
            (Reading::Verify, true),
        ] {
            assert_eq!(unattributed_is_debug(reading), debug, "{reading:?}");
        }
        // ADR-0012 item 343: the sweep moved to `contact_runner/sweep.rs`
        // (no test module), and verify's own site is still in write.rs —
        // the two files are counted together.
        const SWEEP: &str = include_str!("contact_runner/sweep.rs");
        const SRC: &str = include_str!("../volume/write.rs");
        let write_prod = SRC.split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(
            write_prod.len() < SRC.len(),
            "positive control: write.rs's test module was separated"
        );
        let prod = format!("{SWEEP}{write_prod}");
        assert!(
            prod.contains("fn collect_health_best_effort(")
                && !prod.contains("warn!(\"{unattributed}\");\n            if let Ok(report)")
                && !prod.contains("Err(unattributed) => warn!("),
            "a site reports the unattributed drive with warn! whatever the path"
        );
        assert_eq!(
            prod.matches("note_unattributed(").count(),
            3,
            "the definition and its two sites: collect_health_best_effort and the verify seam"
        );
    }

    /// Issue #313: `--device` spelled BY-ID — the form `CLAUDE.md` tells the
    /// operator to use — must find the backend configured as `/dev/nstN`.
    /// Before the fix the lookup was a raw string compare, so the by-id
    /// spelling silently skipped the whole health block: no sweep, no health
    /// row, no drive. Asserted on the resolved backend's NAME, not merely on
    /// the absence of an error.
    #[test]
    fn a_by_id_device_spelling_finds_its_health_backend() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nst = tmp.path().join("nst1");
        std::fs::File::create(&nst).unwrap();
        let by_id = tmp.path().join("scsi-XYZZY_A1-nst");
        std::os::unix::fs::symlink(&nst, &by_id).unwrap();
        let config = health_backend_config(&nst);

        // Positive control: the configured spelling itself resolves.
        assert_eq!(
            health_backend(&config, &nst.display().to_string())
                .unwrap()
                .name,
            "by-id-drive"
        );
        let found = health_backend(&config, &by_id.display().to_string())
            .expect("a by-id symlink to the configured node must resolve to its backend");
        assert_eq!(found.name, "by-id-drive");
    }

    /// Issue #431: a backend that declares no `device_sg` and whose node the
    /// kernel cannot name has an EMPTY one, and this lookup (which never
    /// goes through `resolve_device`'s sg check) must say so rather than
    /// hand `sg_logs` an empty device.
    #[test]
    fn a_backend_with_no_sg_node_is_not_swept_and_says_why() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nst = tmp.path().join("nst1");
        std::fs::File::create(&nst).unwrap();
        let mut config = health_backend_config(&nst);
        let device = nst.display().to_string();
        // Positive control: with an sg node it resolves.
        assert!(health_backend(&config, &device).is_ok());

        config.backends.lto[0].device_sg = String::new();
        let msg = health_backend(&config, &device)
            .expect_err("an empty device_sg must not resolve for a sweep");
        assert!(msg.contains("by-id-drive"), "names the backend: {msg}");
        assert!(msg.contains("device_sg"), "names the field: {msg}");
        assert!(
            msg.contains("not attributed to a drive"),
            "says what was lost: {msg}"
        );
    }

    /// The paired negative for #313: a device no backend claims is LOOKED
    /// UP and reported — an `Err` naming the device, which the caller warns
    /// with — distinguishable by construction from a lookup that never ran.
    /// And `collect_health_best_effort` on it records nothing and fails
    /// nothing.
    #[test]
    fn a_device_matching_no_backend_says_so_rather_than_falling_silent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nst = tmp.path().join("nst1");
        std::fs::File::create(&nst).unwrap();
        let other = tmp.path().join("nst7");
        std::fs::File::create(&other).unwrap();
        let config = health_backend_config(&nst);
        let device = other.display().to_string();

        let msg = health_backend(&config, &device)
            .expect_err("a device naming a different node must not resolve");
        assert!(msg.contains(&device), "the warning names the device: {msg}");
        assert!(
            msg.contains("not attributed to a drive"),
            "the warning says what was lost: {msg}"
        );

        let conn = crate::db::open_memory().unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HB-NONE");
        collect_health_best_effort(
            &conn,
            &config,
            &device,
            Some(vid),
            Some(cid),
            health::Reading::Write,
            Operation::VolumeWrite,
            HealthProbe::default(),
        );
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "no backend, so no reading was taken");
    }

    /// ADR-0012 item 343: the health events moved here from
    /// `volume/write.rs` print the target they always printed. `main`'s
    /// stderr layer and the session-log tee both print an event's target
    /// (no `with_target(false)`), so a target that followed the move would
    /// change every one of these lines. Each event is driven for real, under
    /// a subscriber built as `main`'s is; the positive control is an event
    /// with no target, which shows this module's own.
    #[test]
    fn the_moved_health_events_keep_their_write_rs_target() {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::prelude::*;

        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer({
                    let b = buffer.clone();
                    move || b.clone()
                })
                .with_filter(tracing_subscriber::filter::LevelFilter::DEBUG),
        );
        let conn = crate::db::open_memory().unwrap();
        // A catalog whose two tables are gone: the health row's INSERT and
        // the drive's upsert each fail, and each warns.
        let broken = crate::db::open_memory().unwrap();
        broken
            .execute_batch(
                "ALTER TABLE health_logs RENAME TO health_logs_gone;
                 ALTER TABLE drives RENAME TO drives_gone;",
            )
            .unwrap();
        let counters = health::HealthCounters::default();
        tracing::subscriber::with_default(subscriber, || {
            note_unattributed(health::Reading::Write, "R16-unattributed-warn");
            note_unattributed(health::Reading::Restore, "R16-unattributed-debug");
            record_health_and_drive(
                &conn,
                None,
                None,
                None,
                health::Reading::Write,
                None,
                identity_with_serial(None),
                "R16-no-serial-device",
            );
            record_health_and_drive(
                &broken,
                None,
                None,
                None,
                health::Reading::Write,
                Some((&counters, "raw")),
                identity_with_serial(Some("R16-SERIAL")),
                "R16-broken-device",
            );
            tracing::warn!("R16-control");
        });
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let line_of = |needle: &str| -> String {
            text.lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no event says {needle:?}:\n{text}"))
                .to_string()
        };
        for needle in [
            "R16-unattributed-warn",
            "R16-unattributed-debug",
            "device=R16-no-serial-device",
            "health_logs insert failed",
            "drives upsert failed",
        ] {
            let line = line_of(needle);
            assert!(
                line.contains(" tapectl::volume::write: "),
                "{needle}: printed under another target: {line}"
            );
        }
        let control = line_of("R16-control");
        assert!(
            control.contains(" tapectl::tape::contact_runner::tests: "),
            "positive control: an event with no target prints its module: {control}"
        );
    }
}
