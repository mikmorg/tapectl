//! The one TapeAlert flag reader (issue #340, #303): which flags each
//! journalled page 0x2E capture raised ([`journal_flags`]), and every
//! contact on which one was ([`tape_alert_sightings`]). `report health`,
//! `audit`'s TapeAlert findings, `drive poll`, the wear warning and the
//! cartridge health verdict all read flags here; [`super::alert_flags`]
//! says what each flag asks of the operator. Moved out of `cli::report`
//! (review round 2's T3) so the tape and policy modules stop calling up
//! into the CLI for it; the report renders what this returns.

use rusqlite::Connection;

use crate::error::Result;
use crate::tape::alert_flags;

/// Every TapeAlert flag a decoded page 0x2E lists, in page order:
/// `(flag number, name, raised)`.
///
/// sg_logs prints one line per parameter, `  <name>: <0|1>`, in parameter
/// order, and TapeAlert's parameter code IS the flag number (1..=64,
/// SSC-3) — so the flag number is the line's ordinal among flag lines. The
/// two places sg_logs spells the code itself agree: "Obsolete (28h)" is the
/// 40th line and "Reserved parameter code 0x3d" the 61st (pinned in the
/// tests against the real HP LTO-6 decode). The header line, an identity
/// header, and anything else without a `: 0`/`: 1` tail is not a flag line
/// and is not counted. `": 1"` is raised — the same criterion
/// `parse_sg_logs_page` counts `tape_alerts` by, so the two agree.
pub(crate) fn tape_alert_flag_lines(decoded: &str) -> Vec<(u8, String, bool)> {
    let mut out = Vec::new();
    for line in decoded.lines() {
        let line = line.trim();
        let Some(idx) = line.rfind(": ") else {
            continue;
        };
        let raised = match line[idx + 2..].trim() {
            "1" => true,
            "0" => false,
            _ => continue,
        };
        let number = u8::try_from(out.len() + 1).unwrap_or(u8::MAX);
        out.push((number, line[..idx].to_string(), raised));
    }
    out
}

/// The raised flags of a decoded page 0x2E: `(flag number, name)`. Empty
/// for a page with nothing raised — and for text that is not a 0x2E decode.
pub(crate) fn raised_tape_alert_flags(decoded: &str) -> Vec<(u8, String)> {
    tape_alert_flag_lines(decoded)
        .into_iter()
        .filter(|(_, _, raised)| *raised)
        .map(|(n, name, _)| (n, name))
        .collect()
}

/// The raised flags of one journalled 0x2E capture, and whether their
/// numbers came from the bytes (issue #303).
///
/// The bytes are the observation (`log_page_journal.raw`, one LOG SENSE per
/// contact) and carry each flag's parameter code, which IS its number; the
/// decode is sg_logs' rendering of those bytes and numbers a flag only by its
/// line's position. So a whole page's bytes decide which flags are raised
/// and their numbers; the decode supplies the names, by position, only when
/// it lists exactly the parameters the bytes do, in order (otherwise the
/// position names another flag), and SSC-3's name or the code stands in.
/// Without a whole page — a capture journalled before the bytes were whole,
/// or damaged — the decode's line order is all there is, as before.
pub(crate) fn journal_flags(
    raw: Option<&[u8]>,
    decoded: Option<&str>,
) -> (Vec<(u8, String)>, bool) {
    let lines = decoded.map(tape_alert_flag_lines).unwrap_or_default();
    let Some(params) = raw.and_then(alert_flags::flags_from_page) else {
        return (
            decoded.map(raised_tape_alert_flags).unwrap_or_default(),
            false,
        );
    };
    let decode_matches = lines.len() == params.len()
        && params
            .iter()
            .enumerate()
            .all(|(i, p)| p.code == i as u16 + 1 && lines[i].2 == p.raised);
    let flags = params
        .iter()
        .enumerate()
        .filter(|(_, p)| p.raised)
        .map(|(i, p)| {
            let number = u8::try_from(p.code).unwrap_or(u8::MAX);
            let name = if decode_matches {
                lines[i].1.clone()
            } else if let Some(n) = alert_flags::ssc3_name(p.code) {
                n.to_string()
            } else {
                match lines.get(i) {
                    // A one-line-per-parameter decode names parameter i.
                    Some((_, n, true)) if lines.len() == params.len() => n.clone(),
                    _ => format!("parameter {:#06x}", p.code),
                }
            };
            (number, name)
        })
        .collect();
    (flags, true)
}

/// The `=== page 0x2e ===` section of a `health_logs.raw_log` blob (the
/// shape `Sweep::health` writes), or `None` when the blob has none.
fn tape_alert_section_of_raw_log(raw_log: &str) -> Option<String> {
    let marker = format!("=== page 0x{:02x} ===", alert_flags::PAGE);
    let mut section: Option<String> = None;
    for line in raw_log.lines() {
        match &mut section {
            None if line.trim() == marker => section = Some(String::new()),
            None => {}
            Some(_) if line.trim().starts_with("=== page 0x") => break,
            Some(s) => {
                s.push_str(line);
                s.push('\n');
            }
        }
    }
    section
}

/// Where a sighting's flags were read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TapeAlertSource {
    /// A `log_page_journal` row for page 0x2E (the observation itself).
    Journal { row_id: i64 },
    /// A `health_logs` row's `raw_log` — a contact the journal has no 0x2E
    /// row for (pre-023, or a skipped insert). `row_id` is the health row.
    HealthLog { row_id: i64 },
}

/// One contact on which page 0x2E said something was raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TapeAlertSighting {
    /// `None` only for a pre-021 health row, which had no contact to name.
    pub(crate) contact_id: Option<i64>,
    /// The command verbatim (`cartridge_contacts.operation`); with no
    /// contact, the reading kind (`health_logs.operation`).
    pub(crate) operation: Option<String>,
    /// When the page was read (`captured_at`), or the health row's
    /// `logged_at` when it is the source.
    pub(crate) at: String,
    pub(crate) drive_serial: Option<String>,
    pub(crate) cartridge_barcode: Option<String>,
    /// `(flag number, name)`, page order. Empty only when
    /// `health_logs.tape_alerts` is non-zero but no decode is left to name
    /// the flags from.
    pub(crate) flags: Vec<(u8, String)>,
    /// `health_logs.tape_alerts` for the same contact — the count the
    /// capturing build parsed. `None` when no health row recorded one.
    pub(crate) recorded_count: Option<i64>,
    pub(crate) source: TapeAlertSource,
    /// Issue #303: the flag numbers are the page's parameter codes, read
    /// from the journalled bytes (`log_page_journal.raw`). `false` when no
    /// whole page was there to read them from — a `health_logs.raw_log`
    /// source, or a damaged capture — and they are the decode's line order.
    pub(crate) codes_from_bytes: bool,
}

impl TapeAlertSighting {
    /// The journal's flags and the capturing parser's count disagree.
    pub(crate) fn disagrees(&self) -> bool {
        matches!(self.recorded_count, Some(n) if n != self.flags.len() as i64)
    }

    /// What the raised flags ask of the operator, worst first (issue #303):
    /// the drive, the cartridge, cleaning, or not said.
    pub(crate) fn classes(&self) -> Vec<alert_flags::AlertClass> {
        let codes: Vec<u16> = self.flags.iter().map(|(n, _)| u16::from(*n)).collect();
        alert_flags::classes(&codes)
    }
}

/// Every non-zero TapeAlert on record, oldest first: journal 0x2E rows with
/// a raised flag in their decode, then `health_logs` rows with
/// `tape_alerts > 0` whose contact the journal did not already speak for.
/// The whole table, no `LIMIT`, no `--volume`: a TapeAlert is a drive or
/// medium event and the first one may be older than the last fifty
/// readings.
pub(crate) fn tape_alert_sightings(conn: &Connection) -> Result<Vec<TapeAlertSighting>> {
    let mut out: Vec<TapeAlertSighting> = Vec::new();

    let mut stmt = conn.prepare(
        "SELECT j.id, j.contact_id, j.captured_at, j.decoded,
                cc.operation, d.serial, c.barcode,
                (SELECT h.tape_alerts FROM health_logs h
                  WHERE h.contact_id = j.contact_id ORDER BY h.id DESC LIMIT 1),
                j.raw
         FROM log_page_journal j
         LEFT JOIN cartridge_contacts cc ON cc.id = j.contact_id
         LEFT JOIN drives d ON d.id = cc.drive_id
         LEFT JOIN cartridges c ON c.id = cc.cartridge_id
         WHERE j.page_code = ?1 AND j.ok = 1 AND (j.decoded IS NOT NULL OR j.raw IS NOT NULL)
         ORDER BY j.captured_at, j.id",
    )?;
    #[allow(clippy::type_complexity)]
    let journal: Vec<(
        i64,
        Option<i64>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<Vec<u8>>,
    )> = stmt
        .query_map([alert_flags::PAGE], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (row_id, contact_id, at, decoded, operation, serial, barcode, recorded, raw) in journal {
        let (flags, codes_from_bytes) = journal_flags(raw.as_deref(), decoded.as_deref());
        // A contact whose journal shows nothing raised is not a sighting —
        // unless its health row says otherwise, which the second query
        // catches (`spoken_for` only excludes contacts surfaced here).
        if flags.is_empty() {
            continue;
        }
        out.push(TapeAlertSighting {
            contact_id,
            operation,
            at,
            drive_serial: serial,
            cartridge_barcode: barcode,
            flags,
            recorded_count: recorded,
            source: TapeAlertSource::Journal { row_id },
            codes_from_bytes,
        });
    }
    let spoken_for: Vec<i64> = out.iter().filter_map(|s| s.contact_id).collect();

    let mut stmt = conn.prepare(
        "SELECT h.id, h.contact_id, h.logged_at, h.operation, h.tape_alerts, h.raw_log,
                cc.operation, d.serial, c.barcode
         FROM health_logs h
         LEFT JOIN cartridge_contacts cc ON cc.id = h.contact_id
         LEFT JOIN drives d ON d.id = cc.drive_id
         LEFT JOIN cartridges c ON c.id = cc.cartridge_id
         WHERE h.tape_alerts > 0
         ORDER BY h.logged_at, h.id",
    )?;
    let health = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (row_id, contact_id, at, kind, count, raw_log, operation, serial, barcode) in health {
        if contact_id.is_some_and(|c| spoken_for.contains(&c)) {
            continue;
        }
        let flags = raw_log
            .as_deref()
            .and_then(tape_alert_section_of_raw_log)
            .map(|s| raised_tape_alert_flags(&s))
            .unwrap_or_default();
        out.push(TapeAlertSighting {
            contact_id,
            operation: operation.or(kind),
            at,
            drive_serial: serial,
            cartridge_barcode: barcode,
            flags,
            recorded_count: Some(count),
            source: TapeAlertSource::HealthLog { row_id },
            codes_from_bytes: false,
        });
    }
    // Journal rows and health rows were each in time order; interleave.
    out.sort_by(|a, b| a.at.cmp(&b.at));
    Ok(out)
}
