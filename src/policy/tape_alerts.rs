//! A raised TapeAlert on a live volume's cartridge (issue #308; ADR-0012,
//! 2026-10-07 item 29) — what `audit`'s `tape_alert` check reports.
//!
//! The sightings are `report health`'s ([`tape_alert_sightings`]): every
//! journalled page 0x2E with a raised flag, and every `health_logs` row with
//! `tape_alerts > 0` the journal does not already speak for. This module
//! only decides which LIVE volume each one is about, and whether it is
//! still news:
//!
//! - **Which volume.** A sighting's contact names a volume (a write, a
//!   verify, a restore) and/or a cartridge (every contact whose chip serial
//!   is registered — `drive poll`'s included, which names no volume because
//!   it never reads the tape). The volumes it is about are the contact's own
//!   and every volume the catalog has bound to that cartridge; a pre-021
//!   health row, which has no contact, names its volume directly. A
//!   drive-only sighting (no cartridge, no volume) is about the drive, not
//!   an archive copy, and is the poll's to report (`/fail`), not the
//!   audit's.
//! - **Live** is `coverage::in_service_or_provisioned` (issue #96: never an
//!   inline status list): retired, erased and quarantined media drop out —
//!   a quarantined volume is already out of the copy count, where
//!   `copy_count` takes over — while an `initialized` volume an interrupted
//!   write left, the next `volume resume` target, stays in.
//! - **Still news** is "not logged before the volume's last PASSED full
//!   readback STARTED". Whether page 0x2E clears on read is unsettled
//!   (ADR-0013's hazard), so a later clean reading proves nothing; a passed
//!   full verify does — every byte read back. That makes the remedy the
//!   finding names the one that resolves it: the verify either passes (the
//!   warning goes) or fails and quarantines the volume (the warning goes,
//!   and the copy checks speak). By its START, never its `completed_at`
//!   (ADR-0012, 2026-10-07 item 30: freshness of a full readback is judged
//!   by its start): an alert raised during the readback — including by the
//!   verify's own post-readback sweep, which runs after `completed_at` is
//!   written and usually logs in the same second — is not something that
//!   readback can answer. A continued readback is dated from its oldest
//!   checkpoint (item 1), which only makes this stricter.
//!
//! A warning, never a violation (exit 1): an alert is a risk, not a proof
//! (ADR-0008), and the copy is still sealed and counted (ADR-0004). A
//! TapeAlert never changes `coverage::eligible`.
//!
//! **Whose flag it is** (T5, ADR-0012 item 347 Q23). Each flag is sorted by
//! [`alert_flags::class_of`], as `report health` sorts it. A medium flag, and
//! one that does not say whether the drive or the cartridge, is about the
//! volume: one finding per live volume, fixed by its verify. A cleaning or
//! drive flag is about the DRIVE: one finding per drive ([`DriveAlerts`],
//! `drive:<serial>`), whatever the volumes on the cartridge, whose fix is
//! the class's verdict (a cleaning flag's own words from
//! [`alert_flags::cleaning_action`], issue #430). Which sightings are still
//! news is unchanged: a drive finding holds the sightings that are news for
//! some live volume they reach, so it is raised exactly where the volumes'
//! findings were before, and a passed full verify still answers it.
//!
//! **A recorded cleaning answers a request to clean** (Q36, ADR-0012 item
//! 349, narrowed by item 350 Q45). A `drive cleaned` event ([`cleaning`]) on
//! the sighting's drive, at or after the sighting, answers that sighting's
//! flags 20 (cleaning required) and 21 (cleaning requested): they drop out
//! of the drive's finding, and a drive finding left with no flag is not
//! raised. Flags 22 (expired cleaning media) and 23 (invalid cleaning tape)
//! are raised when a cleaning did NOT happen, so a recorded cleaning does
//! not answer them: they keep the verify rule, as a drive-failure flag
//! does. A cleaning answers nothing on another drive, nor a sighting whose
//! contact named no drive.

use std::collections::BTreeMap;

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::tape::alert_sightings::{tape_alert_sightings, TapeAlertSighting, TapeAlertSource};
use crate::tape::{alert_flags, cleaning};

/// One live volume and the sightings that are still news for it, oldest
/// first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VolumeAlerts {
    pub(crate) label: String,
    pub(crate) sightings: Vec<TapeAlertSighting>,
}

impl VolumeAlerts {
    /// The finding's message: the volume, how many contacts raised what,
    /// and the newest one's date, operation, drive and flags.
    pub(crate) fn message(&self) -> String {
        let newest = self.sightings.last().expect("never built empty");
        let flags = if newest.flags.is_empty() {
            format!(
                "{} flag(s), unnamed (no 0x2E decode left)",
                newest.recorded_count.unwrap_or(0)
            )
        } else {
            newest
                .flags
                .iter()
                .map(
                    |(n, name)| match alert_flags::cleaning_action(u16::from(*n)) {
                        // A cleaning flag is an action, not a finding about the
                        // volume (issue #430).
                        Some(action) => format!("{n} {name} => {action}"),
                        None => format!("{n} {name}"),
                    },
                )
                .collect::<Vec<_>>()
                .join("; ")
        };
        let earlier = match self.sightings.len() {
            1 => String::new(),
            n => format!(" ({} earlier contact(s) raised alerts too)", n - 1),
        };
        format!(
            "volume \"{}\": the drive raised a TapeAlert — {flags} — at {} during \"{}\"{}{}{}",
            self.label,
            newest.at,
            newest.operation.as_deref().unwrap_or("?"),
            newest
                .cartridge_barcode
                .as_deref()
                .map(|c| format!(" with cartridge {c} loaded"))
                .unwrap_or_default(),
            newest
                .drive_serial
                .as_deref()
                .map(|d| format!(" on drive {d}"))
                .unwrap_or_default(),
            earlier,
        )
    }
}

/// One drive and the cleaning- and drive-class flags it raised that are
/// still news (T5), each sighting carrying only those flags, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DriveAlerts {
    /// The drive's serial; `None` when the sighting's contact named no
    /// drive (a health row from before contacts).
    pub(crate) drive: Option<String>,
    pub(crate) sightings: Vec<TapeAlertSighting>,
}

impl DriveAlerts {
    /// The finding's subject: `drive:<serial>`, or `drive:unknown`.
    pub(crate) fn unit(&self) -> String {
        format!("drive:{}", self.drive.as_deref().unwrap_or("unknown"))
    }

    /// The finding's message: the drive, the newest sighting's flags, when,
    /// during what and with which cartridge, and how many contacts before.
    pub(crate) fn message(&self) -> String {
        let newest = self.sightings.last().expect("never built empty");
        let flags = newest
            .flags
            .iter()
            .map(|(n, name)| format!("{n} {name}"))
            .collect::<Vec<_>>()
            .join("; ");
        let earlier = match self.sightings.len() {
            1 => String::new(),
            n => format!(" ({} earlier contact(s) raised such alerts too)", n - 1),
        };
        format!(
            "drive {}: the drive raised a TapeAlert about itself — {flags} — at {} during \
             \"{}\"{}{}",
            self.drive.as_deref().map_or_else(
                || "(serial not recorded)".to_string(),
                |d| format!("\"{d}\"")
            ),
            newest.at,
            newest.operation.as_deref().unwrap_or("?"),
            newest
                .cartridge_barcode
                .as_deref()
                .map(|c| format!(" with cartridge {c} loaded"))
                .unwrap_or_default(),
            earlier,
        )
    }

    /// The finding's fix: what each class raised asks, worst first (a
    /// cleaning flag's own words, [`alert_flags::cleaning_action`]).
    pub(crate) fn action(&self) -> String {
        let mut asks: Vec<(alert_flags::AlertClass, &'static str)> = self
            .sightings
            .iter()
            .flat_map(|s| s.flags.iter())
            .map(|(n, _)| {
                let code = u16::from(*n);
                let class = alert_flags::class_of(code);
                (
                    class,
                    alert_flags::cleaning_action(code).unwrap_or_else(|| class.verdict()),
                )
            })
            .collect();
        asks.sort();
        asks.dedup();
        asks.into_iter()
            .map(|(_, ask)| ask)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// What `audit`'s `tape_alert` check reports: the live volumes' findings
/// and the drives' (T5).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Raised {
    /// In label order.
    pub(crate) volumes: Vec<VolumeAlerts>,
    /// In drive-serial order, an unknown drive first.
    pub(crate) drives: Vec<DriveAlerts>,
}

/// Whether flag `code` is about the drive rather than the volume (T5).
fn about_the_drive(code: u8) -> bool {
    matches!(
        alert_flags::class_of(u16::from(code)),
        alert_flags::AlertClass::Drive | alert_flags::AlertClass::Cleaning
    )
}

/// Whether flag `code` asks for a cleaning, which a recorded cleaning of the
/// drive answers (Q36): 20 (cleaning required) and 21 (cleaning requested)
/// only. 22 (expired cleaning media) and 23 (invalid cleaning tape) say a
/// cleaning did not happen, and a recorded one does not answer them (Q45,
/// ADR-0012 item 350).
fn asks_for_cleaning(code: u8) -> bool {
    matches!(code, 0x14 | 0x15)
}

/// Every raised TapeAlert not logged before the last passed full verify of
/// a live volume it reaches started: its medium and unclassed flags as each
/// such volume's finding, its cleaning and drive flags as its drive's, less
/// the flags 20 and 21 a recorded cleaning of that drive at or after the
/// sighting answers (Q36, Q45).
pub(crate) fn raised(conn: &Connection) -> Result<Raised> {
    let mut by_volume: BTreeMap<String, Vec<TapeAlertSighting>> = BTreeMap::new();
    let mut by_drive: BTreeMap<Option<String>, Vec<TapeAlertSighting>> = BTreeMap::new();
    for sighting in tape_alert_sightings(conn)? {
        let mut news = false;
        let (mut drive_flags, volume_flags): (Vec<_>, Vec<_>) = sighting
            .flags
            .iter()
            .cloned()
            .partition(|(n, _)| about_the_drive(*n));
        let reach = live_volumes_of(conn, &sighting)?;
        // At or after: a cleaning recorded in the sighting's own second
        // answers it (Q36). Only flags 20 and 21 (Q45): 22, 23 and a drive
        // flag keep the verify rule.
        if reach
            .last_cleaned
            .as_deref()
            .is_some_and(|cleaned| cleaned >= sighting.at.as_str())
        {
            drive_flags.retain(|(n, _)| !asks_for_cleaning(*n));
        }
        for (label, readback_started) in reach.volumes {
            // Strictly before: a sighting in the readback's first second may
            // be its own, so it stays news.
            if readback_started
                .as_deref()
                .is_some_and(|started| sighting.at.as_str() < started)
            {
                continue;
            }
            news = true;
            // A sighting with no flag named (no decode left) cannot say
            // whose it is, and stays the volume's.
            if !volume_flags.is_empty() || sighting.flags.is_empty() {
                by_volume.entry(label).or_default().push(TapeAlertSighting {
                    flags: volume_flags.clone(),
                    ..sighting.clone()
                });
            }
        }
        if news && !drive_flags.is_empty() {
            by_drive
                .entry(sighting.drive_serial.clone())
                .or_default()
                .push(TapeAlertSighting {
                    flags: drive_flags,
                    ..sighting
                });
        }
    }
    Ok(Raised {
        volumes: by_volume
            .into_iter()
            .map(|(label, sightings)| VolumeAlerts { label, sightings })
            .collect(),
        drives: by_drive
            .into_iter()
            .map(|(drive, sightings)| DriveAlerts { drive, sightings })
            .collect(),
    })
}

/// What a sighting reaches: the live volumes it is about, and when its
/// drive was last recorded cleaned.
#[derive(Debug, Default)]
struct Reach {
    /// Each live volume's label and the `started_at` of its last passed
    /// full verify.
    volumes: Vec<(String, Option<String>)>,
    /// The newest `drive cleaned` event on the sighting's contact's drive
    /// (Q36), which answers its flags 20 and 21 (Q45); `None` with no such event, no drive named, or no live volume
    /// reached (where the drive's flags are not news anyway).
    last_cleaned: Option<String>,
}

/// The live volumes `sighting` is about, each with the `started_at` of its
/// last passed full verify, and its drive's last recorded cleaning. The
/// cleaning rides on the volumes' statement as a column (every row carries
/// the same value), so it costs no statement of its own.
fn live_volumes_of(conn: &Connection, sighting: &TapeAlertSighting) -> Result<Reach> {
    let (direct_volume, cartridge, drive): (Option<i64>, Option<i64>, Option<i64>) =
        match sighting.contact_id {
            Some(cid) => conn
                .query_row(
                    "SELECT volume_id, cartridge_id, drive_id FROM cartridge_contacts
                      WHERE id = ?1",
                    params![cid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .unwrap_or((None, None, None)),
            None => match sighting.source {
                TapeAlertSource::HealthLog { row_id } => (
                    conn.query_row(
                        "SELECT volume_id FROM health_logs WHERE id = ?1",
                        params![row_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten(),
                    None,
                    None,
                ),
                TapeAlertSource::Journal { .. } => (None, None, None),
            },
        };
    if direct_volume.is_none() && cartridge.is_none() {
        return Ok(Reach::default());
    }
    let sql = format!(
        "SELECT v.label,
                (SELECT MAX(vs.started_at) FROM verification_sessions vs
                  WHERE vs.volume_id = v.id AND vs.verify_type = 'full'
                    AND vs.outcome = 'passed'),
                (SELECT MAX(e.timestamp) FROM events e
                  WHERE e.entity_type = ?3 AND e.entity_id = ?4 AND e.action = ?5)
           FROM volumes v
          WHERE (v.id = ?1
                 OR v.id IN (SELECT cv.volume_id FROM cartridge_volumes cv
                              WHERE cv.cartridge_id = ?2))
            AND {}
          ORDER BY v.label",
        crate::policy::coverage::in_service_or_provisioned("v")
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut reach = Reach::default();
    let mut rows = stmt.query(params![
        direct_volume,
        cartridge,
        cleaning::EVENT_ENTITY,
        drive,
        cleaning::EVENT_ACTION
    ])?;
    while let Some(r) = rows.next()? {
        reach.volumes.push((r.get(0)?, r.get(1)?));
        reach.last_cleaned = r.get(2)?;
    }
    Ok(reach)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN_THE_DRIVE: &str = "clean the drive: nothing is wrong with the data";

    /// One sighting on a drive poll's contact, flags as `report health`
    /// numbers them.
    fn sighting(flags: &[(u8, &str)]) -> TapeAlertSighting {
        TapeAlertSighting {
            contact_id: Some(7),
            operation: Some("drive poll".into()),
            at: "2026-10-05 06:30:00".into(),
            drive_serial: Some("HUJ808A5L4".into()),
            cartridge_barcode: Some("CART08L6".into()),
            flags: flags
                .iter()
                .map(|(n, name)| (*n, name.to_string()))
                .collect(),
            recorded_count: Some(flags.len() as i64),
            source: crate::tape::alert_sightings::TapeAlertSource::Journal { row_id: 1 },
            codes_from_bytes: true,
        }
    }

    fn message(flags: &[(u8, &str)]) -> String {
        VolumeAlerts {
            label: "L6-0001".into(),
            sightings: vec![sighting(flags)],
        }
        .message()
    }

    const WHERE_AND_WHEN: &str = "at 2026-10-05 06:30:00 during \"drive poll\" with cartridge \
                                  CART08L6 loaded on drive HUJ808A5L4";

    /// Issue #430: a cleaning flag is printed as the action it asks for,
    /// with the rest of the message as it was.
    #[test]
    fn a_cleaning_flag_reads_as_an_action() {
        assert_eq!(
            message(&[(20, "Cleaning required")]),
            format!(
                "volume \"L6-0001\": the drive raised a TapeAlert — 20 Cleaning required => \
                 {CLEAN_THE_DRIVE} — {WHERE_AND_WHEN}"
            )
        );
        // All four flags of the class (20-23), by number.
        for (n, name) in [
            (20, "Cleaning required"),
            (21, "Cleaning requested"),
            (22, "Expired cleaning media"),
            (23, "Invalid cleaning tape"),
        ] {
            let m = message(&[(n, name)]);
            // 20/21 ask for a cleaning; 22/23 name the cleaning cartridge.
            let action = alert_flags::cleaning_action(n.into()).expect("a cleaning flag");
            assert_eq!(action == CLEAN_THE_DRIVE, n <= 21, "{n}: {action}");
            assert!(m.contains(&format!("{n} {name} => {action}")), "{m}");
        }
    }

    /// The action is attached to the flag that asks for it and to no other.
    #[test]
    fn only_the_cleaning_flag_among_several_carries_the_action() {
        let m = message(&[
            (4, "Media"),
            (20, "Cleaning required"),
            (36, "Drive temperature"),
        ]);
        assert!(
            m.contains(&format!(
                "4 Media; 20 Cleaning required => {CLEAN_THE_DRIVE}; 36 Drive temperature — "
            )),
            "{m}"
        );
        assert_eq!(m.matches("=>").count(), 1, "{m}");
    }

    /// A flag that is not a cleaning flag reads exactly as it did before
    /// #430, byte for byte.
    #[test]
    fn a_non_cleaning_flag_reads_as_it_always_did() {
        assert_eq!(
            message(&[(4, "Media"), (36, "Drive temperature")]),
            format!(
                "volume \"L6-0001\": the drive raised a TapeAlert — 4 Media; \
                 36 Drive temperature — {WHERE_AND_WHEN}"
            )
        );
        assert_eq!(
            message(&[(5, "Read failure")]),
            format!(
                "volume \"L6-0001\": the drive raised a TapeAlert — 5 Read failure — \
                 {WHERE_AND_WHEN}"
            )
        );
        // No decode left to name the flags: the count, unnamed.
        assert_eq!(
            message(&[]),
            format!(
                "volume \"L6-0001\": the drive raised a TapeAlert — 0 flag(s), unnamed (no \
                 0x2E decode left) — {WHERE_AND_WHEN}"
            )
        );
    }

    /// Through the catalog, as `audit` reads it: a live volume whose health
    /// row recorded a raised "Cleaning required" raises a finding about the
    /// drive (T5: unknown here, the row names no contact), with the action,
    /// and none about the volume. The positive control is the same volume's
    /// clean twin: nothing at all.
    #[test]
    fn a_cleaning_alert_on_a_live_volume_names_the_action() {
        let conn = crate::db::open_memory().unwrap();
        let volume = |label: &str| -> i64 {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                params![label],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        // Flag n is the page's n-th flag line; flag 20 is raised.
        let mut raw_log = String::from("=== page 0x2e ===\n");
        for n in 1..=63 {
            let name = if n == 20 {
                "Cleaning required".to_string()
            } else {
                format!("Flag {n}")
            };
            raw_log.push_str(&format!("  {name}: {}\n", u8::from(n == 20)));
        }
        let health = |volume_id: i64, alerts: i64, log: &str| {
            conn.execute(
                "INSERT INTO health_logs (volume_id, operation, tape_alerts, raw_log, logged_at)
                 VALUES (?1, 'verify', ?2, ?3, '2026-10-01 10:00:00')",
                params![volume_id, alerts, log],
            )
            .unwrap();
        };
        health(volume("C-LIVE"), 1, &raw_log);
        health(volume("C-CLEAN"), 0, "");

        let found = raised(&conn).unwrap();
        assert!(found.volumes.is_empty(), "{found:?}");
        assert_eq!(found.drives.len(), 1, "only the alert's drive: {found:?}");
        let d = &found.drives[0];
        assert_eq!(d.unit(), "drive:unknown");
        assert_eq!(d.action(), CLEAN_THE_DRIVE);
        let m = d.message();
        assert!(m.contains("20 Cleaning required"), "{m}");
    }

    /// T5: a drive's action is each raised class's verdict, worst first and
    /// once each; flags 22 and 23 keep their own words (the cleaning
    /// cartridge), and the message lists the flags without them.
    #[test]
    fn t5_a_drive_finding_asks_what_each_class_asks_worst_first() {
        let d = DriveAlerts {
            drive: Some("HUJ808A5L4".into()),
            sightings: vec![
                sighting(&[(20, "Cleaning required"), (36, "Drive temperature")]),
                sighting(&[(22, "Expired cleaning media"), (21, "Cleaning requested")]),
            ],
        };
        assert_eq!(d.unit(), "drive:HUJ808A5L4");
        assert_eq!(
            d.action(),
            format!(
                "{}; {CLEAN_THE_DRIVE}; {}",
                alert_flags::AlertClass::Drive.verdict(),
                alert_flags::cleaning_action(22).unwrap()
            )
        );
        assert_eq!(
            d.message(),
            "drive \"HUJ808A5L4\": the drive raised a TapeAlert about itself — 22 Expired \
             cleaning media; 21 Cleaning requested — at 2026-10-05 06:30:00 during \"drive \
             poll\" with cartridge CART08L6 loaded (1 earlier contact(s) raised such alerts \
             too)"
        );
    }

    /// Q45 (ADR-0012 item 350): of every flag, a recorded cleaning answers
    /// exactly 20 and 21, the two that ask the drive to be cleaned (the ones
    /// whose action is to clean the drive); 22 and 23, the cleaning
    /// cartridge's, and every other class are not answered by it.
    #[test]
    fn q45_a_cleaning_answers_flags_20_and_21_only() {
        let answered: Vec<u8> = (1u8..=64).filter(|n| asks_for_cleaning(*n)).collect();
        assert_eq!(answered, [20, 21]);
        for n in 1u8..=64 {
            assert_eq!(
                asks_for_cleaning(n),
                alert_flags::cleaning_action(u16::from(n)) == Some(CLEAN_THE_DRIVE),
                "flag {n}"
            );
        }
    }
}
