//! A version read across cartridges (#478, tapectl 1.7.0;
//! `volume-format-v3.md` §5.3, ADR-0012 items 89, 131 and 266).
//!
//! A staging's slices may be held as ranges on several volumes (any staging
//! may be, item 288). `restore unit`, `restore file` and `restore volume` of
//! such a version are planned here, before the first cartridge is asked for:
//!
//! - **The start.** A restore may start on any tape of the span (item 266,
//!   R7): the cartridge it was named (`--from`) or found loaded, whatever it
//!   holds. It is read for the slices it holds when they come, and the
//!   others are asked for in slice order. Where the other cartridges are not
//!   offered (nobody at the terminal, or the answer "I do not have it") the
//!   restore takes the files this tape holds whole and lists the rest.
//! - **A slice on no live volume** is not a refusal (item 266 and D17 replace
//!   item 131's, a Layout 2 rule): it is left out of the plan and listed, with
//!   where the catalog last saw it ([`Planned::unheld`]), and the restore takes
//!   the files the live holders give whole and lists the rest.
//! - **The fewest cartridges, in slice order.** From the start, each next
//!   cartridge is the holder of the next slice that reads furthest, a live
//!   volume that holds the version whole first; a quarantined holder only
//!   when no volume in service holds the slice (the last resort, as in the
//!   repair of a damaged slice). No cartridge is left while it holds the next
//!   slice.
//!
//! Who holds a slice is [`slice_holders::holders_of_set`]'s answer, the same
//! test the repair of a damaged slice asks ([`slice_holders::holders_of`]):
//! a `completed` or `range` write with the slice `written`, at or before the
//! tape's end as the catalog recorded its seal (§5.1 R3 and R5), on a live
//! volume. The plan is the restore's positions, one per slice in slice order,
//! each naming the volume it is read from; the supply asks for each next
//! cartridge as it comes to it.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{params, Connection};

use super::WritePositionInfo;
use crate::error::{Result, TapectlError};
use crate::volume::slice_holders::{self, Holder, Standing};

/// A leg of a restore's plan: the consecutive slices it reads from one
/// volume, one cartridge of its plan. Neither a member's Run nor a catalog
/// range: a leg is what this restore reads from that cartridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Leg {
    pub volume_id: i64,
    pub first: i64,
    pub last: i64,
}

impl Leg {
    /// `slice 4`, or `slices 4 to 6`.
    pub(crate) fn describe(&self) -> String {
        slices_phrase(self.first, self.last)
    }
}

/// `slice 4`, or `slices 4 to 6`.
pub(crate) fn slices_phrase(first: i64, last: i64) -> String {
    if first == last {
        format!("slice {first}")
    } else {
        format!("slices {first} to {last}")
    }
}

/// The cartridges `positions` are read from, in order: each leg of
/// consecutive positions on one volume. One leg for a version held whole.
pub(crate) fn legs(positions: &[WritePositionInfo]) -> Vec<Leg> {
    let mut legs: Vec<Leg> = Vec::new();
    for wp in positions {
        match legs.last_mut() {
            Some(leg) if leg.volume_id == wp.volume_id => leg.last = wp.slice_number,
            _ => legs.push(Leg {
                volume_id: wp.volume_id,
                first: wp.slice_number,
                last: wp.slice_number,
            }),
        }
    }
    legs
}

/// `2, 7 to 9`: slice numbers, ascending, as runs.
fn numbers_phrase(numbers: &[i64]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < numbers.len() {
        let mut j = i;
        while j + 1 < numbers.len() && numbers[j + 1] == numbers[j] + 1 {
            j += 1;
        }
        parts.push(if i == j {
            numbers[i].to_string()
        } else {
            format!("{} to {}", numbers[i], numbers[j])
        });
        i = j + 1;
    }
    let noun = if numbers.len() == 1 {
        "slice"
    } else {
        "slices"
    };
    format!("{noun} {}", parts.join(", "))
}

/// One slice of the stage set, as `stage create` recorded it.
struct SliceRow {
    number: i64,
    size_bytes: i64,
    sha256_plain: String,
    sha256_encrypted: String,
    encrypted_bytes: i64,
}

/// What a restore across cartridges reads, and what no live volume holds.
pub(super) struct Planned {
    /// Every slice of the set a live volume holds, in slice order, each with
    /// the volume and tape file it is read from.
    pub positions: Vec<WritePositionInfo>,
    /// The slices on no live volume, each with the words that say so and
    /// where the catalog last saw it: the reason every file in it is listed.
    pub unheld: BTreeMap<i64, String>,
}

/// Plan the restore of `stage_set_id` (`unit_name` version `version`) that
/// starts on the volume `start_label`, which holds `start`: its written
/// slices of the set, a range, in tape order. Returns the slices of the set a
/// live volume holds, in slice order, each with the volume and tape file it
/// is read from, and the others by number with their reason (item 266, D17).
/// See the module doc.
pub(super) fn plan_across(
    conn: &Connection,
    unit_name: &str,
    version: i64,
    stage_set_id: i64,
    start_label: &str,
    start: Vec<WritePositionInfo>,
) -> Result<Planned> {
    if start.is_empty() {
        return Err(TapectlError::Other(format!(
            "no data for unit \"{unit_name}\" on volume \"{start_label}\""
        )));
    }
    let slices = slices_of(conn, stage_set_id)?;
    let on_start: BTreeMap<i64, WritePositionInfo> =
        start.into_iter().map(|wp| (wp.slice_number, wp)).collect();

    // Every live holder of every slice, by volume.
    let held = slice_holders::holders_of_set(conn, stage_set_id)?;
    let mut by_slice: BTreeMap<i64, Vec<Holder>> = BTreeMap::new();
    let mut by_volume: HashMap<i64, BTreeMap<i64, Holder>> = HashMap::new();
    for h in held {
        by_volume
            .entry(h.holder.volume_id)
            .or_default()
            .insert(h.slice_number, h.holder.clone());
        by_slice.entry(h.slice_number).or_default().push(h.holder);
    }

    // A slice on no live volume is listed, not refused (item 266, D17).
    let missing: Vec<i64> = slices
        .iter()
        .map(|s| s.number)
        .filter(|n| !on_start.contains_key(n) && !by_slice.contains_key(n))
        .collect();
    let unheld = if missing.is_empty() {
        BTreeMap::new()
    } else {
        unheld_reasons(conn, unit_name, version, stage_set_id, &missing)?
    };

    let n = slices.len() as i64;
    let row = |number: i64| slices.iter().find(|s| s.number == number);
    let mut plan: Vec<WritePositionInfo> = Vec::with_capacity(slices.len());
    let mut next = 1;
    // The start cartridge, for as long as it holds the next slice.
    while let Some(wp) = on_start.get(&next) {
        plan.push(wp.clone());
        next += 1;
    }
    while next <= n {
        // The start cartridge's own slices are read from it, whatever its
        // standing (starting there was the operator's call, item 266): a
        // retired tape that is the only copy left still gives its range.
        if let Some(wp) = on_start.get(&next) {
            plan.push(wp.clone());
            next += 1;
            continue;
        }
        let candidates = by_slice.get(&next).map(Vec::as_slice).unwrap_or_default();
        // How far a volume reads on from `next`, and whether it holds every
        // slice of the version.
        let reach = |volume_id: i64| -> i64 {
            let held = &by_volume[&volume_id];
            let mut last = next;
            while held.contains_key(&(last + 1)) {
                last += 1;
            }
            last
        };
        let whole = |volume_id: i64| by_volume[&volume_id].len() as i64 == n;
        // A slice on no live volume is skipped, and only if it is in
        // `unheld`: a slice in neither is a bug, said by name.
        if candidates.is_empty() {
            if unheld.contains_key(&next) {
                next += 1;
                continue;
            }
            return Err(not_planned(unit_name, version, next));
        }
        let Some(pick) = candidates.iter().min_by_key(|h| {
            (
                h.standing != Standing::InService,
                !whole(h.volume_id),
                std::cmp::Reverse(reach(h.volume_id)),
                h.volume_id,
            )
        }) else {
            return Err(not_planned(unit_name, version, next));
        };
        let last = reach(pick.volume_id);
        let held = &by_volume[&pick.volume_id];
        for number in next..=last {
            let (Some(s), Some(h)) = (row(number), held.get(&number)) else {
                // `reach` counts only slices the volume holds, so this is a
                // slice the stage set has no row for: nothing to plan.
                continue;
            };
            plan.push(WritePositionInfo {
                stage_set_id,
                volume_id: h.volume_id,
                slice_number: number,
                position: h.position.to_string(),
                sha256_plain: s.sha256_plain.clone(),
                sha256_encrypted: s.sha256_encrypted.clone(),
                encrypted_bytes: s.encrypted_bytes,
                size_bytes: s.size_bytes,
            });
        }
        next = last + 1;
    }
    Ok(Planned {
        positions: plan,
        unheld,
    })
}

/// A slice the plan could place nowhere and that is not listed as unheld: the
/// catalog and the plan disagree.
fn not_planned(unit_name: &str, version: i64, slice: i64) -> TapectlError {
    TapectlError::Other(format!(
        "unit \"{unit_name}\" version {version}: slice {slice} is on no cartridge the plan can \
         read and is not among those on no live volume. The catalog disagrees with itself; \
         `tapectl audit` names the rows. Nothing was read from tape."
    ))
}

/// The stage set's slices, in slice order.
fn slices_of(conn: &Connection, stage_set_id: i64) -> Result<Vec<SliceRow>> {
    let mut stmt = conn.prepare(
        "SELECT slice_number, sha256_plain, sha256_encrypted, encrypted_bytes, size_bytes
           FROM stage_slices WHERE stage_set_id = ?1
          ORDER BY slice_number",
    )?;
    let rows = stmt
        .query_map(params![stage_set_id], |r| {
            Ok(SliceRow {
                number: r.get(0)?,
                sha256_plain: r.get(1)?,
                sha256_encrypted: r.get(2)?,
                encrypted_bytes: r.get(3)?,
                size_bytes: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The reason a version's slices on no live volume give for the files in
/// them (item 266, D17; item 89's facts, no longer a refusal): which slices,
/// where the catalog last saw them, and what would bring them back. The one
/// text is every missing slice's. It holds no parenthesis: a listed file is
/// `path (reason)` and a reader splits the line at the last one.
fn unheld_reasons(
    conn: &Connection,
    unit_name: &str,
    version: i64,
    stage_set_id: i64,
    missing: &[i64],
) -> Result<BTreeMap<i64, String>> {
    let traces = slice_holders::traces_of_set(conn, stage_set_id)?;
    // What each volume the catalog saw a missing slice on says of it, in
    // volume order of first mention.
    let mut seen: Vec<(String, String, Vec<i64>)> = Vec::new();
    for t in traces.iter().filter(|t| missing.contains(&t.slice_number)) {
        let why = if t.given_up {
            "is given up, retired or erased".to_string()
        } else if t.position_status == "pending" {
            "planned it, but its tape ended before it".to_string()
        } else if !crate::policy::coverage::status_holds_slices(&t.write_status) {
            format!("holds it in a write that is {}", t.write_status)
        } else if t.position_status != "written" {
            format!("records it {}", t.position_status)
        } else if !t.in_service {
            "is not in service, and holds no bytes a restore may read".to_string()
        } else {
            "holds it, but the catalog records it past where that tape ended".to_string()
        };
        match seen
            .iter_mut()
            .find(|(label, w, _)| *label == t.label && *w == why)
        {
            Some((_, _, numbers)) => {
                if !numbers.contains(&t.slice_number) {
                    numbers.push(t.slice_number)
                }
            }
            None => seen.push((t.label.clone(), why, vec![t.slice_number])),
        }
    }
    let saw = if seen.is_empty() {
        " The catalog records no tape that ever held them.".to_string()
    } else {
        format!(
            " Where the catalog saw them: {}.",
            seen.iter()
                .map(|(label, why, numbers)| format!(
                    "\"{label}\" {why} for {}",
                    numbers_phrase(numbers)
                ))
                .collect::<Vec<_>>()
                .join("; ")
        )
    };
    let placeholders = missing
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let staged: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM stage_slices
              WHERE stage_set_id = ?1 AND slice_number IN ({placeholders})
                AND staging_path IS NOT NULL AND released_at IS NULL"
        ),
        params![stage_set_id],
        |r| r.get(0),
    )?;
    let next = if staged == missing.len() as i64 {
        " They are still staged: an ordinary `tapectl volume write` writes them onto another \
         cartridge, and the restore can then read them."
    } else {
        " A tape this catalog does not know that holds them is brought into it by `tapectl \
         catalog rebuild --from-volume`."
    };
    let text = format!(
        "unit \"{unit_name}\" version {version}: {} of it {} on no live volume, so the files \
         in {} are left out.{saw}{next}",
        numbers_phrase(missing),
        if missing.len() == 1 { "is" } else { "are" },
        if missing.len() == 1 { "it" } else { "them" },
    );
    Ok(missing.iter().map(|&n| (n, text.clone())).collect())
}

/// What a restore across cartridges says when nobody is at the terminal to
/// change them (#478, item 266): `subject` is held on `legs`, tapectl swaps
/// no cartridge without a person (`--yes` cannot load one), so it restores
/// the files its own cartridge holds whole and lists the rest.
pub(super) fn unattended_note(conn: &Connection, subject: &str, legs: &[Leg]) -> String {
    let cartridges: Vec<String> = legs
        .iter()
        .map(|r| {
            let label: String = conn
                .query_row(
                    "SELECT label FROM volumes WHERE id = ?1",
                    params![r.volume_id],
                    |row| row.get(0),
                )
                .unwrap_or_else(|_| format!("volume {}", r.volume_id));
            format!(
                "{} from \"{label}\" ({})",
                r.describe(),
                slice_holders::shelf_of(conn, r.volume_id, &label).describe()
            )
        })
        .collect();
    format!(
        "{subject} is held across cartridges ({}), and tapectl swaps no cartridge without a \
         person at the terminal (--yes cannot load one): the files this cartridge holds whole \
         are restored and the rest are listed, with the cartridges that hold them. Run it from \
         a terminal and it asks for each cartridge in turn.",
        cartridges.join(", then ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wp(volume_id: i64, slice_number: i64) -> WritePositionInfo {
        WritePositionInfo {
            stage_set_id: 1,
            volume_id,
            slice_number,
            position: (slice_number + 3).to_string(),
            sha256_plain: String::new(),
            sha256_encrypted: String::new(),
            encrypted_bytes: 0,
            size_bytes: 0,
        }
    }

    #[test]
    fn legs_group_consecutive_slices_of_one_volume() {
        let plan = [wp(1, 1), wp(1, 2), wp(2, 3), wp(3, 4), wp(3, 5)];
        let got: Vec<(i64, String)> = legs(&plan)
            .iter()
            .map(|r| (r.volume_id, r.describe()))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, "slices 1 to 2".to_string()),
                (2, "slice 3".to_string()),
                (3, "slices 4 to 5".to_string()),
            ]
        );
        assert!(legs(&[]).is_empty());
    }

    #[test]
    fn slice_numbers_read_as_runs() {
        assert_eq!(numbers_phrase(&[7]), "slice 7");
        assert_eq!(numbers_phrase(&[2, 7, 8, 9]), "slices 2, 7 to 9");
        assert_eq!(numbers_phrase(&[1, 2]), "slices 1 to 2");
    }
}
