use std::process;

use thiserror::Error;

/// An io error that names what was being done and where (review 15 X3-3):
/// a bare `?` on an `io::Error` prints the OS's words alone (`Read-only file
/// system (os error 30)`), naming neither the step nor the path. The kind is
/// kept, so a caller that matches on it still can, and `?` still makes the
/// error [`TapectlError::Io`].
pub(crate) trait IoAt<T> {
    /// `cannot {what} {path}: {the OS's words}`.
    fn at(self, what: &str, path: &std::path::Path) -> std::io::Result<T>;
}

impl<T> IoAt<T> for std::io::Result<T> {
    fn at(self, what: &str, path: &std::path::Path) -> std::io::Result<T> {
        self.map_err(|e| {
            std::io::Error::new(e.kind(), format!("cannot {what} {}: {e}", path.display()))
        })
    }
}

/// Exit codes per design: 0=success, 1=warnings, 2=errors/violations.
///
/// Mirrors the convention `audit` already established (`src/cli/audit.rs`):
/// 0=clean, 1=warning, 2=violation. `db fsck` (src/main.rs) computes its exit
/// code against these same constants — see `fsck_exit_code` (issue #45/H10).
/// `volume verify` has its own three, below (issue #356), and `audit`'s
/// errors exit [`EXIT_AUDIT_ERROR`] (issue #408).
pub const EXIT_SUCCESS: i32 = 0;
pub const EXIT_WARNING: i32 = 1;
pub const EXIT_ERROR: i32 = 2;

/// `volume verify`: the verify FAILED and PROVED THE MEDIUM BAD — at least
/// one mismatch is medium evidence, so the volume's condition is (or already
/// was) `quarantined` and it no longer counts as a copy (ADR-0012, the
/// 2026-09-17 amendment). The remedy is another cartridge.
///
/// CTO ruling, 2026-09-28 (issue #356): exit codes are an interface, and a
/// failed verify has two outcomes with opposite remedies. Until then both
/// exited 2, and a script — the systemd timers' health ping, `first-run.sh`
/// step 13 — could tell them apart only by parsing `--json`. Now 2 is
/// reachable from `volume verify` ONLY through a quarantine; every other
/// failure is [`EXIT_VERIFY_INCONCLUSIVE`] — every error the command
/// returns, and a command line that does not parse, whose usage error clap
/// would otherwise exit 2 with (`main`'s `parse_error_exit_code`).
pub const EXIT_VERIFY_MEDIUM_BAD: i32 = 2;

/// `volume verify`: INCONCLUSIVE — the verify reached no verdict about the
/// medium and the volume is untouched. A drive or transport failure (a read
/// error, a short read, an unreadable front index), a refusal before the
/// tape was read (no cartridge loaded, the wrong tape, a drive that cannot
/// read this generation, an unknown label, `--dry-run`), a command line
/// that does not parse (a missing label, a mistyped flag), or any other
/// error the command stopped on. The remedy is the drive, the cartridge in
/// it, or the command line — then verify again. Issue #356.
pub const EXIT_VERIFY_INCONCLUSIVE: i32 = 3;

/// The catalog was busy: another tapectl process held SQLite's write lock
/// for longer than this command would wait (issue #377). Not a verdict and
/// not a failure of the thing the command checks — the remedy is to run it
/// again later. 75 is sysexits' `EX_TEMPFAIL`, the conventional "temporary
/// failure, retry", chosen so it can never collide with a verdict code.
/// `volume verify` keeps its own contract instead (every error is
/// [`EXIT_VERIFY_INCONCLUSIVE`], which already means "try again").
pub const EXIT_CATALOG_BUSY: i32 = 75;

/// `audit`: the audit stopped on an ERROR and reached no verdict (ADR-0012,
/// the 2026-10-07 amendment, item 19; issue #408). 70 is sysexits'
/// `EX_SOFTWARE`. Until then every error exited 2, the code that means "at
/// least one violation", so a scheduled wrapper paged violations for an
/// audit that never ran. Now 2 is reachable from `audit` only through a
/// violation — as #356 made `volume verify`'s 2 reachable only through a
/// quarantine. A busy catalog keeps [`EXIT_CATALOG_BUSY`].
pub const EXIT_AUDIT_ERROR: i32 = 70;

/// The write family's exit table (ADR-0012, the 2026-10-07 amendment, item
/// 20; issue #408): `volume write`, `volume resume` and `collection run` all
/// exit
///
/// - 0 sealed and confirmed;
/// - 2 an error with the medium untouched — refused before anything was
///   written, or a usage error ([`EXIT_ERROR`]);
/// - 3 confirm inconclusive, as `volume verify`'s 3
///   ([`EXIT_WRITE_CONFIRM_INCONCLUSIVE`]);
/// - 4 interrupted, resumable with `volume resume`
///   ([`EXIT_WRITE_INTERRUPTED`]);
/// - 5 aborted, the session cannot resume ([`EXIT_WRITE_ABORTED`]);
/// - 6 the medium proven bad and quarantined ([`EXIT_WRITE_MEDIUM_BAD`]);
/// - 75 the catalog busy ([`EXIT_CATALOG_BUSY`]).
///
/// Before it, every one of these failures exited 2, and a script driving a
/// write could not tell "load the right tape" from "resume" from "replace
/// the cartridge" without parsing the message.
pub const EXIT_WRITE_CONFIRM_INCONCLUSIVE: i32 = 3;
/// See [`EXIT_WRITE_CONFIRM_INCONCLUSIVE`]: interrupted, resumable.
pub const EXIT_WRITE_INTERRUPTED: i32 = 4;
/// See [`EXIT_WRITE_CONFIRM_INCONCLUSIVE`]: aborted, not resumable.
pub const EXIT_WRITE_ABORTED: i32 = 5;
/// See [`EXIT_WRITE_CONFIRM_INCONCLUSIVE`]: the medium proven bad.
pub const EXIT_WRITE_MEDIUM_BAD: i32 = 6;

/// `cartridge erase`'s exit table (ADR-0012 2026-10-12 items 51-52), in the
/// write family's style and with its numbers where the meaning is the same:
///
/// - 0 erased and verified — File 0 reads back blank and the chip serial is
///   unchanged; also a blank tape (nothing to erase) and `--dry-run`;
/// - 2 refused, the medium untouched ([`EXIT_ERROR`]): no cartridge, a
///   write-protected one, a live copy the catalog still counts, a label that
///   was not confirmed, a contradiction between the tape and the catalog,
///   the chip serial unreadable before the erase, a chip naming another
///   cartridge just before it, or a usage error;
/// - 3 the erase ran and its read-back reached no verdict
///   ([`EXIT_ERASE_INCONCLUSIVE`]) — the tape could not be reopened for it,
///   File 0 unreadable and not provably blank, or the chip unreadable after
///   it; nothing was recorded;
/// - 4 the erase itself failed part-way ([`EXIT_ERASE_INCOMPLETE`]): the
///   tape may be partly erased — run the command again;
/// - 6 the read-back contradicts the erase ([`EXIT_ERASE_VERIFY_FAILED`]):
///   File 0 still holds what was there, or the chip reports a different
///   serial — the drive said done and the medium says otherwise;
/// - 75 the catalog busy ([`EXIT_CATALOG_BUSY`]).
pub const EXIT_ERASE_INCONCLUSIVE: i32 = 3;
/// See [`EXIT_ERASE_INCONCLUSIVE`]: the erase failed part-way.
pub const EXIT_ERASE_INCOMPLETE: i32 = 4;
/// See [`EXIT_ERASE_INCONCLUSIVE`]: the read-back contradicts the erase.
pub const EXIT_ERASE_VERIFY_FAILED: i32 = 6;

/// One row of the CLI's exit-code table: a code, what it means, and the
/// commands that exit with it in that meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitCodeRow {
    pub code: i32,
    pub meaning: &'static str,
    pub commands: &'static str,
}

const fn exit_row(code: i32, meaning: &'static str, commands: &'static str) -> ExitCodeRow {
    ExitCodeRow {
        code,
        meaning,
        commands,
    }
}

/// Every exit code tapectl exits with, in one table (ADR-0012 item 212): the
/// CLI reference renders it (`docs/cli/README.md`), and each command's own
/// `--help` states the codes it uses. Built from the constants above, so a
/// code cannot be renumbered here alone.
pub const EXIT_CODE_TABLE: &[ExitCodeRow] = &[
    exit_row(
        EXIT_SUCCESS,
        "done: the command did what it was asked, or what it checks is clean",
        "every command",
    ),
    exit_row(
        EXIT_WARNING,
        "done, with warnings: the work stands and something deserves a look",
        "`audit` (warnings only); `host check` (something tripped); `db fsck` (problems found, \
         repaired or not); `collection sync`, `status`, `plan` and `run` (an entry outside any \
         unit, a folder refused, a unit marked missing or refused); `drive poll` (a TapeAlert or \
         an unrecovered error); `drive cleaned` (the cleaning cartridge at or past its rated \
         life); `unit check-integrity` (a damaged or missing file); `unit discover` (a folder \
         refused or failed); `restore raw-volume` (a \
         damaged tape, every file named dumped and checked); `catalog rebuild` (a unit's \
         name or owner disagrees with the catalog's, left as it is, or a version on the tape \
         is not the catalog's version of that number)",
    ),
    exit_row(
        EXIT_ERROR,
        "an error, a usage error included: nothing was decided",
        "every command, except the meanings below",
    ),
    exit_row(
        EXIT_ERROR,
        "a verdict, not an error: at least one violation (`audit`); the medium proven bad and \
         the volume quarantined (`volume verify`); the configuration invalid (`config check`); \
         the database's integrity broken (`db fsck`); the catalog unreadable (`status`)",
        "`audit`, `volume verify`, `config check`, `db fsck`, `status`",
    ),
    exit_row(
        EXIT_ERROR,
        "refused, the medium untouched",
        "the commands that write a tape (`volume write`, `volume resume`, `collection run`) and \
         `cartridge erase`",
    ),
    exit_row(
        EXIT_VERIFY_INCONCLUSIVE,
        "inconclusive: no verdict about the medium, which is untouched; every error of \
         `volume verify`, a usage error after `verify` included",
        "`volume verify`; the commands that write a tape (sealed, the confirm inconclusive); \
         `cartridge erase` (erased, the read-back inconclusive)",
    ),
    exit_row(
        EXIT_WRITE_INTERRUPTED,
        "interrupted: `volume resume` continues the session (`cartridge erase`: the erase \
         failed part-way, run it again)",
        "the commands that write a tape, `cartridge erase`",
    ),
    exit_row(
        EXIT_WRITE_ABORTED,
        "aborted: the session cannot resume, write the label again",
        "the commands that write a tape",
    ),
    exit_row(
        EXIT_WRITE_MEDIUM_BAD,
        "the medium proven bad: the volume is quarantined (`cartridge erase`: the read-back \
         contradicts the erase)",
        "the commands that write a tape, `cartridge erase`",
    ),
    exit_row(
        EXIT_AUDIT_ERROR,
        "no verdict: the audit stopped on an error, a usage error after `audit` included",
        "`audit`",
    ),
    exit_row(
        EXIT_CATALOG_BUSY,
        "busy: another tapectl process held the catalog (or the drive) too long; nothing \
         changed, run it again",
        "every command that opens the catalog, except `volume verify` (3); `drive poll` and \
         `drive eject` when a command holds the drive",
    ),
    exit_row(
        crate::signal::EXIT_SIGNALLED_TWICE,
        "stopped at once: a second Ctrl-C (or SIGTERM, SIGHUP) before the first was acted on; \
         a write session is left for `volume resume`",
        "every command",
    ),
    exit_row(
        101,
        "a defect in tapectl (a panic): the message names where; please report it",
        "every command",
    ),
];

/// How a write-family command ended, ordered from best to worst — the
/// order `collection run` reports "the worst outcome among its copies" by
/// (6 > 5 > 4 > 3 > 2 > 0, ADR-0012 2026-10-07 item 20). A busy catalog
/// is not an outcome here: it is decided only when no outcome was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WriteOutcome {
    /// 0: sealed and confirmed.
    Sealed,
    /// 2: an error with the medium untouched.
    Untouched,
    /// 3: the seal is on the tape, the confirm reached no verdict.
    ConfirmInconclusive,
    /// 4: interrupted; `volume resume` continues the session.
    Interrupted,
    /// 5: aborted; the session cannot resume.
    Aborted,
    /// 6: the medium proven bad; the volume is quarantined.
    Quarantined,
}

impl WriteOutcome {
    /// This outcome's exit code.
    pub const fn exit_code(self) -> i32 {
        match self {
            WriteOutcome::Sealed => EXIT_SUCCESS,
            WriteOutcome::Untouched => EXIT_ERROR,
            WriteOutcome::ConfirmInconclusive => EXIT_WRITE_CONFIRM_INCONCLUSIVE,
            WriteOutcome::Interrupted => EXIT_WRITE_INTERRUPTED,
            WriteOutcome::Aborted => EXIT_WRITE_ABORTED,
            WriteOutcome::Quarantined => EXIT_WRITE_MEDIUM_BAD,
        }
    }

    /// The worst of `outcomes` ([`WriteOutcome::Sealed`] for none).
    pub fn worst(outcomes: impl IntoIterator<Item = WriteOutcome>) -> WriteOutcome {
        outcomes.into_iter().max().unwrap_or(WriteOutcome::Sealed)
    }

    /// The outcome an error out of a write-family command stands for: the
    /// worst one any error in its chain is classified as, or `None` when
    /// none is — an error before anything was written.
    pub fn of(err: &anyhow::Error) -> Option<WriteOutcome> {
        tapectl_errors(err)
            .filter_map(TapectlError::write_outcome)
            .max()
    }
}

/// How a command's ERRORS map to an exit code — decided from the parsed
/// command before it runs, so the errors raised before the command's own
/// module is reached (the database, the config, an uninitialised home) map
/// the same way as its own. `main` asks [`ErrorContract::exit_code`] once,
/// with whatever error the invocation returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorContract {
    /// Every command without a contract of its own: [`EXIT_ERROR`], or
    /// [`EXIT_CATALOG_BUSY`] when the catalog was busy.
    Ordinary,
    /// `volume verify` (issue #356): every error is
    /// [`EXIT_VERIFY_INCONCLUSIVE`], a busy catalog included — "no verdict,
    /// try again" is already what 3 means.
    Verify,
    /// `audit` (issue #408): every error is [`EXIT_AUDIT_ERROR`], except a
    /// busy catalog, which keeps [`EXIT_CATALOG_BUSY`] so the scheduled
    /// wrapper's "retry later, no fail ping" arm still sees it.
    Audit,
    /// The write family (issue #408, [`WriteOutcome`]): an error the write
    /// path classified exits its outcome's code; an unclassified one was
    /// raised before anything was written, so it exits [`EXIT_ERROR`], or
    /// [`EXIT_CATALOG_BUSY`] when the catalog was busy. A usage error keeps
    /// clap's 2, which the table gives it.
    Write,
    /// `cartridge erase` (ADR-0012 2026-10-12): a classified erase error
    /// exits its code ([`EXIT_ERASE_INCONCLUSIVE`] and its siblings); an
    /// unclassified one was raised before the tape was written, so it exits
    /// [`EXIT_ERROR`], or [`EXIT_CATALOG_BUSY`] when the catalog was busy.
    Erase,
}

impl ErrorContract {
    /// The exit code for `err`, an error this contract's command returned.
    pub fn exit_code(self, err: &anyhow::Error) -> i32 {
        let busy = || {
            crate::db::busy::is_catalog_busy(err)
                || tapectl_errors(err).any(|e| {
                    crate::db::busy::is_busy_error(e)
                        || matches!(e, TapectlError::VolumeBusy { .. })
                })
        };
        match self {
            ErrorContract::Verify => EXIT_VERIFY_INCONCLUSIVE,
            ErrorContract::Audit if busy() => EXIT_CATALOG_BUSY,
            ErrorContract::Audit => EXIT_AUDIT_ERROR,
            ErrorContract::Write => match WriteOutcome::of(err) {
                Some(outcome) => outcome.exit_code(),
                None if busy() => EXIT_CATALOG_BUSY,
                None => EXIT_ERROR,
            },
            ErrorContract::Erase => match TapectlError::erase_exit_code_of(err) {
                Some(code) => code,
                None if busy() => EXIT_CATALOG_BUSY,
                None => EXIT_ERROR,
            },
            ErrorContract::Ordinary if busy() => EXIT_CATALOG_BUSY,
            ErrorContract::Ordinary => EXIT_ERROR,
        }
    }

    /// The exit code for a command line under this contract that did not
    /// PARSE (clap's usage error), or `None` to keep clap's own (2). A
    /// verify or an audit whose command line is wrong has read nothing and
    /// reached no verdict, so it must not exit with the code its verdict
    /// table gives 2 (issues #356, #408).
    pub fn usage_error_code(self) -> Option<i32> {
        match self {
            ErrorContract::Verify => Some(EXIT_VERIFY_INCONCLUSIVE),
            ErrorContract::Audit => Some(EXIT_AUDIT_ERROR),
            ErrorContract::Ordinary | ErrorContract::Write | ErrorContract::Erase => None,
        }
    }
}

#[derive(Error, Debug)]
#[allow(dead_code)]
pub enum TapectlError {
    /// An error whose `--json` document carries facts beside its message
    /// (ADR-0012 item 212): a command that refuses with a JSON report (a
    /// retirement's impact, a consent refused) returns it this way instead
    /// of printing the report and then failing, which put two documents on
    /// stdout. Under `--json` `main` prints ONE document, `payload`'s keys
    /// with `error` and `exit_code` beside them ([`json_error_document`]).
    /// Everything else is the wrapped error's: its text (this variant adds
    /// none and has no source, so nothing prints twice), its exit code and
    /// every classification of it ([`TapectlError::unwrapped`]). Made with
    /// [`TapectlError::with_json`].
    #[error("{error}")]
    WithJson {
        payload: Box<serde_json::Value>,
        error: Box<TapectlError>,
    },

    // Database
    /// The SQLite text once, after "database error:". Not `#[from]`: that
    /// would also make the error this variant's `source()`, and `{:#}`
    /// ([`render`], `main`'s one error path) printed the text twice — the
    /// shape `Io` had until #354 (issue #363). The `From` impl below keeps
    /// `?` working.
    #[error("database error: {0}")]
    Database(rusqlite::Error),

    #[error("migration error: {0}")]
    Migration(String),

    /// Issue #377: another tapectl process held the catalog's write lock for
    /// longer than a long writer's retry budget (`db::busy`). Exits
    /// [`EXIT_CATALOG_BUSY`]. The text names what was being recorded, so
    /// the operator knows what did and did not land.
    #[error(
        "catalog busy: {0} — another tapectl command held the database's write lock for too \
         long. Nothing is wrong with the catalog; run the command again once the other one \
         has finished."
    )]
    CatalogBusy(String),

    /// Issue #233: `db::migrate` catches specifically
    /// `rusqlite_migration::Error::ForeignKeyCheck` — never any other
    /// migration failure, and never a match on `e.to_string()` — and
    /// surfaces this instead of the generic [`TapectlError::Migration`]
    /// above. `.foreign_key_check()` (on a migration that rebuilds a
    /// table) runs `PRAGMA foreign_key_check` with no table argument, i.e.
    /// whole-database, so a pre-existing orphan ANYWHERE — hand-edited,
    /// partially restored, recovered from a damaged file, or written by an
    /// older tapectl — trips it the instant any pending migration carrying
    /// the check runs. Left as the generic `Migration` variant, this made
    /// `db::open` fail with no path forward: `db fsck --repair`, the one
    /// tool that deletes orphans, could not open the very database that
    /// needed it (chicken and egg). `db::open_for_repair` is the way in —
    /// it never calls `migrate()`, so it is unaffected by this check.
    #[error(
        "database has foreign-key violations that block migration: {0}\n\
         run `tapectl db fsck` to see them, then `tapectl db fsck --repair`, which names what \
         it would delete and asks before it does, then retry the command that failed."
    )]
    DatabaseNeedsRepair(String),

    /// 2.6.0 (`docs/design/v2.6-install-plan.md` 7.1, T1.5): the copy
    /// `db::open` makes of an existing catalog before it changes its schema
    /// could not be written, or failed its check, so no migration ran. A
    /// busy catalog is not this: it stays a busy error, exit 75.
    #[error(
        "the catalog was not changed: this tapectl brings its schema from {from} to {to}, \
         makes a copy of it first, and could not: {why}"
    )]
    CatalogNotCopied { from: i64, to: i64, why: String },

    // Configuration
    #[error("configuration error: {0}")]
    Config(String),

    #[error("configuration file not found: {0}")]
    ConfigNotFound(String),

    /// Where an archive's files are could not be settled, or its config
    /// could not be written where it is (2.6.0: ADR-0012 item 372,
    /// `docs/design/v2.6-install-plan.md` 3.1, 3.3 and T1.4). The refusal is
    /// [`crate::config::LayoutRefusal`], which a caller branches on; its
    /// text is the whole message, with no prefix and no source, so nothing
    /// prints twice.
    #[error("{0}")]
    Layout(crate::config::LayoutRefusal),

    // Tenant
    #[error("tenant not found: {0}")]
    TenantNotFound(String),

    #[error("tenant already exists: {0}")]
    TenantAlreadyExists(String),

    /// The tenant still has units `audit` judges (active, tape-only or
    /// missing; LC-3, #613). The name is kept; the exit code is unchanged.
    #[error(
        "cannot delete tenant: it still has units (active, tape-only or missing) whose copies \
         its keys may open; move them to another tenant first with `tapectl tenant reassign \
         <TENANT> --to <OTHER>`"
    )]
    TenantHasActiveUnits,

    // Key management
    #[error("key not found: {0}")]
    KeyNotFound(String),

    #[error("key already exists: {0}")]
    KeyAlreadyExists(String),

    #[error("encryption error: {0}")]
    Encryption(String),

    /// An X25519 recipient offered for a write (ADR-0012 items 336 and 337):
    /// 2.2.0 writes only to post-quantum recipients. `shown` is the key
    /// shortened (`crypto::recipient::shorten`), never whole. `home`: the key
    /// is one the home's own catalog holds, made before 2.2.0, and the remedy
    /// is the fresh start; otherwise it was offered (`key import`, a value
    /// given) and the remedy is a post-quantum key in its place.
    #[error("{}", x25519_refusal(what, shown, *home))]
    X25519Recipient {
        what: String,
        shown: String,
        home: bool,
    },

    /// One file of a write would be sealed to more recipients than the
    /// header ceiling holds (`crypto::recipient::MAX_RECIPIENTS`, item 336).
    #[error(
        "one file of this write would be sealed to {count} recipients, more than the {limit} \
         whose age header fits in the {} bytes `catalog rebuild` reads to attest a slice \
         (ADR-0012 item 336): `tapectl key list` shows each tenant's active keys, and \
         `tapectl key rotate --tenant NAME` deactivates a tenant's keys and leaves it a new \
         primary and backup",
        crate::crypto::MAX_AGE_HEADER_BYTES
    )]
    TooManyRecipients { count: usize, limit: usize },

    /// A text offered as a recipient that is not one tapectl writes to and
    /// not an X25519 key either. `shown` is shortened, never whole, and never
    /// any part of a secret.
    #[error("{what} is not an age recipient ({shown}): {reason}")]
    NotARecipient {
        what: String,
        shown: String,
        reason: String,
    },

    // Unit
    #[error("unit not found: {0}")]
    UnitNotFound(String),

    #[error("unit already exists: {0}")]
    UnitAlreadyExists(String),

    #[error("nested unit detected: {0}")]
    NestedUnit(String),

    #[error("unit path does not exist: {0}")]
    UnitPathNotFound(String),

    // tar, the Layout 3 writer (volume-format-v3.md §3.1)
    #[error("tar error: {0}")]
    Tar(String),

    #[error("tar not found: {0}")]
    TarNotFound(String),

    // Volume / Tape
    #[error("volume not found: {0}")]
    VolumeNotFound(String),

    /// ADR-0012: `volume write`/`volume resume` refuse any volume whose
    /// catalog status is not `initialized` (`policy::coverage::is_write_target`).
    /// Not a Tier-2 risk judgement — `--force` never consults this, because
    /// there is nothing to override: it is a fact about the catalog row, and
    /// a sealed/retired/erased/quarantined volume is never a write target
    /// regardless of what tape happens to be loaded.
    ///
    /// This is the STATUS half of the write-target check only. The other
    /// half — a volume whose status still reads `initialized` but which
    /// already has a completed write recorded (`policy::coverage::
    /// has_completed_write`, ADR-0012's 2026-09-16 amendment, issue #199)
    /// — is deliberately a DIFFERENT variant ([`TapectlError::
    /// VolumeHasRecordedWrite`]): this variant's message asserts the
    /// status itself is the problem, which would be actively misleading
    /// for that case (the status genuinely IS `initialized`).
    #[error(
        "volume \"{label}\" is {status} and is not a write target (ADR-0012): only a volume \
         that `volume init` left `initialized` can be written, and a sealed volume is never \
         written again (ADR-0003). `--force` does not apply — this is a fact about the catalog \
         row, not a risk judgement. {}",
        write_target_way_on(.label, .status)
    )]
    VolumeNotWriteTarget { label: String, status: String },

    /// ADR-0012, amendment 2026-09-16 (issue #199): the sibling of
    /// [`TapectlError::VolumeNotWriteTarget`] for a volume whose
    /// `volumes.status` is `initialized` but which already has a
    /// *completed* write recorded (`policy::coverage::
    /// has_completed_write`) — most often `catalog rebuild --from-volume`
    /// attaching a rebuilt tape's contents to a stale `initialized` row
    /// without ever touching its status (#158 deliberately leaves an
    /// existing row's status alone). Also not a Tier-2 judgement and not
    /// `--force`-overridable, for the same reason as its sibling: this is
    /// a fact about the catalog row, not a risk call.
    #[error(
        "volume \"{label}\" already has a completed write recorded and is not a write target \
         (ADR-0012): its catalog row still reads `initialized`, but the `writes` table shows \
         bytes were already written to it — most likely `catalog rebuild --from-volume` \
         attached a rebuilt tape's contents to this row. `--force` does not apply. If that \
         tape is this volume, sealed by a write this catalog lost (it was restored from a \
         backup taken before the write), a full `tapectl volume verify {label}` and then \
         `tapectl volume resume {label}` adopt it as sealed (ADR-0012, 2026-09-29 later). To \
         write a real blank cartridge, run `tapectl volume init <new-label>` on it; the File 0 \
         check is the consent point (ADR-0010)."
    )]
    VolumeHasRecordedWrite { label: String },

    /// ADR-0012's 2026-09-17 amendment ("the status column is the
    /// operator's; a medium's condition is its own fact", issue #242): the
    /// THIRD half of the write-target check, alongside
    /// [`TapectlError::VolumeNotWriteTarget`]'s status test and
    /// [`TapectlError::VolumeHasRecordedWrite`]'s attached-write test.
    ///
    /// A separate variant rather than folding this into
    /// `VolumeNotWriteTarget` for the same reason `VolumeHasRecordedWrite`
    /// is its own variant: that variant's message asserts the STATUS is the
    /// problem ("volume X is {status} and is not a write target"), which
    /// would be actively misleading here — a volume a write-time contact
    /// check quarantined mid-session still reads `status = 'initialized'`
    /// (it never sealed), so the status genuinely IS the one value that
    /// admits a write. `observed_condition` is what refuses it. Not a
    /// Tier-2 risk judgement and not `--force`-overridable, for the same
    /// reason as its siblings: this is a fact the catalog recorded, not a
    /// risk call.
    #[error(
        "volume \"{label}\" is quarantined (ADR-0012, the 2026-09-17 amendment) and is not a \
         write target: a prior contact check found evidence this medium cannot be trusted, and \
         recorded it in `observed_condition` rather than `status`. `--force` does not apply — \
         this is a fact the catalog recorded, not a risk judgement. To write this cartridge \
         again, run `tapectl volume init <new-label>` on it; the File 0 check is the consent \
         point (ADR-0010)."
    )]
    VolumeQuarantined { label: String },

    /// #582: a `catalog rebuild` could not READ this volume's seal marker and
    /// quarantined the row it inserted (event `seal_unreadable`). Not an
    /// unsealed tape: it may carry a sealed volume the drive could not read
    /// then (ADR-0012 #277, ADR-0003). Neither `--force` nor `--yes` crosses it.
    #[error(
        "volume \"{label}\": the catalog was rebuilt from this tape and its seal marker could \
         not be READ then, which is not the same as the tape having none — it may carry a \
         SEALED volume. The row is quarantined, so this command will not write to it or resume \
         it as an unsealed one, and `--force` does not apply. Do not overwrite the tape. Read it \
         again (another drive, or after cleaning this one) and run `catalog rebuild --from-volume` \
         again into this catalog, which finishes the record as sealed while nothing has changed \
         the row since (`tapectl volume verify {label}` checks the tape against its own front \
         index; it neither clears the quarantine nor seals the row); what it holds \
         restores now with RESTORE.sh at tape file 2 and a tenant key or the escrow key \
         (`tapectl restore unit` finds nothing on it until a rebuild has read the seal \
         cleanly). Only if the tape is to be \
         given up: `tapectl volume retire {label}`, then `tapectl cartridge erase`, which asks \
         for the tape's label."
    )]
    VolumeSealUnreadable { label: String },

    /// Issue #376: another process holds this volume's session lock
    /// (`staging::lock::acquire_volume`) — a `volume init`, `write`,
    /// `resume` (through its confirm) or `verify` is running on it right
    /// now. A fact the kernel reports, not a risk judgement: ADR-0008 Tier
    /// 3, and neither `--force` nor `--yes` crosses it.
    #[error(
        "volume \"{label}\" has a live session: another tapectl process is running `volume \
         init`, `write`, `resume` or `verify` on it right now (it holds the volume's lock). \
         Refusing — acting on a live session would cut it out from under its writer. \
         `--force` does not apply. Wait for that command to finish; if it was killed, the \
         kernel has already released its lock and this refusal will not recur."
    )]
    VolumeSessionLive { label: String },

    /// Issue #461: a command that changes a volume's STATUS or place —
    /// `volume retire`, `cartridge retire`, `cartridge mark-erased`,
    /// `volume compact-finish`, `volume move` — found the volume's session
    /// lock held by a live `volume init`, `write`, `resume` or `verify`
    /// (`staging::lock::acquire_volume_to_change`). Nothing was changed. The
    /// session reads the volume's status as it seals; changing it underneath
    /// would be undone, or would undo the session. Unlike
    /// [`Self::VolumeSessionLive`] this is a "try again later": it exits
    /// [`EXIT_CATALOG_BUSY`] (75, through `db::busy::is_catalog_busy`), the
    /// code every command already uses for "something else is running; the
    /// state is untouched; retry". `holders` is empty or names the holding
    /// process (` (held by pid N: `tapectl volume write L`)`).
    #[error(
        "volume \"{label}\" has a live session{holders}: refusing to {action}. Nothing was \
         changed. A `volume init`, `write`, `resume` or `verify` is running on it right now \
         (it holds the volume's lock) and records the volume's status when it finishes, so \
         changing the volume under it would be undone or would undo it. `--force` and `--yes` \
         do not apply. Run this command again once that one has finished; if it was killed, \
         the kernel has already released its lock and this refusal will not recur."
    )]
    VolumeBusy {
        label: String,
        action: String,
        holders: String,
    },

    #[error("tape I/O error: {0}")]
    TapeIo(String),

    /// Issue #408: the medium is full — the drive refused a write with
    /// ENOSPC (its early-warning point). The one store failure a write
    /// session ABORTS on (ADR-0007: no salvage, a clean abort to an
    /// unsealed tape); every other failure leaves it resumable.
    /// Its text begins [`MEDIUM_FULL`], which the abort's recorded reason
    /// carries (`volume::write::aborted_at_the_medium_end`).
    #[error("tape full: {0}")]
    MediumFull(String),

    /// #388 (ADR-0012 items 166, 174): a tape write failed with EIO while
    /// Logical Block Protection was armed, from a block write or a filemark.
    /// With LBP armed this is how the drive reports a block whose CRC did not
    /// match the bytes it received, and st cannot tell it from any other
    /// EIO, so every such error is classified so. A write session retries
    /// once, from the planned start of the file holding the first block the
    /// drive did not accept, and leaves the session `interrupted` on a second
    /// (item 174); anywhere else it is a tape I/O error like any other.
    #[error("tape write refused with Logical Block Protection armed: {0}")]
    LbpRefusal(String),

    /// Issue #408: reading a STAGED file (the source of a tape write)
    /// failed — the disk, not the tape. Named apart from [`Self::TapeIo`],
    /// which it used to be reported as, so the operator looks at the right
    /// device.
    #[error("staged source read error: {0}")]
    SourceIo(String),

    /// The drive reported no cartridge in place (`GMT_DR_OPEN`), answered by
    /// the non-blocking probe every tape-touching command runs before its
    /// first blocking open (issue #152 for `volume init`, issue #355 for the
    /// rest). Its own variant, not a `TapeIo`: nothing was read or written,
    /// the fix is to load a cartridge, and `volume verify` maps it — like
    /// every verify that reached no verdict — to its "inconclusive" exit
    /// code rather than to the one that means the medium is bad (issue #356).
    ///
    /// The text is the one `volume init` has printed since #152; keep it.
    #[error("no cartridge loaded in {device}")]
    NoCartridgeLoaded { device: String },

    /// No device node is where the drive should be: the drive is switched
    /// off, unplugged, or at another path (review 17 U1). Raised at a
    /// command's first touch of the drive, before anything is opened, read
    /// or recorded (`tape::drive_identity::ensure_drive_answers`), so that a
    /// drive left off is said one way and not as a configuration error, a
    /// cartridge with no serial or a bare `os error 2`.
    ///
    /// Its own variant, as [`TapectlError::NoCartridgeLoaded`] is: nothing
    /// was read or written, so each contract gives it the code it gives any
    /// error raised before the drive was reached (2; `volume verify`'s 3).
    /// `why` is the operating system's word for the missing node.
    #[error("{}", crate::tape::drive_identity::no_drive_answers(.device, .why))]
    NoDriveAnswers { device: String, why: String },

    // The write family's classified failures (ADR-0012, 2026-10-07 item 20;
    // issue #408). Each is raised only once the write path KNOWS which
    // outcome it is, and carries the full operator text; [`WriteOutcome`]
    // and [`ErrorContract::Write`] read the variant for the exit code. Any
    // error a write path raises without one of these was raised before
    // anything was written.
    /// Exit 4: the session stopped — a signal, or a drive, staging or
    /// catalog error mid-session — and `volume resume` continues it.
    #[error("{0}")]
    WriteInterrupted(String),

    /// Exit 5: the session aborted and cannot resume (the medium ran out,
    /// a staged slice changed under the write).
    #[error("{0}")]
    WriteAborted(String),

    /// Exit 6: the medium was proven bad and the volume quarantined.
    #[error("{0}")]
    WriteQuarantined(String),

    /// Exit 3: the seal is on the tape and the confirm reached no verdict;
    /// `volume resume` re-enters it.
    #[error("{0}")]
    ConfirmInconclusive(String),

    // `cartridge erase`'s classified failures (ADR-0012 2026-10-12), read by
    // [`ErrorContract::Erase`]. Raised only once the tape has been written;
    // every refusal before that is unclassified and exits 2.
    /// Exit 3: the erase ran and the read-back reached no verdict.
    #[error("{0}")]
    EraseInconclusive(String),

    /// Exit 4: the erase itself failed part-way.
    #[error("{0}")]
    EraseIncomplete(String),

    /// Exit 6: the read-back contradicts the erase.
    #[error("{0}")]
    EraseVerifyFailed(String),

    // General
    /// A signal (SIGINT, SIGTERM or SIGHUP) asked the run to stop, and it
    /// stopped at a point it can be resumed or re-run from (issue #404).
    /// The text says where it stopped and what to run next
    /// (`crate::signal::check`).
    #[error("stopped by a signal: {0}")]
    Interrupted(String),

    /// `transparent`, not `"{0}"`: with `#[from]`, a `"{0}"` Display made the
    /// io error BOTH this variant's text and its `source()`, so the
    /// operator's `{:#}` rendering ([`render`]) printed it twice —
    /// `Permission denied (os error 13): Permission denied (os error 13)`
    /// (issue #354). `transparent` forwards Display and `source()` to the io
    /// error itself: its text once, then only a cause it genuinely carries.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// A layer of the 3-level policy chain could not be resolved (issue
    /// #114). Carries WHICH layer, because the remedy differs completely —
    /// editing a dotfile does not fix a dangling `archive_set_id` — and the
    /// error text alone cannot be branched on.
    #[error("{detail}")]
    PolicyUnresolvable { layer: PolicyLayer, detail: String },

    #[error("{0}")]
    Other(String),
}

impl TapectlError {
    /// `error`, carrying `payload` into its `--json` document (see
    /// [`TapectlError::WithJson`]). The plain-text error is `error`'s alone.
    pub fn with_json(payload: serde_json::Value, error: impl Into<TapectlError>) -> TapectlError {
        TapectlError::WithJson {
            payload: Box::new(payload),
            error: Box::new(error.into()),
        }
    }

    /// The error itself, through any [`TapectlError::WithJson`] around it.
    pub fn unwrapped(&self) -> &TapectlError {
        match self {
            TapectlError::WithJson { error, .. } => error.unwrapped(),
            other => other,
        }
    }

    /// The write-family outcome this error was classified as, if any
    /// (issue #408).
    pub fn write_outcome(&self) -> Option<WriteOutcome> {
        match self {
            TapectlError::WriteInterrupted(_) => Some(WriteOutcome::Interrupted),
            TapectlError::WriteAborted(_) => Some(WriteOutcome::Aborted),
            TapectlError::WriteQuarantined(_) => Some(WriteOutcome::Quarantined),
            TapectlError::ConfirmInconclusive(_) => Some(WriteOutcome::ConfirmInconclusive),
            _ => None,
        }
    }

    /// `cartridge erase`'s exit code for this error, if it is one of the
    /// erase's classified failures.
    pub fn erase_exit_code(&self) -> Option<i32> {
        match self {
            TapectlError::EraseInconclusive(_) => Some(EXIT_ERASE_INCONCLUSIVE),
            TapectlError::EraseIncomplete(_) => Some(EXIT_ERASE_INCOMPLETE),
            TapectlError::EraseVerifyFailed(_) => Some(EXIT_ERASE_VERIFY_FAILED),
            _ => None,
        }
    }

    /// [`Self::erase_exit_code`] of the first classified erase error in
    /// `err`'s chain.
    pub fn erase_exit_code_of(err: &anyhow::Error) -> Option<i32> {
        tapectl_errors(err).find_map(TapectlError::erase_exit_code)
    }

    /// An error raised once volume `label`'s write session holds state the
    /// tape and the catalog share — its `writes` rows are planned, or it is
    /// writing — and that nothing classified more precisely (issue #408).
    /// The session is resumable: rows left `in_progress` are swept to
    /// `interrupted` on the next open. So it is [`Self::WriteInterrupted`],
    /// with its text kept and the resume named; an error already classified
    /// is returned unchanged.
    ///
    /// The `volume resume` it names is right while the session's rows say
    /// something reached the tape. When they do not (the rows are still
    /// `planned`), `main` names the command that proceeds instead, from the
    /// catalog ([`render`]).
    pub fn in_write_session(self, label: &str) -> TapectlError {
        if self.write_outcome().is_some() {
            return self;
        }
        TapectlError::WriteInterrupted(format!("{self}{}", resumable_tail(label)))
    }
}

/// How [`TapectlError::MediumFull`]'s text begins: the reason an abort at
/// the medium's end records says so in these words (#544).
pub(crate) const MEDIUM_FULL: &str = "tape full: ";

/// The tail [`TapectlError::in_write_session`] gives its text: the `volume
/// resume` that continues the session.
fn resumable_tail(label: &str) -> String {
    format!(
        " — volume \"{label}\"'s write session stopped part-way and is left resumable: fix \
         the cause, reload the same cartridge and run `tapectl volume resume {label}`"
    )
}

/// [`resumable_tail`] found at the end of `text`: the text before it and
/// the label it names. `None` for any other text, among them the other
/// interrupted-write texts that name `volume resume` in words of their own.
fn split_resumable_tail(text: &str) -> Option<(&str, &str)> {
    let head = text.strip_suffix('`')?;
    let (_, label) = head.rsplit_once("`tapectl volume resume ")?;
    let cause = text.strip_suffix(resumable_tail(label).as_str())?;
    Some((cause, label))
}

/// What comes after a write session that stopped, when `volume resume`
/// would refuse it ([`crate::volume::write::StoppedWrite`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum AfterStop {
    /// The session was planned and never started, so nothing reached the
    /// tape: `volume abort` clears it, then the volume is written again,
    /// with the flags the write recorded with its session.
    AbortThenWrite { flags: Vec<String> },
    /// No session is left open: the volume is written again, with the
    /// flags the stopped write was given (#544, ADR-0012 items 218 and 249).
    Write { flags: Vec<String> },
}

/// The hint that replaces [`resumable_tail`] for `after`, after `cause`.
fn after_stop_text(cause: &str, label: &str, after: &AfterStop) -> String {
    let write = |flags: &[String]| {
        let mut cmd = format!("tapectl volume write {label}");
        for f in flags {
            cmd.push(' ');
            cmd.push_str(f);
        }
        cmd
    };
    match after {
        AfterStop::AbortThenWrite { flags } => format!(
            "{cause} — volume \"{label}\"'s write session was planned and never started, so \
             nothing reached the tape and there is nothing to resume. Clear it with `tapectl \
             volume abort {label}`, then run `{}` again",
            write(flags)
        ),
        AfterStop::Write { flags } => format!(
            "{cause} — volume \"{label}\" has no write session left open, so there is nothing \
             to resume: run `{}` again",
            write(flags)
        ),
    }
}

/// The volume labels this catalog holds within reach of `typed`, for a
/// `volume not found` (ADR-0012 item 216): the label that differs from it
/// in case alone, else those at the smallest edit distance, ignoring case,
/// when it is small for the label's length (at most 2, and at most a third
/// of it). None when nothing is near, or when more than three are equally
/// near: a guess among many helps nobody.
fn nearest_labels<'l>(typed: &str, labels: &'l [String]) -> Vec<&'l str> {
    let typed_lower = typed.to_lowercase();
    let typed_len = typed_lower.chars().count();
    let limit = (typed_len / 3).min(2);
    let mut best: Option<usize> = None;
    let mut near: Vec<&str> = Vec::new();
    for label in labels {
        if label == typed {
            continue;
        }
        let d = edit_distance(&typed_lower, &label.to_lowercase());
        if d > limit {
            continue;
        }
        match best {
            Some(b) if d > b => {}
            Some(b) if d == b => near.push(label.as_str()),
            _ => {
                best = Some(d);
                near = vec![label.as_str()];
            }
        }
    }
    if near.len() > 3 {
        return Vec::new();
    }
    near.sort_unstable();
    near
}

/// Levenshtein distance, by characters.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = Vec::with_capacity(b.len() + 1);
        cur.push(i + 1);
        for (j, cb) in b.iter().enumerate() {
            let substitute = prev[j] + usize::from(ca != *cb);
            cur.push(substitute.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// ` — did you mean "L6-0001"?` (or `"A" or "B"`) for `typed`, or nothing.
fn did_you_mean(typed: &str, labels: &[String]) -> String {
    let near = nearest_labels(typed, labels);
    if near.is_empty() {
        return String::new();
    }
    let quoted: Vec<String> = near.iter().map(|l| format!("\"{l}\"")).collect();
    format!(" — did you mean {}?", quoted.join(" or "))
}

/// Every [`TapectlError`] in `err`'s chain, each seen through any
/// [`TapectlError::WithJson`] around it: what every classification of an
/// error reads, so a JSON payload never changes an exit code or a message.
fn tapectl_errors(err: &anyhow::Error) -> impl Iterator<Item = &TapectlError> {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<TapectlError>())
        .map(TapectlError::unwrapped)
}

/// The JSON payload `err` carries for its `--json` document, if a
/// [`TapectlError::WithJson`] in its chain gives one (the outermost).
pub fn json_payload(err: &anyhow::Error) -> Option<&serde_json::Value> {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<TapectlError>())
        .find_map(|e| match e {
            TapectlError::WithJson { payload, .. } => Some(payload.as_ref()),
            _ => None,
        })
}

/// The one JSON document an error is under `--json` (ADR-0012 item 212):
/// `{"error": text, "exit_code": code}` ([`crate::render::json_error`]), with
/// `payload`'s keys beside them when the error carries one (an object's keys
/// merged, `error` and `exit_code` winning; anything else as `details`).
pub fn json_error_document(
    text: &str,
    code: i32,
    payload: Option<&serde_json::Value>,
) -> serde_json::Value {
    let error = crate::render::json_error(text, code);
    let mut doc = match payload {
        Some(serde_json::Value::Object(map)) => serde_json::Value::Object(map.clone()),
        Some(other) => serde_json::json!({ "details": other }),
        None => return error,
    };
    if let (Some(doc), serde_json::Value::Object(error)) = (doc.as_object_mut(), error) {
        doc.extend(error);
    }
    doc
}

/// Whether [`render`] reads the catalog for `err`: a `volume not found`, or
/// an interrupted write session's hint. `main` opens the catalog only then.
pub fn render_reads_catalog(err: &anyhow::Error) -> bool {
    tapectl_errors(err).any(|e| {
        matches!(
            e,
            TapectlError::VolumeNotFound(_) | TapectlError::WriteInterrupted(_)
        )
    })
}

/// The catalog at `db_file`, opened read-only for [`render`]: never created,
/// never migrated, and `None` when it cannot be opened or is busy for long.
pub fn open_catalog_for_render(db_file: &std::path::Path) -> Option<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let conn = rusqlite::Connection::open_with_flags(
        db_file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.busy_timeout(std::time::Duration::from_millis(500))
        .ok()?;
    Some(conn)
}

/// How the operator reads `err` (`{err:#}`), completed from the catalog
/// when one is given, by one query each (ADR-0012 items 216 and 220):
///
/// - a `volume not found` gains the nearest label this catalog holds,
///   ignoring case (` — did you mean "L6-0001"?`), and nothing when none
///   is near;
/// - an interrupted write's `volume resume` hint
///   ([`TapectlError::in_write_session`]) is replaced by the command that
///   proceeds when the session's rows say nothing reached the tape
///   ([`crate::volume::write::stopped_write`]): `volume abort` then `volume
///   write` for a session only planned, `volume write` when none is open.
///
/// Every lookup that fails keeps the text as it is. The error itself, and
/// so the exit code, is unchanged.
pub fn render(err: &anyhow::Error, catalog: Option<&rusqlite::Connection>) -> String {
    let text = format!("{err:#}");
    let Some(conn) = catalog else {
        return text;
    };
    let found = tapectl_errors(err).find(|e| {
        matches!(
            e,
            TapectlError::VolumeNotFound(_) | TapectlError::WriteInterrupted(_)
        )
    });
    match found {
        Some(TapectlError::VolumeNotFound(label)) => match volume_labels(conn) {
            Ok(labels) => format!("{text}{}", did_you_mean(label, &labels)),
            Err(_) => text,
        },
        Some(TapectlError::WriteInterrupted(_)) => match after_stop(conn, &text) {
            Some(replaced) => replaced,
            None => text,
        },
        _ => text,
    }
}

/// Every volume label in the catalog: a small table, read whole.
fn volume_labels(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT label FROM volumes")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    rows.collect()
}

/// [`render`]'s second half: `text` with its [`resumable_tail`] replaced,
/// when the catalog says `volume resume` would refuse the session.
fn after_stop(conn: &rusqlite::Connection, text: &str) -> Option<String> {
    use crate::volume::write::{stopped_write, StoppedWrite};
    let (cause, label) = split_resumable_tail(text)?;
    let after = match stopped_write(conn, label).ok()? {
        StoppedWrite::Planned => AfterStop::AbortThenWrite {
            flags: planned_session_flags(conn, label),
        },
        StoppedWrite::NothingOpen => AfterStop::Write {
            flags: newest_session_flags(conn, label),
        },
        StoppedWrite::Open { .. } | StoppedWrite::Other => return None,
    };
    Some(after_stop_text(cause, label, &after))
}

/// [`render`]'s hint, made by `volume write` itself (#544): it knows the
/// flags it was given, where the catalog keeps them only once a session was
/// planned. With no session left open, `err`'s resumable tail is replaced by
/// the write again with `flags`; any other error, or state, is returned
/// unchanged for [`render`] to judge.
pub(crate) fn with_stopped_write_hint(
    err: TapectlError,
    conn: &rusqlite::Connection,
    label: &str,
    flags: &[String],
) -> TapectlError {
    use crate::volume::write::{stopped_write, StoppedWrite};
    let TapectlError::WriteInterrupted(text) = &err else {
        return err;
    };
    let Some((cause, named)) = split_resumable_tail(text) else {
        return err;
    };
    if named != label || !matches!(stopped_write(conn, label), Ok(StoppedWrite::NothingOpen)) {
        return err;
    }
    TapectlError::WriteInterrupted(after_stop_text(
        cause,
        label,
        &AfterStop::Write {
            flags: flags.to_vec(),
        },
    ))
}

/// The flags the newest write session of `label` recorded with it, whatever
/// became of it (`session::WriteIntent`); none when there is no record.
pub(crate) fn newest_session_flags(conn: &rusqlite::Connection, label: &str) -> Vec<String> {
    let dir: Option<String> = conn
        .query_row(
            "SELECT w.session_dir FROM writes w JOIN volumes v ON v.id = w.volume_id
             WHERE v.label = ?1 AND w.session_dir IS NOT NULL
             ORDER BY w.id DESC LIMIT 1",
            [label],
            |r| r.get(0),
        )
        .ok();
    dir.and_then(|d| {
        crate::volume::session::WriteIntent::read(std::path::Path::new(&d))
            .ok()
            .flatten()
    })
    .map(|intent| intent.flags())
    .unwrap_or_default()
}

/// `tapectl volume write <label>` with the flags of its newest session
/// ([`newest_session_flags`]): the write again that a remedy names after
/// `volume abort` (ADR-0012 item 349 Q38, item 350 Q44).
pub(crate) fn write_again_command(conn: &rusqlite::Connection, label: &str) -> String {
    let mut write = format!("tapectl volume write {label}");
    for flag in newest_session_flags(conn, label) {
        write.push(' ');
        write.push_str(&flag);
    }
    write
}

/// The flags the write of `label`'s planned session recorded with it
/// (`session::WriteIntent`), as `volume write` takes them; none when there
/// is no record or it cannot be read.
fn planned_session_flags(conn: &rusqlite::Connection, label: &str) -> Vec<String> {
    let dir: Option<String> = conn
        .query_row(
            "SELECT w.session_dir FROM writes w JOIN volumes v ON v.id = w.volume_id
             WHERE v.label = ?1 AND w.status = 'planned' AND w.session_dir IS NOT NULL
             ORDER BY w.id LIMIT 1",
            [label],
            |r| r.get(0),
        )
        .ok();
    dir.and_then(|d| {
        crate::volume::session::WriteIntent::read(std::path::Path::new(&d))
            .ok()
            .flatten()
    })
    .map(|intent| intent.flags())
    .unwrap_or_default()
}

impl From<rusqlite::Error> for TapectlError {
    fn from(e: rusqlite::Error) -> Self {
        TapectlError::Database(e)
    }
}

/// Which layer of `policy::resolve`'s dotfile > archive_set > defaults chain
/// failed (issue #114).
///
/// Exists so a caller can give the operator an action that is actually
/// correct. `audit` previously told them to "fix the [policy] section in
/// <unit>/.tapectl-unit.toml" no matter which layer broke — advice that
/// sends someone to edit a file that is not the problem when the real fault
/// is in the catalog or in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyLayer {
    /// `config.toml`'s `[defaults]` — a bad value there affects every unit.
    Defaults,
    /// The unit's `archive_sets` row: missing, or holding unparseable data.
    ArchiveSet,
    /// The unit's own `.tapectl-unit.toml`.
    Dotfile,
}

impl PolicyLayer {
    /// The concrete thing an operator should go and fix.
    ///
    /// Takes the unit path because only the dotfile remedy is unit-scoped;
    /// the other two point at shared state, which is itself worth conveying —
    /// a `[defaults]` fault is not one unit's problem.
    /// `config_file` is the config's own path where the layout is split
    /// ([`crate::config::Config::split_file`]); `None` keeps the words of a
    /// single folder.
    pub fn remedy(&self, unit_path: Option<&str>, config_file: Option<&std::path::Path>) -> String {
        match self {
            PolicyLayer::Defaults => {
                let file = config_file.map_or_else(
                    || "~/.tapectl/config.toml".to_string(),
                    |f| f.display().to_string(),
                );
                format!("fix the [defaults] section in {file} (it affects every unit)")
            }
            PolicyLayer::ArchiveSet => {
                "fix the unit's archive set — `tapectl archive-set list` to find it, \
                 `tapectl archive-set edit <name>` to correct it, or re-point the unit \
                 with `tapectl unit init --archive-set <name>`"
                    .to_string()
            }
            PolicyLayer::Dotfile => format!(
                "fix {}/.tapectl-unit.toml",
                unit_path.unwrap_or("<unit path>")
            ),
        }
    }
}

/// Convenience type alias for collection results.
pub type Result<T> = std::result::Result<T, TapectlError>;

/// Report an error already rendered and exit `code` (ADR-0012 item 212): an
/// `error: ` line on stderr and, under `--json` (`json` true), also one JSON
/// document on stdout, `{"error": text, "exit_code": code}`, so a script
/// reading stdout gets a document whatever happened. The exit code is the
/// same either way.
pub fn exit_reporting(text: &str, code: i32, json: bool) -> ! {
    exit_reporting_with(text, code, json, None)
}

/// [`exit_reporting`] for an error that may carry a JSON payload
/// ([`json_payload`]): under `--json` its keys join the one document
/// ([`json_error_document`]); the text path is unchanged.
pub fn exit_reporting_with(
    text: &str,
    code: i32,
    json: bool,
    payload: Option<&serde_json::Value>,
) -> ! {
    if json {
        crate::render::print_json(&json_error_document(text, code, payload));
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    // The `error:` line goes to stderr under `--json` too: item 212 puts the
    // error on stdout as JSON for a program, and the person (and every script
    // that reads a refusal from stderr, first-run.sh among them) still sees
    // it where it always was.
    eprintln!("error: {text}");
    process::exit(code);
}

/// The warning a write-family command prints, and then exits 0 on, when a
/// step AFTER a copy was sealed and confirmed fails (ADR-0012 2026-10-07
/// item 33): the copy stands, so the failure is not a write outcome and the
/// command does not exit 2. It names the copy, the `step` that did not
/// finish and why, and `finish` — the command that finishes that step on
/// its own — or says that none does. One wording for every such step:
/// `collection run`'s release of staging, the move after a write, and recording
/// what followed a sealed copy.
pub fn unfinished_after_seal(
    volume: &str,
    step: &str,
    err: &dyn std::fmt::Display,
    finish: Option<&str>,
) -> String {
    let finish = match finish {
        Some(cmd) => format!("To finish it: {cmd}"),
        None => "No tapectl command finishes it afterwards.".to_string(),
    };
    format!(
        "warning: volume \"{volume}\" is sealed and confirmed and counts as a copy, but {step} \
         did not finish: {err}. The tape needs nothing. {finish}"
    )
}

/// [`TapectlError::X25519Recipient`]'s text: the fresh start for a key of the
/// home (made before 2.2.0, item 337), a post-quantum key in its place for one
/// offered (anyone can make an X25519 key today).
fn x25519_refusal(what: &str, shown: &str, home: bool) -> String {
    if home {
        format!(
            "{what} is an X25519 recipient ({shown}), a key made before 2.2.0: tapectl 2.2.0 \
             writes only to post-quantum (mlkem768x25519) recipients, age1pq1…, and a home \
             whose keys were made before 2.2.0 is read, never written from. The remedy is a \
             fresh start: a new 2.2.0 home, whose tenant, operator and escrow keys are \
             post-quantum (ADR-0012 item 337)"
        )
    } else {
        format!(
            "{what} is an X25519 recipient ({shown}): tapectl 2.2.0 writes only to \
             post-quantum (mlkem768x25519) recipients, age1pq1…; give a post-quantum public \
             key in its place (`age-keygen -pq`, age 1.3 or later, makes one) \
             (ADR-0012 items 336 and 337)"
        )
    }
}

/// What [`TapectlError::VolumeNotWriteTarget`] names as the way on, by the
/// volume's status (review 16 WP-11). `volume init` takes the cartridge of an
/// erased volume at once, that of a retired one only after its erase, and
/// refuses a sealed tape whatever the flags: a sealed volume is a recorded
/// copy, so the write goes to another cartridge, and reusing this one starts
/// with giving the volume up.
fn write_target_way_on(label: &str, status: &str) -> String {
    const INIT: &str = "`tapectl volume init <new-label>` on it; the File 0 check is the \
                        consent point (ADR-0010)";
    match status {
        "erased" => format!("To write this cartridge again, run {INIT}."),
        // The status is all this error knows: the cartridge's own status and
        // the volume's condition are named as cases (review 16 nits).
        "retired" => format!(
            "To write this cartridge again, erase it first (`tapectl cartridge erase`, with it \
             in the drive), then run {INIT}. The init refuses a cartridge retired for good \
             (`retired_permanent`) until `tapectl cartridge unretire <BARCODE>` says it is \
             usable after all."
        ),
        _ => format!(
            "It is a recorded copy (a quarantined one counts as no copy, and is still never \
             written again): leave it as it is and write what is staged to another \
             cartridge (`tapectl volume write <NEW-LABEL> --init`). To reuse this cartridge \
             instead, give the volume up first (`tapectl volume retire {label}`, which refuses \
             while it holds the only copy of a unit), erase it (`tapectl cartridge erase`, with \
             it in the drive), then run {INIT}."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review 16 WP-11: the refusal of a volume that is not a write target
    /// names a way on its status allows. `volume init` on a sealed tape is
    /// refused, and on a retired one until it is erased; only an erased
    /// cartridge takes the init at once.
    #[test]
    fn a_volume_that_is_not_a_write_target_names_a_remedy_its_status_allows() {
        let text = |status: &str| {
            TapectlError::VolumeNotWriteTarget {
                label: "L6-0001".into(),
                status: status.into(),
            }
            .to_string()
        };
        let at = |msg: &str, what: &str| {
            msg.find(what)
                .unwrap_or_else(|| panic!("{what:?} is not in: {msg}"))
        };
        for status in ["sealed", "active"] {
            let msg = text(status);
            assert!(
                msg.contains(&format!("is {status} and is not a write target")),
                "{msg}"
            );
            let retire = at(&msg, "`tapectl volume retire L6-0001`");
            let erase = at(&msg, "`tapectl cartridge erase`");
            let init = at(&msg, "`tapectl volume init <new-label>`");
            assert!(
                retire < erase && erase < init,
                "{status}: in that order: {msg}"
            );
            assert!(
                msg.contains("`tapectl volume write <NEW-LABEL> --init`"),
                "{status}: the write goes to another cartridge: {msg}"
            );
        }
        let msg = text("retired");
        assert!(!msg.contains("volume retire"), "{msg}");
        assert!(
            at(&msg, "`tapectl cartridge erase`") < at(&msg, "`tapectl volume init <new-label>`"),
            "{msg}"
        );
        // The init's own refusal of a cartridge retired for good, and its
        // way back (`binding::refuse_retired`).
        at(&msg, "`tapectl cartridge unretire <BARCODE>`");
        assert!(text("sealed").contains("a quarantined one counts as no copy"));
        let msg = text("erased");
        assert!(
            !msg.contains("cartridge erase") && !msg.contains("volume retire"),
            "{msg}"
        );
        at(&msg, "`tapectl volume init <new-label>`");
        for status in ["sealed", "active", "retired", "erased"] {
            let msg = text(status);
            let named = crate::cli::remedy_commands::named_commands(&msg, &[]);
            assert!(!named.is_empty(), "{msg}");
            for command in named {
                crate::cli::remedy_commands::assert_parses(&command);
            }
        }
    }

    /// Review 15 X3-3: `.at` names the step and the path, keeps the kind,
    /// and prints the OS's words once.
    #[test]
    fn an_io_error_at_a_path_names_the_step_and_the_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let under = file.join("sub");
        let err = std::fs::create_dir_all(&under)
            .at("make the folder", &under)
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory);
        let text = render(&anyhow::Error::from(TapectlError::Io(err)), None);
        assert!(
            text.starts_with(&format!("cannot make the folder {}: ", under.display())),
            "{text}"
        );
        assert_eq!(text.matches("os error").count(), 1, "{text}");
    }

    /// Review 15 UX2-6: the table names every code tapectl exits with,
    /// 130 (a second Ctrl-C) and 101 (a panic) included.
    #[test]
    fn the_exit_table_names_a_second_interrupt_and_a_panic() {
        let codes: Vec<i32> = EXIT_CODE_TABLE.iter().map(|r| r.code).collect();
        assert!(
            codes.contains(&crate::signal::EXIT_SIGNALLED_TWICE),
            "{codes:?}"
        );
        assert!(codes.contains(&101), "{codes:?}");
    }

    /// ADR-0012 item 212: an error that carries a JSON payload is, under
    /// `--json`, ONE document (the payload's keys, `error` and `exit_code`),
    /// and in every other respect the error it wraps: its text once, its exit
    /// code under every contract, its classification.
    #[test]
    fn an_error_with_a_json_payload_is_one_document_and_otherwise_the_error_it_wraps() {
        let payload = serde_json::json!({
            "consent": "refused",
            "reason": "the LAST eligible copy",
            "error": "the payload's own key loses",
        });
        let err: anyhow::Error = TapectlError::with_json(
            payload.clone(),
            TapectlError::Other("cannot retire: the LAST eligible copy".into()),
        )
        .into();
        assert_eq!(render(&err, None), "cannot retire: the LAST eligible copy");
        assert_eq!(json_payload(&err), Some(&payload));
        let doc = json_error_document(&render(&err, None), EXIT_ERROR, json_payload(&err));
        assert_eq!(doc["consent"], "refused");
        assert_eq!(doc["reason"], "the LAST eligible copy");
        assert_eq!(doc["error"], "cannot retire: the LAST eligible copy");
        assert_eq!(doc["exit_code"], EXIT_ERROR);
        // Without a payload: exactly the two keys.
        let plain = json_error_document("x", 3, None);
        assert_eq!(plain, crate::render::json_error("x", 3));
        // A payload that is not an object is kept, under `details`.
        let listed = json_error_document("x", 2, Some(&serde_json::json!([1, 2])));
        assert_eq!(listed["details"], serde_json::json!([1, 2]));

        // Classification sees through it: the write table, the erase table,
        // a busy volume, a `volume not found` the render completes.
        let wrapped = |e: TapectlError| -> anyhow::Error {
            TapectlError::with_json(serde_json::json!({}), e).into()
        };
        assert_eq!(
            ErrorContract::Write.exit_code(&wrapped(TapectlError::WriteInterrupted("L".into()))),
            EXIT_WRITE_INTERRUPTED
        );
        assert_eq!(
            ErrorContract::Erase.exit_code(&wrapped(TapectlError::EraseIncomplete("x".into()))),
            EXIT_ERASE_INCOMPLETE
        );
        let busy = wrapped(TapectlError::VolumeBusy {
            label: "L".into(),
            action: "retire".into(),
            holders: "pid 1".into(),
        });
        assert_eq!(ErrorContract::Ordinary.exit_code(&busy), EXIT_CATALOG_BUSY);
        assert!(render_reads_catalog(&wrapped(
            TapectlError::VolumeNotFound("L".into())
        )));
        // The positive control: an ordinary error under the same contracts.
        let other = wrapped(TapectlError::Other("x".into()));
        assert_eq!(ErrorContract::Ordinary.exit_code(&other), EXIT_ERROR);
        assert_eq!(ErrorContract::Write.exit_code(&other), EXIT_ERROR);
    }

    /// ADR-0012 2026-10-07 item 33: the warning names the copy that stands,
    /// the step and why, and the command that finishes it.
    #[test]
    fn the_post_seal_warning_names_the_step_and_the_command_that_finishes_it() {
        let w = unfinished_after_seal(
            "L6-0002",
            "releasing the batch's staging",
            &"database is locked",
            Some("tapectl stage clean"),
        );
        assert_eq!(
            w,
            "warning: volume \"L6-0002\" is sealed and confirmed and counts as a copy, but \
             releasing the batch's staging did not finish: database is locked. The tape needs \
             nothing. To finish it: tapectl stage clean"
        );
        let w = unfinished_after_seal("L6-0002", "recording", &"x", None);
        assert!(
            w.ends_with("No tapectl command finishes it afterwards."),
            "{w}"
        );
    }

    /// Render an error as [`render`] prints it for the operator: `{:#}` on
    /// the anyhow error, which walks the `source()` chain. `to_string()`
    /// alone is the outer Display only and never shows a doubled chain.
    fn as_operator_sees_it(err: TapectlError) -> String {
        format!("{:#}", anyhow::Error::from(err))
    }

    /// Issue #354 (a), systemic: every `std::io::Error` that reached the
    /// operator through `?` printed twice — `Permission denied (os error
    /// 13): Permission denied (os error 13)` — because the variant's Display
    /// IS the io error's text and `#[from]` also made that io error its
    /// `source()`, so `{:#}` printed it again as the cause.
    #[test]
    fn an_io_error_reaches_the_operator_once() {
        let err: TapectlError = std::io::Error::from_raw_os_error(13).into();
        assert_eq!(as_operator_sees_it(err), "Permission denied (os error 13)");
    }

    /// The same for an io error carrying its own message (what
    /// `io::Error::other` and friends build), not only a raw errno.
    #[test]
    fn a_custom_io_error_reaches_the_operator_once() {
        let err: TapectlError = std::io::Error::other("staging disk went away").into();
        assert_eq!(as_operator_sees_it(err), "staging disk went away");
    }

    /// Issue #408 (ADR-0012, 2026-10-07 item 19): each contract's errors,
    /// busy and not. `audit`'s errors exit 70 so 2 is only ever a
    /// violation, but a busy catalog keeps 75 there (the scheduled wrapper's
    /// "retry later" arm); `volume verify` folds both into its 3.
    #[test]
    fn each_error_contract_maps_an_error_and_a_busy_catalog() {
        let plain = anyhow::Error::from(TapectlError::UnitNotFound("u".into()));
        let busy = anyhow::Error::from(TapectlError::CatalogBusy("the seal".into()));
        let cases = [
            (ErrorContract::Ordinary, EXIT_ERROR, EXIT_CATALOG_BUSY),
            (ErrorContract::Audit, EXIT_AUDIT_ERROR, EXIT_CATALOG_BUSY),
            (
                ErrorContract::Verify,
                EXIT_VERIFY_INCONCLUSIVE,
                EXIT_VERIFY_INCONCLUSIVE,
            ),
        ];
        for (contract, on_error, on_busy) in cases {
            assert_eq!(contract.exit_code(&plain), on_error, "{contract:?}");
            assert_eq!(contract.exit_code(&busy), on_busy, "{contract:?} busy");
        }
        assert_eq!(EXIT_AUDIT_ERROR, 70, "sysexits' EX_SOFTWARE");
    }

    /// ADR-0012 2026-10-12 (`cartridge erase`): its table, code by code,
    /// through the contract `main` asks; a write-family outcome means
    /// nothing to it, and its own outcomes mean nothing to the others.
    #[test]
    fn the_erase_contract_maps_each_classified_outcome_to_its_code() {
        let code = |e: TapectlError| ErrorContract::Erase.exit_code(&anyhow::Error::from(e));
        assert_eq!(code(TapectlError::Other("refused".into())), 2);
        assert_eq!(code(TapectlError::EraseInconclusive("i".into())), 3);
        assert_eq!(code(TapectlError::EraseIncomplete("p".into())), 4);
        assert_eq!(code(TapectlError::EraseVerifyFailed("v".into())), 6);
        assert_eq!(code(TapectlError::CatalogBusy("record".into())), 75);
        assert_eq!(code(TapectlError::WriteQuarantined("q".into())), 2);
        let wrapped = anyhow::Error::from(TapectlError::EraseVerifyFailed("v".into()))
            .context("cartridge erase");
        assert_eq!(ErrorContract::Erase.exit_code(&wrapped), 6);
        assert_eq!(ErrorContract::Erase.usage_error_code(), None, "clap's 2");
        assert_eq!(
            ErrorContract::Write.exit_code(&anyhow::Error::from(TapectlError::EraseVerifyFailed(
                "v".into()
            ))),
            EXIT_ERROR
        );
    }

    /// ADR-0012, 2026-10-07 item 20 (issue #408): the write family's table,
    /// code by code, through the contract `main` asks — including through
    /// an `anyhow` context, which is how a caller's wrapping arrives.
    #[test]
    fn the_write_contract_maps_each_classified_outcome_to_its_code() {
        let code = |e: TapectlError| ErrorContract::Write.exit_code(&anyhow::Error::from(e));
        assert_eq!(code(TapectlError::VolumeNotFound("L".into())), 2);
        assert_eq!(code(TapectlError::Interrupted("before the tape".into())), 2);
        assert_eq!(code(TapectlError::ConfirmInconclusive("c".into())), 3);
        assert_eq!(code(TapectlError::WriteInterrupted("i".into())), 4);
        assert_eq!(code(TapectlError::WriteAborted("a".into())), 5);
        assert_eq!(code(TapectlError::WriteQuarantined("q".into())), 6);
        assert_eq!(code(TapectlError::CatalogBusy("plan".into())), 75);

        let wrapped =
            anyhow::Error::from(TapectlError::WriteAborted("a".into())).context("collection run");
        assert_eq!(ErrorContract::Write.exit_code(&wrapped), 5);
        assert_eq!(ErrorContract::Write.usage_error_code(), None, "clap's 2");
        assert_eq!(
            ErrorContract::Ordinary
                .exit_code(&anyhow::Error::from(TapectlError::WriteAborted("a".into()))),
            EXIT_ERROR,
            "only the write family reads the outcome"
        );
    }

    /// Issue #461: a retire-family command refused by a live session's
    /// volume lock exits 75 under every contract that reaches it, and
    /// `VolumeSessionLive` (a write, resume or verify meeting a live
    /// session) keeps the exit it always had. [`crate::db::busy::retry`]
    /// must never treat the refusal as a busy catalog to loop on.
    #[test]
    fn a_retire_family_refusal_by_a_live_session_exits_75_and_is_not_retried() {
        let busy = || TapectlError::VolumeBusy {
            label: "L6-0001".into(),
            action: "retire volume \"L6-0001\"".into(),
            holders: String::new(),
        };
        let live = || TapectlError::VolumeSessionLive {
            label: "L6-0001".into(),
        };
        for contract in [
            ErrorContract::Ordinary,
            ErrorContract::Write,
            ErrorContract::Erase,
            ErrorContract::Audit,
        ] {
            assert_eq!(contract.exit_code(&anyhow::Error::from(busy())), 75);
        }
        assert_eq!(
            ErrorContract::Ordinary.exit_code(&anyhow::Error::from(live())),
            EXIT_ERROR,
            "the session commands' own refusal is unchanged"
        );
        assert!(!crate::db::busy::is_busy_error(&busy()));
        let mut calls = 0;
        let err = crate::db::busy::retry(crate::db::busy::BusyPolicy::DEFAULT, "x", || {
            calls += 1;
            Err::<(), _>(busy())
        })
        .unwrap_err();
        assert_eq!(calls, 1, "a live session is not waited out by retry");
        assert!(matches!(err, TapectlError::VolumeBusy { .. }));
    }

    /// `collection run` reports the worst outcome among its copies:
    /// 6 > 5 > 4 > 3 > 2 > 0.
    #[test]
    fn the_worst_write_outcome_follows_the_ruled_order() {
        use WriteOutcome::*;
        let order = [
            Sealed,
            Untouched,
            ConfirmInconclusive,
            Interrupted,
            Aborted,
            Quarantined,
        ];
        assert_eq!(
            order.map(WriteOutcome::exit_code),
            [0, 2, 3, 4, 5, 6],
            "each outcome's code"
        );
        for (i, &better) in order.iter().enumerate() {
            for &worse in &order[i..] {
                assert_eq!(WriteOutcome::worst([better, worse]), worse);
                assert_eq!(WriteOutcome::worst([worse, better]), worse);
            }
        }
        assert_eq!(WriteOutcome::worst([]), Sealed);
    }

    /// An error raised once the session holds shared state is resumable
    /// unless it was classified already; the text is kept and the resume
    /// named.
    #[test]
    fn an_unclassified_error_in_a_write_session_is_resumable() {
        let e = TapectlError::TapeIo("seal write failed".into()).in_write_session("L6-1");
        assert!(matches!(e, TapectlError::WriteInterrupted(_)), "{e:?}");
        let text = e.to_string();
        assert!(
            text.starts_with("tape I/O error: seal write failed"),
            "{text}"
        );
        assert!(text.contains("tapectl volume resume L6-1"), "{text}");

        for kept in [
            TapectlError::WriteAborted("a".into()),
            TapectlError::WriteQuarantined("q".into()),
            TapectlError::ConfirmInconclusive("c".into()),
            TapectlError::WriteInterrupted("i".into()),
        ] {
            let before = kept.write_outcome();
            let after = kept.in_write_session("L6-1");
            assert_eq!(after.write_outcome(), before);
            assert_eq!(after.to_string().len(), 1, "text unchanged");
        }
    }

    /// A catalog of `labels`, every volume `initialized`.
    fn catalog_of(labels: &[&str]) -> rusqlite::Connection {
        let conn = crate::db::open_memory().unwrap();
        for label in labels {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (?1, 'lto', 'p', 10485760, 'initialized')",
                [label],
            )
            .unwrap();
        }
        conn
    }

    /// ADR-0012 item 216: `volume not found` stays (scripts route on it) and
    /// gains the nearest label the catalog holds, ignoring case — also
    /// through a context — and nothing when no label is near, or with no
    /// catalog to ask.
    #[test]
    fn a_volume_not_found_names_the_nearest_label_ignoring_case() {
        let conn = catalog_of(&["L8-0001", "L6-0100"]);
        let shown = |typed: &str| {
            render(
                &anyhow::Error::from(TapectlError::VolumeNotFound(typed.into())),
                Some(&conn),
            )
        };
        assert_eq!(
            shown("l8-0001"),
            "volume not found: l8-0001 — did you mean \"L8-0001\"?"
        );
        assert_eq!(
            shown("L8-0009"),
            "volume not found: L8-0009 — did you mean \"L8-0001\"?"
        );
        assert_eq!(shown("photos"), "volume not found: photos", "nothing near");
        let wrapped = anyhow::Error::from(TapectlError::VolumeNotFound("l6-0100".into()))
            .context("cannot move it");
        assert_eq!(
            render(&wrapped, Some(&conn)),
            "cannot move it: volume not found: l6-0100 — did you mean \"L6-0100\"?"
        );
        let bare = anyhow::Error::from(TapectlError::VolumeNotFound("l8-0001".into()));
        assert_eq!(render(&bare, None), "volume not found: l8-0001");
        assert!(render_reads_catalog(&bare));
        assert!(!render_reads_catalog(&anyhow::Error::from(
            TapectlError::UnitNotFound("u".into())
        )));
    }

    /// The nearest label: a case-only difference wins over any edit; ties
    /// are named together up to three; more is no suggestion; the label
    /// typed exactly is never suggested.
    #[test]
    fn the_nearest_label_is_close_and_few() {
        let labels: Vec<String> = ["L6-0001", "L6-0010", "l6-0011", "L6-0012", "L6-0014"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(nearest_labels("L6-0011", &labels), vec!["l6-0011"]);
        assert_eq!(
            nearest_labels("L6-0002", &labels),
            vec!["L6-0001", "L6-0012"]
        );
        assert_eq!(
            did_you_mean("L6-0002", &labels),
            " — did you mean \"L6-0001\" or \"L6-0012\"?"
        );
        assert_eq!(did_you_mean("L6-0013", &labels), "", "four at one edit");
        assert_eq!(
            nearest_labels("L6-0001", &labels),
            vec!["l6-0011"],
            "never itself"
        );
        assert_eq!(did_you_mean("L6", &labels), "", "too short to guess from");
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }

    /// ADR-0012 item 220: an error in a write session whose rows are still
    /// `planned` (nothing reached the tape; a busy catalog at the session's
    /// start, past the retry budget) named `volume resume`, which then
    /// refuses. Rendered with the catalog it names `volume abort` and the
    /// `volume write` that proceeds, with the flags the write recorded; a
    /// session that reached the tape keeps its resume; so does any text
    /// that is not this hint, and any render without a catalog.
    #[test]
    fn an_interrupted_write_with_nothing_written_names_abort_then_write() {
        let conn = catalog_of(&["L6-1"]);
        conn.execute_batch(
            "INSERT INTO tenants (id, name, is_operator, status) VALUES (1, 'media', 0, 'active');
             INSERT INTO units (id, uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES (1, 'u-1', 'u', 1, 'mtime_size', 1, 'active');
             INSERT INTO snapshots (id, unit_id, version, status, source_path, file_count, total_size)
                 VALUES (1, 1, 1, 'staged', '/tmp', 1, 10);
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size) VALUES (1, 1, 'staged', 524288);",
        )
        .unwrap();
        let session = tempfile::TempDir::new().unwrap();
        crate::volume::session::WriteIntent {
            full_confirm: true,
            move_to: Some("offsite".into()),
            ..Default::default()
        }
        .record(session.path())
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, session_dir)
             VALUES (1, 1, 1, 'planned', ?1)",
            [session.path().to_str().unwrap()],
        )
        .unwrap();
        let err = anyhow::Error::from(
            TapectlError::CatalogBusy("marking the session in progress".into())
                .in_write_session("L6-1"),
        );
        assert!(render_reads_catalog(&err));
        let shown = render(&err, Some(&conn));
        assert!(
            shown.starts_with("catalog busy: marking the session in progress"),
            "{shown}"
        );
        assert!(
            shown.ends_with(
                "volume \"L6-1\"'s write session was planned and never started, so nothing \
                 reached the tape and there is nothing to resume. Clear it with `tapectl volume \
                 abort L6-1`, then run `tapectl volume write L6-1 --full-confirm --move-to \
                 offsite` again"
            ),
            "{shown}"
        );
        assert!(!shown.contains("volume resume"), "{shown}");
        assert_eq!(
            render(&err, None),
            format!("{err:#}"),
            "no catalog: as it was"
        );

        // No session left open: `volume write` again, with the flags the
        // stopped write was given (#544, ADR-0012 items 218 and 249).
        conn.execute("UPDATE writes SET status = 'aborted'", [])
            .unwrap();
        let shown = render(&err, Some(&conn));
        assert!(
            shown.ends_with(
                "volume \"L6-1\" has no write session left open, so there is nothing to \
                 resume: run `tapectl volume write L6-1 --full-confirm --move-to offsite` again"
            ),
            "{shown}"
        );

        // Something reached the tape: the resume stands.
        conn.execute("UPDATE writes SET status = 'interrupted'", [])
            .unwrap();
        assert_eq!(render(&err, Some(&conn)), format!("{err:#}"));

        // Another interrupted-write text naming `volume resume` in its own
        // words is not this hint, and is left alone.
        conn.execute("UPDATE writes SET status = 'planned'", [])
            .unwrap();
        let other = anyhow::Error::from(TapectlError::WriteInterrupted(
            "stopped: run `tapectl volume resume L6-1`".into(),
        ));
        assert_eq!(
            render(&other, Some(&conn)),
            "stopped: run `tapectl volume resume L6-1`"
        );
    }

    /// #544: the reason an abort at the medium's end records is found by
    /// [`MEDIUM_FULL`], which is how the error's own text begins.
    #[test]
    fn a_full_medium_says_so_in_the_words_the_abort_records() {
        assert!(TapectlError::MediumFull("write: No space left".into())
            .to_string()
            .starts_with(MEDIUM_FULL));
    }

    /// #544: `volume write` names the write again with the flags it was
    /// given, also when no session recorded them; a session still open, or
    /// another label's text, is left for `render`.
    #[test]
    fn volume_writes_own_hint_carries_its_flags() {
        let conn = catalog_of(&["L6-1"]);
        let err = || TapectlError::CatalogBusy("planning".into()).in_write_session("L6-1");
        let flags = vec!["--full-confirm".to_string(), "--move-to vault".to_string()];
        let shown = with_stopped_write_hint(err(), &conn, "L6-1", &flags).to_string();
        assert!(
            shown.ends_with(
                "volume \"L6-1\" has no write session left open, so there is nothing to \
                 resume: run `tapectl volume write L6-1 --full-confirm --move-to vault` again"
            ),
            "{shown}"
        );
        assert_eq!(
            with_stopped_write_hint(err(), &conn, "OTHER", &flags).to_string(),
            err().to_string()
        );
    }

    /// A command line that does not parse: the two verdict commands take
    /// their "no verdict" code, everything else keeps clap's.
    #[test]
    fn usage_errors_keep_clap_s_code_except_for_the_verdict_commands() {
        assert_eq!(
            ErrorContract::Verify.usage_error_code(),
            Some(EXIT_VERIFY_INCONCLUSIVE)
        );
        assert_eq!(
            ErrorContract::Audit.usage_error_code(),
            Some(EXIT_AUDIT_ERROR)
        );
        assert_eq!(ErrorContract::Ordinary.usage_error_code(), None);
    }

    /// Issue #363: `Database` had the shape `Io` had before #354 — the
    /// SQLite text in its own Display AND as its `source()` — so `{:#}`
    /// printed it twice. Once, with the "database error:" prefix kept.
    #[test]
    fn a_database_error_reaches_the_operator_once() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let sqlite = conn
            .execute("INSERT INTO no_such_table VALUES (1)", [])
            .unwrap_err();
        let text = sqlite.to_string();
        assert!(text.contains("no_such_table"), "{text}");
        let err: TapectlError = sqlite.into();
        let shown = as_operator_sees_it(err);
        assert_eq!(shown, format!("database error: {text}"));
        assert_eq!(shown.matches("no_such_table").count(), 1, "{shown}");
    }

    /// The `[defaults]` remedy: the words of every release for a single
    /// folder, and the config's own path for a split layout.
    #[test]
    fn the_defaults_remedy_names_a_split_layout_s_config() {
        let remedy = |file: Option<&std::path::Path>| PolicyLayer::Defaults.remedy(None, file);
        assert_eq!(
            remedy(None),
            "fix the [defaults] section in ~/.tapectl/config.toml (it affects every unit)"
        );
        assert_eq!(
            remedy(Some("/etc/tapectl/config.toml".as_ref())),
            "fix the [defaults] section in /etc/tapectl/config.toml (it affects every unit)"
        );
    }
}
