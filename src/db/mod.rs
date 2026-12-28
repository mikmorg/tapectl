pub mod busy;
pub mod catalog_snapshot;
pub mod events;
pub mod export;
pub mod files;
pub mod invariants;
pub mod maintenance;
pub mod marks;
pub mod models;
pub mod ontape_catalog;
pub mod orphans;
pub mod phase_timings;
pub mod queries;
pub mod search_index;
pub mod snapshot_left_out;
pub mod stage_files;
pub mod stage_ids;
pub mod stats;
pub mod version_dates;

use std::path::Path;

use rusqlite::Connection;
use rusqlite_migration::{Error as MigrationError, Migrations, M};
use tracing::warn;

use crate::error::{Result, TapectlError};

/// Open (or create) the database and run migrations.
///
/// An existing catalog of an older schema is copied beside itself, and the
/// copy checked, before the first migration
/// ([`maintenance::copy_before_schema_change`]); without that copy no
/// migration runs. A catalog that is current, or new, costs nothing more.
///
/// Issue #41: `tapectl.db` holds every filename, path, size, mtime, sha256,
/// and tenant/unit name tapectl has recorded — precisely the plaintext
/// content-metadata index the on-tape format works hard to keep out of
/// plaintext. `Connection::open` sets no mode of its own, so this used to
/// land at whatever the process umask handed out. Tightened here (not just
/// on creation) since this function runs on *every* command invocation —
/// unlike `TapectlPaths::ensure_dirs` (init-only until this same change
/// wired it into `main.rs`'s general dispatch), this is the one fix that
/// reaches an already-initialized `~/.tapectl` on its own. `secure_path`
/// warns rather than fails, so a database this process doesn't own doesn't
/// break every command that touches it.
pub fn open(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    refuse_another_catalog(&conn, path)?;
    let latest = refuse_a_newer_catalog(&conn, path)?;
    configure(&conn)?;
    let before = schema_version(&conn)?;
    // 0 is a new catalog: there is nothing to copy.
    if before > 0 && before < latest {
        if let Some(line) = maintenance::copy_before_schema_change(&conn, path, before, latest)? {
            crate::progress::say(&format!("NOTE: {line}"));
        }
    }
    migrate(&mut conn)?;
    for line in left_by_the_migration(&conn, before)? {
        crate::progress::say(&format!("NOTE: {line}"));
    }
    recover_orphaned_sessions(&conn, path)?;
    optimize(&conn);
    crate::config::secure_path(path, 0o600);
    // WAL mode (set in `configure`) writes pending pages to `<path>-wal`
    // (and its `-shm` index) — the exact same content as the main db file,
    // just not checkpointed into it yet. Tighten them too, if SQLite has
    // created them by this point; best-effort, since whether they exist
    // yet is a SQLite-internal timing detail this function doesn't control.
    for suffix in ["-wal", "-shm"] {
        let sidecar = sidecar_path(path, suffix);
        if sidecar.exists() {
            crate::config::secure_path(&sidecar, 0o600);
        }
    }
    Ok(conn)
}

/// What a catalog of `schema_version` is to a tapectl whose newest is
/// `latest`: the sentence `db import` and `db::open` share.
fn newer_than_this(schema_version: i64, latest: i64) -> String {
    format!(
        "it is a catalog of schema version {schema_version}, newer than this tapectl's \
         {latest}: a newer tapectl wrote it, and this one cannot open it"
    )
}

/// Refuse a catalog a newer tapectl migrated (review 15 SC1-2), before
/// anything writes to it: the migration runner would refuse it in its own
/// words ("a migration number that is too high"). Read as a plain pragma, so
/// an open still never needs the write lock (issue #377). Returns this
/// tapectl's newest schema version.
fn refuse_a_newer_catalog(conn: &Connection, path: &Path) -> Result<i64> {
    let schema_version = schema_version(conn)?;
    let latest = latest_schema_version()?;
    if schema_version <= latest {
        return Ok(latest);
    }
    Err(TapectlError::Other(format!(
        "cannot open {}: {}. Run that tapectl, or `tapectl db import` the backup taken before \
         the upgrade with this one (`tapectl --version` names this one)",
        path.display(),
        newer_than_this(schema_version, latest)
    )))
}

/// The mark of a 2.x catalog: SQLite's `application_id`, set by the
/// baseline schema (the plan's D9), 0x54504354, the bytes "TPCT". tapectl
/// 1.x set none, so its catalogs read 0.
pub const APPLICATION_ID: i64 = 0x5450_4354;

/// Why a catalog of tapectl 1.x is not opened (ADR-0012 item 258): there is
/// no upgrade from 1.x, and the release that reads it is named.
const MADE_BY_1X: &str = "made by tapectl 1.x; tapectl 2.0.0 does not upgrade it \
                          (ADR-0012 item 258): start a new catalog, or use tapectl 1.9.2 \
                          for this one";

/// Refuse a database this tapectl did not make, before anything writes to
/// it (`configure()` would set WAL mode, a migration would create tables):
/// one that has tables and does not carry [`APPLICATION_ID`] is a 1.x
/// catalog (or no catalog of tapectl's) and is named, never migrated. A file
/// with no table is a new catalog. Two plain reads, so an open still never
/// needs the write lock (issue #377).
fn refuse_another_catalog(conn: &Connection, path: &Path) -> Result<()> {
    let application_id: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    if application_id == APPLICATION_ID || !has_tables(conn)? {
        return Ok(());
    }
    Err(TapectlError::Migration(if application_id == 0 {
        format!("the catalog at {} was {MADE_BY_1X}", path.display())
    } else {
        format!(
            "{} is not a catalog of tapectl's (its SQLite application_id is {application_id:#x}, \
             a 2.x catalog's is {APPLICATION_ID:#x})",
            path.display()
        )
    }))
}

/// The catalog's `PRAGMA user_version`: how many migrations it has had.
fn schema_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// What the migrations just run on a catalog of schema `before` found that
/// the operator has to know, one line each, for [`open`] to say once: the
/// next open starts at the schema this one reached. Migration 002 drops the
/// tables of the removed `volume rewrite`; an unfinished one it found there
/// is the only record that its staged slices may be an only copy, and stands
/// in `events` from then on. A new catalog (`before` 0) has none.
fn left_by_the_migration(conn: &Connection, before: i64) -> Result<Vec<String>> {
    if before != 1 || schema_version(conn)? < 2 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT COALESCE(details, '') FROM events
          WHERE action = 'rewrite_left_unfinished' ORDER BY id",
    )?;
    let lines = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(lines)
}

/// Whether the database holds any table of its own (SQLite's `sqlite_*`
/// tables aside).
fn has_tables(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master
                         WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\')",
        [],
        |r| r.get(0),
    )?)
}

/// Build `<path>-wal` / `<path>-shm` the way SQLite itself names them —
/// appended directly to the full filename, not swapping the extension.
fn sidecar_path(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

/// Open an in-memory database for testing.
#[cfg(test)]
pub fn open_memory() -> Result<Connection> {
    let mut conn = Connection::open_in_memory()?;
    configure(&conn)?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Let one cartridge hold two open mounts, which the schema refuses since
/// migration 002: for a test of a guard that stands behind that rule, and
/// must judge such a catalog rightly whoever made it.
#[cfg(test)]
pub fn allow_two_open_mounts(conn: &Connection) {
    conn.execute_batch("DROP INDEX idx_cartridge_volumes_one_open")
        .unwrap();
}

/// The values `table.status`'s CHECK admits in the LIVE schema (every
/// migration applied), sorted -- for pinning a hand-copied closed set (a
/// `--status` filter's list, a classifier's cases) to the schema instead of
/// to a migration file that a later migration supersedes (issue #362: the
/// `is_write_target` pin read 017's text and kept passing after the CHECK
/// moved on).
#[cfg(test)]
pub(crate) fn live_status_check(table: &str) -> Vec<String> {
    let conn = open_memory().unwrap();
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| panic!("no table {table:?} in the live schema: {e}"));
    let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let needle = "CHECK(status IN (";
    let start = flat
        .find(needle)
        .unwrap_or_else(|| panic!("no `{needle}` on {table}: {flat}"))
        + needle.len();
    let end = flat[start..]
        .find(')')
        .expect("the status CHECK closes its IN (...) list")
        + start;
    let mut set: Vec<String> = flat[start..end]
        .split(',')
        .map(|t| t.trim().trim_matches('\'').to_string())
        .filter(|t| !t.is_empty())
        .collect();
    set.sort();
    set
}

/// Give the query planner statistics (issue #373): `PRAGMA optimize=0x10002`
/// at open, as SQLite recommends for a connection opened per command. It
/// runs ANALYZE, under SQLite's default analysis limit, only on a table the
/// planner would profit from, and records the result in `sqlite_stat1`.
/// Without statistics SQLite rated `status = ?` as selective as
/// `stage_set_id = ?` and drove the coverage queries quadratic; migration
/// 027 dropped the indexes that made that plan possible, and this is the
/// backstop for the next index that does the same.
///
/// Best-effort and never waiting. ANALYZE writes, so it needs the write
/// lock, and `db::busy`'s rule 1 is that a command which only reads never
/// waits for it. The busy timeout is 0 for this one statement: if another
/// process is writing, the statistics wait for the next open, and a failure
/// of any kind only logs.
fn optimize(conn: &Connection) {
    let run = || -> rusqlite::Result<()> {
        conn.pragma_update(None, "busy_timeout", 0)?;
        let r = conn.execute_batch("PRAGMA optimize=0x10002");
        conn.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS)?;
        r
    };
    if let Err(e) = run() {
        tracing::debug!(error = %e, "PRAGMA optimize skipped");
        let _ = conn.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS);
    }
}

/// The wait for another connection's lock before `SQLITE_BUSY` (`db::busy`).
const BUSY_TIMEOUT_MS: i64 = 5000;

/// Set WAL mode and other pragmas. `synchronous` is said, though FULL is
/// SQLite's default: under WAL, NORMAL would let a power cut take commits
/// back, and a commit here can be the only record of a finished tape.
fn configure(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS)?;
    Ok(())
}

/// What stops this catalog, of schema 1, from being brought to schema 2: one
/// phrase for each rule of 002's it already breaks, each naming its rows. The
/// SELECT is 002's own guard, read out of the migration's text, so `db
/// import` ([`check_import_source`]) refuses exactly the backup the next
/// command could not have opened.
fn constraint_findings(conn: &Connection) -> Result<Vec<String>> {
    let guard = include_str!("migrations/002_marks_and_floors.sql")
        .split("-- GUARD BEGIN\n")
        .nth(1)
        .and_then(|rest| rest.split("-- GUARD END").next())
        .expect("002 marks its guard with GUARD BEGIN and GUARD END");
    let mut stmt = conn.prepare(guard)?;
    let findings = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(findings)
}

fn migrations() -> Migrations<'static> {
    let mut ms = vec![
        // The baseline schema of tapectl 2.x (ADR-0012 item 258(b), the
        // plan's D9). It replaces the 41 migrations of 1.x; a 1.x catalog is
        // refused by name, never migrated. Until `v2.0.0` is tagged it is
        // edited in place; after the tag a change is a numbered migration
        // again, registered after it.
        M::up(include_str!("migrations/001_baseline.sql")),
        // Additive, and no table rebuilt, so no `.foreign_key_check()`: it
        // makes no orphan, and one already there is `db fsck`'s to name.
        M::up(include_str!("migrations/002_marks_and_floors.sql")),
    ];
    ms.extend(pending_test_migration());
    Migrations::new(ms)
}

/// The environment variable that gives a DEBUG build of the binary one more,
/// empty, migration carrying `.foreign_key_check()` (T3.1 step 6). With one
/// baseline there is no migration left for a catalog to be behind on, so
/// issue #233's repair door (an orphan blocks `db::open`, `db fsck --repair`
/// opens it through [`open_for_repair`] and says the schema "has not
/// finished migrating", the next command migrates) could not otherwise be
/// shown through the real binary until a 2.x migration exists. A release
/// build never reads it: the migration bumps `user_version`, and a catalog
/// once opened with it would be "too far ahead" for the same binary without.
pub const PENDING_TEST_MIGRATION_ENV: &str = "TAPECTL_TEST_PENDING_MIGRATION";

#[cfg(test)]
thread_local! {
    /// The same seam for the library's own tests, per thread so that no
    /// other test sees the extra migration.
    static PENDING_TEST_MIGRATION: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// The test-only migration [`PENDING_TEST_MIGRATION_ENV`] asks for: no SQL,
/// and the whole-database foreign-key check every rebuilding migration
/// carries.
fn pending_test_migration() -> Option<M<'static>> {
    #[cfg(test)]
    let in_test = PENDING_TEST_MIGRATION.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let in_test = false;
    let wanted = in_test
        || (cfg!(debug_assertions) && crate::test_hook::read(PENDING_TEST_MIGRATION_ENV).is_some());
    wanted.then(|| M::up("").foreign_key_check())
}

fn migrate(conn: &mut Connection) -> Result<()> {
    migrate_to(conn, None)
}

/// Run the production migration list up to `target` (`None` = the latest),
/// with the foreign-key handling and error mapping every caller needs.
/// `migrate` is the production entry; a test of one migration re-targets it
/// with `Some(version)` so a later migration cannot move its claim.
fn migrate_to(conn: &mut Connection, target: Option<usize>) -> Result<()> {
    // A migration that rebuilds a table (create, copy, drop, rename) drops a
    // table other rows reference, which SQLite refuses while
    // `foreign_keys` is ON, as `configure()` leaves it. rusqlite_migration
    // 2.5.0 does not toggle the pragma itself (`goto_up` in the vendored
    // source opens one transaction per call and never touches it), and
    // toggling it inside a migration's SQL is a no-op once that transaction
    // is open. So it is turned off here, outside the transaction, per steps 1
    // and 12 of SQLite's 12-step "Making Other Kinds Of Table Schema Changes"
    // procedure; step 10, the pre-commit foreign-key check, is
    // `.foreign_key_check()` on such a migration.
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let ms = migrations();
    // The write lock first, and a wait for it: a deferred transaction that
    // reads before it writes is refused at once when another process wrote
    // in between, and two commands (a timer's among them) can be the first to
    // open a catalog after an upgrade.
    conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
    let run = match target {
        None => ms.to_latest(conn),
        Some(v) => ms.to_version(conn, v),
    };
    conn.set_transaction_behavior(rusqlite::TransactionBehavior::Deferred);
    // The runner reads the version before its transaction, so the second of
    // two such commands runs the migration again on the catalog the first one
    // brought forward. It fails on what is already there and rolls back; what
    // it was to do is done.
    let there = |conn: &Connection| -> Result<bool> {
        let wanted = target.map_or_else(latest_schema_version, |v| Ok(v as i64))?;
        Ok(schema_version(conn)? == wanted)
    };
    let run = match run {
        Err(_) if there(conn).unwrap_or(false) => Ok(()),
        other => other,
    };
    let result = run.map_err(|e| {
        // Issue #233: the message is computed before matching on `e` by
        // value below (matching moves it), and the match is on the typed
        // `rusqlite_migration::Error::ForeignKeyCheck` variant, never on
        // this string — a corrupt schema must not get repair advice that
        // does not apply to it.
        let msg = e.to_string();
        match e {
            MigrationError::ForeignKeyCheck(_) => TapectlError::DatabaseNeedsRepair(msg),
            // Issue #362: a migration that refuses on purpose does it with
            // `RAISE(ABORT, <message>)`, which SQLite reports as
            // SQLITE_CONSTRAINT_TRIGGER. That message is written for the
            // operator, so it is shown as it is -- `rusqlite_migration`'s
            // Display would put the whole migration script in front of it.
            // Typed on the extended code, never on the text; a CHECK failure
            // (SQLITE_CONSTRAINT_CHECK) and everything else keep the full
            // `msg` below.
            MigrationError::RusqliteError {
                err: rusqlite::Error::SqliteFailure(failure, Some(raised)),
                ..
            } if failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER => {
                TapectlError::Migration(raised)
            }
            // Another process holds the write lock: a busy catalog, as for
            // any other command, not a schema that will not migrate.
            MigrationError::RusqliteError { err, .. } if busy::is_busy(&err) => {
                TapectlError::Database(err)
            }
            _ => TapectlError::Migration(msg),
        }
    });
    conn.pragma_update(None, "foreign_keys", "ON")?;
    result
}

/// Open the database WITHOUT running migrations — for `db fsck --repair`
/// only (issue #233).
///
/// `.foreign_key_check()` (on any migration that rebuilds a table; the
/// baseline has none to carry) runs an explicit
/// `PRAGMA foreign_key_check` inside `migrate()`'s transaction, unaffected
/// by the `foreign_keys` enforcement pragma — so there is no way to
/// disable the check and still call `migrate()`. The only way in is to
/// skip `migrate()` entirely and repair against whatever schema is
/// actually on disk. That is safe: `pragma_foreign_key_check` and the
/// repair it drives (`db::maintenance::db_fsck_repair`) are
/// schema-agnostic — both read exactly what SQLite itself reports, never a
/// hardcoded table list — so they work identically whether the database
/// is at the latest migration or several behind it (proven in this
/// module's `issue_233_*` tests). The very next ordinary `db::open()` call
/// then migrates the now-clean data forward; `schema_is_current` is how a
/// caller tells whether that still needs to happen.
///
/// Deliberately narrow: no `configure()` (no WAL, no `foreign_keys = ON`
/// — repair wants enforcement OFF, which is `Connection::open`'s own
/// default, and does its own `defer_foreign_keys` inside one transaction
/// regardless), no `recover_orphaned_sessions` (those tables may not exist
/// yet on a pre-migration schema), no permission tightening (the next
/// ordinary open already does that). This connection exists to repair and
/// exit — never hand it to any other command body.
pub fn open_for_repair(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    refuse_another_catalog(&conn, path)?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    conn.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS)?;
    Ok(conn)
}

/// Whether `conn`'s schema is already at the latest migration (issue
/// #233). `open_for_repair`'s connection never calls `migrate()`, so a
/// database repaired through it stays wherever it started — behind head,
/// possibly several migrations short — until the very next ordinary
/// `db::open()` call completes the migration. `cli::db::run`'s `Fsck` arm
/// uses this to tell the operator that explicitly, rather than let
/// "repaired N rows" read as fully done when a migration is still
/// pending.
pub fn schema_is_current(conn: &Connection) -> Result<bool> {
    let pending = migrations()
        .pending_migrations(conn)
        .map_err(|e| TapectlError::Migration(e.to_string()))?;
    Ok(pending <= 0)
}

/// The schema version this binary migrates a catalog to: the number of
/// migrations it carries, which is what `PRAGMA user_version` reads once
/// every one has run.
pub fn latest_schema_version() -> Result<i64> {
    let conn = Connection::open_in_memory()?;
    let pending = migrations()
        .pending_migrations(&conn)
        .map_err(|e| TapectlError::Migration(e.to_string()))?;
    Ok(i64::from(pending))
}

/// What `db import` found when it checked the file it is about to put in
/// the live catalog's place (issue #530).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSource {
    /// The source's `PRAGMA user_version`: how many of this binary's
    /// migrations it has had. Below [`ImportSource::latest`] the next
    /// ordinary open migrates it forward.
    pub schema_version: i64,
    /// This binary's [`latest_schema_version`].
    pub latest: i64,
    /// Its file search index is damaged, and nothing else is
    /// ([`search_index::Integrity::OnlyTheIndex`]).
    pub index_damaged: bool,
}

/// The tables every catalog of tapectl's has had since migration 001. A file
/// without them is not a catalog of tapectl's, whatever its `user_version` says.
const CATALOG_TABLES: [&str; 5] = ["tenants", "units", "snapshots", "stage_sets", "volumes"];

/// Run `f` on `path` opened read only, then remove the `-wal` and `-shm`
/// SQLite made beside it to read it (issue #530). A read-only connection to
/// a WAL-mode file (a `db backup` copy is one) creates both, and cannot
/// remove them when it closes; `db import`'s check and copy of a backup, and
/// its dry run, must leave the backup's directory as they found it. Only a
/// sidecar that was not there before is removed: one that was is the
/// source's own.
pub fn with_read_only<T>(path: &Path, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    use rusqlite::OpenFlags;
    let made_here: Vec<std::path::PathBuf> = ["-wal", "-shm"]
        .iter()
        .map(|suffix| sidecar_path(path, suffix))
        .filter(|sidecar| sidecar.symlink_metadata().is_err())
        .collect();
    let result = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(TapectlError::from)
    .and_then(|conn| f(&conn));
    for sidecar in made_here {
        let _ = std::fs::remove_file(sidecar);
    }
    result
}

/// Check a file before `db import` puts it where the live catalog is (issue
/// #530): it opens as an SQLite database, read only; it passes `PRAGMA
/// integrity_check`; it is a catalog of tapectl's (the core tables, and a schema
/// version above zero); and this binary can open it (a schema version no
/// newer than [`latest_schema_version`]). Each failure is refused by name,
/// before anything is replaced. `db import` used to copy any file page for
/// page, so a damaged backup became the live catalog, and a backup from a
/// newer binary left every later command failing with `DatabaseTooFarAhead`,
/// `db import` included.
///
/// Read only (`SQLITE_OPEN_READ_ONLY`, [`with_read_only`]): the check never
/// writes to the source, a file that is not a database is never turned into
/// one, and the `-wal`/`-shm` SQLite makes to read it are removed again.
pub fn check_import_source(path: &Path) -> Result<ImportSource> {
    let refuse = |why: String| {
        TapectlError::Other(format!(
            "db import refuses {}: {why}; nothing was replaced",
            path.display()
        ))
    };
    with_read_only(path, |conn| check_import_conn(conn, &refuse)).map_err(|e| match e {
        TapectlError::Database(e) => {
            refuse(format!("it does not open as an SQLite database ({e})"))
        }
        other => other,
    })
}

/// [`check_import_source`]'s checks, on the source opened read only.
fn check_import_conn(
    conn: &Connection,
    refuse: &dyn Fn(String) -> TapectlError,
) -> Result<ImportSource> {
    // The first statement is where SQLite reads the header, so a file that
    // is not a database fails here rather than at the open.
    let integrity: Vec<String> = conn
        .prepare("PRAGMA integrity_check")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|e| refuse(format!("it does not read as an SQLite database ({e})")))?;
    let integrity_said = search_index::integrity(&integrity);
    if integrity_said == search_index::Integrity::Damaged {
        let shown: Vec<&str> = integrity.iter().take(3).map(String::as_str).collect();
        let more = if integrity.len() > shown.len() {
            format!(" (and {} more)", integrity.len() - shown.len())
        } else {
            String::new()
        };
        return Err(refuse(format!(
            "it fails SQLite's integrity check: {}{more}. Import an older backup",
            shown.join("; ")
        )));
    }
    let mut missing = Vec::new();
    for table in CATALOG_TABLES {
        let present: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |r| r.get(0),
        )?;
        if !present {
            missing.push(table);
        }
    }
    let schema_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if !missing.is_empty() || schema_version <= 0 {
        return Err(refuse(format!(
            "it is not a catalog of tapectl's (schema version {schema_version}{})",
            if missing.is_empty() {
                String::new()
            } else {
                format!("; no {} table", missing.join(", no "))
            }
        )));
    }
    // Before the version check, which would call a 1.x catalog (version 41)
    // a newer tapectl's.
    let application_id: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    if application_id != APPLICATION_ID {
        return Err(refuse(if application_id == 0 {
            format!("it is a catalog {MADE_BY_1X}")
        } else {
            format!(
                "it is not a catalog of tapectl's (its SQLite application_id is \
                 {application_id:#x}, a 2.x catalog's is {APPLICATION_ID:#x})"
            )
        }));
    }
    let latest = latest_schema_version()?;
    if schema_version > latest {
        return Err(refuse(format!(
            "{}. Import it with that tapectl (`tapectl --version` names this one)",
            newer_than_this(schema_version, latest)
        )));
    }
    // The import does not migrate, so what 002 would refuse is refused here:
    // otherwise the next command could not open the catalog just put in place.
    if schema_version < 2 {
        let findings = constraint_findings(conn)?;
        if !findings.is_empty() {
            return Err(refuse(format!(
                "this tapectl could not open it: {}. `volume import` took any label before \
                 2.5.0; a catalog edited by hand has the others. Import another backup, or \
                 correct the rows named in a copy of this one (a label: `sqlite3 COPY \"UPDATE \
                 volumes SET label = 'NEW-LABEL' WHERE id = ROW\"`)",
                findings.join("; ")
            )));
        }
    }
    Ok(ImportSource {
        schema_version,
        latest,
        index_damaged: integrity_said == search_index::Integrity::OnlyTheIndex,
    })
}

/// On startup: detect write sessions orphaned by a crash and mark them
/// resumable, per `docs/design/layout-session.md`'s state table: "Interrupted
/// | SIGINT (clean mark) **or** startup sweep found orphaned `in_progress`
/// (crash). Resumable while the Layout revalidates." A crash is not data
/// loss — the tape may still be fully resumable per the two-case cursor rule
/// (`session::InterruptedSession::resume`) — so this sweep targets
/// `interrupted`, never `aborted` (CONTEXT.md: "Interruption is a Layout
/// transition, not an accident"). `Aborted` is reserved for an explicit
/// operator abandonment, an unrecoverable resume-revalidation failure, or a
/// real EOT — all decided later, inside `session.rs`, never here.
///
/// Only `in_progress` rows are matched (not also `interrupted`, as a
/// pre-T6 version of this sweep did): a row already `interrupted` — from a
/// clean SIGINT mark or a previous run of this same sweep — needs no further
/// action, and re-matching it on every `db::open()` would log a spurious
/// "recovered N sessions" event each time an unresolved interrupted session
/// simply sits there.
///
/// **Lock-aware, all three tables (issues #98, #376).** A row's status alone
/// cannot tell a crashed session from one running right now in another
/// process, and this sweep runs on every `db::open()`, including every
/// read-only command and timer. Until #376 the `writes` and
/// `verification_sessions` arms rewrote every `in_progress` row regardless,
/// so the rule "a row still `in_progress` at open means a live writer"
/// (`docs/design/layout-session.md`'s rehydrate contract, and the `volume
/// abort`/`volume resume` refusals built on it) could never be observed by
/// the command asking. Now each candidate is probed through its lock: a
/// write or verify session through its volume's lock
/// (`staging::lock::volume_session_live`), a stage set through its own
/// (`staging::lock::is_crashed`). Held ⇒ a live process owns it ⇒ left
/// untouched. Free ⇒ crashed ⇒ swept.
///
/// **Reads first, writes only on candidates (issue #377).** Every arm
/// SELECTs, and UPDATEs only when a crashed row exists, so an open with
/// nothing to recover never needs SQLite's write lock — a read-only command
/// opens and runs while another command holds it.
fn recover_orphaned_sessions(conn: &Connection, db_path: &Path) -> Result<()> {
    let mut updated = 0usize;
    for volume_id in in_progress_volumes(conn, "writes", "status")? {
        if !crate::staging::lock::volume_session_live(conn, volume_id) {
            updated += conn.execute(
                "UPDATE writes SET status = 'interrupted'
                 WHERE volume_id = ?1 AND status = 'in_progress'",
                [volume_id],
            )?;
        }
    }
    if updated > 0 {
        warn!(
            count = updated,
            "recovered orphaned write sessions — marked as interrupted (resumable)"
        );
        events::log_event(
            conn,
            "system",
            0,
            None,
            "crash_recovery",
            Some("writes.status"),
            None,
            Some("interrupted"),
            Some(&format!("{updated} sessions")),
            None,
        )?;
    }

    // Issue #98: lock-aware. A `status = 'staging'` row alone cannot tell a
    // crashed stage from one running right now in another process — this
    // sweep runs on *every* `db::open()`, including read-only commands, so
    // a plain status-only UPDATE (the pre-fix version of this sweep) would
    // mark a live invocation's row `'failed'` out from under it. Each
    // candidate row is instead probed via its per-stage-set flock
    // (`staging::lock::is_crashed`): free ⇒ no live holder ⇒ crashed ⇒ mark
    // `'failed'`; held ⇒ a live process owns it ⇒ left untouched.
    //
    // Marking ONLY — this never touches the filesystem beyond the lockfiles
    // `is_crashed` itself opens/probes (and releases immediately). Deleting
    // any staging content here would mean opening the DB for a read (e.g.
    // `report copies`, `catalog list`) could destroy staging data; actual
    // file cleanup for a `'failed'` set happens later, and only via
    // `staging::clean::clean_staging`.
    let staging_ids: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM stage_sets WHERE status = 'staging'")?;
        let ids = stmt
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids
    };

    let mut crashed = 0u64;
    for stage_set_id in staging_ids {
        if crate::staging::lock::is_crashed(db_path, stage_set_id) {
            // Count only rows this UPDATE changed: a concurrent open that
            // got there first leaves 0 here, and must not log the event too.
            crashed += conn.execute(
                "UPDATE stage_sets SET status = 'failed'
                 WHERE id = ?1 AND status = 'staging'",
                [stage_set_id],
            )? as u64;
        }
    }
    if crashed > 0 {
        warn!(
            count = crashed,
            "recovered orphaned staging sessions — marked as failed"
        );
        events::log_event(
            conn,
            "system",
            0,
            None,
            "crash_recovery",
            Some("stage_sets.status"),
            None,
            Some("failed"),
            Some(&format!("{crashed} sessions")),
            None,
        )?;
    }

    let mut updated = 0usize;
    for volume_id in in_progress_volumes(conn, "verification_sessions", "outcome")? {
        if !crate::staging::lock::volume_session_live(conn, volume_id) {
            updated += conn.execute(
                "UPDATE verification_sessions SET outcome = 'aborted'
                 WHERE volume_id = ?1 AND outcome = 'in_progress'",
                [volume_id],
            )?;
        }
    }
    if updated > 0 {
        warn!(
            count = updated,
            "recovered orphaned verification sessions — marked as aborted"
        );
        events::log_event(
            conn,
            "system",
            0,
            None,
            "crash_recovery",
            Some("verification_sessions.outcome"),
            None,
            Some("aborted"),
            Some(&format!("{updated} sessions")),
            None,
        )?;
    }
    Ok(())
}

/// The volumes with at least one `in_progress` row in `table` (`writes` by
/// `status`, `verification_sessions` by `outcome`) — the sweep's candidates.
/// A plain SELECT, so finding none needs no write lock (issue #377).
fn in_progress_volumes(conn: &Connection, table: &str, column: &str) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT volume_id FROM {table} WHERE {column} = 'in_progress'"
    ))?;
    let ids = stmt
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<Vec<i64>, _>>()?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file-backed catalog holding one volume with one `in_progress`
    /// write session and one `in_progress` verification session — the
    /// shape a live `volume write` is in during its confirm (issue #376).
    /// Returns `(db_path, volume_id)`; the connection is closed.
    fn live_session_catalog(tmp: &tempfile::TempDir) -> (std::path::PathBuf, i64) {
        let db_path = tmp.path().join("tapectl.db");
        let conn = open(&db_path).unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (name) VALUES ('alpha');
             INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u-1', 'photos', 1, 'mtime_size', 1, 'active');
             INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                 VALUES (1, 1, 'staged', '/tmp/photos', 1, 10);
             INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (1, 'staged', 524288);
             INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('L6-0001', 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (1, 1, 1, 'in_progress')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (1, 'full', 'in_progress')",
            [],
        )
        .unwrap();
        (db_path, 1)
    }

    fn session_states(conn: &Connection) -> (String, String) {
        (
            conn.query_row("SELECT status FROM writes", [], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT outcome FROM verification_sessions", [], |r| {
                r.get(0)
            })
            .unwrap(),
        )
    }

    /// Issue #376: with the volume's lock held (another open file
    /// description — the kernel treats it exactly as another process's),
    /// opening the catalog leaves the live session's rows alone. Released —
    /// the positive control — the same open sweeps both.
    #[test]
    fn open_sweeps_a_session_only_once_its_volume_lock_is_free() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (db_path, volume_id) = live_session_catalog(&tmp);

        let holder_conn = Connection::open(&db_path).unwrap();
        let holder =
            crate::staging::lock::acquire_volume(&holder_conn, volume_id, "L6-0001").unwrap();
        let conn = open(&db_path).unwrap();
        assert_eq!(
            session_states(&conn),
            ("in_progress".to_string(), "in_progress".to_string()),
            "a live session must survive another command's open"
        );
        drop(conn);

        drop(holder);
        let conn = open(&db_path).unwrap();
        assert_eq!(
            session_states(&conn),
            ("interrupted".to_string(), "aborted".to_string()),
            "once the lock is free, the open sweeps the crashed session"
        );
    }

    /// Issue #377: opening the catalog needs no write lock when there is
    /// nothing to recover, so a read-only command opens and reads while
    /// another connection holds a write transaction. The holder's lock is
    /// real (the negative control: a write from the second connection
    /// fails busy), and the open finishes well inside its 5-second wait.
    #[test]
    fn open_succeeds_while_another_connection_holds_the_write_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("tapectl.db");
        drop(open(&db_path).unwrap());

        let holder = Connection::open(&db_path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();

        let started = std::time::Instant::now();
        let conn = open(&db_path).expect("a read-only open must not need the write lock");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "open waited {:?} — something at open wanted the write lock",
            started.elapsed()
        );
        let _: i64 = conn
            .query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0))
            .unwrap();

        conn.pragma_update(None, "busy_timeout", 50).unwrap();
        let write = conn.execute("INSERT INTO tenants (name) VALUES ('x')", []);
        assert!(
            matches!(&write, Err(e) if busy::is_busy(e)),
            "negative control: the holder must really hold the write lock: {write:?}"
        );
        holder.execute_batch("ROLLBACK").unwrap();
    }

    /// Issue #41: `db::open` used to `Connection::open(path)` with no mode
    /// of its own, leaving `tapectl.db` — which holds every filename, path,
    /// size, mtime, sha256, and tenant/unit name tapectl has recorded — at
    /// whatever the process umask handed out (0644 on a stock box). This is
    /// the one fix that reaches an *already-initialized* `~/.tapectl` too:
    /// `db::open` runs on every command invocation, unlike `ensure_dirs`
    /// (which was init-only until this same change wired it into the
    /// general dispatch path in `main.rs`).
    #[test]
    fn open_sets_db_file_mode_to_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("tapectl.db");

        let conn = open(&db_path).unwrap();
        drop(conn);

        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "tapectl.db should be 0600, was {mode:o}");
    }

    /// Umask-independent companion to the above (see the analogous
    /// `config::tests::ensure_dirs_tightens_a_pre_existing_loose_directory`
    /// doc comment for why this shape is needed): a *re-opened*,
    /// pre-existing db file at a loose mode must be tightened too, not just
    /// a freshly-created one — `db::open` is called on every invocation
    /// against a file that (pre-fix) already exists from a prior run.
    #[test]
    fn open_tightens_a_pre_existing_loose_db_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("tapectl.db");

        // Create it once, then loosen it, simulating a pre-fix database
        // left over from before this change.
        drop(open(&db_path).unwrap());
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777,
            0o644,
            "fixture must start loose"
        );

        let conn = open(&db_path).unwrap();
        drop(conn);

        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "re-opening must tighten a loose db file to 0600"
        );
    }

    #[test]
    fn test_open_memory() {
        let conn = open_memory().unwrap();
        // Verify tables exist
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='tenants'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    /// The catalog on disk is in WAL mode, and every connection that writes
    /// it, `db fsck --repair`'s too, syncs each commit (2 is FULL).
    #[test]
    fn the_catalog_is_wal_and_every_commit_is_synced() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("tapectl.db");
        let read = |conn: &Connection| -> (String, i64) {
            (
                conn.pragma_query_value(None, "journal_mode", |row| row.get(0))
                    .unwrap(),
                conn.pragma_query_value(None, "synchronous", |row| row.get(0))
                    .unwrap(),
            )
        };
        assert_eq!(read(&open(&path).unwrap()), ("wal".to_string(), 2));
        assert_eq!(
            read(&open_for_repair(&path).unwrap()),
            ("wal".to_string(), 2)
        );
    }

    /// T3-7: a stage set whose UPDATE changes no row (another open's sweep
    /// got there first) is not counted as recovered, and logs no event.
    /// A `RAISE(IGNORE)` trigger stands in for the winning process.
    #[test]
    fn t3_7_recovery_counts_only_rows_it_changed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("t37.db");
        let conn = open(&db_path).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute(
            "INSERT INTO stage_sets (id, snapshot_id, status, slice_size)
             VALUES (7, 1, 'staging', 524288)",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER t37_ignore BEFORE UPDATE ON stage_sets
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        let events = |c: &Connection| -> i64 {
            c.query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'crash_recovery'
                   AND field = 'stage_sets.status'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        recover_orphaned_sessions(&conn, &db_path).unwrap();
        assert_eq!(events(&conn), 0, "no row changed, so nothing recovered");
        conn.execute_batch("DROP TRIGGER t37_ignore").unwrap();
        recover_orphaned_sessions(&conn, &db_path).unwrap();
        assert_eq!(events(&conn), 1, "a real recovery still logs once");
    }

    fn user_version(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    // --- Issue #233: an orphan blocks ordinary open; repair must still run ---

    /// Runs `f` with this thread's [`migrations`] carrying the test-only
    /// pending migration ([`PENDING_TEST_MIGRATION_ENV`]'s, through the
    /// thread-local seam), and clears it again however `f` ends.
    fn with_pending_test_migration<T>(f: impl FnOnce() -> T) -> T {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                PENDING_TEST_MIGRATION.with(|p| p.set(false));
            }
        }
        PENDING_TEST_MIGRATION.with(|p| p.set(true));
        let _clear = Clear;
        f()
    }

    /// A file-backed catalog at this build's schema carrying one orphan row
    /// (`units.tenant_id` naming no tenant), planted the way #104's fsck
    /// tests do: FK enforcement OFF for the insert, back ON afterward
    /// (re-enabling the pragma does not validate rows already there).
    /// File-backed because these tests reopen it as a fresh connection, the
    /// way a real process invocation does.
    fn write_orphaned_db(db_path: &std::path::Path) {
        let conn = open(db_path).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u-orphan', 'orphan-unit', 99999, 'mtime_size', 1, 'active')",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    }

    /// THE shape issue #233's fix depends on: a catalog one migration
    /// behind head, where that migration carries `.foreign_key_check()`,
    /// and that already holds a dangling `units.tenant_id`. Ordinary
    /// `open()` fails and must name this specific, repairable condition
    /// (`DatabaseNeedsRepair`) rather than the generic `Migration` variant;
    /// `open_for_repair` must still open the same file, read as behind
    /// head, and `db::maintenance::db_fsck_repair` must repair it; the
    /// next ordinary `open()` then migrates it to head. The migration behind
    /// is the test-only one (T3.1 step 6): with one baseline, no real one is
    /// left to be behind on.
    #[test]
    fn issue_233_repair_can_open_and_fix_a_database_ordinary_open_refuses() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("orphaned.db");
        write_orphaned_db(&db_path);

        with_pending_test_migration(|| {
            let open_err = open(&db_path).expect_err(
                "a pre-existing orphan must block ordinary open — this is the defect's \
                 premise, not the part under test",
            );
            assert!(
                matches!(open_err, TapectlError::DatabaseNeedsRepair(_)),
                "open() must name this specific, repairable condition rather than a generic \
                 migration failure: got {open_err:?}"
            );

            let repair_conn = open_for_repair(&db_path).expect(
                "db fsck --repair must be able to open a database ordinary open refuses, or \
                 repair can never run",
            );
            assert!(
                !schema_is_current(&repair_conn).unwrap(),
                "the repair connection must still read as behind head — it never migrated"
            );
            let report =
                crate::db::maintenance::db_fsck_repair(&repair_conn, false, &mut |_, _| Ok(()))
                    .expect("repair must succeed against the unmigrated schema");
            assert_eq!(
                report.repaired, 1,
                "exactly the one planted orphan row should have been deleted"
            );
            drop(repair_conn);

            let conn = open(&db_path)
                .expect("after repair, ordinary open must migrate the now-clean database to head");
            assert!(schema_is_current(&conn).unwrap());
            assert_eq!(user_version(&conn), 3, "the pending migration ran");
            // The copy the refused open made is from before the repair.
            let copy = maintenance::before_schema_path(&db_path, 2);
            assert_eq!(
                version_and_units(&copy),
                (2, vec!["orphan-unit".to_string()])
            );
        });
    }

    /// `db::open`'s error for a genuinely broken schema (as opposed to a
    /// repairable orphan) must stay the generic `Migration` variant, never
    /// `DatabaseNeedsRepair` — issue #233's own trap: matching every
    /// migration failure the same way would hand an operator with a broken
    /// schema misleading advice about orphan rows.
    #[test]
    fn issue_233_a_non_fk_migration_failure_is_not_reported_as_repairable() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("corrupt.db");

        // A catalog that claims no migration yet but already holds one of
        // the baseline's tables: the baseline's CREATE TABLE fails on it --
        // a schema problem, not a foreign key.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
                .unwrap();
        }

        let err = open(&db_path).expect_err("a corrupt/inconsistent schema must fail to open");
        assert!(
            matches!(err, TapectlError::Migration(_)),
            "a non-FK migration failure must stay the generic variant, not \
             DatabaseNeedsRepair: got {err:?}"
        );
    }

    /// Review 15 SC1-2: an older tapectl opening a catalog a newer one
    /// migrated refuses in `db import`'s sentence, naming both versions and
    /// the way back, not rusqlite_migration's "migration number that is too
    /// high". Judged against [`latest_schema_version`], never a literal.
    #[test]
    fn a_catalog_from_a_newer_tapectl_is_refused_naming_both_versions() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("newer.db");
        drop(open(&db_path).unwrap());
        let latest = latest_schema_version().unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "user_version", latest + 1)
                .unwrap();
        }
        let err = open(&db_path).expect_err("a newer catalog").to_string();
        assert!(
            err.contains(&format!(
                "it is a catalog of schema version {}, newer than this tapectl's {latest}",
                latest + 1
            )),
            "{err}"
        );
        assert!(err.contains("tapectl db import"), "{err}");
        assert!(!err.contains("too high"), "{err}");
        // The file is untouched: still the newer version.
        let conn = Connection::open(&db_path).unwrap();
        assert_eq!(user_version(&conn), latest + 1);
    }

    /// Review 15 SC1-3: the baseline is frozen (it ran on every 2.x
    /// catalog, and a catalog at `user_version` 1 never runs it again), so
    /// the schema it makes is pinned: the sha256 of `sqlite_master` and the
    /// `application_id` at version 1. THIS PIN MOVES ONLY WITH A NEW
    /// NUMBERED MIGRATION: an edit to 001_baseline.sql's statements forks
    /// every catalog already made from the fresh ones and fails here.
    /// Comments between statements are not stored, so they are free.
    #[test]
    fn the_baseline_schema_is_frozen_at_version_one() {
        assert_eq!(
            schema_sha256_at(1),
            "33008d294c89dd4b777684ad849a15e3d82fd1340d3b64762584f3fd91fd1753",
            "the baseline's schema (sqlite_master at user_version 1) changed: 001 is frozen, \
             so a change is a new numbered migration, and this pin moves only with one"
        );
    }

    /// Migration 002's result, pinned as the baseline is. Until `v2.5.0` is
    /// tagged, 002 may still be edited and this pin moved with it, in a
    /// commit of its own; from the tag on it is frozen, and a change is a
    /// migration 003 with a pin of its own.
    #[test]
    fn the_schema_is_frozen_at_version_two() {
        assert_eq!(
            schema_sha256_at(2),
            "7d5553d2746184cb32399384590c2b815f0ae1155c2addd6fc0201d9f608c538",
            "the schema 002 makes (sqlite_master at user_version 2) changed: once 2.5.0 is \
             tagged 002 is frozen, and a change is a new numbered migration"
        );
    }

    /// The sha256 of `sqlite_master` of a new catalog brought to `version`,
    /// which is tapectl's by its `application_id`.
    fn schema_sha256_at(version: usize) -> String {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_to(&mut conn, Some(version)).unwrap();
        assert_eq!(user_version(&conn), version as i64);
        let application_id: i64 = conn
            .query_row("PRAGMA application_id", [], |r| r.get(0))
            .unwrap();
        assert_eq!(application_id, APPLICATION_ID);
        let text: String = conn
            .prepare(
                "SELECT type, name, tbl_name, COALESCE(sql, '') FROM sqlite_master \
                 ORDER BY type, name",
            )
            .unwrap()
            .query_map([], |r| {
                Ok(format!(
                    "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1e}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        use sha2::Digest;
        let digest = sha2::Sha256::digest(text.as_bytes());
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The seam is per thread and off by default: an ordinary open has the
    /// real migrations, and nothing pending.
    #[test]
    fn the_pending_test_migration_is_off_unless_asked_for() {
        let conn = open_memory().unwrap();
        assert_eq!(user_version(&conn), 2);
        assert!(schema_is_current(&conn).unwrap());
        assert_eq!(latest_schema_version().unwrap(), 2);
        with_pending_test_migration(|| {
            assert!(!schema_is_current(&conn).unwrap());
            assert_eq!(latest_schema_version().unwrap(), 3);
        });
        assert!(schema_is_current(&conn).unwrap());
    }

    // --- Migration 002, the first of 2.x ---

    /// A row in every table a schema 1 catalog has, a finished rewrite's two
    /// included.
    const V1_ROWS: &str = "
        INSERT INTO meta VALUES ('stage_set_id_high_water', '9');
        INSERT INTO tenants (id, name, description, is_operator, created_at, notes) VALUES
            (1, 'op', 'the operator', 1, '2026-01-02 03:04:05', NULL),
            (2, 'family', NULL, 0, '2026-01-02 03:04:06', 'a ''quoted'' note');
        INSERT INTO encryption_keys (id, tenant_id, alias, fingerprint, public_key, key_type,
                                     is_active, description, is_escrow) VALUES
            (1, 1, 'op-primary', 'fp1', 'age1pq1', 'primary', 1, 'd', 0),
            (2, 1, 'escrow', 'fp2', 'age1pq2', 'backup', 1, NULL, 1),
            (3, 2, 'family-old', 'fp3', 'age1pq3', 'primary', 0, NULL, 0);
        INSERT INTO locations (id, name, kind) VALUES (1, 'home', 'shelf'), (2, 'glacier', 'warehouse');
        INSERT INTO archive_sets (id, name, min_copies, compression_level) VALUES (1, 'photos', 2, 19);
        INSERT INTO units (id, uuid, name, tenant_id, archive_set_id, current_path) VALUES
            (1, 'uuid-1', 'photos/2019', 2, 1, '/src/photos/2019'),
            (2, 'uuid-2', 'music', 1, NULL, NULL);
        INSERT INTO tags VALUES (1, 'raw');
        INSERT INTO unit_tags VALUES (1, 1);
        INSERT INTO unit_path_history (unit_id, path) VALUES (1, '/old/photos');
        INSERT INTO snapshots (id, unit_id, version, status, source_path, total_size, file_count,
                               created_at, notes) VALUES
            (1, 1, 1, 'reclaimable', '/src/photos/2019', 10, 1, '2026-02-01 00:00:00', 'n'),
            (2, 1, 2, 'current', '/src/photos/2019', 11, 2, '2026-03-01 00:00:00', NULL);
        INSERT INTO paths VALUES (1, 1, 'a.jpg'), (2, 1, 'dir');
        INSERT INTO file_versions VALUES
            (1, 1, 1, 10, 1700000000000000000, NULL, NULL),
            (2, 1, 1, 11, NULL, zeroblob(32), NULL),
            (2, 2, 2, 0, 5, NULL, 'a.jpg');
        INSERT INTO stage_sets (id, snapshot_id, status, tar_version, slice_size, compression,
                                num_slices, staged_at, origin) VALUES
            (4, 1, 'cleaned', 'tar (GNU tar) 1.35', 524288, 'zstd', 1, '2026-02-01 01:00:00', 'staged'),
            (9, 2, 'staged', NULL, 524288, NULL, 2, NULL, 'rebuilt');
        INSERT INTO stage_slices (id, stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                  sha256_plain, sha256_encrypted, staging_path, continues) VALUES
            (1, 4, 1, 100, 120, 'p1', 'e1', NULL, 0),
            (2, 9, 1, 100, 120, 'p2', 'e2', '/staging/2', 0),
            (3, 9, 2, 50, 70, 'p3', 'e3', '/staging/3', 1);
        INSERT INTO tar_create_reports (stage_set_id, outcome, tar_command, tar_stderr, tapectl_version)
            VALUES (4, 'ok', 'tar -c', x'00ff', '2.4.0');
        INSERT INTO stage_files VALUES (4, 0, 'f', 1, 1, 10, zeroblob(32), 0, 1024, NULL);
        INSERT INTO stage_ids VALUES (4, 'u', 1000, 'mike');
        INSERT INTO snapshot_left_out VALUES (2, 0, 'pattern', '*.iso', 'big.iso', 'file', 1, 4);
        INSERT INTO cartridges (id, barcode, media_type, serial_number, nominal_capacity, status, location_id)
            VALUES (1, 'C1', 'LTO-6', 'SER1', 2500000000000, 'in_use', 1),
                   (2, 'C2', 'LTO-6', NULL, 2500000000000, 'in_use', NULL);
        INSERT INTO volumes (id, label, backend_type, backend_name, media_type, capacity_bytes,
                             status, observed_condition, uuid, sealed_at, location_id) VALUES
            (1, 'L6-0001', 'lto', 'lto0', 'LTO-6', 2500000000000, 'erased', 'ok', 'v-1', NULL, NULL),
            (2, 'L6-0002', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 'ok', 'v-2', '2026-03-02 00:00:00', 1),
            (3, 'L6-0003', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed', 'quarantined', NULL, '2026-03-03 00:00:00', NULL);
        INSERT INTO cartridge_volumes (cartridge_id, volume_id, mounted_at, unmounted_at, identity_source) VALUES
            (1, 1, '2026-01-01 00:00:00', '2026-03-01 00:00:00', 'mam'),
            (1, 2, '2026-03-01 00:00:00', NULL, 'mam'),
            (2, 3, '2026-03-03 00:00:00', NULL, 'operator');
        INSERT INTO volume_movements (volume_id, to_location) VALUES (2, 1);
        INSERT INTO volume_deposits (volume_id, location_id, receipt) VALUES (2, 2, 'r');
        INSERT INTO cleaning_cartridges (serial, rated_uses) VALUES ('CLN', 50);
        INSERT INTO writes (id, stage_set_id, snapshot_id, volume_id, status, write_verified) VALUES
            (1, 4, 1, 2, 'completed', 1), (2, 9, 2, 3, 'range', 0);
        INSERT INTO write_positions (id, write_id, stage_slice_id, position, status) VALUES
            (1, 1, 1, '4', 'written'), (2, 2, 2, '4', 'written');
        INSERT INTO verification_sessions (id, volume_id, outcome) VALUES (1, 2, 'passed');
        INSERT INTO verification_results (session_id, write_position_id, stage_slice_id, result)
            VALUES (1, 1, 1, 'passed');
        INSERT INTO readback_checkpoints (session_id, position, sha256, front_index_sha256)
            VALUES (1, 4, 'aa', 'bb');
        INSERT INTO pending_rewrites (id, source_volume_id, destination_label, consent, state,
                                      started_at, finished_at, outcome)
            VALUES (1, 1, 'L6-0002', 'copies_elsewhere', 'written', '2026-03-01 00:00:00',
                    '2026-03-02 00:00:00', 'completed');
        INSERT INTO pending_rewrite_sets VALUES (1, 4);
        INSERT INTO drives (id, serial) VALUES (1, 'DRV');
        INSERT INTO cartridge_contacts (id, cartridge_id, volume_id, drive_id, operation, device)
            VALUES (1, 1, 2, 1, 'volume write', '/dev/nst0');
        INSERT INTO health_logs (volume_id, contact_id, operation, tape_alerts) VALUES (2, 1, 'write', 0);
        INSERT INTO mam_journal (contact_id, device_sg, trigger, hook, ok, tool_argv, tapectl_version)
            VALUES (1, '/dev/sg1', 'volume write', 'h', 1, '[]', '2.4.0');
        INSERT INTO log_page_journal (contact_id, device_sg, trigger, page_code, ok, tool_argv, raw, tapectl_version)
            VALUES (1, '/dev/sg1', 'volume write', 46, 1, '[]', x'2e00', '2.4.0');
        INSERT INTO st_stats_journal (contact_id, point, trigger, device, sysfs_dir, stats_json, tapectl_version)
            VALUES (1, 'open', 'volume write', '/dev/nst0', '/sys', '{}', '2.4.0');
        INSERT INTO mtget_journal (captured_at, contact_id, point, trigger, device, ok, tapectl_version)
            VALUES ('2026-03-01 00:00:00', 1, 'open', 'volume write', '/dev/nst0', 1, '2.4.0');
        INSERT INTO restores (contact_id, volume_id, unit_id, unit_name, version, kind, destination,
                              started_at, finished_at, outcome, tapectl_version)
            VALUES (1, 2, 1, 'photos/2019', 1, 'unit', '/r', 'a', 'b', 'ok', '2.4.0');
        INSERT INTO phase_timings (session, operation, volume_id, stage_set_id, seq, phase,
                                   started_at, duration_ms, outcome)
            VALUES ('s', 'volume write', 2, 4, 1, 'plan', 'a', 5, 'ok');
        INSERT INTO events (entity_type, entity_id, entity_label, action, details, tenant_id)
            VALUES ('volume', 2, 'L6-0002', 'sealed_current', '{\"a\":1}', 1);
        INSERT INTO drills (volume_id, script_sha256) VALUES (2, 'abc');";

    /// A schema 1 catalog on disk, as 2.0.0 to 2.4.0 left one, holding `rows`.
    fn v1_catalog(path: &Path, rows: &str) -> Connection {
        let mut conn = Connection::open(path).unwrap();
        configure(&conn).unwrap();
        migrate_to(&mut conn, Some(1)).unwrap();
        conn.execute_batch(rows).unwrap();
        assert_eq!(user_version(&conn), 1);
        conn
    }

    /// Every table of its own a catalog has, with its columns: SQLite's and
    /// the search index's (kept by triggers) aside.
    fn tables(conn: &Connection) -> std::collections::BTreeMap<String, Vec<String>> {
        let names: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                    AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND name NOT LIKE 'paths\\_fts%' ESCAPE '\\'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        names
            .into_iter()
            .map(|t| {
                let columns = conn
                    .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
                    .unwrap()
                    .query_map([&t], |r| r.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                (t, columns)
            })
            .collect()
    }

    /// Every row of `tables`, each as its columns' SQL literals (`quote`, so
    /// NULL, a number, a text and a blob are told apart), in order.
    fn rows_of(
        conn: &Connection,
        tables: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> std::collections::BTreeMap<String, Vec<String>> {
        tables
            .iter()
            .map(|(t, columns)| {
                let quoted: Vec<String> =
                    columns.iter().map(|c| format!("quote(\"{c}\")")).collect();
                let mut rows: Vec<String> = conn
                    .prepare(&format!(
                        "SELECT {} FROM \"{t}\"",
                        quoted.join(" || '|' || ")
                    ))
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                rows.sort();
                (t.clone(), rows)
            })
            .collect()
    }

    /// The tables 002 drops.
    const DROPPED: [&str; 2] = ["pending_rewrite_sets", "pending_rewrites"];

    /// The migration's first duty: every row of every table it keeps is
    /// there afterwards, value for value, and no other. Every table of
    /// schema 1 holds a row here (the control), so none is unwatched.
    #[test]
    fn a_version_1_catalog_with_data_reaches_2_unchanged() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut conn = v1_catalog(&tmp.path().join("v1.db"), V1_ROWS);
        let mut kept = tables(&conn);
        let before = rows_of(&conn, &kept);
        let empty: Vec<&String> = before
            .iter()
            .filter(|(_, r)| r.is_empty())
            .map(|(t, _)| t)
            .collect();
        assert!(empty.is_empty(), "no row to watch in {empty:?}");
        for gone in DROPPED {
            assert!(kept.remove(gone).is_some(), "schema 1 has {gone}");
        }

        migrate_to(&mut conn, Some(2)).unwrap();

        assert_eq!(user_version(&conn), 2);
        let after = rows_of(&conn, &kept);
        for (table, rows) in &after {
            assert_eq!(rows, &before[table], "{table}");
        }
        let now: Vec<String> = tables(&conn).into_keys().collect();
        let mut expected: Vec<String> = kept.into_keys().collect();
        expected.push("pending_marks".into());
        expected.sort();
        assert_eq!(now, expected);
        let one = |sql: &str| -> String { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(one("PRAGMA integrity_check"), "ok");
        let orphans: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(orphans, 0);
        // The search index still answers.
        assert_eq!(
            one("SELECT path FROM paths_fts WHERE paths_fts MATCH 'jpg'"),
            "a.jpg"
        );
        // A new column says NOT RECORDED in every row it found, and nothing
        // else: a row from before knows nothing of it.
        for (sql, expected) in [
            (
                "SELECT group_concat(DISTINCT quote(taken_at)) FROM snapshots",
                "NULL",
            ),
            (
                "SELECT group_concat(DISTINCT quote(left_out_recorded)) FROM snapshots",
                "0",
            ),
            (
                "SELECT group_concat(DISTINCT quote(tapectl_version)) FROM stage_sets",
                "NULL",
            ),
            (
                "SELECT group_concat(DISTINCT quote(decrypt_proof)) FROM stage_sets",
                "NULL",
            ),
            (
                "SELECT group_concat(alias || '=' || quote(secret_on_host), ' ')
                   FROM (SELECT * FROM encryption_keys ORDER BY id)",
                "op-primary=NULL escrow=0 family-old=NULL",
            ),
        ] {
            assert_eq!(one(sql), expected, "{sql}");
        }
    }

    /// Kill the process inside the migration, wherever it has got to, and
    /// the catalog is the schema 1 it was, whole, and the next open migrates
    /// it. The child is this test binary run again on the catalog
    /// ([`the_child_that_is_killed_in_the_migration`]).
    #[test]
    fn a_migration_killed_part_way_leaves_the_catalog_as_it_was() {
        use std::os::unix::process::ExitStatusExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let pristine = tmp.path().join("v1.db");
        let conn = v1_catalog(&pristine, V1_ROWS);
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
        let (v1, before) = {
            let t = tables(&conn);
            let r = rows_of(&conn, &t);
            (t, r)
        };
        drop(conn);
        let (mut killed, mut finished) = (0, 0);
        for step in [
            1,
            20,
            60,
            150,
            300,
            500,
            800,
            1200,
            1800,
            2500,
            1_000_000_000,
        ] {
            let db = tmp.path().join(format!("k{step}.db"));
            std::fs::copy(&pristine, &db).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "db::tests::the_child_that_is_killed_in_the_migration",
                ])
                .env(KILL_AT, step.to_string())
                .env(KILL_DB, &db)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            if status.signal() == Some(9) {
                killed += 1;
                let raw = Connection::open(&db).unwrap();
                assert_eq!(user_version(&raw), 1, "step {step}");
                assert_eq!(rows_of(&raw, &v1), before, "step {step}");
            } else {
                assert!(status.success(), "step {step}: {status}");
                finished += 1;
            }
            let conn = open(&db).unwrap_or_else(|e| panic!("step {step}: {e}"));
            assert_eq!(user_version(&conn), 2, "step {step}");
            let check: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(check, "ok", "step {step}");
        }
        // Controls: some were killed inside it, and an unkilled child ran it.
        assert!(
            killed >= 5,
            "only {killed} children were killed inside the migration"
        );
        assert!(finished >= 1);
    }

    const KILL_AT: &str = "TAPECTL_UNIT_KILL_MIGRATION_AT";
    const KILL_DB: &str = "TAPECTL_UNIT_KILL_MIGRATION_DB";

    /// Not a test of its own: the child of the one above, which kills itself
    /// after a number of SQLite's steps of the migration. Alone, it returns.
    #[test]
    fn the_child_that_is_killed_in_the_migration() {
        let (Some(at), Some(db)) = (std::env::var_os(KILL_AT), std::env::var_os(KILL_DB)) else {
            return;
        };
        let at: u64 = at.to_str().unwrap().parse().unwrap();
        let mut conn = Connection::open(&db).unwrap();
        configure(&conn).unwrap();
        let mut steps = 0u64;
        conn.progress_handler(
            1,
            Some(move || {
                steps += 1;
                if steps >= at {
                    // SAFETY: a signal to this very process.
                    unsafe { nix::libc::raise(nix::libc::SIGKILL) };
                }
                false
            }),
        )
        .unwrap();
        migrate_to(&mut conn, Some(2)).unwrap();
    }

    // --- T1.5 of 2.6.0: the catalog copied before a schema change ---

    /// The names in `dir` that hold `needle`.
    fn names_with(dir: &Path, needle: &str) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(needle))
            .collect();
        names.sort();
        names
    }

    const COPY: &str = "tapectl.db.before-schema-1";

    /// The schema version and unit names of a catalog file, read only.
    fn version_and_units(path: &Path) -> (i64, Vec<String>) {
        with_read_only(path, |c| {
            let units = c
                .prepare("SELECT name FROM units ORDER BY id")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok((schema_version(c)?, units))
        })
        .unwrap()
    }

    /// Set `path`'s time of writing `secs` back.
    fn backdate(path: &Path, secs: u64) {
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(then)
            .unwrap();
    }

    /// An older catalog is copied and then migrated, and the copy holds the
    /// old schema and every old row, those still only in the `-wal` included.
    #[test]
    fn an_older_catalog_is_copied_whole_before_it_is_migrated() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("tapectl.db");
        let writer = v1_catalog(&db, V1_ROWS);
        let (v1, before) = {
            let t = tables(&writer);
            let r = rows_of(&writer, &t);
            (t, r)
        };
        // Control: a copy of the main file alone would lack the rows.
        let plain = tmp.path().join("plain");
        std::fs::copy(&db, &plain).unwrap();
        let plain_has_rows = Connection::open(&plain)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM units", [], |r| r.get::<_, i64>(0))
            .is_ok_and(|n| n == 2);
        assert!(!plain_has_rows, "the rows are not only in the -wal");

        let (conn, said) = crate::progress::heard::during(|| open(&db).unwrap());
        assert_eq!(user_version(&conn), 2);
        assert_eq!(names_with(tmp.path(), "before-schema"), [COPY]);
        let copy = tmp.path().join(COPY);
        with_read_only(&copy, |c| {
            assert_eq!(user_version(c), 1);
            assert_eq!(rows_of(c, &v1), before);
            Ok(())
        })
        .unwrap();
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(said.stderr.len(), 1, "{:?}", said.stderr);
        for needle in ["from 1 to 2", copy.to_str().unwrap(), "checked"] {
            assert!(said.stderr[0].contains(needle), "{:?}", said.stderr);
        }

        // Once: the catalog is current now.
        std::fs::remove_file(&copy).unwrap();
        let (_, said) = crate::progress::heard::during(|| open(&db).unwrap());
        assert!(said.stderr.is_empty(), "{:?}", said.stderr);
        assert!(names_with(tmp.path(), "before-schema").is_empty());

        // The next schema change makes its own copy, from 2.
        with_pending_test_migration(|| open(&db).unwrap());
        assert_eq!(
            names_with(tmp.path(), "before-schema"),
            ["tapectl.db.before-schema-2"]
        );
    }

    #[test]
    fn a_new_and_a_current_catalog_are_not_copied() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("tapectl.db");
        for _ in 0..2 {
            let (_, said) = crate::progress::heard::during(|| open(&db).unwrap());
            assert!(said.stderr.is_empty(), "{:?}", said.stderr);
            assert!(names_with(tmp.path(), "before-schema").is_empty());
        }
    }

    /// A good copy under an hour old is kept and its age said; one that is
    /// older, from the future, damaged, or of another schema is taken again.
    #[test]
    fn a_copy_already_there_is_kept_only_while_it_is_fresh_and_good() {
        // `there` makes what stands at the copy's name; the copy it stands
        // in for holds the unit "earlier".
        type There<'a> = &'a dyn Fn(&Path);
        let run = |there: There| {
            let tmp = tempfile::TempDir::new().unwrap();
            let db = tmp.path().join("tapectl.db");
            let copy = tmp.path().join(COPY);
            drop(v1_catalog(
                &copy,
                "INSERT INTO tenants (id, name, is_operator) VALUES (1, 'op', 1);
                 INSERT INTO units (uuid, name, tenant_id) VALUES ('u', 'earlier', 1);",
            ));
            there(&copy);
            drop(v1_catalog(&db, V1_ROWS));
            let (conn, said) = crate::progress::heard::during(|| open(&db).unwrap());
            assert_eq!(user_version(&conn), 2);
            assert_eq!(said.stderr.len(), 1, "{:?}", said.stderr);
            assert_eq!(names_with(tmp.path(), "before-schema"), [COPY]);
            (version_and_units(&copy), said.stderr[0].clone())
        };
        let kept = (1, vec!["earlier".to_string()]);
        let taken = (1, vec!["photos/2019".to_string(), "music".to_string()]);

        let (copy, said) = run(&|p| backdate(p, 30 * 60 + 5));
        assert_eq!(copy, kept);
        assert!(said.contains("30 minutes ago is kept"), "{said}");

        let bad: [(&str, There); 6] = [
            ("older", &|p| backdate(p, 61 * 60)),
            ("from the future", &|p| {
                std::fs::File::options()
                    .write(true)
                    .open(p)
                    .unwrap()
                    .set_modified(
                        std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
                    )
                    .unwrap()
            }),
            ("damaged", &|p| std::fs::write(p, "not a catalog").unwrap()),
            ("empty", &|p| std::fs::write(p, "").unwrap()),
            ("another schema", &|p| {
                let mut conn = Connection::open(p).unwrap();
                migrate_to(&mut conn, Some(2)).unwrap();
            }),
            ("a symlink", &|p| {
                let real = p.with_file_name("elsewhere");
                std::fs::rename(p, &real).unwrap();
                std::os::unix::fs::symlink(real, p).unwrap();
            }),
        ];
        for (what, there) in bad {
            let (copy, said) = run(there);
            assert_eq!(copy, taken, "{what}");
            assert!(said.contains("in place of an older"), "{what}: {said}");
        }
    }

    /// A `-wal` someone left beside an old copy is not replayed into the new
    /// one that takes its name.
    #[test]
    fn a_wal_left_beside_an_old_copy_goes_with_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("tapectl.db");
        let copy = tmp.path().join(COPY);
        std::fs::write(&copy, "old").unwrap();
        backdate(&copy, 2 * 60 * 60);
        for suffix in ["-wal", "-shm", "-journal"] {
            std::fs::write(sidecar_path(&copy, suffix), "left").unwrap();
        }
        drop(v1_catalog(&db, V1_ROWS));
        drop(open(&db).unwrap());
        assert_eq!(names_with(tmp.path(), "before-schema"), [COPY]);
        assert_eq!(version_and_units(&copy).1.len(), 2);
    }

    /// `open` refuses with the typed error, and the catalog is as it was.
    fn assert_not_copied(db: &Path, v1: &Connection) -> String {
        let t = tables(v1);
        let before = rows_of(v1, &t);
        let err = open(db).expect_err("no migration without the copy");
        assert!(
            matches!(err, TapectlError::CatalogNotCopied { from: 1, to: 2, .. }),
            "{err:?}"
        );
        assert_eq!(user_version(v1), 1);
        assert_eq!(tables(v1), t);
        assert_eq!(rows_of(v1, &t), before);
        let dir = db.parent().unwrap();
        assert!(names_with(dir, ".partial-").is_empty());
        let text = err.to_string();
        assert!(text.contains("was not changed"), "{text}");
        text
    }

    #[test]
    fn a_folder_that_takes_no_copy_refuses_and_leaves_the_catalog() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let db = home.join("tapectl.db");
        // Held open, so its `-wal` and `-shm` are there and the catalog
        // itself still opens in a folder that takes no new file.
        let held = v1_catalog(&db, V1_ROWS);
        let mode = |m| std::fs::set_permissions(&home, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        // Root writes there all the same: nothing to show.
        if std::fs::write(home.join("probe"), "").is_ok() {
            mode(0o700);
            return;
        }
        let text = assert_not_copied(&db, &held);
        mode(0o700);
        assert!(text.contains(home.to_str().unwrap()), "{text}");
        assert!(names_with(&home, "before-schema").is_empty());

        // The control: the same catalog in a folder that can be written.
        assert_eq!(user_version(&open(&db).unwrap()), 2);
    }

    /// The last step failing (the name is a folder) leaves no partial copy.
    #[test]
    fn a_copy_that_cannot_take_its_name_leaves_nothing_behind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("tapectl.db");
        let held = v1_catalog(&db, V1_ROWS);
        std::fs::create_dir(tmp.path().join(COPY)).unwrap();
        let text = assert_not_copied(&db, &held);
        assert!(text.contains(COPY), "{text}");
    }

    /// A copy that fails its check is no way back: nothing is migrated, and
    /// an older copy that was good is still there.
    #[test]
    fn a_copy_that_fails_its_check_refuses_and_keeps_the_older_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("tapectl.db");
        let copy = tmp.path().join(COPY);
        drop(v1_catalog(&copy, V1_ROWS));
        backdate(&copy, 2 * 60 * 60);
        // Two indexes on each other's pages: every page reads, and the
        // integrity check fails.
        {
            let conn = v1_catalog(&db, V1_ROWS);
            conn.execute_batch(
                "CREATE TABLE zz_a (x); CREATE INDEX zz_ai ON zz_a (x);
                 INSERT INTO zz_a VALUES (1), (2), (3);
                 CREATE TABLE zz_b (y); CREATE INDEX zz_bi ON zz_b (y);
                 INSERT INTO zz_b VALUES ('p'), ('q');
                 PRAGMA writable_schema = ON;
                 CREATE TEMP TABLE roots AS
                     SELECT name, rootpage FROM sqlite_master WHERE name IN ('zz_ai', 'zz_bi');
                 UPDATE sqlite_master SET rootpage =
                     (SELECT rootpage FROM roots WHERE roots.name <> sqlite_master.name)
                  WHERE name IN ('zz_ai', 'zz_bi');",
            )
            .unwrap();
        }
        let held = Connection::open(&db).unwrap();
        let text = assert_not_copied(&db, &held);
        assert!(text.contains("integrity check"), "{text}");
        assert!(text.contains("tapectl db import"), "{text}");
        assert_eq!(version_and_units(&copy).1.len(), 2, "the older copy stands");
    }

    /// Another command brought the catalog forward between this one's look
    /// at the version and its copy: the copy would be of the new schema, so
    /// none is made or said, and what stands there is left alone.
    #[test]
    fn a_catalog_another_command_migrated_meanwhile_is_not_copied() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("tapectl.db");
        let conn = open(&db).unwrap();
        let said = maintenance::copy_before_schema_change(&conn, &db, 1, 2).unwrap();
        assert_eq!(said, None);
        assert!(names_with(tmp.path(), "before-schema").is_empty());
    }

    /// Two commands can be the first to open a catalog after an upgrade: the
    /// second waits for the first and opens what it left.
    #[test]
    fn two_first_opens_at_once_both_succeed_and_migrate_once() {
        for round in 0..8 {
            let tmp = tempfile::TempDir::new().unwrap();
            let db = tmp.path().join("v1.db");
            let conn = v1_catalog(&db, V1_ROWS);
            conn.execute_batch(UNFINISHED_REWRITE).unwrap();
            conn.pragma_update(None, "wal_checkpoint", "TRUNCATE")
                .unwrap();
            drop(conn);
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|s| {
                let runs: Vec<_> = (0..4)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            open(&db).map(|c| user_version(&c))
                        })
                    })
                    .collect();
                for run in runs {
                    assert_eq!(run.join().unwrap().unwrap(), 2, "round {round}");
                }
            });
            let conn = open(&db).unwrap();
            let told: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = 'rewrite_left_unfinished'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(told, 1, "round {round}: the migration ran once");
            // Whoever published last, the copy is whole and of schema 1.
            assert_eq!(
                names_with(tmp.path(), "before-schema"),
                ["v1.db.before-schema-1"]
            );
            let copy = version_and_units(&tmp.path().join("v1.db.before-schema-1"));
            assert_eq!((copy.0, copy.1.len()), (1, 2), "round {round}");
        }
    }

    /// An unfinished `volume rewrite` of [`V1_ROWS`]' L6-0003, whose slices
    /// are staged.
    const UNFINISHED_REWRITE: &str = "
        INSERT INTO pending_rewrites (id, source_volume_id, destination_label, consent, state, started_at)
            VALUES (2, 3, 'L6-0009', 'typed_label', 'erased', '2026-04-01 00:00:00');
        INSERT INTO pending_rewrite_sets VALUES (2, 9);";

    /// 002 drops the removed `volume rewrite`'s tables. A finished rewrite
    /// left nothing to tell; an unfinished one's row was the only record
    /// that its slices may be an only copy, so it becomes an event, said on
    /// the screen by the open that found it and by no later one.
    #[test]
    fn an_unfinished_rewrite_is_told_once_before_its_tables_go() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("v1.db");
        let conn = v1_catalog(&db, V1_ROWS);
        conn.execute_batch(UNFINISHED_REWRITE).unwrap();
        drop(conn);

        let (conn, said) = crate::progress::heard::during(|| open(&db).unwrap());
        let events: Vec<(i64, String, String, String, String)> = conn
            .prepare(
                "SELECT entity_id, entity_label, old_value, new_value, details FROM events
                  WHERE action = 'rewrite_left_unfinished'",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(events.len(), 1, "the finished one says nothing: {events:?}");
        let (id, label, state, to, details) = &events[0];
        assert_eq!(
            (*id, label.as_str(), state.as_str(), to.as_str()),
            (3, "L6-0003", "erased", "L6-0009")
        );
        for needle in [
            "a `volume rewrite` of volume \"L6-0003\" to \"L6-0009\"",
            "it had reached: erased",
            "unit \"photos/2019\" v2 (stage set 9)",
            "may be the only copy",
            "do not run `stage clean`",
        ] {
            assert!(details.contains(needle), "{needle:?} not in: {details}");
        }
        // Since 2.6.0 the copy made before the migration is said first.
        assert_eq!(said.stderr.len(), 2, "{:?}", said.stderr);
        assert!(
            said.stderr[0].contains("v1.db.before-schema-1"),
            "{:?}",
            said.stderr
        );
        assert_eq!(said.stderr[1], format!("NOTE: {details}"));
        drop(conn);
        let (_, said) = crate::progress::heard::during(|| open(&db).unwrap());
        assert!(said.stderr.is_empty(), "said once: {:?}", said.stderr);
    }

    /// A schema 1 backup imported by this tapectl carries its record in
    /// `events` alone: the open that migrates it raises the marks, for the
    /// volumes still there. A row of that action nobody here wrote is no
    /// reason to refuse the catalog.
    #[test]
    fn an_import_recorded_at_schema_1_is_marked_by_the_migration() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut conn = v1_catalog(&tmp.path().join("v1.db"), V1_ROWS);
        let record = |stamp: &str, details: &str| {
            conn.execute(
                "INSERT INTO events (entity_type, entity_id, action, field, new_value, details)
                 VALUES ('catalog', 0, 'db_import', ?1, '/b/one.db', ?2)",
                [stamp, details],
            )
            .unwrap();
        };
        record(
            "S1",
            r#"{"compared":true,"detail":"kept at /k","returned":[
                {"volume_id":2,"label":"L6-0002","was":"retired"},
                {"volume_id":99,"label":"GONE","was":"erased"}]}"#,
        );
        record("S2", r#"{"compared":false,"detail":"","returned":[]}"#);
        record(
            "S3",
            r#"{"compared":true,"returned":["odd",{"volume_id":3}]}"#,
        );
        record("S4", "not json");
        migrate_to(&mut conn, Some(2)).unwrap();
        let marks: Vec<String> = conn
            .prepare(
                "SELECT kind || ' ' || subject || ' ' || COALESCE(volume_id, '-') || ' ' || verdict
                        || ' ' || detail || ' ' || subject_name || ' ' || (settled_at IS NULL)
                   FROM pending_marks ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            marks,
            [
                "import S1 - compared kept at /k /b/one.db 1",
                "import S2 - not_compared  /b/one.db 1",
                "import S3 - compared  /b/one.db 1",
                "import_returned S1 2 retired  /b/one.db 1",
                "import_returned S3 3 given up  /b/one.db 1",
            ]
        );
    }

    /// Each rule 002 cannot bring an old catalog under is named with its
    /// rows, in one refusal; the file is left at schema 1 as it was; `db
    /// import` refuses the same file as a source, in the same words, and
    /// puts a sound backup in its place.
    #[test]
    fn migration_002_refuses_two_operators_by_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let paths = crate::config::TapectlPaths::new(home);
        paths.ensure_dirs().unwrap();
        let conn = v1_catalog(&paths.db_file, V1_ROWS);
        let backup = tmp.path().join("sound.db");
        conn.execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
            .unwrap();
        conn.execute_batch(
            "UPDATE tenants SET is_operator = 1;
             UPDATE encryption_keys SET is_escrow = 1 WHERE id = 3;
             UPDATE cartridge_volumes SET unmounted_at = NULL;
             UPDATE volumes SET label = 'a/b' WHERE id = 1;",
        )
        .unwrap();
        let v1 = tables(&conn);
        let before = rows_of(&conn, &v1);
        drop(conn);

        let findings = [
            "more than one operator tenant (\"op\", \"family\")",
            "more than one escrow key (\"escrow\", \"family-old\")",
            "cartridge \"C1\" has more than one open mount (volumes \"a/b\", \"L6-0002\")",
            "volume row 1 has a label no volume may have ('a/b')",
        ];
        let err = open(&paths.db_file).expect_err("the guard refuses");
        assert!(matches!(err, TapectlError::Migration(_)), "{err:?}");
        let text = err.to_string();
        for needle in findings
            .iter()
            .chain(&["nothing was changed", "tapectl db import FILE"])
        {
            assert!(text.contains(needle), "{needle:?} not in: {text}");
        }
        assert!(!text.contains("CREATE"), "the script is not shown: {text}");
        let conn = Connection::open(&paths.db_file).unwrap();
        assert_eq!(user_version(&conn), 1);
        assert_eq!(rows_of(&conn, &v1), before);
        assert_eq!(tables(&conn), v1);
        drop(conn);

        let bad = tmp.path().join("bad.db");
        std::fs::copy(&paths.db_file, &bad).unwrap();
        let text = check_import_source(&bad)
            .expect_err("nor imported")
            .to_string();
        for needle in findings.iter().chain(&["nothing was replaced"]) {
            assert!(text.contains(needle), "{needle:?} not in: {text}");
        }

        // The way out the refusal names.
        crate::db::maintenance::db_import(&paths, backup.to_str().unwrap(), false, &mut |_, _| {
            Ok(())
        })
        .expect("a sound backup goes in its place");
        assert_eq!(user_version(&open(&paths.db_file).unwrap()), 2);
    }

    /// The one state of the four that a released tapectl could make: 2.4.0's
    /// `volume import` took any label. Its refusal's own statement, run as
    /// written, is the way out, for the home and for a backup alike.
    #[test]
    fn a_label_volume_import_took_before_2_5_0_is_corrected_as_the_refusal_says() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("tapectl.db");
        let conn = v1_catalog(&path, V1_ROWS);
        conn.execute("UPDATE volumes SET label = '../evil' WHERE id = 1", [])
            .unwrap();
        drop(conn);
        let copy = tmp.path().join("copy.db");
        std::fs::copy(&path, &copy).unwrap();
        type Asked<'a> = (&'a Path, &'a dyn Fn(&Path) -> Result<()>);
        let ways: [Asked<'_>; 2] = [
            (&path, &|p| open(p).map(drop)),
            (&copy, &|p| check_import_source(p).map(drop)),
        ];
        for (file, asked) in ways {
            let text = asked(file).expect_err("refused").to_string();
            assert!(
                text.contains("volume row 1 has a label no volume may have ('../evil')")
                    && text.contains("`volume import` took any label before 2.5.0"),
                "{text}"
            );
            let from = text.find("UPDATE volumes").expect("the statement");
            let sql = text[from..].split('"').next().unwrap();
            let conn = Connection::open(file).unwrap();
            assert_eq!(
                conn.execute(&sql.replace("ROW", "1"), []).unwrap(),
                1,
                "{sql}"
            );
            drop(conn);
            asked(file).expect("corrected");
        }
    }

    /// The rules hold in the schema, whoever writes the row, and let every
    /// row a command makes through.
    #[test]
    fn a_second_operator_and_a_second_escrow_key_are_the_schemas_to_refuse() {
        let conn = open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (id, name, is_operator) VALUES (1, 'op', 1), (2, 'a', 0), (3, 'b', 0);
             INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, is_escrow)
                 VALUES (1, 'k1', 'f1', 'p1', 0), (1, 'k2', 'f2', 'p2', 0), (1, 'e', 'f3', 'p3', 1);",
        )
        .unwrap();
        for sql in [
            "INSERT INTO tenants (name, is_operator) VALUES ('op2', 1)",
            "UPDATE tenants SET is_operator = 1 WHERE id = 2",
            "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, is_escrow)
                 VALUES (1, 'e2', 'f4', 'p4', 1)",
        ] {
            assert!(conn.execute(sql, []).is_err(), "{sql}");
        }
    }

    /// A home whose catalog has retired R1, and a backup of schema `version`
    /// that has it sealed.
    fn a_backup_and_a_later_catalog(
        version: usize,
    ) -> (
        tempfile::TempDir,
        crate::config::TapectlPaths,
        std::path::PathBuf,
    ) {
        const R1: &str = "INSERT INTO volumes (label, uuid, backend_type, backend_name,
                                               capacity_bytes, status)
                          VALUES ('R1', 'uuid-r1', 'lto', 'lto0', 1000, 'sealed');";
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = crate::config::TapectlPaths::new(tmp.path().join("home"));
        paths.ensure_dirs().unwrap();
        let backup = tmp.path().join("backup.db");
        let mut conn = Connection::open(&backup).unwrap();
        configure(&conn).unwrap();
        migrate_to(&mut conn, Some(version)).unwrap();
        conn.execute_batch(R1).unwrap();
        let live = open(&paths.db_file).unwrap();
        live.execute_batch(R1).unwrap();
        live.execute("UPDATE volumes SET status = 'retired'", [])
            .unwrap();
        (tmp, paths, backup)
    }

    /// The import, with consent.
    fn import(paths: &crate::config::TapectlPaths, backup: &Path) {
        maintenance::db_import(paths, backup.to_str().unwrap(), false, &mut |_, _| Ok(()))
            .expect("the import");
    }

    /// The open marks as `(verdict, volume)`, sorted.
    fn marks_of(conn: &Connection) -> Vec<(String, Option<String>)> {
        let mut all: Vec<_> = marks::open(conn, None)
            .unwrap()
            .into_iter()
            .map(|m| (m.verdict, m.label))
            .collect();
        all.sort();
        all
    }

    fn compared_and_r1() -> Vec<(String, Option<String>)> {
        vec![
            (marks::COMPARED.into(), None),
            ("retired".into(), Some("R1".into())),
        ]
    }

    /// `db import` puts a schema 1 backup in place at schema 1, so the build
    /// that wrote it can still open it (`first-run.sh --upgrade`'s way back
    /// is this import): the record is its event alone, in a table schema 1
    /// has. The next open by this build migrates it and raises the marks
    /// from that event; and a second import, over a catalog that still has
    /// only the event, carries them on from it.
    #[test]
    fn an_import_never_migrates() {
        let (_tmp, paths, backup) = a_backup_and_a_later_catalog(1);
        for round in 0..2 {
            if round == 1 {
                // The kept copy is named by the second.
                std::thread::sleep(std::time::Duration::from_millis(1100));
            }
            import(&paths, &backup);
            with_read_only(&paths.db_file, |conn| {
                assert_eq!(user_version(conn), 1, "round {round}");
                let has: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = 'pending_marks'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(has, 0, "round {round}: no table of a later schema");
                assert_eq!(
                    marks::import_doubt(conn)?.returned,
                    vec![(1, "retired".to_string())],
                    "round {round}: said by the event"
                );
                Ok(())
            })
            .unwrap();
        }
        with_read_only(&backup, |conn| {
            assert_eq!(user_version(conn), 1, "the backup is only read");
            let events: i64 = conn.query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_import'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(events, 0);
            Ok(())
        })
        .unwrap();
        let conn = open(&paths.db_file).unwrap();
        assert_eq!(user_version(&conn), 2);
        assert_eq!(marks_of(&conn), compared_and_r1());
    }

    /// An import by a build whose schema is later than the backup's writes
    /// the marks into the backup's own schema 2 tables, and the open that
    /// migrates it keeps them. Kept for every later schema: a migration that
    /// changes `pending_marks` has to answer this one.
    #[test]
    fn a_schema_2_backup_is_marked_by_a_later_build() {
        with_pending_test_migration(|| {
            let (_tmp, paths, backup) = a_backup_and_a_later_catalog(2);
            import(&paths, &backup);
            with_read_only(&paths.db_file, |conn| {
                assert_eq!(user_version(conn), 2, "imported, not migrated");
                assert_eq!(marks_of(conn), compared_and_r1());
                Ok(())
            })
            .unwrap();
            let conn = open(&paths.db_file).unwrap();
            assert_eq!(user_version(&conn), 3);
            assert_eq!(marks_of(&conn), compared_and_r1());
        });
    }

    #[test]
    fn a_second_open_mount_is_the_schemas_to_refuse() {
        let conn = open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO cartridges (id, barcode, media_type, nominal_capacity) VALUES (1, 'C1', 'LTO-6', 1);
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (1, 'V1', 'lto', 'l', 1, 'sealed'), (2, 'V2', 'lto', 'l', 1, 'initialized');
             INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (1, 1);",
        )
        .unwrap();
        let second = "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (1, 2)";
        assert!(conn.execute(second, []).is_err());
        conn.execute("UPDATE cartridge_volumes SET unmounted_at = 'x'", [])
            .unwrap();
        conn.execute(second, [])
            .expect("the first mount closed, the second opens");
    }

    #[test]
    fn a_label_with_a_slash_is_refused_whoever_inserts_it() {
        let conn = open_memory().unwrap();
        let insert = |label: &str| {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (?1, 'lto', 'l', 1, 'initialized')",
                [label],
            )
        };
        insert("ok.label_1-x").unwrap();
        for bad in ["", "a/b", "/", ".", ".."] {
            let err = insert(bad).expect_err(bad).to_string();
            assert!(err.contains("a volume label is one name"), "{bad:?}: {err}");
            conn.execute("UPDATE volumes SET label = ?1", [bad])
                .expect_err(bad);
        }
    }

    /// One mark of a thing is open at a time; settling one says who did, and
    /// lets the same thing be raised again.
    #[test]
    fn a_pending_mark_is_open_once() {
        let conn = open_memory().unwrap();
        let raise = || {
            conn.execute(
                "INSERT INTO pending_marks (kind, subject, verdict, raised_by)
                 VALUES ('import', 's', 'compared', 'db import')",
                [],
            )
        };
        raise().unwrap();
        assert!(raise().is_err(), "open already");
        assert!(
            conn.execute("UPDATE pending_marks SET settled_at = 'now'", [])
                .is_err(),
            "settled by whom"
        );
        conn.execute(
            "UPDATE pending_marks SET settled_at = 'now', settled_by = 'operator'",
            [],
        )
        .unwrap();
        raise().expect("settled, so it can be raised again");
    }

    // --- A 1.x catalog is refused by name (ADR-0012 item 258, the plan's D9) ---

    /// The 2.x catalog's mark: SQLite's `application_id`, "TPCT".
    const TAPECTL_2X_APPLICATION_ID: i64 = 0x5450_4354;

    fn application_id(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA application_id", [], |r| r.get(0))
            .unwrap()
    }

    /// A file shaped as 1.x left a catalog: tables, `user_version` 41, no
    /// `application_id` (1.x set none), WAL mode.
    fn write_1x_catalog(db_path: &std::path::Path) {
        let conn = Connection::open(db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta (key, value) VALUES ('schema_version', '1');
             CREATE TABLE tenants (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
             INSERT INTO tenants (name) VALUES ('operator');
             PRAGMA user_version = 41;",
        )
        .unwrap();
    }

    fn assert_names_1x(text: &str) {
        for needle in [
            "made by tapectl 1.x",
            "tapectl 2.0.0 does not upgrade it (ADR-0012 item 258)",
            "start a new catalog, or use tapectl 1.9.2 for this one",
        ] {
            assert!(text.contains(needle), "{needle:?} not in: {text}");
        }
    }

    #[test]
    fn a_new_catalog_carries_the_2x_application_id() {
        assert_eq!(
            application_id(&open_memory().unwrap()),
            TAPECTL_2X_APPLICATION_ID
        );
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("tapectl.db");
        drop(open(&db_path).unwrap());
        let conn = open(&db_path).expect("a 2.x catalog opens again");
        assert_eq!(application_id(&conn), TAPECTL_2X_APPLICATION_ID);
        // An empty file (no tables) is a new catalog, not a 1.x one.
        let empty = tmp.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            application_id(&open(&empty).unwrap()),
            TAPECTL_2X_APPLICATION_ID
        );
    }

    /// A 1.x catalog is refused by name on open, as a `Migration` error (the
    /// exit code of every other catalog that cannot be opened), and the file
    /// is left exactly as it was: no migration, no `application_id`, no row.
    #[test]
    fn a_1x_catalog_is_refused_by_name_and_left_as_it_was() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("tapectl.db");
        write_1x_catalog(&db_path);

        let err = open(&db_path).expect_err("a 1.x catalog must not open");
        assert!(matches!(err, TapectlError::Migration(_)), "{err:?}");
        assert_names_1x(&err.to_string());
        assert!(
            err.to_string().contains(&db_path.display().to_string()),
            "{err}"
        );

        let err = open_for_repair(&db_path).expect_err("nor open for repair");
        assert_names_1x(&err.to_string());

        let raw = Connection::open(&db_path).unwrap();
        assert_eq!(user_version(&raw), 41);
        assert_eq!(application_id(&raw), 0);
        let tables: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2, "nothing was created in it");
    }

    /// `db import` of a 1.x backup is refused the same way, before the
    /// newer-schema check could call it a newer tapectl's.
    #[test]
    fn db_import_refuses_a_1x_catalog_by_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("backup.db");
        write_1x_catalog(&src);
        // The core tables, so it reads as a catalog of tapectl's.
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE units (id INTEGER PRIMARY KEY);
                 CREATE TABLE snapshots (id INTEGER PRIMARY KEY);
                 CREATE TABLE stage_sets (id INTEGER PRIMARY KEY);
                 CREATE TABLE volumes (id INTEGER PRIMARY KEY);",
            )
            .unwrap();
        }
        let err = check_import_source(&src).expect_err("a 1.x backup must not import");
        let text = err.to_string();
        assert_names_1x(&text);
        assert!(text.contains("nothing was replaced"), "{text}");
        assert!(!text.contains("newer"), "{text}");

        // Positive control: a 2.x catalog's file passes the same check.
        let ok = tmp.path().join("ok.db");
        drop(open(&ok).unwrap());
        check_import_source(&ok).expect("a 2.x catalog imports");
    }

    // --- The schema's own rules ---

    /// `readback_checkpoints` (issue #410) refuses a second row for one
    /// file of one readback and a negative position, and its rows go with
    /// their verification session.
    #[test]
    fn readback_checkpoints_are_one_per_file_and_go_with_their_session() {
        let conn = open_memory().unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('CK', 'lto', 'lto0', 'LTO-6', 1, 'initialized')",
            [],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type) VALUES (?1, 'full')",
            [volume_id],
        )
        .unwrap();
        let session_id = conn.last_insert_rowid();
        let insert = |position: i64| {
            conn.execute(
                "INSERT INTO readback_checkpoints (session_id, position, sha256, front_index_sha256)
                 VALUES (?1, ?2, 'aa', 'bb')",
                rusqlite::params![session_id, position],
            )
        };
        insert(4).unwrap();
        assert!(insert(4).is_err(), "one row per file per readback");
        assert!(insert(-1).is_err(), "a position is never negative");
        conn.execute(
            "DELETE FROM verification_sessions WHERE id = ?1",
            [session_id],
        )
        .unwrap();
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM readback_checkpoints", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, 0);
    }

    /// Issue #417: `audit`'s Heir Kit check — the newest event of one action
    /// — is one seek on the index on `(action, timestamp)`. The control
    /// drops that index on the same catalog and sees the plan lose it.
    #[test]
    fn the_newest_event_of_an_action_is_an_index_seek() {
        const Q: &str = "EXPLAIN QUERY PLAN \
            SELECT MAX(timestamp) FROM events WHERE action = 'escrow_kit_generated'";
        let plan = |conn: &Connection| -> String {
            let mut stmt = conn.prepare(Q).unwrap();
            let rows: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            rows.join("; ")
        };
        let conn = open_memory().unwrap();
        let with = plan(&conn);
        assert!(
            with.contains("USING COVERING INDEX idx_events_action_timestamp"),
            "{with}"
        );
        conn.execute_batch("DROP INDEX idx_events_action_timestamp")
            .unwrap();
        let without = plan(&conn);
        assert!(
            !without.contains("idx_events_action_timestamp"),
            "positive control, without the index: {without}"
        );
    }

    /// ADR-0012 item 295: `writes` carries no column of Layout 2's rejected
    /// end-of-tape salvage. The control reads a column it does carry.
    #[test]
    fn writes_carries_no_end_of_tape_salvage_column() {
        let conn = open_memory().unwrap();
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('writes')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(columns.iter().any(|c| c == "write_verified"), "{columns:?}");
        for gone in ["eot_recovery", "sacrificed_slice_id"] {
            assert!(!columns.iter().any(|c| c == gone), "{gone}: {columns:?}");
        }
    }

    /// The live `writes.status` vocabulary, pinned to the schema rather than
    /// to a schema file's text (`live_status_check`'s reason).
    #[test]
    fn the_live_write_status_check_is_the_seven_states() {
        assert_eq!(
            live_status_check("writes"),
            [
                "aborted",
                "completed",
                "failed",
                "in_progress",
                "interrupted",
                "planned",
                "range"
            ]
        );
    }

    /// `rusqlite_migration` numbers a migration by its position in
    /// [`migrations`], not by its file name, so a file whose prefix is not
    /// its position applies under another number than the one its header,
    /// the docs and every later branch use. Two batches that each took "the
    /// next number" would land that way; this refuses it, and a gap or a
    /// file nothing includes.
    #[test]
    fn every_migration_file_is_named_for_its_position() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/db");
        let source = std::fs::read_to_string(dir.join("mod.rs")).unwrap();
        let body = &source[source.find("fn migrations()").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        // Some entries wrap `include_str!(` and its path onto two lines.
        let included: Vec<String> = body
            .match_indices("\"migrations/")
            .map(|(i, m)| {
                let rest = &body[i + m.len()..];
                rest[..rest.find('"').unwrap()].to_string()
            })
            .collect();
        for (i, name) in included.iter().enumerate() {
            assert_eq!(
                name[..3].parse::<usize>().unwrap(),
                i + 1,
                "{name} is migration {} in migrations()",
                i + 1
            );
        }
        let mut on_disk: Vec<String> = std::fs::read_dir(dir.join("migrations"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        on_disk.sort();
        assert_eq!(
            on_disk, included,
            "every file, and only those, included in order"
        );
        assert_eq!(
            user_version(&open_memory().unwrap()),
            included.len() as i64,
            "one migration per file"
        );
    }
}
