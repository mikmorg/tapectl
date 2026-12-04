//! The floor read again at the commit (A-2 with LC-1, #613; ADR-0012 item
//! 323), every write restating the status it read (item 331,
//! [`restate_status`]), and the test hook between a destructive command's
//! prompt and the transaction that commits it.

use rusqlite::Connection;

use super::impacts::{refuse_last_eligible_copy, retire_impacts};
use crate::error::{Result, TapectlError};

/// The consent a destructive command asks once its Tier-3 floor has passed
/// (ADR-0008). The floor's refusal is an `Err` of its own, before this.
pub(crate) enum Tier {
    /// No prompt.
    One,
    /// Consent is asked; the facts include these, each a line of
    /// `below_policy_facts` (a version left below its resolved policy).
    Two { below_policy: Vec<String> },
}

/// What an `apply` that reads the floor again at the commit came to.
pub(crate) enum Commit<T> {
    /// Written and committed.
    Done(T),
    /// The floor, read again inside the transaction
    /// ([`refuse_if_the_floor_moved`]), refused: the transaction was dropped
    /// and nothing was written. The refusal is the command's error.
    FloorMoved(TapectlError),
}

// A test's step between a destructive command's prompt and the transaction
// that commits it (A-2 with LC-1, #613; ADR-0012 item 323): another command,
// on another connection, changing what the prompt was answered on. One-shot:
// the step is taken before it runs, so a step that itself runs a retirement
// does not run again inside it.
#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_THE_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn before_the_commit() {
    if let Some(step) = BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take()) {
        step();
    }
}

#[cfg(not(test))]
pub(crate) fn before_the_commit() {}

/// **The retire family's floor, read again inside the transaction that
/// commits the change** (A-2 with LC-1, #613; ADR-0012 item 323).
///
/// The floor before the prompt ([`refuse_last_eligible_copy`]) is what the
/// operator answers, and it stays as it is. But a prompt can wait for
/// minutes, and another command can retire, erase or quarantine the unit's
/// other copy meanwhile: two retirements of a unit's last two copies, run
/// together, each passed the floor before this. So each of `volume retire`,
/// `cartridge retire`, `cartridge mark-erased` and `volume compact-finish`
/// begins an IMMEDIATE transaction after the prompt (a second writer waits
/// for it; `db::busy` rule 2) and calls this first, inside it, for every
/// volume it gives up: the same [`retire_impacts`] and
/// [`refuse_last_eligible_copy`] the prompt's check ran. A refusal here is
/// returned before anything is written, the caller drops the transaction,
/// and the words say what changed since the prompt and that nothing was
/// changed, then the floor's own reading with its remedies.
///
/// Like the floor, it takes no `force`: nothing reaches past it.
pub(crate) fn refuse_if_the_floor_moved(
    tx: &Connection,
    act: &str,
    volumes: &[(i64, &str)],
) -> Result<()> {
    for (vol_id, label) in volumes {
        let impacts = retire_impacts(tx, *vol_id)?;
        if let Err(floor) = refuse_last_eligible_copy(tx, act, label, &impacts) {
            return Err(the_floor_moved(act, &floor));
        }
    }
    Ok(())
}

/// The words of a Tier-3 floor that passed before the prompt and refuses
/// when it is read again inside the transaction that commits the change
/// (ADR-0012 item 323): what changed since the prompt, that nothing was
/// changed, then the floor's own reading, `floor`, with its remedies. The
/// retire family's ([`refuse_if_the_floor_moved`]) and `unit
/// mark-tape-only`'s (item 331), one text.
pub(crate) fn the_floor_moved(act: &str, floor: &dyn std::fmt::Display) -> TapectlError {
    TapectlError::Other(format!(
        "cannot {act}: the catalog changed since the question was answered. A copy \
         that counted then no longer counts (another command retired, erased or \
         quarantined it in the meantime), and the last-copy floor, read again just \
         before the change was written, now refuses. Nothing was changed.\n\
         \n\
         What the floor says now:\n\
         \n\
         {floor}"
    ))
}

/// A table whose `status` column an R3 command writes ([`restate_status`]).
#[derive(Clone, Copy)]
pub(crate) enum StatusTable {
    Volumes,
    Cartridges,
    Units,
    Snapshots,
}

impl StatusTable {
    fn name(self) -> &'static str {
        match self {
            StatusTable::Volumes => "volumes",
            StatusTable::Cartridges => "cartridges",
            StatusTable::Units => "units",
            StatusTable::Snapshots => "snapshots",
        }
    }
}

/// What a write that restates the status it read ([`restate_status`]) says
/// when the row changed (ADR-0012 item 331).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum IfTheRowChanged {
    /// The command refuses: the error is its own (exit 2), ending "Nothing
    /// was changed.", and the caller's transaction is dropped with nothing
    /// in it written.
    Refuse,
    /// `cartridge erase`'s record step, after a physical erase that cannot
    /// be undone: the transaction is dropped as for
    /// [`IfTheRowChanged::Refuse`], and the caller reports the error as a
    /// warning that the catalog was not updated, the erase standing
    /// (`volume::erase`, ADR-0012 2026-10-07 item 33): never a reversal of
    /// the erase, never exit 2. The words stop at what changed; the
    /// warning says the rest.
    WarnAfterTheErase,
}

/// **Every R3 write restates the status it read** (ADR-0012 item 331,
/// "Restate every write"): `UPDATE <table> SET status = <to> WHERE id =
/// <id> AND status = <read>`, `read` being the status the command's
/// question was answered on. When no row changed, another command changed
/// the row since: the `Err` names the row (`named`, its table and id), the
/// status read and the status found, inside the caller's transaction,
/// which `?` drops, so nothing else in it commits.
pub(crate) fn restate_status(
    tx: &Connection,
    act: &str,
    (table, id, named): (StatusTable, i64, &str),
    read: &str,
    to: &str,
    if_changed: IfTheRowChanged,
) -> Result<()> {
    let table = table.name();
    let changed = tx.execute(
        &format!("UPDATE {table} SET status = ?1 WHERE id = ?2 AND status = ?3"),
        rusqlite::params![to, id, read],
    )?;
    if changed == 1 {
        return Ok(());
    }
    let found: Option<String> = rusqlite::OptionalExtension::optional(tx.query_row(
        &format!("SELECT status FROM {table} WHERE id = ?1"),
        rusqlite::params![id],
        |r| r.get(0),
    ))?;
    let now = match found {
        Some(found) => format!("is {found} now"),
        None => "is no longer in the catalog".to_string(),
    };
    let tail = match if_changed {
        IfTheRowChanged::Refuse => " Nothing was changed.",
        IfTheRowChanged::WarnAfterTheErase => "",
    };
    Err(TapectlError::Other(format!(
        "cannot {act}: the row changed since the question was answered. {named} (the \
         {table} row, id {id}) was read as {read} and {now}: another command changed it in \
         the meantime, and this change, written only over the status that was read, \
         matched nothing.{tail}"
    )))
}
