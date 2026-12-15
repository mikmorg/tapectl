//! The worn-cartridge warning (issue #391, ADR-0012 2026-10-06 item 11).
//!
//! "Keep the chip's lifetime attributes (#299) and show them, with the
//! drive's rewrite counters, as a worn-cartridge warning in `volume write`'s
//! pre-flight and `cartridge info`. No health-score formula until home2 data
//! sets its thresholds."
//!
//! So this module SHOWS figures and WARNS only on facts the hardware itself
//! raised — never on a threshold tapectl would have to invent:
//!
//! - the chip's own lifetime attributes ([`MamInfo`], issue #299): loads,
//!   initialisations, lifetime MiB written/read, the manufacture date, the
//!   last drives that loaded it;
//! - the drive's lifetime counters FOR THIS CARTRIDGE, page 0x17 (volume
//!   statistics): write retries (the drive's rewrites), read retries,
//!   unrecovered errors, beginning-of-medium passes;
//! - the drive's TapeAlert page 0x2E: every medium flag raised by any
//!   reading since the cartridge's last passed full readback, not only the
//!   newest reading (issue #467).
//!
//! A WARNING is printed when the chip's TapeAlert flags are non-zero, when
//! page 0x2E raised a medium flag (every flag `alert_flags::class_of` puts in
//! the medium class, read by code: `Media`, `Media life`, the mechanical
//! cartridge failures, the tape directory and system area failures, …),
//! or when page 0x17 counts an unrecovered read
//! or write error on this cartridge. Retry counts are shown, never judged:
//! how many is too many is exactly the threshold home2's data is to set.
//!
//! Every reading comes from what tapectl already journals — the newest
//! successful MAM capture and log-page decodes taken through a contact with
//! this cartridge — or, in `volume write`, the MAM read the write just took.
//! Nothing here touches the drive (ADR-0013: consumers read the journal).

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::tape::alert_flags::{self, AlertClass};
use crate::tape::mam::{parse_mam, MamInfo};

/// Page 0x17's lifetime counters for the cartridge it was read through.
/// Each `None` when the decode did not carry the line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VolumeStatistics {
    pub write_retries: Option<i64>,
    pub read_retries: Option<i64>,
    pub unrecovered_write_errors: Option<i64>,
    pub unrecovered_read_errors: Option<i64>,
    pub bom_passes: Option<i64>,
    pub mom_passes: Option<i64>,
    pub lifetime_mb_written: Option<i64>,
    pub lifetime_mb_read: Option<i64>,
}

/// Parse a page 0x17 (volume statistics) decode as sg_logs prints it
/// (`  Total write retries: 0`). Forgiving, like every log-page parser
/// here: an unknown line is skipped.
pub fn parse_volume_statistics(decoded: &str) -> VolumeStatistics {
    let mut v = VolumeStatistics::default();
    for line in decoded.lines() {
        let Some((label, value)) = line.trim().split_once(':') else {
            continue;
        };
        let Ok(n) = value.trim().parse::<i64>() else {
            continue;
        };
        let slot = match label.trim() {
            "Total write retries" => &mut v.write_retries,
            "Total read retries" => &mut v.read_retries,
            "Total unrecovered write errors" => &mut v.unrecovered_write_errors,
            "Total unrecovered read errors" => &mut v.unrecovered_read_errors,
            "Beginning of medium passes" => &mut v.bom_passes,
            "Middle of medium passes" => &mut v.mom_passes,
            "Lifetime megabytes written" => &mut v.lifetime_mb_written,
            "Lifetime megabytes read" => &mut v.lifetime_mb_read,
            _ => continue,
        };
        *slot = Some(n);
    }
    v
}

/// The medium flags one journalled page 0x2E raised, by name, in page
/// order: every flag `alert_flags::class_of` puts in
/// [`AlertClass::Medium`], read by code through `report health`'s and
/// `audit`'s one flag reader ([`crate::tape::alert_sightings::journal_flags`]: the
/// bytes when whole, else the decode's line order), so the worn-cartridge
/// warning judges a cartridge by the flags `report health` does (T1,
/// ADR-0012 item 347 Q17).
pub fn raised_medium_alerts(raw: Option<&[u8]>, decoded: Option<&str>) -> Vec<String> {
    crate::tape::alert_sightings::journal_flags(raw, decoded)
        .0
        .into_iter()
        .filter(|(code, _)| alert_flags::class_of(u16::from(*code)) == AlertClass::Medium)
        .map(|(_, name)| name)
        .collect()
}

/// One cartridge's wear figures, each with when it was read.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Wear {
    /// The chip, and when it was read (`None` for a reading just taken).
    pub mam: Option<(Option<String>, MamInfo)>,
    /// Page 0x17 for this cartridge, and when it was captured.
    pub volume_stats: Option<(String, VolumeStatistics)>,
    /// Page 0x2E's raised medium flags, and when. Every flag ANY reading
    /// since the cartridge's last passed full readback raised, in the order
    /// first raised ([`medium_alerts_since_readback`]); `when` is the newest
    /// reading that raised one, or — with none raised — the newest reading.
    pub tape_alerts: Option<(String, Vec<String>)>,
}

impl Wear {
    /// The facts that make this a worn-cartridge WARNING — every one raised
    /// by the hardware, none a tapectl threshold. Empty: no warning.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        if let Some((_, m)) = &self.mam {
            if let Some(flags) = m.tape_alert_flags.filter(|f| *f != 0) {
                w.push(format!("the chip reports TapeAlert flags {flags:#x}"));
            }
        }
        if let Some((when, alerts)) = &self.tape_alerts {
            if !alerts.is_empty() {
                w.push(format!(
                    "the drive raised TapeAlert {} (page 0x2E), last at {when} — and no full \
                     readback has passed since",
                    alerts.join(", ")
                ));
            }
        }
        if let Some((_, v)) = &self.volume_stats {
            let ur = v.unrecovered_read_errors.unwrap_or(0);
            let uw = v.unrecovered_write_errors.unwrap_or(0);
            if ur > 0 || uw > 0 {
                w.push(format!(
                    "the drive counts {uw} unrecovered write and {ur} unrecovered read error(s) \
                     on this cartridge (page 0x17)"
                ));
            }
        }
        w
    }

    /// The report, one line each, indented for `cartridge info` and the
    /// write pre-flight. Says what was NOT recorded rather than staying
    /// silent, so "no reading" is never mistaken for "nothing wrong".
    pub fn lines(&self) -> Vec<String> {
        let opt = |v: Option<i64>| v.map_or_else(|| "unknown".to_string(), |n| n.to_string());
        let mut out = Vec::new();
        match &self.mam {
            Some((when, m)) if m.has_lifetime_attributes() => {
                let when = when
                    .as_deref()
                    .map(|w| format!(", read {w}"))
                    .unwrap_or_default();
                out.push(format!(
                    "chip{when}: {} load(s), initialised {} time(s), manufactured {}",
                    opt(m.load_count),
                    opt(m.initialization_count),
                    m.manufacture_date()
                        .map(|d| d.to_string())
                        .or_else(|| m.manufacture_date_raw.clone())
                        .unwrap_or_else(|| "unknown".into()),
                ));
                out.push(format!(
                    "  lifetime written {} MiB, read {} MiB (the chip's own figures and unit)",
                    opt(m.life_written_mib_raw),
                    opt(m.life_read_mib_raw),
                ));
                let ring: Vec<String> = m
                    .drive_ring
                    .iter()
                    .flatten()
                    .map(|s| {
                        if s.serial.is_empty() {
                            s.vendor.clone()
                        } else {
                            format!("{} {}", s.vendor, s.serial)
                        }
                    })
                    .collect();
                if !ring.is_empty() {
                    out.push(format!("  last drives to load it: {}", ring.join("; ")));
                }
            }
            Some(_) => out.push("chip: reports no lifetime attributes".into()),
            None => out.push("chip: no successful MAM reading recorded".into()),
        }
        match &self.volume_stats {
            Some((when, v)) => out.push(format!(
                "drive, page 0x17 ({when}): write retries {}, read retries {}, unrecovered \
                 write/read errors {}/{}, beginning-of-medium passes {}",
                opt(v.write_retries),
                opt(v.read_retries),
                opt(v.unrecovered_write_errors),
                opt(v.unrecovered_read_errors),
                opt(v.bom_passes),
            )),
            None => out.push("drive, page 0x17: no reading recorded for this cartridge".into()),
        }
        if let Some((when, alerts)) = &self.tape_alerts {
            if alerts.is_empty() {
                out.push(format!("drive, page 0x2E ({when}): no medium flag raised"));
            }
        }
        for w in self.warnings() {
            out.push(format!("WARNING: worn cartridge? {w}"));
        }
        out
    }
}

/// The newest successful decode of `page` journalled through a contact
/// with `cartridge_id`.
fn latest_page(conn: &Connection, cartridge_id: i64, page: u8) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT j.captured_at, j.decoded
               FROM log_page_journal j
               JOIN cartridge_contacts c ON c.id = j.contact_id
              WHERE c.cartridge_id = ?1 AND j.page_code = ?2 AND j.subpage_code = 0
                AND j.ok = 1 AND j.decoded IS NOT NULL
              ORDER BY j.id DESC LIMIT 1",
            params![cartridge_id, page],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The `started_at` of the newest PASSED FULL readback of any volume bound
/// to this cartridge, or `None` when none has passed. A volume's later
/// retirement or erasure does not unread the medium, so every binding counts.
fn last_passed_readback(conn: &Connection, cartridge_id: i64) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT MAX(vs.started_at)
           FROM verification_sessions vs
           JOIN cartridge_volumes cv ON cv.volume_id = vs.volume_id
          WHERE cv.cartridge_id = ?1 AND vs.verify_type = 'full' AND vs.outcome = 'passed'",
        [cartridge_id],
        |r| r.get(0),
    )?)
}

/// The medium TapeAlert flags raised by ANY successful page 0x2E reading
/// journalled through a contact with this cartridge since its last passed
/// full readback (issue #467) — `policy::tape_alerts`' rule, which `audit`
/// already applies: whether 0x2E clears on read is unsettled (ADR-0013), so
/// a later clean reading proves nothing, and a passed full verify, which
/// read every byte back, does. A reading before the readback started does
/// not count; one in its first second may be its own, so it does.
///
/// `None` when the cartridge has no usable reading at all.
fn medium_alerts_since_readback(
    conn: &Connection,
    cartridge_id: i64,
) -> Result<Option<(String, Vec<String>)>> {
    let since = last_passed_readback(conn, cartridge_id)?;
    let mut stmt = conn.prepare(
        "SELECT j.captured_at, j.decoded, j.raw
           FROM log_page_journal j
           JOIN cartridge_contacts c ON c.id = j.contact_id
          WHERE c.cartridge_id = ?1 AND j.page_code = 0x2e AND j.subpage_code = 0
            AND j.ok = 1 AND (j.decoded IS NOT NULL OR j.raw IS NOT NULL)
          ORDER BY j.id",
    )?;
    #[allow(clippy::type_complexity)]
    let readings: Vec<(String, Option<String>, Option<Vec<u8>>)> = stmt
        .query_map([cartridge_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let Some(newest) = readings.last().map(|(at, _, _)| at.clone()) else {
        return Ok(None);
    };
    let mut raised: Vec<String> = Vec::new();
    let mut raised_at: Option<String> = None;
    for (at, decoded, raw) in &readings {
        if since.as_deref().is_some_and(|s| at.as_str() < s) {
            continue;
        }
        for flag in raised_medium_alerts(raw.as_deref(), decoded.as_deref()) {
            if !raised.contains(&flag) {
                raised.push(flag);
            }
            raised_at = Some(at.clone());
        }
    }
    Ok(Some((raised_at.unwrap_or(newest), raised)))
}

/// The newest successful MAM capture of this cartridge, by either route
/// the journal knows (its contacts, or its chip serial), re-parsed.
fn latest_mam(
    conn: &Connection,
    cartridge_id: i64,
    serial: Option<&str>,
) -> Result<Option<(Option<String>, MamInfo)>> {
    let row: Option<(String, Option<Vec<u8>>)> = conn
        .query_row(
            "SELECT captured_at, CAST(raw AS BLOB) FROM mam_journal
              WHERE ok = 1 AND raw IS NOT NULL
                AND (contact_id IN (SELECT id FROM cartridge_contacts WHERE cartridge_id = ?1)
                     OR (?2 IS NOT NULL AND serial_as_read = ?2))
              ORDER BY id DESC LIMIT 1",
            params![cartridge_id, serial],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row
        .and_then(|(when, raw)| raw.map(|b| (Some(when), parse_mam(&String::from_utf8_lossy(&b))))))
}

/// Everything the journal holds about one registered cartridge's wear.
/// `fresh_mam` is a reading just taken (the write's own), preferred over
/// the journal's.
pub fn for_cartridge(
    conn: &Connection,
    cartridge_id: i64,
    fresh_mam: Option<&MamInfo>,
) -> Result<Wear> {
    let serial: Option<String> = conn
        .query_row(
            "SELECT serial_number FROM cartridges WHERE id = ?1",
            [cartridge_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let mam = match fresh_mam {
        Some(m) => Some((None, m.clone())),
        None => latest_mam(conn, cartridge_id, serial.as_deref())?,
    };
    let volume_stats = latest_page(conn, cartridge_id, 0x17)?
        .map(|(when, text)| (when, parse_volume_statistics(&text)));
    let tape_alerts = medium_alerts_since_readback(conn, cartridge_id)?;
    Ok(Wear {
        mam,
        volume_stats,
        tape_alerts,
    })
}

/// The cartridge `volume write` is about to write: the one whose chip
/// serial was just read. Only when the chip gave no serial is it the one
/// the volume is bound to: a serial that was read and matches no row is a
/// cartridge the catalog does not know yet (ADR-0012: a cartridge is known
/// by its chip serial), and showing the bound cartridge's figures for it
/// would describe the wrong tape.
fn cartridge_for_write(conn: &Connection, volume_id: i64, mam: &MamInfo) -> Result<Option<i64>> {
    if let Some(serial) = mam.serial.as_deref() {
        return Ok(conn
            .query_row(
                "SELECT id FROM cartridges WHERE serial_number = ?1",
                [serial],
                |r| r.get(0),
            )
            .optional()?);
    }
    Ok(conn
        .query_row(
            "SELECT cartridge_id FROM cartridge_volumes WHERE volume_id = ?1
              ORDER BY mounted_at DESC LIMIT 1",
            [volume_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// `volume write`'s pre-flight block: the wear lines for the cartridge in
/// the drive, built from the MAM reading the write just took and the
/// journal's newest page 0x17 / 0x2E for that cartridge. Never refuses and
/// never fails the write: a catalog error here is a log warning.
#[cfg(test)]
pub fn preflight_lines(conn: &Connection, volume_id: i64, mam: &MamInfo) -> Vec<String> {
    preflight_wear(conn, volume_id, mam).map_or_else(Vec::new, |w| w.lines())
}

/// The [`Wear`] behind `volume write`'s pre-flight block, or `None` when the catalog could
/// not be read (a log warning).
fn preflight_wear(conn: &Connection, volume_id: i64, mam: &MamInfo) -> Option<Wear> {
    let wear = match cartridge_for_write(conn, volume_id, mam) {
        Ok(Some(id)) => for_cartridge(conn, id, Some(mam)),
        // A cartridge the catalog does not know yet: the chip is all there is.
        Ok(None) => Ok(Wear {
            mam: Some((None, mam.clone())),
            ..Wear::default()
        }),
        Err(e) => Err(e),
    };
    match wear {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::warn!(err = %e, "worn-cartridge pre-flight: the catalog could not be read");
            None
        }
    }
}

/// Where [`preflight_notice`] says a cartridge's wear (OQ12, ADR-0012 item
/// 216): on stderr, where the write's other pre-flight notices are, only
/// when the hardware raised something ([`Wear::warnings`]); figures alone
/// are information, for the session log and stderr under `-v`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WearNotice {
    /// A warning: the block on stderr, figures and all.
    Stderr(Vec<String>),
    /// Figures only: one INFO event.
    Info(Vec<String>),
    /// Nothing to say.
    None,
}

impl WearNotice {
    /// The notice for `wear`'s lines.
    pub fn of(wear: &Wear) -> WearNotice {
        let lines = wear.lines();
        if lines.is_empty() {
            WearNotice::None
        } else if wear.warnings().is_empty() {
            WearNotice::Info(lines)
        } else {
            WearNotice::Stderr(lines)
        }
    }
}

/// Say the pre-flight wear block: on stderr, the operator channel the write's
/// other pre-flight notices use, when the hardware raised a warning; else
/// as an INFO event, in the session log and behind `-v` (OQ12: the chip's
/// wear figures are information, and the summary a write ends with is what
/// the operator reads).
pub fn preflight_notice(conn: &Connection, volume_id: i64, label: &str, mam: &MamInfo) {
    let Some(wear) = preflight_wear(conn, volume_id, mam) else {
        return;
    };
    let header = format!(
        "volume \"{label}\": cartridge wear (figures only; ADR-0012 sets no threshold yet):"
    );
    match WearNotice::of(&wear) {
        WearNotice::None => {}
        WearNotice::Info(lines) => {
            tracing::info!("{header} {}", lines.join("; "));
        }
        WearNotice::Stderr(lines) => {
            eprintln!("{header}");
            for l in lines {
                eprintln!("  {l}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::mam::tests_support::LTO6_SAMPLE;

    const HP_0X17: &str = include_str!(
        "../../tests/fixtures/sg_logs/hp_lto6_sg0_fuji_ew7vwmvkf6/page_0x17.decoded.txt"
    );
    const HP_0X2E: &str = include_str!(
        "../../tests/fixtures/sg_logs/hp_lto6_sg0_fuji_ew7vwmvkf6/page_0x2e.decoded.txt"
    );

    #[test]
    fn parses_the_real_hp_volume_statistics_page() {
        let v = parse_volume_statistics(HP_0X17);
        assert_eq!(v.write_retries, Some(0));
        assert_eq!(v.read_retries, Some(0));
        assert_eq!(v.unrecovered_write_errors, Some(0));
        assert_eq!(v.unrecovered_read_errors, Some(0));
        assert_eq!(v.bom_passes, Some(554));
        assert_eq!(v.mom_passes, Some(0));
        assert_eq!(v.lifetime_mb_written, Some(32643));
        assert_eq!(v.lifetime_mb_read, Some(14));
        assert_eq!(parse_volume_statistics(""), VolumeStatistics::default());
    }

    #[test]
    fn medium_alerts_are_the_raised_medium_flags_only() {
        assert!(raised_medium_alerts(None, Some(HP_0X2E)).is_empty());
        let raised = HP_0X2E
            .replace("  Nearing media life: 0", "  Nearing media life: 1")
            .replace("  Cleaning required: 0", "  Cleaning required: 1");
        assert_eq!(
            raised_medium_alerts(None, Some(&raised)),
            vec!["Nearing media life"]
        );
    }

    /// The real cartridge: every figure shown, nothing raised, so no
    /// WARNING line — and the figures are there to read.
    #[test]
    fn a_clean_cartridge_shows_its_figures_and_no_warning() {
        let wear = Wear {
            mam: Some((Some("t".into()), parse_mam(LTO6_SAMPLE))),
            volume_stats: Some(("t".into(), parse_volume_statistics(HP_0X17))),
            tape_alerts: Some(("t".into(), raised_medium_alerts(None, Some(HP_0X2E)))),
        };
        assert!(wear.warnings().is_empty());
        let text = wear.lines().join("\n");
        assert!(
            text.contains("1 load(s), initialised 0 time(s), manufactured 2017-08-24"),
            "{text}"
        );
        assert!(
            text.contains("lifetime written 0 MiB, read 0 MiB"),
            "{text}"
        );
        assert!(
            text.contains("last drives to load it: HP HUJ808A5L4; HP; HP; HP"),
            "{text}"
        );
        assert!(text.contains("beginning-of-medium passes 554"), "{text}");
        assert!(!text.contains("WARNING"), "{text}");
    }

    /// Each hardware-raised fact warns on its own, and only those do —
    /// retries are shown, never judged.
    #[test]
    fn hardware_raised_facts_warn_and_retries_do_not() {
        let mut stats = parse_volume_statistics(HP_0X17);
        stats.write_retries = Some(5000);
        stats.read_retries = Some(900);
        let quiet = Wear {
            volume_stats: Some(("t".into(), stats.clone())),
            ..Wear::default()
        };
        assert!(
            quiet.warnings().is_empty(),
            "retries alone set no threshold"
        );

        stats.unrecovered_read_errors = Some(2);
        let mut chip = parse_mam(LTO6_SAMPLE);
        chip.tape_alert_flags = Some(0x40);
        let worn = Wear {
            mam: Some((None, chip)),
            volume_stats: Some(("t".into(), stats)),
            tape_alerts: Some(("t".into(), vec!["Media life".into()])),
        };
        let w = worn.warnings();
        assert_eq!(w.len(), 3, "{w:?}");
        let text = worn.lines().join("\n");
        assert!(text.contains("WARNING: worn cartridge? the chip reports TapeAlert flags 0x40"));
        assert!(text.contains("TapeAlert Media life (page 0x2E)"), "{text}");
        assert!(
            text.contains("0 unrecovered write and 2 unrecovered read"),
            "{text}"
        );
    }

    /// No reading is SAID, not left silent: "no reading" must never read as
    /// "nothing wrong".
    #[test]
    fn missing_readings_are_named_not_silent() {
        let text = Wear::default().lines().join("\n");
        assert!(
            text.contains("chip: no successful MAM reading recorded"),
            "{text}"
        );
        assert!(
            text.contains("page 0x17: no reading recorded for this cartridge"),
            "{text}"
        );
        let mhvtl = Wear {
            mam: Some((None, MamInfo::default())),
            ..Wear::default()
        };
        assert!(mhvtl.lines()[0].contains("reports no lifetime attributes"));
    }

    /// The journal route end to end: a contact with the cartridge, its MAM
    /// capture and its page 0x17 / 0x2E decodes are what `for_cartridge`
    /// reads back; another cartridge's rows are not.
    #[test]
    fn for_cartridge_reads_this_cartridges_newest_journal_rows() {
        let conn = crate::db::open_memory().unwrap();
        for (id, serial) in [(1, "EW7VWMVKF6"), (2, "OTHER")] {
            conn.execute(
                "INSERT INTO cartridges (id, barcode, media_type, nominal_capacity, serial_number)
                 VALUES (?1, ?2, 'LTO-6', 2500000000000, ?2)",
                params![id, serial],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cartridge_contacts (id, cartridge_id, operation, device)
                 VALUES (?1, ?1, 'volume verify', '/dev/nst0')",
                [id],
            )
            .unwrap();
        }
        let worn_0x17 = HP_0X17.replace(
            "Total unrecovered read errors: 0",
            "Total unrecovered read errors: 7",
        );
        for (contact, page, text) in [(1, 0x17, HP_0X17), (2, 0x17, worn_0x17.as_str())] {
            conn.execute(
                "INSERT INTO log_page_journal (contact_id, device_sg, trigger, page_code, ok,
                    tool_argv, decoded, tapectl_version)
                 VALUES (?1, '/dev/sg0', 'volume verify', ?2, 1, '[]', ?3, 't')",
                params![contact, page, text],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO mam_journal (contact_id, device_sg, trigger, hook, serial_as_read, ok,
                tool_argv, raw, tapectl_version)
             VALUES (1, '/dev/sg0', 'volume verify', 'check_read_contact', 'EW7VWMVKF6', 1,
                '[]', ?1, 't')",
            [LTO6_SAMPLE],
        )
        .unwrap();

        let mine = for_cartridge(&conn, 1, None).unwrap();
        assert_eq!(
            mine.mam.as_ref().unwrap().1.manufacture_date_raw.as_deref(),
            Some("20170824")
        );
        assert_eq!(mine.volume_stats.as_ref().unwrap().1.bom_passes, Some(554));
        assert!(
            mine.warnings().is_empty(),
            "the other cartridge's 7 errors are not mine"
        );
        assert!(mine.tape_alerts.is_none());

        // Positive control: the other cartridge's own rows do warn.
        let other = for_cartridge(&conn, 2, None).unwrap();
        assert_eq!(other.warnings().len(), 1, "{:?}", other.warnings());
        assert!(other.mam.is_none());
    }

    /// T1 (review round 1, ADR-0012 item 347 Q17): the worn-cartridge
    /// warning reads TapeAlert flags BY CODE through `alert_flags::class_of`,
    /// the class `report health` judges the cartridge by — not by a list of
    /// four decoded names. Flag 0x0e (unrecoverable mechanical cartridge
    /// failure) is a medium flag; so is 0x0d from a capture that kept only
    /// its bytes. Positive control: a cleaning flag (0x14) is not.
    #[test]
    fn t1_every_medium_class_flag_warns_by_code() {
        const HP_RAW: &[u8] = include_bytes!(
            "../../tests/fixtures/sg_logs/hp_lto6_sg0_fuji_ew7vwmvkf6/page_0x2e.bin"
        );
        let raising = |code: usize| {
            let mut raw = HP_RAW.to_vec();
            raw[4 + (code - 1) * 5 + 4] = 1;
            raw
        };
        let conn = crate::db::open_memory().unwrap();
        for id in 1..=3 {
            conn.execute(
                "INSERT INTO cartridges (id, barcode, media_type, nominal_capacity, serial_number)
                 VALUES (?1, 'C' || ?1, 'LTO-6', 2500000000000, 'S' || ?1)",
                [id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cartridge_contacts (id, cartridge_id, operation, device)
                 VALUES (?1, ?1, 'drive poll', '/dev/nst0')",
                [id],
            )
            .unwrap();
        }
        let reading = |contact: i64, decoded: Option<String>, raw: Vec<u8>| {
            conn.execute(
                "INSERT INTO log_page_journal (captured_at, contact_id, device_sg, trigger,
                    page_code, ok, tool_argv, decoded, raw, tapectl_version)
                 VALUES ('2026-10-02 09:00:00', ?1, '/dev/sg0', 'drive poll', 46, 1, '[]',
                         ?2, ?3, 't')",
                params![contact, decoded, raw],
            )
            .unwrap();
        };
        let flagged =
            |flag: &str| HP_0X2E.replace(&format!("  {flag}: 0"), &format!("  {flag}: 1"));
        reading(
            1,
            Some(flagged("Unrecoverable mechanical cartridge failure")),
            raising(0x0e),
        );
        reading(2, None, raising(0x0d));
        reading(3, Some(flagged("Cleaning required")), raising(0x14));

        let wear = for_cartridge(&conn, 1, None).unwrap();
        assert_eq!(
            wear.tape_alerts.as_ref().map(|(_, a)| a.clone()),
            Some(vec![
                "Unrecoverable mechanical cartridge failure".to_string()
            ])
        );
        assert!(
            wear.warnings()
                .iter()
                .any(|w| w.contains("Unrecoverable mechanical cartridge failure")),
            "{:?}",
            wear.warnings()
        );
        assert_eq!(
            for_cartridge(&conn, 2, None)
                .unwrap()
                .tape_alerts
                .map(|(_, a)| a),
            Some(vec!["Recoverable mechanical cartridge failure".to_string()])
        );
        let cleaning = for_cartridge(&conn, 3, None).unwrap();
        assert_eq!(
            cleaning.tape_alerts.map(|(_, a)| a),
            Some(vec![]),
            "a cleaning flag is the drive's, not the cartridge's"
        );
    }

    /// Issue #467: a medium flag raised by ANY reading since the cartridge's
    /// last passed full readback is shown — a later clean reading proves
    /// nothing (whether 0x2E clears on read is unsettled, ADR-0013) — and a
    /// passed FULL verify of a volume on the cartridge, which read every byte
    /// back, is what retires it. `cartridge info` and the write pre-flight
    /// both go through `for_cartridge`.
    #[test]
    fn a_medium_flag_stands_until_a_full_readback_passes() {
        let conn = crate::db::open_memory().unwrap();
        for (id, serial) in [(1, "EW7VWMVKF6"), (2, "OTHER")] {
            conn.execute(
                "INSERT INTO cartridges (id, barcode, media_type, nominal_capacity, serial_number)
                 VALUES (?1, ?2, 'LTO-6', 2500000000000, ?2)",
                params![id, serial],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cartridge_contacts (id, cartridge_id, operation, device)
                 VALUES (?1, ?1, 'volume verify', '/dev/nst0')",
                [id],
            )
            .unwrap();
        }
        let flagged =
            |flag: &str| HP_0X2E.replace(&format!("  {flag}: 0"), &format!("  {flag}: 1"));
        let reading = |contact: i64, at: &str, text: &str| {
            conn.execute(
                "INSERT INTO log_page_journal (captured_at, contact_id, device_sg, trigger,
                    page_code, ok, tool_argv, decoded, tapectl_version)
                 VALUES (?1, ?2, '/dev/sg0', 'volume verify', 46, 1, '[]', ?3, 't')",
                params![at, contact, text],
            )
            .unwrap();
        };
        // The other cartridge only ever reads clean.
        reading(2, "2026-10-01 09:00:00", HP_0X2E);

        // Raised once, then clean twice: the newest reading alone says clean.
        reading(1, "2026-10-02 09:00:00", &flagged("Nearing media life"));
        reading(1, "2026-10-03 09:00:00", HP_0X2E);
        reading(1, "2026-10-04 09:00:00", HP_0X2E);
        assert!(
            raised_medium_alerts(None, Some(HP_0X2E)).is_empty(),
            "positive control: the newest reading is clean"
        );
        let wear = for_cartridge(&conn, 1, None).unwrap();
        assert_eq!(
            wear.tape_alerts,
            Some((
                "2026-10-02 09:00:00".to_string(),
                vec!["Nearing media life".to_string()]
            )),
            "the flag stands, dated by the reading that raised it"
        );
        let text = wear.lines().join("\n");
        assert!(
            text.contains("TapeAlert Nearing media life (page 0x2E), last at 2026-10-02"),
            "{text}"
        );
        // Another cartridge's readings are not mine, and its clean one is clean.
        let other = for_cartridge(&conn, 2, None).unwrap();
        assert_eq!(
            other.tape_alerts,
            Some(("2026-10-01 09:00:00".to_string(), vec![]))
        );
        assert!(other.warnings().is_empty());

        // A second flag in another reading joins the first.
        reading(1, "2026-10-05 09:00:00", &flagged("Media life"));
        assert_eq!(
            for_cartridge(&conn, 1, None).unwrap().tape_alerts,
            Some((
                "2026-10-05 09:00:00".to_string(),
                vec!["Nearing media life".to_string(), "Media life".to_string()]
            ))
        );

        // The write pre-flight shows it too, from a clean chip read.
        conn.execute(
            "INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
             VALUES (9, 'L6-0001', 'lto', 'p', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (1, 9)",
            [],
        )
        .unwrap();
        let chip = parse_mam(LTO6_SAMPLE);
        assert!(preflight_lines(&conn, 9, &chip)
            .join("\n")
            .contains("WARNING: worn cartridge? the drive raised TapeAlert"));

        // A quick verify, a failed one and a passed one of ANOTHER cartridge's
        // volume read nothing back: the flags stand.
        let session = |volume: i64, at: &str, kind: &str, outcome: &str| {
            conn.execute(
                "INSERT INTO verification_sessions (volume_id, started_at, verify_type, outcome)
                 VALUES (?1, ?2, ?3, ?4)",
                params![volume, at, kind, outcome],
            )
            .unwrap();
        };
        conn.execute(
            "INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
             VALUES (10, 'L6-0002', 'lto', 'p', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        session(9, "2026-10-06 09:00:00", "quick", "passed");
        session(9, "2026-10-06 10:00:00", "full", "failed");
        session(10, "2026-10-06 11:00:00", "full", "passed");
        assert_eq!(
            for_cartridge(&conn, 1, None)
                .unwrap()
                .tape_alerts
                .unwrap()
                .1
                .len(),
            2
        );

        // A passed full readback of a volume on the cartridge retires both
        // flags: what was raised before it STARTED is answered.
        session(9, "2026-10-06 12:00:00", "full", "passed");
        let after = for_cartridge(&conn, 1, None).unwrap();
        assert_eq!(
            after.tape_alerts,
            Some(("2026-10-05 09:00:00".to_string(), vec![])),
            "no flag stands; the newest reading is the date"
        );
        assert!(after.warnings().is_empty());

        // And a flag raised after it stands again.
        reading(1, "2026-10-07 09:00:00", &flagged("Not data grade"));
        assert_eq!(
            for_cartridge(&conn, 1, None).unwrap().tape_alerts,
            Some((
                "2026-10-07 09:00:00".to_string(),
                vec!["Not data grade".to_string()]
            ))
        );
    }

    /// `volume write`'s pre-flight block: the cartridge is found by the
    /// serial the write just read off the chip, its journalled page 0x17
    /// warns, and the chip figures are the fresh reading's. Only a chip
    /// whose serial could NOT be read falls back to the cartridge the volume
    /// is bound to; a serial that was read but is not registered is a
    /// different cartridge, and never borrows the bound one's figures. With
    /// neither, the chip reading alone is shown.
    #[test]
    fn preflight_lines_find_the_cartridge_by_its_chip_serial_or_its_binding() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO cartridges (id, barcode, media_type, nominal_capacity, serial_number)
             VALUES (1, 'EW7VWMVKF6', 'LTO-6', 2500000000000, 'EW7VWMVKF6')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
             VALUES (9, 'L6-0001', 'lto', 'p', 2500000000000, 'initialized')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cartridge_contacts (id, cartridge_id, operation, device)
             VALUES (1, 1, 'volume verify', '/dev/nst0')",
            [],
        )
        .unwrap();
        let worn = HP_0X17.replace(
            "Total unrecovered write errors: 0",
            "Total unrecovered write errors: 1",
        );
        conn.execute(
            "INSERT INTO log_page_journal (contact_id, device_sg, trigger, page_code, ok,
                tool_argv, decoded, tapectl_version)
             VALUES (1, '/dev/sg0', 'volume verify', 23, 1, '[]', ?1, 't')",
            [&worn],
        )
        .unwrap();

        let chip = parse_mam(LTO6_SAMPLE);
        assert_eq!(chip.serial.as_deref(), Some("EW7VWMVKF6"));
        let text = preflight_lines(&conn, 9, &chip).join("\n");
        assert!(
            text.contains("WARNING: worn cartridge? the drive counts 1 unrecovered write"),
            "{text}"
        );
        assert!(
            text.contains("chip: 1 load(s)"),
            "the fresh chip reading: {text}"
        );

        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (1, 9)",
            [],
        )
        .unwrap();
        // A serial read off the chip but not registered: some other
        // cartridge is loaded, so the bound one's worn figures are not its.
        let mut stranger = chip.clone();
        stranger.serial = Some("NOT-REGISTERED".into());
        assert!(!preflight_lines(&conn, 9, &stranger)
            .join("\n")
            .contains("WARNING"));
        // No serial readable at all: the volume's binding names the
        // cartridge, the only evidence of which tape this is.
        let mut unread = chip.clone();
        unread.serial = None;
        assert!(preflight_lines(&conn, 9, &unread)
            .join("\n")
            .contains("WARNING: worn cartridge?"));

        // Neither: the chip alone, and "no reading" said for the drive.
        let text = preflight_lines(&conn, 404, &stranger).join("\n");
        assert!(text.contains("page 0x17: no reading recorded"), "{text}");
    }

    /// OQ12 (ADR-0012 item 216): the write's wear block reaches stderr only
    /// when the hardware raised something; figures alone are an INFO event
    /// (the session log, and stderr under `-v`). Undone, the figures would
    /// print on stderr before every write.
    #[test]
    fn wear_figures_alone_are_information_and_a_raised_count_is_a_warning() {
        let stats = |uw| Wear {
            volume_stats: Some((
                "2026-11-04 04:00:00".to_string(),
                VolumeStatistics {
                    unrecovered_write_errors: Some(uw),
                    unrecovered_read_errors: Some(0),
                    ..VolumeStatistics::default()
                },
            )),
            ..Wear::default()
        };
        assert!(matches!(WearNotice::of(&stats(0)), WearNotice::Info(l) if !l.is_empty()));
        match WearNotice::of(&stats(2)) {
            WearNotice::Stderr(lines) => assert!(
                lines
                    .iter()
                    .any(|l| l.starts_with("WARNING: worn cartridge?")),
                "{lines:?}"
            ),
            other => panic!("a raised count is a warning: {other:?}"),
        }
    }
}
